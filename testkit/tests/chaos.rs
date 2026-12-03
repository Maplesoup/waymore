//! Chaos (Stage 2, "prove it works"): the network drops, the viewer's
//! address changes, a viewer dies mid-frame. Through the real adapters: a
//! libap app on the Unix socket, the session on its shell, and viewers over
//! QUIC on localhost through a UDP proxy that can drop everything or move the
//! viewer to a new address. The app must survive every case and the viewer
//! must end up with its latest picture.
//!
//! The idle timeout is 10 s (adapters/quic): an outage shorter than that is
//! ridden out on the same connection; a longer one ends it, and the viewer
//! attaches again. `a_minute_long_outage` runs the 60 s case by hand
//! (`--ignored`); in CI a 12 s outage stands in for it (the same path).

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

/// A host wired as in host/src/main.rs, its socket and certificate in `dir`.
fn host(runtime: &tokio::runtime::Runtime, dir: &Path) -> SocketAddr {
    runtime.block_on(async {
        let (sink, events) = pw_session_shell::channel();
        let (apps, accept_apps) = pw_ap_socket::bind(&dir.join("host.sock"), sink.clone()).unwrap();
        let options = pw_quic::server::ServerOptions { new_coder: pw_fec_rs::ReedSolomon::default, sender: Default::default() };
        let viewers = pw_quic::server::listen("127.0.0.1:0".parse().unwrap(), &dir.join("cert.der"), sink, options).unwrap();
        tokio::spawn(accept_apps);
        tokio::spawn(viewers.accept);
        let session = pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory());
        tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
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
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let thread = thread::spawn(move || {
            let mut conn = Connection::connect_to(&socket, "org.waymore.ChaosTest").map_err(|e| e.to_string())?;
            let window = conn.create_window("Chaos", W, H).map_err(|e| e.to_string())?;
            let mut shade = 1u8;
            conn.commit(window, W, H, 1.0, &picture(shade), &[], 0).map_err(|e| e.to_string())?;
            while !stopping.load(Ordering::Relaxed) {
                match conn.wait_event(Duration::from_millis(50)) {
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
}

impl Watcher {
    async fn attach(addr: SocketAddr, cert: &Path) -> Watcher {
        let host = pw_quic::client::connect(addr, &std::fs::read(cert).unwrap(), pw_fec_rs::ReedSolomon::default).await.unwrap();
        let viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
        host.outgoing.send(viewer.hello("chaos")).unwrap();
        Watcher { host, viewer, window: None }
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
                    Effect::WindowAdded(id) => self.window = Some(id),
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
