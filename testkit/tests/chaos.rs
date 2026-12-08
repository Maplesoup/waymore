//! Chaos (Stage 2, "prove it works"): the network drops, the viewer's
//! address changes, a viewer dies mid-frame (or its process is killed:
//! needs `cargo build -p pw-probe`, skipped otherwise). Through the real adapters: a
//! libap app on the Unix socket, the session on its shell, and viewers over
//! QUIC on localhost through a UDP proxy that can drop everything or move the
//! viewer to a new address. The app must survive every case and the viewer
//! must end up with its latest picture.
//!
//! The idle timeout is 10 s (adapters/quic): an outage shorter than that is
//! ridden out on the same connection; a longer one ends it, and the viewer
//! attaches again. `a_minute_long_outage` runs the 60 s case by hand
//! (`--ignored`); in CI a 12 s outage stands in for it (the same path).
//!
//! With `volume`, the app also streams a second window of noise at about 60
//! frames a second, so moves and deaths happen with frames in flight.

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use pw_libap::{Connection, Event as AppEvent, InputEvent};
use pw_viewer_sdk::{Effect, Viewer};
use tokio::{net::UdpSocket, sync::watch};

const W: u32 = 64;
const H: u32 = 48;
/// The volume window: noise, every frame new (nothing to compress or cache).
const VW: u32 = 320;
const VH: u32 = 240;

fn noise(frame: u64) -> Vec<u8> {
    let mut x = frame.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..VW * VH)
        .flat_map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let b = x.to_le_bytes();
            [b[0], b[1], b[2], 0]
        })
        .collect()
}
const WAIT: Duration = Duration::from_secs(30);

fn picture(shade: u8) -> Vec<u8> {
    (0..W * H).flat_map(|i| [(i % 251) as u8, (i / W) as u8, shade, 0]).collect()
}

/// A UDP proxy between one viewer and the host: drops everything while
/// `dropping`, and `move_viewer` gives the viewer a new address as the host
/// sees it (a NAT rebinding, or Wi-Fi to mobile).
struct Proxy {
    addr: SocketAddr,
    dropping: Arc<AtomicBool>,
    rebind: watch::Sender<u64>,
}

impl Proxy {
    async fn start(host: SocketAddr) -> Proxy {
        let viewer_side = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let addr = viewer_side.local_addr().unwrap();
        let dropping = Arc::new(AtomicBool::new(false));
        let (rebind, mut rebinds) = watch::channel(0u64);
        let (drop1, side) = (dropping.clone(), viewer_side.clone());
        tokio::spawn(async move {
            let mut viewer: Option<SocketAddr> = None;
            let mut host_side = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            let mut down = vec![0u8; 65536];
            let mut up = vec![0u8; 65536];
            loop {
                tokio::select! {
                    got = side.recv_from(&mut down) => {
                        let Ok((n, from)) = got else { return };
                        viewer = Some(from);
                        if !drop1.load(Ordering::Relaxed) {
                            let _ = host_side.send_to(&down[..n], host).await;
                        }
                    }
                    got = host_side.recv_from(&mut up) => {
                        let Ok((n, _)) = got else { return };
                        if let (Some(v), false) = (viewer, drop1.load(Ordering::Relaxed)) {
                            let _ = side.send_to(&up[..n], v).await;
                        }
                    }
                    changed = rebinds.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        // A new socket: the host sees the viewer at a new address.
                        host_side = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
                    }
                }
            }
        });
        Proxy { addr, dropping, rebind }
    }

    fn drop_all(&self, on: bool) {
        self.dropping.store(on, Ordering::Relaxed);
    }

    fn move_viewer(&self) {
        self.rebind.send_modify(|n| *n += 1);
    }
}

/// A host wired as in host/src/main.rs, its socket and certificate in
/// `dir`, local viewers on `dir/viewer.sock`.
fn host(runtime: &tokio::runtime::Runtime, dir: &Path) -> SocketAddr {
    runtime.block_on(async {
        let (sink, events) = pw_session_shell::channel();
        let (apps, accept_apps) = pw_ap_socket::bind(&dir.join("host.sock"), sink.clone()).unwrap();
        let options = pw_quic::server::ServerOptions { new_coder: pw_fec_rs::ReedSolomon::default, sender: Default::default() };
        let (local, accept_local) = pw_vp_local::listen(&dir.join("viewer.sock"), sink.clone()).unwrap();
        let viewers = pw_quic::server::listen("127.0.0.1:0".parse().unwrap(), &dir.join("cert.der"), sink, options).unwrap();
        tokio::spawn(accept_apps);
        tokio::spawn(viewers.accept);
        tokio::spawn(accept_local);
        let session = pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory());
        tokio::spawn(pw_session_shell::run(session, events, apps, pw_session::ports::Joined(viewers.server, local)));
        viewers.local_addr
    })
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("pw-chaos-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The app: one window; each click is answered with a picture of the next
/// shade. Runs until told to stop; fails if the host ever goes away.
struct App {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<Result<(), String>>>,
}

impl App {
    fn start(socket: PathBuf) -> App {
        Self::start_with(socket, false)
    }

    /// With `volume`, streaming the noise window too.
    fn start_with(socket: PathBuf, volume: bool) -> App {
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let thread = thread::spawn(move || {
            let mut conn = Connection::connect_to(&socket, "org.waymore.ChaosTest").map_err(|e| e.to_string())?;
            let window = conn.create_window("Chaos", W, H).map_err(|e| e.to_string())?;
            let mut shade = 1u8;
            conn.commit(window, W, H, 1.0, &picture(shade), &[], 0).map_err(|e| e.to_string())?;
            let streaming = if volume { Some(conn.create_window("Volume", VW, VH).map_err(|e| e.to_string())?) } else { None };
            let (mut frame, mut next) = (0u64, Instant::now());
            while !stopping.load(Ordering::Relaxed) {
                if let Some(v) = streaming
                    && Instant::now() >= next
                {
                    frame += 1;
                    next += Duration::from_millis(16);
                    conn.commit(v, VW, VH, 1.0, &noise(frame), &[], 0).map_err(|e| e.to_string())?;
                }
                let wait = if streaming.is_some() { next.saturating_duration_since(Instant::now()) } else { Duration::from_millis(50) };
                match conn.wait_event(wait) {
                    Some(AppEvent::Input { serial, event: InputEvent::PointerButton { pressed: true, .. }, .. }) => {
                        shade += 1;
                        conn.commit(window, W, H, 1.0, &picture(shade), &[], serial).map_err(|e| e.to_string())?;
                    }
                    Some(AppEvent::Disconnected) => return Err("the app lost the host".into()),
                    _ => {}
                }
            }
            Ok(())
        });
        App { stop, thread: Some(thread) }
    }

    /// Stops it; its verdict (it must never have lost the host).
    fn finish(mut self) -> Result<(), String> {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take().unwrap().join().map_err(|_| "the app panicked".to_string())?
    }
}

/// A viewer core over one connection.
struct Watcher {
    host: pw_quic::client::HostConnection,
    viewer: Viewer<pw_codec_zstd::Zstd>,
    window: Option<pw_proto::vp::WindowId>,
    /// Pictures shown of the other windows (the volume window's).
    others: usize,
}

impl Watcher {
    async fn attach(addr: SocketAddr, cert: &Path) -> Watcher {
        let host = pw_quic::client::connect(addr, &std::fs::read(cert).unwrap(), pw_fec_rs::ReedSolomon::default).await.unwrap();
        let viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
        host.outgoing.send(viewer.hello("chaos")).unwrap();
        Watcher { host, viewer, window: None, others: 0 }
    }

    /// Handles messages until the window shows a whole picture of the app's
    /// (Some(its shade)), the connection ends (None) or the deadline passes.
    async fn next_shade(&mut self, deadline: tokio::time::Instant) -> Result<Option<u8>, String> {
        loop {
            let msg = match tokio::time::timeout_at(deadline, self.host.incoming.recv()).await {
                Err(_) => return Err("no picture in time".into()),
                Ok(None) => return Ok(None),
                Ok(Some(msg)) => msg,
            };
            let mut shown = None;
            for effect in self.viewer.handle(msg).map_err(|e| e.to_string())? {
                match effect {
                    Effect::Send(m) => {
                        let _ = self.host.outgoing.send(m);
                    }
                    Effect::WindowAdded(id) if self.viewer.window(id).is_some_and(|w| w.title == "Chaos") => self.window = Some(id),
                    Effect::Present(id) if Some(id) != self.window => self.others += 1,
                    Effect::Present(id) => {
                        let p = self.viewer.window(id).and_then(|w| w.picture.as_ref()).ok_or("a picture")?;
                        let shade = p.pixels.get(2).copied().unwrap_or(0);
                        if *p.pixels == picture(shade) {
                            shown = Some(shade);
                        }
                    }
                    _ => {}
                }
            }
            if shown.is_some() {
                return Ok(shown);
            }
        }
    }

    /// Until the window's picture is `shade` (Ok(true)), the connection ends
    /// (Ok(false)) or time runs out.
    async fn until_shade(&mut self, shade: u8, within: Duration) -> Result<bool, String> {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            match self.next_shade(deadline).await.map_err(|e| format!("{e} (waiting for shade {shade})"))? {
                Some(s) if s == shade => return Ok(true),
                Some(_) => {}
                None => return Ok(false),
            }
        }
    }

    /// Clicks the window (the app answers with the next shade).
    fn click(&mut self) {
        let window = self.window.expect("a window");
        for event in [InputEvent::PointerMotion { x: 1.0, y: 1.0 }, InputEvent::PointerButton { button: 0, pressed: true }] {
            let _ = self.host.outgoing.send(self.viewer.input(window, event));
        }
    }
}

/// The app's picture through a proxy; the network drops for `outage`, and
/// the app redraws meanwhile (a click sent just before); afterwards the
/// viewer has the new picture, on the same connection if the outage was
/// short, else on a new one. Returns whether it had to attach again.
fn outage(name: &str, outage: Duration) -> bool {
    let dir = temp_dir(name);
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir);
    let app = App::start(dir.join("host.sock"));
    let cert = dir.join("cert.der");
    let reattached = runtime.block_on(async {
        let proxy = Proxy::start(addr).await;
        let mut watcher = Watcher::attach(proxy.addr, &cert).await;
        assert!(watcher.until_shade(1, WAIT).await.unwrap(), "the first picture");
        proxy.drop_all(true);
        // Input during the outage waits in the viewer's stream; the app answers when it lands.
        watcher.click();
        tokio::time::sleep(outage).await;
        proxy.drop_all(false);
        match watcher.until_shade(2, WAIT).await.unwrap() {
            true => false,
            false => {
                // The connection ended: attach again (as run_reconnecting does) and click again.
                // The click may have died with the connection: whichever picture the app has now.
                let mut again = Watcher::attach(proxy.addr, &cert).await;
                let deadline = tokio::time::Instant::now() + WAIT;
                let shade = again.next_shade(deadline).await.unwrap().expect("the window again after reattaching");
                again.click();
                assert!(again.until_shade(shade + 1, WAIT).await.unwrap(), "input after reattaching");
                true
            }
        }
    });
    app.finish().expect("the app survived");
    let _ = std::fs::remove_dir_all(&dir);
    reattached
}

#[test]
fn a_five_second_outage_is_ridden_out_on_the_same_connection() {
    let started = Instant::now();
    assert!(!outage("five", Duration::from_secs(5)), "the connection survived");
    println!("chaos: 5 s outage ridden out, {:?} in all", started.elapsed());
}

#[test]
fn an_outage_past_the_idle_timeout_ends_in_a_reattach_and_the_app_lives() {
    assert!(outage("long", Duration::from_secs(12)), "a new connection after the idle timeout");
}

#[test]
#[ignore]
fn a_minute_long_outage() {
    assert!(outage("minute", Duration::from_secs(60)));
}

#[test]
fn the_viewers_address_changing_keeps_the_connection() {
    let dir = temp_dir("move");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir);
    let app = App::start(dir.join("host.sock"));
    let cert = dir.join("cert.der");
    runtime.block_on(async {
        let proxy = Proxy::start(addr).await;
        let mut watcher = Watcher::attach(proxy.addr, &cert).await;
        assert!(watcher.until_shade(1, WAIT).await.unwrap(), "the first picture");
        for shade in 2..=4 {
            proxy.move_viewer();
            watcher.click();
            assert!(watcher.until_shade(shade, Duration::from_secs(5)).await.unwrap(), "shade {shade} on the same connection after moving");
        }
    });
    app.finish().expect("the app survived");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_viewer_dying_mid_frame_leaves_the_app_and_the_next_viewer_its_window() {
    let dir = temp_dir("die");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir);
    let app = App::start(dir.join("host.sock"));
    let cert = dir.join("cert.der");
    runtime.block_on(async {
        // The first viewer clicks, then vanishes without a word while the
        // redraw is on its way (its proxy stops forwarding: no close reaches the host).
        let proxy = Proxy::start(addr).await;
        let mut first = Watcher::attach(proxy.addr, &cert).await;
        assert!(first.until_shade(1, WAIT).await.unwrap(), "the first picture");
        first.click();
        proxy.drop_all(true);
        drop(first);
        // Another viewer attaches straight away, while the host still holds the
        // dead one's connection (until the idle timeout): it gets the latest
        // picture (the redraw, if the click got out before the network went),
        // and its input works.
        let mut second = Watcher::attach(addr, &cert).await;
        let shade = second.next_shade(tokio::time::Instant::now() + WAIT).await.unwrap().expect("the window");
        assert!(shade == 1 || shade == 2, "shade {shade}");
        second.click();
        assert!(second.until_shade(shade + 1, Duration::from_secs(5)).await.unwrap(), "input from the new viewer, promptly");
    });
    app.finish().expect("the app survived");
    let _ = std::fs::remove_dir_all(&dir);
}

/// An IP change at volume: the viewer moves three times while the noise
/// window streams at ~60 fps. Each time the same connection carries on:
/// noise frames keep arriving and a click is answered.
#[test]
fn the_viewers_address_changing_while_frames_stream_keeps_them_coming() {
    let dir = temp_dir("move-volume");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir);
    let app = App::start_with(dir.join("host.sock"), true);
    let cert = dir.join("cert.der");
    runtime.block_on(async {
        let proxy = Proxy::start(addr).await;
        let mut watcher = Watcher::attach(proxy.addr, &cert).await;
        assert!(watcher.until_shade(1, WAIT).await.unwrap(), "the first picture");
        for shade in 2..=4 {
            // Frames streaming before the move...
            let before = watcher.others;
            tokio::time::timeout(Duration::from_secs(5), async {
                while watcher.others < before + 5 {
                    let deadline = tokio::time::Instant::now() + Duration::from_millis(100);
                    let _ = watcher.next_shade(deadline).await;
                }
            })
            .await
            .expect("noise frames streaming");
            proxy.move_viewer();
            watcher.click();
            assert!(watcher.until_shade(shade, Duration::from_secs(5)).await.unwrap(), "shade {shade} on the same connection after moving");
        }
        // ...and after the last.
        let before = watcher.others;
        tokio::time::timeout(Duration::from_secs(5), async {
            while watcher.others < before + 5 {
                let _ = watcher.next_shade(tokio::time::Instant::now() + Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("noise frames streaming after the moves");
        println!("chaos: {} noise frames shown across three moves", watcher.others);
    });
    app.finish().expect("the app survived");
    let _ = std::fs::remove_dir_all(&dir);
}

fn probe_binary() -> Option<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent()?.to_path_buf();
    ["debug", "release"].iter().map(|p| root.join("target").join(p).join("pw-probe")).find(|p| p.exists())
}

/// The viewer's own process killed (SIGKILL) while it types and noise
/// frames stream to it, over QUIC and over the local socket: nothing says
/// goodbye. The app lives, and the next viewer gets the window and drives it.
#[test]
fn a_viewer_process_killed_mid_frame_leaves_the_app_and_the_next_viewer_its_window() {
    let Some(probe) = probe_binary() else { return println!("chaos: pw-probe isn't built (cargo build -p pw-probe): skipped") };
    let dir = temp_dir("kill");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir);
    let app = App::start_with(dir.join("host.sock"), true);
    let cert = dir.join("cert.der");
    let mut shade = 1;
    for (round, local) in [false, true].into_iter().enumerate() {
        let home = dir.join(format!("home{round}"));
        std::fs::create_dir_all(&home).unwrap();
        let mut cmd = std::process::Command::new(&probe);
        if local {
            cmd.arg("--local").arg("--local-socket").arg(dir.join("viewer.sock"));
        } else {
            cmd.arg("--connect").arg(addr.to_string()).arg("--cert").arg(&cert);
        }
        let log = dir.join(format!("probe{round}.log"));
        let mut child = cmd
            .args(["--count", "100000", "--interval-ms", "5", "--warmup-secs", "0"])
            .envs([("HOME", &home), ("XDG_RUNTIME_DIR", &home), ("XDG_CONFIG_HOME", &home)])
            .stdout(std::fs::File::create(&log).unwrap())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        // Typing, with frames streaming to it.
        let started = Instant::now();
        while !std::fs::read_to_string(&log).unwrap_or_default().contains("typing") {
            assert!(child.try_wait().unwrap().is_none(), "the probe stopped: {}", std::fs::read_to_string(&log).unwrap_or_default());
            assert!(started.elapsed() < WAIT, "the probe never saw the window: {}", std::fs::read_to_string(&log).unwrap_or_default());
            thread::sleep(Duration::from_millis(20));
        }
        thread::sleep(Duration::from_millis(500));
        child.kill().unwrap();
        child.wait().unwrap();
        runtime.block_on(async {
            let mut next = Watcher::attach(addr, &cert).await;
            let seen = next.next_shade(tokio::time::Instant::now() + WAIT).await.unwrap().expect("the window");
            assert_eq!(seen, shade, "the latest picture (local: {local})");
            next.click();
            shade += 1;
            assert!(
                next.until_shade(shade, Duration::from_secs(5)).await.unwrap(),
                "input from the next viewer, promptly (local: {local})"
            );
            next.host.close();
        });
    }
    app.finish().expect("the app survived");
    let _ = std::fs::remove_dir_all(&dir);
}
