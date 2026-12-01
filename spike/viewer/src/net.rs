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

use anyhow::{Context, Result, anyhow, ensure};
use quinn::rustls::{RootCertStore, pki_types::CertificateDer};
use bytes::Bytes;
use spike_proto::{
    fec,
    Codec, Congestion, DatagramSender, Decoder, FIRST_INPUT_SEQ, Feedback, FrameHeader, HostMsg, InputEnvelope, Reorder, SERVER_NAME, ViewerMsg,
    WindowId, read_frame, read_msg, to_datagram, write_msg,
};
use spike_video::H264Decoder;
use tokio::sync::{Notify, mpsc};
use tracing::{info, warn};
use winit::event_loop::EventLoopProxy;

/// Events delivered to the windowed UI.
pub enum UiEvent {
    Host(HostMsg),
    /// A newly decoded frame is waiting in [`crate::latest::LatestFrames`]
    /// (sent only when none was waiting already).
    Frame { id: WindowId },
    Disconnected(String),
    /// Time's up (`--exit-after-secs`): close like the user closed a window.
    Quit,
}

/// Queues input for the host, numbering each event as it is queued. The UI and
/// the probe share one; if their sends race, the host's reorder buffer sorts it out.
#[derive(Clone)]
pub struct InputSender {
    tx: mpsc::UnboundedSender<InputEnvelope>,
    next_seq: Arc<AtomicU64>,
    /// Timed events still waiting for their frame, and latencies measured.
    probe: Arc<Mutex<Probe>>,
}

impl InputSender {
    pub fn new() -> (Self, mpsc::UnboundedReceiver<InputEnvelope>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self { tx, next_seq: Arc::new(AtomicU64::new(FIRST_INPUT_SEQ)), probe: Arc::default() }, rx)
    }

    /// Queues an event and returns its sequence number.
    pub fn send(&self, msg: ViewerMsg) -> u64 {
        let seq = self.next_seq.fetch_add(1, Relaxed);
        let _ = self.tx.send(InputEnvelope { seq, msg });
        seq
    }

    /// Queues an event and times it: the first frame of `window` the host
    /// committed after applying it ends the measurement.
    pub fn send_timed(&self, window: WindowId, msg: ViewerMsg) -> u64 {
        let seq = self.next_seq.fetch_add(1, Relaxed);
        let scroll = matches!(msg, ViewerMsg::Scroll { .. });
        self.probe.lock().unwrap().pending.insert(seq, (window, Instant::now(), scroll));
        tracing::trace!(seq, scroll, "input sent");
        let _ = self.tx.send(InputEnvelope { seq, msg });
        seq
    }

    /// Latency of the timed key presses so far, in the probe's format.
    pub fn latency_summary(&self) -> String {
        let mut probe = self.probe.lock().unwrap();
        let missed = probe.pending.values().filter(|p| !p.2).count();
        summarize(&mut probe.samples, missed)
    }

    /// Latency of the timed scrolls that visibly scrolled.
    pub fn scroll_latency_summary(&self) -> String {
        let mut probe = self.probe.lock().unwrap();
        let missed = probe.pending.values().filter(|p| p.2).count();
        summarize(&mut probe.scroll_samples, missed)
    }
}

/// "N samples, M missed, S stalls (>p50+50ms) | p50 … | p95 … | p99 … | max …".
fn summarize(samples: &mut [Duration], missed: usize) -> String {
    samples.sort();
    let pct = |p: f64| samples.get(((samples.len() as f64 - 1.0) * p).round() as usize).copied().unwrap_or_default();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let stall_threshold = pct(0.50) + Duration::from_millis(50);
    let stalls = samples.iter().filter(|&&s| s > stall_threshold).count();
    format!(
        "{} samples, {missed} missed, {stalls} stalls (>p50+50ms) | p50 {:.1} ms | p95 {:.1} ms | p99 {:.1} ms | max {:.1} ms",
        samples.len(),
        ms(pct(0.50)),
        ms(pct(0.95)),
        ms(pct(0.99)),
        ms(samples.last().copied().unwrap_or_default()),
    )
}

pub struct Options {
    pub connect: SocketAddr,
    pub cert: PathBuf,
    pub probe: Option<u32>,
    pub probe_interval: Duration,
    pub probe_warmup: Duration,
    /// Scripted wheel events instead of keypresses: check scroll prediction headless.
    pub probe_scroll: bool,
    pub probe_scroll_pause: Duration,
    /// Scripted drags (a text selection) instead of keypresses: time pointer
    /// motion with a button held to the frame that shows it.
    pub probe_drag: bool,
    /// Headless: ask the host to size each window to this (physical pixels).
    pub resize: Option<(u32, u32)>,
    /// Headless: press these evdev keys (once each, a second apart) after the first window appears.
    pub send_keys: Vec<u32>,
    /// Move to a new local UDP socket (new port) this long into the session,
    /// as a network change (Wi-Fi to mobile, NAT rebinding) looks to the host.
    pub migrate_after: Option<Duration>,
    pub dump: Option<PathBuf>,
    pub stats_interval: Duration,
    /// Also send input as duplicated datagrams.
    pub fast_path: bool,
    pub congestion: Congestion,
    pub ui: Option<EventLoopProxy<UiEvent>>,
    /// Where decoded frames wait for the UI or the headless row check.
    pub frames: Arc<crate::latest::LatestFrames>,
}

/// How long one attach took, from starting to connect.
#[derive(Default, Clone)]
pub struct AttachTimes {
    /// QUIC handshake done.
    pub connected: Option<Duration>,
    /// Hello went out as 0-RTT data and the host accepted it.
    pub zero_rtt: bool,
    /// First window announced on the control stream.
    pub announced: Option<Duration>,
    /// First frame of the first window decoded, with its codec, size and host encode time.
    pub first_frame: Option<(Duration, Codec, u32, Duration)>,
    /// Every announced window has a decoded frame.
    pub full_frame: Option<Duration>,
    /// Frames decoded after the full frame while the session lingered, and the
    /// longest gap between frames meanwhile (how smooth the stream starts).
    pub frames_after: u32,
    pub max_gap_after: Duration,
}

struct Attach {
    started: Instant,
    times: AttachTimes,
    /// Windows with a decoded frame, until every window has one.
    shown: BTreeSet<WindowId>,
    /// When the last frame was decoded, once every window has one.
    last: Option<Instant>,
}

#[derive(Default)]
struct Stats {
    frames: AtomicU64,
    bytes: AtomicU64,
    encode_us: AtomicU64,
    decode_us: AtomicU64,
    /// Frames first delivered by datagrams rather than the stream.
    fast_frames: AtomicU64,
    /// Datagram frames that needed FEC repair symbols.
    repaired: AtomicU64,
    /// Frames first delivered by the stream (with FEC on: resends).
    stream_frames: AtomicU64,
    nacks: AtomicU64,
    /// When the last frame was decoded, and the gaps between decoded frames this interval.
    gaps: Mutex<(Option<Instant>, Vec<Duration>)>,
}

/// Scripted keypresses still waiting for their frame (by input seq), and the
/// latencies measured so far. Any number can be in flight, so slow recoveries
/// are always timed, whatever the gap between presses.
#[derive(Default)]
struct Probe {
    /// Timed events by input seq: window, when sent, and whether it's a scroll.
    pending: BTreeMap<u64, (WindowId, Instant, bool)>,
    samples: Vec<Duration>,
    /// Scrolls, kept apart: a scroll that changes nothing (at the top of a
    /// page) is answered only by some later frame, which says nothing about
    /// latency, so only scrolls whose answering frame scrolled are counted.
    scroll_samples: Vec<Duration>,
}

/// A frame from either path, before ordering.
struct IncomingFrame {
    header: FrameHeader,
    payload: Bytes,
    fast: bool,
}

struct Shared {
    stats: Stats,
    /// Shared with the input sender, which starts the measurements.
    probe: Arc<Mutex<Probe>>,
    windows: Mutex<BTreeSet<WindowId>>,
    /// Per-window input queues, fed by that window's stream and by datagrams.
    frame_queues: Mutex<HashMap<WindowId, mpsc::UnboundedSender<WindowInput>>>,
    /// Signalled on every decoded frame.
    frame_ready: Notify,
    attach: Mutex<Attach>,
    /// Signalled once every announced window has a decoded frame.
    attached: Notify,
    /// Scroll prediction fed by the scroll probe (headless check).
    scroll_probe: Mutex<crate::predict::ScrollPredictor>,
    /// Remembered rows for the scroll probe, and the previous frame (BGRX).
    /// Checked off the decode path, on the newest frame only (like the UI).
    row_probe: Mutex<(crate::predict::RowCache, Option<Vec<u8>>)>,
    /// Wakes the row check's thread when a frame waits in `frames`.
    row_probe_wake: Option<std::sync::mpsc::Sender<WindowId>>,
    frames: Arc<crate::latest::LatestFrames>,
    /// Acks and NACKs for the host, written to the feedback stream.
    feedback: mpsc::UnboundedSender<Feedback>,
    dump: Option<PathBuf>,
    ui: Option<EventLoopProxy<UiEvent>>,
}

pub async fn run(opts: Options, input: InputSender, queued: mpsc::UnboundedReceiver<InputEnvelope>) -> Result<()> {
    let client = client_config(&opts.cert, opts.congestion)?;
    session(&opts, &client, input, queued, None).await.map(drop)
}

/// Attaches `count` times in a row, each time until every window has a
/// decoded frame, and reports how long that took. `cold` makes a fresh client
/// config for each attach, as a newly started viewer would have (no TLS session
/// ticket, so no 0-RTT, and no address validation token).
///
/// Each session stays attached for `linger` after its full frame, as a real
/// viewer would: long enough to get the host's new session tickets (each
/// 0-RTT attach uses one up), and to see how smoothly frames flow at first.
pub async fn measure_reattach(opts: Options, count: u32, pause: Duration, linger: Duration, cold: bool) -> Result<()> {
    let mut client = client_config(&opts.cert, opts.congestion)?;
    let mut all = Vec::new();
    for i in 0..count {
        if cold && i > 0 {
            client = client_config(&opts.cert, opts.congestion)?;
        }
        let (input, queued) = InputSender::new();
        let t = session(&opts, &client, input, queued, Some(linger)).await?;
        let ms = |d: Option<Duration>| d.map_or(f64::NAN, |d| d.as_secs_f64() * 1000.0);
        let (first, codec, bytes, encode) = t.first_frame.unwrap_or((Duration::ZERO, Codec::ZstdKey, 0, Duration::ZERO));
        info!(
            "attach {i}: connected {:.1} ms (0-RTT {}) | announced {:.1} ms | first frame {:.1} ms ({codec:?}, {bytes} bytes, host encode {:.1} ms) | full frame {:.1} ms | then {} frames, max gap {:.1} ms",
            ms(t.connected),
            t.zero_rtt,
            ms(t.announced),
            ms(Some(first)),
            ms(Some(encode)),
            ms(t.full_frame),
            t.frames_after,
            ms(Some(t.max_gap_after)),
        );
        all.push(t);
        tokio::time::sleep(pause).await;
    }
    // The first attach of a warm run has no session ticket yet, so it's left out of the warm summary.
    let skip = usize::from(!cold && all.len() > 1);
    let summary = |f: fn(&AttachTimes) -> Option<Duration>| {
        let mut v: Vec<f64> = all[skip..].iter().filter_map(f).map(|d| d.as_secs_f64() * 1000.0).collect();
        v.sort_by(f64::total_cmp);
        let pct = |p: f64| v.get(((v.len() as f64 - 1.0) * p).round() as usize).copied().unwrap_or(f64::NAN);
        format!("p50 {:.1} max {:.1}", pct(0.5), pct(1.0))
    };
    info!(
        "reattach ({}, {} attaches, {} 0-RTT): connected {} | announced {} | full frame {} | then max gap {} ms",
        if cold { "cold" } else { "warm" },
        all.len() - skip,
        all[skip..].iter().filter(|t| t.zero_rtt).count(),
        summary(|t| t.connected),
        summary(|t| t.announced),
        summary(|t| t.full_frame),
        summary(|t| (t.frames_after > 0).then_some(t.max_gap_after)),
    );
    Ok(())
}

/// One viewer session. With `linger` it ends that long after every window has
/// a decoded frame.
async fn session(
    opts: &Options,
    client: &quinn::ClientConfig,
    input: InputSender,
    mut queued: mpsc::UnboundedReceiver<InputEnvelope>,
    linger: Option<Duration>,
) -> Result<AttachTimes> {
    let started = Instant::now();
    let hello = ViewerMsg::Hello { name: "spike-viewer".into() };
    let (endpoint, conn, zero_rtt) = connect(opts.connect, client).await?;
    // With a session ticket from an earlier connection, Hello goes out in the
    // first flight as 0-RTT data and the host answers a round trip sooner.
    // 0-RTT data can be replayed, so input waits for the handshake to finish.
    let (mut ctl_send, mut ctl_recv) = conn.open_bi().await?;
    write_msg(&mut ctl_send, &hello).await?;
    let tried = zero_rtt.is_some();
    let early = match zero_rtt {
        Some(accepted) => accepted.await,
        None => false,
    };
    if tried && !early {
        // Rejected (say the host restarted): the 0-RTT stream is gone, so open it again.
        (ctl_send, ctl_recv) = conn.open_bi().await?;
        write_msg(&mut ctl_send, &hello).await?;
    }
    let connected = started.elapsed();
    info!(remote = %conn.remote_address(), rtt = ?conn.rtt(), fast_path = opts.fast_path, zero_rtt = early, "connected");

    if let Some(dir) = &opts.dump {
        std::fs::create_dir_all(dir)?;
    }
    let (feedback_tx, mut feedback_rx) = mpsc::unbounded_channel::<Feedback>();
    let mut feedback_send = conn.open_uni().await?;
    let feedback = tokio::spawn(async move {
        while let Some(msg) = feedback_rx.recv().await {
            write_msg(&mut feedback_send, &msg).await?;
        }
        anyhow::Ok(())
    });
    let probe_scroll = opts.probe.is_some() && opts.probe_scroll;
    let (row_probe_wake, row_probe_frames) = if probe_scroll {
        let (tx, rx) = std::sync::mpsc::channel::<WindowId>();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let shared = Arc::new(Shared {
        stats: Stats::default(),
        probe: input.probe.clone(),
        windows: Mutex::default(),
        frame_queues: Mutex::default(),
        frame_ready: Notify::new(),
        attach: Mutex::new(Attach {
            started,
            times: AttachTimes { connected: Some(connected), zero_rtt: early, ..Default::default() },
            shown: BTreeSet::new(),
            last: None,
        }),
        attached: Notify::new(),
        scroll_probe: Mutex::default(),
        row_probe: Mutex::default(),
        row_probe_wake,
        frames: opts.frames.clone(),
        feedback: feedback_tx,
        dump: opts.dump.clone(),
        ui: opts.ui.clone(),
    });
    if let Some(wakes) = row_probe_frames {
        // The remembered-rows check costs a pass over every frame (10-30 ms at
        // 4K): a thread of its own, on the newest frame, keeps it off the
        // decode path, as drawing is in the windowed viewer.
        let shared = Arc::downgrade(&shared);
        std::thread::spawn(move || {
            while let Ok(id) = wakes.recv() {
                let Some(shared) = shared.upgrade() else { break };
                let Some(frame) = shared.frames.take(id) else { continue };
                let (rows, previous) = &mut *shared.row_probe.lock().unwrap();
                rows.frame(previous.as_deref(), &frame.bgrx, frame.width as usize, frame.height as usize, frame.shift);
                *previous = Some(frame.bgrx);
            }
        });
    }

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
        let (input, resize, send_keys) = (input.clone(), opts.resize, opts.send_keys.clone());
        tokio::spawn(async move {
            while let Some(msg) = read_msg::<HostMsg>(&mut ctl_recv).await? {
                match &msg {
                    HostMsg::WindowNew { id, title, app_id } => {
                        info!(id, %title, %app_id, "window");
                        if let Some((width, height)) = resize {
                            input.send(ViewerMsg::Resize { window: *id, width, height });
                        }
                        if !send_keys.is_empty() {
                            let (input, keys, window) = (input.clone(), send_keys.clone(), *id);
                            tokio::spawn(async move {
                                tokio::time::sleep(Duration::from_secs(2)).await;
                                input.send(ViewerMsg::Focus { window });
                                for evdev in keys {
                                    input.send(ViewerMsg::Key { window, evdev, pressed: true });
                                    input.send(ViewerMsg::Key { window, evdev, pressed: false });
                                    tokio::time::sleep(Duration::from_secs(1)).await;
                                }
                            });
                        }
                        shared.windows.lock().unwrap().insert(*id);
                        {
                            let mut attach = shared.attach.lock().unwrap();
                            let at = attach.started.elapsed();
                            attach.times.announced.get_or_insert(at);
                        }
                        check_attached(&shared, None);
                    }
                    HostMsg::WindowClosed { id } => {
                        info!(id, "window closed");
                        shared.windows.lock().unwrap().remove(id);
                    }
                    HostMsg::WindowTitle { .. } => {}
                    HostMsg::Caret { window, rect, input_seq } => tracing::debug!(window, ?rect, input_seq, "caret"),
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
                match fec::parse(&datagram) {
                    Ok(symbol) => {
                        tracing::trace!(seq = symbol.seq, "datagram in");
                        let _ = window_queue(&shared, symbol.window).send(WindowInput::Symbol(datagram.clone(), Instant::now()));
                    }
                    Err(e) => warn!("bad frame datagram: {e:#}"),
                }
            }
        });
    }

    tokio::spawn(print_stats(shared.clone(), conn.clone(), opts.stats_interval));
    if let Some(after) = opts.migrate_after {
        let (endpoint, conn, addr) = (endpoint.clone(), conn.clone(), opts.connect);
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            let bind: SocketAddr = if addr.is_ipv6() { "[::]:0".parse().unwrap() } else { "0.0.0.0:0".parse().unwrap() };
            match spike_proto::udp_socket(bind).and_then(|s| Ok(endpoint.rebind(s)?)) {
                Ok(()) => info!(local = ?endpoint.local_addr().ok(), rtt = ?conn.rtt(), "migrated to a new socket"),
                Err(e) => warn!("migration failed: {e:#}"),
            }
        });
    }

    let probe_done = async {
        match opts.probe {
            Some(count) if opts.probe_scroll => {
                // After a quiet spell, like a reader who starts scrolling a while after attaching.
                tokio::time::sleep(opts.probe_warmup).await;
                run_scroll_probe(&shared, &input, count, opts.probe_interval, opts.probe_scroll_pause).await
            }
            Some(count) if opts.probe_drag => run_drag_probe(&shared, &input, count, opts.probe_interval).await,
            Some(count) => run_probe(&shared, &input, count, opts.probe_interval, opts.probe_warmup).await,
            None => std::future::pending().await,
        }
    };

    let result = tokio::select! {
        r = probe_done => r,
        _ = async { shared.attached.notified().await; tokio::time::sleep(linger.unwrap_or_default()).await }, if linger.is_some() => Ok(()),
        e = conn.closed() => Err(anyhow!("connection closed: {e}")),
        r = writer => r?,
        r = control => r?,
        r = feedback => r?,
    };
    if let (Err(e), Some(ui)) = (&result, &shared.ui) {
        let _ = ui.send_event(UiEvent::Disconnected(format!("{e:#}")));
    }
    conn.close(0u32.into(), b"bye");
    // Each decode task holds `shared`, and `shared` holds the task's queue:
    // dropping the queues ends the tasks.
    shared.frame_queues.lock().unwrap().clear();
    // Let the close reach the host so it detaches now, not after the idle timeout.
    let _ = tokio::time::timeout(Duration::from_secs(1), endpoint.wait_idle()).await;
    let times = shared.attach.lock().unwrap().times.clone();
    result.map(|()| times)
}

/// Pins the host's certificate. Keeping one config across attaches keeps its
/// TLS session tickets and address validation tokens.
fn client_config(cert: &Path, congestion: Congestion) -> Result<quinn::ClientConfig> {
    let der = std::fs::read(cert).with_context(|| format!("reading host cert {}", cert.display()))?;
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(der))?;
    let mut client = quinn::ClientConfig::with_root_certificates(Arc::new(roots))?;
    client.transport_config(Arc::new(spike_proto::transport_config(congestion)));
    Ok(client)
}

/// Connects, returning at once with a 0-RTT connection if the config holds a
/// session ticket for the host (then the future says whether the host accepted
/// 0-RTT), or after the handshake otherwise.
async fn connect(
    addr: SocketAddr,
    client: &quinn::ClientConfig,
) -> Result<(quinn::Endpoint, quinn::Connection, Option<quinn::ZeroRttAccepted>)> {
    let bind: SocketAddr = if addr.is_ipv6() { "[::]:0".parse()? } else { "0.0.0.0:0".parse()? };
    let mut endpoint = spike_proto::endpoint(bind, None)?;
    endpoint.set_default_client_config(client.clone());
    let connecting = endpoint.connect(addr, SERVER_NAME)?;
    Ok(match connecting.into_0rtt() {
        Ok((conn, accepted)) => (endpoint, conn, Some(accepted)),
        Err(connecting) => (endpoint, connecting.await?, None),
    })
}

/// What reaches a window's decode task: a whole frame from the stream, or one
/// FEC symbol from a datagram.
enum WindowInput {
    Frame(IncomingFrame),
    /// A frame datagram, and when it arrived.
    Symbol(Bytes, Instant),
}

/// How one frame's source datagrams arrived, for the host's delivery-rate
/// estimate. Repair symbols are left out: the host sends them a few
/// milliseconds after the sources on purpose, and counting them made a clean
/// path's small frames look like a slow path's.
#[derive(Default)]
struct Train {
    arrivals: Vec<Instant>,
    /// Bytes after the first datagram.
    bytes: u32,
}

/// The window's input queue, starting its decode task on first use. A
/// window's frames may arrive by either path first.
fn window_queue(shared: &Arc<Shared>, window: WindowId) -> mpsc::UnboundedSender<WindowInput> {
    shared
        .frame_queues
        .lock()
        .unwrap()
        .entry(window)
        .or_insert_with(|| {
            let (tx, rx) = mpsc::unbounded_channel();
            tokio::spawn(decode_window(window, rx, shared.clone()));
            tx
        })
        .clone()
}

/// Reads one window's reliable stream.
async fn read_window_stream(mut recv: quinn::RecvStream, shared: Arc<Shared>) -> Result<()> {
    let mut queue = None;
    while let Some((header, payload)) = read_frame(&mut recv).await? {
        let queue = queue.get_or_insert_with(|| window_queue(&shared, header.window));
        let _ = queue.send(WindowInput::Frame(IncomingFrame { header, payload, fast: false }));
    }
    Ok(())
}

/// How often a window checks for frames to NACK.
const NACK_TICK: Duration = Duration::from_millis(2);
/// Slack for packet reordering before a frame proven lost is NACKed.
const REORDER_GRACE: Duration = Duration::from_millis(3);
/// How long an incomplete frame may go without a new symbol before it counts
/// as lost. Only matters for the newest frame: earlier ones are caught as soon
/// as a later frame's symbols prove it. Kept short on purpose: when a frame is
/// lost beyond repair, backpressure can hold back the next frame, so nothing
/// later arrives to prove the loss and this timer is the only way out. (Raising
/// it to one round trip, to spare frames that are merely queued behind a
/// shrunken congestion window, added stalls to H.264 scrolling at 1% loss and
/// didn't help reattach.)
const STUCK_AFTER: Duration = Duration::from_millis(50);

/// Rebuilds one window's frames from FEC symbols, decodes every frame exactly
/// once in `seq` order whichever path delivered it first, and NACKs frames
/// that FEC couldn't rebuild.
async fn decode_window(window: WindowId, mut inputs: mpsc::UnboundedReceiver<WindowInput>, shared: Arc<Shared>) {
    let mut decoder = WindowDecoder::default();
    let mut order = Reorder::new(0);
    let mut assembler = fec::Assembler::default();
    // Frames known to be lost, and when that became known (for the reorder grace).
    let mut lost_since: BTreeMap<u64, Instant> = BTreeMap::new();
    let mut nacked = BTreeSet::new();
    let mut last_dump: Option<Instant> = None;
    let mut trains: BTreeMap<u64, Train> = BTreeMap::new();
    let mut tick = tokio::time::interval(NACK_TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let frame = tokio::select! {
            input = inputs.recv() => match input {
                None => break,
                Some(WindowInput::Frame(frame)) => {
                    tracing::debug!(window, seq = frame.header.seq, next = order.next(), "frame via stream");
                    Some(frame)
                }
                Some(WindowInput::Symbol(datagram, at)) => match rebuild(&mut assembler, &datagram, &shared) {
                    Ok(frame) => {
                        if let Ok(symbol) = fec::parse(&datagram)
                            && symbol.index < symbol.k
                        {
                            let train = trains.entry(symbol.seq).or_default();
                            if !train.arrivals.is_empty() {
                                train.bytes += datagram.len() as u32;
                            }
                            train.arrivals.push(at);
                        }
                        if let Some(train) = frame.as_ref().and_then(|f| trains.remove(&f.header.seq)) {
                            let seq = frame.as_ref().unwrap().header.seq;
                            let span_us = match (train.arrivals.first(), train.arrivals.last()) {
                                (Some(&first), Some(&last)) => (last - first).as_micros() as u32,
                                _ => 0,
                            };
                            let datagrams = train.arrivals.len() as u16;
                            let _ = shared.feedback.send(Feedback::Delivered { window, seq, datagrams, bytes: train.bytes, span_us });
                        }
                        frame
                    }
                    Err(e) => {
                        warn!("FEC: {e:#}");
                        None
                    }
                },
            },
            _ = tick.tick() => {
                let now = Instant::now();
                for seq in assembler.proven_lost() {
                    if !order.has(seq) {
                        lost_since.entry(seq).or_insert(now);
                    }
                }
                let mut lost: Vec<u64> = assembler.stuck(now - STUCK_AFTER).collect();
                lost.extend(lost_since.iter().filter(|&(_, &t)| now - t >= REORDER_GRACE).map(|(&seq, _)| seq));
                for seq in lost {
                    if seq >= order.next() && !order.has(seq) && nacked.insert(seq) {
                        tracing::debug!(window, seq, "NACK");
                        let _ = shared.feedback.send(Feedback::Nack { window, seq });
                        shared.stats.nacks.fetch_add(1, Relaxed);
                    }
                }
                None
            }
        };
        let Some(frame) = frame else { continue };
        let seq = frame.header.seq;
        let ready = order.push(seq, frame);
        if ready.is_empty() && order.has(seq) && seq >= order.next() {
            let _ = shared.feedback.send(Feedback::Received { window, seq });
        }
        for (_, frame) in ready {
            if let Err(e) = apply(&shared, &mut decoder, &frame, &mut last_dump) {
                warn!(window = frame.header.window, "decode: {e:#}");
            }
        }
        assembler.advance(order.next());
        nacked = nacked.split_off(&order.next());
        trains = trains.split_off(&order.next());
        lost_since = lost_since.split_off(&order.next());
    }
}

/// Adds one FEC symbol; returns the frame if this symbol completed it.
fn rebuild(assembler: &mut fec::Assembler, datagram: &Bytes, shared: &Shared) -> Result<Option<IncomingFrame>> {
    let repaired = assembler.repaired;
    let symbol = fec::parse(datagram)?;
    tracing::trace!(seq = symbol.seq, "symbol");
    let Some(object) = assembler.push(&symbol)? else { return Ok(None) };
    if assembler.repaired > repaired {
        shared.stats.repaired.fetch_add(1, Relaxed);
    }
    let (header, payload) = fec::split_frame(object)?;
    Ok(Some(IncomingFrame { header, payload, fast: true }))
}

/// Decodes whichever codec the host chose, frame by frame. The H.264
/// decoder outlives lossless spells: the host's next lossy frame may predict
/// from the last lossy one.
#[derive(Default)]
struct WindowDecoder {
    zstd: Decoder,
    h264: Option<H264Decoder>,
    /// The last lossy picture in display order (rows rotated back from the
    /// ring), with the bands of a lossless refresh drawn over it.
    lossy: Vec<u8>,
}

impl WindowDecoder {
    fn decode(&mut self, header: &FrameHeader, payload: &[u8]) -> Result<&[u8]> {
        match header.codec {
            Codec::ZstdKey | Codec::ZstdDelta { .. } => self.zstd.decode(header, payload),
            Codec::ZstdRefresh { first, last } => {
                let lossless = self.zstd.decode(header, payload)?;
                if self.lossy.len() != lossless.len() {
                    // No lossy picture of this size to refresh: show it all.
                    return Ok(lossless);
                }
                let stride = header.width as usize * 4;
                let rows = first as usize * stride..(last as usize + 1) * stride;
                ensure!(rows.end <= lossless.len(), "refresh band outside the frame");
                self.lossy[rows.clone()].copy_from_slice(&lossless[rows]);
                Ok(&self.lossy)
            }
            Codec::H264Key { ring } | Codec::H264Delta { ring, .. } => {
                // A keyframe starts a new stream (possibly at a new size): start a fresh decoder.
                if header.codec.is_key() || self.h264.is_none() {
                    self.h264 = Some(H264Decoder::new()?);
                }
                let picture = self.h264.as_mut().unwrap().decode(payload, header.width, header.height)?;
                // Copied even without a ring: a refresh draws over it.
                ring.unpack(picture, header.width as usize * 4, &mut self.lossy);
                Ok(&self.lossy)
            }
        }
    }
}

fn apply(shared: &Shared, decoder: &mut WindowDecoder, frame: &IncomingFrame, last_dump: &mut Option<Instant>) -> Result<()> {
    let header = &frame.header;
    let started = Instant::now();
    let bgrx = tokio::task::block_in_place(|| decoder.decode(header, &frame.payload))?;
    let decoded = Instant::now();
    let _ = shared.feedback.send(Feedback::Ack { window: header.window, seq: header.seq });
    tracing::debug!(seq = header.seq, input_seq = header.input_seq, fast = frame.fast, codec = ?header.codec, decode_us = (decoded - started).as_micros() as u64, "frame decoded");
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
    // Hand the frame on, newest only: a consumer slower than decoding skips
    // frames rather than falling behind.
    if shared.ui.is_some() || shared.row_probe_wake.is_some() {
        let waiting = !shared.frames.put(header.window, header.width, header.height, bgrx, header.input_seq, scroll_shift(header.codec));
        if !waiting {
            if let Some(ui) = &shared.ui {
                let _ = ui.send_event(UiEvent::Frame { id: header.window });
            }
            if let Some(wake) = &shared.row_probe_wake {
                let _ = wake.send(header.window);
            }
        }
    }
    Ok(())
}

/// Updates stats and closes every outstanding probe keypress this frame answers.
fn record(shared: &Shared, header: &FrameHeader, fast: bool, decoded: Instant, decode_time: Duration) {
    let stats = &shared.stats;
    stats.frames.fetch_add(1, Relaxed);
    stats.fast_frames.fetch_add(fast as u64, Relaxed);
    stats.stream_frames.fetch_add(!fast as u64, Relaxed);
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
    let Probe { pending, samples, scroll_samples } = &mut *probe;
    let shift = scroll_shift(header.codec);
    pending.retain(|&seq, &mut (window, sent, scroll)| {
        let answered = window == header.window && seq <= header.input_seq;
        match (answered, scroll) {
            (true, false) => samples.push(decoded - sent),
            // Unknown shift (keyframe, H.264): count it; known no-op: don't.
            (true, true) if shift != Some(0) => {
                tracing::debug!(input_seq = seq, frame = header.seq, latency = ?(decoded - sent), "scroll answered");
                scroll_samples.push(decoded - sent)
            }
            _ => {}
        }
        !answered
    });
    drop(probe);
    shared.scroll_probe.lock().unwrap().frame(header.input_seq, scroll_shift(header.codec));
    check_attached(shared, Some((header, decoded)));
    shared.frame_ready.notify_one();
}

/// Notes a decoded frame (if any) for attach timing, and signals once every
/// announced window has one. Frames may decode before their window's
/// announcement arrives, so announcements check too.
fn check_attached(shared: &Shared, frame: Option<(&FrameHeader, Instant)>) {
    let mut attach = shared.attach.lock().unwrap();
    let now = frame.map_or_else(Instant::now, |(_, t)| t);
    if attach.times.full_frame.is_some() {
        if frame.is_some()
            && let Some(last) = attach.last.replace(now)
        {
            attach.times.frames_after += 1;
            attach.times.max_gap_after = attach.times.max_gap_after.max(now - last);
        }
        return;
    }
    let at = now - attach.started;
    if let Some((header, _)) = frame {
        attach.shown.insert(header.window);
        let encode = Duration::from_micros(header.encode_us.into());
        attach.times.first_frame.get_or_insert((at, header.codec, header.payload_len, encode));
    }
    let windows = shared.windows.lock().unwrap();
    if !windows.is_empty() && windows.iter().all(|w| attach.shown.contains(w)) {
        attach.times.full_frame = Some(at);
        attach.last = Some(now);
        shared.attached.notify_one();
    }
}

/// How far a frame's content moved up from the previous frame, when the host
/// says (0 = no scroll found): lossless deltas, and H.264 deltas of frames it
/// tracked; not keyframes.
fn scroll_shift(codec: Codec) -> Option<i32> {
    match codec {
        Codec::ZstdDelta { scroll } => Some(scroll),
        Codec::ZstdRefresh { .. } => Some(0),
        Codec::H264Delta { scroll, .. } => scroll,
        _ => None,
    }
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
        tokio::select! {
            _ = tick.tick() => {}
            _ = conn.closed() => return,
        }
        let now = conn.stats().udp_rx.bytes;
        let wire_bytes = now - std::mem::replace(&mut wire, now);
        let s = &shared.stats;
        let frames = s.frames.swap(0, Relaxed);
        let fast = s.fast_frames.swap(0, Relaxed);
        let (repaired, stream, nacks) =
            (s.repaired.swap(0, Relaxed), s.stream_frames.swap(0, Relaxed), s.nacks.swap(0, Relaxed));
        let bytes = s.bytes.swap(0, Relaxed);
        let (enc, dec) = (s.encode_us.swap(0, Relaxed), s.decode_us.swap(0, Relaxed));
        let mut gaps = std::mem::take(&mut s.gaps.lock().unwrap().1);
        gaps.sort();
        let gap_ms = |p: f64| gaps.get(((gaps.len() as f64 - 1.0) * p).round() as usize).map_or(0.0, |d| d.as_secs_f64() * 1000.0);
        let secs = every.as_secs_f64();
        let avg = |us: u64| if frames > 0 { us as f64 / frames as f64 / 1000.0 } else { 0.0 };
        info!(
            "{:.1} fps ({fast} via fast path) | {:.0} kbit/s payload, {:.0} kbit/s on the wire | encode {:.2} ms | decode {:.2} ms | frame gap p99 {:.0} ms max {:.0} ms | rtt {:?} | {repaired} FEC-repaired, {stream} via stream, {nacks} NACKs",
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
async fn run_probe(shared: &Shared, input: &InputSender, count: u32, interval: Duration, warmup: Duration) -> Result<()> {
    /// How long to wait after the last press for slow recoveries to land.
    const DRAIN: Duration = Duration::from_secs(3);
    let window = loop {
        let first = shared.windows.lock().unwrap().first().copied();
        if let Some(id) = first {
            break id;
        }
        shared.frame_ready.notified().await;
    };
    tokio::time::sleep(warmup).await;
    input.send(ViewerMsg::Focus { window });
    info!(window, count, ?interval, "probe: typing");

    const KEY_A: u32 = 30;
    const KEY_BACKSPACE: u32 = 14;
    for i in 0..count {
        let evdev = if i % 2 == 0 { KEY_A } else { KEY_BACKSPACE };
        input.send_timed(window, ViewerMsg::Key { window, evdev, pressed: true });
        input.send(ViewerMsg::Key { window, evdev, pressed: false });
        tokio::time::sleep(interval).await;
    }
    tokio::time::sleep(DRAIN).await;
    info!("probe: {}", input.latency_summary());
    Ok(())
}

/// Sends `count` wheel notches (ten down, six up, ...) to the first window and
/// reports how often scroll prediction would have been right.
async fn run_scroll_probe(shared: &Shared, input: &InputSender, count: u32, interval: Duration, pause: Duration) -> Result<()> {
    let window = loop {
        let first = shared.windows.lock().unwrap().first().copied();
        if let Some(id) = first {
            break id;
        }
        shared.frame_ready.notified().await;
    };
    input.send(ViewerMsg::Focus { window });
    // Wheel events go to the surface under the pointer.
    input.send(ViewerMsg::PointerMove { window, x: 300.0, y: 300.0 });
    for i in 0..count {
        // Uneven, like real scrolling: ten down, six up, so remembered rows come
        // back at different positions from where they left.
        // Step sizes vary like a high-resolution wheel's (a fifth to a whole notch).
        let step = [15.0, 5.0, 10.0, 3.0, 15.0, 7.5][i as usize % 6];
        let dy = if i % 16 < 10 { step } else { -step };
        let seq = input.send_timed(window, ViewerMsg::Scroll { window, dx: 0.0, dy });
        shared.scroll_probe.lock().unwrap().wheel(seq, dy);
        if !pause.is_zero() && i % 24 == 0 && i > 0 {
            info!(input_seq = seq, "scroll after a pause");
        }
        // Now and then a jump (PageDown), which replaces the whole screen.
        if i % 24 == 23 {
            const KEY_PAGEDOWN: u32 = 109;
            input.send(ViewerMsg::Key { window, evdev: KEY_PAGEDOWN, pressed: true });
            input.send(ViewerMsg::Key { window, evdev: KEY_PAGEDOWN, pressed: false });
            tokio::time::sleep(pause).await;
        }
        // In bursts, like a wheel spin: the app merges some notches into one
        // frame, so steps come in different sizes.
        tokio::time::sleep(if i % 3 == 2 { interval } else { Duration::from_millis(5) }).await;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    let p = shared.scroll_probe.lock().unwrap();
    let rows = &shared.row_probe.lock().unwrap().0;
    info!(
        "scroll probe: {} confirmed, {} mispredicted | remembered rows {} matched, {} differed | latency {}",
        p.confirmed,
        p.mispredicted,
        rows.matched,
        rows.mismatched,
        input.scroll_latency_summary()
    );
    Ok(())
}

/// Drags across the first window `count` times (press, 20 moves of 20 px,
/// release), timing each move from sending to the first frame the host
/// committed after applying it (a text selection redraws on every move).
async fn run_drag_probe(shared: &Shared, input: &InputSender, count: u32, interval: Duration) -> Result<()> {
    const BTN_LEFT: u32 = 0x110;
    let window = loop {
        let first = shared.windows.lock().unwrap().first().copied();
        if let Some(id) = first {
            break id;
        }
        shared.frame_ready.notified().await;
    };
    input.send(ViewerMsg::Focus { window });
    for drag in 0..count {
        let y = 60.0 + (drag % 10) as f64 * 40.0;
        input.send(ViewerMsg::PointerMove { window, x: 40.0, y });
        input.send(ViewerMsg::PointerButton { window, button: BTN_LEFT, pressed: true });
        for step in 1..=20 {
            input.send_timed(window, ViewerMsg::PointerMove { window, x: 40.0 + step as f64 * 20.0, y: y + (step % 2) as f64 });
            tokio::time::sleep(interval).await;
        }
        input.send(ViewerMsg::PointerButton { window, button: BTN_LEFT, pressed: false });
        tokio::time::sleep(interval * 3).await;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    info!("drag probe: {}", input.latency_summary());
    Ok(())
}
