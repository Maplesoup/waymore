//! Toolkit backends (Stage 3), end to end: a test app on each, a host, and
//! a viewer core over QUIC. Its picture arrives, clicks, keys, text and the
//! wheel reach it, and a viewer's close quits it.
//!
//! - **SDL** (`backends/sdl`): the checkers app on SDL built with the waymore
//!   driver; then the same app on the system's SDL through the Wayland
//!   bridge must give the identical picture (the plan's "same test apps
//!   natively and bridged" gate). Needs `backends/sdl/build.sh` run, and the
//!   bridge built for the second half.
//! - **cpal** (`backends/cpal`): pw-cpal's host, playing to the driving
//!   viewer and recording its microphone. Needs
//!   `cargo build -p pw-cpal --examples`.
//! - **winit** (`backends/winit`): the same checkers on winit's API through
//!   pw-winit, which must draw what SDL's does, pixel for pixel. Needs
//!   `cargo build -p pw-winit --example checkers`.
//!
//! - **SDL audio**: SDL's tone app on the waymore audio driver; the viewer
//!   that drives gets the stream and its packets decode to the tone.
//!
//! Each skips what isn't built.

use std::{
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use pw_proto::common::{ConstraintKind, InputEvent, Key, TextEdit};
use pw_testkit::process::Running;
use pw_viewer_sdk::{Effect, Viewer};

const GIVE_UP: Duration = Duration::from_secs(15);

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

fn bridge() -> Option<PathBuf> {
    ["debug", "release"].iter().map(|p| root().join("target").join(p).join("pw-bridge-wayland")).find(|p| p.exists())
}

type Picture = (u32, u32, Vec<u8>);

/// A host on `dir/host.sock`, a viewer core attached over QUIC.
struct Rig {
    runtime: tokio::runtime::Runtime,
    host: pw_quic::client::HostConnection,
    viewer: Viewer<pw_codec_zstd::Zstd>,
    window: Option<pw_proto::vp::WindowId>,
    socket: PathBuf,
    /// The last cursor the viewer was told of ([`Rig::until_tree`]).
    cursor: Option<pw_proto::common::Cursor>,
    /// Bytes of messages the viewer received in [`Rig::until`], encoded
    /// (the session's bandwidth to it, before the transport's own).
    received: u64,
    /// Its runtime's threads' name, its own among the tests' ([`Rig::usage`]).
    threads: String,
}

/// Rigs made so far, naming each one's threads.
static RIGS: AtomicUsize = AtomicUsize::new(0);

impl Rig {
    fn start(dir: &Path) -> Rig {
        Rig::granted(dir, &[])
    }

    /// As [`Rig::start`], with these apps granted these capabilities.
    fn granted(dir: &Path, grants: &[(&str, pw_proto::common::Capability)]) -> Rig {
        Rig::new(dir, grants, false)
    }

    /// As [`Rig::start`], the host reading apps' GPU buffers.
    fn gpu(dir: &Path) -> Rig {
        Rig::new(dir, &[], true)
    }

    fn new(dir: &Path, grants: &[(&str, pw_proto::common::Capability)], gpu: bool) -> Rig {
        let grants: Vec<_> = grants.iter().map(|(app, c)| (app.to_string(), *c)).collect();
        let (socket, cert) = (dir.join("host.sock"), dir.join("cert.der"));
        let threads = format!("rig{}", RIGS.fetch_add(1, Ordering::Relaxed));
        let runtime = tokio::runtime::Builder::new_multi_thread().thread_name(&threads).enable_all().build().unwrap();
        let (host, viewer) = runtime.block_on(async {
            let (sink, events) = pw_session_shell::channel();
            let (apps, accept_apps) = pw_ap_socket::bind_with(&socket, sink.clone(), gpu).unwrap();
            let options = pw_quic::server::ServerOptions { new_coder: pw_fec_rs::ReedSolomon::default, sender: Default::default() };
            let viewers = pw_quic::server::listen("127.0.0.1:0".parse().unwrap(), &cert, sink, options).unwrap();
            tokio::spawn(accept_apps);
            tokio::spawn(viewers.accept);
            // Files pasted from the device go to the rig's own folder (draft 47).
            let transfers = pw_device_file::TransferDir::at(dir.join("transfers"));
            let root = transfers.root().to_str().unwrap().to_string();
            let session = pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory())
                .with_audio(pw_codec_opus::Opus)
                .with_permissions(pw_session::Permissions::new(grants))
                .with_gpu_formats(apps.gpu_formats())
                .with_transfers(root, pw_files::Limits::default())
                .with_file_serving();
            let store = pw_device_file::StateFiles::new(dir.join("state")).with_transfers(transfers);
            tokio::spawn(pw_session_shell::run_with_store(session, events, apps, viewers.server, store));
            let host = pw_quic::client::connect(viewers.local_addr, &std::fs::read(&cert).unwrap(), pw_fec_rs::ReedSolomon::default)
                .await
                .unwrap();
            let viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
            host.outgoing.send(viewer.hello("sdl")).unwrap();
            (host, viewer)
        });
        Rig { runtime, host, viewer, window: None, socket, cursor: None, received: 0, threads }
    }

    /// The host's and the viewer core's usage: this process's, but CPU only
    /// on the rig's runtime's threads and the calling thread (which runs
    /// the viewer core), not the other tests running beside it.
    fn usage(&self) -> Usage {
        let schedstat = |task: &Path| -> u64 {
            let stat = std::fs::read_to_string(task.join("schedstat")).unwrap_or_default();
            stat.split_whitespace().next().and_then(|v| v.parse().ok()).unwrap_or(0)
        };
        let tasks = std::fs::read_dir("/proc/self/task").into_iter().flatten().flatten().map(|t| t.path());
        let rig: u64 = tasks
            .filter(|t| std::fs::read_to_string(t.join("comm")).is_ok_and(|c| c.trim_end() == self.threads))
            .map(|t| schedstat(&t))
            .sum();
        Usage { cpu_ns: rig + schedstat(Path::new("/proc/thread-self")), ..usage("self") }
    }

    /// Runs the viewer until `done` says so of the first window's picture,
    /// or it settles for `settle` (with `settle` set), or time's up.
    fn until(&mut self, settle: Option<Duration>, mut done: impl FnMut(&Picture) -> bool) -> Option<Picture> {
        let Rig { runtime, host, viewer, window, received, .. } = self;
        runtime.block_on(async {
            let (started, mut changed) = (Instant::now(), Instant::now());
            while started.elapsed() < GIVE_UP {
                if let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(50), host.incoming.recv()).await {
                    *received += pw_proto::Message::encode_sized(&msg, |len, _| len) as u64;
                    for effect in viewer.handle(msg).ok()? {
                        match effect {
                            Effect::Send(m) => host.outgoing.send(m).ok()?,
                            Effect::Present(id) if window.is_none_or(|w| w == id) => {
                                *window = Some(id);
                                changed = Instant::now();
                            }
                            _ => {}
                        }
                    }
                }
                let picture = window.and_then(|w| viewer.window(w)).and_then(|w| w.picture.clone());
                if let Some(p) = picture.map(|p| (p.width, p.height, p.pixels.to_vec()))
                    && (done(&p) || settle.is_some_and(|s| changed.elapsed() > s))
                {
                    return Some(p);
                }
            }
            None
        })
    }

    /// Runs the viewer for `time`, whatever comes.
    fn pump(&mut self, time: Duration) {
        let Rig { runtime, host, viewer, .. } = self;
        runtime.block_on(async {
            let deadline = tokio::time::Instant::now() + time;
            while let Ok(Some(msg)) = tokio::time::timeout_at(deadline, host.incoming.recv()).await {
                for effect in viewer.handle(msg).unwrap() {
                    if let Effect::Send(m) = effect {
                        let _ = host.outgoing.send(m);
                    }
                }
            }
        });
    }

    fn input(&mut self, event: InputEvent) {
        let msg = self.viewer.input(self.window.unwrap(), event);
        self.host.outgoing.send(msg).unwrap();
    }

    fn send(&mut self, msg: pw_proto::vp::ViewerMessage) {
        self.host.outgoing.send(msg).unwrap();
    }

    /// Runs the viewer until `step` is done with an effect, or with none
    /// (between them), or time's up; answers the broker's reads of the
    /// device with `answer`.
    fn serve(&mut self, answer: &[u8], mut step: Step<'_>) -> bool {
        let Rig { runtime, host, viewer, .. } = self;
        runtime.block_on(async {
            let started = Instant::now();
            while started.elapsed() < GIVE_UP {
                let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(50), host.incoming.recv()).await else {
                    if step(None) {
                        return true;
                    }
                    continue;
                };
                for effect in viewer.handle(msg).unwrap() {
                    match &effect {
                        Effect::Send(m) => host.outgoing.send(m.clone()).unwrap(),
                        Effect::ClipboardRequest { request, .. } => {
                            // In parts past one message (draft 46).
                            let data = Some(bytes::Bytes::copy_from_slice(answer));
                            for m in viewer.clipboard_answer(*request, data) {
                                host.outgoing.send(m).unwrap();
                            }
                        }
                        _ => {}
                    }
                    if step(Some(&effect)) {
                        return true;
                    }
                }
            }
            false
        })
    }

    /// Runs the viewer until `done` says so of the first window's
    /// accessibility tree, or time's up.
    fn until_tree(&mut self, mut done: impl FnMut(&pw_viewer_sdk::A11yTree) -> bool) -> bool {
        let Rig { runtime, host, viewer, window, cursor, .. } = self;
        runtime.block_on(async {
            let started = Instant::now();
            while started.elapsed() < GIVE_UP {
                if let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(50), host.incoming.recv()).await {
                    for effect in viewer.handle(msg).unwrap() {
                        match effect {
                            Effect::Send(m) => host.outgoing.send(m).unwrap(),
                            Effect::Present(id) if window.is_none() => *window = Some(id),
                            Effect::Cursor { cursor: c, .. } => *cursor = Some(c),
                            _ => {}
                        }
                    }
                }
                if window.and_then(|w| viewer.window(w)).is_some_and(|w| done(&w.a11y)) {
                    return true;
                }
            }
            false
        })
    }

    /// Serves (as [`Rig::serve`]) until the app says `want`.
    fn serve_until_line(&mut self, rx: &mpsc::Receiver<String>, answer: &[u8], want: &str) {
        let mut said = Vec::new();
        let heard = self.serve(
            answer,
            Box::new(|_| {
                said.extend(rx.try_iter());
                said.iter().any(|l| l == want)
            }),
        );
        assert!(heard, "the app never said {want:?}; it said {said:?}");
    }

    /// Reads `selection` as `mime` on the device: its data.
    fn read(&mut self, request: u32, selection: pw_proto::common::Selection, mime: &str) -> Option<bytes::Bytes> {
        let msg = self.viewer.clipboard_read(request, selection, mime.into());
        self.send(msg);
        let mut got = None;
        let answered = self.serve(
            b"",
            Box::new(
                |e| matches!(e, Some(Effect::ClipboardContents { request: r, data }) if *r == request && { got = data.clone(); true }),
            ),
        );
        assert!(answered, "the {selection:?} read answered");
        got
    }
}

/// Clicks the middle of each square in row `row` in turn; the median time
/// from the click being sent to the viewer's picture showing it red.
fn click_latency(rig: &mut Rig, row: u32) -> Duration {
    let mut times = Vec::new();
    for column in 0..10 {
        let (x, y) = (column * 16 + 8, row * 16 + 8);
        let sent = Instant::now();
        rig.input(InputEvent::PointerMotion { x: f64::from(x), y: f64::from(y) });
        rig.input(InputEvent::PointerButton { button: 0, pressed: true });
        rig.input(InputEvent::PointerButton { button: 0, pressed: false });
        rig.until(None, |p| rgb(p, x, y) == RED).expect("the click drawn");
        times.push(sent.elapsed());
    }
    times.sort();
    times[times.len() / 2]
}

/// The pixel at `x`, `y` as RGB.
fn rgb((w, _, bgrx): &Picture, x: u32, y: u32) -> [u8; 3] {
    let i = ((y * w + x) * 4) as usize;
    [bgrx[i + 2], bgrx[i + 1], bgrx[i]]
}

const LIGHT: [u8; 3] = [0xe0, 0xe0, 0xd0];
const DARK: [u8; 3] = [0x30, 0x40, 0x60];
const RED: [u8; 3] = [0xff, 0, 0];

/// The app's stdout, line by line.
fn lines(child: &mut Running) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    let out = child.stdout().expect("piped stdout");
    std::thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    rx
}

fn expect_line(rx: &mpsc::Receiver<String>, want: &str) {
    let started = Instant::now();
    let mut seen = Vec::new();
    while started.elapsed() < GIVE_UP {
        if let Ok(line) = rx.recv_timeout(Duration::from_millis(100)) {
            if line == want {
                return;
            }
            seen.push(line);
        }
    }
    panic!("the app never said {want:?}; it said {seen:?}");
}

#[test]
fn an_sdl_app_runs_natively_on_the_host_and_matches_itself_through_the_bridge() {
    let sdl = root().join("target/sdl");
    let app = sdl.join("checkers");
    if !app.exists() {
        return println!("sdl: SDL with the waymore driver isn't built (backends/sdl/build.sh): skipped");
    }
    let dir = std::env::temp_dir().join(format!("pwsdl{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Natively: SDL straight to the host.
    let native = {
        let mut rig = Rig::start(&dir.join("native").tap_mkdir());
        let mut cmd = Command::new(&app);
        cmd.env("SDL_VIDEO_DRIVER", "waymore")
            .env("POST_WAYLAND_SOCKET", &rig.socket)
            .env("XDG_RUNTIME_DIR", dir.join("native"))
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = Running::spawn(cmd).unwrap();
        let rx = lines(&mut child);
        expect_line(&rx, "ready waymore 160 128");
        let first = rig.until(None, |p| p.0 == 160 && p.1 == 128 && rgb(p, 0, 0) == LIGHT).expect("the picture");
        assert_eq!((rgb(&first, 0, 0), rgb(&first, 16, 0), rgb(&first, 16, 16)), (LIGHT, DARK, LIGHT), "checkers");
        // A click paints its square red.
        rig.input(InputEvent::PointerMotion { x: 40.5, y: 70.5 });
        rig.input(InputEvent::PointerButton { button: 0, pressed: true });
        rig.input(InputEvent::PointerButton { button: 0, pressed: false });
        expect_line(&rx, "click 40 70 1");
        let clicked = rig.until(None, |p| rgb(p, 40, 70) == RED).expect("the click drawn");
        assert_eq!((rgb(&clicked, 32, 64), rgb(&clicked, 47, 79), rgb(&clicked, 48, 64)), (RED, RED, DARK), "one square");
        // Keys by W3C code, text from the input method, the wheel.
        let key = |pressed| InputEvent::Key(Key { code: "KeyQ".into(), key: "q".into(), pressed, ..Default::default() });
        rig.input(key(true));
        rig.input(key(false));
        expect_line(&rx, "key Q");
        rig.input(InputEvent::Text(TextEdit::commit(0, "é")));
        expect_line(&rx, "text é");
        rig.input(InputEvent::Scroll { dx: 0.0, dy: -40.0 });
        expect_line(&rx, "wheel 1");
        // The desktop's keyboard focus (draft 37): taken away, and back.
        rig.input(InputEvent::KeyboardFocus { focused: false });
        expect_line(&rx, "focus lost");
        rig.input(InputEvent::KeyboardFocus { focused: true });
        expect_line(&rx, "focus gained");
        let latency = click_latency(&mut rig, 6);
        println!("sdl: native: click to picture, median of 10: {latency:?}");
        (first, rig, child, rx)
    };
    // Measured beside the bridged app, then closed (`closed`).
    let (native, mut native_rig, native_child, native_rx) = native;

    // Through the bridge: the same app on the system's SDL, as a Wayland client.
    let system = sdl.join("checkers-system");
    let Some(bridge) = bridge() else {
        closed(&mut native_rig, &native_rx);
        return println!("sdl: the bridge isn't built (cargo build -p pw-bridge-wayland): the bridged half skipped");
    };
    let case = dir.join("bridged").tap_mkdir();
    let mut rig = Rig::start(&case);
    let Some(bus) = pw_testkit::bus::PrivateBus::start(&case) else {
        closed(&mut native_rig, &native_rx);
        return println!("sdl: no dbus-daemon: the bridged half skipped");
    };
    let mut cmd = Command::new(bridge);
    bus.apply(&mut cmd);
    // The bridge's Wayland socket, and its app's, in the case's own runtime
    // directory (never the desktop's; and there may be none).
    cmd.env("XDG_RUNTIME_DIR", &case)
        .env_remove("WAYLAND_DISPLAY")
        .arg("--socket")
        .arg(&rig.socket)
        .args(["--x11", "off", "--"])
        .arg(&system)
        .env("SDL_VIDEO_DRIVER", "wayland")
        .env("SDL_VIDEO_WAYLAND_ALLOW_LIBDECOR", "0")
        .env_remove("POST_WAYLAND_SOCKET")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let bridge_process = Running::spawn(cmd).unwrap();
    let bridged = rig.until(Some(Duration::from_millis(1000)), |_| false).expect("a bridged picture");
    assert_eq!((bridged.0, bridged.1), (native.0, native.1), "the same size");
    let differ = bridged.2.as_chunks::<4>().0.iter().zip(native.2.as_chunks::<4>().0).filter(|(a, b)| a[..3] != b[..3]).count();
    assert_eq!(differ, 0, "pixels differ between native and bridged");
    // SDL on Wayland ignores the click that gives its window focus (unless
    // SDL_HINT_MOUSE_FOCUS_CLICKTHROUGH): one first, as a user would.
    rig.input(InputEvent::PointerMotion { x: 8.0, y: 120.0 });
    rig.input(InputEvent::PointerButton { button: 0, pressed: true });
    rig.input(InputEvent::PointerButton { button: 0, pressed: false });
    rig.until(Some(Duration::from_millis(300)), |_| false);
    let latency = click_latency(&mut rig, 6);
    println!("sdl: bridged: click to picture, median of 10: {latency:?}");
    let (native_costs, bridged_costs) = measured_in_turns((&mut native_rig, native_child.id()), (&mut rig, bridge_process.id()), "sdl");
    closed(&mut native_rig, &native_rx);
    native_beats_bridged(native_costs, bridged_costs);
    let _ = std::fs::remove_dir_all(&dir);
}

/// What a process tree has used: CPU (ns on CPU, every thread, from
/// schedstat), resident memory now (KiB) and bytes written by syscalls.
#[derive(Clone, Copy, Debug, Default)]
struct Usage {
    cpu_ns: u64,
    rss_kib: u64,
    written: u64,
}

/// Added up: CPU and bytes written summed, memory the later's.
impl std::ops::AddAssign for Usage {
    fn add_assign(&mut self, later: Usage) {
        (self.cpu_ns, self.rss_kib, self.written) = (self.cpu_ns + later.cpu_ns, later.rss_kib, self.written + later.written);
    }
}

impl std::ops::Sub for Usage {
    type Output = Usage;
    fn sub(self, before: Usage) -> Usage {
        Usage {
            cpu_ns: self.cpu_ns.saturating_sub(before.cpu_ns),
            rss_kib: self.rss_kib,
            written: self.written.saturating_sub(before.written),
        }
    }
}

/// `pid` and its descendants' usage (`pid` "self": this process alone).
fn usage(pid: &str) -> Usage {
    let proc = Path::new("/proc").join(pid);
    let mut u = Usage::default();
    let tasks = std::fs::read_dir(proc.join("task")).into_iter().flatten().flatten();
    let mut children = Vec::new();
    for task in tasks {
        let stat = std::fs::read_to_string(task.path().join("schedstat")).unwrap_or_default();
        u.cpu_ns += stat.split_whitespace().next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        let kids = std::fs::read_to_string(task.path().join("children")).unwrap_or_default();
        children.extend(kids.split_whitespace().map(str::to_string));
    }
    let field = |file: &str, name: &str| {
        std::fs::read_to_string(proc.join(file))
            .unwrap_or_default()
            .lines()
            .find_map(|l| l.strip_prefix(name).and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok()))
            .unwrap_or(0)
    };
    u.rss_kib = field("status", "VmRSS:");
    u.written = field("io", "wchar:");
    if pid != "self" {
        for child in children {
            let c = usage(&child);
            (u.cpu_ns, u.rss_kib, u.written) = (u.cpu_ns + c.cpu_ns, u.rss_kib + c.rss_kib, u.written + c.written);
        }
    }
    u
}

/// The click workload's costs on both paths: the app side (`pid`'s tree:
/// the app, or the bridge and the app) and the rig (the host and the
/// viewer core). Measured in turns, a row of ten clicks on each path five
/// times over, so the machine's load, which changes CPU time and latency
/// alike, weighs on both: measured one after the other, a busier second
/// made the first look a quarter dearer than the same work.
fn measured_in_turns(native: (&mut Rig, u32), bridged: (&mut Rig, u32), label: &str) -> (Costs, Costs) {
    let mut paths = [native, bridged];
    let mut costs = [Costs::default(); 2];
    let mut times = [Vec::new(), Vec::new()];
    for row in 1..6 {
        for ((rig, pid), (costs, times)) in paths.iter_mut().zip(costs.iter_mut().zip(&mut times)) {
            let (app0, host0, bytes0) = (usage(&pid.to_string()), rig.usage(), rig.received);
            times.push(click_latency(rig, row));
            costs.app += usage(&pid.to_string()) - app0;
            costs.host += rig.usage() - host0;
            costs.sent += rig.received - bytes0;
        }
    }
    for (path, (costs, times)) in ["native", "bridged"].iter().zip(costs.iter_mut().zip(&mut times)) {
        times.sort();
        costs.latency = times[times.len() / 2];
        println!(
            "{label}: {path}: 50 clicks: median of medians {:?}; app side {:.1} ms CPU, {} KiB resident, {} KiB written; host and viewer {:.1} ms CPU; {} bytes to the viewer",
            costs.latency,
            costs.app.cpu_ns as f64 / 1e6,
            costs.app.rss_kib,
            costs.app.written / 1024,
            costs.host.cpu_ns as f64 / 1e6,
            costs.sent
        );
    }
    (costs[0], costs[1])
}

/// The viewer closes the app on `rig` (its stdout `rx`): it quits.
/// The icon of the rig's window (draft 45), once it has one.
fn icon_of(rig: &mut Rig) -> pw_proto::common::IconImage {
    let window = rig.window.expect("a window");
    while rig.viewer.window(window).is_none_or(|w| w.icon.images.is_empty()) {
        assert!(rig.serve(b"", Box::new(|e| matches!(e, Some(Effect::WindowChanged(_))))), "the window's icon");
    }
    rig.viewer.window(window).unwrap().icon.images[0].clone()
}

fn closed(rig: &mut Rig, rx: &mpsc::Receiver<String>) {
    let close = rig.viewer.close(rig.window.unwrap());
    rig.host.outgoing.send(close).unwrap();
    expect_line(rx, "quit");
}

/// Stage 3: native is equal or better on every metric (latency, CPU,
/// memory, bandwidth), with room for noise in time and CPU on a shared
/// machine.
fn native_beats_bridged(n: Costs, b: Costs) {
    assert!(n.latency <= b.latency + b.latency / 10, "native click latency {:?} against bridged {:?}", n.latency, b.latency);
    assert!(n.app.cpu_ns <= b.app.cpu_ns + b.app.cpu_ns / 4, "native app side CPU {:?} against bridged {:?}", n.app, b.app);
    assert!(n.app.rss_kib <= b.app.rss_kib, "native app side memory {:?} against bridged {:?}", n.app, b.app);
    assert!(n.host.cpu_ns <= b.host.cpu_ns + b.host.cpu_ns / 4, "native host CPU {:?} against bridged {:?}", n.host, b.host);
    assert!(n.sent <= b.sent + b.sent / 20, "native bytes to the viewer {} against bridged {}", n.sent, b.sent);
}

/// A path's costs for the click workload ([`measured_in_turns`]).
#[derive(Clone, Copy, Debug, Default)]
struct Costs {
    /// Click to picture, median of medians.
    latency: Duration,
    /// The app side: the app, or the bridge and the app.
    app: Usage,
    /// The rig: the host and the viewer core.
    host: Usage,
    /// Bytes the viewer received.
    sent: u64,
}

trait TapMkdir {
    fn tap_mkdir(self) -> Self;
}

impl TapMkdir for PathBuf {
    fn tap_mkdir(self) -> Self {
        std::fs::create_dir_all(&self).unwrap();
        self
    }
}

#[test]
fn a_winit_app_runs_natively_on_the_host_and_matches_itself_through_the_bridge() {
    let Some(app) = ["debug", "release"].iter().map(|p| root().join("target").join(p).join("examples/checkers")).find(|p| p.exists())
    else {
        return println!("winit: the checkers example isn't built (cargo build -p pw-winit --example checkers): skipped");
    };
    let dir = std::env::temp_dir().join(format!("pwwinit{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut rig = Rig::start(&dir);
    let mut cmd = Command::new(&app);
    cmd.env("POST_WAYLAND_SOCKET", &rig.socket)
        .env("XDG_RUNTIME_DIR", &dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = Running::spawn(cmd).unwrap();
    let rx = lines(&mut child);
    expect_line(&rx, "ready winit 160 128");
    let first = rig.until(None, |p| p.0 == 160 && p.1 == 128 && rgb(p, 0, 0) == LIGHT).expect("the picture");
    // Its icon (winit's set_window_icon): half-transparent green, premultiplied BGRA.
    let green = |i: &pw_proto::common::IconImage| (i.width, i.height, i.pixels[..4].to_vec());
    assert_eq!(green(&icon_of(&mut rig)), (16, 16, vec![0, 0x80, 0, 0x80]), "pw-winit's icon");
    assert_eq!((rgb(&first, 0, 0), rgb(&first, 16, 0), rgb(&first, 16, 16)), (LIGHT, DARK, LIGHT), "checkers");
    rig.input(InputEvent::PointerMotion { x: 40.5, y: 70.5 });
    rig.input(InputEvent::PointerButton { button: 0, pressed: true });
    rig.input(InputEvent::PointerButton { button: 0, pressed: false });
    expect_line(&rx, "click 40 70");
    let clicked = rig.until(None, |p| rgb(p, 40, 70) == RED).expect("the click drawn");
    assert_eq!((rgb(&clicked, 32, 64), rgb(&clicked, 47, 79), rgb(&clicked, 48, 64)), (RED, RED, DARK), "one square");
    let key = |pressed| InputEvent::Key(Key { code: "KeyQ".into(), key: "q".into(), pressed, ..Default::default() });
    rig.input(key(true));
    rig.input(key(false));
    expect_line(&rx, "key KeyQ");
    rig.input(InputEvent::Text(TextEdit::commit(0, "é")));
    expect_line(&rx, "text é");
    rig.input(InputEvent::Scroll { dx: 0.0, dy: -40.0 });
    expect_line(&rx, "wheel 1");
    // The same picture SDL's checkers draws with the same click.
    let sdl = root().join("target/sdl/checkers");
    if sdl.exists() {
        let mut sdl_rig = Rig::start(&dir.join("sdl").tap_mkdir());
        let mut cmd = Command::new(&sdl);
        cmd.env("SDL_VIDEO_DRIVER", "waymore")
            .env("POST_WAYLAND_SOCKET", &sdl_rig.socket)
            .env("XDG_RUNTIME_DIR", dir.join("sdl"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut sdl_child = Running::spawn(cmd).unwrap();
        let sdl_rx = lines(&mut sdl_child);
        expect_line(&sdl_rx, "ready waymore 160 128");
        sdl_rig.until(None, |p| p.0 == 160).expect("SDL's picture");
        sdl_rig.input(InputEvent::PointerMotion { x: 40.5, y: 70.5 });
        sdl_rig.input(InputEvent::PointerButton { button: 0, pressed: true });
        sdl_rig.input(InputEvent::PointerButton { button: 0, pressed: false });
        let theirs = sdl_rig.until(None, |p| rgb(p, 40, 70) == RED).expect("SDL's click drawn");
        let differ = theirs.2.as_chunks::<4>().0.iter().zip(clicked.2.as_chunks::<4>().0).filter(|(a, b)| a[..3] != b[..3]).count();
        assert_eq!(differ, 0, "winit's and SDL's checkers differ");
    }
    let latency = click_latency(&mut rig, 6);
    println!("winit: native: click to picture, median of 10: {latency:?}");
    // Measured beside the bridged app, then closed (`closed`).
    let (mut native_rig, native_child, native_rx) = (rig, child, rx);

    // Through the bridge: the same app on real winit 0.31 (testkit/winit-twin,
    // softbuffer), as a Wayland client. Its pictures match pixel for pixel.
    let twin = ["debug", "release"].iter().map(|p| root().join("target").join(p).join("pw-winit-twin")).find(|p| p.exists());
    let (Some(twin), Some(bridge)) = (twin, bridge()) else {
        closed(&mut native_rig, &native_rx);
        return println!(
            "winit: the twin or the bridge isn't built (cargo build -p pw-winit-twin -p pw-bridge-wayland): the bridged half skipped"
        );
    };
    let case = dir.join("bridged").tap_mkdir();
    let mut rig = Rig::start(&case);
    let Some(bus) = pw_testkit::bus::PrivateBus::start(&case) else {
        closed(&mut native_rig, &native_rx);
        return println!("winit: no dbus-daemon: the bridged half skipped");
    };
    let mut cmd = Command::new(bridge);
    bus.apply(&mut cmd);
    // The bridge's Wayland socket, and its app's, in the case's own runtime
    // directory (never the desktop's; and there may be none).
    cmd.env("XDG_RUNTIME_DIR", &case)
        .env_remove("WAYLAND_DISPLAY")
        .arg("--socket")
        .arg(&rig.socket)
        .args(["--x11", "off", "--"])
        .arg(&twin)
        .env("WINIT_UNIX_BACKEND", "wayland")
        .env_remove("POST_WAYLAND_SOCKET")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut bridged_child = Running::spawn(cmd).unwrap();
    let bridged_rx = lines(&mut bridged_child);
    expect_line(&bridged_rx, "ready winit 160 128");
    // The bridge offers new windows a size until a viewer gives one (winit
    // takes it; pw-winit lets the app choose): the viewer sizes it.
    rig.until(None, |_| true).expect("the bridged window");
    let resize = rig.viewer.resize(rig.window.unwrap(), 160, 128);
    rig.send(resize);
    let bridged = rig.until(None, |p| p.0 == 160 && p.1 == 128 && rgb(p, 0, 0) == LIGHT).expect("a bridged picture");
    let differ =
        |a: &Picture, b: &Picture| a.2.as_chunks::<4>().0.iter().zip(b.2.as_chunks::<4>().0).filter(|(a, b)| a[..3] != b[..3]).count();
    assert_eq!(differ(&bridged, &first), 0, "pixels differ between native and bridged");
    // The same icon, through xdg-toplevel-icon-v1.
    assert_eq!(green(&icon_of(&mut rig)), (16, 16, vec![0, 0x80, 0, 0x80]), "the bridged icon");
    rig.input(InputEvent::PointerMotion { x: 40.5, y: 70.5 });
    rig.input(InputEvent::PointerButton { button: 0, pressed: true });
    rig.input(InputEvent::PointerButton { button: 0, pressed: false });
    expect_line(&bridged_rx, "click 40 70");
    let bridged_click = rig.until(None, |p| rgb(p, 40, 70) == RED).expect("the bridged click drawn");
    assert_eq!(differ(&bridged_click, &clicked), 0, "the clicked pictures differ between native and bridged");
    let latency = click_latency(&mut rig, 6);
    println!("winit: bridged: click to picture, median of 10: {latency:?}");
    let (native_costs, bridged_costs) = measured_in_turns((&mut native_rig, native_child.id()), (&mut rig, bridged_child.id()), "winit");
    closed(&mut native_rig, &native_rx);
    native_beats_bridged(native_costs, bridged_costs);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_sdl_apps_audio_reaches_the_driving_viewer() {
    use pw_audio::{AudioCodec, AudioDecoder, FRAME_SAMPLES};
    let app = root().join("target/sdl/tone");
    if !app.exists() {
        return println!("sdl audio: SDL with the waymore drivers isn't built (backends/sdl/build.sh): skipped");
    }
    let dir = std::env::temp_dir().join(format!("pwsdla{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut rig = Rig::start(&dir);
    // The viewer's Hello lands before the app starts, so it drives.
    rig.pump(Duration::from_millis(200));
    let mut cmd = Command::new(&app);
    cmd.env("SDL_AUDIO_DRIVER", "waymore")
        .env("POST_WAYLAND_SOCKET", &rig.socket)
        .env("XDG_RUNTIME_DIR", &dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = Running::spawn(cmd).unwrap();
    let rx = lines(&mut child);
    expect_line(&rx, "playing waymore");
    let Rig { runtime, host, viewer, .. } = &mut rig;
    let (mut stream, mut packets) = (None, Vec::new());
    runtime.block_on(async {
        let deadline = tokio::time::Instant::now() + GIVE_UP;
        while packets.len() < 60 {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => break,
                Some(msg) = host.incoming.recv() => {
                    for effect in viewer.handle(msg).unwrap() {
                        match effect {
                            Effect::Send(m) => host.outgoing.send(m).unwrap(),
                            Effect::AudioStarted(s) => stream = Some(s),
                            _ => {}
                        }
                    }
                }
                Some(d) = host.datagrams.recv() => {
                    if let Some(Effect::AudioPacket(p)) = viewer.datagram(d) {
                        packets.push(p);
                    }
                }
            }
        }
    });
    let stream = stream.expect("the stream was announced");
    assert_eq!((stream.rate, stream.channels, stream.codec), (48_000, 2, pw_proto::vp::AudioCodec::Opus));
    assert!(packets.len() >= 60, "{} packets in time", packets.len());
    // 10 ms apart on the app's clock, in order.
    for w in packets.windows(2) {
        assert_eq!((w[1].seq, w[1].pts_us), (w[0].seq + 1, w[0].pts_us + 10_000), "continuous");
    }
    let mut decoder = pw_codec_opus::Opus.decoder(48_000, 2).unwrap();
    let mut out = [0.0; FRAME_SAMPLES];
    let mut energy = 0.0;
    for (k, p) in packets.iter().enumerate() {
        decoder.decode(Some(&p.data), &mut out).unwrap();
        if (10..50).contains(&k) {
            energy += out.iter().map(|s| s * s).sum::<f32>() / FRAME_SAMPLES as f32;
        }
    }
    let mean = energy / 40.0;
    assert!((0.09..0.16).contains(&mean), "a 0.5 sine has mean power 0.125, got {mean}");
    expect_line(&rx, "done");
    let _ = std::fs::remove_dir_all(&dir);
}

/// What a test waits for in the viewer's effects (None: between them).
type Step<'a> = Box<dyn FnMut(Option<&Effect>) -> bool + 'a>;

/// SDL's clipboard, primary selection and drops through the waymore video
/// driver (`backends/sdl/tests/clipboard.c`), the viewer core standing for
/// the device: the app's copy and selection pasted on the device, the
/// device's copy pasted in the app, and the device's files and text
/// dropped on its window as SDL drop events.
#[test]
fn an_sdl_apps_clipboard_and_drops_cross_the_session() {
    use pw_proto::common::Selection;
    const TEXT: &str = "text/plain;charset=utf-8";
    let app = root().join("target/sdl/clipboard");
    if !app.exists() {
        return println!("sdl clipboard: SDL with the waymore drivers isn't built (backends/sdl/build.sh): skipped");
    }
    let dir = std::env::temp_dir().join(format!("pwsdlc{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut rig = Rig::start(&dir);
    rig.pump(Duration::from_millis(200));
    let mut cmd = Command::new(&app);
    cmd.env("SDL_VIDEO_DRIVER", "waymore")
        .env("POST_WAYLAND_SOCKET", &rig.socket)
        .env("XDG_RUNTIME_DIR", &dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = Running::spawn(cmd).unwrap();
    let rx = lines(&mut child);
    expect_line(&rx, "copied");
    rig.until(None, |_| true).expect("the window's picture");
    let window = rig.window.unwrap();

    // The app's copy and primary selection, read on the device.
    for (selection, want) in [(Selection::Clipboard, "copied in SDL"), (Selection::Primary, "selected in SDL")] {
        let got = rig.read(selection as u32 + 1, selection, TEXT);
        assert_eq!(got.as_deref(), Some(want.as_bytes()), "the app's {selection:?}");
    }

    // The device's copy, pasted in the app.
    let msg = rig.viewer.clipboard_offer(Selection::Clipboard, vec![TEXT.into()]);
    rig.send(msg);
    rig.serve_until_line(&rx, b"from the device", "pasted: from the device");

    // Files dropped from the device: SDL drop events with their paths.
    let msg = rig.viewer.drag_over(window, 20.0, 30.0, vec!["text/uri-list".into(), TEXT.into()], 1);
    rig.host.outgoing.send(msg).unwrap();
    assert!(
        rig.serve(b"", Box::new(|e| matches!(e, Some(Effect::DragStatus { accepted: true, action: 1, finished: false, .. })))),
        "the app would take the files"
    );
    let msg = rig.viewer.drop(window, 20.0, 30.0, 1);
    rig.host.outgoing.send(msg).unwrap();
    let list = b"file:///tmp/a%20b.txt\r\n# a comment\r\nfile://localhost/tmp/c.txt\r\n";
    assert!(
        rig.serve(list, Box::new(|e| matches!(e, Some(Effect::DragStatus { accepted: true, finished: true, .. })))),
        "the app took the drop"
    );
    expect_line(&rx, "dropped file: /tmp/a b.txt");
    expect_line(&rx, "dropped file: /tmp/c.txt");
    expect_line(&rx, "drop complete");

    // Text dropped.
    let msg = rig.viewer.drag_over(window, 20.0, 30.0, vec![TEXT.into()], 3);
    rig.host.outgoing.send(msg).unwrap();
    assert!(rig.serve(b"", Box::new(|e| matches!(e, Some(Effect::DragStatus { accepted: true, finished: false, .. })))), "text taken");
    let msg = rig.viewer.drop(window, 20.0, 30.0, 1);
    rig.host.outgoing.send(msg).unwrap();
    assert!(rig.serve(b"some words", Box::new(|e| matches!(e, Some(Effect::DragStatus { finished: true, .. })))), "dropped");
    expect_line(&rx, "dropped text: some words");

    let close = rig.viewer.close(window);
    rig.host.outgoing.send(close).unwrap();
    rig.pump(Duration::from_millis(200));
    let _ = std::fs::remove_dir_all(&dir);
}

/// winit's data transfer through pw-winit (`backends/winit/examples/transfer.rs`),
/// the viewer core standing for the device: the app's copy and primary
/// selection read on the device and the device's copy pasted in it; the device's files and text
/// dropped on its window; its own drag read and moved by the device.
#[test]
fn a_paste_bigger_than_a_message_reaches_the_app_in_parts() {
    use pw_proto::common::Selection;
    let Some(app) = ["debug", "release"].iter().map(|p| root().join("target").join(p).join("examples/clipboard")).find(|p| p.exists())
    else {
        return println!("big paste: the example isn't built (cargo build -p pw-libap --example clipboard): skipped");
    };
    let dir = std::env::temp_dir().join(format!("pwbigp{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut rig = Rig::start(&dir);
    rig.pump(Duration::from_millis(200));
    let mut cmd = Command::new(&app);
    cmd.env("POST_WAYLAND_SOCKET", &rig.socket)
        .env("XDG_RUNTIME_DIR", &dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = Running::spawn(cmd).unwrap();
    let rx = lines(&mut child);
    rig.until(None, |_| true).expect("the window's picture");
    // 3 MiB copied on the device: three times what one viewer's message
    // and one app's message take. The app reads it as it's offered.
    let big: Vec<u8> = (0..3 << 20).map(|i| (i % 253) as u8).collect();
    let msg = rig.viewer.clipboard_offer(Selection::Clipboard, vec!["image/png".into()]);
    rig.send(msg);
    let want = format!("clipboard image/png {} bytes: not a PNG", big.len());
    let (tx, heard) = mpsc::channel();
    let watcher = std::thread::spawn(move || {
        let started = Instant::now();
        while started.elapsed() < GIVE_UP {
            if let Ok(line) = rx.recv_timeout(Duration::from_millis(100))
                && line.starts_with(&want)
            {
                return tx.send(()).is_ok();
            }
        }
        false
    });
    assert!(rig.serve(&big, Box::new(|_| heard.try_recv().is_ok())), "the app had the whole paste");
    assert!(watcher.join().unwrap());
    drop(child);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn files_copied_on_the_device_are_pulled_into_the_session_for_a_paste() {
    use pw_proto::{common::Selection, records::FILE_LIST};
    use pw_viewer_sdk::files::{Entry, Offers};
    let Some(app) = ["debug", "release"].iter().map(|p| root().join("target").join(p).join("examples/clipboard")).find(|p| p.exists())
    else {
        return println!("files: the example isn't built (cargo build -p pw-libap --example clipboard): skipped");
    };
    let dir = std::env::temp_dir().join(format!("pwfilep{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    // The device's files: a folder with a file of 1 MiB and a bit (five
    // reads), and a file with a space in its name.
    let device = dir.join("device");
    std::fs::create_dir_all(device.join("photos")).unwrap();
    let big: Vec<u8> = (0..(1 << 20) + 7).map(|i| (i % 249) as u8).collect();
    std::fs::write(device.join("photos/big.raw"), &big).unwrap();
    std::fs::write(device.join("a note.txt"), b"remember the milk").unwrap();
    let local = |p: &str| device.join(p).to_str().unwrap().to_string();
    let mut offers = Offers::default();
    let list = offers
        .offer(vec![
            vec![Entry { path: "a note.txt".into(), size: 17, folder: false, local: local("a note.txt") }],
            vec![
                Entry { path: "photos".into(), size: 0, folder: true, local: local("photos") },
                Entry { path: "photos/big.raw".into(), size: big.len() as u64, folder: false, local: local("photos/big.raw") },
            ],
        ])
        .unwrap();
    let mut rig = Rig::start(&dir);
    rig.pump(Duration::from_millis(200));
    let mut cmd = Command::new(&app);
    cmd.env("POST_WAYLAND_SOCKET", &rig.socket)
        .env("XDG_RUNTIME_DIR", &dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = Running::spawn(cmd).unwrap();
    let rx = lines(&mut child);
    rig.until(None, |_| true).expect("the window's picture");
    let msg = rig.viewer.clipboard_offer(Selection::Clipboard, vec![FILE_LIST.into(), "text/uri-list".into()]);
    rig.send(msg);
    // The device answers the list and the reads, as a presenter would.
    let Rig { runtime, host, viewer, .. } = &mut rig;
    let pasted = runtime.block_on(async {
        let started = Instant::now();
        while started.elapsed() < GIVE_UP {
            if let Ok(line) = rx.try_recv()
                && line.starts_with("clipboard text/uri-list")
            {
                return Some(line);
            }
            let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(50), host.incoming.recv()).await else { continue };
            for effect in viewer.handle(msg).unwrap() {
                match effect {
                    Effect::Send(m) => host.outgoing.send(m).unwrap(),
                    Effect::ClipboardRequest { request, mime, .. } => {
                        let data = (mime == FILE_LIST).then(|| list.clone());
                        host.outgoing.send(viewer.clipboard_data(request, data)).unwrap();
                    }
                    Effect::FileRead { read, transfer, entry, offset, length } => {
                        let r = offers.read(transfer, entry, offset, length).expect("a read of what was offered");
                        let bytes = std::fs::read(r.local).unwrap();
                        let data = bytes::Bytes::copy_from_slice(&bytes[offset as usize..][..length as usize]);
                        host.outgoing.send(viewer.file_data(read, Some(data))).unwrap();
                    }
                    _ => {}
                }
            }
        }
        None
    });
    let line = pasted.expect("the app was answered");
    // Its copies, in the host's transfers folder, with the device's names.
    let uris: Vec<&str> = line.split(": ").nth(1).unwrap().split(' ').collect();
    assert_eq!(uris.len(), 2, "{line}");
    let path = |uri: &str| PathBuf::from(uri.strip_prefix("file://").unwrap().replace("%20", " "));
    let (note, photos) = (path(uris[0]), path(uris[1]));
    assert!(note.starts_with(dir.join("transfers")), "{}", note.display());
    assert_eq!(note.file_name().unwrap(), "a note.txt");
    assert_eq!(std::fs::read(&note).unwrap(), b"remember the milk");
    assert_eq!(std::fs::read(photos.join("big.raw")).unwrap(), big);
    drop(child);
    drop(rig);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn files_an_app_copies_are_pulled_onto_the_device_for_a_paste() {
    use pw_proto::common::{InputEvent, Key, Selection};
    let Some(app) = ["debug", "release"].iter().map(|p| root().join("target").join(p).join("examples/clipboard")).find(|p| p.exists())
    else {
        return println!("served files: the example isn't built (cargo build -p pw-libap --example clipboard): skipped");
    };
    let dir = std::env::temp_dir().join(format!("pwserved{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    // The app's files: a folder with a file of 1 MiB and a bit (five
    // reads), and a file with a space in its name.
    let session = dir.join("session");
    std::fs::create_dir_all(session.join("photos")).unwrap();
    let big: Vec<u8> = (0..(1 << 20) + 7).map(|i| (i % 247) as u8).collect();
    std::fs::write(session.join("photos/big.raw"), &big).unwrap();
    std::fs::write(session.join("a note.txt"), b"remember the eggs").unwrap();
    let mut rig = Rig::start(&dir);
    // The device's transfers folder.
    let mut device = pw_device_file::TransferDir::at(dir.join("device"));
    rig.viewer.set_transfers(device.root().to_str().unwrap(), pw_files::Limits::default());
    rig.pump(Duration::from_millis(200));
    let mut cmd = Command::new(&app);
    cmd.arg(session.join("a note.txt"))
        .arg(session.join("photos"))
        .env("POST_WAYLAND_SOCKET", &rig.socket)
        .env("XDG_RUNTIME_DIR", &dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let child = Running::spawn(cmd).unwrap();
    rig.until(None, |_| true).expect("the window's picture");
    for pressed in [true, false] {
        rig.input(InputEvent::Key(Key { code: "KeyF".into(), key: "f".into(), pressed, ..Default::default() }));
    }
    // Once the copy is offered, the device pastes it as paths.
    let Rig { runtime, host, viewer, .. } = &mut rig;
    let pasted = runtime.block_on(async {
        let (started, mut asked) = (Instant::now(), false);
        while started.elapsed() < GIVE_UP {
            let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(50), host.incoming.recv()).await else { continue };
            let mut effects = viewer.handle(msg).unwrap();
            if !asked
                && effects.iter().any(|e| matches!(e, Effect::ClipboardOffered { types, .. } if types.iter().any(|t| t == "text/uri-list")))
            {
                asked = true;
                viewer.paste(1, Selection::Clipboard, "text/uri-list".into(), &mut effects);
            }
            for effect in effects {
                match effect {
                    Effect::Send(m) => host.outgoing.send(m).unwrap(),
                    Effect::FileStore(op) => device.apply(&op),
                    Effect::ClipboardContents { request: 1, data } => return data,
                    _ => {}
                }
            }
        }
        None
    });
    let uris = String::from_utf8(pasted.expect("the paste was answered").to_vec()).unwrap();
    let paths: Vec<PathBuf> =
        uris.split_whitespace().map(|u| PathBuf::from(u.strip_prefix("file://").unwrap().replace("%20", " "))).collect();
    assert_eq!(paths.len(), 2, "{uris}");
    assert!(paths.iter().all(|p| p.starts_with(dir.join("device"))), "{uris}");
    assert_eq!(std::fs::read(&paths[0]).unwrap(), b"remember the eggs");
    assert_eq!(paths[1].file_name().unwrap(), "photos");
    assert_eq!(std::fs::read(paths[1].join("big.raw")).unwrap(), big);
    drop(child);
    drop(rig);
    let _ = std::fs::remove_dir_all(&dir);
}

/// As [`files_an_app_copies_are_pulled_onto_the_device_for_a_paste`], for
/// a local viewer (local VP, which passes file messages through on its one
/// stream): the clipboard example copies its files as it starts, and the
/// viewer, driving once it has moved the pointer over the window, pastes
/// them as paths in its own transfers folder.
#[test]
fn files_an_app_copies_reach_a_local_viewer_for_a_paste() {
    use pw_proto::common::Selection;
    let Some(app) = ["debug", "release"].iter().map(|p| root().join("target").join(p).join("examples/clipboard")).find(|p| p.exists())
    else {
        return println!("served files: the example isn't built (cargo build -p pw-libap --example clipboard): skipped");
    };
    let dir = std::env::temp_dir().join(format!("pwservedlocal{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let session_files = dir.join("session");
    std::fs::create_dir_all(session_files.join("photos")).unwrap();
    let big: Vec<u8> = (0..(1 << 20) + 7).map(|i| (i % 239) as u8).collect();
    std::fs::write(session_files.join("photos/big.raw"), &big).unwrap();
    std::fs::write(session_files.join("a note.txt"), b"remember the tea").unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let (socket, local) = (dir.join("host.sock"), dir.join("run/viewer.sock"));
    let mut host = runtime.block_on(async {
        let (sink, events) = pw_session_shell::channel();
        let (apps, accept_apps) = pw_ap_socket::bind(&socket, sink.clone()).unwrap();
        let (viewers, accept_viewers) = pw_vp_local::listen(&local, sink).unwrap();
        tokio::spawn(accept_apps);
        tokio::spawn(accept_viewers);
        let session =
            pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory()).with_file_serving();
        let store = pw_device_file::StateFiles::new(dir.join("state"));
        tokio::spawn(pw_session_shell::run_with_store(session, events, apps, viewers, store));
        pw_vp_local::connect(&local).await.unwrap()
    });
    let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
    let mut device = pw_device_file::TransferDir::at(dir.join("device"));
    viewer.set_transfers(device.root().to_str().unwrap(), pw_files::Limits::default());
    host.outgoing.send(viewer.hello("local")).unwrap();
    let mut cmd = Command::new(&app);
    cmd.arg(session_files.join("a note.txt"))
        .arg(session_files.join("photos"))
        .env("POST_WAYLAND_SOCKET", &socket)
        .env("XDG_RUNTIME_DIR", &dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let child = Running::spawn(cmd).unwrap();
    let pasted = runtime.block_on(async {
        let (started, mut asked) = (Instant::now(), false);
        while started.elapsed() < GIVE_UP {
            let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(50), host.incoming.recv()).await else { continue };
            let mut effects = viewer.handle(msg).unwrap();
            for e in &effects {
                if let Effect::WindowAdded(window) = e {
                    let moved = viewer.input(*window, InputEvent::PointerMotion { x: 5.0, y: 5.0 });
                    host.outgoing.send(moved).unwrap();
                }
            }
            if !asked
                && effects.iter().any(|e| matches!(e, Effect::ClipboardOffered { types, .. } if types.iter().any(|t| t == "text/uri-list")))
            {
                asked = true;
                viewer.paste(1, Selection::Clipboard, "text/uri-list".into(), &mut effects);
            }
            for effect in effects {
                match effect {
                    Effect::Send(m) => host.outgoing.send(m).unwrap(),
                    Effect::FileStore(op) => device.apply(&op),
                    Effect::ClipboardContents { request: 1, data } => return data,
                    _ => {}
                }
            }
        }
        None
    });
    let uris = String::from_utf8(pasted.expect("the paste was answered").to_vec()).unwrap();
    let paths: Vec<PathBuf> = pw_files::serve::paths_of("text/uri-list", uris.as_bytes()).into_iter().map(PathBuf::from).collect();
    assert_eq!(paths.len(), 2, "{uris}");
    assert!(paths.iter().all(|p| p.starts_with(dir.join("device"))), "{uris}");
    assert_eq!(std::fs::read(&paths[0]).unwrap(), b"remember the tea");
    assert_eq!(std::fs::read(paths[1].join("big.raw")).unwrap(), big);
    drop(child);
    drop(runtime);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_winit_apps_clipboard_and_drags_cross_the_session() {
    use pw_proto::common::Selection;
    const TEXT: &str = "text/plain;charset=utf-8";
    let Some(app) = ["debug", "release"].iter().map(|p| root().join("target").join(p).join("examples/transfer")).find(|p| p.exists())
    else {
        return println!("winit transfer: the example isn't built (cargo build -p pw-winit --example transfer): skipped");
    };
    let dir = std::env::temp_dir().join(format!("pwwinitt{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut rig = Rig::start(&dir);
    rig.pump(Duration::from_millis(200));
    let mut cmd = Command::new(&app);
    cmd.env("POST_WAYLAND_SOCKET", &rig.socket)
        .env("XDG_RUNTIME_DIR", &dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = Running::spawn(cmd).unwrap();
    let rx = lines(&mut child);
    expect_line(&rx, "copied");
    rig.until(None, |_| true).expect("the window's picture");
    let window = rig.window.unwrap();

    // The app's copy and primary selection, read on the device.
    assert_eq!(rig.read(1, Selection::Clipboard, TEXT).as_deref(), Some(b"copied in winit".as_slice()));
    assert_eq!(rig.read(3, Selection::Primary, TEXT).as_deref(), Some(b"selected in winit".as_slice()));

    // The device's copy, pasted in the app at a key.
    // (Served, not pumped: the host fetches a copy as it's offered.)
    let msg = rig.viewer.clipboard_offer(Selection::Clipboard, vec![TEXT.into(), "text/html".into()]);
    rig.send(msg);
    let offered = Instant::now();
    rig.serve(b"from the device", Box::new(|_| offered.elapsed() > Duration::from_millis(100)));
    // Clicked into first: keys go to the window with focus.
    rig.input(InputEvent::PointerMotion { x: 40.0, y: 40.0 });
    rig.input(InputEvent::PointerButton { button: 0, pressed: true });
    rig.input(InputEvent::PointerButton { button: 0, pressed: false });
    let key = |pressed| InputEvent::Key(Key { code: "KeyV".into(), key: "v".into(), pressed, ..Default::default() });
    rig.input(key(true));
    rig.input(key(false));
    rig.serve_until_line(&rx, b"from the device", "pasted: from the device");

    // Files dropped from the device.
    let msg = rig.viewer.drag_over(window, 20.0, 30.0, vec!["text/uri-list".into()], 3);
    rig.send(msg);
    assert!(
        rig.serve(b"", Box::new(|e| matches!(e, Some(Effect::DragStatus { accepted: true, action: 1, finished: false, .. })))),
        "the app would take the files"
    );
    let msg = rig.viewer.drop(window, 20.0, 30.0, 1);
    rig.send(msg);
    let list = b"file:///tmp/a%20b.txt\r\nfile:///tmp/c.txt\r\n";
    assert!(rig.serve(list, Box::new(|e| matches!(e, Some(Effect::DragStatus { accepted: true, finished: true, .. })))), "taken");
    expect_line(&rx, "dropped file: file:///tmp/a%20b.txt");
    expect_line(&rx, "dropped file: file:///tmp/c.txt");

    // Text the app wouldn't take as files is taken as text; a type it takes
    // neither way isn't taken, and the drop finishes with nothing.
    let msg = rig.viewer.drag_over(window, 20.0, 30.0, vec![TEXT.into()], 1);
    rig.send(msg);
    assert!(rig.serve(b"", Box::new(|e| matches!(e, Some(Effect::DragStatus { accepted: true, .. })))), "text taken");
    let msg = rig.viewer.drop(window, 20.0, 30.0, 1);
    rig.send(msg);
    assert!(rig.serve(b"some words", Box::new(|e| matches!(e, Some(Effect::DragStatus { finished: true, .. })))), "dropped");
    expect_line(&rx, "dropped text: some words");
    let msg = rig.viewer.drag_over(window, 20.0, 30.0, vec!["application/x-thing".into()], 1);
    rig.send(msg);
    rig.pump(Duration::from_millis(100));
    let msg = rig.viewer.drop(window, 20.0, 30.0, 1);
    rig.send(msg);
    assert!(rig.serve(b"", Box::new(|e| matches!(e, Some(Effect::DragStatus { accepted: false, finished: true, .. })))), "not taken");

    // The app's drag from a held secondary button: read and moved by the device.
    rig.input(InputEvent::PointerMotion { x: 40.0, y: 40.0 });
    rig.input(InputEvent::PointerButton { button: 2, pressed: true });
    let mut started = None;
    assert!(
        rig.serve(
            b"",
            Box::new(
                |e| matches!(e, Some(Effect::DragStarted { types, actions, .. }) if { started = Some((types.clone(), *actions)); true })
            )
        ),
        "the device runs the app's drag"
    );
    assert_eq!(started, Some((vec![TEXT.to_string(), "text/plain".to_string()], 3)));
    expect_line(&rx, "drag started");
    assert_eq!(rig.read(2, Selection::Drag, "text/plain").as_deref(), Some(b"dragged from winit".as_slice()));
    let msg = rig.viewer.drag_done(2);
    rig.send(msg);
    rig.serve_until_line(&rx, b"", "drag ended Some(Move)");

    let close = rig.viewer.close(window);
    rig.send(close);
    expect_line(&rx, "quit");
    let _ = std::fs::remove_dir_all(&dir);
}

/// SDL's recording device through the waymore audio driver
/// (`backends/sdl/tests/record.c`): the app, granted the microphone, hears
/// the driving viewer's 440 Hz.
#[test]
fn an_sdl_app_records_the_driving_viewers_microphone() {
    use pw_audio::{AudioCodec, AudioEncoder};
    let app = root().join("target/sdl/record");
    if !app.exists() {
        return println!("sdl recording: SDL with the waymore drivers isn't built (backends/sdl/build.sh): skipped");
    }
    let dir = std::env::temp_dir().join(format!("pwsdlr{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut rig = Rig::granted(&dir, &[("org.waymore.SdlRecord", pw_proto::common::Capability::Microphone)]);
    rig.pump(Duration::from_millis(200));
    let mut cmd = Command::new(&app);
    cmd.env("SDL_AUDIO_DRIVER", "waymore")
        .env("POST_WAYLAND_SOCKET", &rig.socket)
        .env("XDG_RUNTIME_DIR", &dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = Running::spawn(cmd).unwrap();
    let rx = lines(&mut child);
    expect_line(&rx, "recording waymore");

    // Once asked, the viewer sends 440 Hz, a packet each 10 ms, until the
    // host stops asking or the app has said what it heard.
    let mut encoder = pw_codec_opus::Opus.encoder(48_000, 1).unwrap();
    let (mut asked, mut sent, mut said) = (None, 0u32, None);
    let Rig { runtime, host, viewer, .. } = &mut rig;
    runtime.block_on(async {
        let started = tokio::time::Instant::now();
        let mut tick = tokio::time::interval(Duration::from_millis(10));
        while said.is_none() && started.elapsed() < GIVE_UP {
            tokio::select! {
                msg = host.incoming.recv() => {
                    for effect in viewer.handle(msg.expect("connected")).unwrap() {
                        match effect {
                            Effect::Send(m) => host.outgoing.send(m).unwrap(),
                            Effect::Microphone { on, apps } => asked = on.then_some(apps),
                            _ => {}
                        }
                    }
                }
                _ = tick.tick() => {
                    if let Some(line) = rx.try_iter().find(|l| l.starts_with("heard ")) {
                        said = Some(line);
                    } else if asked.is_some() {
                        let pcm: Vec<f32> =
                            (0..480).map(|i| 0.5 * (2.0 * std::f32::consts::PI * 440.0 * (sent * 480 + i) as f32 / 48_000.0).sin()).collect();
                        let mut packet = Vec::new();
                        encoder.encode(&pcm, &mut packet).unwrap();
                        if let Some(msg) = viewer.microphone(bytes::Bytes::from(packet)) {
                            host.outgoing.send(msg).unwrap();
                            sent += 1;
                        }
                    }
                }
            }
        }
    });
    let said = said.expect("the app said what it heard");
    let [samples, pitch, level] = said["heard ".len()..].split(' ').map(|v| v.parse::<f64>().unwrap()).collect::<Vec<_>>()[..] else {
        panic!("{said}")
    };
    println!("sdl recording: {samples} samples at {pitch} Hz, level {level} ({sent} packets sent)");
    assert!(samples >= 28_800.0, "0.6 s heard: {said}");
    assert!((pitch - 440.0).abs() < 15.0, "the viewer's pitch: {said}");
    assert!((level - 0.354).abs() < 0.08, "the viewer's level (0.5 peak): {said}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// cpal through pw-cpal (`backends/cpal/examples/cpal_tone.rs`): an app
/// written against cpal plays a 440 Hz sine to the driving viewer, as
/// SDL's tone does through its audio driver.
#[test]
fn a_cpal_apps_audio_reaches_the_driving_viewer() {
    use pw_audio::{AudioCodec, AudioDecoder, FRAME_SAMPLES};
    let Some(app) = ["debug", "release"].iter().map(|p| root().join("target").join(p).join("examples/cpal_tone")).find(|p| p.exists())
    else {
        return println!("cpal audio: the example isn't built (cargo build -p pw-cpal --examples): skipped");
    };
    let dir = std::env::temp_dir().join(format!("pwcpala{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut rig = Rig::start(&dir);
    // The viewer's Hello lands before the app starts, so it drives.
    rig.pump(Duration::from_millis(200));
    let mut cmd = Command::new(&app);
    cmd.env("POST_WAYLAND_SOCKET", &rig.socket)
        .env("XDG_RUNTIME_DIR", &dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = Running::spawn(cmd).unwrap();
    let rx = lines(&mut child);
    expect_line(&rx, "playing waymore");
    let Rig { runtime, host, viewer, .. } = &mut rig;
    let (mut stream, mut packets) = (None, Vec::new());
    runtime.block_on(async {
        let deadline = tokio::time::Instant::now() + GIVE_UP;
        while packets.len() < 60 {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => break,
                Some(msg) = host.incoming.recv() => {
                    for effect in viewer.handle(msg).unwrap() {
                        match effect {
                            Effect::Send(m) => host.outgoing.send(m).unwrap(),
                            Effect::AudioStarted(s) => stream = Some(s),
                            _ => {}
                        }
                    }
                }
                Some(d) = host.datagrams.recv() => {
                    if let Some(Effect::AudioPacket(p)) = viewer.datagram(d) {
                        packets.push(p);
                    }
                }
            }
        }
    });
    let stream = stream.expect("the stream was announced");
    assert_eq!((stream.rate, stream.channels, stream.codec), (48_000, 2, pw_proto::vp::AudioCodec::Opus));
    assert!(packets.len() >= 60, "{} packets in time", packets.len());
    // 10 ms apart on the app's clock, in order.
    for w in packets.windows(2) {
        assert_eq!((w[1].seq, w[1].pts_us), (w[0].seq + 1, w[0].pts_us + 10_000), "continuous");
    }
    let mut decoder = pw_codec_opus::Opus.decoder(48_000, 2).unwrap();
    let mut out = [0.0; FRAME_SAMPLES];
    let mut energy = 0.0;
    for (k, p) in packets.iter().enumerate() {
        decoder.decode(Some(&p.data), &mut out).unwrap();
        if (10..50).contains(&k) {
            energy += out.iter().map(|s| s * s).sum::<f32>() / FRAME_SAMPLES as f32;
        }
    }
    let mean = energy / 40.0;
    assert!((0.09..0.16).contains(&mean), "a 0.5 sine has mean power 0.125, got {mean}");
    expect_line(&rx, "done");
    let _ = std::fs::remove_dir_all(&dir);
}

/// cpal's input device through pw-cpal
/// (`backends/cpal/examples/cpal_record.rs`): the app, granted the microphone, hears
/// the driving viewer's 440 Hz.
#[test]
fn a_cpal_app_records_the_driving_viewers_microphone() {
    use pw_audio::{AudioCodec, AudioEncoder};
    let Some(app) = ["debug", "release"].iter().map(|p| root().join("target").join(p).join("examples/cpal_record")).find(|p| p.exists())
    else {
        return println!("cpal recording: the example isn't built (cargo build -p pw-cpal --examples): skipped");
    };
    let dir = std::env::temp_dir().join(format!("pwcpalr{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut rig = Rig::granted(&dir, &[("org.waymore.CpalRecord", pw_proto::common::Capability::Microphone)]);
    rig.pump(Duration::from_millis(200));
    let mut cmd = Command::new(&app);
    cmd.env("POST_WAYLAND_SOCKET", &rig.socket)
        .env("XDG_RUNTIME_DIR", &dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = Running::spawn(cmd).unwrap();
    let rx = lines(&mut child);
    expect_line(&rx, "recording waymore");

    // Once asked, the viewer sends 440 Hz, a packet each 10 ms, until the
    // host stops asking or the app has said what it heard.
    let mut encoder = pw_codec_opus::Opus.encoder(48_000, 1).unwrap();
    let (mut asked, mut sent, mut said) = (None, 0u32, None);
    let Rig { runtime, host, viewer, .. } = &mut rig;
    runtime.block_on(async {
        let started = tokio::time::Instant::now();
        let mut tick = tokio::time::interval(Duration::from_millis(10));
        while said.is_none() && started.elapsed() < GIVE_UP {
            tokio::select! {
                msg = host.incoming.recv() => {
                    for effect in viewer.handle(msg.expect("connected")).unwrap() {
                        match effect {
                            Effect::Send(m) => host.outgoing.send(m).unwrap(),
                            Effect::Microphone { on, apps } => asked = on.then_some(apps),
                            _ => {}
                        }
                    }
                }
                _ = tick.tick() => {
                    if let Some(line) = rx.try_iter().find(|l| l.starts_with("heard ")) {
                        said = Some(line);
                    } else if asked.is_some() {
                        let pcm: Vec<f32> =
                            (0..480).map(|i| 0.5 * (2.0 * std::f32::consts::PI * 440.0 * (sent * 480 + i) as f32 / 48_000.0).sin()).collect();
                        let mut packet = Vec::new();
                        encoder.encode(&pcm, &mut packet).unwrap();
                        if let Some(msg) = viewer.microphone(bytes::Bytes::from(packet)) {
                            host.outgoing.send(msg).unwrap();
                            sent += 1;
                        }
                    }
                }
            }
        }
    });
    let said = said.expect("the app said what it heard");
    let [samples, pitch, level] = said["heard ".len()..].split(' ').map(|v| v.parse::<f64>().unwrap()).collect::<Vec<_>>()[..] else {
        panic!("{said}")
    };
    println!("cpal recording: {samples} samples at {pitch} Hz, level {level} ({sent} packets sent)");
    assert!(samples >= 28_800.0, "0.6 s heard: {said}");
    assert!((pitch - 440.0).abs() < 15.0, "the viewer's pitch: {said}");
    assert!((level - 0.354).abs() < 0.08, "the viewer's level (0.5 peak): {said}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// SDL's OpenGL ES through the waymore driver (`backends/sdl/tests/gl.c`):
/// EGL on a GBM surface, each swap's buffer a dmabuf the host reads on the
/// GPU. Its green, then blue after a click, reach the viewer exactly.
#[test]
fn an_sdl_apps_opengl_reaches_the_viewer_through_gpu_buffers() {
    let app = root().join("target/sdl/gl");
    if !app.exists() {
        return println!("sdl gl: SDL with the waymore drivers isn't built (backends/sdl/build.sh): skipped");
    }
    if pw_ap_socket::render_node().is_none() {
        return println!("sdl gl: no GPU render node here: skipped");
    }
    let dir = std::env::temp_dir().join(format!("pwsdlg{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut rig = Rig::gpu(&dir);
    let mut cmd = Command::new(&app);
    cmd.env("SDL_VIDEO_DRIVER", "waymore")
        .env("POST_WAYLAND_SOCKET", &rig.socket)
        .env("XDG_RUNTIME_DIR", &dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = Running::spawn(cmd).unwrap();
    let rx = lines(&mut child);
    let ready = rx.recv_timeout(GIVE_UP).expect("the app's first line");
    assert!(ready.starts_with("ready gl "), "the app said {ready:?}");
    println!("sdl gl: {ready}");
    const GREEN: [u8; 3] = [0, 0xff, 0];
    const BLUE: [u8; 3] = [0, 0, 0xff];
    let first = rig.until(None, |p| p.0 == 160 && p.1 == 128 && rgb(p, 80, 64) == GREEN).expect("the green picture");
    let differ = first.2.as_chunks::<4>().0.iter().filter(|p| p[..3] != [0, 0xff, 0]).count();
    assert_eq!(differ, 0, "every pixel green");
    rig.input(InputEvent::PointerMotion { x: 40.5, y: 70.5 });
    let sent = Instant::now();
    rig.input(InputEvent::PointerButton { button: 0, pressed: true });
    rig.input(InputEvent::PointerButton { button: 0, pressed: false });
    let blue = rig.until(None, |p| rgb(p, 80, 64) == BLUE).expect("the blue picture");
    println!("sdl gl: click to blue picture: {:?}", sent.elapsed());
    let differ = blue.2.as_chunks::<4>().0.iter().filter(|p| p[..3] != [0xff, 0, 0][..]).count();
    assert_eq!(differ, 0, "every pixel blue (BGRX)");
    expect_line(&rx, "click");
    let close = rig.viewer.close(rig.window.unwrap());
    rig.send(close);
    expect_line(&rx, "quit");
    let _ = std::fs::remove_dir_all(&dir);
}

/// AccessKit through pw-winit (`backends/winit/examples/a11y.rs`): a viewer
/// whose screen reader runs gets the window's tree (ids shifted, bounds
/// logical), its text run's per-character geometry on request, and its
/// Click goes back to the app's ActionHandler, whose new label arrives. The
/// session's theme reaches it as winit's (`ThemeChanged`, `system_theme`);
/// its cursor and its input method's text field reach the viewer.
#[test]
fn a_winit_apps_accesskit_tree_theme_cursor_and_text_field_reach_the_viewer() {
    use pw_proto::common::{A11yAction, A11yNode, ColorScheme};
    let Some(app) = ["debug", "release"].iter().map(|p| root().join("target").join(p).join("examples/a11y")).find(|p| p.exists()) else {
        return println!("winit a11y: the example isn't built (cargo build -p pw-winit --example a11y): skipped");
    };
    let dir = std::env::temp_dir().join(format!("pwwinita{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut rig = Rig::start(&dir);
    let on = rig.viewer.screen_reader(true);
    rig.send(on);
    rig.pump(Duration::from_millis(200));
    let mut cmd = Command::new(&app);
    cmd.env("POST_WAYLAND_SOCKET", &rig.socket)
        .env("XDG_RUNTIME_DIR", &dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = Running::spawn(cmd).unwrap();
    let rx = lines(&mut child);
    expect_line(&rx, "ready None");
    let label = |t: &pw_viewer_sdk::A11yTree| t.get(3).map(|n| n.value.clone()).unwrap_or_default();
    assert!(
        rig.until_tree(|t| t.get(2).is_some_and(|b| b.label == "Press me") && !t.get(3).is_some_and(|n| n.character_widths.is_empty())),
        "the tree, with the run's geometry"
    );
    let window = rig.window.unwrap();
    {
        let tree = &rig.viewer.window(window).unwrap().a11y;
        assert_eq!((tree.root(), tree.focus()), (1, 2));
        let (w, b, run) = (tree.get(1).unwrap(), tree.get(2).unwrap(), tree.get(3).unwrap());
        assert_eq!((w.role.as_str(), w.label.as_str(), &w.children[..]), ("Window", "winit a11y", &[2, 3][..]));
        assert_eq!((b.role.as_str(), b.bounds), ("Button", [10.0, 10.0, 80.0, 30.0]));
        assert_eq!(b.actions, A11yNode::CAN_CLICK | A11yNode::CAN_FOCUS);
        assert_eq!((run.role.as_str(), run.value.as_str()), ("TextRun", "Pressed 0 times"));
        assert_eq!(run.character_widths, vec![64; 15], "8 px each, in eighths");
        let (field, _) = rig.viewer.window(window).unwrap().text_field.clone().expect("the text field");
        let rect = field.caret.and_then(|c| c.rect).unwrap();
        assert_eq!((rect.x, rect.y, rect.width, rect.height), (20.0, 30.0, 2.0, 16.0));
        assert_eq!((field.enabled, field.purpose), (true, pw_proto::common::TextPurpose::Email as i32));
        assert_eq!((field.before.as_str(), field.after.as_str()), ("me@", "exämple"));
    }
    let pointer = pw_proto::common::CursorKind::Shape(pw_proto::common::CursorShape::Pointer as i32);
    assert_eq!(rig.cursor.as_ref().and_then(|c| c.cursor.clone()), Some(pointer), "the pointer cursor");
    for n in 1..=2 {
        let click = rig.viewer.a11y_action(window, A11yAction::Click { node: 2 });
        rig.send(click);
        expect_line(&rx, &format!("clicked {n}"));
        let want = format!("Pressed {n} times");
        assert!(rig.until_tree(|t| label(t) == want), "the label said {want:?}");
    }
    // A controlling viewer sets the theme: the app hears each scheme.
    for (scheme, said) in [(ColorScheme::Dark, "theme Dark Some(Dark)"), (ColorScheme::Light, "theme Light Some(Light)")] {
        let theme = pw_proto::common::Theme { color_scheme: scheme as i32, ..Default::default() };
        let set = rig.viewer.set_theme(theme);
        rig.send(set);
        expect_line(&rx, said);
    }
    // Fullscreen (draft 34): F2 asks, the viewer does it, the app hears it; and back.
    for (on, said) in [(true, "fullscreen true"), (false, "fullscreen false")] {
        rig.input(InputEvent::Key(Key { code: "F2".into(), key: "F2".into(), pressed: true, ..Default::default() }));
        rig.input(InputEvent::Key(Key { code: "F2".into(), key: "F2".into(), pressed: false, ..Default::default() }));
        let mut asked = None;
        rig.serve(
            b"",
            Box::new(|e| match e {
                Some(Effect::StateRequested { state, on, .. }) => {
                    asked = Some((*state, *on));
                    true
                }
                _ => false,
            }),
        );
        assert_eq!(asked, Some((pw_proto::common::WindowState::Fullscreen, on)), "asked the viewer");
        let states = pw_proto::common::WindowStates { fullscreen: on, maximized: false };
        let answer = rig.viewer.resize_with_states(window, 160, 128, states);
        rig.send(answer);
        expect_line(&rx, said);
    }
    // The driving viewer's scale (draft 35) is winit's scale factor.
    let scaled = rig.viewer.resize_scaled(window, 160, 128, 1.5, Default::default());
    rig.send(scaled);
    expect_line(&rx, "scale 1.5 240x192");
    let close = rig.viewer.close(window);
    rig.send(close);
    expect_line(&rx, "quit");
    let _ = std::fs::remove_dir_all(&dir);
}

/// SDL's cursors and text input area through the waymore driver
/// (`backends/sdl/tests/cursor.c`): a system cursor as its CSS shape, the
/// text input area as the caret, a colour cursor as the app's own
/// premultiplied picture, and a hidden cursor.
#[test]
fn an_sdl_apps_cursors_and_text_input_area_reach_the_viewer() {
    use pw_proto::common::{CursorKind, CursorShape};
    let app = root().join("target/sdl/cursor");
    if !app.exists() {
        return println!("sdl cursor: SDL with the waymore drivers isn't built (backends/sdl/build.sh): skipped");
    }
    let dir = std::env::temp_dir().join(format!("pwsdlk{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut rig = Rig::start(&dir);
    let mut cmd = Command::new(&app);
    cmd.env("SDL_VIDEO_DRIVER", "waymore")
        .env("POST_WAYLAND_SOCKET", &rig.socket)
        .env("XDG_RUNTIME_DIR", &dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = Running::spawn(cmd).unwrap();
    let rx = lines(&mut child);
    expect_line(&rx, "ready");
    let shape = |s: CursorShape| Some(CursorKind::Shape(s as i32));
    // Waits until the viewer's latest cursor is `want`.
    let cursor_is = |rig: &mut Rig, want: Option<CursorKind>| {
        if rig.cursor.as_ref().map(|c| &c.cursor) == Some(&want) {
            return true;
        }
        let mut last = None;
        let seen = rig.serve(
            b"",
            Box::new(|e| match e {
                Some(Effect::Cursor { cursor, .. }) => {
                    last = Some(cursor.clone());
                    cursor.cursor == want
                }
                _ => false,
            }),
        );
        rig.cursor = last.or(rig.cursor.take());
        seen
    };
    assert!(rig.until_tree(|_| true), "the window");
    assert!(cursor_is(&mut rig, shape(CursorShape::Pointer)), "the pointer cursor");
    let window = rig.window.unwrap();
    // The text input area may come after the cursor.
    while rig.viewer.window(window).unwrap().text_field.is_none() {
        assert!(rig.serve(b"", Box::new(|e| matches!(e, Some(Effect::WindowChanged(_))))), "the text input area");
    }
    let (field, _) = rig.viewer.window(window).unwrap().text_field.clone().expect("the text input area");
    // Its icon (draft 45), set before it showed: half-transparent blue, premultiplied BGRA.
    while rig.viewer.window(window).unwrap().icon.images.is_empty() {
        assert!(rig.serve(b"", Box::new(|e| matches!(e, Some(Effect::WindowChanged(_))))), "the window's icon");
    }
    let icon = rig.viewer.window(window).unwrap().icon.images[0].clone();
    assert_eq!((icon.width, icon.height, &icon.pixels[..4]), (4, 4, &[0x80, 0, 0, 0x80][..]), "the app's icon");
    let rect = field.caret.and_then(|c| c.rect).unwrap();
    assert_eq!((rect.x, rect.y, rect.width, rect.height), (25.0, 30.0, 1.0, 16.0), "the caret 5 px into the area");

    rig.input(InputEvent::PointerMotion { x: 50.5, y: 50.5 });
    rig.input(InputEvent::PointerButton { button: 0, pressed: true });
    rig.input(InputEvent::PointerButton { button: 0, pressed: false });
    let mut image = None;
    let seen = rig.serve(
        b"",
        Box::new(|e| match e {
            Some(Effect::Cursor { cursor: pw_proto::common::Cursor { cursor: Some(CursorKind::Image(i)) }, .. }) => {
                image = Some(i.clone());
                true
            }
            _ => false,
        }),
    );
    assert!(seen, "the app's own cursor");
    let image = image.unwrap();
    assert_eq!((image.width, image.height, image.hotspot_x, image.hotspot_y), (8, 8, 2, 3));
    assert_eq!(&image.pixels[..4], &[0, 0, 0x80, 0x80], "half-transparent red, premultiplied BGRA");
    expect_line(&rx, "custom");

    rig.input(InputEvent::Key(Key { code: "KeyA".into(), key: "a".into(), pressed: true, ..Default::default() }));
    rig.input(InputEvent::Key(Key { code: "KeyA".into(), key: "a".into(), pressed: false, ..Default::default() }));
    assert!(cursor_is(&mut rig, shape(CursorShape::None)), "hidden");
    expect_line(&rx, "hidden");

    // Relative mode: the app asks for the pointer locked; locked, unaccelerated
    // motion reaches it as deltas; asked again, it lets go.
    let constraint = |rig: &mut Rig, want: ConstraintKind| {
        let started = Instant::now();
        while rig.viewer.window(window).is_some_and(|w| w.constraint.0 != want) && started.elapsed() < GIVE_UP {
            rig.serve(b"", Box::new(|e| matches!(e, Some(Effect::WindowChanged(_)) | None)));
        }
        rig.viewer.window(window).is_some_and(|w| w.constraint.0 == want)
    };
    rig.input(InputEvent::PointerButton { button: 2, pressed: true });
    rig.input(InputEvent::PointerButton { button: 2, pressed: false });
    expect_line(&rx, "relative on");
    assert!(constraint(&mut rig, ConstraintKind::Lock), "the pointer locked");
    let engaged = rig.viewer.constraint_changed(window, true);
    rig.send(engaged);
    rig.input(InputEvent::PointerRelative { dx: 3.0, dy: -2.0 });
    expect_line(&rx, "moved 3 -2");
    rig.input(InputEvent::PointerButton { button: 2, pressed: true });
    rig.input(InputEvent::PointerButton { button: 2, pressed: false });
    expect_line(&rx, "relative off");
    assert!(constraint(&mut rig, ConstraintKind::None), "the pointer let go");
    // Confined to a rectangle, and let go.
    rig.input(InputEvent::PointerButton { button: 1, pressed: true });
    rig.input(InputEvent::PointerButton { button: 1, pressed: false });
    expect_line(&rx, "confined on");
    assert!(constraint(&mut rig, ConstraintKind::Confine), "the pointer confined");
    let region = rig.viewer.window(window).unwrap().constraint.1.expect("a region");
    assert_eq!((region.x, region.y, region.width, region.height), (10.0, 10.0, 50.0, 40.0));
    rig.input(InputEvent::PointerButton { button: 1, pressed: true });
    rig.input(InputEvent::PointerButton { button: 1, pressed: false });
    expect_line(&rx, "confined off");
    assert!(constraint(&mut rig, ConstraintKind::None), "the pointer let go again");
    // A keyboard grab: the device's shortcuts go to the window, and back.
    let inhibited = |rig: &mut Rig, want: bool| {
        let started = Instant::now();
        while rig.viewer.window(window).is_some_and(|w| w.inhibit_shortcuts != want) && started.elapsed() < GIVE_UP {
            rig.serve(b"", Box::new(|e| matches!(e, Some(Effect::WindowChanged(_)) | None)));
        }
        rig.viewer.window(window).is_some_and(|w| w.inhibit_shortcuts == want)
    };
    for (want, line) in [(true, "keyboard on"), (false, "keyboard off")] {
        rig.input(InputEvent::Key(Key { code: "F1".into(), key: "F1".into(), pressed: true, ..Default::default() }));
        rig.input(InputEvent::Key(Key { code: "F1".into(), key: "F1".into(), pressed: false, ..Default::default() }));
        expect_line(&rx, line);
        assert!(inhibited(&mut rig, want), "shortcuts inhibited: {want}");
    }
    // Window states (draft 34): the viewer does what's asked, and the app hears it.
    use pw_proto::common::{WindowState, WindowStates};
    let asks = [
        ("F2", WindowState::Fullscreen, true, WindowStates { fullscreen: true, maximized: false }, "fullscreen on"),
        ("F2", WindowState::Fullscreen, false, WindowStates::default(), "fullscreen off"),
        ("F3", WindowState::Maximized, true, WindowStates { fullscreen: false, maximized: true }, "maximized"),
    ];
    for (code, state, on, states, line) in asks {
        rig.input(InputEvent::Key(Key { code: code.into(), key: code.into(), pressed: true, ..Default::default() }));
        rig.input(InputEvent::Key(Key { code: code.into(), key: code.into(), pressed: false, ..Default::default() }));
        let mut asked = None;
        rig.serve(
            b"",
            Box::new(|e| match e {
                Some(Effect::StateRequested { state, on, .. }) => {
                    asked = Some((*state, *on));
                    true
                }
                _ => false,
            }),
        );
        assert_eq!(asked, Some((state, on)), "{code} asked the viewer");
        let answer = rig.viewer.resize_with_states(window, 160, 128, states);
        rig.send(answer);
        expect_line(&rx, line);
    }
    // The driving viewer's scale (draft 35): a window asking for high pixel
    // density draws at it, its size or not changing, and its pictures say so.
    for (width, height, scale, line) in [(160, 128, 2.0, "pixels 320 256"), (100, 50, 1.5, "pixels 150 75")] {
        let resize = rig.viewer.resize_scaled(window, width, height, scale, Default::default());
        rig.send(resize);
        expect_line(&rx, line);
        let want = ((f64::from(width) * scale) as u32, scale);
        let at = |rig: &Rig| rig.viewer.window(window).and_then(|w| w.picture.as_ref()).map(|p| (p.width, p.scale));
        let started = Instant::now();
        while at(&rig) != Some(want) && started.elapsed() < GIVE_UP {
            rig.serve(b"", Box::new(|e| matches!(e, Some(Effect::WindowChanged(_)) | None)));
        }
        assert_eq!(at(&rig), Some(want), "a picture at {scale}");
    }
    let close = rig.viewer.close(window);
    rig.send(close);
    expect_line(&rx, "quit");
    let _ = std::fs::remove_dir_all(&dir);
}
