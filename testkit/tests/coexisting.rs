//! Coexisting with a desktop (Stage 2), with real GTK 4 apps, through the
//! bridge alone and through the reference viewer onto a desktop.
//!
//! **Popups and dialogs** as windows of their own. A GTK 4
//! window opens a popover menu and a dialog by itself, then widens the
//! popover (`testkit/apps/popups.py`), which GTK does by giving it new
//! placement rules (xdg_popup.reposition, AP's SetPositioner).
//!
//! - Through the bridge: a viewer core must see the popover as a popup of
//!   the window, with its placement rules and its grab, and the dialog as a
//!   dialog of it, and the popover's new rules. Where the viewer puts the
//!   popup goes back to the app, and
//!   dismissing it (a click outside, at a real viewer) closes it.
//! - Through the reference viewer onto a Wayland desktop: a second bridge
//!   stands in for the desktop (a real xdg-shell compositor), with its own
//!   host and a viewer core watching it. The viewer must show the popover as
//!   the desktop's own popup (xdg_popup, with a grab) and the dialog as a
//!   child of its window (xdg_toplevel.set_parent), with the app's id, and
//!   move the popup on the desktop when its rules change; and
//!   the desktop dismissing the popup must close it in the app.
//!
//! **The clipboard**, both ways (`testkit/apps/clipboard.py` copies once it
//! has the keyboard, and prints what it pastes). The watcher clicks the
//! window, reads what the app copied, then copies from its device and the
//! app must paste it: through the bridge, and through bridge, viewer and the
//! stand-in desktop (whose clipboard the watcher's device then stands for).
//!
//! **Sound** from legacy apps (`testkit/apps/tone.py` plays a tone from a
//! helper process, as browsers do; a PulseAudio player plays another) goes
//! through the bridge's own PipeWire to the session, each as its app's.
//!
//! Needs the bridge and the viewer built (`cargo build -p pw-bridge-wayland
//! -p pw-viewer-linux`) and GTK 4's Python bindings; without them each test
//! says so and passes.

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use pw_proto::{
    common::{InputEvent, Rect, Selection, WindowRole},
    vp::{ViewerMessage, WindowId},
};
use pw_testkit::process::Running;
use pw_viewer_sdk::{Effect, Viewer as Core};

type Viewer = Core<pw_codec_zstd::Zstd>;

const GIVE_UP: Duration = Duration::from_secs(30);

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

fn binary(name: &str) -> Option<PathBuf> {
    ["debug", "release"].iter().map(|p| root().join("target").join(p).join(name)).find(|p| p.exists())
}

fn gtk4_python() -> bool {
    Command::new("python3")
        .args(["-c", "import gi; gi.require_version('Gtk', '4.0'); from gi.repository import Gtk"])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// A private directory, short enough for Unix socket paths beneath it.
/// A directory of the test's own: tests run in parallel in one process, so
/// each call gets a number too (two tests with one name can't share one).
fn private_dir(name: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("{name}{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Runs `cmd`, its output to `log`.
/// Each test's own session and accessibility bus, by its directory: what a
/// test runs never reaches the desktop's (`pw_testkit::bus`). Ended by
/// [`finish`], or with the test's thread.
static BUSES: std::sync::Mutex<std::collections::BTreeMap<PathBuf, pw_testkit::bus::PrivateBus>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// The bus of the test whose directory is `dir` (started on first use), by
/// its address; None without dbus-daemon.
fn bus_for(dir: &Path) -> Option<String> {
    let mut buses = BUSES.lock().unwrap_or_else(|e| e.into_inner());
    if !buses.contains_key(dir) {
        buses.insert(dir.to_path_buf(), pw_testkit::bus::PrivateBus::start(dir)?);
    }
    Some(buses[dir].address().to_string())
}

/// Points `cmd` at the test's own bus; without one, at none.
fn isolate(cmd: &mut Command, dir: &Path) {
    let address = bus_for(dir).unwrap_or_else(|| "unix:path=/nonexistent".into());
    cmd.env("DBUS_SESSION_BUS_ADDRESS", &address).env("AT_SPI_BUS_ADDRESS", &address);
}

fn spawn(mut cmd: Command, log: &Path) -> Running {
    isolate(&mut cmd, log.parent().expect("logs are in the test's directory"));
    let log = std::fs::File::create(log).unwrap();
    cmd.stdout(log.try_clone().unwrap()).stderr(log);
    Running::spawn(cmd).unwrap()
}

/// A host, wired as in host/src/main.rs: its app socket and certificate in
/// `dir` under `name`; returns its viewer address.
fn host(runtime: &tokio::runtime::Runtime, dir: &Path, name: &str) -> SocketAddr {
    host_with(runtime, dir, name, false).0
}

/// As [`host`]; with `gpu`, reading apps' GPU buffers if it can (and says
/// whether it does).
fn host_with(runtime: &tokio::runtime::Runtime, dir: &Path, name: &str, gpu: bool) -> (SocketAddr, bool) {
    host_granting(runtime, dir, name, gpu, &[])
}

/// As [`host_with`], with capabilities granted to app ids.
fn host_granting(
    runtime: &tokio::runtime::Runtime,
    dir: &Path,
    name: &str,
    gpu: bool,
    grants: &[(&str, pw_proto::common::Capability)],
) -> (SocketAddr, bool) {
    host_configured(runtime, dir, name, gpu, grants, Default::default())
}

/// As [`host_granting`], starting with these accessibility settings.
fn host_configured(
    runtime: &tokio::runtime::Runtime,
    dir: &Path,
    name: &str,
    gpu: bool,
    grants: &[(&str, pw_proto::common::Capability)],
    settings: pw_proto::common::AccessibilitySettings,
) -> (SocketAddr, bool) {
    host_full(runtime, dir, name, gpu, grants, settings, false)
}

/// As [`host`], serving apps' copied files to devices (draft 48), read
/// through the host's storage adapter.
fn host_serving_files(runtime: &tokio::runtime::Runtime, dir: &Path, name: &str) -> SocketAddr {
    host_full(runtime, dir, name, false, &[], Default::default(), true).0
}

fn host_full(
    runtime: &tokio::runtime::Runtime,
    dir: &Path,
    name: &str,
    gpu: bool,
    grants: &[(&str, pw_proto::common::Capability)],
    settings: pw_proto::common::AccessibilitySettings,
    files: bool,
) -> (SocketAddr, bool) {
    let grants: Vec<(String, pw_proto::common::Capability)> = grants.iter().map(|(a, c)| (a.to_string(), *c)).collect();
    let (socket, cert) = (dir.join(format!("{name}.sock")), dir.join(format!("{name}.der")));
    runtime.block_on(async {
        let (sink, events) = pw_session_shell::channel();
        let (apps, accept_apps) = pw_ap_socket::bind_with(&socket, sink.clone(), gpu).unwrap();
        let formats = apps.gpu_formats();
        let reads_gpu = !formats.is_empty();
        let options = pw_quic::server::ServerOptions { new_coder: pw_fec_rs::ReedSolomon::default, sender: Default::default() };
        let viewers = pw_quic::server::listen("127.0.0.1:0".parse().unwrap(), &cert, sink, options).unwrap();
        tokio::spawn(accept_apps);
        tokio::spawn(viewers.accept);
        let session = pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory())
            .with_gpu_formats(formats)
            .with_audio(pw_codec_opus::Opus)
            .with_permissions(pw_session::Permissions::new(grants))
            .with_records(Default::default(), settings);
        if files {
            let store = pw_device_file::StateFiles::new(dir.join(format!("{name}-state")));
            tokio::spawn(pw_session_shell::run_with_store(session.with_file_serving(), events, apps, viewers.server, store));
        } else {
            tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
        }
        (viewers.local_addr, reads_gpu)
    })
}

/// The bridge running a GTK app (`testkit/apps/<app>.py`), connected to the
/// host `name` in `dir`.
fn bridged_app(bridge: &Path, dir: &Path, name: &str, app: &str) -> Running {
    let script = root().join(format!("testkit/apps/{app}.py"));
    bridged_command(bridge, dir, name, &["python3".into(), script.into_os_string()])
}

/// The bridge for the host at `<dir>/<name>.sock`, running `command`.
fn bridged_command(bridge: &Path, dir: &Path, name: &str, command: &[std::ffi::OsString]) -> Running {
    bridged_command_with(bridge, dir, name, command, &[])
}

/// As [`bridged_command`], with more of the environment for the app.
fn bridged_command_with(bridge: &Path, dir: &Path, name: &str, command: &[std::ffi::OsString], env: &[(&str, &str)]) -> Running {
    let mut cmd = Command::new(bridge);
    cmd.arg("--socket").arg(dir.join(format!("{name}.sock"))).arg("--").args(command);
    cmd.envs([("GTK_THEME", "Adwaita"), ("GSETTINGS_BACKEND", "memory"), ("RUST_LOG", "debug")]).env("XDG_RUNTIME_DIR", dir);
    cmd.envs(env.iter().copied());
    spawn(cmd, &dir.join(format!("bridge-{name}.log")))
}

/// A GTK app on the bridge's X11, as the tests run one: drawn without the
/// GPU, and at scale 1 whatever the desktop's GDK_SCALE (GTK honours it on
/// X11 only; the bridge has X11 windows at scale 1).
const GTK_X11: [(&str, &str); 3] = [("GDK_BACKEND", "x11"), ("GSK_RENDERER", "cairo"), ("GDK_SCALE", "1")];

/// Whether Xwayland is installed (the bridge's X11 apps need it).
fn xwayland() -> bool {
    Command::new("Xwayland").arg("-version").stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

/// What a watching viewer core has seen of the session's windows.
#[derive(Default, Debug)]
struct Seen {
    toplevel: Option<WindowId>,
    app_id: String,
    /// The popup, its parent and grab.
    popup: Option<(WindowId, WindowId, bool)>,
    /// The dialog and its parent.
    dialog: Option<(WindowId, WindowId)>,
    /// New placement rules for the popup arrived.
    repositioned: bool,
    popup_closed: bool,
    /// The session's clipboard: the types offered, the broker's requests
    /// for the watcher's own offer, and the answers to its reads.
    offered: Vec<String>,
    requests: Vec<u32>,
    contents: Vec<(u32, Option<Vec<u8>>)>,
    /// Windows that asked for attention.
    attention: Vec<WindowId>,
    /// Session drags the watcher was asked to run (their windows), and
    /// what drop targets said (window, accepted, action, finished).
    drags: Vec<WindowId>,
    /// Each drag's icon, if it came with one.
    drag_icons: Vec<Option<pw_proto::common::CursorImage>>,
    drag_status: Vec<(WindowId, bool, u32, bool)>,
    /// Window states apps asked for (draft 34).
    states: Vec<(WindowId, pw_proto::common::WindowState, bool)>,
    /// Windows the host told the watcher to focus.
    focused: Vec<WindowId>,
    /// Bells rung (their windows; draft 36).
    bells: Vec<WindowId>,
    /// The latest cursor a window was given.
    cursor: Option<(WindowId, pw_proto::common::Cursor)>,
}

/// Watches the host at `addr` with a viewer core until `step` says it's
/// done (or time runs out); `step` may send messages as the viewer.
/// The session's windows as the control channel lists them, asked again
/// until `enough` says so (or after a while, the last list). A control
/// client never drives the session, so asking takes nothing over: a
/// viewer attaching would, and the driving viewer's sizes would no longer
/// reach the apps (session-semantics.md).
async fn listed_windows(
    addr: SocketAddr,
    cert: &Path,
    mut enough: impl FnMut(&[pw_proto::vp::WindowInfo]) -> bool,
) -> Result<Vec<pw_proto::vp::WindowInfo>, String> {
    use pw_proto::vp::{self, control_reply::Result as R, control_request::Command as C};
    let mut host =
        pw_quic::client::connect(addr, &std::fs::read(cert).unwrap(), pw_fec_rs::ReedSolomon::default).await.map_err(|e| e.to_string())?;
    let hello = ViewerMessage::Hello {
        version: pw_proto::VERSION,
        name: "listing".into(),
        tiles: None,
        control: true,
        proof: Vec::new(),
        code: String::new(),
        own_seat: false,
        shared_pictures: false,
        passed_buffers: None,
        lossy_frames: false,
        non_visual: false,
    };
    host.outgoing.send(hello).map_err(|e| e.to_string())?;
    let (started, mut listed, mut id) = (Instant::now(), Vec::new(), 0);
    while started.elapsed() < GIVE_UP {
        id += 1;
        let ask = vp::ControlRequest { id, command: Some(C::ListWindows(Default::default())) };
        host.outgoing.send(ViewerMessage::Control(ask)).map_err(|e| e.to_string())?;
        let asked = Instant::now();
        while asked.elapsed() < Duration::from_millis(100) {
            match tokio::time::timeout(Duration::from_millis(100), host.incoming.recv()).await {
                Ok(None) => return Err("the host went away".into()),
                Ok(Some(vp::HostMessage::ControlReply(vp::ControlReply { id: r, result: Some(R::Windows(list)) }))) if r == id => {
                    listed = list.windows;
                    if enough(&listed) {
                        return Ok(listed);
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    break;
                }
                _ => {}
            }
        }
    }
    Ok(listed)
}

async fn watch(
    addr: SocketAddr,
    cert: &Path,
    mut step: impl FnMut(&mut Viewer, &Seen, &mut Vec<ViewerMessage>) -> bool,
) -> Result<Seen, String> {
    let mut host =
        pw_quic::client::connect(addr, &std::fs::read(cert).unwrap(), pw_fec_rs::ReedSolomon::default).await.map_err(|e| e.to_string())?;
    let mut viewer = Core::new(pw_codec_zstd::Zstd::new(1).unwrap());
    host.outgoing.send(viewer.hello("watching")).map_err(|e| e.to_string())?;
    let (started, mut seen, mut out) = (Instant::now(), Seen::default(), Vec::new());
    while started.elapsed() < GIVE_UP {
        if let Ok(msg) = tokio::time::timeout(Duration::from_millis(100), host.incoming.recv()).await {
            let msg = msg.ok_or("the host went away")?;
            for effect in viewer.handle(msg).map_err(|e| e.to_string())? {
                match effect {
                    Effect::Send(m) => host.outgoing.send(m).map_err(|e| e.to_string())?,
                    Effect::WindowAdded(id) => {
                        let w = viewer.window(id).expect("added");
                        println!(
                            "popups: window {id}: {:?} of {}, app id {:?}, grab {}, {:?}",
                            w.role, w.parent, w.app_id, w.grab, w.positioner
                        );
                        match w.role {
                            WindowRole::Toplevel if w.parent == 0 => (seen.toplevel, seen.app_id) = (Some(id), w.app_id.clone()),
                            WindowRole::Popup => seen.popup = Some((id, w.parent, w.grab)),
                            WindowRole::Dialog => seen.dialog = Some((id, w.parent)),
                            other => return Err(format!("an unexpected window: {other:?} of {}", w.parent)),
                        }
                    }
                    Effect::WindowRemoved(id) if seen.popup.is_some_and(|p| p.0 == id) => seen.popup_closed = true,
                    Effect::ClipboardOffered { selection: Selection::Clipboard, types } => seen.offered = types,
                    Effect::DemandsAttention(id) => seen.attention.push(id),
                    Effect::DragStarted { window, icon, .. } => {
                        seen.drags.push(window);
                        seen.drag_icons.push(icon);
                    }
                    Effect::DragStatus { window, accepted, action, finished } => {
                        seen.drag_status.push((window, accepted, action, finished))
                    }
                    Effect::StateRequested { window, state, on } => seen.states.push((window, state, on)),
                    Effect::FocusWindow(id) => seen.focused.push(id),
                    Effect::Bell { window, .. } => seen.bells.push(window),
                    Effect::Cursor { window, cursor } => seen.cursor = Some((window, cursor)),
                    Effect::ClipboardRequest { request, .. } => seen.requests.push(request),
                    Effect::ClipboardContents { request, data } => seen.contents.push((request, data.map(|d| d.to_vec()))),
                    Effect::Repositioned(id) if seen.popup.is_some_and(|p| p.0 == id) => {
                        println!("popups: popup {id} has new rules: {:?}", viewer.window(id).and_then(|w| w.positioner));
                        seen.repositioned = true;
                    }
                    _ => {}
                }
            }
        }
        let done = step(&mut viewer, &seen, &mut out);
        for m in out.drain(..) {
            host.outgoing.send(m).map_err(|e| e.to_string())?;
        }
        if done {
            break;
        }
    }
    Ok(seen)
}

/// The popup's id once it has a picture and has been moved by its app.
fn popup_shown(viewer: &Viewer, seen: &Seen) -> Option<WindowId> {
    seen.popup.map(|p| p.0).filter(|&id| seen.repositioned && viewer.window(id).is_some_and(|w| w.picture.is_some()))
}

/// A log without its colours (escape sequences up to their `m`).
fn plain(log: &str) -> String {
    let mut plain = String::with_capacity(log.len());
    let mut chars = log.chars();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => while chars.next().is_some_and(|c| c != 'm') {},
            c => plain.push(c),
        }
    }
    plain
}

/// The width the session's popup first asked for, from its bridge's log.
fn first_popup_width(log: &Path) -> Option<f64> {
    let plain = plain(&std::fs::read_to_string(log).ok()?);
    let line = plain.lines().find(|l| l.contains("window opened") && l.contains("role=Popup"))?;
    line.split_once(" width=")?.1.split_whitespace().next()?.parse().ok()
}

/// The popup and dialog belong to the window, the popup with its grab.
fn check_family(seen: &Seen) -> Result<(), String> {
    let toplevel = seen.toplevel.ok_or("no window")?;
    let (popup, parent, grab) = seen.popup.ok_or("no popup")?;
    if parent != toplevel || !grab {
        return Err(format!("the popup {popup} belongs to {parent} (not the window {toplevel}), grab {grab}"));
    }
    let (_, parent) = seen.dialog.ok_or("no dialog")?;
    if parent != toplevel {
        return Err(format!("the dialog's parent is {parent}, not the window {toplevel}"));
    }
    if !seen.popup_closed {
        return Err("dismissing the popup didn't close it".into());
    }
    Ok(())
}

fn finish(outcome: Result<(), String>, dir: &Path, logs: &[&str]) {
    BUSES.lock().unwrap_or_else(|e| e.into_inner()).remove(dir);
    let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap_or_default();
    if let Err(e) = outcome {
        let logs: String = logs.iter().map(|l| format!("\n--- {l} ---\n{}", read(l))).collect();
        panic!("{e}{logs}");
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// The session (the GTK app `app` through a bridge), the reference viewer
/// showing it on a stand-in desktop (a second bridge with its own host,
/// "desk"), and that host's viewer address, for watching the desktop.
fn on_a_desktop(runtime: &tokio::runtime::Runtime, dir: &Path, bridge: &Path, viewer: &Path, app: &str) -> (Vec<Running>, SocketAddr) {
    // Notifications never reach this desktop's real notification service.
    on_a_desktop_with(runtime, dir, bridge, viewer, app, &[], |v| {
        v.arg("--no-notifications");
    })
}

/// As [`on_a_desktop`], with capabilities granted at the session's host and
/// the viewer's command adjusted.
fn on_a_desktop_with(
    runtime: &tokio::runtime::Runtime,
    dir: &Path,
    bridge: &Path,
    viewer: &Path,
    app: &str,
    grants: &[(&str, pw_proto::common::Capability)],
    adjust: impl FnOnce(&mut Command),
) -> (Vec<Running>, SocketAddr) {
    let script = root().join(format!("testkit/apps/{app}.py"));
    on_a_desktop_running(runtime, dir, bridge, viewer, &["python3".into(), script.into_os_string()], grants, adjust)
}

/// As [`on_a_desktop_with`], the session's bridge running `command`.
fn on_a_desktop_running(
    runtime: &tokio::runtime::Runtime,
    dir: &Path,
    bridge: &Path,
    viewer: &Path,
    command: &[std::ffi::OsString],
    grants: &[(&str, pw_proto::common::Capability)],
    adjust: impl FnOnce(&mut Command),
) -> (Vec<Running>, SocketAddr) {
    on_a_desktop_configured(runtime, dir, bridge, viewer, command, grants, Default::default(), adjust)
}

/// As [`on_a_desktop_running`], the session starting with these settings.
#[allow(clippy::too_many_arguments)]
fn on_a_desktop_configured(
    runtime: &tokio::runtime::Runtime,
    dir: &Path,
    bridge: &Path,
    viewer: &Path,
    command: &[std::ffi::OsString],
    grants: &[(&str, pw_proto::common::Capability)],
    settings: pw_proto::common::AccessibilitySettings,
    adjust: impl FnOnce(&mut Command),
) -> (Vec<Running>, SocketAddr) {
    let app_addr = host_configured(runtime, dir, "app", false, grants, settings).0;
    let desk_addr = host(runtime, dir, "desk");
    let mut running = vec![bridged_command(bridge, dir, "app", command)];
    let mut desk = Command::new(bridge);
    desk.arg("--socket")
        .arg(dir.join("desk.sock"))
        .args(["--wayland-socket", "desk-0"])
        .env("XDG_RUNTIME_DIR", dir)
        .env("RUST_LOG", "debug");
    running.push(spawn(desk, &dir.join("bridge-desk.log")));
    let started = Instant::now();
    while !dir.join("desk-0").exists() && started.elapsed() < GIVE_UP {
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut cmd = Command::new(viewer);
    cmd.arg("--connect").arg(app_addr.to_string()).arg("--cert").arg(dir.join("app.der")).args(["--audio", "off"]);
    cmd.env("WAYLAND_DISPLAY", "desk-0")
        .env("XDG_RUNTIME_DIR", dir)
        .env("XDG_CONFIG_HOME", dir)
        .env("RUST_LOG", "debug")
        .env_remove("PW_VIEWER_BACKEND");
    adjust(&mut cmd);
    running.push(spawn(cmd, &dir.join("viewer.log")));
    (running, desk_addr)
}

/// A real compositor for the viewer to run on (nested-compositor CI,
/// `docs/design/coexisting.md`): sway on wlroots' headless backend,
/// drawing with pixman, with `dir` as its runtime directory, so nothing of
/// the user's desktop is touched. Stopped when dropped.
struct Sway {
    _running: Running,
    dir: PathBuf,
    /// Its Wayland display's name, in `dir`.
    display: String,
}

impl Sway {
    /// Sway with `rules` added to a config of one 1280 x 800 output,
    /// Xwayland only if `x11` (it then says its display: [`said_x11`]) and
    /// Adwaita's cursors at 24; None if sway isn't installed or doesn't
    /// start.
    fn start(dir: &Path, rules: &str, x11: bool) -> Option<Sway> {
        Command::new("sway").arg("--version").output().ok().filter(|o| o.status.success())?;
        let config = dir.join("sway.config");
        let xwayland = if x11 { format!("xwayland force\nexec {}", say_x11(dir)) } else { "xwayland disable".into() };
        let base = format!("output HEADLESS-1 resolution 1280x800\n{xwayland}\nseat seat0 xcursor_theme Adwaita 24");
        std::fs::write(&config, format!("{base}\n{rules}\n")).ok()?;
        // On wlroots 0.20.3 when scripts/wlroots.sh has built it (with a
        // copy of sway the loader lets choose its libraries): 0.20.2 can
        // leave an X11 window unmapped for good when its X message comes
        // after its surface's commit, as under load (`docs/upstream.md`).
        let (wlroots, copy) = (root().join("target/wlroots/build"), root().join("target/wlroots/sway"));
        let built = wlroots.join("libwlroots-0.20.so").exists() && copy.exists();
        let mut cmd = Command::new(if built { copy.as_path() } else { Path::new("sway") });
        if built {
            let inherited = std::env::var_os("LD_LIBRARY_PATH").unwrap_or_default();
            let paths = std::iter::once(wlroots).chain(std::env::split_paths(&inherited));
            cmd.env("LD_LIBRARY_PATH", std::env::join_paths(paths).expect("library paths"));
        }
        cmd.arg("-c")
            .arg(&config)
            .env("XDG_RUNTIME_DIR", dir)
            .env("SWAYSOCK", dir.join("sway.sock"))
            .env("WLR_BACKENDS", "headless")
            .env("WLR_RENDERER", "pixman")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            // Cursor themes from the system's alone, never the user's own.
            .env("XCURSOR_PATH", "/usr/share/icons")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .env_remove("HYPRLAND_INSTANCE_SIGNATURE");
        let running = spawn(cmd, &dir.join("sway.log"));
        let started = Instant::now();
        loop {
            let display = std::fs::read_dir(dir)
                .ok()?
                .filter_map(|e| e.ok()?.file_name().into_string().ok())
                .find(|n| n.starts_with("wayland-") && !n.ends_with(".lock"));
            if let Some(display) = display.filter(|_| dir.join("sway.sock").exists()) {
                return Some(Sway { _running: running, dir: dir.to_path_buf(), display });
            }
            if started.elapsed() > GIVE_UP {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A program on sway's display.
    fn command(&self, program: &str) -> Command {
        let mut cmd = Command::new(program);
        cmd.env("WAYLAND_DISPLAY", &self.display).env("XDG_RUNTIME_DIR", &self.dir).env("SWAYSOCK", self.dir.join("sway.sock"));
        cmd
    }

    /// Sway's screen (RGB, 1280 wide), with its cursor or without (grim).
    fn screen(&self, cursor: bool) -> Option<Vec<u8>> {
        let mut cmd = self.command("grim");
        if cursor {
            cmd.arg("-c");
        }
        let out = cmd.args(["-t", "ppm", "-"]).output().ok()?;
        ppm(&out.stdout).filter(|(w, _)| *w == 1280).map(|(_, px)| px.to_vec())
    }

    /// swaymsg's answer.
    fn msg(&self, args: &[&str]) -> Option<serde_json::Value> {
        let out = self.command("swaymsg").args(args).output().ok()?;
        serde_json::from_slice(&out.stdout).ok()
    }

    /// Every view in sway's tree (tiled or floating), depth first.
    fn views(&self) -> Vec<serde_json::Value> {
        fn walk(node: &serde_json::Value, out: &mut Vec<serde_json::Value>) {
            // A Wayland view (with an app id) or an X11 one.
            if node.get("app_id").is_some_and(|a| !a.is_null()) || node["shell"] == "xwayland" {
                out.push(node.clone());
            }
            for key in ["nodes", "floating_nodes"] {
                for child in node.get(key).and_then(|n| n.as_array()).into_iter().flatten() {
                    walk(child, out);
                }
            }
        }
        let mut out = Vec::new();
        if let Some(tree) = self.msg(&["-t", "get_tree"]) {
            walk(&tree, &mut out);
        }
        out
    }

    /// A keyboard on sway's seat until dropped (headless sway has none, so
    /// nothing has the keyboard): a virtual one, wtype's, held open by a
    /// long pause before it types a Shift.
    fn keyboard(&self, log: &Path) -> Running {
        let mut cmd = self.command("wtype");
        cmd.args(["-s", "600000", "-k", "Shift_L"]);
        spawn(cmd, log)
    }
}

/// A window on a [`Desktop`]: its title, its app's id, and its content's
/// rectangle on the screen (x, y, width, height; not its frame).
#[derive(Debug, Clone)]
struct DeskWindow {
    title: String,
    app_id: String,
    rect: (i64, i64, i64, i64),
    /// Floating (on sway; every window on KWin, which stacks them).
    floating: bool,
    /// The title of the window it's a child of, as the desktop says (KWin
    /// does; sway's tree doesn't).
    parent: Option<String>,
    /// Taken by the test's window rule ([`ruling`]): marked
    /// "ruled" and floated on sway, kept above others on KWin.
    ruled: bool,
}

/// A shell command a desktop runs once its Xwayland is there (its
/// children have `DISPLAY`), writing the display and authority to `x11`
/// in `dir`, for [`said_x11`].
fn say_x11(dir: &Path) -> String {
    let file = dir.join("x11");
    format!("printf '%s\\n%s\\n' \"$DISPLAY\" \"$XAUTHORITY\" > {}.part && mv {0}.part {0}", file.display())
}

/// The X display and authority [`say_x11`] wrote, once it has (None if it
/// never does).
fn said_x11(dir: &Path) -> Option<(String, Option<PathBuf>)> {
    let started = Instant::now();
    loop {
        if let Ok(said) = std::fs::read_to_string(dir.join("x11")) {
            let mut lines = said.lines();
            let display = lines.next().filter(|d| !d.is_empty())?.to_string();
            let auth = lines.next().filter(|a| !a.is_empty()).map(PathBuf::from);
            return Some((display, auth));
        }
        if started.elapsed() > GIVE_UP {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A real compositor, headless, for the viewer to run on: sway or KWin.
/// Each has one 1280 x 800 output, Adwaita's cursors at 24, and its
/// runtime directory and settings in the test's own directory.
trait Desktop {
    /// Its name, for messages.
    fn name(&self) -> &'static str;
    /// The test's directory (its runtime directory).
    fn dir(&self) -> &Path;
    /// Its log's file name, in the test's directory.
    fn log(&self) -> &'static str;
    /// A program on its display.
    fn command(&self, program: &str) -> Command;
    /// Its screen (RGB, 1280 x 800), with its cursor or without.
    fn screen(&self, cursor: bool) -> Option<Vec<u8>>;
    /// Its windows.
    fn windows(&self) -> Vec<DeskWindow>;
    /// Floats the window titled `title` and puts its frame at `rect` (x, y,
    /// width, height; its content a little smaller: see [`Desktop::windows`]).
    fn place(&self, title: &str, rect: (i64, i64, i64, i64));
    /// Shows another workspace (`away`), or the first again.
    fn away(&self, away: bool);
    /// Gives the window titled `title` the keyboard.
    fn focus(&self, title: &str);
    /// A keyboard on its seat ([`Keyboard`]); `held`, one there throughout
    /// (sway's are there only while typing). None if there's no way to
    /// type (sway's needs wtype).
    fn keyboard(&self, held: bool) -> Option<Keyboard>;

    /// Its X display (Xwayland's, started with [`Setup::x11`]) and the
    /// file authorising clients to it, if any; None if it has none.
    fn x11(&self) -> Option<(String, Option<PathBuf>)> {
        said_x11(self.dir())
    }
    /// A program on its X display, as an X11 client (no Wayland display):
    /// None if it has none.
    fn x11_command(&self, program: &str) -> Option<Command> {
        let (display, auth) = self.x11()?;
        let mut cmd = self.command(program);
        cmd.env_remove("WAYLAND_DISPLAY").env("DISPLAY", display);
        match auth {
            Some(auth) => cmd.env("XAUTHORITY", auth),
            None => cmd.env_remove("XAUTHORITY"),
        };
        Some(cmd)
    }

    /// Whether it draws a cursor's translucent pixels (less than half
    /// opaque: its shadow) as the theme's picture blended over what's under
    /// it, as its solid ones (within 2 of 255 levels).
    fn compares_shadows(&self) -> bool {
        true
    }
    /// How many pixels from its hotspot it may draw a cursor.
    fn hotspot_slack(&self) -> usize {
        0
    }

    /// Lets an app's keyboard grab (inhibiting the desktop's shortcuts,
    /// as desktop mode does) take hold, as the user would: GNOME asks them
    /// first, and the test answers Allow; the others grant it unasked.
    fn allow_shortcuts(&self) -> Result<(), String> {
        Ok(())
    }

    /// Its clipboard's or primary selection's text, as a program of its own
    /// reads it (wl-paste, through data control).
    fn paste(&self, selection: Selection) -> Option<String> {
        let mut cmd = self.command("wl-paste");
        cmd.arg("-n");
        if selection == Selection::Primary {
            cmd.arg("--primary");
        }
        let out = cmd.output().ok()?;
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    }
    /// Its clipboard as `mime`, as a program of its own pastes it (wl-paste).
    fn paste_type(&self, mime: &str) -> Option<String> {
        let out = self.command("wl-paste").args(["-n", "-t", mime]).output().ok()?;
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    }
    /// Copies `text` to its clipboard or primary selection, as a program of
    /// its own does (wl-copy, which stays to serve it).
    fn copy(&self, text: &str, selection: Selection) {
        let mut cmd = self.command("wl-copy");
        if selection == Selection::Primary {
            cmd.arg("--primary");
        }
        // On its input: an argument can't be longer than 128 KiB.
        let Ok(mut child) = cmd.stdin(Stdio::piped()).spawn() else { return };
        if let Some(mut input) = child.stdin.take() {
            let _ = std::io::Write::write_all(&mut input, text.as_bytes());
        }
        let _ = child.wait();
    }

    /// A pointer on its seat until dropped (headless compositors have
    /// none): `testkit/apps/pointer.py`'s virtual one; None if it found no
    /// way to make one. Make it before the clients it's for, which bind a
    /// pointer only once the seat has one.
    fn pointer(&self) -> Option<Pointer> {
        self.virtual_input("pointer.log")
    }

    /// `testkit/apps/pointer.py` on its display, logging to `log`.
    fn virtual_input(&self, log: &str) -> Option<Pointer> {
        let mut cmd = self.command("python3");
        isolate(&mut cmd, self.dir());
        cmd.arg(root().join("testkit/apps/pointer.py")).args(["1280", "800"]).stdin(Stdio::piped()).stdout(Stdio::piped());
        cmd.stderr(std::fs::File::create(self.dir().join(log)).ok()?);
        let mut running = Running::spawn(cmd).ok()?;
        let actions = running.stdin()?;
        let mut answers = std::io::BufRead::lines(std::io::BufReader::new(running.stdout()?));
        answers.next()?.ok().filter(|l| l == "ready")?;
        Some(Pointer { actions, answers, _running: running })
    }

    /// Waits until `done` holds of its windows, or gives up.
    fn wait_windows(&self, done: &dyn Fn(&[DeskWindow]) -> bool) -> Vec<DeskWindow> {
        let started = Instant::now();
        loop {
            let windows = self.windows();
            if done(&windows) || started.elapsed() > GIVE_UP {
                return windows;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Places the window titled `title` ([`Desktop::place`]) once it shows,
    /// until its content is there (within its frame's border and title
    /// bar) and stays; where it is then.
    fn place_and_wait(&self, title: &str, rect: (i64, i64, i64, i64)) -> Result<DeskWindow, String> {
        let there = |w: &DeskWindow| {
            w.title == title && (rect.0..rect.0 + 20).contains(&w.rect.0) && (rect.1..rect.1 + 60).contains(&w.rect.1) && w.rect.2 <= rect.2
        };
        let started = Instant::now();
        let mut seen = Vec::new();
        while started.elapsed() < GIVE_UP {
            if self.windows().iter().any(|w| w.title == title) {
                self.place(title, rect);
                let placed = Instant::now();
                // There, and still there a moment later (sway's tree can
                // show a window's content at its frame's top for a moment).
                let mut was = None;
                while placed.elapsed() < Duration::from_secs(2) {
                    seen = self.windows();
                    let now = seen.iter().find(|w| there(w)).map(|w| w.rect);
                    if now.is_some() && now == was {
                        return Ok(seen.into_iter().find(|w| there(w)).expect("there"));
                    }
                    was = now;
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if seen.is_empty() {
            seen = self.windows();
        }
        Err(format!("{} never put {title} at {rect:?}: {seen:?}", self.name()))
    }
}

impl Desktop for Sway {
    fn name(&self) -> &'static str {
        "sway"
    }
    fn dir(&self) -> &Path {
        &self.dir
    }
    fn log(&self) -> &'static str {
        "sway.log"
    }
    fn command(&self, program: &str) -> Command {
        Sway::command(self, program)
    }
    fn screen(&self, cursor: bool) -> Option<Vec<u8>> {
        Sway::screen(self, cursor)
    }
    fn windows(&self) -> Vec<DeskWindow> {
        self.views()
            .iter()
            .map(|v| {
                let n = |r: &serde_json::Value, k: &str| r[k].as_i64().unwrap_or(0);
                let (r, w) = (&v["rect"], &v["window_rect"]);
                let floating = v["type"] == "floating_con";
                DeskWindow {
                    title: v["name"].as_str().unwrap_or_default().into(),
                    // An X11 window's is its class.
                    app_id: v["app_id"].as_str().or(v["window_properties"]["class"].as_str()).unwrap_or_default().into(),
                    rect: (n(r, "x") + n(w, "x"), n(r, "y") + n(w, "y"), n(w, "width"), n(w, "height")),
                    floating,
                    parent: None,
                    ruled: floating && v["marks"].as_array().is_some_and(|m| m.iter().any(|m| m == "ruled")),
                }
            })
            .collect()
    }
    fn place(&self, title: &str, (x, y, w, h): (i64, i64, i64, i64)) {
        let criteria = format!("[title=\"^{title}$\"] floating enable, resize set {w} {h}, move position {x} {y}");
        let _ = self.command("swaymsg").arg(criteria).output();
    }
    fn away(&self, away: bool) {
        let _ = self.command("swaymsg").arg(if away { "workspace 2" } else { "workspace 1" }).output();
    }
    fn focus(&self, title: &str) {
        let _ = self.command("swaymsg").arg(format!("[title=\"^{title}$\"] focus")).output();
    }
    fn keyboard(&self, held: bool) -> Option<Keyboard> {
        Command::new("wtype").output().ok()?;
        let held = held.then(|| Sway::keyboard(self, &self.dir.join("wtype.log")));
        Some(Keyboard::Wtype { display: self.display.clone(), dir: self.dir.clone(), _held: held })
    }
}

/// KWin, headless (`kwin_wayland --virtual`), for the same tests as sway:
/// its settings, data and runtime directory in the test's own directory, on
/// the test's own session bus (`bus_for`), which it reads the screen and
/// runs scripts through. Its screenshots need OpenGL, so a GPU's render
/// node (6.8.3 crashes taking one with QPainter). Stopped when dropped.
struct Kwin {
    _running: Running,
    dir: PathBuf,
    /// Its session bus, and a runtime to call it on.
    bus: zbus::Connection,
    runtime: tokio::runtime::Runtime,
    /// Scripts run so far (each its own name and marker).
    scripts: std::cell::Cell<u32>,
}

impl Kwin {
    /// KWin with one 1280 x 800 output, two virtual desktops, Adwaita's
    /// cursors at 24, no screen-edge actions, animations or screen locker;
    /// None if it isn't installed, doesn't start or can't read its screen.
    fn start(dir: &Path, extra: &[(&str, &str)], x11: bool) -> Option<Kwin> {
        Command::new("kwin_wayland").arg("--version").output().ok().filter(|o| o.status.success())?;
        let home = dir.join("kwin-home");
        let config = home.join(".config");
        std::fs::create_dir_all(&config).ok()?;
        let edges =
            ["Top", "TopRight", "Right", "BottomRight", "Bottom", "BottomLeft", "Left", "TopLeft"].map(|e| format!("{e}=None\n")).concat();
        let mut files = vec![
            (
                "kwinrc",
                format!(
                    "[Desktops]\nNumber=2\nRows=1\n\n[ElectricBorders]\n{edges}\n[Effect-overview]\nBorderActivate=9\n\n[Windows]\nFocusStealingPreventionLevel=0\n"
                ),
            ),
            ("kdeglobals", "[KDE]\nAnimationDurationFactor=0\n".into()),
            ("kcminputrc", "[Mouse]\ncursorTheme=Adwaita\ncursorSize=24\n".into()),
            ("kscreenlockerrc", "[Daemon]\nAutolock=false\nLockOnResume=false\n".into()),
        ];
        // The test's own, added to its file.
        for &(name, text) in extra {
            match files.iter_mut().find(|(n, _)| *n == name) {
                Some((_, base)) => *base = format!("{base}\n{text}"),
                None => files.push((name, text.to_string())),
            }
        }
        for (name, text) in files {
            std::fs::write(config.join(name), text).ok()?;
        }
        let mut cmd = Command::new("kwin_wayland");
        if x11 {
            // Xwayland, and a program it runs once that's started, saying
            // its display (each argument a command line of its own).
            let say = dir.join("say-x11.sh");
            std::fs::write(&say, say_x11(dir)).ok()?;
            cmd.arg("--xwayland").arg(format!("sh {}", say.display()));
        }
        cmd.args(["--virtual", "--width", "1280", "--height", "800", "--socket", "kw-0"])
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &config)
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .env("XDG_RUNTIME_DIR", dir)
            // Cursor themes from the system's alone, never the user's own.
            .env("XCURSOR_PATH", "/usr/share/icons")
            // Its log (and scripts' print) to its stderr, not the journal.
            .env("QT_FORCE_STDERR_LOGGING", "1")
            .env("QT_LOGGING_RULES", "kwin_scripting.debug=true");
        // Nothing of the user's desktop: its display, cursors, compose
        // file and input method.
        for name in [
            "WAYLAND_DISPLAY",
            "DISPLAY",
            "HYPRLAND_INSTANCE_SIGNATURE",
            "QT_QPA_PLATFORM",
            "QT_QPA_PLATFORMTHEME",
            "QT_IM_MODULE",
            "XMODIFIERS",
            "XCOMPOSEFILE",
            "XCURSOR_THEME",
            "XCURSOR_SIZE",
        ] {
            cmd.env_remove(name);
        }
        let running = spawn(cmd, &dir.join("kwin.log"));
        let started = Instant::now();
        while !dir.join("kw-0").exists() {
            if started.elapsed() > GIVE_UP {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
        let address = bus_for(dir)?;
        let bus = runtime.block_on(async { zbus::connection::Builder::address(address.as_str())?.build().await }).ok()?;
        let kwin = Kwin { _running: running, dir: dir.to_path_buf(), bus, runtime, scripts: std::cell::Cell::new(0) };
        // Ready once it reads its screen.
        while kwin.screen(false).is_none() {
            if started.elapsed() > GIVE_UP {
                return None;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Some(kwin)
    }

    /// Runs `script` (KWin's JavaScript) and returns what it printed after
    /// `MARK` (the script's own marker, which it must print once).
    fn script(&self, script: &str) -> Option<String> {
        let n = self.scripts.get() + 1;
        self.scripts.set(n);
        let (name, mark) = (format!("waymore-{n}"), format!("WAYMORE-{n} "));
        let path = self.dir.join(format!("kwin-script-{n}.js"));
        std::fs::write(&path, script.replace("MARK", &mark)).ok()?;
        let path = path.to_str()?.to_string();
        let id: i32 = self
            .runtime
            .block_on(async {
                let reply = self
                    .bus
                    .call_method(
                        Some("org.kde.KWin"),
                        "/Scripting",
                        Some("org.kde.kwin.Scripting"),
                        "loadScript",
                        &(path.as_str(), name.as_str()),
                    )
                    .await?;
                reply.body().deserialize::<i32>()
            })
            .ok()?;
        let _ = self.runtime.block_on(self.bus.call_method(
            Some("org.kde.KWin"),
            format!("/Scripting/Script{id}").as_str(),
            Some("org.kde.kwin.Script"),
            "run",
            &(),
        ));
        let started = Instant::now();
        let said = loop {
            let log = std::fs::read_to_string(self.dir.join("kwin.log")).unwrap_or_default();
            if let Some(line) = log.lines().find_map(|l| l.split_once(&mark).map(|(_, said)| said.to_string())) {
                break Some(line);
            }
            if started.elapsed() > Duration::from_secs(5) {
                break None;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let _ = self.runtime.block_on(self.bus.call_method(
            Some("org.kde.KWin"),
            "/Scripting",
            Some("org.kde.kwin.Scripting"),
            "unloadScript",
            &(name.as_str(),),
        ));
        said
    }
}

impl Desktop for Kwin {
    fn name(&self) -> &'static str {
        "KWin"
    }
    fn dir(&self) -> &Path {
        &self.dir
    }
    fn log(&self) -> &'static str {
        "kwin.log"
    }
    fn command(&self, program: &str) -> Command {
        let mut cmd = Command::new(program);
        cmd.env("WAYLAND_DISPLAY", "kw-0").env("XDG_RUNTIME_DIR", &self.dir);
        cmd
    }
    /// KWin's `org.kde.KWin.ScreenShot2.CaptureWorkspace`, its picture
    /// written to a pipe.
    fn screen(&self, cursor: bool) -> Option<Vec<u8>> {
        use std::collections::HashMap;
        use std::io::Read;
        use zbus::zvariant::{Fd, OwnedValue, Value};
        let (mut reader, writer) = std::io::pipe().ok()?;
        let options: HashMap<&str, Value> =
            HashMap::from([("include-cursor", Value::from(cursor)), ("native-resolution", Value::from(true))]);
        let said: HashMap<String, OwnedValue> = self
            .runtime
            .block_on(async {
                let reply = self
                    .bus
                    .call_method(
                        Some("org.kde.KWin"),
                        "/org/kde/KWin/ScreenShot2",
                        Some("org.kde.KWin.ScreenShot2"),
                        "CaptureWorkspace",
                        &(options, Fd::from(&writer)),
                    )
                    .await?;
                reply.body().deserialize::<HashMap<String, OwnedValue>>()
            })
            .ok()?;
        drop(writer);
        let field = |k: &str| said.get(k).and_then(|v| u32::try_from(v).ok()).map(|v| v as usize);
        let (width, height, stride, format) = (field("width")?, field("height")?, field("stride")?, field("format")?);
        let mut data = vec![0; stride * height];
        reader.read_exact(&mut data).ok()?;
        if (width, height) != (1280, 800) {
            return None;
        }
        // QImage's formats: RGBX8888 and RGBA8888 (16 to 18) in byte order;
        // RGB32 and ARGB32 (4 to 6) as little-endian words, so BGRA.
        let order: [usize; 3] = match format {
            16..=18 => [0, 1, 2],
            4..=6 => [2, 1, 0],
            _ => return None,
        };
        let mut rgb = Vec::with_capacity(width * height * 3);
        for row in data.chunks(stride) {
            for p in row[..width * 4].chunks(4) {
                rgb.extend(order.map(|c| p[c]));
            }
        }
        Some(rgb)
    }
    fn windows(&self) -> Vec<DeskWindow> {
        let script = "print(\"MARK\" + JSON.stringify(workspace.windowList().filter(w => w.normalWindow || w.dialog).map(w => \
            ({ title: w.caption, app_id: w.resourceClass, x: w.clientGeometry.x, y: w.clientGeometry.y, \
               width: w.clientGeometry.width, height: w.clientGeometry.height, \
               parent: w.transientFor ? w.transientFor.caption : null, above: w.keepAbove }))));";
        let Some(said) = self.script(script) else { return Vec::new() };
        let windows: Vec<serde_json::Value> = serde_json::from_str(&said).unwrap_or_default();
        windows
            .iter()
            .map(|w| {
                let n = |k: &str| w[k].as_f64().unwrap_or(0.0).round() as i64;
                DeskWindow {
                    title: w["title"].as_str().unwrap_or_default().into(),
                    app_id: w["app_id"].as_str().unwrap_or_default().into(),
                    rect: (n("x"), n("y"), n("width"), n("height")),
                    floating: true,
                    parent: w["parent"].as_str().map(Into::into),
                    ruled: w["above"] == true,
                }
            })
            .collect()
    }
    fn place(&self, title: &str, (x, y, w, h): (i64, i64, i64, i64)) {
        let title = serde_json::to_string(title).unwrap_or_default();
        self.script(&format!(
            "for (const w of workspace.windowList()) if (w.caption === {title}) \
             w.frameGeometry = {{ x: {x}, y: {y}, width: {w}, height: {h} }}; print(\"MARK\");"
        ));
    }
    fn away(&self, away: bool) {
        self.script(&format!("workspace.currentDesktop = workspace.desktops[{}]; print(\"MARK\");", u8::from(away)));
    }
    fn focus(&self, title: &str) {
        let title = serde_json::to_string(title).unwrap_or_default();
        self.script(&format!(
            "for (const w of workspace.windowList()) if (w.caption === {title}) workspace.activeWindow = w; print(\"MARK\");"
        ));
    }
    fn keyboard(&self, _held: bool) -> Option<Keyboard> {
        self.virtual_input("keyboard.log").map(Keyboard::Fake)
    }
}

/// GNOME Shell's settings for the tests (a GSettings keyfile): Adwaita's
/// cursors at 24, no animations, hot corner, edge tiling, notification
/// banners, screen lock or welcome tour, and two fixed workspaces.
const GNOME_SETTINGS: &str = "[org/gnome/desktop/interface]
cursor-theme='Adwaita'
cursor-size=24
enable-animations=false
enable-hot-corners=false

[org/gnome/mutter]
dynamic-workspaces=false
edge-tiling=false

[org/gnome/desktop/wm/preferences]
num-workspaces=2

[org/gnome/desktop/notifications]
show-banners=false

[org/gnome/desktop/screensaver]
lock-enabled=false

[org/gnome/desktop/session]
idle-delay=uint32 0

[org/gnome/shell]
welcome-dialog-last-shown-version='999'
";

/// The automation script GNOME Shell runs at start (`--automation-script`,
/// its own for performance tests): unsafe mode on, so its Eval answers the
/// tests; its overview, which it starts in, hidden; then it waits for ever.
const GNOME_START: &str = "export var METRICS = {};
export async function run() {
    globalThis.Main = await import('resource:///org/gnome/shell/ui/main.js');
    global.context.unsafe_mode = true;
    Main.overview.hide();
    await new Promise(() => {});
}
export function finish() {}
";

/// GNOME Shell (on Mutter), headless (`gnome-shell --headless
/// --virtual-monitor`), for the same tests as sway and KWin: its home,
/// settings and runtime directory in the test's own directory, on the
/// test's own session bus. Tests drive it through its Eval, which only its
/// unsafe mode answers ([`GNOME_START`] turns that on). Stopped when
/// dropped.
struct Gnome {
    _running: Running,
    dir: PathBuf,
    /// Its session bus, and a runtime to call it on.
    bus: zbus::Connection,
    runtime: tokio::runtime::Runtime,
    /// Screenshots taken so far (each a file of its own).
    shots: std::cell::Cell<u32>,
}

impl Gnome {
    /// GNOME Shell with one 1280 x 800 virtual monitor and
    /// [`GNOME_SETTINGS`], running `setup` (JavaScript) once it answers;
    /// None if it isn't installed or doesn't start.
    fn start(dir: &Path, setup: &str, x11: bool) -> Option<Gnome> {
        Command::new("gnome-shell").arg("--version").output().ok().filter(|o| o.status.success())?;
        let home = dir.join("gnome-home");
        let settings = home.join(".config/glib-2.0/settings");
        std::fs::create_dir_all(&settings).ok()?;
        std::fs::write(settings.join("keyfile"), GNOME_SETTINGS).ok()?;
        let script = dir.join("gnome-start.js");
        std::fs::write(&script, GNOME_START).ok()?;
        let mut cmd = Command::new("gnome-shell");
        cmd.args(["--headless", "--wayland", "--virtual-monitor", "1280x800", "--wayland-display", "gs-0"]);
        if !x11 {
            cmd.arg("--no-x11");
        }
        cmd.arg(format!("--automation-script={}", script.display()))
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .env("XDG_RUNTIME_DIR", dir)
            .env("GSETTINGS_BACKEND", "keyfile")
            // Cursor themes from the system's alone, never the user's own.
            .env("XCURSOR_PATH", "/usr/share/icons");
        // Nothing of the user's desktop: its display, cursors, compose
        // file and input method.
        for name in [
            "WAYLAND_DISPLAY",
            "DISPLAY",
            "HYPRLAND_INSTANCE_SIGNATURE",
            "QT_QPA_PLATFORM",
            "QT_IM_MODULE",
            "GTK_IM_MODULE",
            "XMODIFIERS",
            "XCOMPOSEFILE",
            "XCURSOR_THEME",
            "XCURSOR_SIZE",
        ] {
            cmd.env_remove(name);
        }
        let running = spawn(cmd, &dir.join("gnome-shell.log"));
        let started = Instant::now();
        while !dir.join("gs-0").exists() {
            if started.elapsed() > GIVE_UP {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
        let address = bus_for(dir)?;
        let bus = runtime.block_on(async { zbus::connection::Builder::address(address.as_str())?.build().await }).ok()?;
        let gnome = Gnome { _running: running, dir: dir.to_path_buf(), bus, runtime, shots: std::cell::Cell::new(0) };
        // Ready once its Eval answers, its overview hidden.
        while gnome.eval("Main.overview.hide(); Main.overview.visible").as_deref() != Some("false") {
            if started.elapsed() > GIVE_UP {
                return None;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        // A setup it refuses is the test's mistake, never a skip.
        assert!(setup.is_empty() || gnome.eval(&format!("{setup}; true")).is_some(), "GNOME Shell refused the test's setup: {setup}");
        Some(gnome)
    }

    /// GNOME Shell's Eval of `code`: its result as JSON; None if refused or
    /// it threw.
    fn eval(&self, code: &str) -> Option<String> {
        let (ok, result): (bool, String) = self
            .runtime
            .block_on(async {
                let reply =
                    self.bus.call_method(Some("org.gnome.Shell"), "/org/gnome/Shell", Some("org.gnome.Shell"), "Eval", &(code,)).await?;
                reply.body().deserialize::<(bool, String)>()
            })
            .ok()?;
        ok.then_some(result)
    }

    /// What `code` makes, a value JSON.stringify'd in the shell, parsed.
    fn eval_json(&self, code: &str) -> Option<serde_json::Value> {
        let said: String = serde_json::from_str(&self.eval(&format!("JSON.stringify({code})"))?).ok()?;
        serde_json::from_str(&said).ok()
    }

    /// JavaScript that runs `body` with `w` each window titled `title`.
    /// St's name for a selection.
    fn clipboard_type(selection: Selection) -> &'static str {
        match selection {
            Selection::Primary => "PRIMARY",
            _ => "CLIPBOARD",
        }
    }

    fn for_window(title: &str, body: &str) -> String {
        let title = serde_json::to_string(title).unwrap_or_default();
        format!("for (const w of global.display.list_all_windows()) if (w.get_title() === {title}) {{ {body} }} true")
    }
}

impl Desktop for Gnome {
    fn name(&self) -> &'static str {
        "GNOME"
    }
    /// Its Xwayland's display and authority, which it puts in its own
    /// environment for its children.
    fn x11(&self) -> Option<(String, Option<PathBuf>)> {
        let said = self.eval_json("[imports.gi.GLib.getenv('DISPLAY'), imports.gi.GLib.getenv('XAUTHORITY')]")?;
        let display = said[0].as_str().filter(|d| !d.is_empty())?.to_string();
        Some((display, said[1].as_str().filter(|a| !a.is_empty()).map(PathBuf::from)))
    }
    fn dir(&self) -> &Path {
        &self.dir
    }
    fn log(&self) -> &'static str {
        "gnome-shell.log"
    }
    fn command(&self, program: &str) -> Command {
        let mut cmd = Command::new(program);
        cmd.env("WAYLAND_DISPLAY", "gs-0").env("XDG_RUNTIME_DIR", &self.dir);
        isolate(&mut cmd, &self.dir);
        cmd
    }
    /// `org.gnome.Shell.Screenshot.Screenshot` (allowed in unsafe mode), a
    /// PNG it writes.
    fn screen(&self, cursor: bool) -> Option<Vec<u8>> {
        let n = self.shots.get() + 1;
        self.shots.set(n);
        let path = self.dir.join(format!("gnome-shot-{n}.png"));
        let file = path.to_str()?.to_string();
        let (done, _): (bool, String) = self
            .runtime
            .block_on(async {
                let reply = self
                    .bus
                    .call_method(
                        Some("org.gnome.Shell"),
                        "/org/gnome/Shell/Screenshot",
                        Some("org.gnome.Shell.Screenshot"),
                        "Screenshot",
                        &(cursor, false, file.as_str()),
                    )
                    .await?;
                reply.body().deserialize::<(bool, String)>()
            })
            .ok()?;
        let png = std::fs::read(&path).ok();
        let _ = std::fs::remove_file(&path);
        if !done {
            return None;
        }
        let mut decoder = png::Decoder::new(std::io::Cursor::new(png?));
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
        let mut reader = decoder.read_info().ok()?;
        let mut data = vec![0; reader.output_buffer_size()];
        let info = reader.next_frame(&mut data).ok()?;
        if (info.width, info.height) != (1280, 800) {
            return None;
        }
        let channels = match info.color_type {
            png::ColorType::Rgb => 3,
            png::ColorType::Rgba => 4,
            _ => return None,
        };
        let mut rgb = Vec::with_capacity(1280 * 800 * 3);
        for row in data.chunks(info.line_size).take(800) {
            for p in row[..1280 * channels].chunks(channels) {
                rgb.extend_from_slice(&p[..3]);
            }
        }
        Some(rgb)
    }
    /// Content rectangles: an X11 window's inside the frame GNOME draws
    /// it (a Wayland window's frame is its content, without its shadow).
    fn windows(&self) -> Vec<DeskWindow> {
        let code = "global.display.list_all_windows().filter(w => [0, 3, 4].includes(w.get_window_type())).map(w => { \
            const f = w.get_frame_rect(); const p = w.get_transient_for(); \
            const r = w.get_client_type() === 1 && w.decorated ? w.frame_rect_to_client_rect(f) : f; \
            return { title: w.get_title(), app_id: w.get_wm_class(), x: r.x, y: r.y, width: r.width, height: r.height, \
                     parent: p ? p.get_title() : null, above: w.is_above() }; })";
        let Some(serde_json::Value::Array(windows)) = self.eval_json(code) else { return Vec::new() };
        windows
            .iter()
            .map(|w| {
                let n = |k: &str| w[k].as_i64().unwrap_or(0);
                DeskWindow {
                    title: w["title"].as_str().unwrap_or_default().into(),
                    app_id: w["app_id"].as_str().unwrap_or_default().into(),
                    rect: (n("x"), n("y"), n("width"), n("height")),
                    floating: true,
                    parent: w["parent"].as_str().map(Into::into),
                    ruled: w["above"] == true,
                }
            })
            .collect()
    }
    fn place(&self, title: &str, (x, y, w, h): (i64, i64, i64, i64)) {
        self.eval(&Gnome::for_window(
            title,
            &format!(
                "if (w.maximized_horizontally || w.maximized_vertically) {{ try {{ w.unmaximize(); }} \
                 catch (e) {{ w.unmaximize(imports.gi.Meta.MaximizeFlags.BOTH); }} }} \
                 let r = {{ x: {x}, y: {y}, width: {w}, height: {h} }}; \
                 if (w.get_client_type() === 1 && w.decorated) {{ \
                 let R; try {{ R = imports.gi.Mtk.Rectangle; }} catch (e) {{ R = imports.gi.Meta.Rectangle; }} \
                 r = w.client_rect_to_frame_rect(new R(r)); }} \
                 w.move_resize_frame(true, r.x, r.y, r.width, r.height);"
            ),
        ));
    }
    fn away(&self, away: bool) {
        self.eval(&format!(
            "global.workspace_manager.get_workspace_by_index({}).activate(global.get_current_time()); true",
            u8::from(away)
        ));
    }
    fn focus(&self, title: &str) {
        self.eval(&Gnome::for_window(title, "w.activate(global.get_current_time());"));
    }
    fn keyboard(&self, _held: bool) -> Option<Keyboard> {
        self.virtual_input("keyboard.log").map(Keyboard::Fake)
    }
    /// GNOME draws a cursor's faint shadow its own way (lighter, or for
    /// the text cursor, darker and lighter by up to 17 levels; not a plain
    /// blend, nor one in linear light), its solid pixels exactly.
    fn compares_shadows(&self) -> bool {
        false
    }
    /// And Adwaita's text cursor a pixel below its hotspot (its crosshair
    /// exactly there).
    fn hotspot_slack(&self) -> usize {
        1
    }
    /// Its "Allow inhibiting shortcuts" dialog, once it shows, answered
    /// Allow (its button clicked, as assistive technology does).
    fn allow_shortcuts(&self) -> Result<(), String> {
        let press = "(() => { const find = (a, f) => f(a) ? a : a.get_children().reduce((got, c) => got ?? find(c, f), null); \
            for (const d of Main.layoutManager.modalDialogGroup.get_children()) { \
              if (!d.visible || !find(d, a => a instanceof imports.gi.St.Label && a.text === 'Allow inhibiting shortcuts')) continue; \
              const allow = find(d, a => a instanceof imports.gi.St.Button && a.label === 'Allow'); \
              if (allow) { allow.emit('clicked', 1); return true; } } \
            return false; })()";
        let started = Instant::now();
        while started.elapsed() < GIVE_UP {
            if self.eval(press).as_deref() == Some("true") {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err("GNOME never asked to allow inhibiting its shortcuts".into())
    }
    /// The shell's own clipboard (St's): GNOME has no data control.
    fn paste(&self, selection: Selection) -> Option<String> {
        let kind = Gnome::clipboard_type(selection);
        self.eval(&format!(
            "globalThis.waymorePaste = null; imports.gi.St.Clipboard.get_default().get_text(imports.gi.St.ClipboardType.{kind}, \
             (c, text) => {{ globalThis.waymorePaste = text ?? ''; }}); true"
        ))?;
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(2) {
            if let Some(text) = self.eval_json("globalThis.waymorePaste").and_then(|v| v.as_str().map(Into::into)) {
                return Some(text);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }
    fn copy(&self, text: &str, selection: Selection) {
        let (text, kind) = (serde_json::to_string(text).unwrap_or_default(), Gnome::clipboard_type(selection));
        self.eval(&format!("imports.gi.St.Clipboard.get_default().set_text(imports.gi.St.ClipboardType.{kind}, {text}); true"));
    }
}

/// Which compositor a test runs on.
#[derive(Clone, Copy)]
enum Compositor {
    Sway,
    Kwin,
    Gnome,
}

/// A test's own settings for each desktop ([`Compositor::start_with`]).
#[derive(Default)]
struct Setup<'a> {
    /// Sway's config lines (it tiles, unless they say otherwise).
    sway: &'a str,
    /// KWin's settings, each a file and text added to its own.
    kwin: &'a [(&'a str, &'a str)],
    /// JavaScript GNOME Shell runs once started (through its Eval).
    gnome: &'a str,
    /// Xwayland, so X11 programs run on it ([`Desktop::x11_command`]).
    x11: bool,
}

impl Compositor {
    /// It, started in `dir`; None (the test skips, saying so) if it isn't
    /// installed or doesn't start. Sway floats every window, as KWin (a
    /// stacking window manager) has them: each opens at its own size and
    /// tests place them, nothing tiled moving as others come and go.
    fn start(self, dir: &Path) -> Option<Box<dyn Desktop>> {
        self.start_with(dir, &Setup { sway: "for_window [title=\".*\"] floating enable", ..Setup::default() })
    }

    /// As [`Compositor::start`], with the test's own settings.
    fn start_with(self, dir: &Path, setup: &Setup) -> Option<Box<dyn Desktop>> {
        let desk: Option<Box<dyn Desktop>> = match self {
            Compositor::Sway => Sway::start(dir, setup.sway, setup.x11).map(|s| Box::new(s) as Box<dyn Desktop>),
            Compositor::Kwin => Kwin::start(dir, setup.kwin, setup.x11).map(|k| Box::new(k) as Box<dyn Desktop>),
            Compositor::Gnome => Gnome::start(dir, setup.gnome, setup.x11).map(|g| Box::new(g) as Box<dyn Desktop>),
        };
        if desk.is_none() {
            match self {
                Compositor::Sway => println!("coexisting: sway isn't installed or didn't start headless: skipped"),
                Compositor::Kwin => {
                    println!("coexisting: KWin isn't installed, or didn't start or read its screen headless (it needs a GPU): skipped")
                }
                Compositor::Gnome => println!("coexisting: GNOME Shell isn't installed or didn't start headless: skipped"),
            }
        }
        desk
    }
}

/// A window rule for windows of `app_id`, as each desktop has them (what
/// [`DeskWindow::ruled`] reads): sway's marks them "ruled" and floats
/// them, KWin's (`kwinrulesrc`, matching the window's class, which is its
/// app id) keeps them above others, and GNOME's (it has no rules of its
/// own: a handler in the shell, as an extension's would be) does too.
fn ruling(app_id: &str) -> (String, String, String) {
    let sway = format!("for_window [app_id=\"{app_id}\"] mark ruled, floating enable");
    let kwin = format!(
        "[General]\ncount=1\nrules=1\n\n[1]\nDescription=waymore's test rule\nwmclass={app_id}\nwmclassmatch=1\nwmclasscomplete=false\nabove=true\naboverule=2\n"
    );
    let gnome = format!(
        "const rule = w => {{ if (w.get_wm_class() === \"{app_id}\" && !w.is_above()) w.make_above(); }}; \
         global.display.connect('window-created', (d, w) => {{ rule(w); w.connect('notify::wm-class', () => rule(w)); }});"
    );
    (sway, kwin, gnome)
}

/// A key or keys typed on a [`Keyboard`].
#[derive(Clone, Copy)]
enum Key<'a> {
    /// Text, a character at a time (letters, digits, space and `!`).
    Text(&'a str),
    /// A key (its keysym's name: `a`, `BackSpace`, `Control_L`) pressed, or let go.
    Down(&'a str),
    Up(&'a str),
    /// Pressed and let go.
    Tap(&'a str),
    /// Ctrl said to be down (or up again): on sway with no key pressed (a
    /// virtual keyboard can say so), on KWin by its key.
    Ctrl(bool),
    /// A pause, in milliseconds.
    Pause(u64),
}

/// A keyboard on a desktop ([`Desktop::keyboard`]).
enum Keyboard {
    /// Sway's: wtype, a virtual keyboard of its own for each call to
    /// [`Keyboard::keys`] (`_held`: one more, open until dropped).
    Wtype { display: String, dir: PathBuf, _held: Option<Running> },
    /// KWin's fake input, through `pointer.py` (its keys evdev's).
    Fake(Pointer),
}

impl Keyboard {
    /// Types `keys`, returning once they're typed.
    fn keys(&mut self, keys: &[Key]) -> Result<(), String> {
        match self {
            Keyboard::Wtype { display, dir, .. } => {
                let mut cmd = Command::new("wtype");
                cmd.env("WAYLAND_DISPLAY", display).env("XDG_RUNTIME_DIR", dir).args(["-d", "50"]);
                for key in keys {
                    match *key {
                        Key::Text(text) => cmd.arg(text),
                        Key::Down(k) => cmd.args(["-P", k]),
                        Key::Up(k) => cmd.args(["-p", k]),
                        Key::Tap(k) => cmd.args(["-k", k]),
                        Key::Ctrl(down) => cmd.args([if down { "-M" } else { "-m" }, "ctrl"]),
                        Key::Pause(ms) => cmd.args(["-s", &ms.to_string()]),
                    };
                }
                cmd.output().map(drop).map_err(|e| format!("wtype: {e}"))
            }
            Keyboard::Fake(keyboard) => {
                let code = |k: &str| evdev(k).ok_or_else(|| format!("no evdev key for {k}"));
                for key in keys {
                    match *key {
                        Key::Text(text) => {
                            for c in text.chars() {
                                let (shift, name) = match c {
                                    '!' => (true, "1".to_string()),
                                    ' ' => (false, "space".to_string()),
                                    c => (c.is_ascii_uppercase(), c.to_ascii_lowercase().to_string()),
                                };
                                let k = code(&name)?;
                                if shift {
                                    keyboard.act("keydown 42")?;
                                }
                                keyboard.act(&format!("keydown {k}"))?;
                                keyboard.act(&format!("keyup {k}"))?;
                                if shift {
                                    keyboard.act("keyup 42")?;
                                }
                                std::thread::sleep(Duration::from_millis(50));
                            }
                        }
                        Key::Down(k) => keyboard.act(&format!("keydown {}", code(k)?))?,
                        Key::Up(k) => keyboard.act(&format!("keyup {}", code(k)?))?,
                        Key::Tap(k) => {
                            keyboard.act(&format!("keydown {}", code(k)?))?;
                            keyboard.act(&format!("keyup {}", code(k)?))?;
                        }
                        Key::Ctrl(down) => keyboard.act(&format!("{} 29", if down { "keydown" } else { "keyup" }))?,
                        Key::Pause(ms) => std::thread::sleep(Duration::from_millis(ms)),
                    }
                }
                Ok(())
            }
        }
    }
}

/// A key's evdev code on a US keyboard, by its keysym's name.
fn evdev(name: &str) -> Option<u32> {
    const LETTERS: &str = "qwertyuiop....asdfghjkl.....zxcvbnm";
    let named = match name {
        "BackSpace" => 14,
        "Return" => 28,
        "space" => 57,
        "Shift_L" => 42,
        "Control_L" => 29,
        "0" => 11,
        _ => 0,
    };
    if named != 0 {
        return Some(named);
    }
    let mut chars = name.chars();
    let c = chars.next().filter(|_| chars.next().is_none())?;
    match c {
        '1'..='9' => Some(c as u32 - '1' as u32 + 2),
        'a'..='z' => LETTERS.find(c).map(|at| at as u32 + 16),
        _ => None,
    }
}

/// A virtual pointer on a desktop ([`Desktop::pointer`]).
struct Pointer {
    actions: std::process::ChildStdin,
    answers: std::io::Lines<std::io::BufReader<std::process::ChildStdout>>,
    _running: Running,
}

impl Pointer {
    /// Does `action` (`move X Y`, `nudge DX DY`, `wheel N`, `press B`,
    /// `release B`, on KWin `keydown K` and `keyup K`; see `pointer.py`) and
    /// returns once the compositor has taken it.
    fn act(&mut self, action: &str) -> Result<(), String> {
        use std::io::Write;
        writeln!(self.actions, "{action}").map_err(|e| format!("pointer.py: {e}"))?;
        match self.answers.next() {
            Some(Ok(answer)) if answer == "ok" => Ok(()),
            answer => Err(format!("pointer.py answered {answer:?} to {action}")),
        }
    }
}

/// Drags with sway's own pointer (draft 33; `docs/design/drag-and-drop.md`):
/// `testkit/apps/drag.py` in the session, through the bridge and the
/// reference viewer, and its copy on sway itself as the desktop's own
/// program ("Desk Source", "Desk Target"); a virtual pointer presses,
/// moves a step at a time (as a hand does) and lets go:
/// 1. the desktop's Source dropped on the session's Target, which reads
///    it through the viewer;
/// 2. the session's Source dropped on the desktop's Target, which reads
///    it: the viewer starts the desktop's drag with the press's serial;
/// 3. the session's Source on its Target, two of the viewer's windows, a
///    drag through sway between them.
///
/// Each press waits for its window to say the pointer came in (sway lays
/// windows out again as each opens, and the tree may say where one will be
/// before it's there).
#[test]
fn on_sway_drags_with_the_pointer_cross_every_way() {
    drags_with_the_pointer(Compositor::Sway, false);
}

/// As [`on_sway_drags_with_the_pointer_cross_every_way`], on KWin.
#[test]
fn on_kwin_drags_with_the_pointer_cross_every_way() {
    drags_with_the_pointer(Compositor::Kwin, false);
}

/// As [`on_sway_drags_with_the_pointer_cross_every_way`], on GNOME Shell.
#[test]
fn on_gnome_drags_with_the_pointer_cross_every_way() {
    drags_with_the_pointer(Compositor::Gnome, false);
}

/// As [`on_sway_drags_with_the_pointer_cross_every_way`], on X11: the
/// viewer on winit and the desktop's GTK app both X11 clients of sway's
/// Xwayland, so every drag is XDND (the viewer's own, `x11_clipboard`'s
/// `dnd`), the desktop's window manager playing no part.
#[test]
fn on_sway_x11_drags_with_the_pointer_cross_every_way() {
    drags_with_the_pointer(Compositor::Sway, true);
}

/// As [`on_sway_x11_drags_with_the_pointer_cross_every_way`], on KWin's X11.
#[test]
fn on_kwin_x11_drags_with_the_pointer_cross_every_way() {
    drags_with_the_pointer(Compositor::Kwin, true);
}

/// As [`on_sway_x11_drags_with_the_pointer_cross_every_way`], on GNOME's X11.
#[test]
fn on_gnome_x11_drags_with_the_pointer_cross_every_way() {
    drags_with_the_pointer(Compositor::Gnome, true);
}

/// Draft 48: on sway, the session's Source dragging files (a note, and a
/// folder holding a file of 1 MiB) dropped on the desktop's Target, which
/// is given the viewer's copies of them, pulled at the drop.
#[test]
fn on_sway_an_apps_dragged_files_drop_on_the_desktop() {
    drags_with_the_pointer_of(Compositor::Sway, false, true);
}

/// As [`on_sway_an_apps_dragged_files_drop_on_the_desktop`], on KWin.
#[test]
fn on_kwin_an_apps_dragged_files_drop_on_the_desktop() {
    drags_with_the_pointer_of(Compositor::Kwin, false, true);
}

fn drags_with_the_pointer(compositor: Compositor, x11: bool) {
    drags_with_the_pointer_of(compositor, x11, false)
}

/// As [`drags_with_the_pointer`]; `files`, only the session's Source on
/// the desktop's Target, dragging files.
fn drags_with_the_pointer_of(compositor: Compositor, x11: bool, files: bool) {
    let (Some(bridge), Some(viewer)) = (binary("pw-bridge-wayland"), binary("pw-viewer")) else {
        return println!("coexisting: the bridge or viewer isn't built (cargo build -p pw-bridge-wayland -p pw-viewer-linux): skipped");
    };
    if !gtk4_python() || (x11 && !xwayland()) {
        return println!("coexisting: Xwayland or GTK 4's Python bindings aren't installed: skipped");
    }
    let sway = matches!(compositor, Compositor::Sway);
    let dir = private_dir("pwdr");
    let Some(desk) = compositor.start_with(&dir, &Setup { x11, ..Setup::default() }) else { return };
    if x11 && desk.x11().is_none() {
        let log = desk.log();
        drop(desk);
        return finish(Err("the desktop never said its X display".into()), &dir, &[log]);
    }
    let Some(mut pointer) = desk.pointer() else {
        return finish(Err("pointer.py found no virtual pointer".into()), &dir, &["pointer.log", desk.log()]);
    };
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let big: Vec<u8> = (0..(1 << 20) + 7).map(|i| (i % 241) as u8).collect();
    let dragged = dir.join("session-files");
    let (_running, _) = if files {
        std::fs::create_dir_all(dragged.join("photos")).unwrap();
        std::fs::write(dragged.join("photos/big.raw"), &big).unwrap();
        std::fs::write(dragged.join("a note.txt"), b"remember the bread").unwrap();
        let env = [("DRAG_FILES", dragged.to_str().expect("a path"))];
        on_desktop_full(&runtime, &dir, &bridge, &viewer, &*desk, "drag", x11, &env)
    } else {
        on_desktop_as(&runtime, &dir, &bridge, &viewer, &*desk, "drag", x11)
    };
    let mut native = if x11 { desk.x11_command("python3").expect("said above") } else { desk.command("python3") };
    native.arg(root().join("testkit/apps/drag.py")).arg("Desk").env("PYTHONUNBUFFERED", "1");
    if x11 {
        native.envs(GTK_X11);
    } else {
        native.env("GDK_BACKEND", "wayland");
    }
    let _native = spawn(native, &dir.join("desk-drag.log"));
    let (session_log, desk_log) = (dir.join("bridge-app.log"), dir.join("desk-drag.log"));
    let count = |log: &Path, what: &str| std::fs::read_to_string(log).unwrap_or_default().matches(what).count();
    let titles = ["Source", "Target", "Desk Source", "Desk Target"];
    // Laid out two by two, the session's above, Sources on the left.
    let placed: Result<Vec<_>, String> = titles
        .iter()
        .enumerate()
        .map(|(k, title)| desk.place_and_wait(title, (40 + 620 * (k as i64 % 2), 90 + 360 * (k as i64 / 2), 580, 330)))
        .collect();
    if let Err(e) = placed {
        return finish(Err(e), &dir, &["viewer.log", "bridge-app.log", "desk-drag.log", desk.log()]);
    }
    // Where to press or drop on a window, by its title, as the desktop has
    // it now: in its body near its top left (below GTK's header bar), which
    // is the window's before and after it takes its new size.
    let place = |title: &str| -> Result<(i64, i64), String> {
        let windows = desk.windows();
        let w = windows.iter().find(|w| w.title == title).ok_or_else(|| format!("{} never showed {title}", desk.name()))?;
        Ok((w.rect.0 + 60, w.rect.1 + 120))
    };
    // The pointer over `title`, its app (logging to `log`) saying so.
    let hover = |pointer: &mut Pointer, title: &str, log: &Path| -> Result<(i64, i64), String> {
        let said = format!("pointer-in {title}\n");
        let before = count(log, &said);
        let started = Instant::now();
        while started.elapsed() < GIVE_UP {
            let at = place(title)?;
            pointer.act(&format!("move {} {}", at.0, at.1))?;
            let moved = Instant::now();
            while moved.elapsed() < Duration::from_millis(500) {
                if count(log, &said) > before {
                    return Ok(at);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            // Out and in again (above the windows), wherever it is now.
            pointer.act("move 640 40")?;
        }
        Err(format!("{title} never said the pointer came in"))
    };
    let outcome = (|| {
        // Press on `from` (its app logging to `log`), move a step at a
        // time until `began` (the source says its drag began), then on to
        // `to`, and let go.
        let mut drag = |from: (&str, &Path),
                        to: &str,
                        began: &dyn Fn() -> bool,
                        what: &str,
                        over: &dyn Fn((i64, i64)) -> Result<(), String>|
         -> Result<(), String> {
            let from = hover(&mut pointer, from.0, from.1)?;
            let to = place(to)?;
            println!("coexisting: {what}: from {from:?} to {to:?}");
            pointer.act("press 272")?;
            let started = Instant::now();
            let (mut step, mut pressed, mut tries) = (0, Instant::now(), 1);
            while !began() {
                if started.elapsed() > GIVE_UP {
                    let _ = pointer.act("release 272");
                    return Err(format!("{what}: the drag never began ({tries} presses)"));
                }
                // sway's Xwayland loses a press that moves the keyboard from
                // one X client to another (the window hears a leave, an
                // enter and the release, never the press; docs/upstream.md):
                // let go and press again, where the press was.
                if x11 && sway && tries < 3 && pressed.elapsed() > Duration::from_secs(3) {
                    pointer.act("release 272")?;
                    pointer.act(&format!("move {} {}", from.0, from.1))?;
                    std::thread::sleep(Duration::from_millis(300));
                    pointer.act("press 272")?;
                    (step, pressed, tries) = (0, Instant::now(), tries + 1);
                    println!("coexisting: {what}: pressed again");
                }
                step = (step + 1).min(10);
                pointer.act(&format!("move {} {}", from.0 + 4 * step, from.1 + 2 * step))?;
                std::thread::sleep(Duration::from_millis(30));
            }
            // Time for the drag to reach the desktop, still moving a little.
            for k in 0..10 {
                pointer.act(&format!("move {} {}", from.0 + 40 + k % 2, from.1 + 20))?;
                std::thread::sleep(Duration::from_millis(50));
            }
            let start = (from.0 + 40, from.1 + 20);
            for k in 1..=20 {
                let at = |a: i64, b: i64| a + (b - a) * k / 20;
                pointer.act(&format!("move {} {}", at(start.0, to.0), at(start.1, to.1)))?;
                std::thread::sleep(Duration::from_millis(30));
            }
            for k in 0..10 {
                pointer.act(&format!("move {} {}", to.0 + k % 2, to.1))?;
                std::thread::sleep(Duration::from_millis(50));
            }
            if let Err(e) = over((to.0 + 1, to.1)) {
                let _ = pointer.act("release 272");
                return Err(format!("{what}: {e}"));
            }
            pointer.act("release 272")
        };
        let anything = |_| Ok(());
        // On X11, the session's drag's icon at the pointer.
        let icon = |at: (i64, i64)| match desk.x11().filter(|_| x11) {
            Some((display, auth)) => x11_drag_icon(&display, auth.as_deref(), at),
            None => Ok(()),
        };
        let wait = |done: &dyn Fn() -> bool| {
            let started = Instant::now();
            while !done() && started.elapsed() < GIVE_UP {
                std::thread::sleep(Duration::from_millis(50));
            }
            done()
        };
        if files {
            drag(
                ("Source", &session_log),
                "Desk Target",
                &|| count(&session_log, "drag-begin") >= 1,
                "the session's files to Desk Target",
                &anything,
            )?;
            if !wait(&|| count(&desk_log, "dropped-files: ") >= 1) {
                return Err(format!(
                    "Desk Target never took the session's files (the session's Source: {} ended, {} cancelled)",
                    count(&session_log, "drag-end"),
                    count(&session_log, "drag-cancel")
                ));
            }
            let log = std::fs::read_to_string(&desk_log).unwrap_or_default();
            let line = log.lines().find_map(|l| l.strip_prefix("dropped-files: ")).unwrap_or_default();
            let paths: Vec<PathBuf> = line.split('|').map(PathBuf::from).collect();
            let cache = dir.join("cache");
            return match &paths[..] {
                [note, photos] if note.starts_with(&cache) => {
                    let note_ok = std::fs::read(note).ok().as_deref() == Some(b"remember the bread".as_slice());
                    let big_ok = std::fs::read(photos.join("big.raw")).ok() == Some(big.clone());
                    if note_ok && big_ok { Ok(()) } else { Err(format!("the copies differ: note {note_ok}, big.raw {big_ok}")) }
                }
                _ => Err(format!("Desk Target was given {line:?}, not the viewer's copies")),
            };
        }
        // 1. The desktop's Source to the session's Target.
        drag(
            ("Desk Source", &desk_log),
            "Target",
            &|| count(&desk_log, "drag-begin") >= 1,
            "Desk Source to the session's Target",
            &anything,
        )?;
        if !wait(&|| count(&session_log, "dropped: dragged from the session") >= 1) {
            return Err(format!(
                "the session's Target never took the desktop's drag (Desk Source: {} ended, {} cancelled)",
                count(&desk_log, "drag-end"),
                count(&desk_log, "drag-cancel")
            ));
        }
        println!("coexisting: the desktop's drag was dropped on the session's Target");
        // 2. The session's Source to the desktop's Target.
        drag(
            ("Source", &session_log),
            "Desk Target",
            &|| count(&session_log, "drag-begin") >= 1,
            "the session's Source to Desk Target",
            &icon,
        )?;
        if !wait(&|| count(&desk_log, "dropped: dragged from the session") >= 1) {
            return Err(format!(
                "Desk Target never took the session's drag (the session's Source: {} ended, {} cancelled)",
                count(&session_log, "drag-end"),
                count(&session_log, "drag-cancel")
            ));
        }
        if !wait(&|| count(&session_log, "drag-end") >= 1) || count(&session_log, "drag-cancel") > 0 {
            return Err("the session's Source never heard its drag end, or heard it cancelled".into());
        }
        println!("coexisting: the session's drag was dropped on the desktop's Target");
        // 3. The session's Source to its Target, through the desktop.
        drag(("Source", &session_log), "Target", &|| count(&session_log, "drag-begin") >= 2, "the session's Source to its Target", &icon)?;
        if !wait(&|| count(&session_log, "dropped: dragged from the session") >= 2) {
            return Err(format!("the session's Target never took its Source's drag through {}", desk.name()));
        }
        if count(&session_log, "drag-cancel") > 0 || count(&desk_log, "drag-cancel") > 0 {
            return Err("a drag was cancelled".into());
        }
        Ok(())
    })();
    let log = desk.log();
    drop(desk);
    finish(outcome, &dir, &["viewer.log", "bridge-app.log", "desk-drag.log", log]);
}

/// The session's drag's icon on an X display (the reference viewer's,
/// under winit): a window of 32-bit ARGB, override-redirect, all
/// `testkit/apps/drag.py`'s opaque red, its hotspot ((4, 6) of 24 x 16, at
/// any scale) at `pointer` (within a pixel).
fn x11_drag_icon(display: &str, auth: Option<&Path>, pointer: (i64, i64)) -> Result<(), String> {
    use x11rb::{
        connection::Connection as _,
        protocol::xproto::{ConnectionExt as _, ImageFormat, MapState},
    };
    let c = x11_connect(display, auth)?;
    let root = c.setup().roots[0].root;
    let e = |e: &dyn std::fmt::Display| format!("X display {display}: {e}");
    let children = c.query_tree(root).map_err(|x| e(&x))?.reply().map_err(|x| e(&x))?.children;
    let mut seen = Vec::new();
    for w in children {
        let (Ok(a), Ok(g)) = (c.get_window_attributes(w).map_err(|x| e(&x))?.reply(), c.get_geometry(w).map_err(|x| e(&x))?.reply()) else {
            continue;
        };
        if !a.override_redirect || a.map_state != MapState::VIEWABLE || g.depth != 32 {
            continue;
        }
        let image = c.get_image(ImageFormat::Z_PIXMAP, w, 0, 0, g.width, g.height, !0).map_err(|x| e(&x))?.reply().map_err(|x| e(&x))?;
        let (pixels, rest) = image.data.as_chunks::<4>();
        let red = rest.is_empty() && pixels.iter().all(|p| *p == [0, 0, 255, 255]);
        let (width, height) = (i64::from(g.width), i64::from(g.height));
        let hotspot = (i64::from(g.x) + width * 4 / 24, i64::from(g.y) + height * 6 / 16);
        if red && width * 2 == height * 3 && (hotspot.0 - pointer.0).abs() <= 1 && (hotspot.1 - pointer.1).abs() <= 1 {
            return Ok(());
        }
        seen.push((g.x, g.y, g.width, g.height, red));
    }
    Err(format!("no drag icon at {pointer:?} on the X display; ARGB windows there (x, y, w, h, all red): {seen:?}"))
}

/// A connection to an X display as its desktop's clients make one: its
/// socket (the abstract one if there's no file: an Xwayland may have only
/// that), with the first cookie of its authority file if it has one.
fn x11_connect(display: &str, auth: Option<&Path>) -> Result<x11rb::rust_connection::RustConnection, String> {
    use std::os::{
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr, UnixStream},
    };
    use x11rb::rust_connection::{DefaultStream, RustConnection};
    let number = display.trim_start_matches(':').split('.').next().unwrap_or_default();
    let path = format!("/tmp/.X11-unix/X{number}");
    let abstract_socket = || SocketAddr::from_abstract_name(path.as_bytes()).and_then(|a| UnixStream::connect_addr(&a));
    let socket = UnixStream::connect(&path).or_else(|_| abstract_socket()).map_err(|e| format!("X display {display}: {e}"))?;
    let (stream, _) = DefaultStream::from_unix_stream(socket).map_err(|e| format!("X display {display}: {e}"))?;
    let (name, data) = auth.and_then(|a| std::fs::read(a).ok()).and_then(|file| first_cookie(&file)).unwrap_or_default();
    RustConnection::connect_to_stream_with_auth_info(stream, 0, name, data).map_err(|e| format!("X display {display}: {e}"))
}

/// An Xauthority file's first entry's authorisation: its name and data.
fn first_cookie(file: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    // The family, then four counted fields: address, display, name, data.
    let mut at = 2;
    let mut field = || -> Option<Vec<u8>> {
        let len = usize::from(u16::from_be_bytes(file.get(at..at + 2)?.try_into().ok()?));
        let value = file.get(at + 2..at + 2 + len)?.to_vec();
        at += 2 + len;
        Some(value)
    };
    let (_address, _display) = (field()?, field()?);
    Some((field()?, field()?))
}

/// What [`on_sway_pointer_locks_and_confines_reach_the_app`]'s app heard.
#[derive(Debug)]
enum Heard {
    Input(InputEvent),
    Constraint(bool),
    Size(u32, u32),
}

/// Pointer constraints on sway (`zwp_pointer_constraints_v1`): an app (on
/// libap, in the test's process) whose window sway floats at 400 x 300
/// asks for them, and sway's pointer (virtual, as `pointer.py` makes it)
/// moves over it:
/// 1. locked once its window has sway's focus (a click): the app hears it
///    lock, and the pointer's motion as relative motion (the mouse's own,
///    unaccelerated), never as a place (an absolute move, as a tablet's,
///    sway gives as relative motion too, KWin not at all);
/// 2. sway on another workspace lets it go and the app hears so; back, it
///    locks again (the lock lasts until the app lets go);
/// 3. let go by the app: places again, no relative motion;
/// 4. confined: pushed far past the window's corner, the pointer slides
///    to it (the compositor keeps it at the nearest point inside) and the
///    app hears it there, its last pixel, never leaving.
#[test]
fn on_sway_pointer_locks_and_confines_reach_the_app() {
    pointer_locks(Compositor::Sway);
}

/// As [`on_sway_pointer_locks_and_confines_reach_the_app`], on KWin (its
/// other virtual desktop the other workspace).
#[test]
fn on_kwin_pointer_locks_and_confines_reach_the_app() {
    pointer_locks(Compositor::Kwin);
}

/// As [`on_sway_pointer_locks_and_confines_reach_the_app`], on GNOME Shell.
#[test]
fn on_gnome_pointer_locks_and_confines_reach_the_app() {
    pointer_locks(Compositor::Gnome);
}

fn pointer_locks(compositor: Compositor) {
    let Some(viewer) = binary("pw-viewer") else {
        return println!("coexisting: the viewer isn't built (cargo build -p pw-viewer-linux): skipped");
    };
    let dir = private_dir("pwlk");
    let Some(desk) = compositor.start(&dir) else { return };
    let Some(mut pointer) = desk.pointer() else {
        return finish(Err("pointer.py found no virtual pointer".into()), &dir, &["pointer.log", desk.log()]);
    };
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir, "app");
    use pw_proto::common::ConstraintKind;
    let (heard, hearing) = std::sync::mpsc::channel::<Heard>();
    let (ask, asked) = std::sync::mpsc::channel::<ConstraintKind>();
    let socket = dir.join("app.sock");
    std::thread::spawn(move || {
        let mut conn = pw_libap::Connection::connect_to(&socket, "org.waymore.LockTest").unwrap();
        let window = conn.create_window("Game", 400, 300).unwrap();
        let draw = |conn: &mut pw_libap::Connection, w: u32, h: u32| {
            let _ = conn.commit(window, w, h, 1.0, &[0x40, 0x40, 0x40, 0xff].repeat((w * h) as usize), &[], 0);
        };
        draw(&mut conn, 400, 300);
        loop {
            if let Ok(kind) = asked.try_recv() {
                conn.constrain_pointer(window, kind, None).unwrap();
            }
            match conn.wait_event(Duration::from_millis(20)) {
                Some(pw_libap::Event::Configure { width, height, .. }) => {
                    draw(&mut conn, width, height);
                    let _ = heard.send(Heard::Size(width, height));
                }
                Some(pw_libap::Event::Input { event, .. }) => {
                    let _ = heard.send(Heard::Input(event));
                }
                Some(pw_libap::Event::PointerConstraintChanged { active, .. }) => {
                    let _ = heard.send(Heard::Constraint(active));
                }
                Some(pw_libap::Event::Disconnected) => return,
                _ => {}
            }
        }
    });
    let mut cmd = desk.command(viewer.to_str().expect("a path"));
    cmd.arg("--connect").arg(addr.to_string()).arg("--cert").arg(dir.join("app.der"));
    cmd.args(["--audio", "off", "--no-notifications"]);
    cmd.env("XDG_CONFIG_HOME", &dir).env("RUST_LOG", "debug").env_remove("PW_VIEWER_BACKEND");
    let _viewer = spawn(cmd, &dir.join("viewer.log"));
    // Waits for what `want` picks out; everything heard before it.
    let listen = |want: &dyn Fn(&Heard) -> bool, what: &str| -> Result<Vec<Heard>, String> {
        let started = Instant::now();
        let mut before = Vec::new();
        while started.elapsed() < GIVE_UP {
            match hearing.recv_timeout(Duration::from_millis(100)) {
                Ok(h) if want(&h) => return Ok(before),
                Ok(other) => before.push(other),
                Err(_) => {}
            }
        }
        Err(format!("the app never heard {what}; it heard {before:?}"))
    };
    // Everything heard in the next `wait`.
    let drain = |wait: Duration| -> Vec<Heard> {
        let started = Instant::now();
        let mut out = Vec::new();
        while let Some(left) = wait.checked_sub(started.elapsed()) {
            if let Ok(h) = hearing.recv_timeout(left) {
                out.push(h);
            }
        }
        out
    };
    // Everything heard until a moment passes with nothing heard (a desktop
    // may still be settling: GNOME, its workspace back, can let a lock go
    // and take it again as its focus settles).
    let quiet = || -> Vec<Heard> {
        let (started, mut out) = (Instant::now(), Vec::new());
        loop {
            let more = drain(Duration::from_millis(300));
            if more.is_empty() || started.elapsed() > GIVE_UP {
                return out;
            }
            out.extend(more);
        }
    };
    let last_constraint = |heard: &[Heard]| heard.iter().rev().find_map(|h| if let Heard::Constraint(on) = h { Some(*on) } else { None });
    let place = |e: &Heard| matches!(e, Heard::Input(InputEvent::PointerMotion { .. }));
    let relative = |e: &Heard| matches!(e, Heard::Input(InputEvent::PointerRelative { .. }));
    // The window's size as the app last heard it.
    let size = std::cell::Cell::new((400.0, 300.0));
    let saw = |heard: &[Heard]| {
        for h in heard {
            if let Heard::Size(w, h) = h {
                size.set((f64::from(*w), f64::from(*h)));
            }
        }
    };
    let outcome = (|| {
        // Floated at 400 x 300, from (100, 100).
        let (wx, wy, ww, wh) = desk.place_and_wait("Game", (100, 100, 400, 300))?.rect;
        // Its content's size (KWin takes its title bar from the 300).
        size.set((ww as f64, wh as f64));
        let (x, y) = (wx + ww / 2, wy + wh / 2);
        println!("coexisting: on {}, the window at {:?}, its middle {:?}", desk.name(), (wx, wy, ww, wh), (x, y));
        pointer.act(&format!("move {x} {y}"))?;
        saw(&listen(&place, "the pointer over its window")?);
        // A click: the window has the desktop's focus, so it constrains it.
        pointer.act("press 272")?;
        pointer.act("release 272")?;
        // 1. Locked.
        let _ = ask.send(ConstraintKind::Lock);
        listen(&|h| matches!(h, Heard::Constraint(true)), "the pointer locked")?;
        for _ in 0..3 {
            pointer.act("nudge 7 -3")?;
        }
        pointer.act(&format!("move {} {}", x + 150, y + 100))?;
        let locked = drain(Duration::from_millis(500));
        let moves: Vec<(f64, f64)> = locked
            .iter()
            .filter_map(|h| match h {
                Heard::Input(InputEvent::PointerRelative { dx, dy }) => Some((*dx, *dy)),
                _ => None,
            })
            .collect();
        // An absolute move (a tablet's, say) is relative motion on sway, and
        // nothing on KWin or GNOME; never a place on any.
        let absolute = matches!(compositor, Compositor::Sway);
        if moves.iter().filter(|&&m| m == (7.0, -3.0)).count() != 3 || moves.contains(&(150.0, 100.0)) != absolute {
            return Err(format!(
                "locked, the app heard relative motion {moves:?}, not three (7, -3){}",
                if absolute { " and the move's (150, 100)" } else { " alone" }
            ));
        }
        if let Some(h) = locked.iter().find(|h| place(h)) {
            return Err(format!("locked, the app heard the pointer's place: {h:?}"));
        }
        println!("coexisting: locked, the app heard relative motion {moves:?} and no places");
        // 2. The desktop lets it go, and locks it again.
        desk.away(true);
        listen(&|h| matches!(h, Heard::Constraint(false)), "the lock let go with its window on another workspace")?;
        desk.away(false);
        listen(&|h| matches!(h, Heard::Constraint(true)), "the pointer locked again with its window back")?;
        let settled = quiet();
        if last_constraint(&settled) == Some(false) {
            listen(&|h| matches!(h, Heard::Constraint(true)), "the pointer locked again once the desktop settled")?;
        }
        // 3. The app lets go, and it stays let go.
        let _ = ask.send(ConstraintKind::None);
        listen(&|h| matches!(h, Heard::Constraint(false)), "the lock let go by the app")?;
        let settled = quiet();
        if last_constraint(&settled) == Some(true) {
            return Err(format!("let go by the app, the pointer locked again: {settled:?}"));
        }
        pointer.act("nudge 5 5")?;
        let free = drain(Duration::from_millis(500));
        if !free.iter().any(place) || free.iter().any(relative) {
            return Err(format!("let go, the app heard {free:?}, not the pointer's place alone"));
        }
        // 4. Confined, then pushed past the corner (as a mouse moves: an
        // absolute move KWin ignores while the pointer's constrained).
        pointer.act(&format!("move {x} {y}"))?;
        let _ = ask.send(ConstraintKind::Confine);
        saw(&listen(&|h| matches!(h, Heard::Constraint(true)), "the pointer confined")?);
        saw(&drain(Duration::from_millis(200)));
        // KWin keeps a confined pointer still rather than leave on both
        // axes at once (it slides along an edge on one), so steps, finer
        // near the corner.
        for _ in 0..24 {
            pointer.act("nudge 40 30")?;
        }
        for _ in 0..60 {
            pointer.act("nudge 1 1")?;
        }
        let pushed = drain(Duration::from_millis(500));
        saw(&pushed);
        if pushed.iter().any(|h| matches!(h, Heard::Input(InputEvent::PointerLeave))) {
            return Err(format!("confined, the pointer left the window: {pushed:?}"));
        }
        let last = pushed
            .iter()
            .rev()
            .find_map(|h| match h {
                Heard::Input(InputEvent::PointerMotion { x, y }) => Some((*x, *y)),
                _ => None,
            })
            .ok_or_else(|| format!("confined and pushed, the app heard no place: {pushed:?}"))?;
        // The window's last pixel (the desktop's window is larger: its border and title).
        let (w, h) = size.get();
        if !((last.0 - (w - 1.0)).abs() <= 1.0 && (last.1 - (h - 1.0)).abs() <= 1.0) {
            return Err(format!(
                "confined and pushed past its corner, the pointer stopped at {last:?}, not at the last pixel of {w} x {h}"
            ));
        }
        println!("coexisting: confined and pushed past its corner, the pointer stopped at {last:?} in {w} x {h}");
        let _ = ask.send(ConstraintKind::None);
        Ok(())
    })();
    let log = desk.log();
    drop(desk);
    finish(outcome, &dir, &["viewer.log", log, "pointer.log"]);
}

/// The session's app (`command`) behind the bridge, and the reference
/// viewer on a desktop; the app host's viewer address.
fn on_desktop(
    runtime: &tokio::runtime::Runtime,
    dir: &Path,
    bridge: &Path,
    viewer: &Path,
    desk: &dyn Desktop,
    app: &str,
) -> (Vec<Running>, SocketAddr) {
    on_desktop_as(runtime, dir, bridge, viewer, desk, app, false)
}

/// As [`on_desktop`], the viewer on winit as an X11 client of the
/// desktop's Xwayland if `x11` (its `Setup::x11`); `app` may be followed by
/// its arguments.
fn on_desktop_as(
    runtime: &tokio::runtime::Runtime,
    dir: &Path,
    bridge: &Path,
    viewer: &Path,
    desk: &dyn Desktop,
    app: &str,
    x11: bool,
) -> (Vec<Running>, SocketAddr) {
    on_desktop_full(runtime, dir, bridge, viewer, desk, app, x11, &[])
}

/// As [`on_desktop_as`]; with `env` for the app, given to it, and the host
/// serving files (draft 48) if there is any.
#[allow(clippy::too_many_arguments)]
fn on_desktop_full(
    runtime: &tokio::runtime::Runtime,
    dir: &Path,
    bridge: &Path,
    viewer: &Path,
    desk: &dyn Desktop,
    app: &str,
    x11: bool,
    env: &[(&str, &str)],
) -> (Vec<Running>, SocketAddr) {
    let addr = if env.is_empty() { host(runtime, dir, "app") } else { host_serving_files(runtime, dir, "app") };
    let mut words = app.split(' ');
    let script = root().join(format!("testkit/apps/{}.py", words.next().unwrap_or_default()));
    let command: Vec<std::ffi::OsString> = ["python3".into(), script.into_os_string()].into_iter().chain(words.map(Into::into)).collect();
    let running = vec![bridged_command_with(bridge, dir, "app", &command, env)];
    let program = viewer.to_str().expect("a path");
    let mut cmd = if x11 { desk.x11_command(program).expect("an X display") } else { desk.command(program) };
    cmd.arg("--connect").arg(addr.to_string()).arg("--cert").arg(dir.join("app.der")).args(["--audio", "off", "--no-notifications"]);
    cmd.env("XDG_CONFIG_HOME", dir).env("XDG_CACHE_HOME", dir.join("cache")).env("RUST_LOG", "debug");
    if x11 {
        cmd.env("PW_VIEWER_BACKEND", "winit");
    } else {
        cmd.env_remove("PW_VIEWER_BACKEND");
    }
    let mut running = running;
    running.push(spawn(cmd, &dir.join("viewer.log")));
    (running, addr)
}

/// On a real compositor: sway's window rule matches the app's own id (the
/// viewer's window takes it), and sway's keyboard reaches the GTK entry
/// behind the bridge: a virtual one (wtype, as on-screen keyboards are),
/// whose keymap numbers keys its own way, typing "Hi!".
#[test]
fn on_sway_window_rules_match_the_apps_id_and_typing_reaches_it() {
    rules_and_typing(Compositor::Sway);
}

/// As [`on_sway_window_rules_match_the_apps_id_and_typing_reaches_it`], on
/// KWin: its rule (`kwinrulesrc`, by window class) keeps the window above,
/// and its fake input's keys type.
#[test]
fn on_kwin_window_rules_match_the_apps_id_and_typing_reaches_it() {
    rules_and_typing(Compositor::Kwin);
}

/// As [`on_sway_window_rules_match_the_apps_id_and_typing_reaches_it`], on GNOME Shell.
#[test]
fn on_gnome_window_rules_match_the_apps_id_and_typing_reaches_it() {
    rules_and_typing(Compositor::Gnome);
}

fn rules_and_typing(compositor: Compositor) {
    let (Some(bridge), Some(viewer)) = (binary("pw-bridge-wayland"), binary("pw-viewer")) else {
        return println!("coexisting: the bridge or viewer isn't built (cargo build -p pw-bridge-wayland -p pw-viewer-linux): skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwsr");
    let (sway, kwin, gnome) = ruling("org.waymore.EntryTest");
    let setup = Setup { sway: &sway, kwin: &[("kwinrulesrc", &kwin)], gnome: &gnome, ..Setup::default() };
    let Some(desk) = compositor.start_with(&dir, &setup) else { return };
    let Some(mut keyboard) = desk.keyboard(false) else {
        return println!("coexisting: wtype isn't installed: skipped");
    };
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let (_running, _) = on_desktop(&runtime, &dir, &bridge, &viewer, &*desk, "entry");
    let ruled = |w: &DeskWindow| w.app_id == "org.waymore.EntryTest" && w.ruled;
    let windows = desk.wait_windows(&|ws| ws.iter().any(ruled));
    let log = dir.join("bridge-app.log");
    let printed = |line: &str| std::fs::read_to_string(&log).unwrap_or_default().lines().any(|l| l.trim() == line);
    let outcome = if !windows.iter().any(ruled) {
        Err(format!("no window matched the rule: {windows:?}"))
    } else {
        let started = Instant::now();
        while !printed("text: Hi!") && started.elapsed() < GIVE_UP {
            let _ = keyboard.keys(&[Key::Pause(800), Key::Text("Hi!")]);
            std::thread::sleep(Duration::from_millis(500));
            if printed("text: Hi!") || std::fs::read_to_string(&log).unwrap_or_default().contains("text: H") {
                break;
            }
        }
        let started = Instant::now();
        while !printed("text: Hi!") && started.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(50));
        }
        if printed("text: Hi!") { Ok(()) } else { Err(format!("{}'s typing never reached the entry as \"Hi!\"", desk.name())) }
    };
    let log = desk.log();
    drop(keyboard);
    drop(desk);
    finish(outcome, &dir, &["viewer.log", "bridge-app.log", log]);
}

/// On a real compositor: the desktop's input method reaches the app
/// (decision 23). The reference viewer enables sway's text-input-v3 on the
/// window with the keys and tells it the bridged GTK entry's field; a
/// scripted input method (`examples/scripted_ime.rs`, on input-method-v2)
/// composes にほ, commits 日本, and once told 日本 around the caret,
/// deletes the 本 (its bytes) and commits 語, as a conversion redone does:
/// the entry reads "日本", then "日語".
#[test]
fn on_sway_the_desktops_input_method_reaches_the_app() {
    let (Some(bridge), Some(viewer)) = (binary("pw-bridge-wayland"), binary("pw-viewer")) else {
        return println!("coexisting: the bridge or viewer isn't built (cargo build -p pw-bridge-wayland -p pw-viewer-linux): skipped");
    };
    let Some(ime) = binary("examples/scripted_ime") else {
        return println!(
            "coexisting: the scripted input method isn't built (cargo build -p pw-desktop-window --example scripted_ime): skipped"
        );
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwime");
    let Some(desk) = Compositor::Sway.start_with(&dir, &Setup::default()) else { return };
    // A keyboard (headless sway has none), for the seat's keyboard focus,
    // which text input follows.
    let Some(keyboard) = desk.keyboard(true) else {
        return println!("coexisting: wtype isn't installed: skipped");
    };
    // The input method first, so it's there when the text input is enabled.
    let _ime = spawn(desk.command(ime.to_str().unwrap()), &dir.join("ime.log"));
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let (_running, _) = on_desktop(&runtime, &dir, &bridge, &viewer, &*desk, "entry");
    let log = dir.join("bridge-app.log");
    let printed = |line: &str| std::fs::read_to_string(&log).unwrap_or_default().lines().any(|l| l.trim() == line);
    let ime_said = |line: &str| std::fs::read_to_string(dir.join("ime.log")).unwrap_or_default().lines().any(|l| l.trim() == line);
    let started = Instant::now();
    while !printed("text: 日語") && started.elapsed() < GIVE_UP {
        std::thread::sleep(Duration::from_millis(50));
    }
    let outcome = if !ime_said("activated") {
        Err("the input method was never activated: the viewer didn't enable text input".into())
    } else if !printed("text: 日本") {
        Err("the input method's commit never reached the entry".into())
    } else if !ime_said("surrounding 日本 6") {
        Err("the input method was never told the entry's text around the caret".into())
    } else if !printed("text: 日語") {
        Err("the input method's deletion and commit never made the entry \"日語\"".into())
    } else {
        Ok(())
    };
    let log = desk.log();
    drop(keyboard);
    drop(desk);
    finish(outcome, &dir, &["viewer.log", "bridge-app.log", "ime.log", log]);
}

/// On a real compositor: a key held on sway's virtual keyboard repeats in
/// the bridged entry as sway's repeat says, and stops when it's let go
/// (decision 23: the viewer repeats; here smithay-client-toolkit's repeats
/// in the reference viewer pace the SDK's, `pw_viewer_sdk::aids`).
#[test]
fn on_sway_a_held_key_repeats_and_stops() {
    held_key(Compositor::Sway, true);
}

/// With the desktop's repeat off, keys still arrive (smithay-client-toolkit
/// 0.19's repeating keyboard dropped every press then) and a held key gives
/// one character.
#[test]
fn on_sway_with_repeat_off_keys_arrive_and_dont_repeat() {
    held_key(Compositor::Sway, false);
}

/// As [`on_sway_a_held_key_repeats_and_stops`], on KWin (its repeat set
/// alike: after 600 ms, 25 a second).
#[test]
fn on_kwin_a_held_key_repeats_and_stops() {
    held_key(Compositor::Kwin, true);
}

/// As [`on_sway_with_repeat_off_keys_arrive_and_dont_repeat`], on KWin.
#[test]
fn on_kwin_with_repeat_off_keys_arrive_and_dont_repeat() {
    held_key(Compositor::Kwin, false);
}

/// As [`on_sway_a_held_key_repeats_and_stops`], on GNOME Shell.
#[test]
fn on_gnome_a_held_key_repeats_and_stops() {
    held_key(Compositor::Gnome, true);
}

/// As [`on_sway_with_repeat_off_keys_arrive_and_dont_repeat`], on GNOME Shell.
#[test]
fn on_gnome_with_repeat_off_keys_arrive_and_dont_repeat() {
    held_key(Compositor::Gnome, false);
}

/// On a real compositor: Ctrl+A from a virtual keyboard, which says Ctrl is
/// down with no Ctrl key pressed, selects all in the bridged entry (the
/// bridge holds the modifiers a key comes with), and BackSpace empties it.
#[test]
fn on_sway_modifiers_without_their_keys_reach_the_app() {
    ctrl_a(Compositor::Sway);
}

/// Ctrl+A on KWin, Ctrl by its key (KWin's fake input sends keys alone),
/// selects all in the bridged entry, and BackSpace empties it.
#[test]
fn on_kwin_a_shortcut_reaches_the_app() {
    ctrl_a(Compositor::Kwin);
}

/// As [`on_kwin_a_shortcut_reaches_the_app`], on GNOME Shell.
#[test]
fn on_gnome_a_shortcut_reaches_the_app() {
    ctrl_a(Compositor::Gnome);
}

fn ctrl_a(compositor: Compositor) {
    let (Some(bridge), Some(viewer)) = (binary("pw-bridge-wayland"), binary("pw-viewer")) else {
        return println!("coexisting: the bridge or viewer isn't built (cargo build -p pw-bridge-wayland -p pw-viewer-linux): skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwsm");
    let Some(desk) = compositor.start_with(&dir, &Setup::default()) else { return };
    let Some(mut keyboard) = desk.keyboard(false) else {
        return println!("coexisting: wtype isn't installed: skipped");
    };
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let (_running, _) = on_desktop(&runtime, &dir, &bridge, &viewer, &*desk, "entry");
    desk.wait_windows(&|ws| ws.iter().any(|w| w.app_id == "org.waymore.EntryTest"));
    let log = dir.join("bridge-app.log");
    let said = || std::fs::read_to_string(&log).unwrap_or_default().lines().map(|l| l.trim().to_string()).collect::<Vec<_>>();
    let wait_for = |line: &str| {
        let started = Instant::now();
        while !said().iter().any(|l| l == line) && started.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(50));
        }
        said().iter().any(|l| l == line)
    };
    let _ = keyboard.keys(&[Key::Pause(800), Key::Text("Hi")]);
    let outcome = if !wait_for("text: Hi") {
        Err("typing never reached the entry".to_string())
    } else {
        let _ = keyboard.keys(&[Key::Pause(400), Key::Ctrl(true), Key::Tap("a"), Key::Ctrl(false), Key::Tap("BackSpace")]);
        if wait_for("text:") {
            Ok(())
        } else {
            Err(format!("Ctrl+A then BackSpace didn't empty the entry: {:?}", said().iter().rev().take(4).collect::<Vec<_>>()))
        }
    };
    let log = desk.log();
    drop(keyboard);
    drop(desk);
    finish(outcome, &dir, &["viewer.log", "bridge-app.log", log]);
}

/// Holds A for 3 s and checks the entry's run of a's: repeated at the
/// desktop's rate (after 600 ms, 25 a second) and stopped on release, or
/// (`repeats` false: the desktop's repeat off) one.
fn held_key(compositor: Compositor, repeats: bool) {
    let (Some(bridge), Some(viewer)) = (binary("pw-bridge-wayland"), binary("pw-viewer")) else {
        return println!("coexisting: the bridge or viewer isn't built (cargo build -p pw-bridge-wayland -p pw-viewer-linux): skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwsk");
    let keyboard = "const keyboard = new imports.gi.Gio.Settings({ schema_id: 'org.gnome.desktop.peripherals.keyboard' });";
    let (sway, kwin, gnome) = if repeats {
        (
            "",
            "[Keyboard]\nKeyRepeat=repeat\nRepeatDelay=600\nRepeatRate=25\n",
            format!(
                "{keyboard} keyboard.set_boolean('repeat', true); keyboard.set_uint('delay', 600); keyboard.set_uint('repeat-interval', 40);"
            ),
        )
    } else {
        ("input * repeat_rate 0", "[Keyboard]\nKeyRepeat=nothing\n", format!("{keyboard} keyboard.set_boolean('repeat', false);"))
    };
    let setup = Setup { sway, kwin: &[("kcminputrc", kwin)], gnome: &gnome, ..Setup::default() };
    let Some(desk) = compositor.start_with(&dir, &setup) else { return };
    let Some(mut keyboard) = desk.keyboard(false) else {
        return println!("coexisting: wtype isn't installed: skipped");
    };
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let (_running, _) = on_desktop(&runtime, &dir, &bridge, &viewer, &*desk, "entry");
    desk.wait_windows(&|ws| ws.iter().any(|w| w.app_id == "org.waymore.EntryTest"));
    let log = dir.join("bridge-app.log");
    // The longest run of "a" the entry has said.
    let longest = || {
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.trim().strip_prefix("text: "))
            .filter(|t| !t.is_empty() && t.chars().all(|c| c == 'a'))
            .map(str::len)
            .max()
            .unwrap_or(0)
    };
    // Held 3 s: repeated after 600 ms at 25 a second, about 60 a's.
    // (Long enough that a viewer starved for a while on a loaded machine
    // still repeats a few times.)
    let _ = keyboard.keys(&[Key::Pause(800), Key::Down("a"), Key::Pause(3000), Key::Up("a")]);
    // What the hold typed, once the entry has caught up (unchanged for a
    // second: a loaded machine can stall it for half of one); then whether
    // anything runs on (a stuck repeat adds 25 a second).
    let (mut held, mut since, settling) = (longest(), Instant::now(), Instant::now());
    while since.elapsed() < Duration::from_secs(1) && settling.elapsed() < Duration::from_secs(8) {
        std::thread::sleep(Duration::from_millis(50));
        let now = longest();
        if now != held {
            (held, since) = (now, Instant::now());
        }
    }
    std::thread::sleep(Duration::from_secs(1));
    let after = longest();
    let outcome = if !repeats {
        if held == 1 && after == 1 { Ok(()) } else { Err(format!("with repeat off, holding A gave {held} then {after} a's, not 1")) }
    } else if held < 5 {
        Err(format!("held 3 s, the key gave {held} a's: it didn't repeat"))
    } else if held > 70 {
        Err(format!("held 3 s, the key gave {held} a's: more than {}'s rate allows", desk.name()))
    } else if after != held {
        Err(format!("it ran on after the release: {held} then {after}"))
    } else {
        println!("coexisting: on {}, held 3 s, {held} a's", desk.name());
        Ok(())
    };
    let log = desk.log();
    drop(keyboard);
    drop(desk);
    finish(outcome, &dir, &["viewer.log", "bridge-app.log", log]);
}

/// On a real compositor: sway places the app's menu itself (an
/// `xdg_popup`, under the window's button) and places it again when the app
/// widens it, the app hears where, and sway shows it there, its
/// transparent parts (rounded corners) showing the window under them; and
/// its dialog, a child of its window, floats there.
#[test]
fn on_sway_popups_are_placed_and_dialogs_float() {
    shown_popups_and_dialogs(Compositor::Sway, false);
}

/// On KWin: it places the app's popup itself and the app hears where, and
/// KWin knows its dialog as its window's child.
#[test]
fn on_kwin_popups_are_placed_and_dialogs_are_their_windows_children() {
    shown_popups_and_dialogs(Compositor::Kwin, false);
}

/// As [`on_kwin_popups_are_placed_and_dialogs_are_their_windows_children`], on GNOME Shell.
#[test]
fn on_gnome_popups_are_placed_and_dialogs_are_their_windows_children() {
    shown_popups_and_dialogs(Compositor::Gnome, false);
}

/// On a real X11 desktop (sway's Xwayland and its X11 window manager): the
/// viewer's winit backend, an X11 client, places the app's menu and popover
/// itself (override-redirect windows, under the window's button) and moves
/// them when the app widens them, and the desktop shows them there, their
/// transparent parts showing the window under them; and its dialog, its
/// window's transient, floats.
#[test]
fn on_sway_x11_popups_are_placed_and_dialogs_float() {
    x11_popups_and_dialogs(Compositor::Sway);
}

/// As [`on_sway_x11_popups_are_placed_and_dialogs_float`], on KWin's X11
/// window manager, which knows the dialog as its window's child.
#[test]
fn on_kwin_x11_popups_are_placed_and_dialogs_are_their_windows_children() {
    x11_popups_and_dialogs(Compositor::Kwin);
}

/// As [`on_kwin_x11_popups_are_placed_and_dialogs_are_their_windows_children`], on GNOME Shell's (Mutter's).
#[test]
fn on_gnome_x11_popups_are_placed_and_dialogs_are_their_windows_children() {
    x11_popups_and_dialogs(Compositor::Gnome);
}

/// The rectangles the app's popups were placed at, in its window's
/// logical pixels (x, y, width, height), oldest first, from the bridge's log
/// (`rect=Rectangle<..> { x: .., y: .., width: .., height: .. }`).
fn popups_placed(log: &str) -> Vec<(i64, i64, i64, i64)> {
    plain(log)
        .lines()
        .filter(|l| l.contains("popup placed"))
        .filter_map(|l| {
            let rect = &l[l.find("rect=")?..];
            let field = |key: &str| -> Option<i64> {
                let at = rect.find(key)? + key.len();
                rect[at..].split(|c: char| !(c.is_ascii_digit() || c == '-')).next()?.parse().ok()
            };
            Some((field(" x: ")?, field(" y: ")?, field("width: ")?, field("height: ")?))
        })
        .collect()
}

fn x11_popups_and_dialogs(compositor: Compositor) {
    shown_popups_and_dialogs(compositor, true);
}

/// The viewer (on winit, an X11 client, if `x11`; else on Wayland) shows
/// the app's menu, then a popover and a dialog, as in
/// [`on_sway_x11_popups_are_placed_and_dialogs_float`].
fn shown_popups_and_dialogs(compositor: Compositor, x11: bool) {
    let (Some(bridge), Some(viewer)) = (binary("pw-bridge-wayland"), binary("pw-viewer")) else {
        return println!("coexisting: the bridge or viewer isn't built (cargo build -p pw-bridge-wayland -p pw-viewer-linux): skipped");
    };
    if !gtk4_python() || !xwayland() {
        return println!("coexisting: Xwayland or GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwsp");
    let Some(desk) = compositor.start_with(&dir, &Setup { x11, ..Setup::default() }) else { return };
    if x11 && desk.x11().is_none() {
        let log = desk.log();
        drop(desk);
        return finish(Err("the desktop never said its X display".into()), &dir, &[log]);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    // The app (`popups.py` with `args`) behind a host and bridge of its
    // own, `name`d, and the viewer on winit, an X11 client of the desktop;
    // `late`, once the app has opened its popover and widened it.
    let run = |name: &str, args: &[&str], late: bool| -> Vec<Running> {
        let addr = host(&runtime, &dir, name);
        let mut command = vec!["python3".into(), root().join("testkit/apps/popups.py").into_os_string(), "--magenta".into()];
        command.extend(args.iter().map(Into::into));
        let app = bridged_command(&bridge, &dir, name, &command);
        let widened = || std::fs::read_to_string(dir.join(format!("bridge-{name}.log"))).unwrap_or_default().contains("\nwidened\n");
        let started = Instant::now();
        while late && !widened() && started.elapsed() < GIVE_UP {
            std::thread::sleep(Duration::from_millis(50));
        }
        let program = viewer.to_str().expect("a path");
        let mut cmd = if x11 { desk.x11_command(program).expect("said above") } else { desk.command(program) };
        cmd.arg("--connect").arg(addr.to_string()).arg("--cert").arg(dir.join(format!("{name}.der")));
        cmd.args(["--audio", "off", "--no-notifications"]);
        cmd.env("XDG_CONFIG_HOME", &dir).env("RUST_LOG", "debug");
        if x11 {
            cmd.env("PW_VIEWER_BACKEND", "winit");
        } else {
            cmd.env_remove("PW_VIEWER_BACKEND");
        }
        vec![app, spawn(cmd, &dir.join(format!("viewer-{name}.log")))]
    };
    let magenta = |px: &[u8]| -> Option<(i64, i64, i64, i64)> {
        let mut at = None;
        for (i, p) in px.chunks(3).enumerate() {
            if p[0] > 240 && p[1] < 15 && p[2] > 240 {
                let (x, y) = ((i % 1280) as i64, (i / 1280) as i64);
                let (x0, y0, x1, y1) = at.unwrap_or((x, y, x, y));
                at = Some((x0.min(x), y0.min(y), x1.max(x), y1.max(y)));
            }
        }
        at
    };
    // The popover, magenta, on the screen where the app `name` was told it
    // is (its window's content, plus the placement it heard), once widened
    // (its new rules moved it; GTK widens it soon after it's drawn): the
    // last placement the app heard after it said so (it may never hear the
    // first, narrow one: a placement by rules replaced since is dropped).
    // Within a pixel: the viewer places at half pixels, the bridge tells
    // whole ones.
    let shows = |name: &str| -> Result<String, String> {
        let log = std::fs::read_to_string(dir.join(format!("bridge-{name}.log"))).unwrap_or_default();
        let Some(widened) = log.rfind("\nwidened\n") else {
            return Err(format!("the app never widened its popover (placed at {:?})", popups_placed(&log)));
        };
        let Some(&(x, y, w, h)) = popups_placed(&log[widened..]).last() else {
            return Err(format!("the widened popover was never placed (before: {:?})", popups_placed(&log)));
        };
        let windows = desk.windows();
        let window = windows.iter().find(|w| w.app_id == "org.waymore.PopupTest").ok_or("no window")?;
        let (ex, ey) = (window.rect.0 + x, window.rect.1 + y);
        let px = desk.screen(false).ok_or("the screen wasn't read")?;
        let Some((x0, y0, x1, y1)) = magenta(&px) else { return Err(format!("no popover on the screen (placed at {:?})", (x, y, w, h))) };
        let inside = x0 >= ex - 1 && y0 >= ey - 1 && x1 <= ex + w && y1 <= ey + h;
        let filled = x1 - x0 + 1 >= w - 4 && y1 - y0 + 1 >= h - 8;
        let said = format!("shown at ({x0}, {y0}) to ({x1}, {y1}), told ({x}, {y}) {w} x {h} in the window at {:?}", window.rect);
        if !(inside && filled) {
            return Err(format!("the popover isn't where the app was told: {said}"));
        }
        // Its transparent parts (its rounded corners, beside its arrow)
        // show what's under them, not black.
        let black = (ey.max(0)..(ey + h).min(800))
            .flat_map(|y| (ex.max(0)..(ex + w).min(1280)).map(move |x| (x, y)))
            .filter(|&(x, y)| px[(y * 1280 + x) as usize * 3..][..3].iter().all(|&c| c < 8))
            .count();
        if black > 0 {
            return Err(format!("{black} black pixels where the popover is transparent: {said}"));
        }
        Ok(said)
    };
    let shown = |name: &str| {
        let started = Instant::now();
        let mut shown = shows(name);
        while shown.is_err() && started.elapsed() < GIVE_UP {
            std::thread::sleep(Duration::from_millis(200));
            shown = shows(name);
        }
        shown
    };
    // A menu (with a grab, as the app's own popover) stays open where it's
    // placed: nothing takes its window's focus, which would dismiss it.
    let menu = run("menu", &["--no-dialog"], false);
    let on = format!("{}{}", desk.name(), if x11 { "'s X11" } else { "" });
    let outcome = shown("menu").map(|said| println!("coexisting: on {on}, the menu {said}"));
    drop(menu);
    desk.wait_windows(&|ws| ws.is_empty());
    // A menu already open as the viewer attaches: shown with its window,
    // which the desktop places (and focuses) only after the menu's made,
    // and still open where the app was told.
    let outcome = outcome.and_then(|()| {
        let _menu = run("late", &["--no-dialog"], true);
        shown("late").map(|said| println!("coexisting: on {on}, a menu open as the viewer attached {said}"))
    });
    desk.wait_windows(&|ws| ws.is_empty());
    // A popover without a grab, and a dialog: the window's transient (on
    // Wayland its child), so floated on sway and the window's child on KWin
    // and GNOME. (A dialog taking the keyboard would dismiss a menu, as on
    // any desktop.) On X11 the popover floats over everything, so it shows
    // as the menu did; on Wayland it's in its window's place in the stack,
    // under the dialog.
    let outcome = outcome.and_then(|()| {
        let _app = run("app", &["--no-grab"], false);
        let found = |ws: &[DeskWindow]| -> bool {
            let Some(window) = ws.iter().find(|w| w.app_id == "org.waymore.PopupTest") else { return false };
            let Some(dialog) = ws.iter().find(|w| w.title == "A dialog") else { return false };
            match compositor {
                Compositor::Sway => !window.floating && dialog.floating,
                Compositor::Kwin | Compositor::Gnome => dialog.parent.as_ref() == Some(&window.title),
            }
        };
        let windows = desk.wait_windows(&|ws| found(ws));
        let said = if x11 { format!("the popover {}, and ", shown("app")?) } else { String::new() };
        if !found(&windows) {
            return Err(format!("not a window and its dialog: {windows:?}"));
        }
        println!("coexisting: on {on}, {said}the dialog is the window's");
        Ok(())
    });
    let log = desk.log();
    drop(desk);
    let logs = ["viewer-menu.log", "bridge-menu.log", "viewer-late.log", "bridge-late.log", "viewer-app.log", "bridge-app.log"];
    finish(outcome, &dir, &[&logs[..], &[log]].concat());
}

/// Stage 2's screen-reader criterion, with a scripted reader standing in
/// for Orca (`testkit/apps/screen_reader.py`, which also plays the
/// accessibility bus launcher on the test's bus, saying a screen reader
/// runs): the viewer on sway (or KWin) shows a bridged GTK entry, as a Wayland app or
/// (`x11`) an X11 app through the bridge's Xwayland, and the reader finds its
/// window and entry on the viewer's tree, hears focus reach the entry, and
/// as the desktop's keyboard types hears each character inserted (key echo), the
/// text and the caret after it.
fn a_scripted_screen_reader_reads_a_bridged_app(compositor: Compositor, x11: bool) {
    let (Some(bridge), Some(viewer)) = (binary("pw-bridge-wayland"), binary("pw-viewer")) else {
        return println!("coexisting: the bridge or viewer isn't built (cargo build -p pw-bridge-wayland -p pw-viewer-linux): skipped");
    };
    let atspi = Command::new("python3").args(["-c", "import gi; gi.require_version('Atspi', '2.0')"]).status().is_ok_and(|s| s.success());
    if !gtk4_python() || !atspi {
        return println!("coexisting: GTK 4's or AT-SPI's Python bindings aren't installed: skipped");
    }
    if x11 && !xwayland() {
        return println!("coexisting: Xwayland isn't installed: skipped");
    }
    let dir = private_dir(if x11 { "pwsx" } else { "pwsa" });
    if bus_for(&dir).is_none() {
        return println!("coexisting: dbus-daemon isn't installed: skipped");
    }
    let Some(desk) = compositor.start_with(&dir, &Setup::default()) else { return };
    let Some(mut keyboard) = desk.keyboard(false) else {
        return println!("coexisting: wtype isn't installed: skipped");
    };
    let heard = dir.join("reader.log");
    let said = |line: &str| std::fs::read_to_string(&heard).unwrap_or_default().lines().any(|l| l.trim() == line);
    // "Hi" typed last: the loop below types it again if a key went missing.
    let heard_hi = || {
        std::fs::read_to_string(&heard).unwrap_or_default().lines().any(|l| {
            let l = l.trim();
            l.starts_with("text: ") && (l.ends_with("Hi in entry") || l.ends_with("Hi in text"))
        })
    };
    let mut reader = Command::new("python3");
    reader.arg(root().join("testkit/apps/screen_reader.py")).args(["--tree", "Entry"]);
    let _reader = spawn(reader, &heard);
    let started = Instant::now();
    while !said("ready") && started.elapsed() < GIVE_UP {
        std::thread::sleep(Duration::from_millis(50));
    }
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir, "app");
    let mut app = Command::new(&bridge);
    app.arg("--socket").arg(dir.join("app.sock")).args(["--wayland-socket", "sr-0", "--"]);
    app.arg("python3").arg(root().join("testkit/apps/entry.py"));
    app.envs([("GTK_THEME", "Adwaita"), ("GSETTINGS_BACKEND", "memory"), ("RUST_LOG", "debug")]).env("XDG_RUNTIME_DIR", &dir);
    if x11 {
        app.envs(GTK_X11);
    }
    let _app = spawn(app, &dir.join("bridge-app.log"));
    let mut cmd = desk.command(viewer.to_str().expect("a path"));
    cmd.arg("--connect").arg(addr.to_string()).arg("--cert").arg(dir.join("app.der")).args(["--audio", "off", "--no-notifications"]);
    cmd.env("XDG_CONFIG_HOME", &dir).env("RUST_LOG", "debug").env_remove("PW_VIEWER_BACKEND");
    let _viewer = spawn(cmd, &dir.join("viewer.log"));

    let has = |prefix: &str| std::fs::read_to_string(&heard).unwrap_or_default().lines().any(|l| l.trim_start().starts_with(prefix));
    let started = Instant::now();
    while !(said("window: Entry") && has("node:") && has("node:   ")) && started.elapsed() < GIVE_UP {
        std::thread::sleep(Duration::from_millis(100));
    }
    let outcome = if !said("ready") {
        Err("the scripted reader didn't start".to_string())
    } else if !said("window: Entry") {
        Err("the reader never found the entry's window on the viewer's tree".into())
    } else {
        desk.wait_windows(&|ws| ws.iter().any(|w| w.title == "Entry"));
        desk.focus("Entry");
        let started = Instant::now();
        while !heard_hi() && started.elapsed() < GIVE_UP {
            let _ = keyboard.keys(&[Key::Pause(800), Key::Text("Hi")]);
            let wait = Instant::now();
            while wait.elapsed() < Duration::from_secs(3) && !heard_hi() {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        // The caret's event comes after the text's.
        let caret = || std::fs::read_to_string(&heard).unwrap_or_default().lines().any(|l| l.starts_with("caret: 2 in "));
        let wait = Instant::now();
        while heard_hi() && !caret() && wait.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let all = std::fs::read_to_string(&heard).unwrap_or_default();
        let through_x11 = std::fs::read_to_string(dir.join("bridge-app.log")).unwrap_or_default().contains("X11 window");
        if x11 != through_x11 {
            Err(format!("the app came through X11: {through_x11}, not {x11}"))
        } else if !heard_hi() {
            Err("the reader never heard \"Hi\" typed into the entry".into())
        } else if !said("inserted: H") || !said("inserted: i") {
            Err("no key echo: the reader didn't hear each character inserted".into())
        } else if !all.lines().any(|l| l.starts_with("caret: 2 in ")) {
            Err("the reader never heard the caret after the typed text".into())
        } else if !all.lines().any(|l| l.starts_with("focus: entry") || l.starts_with("focus: text")) {
            Err("the reader never heard focus reach the entry".into())
        } else {
            Ok(())
        }
    };
    drop(keyboard);
    drop(desk);
    finish(outcome, &dir, &["reader.log", "viewer.log", "bridge-app.log"]);
}

/// [`a_scripted_screen_reader_reads_a_bridged_app`], a Wayland app.
#[test]
fn on_sway_a_scripted_screen_reader_reads_a_bridged_gtk_app() {
    a_scripted_screen_reader_reads_a_bridged_app(Compositor::Sway, false);
}

/// [`a_scripted_screen_reader_reads_a_bridged_app`], an X11 app.
#[test]
fn on_sway_a_scripted_screen_reader_reads_a_bridged_x11_app() {
    a_scripted_screen_reader_reads_a_bridged_app(Compositor::Sway, true);
}

/// [`a_scripted_screen_reader_reads_a_bridged_app`], a Wayland app, on KWin.
#[test]
fn on_kwin_a_scripted_screen_reader_reads_a_bridged_gtk_app() {
    a_scripted_screen_reader_reads_a_bridged_app(Compositor::Kwin, false);
}

/// [`a_scripted_screen_reader_reads_a_bridged_app`], an X11 app, on KWin.
#[test]
fn on_kwin_a_scripted_screen_reader_reads_a_bridged_x11_app() {
    a_scripted_screen_reader_reads_a_bridged_app(Compositor::Kwin, true);
}

/// As [`a_scripted_screen_reader_reads_a_bridged_app`], on GNOME Shell.
#[test]
fn on_gnome_a_scripted_screen_reader_reads_a_bridged_gtk_app() {
    a_scripted_screen_reader_reads_a_bridged_app(Compositor::Gnome, false);
}

/// As [`a_scripted_screen_reader_reads_a_bridged_app`], on GNOME Shell.
#[test]
fn on_gnome_a_scripted_screen_reader_reads_a_bridged_x11_app() {
    a_scripted_screen_reader_reads_a_bridged_app(Compositor::Gnome, true);
}

/// The permission prompt, read and answered through a screen reader on the
/// device (Stage 3: Orca reads and operates every first-party app). An app
/// asks for the microphone; the host's prompt (the real `pw-prompt`) shows
/// on the reference viewer on headless sway; the scripted reader finds its
/// window, reads who wants what, and presses Allow through AT-SPI, as a
/// blind user does through Orca; the app hears it's granted. (Apps with the
/// assistive technology role read the prompt but can't press it: the
/// session's tests hold that.)
#[test]
fn on_sway_a_scripted_screen_reader_answers_the_permission_prompt() {
    screen_reader_answers_the_prompt(Compositor::Sway);
}

/// As [`on_sway_a_scripted_screen_reader_answers_the_permission_prompt`],
/// the viewer on KWin.
#[test]
fn on_kwin_a_scripted_screen_reader_answers_the_permission_prompt() {
    screen_reader_answers_the_prompt(Compositor::Kwin);
}

/// As [`on_sway_a_scripted_screen_reader_answers_the_permission_prompt`], on GNOME Shell.
#[test]
fn on_gnome_a_scripted_screen_reader_answers_the_permission_prompt() {
    screen_reader_answers_the_prompt(Compositor::Gnome);
}

fn screen_reader_answers_the_prompt(compositor: Compositor) {
    use pw_proto::common::Capability;
    let (Some(prompt), Some(viewer)) = (binary("pw-prompt"), binary("pw-viewer")) else {
        return println!("coexisting: pw-prompt or the viewer isn't built (cargo build -p pw-prompt -p pw-viewer-linux): skipped");
    };
    let atspi = Command::new("python3").args(["-c", "import gi; gi.require_version('Atspi', '2.0')"]).status().is_ok_and(|s| s.success());
    if !atspi {
        return println!("coexisting: AT-SPI's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwsq");
    if bus_for(&dir).is_none() {
        return println!("coexisting: dbus-daemon isn't installed: skipped");
    }
    let Some(desk) = compositor.start_with(&dir, &Setup::default()) else { return };
    let heard = dir.join("reader.log");
    let said = |line: &str| std::fs::read_to_string(&heard).unwrap_or_default().lines().any(|l| l.trim() == line);
    let has = |part: &str| std::fs::read_to_string(&heard).unwrap_or_default().contains(part);
    let mut reader = Command::new("python3");
    reader.arg(root().join("testkit/apps/screen_reader.py")).args(["--tree", "microphone", "--press", "Allow"]);
    let _reader = spawn(reader, &heard);
    let started = Instant::now();
    while !said("ready") && started.elapsed() < GIVE_UP {
        std::thread::sleep(Duration::from_millis(50));
    }

    // The host as host/src/main.rs wires it, its prompt the real pw-prompt.
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let (socket, cert) = (dir.join("app.sock"), dir.join("app.der"));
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
    let mut cmd = desk.command(viewer.to_str().expect("a path"));
    cmd.arg("--connect").arg(addr.to_string()).arg("--cert").arg(&cert).args(["--audio", "off", "--no-notifications"]);
    cmd.env("XDG_CONFIG_HOME", &dir).env("RUST_LOG", "debug").env_remove("PW_VIEWER_BACKEND");
    let _viewer = spawn(cmd, &dir.join("viewer.log"));

    // The app asks once the viewer drives, and waits for the answer.
    let (answer_tx, answer) = std::sync::mpsc::channel();
    let app_socket = socket.clone();
    std::thread::spawn(move || {
        let mut conn = pw_libap::Connection::connect_to(&app_socket, "org.waymore.Recorder").unwrap();
        std::thread::sleep(Duration::from_secs(1));
        conn.request_capability(Capability::Microphone, "to record a note").unwrap();
        let started = Instant::now();
        while started.elapsed() < GIVE_UP {
            if let Some(pw_libap::Event::CapabilityResult { capability: Capability::Microphone, granted, .. }) =
                conn.wait_event(Duration::from_millis(100))
            {
                let _ = answer_tx.send(granted);
                return;
            }
        }
    });
    let asked = Instant::now();
    let granted = answer.recv_timeout(GIVE_UP);
    let outcome = if !said("ready") {
        Err("the scripted reader didn't start".to_string())
    } else if !has("window: ")
        || !std::fs::read_to_string(&heard).unwrap_or_default().lines().any(|l| l.starts_with("window: ") && l.contains("microphone"))
    {
        Err("the reader never found the prompt's window on the viewer".into())
    } else if !has("org.waymore.Recorder wants to use your microphone") {
        Err("the reader didn't read who wants what".into())
    } else if !std::fs::read_to_string(&heard).unwrap_or_default().lines().any(|l| l.starts_with("pressed: ") && l.ends_with(" Allow")) {
        Err(format!("the reader never pressed Allow (the app heard {granted:?} after {:?})", asked.elapsed()))
    } else if granted != Ok(true) {
        Err(format!("the app wasn't told it's granted: {granted:?}"))
    } else {
        Ok(())
    };
    if let Err(e) = &outcome {
        for log in ["reader.log", "viewer.log"] {
            let text = std::fs::read_to_string(dir.join(log)).unwrap_or_default();
            let lines: Vec<&str> = text.lines().filter(|l| !l.contains("zbus")).collect();
            eprintln!("--- {log} ---\n{}", lines[lines.len().saturating_sub(40)..].join("\n"));
        }
        panic!("{e}");
    }
}

/// On a real compositor: given the keyboard by sway, the app shows itself
/// active and copies, and sway's clipboard (`wl-paste`) has it; copied in
/// sway (`wl-copy`), the app pastes it; sway's keyboard gone to another
/// workspace, the app shows itself inactive (draft 37).
#[test]
fn on_sway_the_clipboard_crosses_both_ways() {
    clipboard_on(Compositor::Sway);
}

/// As [`on_sway_the_clipboard_crosses_both_ways`], on KWin (wl-clipboard
/// through its ext-data-control; its keyboard fake input's, there
/// throughout; the other workspace its other virtual desktop).
#[test]
fn on_kwin_the_clipboard_crosses_both_ways() {
    clipboard_on(Compositor::Kwin);
}

/// As [`on_sway_the_clipboard_crosses_both_ways`], on GNOME Shell.
#[test]
fn on_gnome_the_clipboard_crosses_both_ways() {
    clipboard_on(Compositor::Gnome);
}

/// As [`on_sway_the_clipboard_crosses_both_ways`], the viewer on winit as an
/// X11 client of sway's Xwayland: its clipboard is the X display's
/// selections, which sway carries to and from its own (`wl-paste`,
/// `wl-copy`).
#[test]
fn on_sway_x11_the_clipboard_crosses_both_ways() {
    clipboard_on_as(Compositor::Sway, true, Copies::Short);
}

/// As [`on_sway_x11_the_clipboard_crosses_both_ways`], on KWin's X11.
#[test]
fn on_kwin_x11_the_clipboard_crosses_both_ways() {
    clipboard_on_as(Compositor::Kwin, true, Copies::Short);
}

/// As [`on_sway_x11_the_clipboard_crosses_both_ways`], on GNOME's X11.
#[test]
fn on_gnome_x11_the_clipboard_crosses_both_ways() {
    clipboard_on_as(Compositor::Gnome, true, Copies::Short);
}

/// As [`on_sway_x11_the_clipboard_crosses_both_ways`], with large texts:
/// the app's 1 MiB to sway (written at once: the server takes requests that
/// large), and sway's 300 KiB to the app, which sway's Xwayland sends in
/// chunks (`INCR`, anything over 64 KiB).
#[test]
fn on_sway_x11_large_copies_cross_in_chunks() {
    clipboard_on_as(Compositor::Sway, true, Copies::Large);
}

/// As [`on_sway_x11_large_copies_cross_in_chunks`], on KWin's X11.
#[test]
fn on_kwin_x11_large_copies_cross_in_chunks() {
    clipboard_on_as(Compositor::Kwin, true, Copies::Large);
}

/// As [`on_sway_x11_large_copies_cross_in_chunks`], on GNOME's X11.
#[test]
fn on_gnome_x11_large_copies_cross_in_chunks() {
    clipboard_on_as(Compositor::Gnome, true, Copies::Large);
}

/// `testkit/apps/clipboard.py --large`'s copy, and the desktop's in return.
fn large_copy() -> (String, String) {
    (format!("{}\n", "0123456789abcdef".repeat(64)).repeat(1024), format!("{}\n", "fedcba9876543210".repeat(64)).repeat(300))
}

/// As [`on_sway_the_clipboard_crosses_both_ways`], the primary selection:
/// the app's (`testkit/apps/clipboard.py --primary`) is sway's
/// (`wl-paste --primary`), and sway's (`wl-copy --primary`) the app's.
#[test]
fn on_sway_the_primary_selection_crosses_both_ways() {
    clipboard_on_as(Compositor::Sway, false, Copies::Primary);
}

/// As [`on_sway_the_primary_selection_crosses_both_ways`], on KWin.
#[test]
fn on_kwin_the_primary_selection_crosses_both_ways() {
    clipboard_on_as(Compositor::Kwin, false, Copies::Primary);
}

/// As [`on_sway_the_primary_selection_crosses_both_ways`], on GNOME Shell
/// (St's `PRIMARY`).
#[test]
fn on_gnome_the_primary_selection_crosses_both_ways() {
    clipboard_on_as(Compositor::Gnome, false, Copies::Primary);
}

/// As [`on_sway_the_primary_selection_crosses_both_ways`], the viewer on
/// winit as an X11 client of sway's Xwayland: its primary selection is the
/// X display's `PRIMARY`, which sway carries to and from its own.
#[test]
fn on_sway_x11_the_primary_selection_crosses_both_ways() {
    clipboard_on_as(Compositor::Sway, true, Copies::Primary);
}

/// As [`on_sway_x11_the_primary_selection_crosses_both_ways`], on KWin's X11.
#[test]
fn on_kwin_x11_the_primary_selection_crosses_both_ways() {
    clipboard_on_as(Compositor::Kwin, true, Copies::Primary);
}

/// As [`on_sway_x11_the_primary_selection_crosses_both_ways`], on GNOME's X11.
#[test]
fn on_gnome_x11_the_primary_selection_crosses_both_ways() {
    clipboard_on_as(Compositor::Gnome, true, Copies::Primary);
}

fn clipboard_on(compositor: Compositor) {
    clipboard_on_as(compositor, false, Copies::Short);
}

/// What [`clipboard_on_as`]'s app and desktop copy, and to which selection.
#[derive(Clone, Copy, PartialEq)]
enum Copies {
    /// A line each, the clipboard's.
    Short,
    /// [`large_copy`]'s, the clipboard's.
    Large,
    /// A line each, the primary selection's.
    Primary,
}

fn clipboard_on_as(compositor: Compositor, x11: bool, copies: Copies) {
    let (Some(bridge), Some(viewer)) = (binary("pw-bridge-wayland"), binary("pw-viewer")) else {
        return println!("coexisting: the bridge or viewer isn't built (cargo build -p pw-bridge-wayland -p pw-viewer-linux): skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    if !matches!(compositor, Compositor::Gnome) && Command::new("wl-copy").arg("--version").output().is_err() {
        return println!("coexisting: wl-clipboard isn't installed: skipped");
    }
    let dir = private_dir("pwsc");
    let Some(desk) = compositor.start_with(&dir, &Setup { x11, ..Setup::default() }) else { return };
    if x11 && desk.x11().is_none() {
        panic!("{} started no Xwayland", desk.name());
    }
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let (app, selection) = match copies {
        Copies::Short => ("clipboard", Selection::Clipboard),
        Copies::Large => ("clipboard --large", Selection::Clipboard),
        Copies::Primary => ("clipboard --primary", Selection::Primary),
    };
    let large = copies == Copies::Large;
    let (_running, _) = on_desktop_as(&runtime, &dir, &bridge, &viewer, &*desk, app, x11);
    let (ours, theirs) = if large { large_copy() } else { ("copied in the session".into(), "from the desk".into()) };
    let pasted = if large { format!("pasted: {} bytes", theirs.len()) } else { format!("pasted: {theirs}") };
    let log = dir.join("bridge-app.log");
    let said = |s: &str| std::fs::read_to_string(&log).unwrap_or_default().contains(s);
    desk.wait_windows(&|ws| ws.iter().any(|w| w.app_id == "org.waymore.ClipboardTest"));
    let Some(keyboard) = desk.keyboard(true) else {
        return println!("coexisting: wtype isn't installed: skipped");
    };
    let started = Instant::now();
    let mut desk_has = None;
    while started.elapsed() < GIVE_UP {
        std::thread::sleep(Duration::from_millis(200));
        desk_has = desk.paste(selection);
        if desk_has.as_deref() == Some(ours.as_str()) {
            break;
        }
    }
    let outcome = if desk_has.as_deref() != Some(ours.as_str()) {
        let has = desk_has.map(|h| if h.len() > 100 { format!("{} bytes", h.len()) } else { format!("{h:?}") });
        Err(format!("{}'s {selection:?} has {has:?}, not the app's copy of {} bytes (copied: {})", desk.name(), ours.len(), said("copied")))
    } else {
        desk.copy(&theirs, selection);
        let started = Instant::now();
        while !said(&pasted) && started.elapsed() < GIVE_UP {
            std::thread::sleep(Duration::from_millis(50));
        }
        if !said(&pasted) {
            Err(format!("the app never pasted {}'s copy ({selection:?})", desk.name()))
        } else {
            desk.away(true);
            let started = Instant::now();
            while !said("active: False") && started.elapsed() < GIVE_UP {
                std::thread::sleep(Duration::from_millis(50));
            }
            if said("active: False") {
                Ok(())
            } else {
                Err(format!("the app still shows itself active with {}'s keyboard elsewhere", desk.name()))
            }
        }
    };
    let log = desk.log();
    drop(keyboard);
    drop(desk);
    finish(outcome, &dir, &["viewer.log", "bridge-app.log", log]);
}

/// On a real compositor (draft 48): files an app copied (the libap
/// clipboard example's, a note and a folder holding a file of 1 MiB),
/// pasted on the desktop as paths by a program of its own (`wl-paste -t
/// text/uri-list`), are pulled onto the device first: the paths are the
/// viewer's copies, equal to the app's files.
#[test]
fn on_sway_an_apps_copied_files_paste_on_the_desktop() {
    files_on(Compositor::Sway);
}

/// As [`on_sway_an_apps_copied_files_paste_on_the_desktop`], on KWin.
#[test]
fn on_kwin_an_apps_copied_files_paste_on_the_desktop() {
    files_on(Compositor::Kwin);
}

fn files_on(compositor: Compositor) {
    let Some(viewer) = binary("pw-viewer") else {
        return println!("coexisting: the viewer isn't built (cargo build -p pw-viewer-linux): skipped");
    };
    let Some(app) = ["debug", "release"].iter().map(|p| root().join("target").join(p).join("examples/clipboard")).find(|p| p.exists())
    else {
        return println!("coexisting: the clipboard example isn't built (cargo build -p pw-libap --example clipboard): skipped");
    };
    if Command::new("wl-paste").arg("--version").output().is_err() {
        return println!("coexisting: wl-clipboard isn't installed: skipped");
    }
    let dir = private_dir("pwsf");
    let Some(desk) = compositor.start_with(&dir, &Setup::default()) else { return };
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host_serving_files(&runtime, &dir, "app");
    let files = dir.join("session-files");
    std::fs::create_dir_all(files.join("photos")).unwrap();
    let big: Vec<u8> = (0..(1 << 20) + 7).map(|i| (i % 241) as u8).collect();
    std::fs::write(files.join("photos/big.raw"), &big).unwrap();
    std::fs::write(files.join("a note.txt"), b"remember the bread").unwrap();
    let mut cmd = Command::new(&app);
    cmd.arg(files.join("a note.txt")).arg(files.join("photos"));
    cmd.env("POST_WAYLAND_SOCKET", dir.join("app.sock")).env("XDG_RUNTIME_DIR", &dir);
    let mut running = vec![spawn(cmd, &dir.join("app.log"))];
    let mut cmd = desk.command(viewer.to_str().expect("a path"));
    cmd.arg("--connect").arg(addr.to_string()).arg("--cert").arg(dir.join("app.der")).args(["--audio", "off", "--no-notifications"]);
    cmd.env("XDG_CONFIG_HOME", &dir).env("XDG_CACHE_HOME", dir.join("cache")).env("RUST_LOG", "debug").env_remove("PW_VIEWER_BACKEND");
    running.push(spawn(cmd, &dir.join("viewer.log")));
    desk.wait_windows(&|ws| ws.iter().any(|w| w.app_id == "org.post-wayland.Clipboard"));
    let keyboard = desk.keyboard(true);
    let cache = dir.join("cache");
    let started = Instant::now();
    let mut pasted = String::new();
    while started.elapsed() < GIVE_UP {
        std::thread::sleep(Duration::from_millis(200));
        pasted = desk.paste_type("text/uri-list").unwrap_or_default();
        if pasted.contains(cache.to_str().unwrap()) {
            break;
        }
    }
    let path = |uri: &str| PathBuf::from(uri.strip_prefix("file://").unwrap_or(uri).replace("%20", " "));
    let paths: Vec<PathBuf> = pasted.split_whitespace().map(path).collect();
    let outcome = match &paths[..] {
        [note, photos] if note.starts_with(&cache) => {
            let note_ok = std::fs::read(note).ok().as_deref() == Some(b"remember the bread".as_slice());
            let big_ok = std::fs::read(photos.join("big.raw")).ok() == Some(big);
            if note_ok && big_ok { Ok(()) } else { Err(format!("the copies differ: note {note_ok}, big.raw {big_ok}")) }
        }
        _ => Err(format!("{} pasted {pasted:?}, not the viewer's copies", desk.name())),
    };
    let log = desk.log();
    drop(keyboard);
    drop(running);
    drop(desk);
    finish(outcome, &dir, &["viewer.log", "app.log", log]);
}

/// The clipboard both ways, watched at `addr`: click the window, read what
/// the app copied, copy from the watcher's device, until the app's log
/// (`log`) says it pasted that.
fn clipboard_round_trip(runtime: &tokio::runtime::Runtime, addr: SocketAddr, cert: &Path, log: &Path) -> Result<(), String> {
    const TEXT: &str = "text/plain;charset=utf-8";
    let (mut clicked, mut read, mut offered, mut answered) = (false, false, false, 0);
    let mut pasted = false;
    let seen = runtime.block_on(watch(addr, cert, |viewer, seen, out| {
        let Some(window) = seen.toplevel.filter(|&w| viewer.window(w).is_some_and(|w| w.picture.is_some())) else { return false };
        if !clicked {
            out.push(viewer.input(window, InputEvent::PointerMotion { x: 10.0, y: 10.0 }));
            out.push(viewer.input(window, InputEvent::PointerButton { button: 0, pressed: true }));
            out.push(viewer.input(window, InputEvent::PointerButton { button: 0, pressed: false }));
            clicked = true;
        }
        if !read && seen.offered.iter().any(|t| t == TEXT) {
            out.push(viewer.clipboard_read(1, Selection::Clipboard, TEXT.into()));
            read = true;
        }
        let copied = seen.contents.iter().any(|(r, d)| *r == 1 && d.as_deref() == Some(b"copied in the session".as_slice()));
        if copied && !offered {
            out.push(viewer.clipboard_offer(Selection::Clipboard, vec![TEXT.into()]));
            offered = true;
        }
        for &request in &seen.requests[answered..] {
            out.push(viewer.clipboard_data(request, Some(bytes::Bytes::from_static(b"from the device"))));
        }
        answered = seen.requests.len();
        pasted = std::fs::read_to_string(log).is_ok_and(|l| l.contains("pasted: from the device"));
        pasted
    }))?;
    if !seen.contents.iter().any(|(r, d)| *r == 1 && d.as_deref() == Some(b"copied in the session".as_slice())) {
        return Err(format!("the app's copy didn't arrive: offered {:?}, read {:?}", seen.offered, seen.contents));
    }
    if !pasted {
        return Err("the app didn't paste the device's copy".into());
    }
    Ok(())
}

#[test]
fn the_clipboard_crosses_the_bridge_both_ways() {
    let Some(bridge) = binary("pw-bridge-wayland") else {
        return println!("coexisting: the bridge isn't built (cargo build -p pw-bridge-wayland): skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwc");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir, "app");
    let _bridge = bridged_app(&bridge, &dir, "app", "clipboard");
    let outcome = clipboard_round_trip(&runtime, addr, &dir.join("app.der"), &dir.join("bridge-app.log"));
    finish(outcome, &dir, &["bridge-app.log"]);
}

/// As [`the_clipboard_crosses_the_bridge_both_ways`], the app an X11 one
/// (GTK on X11) of the bridge's Xwayland: its copy reaches the session
/// through the bridge's X11 window manager, and the session's reaches it.
#[test]
fn x11_apps_clipboard_crosses_the_bridge_both_ways() {
    let Some(bridge) = binary("pw-bridge-wayland") else {
        return println!("coexisting: the bridge isn't built (cargo build -p pw-bridge-wayland): skipped");
    };
    if !gtk4_python() || !xwayland() {
        return println!("coexisting: GTK 4's Python bindings or Xwayland aren't installed: skipped");
    }
    let dir = private_dir("pwcx");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir, "app");
    let script = root().join("testkit/apps/clipboard.py");
    let _bridge = bridged_command_with(&bridge, &dir, "app", &["python3".into(), script.into_os_string()], &GTK_X11);
    let outcome = clipboard_round_trip(&runtime, addr, &dir.join("app.der"), &dir.join("bridge-app.log"));
    finish(outcome, &dir, &["bridge-app.log"]);
}

/// A Wayland client and an X11 app in one bridge copy to each other: the
/// host's broker never offers a copy back to the app that made it (both are
/// the bridge's), so the bridge joins them itself. The Wayland one copies
/// and the X11 one pastes it (read from the Wayland client through the X11
/// window manager); then the X11 one copies, and the Wayland one, given the
/// keyboard again, pastes that.
#[test]
fn wayland_and_x11_apps_in_one_bridge_copy_to_each_other() {
    let Some(bridge) = binary("pw-bridge-wayland") else {
        return println!("coexisting: the bridge isn't built (cargo build -p pw-bridge-wayland): skipped");
    };
    if !gtk4_python() || !xwayland() {
        return println!("coexisting: GTK 4's Python bindings or Xwayland aren't installed: skipped");
    }
    let dir = private_dir("pwcx");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir, "app");
    let script = root().join("testkit/apps/clipboard.py");
    let script = script.to_str().expect("a path");
    let both = format!(
        "python3 {script} --text 'from wayland' & GDK_BACKEND=x11 GSK_RENDERER=cairo GDK_SCALE=1 python3 {script} --text 'from x11' & wait"
    );
    let _bridge = bridged_command(&bridge, &dir, "app", &["sh".into(), "-c".into(), both.into()]);
    let log = dir.join("bridge-app.log");
    let said = |s: &str| std::fs::read_to_string(&log).unwrap_or_default().contains(s);
    let click = |viewer: &mut Viewer, window: WindowId, out: &mut Vec<ViewerMessage>| {
        out.push(viewer.input(window, InputEvent::PointerMotion { x: 10.0, y: 10.0 }));
        out.push(viewer.input(window, InputEvent::PointerButton { button: 0, pressed: true }));
        out.push(viewer.input(window, InputEvent::PointerButton { button: 0, pressed: false }));
    };
    // 0: click the Wayland one (it copies); 1: once the X11 one pasted
    // that, click it (it copies); 2: then the Wayland one again.
    let (mut stage, mut at) = (0, Instant::now());
    let outcome = runtime.block_on(watch(addr, &dir.join("app.der"), |viewer, _, out| {
        let titled = |viewer: &Viewer, t: &str| viewer.windows().find(|w| w.title == t && w.picture.is_some()).map(|w| w.id);
        let (Some(wayland), Some(x11)) = (titled(viewer, "Clipboard from wayland"), titled(viewer, "Clipboard from x11")) else {
            return false;
        };
        let again = at.elapsed() > Duration::from_secs(1);
        match stage {
            0 => {
                click(viewer, wayland, out);
                (stage, at) = (1, Instant::now());
            }
            1 if said("pasted: from wayland") => {
                click(viewer, x11, out);
                (stage, at) = (2, Instant::now());
            }
            // Clicked again until the copy happened (the window may not
            // have had its picture placed yet).
            1 if again => {
                click(viewer, wayland, out);
                at = Instant::now();
            }
            2 if again => {
                click(viewer, wayland, out);
                at = Instant::now();
            }
            _ => {}
        }
        stage == 2 && said("pasted: from x11")
    }));
    // The watcher gives up after a while without failing: what was said decides.
    let outcome = match outcome {
        Err(e) => Err(e),
        Ok(_) if !said("pasted: from wayland") => Err("the X11 app never pasted the Wayland one's copy".into()),
        Ok(_) if !said("pasted: from x11") => Err("the Wayland app never pasted the X11 one's copy".into()),
        Ok(_) => Ok(()),
    };
    finish(outcome, &dir, &["bridge-app.log"]);
}

#[test]
fn the_clipboard_crosses_the_viewer_onto_the_desktop_both_ways() {
    let (Some(bridge), Some(viewer)) = (binary("pw-bridge-wayland"), binary("pw-viewer")) else {
        return println!("coexisting: the bridge or viewer isn't built (cargo build -p pw-bridge-wayland -p pw-viewer-linux): skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwv");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let (_running, desk_addr) = on_a_desktop(&runtime, &dir, &bridge, &viewer, "clipboard");
    let outcome = clipboard_round_trip(&runtime, desk_addr, &dir.join("desk.der"), &dir.join("bridge-app.log"));
    finish(outcome, &dir, &["viewer.log", "bridge-app.log", "bridge-desk.log"]);
}

/// A hand moving the pointer after pressing in a drag's source, a step at a
/// time until the drag reaches the device: paced as a hand moves (GTK takes
/// motion that comes all at once as one, and starts a drag only on motion
/// at least 100 ms after the press, MIN_TIME_TO_DND), and kept in the
/// window's body.
struct Hand {
    steps: u32,
    drags_before: usize,
    last: Instant,
}

impl Hand {
    const EVERY: Duration = Duration::from_millis(25);
    const STEPS: u32 = 40;

    /// Presses in `window`'s body (a press in its header bar would move it).
    fn press(viewer: &mut Viewer, out: &mut Vec<ViewerMessage>, window: WindowId, drags: usize) -> Hand {
        out.push(viewer.input(window, InputEvent::PointerMotion { x: 60.0, y: 120.0 }));
        out.push(viewer.input(window, InputEvent::PointerButton { button: 0, pressed: true }));
        Hand { steps: 0, drags_before: drags, last: Instant::now() }
    }

    /// The next step, while the drag hasn't reached the device.
    fn moves(&mut self, viewer: &mut Viewer, out: &mut Vec<ViewerMessage>, window: WindowId, drags: usize) {
        if drags != self.drags_before || self.steps >= Self::STEPS || self.last.elapsed() < Self::EVERY {
            return;
        }
        self.steps += 1;
        self.last = Instant::now();
        // Back and forth over 10 to 60 px right of the press, and down.
        let d = f64::from(5 + (self.steps * 5) % 50);
        out.push(viewer.input(window, InputEvent::PointerMotion { x: 60.0 + d, y: 120.0 + d / 2.0 }));
    }
}

/// Drags through the bridge (draft 33), the watcher standing for the
/// device that runs them (`testkit/apps/drag.py`: windows "Source" and
/// "Target"):
/// 1. the device's drag of text dropped on Target, which reads it from the
///    device and says it took it;
/// 2. Source's drag run by the device and dropped on a desktop program
///    there, which reads it and moves it: Source hears it moved;
/// 3. Source's drag over Target (the same app's two windows, separate on
///    the device): dropped there, Target takes it from Source.
fn drag_round_trip(runtime: &tokio::runtime::Runtime, addr: SocketAddr, cert: &Path, log: &Path) -> Result<(), String> {
    const TEXT: &str = "text/plain;charset=utf-8";
    let (mut step_no, mut answered, mut status_from) = (0, 0, 0);
    let logged = |what: &str| std::fs::read_to_string(log).is_ok_and(|l| l.contains(what));
    // The motion after the press, until the drag starts: then the device
    // moves the drag, not the pointer.
    let mut hand: Option<Hand> = None;
    let seen = runtime.block_on(watch(addr, cert, |viewer, seen, out| {
        let shown = |title: &str| viewer.windows().find(|w| w.title == title && w.picture.is_some()).map(|w| w.id);
        let (Some(source), Some(target)) = (shown("Source"), shown("Target")) else { return false };
        for &request in &seen.requests[answered..] {
            out.push(viewer.clipboard_data(request, Some(bytes::Bytes::from_static(b"dragged from the device"))));
        }
        answered = seen.requests.len();
        let status = &seen.drag_status[status_from..];
        let accepted = status.iter().any(|&(w, a, _, f)| w == target && a && !f);
        if let Some(hand) = hand.as_mut() {
            hand.moves(viewer, out, source, seen.drags.len());
        }
        match step_no {
            // 1. The device's drag into Target.
            0 => {
                out.push(viewer.input(target, InputEvent::PointerMotion { x: 100.0, y: 120.0 }));
                out.push(viewer.drag_over(target, 100.0, 120.0, vec![TEXT.into()], 3));
                out.push(viewer.drag_over(target, 110.0, 125.0, vec![], 0));
                step_no = 1;
            }
            1 if accepted => {
                out.push(viewer.drop(target, 110.0, 125.0, 1));
                step_no = 2;
            }
            2 if status.iter().any(|&(w, a, _, f)| w == target && a && f) && logged("dropped: dragged from the device") => {
                println!("drags: the device's drag was dropped on Target and taken");
                status_from = seen.drag_status.len();
                hand = Some(Hand::press(viewer, out, source, seen.drags.len()));
                step_no = 3;
            }
            // 2. Source's drag, out to the device: read there, and moved.
            3 if seen.drags.len() == 1 => {
                out.push(viewer.clipboard_read(9, Selection::Drag, TEXT.into()));
                step_no = 4;
            }
            4 if seen.contents.iter().any(|(r, _)| *r == 9) => {
                out.push(viewer.drag_done(2));
                step_no = 5;
            }
            5 if logged("drag-end delete=True") => {
                println!("drags: Source's drag was read on the device and moved");
                status_from = seen.drag_status.len();
                hand = Some(Hand::press(viewer, out, source, seen.drags.len()));
                step_no = 6;
            }
            // 3. Source's drag over Target, through the device.
            6 if seen.drags.len() == 2 => {
                out.push(viewer.drag_over(target, 100.0, 120.0, vec![], 0));
                out.push(viewer.drag_over(target, 110.0, 125.0, vec![], 0));
                step_no = 7;
            }
            7 if accepted => {
                out.push(viewer.drop(target, 110.0, 125.0, 1));
                step_no = 8;
            }
            8 => return logged("dropped: dragged from the session"),
            _ => {}
        }
        false
    }))?;
    let read = seen.contents.iter().find(|(r, _)| *r == 9).and_then(|(_, d)| d.clone());
    let said = std::fs::read_to_string(log).unwrap_or_default();
    let said: Vec<&str> = said.lines().filter(|l| l.starts_with("drag-") || l.starts_with("dropped")).collect();
    println!("drags: the app said {said:?}");
    match step_no {
        8 if logged("dropped: dragged from the session") => {}
        0 | 1 => return Err(format!("Target didn't take the device's drag: status {:?}", seen.drag_status)),
        2 => return Err(format!("the device's drop wasn't read or finished: status {:?}", seen.drag_status)),
        3 => return Err("Source's drag didn't reach the device".into()),
        4 => return Err("the device couldn't read Source's drag".into()),
        5 => return Err(format!("Source didn't hear its drag moved (read {read:?})")),
        6 => return Err("Source's second drag didn't reach the device".into()),
        7 => return Err(format!("Target didn't take Source's drag over it: status {:?}", seen.drag_status)),
        _ => return Err("Target never got Source's drop".into()),
    }
    if read.as_deref() != Some(b"dragged from the session".as_slice()) {
        return Err(format!("the device read {read:?} from Source's drag"));
    }
    if said.iter().any(|l| l.starts_with("drag-cancel")) {
        return Err(format!("Source heard a drag cancelled: {said:?}"));
    }
    // Source's icon: 24x16 opaque red (premultiplied BGRA), the hotspot at (4, 6).
    let icon = seen.drag_icons.first().cloned().flatten().ok_or("Source's drag came without its icon")?;
    let (w, h) = ((24.0 * icon.scale).round() as u32, (16.0 * icon.scale).round() as u32);
    let hotspot = ((4.0 * icon.scale).round() as u32, (6.0 * icon.scale).round() as u32);
    let (pixels, rest) = icon.pixels.as_chunks::<4>();
    let red = rest.is_empty() && pixels.iter().all(|p| *p == [0, 0, 0xff, 0xff]);
    if (icon.width, icon.height, (icon.hotspot_x, icon.hotspot_y), red) != (w, h, hotspot, true) {
        return Err(format!(
            "Source's icon: {}x{} at scale {}, hotspot ({}, {}), all red {red}",
            icon.width, icon.height, icon.scale, icon.hotspot_x, icon.hotspot_y
        ));
    }
    Ok(())
}

#[test]
fn drags_cross_the_bridge_every_way() {
    let Some(bridge) = binary("pw-bridge-wayland") else {
        return println!("coexisting: the bridge isn't built (cargo build -p pw-bridge-wayland): skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwd");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir, "app");
    let _bridge = bridged_app(&bridge, &dir, "app", "drag");
    let outcome = drag_round_trip(&runtime, addr, &dir.join("app.der"), &dir.join("bridge-app.log"));
    finish(outcome, &dir, &["bridge-app.log"]);
}

/// As [`drags_cross_the_bridge_every_way`], the app an X11 one (GTK on
/// X11) of the bridge's Xwayland: drags speak XDND to it, through the
/// bridge's X11 window manager.
#[test]
fn x11_apps_drags_cross_the_bridge_every_way() {
    let Some(bridge) = binary("pw-bridge-wayland") else {
        return println!("coexisting: the bridge isn't built (cargo build -p pw-bridge-wayland): skipped");
    };
    if !gtk4_python() || !xwayland() {
        return println!("coexisting: GTK 4's Python bindings or Xwayland aren't installed: skipped");
    }
    let dir = private_dir("pwdx");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir, "app");
    let script = root().join("testkit/apps/drag.py");
    let _bridge = bridged_command_with(&bridge, &dir, "app", &["python3".into(), script.into_os_string()], &GTK_X11);
    let outcome = drag_round_trip(&runtime, addr, &dir.join("app.der"), &dir.join("bridge-app.log"));
    finish(outcome, &dir, &["bridge-app.log"]);
}

/// A Wayland app's drag onto an X11 app's window in the same bridge, and
/// back, run by the device: each target takes the other's drag and says so.
#[test]
fn wayland_and_x11_apps_in_one_bridge_drag_to_each_other() {
    let Some(bridge) = binary("pw-bridge-wayland") else {
        return println!("coexisting: the bridge isn't built (cargo build -p pw-bridge-wayland): skipped");
    };
    if !gtk4_python() || !xwayland() {
        return println!("coexisting: GTK 4's Python bindings or Xwayland aren't installed: skipped");
    }
    let dir = private_dir("pwdx");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir, "app");
    let script = root().join("testkit/apps/drag.py");
    let script = script.to_str().expect("a path");
    let x11: Vec<String> = GTK_X11.iter().map(|(k, v)| format!("{k}={v}")).collect();
    let both = format!("python3 {script} Wayland & {} python3 {script} X11 & wait", x11.join(" "));
    let _bridge = bridged_command(&bridge, &dir, "app", &["sh".into(), "-c".into(), both.into()]);
    let log = dir.join("bridge-app.log");
    let said = |what: &str| std::fs::read_to_string(&log).unwrap_or_default().matches(what).count();
    let drops = || said("dropped: dragged from the session");
    // Each pair: press in the source and move (a Hand) until the drag
    // reaches the device, which moves it over the target and drops
    // once the target takes it; done when the target has it and the source
    // heard its drag ended.
    let pairs = [("Wayland Source", "X11 Target"), ("X11 Source", "Wayland Target")];
    let (mut pair, mut step, mut status_from, mut hand) = (0, 0, 0, None::<Hand>);
    let outcome = runtime.block_on(watch(addr, &dir.join("app.der"), |viewer, seen, out| {
        let shown = |title: &str| viewer.windows().find(|w| w.title == title && w.picture.is_some()).map(|w| w.id);
        let Some(&(from, to)) = pairs.get(pair) else { return true };
        let (Some(source), Some(target), Some(_), Some(_)) = (shown(from), shown(to), shown(pairs[1].0), shown(pairs[0].0)) else {
            return false;
        };
        if let Some(hand) = hand.as_mut() {
            hand.moves(viewer, out, source, seen.drags.len());
        }
        let status = &seen.drag_status[status_from..];
        match step {
            0 => {
                status_from = seen.drag_status.len();
                hand = Some(Hand::press(viewer, out, source, seen.drags.len()));
                step = 1;
            }
            1 if seen.drags.len() == pair + 1 => {
                out.push(viewer.drag_over(target, 100.0, 120.0, vec![], 0));
                out.push(viewer.drag_over(target, 110.0, 125.0, vec![], 0));
                step = 2;
            }
            2 if status.iter().any(|&(w, a, _, f)| w == target && a && !f) => {
                out.push(viewer.drop(target, 110.0, 125.0, 1));
                step = 3;
            }
            3 if drops() == pair + 1 && said("drag-end") == pair + 1 => {
                println!("drags: {from}'s drag was taken by {to}");
                (pair, step) = (pair + 1, 0);
                return pair == pairs.len();
            }
            _ => {}
        }
        false
    }));
    let outcome = outcome.and_then(|seen| match pair {
        2 => Ok(()),
        _ => Err(format!("{:?}'s drag wasn't taken (step {step}, {} drops): status {:?}", pairs[pair], drops(), seen.drag_status)),
    });
    finish(outcome, &dir, &["bridge-app.log"]);
}

/// The same drags through the reference viewer onto the stand-in desktop,
/// whose device the watcher then stands for: the viewer runs the session's
/// drags as the desktop's own, and the desktop's drags over its windows
/// reach the session.
#[test]
fn drags_cross_the_viewer_onto_the_desktop_every_way() {
    let (Some(bridge), Some(viewer)) = (binary("pw-bridge-wayland"), binary("pw-viewer")) else {
        return println!("coexisting: the bridge or viewer isn't built (cargo build -p pw-bridge-wayland -p pw-viewer-linux): skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwe");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let (_running, desk_addr) = on_a_desktop(&runtime, &dir, &bridge, &viewer, "drag");
    let outcome = drag_round_trip(&runtime, desk_addr, &dir.join("desk.der"), &dir.join("bridge-app.log"));
    finish(outcome, &dir, &["viewer.log", "bridge-app.log", "bridge-desk.log"]);
}

/// Window states (draft 34) watched at `addr`, the watcher doing what each
/// request asks as the driving viewer (or desktop) would, until the app's
/// log (`log`, `testkit/apps/states.py`) says it heard fullscreen, out of
/// it, then maximized.
fn states_round_trip(runtime: &tokio::runtime::Runtime, addr: SocketAddr, cert: &Path, log: &Path) -> Result<(), String> {
    use pw_proto::common::{WindowState, WindowStates};
    let printed = |line: &str| std::fs::read_to_string(log).unwrap_or_default().lines().any(|l| l.trim() == line);
    let mut answered = 0;
    let seen = runtime.block_on(watch(addr, cert, |viewer, seen, out| {
        for &(window, state, on) in &seen.states[answered..] {
            let states = match state {
                WindowState::Fullscreen => WindowStates { fullscreen: on, maximized: false },
                WindowState::Maximized => WindowStates { fullscreen: false, maximized: on },
                _ => WindowStates::default(),
            };
            out.push(viewer.resize_with_states(window, 640, 400, states));
        }
        answered = seen.states.len();
        printed("maximized True")
    }))?;
    let asked: Vec<_> = seen.states.iter().map(|&(_, state, on)| (state, on)).collect();
    let want = [(WindowState::Fullscreen, true), (WindowState::Fullscreen, false), (WindowState::Maximized, true)];
    if asked != want {
        return Err(format!("asked {asked:?}, not {want:?}"));
    }
    for line in ["fullscreened True", "fullscreened False", "maximized True"] {
        if !printed(line) {
            return Err(format!("the app never printed {line:?}"));
        }
    }
    Ok(())
}

#[test]
fn window_states_cross_the_bridge_both_ways() {
    let Some(bridge) = binary("pw-bridge-wayland") else {
        return println!("coexisting: the bridge isn't built (cargo build -p pw-bridge-wayland): skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwst");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir, "app");
    let _bridge = bridged_app(&bridge, &dir, "app", "states");
    let outcome = states_round_trip(&runtime, addr, &dir.join("app.der"), &dir.join("bridge-app.log"));
    finish(outcome, &dir, &["bridge-app.log"]);
}

/// A bridged app's system bell (draft 36): GTK rings it through
/// xdg-system-bell, and the session tells the viewer, for the window.
#[test]
fn a_bridged_apps_bell_reaches_the_viewer() {
    let Some(bridge) = binary("pw-bridge-wayland") else {
        return println!("coexisting: the bridge isn't built (cargo build -p pw-bridge-wayland): skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwbl");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir, "app");
    let _bridge = bridged_app(&bridge, &dir, "app", "bell");
    let seen = runtime.block_on(watch(addr, &dir.join("app.der"), |_, seen, _| !seen.bells.is_empty()));
    let outcome = seen.and_then(|seen| match (seen.toplevel, &seen.bells[..]) {
        (Some(window), bells) if !bells.is_empty() && bells.iter().all(|&b| b == window) => Ok(()),
        (window, bells) => Err(format!("bells {bells:?}, not one for the window {window:?}")),
    });
    finish(outcome, &dir, &["bridge-app.log"]);
}

/// The whole way, with visual alerts on: the reference viewer rings the
/// desktop's bell for its window, and flashes the window, painting it
/// inverted for a moment and then plainly again.
#[test]
fn a_bell_rings_the_desktops_bell_and_flashes_the_window() {
    let (Some(bridge), Some(viewer)) = (binary("pw-bridge-wayland"), binary("pw-viewer")) else {
        return println!("coexisting: the bridge or viewer isn't built (cargo build -p pw-bridge-wayland -p pw-viewer-linux): skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwbf");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let script = root().join("testkit/apps/bell.py");
    let command = ["python3".into(), script.into_os_string()];
    let settings = pw_proto::common::AccessibilitySettings { visual_alerts: true, ..Default::default() };
    let (_running, desk_addr) = on_a_desktop_configured(&runtime, &dir, &bridge, &viewer, &command, &[], settings, |v| {
        v.arg("--no-notifications");
    });
    // The middle of the viewer's window, as the desktop sees it: light
    // (GTK's background), dark while it flashes, light again.
    let (mut lightness, mut changes) = (Vec::new(), Vec::new());
    let seen = runtime.block_on(watch(desk_addr, &dir.join("desk.der"), |viewer, seen, _| {
        let Some(picture) = seen.toplevel.and_then(|id| viewer.window(id)).and_then(|w| w.picture.as_ref()) else { return false };
        let at = ((picture.height / 2 * picture.width + picture.width / 2) * 4) as usize;
        let light = picture.pixels.get(at..at + 3).is_some_and(|p| p.iter().map(|&c| u32::from(c)).sum::<u32>() > 3 * 128);
        if lightness.last() != Some(&light) {
            lightness.push(light);
            changes.push(seen.bells.len());
        }
        !seen.bells.is_empty() && lightness.ends_with(&[true, false, true])
    }));
    let outcome = seen.and_then(|seen| {
        if seen.bells.is_empty() {
            return Err("the desktop's bell never rang".into());
        }
        if !lightness.ends_with(&[true, false, true]) {
            return Err(format!("never flashed: light {lightness:?} (bells rung by then {changes:?})"));
        }
        Ok(())
    });
    finish(outcome, &dir, &["viewer.log", "bridge-app.log", "bridge-desk.log"]);
}

/// The driving viewer's scale (draft 35) reaches a bridged app with its
/// size: a GTK app told to draw at 2 then 1.5 sends pictures at that scale,
/// with buffers to match (whole scales as buffer scales, fractional ones
/// through wp_fractional_scale and wp_viewporter, or rounded up where GTK
/// draws whole scales only).
#[test]
fn the_driving_viewers_scale_reaches_bridged_apps() {
    let Some(bridge) = binary("pw-bridge-wayland") else {
        return println!("coexisting: the bridge isn't built (cargo build -p pw-bridge-wayland): skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwsc");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir, "app");
    let _bridge = bridged_app(&bridge, &dir, "app", "entry");
    // Each scale asked once the picture is at the last one asked (the first
    // picture at 1, whatever size GTK starts at; then 300 logical pixels wide).
    let (steps, mut asked, mut seen_at) = ([(1.0, 0), (2.0, 600), (1.5, 450)], 0, Vec::new());
    let outcome = runtime.block_on(watch(addr, &dir.join("app.der"), |viewer, seen, out| {
        let Some(id) = seen.toplevel else { return false };
        let Some(at) = viewer.window(id).and_then(|w| w.picture.as_ref()).map(|p| (p.scale, p.width)) else { return false };
        if seen_at.last() != Some(&at) {
            println!("scale: a picture {} wide at {}", at.1, at.0);
            seen_at.push(at);
        }
        if at.0 != steps[asked].0 || asked > 0 && at.1 != steps[asked].1 {
            return false;
        }
        asked += 1;
        match steps.get(asked) {
            Some(&(scale, _)) => out.push(viewer.resize_scaled(id, 300, 100, scale, Default::default())),
            None => return true,
        }
        false
    }));
    let outcome =
        outcome.and_then(|_| if asked == steps.len() { Ok(()) } else { Err(format!("drawn at {seen_at:?}, not each of {steps:?}")) });
    finish(outcome, &dir, &["bridge-app.log"]);
}

/// The whole way (draft 35): a desktop going to scale 2 tells the
/// reference viewer, which tells the session, and the GTK app behind it
/// draws at 2.
#[test]
fn a_desktops_scale_reaches_the_app_through_the_viewer() {
    let (Some(bridge), Some(viewer)) = (binary("pw-bridge-wayland"), binary("pw-viewer")) else {
        return println!("coexisting: the bridge or viewer isn't built (cargo build -p pw-bridge-wayland -p pw-viewer-linux): skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwsd");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let (_running, desk_addr) = on_a_desktop(&runtime, &dir, &bridge, &viewer, "entry");
    let log = dir.join("bridge-app.log");
    let printed = |line: &str| std::fs::read_to_string(&log).unwrap_or_default().lines().any(|l| l.trim() == line);
    let mut asked = false;
    let outcome = runtime.block_on(watch(desk_addr, &dir.join("desk.der"), |viewer, seen, out| {
        let Some(id) = seen.toplevel else { return false };
        // Only the scale changes: the window keeps its size, so no new
        // size carries it.
        if !asked && printed("scale 1.0") {
            let Some((width, height)) = viewer.window(id).map(|w| (w.width, w.height)) else { return false };
            asked = true;
            out.push(viewer.resize_scaled(id, width, height, 2.0, Default::default()));
        }
        printed("scale 2.0")
    }));
    let outcome =
        outcome.and_then(|_| if printed("scale 2.0") { Ok(()) } else { Err(format!("the app never drew at 2 (asked: {asked})")) });
    finish(outcome, &dir, &["viewer.log", "bridge-app.log", "bridge-desk.log"]);
}

/// The magnifier (decision 18) in desktop mode, the whole way: with the
/// session's magnifier at 2, the canvas asks its window to draw at twice
/// the desktop's scale so zoomed text stays sharp, and the app behind the
/// bridge says it does.
#[test]
fn the_magnifier_has_apps_draw_sharper() {
    let (Some(bridge), Some(viewer)) = (binary("pw-bridge-wayland"), binary("pw-viewer")) else {
        return println!("coexisting: the bridge or viewer isn't built (cargo build -p pw-bridge-wayland -p pw-viewer-linux): skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwmg");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let script = root().join("testkit/apps/entry.py");
    let command = ["python3".into(), script.into_os_string()];
    let settings = pw_proto::common::AccessibilitySettings { magnifier: 2.0, ..Default::default() };
    let (_running, desk_addr) = on_a_desktop_configured(&runtime, &dir, &bridge, &viewer, &command, &[], settings, |v| {
        v.arg("--desktop");
    });
    let log = dir.join("bridge-app.log");
    let printed = |line: &str| std::fs::read_to_string(&log).unwrap_or_default().lines().any(|l| l.trim() == line);
    let outcome = runtime.block_on(watch(desk_addr, &dir.join("desk.der"), |_, _, _| printed("scale 2.0")));
    let outcome = outcome.and_then(|_| if printed("scale 2.0") { Ok(()) } else { Err("the app never drew at 2".into()) });
    finish(outcome, &dir, &["viewer.log", "bridge-app.log", "bridge-desk.log"]);
}

/// Large cursors (decision 18) in desktop mode, the whole way: with the
/// session's cursor size at 32 and the magnifier at 2, the canvas's cursor
/// is drawn from the XCursor theme at 64 logical pixels (the desktop
/// would otherwise get a named shape at its own size), and the stand-in
/// desktop gets it as a picture standing for that size.
#[test]
fn large_cursors_are_drawn_at_the_settings_size_magnified() {
    let (Some(bridge), Some(viewer)) = (binary("pw-bridge-wayland"), binary("pw-viewer")) else {
        return println!("coexisting: the bridge or viewer isn't built (cargo build -p pw-bridge-wayland -p pw-viewer-linux): skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    if !Path::new("/usr/share/icons/Adwaita/cursors/default").exists() {
        return println!("coexisting: the Adwaita cursor theme isn't installed: skipped");
    }
    let dir = private_dir("pwlc");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let script = root().join("testkit/apps/entry.py");
    let command = ["python3".into(), script.into_os_string()];
    let settings = pw_proto::common::AccessibilitySettings { cursor_size: 32.0, magnifier: 2.0, ..Default::default() };
    let (_running, desk_addr) = on_a_desktop_configured(&runtime, &dir, &bridge, &viewer, &command, &[], settings, |v| {
        v.arg("--desktop").env("XCURSOR_THEME", "Adwaita").env("XCURSOR_SIZE", "24");
    });
    let mut pointed = false;
    let size = |seen: &Seen| match seen.cursor.as_ref().and_then(|(_, c)| c.cursor.as_ref()) {
        Some(pw_proto::common::CursorKind::Image(i)) => Some(f64::from(i.width) / i.scale),
        _ => None,
    };
    let outcome = runtime.block_on(watch(desk_addr, &dir.join("desk.der"), |viewer, seen, out| {
        let Some(canvas) = viewer.windows().find(|w| w.app_id == "org.post-wayland.Desktop").map(|w| w.id) else { return false };
        if !pointed {
            pointed = true;
            out.push(viewer.input(canvas, InputEvent::PointerMotion { x: 100.0, y: 100.0 }));
        }
        size(seen).is_some_and(|s| (62.0..=66.0).contains(&s))
    }));
    let outcome = outcome.and_then(|seen| match size(&seen) {
        Some(s) if (62.0..=66.0).contains(&s) => Ok(()),
        _ => Err(format!("the canvas's cursor is {:?}, not a picture of about 64 logical pixels (pointed: {pointed})", seen.cursor)),
    });
    finish(outcome, &dir, &["viewer.log", "bridge-app.log", "bridge-desk.log"]);
}

/// The on-screen keyboard (decision 18) in desktop mode, the whole way:
/// with the session's setting on, the stand-in desktop clicks H and I on
/// the keyboard across the canvas's foot, and the GTK entry behind the
/// bridge gets "hi".
#[test]
fn the_on_screen_keyboard_types_into_an_app() {
    use pw_viewer_sdk::osk::{self, Keyboard};
    let (Some(bridge), Some(viewer)) = (binary("pw-bridge-wayland"), binary("pw-viewer")) else {
        return println!("coexisting: the bridge or viewer isn't built (cargo build -p pw-bridge-wayland -p pw-viewer-linux): skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwok");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let script = root().join("testkit/apps/entry.py");
    let command = ["python3".into(), script.into_os_string()];
    let settings = pw_proto::common::AccessibilitySettings { on_screen_keyboard: true, ..Default::default() };
    let (_running, desk_addr) = on_a_desktop_configured(&runtime, &dir, &bridge, &viewer, &command, &[], settings, |v| {
        v.arg("--desktop");
    });
    let log = dir.join("bridge-app.log");
    let printed = |line: &str| std::fs::read_to_string(&log).unwrap_or_default().lines().any(|l| l.trim() == line);
    // "hi" typed last (after a key or two of an attempt too early).
    let typed =
        || std::fs::read_to_string(&log).unwrap_or_default().lines().any(|l| l.trim().starts_with("text: ") && l.trim().ends_with("hi"));
    let mut clicked = None;
    let mut clicked_at = Instant::now();
    let outcome = runtime.block_on(watch(desk_addr, &dir.join("desk.der"), |viewer, _, out| {
        // Clicked before the desktop placed the app's window, keys had
        // nowhere to go: click again.
        if clicked.is_some() && !typed() && clicked_at.elapsed() > Duration::from_millis(1500) {
            clicked = None;
        }
        if clicked.is_none() && printed("scale 1.0") {
            let Some(canvas) = viewer.windows().find(|w| w.app_id == "org.post-wayland.Desktop" && w.picture.is_some()) else {
                return false;
            };
            let (w, h) = (f64::from(canvas.width), f64::from(canvas.height));
            let panel = osk::panel_height(w, h);
            let id = canvas.id;
            for code in ["KeyH", "KeyI"] {
                let (_, r) = Keyboard::keys(w, panel).find(|((r, c), _)| Keyboard::cap(*r, *c).unwrap().code == code).unwrap();
                let (x, y) = (r.x + r.width / 2.0, h - panel + r.y + r.height / 2.0);
                out.push(viewer.input(id, InputEvent::PointerMotion { x, y }));
                out.push(viewer.input(id, InputEvent::PointerButton { button: 0, pressed: true }));
                out.push(viewer.input(id, InputEvent::PointerButton { button: 0, pressed: false }));
            }
            clicked = Some((w, h));
            clicked_at = Instant::now();
        }
        typed()
    }));
    let outcome = outcome
        .and_then(|_| if typed() { Ok(()) } else { Err(format!("the entry never got \"hi\" (clicked on a canvas of {clicked:?})")) });
    finish(outcome, &dir, &["viewer.log", "bridge-app.log", "bridge-desk.log"]);
}

/// A Wayland app launched with a token the host minted from the user's
/// input (hostrun's `XDG_ACTIVATION_TOKEN`, draft 31) takes focus when its
/// window opens: GTK spends the token through xdg-activation, and the
/// bridge passes it to the host, which alone can judge it.
#[test]
fn a_wayland_app_launched_with_the_hosts_token_takes_focus() {
    let (Some(bridge), Some(hostctl)) = (binary("pw-bridge-wayland"), binary("hostctl")) else {
        return println!("coexisting: the bridge or hostctl isn't built (cargo build -p pw-bridge-wayland -p pw-hostctl): skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwtk");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir, "app");
    let cert = dir.join("app.der");
    // A window the user is busy in: the token comes from their input.
    let mut busy = pw_libap::Connection::connect_to(&dir.join("app.sock"), "org.waymore.Busy").unwrap();
    let window = busy.create_window("Busy", 4, 4).unwrap();
    busy.commit(window, 4, 4, 1.0, &[9; 64], &[], 0).unwrap();
    let mint = || {
        let out = Command::new(&hostctl)
            .args(["--connect", &addr.to_string(), "--cert"])
            .arg(&cert)
            .arg("token")
            .env("XDG_CONFIG_HOME", &dir)
            .env("XDG_RUNTIME_DIR", &dir)
            .output()
            .ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let script = root().join("testkit/apps/entry.py").into_os_string();
    let (mut touched, mut launched, mut focused) = (false, None, false);
    let outcome = runtime.block_on(watch(addr, &cert, |viewer, seen, out| {
        let of = |app: &str| viewer.windows().find(|w| w.app_id == app).map(|w| w.id);
        if launched.is_none() {
            let Some(busy) = of("org.waymore.Busy") else { return false };
            if !touched {
                touched = true;
                out.push(viewer.input(busy, InputEvent::PointerMotion { x: 1.0, y: 1.0 }));
            } else if let Some(token) = mint() {
                let command = ["python3".into(), script.clone()];
                launched = Some(bridged_command_with(&bridge, &dir, "app", &command, &[("XDG_ACTIVATION_TOKEN", &token)]));
            }
            return false;
        }
        focused = of("org.waymore.EntryTest").is_some_and(|id| seen.focused.contains(&id));
        focused
    }));
    let outcome = outcome.and_then(|seen| match (launched.is_some(), focused) {
        (false, _) => Err("no token was minted from the viewer's input".into()),
        (true, false) => Err(format!("the launched window was never focused (focused: {:?})", seen.focused)),
        (true, true) => Ok(()),
    });
    drop(launched);
    finish(outcome, &dir, &["bridge-app.log"]);
}

/// The reference viewer on a desktop: the app's requests become xdg's on
/// the viewer's window, and the desktop's answer goes back to the app.
#[test]
fn window_states_cross_the_viewer_onto_the_desktop_both_ways() {
    let (Some(bridge), Some(viewer)) = (binary("pw-bridge-wayland"), binary("pw-viewer")) else {
        return println!("coexisting: the bridge or viewer isn't built (cargo build -p pw-bridge-wayland -p pw-viewer-linux): skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwsv");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let (_running, desk_addr) = on_a_desktop(&runtime, &dir, &bridge, &viewer, "states");
    let outcome = states_round_trip(&runtime, desk_addr, &dir.join("desk.der"), &dir.join("bridge-app.log"));
    finish(outcome, &dir, &["viewer.log", "bridge-app.log", "bridge-desk.log"]);
}

#[test]
fn popups_and_dialogs_are_windows_of_their_parent() {
    let Some(bridge) = binary("pw-bridge-wayland") else {
        return println!("coexisting: the bridge isn't built (cargo build -p pw-bridge-wayland): skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwp");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir, "app");
    let _bridge = bridged_app(&bridge, &dir, "app", "popups");
    let mut placed = false;
    let outcome = runtime
        .block_on(watch(addr, &dir.join("app.der"), |viewer, seen, out| {
            // Once the popup has a picture: say where it went (3 px right of
            // where its rules ask), then dismiss it.
            if let Some(id) = popup_shown(viewer, seen).filter(|_| !placed) {
                let (p, rules) = viewer.window(id).map(|w| (w.positioner.unwrap_or_default(), w.rules)).unwrap_or_default();
                out.push(viewer.popup_placed(id, Rect { x: 3.0, y: 0.0, width: p.width, height: p.height }, rules));
                out.push(viewer.close(id));
                placed = true;
            }
            seen.popup_closed && seen.dialog.is_some()
        }))
        .and_then(|seen| {
            check_family(&seen)?;
            if !seen.repositioned {
                return Err("the popup's new rules didn't arrive".into());
            }
            Ok(())
        });
    // The placement reached the app as xdg_popup.configure.
    let log = std::fs::read_to_string(dir.join("bridge-app.log")).unwrap_or_default();
    let outcome = outcome.and_then(|()| if log.contains("popup placed") { Ok(()) } else { Err("no placement reached the bridge".into()) });
    finish(outcome, &dir, &["bridge-app.log"]);
}

#[test]
fn the_viewer_shows_them_as_the_desktops_own_popups_and_dialogs() {
    let (Some(bridge), Some(viewer)) = (binary("pw-bridge-wayland"), binary("pw-viewer")) else {
        return println!("coexisting: the bridge or viewer isn't built (cargo build -p pw-bridge-wayland -p pw-viewer-linux): skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwd");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let (_running, desk_addr) = on_a_desktop(&runtime, &dir, &bridge, &viewer, "popups");
    let (mut dismissed, mut newer) = (false, false);
    let outcome = runtime
        .block_on(watch(desk_addr, &dir.join("desk.der"), |viewer, seen, out| {
            // The desktop's popup has the app's newer rules: it was moved to
            // them, or, if the app gave them before the viewer made the
            // desktop's popup, it was made with them (wider than the first).
            let shown = seen.popup.and_then(|p| viewer.window(p.0).filter(|w| w.picture.is_some()).map(|w| (p.0, w)));
            if let Some((id, w)) = shown.filter(|_| !dismissed) {
                let first = first_popup_width(&dir.join("bridge-app.log"));
                newer = seen.repositioned || w.positioner.zip(first).is_some_and(|(p, first)| p.width > first);
                if newer {
                    // The desktop dismisses it (as a click outside would).
                    out.push(viewer.close(id));
                    dismissed = true;
                }
            }
            seen.popup_closed && seen.dialog.is_some()
        }))
        .and_then(|seen| {
            check_family(&seen)?;
            if !newer {
                return Err("the desktop's popup never had the app's new rules".into());
            }
            match seen.app_id.as_str() {
                "org.waymore.PopupTest" => Ok(()),
                other => Err(format!("the viewer's window has app id {other:?}, not the app's")),
            }
        });
    // The desktop placed the popup and the app heard where.
    let log = std::fs::read_to_string(dir.join("bridge-app.log")).unwrap_or_default();
    let outcome = outcome.and_then(|()| if log.contains("popup placed") { Ok(()) } else { Err("no placement reached the app".into()) });
    finish(outcome, &dir, &["viewer.log", "bridge-app.log", "bridge-desk.log"]);
}

#[test]
fn gpu_rendered_apps_share_gpu_buffers_the_host_reads() {
    let Some(bridge) = binary("pw-bridge-wayland") else {
        return println!("coexisting: the bridge isn't built (cargo build -p pw-bridge-wayland): skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwg");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let (addr, reads_gpu) = host_with(&runtime, &dir, "app", true);
    if !reads_gpu {
        let _ = std::fs::remove_dir_all(&dir);
        return println!("coexisting: this machine can't read GPU buffers (no render node or EGL dmabuf import): skipped");
    }
    let _bridge = bridged_app(&bridge, &dir, "app", "gpu");
    // The window's middle pixel, once it's the app's colour (BGRX).
    let mut middle = None;
    let seen = runtime.block_on(watch(addr, &dir.join("app.der"), |viewer, seen, _| {
        let Some(p) = seen.toplevel.and_then(|w| viewer.window(w)).and_then(|w| w.picture.as_ref()) else { return false };
        let at = ((p.height / 2 * p.width + p.width / 2) * 4) as usize;
        middle = p.pixels.get(at..at + 3).map(|px| [px[0], px[1], px[2]]);
        middle == Some([90, 30, 200])
    }));
    let log = std::fs::read_to_string(dir.join("bridge-app.log")).unwrap_or_default();
    let outcome = match seen {
        Err(e) => Err(e),
        Ok(_) if !log.contains("GPU buffer shared") => Err("the app shared no GPU buffer".into()),
        Ok(_) if middle != Some([90, 30, 200]) => Err(format!("the window's middle is {middle:?} (BGR), not the app's colour")),
        Ok(_) => Ok(()),
    };
    finish(outcome, &dir, &["bridge-app.log"]);
}

#[test]
fn each_wayland_client_is_an_app_of_its_own() {
    let Some(bridge) = binary("pw-bridge-wayland") else {
        return println!("coexisting: the bridge isn't built (cargo build -p pw-bridge-wayland): skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwa");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir, "app");
    // One client launched by the bridge, another joining its display later.
    let mut cmd = Command::new(&bridge);
    cmd.arg("--socket").arg(dir.join("app.sock")).args(["--wayland-socket", "apps-0", "--"]);
    cmd.arg("python3").arg(root().join("testkit/apps/gpu.py"));
    cmd.envs([("GTK_THEME", "Adwaita"), ("GSETTINGS_BACKEND", "memory"), ("RUST_LOG", "debug"), ("GSK_RENDERER", "cairo")]);
    cmd.env("XDG_RUNTIME_DIR", &dir);
    let _bridge = spawn(cmd, &dir.join("bridge-app.log"));
    let started = Instant::now();
    while !dir.join("apps-0").exists() && started.elapsed() < GIVE_UP {
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut other = Command::new("python3");
    other.arg(root().join("testkit/apps/clipboard.py"));
    other.envs([("GTK_THEME", "Adwaita"), ("GSETTINGS_BACKEND", "memory"), ("WAYLAND_DISPLAY", "apps-0")]).env("XDG_RUNTIME_DIR", &dir);
    let mut other = Some(spawn(other, &dir.join("other.log")));
    // Both windows, then the second client quits: only its window goes.
    let (mut both, mut after) = (false, false);
    let outcome = runtime.block_on(watch(addr, &dir.join("app.der"), |viewer, _, _| {
        let ids: Vec<&str> = viewer.windows().map(|w| w.app_id.as_str()).collect();
        let (gpu, clipboard) = (ids.contains(&"org.waymore.GpuTest"), ids.contains(&"org.waymore.ClipboardTest"));
        if !both && gpu && clipboard {
            both = true;
            other = None;
        }
        after = both && gpu && !clipboard;
        after
    }));
    let log = std::fs::read_to_string(dir.join("bridge-app.log")).unwrap_or_default();
    let apps: Vec<&str> = log.lines().filter(|l| l.contains("as an app of its own")).collect();
    let outcome = match outcome {
        Err(e) => Err(e),
        Ok(_) if !both => Err("the two clients' windows didn't both show".into()),
        Ok(_) if !after => Err("the quitting client's window stayed, or the other's went".into()),
        // In either order: under load the second client may show first.
        Ok(_)
            if apps.len() != 2
                || !apps.iter().any(|a| a.contains("org.waymore.GpuTest"))
                || !apps.iter().any(|a| a.contains("org.waymore.ClipboardTest")) =>
        {
            Err(format!("expected two apps, by app id: {apps:?}"))
        }
        Ok(_) => Ok(()),
    };
    drop(other);
    finish(outcome, &dir, &["bridge-app.log", "other.log"]);
}

#[test]
fn a_whole_x11_screen_is_one_window_through_rootful_xwayland() {
    let Some(bridge) = binary("pw-bridge-wayland") else {
        return println!("coexisting: the bridge isn't built (cargo build -p pw-bridge-wayland): skipped");
    };
    if !gtk4_python() || !xwayland() {
        return println!("coexisting: Xwayland or GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwx");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir, "app");
    // Xwayland picks a free display itself and says which (-displayfd):
    // one picked here could be taken before it starts, by another test's
    // bridge.
    let said = dir.join("display");
    let mut cmd = Command::new(&bridge);
    cmd.arg("--socket").arg(dir.join("app.sock")).args(["--x11", "off", "--wayland-socket", "x-0", "--"]);
    cmd.args(["sh", "-c", "exec Xwayland -displayfd 3 -geometry 640x480 -noreset 3>\"$0\""]).arg(&said);
    cmd.env("XDG_RUNTIME_DIR", &dir).env("RUST_LOG", "debug");
    let _bridge = spawn(cmd, &dir.join("bridge-app.log"));
    let started = Instant::now();
    let mut display = String::new();
    while !display.ends_with('\n') && started.elapsed() < GIVE_UP {
        std::thread::sleep(Duration::from_millis(20));
        display = std::fs::read_to_string(&said).unwrap_or_default();
    }
    let display = display.trim().to_string();
    if display.is_empty() {
        return finish(Err("Xwayland never said which display it took".into()), &dir, &["bridge-app.log"]);
    }
    // An X11 app on that screen (GTK's X11 backend; no window manager, so at the top left).
    let mut app = Command::new("python3");
    app.arg(root().join("testkit/apps/gpu.py"));
    app.envs([("GTK_THEME", "Adwaita"), ("GSETTINGS_BACKEND", "memory"), ("GDK_BACKEND", "x11"), ("GSK_RENDERER", "cairo")]);
    app.env("DISPLAY", format!(":{display}")).env_remove("WAYLAND_DISPLAY");
    let _app = spawn(app, &dir.join("app.log"));
    let (mut shown, mut coloured) = (None, false);
    let outcome = runtime.block_on(watch(addr, &dir.join("app.der"), |viewer, seen, _| {
        let Some(w) = seen.toplevel.and_then(|w| viewer.window(w)) else { return false };
        shown = Some(w.app_id.clone());
        // The app's colour somewhere on the screen.
        coloured = w.picture.as_ref().is_some_and(|p| p.pixels.as_chunks::<4>().0.iter().any(|px| px[..3] == [90, 30, 200]));
        coloured
    }));
    let outcome = match outcome {
        Err(e) => Err(e),
        Ok(seen) if seen.toplevel.is_none() => Err("no window for the X screen".into()),
        Ok(_) if shown.as_deref() != Some("org.freedesktop.Xwayland") => Err(format!("the window is {shown:?}, not Xwayland's")),
        Ok(_) if !coloured => Err("the X11 app's colour never showed on the screen's window".into()),
        Ok(_) => Ok(()),
    };
    finish(outcome, &dir, &["bridge-app.log", "app.log"]);
}

#[test]
fn x11_apps_get_windows_of_their_own() {
    let Some(bridge) = binary("pw-bridge-wayland") else {
        return println!("coexisting: the bridge isn't built (cargo build -p pw-bridge-wayland): skipped");
    };
    if !gtk4_python() || !xwayland() {
        return println!("coexisting: Xwayland or GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwr");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir, "app");
    // The bridge runs it with DISPLAY at its own Xwayland; GTK's X11 backend makes it an X11 app.
    let mut cmd = Command::new(&bridge);
    cmd.arg("--socket").arg(dir.join("app.sock")).args(["--wayland-socket", "r-0", "--"]);
    cmd.arg("python3").arg(root().join("testkit/apps/gpu.py"));
    cmd.envs([
        ("GTK_THEME", "Adwaita"),
        ("GSETTINGS_BACKEND", "memory"),
        ("GDK_BACKEND", "x11"),
        ("GSK_RENDERER", "cairo"),
        ("RUST_LOG", "debug"),
    ]);
    cmd.env("XDG_RUNTIME_DIR", &dir);
    let _bridge = spawn(cmd, &dir.join("bridge-app.log"));
    let mut middle = None;
    let outcome = runtime.block_on(watch(addr, &dir.join("app.der"), |viewer, seen, _| {
        let Some(p) = seen.toplevel.and_then(|w| viewer.window(w)).and_then(|w| w.picture.as_ref()) else { return false };
        let at = ((p.height / 2 * p.width + p.width / 2) * 4) as usize;
        middle = p.pixels.get(at..at + 3).map(|px| [px[0], px[1], px[2]]);
        middle == Some([90, 30, 200])
    }));
    let log = std::fs::read_to_string(dir.join("bridge-app.log")).unwrap_or_default();
    let display = std::fs::read_to_string(dir.join("r-0.x11")).unwrap_or_default();
    let outcome = match outcome {
        Err(e) => Err(e),
        Ok(_) if !log.contains("X11 window") => Err("no X11 window reached the bridge".into()),
        Ok(_) if middle != Some([90, 30, 200]) => Err(format!("the window's middle is {middle:?} (BGR), not the app's colour")),
        Ok(_) if !display.starts_with(':') => Err(format!("no X11 display beside the Wayland socket: {display:?}")),
        Ok(_) => Ok(()),
    };
    finish(outcome, &dir, &["bridge-app.log"]);
}

#[test]
fn killing_a_bridge_takes_only_its_windows() {
    let Some(bridge) = binary("pw-bridge-wayland") else {
        return println!("coexisting: the bridge isn't built (cargo build -p pw-bridge-wayland): skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwk");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir, "app");
    // A native app beside the bridge's.
    let mut native = pw_libap::Connection::connect_to(&dir.join("app.sock"), "org.waymore.Native").unwrap();
    let window = native.create_window("Native", 4, 4).unwrap();
    native.commit(window, 4, 4, 1.0, &[7; 64], &[], 0).unwrap();
    let mut cmd = Command::new(&bridge);
    cmd.arg("--socket").arg(dir.join("app.sock")).args(["--x11", "off", "--wayland-socket", "k-0", "--"]);
    cmd.arg("python3").arg(root().join("testkit/apps/gpu.py"));
    cmd.envs([("GTK_THEME", "Adwaita"), ("GSETTINGS_BACKEND", "memory"), ("GSK_RENDERER", "cairo")]).env("XDG_RUNTIME_DIR", &dir);
    let mut bridge = spawn(cmd, &dir.join("bridge-app.log"));
    // Both windows; then the bridge dies without a word (SIGKILL): its window goes, the native one stays.
    let (mut both, mut killed, mut after) = (false, false, false);
    let outcome = runtime.block_on(watch(addr, &dir.join("app.der"), |viewer, _, _| {
        let ids: Vec<&str> = viewer.windows().map(|w| w.app_id.as_str()).collect();
        let (gtk, native) = (ids.contains(&"org.waymore.GpuTest"), ids.contains(&"org.waymore.Native"));
        if !both && gtk && native {
            both = true;
            bridge.kill_head();
            killed = true;
        }
        after = killed && native && !gtk;
        after
    }));
    // The host still takes the native app's pictures.
    let still =
        native.commit(window, 4, 4, 1.0, &[9; 64], &[], 0).is_ok() && !matches!(native.poll_event(), Some(pw_libap::Event::Disconnected));
    let outcome = match outcome {
        Err(e) => Err(e),
        Ok(_) if !both => Err("the two windows didn't both show".into()),
        Ok(_) if !after => Err("the bridge's window stayed, or the native one went".into()),
        Ok(_) if !still => Err("the native app lost the host".into()),
        Ok(_) => Ok(()),
    };
    finish(outcome, &dir, &["bridge-app.log"]);
}

#[test]
fn desktop_mode_shows_the_session_as_one_tiled_desktop() {
    let (Some(bridge), Some(viewer)) = (binary("pw-bridge-wayland"), binary("pw-viewer")) else {
        return println!("coexisting: the bridge or viewer isn't built: skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwm");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let app_addr = host(&runtime, &dir, "app");
    let desk_addr = host(&runtime, &dir, "desk");
    // Two apps in the session, a stand-in desktop, and the viewer on it in desktop mode.
    let mut cmd = Command::new(&bridge);
    cmd.arg("--socket").arg(dir.join("app.sock")).args(["--x11", "off", "--wayland-socket", "m-0", "--"]);
    cmd.arg("python3").arg(root().join("testkit/apps/gpu.py"));
    cmd.envs([("GTK_THEME", "Adwaita"), ("GSETTINGS_BACKEND", "memory"), ("GSK_RENDERER", "cairo")]).env("XDG_RUNTIME_DIR", &dir);
    let mut running = vec![spawn(cmd, &dir.join("bridge-app.log"))];
    let started = Instant::now();
    while !dir.join("m-0").exists() && started.elapsed() < GIVE_UP {
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut other = Command::new("python3");
    other.arg(root().join("testkit/apps/clipboard.py"));
    other.envs([("GTK_THEME", "Adwaita"), ("GSETTINGS_BACKEND", "memory"), ("WAYLAND_DISPLAY", "m-0")]).env("XDG_RUNTIME_DIR", &dir);
    running.push(spawn(other, &dir.join("other.log")));
    let mut desk = Command::new(&bridge);
    desk.arg("--socket").arg(dir.join("desk.sock")).args(["--x11", "off", "--wayland-socket", "desk-0"]).env("XDG_RUNTIME_DIR", &dir);
    running.push(spawn(desk, &dir.join("bridge-desk.log")));
    let started = Instant::now();
    while !dir.join("desk-0").exists() && started.elapsed() < GIVE_UP {
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut cmd = Command::new(&viewer);
    cmd.arg("--connect").arg(app_addr.to_string()).arg("--cert").arg(dir.join("app.der")).args(["--audio", "off", "--desktop"]);
    cmd.env("WAYLAND_DISPLAY", "desk-0")
        .env("XDG_RUNTIME_DIR", &dir)
        .env("XDG_CONFIG_HOME", &dir)
        .env("RUST_LOG", "debug")
        .env_remove("PW_VIEWER_BACKEND");
    running.push(spawn(cmd, &dir.join("viewer.log")));
    // On the desktop: one window, the session's canvas, with the GPU app's colour in it.
    let (mut windows, mut coloured) = (0, false);
    // The stand-in desktop is a bridge too: the canvas's keyboard grab
    // reaches its host as the canvas window's.
    let mut canvas_grabs = false;
    let desk_seen = runtime.block_on(watch(desk_addr, &dir.join("desk.der"), |viewer, _, _| {
        windows = viewer.windows().count();
        coloured = viewer.windows().any(|w| {
            w.app_id == "org.post-wayland.Desktop"
                && w.picture.as_ref().is_some_and(|p| p.pixels.as_chunks::<4>().0.iter().any(|px| px[..3] == [90, 30, 200]))
        });
        canvas_grabs = viewer.windows().any(|w| w.app_id == "org.post-wayland.Desktop" && w.inhibit_shortcuts);
        coloured && canvas_grabs
    }));
    // In the session: both apps resized to their tiles, side by side. Asked
    // on the control channel: a viewer attaching there would drive the
    // session, and the desktop's sizes for a window shown after it (the
    // second app, when it starts slowly) would no longer reach its app.
    let side_by_side =
        |listed: &[pw_proto::vp::WindowInfo]| listed.len() == 2 && listed.iter().all(|w| w.width == listed[0].width && w.width < 1280);
    let sized = runtime.block_on(listed_windows(app_addr, &dir.join("app.der"), side_by_side));
    let widths: Vec<u32> = sized.as_ref().map_or(Vec::new(), |l| l.iter().map(|w| w.width).collect());
    // Then the layout, read by a viewer (taking over changes neither).
    let mut tiles = 0;
    let app_seen = runtime.block_on(watch(app_addr, &dir.join("app.der"), |viewer, _, _| {
        let (record, _) = viewer.layout();
        tiles = record.workspaces.first().and_then(|w| w.tiles.as_ref()).map_or(0, |t| match &t.node {
            Some(pw_proto::vp::layout_node::Node::Split(s)) => s.children.len(),
            Some(_) => 1,
            None => 0,
        });
        tiles == 2
    }));
    let outcome = match (desk_seen, sized, app_seen) {
        (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => Err(e),
        _ if !coloured => Err(format!("the canvas didn't show the app ({windows} windows on the desktop)")),
        _ if windows != 1 => Err(format!("{windows} windows on the desktop, not one canvas")),
        _ if widths.len() != 2 || widths[0] != widths[1] || widths[0] >= 1280 => {
            Err(format!("not resized to tiles side by side: widths {widths:?}"))
        }
        _ if tiles != 2 => Err(format!("the layout has {tiles} tiles, not 2")),
        // The keyboard grab: asked for by the viewer, granted by the desktop.
        _ if !grabbed(&dir.join("viewer.log")) => Err("the viewer didn't grab the desktop's keyboard shortcuts".into()),
        _ if !canvas_grabs => Err("the bridge didn't pass the canvas's keyboard grab to its host".into()),
        _ => Ok(()),
    };
    drop(running);
    finish(outcome, &dir, &["viewer.log", "bridge-app.log", "bridge-desk.log"]);
}

/// On a real compositor: a menu a libap app shows, which the reference
/// viewer doesn't draw on a Wayland desktop yet, is answered (dismissed),
/// so the app isn't left waiting for it.
#[test]
fn on_sway_an_apps_menu_is_answered_though_not_drawn() {
    let Some(viewer) = binary("pw-viewer") else {
        return println!("coexisting: the viewer isn't built (cargo build -p pw-viewer-linux): skipped");
    };
    let dir = private_dir("pwdm");
    let Some(desk) = Compositor::Sway.start_with(&dir, &Setup::default()) else { return };
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir, "app");
    let (answered, answer) = std::sync::mpsc::channel::<String>();
    let socket = dir.join("app.sock");
    std::thread::spawn(move || {
        let mut conn = pw_libap::Connection::connect_to(&socket, "org.waymore.MenuTest").unwrap();
        let window = conn.create_window("Menus", 200, 100).unwrap();
        let _ = conn.commit(window, 200, 100, 1.0, &[0x80; 200 * 100 * 4], &[], 0);
        let mut shown = false;
        loop {
            match conn.wait_event(Duration::from_millis(100)) {
                // Sized by the viewer: it's showing the window.
                Some(pw_libap::Event::Configure { .. }) if !shown => {
                    shown = true;
                    let items = pw_libap::Menu { items: vec![pw_libap::MenuItem { id: 1, label: "Copy".into(), ..Default::default() }] };
                    let anchor = pw_libap::LogicalRect { x: 10.0, y: 10.0, width: 1.0, height: 1.0 };
                    let _ = conn.show_menu(window, 7, items, anchor, 0);
                }
                Some(pw_libap::Event::MenuClosed { menu, .. }) => drop(answered.send(format!("closed {menu}"))),
                Some(pw_libap::Event::MenuChosen { menu, item, .. }) => drop(answered.send(format!("chose {menu} {item}"))),
                Some(pw_libap::Event::Disconnected) => return,
                _ => {}
            }
        }
    });
    let mut cmd = desk.command(viewer.to_str().expect("a path"));
    cmd.arg("--connect").arg(addr.to_string()).arg("--cert").arg(dir.join("app.der"));
    cmd.args(["--audio", "off", "--no-notifications"]);
    cmd.env("XDG_CONFIG_HOME", &dir).env("RUST_LOG", "debug").env_remove("PW_VIEWER_BACKEND");
    let _viewer = spawn(cmd, &dir.join("viewer.log"));
    let outcome = match answer.recv_timeout(GIVE_UP) {
        Ok(said) if said == "closed 7" => Ok(()),
        Ok(said) => Err(format!("the menu answered {said}")),
        Err(_) => Err("the menu wasn't answered".into()),
    };
    finish(outcome, &dir, &["viewer.log", desk.log()]);
}

/// On a real compositor: a wheel turned over a window in desktop mode
/// scrolls it at once, predicted, before the app has. Headless sway runs
/// `pw-viewer --desktop`; the app (in this process, on libap) shows a
/// document whose every row is a colour of its own and scrolls it 60 rows
/// a notch: two notches down at once (the viewer learns how far a notch
/// goes, then sees it confirmed) and one back up only after 3 s. Within
/// those 3 s the screen (grim) shows the rows scrolled back, as the app
/// then draws them: the rows the region showed before, shifted into place.
#[test]
fn on_sway_desktop_mode_shows_a_predicted_scroll_before_the_app_scrolls() {
    predicted_scroll(Compositor::Sway);
}

/// As [`on_sway_desktop_mode_shows_a_predicted_scroll_before_the_app_scrolls`],
/// on KWin.
#[test]
fn on_kwin_desktop_mode_shows_a_predicted_scroll_before_the_app_scrolls() {
    predicted_scroll(Compositor::Kwin);
}

/// As [`on_sway_desktop_mode_shows_a_predicted_scroll_before_the_app_scrolls`], on GNOME Shell.
#[test]
fn on_gnome_desktop_mode_shows_a_predicted_scroll_before_the_app_scrolls() {
    predicted_scroll(Compositor::Gnome);
}

fn predicted_scroll(compositor: Compositor) {
    let Some(viewer) = binary("pw-viewer") else {
        return println!("coexisting: the viewer isn't built (cargo build -p pw-viewer-linux): skipped");
    };
    if matches!(compositor, Compositor::Sway) && Command::new("grim").arg("-h").output().is_err() {
        return println!("coexisting: grim isn't installed: skipped");
    }
    let dir = private_dir("pwds");
    let Some(desk) = compositor.start_with(&dir, &Setup::default()) else { return };
    // The pointer, there before the viewer is.
    let Some(mut pointer) = desk.pointer() else {
        return finish(Err("pointer.py found no virtual pointer".into()), &dir, &["pointer.log", desk.log()]);
    };
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir, "app");
    // Document row r: blue its low byte, green its high one (by 36s), red 0x80.
    let colour = |row: u32| [(row % 256) as u8, (row / 256 * 36) as u8, 0x80, 0xff];
    let (committed, commits) = std::sync::mpsc::channel::<u32>();
    let socket = dir.join("app.sock");
    std::thread::spawn(move || {
        let mut conn = pw_libap::Connection::connect_to(&socket, "org.waymore.ScrollTest").unwrap();
        let window = conn.create_window("Scrolls", 640, 400).unwrap();
        let draw = |conn: &mut pw_libap::Connection, (w, h): (u32, u32), top: u32, serial: u64| {
            let pixels: Vec<u8> = (0..h).flat_map(|y| colour(top + y).repeat(w as usize)).collect();
            conn.commit(window, w, h, 1.0, &pixels, &[], serial)
        };
        let (mut size, mut top) = ((640, 400), 0);
        let _ = draw(&mut conn, size, top, 0);
        loop {
            match conn.wait_event(Duration::from_millis(100)) {
                Some(pw_libap::Event::Configure { width, height, .. }) => {
                    size = (width, height);
                    let _ = draw(&mut conn, size, top, 0);
                }
                Some(pw_libap::Event::Input { serial, event: InputEvent::Scroll { dy, .. }, .. }) if dy != 0.0 => {
                    if dy > 0.0 {
                        top += 60;
                    } else {
                        std::thread::sleep(Duration::from_secs(3));
                        top = top.saturating_sub(60);
                    }
                    let _ = draw(&mut conn, size, top, serial);
                    let _ = committed.send(top);
                }
                Some(pw_libap::Event::Disconnected) => return,
                _ => {}
            }
        }
    });
    let mut cmd = desk.command(viewer.to_str().expect("a path"));
    cmd.arg("--connect").arg(addr.to_string()).arg("--cert").arg(dir.join("app.der"));
    cmd.args(["--audio", "off", "--no-notifications", "--desktop"]);
    cmd.env("XDG_CONFIG_HOME", &dir).env("RUST_LOG", "debug").env_remove("PW_VIEWER_BACKEND");
    let _viewer = spawn(cmd, &dir.join("viewer.log"));
    // The document row the screen shows at (640, y).
    let shown = |y: usize| -> Option<u32> {
        let pixels = desk.screen(false)?;
        let px = pixels.get((y * 1280 + 640) * 3..)?.get(..3)?;
        (px[0] == 0x80 && px[1] % 36 == 0).then(|| u32::from(px[2]) + 256 * u32::from(px[1] / 36))
    };
    // Drawn one to one: next screen rows, next document rows.
    let unscaled = || matches!((shown(400), shown(401)), (Some(a), Some(b)) if b == a + 1);
    let wait_shown = |want: &dyn Fn(Option<u32>) -> bool| -> Option<u32> {
        let started = Instant::now();
        loop {
            let row = shown(400);
            if want(row) || started.elapsed() > GIVE_UP {
                return row;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let outcome = (|| {
        // Desktop mode grabs the keyboard, which GNOME asks the user about first.
        desk.allow_shortcuts()?;
        // The app's first picture is stretched over its tile until it draws at the tile's size.
        let started = Instant::now();
        while !unscaled() {
            if started.elapsed() > GIVE_UP {
                return Err(format!("the document never showed one to one (row {:?} at 400)", shown(400)));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let base = shown(400).ok_or("the document went")?;
        // The pointer over the window first, as a hand would be.
        pointer.act("move 640 400")?;
        // Two notches down, scrolled at once by the app.
        for (k, top) in [(1, 60), (2, 120)] {
            pointer.act("wheel 1")?;
            let got = commits.recv_timeout(GIVE_UP).map_err(|_| format!("notch {k} never reached the app"))?;
            if got != top {
                return Err(format!("the app scrolled to {got}, not {top}"));
            }
            let row = wait_shown(&|r| r == Some(base + top));
            if row != Some(base + top) {
                return Err(format!("after notch {k} the screen showed row {row:?}, not {}", base + top));
            }
        }
        // One back up: the app takes 3 s; the viewer shows it before.
        let turned = Instant::now();
        pointer.act("wheel -1")?;
        let mut predicted = None;
        while turned.elapsed() < Duration::from_millis(2500) {
            let row = shown(400);
            if row != Some(base + 120) {
                predicted = Some(row);
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let app_scrolled = commits.try_recv().is_ok();
        let Some(predicted) = predicted else { return Err("nothing moved before the app scrolled".into()) };
        if app_scrolled || turned.elapsed() >= Duration::from_secs(3) {
            return Err(format!("the screen moved (to {predicted:?}) only once the app had scrolled"));
        }
        println!("coexisting: scrolled back predicted {:?} after the wheel", turned.elapsed());
        commits.recv_timeout(GIVE_UP).map_err(|_| "the app never scrolled back")?;
        let real = wait_shown(&|r| r == Some(base + 60));
        if predicted != real || real != Some(base + 60) {
            return Err(format!("predicted row {predicted:?}, the app's {real:?}, expected {}", base + 60));
        }
        Ok(())
    })();
    drop(_viewer);
    drop(pointer);
    let log = desk.log();
    drop(desk);
    finish(outcome, &dir, &["viewer.log", "pointer.log", log]);
}

/// On a real compositor: clicks reach the window under the pointer, where
/// they were, and the pointer looks as that window says. Headless sway,
/// its pointer `pointer.py`'s; one app (on libap, in the test's process)
/// with two windows side by side: A draws its own cursor (magenta), B hides
/// it. Each is found on sway's screen by its colour, pointed at and
/// clicked (left on A, right on B): the app hears the place in the
/// window's own coordinates and the button. Sway's screen with its cursor
/// (grim -c) shows A's picture over A, nothing over B, and A's again back
/// over A.
#[test]
fn on_sway_clicks_and_cursors_are_the_windows_under_the_pointer() {
    pointer_on(Compositor::Sway, false);
}

/// As [`on_sway_clicks_and_cursors_are_the_windows_under_the_pointer`], in
/// desktop mode: the windows tiled on one canvas, so the viewer itself
/// finds the window under the pointer, takes the place into its
/// coordinates and shows its cursor.
#[test]
fn on_sway_desktop_mode_clicks_and_cursors_are_the_windows_under_the_pointer() {
    pointer_on(Compositor::Sway, true);
}

/// As [`on_sway_clicks_and_cursors_are_the_windows_under_the_pointer`], on
/// KWin.
#[test]
fn on_kwin_clicks_and_cursors_are_the_windows_under_the_pointer() {
    pointer_on(Compositor::Kwin, false);
}

/// As [`on_sway_desktop_mode_clicks_and_cursors_are_the_windows_under_the_pointer`],
/// on KWin.
#[test]
fn on_kwin_desktop_mode_clicks_and_cursors_are_the_windows_under_the_pointer() {
    pointer_on(Compositor::Kwin, true);
}

/// As [`on_sway_clicks_and_cursors_are_the_windows_under_the_pointer`], on GNOME Shell.
#[test]
fn on_gnome_clicks_and_cursors_are_the_windows_under_the_pointer() {
    pointer_on(Compositor::Gnome, false);
}

/// As [`on_sway_desktop_mode_clicks_and_cursors_are_the_windows_under_the_pointer`], on GNOME Shell.
#[test]
fn on_gnome_desktop_mode_clicks_and_cursors_are_the_windows_under_the_pointer() {
    pointer_on(Compositor::Gnome, true);
}

fn pointer_on(compositor: Compositor, desktop: bool) {
    let Some(viewer) = binary("pw-viewer") else {
        return println!("coexisting: the viewer isn't built (cargo build -p pw-viewer-linux): skipped");
    };
    if matches!(compositor, Compositor::Sway) && Command::new("grim").arg("-h").output().is_err() {
        return println!("coexisting: grim isn't installed: skipped");
    }
    let dir = private_dir("pwpt");
    let Some(desk) = compositor.start(&dir) else { return };
    let Some(mut pointer) = desk.pointer() else {
        return finish(Err("pointer.py found no virtual pointer".into()), &dir, &["pointer.log", desk.log()]);
    };
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir, "app");
    // A grey, B green (BGRX); what the app hears, by window (0 A, 1 B).
    const COLOURS: [[u8; 4]; 2] = [[0x40, 0x40, 0x40, 0xff], [0x40, 0x90, 0x40, 0xff]];
    let (heard, hearing) = std::sync::mpsc::channel::<(usize, InputEvent)>();
    let socket = dir.join("app.sock");
    std::thread::spawn(move || {
        let mut conn = pw_libap::Connection::connect_to(&socket, "org.waymore.PointerTest").unwrap();
        let windows = [conn.create_window("A", 400, 300).unwrap(), conn.create_window("B", 400, 300).unwrap()];
        let draw = |conn: &mut pw_libap::Connection, k: usize, w: u32, h: u32| {
            let _ = conn.commit(windows[k], w, h, 1.0, &COLOURS[k].repeat((w * h) as usize), &[], 0);
        };
        for k in 0..2 {
            draw(&mut conn, k, 400, 300);
        }
        conn.set_cursor_image(windows[0], 16, 16, 1.0, (0, 0), &[0xff, 0, 0xff, 0xff].repeat(16 * 16)).unwrap();
        conn.set_cursor_shape(windows[1], pw_proto::common::CursorShape::None).unwrap();
        loop {
            match conn.wait_event(Duration::from_millis(100)) {
                Some(pw_libap::Event::Configure { window, width, height, .. }) => {
                    if let Some(k) = windows.iter().position(|&w| w == window) {
                        draw(&mut conn, k, width, height);
                    }
                }
                Some(pw_libap::Event::Input { window, event, .. }) => {
                    if let Some(k) = windows.iter().position(|&w| w == window) {
                        let _ = heard.send((k, event));
                    }
                }
                Some(pw_libap::Event::Disconnected) => return,
                _ => {}
            }
        }
    });
    let mut cmd = desk.command(viewer.to_str().expect("a path"));
    cmd.arg("--connect").arg(addr.to_string()).arg("--cert").arg(dir.join("app.der"));
    cmd.args(["--audio", "off", "--no-notifications"]);
    if desktop {
        cmd.arg("--desktop");
    }
    cmd.env("XDG_CONFIG_HOME", &dir).env("RUST_LOG", "debug").env_remove("PW_VIEWER_BACKEND");
    let _viewer = spawn(cmd, &dir.join("viewer.log"));
    let screen = |cursor: bool| desk.screen(cursor);
    let at = |px: &[u8], (x, y): (usize, usize)| -> [u8; 3] { px[(y * 1280 + x) * 3..][..3].try_into().unwrap() };
    // Window k's colour as the screen reads it (RGB).
    let rgb = |k: usize| [COLOURS[k][2], COLOURS[k][1], COLOURS[k][0]];
    let listen = |want: &dyn Fn(usize, &InputEvent) -> bool, what: &str| -> Result<(), String> {
        let started = Instant::now();
        let mut heard = Vec::new();
        while started.elapsed() < GIVE_UP {
            match hearing.recv_timeout(Duration::from_millis(100)) {
                Ok((k, event)) if want(k, &event) => return Ok(()),
                Ok(other) => heard.push(other),
                Err(_) => {}
            }
        }
        Err(format!("the app never heard {what}; it heard {heard:?}"))
    };
    let outcome = (|| {
        // Desktop mode grabs the keyboard, which GNOME asks the user about first.
        if desktop {
            desk.allow_shortcuts()?;
        }
        // Both windows on the screen, and a point in each.
        let (points, corners) = side_by_side(&*desk, desktop, [rgb(0), rgb(1)])?;
        println!(
            "coexisting: on {}{}, A's corner at {:?}, B's at {:?}",
            desk.name(),
            if desktop { " in desktop mode" } else { "" },
            corners[0],
            corners[1]
        );
        let cursor_at = |(x, y): (usize, usize), want: [u8; 3]| -> Result<(), String> {
            let started = Instant::now();
            loop {
                let px = screen(true).ok_or("the screen wasn't read")?;
                let got = at(&px, (x + 3, y + 3));
                if got == want {
                    return Ok(());
                }
                if started.elapsed() > Duration::from_secs(5) {
                    return Err(format!("at the pointer ({x}, {y}) the screen showed {got:?}, not {want:?}"));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        for (k, button, evdev) in [(0, 0, 272), (1, 2, 273)] {
            let (x, y) = (points[k].0 + 7, points[k].1 + 5);
            let local = ((x - corners[k].0) as f64, (y - corners[k].1) as f64);
            pointer.act(&format!("move {x} {y}"))?;
            let near = |p: f64, q: f64| (p - q).abs() <= 1.0;
            listen(
                &|w, e| w == k && matches!(*e, InputEvent::PointerMotion { x, y } if near(x, local.0) && near(y, local.1)),
                &format!("the pointer over window {k} at {local:?}"),
            )?;
            for pressed in [true, false] {
                pointer.act(&format!("{} {evdev}", if pressed { "press" } else { "release" }))?;
                listen(
                    &|w, e| w == k && *e == InputEvent::PointerButton { button, pressed },
                    &format!("button {button} {} on window {k}", if pressed { "pressed" } else { "released" }),
                )?;
            }
            // A's own picture, magenta; B's none, its window's colour.
            cursor_at((x, y), if k == 0 { [0xff, 0, 0xff] } else { rgb(1) })?;
        }
        // Back over A: its cursor again.
        let (x, y) = (points[0].0 + 7, points[0].1 + 5);
        pointer.act(&format!("move {x} {y}"))?;
        cursor_at((x, y), [0xff, 0, 0xff]).map_err(|e| format!("back over A: {e}"))
    })();
    drop(_viewer);
    drop(pointer);
    let log = desk.log();
    drop(desk);
    finish(outcome, &dir, &["viewer.log", "pointer.log", log]);
}

/// Shapes drawn by the desktop's theme (cursor-shape-v1), windowed: sway's
/// seat on Adwaita at 24, an app's two windows side by side, A asking for
/// a crosshair and B for a text cursor. Pointed at, each shows on sway's
/// screen (grim -c) as Adwaita's own picture of it, at its hotspot, over
/// the window's colour.
#[test]
fn on_sway_cursor_shapes_are_the_desktops_themes() {
    shapes_on(Compositor::Sway, false);
}

/// As [`on_sway_cursor_shapes_are_the_desktops_themes`], in desktop mode.
#[test]
fn on_sway_desktop_mode_cursor_shapes_are_the_desktops_themes() {
    shapes_on(Compositor::Sway, true);
}

/// As [`on_sway_cursor_shapes_are_the_desktops_themes`], on KWin (its
/// cursors Adwaita's at 24 too).
#[test]
fn on_kwin_cursor_shapes_are_the_desktops_themes() {
    shapes_on(Compositor::Kwin, false);
}

/// As [`on_kwin_cursor_shapes_are_the_desktops_themes`], in desktop mode.
#[test]
fn on_kwin_desktop_mode_cursor_shapes_are_the_desktops_themes() {
    shapes_on(Compositor::Kwin, true);
}

/// As [`on_sway_cursor_shapes_are_the_desktops_themes`], on GNOME Shell.
#[test]
fn on_gnome_cursor_shapes_are_the_desktops_themes() {
    shapes_on(Compositor::Gnome, false);
}

/// As [`on_sway_desktop_mode_cursor_shapes_are_the_desktops_themes`], on GNOME Shell.
#[test]
fn on_gnome_desktop_mode_cursor_shapes_are_the_desktops_themes() {
    shapes_on(Compositor::Gnome, true);
}

/// A cursor theme's picture: width, height, hotspot and premultiplied
/// BGRA (XCursor's ARGB32, little-endian).
type ThemePicture = (usize, usize, (usize, usize), Vec<u8>);

fn shapes_on(compositor: Compositor, desktop: bool) {
    use pw_proto::common::CursorShape;
    let Some(viewer) = binary("pw-viewer") else {
        return println!("coexisting: the viewer isn't built (cargo build -p pw-viewer-linux): skipped");
    };
    if matches!(compositor, Compositor::Sway) && Command::new("grim").arg("-h").output().is_err() {
        return println!("coexisting: grim isn't installed: skipped");
    }
    // Adwaita's 24-pixel picture of a shape.
    let theirs = |name: &str| -> Option<ThemePicture> {
        let file = std::fs::read(format!("/usr/share/icons/Adwaita/cursors/{name}")).ok()?;
        let i = xcursor::parser::parse_xcursor(&file)?.into_iter().find(|i| i.size == 24)?;
        Some((i.width as usize, i.height as usize, (i.xhot as usize, i.yhot as usize), i.pixels_rgba))
    };
    let (Some(crosshair), Some(text)) = (theirs("crosshair"), theirs("text")) else {
        return println!("coexisting: Adwaita's cursors aren't installed: skipped");
    };
    let dir = private_dir("pwcs");
    let Some(desk) = compositor.start(&dir) else { return };
    let Some(mut pointer) = desk.pointer() else {
        return finish(Err("pointer.py found no virtual pointer".into()), &dir, &["pointer.log", desk.log()]);
    };
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir, "app");
    // A grey, B green (BGRX).
    const COLOURS: [[u8; 4]; 2] = [[0x40, 0x40, 0x40, 0xff], [0x40, 0x90, 0x40, 0xff]];
    let socket = dir.join("app.sock");
    std::thread::spawn(move || {
        let mut conn = pw_libap::Connection::connect_to(&socket, "org.waymore.ShapeTest").unwrap();
        let windows = [conn.create_window("A", 400, 300).unwrap(), conn.create_window("B", 400, 300).unwrap()];
        let draw = |conn: &mut pw_libap::Connection, k: usize, w: u32, h: u32| {
            let _ = conn.commit(windows[k], w, h, 1.0, &COLOURS[k].repeat((w * h) as usize), &[], 0);
        };
        for k in 0..2 {
            draw(&mut conn, k, 400, 300);
        }
        conn.set_cursor_shape(windows[0], CursorShape::Crosshair).unwrap();
        conn.set_cursor_shape(windows[1], CursorShape::Text).unwrap();
        loop {
            match conn.wait_event(Duration::from_millis(100)) {
                Some(pw_libap::Event::Configure { window, width, height, .. }) => {
                    if let Some(k) = windows.iter().position(|&w| w == window) {
                        draw(&mut conn, k, width, height);
                    }
                }
                Some(pw_libap::Event::Disconnected) => return,
                _ => {}
            }
        }
    });
    let mut cmd = desk.command(viewer.to_str().expect("a path"));
    cmd.arg("--connect").arg(addr.to_string()).arg("--cert").arg(dir.join("app.der"));
    cmd.args(["--audio", "off", "--no-notifications"]);
    if desktop {
        cmd.arg("--desktop");
    }
    cmd.env("XDG_CONFIG_HOME", &dir).env("RUST_LOG", "debug").env_remove("PW_VIEWER_BACKEND");
    let _viewer = spawn(cmd, &dir.join("viewer.log"));
    let at = |px: &[u8], (x, y): (usize, usize)| -> [u8; 3] { px[(y * 1280 + x) * 3..][..3].try_into().unwrap() };
    let rgb = |k: usize| [COLOURS[k][2], COLOURS[k][1], COLOURS[k][0]];
    // How many of the picture's pixels the screen, its cursor at
    // `(x, y)`, shows otherwise than drawn there over window k's colour
    // (only its solid ones, on a desktop that draws shadows its own way).
    let shadows = desk.compares_shadows();
    let off = |px: &[u8], (x, y): (usize, usize), (w, h, (hx, hy), bgra): &ThemePicture, k: usize| {
        let mut off = 0;
        for j in 0..*h {
            for i in 0..*w {
                let p = &bgra[(j * w + i) * 4..][..4];
                let under = rgb(k);
                let a = u32::from(p[3]);
                let want = [p[2], p[1], p[0]].map(u32::from);
                let want: [u32; 3] = std::array::from_fn(|c| want[c] + u32::from(under[c]) * (255 - a) / 255);
                let got = at(px, (x + i - hx, y + j - hy)).map(u32::from);
                if (a >= 128 || shadows) && (0..3).any(|c| got[c].abs_diff(want[c]) > 2) {
                    off += 1;
                }
            }
        }
        off
    };
    let outcome = (|| {
        // Desktop mode grabs the keyboard, which GNOME asks the user about first.
        if desktop {
            desk.allow_shortcuts()?;
        }
        // Both windows on the screen, and a point in each.
        let (points, _) = side_by_side(&*desk, desktop, [rgb(0), rgb(1)])?;
        for (k, name, picture) in [(0, "crosshair", &crosshair), (1, "text", &text), (0, "crosshair again", &crosshair)] {
            let (x, y) = (points[k].0 + 7, points[k].1 + 5);
            pointer.act(&format!("move {x} {y}"))?;
            let started = Instant::now();
            let mut last = usize::MAX;
            while started.elapsed() < Duration::from_secs(5) {
                let px = desk.screen(true).ok_or("the screen wasn't read")?;
                // At its hotspot, or as near as the desktop draws it.
                let slack = desk.hotspot_slack() as i64;
                let near = (-slack..=slack).flat_map(|dy| (-slack..=slack).map(move |dx| (dx, dy)));
                last = near.map(|(dx, dy)| off(&px, ((x as i64 + dx) as usize, (y as i64 + dy) as usize), picture, k)).min().unwrap_or(0);
                if last == 0 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if last != 0 {
                return Err(format!("over window {k}, {last} of the {name}'s {} pixels weren't Adwaita's", picture.0 * picture.1));
            }
            println!("coexisting: on {}{}, over window {k} Adwaita's {name}", desk.name(), if desktop { " in desktop mode" } else { "" });
        }
        Ok(())
    })();
    drop(_viewer);
    drop(pointer);
    let log = desk.log();
    drop(desk);
    finish(outcome, &dir, &["viewer.log", "pointer.log", log]);
}

/// Two windows on the screen: a point inside each, and each one's top
/// left corner.
type SideBySide = ([(usize, usize); 2], [(usize, usize); 2]);

/// The two windows of the pointer tests' app, A and B, side by side on
/// `desk`, drawn in their colours (`rgb`, as the screen reads them): placed
/// so (windowed, once the screen shows them painted at their new sizes), or
/// as desktop mode tiles them. Their corners are as far as their colours go.
fn side_by_side(desk: &dyn Desktop, desktop: bool, rgb: [[u8; 3]; 2]) -> Result<SideBySide, String> {
    let at = |px: &[u8], (x, y): (usize, usize)| -> [u8; 3] { px[(y * 1280 + x) * 3..][..3].try_into().unwrap() };
    let placed = if desktop {
        None
    } else {
        let rect = |w: DeskWindow| (w.rect.0 as usize, w.rect.1 as usize, w.rect.2 as usize, w.rect.3 as usize);
        Some([rect(desk.place_and_wait("A", (40, 100, 560, 520))?), rect(desk.place_and_wait("B", (680, 100, 560, 520))?)])
    };
    let probes = match placed {
        None => [(320, 400), (960, 400)],
        Some(r) => r.map(|(x, y, w, h)| (x + w / 2, y + h / 2)),
    };
    // Window k's colour from its probe: left, top, right and bottom (inclusive).
    let extent = |px: &[u8], k: usize| {
        let (x, y) = probes[k];
        let ours = |p| at(px, p) == rgb[k];
        let left = (0..=x).rev().take_while(|&x| ours((x, y))).last().unwrap_or(x);
        let top = (0..=y).rev().take_while(|&y| ours((x, y))).last().unwrap_or(y);
        let right = (x..1280).take_while(|&x| ours((x, y))).last().unwrap_or(x);
        let bottom = (y..800).take_while(|&y| ours((x, y))).last().unwrap_or(y);
        (left, top, right, bottom)
    };
    let started = Instant::now();
    loop {
        let px = desk.screen(false).ok_or_else(|| format!("{} read no screen", desk.name()))?;
        let extents = [extent(&px, 0), extent(&px, 1)];
        let shown = |k: usize| {
            let (l, t, r, b) = extents[k];
            at(&px, probes[k]) == rgb[k] && placed.is_none_or(|p| (r + 1 - l).abs_diff(p[k].2) <= 2 && (b + 1 - t).abs_diff(p[k].3) <= 2)
        };
        if shown(0) && shown(1) {
            return Ok((probes, extents.map(|(l, t, _, _)| (l, t))));
        }
        if started.elapsed() > GIVE_UP {
            return Err(format!(
                "the windows never showed side by side: {:?} and {:?} at their middles, painted over {extents:?} (placed {placed:?})",
                at(&px, probes[0]),
                at(&px, probes[1])
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A binary PPM's width and RGB pixels (grim's `-t ppm`).
fn ppm(data: &[u8]) -> Option<(usize, &[u8])> {
    let mut at = 0;
    let mut fields = Vec::new();
    while fields.len() < 4 {
        while data.get(at)?.is_ascii_whitespace() {
            at += 1;
        }
        let start = at;
        while !data.get(at)?.is_ascii_whitespace() {
            at += 1;
        }
        fields.push(std::str::from_utf8(&data[start..at]).ok()?);
    }
    let width = fields[1].parse().ok()?;
    (fields[0] == "P6").then_some((width, &data[at + 1..]))
}

/// A WAV file of `secs` seconds of `hz` at 48 kHz, mono 16-bit.
fn tone_wav(path: &Path, hz: f32, secs: u32) {
    let n = 48_000 * secs;
    let mut wav = Vec::with_capacity(44 + 2 * n as usize);
    let data = 2 * n;
    for chunk in [&b"RIFF"[..], &(36 + data).to_le_bytes(), b"WAVEfmt ", &16u32.to_le_bytes(), &1u16.to_le_bytes(), &1u16.to_le_bytes()] {
        wav.extend_from_slice(chunk);
    }
    for chunk in
        [&48_000u32.to_le_bytes()[..], &96_000u32.to_le_bytes(), &2u16.to_le_bytes(), &16u16.to_le_bytes(), b"data", &data.to_le_bytes()]
    {
        wav.extend_from_slice(chunk);
    }
    for i in 0..n {
        let s = (12_000.0 * (2.0 * std::f32::consts::PI * hz * i as f32 / 48_000.0).sin()) as i16;
        wav.extend_from_slice(&s.to_le_bytes());
    }
    std::fs::write(path, wav).unwrap();
}

/// The pitch of a tone in `samples` (mono, 48 kHz), from the median period
/// between upward zero crossings: a glitch (the bridge's PipeWire missing a
/// cycle on a loaded machine, heard as a click) adds crossings, enough to
/// move a count of them by several percent, but not the median.
fn pitch(samples: &[f32]) -> f32 {
    let ups: Vec<usize> = samples.windows(2).enumerate().filter(|(_, w)| w[0] < 0.0 && w[1] >= 0.0).map(|(i, _)| i).collect();
    let mut periods: Vec<usize> = ups.windows(2).map(|w| w[1] - w[0]).collect();
    periods.sort_unstable();
    periods.get(periods.len() / 2).map_or(0.0, |&p| 48_000.0 / p as f32)
}

/// The tone's pitch in decoded packets (stereo 10 ms frames), from the left
/// channel, skipping the first few packets (Opus ramps in), and its loudness
/// (RMS).
fn pitch_and_level(packets: &mut [pw_proto::vp::AudioPacket]) -> (f32, f32) {
    use pw_audio::{AudioCodec, AudioDecoder, FRAME_SAMPLES};
    packets.sort_by_key(|p| p.seq);
    let mut decoder = pw_codec_opus::Opus.decoder(48_000, 2).unwrap();
    let mut out = [0.0; FRAME_SAMPLES];
    let (mut left, mut energy): (Vec<f32>, f32) = (Vec::new(), 0.0);
    for (k, p) in packets.iter().enumerate() {
        let _ = decoder.decode(Some(&p.data), &mut out);
        if k >= 5 {
            left.extend(out.iter().step_by(2));
            energy += out.iter().map(|s| s * s).sum::<f32>();
        }
    }
    (pitch(&left), (energy / (2 * left.len()).max(1) as f32).sqrt())
}

#[test]
fn legacy_apps_sound_reaches_the_session_as_theirs() {
    let Some(bridge) = binary("pw-bridge-wayland") else {
        return println!("coexisting: the bridge isn't built (cargo build -p pw-bridge-wayland): skipped");
    };
    let have = |p: &str| Command::new(p).arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    if !gtk4_python() || !have("pipewire") || !have("pw-play") || !have("paplay") {
        return println!("coexisting: GTK 4's Python bindings, PipeWire, pw-play or paplay aren't installed: skipped");
    }
    let dir = private_dir("pws");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir, "tone");
    let mut cmd = Command::new(&bridge);
    cmd.arg("--socket").arg(dir.join("tone.sock")).args(["--wayland-socket", "tone-0", "--x11", "off", "--"]);
    cmd.arg("python3").arg(root().join("testkit/apps/tone.py"));
    cmd.envs([("GTK_THEME", "Adwaita"), ("GSETTINGS_BACKEND", "memory"), ("RUST_LOG", "debug,smithay=warn")]).env("XDG_RUNTIME_DIR", &dir);
    let _bridge = spawn(cmd, &dir.join("bridge-tone.log"));
    // The viewer attaches first, so it drives the session and hears its audio.
    let outcome = runtime.block_on(async {
        let mut host = pw_quic::client::connect(addr, &std::fs::read(dir.join("tone.der")).unwrap(), pw_fec_rs::ReedSolomon::default)
            .await
            .map_err(|e| e.to_string())?;
        let mut viewer = Core::new(pw_codec_zstd::Zstd::new(1).unwrap());
        host.outgoing.send(viewer.hello("listening")).map_err(|e| e.to_string())?;
        // A PulseAudio player of the session's that's no app's helper: a sound-only app.
        let pulse = dir.join("tone-0-pulse");
        let started = Instant::now();
        while !pulse.exists() && started.elapsed() < GIVE_UP {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tone_wav(&dir.join("high.wav"), 660.0, 30);
        let mut paplay = Command::new("paplay");
        paplay.arg(dir.join("high.wav")).env("PULSE_SERVER", format!("unix:{}", pulse.display())).env("XDG_RUNTIME_DIR", &dir);
        let _paplay = spawn(paplay, &dir.join("paplay.log"));
        let (mut tone_window, mut streams, mut packets) = (None, Vec::new(), std::collections::BTreeMap::<u64, Vec<_>>::new());
        // Given up on even while nothing comes from the host.
        let deadline = tokio::time::Instant::now() + GIVE_UP;
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => break,
                msg = host.incoming.recv() => {
                    for effect in viewer.handle(msg.ok_or("the host went away")?).map_err(|e| e.to_string())? {
                        match effect {
                            Effect::Send(m) => host.outgoing.send(m).map_err(|e| e.to_string())?,
                            Effect::WindowAdded(id) if viewer.window(id).is_some_and(|w| w.app_id == "org.waymore.ToneTest") => tone_window = Some(id),
                            Effect::AudioStarted(s) => {
                                println!("sound: stream {} ({:?}) for window {}", s.stream, s.name, s.window);
                                streams.push(s);
                            }
                            _ => {}
                        }
                    }
                }
                Some(d) = host.datagrams.recv() => {
                    if let Some(Effect::AudioPacket(p)) = viewer.datagram(d) {
                        packets.entry(p.stream).or_default().push(p);
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
            if streams.len() >= 2 && streams.iter().all(|s| packets.get(&s.stream).is_some_and(|p| p.len() >= 100)) {
                break;
            }
        }
        for s in &streams {
            println!("sound: stream {} had {} packets", s.stream, packets.get(&s.stream).map_or(0, Vec::len));
        }
        let tone_window = tone_window.ok_or("the app's window didn't show")?;
        let theirs = streams.iter().find(|s| s.window == tone_window).ok_or(format!("no stream tied to the app's window: {streams:?}"))?;
        let alone = streams.iter().find(|s| s.window == 0).ok_or(format!("no stream of a sound-only app: {streams:?}"))?;
        let mut check = |stream: u64, hz: f32, what: &str| -> Result<(), String> {
            let got = packets.get_mut(&stream).ok_or(format!("no packets of {what}"))?;
            if got.len() < 100 {
                return Err(format!("only {} packets of {what}", got.len()));
            }
            let (pitch, level) = pitch_and_level(got);
            println!("sound: {what}: {} packets, {pitch:.0} Hz, level {level:.3}", got.len());
            if (pitch - hz).abs() > hz * 0.03 || level < 0.1 {
                return Err(format!("{what} came out at {pitch:.0} Hz, level {level:.3}; expected {hz} Hz"));
            }
            Ok(())
        };
        check(theirs.stream, 440.0, "the app's helper's tone")?;
        check(alone.stream, 660.0, "the PulseAudio player's tone")?;
        Ok::<_, String>(())
    });
    finish(outcome, &dir, &["bridge-tone.log", "paplay.log"]);
}

/// The viewer's log says the desktop granted its keyboard grab (it may come
/// a moment after the canvas shows).
fn grabbed(log: &Path) -> bool {
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(5) {
        if std::fs::read_to_string(log).is_ok_and(|l| l.contains("keyboard grab on")) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// The tone's pitch and level in raw 16-bit mono at 48 kHz: the pitch from
/// the median period between upward zero crossings, the level over the 10 ms
/// blocks that aren't silent (a recording has silence either side).
fn raw_pitch_and_level(path: &Path) -> (f32, f32, usize) {
    let bytes = std::fs::read(path).unwrap_or_default();
    let samples: Vec<f32> = bytes.as_chunks::<2>().0.iter().map(|b| f32::from(i16::from_le_bytes(*b)) / 32768.0).collect();
    let blocks: Vec<f32> =
        samples.as_chunks::<480>().0.iter().map(|b| (b.iter().map(|s| s * s).sum::<f32>() / 480.0).sqrt()).filter(|&r| r > 0.01).collect();
    let level = if blocks.is_empty() { 0.0 } else { blocks.iter().sum::<f32>() / blocks.len() as f32 };
    (pitch(&samples), level, samples.len())
}

#[test]
fn legacy_apps_record_the_driving_viewers_microphone() {
    use pw_audio::{AudioCodec, AudioEncoder};
    use pw_proto::common::Capability;

    let Some(bridge) = binary("pw-bridge-wayland") else {
        return println!("coexisting: the bridge isn't built (cargo build -p pw-bridge-wayland): skipped");
    };
    let have = |p: &str| Command::new(p).arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    if !have("pipewire") || !have("pw-record") || !have("parecord") {
        return println!("coexisting: PipeWire, pw-record or parecord isn't installed: skipped");
    }
    let dir = private_dir("pwi");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    // The recorders are apps of their own (no windows), named by their processes.
    let grants = [("pw-record", Capability::Microphone), ("parecord", Capability::Microphone)];
    let (addr, _) = host_granting(&runtime, &dir, "mic", false, &grants);
    let mut cmd = Command::new(&bridge);
    cmd.arg("--socket").arg(dir.join("mic.sock")).args(["--wayland-socket", "mic-0", "--x11", "off", "--"]);
    cmd.args(["pw-record", "--raw", "--format", "s16", "--rate", "48000", "--channels", "1"]).arg(dir.join("native.raw"));
    cmd.env("RUST_LOG", "debug,smithay=warn").env("XDG_RUNTIME_DIR", &dir);
    let _bridge = spawn(cmd, &dir.join("bridge-mic.log"));
    let pulse = dir.join("mic-0-pulse");
    let started = Instant::now();
    while !pulse.exists() && started.elapsed() < GIVE_UP {
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut parecord = Command::new("parecord");
    parecord.args(["--raw", "--format=s16le", "--rate=48000", "--channels=1", "--latency-msec=20"]);
    parecord.env("PULSE_SERVER", format!("unix:{}", pulse.display())).env("XDG_RUNTIME_DIR", &dir);
    isolate(&mut parecord, &dir);
    let recorded = std::fs::File::create(dir.join("pulse.raw")).unwrap();
    parecord.stdout(recorded).stderr(std::fs::File::create(dir.join("parecord.log")).unwrap());
    let parecord = Running::spawn(parecord).unwrap();
    // The viewer drives; once asked for both recorders, it sends 3 s of 440 Hz.
    let outcome = runtime.block_on(async {
        let mut host = pw_quic::client::connect(addr, &std::fs::read(dir.join("mic.der")).unwrap(), pw_fec_rs::ReedSolomon::default)
            .await
            .map_err(|e| e.to_string())?;
        let mut viewer = Core::new(pw_codec_zstd::Zstd::new(1).unwrap());
        host.outgoing.send(viewer.hello("talking")).map_err(|e| e.to_string())?;
        let mut encoder = pw_codec_opus::Opus.encoder(48_000, 1).map_err(|e| e.to_string())?;
        let (mut asked, mut sent) = (Vec::new(), 0u32);
        let mut tick = tokio::time::interval(Duration::from_millis(10));
        // Given up on even while nothing comes from the host.
        let deadline = tokio::time::Instant::now() + GIVE_UP;
        while sent < 300 {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => break,
                msg = host.incoming.recv() => {
                    for effect in viewer.handle(msg.ok_or("the host went away")?).map_err(|e| e.to_string())? {
                        match effect {
                            Effect::Send(m) => host.outgoing.send(m).map_err(|e| e.to_string())?,
                            Effect::Microphone { apps, .. } => {
                                println!("microphone: asked for {apps:?}");
                                asked = apps;
                            }
                            _ => {}
                        }
                    }
                }
                _ = tick.tick(), if asked.len() == 2 => {
                    let pcm: Vec<f32> = (0..480).map(|i| 0.5 * (2.0 * std::f32::consts::PI * 440.0 * (sent * 480 + i) as f32 / 48_000.0).sin()).collect();
                    let mut packet = Vec::new();
                    encoder.encode(&pcm, &mut packet).map_err(|e| e.to_string())?;
                    if let Some(m) = viewer.microphone(bytes::Bytes::from(packet)) {
                        host.outgoing.send(m).map_err(|e| e.to_string())?;
                    }
                    sent += 1;
                }
            }
        }
        if asked.len() != 2 {
            return Err(format!("the viewer wasn't asked for both recorders: {asked:?}"));
        }
        Ok(())
    });
    std::thread::sleep(Duration::from_millis(300));
    drop(parecord);
    drop(_bridge);
    let outcome = outcome.and_then(|()| {
        for (file, what) in [("native.raw", "pw-record"), ("pulse.raw", "parecord")] {
            let (pitch, level, n) = raw_pitch_and_level(&dir.join(file));
            println!("microphone: {what} recorded {n} samples, {pitch:.0} Hz, level {level:.3}");
            if (pitch - 440.0).abs() > 440.0 * 0.03 || level < 0.2 {
                return Err(format!("{what} recorded {pitch:.0} Hz at level {level:.3} ({n} samples), not the viewer's 440 Hz"));
            }
        }
        Ok(())
    });
    finish(outcome, &dir, &["bridge-mic.log", "parecord.log"]);
}

#[test]
fn an_apps_keyboard_grab_reaches_the_desktop() {
    let (Some(bridge), Some(viewer)) = (binary("pw-bridge-wayland"), binary("pw-viewer")) else {
        return println!("coexisting: the bridge or the viewer isn't built: skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwk2");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let (running, desk_addr) = on_a_desktop(&runtime, &dir, &bridge, &viewer, "entry");
    // A VM client's window, say: it wants every key while it has them.
    let socket = dir.join("app.sock");
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let app_stop = stop.clone();
    let app = std::thread::spawn(move || {
        let mut conn = pw_libap::Connection::connect_to(&socket, "org.waymore.GrabTest").unwrap();
        let window = conn.create_window("Virtual machine", 64, 48).unwrap();
        conn.commit(window, 64, 48, 1.0, &vec![0x40; 64 * 48 * 4], &[], 0).unwrap();
        conn.inhibit_shortcuts(window, true).unwrap();
        while !app_stop.load(std::sync::atomic::Ordering::Relaxed) {
            let _ = conn.wait_event(Duration::from_millis(100));
        }
    });
    let mut grabs = false;
    let seen = runtime.block_on(watch(desk_addr, &dir.join("desk.der"), |viewer, _, _| {
        grabs = viewer.windows().any(|w| w.app_id == "org.waymore.GrabTest" && w.inhibit_shortcuts);
        grabs
    }));
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = app.join();
    let outcome = match seen {
        Err(e) => Err(e),
        Ok(_) if !grabs => Err("the app's keyboard grab didn't reach the desktop".into()),
        Ok(_) => Ok(()),
    };
    drop(running);
    finish(outcome, &dir, &["bridge-app.log", "bridge-desk.log", "viewer.log"]);
}

#[test]
fn an_apps_pointer_lock_reaches_the_desktop_and_relative_motion_comes_back() {
    let (Some(bridge), Some(viewer)) = (binary("pw-bridge-wayland"), binary("pw-viewer")) else {
        return println!("coexisting: the bridge or the viewer isn't built: skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwl");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let (running, desk_addr) = on_a_desktop(&runtime, &dir, &bridge, &viewer, "entry");
    // A game's window, say: it locks the pointer and looks around by relative motion.
    let socket = dir.join("app.sock");
    let (heard, hears) = std::sync::mpsc::channel();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let app_stop = stop.clone();
    let app = std::thread::spawn(move || {
        let mut conn = pw_libap::Connection::connect_to(&socket, "org.waymore.PointerTest").unwrap();
        let window = conn.create_window("Game", 64, 48).unwrap();
        conn.commit(window, 64, 48, 1.0, &vec![0x40; 64 * 48 * 4], &[], 0).unwrap();
        conn.constrain_pointer(window, pw_libap::ConstraintKind::Lock, None).unwrap();
        while !app_stop.load(std::sync::atomic::Ordering::Relaxed) {
            match conn.wait_event(Duration::from_millis(100)) {
                Some(pw_libap::Event::PointerConstraintChanged { active, .. }) => heard.send(format!("active {active}")).unwrap(),
                Some(pw_libap::Event::Input { event: InputEvent::PointerRelative { dx, dy }, .. }) => {
                    heard.send(format!("relative {dx} {dy}")).unwrap()
                }
                _ => {}
            }
        }
    });
    // The desktop's own viewer: it sees the lock on the viewer's window, says
    // the desktop locked it, and moves the pointer relatively.
    let (mut locked_on_desktop, mut active, mut relative) = (false, false, false);
    let seen = runtime.block_on(watch(desk_addr, &dir.join("desk.der"), |viewer, _, out| {
        let Some(w) = viewer.windows().find(|w| w.app_id == "org.waymore.PointerTest").map(|w| (w.id, w.constraint.0)) else {
            return false;
        };
        if w.1 == pw_proto::common::ConstraintKind::Lock {
            if !locked_on_desktop {
                locked_on_desktop = true;
                out.push(viewer.constraint_changed(w.0, true));
            }
            out.push(viewer.input(w.0, InputEvent::PointerRelative { dx: 5.0, dy: 3.0 }));
        }
        while let Ok(h) = hears.try_recv() {
            active |= h == "active true";
            relative |= h == "relative 5 3";
        }
        active && relative
    }));
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = app.join();
    let outcome = match seen {
        Err(e) => Err(e),
        Ok(_) if !locked_on_desktop => Err("the app's lock didn't reach the desktop".into()),
        Ok(_) if !active => Err("the app didn't hear its lock went active".into()),
        Ok(_) if !relative => Err("relative motion didn't come back to the app".into()),
        Ok(_) => Ok(()),
    };
    drop(running);
    finish(outcome, &dir, &["bridge-app.log", "bridge-desk.log", "viewer.log"]);
}

/// A notification shown: its id, app name, summary and body.
type ShownNotification = (u32, String, String, String);

/// A stand-in for the desktop's notification service (mako, dunst): it
/// records what it's asked to show and take down.
#[derive(Default, Clone)]
struct FakeNotifications {
    shown: std::sync::Arc<std::sync::Mutex<Vec<ShownNotification>>>,
    closed: std::sync::Arc<std::sync::Mutex<Vec<u32>>>,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl FakeNotifications {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: String,
        replaces_id: u32,
        _app_icon: String,
        summary: String,
        body: String,
        _actions: Vec<String>,
        _hints: std::collections::HashMap<String, zbus::zvariant::OwnedValue>,
        _expire_timeout: i32,
    ) -> u32 {
        let mut shown = self.shown.lock().unwrap();
        let id = if replaces_id != 0 { replaces_id } else { shown.len() as u32 + 1 };
        shown.push((id, app_name, summary, body));
        id
    }

    fn close_notification(&self, id: u32) {
        self.closed.lock().unwrap().push(id);
    }

    fn get_capabilities(&self) -> Vec<String> {
        vec!["actions".into(), "body".into()]
    }

    #[zbus(signal)]
    async fn action_invoked(emitter: &zbus::object_server::SignalEmitter<'_>, id: u32, action_key: &str) -> zbus::Result<()>;
}

/// Window status (draft 24): OSC 7501 reports for a native app's window
/// (as a terminal on libap passes its programs' on). Waiting on the user
/// while another program has the desktop's keys comes up as the viewer's own
/// notification and an urgent mark, taken down once the work goes on.
#[test]
fn a_window_waiting_on_the_user_is_told_on_the_desktop() {
    let (Some(bridge), Some(viewer)) = (binary("pw-bridge-wayland"), binary("pw-viewer")) else {
        return println!("coexisting: the bridge or the viewer isn't built: skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwst");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let Some(bus) = bus_for(&dir) else {
        return println!("coexisting: no dbus-daemon for a bus of the test's own: skipped");
    };
    let mut running = Vec::new();
    let fake = FakeNotifications::default();
    let service = runtime
        .block_on(async {
            zbus::connection::Builder::address(bus.as_str())?
                .name("org.freedesktop.Notifications")?
                .serve_at("/org/freedesktop/Notifications", fake.clone())?
                .build()
                .await
        })
        .expect("the stand-in notification service");
    let (desktop, desk_addr) = on_a_desktop_with(&runtime, &dir, &bridge, &viewer, "entry", &[], |_| {});
    running.extend(desktop);
    // A watcher on the stand-in desktop's host, attached before the wait
    // begins (attention is a one-off): it says when it sees the viewer's
    // window, then waits for attention to it, titled with the status.
    let (seen_window, marked) = (std::sync::atomic::AtomicBool::new(false), std::sync::atomic::AtomicBool::new(false));
    let outcome = std::thread::scope(|scope| {
        let watcher = scope.spawn(|| {
            let titled = |viewer: &Viewer, title: &str| viewer.windows().any(|w| w.title == title);
            runtime.block_on(watch(desk_addr, &dir.join("desk.der"), |viewer, seen, _| {
                if titled(viewer, "[Working 30%] Agent") {
                    seen_window.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                let urgent = seen.attention.iter().any(|&w| viewer.window(w).is_some_and(|w| w.title == "[Waiting for you] Agent"));
                marked.store(urgent, std::sync::atomic::Ordering::Relaxed);
                urgent
            }))
        });
        let result = (|| {
            let mut conn = pw_libap::Connection::connect_to(&dir.join("app.sock"), "org.waymore.Agent").map_err(|e| e.to_string())?;
            let window = conn.create_window("Agent", 64, 48).map_err(|e| e.to_string())?;
            conn.commit(window, 64, 48, 1.0, &vec![0x40; 64 * 48 * 4], &[], 0).map_err(|e| e.to_string())?;
            let report = |conn: &mut pw_libap::Connection, pairs: &str| {
                let record = pw_libap::status_report(pairs).ok_or_else(|| format!("{pairs} was ignored"))?;
                conn.set_window_status(window, &record).map_err(|e| e.to_string())
            };
            let wait = |conn: &mut pw_libap::Connection, what: &str, done: &dyn Fn() -> bool| {
                let started = Instant::now();
                while !done() {
                    if started.elapsed() > GIVE_UP {
                        return Err(format!("{what}: shown {:?}, closed {:?}", fake.shown.lock().unwrap(), fake.closed.lock().unwrap()));
                    }
                    let _ = conn.wait_event(Duration::from_millis(50));
                }
                Ok(())
            };
            // Working is shown (in the title, which the desktop sees), never told.
            report(&mut conn, "state=working:id=agent:app=claude:progress=30:msg=UmVhZGluZyBmaWxlcw")?;
            wait(&mut conn, "the desktop never showed the marked window", &|| seen_window.load(std::sync::atomic::Ordering::Relaxed))?;
            report(&mut conn, "state=blocked:id=agent:kind=permission:app=claude:msg=QWxsb3cgcnVubmluZyB0aGUgdGVzdHM/")?;
            wait(&mut conn, "the wait wasn't told", &|| !fake.shown.lock().unwrap().is_empty())?;
            let (id, app, summary, body) = fake.shown.lock().unwrap()[0].clone();
            if (app.as_str(), summary.as_str(), body.as_str())
                != ("org.waymore.Agent", "claude needs your permission", "Allow running the tests?")
            {
                return Err(format!("told as {app:?}: {summary:?} / {body:?}"));
            }
            // And marked urgent: the viewer's xdg-activation reaches the
            // stand-in's host, through its bridge, as attention to the window.
            wait(&mut conn, "the desktop wasn't asked for attention", &|| marked.load(std::sync::atomic::Ordering::Relaxed))?;
            // Answered (on another device, say): back to work, the alert comes down.
            report(&mut conn, "state=working:id=agent:app=claude:msg=UnVubmluZyB0ZXN0cw")?;
            wait(&mut conn, "the alert stayed up", &|| fake.closed.lock().unwrap().contains(&id))?;
            // Done: told again, once.
            report(&mut conn, "state=done:id=agent:app=claude:msg=NDIgdGVzdHMgcGFzc2Vk")?;
            wait(&mut conn, "the finish wasn't told", &|| fake.shown.lock().unwrap().len() >= 2)?;
            let (_, _, summary, body) = fake.shown.lock().unwrap()[1].clone();
            if (summary.as_str(), body.as_str()) != ("claude is done", "42 tests passed") {
                return Err(format!("the finish told as {summary:?} / {body:?}"));
            }
            Ok(())
        })();
        // The watcher ends once it saw the attention, or gives up.
        let watched = watcher.join().expect("the watcher");
        result.and(watched.map(|_| ()))
    });
    drop(service);
    drop(running);
    finish(outcome, &dir, &["viewer.log"]);
}

/// OSC 7501 from a program in a bridged terminal: foot runs the relay,
/// the relay a shell whose program asks a question. The relay sends the
/// report to the bridge, which sets foot's window's status; the viewer, on
/// the stand-in desktop, tells the user. A shell prompt takes it down.
#[test]
fn a_program_in_a_bridged_terminal_asks_and_the_desktop_is_told() {
    let (Some(bridge), Some(viewer), Some(relay)) = (binary("pw-bridge-wayland"), binary("pw-viewer"), binary("pw-status-relay")) else {
        return println!("coexisting: the bridge, the viewer or the relay isn't built: skipped");
    };
    let foot_here = Command::new("sh").args(["-c", "command -v foot"]).output().is_ok_and(|o| o.status.success());
    if !foot_here {
        return println!("coexisting: foot isn't installed: skipped");
    }
    let dir = private_dir("pwft");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let Some(bus) = bus_for(&dir) else {
        return println!("coexisting: no dbus-daemon for a bus of the test's own: skipped");
    };
    let fake = FakeNotifications::default();
    let service = runtime
        .block_on(async {
            zbus::connection::Builder::address(bus.as_str())?
                .name("org.freedesktop.Notifications")?
                .serve_at("/org/freedesktop/Notifications", fake.clone())?
                .build()
                .await
        })
        .expect("the stand-in notification service");
    // The program: asks, then waits for the go-ahead and prints a prompt.
    let go = dir.join("go");
    let program = format!(
        "printf '\\033]7501;state=blocked:kind=question:app=agent:msg=V2hpY2ggYnJhbmNoPw\\033\\\\'; while [ ! -e {go} ]; do sleep 0.05; done; printf '\\033]133;A\\007$ '; sleep 60",
        go = go.display()
    );
    let command: Vec<std::ffi::OsString> = vec![
        "foot".into(),
        format!("--config={}", root().join("testkit/golden/foot.ini").display()).into(),
        relay.into_os_string(),
        "--".into(),
        "sh".into(),
        "-c".into(),
        program.into(),
    ];
    let (running, _) = on_a_desktop_running(&runtime, &dir, &bridge, &viewer, &command, &[], |_| {});
    let outcome = (|| {
        let wait = |what: &str, done: &dyn Fn() -> bool| {
            let started = Instant::now();
            while !done() {
                if started.elapsed() > GIVE_UP {
                    return Err(format!("{what}: shown {:?}, closed {:?}", fake.shown.lock().unwrap(), fake.closed.lock().unwrap()));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(())
        };
        wait("the question wasn't told", &|| !fake.shown.lock().unwrap().is_empty())?;
        let (id, _, summary, body) = fake.shown.lock().unwrap()[0].clone();
        if (summary.as_str(), body.as_str()) != ("agent has a question", "Which branch?") {
            return Err(format!("told as {summary:?} / {body:?}"));
        }
        // A shell prompt: the question ends, and its notification comes down.
        std::fs::write(&go, b"").map_err(|e| e.to_string())?;
        wait("the prompt didn't take it down", &|| fake.closed.lock().unwrap().contains(&id))?;
        Ok(())
    })();
    drop(service);
    drop(running);
    finish(outcome, &dir, &["viewer.log", "bridge-app.log"]);
}

/// A file manager on the desktop's bus, for the forwarding test.
#[derive(Clone, Default)]
struct FakeFileManager {
    shown: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

#[zbus::interface(name = "org.freedesktop.FileManager1")]
impl FakeFileManager {
    fn show_items(&self, uris: Vec<String>, _startup_id: String) {
        self.shown.lock().unwrap().extend(uris);
    }
}

/// A bridged app's notification (the bridge's own bus): a GTK app calls
/// org.freedesktop.Notifications on the bus it was given, which is the
/// bridge's; the bridge sends it to the session as the app's, the viewer
/// shows it on the stand-in desktop, and a click comes back to the app as
/// ActionInvoked. Its call to a desktop service the bridge forwards reaches
/// the desktop's bus.
/// A stand-in desktop portal (only so the desktop has one: the bridge then
/// holds the portal's name on its bus and answers the portals it serves).
struct FakePortal;

#[zbus::interface(name = "org.freedesktop.portal.Settings")]
impl FakePortal {
    fn read_all(
        &self,
        _namespaces: Vec<String>,
    ) -> std::collections::HashMap<String, std::collections::HashMap<String, zbus::zvariant::OwnedValue>> {
        Default::default()
    }
}

#[test]
fn a_bridged_apps_notification_reaches_the_device_and_a_click_comes_back() {
    use pw_proto::common::Capability;
    let (Some(bridge), Some(viewer)) = (binary("pw-bridge-wayland"), binary("pw-viewer")) else {
        return println!("coexisting: the bridge or the viewer isn't built: skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwbn");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let Some(bus) = bus_for(&dir) else {
        return println!("coexisting: no dbus-daemon for a bus of the test's own: skipped");
    };
    let (fake, files) = (FakeNotifications::default(), FakeFileManager::default());
    let service = runtime
        .block_on(async {
            zbus::connection::Builder::address(bus.as_str())?
                .name("org.freedesktop.Notifications")?
                .name("org.freedesktop.FileManager1")?
                .name("org.freedesktop.portal.Desktop")?
                .serve_at("/org/freedesktop/Notifications", fake.clone())?
                .serve_at("/org/freedesktop/FileManager1", files.clone())?
                .serve_at("/org/freedesktop/portal/desktop", FakePortal)?
                .build()
                .await
        })
        .expect("the stand-in desktop services");
    let grants = [("org.waymore.NotifierTest", Capability::Notify)];
    let (running, _) = on_a_desktop_with(&runtime, &dir, &bridge, &viewer, "notifier", &grants, |_| {});
    let log = dir.join("bridge-app.log");
    let outcome = (|| {
        let wait = |what: &str, done: &dyn Fn() -> bool| {
            let started = Instant::now();
            while !done() {
                if started.elapsed() > GIVE_UP {
                    return Err(format!("{what}: shown {:?}", fake.shown.lock().unwrap()));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(())
        };
        let logged = |text: &str| std::fs::read_to_string(&log).unwrap_or_default().contains(text);
        wait("the bridged app's notification didn't reach the device", &|| !fake.shown.lock().unwrap().is_empty())?;
        let (id, app, summary, body) = fake.shown.lock().unwrap()[0].clone();
        if (app.as_str(), summary.as_str(), body.as_str()) != ("org.waymore.NotifierTest", "Backup done", "12 files") {
            return Err(format!("shown as {app:?}: {summary:?} / {body:?}"));
        }
        // The forwarded desktop service got the app's call.
        wait("the forwarded call didn't reach the desktop's file manager", &|| logged("file manager: ok"))?;
        if files.shown.lock().unwrap().as_slice() != ["file:///tmp/report.txt"] {
            return Err(format!("the file manager was asked {:?}", files.shown.lock().unwrap()));
        }
        // The user clicks it: the app hears, on its own bus.
        runtime
            .block_on(async {
                let iface = service.object_server().interface::<_, FakeNotifications>("/org/freedesktop/Notifications").await?;
                FakeNotifications::action_invoked(iface.signal_emitter(), id, "default").await
            })
            .map_err(|e| e.to_string())?;
        wait("the click didn't reach the app", &|| logged("action: 1 default"))?;
        // Once: the desktop's own signal isn't passed on as well (the
        // stand-in owns several forwarded names; each would pass it on).
        std::thread::sleep(Duration::from_millis(200));
        let clicks = std::fs::read_to_string(&log).unwrap_or_default().lines().filter(|l| l.trim() == "action: 1 default").count();
        if clicks != 1 {
            return Err(format!("the app heard the click {clicks} times"));
        }
        // Then GLib's GNotification, through the notification portal (the
        // bridge answers it while the desktop has a portal).
        let portal = || fake.shown.lock().unwrap().iter().find(|n| n.2 == "Upload done").cloned();
        wait("the portal notification didn't reach the device", &|| portal().is_some())?;
        let (id, app, _, body) = portal().expect("waited for");
        if (app.as_str(), body.as_str()) != ("org.waymore.NotifierTest", "3 files") {
            return Err(format!("the portal notification shown as {app:?}: {body:?}"));
        }
        runtime
            .block_on(async {
                let iface = service.object_server().interface::<_, FakeNotifications>("/org/freedesktop/Notifications").await?;
                FakeNotifications::action_invoked(iface.signal_emitter(), id, "default").await
            })
            .map_err(|e| e.to_string())?;
        wait("the click didn't reach the app as its default action", &|| logged("portal action: report"))?;
        Ok(())
    })();
    drop(service);
    drop(running);
    finish(outcome, &dir, &["viewer.log", "bridge-app.log"]);
}

#[test]
fn an_apps_notification_shows_on_the_desktop_and_a_click_reaches_it() {
    use pw_proto::common::Capability;
    let (Some(bridge), Some(viewer)) = (binary("pw-bridge-wayland"), binary("pw-viewer")) else {
        return println!("coexisting: the bridge or the viewer isn't built: skipped");
    };
    if !gtk4_python() {
        return println!("coexisting: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwn");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    // The test's own bus (as for everything it runs): the stand-in serves on it.
    let Some(bus) = bus_for(&dir) else {
        return println!("coexisting: no dbus-daemon for a bus of the test's own: skipped");
    };
    let mut running = Vec::new();
    let fake = FakeNotifications::default();
    let service = runtime
        .block_on(async {
            zbus::connection::Builder::address(bus.as_str())?
                .name("org.freedesktop.Notifications")?
                .serve_at("/org/freedesktop/Notifications", fake.clone())?
                .build()
                .await
        })
        .expect("the stand-in notification service");
    let grants = [("org.waymore.Notifier", Capability::Notify)];
    let (desktop, _) = on_a_desktop_with(&runtime, &dir, &bridge, &viewer, "entry", &grants, |_| {});
    running.extend(desktop);
    let outcome = (|| {
        let mut conn = pw_libap::Connection::connect_to(&dir.join("app.sock"), "org.waymore.Notifier").map_err(|e| e.to_string())?;
        // Shown on the desktop, as the app's.
        conn.notify(1, "Build done", "42 tests passed", 1).map_err(|e| e.to_string())?;
        let started = Instant::now();
        let id = loop {
            if let Some((id, app, summary, body)) = fake.shown.lock().unwrap().first().cloned() {
                if (app.as_str(), summary.as_str(), body.as_str()) != ("org.waymore.Notifier", "Build done", "42 tests passed") {
                    return Err(format!("shown as {app:?}: {summary:?} / {body:?}"));
                }
                break id;
            }
            if started.elapsed() > GIVE_UP {
                return Err("the notification didn't reach the desktop's service".into());
            }
            let _ = conn.wait_event(Duration::from_millis(50));
        };
        // The user clicks it: the app hears.
        runtime
            .block_on(async {
                let iface = service.object_server().interface::<_, FakeNotifications>("/org/freedesktop/Notifications").await?;
                FakeNotifications::action_invoked(iface.signal_emitter(), id, "default").await
            })
            .map_err(|e| e.to_string())?;
        let started = Instant::now();
        loop {
            match conn.wait_event(Duration::from_millis(100)) {
                Some(pw_libap::Event::NotificationClosed { id: 1, activated: true, .. }) => break,
                Some(pw_libap::Event::NotificationClosed { id, activated, reason, .. }) => {
                    return Err(format!("closed otherwise: {id} {activated} {reason:?}"));
                }
                _ if started.elapsed() > GIVE_UP => return Err("the click didn't reach the app".into()),
                _ => {}
            }
        }
        // The app takes another down: so does the desktop.
        conn.notify(2, "Downloading", "", 0).map_err(|e| e.to_string())?;
        let started = Instant::now();
        while fake.shown.lock().unwrap().len() < 2 && started.elapsed() < GIVE_UP {
            let _ = conn.wait_event(Duration::from_millis(50));
        }
        let second = fake.shown.lock().unwrap().get(1).map(|s| s.0).ok_or("the second didn't show")?;
        conn.close_notification(2).map_err(|e| e.to_string())?;
        let started = Instant::now();
        while !fake.closed.lock().unwrap().contains(&second) {
            if started.elapsed() > GIVE_UP {
                return Err("closing it didn't take it off the desktop".into());
            }
            let _ = conn.wait_event(Duration::from_millis(50));
        }
        Ok(())
    })();
    drop(service);
    drop(running);
    finish(outcome, &dir, &["viewer.log"]);
}

/// A stand-in desktop portal's settings: what the desktop itself says.
#[derive(Clone, Default)]
struct DesktopSettings {
    values: std::sync::Arc<std::sync::Mutex<SettingsMap>>,
}

type SettingsMap = std::collections::HashMap<String, std::collections::HashMap<String, zbus::zvariant::OwnedValue>>;

#[zbus::interface(name = "org.freedesktop.portal.Settings")]
impl DesktopSettings {
    fn read_all(&self, namespaces: Vec<String>) -> SettingsMap {
        let values = self.values.lock().unwrap();
        values
            .iter()
            .filter(|(n, _)| {
                namespaces.is_empty() || namespaces.iter().any(|w| w.strip_suffix('*').map_or(*w == **n, |p| n.starts_with(p)))
            })
            .map(|(n, keys)| (n.clone(), keys.iter().map(|(k, v)| (k.clone(), v.try_clone().unwrap())).collect()))
            .collect()
    }

    fn read_one(&self, namespace: String, key: String) -> zbus::fdo::Result<zbus::zvariant::OwnedValue> {
        let values = self.values.lock().unwrap();
        let value =
            values.get(&namespace).and_then(|keys| keys.get(&key)).ok_or_else(|| zbus::fdo::Error::Failed("no such setting".into()))?;
        Ok(value.try_clone().unwrap())
    }

    #[zbus(signal)]
    async fn setting_changed(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        namespace: &str,
        key: &str,
        value: zbus::zvariant::Value<'_>,
    ) -> zbus::Result<()>;
}

/// The session's theme through the settings portal (draft 27): a bridged
/// app asks the bridge's bus, and gets the theme where it says something
/// and the desktop's own settings elsewhere, laid together in ReadAll; it
/// hears SettingChanged when the desktop's theme switcher (an app granted
/// the theme capability) changes it, and when the desktop changes what the
/// theme doesn't say, but not what it does; and the desktop's values come
/// back when the theme stops saying them.
#[test]
fn bridged_apps_read_the_sessions_theme_through_the_settings_portal() {
    use pw_proto::common::{Capability, ColorScheme, Setting, SettingValue, Theme, ThemeColors};
    use zbus::zvariant::{OwnedValue, Value};
    let Some(bridge) = binary("pw-bridge-wayland") else {
        return println!("coexisting: the bridge isn't built: skipped");
    };
    let dir = private_dir("pwbs");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let Some(bus) = bus_for(&dir) else {
        return println!("coexisting: no dbus-daemon for a bus of the test's own: skipped");
    };
    const APPEARANCE: &str = "org.freedesktop.appearance";
    const DESK: &str = "org.example.desktop";
    let owned = |v: Value<'_>| OwnedValue::try_from(v).unwrap();
    let desktop = DesktopSettings::default();
    {
        let mut values = desktop.values.lock().unwrap();
        values.insert(APPEARANCE.into(), [("color-scheme".into(), owned(2u32.into())), ("contrast".into(), owned(0u32.into()))].into());
        values.insert(DESK.into(), [("wallpaper".into(), owned("desk.png".into())), ("clock".into(), owned("24h".into()))].into());
    }
    let service = runtime
        .block_on(async {
            zbus::connection::Builder::address(bus.as_str())?
                .name("org.freedesktop.portal.Desktop")?
                .serve_at("/org/freedesktop/portal/desktop", desktop.clone())?
                .build()
                .await
        })
        .expect("the stand-in desktop portal");
    let switcher_id = "org.waymore.ThemeSwitcher";
    host_granting(&runtime, &dir, "settings", false, &[(switcher_id, Capability::Theme)]);
    // The bridge runs a shell that says which bus its apps get.
    let said = dir.join("bus-address");
    let shell = format!("echo \"$DBUS_SESSION_BUS_ADDRESS\" > {}; exec sleep 60", said.display());
    let running = bridged_command(&bridge, &dir, "settings", &["sh".into(), "-c".into(), shell.into()]);
    let outcome = runtime.block_on(async {
        let started = Instant::now();
        let address = loop {
            match std::fs::read_to_string(&said) {
                Ok(a) if a.ends_with('\n') => break a.trim().to_string(),
                _ if started.elapsed() > GIVE_UP => return Err("the bridge never ran its app".to_string()),
                _ => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        };
        let app = zbus::connection::Builder::address(address.as_str()).map_err(|e| e.to_string())?.build().await.map_err(|e| e.to_string())?;
        let call = |method: &'static str, args: (String, String)| {
            let app = app.clone();
            async move {
                // Answered in time (a call the bridge lost would wait forever).
                let call = app.call_method(Some("org.freedesktop.portal.Desktop"), "/org/freedesktop/portal/desktop", Some("org.freedesktop.portal.Settings"), method, &args);
                let reply = tokio::time::timeout(Duration::from_secs(10), call)
                    .await
                    .map_err(|_| format!("{method} unanswered"))?
                    .map_err(|e| e.to_string())?;
                reply.body().deserialize::<OwnedValue>().map_err(|e| e.to_string())
            }
        };
        let read = |ns: &str, key: &str| call("ReadOne", (ns.to_string(), key.to_string()));
        let read_all = |namespaces: Vec<&'static str>| {
            let app = app.clone();
            async move {
                let args = (namespaces,);
                let call = app.call_method(
                    Some("org.freedesktop.portal.Desktop"),
                    "/org/freedesktop/portal/desktop",
                    Some("org.freedesktop.portal.Settings"),
                    "ReadAll",
                    &args,
                );
                let reply = tokio::time::timeout(Duration::from_secs(10), call)
                    .await
                    .map_err(|_| "ReadAll unanswered".to_string())?
                    .map_err(|e| e.to_string())?;
                reply.body().deserialize::<SettingsMap>().map_err(|e| e.to_string())
            }
        };
        // Before any theme: the desktop's (once the bridge holds the portal's name).
        let started = Instant::now();
        loop {
            match read(APPEARANCE, "color-scheme").await {
                Ok(v) if u32::try_from(&v) == Ok(2) => break,
                _ if started.elapsed() > GIVE_UP => return Err("the desktop's colour scheme never read through the bridge".into()),
                _ => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface("org.freedesktop.portal.Settings")
            .and_then(|r| r.member("SettingChanged"))
            .map_err(|e| e.to_string())?
            .build();
        let mut changed = zbus::MessageStream::for_match_rule(rule, &app, Some(64)).await.map_err(|e| e.to_string())?;
        let mut next_change = async || -> Result<(String, String, OwnedValue), String> {
            let msg = tokio::time::timeout(Duration::from_secs(5), futures_util::StreamExt::next(&mut changed))
                .await
                .map_err(|_| "no SettingChanged".to_string())?
                .ok_or("the bus went")?
                .map_err(|e| e.to_string())?;
            msg.body().deserialize::<(String, String, OwnedValue)>().map_err(|e| e.to_string())
        };
        // The desktop's theme switcher sets the theme.
        let socket = dir.join("settings.sock");
        let mut switcher = pw_libap::Connection::connect_to(&socket, switcher_id).map_err(|e| e.to_string())?;
        let setting = |namespace: &str, key: &str, value| Setting { namespace: namespace.into(), key: key.into(), value: Some(value) };
        let theme = Theme {
            color_scheme: ColorScheme::Dark as i32,
            colors: Some(ThemeColors { accent: 0x3366ffff, ..Default::default() }),
            settings: vec![
                setting(DESK, "wallpaper", SettingValue::Text("ours.png".into())),
                setting("org.omarchy.theme", "gaps", SettingValue::Integer(10)),
            ],
            ..Default::default()
        };
        switcher.set_theme(theme).map_err(|e| e.to_string())?;
        let mut heard = Vec::new();
        while heard.len() < 4 {
            let (ns, key, value) = next_change().await.map_err(|e| format!("{e} (heard {heard:?})"))?;
            heard.push((ns, key, format!("{value:?}")));
        }
        for (ns, key) in [(APPEARANCE, "color-scheme"), (APPEARANCE, "accent-color"), (DESK, "wallpaper"), ("org.omarchy.theme", "gaps")] {
            if !heard.iter().any(|(n, k, _)| n == ns && k == key) {
                return Err(format!("no SettingChanged for {ns} {key}: {heard:?}"));
            }
        }
        // Read back: the theme's where it speaks, the desktop's elsewhere.
        let checks = [
            (u32::try_from(&read(APPEARANCE, "color-scheme").await?) == Ok(1), "the colour scheme is the theme's"),
            (u32::try_from(&read(APPEARANCE, "contrast").await?) == Ok(0), "the contrast the desktop's"),
            (<&str>::try_from(&read(DESK, "wallpaper").await?) == Ok("ours.png"), "the wallpaper the theme's"),
            (<&str>::try_from(&read(DESK, "clock").await?) == Ok("24h"), "the clock the desktop's"),
            (i32::try_from(&read("org.omarchy.theme", "gaps").await?) == Ok(10), "gaps are the theme's own"),
            (
                matches!(Value::from(call("Read", (APPEARANCE.into(), "color-scheme".into())).await?), Value::Value(v) if *v == Value::U32(1)),
                "Read wraps it once more",
            ),
        ];
        if let Some((_, what)) = checks.iter().find(|(ok, _)| !ok) {
            return Err(format!("read back: {what}"));
        }
        let all = read_all(vec![]).await?;
        let get = |ns: &str, key: &str| all.get(ns).and_then(|k| k.get(key)).map(|v| format!("{v:?}"));
        if get(APPEARANCE, "contrast").is_none() || get(DESK, "clock").is_none() {
            return Err(format!("ReadAll lost the desktop's: {all:?}"));
        }
        if get(DESK, "wallpaper") != Some(format!("{:?}", owned("ours.png".into()))) || get("org.omarchy.theme", "gaps").is_none() {
            return Err(format!("ReadAll lacks the theme's: {all:?}"));
        }
        if get(APPEARANCE, "accent-color") != Some(format!("{:?}", owned((0.2f64, 0.4f64, 1.0f64).into()))) {
            return Err(format!("the accent colour: {all:?}"));
        }
        let some = read_all(vec!["org.omarchy.*"]).await?;
        if some.keys().collect::<Vec<_>>() != ["org.omarchy.theme"] {
            return Err(format!("ReadAll of org.omarchy.*: {some:?}"));
        }
        // The desktop changes what the theme says (not passed on), then what it doesn't.
        let iface = service.object_server().interface::<_, DesktopSettings>("/org/freedesktop/portal/desktop").await.map_err(|e| e.to_string())?;
        DesktopSettings::setting_changed(iface.signal_emitter(), APPEARANCE, "color-scheme", 2u32.into()).await.map_err(|e| e.to_string())?;
        desktop.values.lock().unwrap().get_mut(DESK).unwrap().insert("clock".into(), owned("12h".into()));
        DesktopSettings::setting_changed(iface.signal_emitter(), DESK, "clock", "12h".into()).await.map_err(|e| e.to_string())?;
        let (ns, key, _) = next_change().await?;
        if (ns.as_str(), key.as_str()) != (DESK, "clock") {
            return Err(format!("the desktop's change to what the theme says was passed on: {ns} {key}"));
        }
        // The theme says nothing again: the desktop's values come back.
        switcher.set_theme(Theme::default()).map_err(|e| e.to_string())?;
        let mut back = Vec::new();
        while back.len() < 2 {
            let (ns, key, value) = next_change().await.map_err(|e| format!("{e} (heard {back:?})"))?;
            back.push((ns, key, value));
        }
        let scheme = back.iter().find(|(n, k, _)| n == APPEARANCE && k == "color-scheme").map(|(_, _, v)| u32::try_from(v));
        let wallpaper = back.iter().find(|(n, k, _)| n == DESK && k == "wallpaper").map(|(_, _, v)| <&str>::try_from(v).map(str::to_string));
        if scheme != Some(Ok(2)) || wallpaper != Some(Ok("desk.png".into())) {
            return Err(format!("the desktop's values didn't come back: {back:?}"));
        }
        if u32::try_from(&read(APPEARANCE, "color-scheme").await?) != Ok(2) {
            return Err("the colour scheme isn't the desktop's again".into());
        }
        Ok(())
    });
    drop(running);
    drop(service);
    finish(outcome, &dir, &["bridge-settings.log"]);
}

/// On an X display set to German (Xvfb, its XKB names German's), the viewer on
/// winit tells the session the display's keyboard layout as a table
/// (decision 23): an app hears German's Z where US has Y, and AltGr+Q's @.
#[test]
fn on_x11_the_displays_keyboard_layout_reaches_apps() {
    let Some(viewer) = binary("pw-viewer") else { return println!("coexisting: the viewer isn't built: skipped") };
    let have = |p: &str| Command::new(p).arg("-help").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok();
    if !have("Xvfb") {
        return println!("coexisting: Xvfb isn't installed: skipped");
    }
    let dir = private_dir("pwxkb");
    let outcome = (|| -> Result<(), String> {
        // A display of its own, by a number no server holds: never Xvfb's
        // own choice (`-displayfd` alone), which took :0 from a desktop's
        // Xwayland that keeps no lock Xvfb honours and no abstract socket,
        // unlinking its socket file. Xvfb writes the number when ready.
        let number = free_display().ok_or("no free X display number")?;
        let mut xvfb = Command::new("Xvfb");
        xvfb.arg(format!(":{number}"))
            .args(["-displayfd", "1", "-noreset", "-nolisten", "tcp", "-screen", "0", "640x480x24"])
            .stdout(Stdio::piped());
        let mut x = Running::spawn(xvfb).map_err(|e| e.to_string())?;
        let mut ready = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(x.stdout().ok_or("no stdout")?), &mut ready).map_err(|e| e.to_string())?;
        if ready.trim() != number.to_string() {
            return Err(format!("Xvfb said display {ready:?}, not {number}"));
        }
        let display = format!(":{number}");
        // German's XKB names on the root window, as setxkbmap writes them on
        // Xorg (Xvfb, a user's process, loads no keymap setxkbmap asks for,
        // and so writes no names).
        {
            use x11rb::{
                connection::Connection as _,
                protocol::xproto::{AtomEnum, ConnectionExt as _, PropMode},
                wrapper::ConnectionExt as _,
            };
            let c = x11_connect(&display, None)?;
            let root = c.setup().roots[0].root;
            let atom = c.intern_atom(false, b"_XKB_RULES_NAMES").map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?.atom;
            c.change_property8(PropMode::REPLACE, root, atom, AtomEnum::STRING, b"evdev\0pc105\0de\0\0\0").map_err(|e| e.to_string())?;
            c.sync().map_err(|e| e.to_string())?;
        }
        let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let addr = host(&runtime, &dir, "xkb");
        let (heard, hear) = std::sync::mpsc::channel();
        let socket = dir.join("xkb.sock");
        std::thread::spawn(move || {
            let mut conn = pw_libap::Connection::connect_to(&socket, "org.waymore.XkbTest").unwrap();
            let window = conn.create_window("Layout", 64, 64).unwrap();
            conn.commit(window, 64, 64, 1.0, &[0x80; 64 * 64 * 4], &[], 0).unwrap();
            loop {
                match conn.wait_event(Duration::from_millis(100)) {
                    Some(pw_libap::Event::KeyboardLayout(layout)) => {
                        let _ = heard.send(layout);
                    }
                    Some(pw_libap::Event::Disconnected) => return,
                    _ => {}
                }
            }
        });
        let mut cmd = Command::new(&viewer);
        cmd.env("DISPLAY", &display).env("PW_VIEWER_BACKEND", "winit").env("XDG_CONFIG_HOME", &dir).env("RUST_LOG", "debug");
        cmd.arg("--connect").arg(addr.to_string()).arg("--cert").arg(dir.join("xkb.der"));
        cmd.args(["--audio", "off", "--no-notifications"]);
        let _viewer = spawn(cmd, &dir.join("viewer.log"));
        let layout = hear.recv_timeout(GIVE_UP).map_err(|_| "no layout reached the app".to_string())?;
        let levels = |code: &str| layout.keys.iter().find(|k| k.code == code).map(|k| k.levels.clone()).unwrap_or_default();
        if levels("KeyY")[..2] != ["z", "Z"] || levels("KeyQ").get(2).map(String::as_str) != Some("@") {
            return Err(format!("not German's: Y {:?}, Q {:?}", levels("KeyY"), levels("KeyQ")));
        }
        drop(runtime);
        Ok(())
    })();
    finish(outcome, &dir, &["viewer.log"]);
}

/// An X display number no server holds: no lock file and no socket, in
/// the filesystem or abstract, by that name; from 90, well past desktops'.
fn free_display() -> Option<u32> {
    let sockets = std::fs::read_to_string("/proc/net/unix").ok()?;
    (90..130).find(|n| {
        let socket = format!("/tmp/.X11-unix/X{n}");
        !Path::new(&format!("/tmp/.X{n}-lock")).exists()
            && !Path::new(&socket).exists()
            && !sockets.lines().any(|l| l.split_whitespace().last().is_some_and(|p| p.trim_start_matches('@') == socket))
    })
}
