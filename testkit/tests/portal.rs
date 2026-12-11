//! The portal backend for apps outside the host (`bridges/portal`,
//! xdg-desktop-portal-waymore; the plan's migration path, item 3), through
//! the real xdg-desktop-portal. Everything runs in the test's own sandbox:
//! a private bus, a private PipeWire with WirePlumber (its device monitors
//! off, its state in the sandbox), the desktop's portal frontend, a fake
//! "desktop's own backend" (`testdesk`), the host with its prompt, and a
//! viewer whose screen reader answers the prompt. The app
//! (`testkit/apps/portal_client.py`) is outside the host and speaks only to
//! the desktop's portal.
//!
//! Needs pw-portal, pw-prompt, xdg-desktop-portal, PipeWire, WirePlumber,
//! GStreamer's PipeWire plugin and dbus-daemon; without them each test says
//! so and passes.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use pw_proto::common::{A11yAction, A11yNode};
use pw_testkit::process::Running;
use pw_viewer_sdk::{Effect, Viewer};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

const GIVE_UP: Duration = Duration::from_secs(30);
/// The fake desktop backend's stream and screenshot.
const DESKTOP_NODE: u32 = 4242;
const DESKTOP_SHOT: &str = "file:///testdesk/shot.png";
/// The host window offered: 40 x 30, one colour (BGRX).
const NOTES: [u8; 4] = [0x11, 0x88, 0xee, 0xff];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

fn binary(name: &str) -> Option<PathBuf> {
    ["debug", "release"].iter().map(|p| root().join("target").join(p).join(name)).find(|p| p.exists())
}

fn installed(program: &str) -> bool {
    Command::new("sh").args(["-c", &format!("command -v {program}")]).stdout(Stdio::null()).status().is_ok_and(|s| s.success())
}

type Vardict = HashMap<String, OwnedValue>;

/// The desktop's own backend, faked: it answers every call at once and
/// notes what it was asked.
struct Desktop {
    calls: Arc<Mutex<Vec<String>>>,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.ScreenCast")]
impl Desktop {
    #[zbus(out_args("response", "results"))]
    fn create_session(&self, _h: OwnedObjectPath, session: OwnedObjectPath, _app: String, _o: Vardict) -> (u32, Vardict) {
        self.calls.lock().unwrap().push(format!("CreateSession {}", session.as_str()));
        (0, Vardict::new())
    }

    #[zbus(out_args("response", "results"))]
    fn select_sources(&self, _h: OwnedObjectPath, session: OwnedObjectPath, _app: String, options: Vardict) -> (u32, Vardict) {
        let types = options.get("types").and_then(|v| u32::try_from(v.try_clone().ok()?).ok()).unwrap_or(0);
        self.calls.lock().unwrap().push(format!("SelectSources {} types {types}", session.as_str()));
        (0, Vardict::new())
    }

    #[zbus(out_args("response", "results"))]
    fn start(&self, handle: OwnedObjectPath, session: OwnedObjectPath, _app: String, _parent: String, _o: Vardict) -> (u32, Vardict) {
        self.calls.lock().unwrap().push(format!("Start {} {}", handle.as_str(), session.as_str()));
        let mut props = Vardict::new();
        props.insert("size".into(), OwnedValue::try_from(Value::from((7i32, 5i32))).unwrap());
        props.insert("source_type".into(), OwnedValue::from(1u32));
        let streams = OwnedValue::try_from(Value::from(vec![(DESKTOP_NODE, props)])).unwrap();
        (0, HashMap::from([("streams".to_string(), streams)]))
    }

    #[zbus(property, name = "AvailableSourceTypes")]
    fn available_source_types(&self) -> u32 {
        1 | 4
    }

    #[zbus(property, name = "AvailableCursorModes")]
    fn available_cursor_modes(&self) -> u32 {
        2
    }

    #[zbus(property)]
    fn version(&self) -> u32 {
        5
    }
}

struct DesktopShots {
    calls: Arc<Mutex<Vec<String>>>,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Screenshot")]
impl DesktopShots {
    #[zbus(out_args("response", "results"))]
    fn screenshot(&self, handle: OwnedObjectPath, _app: String, _parent: String, _o: Vardict) -> (u32, Vardict) {
        self.calls.lock().unwrap().push(format!("Screenshot {}", handle.as_str()));
        (0, HashMap::from([("uri".to_string(), OwnedValue::from(zbus::zvariant::Str::from(DESKTOP_SHOT)))]))
    }

    #[zbus(out_args("response", "results"))]
    fn pick_color(&self, _h: OwnedObjectPath, _app: String, _parent: String, _o: Vardict) -> (u32, Vardict) {
        (0, Vardict::new())
    }

    #[zbus(property)]
    fn version(&self) -> u32 {
        2
    }
}

/// The desktop's access dialogs (the Screenshot portal needs them): allowed.
struct DesktopAccess;

#[zbus::interface(name = "org.freedesktop.impl.portal.Access")]
impl DesktopAccess {
    #[allow(clippy::too_many_arguments)]
    #[zbus(out_args("response", "results"))]
    fn access_dialog(
        &self,
        _h: OwnedObjectPath,
        _app: String,
        _parent: String,
        _title: String,
        _sub: String,
        _body: String,
        _o: Vardict,
    ) -> (u32, Vardict) {
        (0, Vardict::new())
    }
}

/// The sandbox: the bus, PipeWire, the frontend and both backends, and the
/// host if asked for.
struct Sandbox {
    dir: PathBuf,
    runtime: tokio::runtime::Runtime,
    host: Option<(PathBuf, std::net::SocketAddr)>,
    desktop_calls: Arc<Mutex<Vec<String>>>,
    _desktop: zbus::Connection,
    /// Ended in reverse: the frontend, the backend, WirePlumber, PipeWire.
    processes: Vec<Running>,
    _notes: Option<std::thread::JoinHandle<()>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    bus: pw_testkit::bus::PrivateBus,
}

impl Sandbox {
    fn start(name: &str, with_host: bool) -> Option<Sandbox> {
        let (Some(portal), Some(prompt)) = (binary("xdg-desktop-portal-waymore"), binary("pw-prompt")) else {
            println!("portal: pw-portal or pw-prompt isn't built: skipped");
            return None;
        };
        let frontend = PathBuf::from("/usr/lib/xdg-desktop-portal");
        if !frontend.exists() || !installed("pipewire") || !installed("wireplumber") || !installed("gst-launch-1.0") {
            println!("portal: xdg-desktop-portal, PipeWire, WirePlumber or GStreamer isn't installed: skipped");
            return None;
        }
        let gst_pipewire = Command::new("gst-inspect-1.0").arg("pipewiresrc").stdout(Stdio::null()).stderr(Stdio::null()).status();
        if !gst_pipewire.is_ok_and(|s| s.success()) {
            println!("portal: GStreamer's PipeWire plugin isn't installed: skipped");
            return None;
        }
        let dir = std::env::temp_dir().join(format!("{name}{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in ["portals", "config/wireplumber/wireplumber.conf.d", "state", "data"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        std::fs::write(
            dir.join("config/wireplumber/wireplumber.conf.d/no-devices.conf"),
            "wireplumber.profiles = {\n  main = {\n    monitor.alsa = disabled\n    monitor.alsa-midi = disabled\n    monitor.bluez = disabled\n    \
             monitor.bluez-midi = disabled\n    monitor.v4l2 = disabled\n    monitor.libcamera = disabled\n    support.logind = disabled\n  }\n}\n",
        )
        .unwrap();
        std::fs::copy(root().join("bridges/portal/data/waymore.portal"), dir.join("portals/waymore.portal")).unwrap();
        std::fs::write(
            dir.join("portals/testdesk.portal"),
            "[portal]\nDBusName=org.freedesktop.impl.portal.desktop.testdesk\n\
             Interfaces=org.freedesktop.impl.portal.ScreenCast;org.freedesktop.impl.portal.Screenshot;org.freedesktop.impl.portal.Access;\n",
        )
        .unwrap();
        // The user's opt-in: these two interfaces to waymore, the rest the
        // desktop's. (With XDG_DESKTOP_PORTAL_DIR set, the frontend reads
        // its configuration there; a user's goes in
        // ~/.config/xdg-desktop-portal.)
        std::fs::write(
            dir.join("portals/portals.conf"),
            "[preferred]\ndefault=testdesk\norg.freedesktop.impl.portal.ScreenCast=waymore\norg.freedesktop.impl.portal.Screenshot=waymore\n",
        )
        .unwrap();
        let bus = pw_testkit::bus::PrivateBus::start(&dir)?;
        let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut host = None;
        let mut notes = None;
        if with_host {
            let (socket, cert) = (dir.join("host.sock"), dir.join("host.der"));
            let addr = runtime.block_on(async {
                let (sink, events) = pw_session_shell::channel();
                let (apps, accept_apps) = pw_ap_socket::bind(&socket, sink.clone()).unwrap();
                let options = pw_quic::server::ServerOptions { new_coder: pw_fec_rs::ReedSolomon::default, sender: Default::default() };
                let viewers = pw_quic::server::listen("127.0.0.1:0".parse().unwrap(), &cert, sink, options).unwrap();
                tokio::spawn(accept_apps);
                tokio::spawn(viewers.accept);
                pw_ap_socket::run_system_client(prompt, socket.clone(), apps.system_clients());
                let session = pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory());
                tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
                viewers.local_addr
            });
            // The window to share: "Notes", one flat colour, a native app.
            let (socket2, stop2) = (socket.clone(), stop.clone());
            notes = Some(std::thread::spawn(move || {
                let mut conn = pw_libap::Connection::connect_to(&socket2, "org.waymore.Notes").unwrap();
                let window = conn.create_window("Notes", 40, 30).unwrap();
                conn.commit(window, 40, 30, 1.0, &NOTES.repeat(40 * 30), &[], 0).unwrap();
                while !stop2.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = conn.wait_event(Duration::from_millis(100));
                }
            }));
            host = Some((socket, addr));
        }
        let env = |cmd: &mut Command| {
            bus.apply(cmd);
            cmd.env("XDG_RUNTIME_DIR", &dir)
                .env("PIPEWIRE_RUNTIME_DIR", &dir)
                .env_remove("PIPEWIRE_REMOTE")
                .env("XDG_CONFIG_HOME", dir.join("config"))
                .env("XDG_STATE_HOME", dir.join("state"))
                .env("XDG_DATA_HOME", dir.join("data"))
                .env("XDG_CURRENT_DESKTOP", "testdesk")
                .env("XDG_DESKTOP_PORTAL_DIR", dir.join("portals"));
        };
        let spawn = |program: &Path, args: &[&str], log: &str| {
            let mut cmd = Command::new("setpriv");
            cmd.args(["--pdeathsig", "TERM"]).arg(program).args(args);
            env(&mut cmd);
            let file = std::fs::File::create(dir.join(log)).unwrap();
            cmd.stdout(file.try_clone().unwrap()).stderr(file);
            Running::spawn(cmd).unwrap()
        };
        let mut processes = vec![spawn(Path::new("/usr/bin/pipewire"), &[], "pipewire.log")];
        let started = Instant::now();
        while !dir.join("pipewire-0").exists() && started.elapsed() < GIVE_UP {
            std::thread::sleep(Duration::from_millis(20));
        }
        processes.push(spawn(Path::new("/usr/bin/wireplumber"), &[], "wireplumber.log"));
        // The desktop's own backend, then ours: both must be on the bus
        // before the frontend looks for them.
        let desktop_calls = Arc::new(Mutex::new(Vec::new()));
        let desktop = runtime
            .block_on(async {
                zbus::connection::Builder::address(bus.address())?
                    .name("org.freedesktop.impl.portal.desktop.testdesk")?
                    .serve_at("/org/freedesktop/portal/desktop", Desktop { calls: desktop_calls.clone() })?
                    .serve_at("/org/freedesktop/portal/desktop", DesktopShots { calls: desktop_calls.clone() })?
                    .serve_at("/org/freedesktop/portal/desktop", DesktopAccess)?
                    .build()
                    .await
            })
            .unwrap();
        let socket_arg = host.as_ref().map(|(s, _)| s.clone()).unwrap_or_else(|| dir.join("no-host.sock"));
        processes.push(spawn(&portal, &["--socket", socket_arg.to_str().unwrap()], "portal.log"));
        let owned = |name: &str| {
            runtime.block_on(async {
                let proxy = zbus::fdo::DBusProxy::new(&desktop).await.ok()?;
                proxy.name_has_owner(name.try_into().ok()?).await.ok()
            }) == Some(true)
        };
        let started = Instant::now();
        while !owned("org.freedesktop.impl.portal.desktop.waymore") {
            if started.elapsed() > GIVE_UP {
                panic!("the backend never took its name\n{}", std::fs::read_to_string(dir.join("portal.log")).unwrap_or_default());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        processes.push(spawn(&frontend, &["-r", "-v"], "frontend.log"));
        let started = Instant::now();
        while !owned("org.freedesktop.portal.Desktop") {
            if started.elapsed() > GIVE_UP {
                panic!("the frontend never took its name\n{}", std::fs::read_to_string(dir.join("frontend.log")).unwrap_or_default());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Some(Sandbox { dir, runtime, host, desktop_calls, _desktop: desktop, processes, _notes: notes, stop, bus })
    }

    /// Runs the client for `steps`.
    fn client(&self, steps: &[&str]) -> Running {
        let mut cmd = Command::new("setpriv");
        cmd.args(["--pdeathsig", "TERM", "python3"]).arg(root().join("testkit/apps/portal_client.py")).args(steps);
        self.bus.apply(&mut cmd);
        cmd.env("XDG_RUNTIME_DIR", &self.dir);
        let file = std::fs::File::create(self.dir.join("client.log")).unwrap();
        cmd.stdout(file.try_clone().unwrap()).stderr(file);
        Running::spawn(cmd).unwrap()
    }

    fn said(&self) -> String {
        std::fs::read_to_string(self.dir.join("client.log")).unwrap_or_default()
    }

    /// The client's line starting `prefix`, once it says it.
    fn line(&self, prefix: &str) -> Option<String> {
        self.said().lines().find(|l| l.starts_with(prefix)).map(str::to_string)
    }

    fn logs(&self) -> String {
        ["client.log", "portal.log", "frontend.log", "wireplumber.log"]
            .iter()
            .map(|f| format!("--- {f} ---\n{}", std::fs::read_to_string(self.dir.join(f)).unwrap_or_default()))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn finish(mut self, outcome: Result<(), String>) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let logs = self.logs();
        while self.processes.pop().is_some() {}
        if let Err(e) = outcome {
            panic!("{e}\n{logs}");
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// What the user picks in the prompt for each of the client's steps, in
/// order: the Notes window, or something on the desktop.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Choice {
    Notes,
    Desktop,
}

/// The user, on a viewer with a screen reader: allows the capability when
/// asked, and answers each pick with the next choice. Returns when the
/// client says "done" or fails.
async fn answer(s: &Sandbox, choices: &[Choice]) -> Result<(), String> {
    let (_, addr) = s.host.as_ref().ok_or("no host")?;
    let cert = std::fs::read(s.dir.join("host.der")).map_err(|e| e.to_string())?;
    let mut host = pw_quic::client::connect(*addr, &cert, pw_fec_rs::ReedSolomon::default).await.map_err(|e| e.to_string())?;
    let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
    host.outgoing.send(viewer.hello("the user")).map_err(|e| e.to_string())?;
    host.outgoing.send(viewer.screen_reader(true)).map_err(|e| e.to_string())?;
    let (started, mut next, mut acted) = (Instant::now(), 0, None::<(u64, String)>);
    while started.elapsed() < GIVE_UP * 2 {
        if let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(50), host.incoming.recv()).await {
            for effect in viewer.handle(msg).map_err(|e| e.to_string())? {
                if let Effect::Send(m) = effect {
                    host.outgoing.send(m).map_err(|e| e.to_string())?;
                }
            }
        }
        if s.said().lines().any(|l| l == "done") {
            return Ok(());
        }
        let Some(w) = viewer.windows().find(|w| w.system && w.picture.is_some()) else { continue };
        let root_id = w.a11y.root();
        let Some(root) = w.a11y.nodes().find(|n| n.id == root_id).map(|n| (n.id, n.label.clone())) else { continue };
        // Each dialog shown is answered once (the prompt resets its tree for
        // the next; a repeat of the same dialog is the next request).
        let shown = w.a11y.nodes().map(|n| format!("{}:{}", n.id, n.label)).collect::<Vec<_>>().join("|");
        if acted.as_ref().is_some_and(|(id, seen)| *id == w.id && *seen == shown) {
            continue;
        }
        let press = |node: u64| viewer.a11y_action(w.id, A11yAction::Click { node });
        if root.1.starts_with("Allow?") {
            let allow = w.a11y.nodes().find(|n| n.role == "Button" && n.label == "Allow").map(|n| n.id).ok_or("no Allow button")?;
            host.outgoing.send(press(allow)).map_err(|e| e.to_string())?;
        } else if root.1.starts_with("Share a window?") {
            let choice = *choices.get(next).ok_or_else(|| format!("asked to pick a {}th time", next + 1))?;
            let wanted = |label: &str| match choice {
                Choice::Notes => label.starts_with("Notes"),
                Choice::Desktop => label.starts_with("Something on the desktop"),
            };
            let Some(row) = w.a11y.nodes().find(|n| n.role == "ListItem" && wanted(&n.label)).map(|n| n.id) else { continue };
            assert!(w.a11y.nodes().filter(|n| n.role == "ListItem").all(|n| n.actions & A11yNode::CAN_CLICK != 0));
            host.outgoing.send(press(row)).map_err(|e| e.to_string())?;
            next += 1;
        } else {
            continue;
        }
        acted = Some((w.id, shown));
    }
    Err(format!("the client didn't finish ({next} picks made)"))
}

/// The user picks a host window for a cast and a screenshot, and
/// "something on the desktop" for another of each; the app outside the host
/// gets the window's own pictures, and the desktop backend's answers.
#[test]
fn apps_outside_the_host_share_its_windows_or_the_desktops_through_the_desktops_portal() {
    let Some(s) = Sandbox::start("pwpt", true) else { return };
    let outcome = (|| {
        let _client = s.client(&["cast", "cast2", "shot", "shot2"]);
        let choices = [Choice::Notes, Choice::Desktop, Choice::Notes, Choice::Desktop];
        s.runtime.block_on(answer(&s, &choices))?;
        // What the frontend offers: the host's windows beside the desktop's
        // monitors and virtual sources.
        let types = s.line("source types: ").ok_or("no source types")?;
        if types != "source types: 7" {
            return Err(format!("expected windows, monitors and virtual sources: {types}"));
        }
        // The host window, cast: its own pictures through the desktop's PipeWire.
        let got = s.line("cast: got").ok_or("the cast's picture never came")?;
        if got != format!("cast: got {} ee8811", 40 * 30 * 4) {
            return Err(format!("expected Notes' 40x30 ee8811: {got}"));
        }
        let started = s.line("cast: started").unwrap_or_default();
        if !started.ends_with(" 40x30") || started.contains(&format!(" {DESKTOP_NODE} ")) {
            return Err(format!("the cast's stream should be the host window's: {started}"));
        }
        // Something on the desktop: the desktop's backend took the session.
        let started = s.line("cast2: started").ok_or("the desktop's cast never started")?;
        if started != format!("cast2: started {DESKTOP_NODE} 7x5") {
            return Err(format!("the desktop backend's stream should reach the app: {started}"));
        }
        let calls = s.desktop_calls.lock().unwrap().clone();
        let [create, select, start] = &calls.iter().filter(|c| !c.starts_with("Screenshot")).collect::<Vec<_>>()[..] else {
            return Err(format!("the desktop's backend should have had one session: {calls:?}"));
        };
        let session = create.strip_prefix("CreateSession ").unwrap_or_default().to_string();
        if !session.ends_with("cast2session") || **select != format!("SelectSources {session} types 3") || !start.ends_with(&session) {
            return Err(format!("the session, its sources and its start should be the app's: {calls:?}"));
        }
        // The host window's screenshot, as a PNG.
        let uri = s.line("shot: ").ok_or("no screenshot")?;
        let path = uri.strip_prefix("shot: file://").ok_or_else(|| format!("not a file: {uri}"))?;
        let decoder = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(path).map_err(|e| format!("{path}: {e}"))?));
        let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
        let mut pixels = vec![0; reader.output_buffer_size()];
        let info = reader.next_frame(&mut pixels).map_err(|e| e.to_string())?;
        if (info.width, info.height, &pixels[..3]) != (40, 30, &[0xee, 0x88, 0x11][..]) {
            return Err(format!("expected Notes as a 40x30 ee8811 PNG: {}x{} {:02x?}", info.width, info.height, &pixels[..3]));
        }
        if !path.starts_with(s.dir.to_str().unwrap_or_default()) {
            return Err(format!("screenshots stay in the runtime directory: {path}"));
        }
        // And the desktop's.
        let uri = s.line("shot2: ").ok_or("no desktop screenshot")?;
        if uri != format!("shot2: {DESKTOP_SHOT}") || !calls.iter().any(|c| c.starts_with("Screenshot ") && c.ends_with("shot2")) {
            return Err(format!("the desktop backend's screenshot should reach the app: {uri} {calls:?}"));
        }
        // The app closed its session: the host window's source is gone.
        let mut nodes = Command::new("pw-cli");
        nodes.args(["ls", "Node"]).env("PIPEWIRE_RUNTIME_DIR", &s.dir).env("XDG_RUNTIME_DIR", &s.dir).env_remove("PIPEWIRE_REMOTE");
        let started = Instant::now();
        while String::from_utf8_lossy(&nodes.output().map_err(|e| e.to_string())?.stdout).contains("waymore-portal-") {
            if started.elapsed() > Duration::from_secs(5) {
                return Err("the cast's source outlived its session".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        println!("portal: {}", s.said().lines().collect::<Vec<_>>().join(" / "));
        Ok(())
    })();
    s.finish(outcome);
}

/// With no host running, the backend is the desktop's: every request goes
/// to it, and nothing waits for a prompt.
#[test]
fn with_no_host_the_desktops_backend_gets_everything() {
    let Some(s) = Sandbox::start("pwpn", false) else { return };
    let outcome = (|| {
        let _client = s.client(&["cast2", "shot2"]);
        let started = Instant::now();
        while !s.said().lines().any(|l| l == "done") {
            if started.elapsed() > GIVE_UP {
                return Err("the client didn't finish".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let (cast, shot) = (s.line("cast2: started").unwrap_or_default(), s.line("shot2: ").unwrap_or_default());
        if cast != format!("cast2: started {DESKTOP_NODE} 7x5") || shot != format!("shot2: {DESKTOP_SHOT}") {
            return Err(format!("expected the desktop backend's answers: {cast} / {shot}"));
        }
        Ok(())
    })();
    s.finish(outcome);
}
