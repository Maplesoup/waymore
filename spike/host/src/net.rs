//! QUIC side of the host: one viewer at a time, a control stream plus one
//! unidirectional stream per window. Runs on its own tokio runtime thread.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};

use anyhow::{Context, Result};
use quinn::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use smithay::reexports::calloop::channel::Sender as LoopSender;
use spike_proto::{
    Codec, Congestion, DatagramSender, Encoder, FIRST_INPUT_SEQ, FrameAck, FrameHeader, HostMsg, InputEnvelope, Reorder, SERVER_NAME, ViewerMsg,
    WindowId, from_datagram, read_msg, to_datagram, write_frame, write_msg,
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
    pub bgrx: Vec<u8>,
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

struct WindowEntry {
    title: String,
    app_id: String,
    /// Latest frame only: a slow link skips stale frames instead of queueing them.
    frames: watch::Sender<Option<Arc<RawFrame>>>,
}

enum ViewerEvent {
    Msg(HostMsg),
    StreamWindow(WindowId, FrameSlot),
}

#[derive(Default)]
struct Hub {
    windows: BTreeMap<WindowId, WindowEntry>,
    viewer: Option<mpsc::UnboundedSender<ViewerEvent>>,
}

/// Tells a viewer about a window and starts streaming it. `fresh` marks the
/// current frame unseen, so a reattaching viewer gets a picture immediately.
fn announce(tx: &mpsc::UnboundedSender<ViewerEvent>, id: WindowId, entry: &WindowEntry, fresh: bool) {
    let _ = tx.send(ViewerEvent::Msg(HostMsg::WindowNew { id, title: entry.title.clone(), app_id: entry.app_id.clone() }));
    let mut slot = entry.frames.subscribe();
    if fresh {
        slot.mark_changed();
    }
    let _ = tx.send(ViewerEvent::StreamWindow(id, slot));
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum VideoCodec {
    /// Lossless: zstd keyframes and zstd of XOR deltas (CPU).
    Zstd,
    /// Lossy H.264 through VA-API (GPU), constant QP.
    H264,
}

pub struct Config {
    pub listen: SocketAddr,
    pub cert_path: PathBuf,
    pub codec: VideoCodec,
    pub zstd_level: i32,
    pub h264_qp: u32,
    /// Also send small frames as duplicated datagrams.
    pub fast_path: bool,
    pub congestion: Congestion,
    /// Keep unacknowledged frames within the congestion window (skip frames
    /// at the source rather than queue them in the transport).
    pub backpressure: bool,
}

/// Highest decoded seq per window, from the viewer's frame acks.
type AckSlots = Arc<Mutex<HashMap<WindowId, watch::Sender<Option<u64>>>>>;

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
    let endpoint = make_endpoint(config.listen, &config.cert_path, config.congestion)?;
    info!(listen = %config.listen, cert = %config.cert_path.display(), codec = ?config.codec, fast_path = config.fast_path, congestion = ?config.congestion, backpressure = config.backpressure, "waiting for a viewer");
    let config = Arc::new(config);
    let hub = Arc::new(Mutex::new(Hub::default()));
    tokio::spawn(dispatch(hub.clone(), events));

    while let Some(incoming) = endpoint.accept().await {
        let (hub, to_compositor, config) = (hub.clone(), to_compositor.clone(), config.clone());
        tokio::spawn(async move {
            match serve(incoming, hub, to_compositor, config).await {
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
                let entry = WindowEntry { title, app_id, frames: watch::channel(None).0 };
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
    hub: Arc<Mutex<Hub>>,
    to_compositor: LoopSender<NetEvent>,
    config: Arc<Config>,
) -> Result<()> {
    let conn = incoming.await?;
    let (mut ctl_send, mut ctl_recv) = conn.accept_bi().await?;
    let hello = read_msg::<ViewerMsg>(&mut ctl_recv).await?;
    info!(remote = %conn.remote_address(), ?hello, "viewer attached");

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
    // Frame acks arrive on the viewer's feedback stream.
    let acks: AckSlots = AckSlots::default();
    let feedback = async {
        let mut recv = conn.accept_uni().await?;
        while let Some(ack) = read_msg::<FrameAck>(&mut recv).await? {
            if let Some(slot) = acks.lock().unwrap().get(&ack.window) {
                slot.send_replace(Some(ack.seq));
            }
        }
        anyhow::Ok(())
    };
    let fast_path = config.fast_path.then(|| DatagramSender::new(conn.clone()));
    let writer = async {
        while let Some(event) = rx.recv().await {
            match event {
                ViewerEvent::Msg(msg) => write_msg(&mut ctl_send, &msg).await?,
                ViewerEvent::StreamWindow(id, slot) => {
                    let (conn, to_compositor) = (conn.clone(), to_compositor.clone());
                    let (fast_path, config) = (fast_path.clone(), config.clone());
                    let (ack_tx, ack_rx) = watch::channel(None);
                    acks.lock().unwrap().insert(id, ack_tx);
                    tokio::spawn(async move {
                        let acks = config.backpressure.then_some(ack_rx);
                        if let Err(e) = stream_window(conn, id, slot, acks, to_compositor, fast_path, &config).await {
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
    if hub.viewer.as_ref().is_some_and(|current| current.same_channel(&tx)) {
        hub.viewer = None;
        let _ = to_compositor.send(NetEvent::Detached);
    }
    result
}

/// Encodes and sends one window's frames. Each task owns its encoder and
/// previous frame, so every new viewer starts from a keyframe. Taking a frame
/// releases the app's frame callbacks, so the network paces the app.
///
/// Every frame goes on the reliable stream. Frames small enough for a datagram
/// (typically typing and cursor updates) are also sent twice as datagrams, so a
/// single lost packet doesn't cost a retransmission round trip.
///
/// With `acks`, a new frame is only taken while the bytes of unacknowledged
/// frames fit in the congestion window. Otherwise writes return as soon as
/// quinn has buffered the data, and on a slow link frames queue without bound.
async fn stream_window(
    conn: quinn::Connection,
    id: WindowId,
    mut slot: FrameSlot,
    mut acks: Option<watch::Receiver<Option<u64>>>,
    to_compositor: LoopSender<NetEvent>,
    fast_path: Option<DatagramSender>,
    config: &Config,
) -> Result<()> {
    let mut send = conn.open_uni().await?;
    let mut encoder = WindowEncoder::new(config)?;
    let mut seq = 0;
    // (seq, bytes) of frames sent but not yet acknowledged, oldest first.
    let mut unacked: VecDeque<(u64, usize)> = VecDeque::new();
    loop {
        if let Some(acks) = &mut acks {
            loop {
                if let Some(acked) = *acks.borrow_and_update() {
                    while unacked.front().is_some_and(|&(s, _)| s <= acked) {
                        unacked.pop_front();
                    }
                }
                let in_flight: usize = unacked.iter().map(|&(_, n)| n).sum();
                if unacked.is_empty() || in_flight as u64 <= conn.stats().path.cwnd {
                    break;
                }
                acks.changed().await?;
            }
        }
        if slot.changed().await.is_err() {
            break;
        }
        let Some(raw) = slot.borrow_and_update().clone() else { continue };
        let _ = to_compositor.send(NetEvent::FrameTaken(id));
        let started = Instant::now();
        let (codec, payload) = tokio::task::block_in_place(|| encoder.encode(id, &raw))?;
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
        if let Some(fast_path) = &fast_path {
            let datagram = to_datagram(&(&header, payload.as_slice()))?;
            if fast_path.fits(&datagram) {
                fast_path.send_twice(datagram);
            }
        }
        let bytes = payload.len();
        write_frame(&mut send, &header, payload.into()).await?;
        unacked.push_back((seq, bytes));
        seq += 1;
    }
    let _ = send.finish();
    Ok(())
}

/// One window's encoder for one viewer, so every stream starts with a keyframe.
enum WindowEncoder {
    Zstd { encoder: Encoder, prev: Option<Arc<RawFrame>> },
    /// Made on the first frame and remade whenever the window size changes.
    H264 { options: EncoderOptions, encoder: Option<H264Encoder> },
}

impl WindowEncoder {
    fn new(config: &Config) -> Result<Self> {
        Ok(match config.codec {
            VideoCodec::Zstd => Self::Zstd { encoder: Encoder::new(config.zstd_level)?, prev: None },
            VideoCodec::H264 => {
                Self::H264 { options: EncoderOptions { qp: config.h264_qp, device: None }, encoder: None }
            }
        })
    }

    fn encode(&mut self, id: WindowId, raw: &Arc<RawFrame>) -> Result<(Codec, Vec<u8>)> {
        match self {
            Self::Zstd { encoder, prev } => {
                let out = encoder.encode(&raw.bgrx, prev.as_ref().map(|p| p.bgrx.as_slice()), raw.width);
                *prev = Some(raw.clone());
                out
            }
            Self::H264 { options, encoder } => {
                let size = (raw.width, raw.height);
                let encoder = match encoder {
                    Some(e) if e.size() == size => e,
                    _ => {
                        let e = encoder.insert(H264Encoder::new(raw.width, raw.height, options)?);
                        info!(window = id, width = raw.width, height = raw.height, setup = ?e.setup, "H.264 encoder");
                        e
                    }
                };
                let (key, au) = encoder.encode(&raw.bgrx, false)?;
                Ok((if key { Codec::H264Key } else { Codec::H264Delta }, au))
            }
        }
    }
}

fn make_endpoint(listen: SocketAddr, cert_path: &Path, congestion: Congestion) -> Result<quinn::Endpoint> {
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
    Ok(quinn::Endpoint::server(server, listen)?)
}
