//! Viewer network side: connects, decodes window streams, and measures.
//! Runs on a tokio runtime; hands decoded frames to the UI (if any) via a proxy.

use std::{
    collections::BTreeSet,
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
use spike_proto::{Decoder, FrameHeader, HostMsg, SERVER_NAME, ViewerMsg, WindowId, read_frame, read_msg, write_msg};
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

pub struct Options {
    pub connect: SocketAddr,
    pub cert: PathBuf,
    pub probe: Option<u32>,
    pub probe_interval: Duration,
    pub dump: Option<PathBuf>,
    pub stats_interval: Duration,
    pub ui: Option<EventLoopProxy<UiEvent>>,
}

#[derive(Default)]
struct Stats {
    frames: AtomicU64,
    bytes: AtomicU64,
    encode_us: AtomicU64,
    decode_us: AtomicU64,
}

/// The outstanding scripted keypress and the latencies measured so far.
#[derive(Default)]
struct Probe {
    pending: Option<(WindowId, u64, Instant)>,
    samples: Vec<Duration>,
    missed: u32,
}

impl Probe {
    /// Starts a new keypress measurement, counting an unanswered previous one as missed.
    fn start(&mut self, pending: Option<(WindowId, u64, Instant)>) {
        if self.pending.is_some() {
            self.missed += 1;
        }
        self.pending = pending;
    }
}

struct Shared {
    stats: Stats,
    probe: Mutex<Probe>,
    windows: Mutex<BTreeSet<WindowId>>,
    /// Signalled on every decoded frame.
    frame_ready: Notify,
    dump: Option<PathBuf>,
    ui: Option<EventLoopProxy<UiEvent>>,
}

pub async fn run(opts: Options, out_tx: mpsc::UnboundedSender<ViewerMsg>, mut out_rx: mpsc::UnboundedReceiver<ViewerMsg>) -> Result<()> {
    let (endpoint, conn) = connect(opts.connect, &opts.cert).await?;
    info!(remote = %conn.remote_address(), rtt = ?conn.rtt(), "connected");
    let (mut ctl_send, mut ctl_recv) = conn.open_bi().await?;
    write_msg(&mut ctl_send, &ViewerMsg::Hello { name: "spike-viewer".into() }).await?;

    if let Some(dir) = &opts.dump {
        std::fs::create_dir_all(dir)?;
    }
    let shared = Arc::new(Shared {
        stats: Stats::default(),
        probe: Mutex::default(),
        windows: Mutex::default(),
        frame_ready: Notify::new(),
        dump: opts.dump,
        ui: opts.ui,
    });

    // UI input and probe keypresses share one outgoing queue.
    let writer = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            write_msg(&mut ctl_send, &msg).await?;
        }
        anyhow::Ok(())
    });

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

    // Stream acceptance ends with the connection, which `conn.closed()` reports.
    {
        let (conn, shared) = (conn.clone(), shared.clone());
        tokio::spawn(async move {
            while let Ok(recv) = conn.accept_uni().await {
                let shared = shared.clone();
                tokio::spawn(async move {
                    if let Err(e) = read_window(recv, &shared).await {
                        warn!("window stream: {e:#}");
                    }
                });
            }
        });
    }

    tokio::spawn(print_stats(shared.clone(), conn.clone(), opts.stats_interval));

    let probe_done = async {
        match opts.probe {
            Some(count) => run_probe(&shared, &out_tx, count, opts.probe_interval).await,
            None => std::future::pending().await,
        }
    };

    let result = tokio::select! {
        r = probe_done => r,
        e = conn.closed() => Err(anyhow!("connection closed: {e}")),
        r = writer => r?,
        r = control => r?,
    };
    if let (Err(e), Some(ui)) = (&result, &shared.ui) {
        let _ = ui.send_event(UiEvent::Disconnected(format!("{e:#}")));
    }
    conn.close(0u32.into(), b"bye");
    // Let the close reach the host so it detaches now, not after the idle timeout.
    let _ = tokio::time::timeout(Duration::from_secs(1), endpoint.wait_idle()).await;
    result
}

async fn connect(addr: SocketAddr, cert: &Path) -> Result<(quinn::Endpoint, quinn::Connection)> {
    let der = std::fs::read(cert).with_context(|| format!("reading host cert {}", cert.display()))?;
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(der))?;
    let mut client = quinn::ClientConfig::with_root_certificates(Arc::new(roots))?;
    client.transport_config(Arc::new(spike_proto::transport_config()));
    let bind: SocketAddr = if addr.is_ipv6() { "[::]:0".parse()? } else { "0.0.0.0:0".parse()? };
    let mut endpoint = quinn::Endpoint::client(bind)?;
    endpoint.set_default_client_config(client);
    let conn = endpoint.connect(addr, SERVER_NAME)?.await?;
    Ok((endpoint, conn))
}

async fn read_window(mut recv: quinn::RecvStream, shared: &Shared) -> Result<()> {
    let mut decoder = Decoder::default();
    let mut payload = Vec::new();
    let mut last_dump: Option<Instant> = None;
    while let Some(header) = read_frame(&mut recv, &mut payload).await? {
        let started = Instant::now();
        let bgrx = tokio::task::block_in_place(|| decoder.decode(&header, &payload))?;
        let decoded = Instant::now();
        record(shared, &header, decoded, decoded - started);

        if let Some(dir) = &shared.dump
            && last_dump.is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        {
            // Off the receive path, so dumping doesn't stall this stream.
            let (path, frame) = (dir.join(format!("window-{}.ppm", header.window)), bgrx.to_vec());
            let (width, height) = (header.width, header.height);
            tokio::task::spawn_blocking(move || write_ppm(&path, width, height, &frame));
            last_dump = Some(decoded);
        }
        if let Some(ui) = &shared.ui {
            let frame = UiEvent::Frame { id: header.window, width: header.width, height: header.height, bgrx: bgrx.to_vec() };
            let _ = ui.send_event(frame);
        }
    }
    Ok(())
}

/// Updates stats and closes the outstanding probe sample if this frame answers it.
fn record(shared: &Shared, header: &FrameHeader, decoded: Instant, decode_time: Duration) {
    let stats = &shared.stats;
    stats.frames.fetch_add(1, Relaxed);
    stats.bytes.fetch_add(header.payload_len as u64, Relaxed);
    stats.encode_us.fetch_add(header.encode_us as u64, Relaxed);
    stats.decode_us.fetch_add(decode_time.as_micros() as u64, Relaxed);
    let mut probe = shared.probe.lock().unwrap();
    if let Some((window, seq, sent)) = probe.pending
        && window == header.window
        && header.input_seq >= seq
    {
        probe.samples.push(decoded - sent);
        probe.pending = None;
    }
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
    loop {
        tick.tick().await;
        let s = &shared.stats;
        let frames = s.frames.swap(0, Relaxed);
        let bytes = s.bytes.swap(0, Relaxed);
        let (enc, dec) = (s.encode_us.swap(0, Relaxed), s.decode_us.swap(0, Relaxed));
        let secs = every.as_secs_f64();
        let avg = |us: u64| if frames > 0 { us as f64 / frames as f64 / 1000.0 } else { 0.0 };
        info!(
            "{:.1} fps | {:.0} kbit/s | encode {:.2} ms | decode {:.2} ms | rtt {:?}",
            frames as f64 / secs,
            bytes as f64 * 8.0 / 1000.0 / secs,
            avg(enc),
            avg(dec),
            conn.rtt(),
        );
    }
}

/// Sends `count` alternating keypresses ('a', Backspace) to the first window and
/// reports the time from sending each press to having decoded the first frame
/// the host committed after applying it. This covers both network directions,
/// the app's redraw, capture, encode and decode, but not display scanout.
async fn run_probe(shared: &Shared, out: &mpsc::UnboundedSender<ViewerMsg>, count: u32, interval: Duration) -> Result<()> {
    let window = loop {
        let first = shared.windows.lock().unwrap().first().copied();
        if let Some(id) = first {
            break id;
        }
        shared.frame_ready.notified().await;
    };
    out.send(ViewerMsg::Focus { window })?;
    info!(window, count, ?interval, "probe: typing");

    const KEY_A: u32 = 30;
    const KEY_BACKSPACE: u32 = 14;
    for i in 0..count {
        let seq = i as u64 + 1;
        let evdev = if i % 2 == 0 { KEY_A } else { KEY_BACKSPACE };
        shared.probe.lock().unwrap().start(Some((window, seq, Instant::now())));
        out.send(ViewerMsg::Key { window, evdev, pressed: true, seq })?;
        out.send(ViewerMsg::Key { window, evdev, pressed: false, seq })?;
        tokio::time::sleep(interval).await;
    }
    tokio::time::sleep(interval).await;

    let mut probe = shared.probe.lock().unwrap();
    probe.start(None);
    let mut samples = std::mem::take(&mut probe.samples);
    samples.sort();
    let pct = |p: f64| samples.get(((samples.len() as f64 - 1.0) * p).round() as usize).copied().unwrap_or_default();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    info!(
        "probe: {} samples, {} missed | p50 {:.1} ms | p95 {:.1} ms | p99 {:.1} ms | max {:.1} ms",
        samples.len(),
        probe.missed,
        ms(pct(0.50)),
        ms(pct(0.95)),
        ms(pct(0.99)),
        ms(samples.last().copied().unwrap_or_default()),
    );
    Ok(())
}
