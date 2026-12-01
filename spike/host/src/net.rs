//! QUIC side of the host: one viewer at a time, a control stream plus one
//! unidirectional stream per window. Runs on its own tokio runtime thread.

use std::{
    future::Future,
    collections::{BTreeMap, HashMap, VecDeque},
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use quinn::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use smithay::reexports::calloop::channel::Sender as LoopSender;
use bytes::Bytes;
use spike_proto::{
    fec,
    lossy::{CodecPolicy, Lateness, Motion, PathNow, RateControl, RefreshBands, RefreshPlan},
    Codec, Ring, Congestion, DatagramSender, Encoder, FIRST_INPUT_SEQ, Feedback, FrameHeader, HostMsg, InputEnvelope, Pixels, Reorder, SERVER_NAME, ViewerMsg,
    WindowId, from_datagram, read_msg, row_hash, write_frame, write_msg,
};
use spike_video::{EncoderOptions, H264Encoder};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

/// A captured, tightly packed BGRX window buffer.
pub struct RawFrame {
    pub width: u32,
    pub height: u32,
    /// Sequence number of the last input event applied before this buffer was committed.
    pub input_seq: u64,
    /// Empty when the frame is on the GPU (`gpu`).
    pub pixels: Pixels,
    /// An NV12 GPU frame converted from the app's dmabuf, for the hardware
    /// encoder: no pixels ever reach the CPU.
    pub gpu: Option<Arc<spike_video::GpuFrame>>,
}

/// Compositor -> network.
pub enum HostEvent {
    Window(HostMsg),
    Frame { id: WindowId, frame: RawFrame },
}

/// Network -> compositor.
pub enum NetEvent {
    Attached,
    Detached,
    /// The window's stream took its latest frame: the app may draw the next one.
    FrameTaken(WindowId),
    /// Input events arrive exactly once and in `seq` order.
    Input { seq: u64, msg: ViewerMsg },
}

type FrameSlot = watch::Receiver<Option<Arc<RawFrame>>>;

/// A window's encoder, kept between viewer sessions so a reattach doesn't pay
/// for encoder setup again (~14 ms for VA-API H.264). A session's stream task
/// takes it out and puts it back when it ends.
type EncoderSlot = Arc<Mutex<Option<WindowEncoder>>>;

struct WindowEntry {
    title: String,
    app_id: String,
    /// Latest frame only: a slow link skips stale frames instead of queueing them.
    frames: watch::Sender<Option<Arc<RawFrame>>>,
    encoder: EncoderSlot,
}

enum ViewerEvent {
    Msg(HostMsg),
    StreamWindow(WindowId, FrameSlot, EncoderSlot),
}

#[derive(Default)]
struct Hub {
    windows: BTreeMap<WindowId, WindowEntry>,
    viewer: Option<mpsc::UnboundedSender<ViewerEvent>>,
    /// What the last session from each address measured about its path.
    paths: HashMap<IpAddr, PathMemory>,
}

/// Path state carried from one session to the next session from the same
/// address, a simple form of careful resume
/// (draft-ietf-tsvwg-careful-resume). A 0-RTT attach sends its first frames
/// before the handshake has measured the RTT; without this, quinn paces them
/// as if the RTT were 333 ms (RFC 9002's default), about 0.9 MB/s. The loss
/// rate seeds FEC so the first frames get the repairs the path needs.
/// (Spike: keyed by address; the real host keys it by device and checks that
/// the RTT it measures still matches before trusting it.)
///
/// The congestion window resumes at half what the last session ended with
/// (careful resume's rule), never below quinn's default or above
/// [`MAX_RESUMED_WINDOW`]. Without it, a reattach's keyframe plus the frames
/// behind it overflow BBR's fixed 240 KB initial window, and frame
/// backpressure waits a round trip for acks.
#[derive(Clone, Copy, Debug)]
struct PathMemory {
    rtt: Duration,
    loss: f64,
    cwnd: u64,
}

const MAX_RESUMED_WINDOW: u64 = 4 << 20;

/// Floor for a remembered RTT used as the initial RTT, so a viewer that moved
/// from a LAN to a slower network isn't paced at LAN speed before its first RTT
/// sample. The congestion window still bounds the burst.
const MIN_RESUMED_RTT: Duration = Duration::from_millis(20);

/// quinn's BBR initial window (200 packets of 1200 bytes).
const DEFAULT_INITIAL_WINDOW: u64 = 200 * 1200;

/// Tells a viewer about a window and starts streaming it. `fresh` marks the
/// current frame unseen, so a reattaching viewer gets a picture immediately.
fn announce(tx: &mpsc::UnboundedSender<ViewerEvent>, id: WindowId, entry: &WindowEntry, fresh: bool) {
    let _ = tx.send(ViewerEvent::Msg(HostMsg::WindowNew { id, title: entry.title.clone(), app_id: entry.app_id.clone() }));
    let mut slot = entry.frames.subscribe();
    if fresh {
        slot.mark_changed();
    }
    let _ = tx.send(ViewerEvent::StreamWindow(id, slot, entry.encoder.clone()));
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum VideoCodec {
    /// Lossless, switching a window to H.264 while the path is too slow for
    /// its lossless frames (spike_proto::lossy).
    Auto,
    /// Lossless: zstd keyframes and zstd of XOR deltas (CPU).
    Zstd,
    /// Lossy H.264 through VA-API (GPU), at the configured QP unless the
    /// measured path needs coarser.
    H264,
}

pub struct Config {
    pub listen: SocketAddr,
    pub cert_path: PathBuf,
    pub codec: VideoCodec,
    pub zstd_level: i32,
    pub h264_qp: u32,
    /// Send frames as FEC-coded datagrams (with NACK resends on the stream),
    /// rather than only on the reliable stream.
    pub fast_path: bool,
    /// Target chance that a frame loses more FEC symbols than it has repairs.
    pub fec_target: f64,
    pub congestion: Congestion,
    /// Keep unacknowledged frames within the congestion window (skip frames
    /// at the source rather than queue them in the transport).
    pub backpressure: bool,
}

/// Where to route each window's acks and NACKs from the viewer.
type FeedbackRoutes = Arc<Mutex<HashMap<WindowId, mpsc::UnboundedSender<Feedback>>>>;

pub fn spawn(config: Config, events: mpsc::UnboundedReceiver<HostEvent>, to_compositor: LoopSender<NetEvent>) {
    std::thread::Builder::new()
        .name("net".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime");
            if let Err(e) = rt.block_on(run(config, events, to_compositor)) {
                tracing::error!("network thread failed: {e:#}");
            }
        })
        .expect("spawn net thread");
}

async fn run(
    config: Config,
    events: mpsc::UnboundedReceiver<HostEvent>,
    to_compositor: LoopSender<NetEvent>,
) -> Result<()> {
    let (endpoint, server_config) = make_endpoint(config.listen, &config.cert_path, config.congestion)?;
    info!(listen = %config.listen, cert = %config.cert_path.display(), codec = ?config.codec, fast_path = config.fast_path, congestion = ?config.congestion, backpressure = config.backpressure, "waiting for a viewer");
    let config = Arc::new(config);
    let hub = Arc::new(Mutex::new(Hub::default()));
    tokio::spawn(dispatch(hub.clone(), events));

    while let Some(incoming) = endpoint.accept().await {
        let (hub, to_compositor, config) = (hub.clone(), to_compositor.clone(), config.clone());
        let server_config = server_config.clone();
        tokio::spawn(async move {
            match serve(incoming, server_config, hub, to_compositor, config).await {
                Ok(()) => info!("viewer session ended"),
                Err(e) => info!("viewer session ended: {e:#}"),
            }
        });
    }
    Ok(())
}

/// Applies compositor events to the hub and forwards them to the attached viewer.
async fn dispatch(hub: Arc<Mutex<Hub>>, mut events: mpsc::UnboundedReceiver<HostEvent>) {
    while let Some(event) = events.recv().await {
        let mut hub = hub.lock().unwrap();
        match event {
            HostEvent::Frame { id, frame } => {
                if let Some(w) = hub.windows.get(&id) {
                    w.frames.send_replace(Some(Arc::new(frame)));
                }
            }
            HostEvent::Window(HostMsg::WindowNew { id, title, app_id }) => {
                let entry = WindowEntry { title, app_id, frames: watch::channel(None).0, encoder: EncoderSlot::default() };
                if let Some(tx) = &hub.viewer {
                    announce(tx, id, &entry, false);
                }
                hub.windows.insert(id, entry);
            }
            HostEvent::Window(msg) => {
                match &msg {
                    HostMsg::WindowTitle { id, title } => {
                        if let Some(w) = hub.windows.get_mut(id) {
                            w.title.clone_from(title);
                        }
                    }
                    // Dropping the watch sender ends that window's stream task.
                    HostMsg::WindowClosed { id } => drop(hub.windows.remove(id)),
                    HostMsg::WindowNew { .. } => unreachable!("handled above"),
                    HostMsg::Caret { .. } => {}
                }
                if let Some(tx) = &hub.viewer {
                    let _ = tx.send(ViewerEvent::Msg(msg));
                }
            }
        }
    }
}

async fn serve(
    incoming: quinn::Incoming,
    server_config: quinn::ServerConfig,
    hub: Arc<Mutex<Hub>>,
    to_compositor: LoopSender<NetEvent>,
    config: Arc<Config>,
) -> Result<()> {
    // Start serving as soon as the viewer's Hello arrives, without waiting for
    // the handshake to finish. A viewer resuming an earlier TLS session sends
    // Hello as 0-RTT data, so its windows go out as 0.5-RTT data and arrive one
    // round trip sooner. That's safe to send early: only the holder of the
    // resumed session's keys can read it. (Spike: no device auth yet; with it,
    // the resumed session carries the earlier authentication.) A viewer that
    // validated its address before (a NEW_TOKEN from an earlier connection)
    // isn't held to QUIC's 3x anti-amplification limit meanwhile.
    let validated = incoming.remote_address_validated();
    let ip = incoming.remote_address().ip();
    let memory = hub.lock().unwrap().paths.get(&ip).copied();
    let connecting = match memory {
        Some(memory) => {
            let window = (memory.cwnd / 2).min(MAX_RESUMED_WINDOW);
            let window = (window > DEFAULT_INITIAL_WINDOW).then_some(window);
            let mut transport = spike_proto::transport_config_with_window(config.congestion, window);
            transport.initial_rtt(memory.rtt.max(MIN_RESUMED_RTT));
            let mut resumed = server_config;
            resumed.transport_config(Arc::new(transport));
            incoming.accept_with(Arc::new(resumed))?
        }
        None => incoming.accept()?,
    };
    let (conn, handshake) = connecting.into_0rtt().map_err(|_| anyhow::anyhow!("server 0-RTT"))?;
    let accepted = Instant::now();
    let (mut ctl_send, mut ctl_recv) = conn.accept_bi().await?;
    let hello = read_msg::<ViewerMsg>(&mut ctl_recv).await?;
    let early = !handshake_done(handshake);
    info!(remote = %conn.remote_address(), ?hello, early, validated, ?memory, after = ?accepted.elapsed(), "viewer attached");
    let initial_loss = memory.map_or(fec::INITIAL_LOSS, |m| m.loss);

    let (tx, mut rx) = mpsc::unbounded_channel();
    {
        let mut hub = hub.lock().unwrap();
        for (&id, entry) in &hub.windows {
            announce(&tx, id, entry, true);
        }
        // Replacing an older viewer drops its sender, which ends its session.
        hub.viewer = Some(tx.clone());
    }
    let _ = to_compositor.send(NetEvent::Attached);

    // Input arrives on the control stream and as fast-path datagrams; apply each event once, in order.
    let order = Mutex::new(Reorder::new(FIRST_INPUT_SEQ));
    let accept = |envelope: InputEnvelope| {
        for (seq, msg) in order.lock().unwrap().push(envelope.seq, envelope.msg) {
            let _ = to_compositor.send(NetEvent::Input { seq, msg });
        }
    };
    let reader = async {
        while let Some(envelope) = read_msg::<InputEnvelope>(&mut ctl_recv).await? {
            accept(envelope);
        }
        anyhow::Ok(())
    };
    let datagrams = async {
        while let Ok(datagram) = conn.read_datagram().await {
            match from_datagram::<InputEnvelope>(&datagram) {
                Ok(envelope) => accept(envelope),
                Err(e) => warn!("bad input datagram: {e:#}"),
            }
        }
        anyhow::Ok(())
    };
    // Frame acks and NACKs arrive on the viewer's feedback stream.
    let routes = FeedbackRoutes::default();
    let feedback = async {
        let mut recv = conn.accept_uni().await?;
        while let Some(msg) = read_msg::<Feedback>(&mut recv).await? {
            let (Feedback::Ack { window, .. } | Feedback::Nack { window, .. } | Feedback::Received { window, .. } | Feedback::Delivered { window, .. }) = msg;
            if let Some(route) = routes.lock().unwrap().get(&window) {
                let _ = route.send(msg);
            }
        }
        anyhow::Ok(())
    };
    let fast_path = config.fast_path.then(|| DatagramSender::new(conn.clone()));
    // Profiling: the congestion window over time, logged when it changes.
    if tracing::enabled!(tracing::Level::TRACE) {
        let conn = conn.clone();
        tokio::spawn(async move {
            let mut last = 0;
            while conn.close_reason().is_none() {
                let path = conn.stats().path;
                if path.cwnd != last {
                    last = path.cwnd;
                    tracing::trace!(cwnd = path.cwnd, rtt = ?path.rtt, sent = path.sent_packets, lost = path.lost_packets, "cwnd");
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        });
    }
    let writer = async {
        while let Some(event) = rx.recv().await {
            match event {
                ViewerEvent::Msg(msg) => write_msg(&mut ctl_send, &msg).await?,
                ViewerEvent::StreamWindow(id, slot, encoder) => {
                    let (conn, to_compositor) = (conn.clone(), to_compositor.clone());
                    let (fast_path, config) = (fast_path.clone(), config.clone());
                    let (route, feedback) = mpsc::unbounded_channel();
                    routes.lock().unwrap().insert(id, route);
                    tokio::spawn(async move {
                        if let Err(e) = stream_window(conn, id, slot, encoder, feedback, to_compositor, fast_path, initial_loss, &config).await {
                            warn!(window = id, "stream ended: {e:#}");
                        }
                    });
                }
            }
        }
        anyhow::Ok(())
    };
    let result = tokio::select! { r = reader => r, r = writer => r, r = datagrams => r, r = feedback => r };
    conn.close(0u32.into(), b"bye");

    let mut hub = hub.lock().unwrap();
    // The whole session's loss rate, unless it was too short to measure.
    let stats = conn.stats();
    let loss = if stats.path.sent_packets >= 300 {
        stats.path.lost_packets as f64 / stats.path.sent_packets as f64
    } else {
        initial_loss
    };
    hub.paths.insert(ip, PathMemory { rtt: conn.rtt(), loss, cwnd: stats.path.cwnd });
    tracing::debug!(sent = stats.path.sent_packets, lost = stats.path.lost_packets, congestion_events = stats.path.congestion_events, cwnd = stats.path.cwnd, "session path stats");
    if hub.viewer.as_ref().is_some_and(|current| current.same_channel(&tx)) {
        hub.viewer = None;
        let _ = to_compositor.send(NetEvent::Detached);
    }
    result
}

/// A frame sent but not yet acknowledged.
struct Sent {
    header: FrameHeader,
    /// Bytes put on the wire, FEC repair symbols included.
    bytes: usize,
    /// When it was encoded and ready to go (pacing may hold a stream frame
    /// back: that wait is part of how late it arrives).
    ready: Instant,
    /// When it was handed to the transport.
    at: Instant,
    /// Kept while the frame might still need a resend on the stream (sent as
    /// datagrams, not yet resent, not reported received).
    payload: Option<Bytes>,
    /// The viewer has it (waiting behind a missing earlier frame).
    received: bool,
    /// quinn's pacing rate when the frame was sent (1.25 × window / RTT),
    /// bytes per second: a train arriving that fast measured quinn, not the path.
    pacer_rate: u64,
}

impl Sent {
    async fn resend(&mut self, send: &mut quinn::SendStream, pacer: Option<&DatagramSender>) -> Result<()> {
        if let Some(payload) = self.payload.take() {
            write_paced(send, &self.header, payload, pacer).await?;
        }
        Ok(())
    }
}

/// Writes a frame to the stream through the pacer, in chunks of
/// [`STREAM_CHUNK`] bytes: quinn sends what it's given at its own pacing, so a
/// big frame written whole would arrive at a bandwidth-limited bottleneck in
/// one burst (a 383 KB lossless refresh overflowed a 50 ms queue at 20 Mbit/s).
async fn write_paced(send: &mut quinn::SendStream, header: &FrameHeader, payload: Bytes, pacer: Option<&DatagramSender>) -> Result<()> {
    let Some(pacer) = pacer.filter(|p| p.rate().is_some()) else { return write_frame(send, header, payload).await };
    write_msg(send, header).await?;
    let mut at = 0;
    while at < payload.len() {
        let chunk = payload.slice(at..(at + STREAM_CHUNK).min(payload.len()));
        at += chunk.len();
        let wait = pacer.reserve(chunk.len());
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
        send.write_chunk(chunk).await?;
    }
    Ok(())
}

const STREAM_CHUNK: usize = 16 << 10;

/// Encodes and sends one window's frames. Each task borrows the window's
/// encoder and restarts it, so every new viewer starts from a keyframe. Taking a frame
/// releases the app's frame callbacks, so the network paces the app.
///
/// With the fast path, frames up to [`fec::MAX_FEC_FRAME`] go out only as
/// FEC-coded datagrams: source symbols at once, repair symbols a few
/// milliseconds later. A frame the viewer can't rebuild is resent on the
/// reliable stream when the viewer NACKs it, or after two round trips without
/// an ack (in case every symbol was lost). Bigger frames, and every frame
/// without the fast path, go on the reliable stream.
///
/// With backpressure, a new frame is only taken while the bytes of
/// unacknowledged frames fit in the congestion window. Otherwise sends return
/// as soon as quinn has buffered the data, and on a slow link frames queue
/// without bound.
#[allow(clippy::too_many_arguments)] // spike: one call site
async fn stream_window(
    conn: quinn::Connection,
    id: WindowId,
    mut slot: FrameSlot,
    encoder_slot: EncoderSlot,
    mut feedback: mpsc::UnboundedReceiver<Feedback>,
    to_compositor: LoopSender<NetEvent>,
    fast_path: Option<DatagramSender>,
    initial_loss: f64,
    config: &Config,
) -> Result<()> {
    let mut send = conn.open_uni().await?;
    let mut encoder = EncoderLease::take(encoder_slot, config)?;
    let mut seq = 0;
    let mut unacked: VecDeque<Sent> = VecDeque::new();
    let (mut nack_resends, mut timeout_resends) = (0u64, 0u64);
    let mut loss = fec::LossEstimate::starting_at(initial_loss);
    // Off while measured loss says the path is congested (see fec::MAX_FEC_LOSS).
    let mut use_fec = true;
    // The previous frame's repair count, if it went out as datagrams.
    let mut prev_r = fec::NO_PREV;
    let mut last_log = Instant::now();
    let mut min_rtt = Duration::MAX;
    let mut lateness = Lateness::default();
    loop {
        let stats = conn.stats();
        min_rtt = min_rtt.min(stats.path.rtt);
        let loss_rate = loss.update(&stats);
        if use_fec && loss_rate > fec::MAX_FEC_LOSS || !use_fec && loss_rate < fec::RESUME_FEC_LOSS {
            use_fec = !use_fec;
            info!(window = id, loss_rate, use_fec, "FEC {}", if use_fec { "resumed" } else { "paused: path looks congested" });
        }
        if last_log.elapsed() >= Duration::from_secs(1) {
            last_log = Instant::now();
            tracing::debug!(window = id, loss_rate, cwnd = stats.path.cwnd, rtt = ?stats.path.rtt, lost = stats.path.lost_packets, sent = stats.path.sent_packets, unacked = unacked.len(), "path");
        }
        let in_flight: usize = unacked.iter().filter(|s| !s.received).map(|s| s.bytes).sum();
        // Within the congestion window, and within what the path's measured
        // delivery rate can carry in a round trip (quinn's BBR window can grow
        // far past that on a bandwidth-limited path; finding 62).
        let rate_cap = fast_path.as_ref().and_then(|f| f.inflight_cap(min_rtt));
        let limit = rate_cap.map_or(stats.path.cwnd, |cap| cap.min(stats.path.cwnd));
        let room = !config.backpressure || unacked.is_empty() || in_flight as u64 <= limit;
        let timeout = conn.rtt() * 2 + Duration::from_millis(50);
        let next_timeout = unacked.iter().filter(|s| s.payload.is_some()).map(|s| s.at + timeout).min();
        // A refresh band waits for the pacer to empty, so a new frame never
        // queues behind more than one band.
        let refresh_at = encoder.refresh_at().map(|at| fast_path.as_ref().map_or(at, |f| at.max(f.idle_at().into_std())));
        // A new frame goes before a refresh of the old one.
        let next = tokio::select! {
            biased;
            msg = feedback.recv() => { match msg {
                None => break,
                Some(Feedback::Ack { seq: acked, .. }) => {
                    while let Some(sent) = unacked.pop_front_if(|s| s.header.seq <= acked) {
                        if sent.header.seq == acked {
                            lateness.on_ack(sent.ready.elapsed().saturating_sub(min_rtt));
                        }
                    }
                }
                Some(Feedback::Received { seq: got, .. }) => {
                    if let Some(sent) = unacked.iter_mut().find(|s| s.header.seq == got) {
                        sent.received = true;
                        sent.payload = None;
                    }
                }
                Some(Feedback::Delivered { seq: got, datagrams, bytes, span_us, .. }) => {
                    let pacer = unacked.iter().find(|s| s.header.seq == got).map(|s| s.pacer_rate);
                    if let (Some(fast_path), Some(pacer)) = (&fast_path, pacer) {
                        fast_path.on_train(datagrams, bytes.into(), Duration::from_micros(span_us.into()), pacer);
                    }
                }
                Some(Feedback::Nack { seq: lost, .. }) => {
                    let unacked_len = unacked.len();
                    if let Some(sent) = unacked.iter_mut().find(|s| s.header.seq == lost && s.payload.is_some()) {
                        tracing::debug!(window = id, seq = lost, age = ?sent.at.elapsed(), unacked = unacked_len, "NACK: resending");
                        sent.resend(&mut send, fast_path.as_ref()).await?;
                        nack_resends += 1;
                    }
                }
            } None }
            _ = tokio::time::sleep_until(next_timeout.unwrap_or_else(Instant::now).into()), if next_timeout.is_some() => {
                let now = Instant::now();
                for sent in unacked.iter_mut().filter(|s| s.payload.is_some() && s.at + timeout <= now) {
                    sent.resend(&mut send, fast_path.as_ref()).await?;
                    timeout_resends += 1;
                }
                None
            }
            changed = slot.changed(), if room => {
                if changed.is_err() {
                    break;
                }
                let Some(raw) = slot.borrow_and_update().clone() else { continue };
                let _ = to_compositor.send(NetEvent::FrameTaken(id));
                let started = Instant::now();
                let rate = fast_path.as_ref().and_then(|f| f.rate());
                // What's in flight beyond what the path itself holds is queued.
                let queued = rate.map_or(0, |r| (in_flight as u64).saturating_sub((r as f64 * min_rtt.as_secs_f64()) as u64));
                let path = PathNow { rate, queued, late: lateness.late() };
                let (codec, payload) = tokio::task::block_in_place(|| encoder.encode(id, &raw, &path, started))?;
                Some((raw, codec, payload, started))
            }
            _ = tokio::time::sleep_until(refresh_at.unwrap_or_else(Instant::now).into()), if room && refresh_at.is_some() => {
                let started = Instant::now();
                let rate = fast_path.as_ref().and_then(|f| f.rate());
                tokio::task::block_in_place(|| encoder.refresh(id, rate, started))?.map(|(raw, codec, payload)| (raw, codec, payload, started))
            }
        };
        let Some((raw, codec, payload, started)) = next else { continue };
        let ready = Instant::now();
        let header = FrameHeader {
            window: id,
            seq,
            width: raw.width,
            height: raw.height,
            codec,
            encode_us: started.elapsed().as_micros() as u32,
            input_seq: raw.input_seq,
            payload_len: payload.len() as u32,
        };
        seq += 1;
        let max_datagram = fast_path.as_ref().and_then(|f| f.max_size());
        let pacer_rate = (1.25 * stats.path.cwnd as f64 / stats.path.rtt.as_secs_f64().max(1e-3)) as u64;
        let sent = match (&fast_path, max_datagram) {
            (Some(fast_path), Some(max)) if use_fec && payload.len() <= fec::MAX_FEC_FRAME => {
                // Losing a keyframe costs the most: protect it ten times harder.
                let target = if codec.is_key() { config.fec_target / 10.0 } else { config.fec_target };
                let (sources, repairs) = fec::encode(&header, &payload, max, loss_rate, target, prev_r)?;
                prev_r = repairs.len() as u16;
                let bytes = sources.iter().chain(&repairs).map(Bytes::len).sum();
                sources.into_iter().for_each(|d| fast_path.send_paced(d, Duration::ZERO));
                repairs.into_iter().for_each(|d| fast_path.send_paced(d, spike_proto::DUPLICATE_DELAY));
                Sent { header, bytes, ready, at: Instant::now(), payload: Some(payload.into()), received: false, pacer_rate }
            }
            _ => {
                prev_r = fec::NO_PREV;
                let bytes = payload.len();
                write_paced(&mut send, &header, payload.into(), fast_path.as_ref()).await?;
                Sent { header, bytes, ready, at: Instant::now(), payload: None, received: false, pacer_rate }
            }
        };
        tracing::debug!(window = id, seq = sent.header.seq, input_seq = sent.header.input_seq, bytes = sent.bytes, codec = ?sent.header.codec, encode_us = sent.header.encode_us, fec = sent.payload.is_some(), in_flight, cwnd = stats.path.cwnd, rate_cap, rate = fast_path.as_ref().and_then(|f| f.rate()), rtt = ?stats.path.rtt, "frame sent");
        unacked.push_back(sent);
    }
    info!(window = id, frames = seq, nack_resends, timeout_resends, loss_rate = loss.update(&conn.stats()), "window stream ended");
    let _ = send.finish();
    Ok(())
}

/// Whether the handshake has finished (without waiting for it).
fn handshake_done(handshake: quinn::ZeroRttAccepted) -> bool {
    let waker = std::task::Waker::noop();
    std::pin::pin!(handshake).poll(&mut std::task::Context::from_waker(waker)).is_ready()
}

/// A window's encoder, borrowed from its slot for one viewer session and
/// returned when the session's stream ends, however it ends.
struct EncoderLease {
    encoder: Option<WindowEncoder>,
    slot: EncoderSlot,
}

impl EncoderLease {
    /// Takes the window's encoder, or makes one if it has none (first viewer,
    /// or another session still holds it). Either way the next frame is a keyframe.
    fn take(slot: EncoderSlot, config: &Config) -> Result<Self> {
        let encoder = match slot.lock().unwrap().take() {
            Some(mut encoder) => {
                encoder.restart();
                encoder
            }
            None => WindowEncoder::new(config)?,
        };
        Ok(Self { encoder: Some(encoder), slot })
    }
}

impl std::ops::Deref for EncoderLease {
    type Target = WindowEncoder;
    fn deref(&self) -> &WindowEncoder {
        self.encoder.as_ref().expect("encoder present until drop")
    }
}

impl std::ops::DerefMut for EncoderLease {
    fn deref_mut(&mut self) -> &mut WindowEncoder {
        self.encoder.as_mut().expect("encoder present until drop")
    }
}

impl Drop for EncoderLease {
    fn drop(&mut self) {
        *self.slot.lock().unwrap() = self.encoder.take();
    }
}

/// One window's encoder: lossless, H.264, or both with the choice made per
/// frame (`auto`, see `spike_proto::lossy`). [`WindowEncoder::restart`] makes
/// the next frame a keyframe.
struct WindowEncoder {
    zstd: Option<ZstdState>,
    h264: Option<H264State>,
    /// With both: whether the window is lossy, and how its lossless refresh is going.
    policy: CodecPolicy,
    bands: RefreshBands,
}

impl WindowEncoder {
    fn new(config: &Config) -> Result<Self> {
        let zstd = || -> Result<ZstdState> { Ok(ZstdState { encoder: Encoder::new(config.zstd_level)?, prev: None }) };
        let h264 = || H264State::new(EncoderOptions { qp: config.h264_qp, device: None });
        let (zstd, h264) = match config.codec {
            VideoCodec::Auto => (Some(zstd()?), Some(h264())),
            VideoCodec::Zstd => (Some(zstd()?), None),
            VideoCodec::H264 => (None, Some(h264())),
        };
        Ok(Self { zstd, h264, policy: CodecPolicy::default(), bands: RefreshBands::default() })
    }

    fn restart(&mut self) {
        if let Some(zstd) = &mut self.zstd {
            zstd.prev = None;
        }
        if let Some(h264) = &mut self.h264 {
            h264.force_key = true;
            h264.motion.reset();
        }
        self.policy.sent_lossless();
    }

    /// Encodes `raw` for the path as it is now. With both codecs, a lossless
    /// window tries lossless first and goes lossy, from a keyframe, if that
    /// frame is too big for the path; a lossy window stays lossy until its refresh.
    fn encode(&mut self, id: WindowId, raw: &Arc<RawFrame>, path: &PathNow, now: Instant) -> Result<(Codec, Vec<u8>)> {
        if let Some(zstd) = &mut self.zstd
            && !self.policy.lossy()
        {
            let (codec, payload) = zstd.encode(id, raw)?;
            let Some(h264) = &mut self.h264 else {
                zstd.prev = Some(raw.clone());
                return Ok((codec, payload));
            };
            if CodecPolicy::lossless_fits(payload.len(), path) {
                zstd.prev = Some(raw.clone());
                h264.motion.remember(&raw.pixels, zstd.encoder.row_hashes());
                return Ok((codec, payload));
            }
            zstd.encoder.undo();
            // The viewer's H.264 picture is stale (or absent): start afresh.
            h264.force_key = true;
            info!(window = id, lossless_bytes = payload.len(), queued = path.queued, rate = path.rate, "lossy: frame too big for the path");
        }
        let h264 = self.h264.as_mut().expect("a window encoder has at least one codec");
        let out = h264.encode(id, raw, path.rate)?;
        if self.zstd.is_some() {
            self.policy.sent_lossy(now);
        }
        Ok(out)
    }

    /// When the next band of a lossy window's lossless refresh is due.
    fn refresh_at(&self) -> Option<Instant> {
        self.policy.refresh_at()
    }

    /// The next band of the last lossy frame's lossless refresh, sized for a
    /// path delivering `rate`: a delta against the last lossless frame, which
    /// the viewer still holds, whose rows outside the band the viewer doesn't
    /// show yet (`spike_proto::lossy::RefreshPlan`).
    fn refresh(&mut self, id: WindowId, rate: Option<u64>, now: Instant) -> Result<Option<(Arc<RawFrame>, Codec, Vec<u8>)>> {
        let (Some(zstd), Some(h264)) = (&mut self.zstd, &mut self.h264) else { return Ok(None) };
        let Some(target) = h264.last.clone().filter(|t| !t.pixels.is_empty()) else {
            self.policy.sent_lossless();
            return Ok(None);
        };
        let (width, height) = (target.width, target.height as usize);
        let prev = zstd.prev.clone().filter(|p| (p.width, p.height) == (target.width, target.height) && zstd.encoder.row_hashes().len() == height);
        let Some(prev) = prev else {
            // The viewer has no lossless frame of this size: send it whole.
            let (codec, payload) = zstd.encode(id, &target)?;
            zstd.prev = Some(target.clone());
            self.policy.sent_lossless();
            info!(window = id, bytes = payload.len(), "lossless refresh (whole)");
            return Ok(Some((target, codec, payload)));
        };
        let computed;
        let target_hashes = match h264.motion.hashes() {
            h if h.len() == height => h,
            _ => {
                computed = (0..height).map(|y| row_hash(target.pixels.row(y))).collect::<Vec<_>>();
                &computed
            }
        };
        let plan = RefreshPlan::new(target_hashes, zstd.encoder.row_hashes());
        let start = self.policy.refreshed();
        let end = self.bands.end(start, &plan.coded, width, rate);
        let coded = plan.coded[start..end].iter().filter(|&&c| c).count();
        let band = plan.compose(&prev.pixels, &target.pixels, start..end);
        let payload = zstd.encoder.encode_delta(&band, &prev.pixels)?;
        self.bands.update(coded, width, payload.len());
        self.policy.sent_band(end, height, now);
        // The last band's frame is the target: keep the target itself, whose
        // rows the next frames share.
        let done = end >= height;
        zstd.prev = Some(if done { target.clone() } else { Arc::new(RawFrame { pixels: band, gpu: None, ..*target }) });
        tracing::debug!(window = id, start, end, coded, bytes = payload.len(), "lossless refresh band");
        if done {
            info!(window = id, "lossless refresh done");
        }
        Ok(Some((target, Codec::ZstdRefresh { first: start as u32, last: end as u32 - 1 }, payload)))
    }
}

/// The lossless codec, and the frame its next delta is against.
struct ZstdState {
    encoder: Encoder,
    prev: Option<Arc<RawFrame>>,
}

impl ZstdState {
    /// Encodes against `prev`; the caller sets `prev` to `raw` if it sends the
    /// result, or undoes the encoder if it doesn't.
    fn encode(&mut self, id: WindowId, raw: &Arc<RawFrame>) -> Result<(Codec, Vec<u8>)> {
        let encoder = &mut self.encoder;
        encoder.profile = tracing::enabled!(tracing::Level::TRACE);
        let out = encoder.encode(&raw.pixels, self.prev.as_ref().map(|p| &p.pixels));
        let s = &encoder.stats;
        tracing::trace!(
            window = id, hash = ?s.hash, detect = ?s.detect, xor = ?s.xor, compress = ?s.compress, key = ?s.key,
            changed_rows = s.changed_rows, runs = ?s.changed_runs, span = ?s.changed_span, cols = ?s.changed_cols,
            codec = ?out.as_ref().map(|o| o.0).ok(), bytes = out.as_ref().map_or(0, |o| o.1.len()), "encode stages"
        );
        out
    }
}

/// VA-API H.264 with per-frame rate control. Frames on the CPU are laid out
/// by a ring that follows the window's scroll (`spike_proto::lossy::Ring`).
struct H264State {
    options: EncoderOptions,
    /// Made on the first frame and remade whenever the window size changes.
    encoder: Option<H264Encoder>,
    force_key: bool,
    /// The encoder takes GPU frames (made for the pool of the frames it gets).
    gpu: bool,
    motion: Motion,
    ring: Ring,
    rate: RateControl,
    picture: Vec<u8>,
    /// The last frame encoded, for the lossless refresh.
    last: Option<Arc<RawFrame>>,
}

impl H264State {
    fn new(options: EncoderOptions) -> Self {
        Self {
            options,
            encoder: None,
            force_key: false,
            gpu: false,
            motion: Motion::default(),
            ring: Ring::default(),
            rate: RateControl::default(),
            picture: Vec::new(),
            last: None,
        }
    }

    fn encode(&mut self, id: WindowId, raw: &Arc<RawFrame>, rate: Option<u64>) -> Result<(Codec, Vec<u8>)> {
        let size = (raw.width, raw.height);
        let wants_gpu = raw.gpu.is_some();
        let fresh = !matches!(&self.encoder, Some(e) if e.size() == size && self.gpu == wants_gpu);
        if fresh {
            let e = match &raw.gpu {
                Some(frame) => H264Encoder::new_gpu(raw.width, raw.height, &self.options, frame)?,
                None => H264Encoder::new(raw.width, raw.height, &self.options)?,
            };
            info!(window = id, width = raw.width, height = raw.height, gpu = wants_gpu, setup = ?e.setup, "H.264 encoder");
            self.encoder = Some(e);
            self.gpu = wants_gpu;
            self.ring = Ring::default();
        }
        // GPU frames never reach the CPU, so they aren't tracked or rotated.
        let t0 = Instant::now();
        let moved = (!wants_gpu).then(|| self.motion.track(&raw.pixels));
        let track = t0.elapsed();
        let force = std::mem::take(&mut self.force_key);
        let key = fresh || force;
        if let Some(zone) = moved.and_then(|m| m.span) {
            self.ring.follow(&zone, raw.height, key);
        }
        let width = u64::from(raw.width);
        let pixels = match moved {
            Some(m) if !key => m.changed_rows as u64 * width,
            _ => width * u64::from(raw.height),
        };
        let offset = self.rate.offset(key, pixels, rate);
        let encoder = self.encoder.as_mut().expect("made above");
        encoder.qp_offset = offset;
        let (key, au) = match &raw.gpu {
            Some(frame) => encoder.encode_gpu(frame, force)?,
            None => {
                let t = Instant::now();
                self.ring.pack(&raw.pixels, &mut self.picture);
                let pack = t.elapsed();
                let out = encoder.encode(&self.picture, force)?;
                tracing::trace!(window = id, ?track, ?pack, convert = ?encoder.last.convert, upload = ?encoder.last.upload, encode = ?encoder.last.encode, "H.264 stages");
                out
            }
        };
        self.rate.update(key, pixels, offset, au.len());
        self.last = Some(raw.clone());
        tracing::debug!(window = id, key, offset, bytes = au.len(), changed_rows = moved.map(|m| m.changed_rows), ring = ?self.ring, "H.264 frame");
        let ring = self.ring;
        Ok((if key { Codec::H264Key { ring } } else { Codec::H264Delta { scroll: moved.map(|m| m.scroll()), ring } }, au))
    }
}

/// The endpoint, and its server config (per-connection variants keep its TLS
/// config, so session tickets stay valid).
fn make_endpoint(listen: SocketAddr, cert_path: &Path, congestion: Congestion) -> Result<(quinn::Endpoint, quinn::ServerConfig)> {
    // Spike only: a fresh self-signed cert per run, pinned by the viewer. No device auth.
    let certified = rcgen::generate_simple_self_signed(vec![SERVER_NAME.to_string()])?;
    let cert_der: CertificateDer<'static> = certified.cert.der().clone();
    let key_der = PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der());
    if let Some(dir) = cert_path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(cert_path, &cert_der).with_context(|| format!("writing {}", cert_path.display()))?;

    let mut server = quinn::ServerConfig::with_single_cert(vec![cert_der], key_der.into())?;
    server.transport_config(Arc::new(spike_proto::transport_config(congestion)));
    Ok((spike_proto::endpoint(listen, Some(server.clone()))?, server))
}
