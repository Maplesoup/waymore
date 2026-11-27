//! Viewer network side: connects, decodes window streams, and measures.
//! Runs on a tokio runtime; hands decoded frames to the UI (if any) via a proxy.
//!
//! Both directions use a reliable stream plus an optional fast path of
//! duplicated datagrams; receivers apply each item once, in sequence order.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow};
use quinn::rustls::{RootCertStore, pki_types::CertificateDer};
use bytes::Bytes;
use spike_proto::{
    Codec, Congestion, DatagramSender, Decoder, FIRST_INPUT_SEQ, FrameAck, FrameHeader, HostMsg, InputEnvelope, Reorder, SERVER_NAME, ViewerMsg,
    WindowId, from_datagram, read_frame, read_msg, to_datagram, write_msg,
};
use spike_video::H264Decoder;
use tokio::sync::{Notify, mpsc};
use tracing::{info, warn};
use winit::event_loop::EventLoopProxy;

/// Events delivered to the windowed UI.
pub enum UiEvent {
    Host(HostMsg),
    /// Decoded, tightly packed BGRX.
    Frame { id: WindowId, width: u32, height: u32, bgrx: Vec<u8> },
    Disconnected(String),
}

/// Queues input for the host, numbering each event as it is queued. The UI and
/// the probe share one; if their sends race, the host's reorder buffer sorts it out.
#[derive(Clone)]
pub struct InputSender {
    tx: mpsc::UnboundedSender<InputEnvelope>,
    next_seq: Arc<AtomicU64>,
}

impl InputSender {
    pub fn new() -> (Self, mpsc::UnboundedReceiver<InputEnvelope>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self { tx, next_seq: Arc::new(AtomicU64::new(FIRST_INPUT_SEQ)) }, rx)
    }

    /// Queues an event and returns its sequence number.
    pub fn send(&self, msg: ViewerMsg) -> u64 {
        let seq = self.next_seq.fetch_add(1, Relaxed);
        let _ = self.tx.send(InputEnvelope { seq, msg });
        seq
    }
}

pub struct Options {
    pub connect: SocketAddr,
    pub cert: PathBuf,
    pub probe: Option<u32>,
    pub probe_interval: Duration,
    pub dump: Option<PathBuf>,
    pub stats_interval: Duration,
    /// Also send input as duplicated datagrams.
    pub fast_path: bool,
    pub congestion: Congestion,
    pub ui: Option<EventLoopProxy<UiEvent>>,
}

#[derive(Default)]
struct Stats {
    frames: AtomicU64,
    bytes: AtomicU64,
    encode_us: AtomicU64,
    decode_us: AtomicU64,
    /// Frames first delivered by a datagram rather than the stream.
    fast_frames: AtomicU64,
    /// When the last frame was decoded, and the gaps between decoded frames this interval.
    gaps: Mutex<(Option<Instant>, Vec<Duration>)>,
}

/// Scripted keypresses still waiting for their frame (by input seq), and the
/// latencies measured so far. Any number can be in flight, so slow recoveries
/// are always timed, whatever the gap between presses.
#[derive(Default)]
struct Probe {
    pending: BTreeMap<u64, (WindowId, Instant)>,
    samples: Vec<Duration>,
}

/// A frame from either path, before ordering.
struct IncomingFrame {
    header: FrameHeader,
    payload: Bytes,
    fast: bool,
}

struct Shared {
    stats: Stats,
    probe: Mutex<Probe>,
    windows: Mutex<BTreeSet<WindowId>>,
    /// Per-window frame queues, fed by that window's stream and by datagrams.
    frame_queues: Mutex<HashMap<WindowId, mpsc::UnboundedSender<IncomingFrame>>>,
    /// Signalled on every decoded frame.
    frame_ready: Notify,
    /// Frame acks for the host, written to the feedback stream.
    acks: mpsc::UnboundedSender<FrameAck>,
    dump: Option<PathBuf>,
    ui: Option<EventLoopProxy<UiEvent>>,
}

pub async fn run(opts: Options, input: InputSender, mut queued: mpsc::UnboundedReceiver<InputEnvelope>) -> Result<()> {
    let (endpoint, conn) = connect(opts.connect, &opts.cert, opts.congestion).await?;
    info!(remote = %conn.remote_address(), rtt = ?conn.rtt(), fast_path = opts.fast_path, "connected");
    let (mut ctl_send, mut ctl_recv) = conn.open_bi().await?;
    write_msg(&mut ctl_send, &ViewerMsg::Hello { name: "spike-viewer".into() }).await?;

    if let Some(dir) = &opts.dump {
        std::fs::create_dir_all(dir)?;
    }
    let (acks, mut ack_rx) = mpsc::unbounded_channel::<FrameAck>();
    let mut feedback_send = conn.open_uni().await?;
    let feedback = tokio::spawn(async move {
        while let Some(ack) = ack_rx.recv().await {
            write_msg(&mut feedback_send, &ack).await?;
        }
        anyhow::Ok(())
    });
    let shared = Arc::new(Shared {
        stats: Stats::default(),
        probe: Mutex::default(),
        windows: Mutex::default(),
        frame_queues: Mutex::default(),
        frame_ready: Notify::new(),
        acks,
        dump: opts.dump,
        ui: opts.ui,
    });

    // Every input event goes on the control stream; on the fast path also twice as a datagram.
    let writer = {
        let fast_path = opts.fast_path.then(|| DatagramSender::new(conn.clone()));
        tokio::spawn(async move {
            while let Some(envelope) = queued.recv().await {
                if let Some(fast_path) = &fast_path {
                    fast_path.send_twice(to_datagram(&envelope)?);
                }
                write_msg(&mut ctl_send, &envelope).await?;
            }
            anyhow::Ok(())
        })
    };

    let control = {
        let shared = shared.clone();
        tokio::spawn(async move {
            while let Some(msg) = read_msg::<HostMsg>(&mut ctl_recv).await? {
                match &msg {
                    HostMsg::WindowNew { id, title, app_id } => {
                        info!(id, %title, %app_id, "window");
                        shared.windows.lock().unwrap().insert(*id);
                    }
                    HostMsg::WindowClosed { id } => {
                        info!(id, "window closed");
                        shared.windows.lock().unwrap().remove(id);
                    }
                    HostMsg::WindowTitle { .. } => {}
                }
                if let Some(ui) = &shared.ui {
                    let _ = ui.send_event(UiEvent::Host(msg));
                }
            }
            anyhow::Ok(())
        })
    };

    // Stream and datagram acceptance end with the connection, which `conn.closed()` reports.
    {
        let (conn, shared) = (conn.clone(), shared.clone());
        tokio::spawn(async move {
            while let Ok(recv) = conn.accept_uni().await {
                let shared = shared.clone();
                tokio::spawn(async move {
                    if let Err(e) = read_window_stream(recv, shared).await {
                        warn!("window stream: {e:#}");
                    }
                });
            }
        });
    }
    {
        let (conn, shared) = (conn.clone(), shared.clone());
        tokio::spawn(async move {
            while let Ok(datagram) = conn.read_datagram().await {
                match from_datagram::<(FrameHeader, &[u8])>(&datagram) {
                    Ok((header, payload)) => {
                        let frame = IncomingFrame { header, payload: datagram.slice_ref(payload), fast: true };
                        // A datagram that beats its window's first stream frame is dropped;
                        // the stream copy follows.
                        if let Some(queue) = shared.frame_queues.lock().unwrap().get(&frame.header.window) {
                            let _ = queue.send(frame);
                        }
                    }
                    Err(e) => warn!("bad frame datagram: {e:#}"),
                }
            }
        });
    }

    tokio::spawn(print_stats(shared.clone(), conn.clone(), opts.stats_interval));

    let probe_done = async {
        match opts.probe {
            Some(count) => run_probe(&shared, &input, count, opts.probe_interval).await,
            None => std::future::pending().await,
        }
    };

    let result = tokio::select! {
        r = probe_done => r,
        e = conn.closed() => Err(anyhow!("connection closed: {e}")),
        r = writer => r?,
        r = control => r?,
        r = feedback => r?,
    };
    if let (Err(e), Some(ui)) = (&result, &shared.ui) {
        let _ = ui.send_event(UiEvent::Disconnected(format!("{e:#}")));
    }
    conn.close(0u32.into(), b"bye");
    // Let the close reach the host so it detaches now, not after the idle timeout.
    let _ = tokio::time::timeout(Duration::from_secs(1), endpoint.wait_idle()).await;
    result
}

async fn connect(addr: SocketAddr, cert: &Path, congestion: Congestion) -> Result<(quinn::Endpoint, quinn::Connection)> {
    let der = std::fs::read(cert).with_context(|| format!("reading host cert {}", cert.display()))?;
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(der))?;
    let mut client = quinn::ClientConfig::with_root_certificates(Arc::new(roots))?;
    client.transport_config(Arc::new(spike_proto::transport_config(congestion)));
    let bind: SocketAddr = if addr.is_ipv6() { "[::]:0".parse()? } else { "0.0.0.0:0".parse()? };
    let mut endpoint = quinn::Endpoint::client(bind)?;
    endpoint.set_default_client_config(client);
    let conn = endpoint.connect(addr, SERVER_NAME)?.await?;
    Ok((endpoint, conn))
}

/// Reads one window's reliable stream. The first frame registers the window's
/// queue, so datagrams for it can be routed from then on.
async fn read_window_stream(mut recv: quinn::RecvStream, shared: Arc<Shared>) -> Result<()> {
    let mut queue: Option<mpsc::UnboundedSender<IncomingFrame>> = None;
    while let Some((header, payload)) = read_frame(&mut recv).await? {
        let queue = queue.get_or_insert_with(|| {
            let (tx, rx) = mpsc::unbounded_channel();
            shared.frame_queues.lock().unwrap().insert(header.window, tx.clone());
            tokio::spawn(decode_window(rx, shared.clone()));
            tx
        });
        let _ = queue.send(IncomingFrame { header, payload, fast: false });
    }
    Ok(())
}

/// Decodes one window's frames exactly once, in `seq` order, whichever path
/// delivered each first.
async fn decode_window(mut frames: mpsc::UnboundedReceiver<IncomingFrame>, shared: Arc<Shared>) {
    let mut decoder = WindowDecoder::default();
    let mut order = Reorder::new(0);
    let mut last_dump: Option<Instant> = None;
    while let Some(frame) = frames.recv().await {
        for (_, frame) in order.push(frame.header.seq, frame) {
            if let Err(e) = apply(&shared, &mut decoder, &frame, &mut last_dump) {
                warn!(window = frame.header.window, "decode: {e:#}");
            }
        }
    }
}

/// Decodes whichever codec the host chose, frame by frame.
#[derive(Default)]
struct WindowDecoder {
    zstd: Decoder,
    h264: Option<H264Decoder>,
}

impl WindowDecoder {
    fn decode(&mut self, header: &FrameHeader, payload: &[u8]) -> Result<&[u8]> {
        match header.codec {
            Codec::ZstdKey | Codec::ZstdDelta { .. } => self.zstd.decode(header, payload),
            Codec::H264Key | Codec::H264Delta => {
                // A keyframe starts a new stream (possibly at a new size): start a fresh decoder.
                if header.codec == Codec::H264Key || self.h264.is_none() {
                    self.h264 = Some(H264Decoder::new()?);
                }
                self.h264.as_mut().unwrap().decode(payload, header.width, header.height)
            }
        }
    }
}

fn apply(shared: &Shared, decoder: &mut WindowDecoder, frame: &IncomingFrame, last_dump: &mut Option<Instant>) -> Result<()> {
    let header = &frame.header;
    let started = Instant::now();
    let bgrx = tokio::task::block_in_place(|| decoder.decode(header, &frame.payload))?;
    let decoded = Instant::now();
    let _ = shared.acks.send(FrameAck { window: header.window, seq: header.seq });
    record(shared, header, frame.fast, decoded, decoded - started);

    if let Some(dir) = &shared.dump
        && last_dump.is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
    {
        // Off the receive path, so dumping doesn't stall this window.
        let (path, pixels) = (dir.join(format!("window-{}.ppm", header.window)), bgrx.to_vec());
        let (width, height) = (header.width, header.height);
        tokio::task::spawn_blocking(move || write_ppm(&path, width, height, &pixels));
        *last_dump = Some(decoded);
    }
    if let Some(ui) = &shared.ui {
        let event = UiEvent::Frame { id: header.window, width: header.width, height: header.height, bgrx: bgrx.to_vec() };
        let _ = ui.send_event(event);
    }
    Ok(())
}

/// Updates stats and closes every outstanding probe keypress this frame answers.
fn record(shared: &Shared, header: &FrameHeader, fast: bool, decoded: Instant, decode_time: Duration) {
    let stats = &shared.stats;
    stats.frames.fetch_add(1, Relaxed);
    stats.fast_frames.fetch_add(fast as u64, Relaxed);
    stats.bytes.fetch_add(header.payload_len as u64, Relaxed);
    stats.encode_us.fetch_add(header.encode_us as u64, Relaxed);
    stats.decode_us.fetch_add(decode_time.as_micros() as u64, Relaxed);
    {
        let (last, gaps) = &mut *stats.gaps.lock().unwrap();
        if let Some(last) = last.replace(decoded) {
            gaps.push(decoded - last);
        }
    }
    let mut probe = shared.probe.lock().unwrap();
    let Probe { pending, samples } = &mut *probe;
    pending.retain(|&seq, &mut (window, sent)| {
        let answered = window == header.window && seq <= header.input_seq;
        if answered {
            samples.push(decoded - sent);
        }
        !answered
    });
    drop(probe);
    shared.frame_ready.notify_one();
}

fn write_ppm(path: &Path, width: u32, height: u32, bgrx: &[u8]) {
    let mut out = format!("P6\n{width} {height}\n255\n").into_bytes();
    out.reserve(bgrx.len() / 4 * 3);
    for px in bgrx.chunks_exact(4) {
        out.extend_from_slice(&[px[2], px[1], px[0]]);
    }
    if let Err(e) = std::fs::write(path, out) {
        warn!("dump {}: {e}", path.display());
    }
}

async fn print_stats(shared: Arc<Shared>, conn: quinn::Connection, every: Duration) {
    let mut tick = tokio::time::interval(every);
    tick.tick().await;
    let mut wire = conn.stats().udp_rx.bytes;
    loop {
        tick.tick().await;
        let now = conn.stats().udp_rx.bytes;
        let wire_bytes = now - std::mem::replace(&mut wire, now);
        let s = &shared.stats;
        let frames = s.frames.swap(0, Relaxed);
        let fast = s.fast_frames.swap(0, Relaxed);
        let bytes = s.bytes.swap(0, Relaxed);
        let (enc, dec) = (s.encode_us.swap(0, Relaxed), s.decode_us.swap(0, Relaxed));
        let mut gaps = std::mem::take(&mut s.gaps.lock().unwrap().1);
        gaps.sort();
        let gap_ms = |p: f64| gaps.get(((gaps.len() as f64 - 1.0) * p).round() as usize).map_or(0.0, |d| d.as_secs_f64() * 1000.0);
        let secs = every.as_secs_f64();
        let avg = |us: u64| if frames > 0 { us as f64 / frames as f64 / 1000.0 } else { 0.0 };
        info!(
            "{:.1} fps ({fast} via fast path) | {:.0} kbit/s payload, {:.0} kbit/s on the wire | encode {:.2} ms | decode {:.2} ms | frame gap p99 {:.0} ms max {:.0} ms | rtt {:?}",
            frames as f64 / secs,
            bytes as f64 * 8.0 / 1000.0 / secs,
            wire_bytes as f64 * 8.0 / 1000.0 / secs,
            avg(enc),
            avg(dec),
            gap_ms(0.99),
            gap_ms(1.0),
            conn.rtt(),
        );
    }
}

/// Sends `count` alternating keypresses ('a', Backspace) to the first window and
/// reports the time from sending each press to having decoded the first frame
/// the host committed after applying it. This covers both network directions,
/// the app's redraw, capture, encode and decode, but not display scanout.
async fn run_probe(shared: &Shared, input: &InputSender, count: u32, interval: Duration) -> Result<()> {
    /// How long to wait after the last press for slow recoveries to land.
    const DRAIN: Duration = Duration::from_secs(3);
    let window = loop {
        let first = shared.windows.lock().unwrap().first().copied();
        if let Some(id) = first {
            break id;
        }
        shared.frame_ready.notified().await;
    };
    input.send(ViewerMsg::Focus { window });
    info!(window, count, ?interval, "probe: typing");

    const KEY_A: u32 = 30;
    const KEY_BACKSPACE: u32 = 14;
    for i in 0..count {
        let evdev = if i % 2 == 0 { KEY_A } else { KEY_BACKSPACE };
        let sent = Instant::now();
        let seq = input.send(ViewerMsg::Key { window, evdev, pressed: true });
        shared.probe.lock().unwrap().pending.insert(seq, (window, sent));
        input.send(ViewerMsg::Key { window, evdev, pressed: false });
        tokio::time::sleep(interval).await;
    }
    tokio::time::sleep(DRAIN).await;

    let mut probe = shared.probe.lock().unwrap();
    let missed = probe.pending.len();
    let mut samples = std::mem::take(&mut probe.samples);
    samples.sort();
    let pct = |p: f64| samples.get(((samples.len() as f64 - 1.0) * p).round() as usize).copied().unwrap_or_default();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let stall_threshold = pct(0.50) + Duration::from_millis(50);
    let stalls = samples.iter().filter(|&&s| s > stall_threshold).count();
    info!(
        "probe: {} samples, {missed} missed, {stalls} stalls (>p50+50ms) | p50 {:.1} ms | p95 {:.1} ms | p99 {:.1} ms | max {:.1} ms",
        samples.len(),
        ms(pct(0.50)),
        ms(pct(0.95)),
        ms(pct(0.99)),
        ms(samples.last().copied().unwrap_or_default()),
    );
    Ok(())
}
