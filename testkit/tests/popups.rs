//! Popups and dialogs as windows of their own (Stage 2, coexisting). A GTK 4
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
//! Needs the bridge and the viewer built (`cargo build -p pw-bridge-wayland
//! -p pw-viewer-linux`) and GTK 4's Python bindings; without them each test
//! says so and passes.

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use pw_proto::{
    common::{Rect, WindowRole},
    vp::{ViewerMessage, WindowId},
};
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
fn private_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("{name}{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Runs `cmd`, its output to `log`.
fn spawn(mut cmd: Command, log: &Path) -> Running {
    let log = std::fs::File::create(log).unwrap();
    Running(cmd.stdout(log.try_clone().unwrap()).stderr(log).spawn().unwrap())
}

/// A host, wired as in host/src/main.rs: its app socket and certificate in
/// `dir` under `name`; returns its viewer address.
fn host(runtime: &tokio::runtime::Runtime, dir: &Path, name: &str) -> SocketAddr {
    let (socket, cert) = (dir.join(format!("{name}.sock")), dir.join(format!("{name}.der")));
    runtime.block_on(async {
        let (sink, events) = pw_session_shell::channel();
        let (apps, accept_apps) = pw_ap_socket::bind(&socket, sink.clone()).unwrap();
        let options = pw_quic::server::ServerOptions { new_coder: pw_fec_rs::ReedSolomon::default, sender: Default::default() };
        let viewers = pw_quic::server::listen("127.0.0.1:0".parse().unwrap(), &cert, sink, options).unwrap();
        tokio::spawn(accept_apps);
        tokio::spawn(viewers.accept);
        let session = pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory());
        tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
        viewers.local_addr
    })
}

/// The bridge running the GTK app, connected to the host `name` in `dir`.
fn bridged_app(bridge: &Path, dir: &Path, name: &str) -> Running {
    let mut cmd = Command::new(bridge);
    cmd.arg("--socket").arg(dir.join(format!("{name}.sock"))).arg("--").arg("python3").arg(root().join("testkit/apps/popups.py"));
    cmd.envs([("GTK_THEME", "Adwaita"), ("GSETTINGS_BACKEND", "memory"), ("RUST_LOG", "debug")]).env("XDG_RUNTIME_DIR", dir);
    spawn(cmd, &dir.join(format!("bridge-{name}.log")))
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
}

/// Watches the host at `addr` with a viewer core until `step` says it's
/// done (or time runs out); `step` may send messages as the viewer.
async fn watch(
    addr: SocketAddr,
    cert: &Path,
    mut step: impl FnMut(&Viewer, &Seen, &mut Vec<ViewerMessage>) -> bool,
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
                    Effect::Repositioned(id) if seen.popup.is_some_and(|p| p.0 == id) => {
                        println!("popups: popup {id} has new rules: {:?}", viewer.window(id).and_then(|w| w.positioner));
                        seen.repositioned = true;
                    }
                    _ => {}
                }
            }
        }
        let done = step(&viewer, &seen, &mut out);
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
    if !seen.repositioned {
        return Err("the popup's new rules didn't arrive".into());
    }
    if !seen.popup_closed {
        return Err("dismissing the popup didn't close it".into());
    }
    Ok(())
}

fn finish(outcome: Result<(), String>, dir: &Path, logs: &[&str]) {
    let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap_or_default();
    if let Err(e) = outcome {
        let logs: String = logs.iter().map(|l| format!("\n--- {l} ---\n{}", read(l))).collect();
        panic!("{e}{logs}");
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn popups_and_dialogs_are_windows_of_their_parent() {
    let Some(bridge) = binary("pw-bridge-wayland") else {
        return println!("popups: the bridge isn't built (cargo build -p pw-bridge-wayland): skipped");
    };
    if !gtk4_python() {
        return println!("popups: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwp");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = host(&runtime, &dir, "app");
    let _bridge = bridged_app(&bridge, &dir, "app");
    let mut placed = false;
    let outcome = runtime
        .block_on(watch(addr, &dir.join("app.der"), |viewer, seen, out| {
            // Once the popup has a picture: say where it went (3 px right of
            // where its rules ask), then dismiss it.
            if let Some(id) = popup_shown(viewer, seen).filter(|_| !placed) {
                let p = viewer.window(id).and_then(|w| w.positioner).unwrap_or_default();
                out.push(viewer.popup_placed(id, Rect { x: 3.0, y: 0.0, width: p.width, height: p.height }));
                out.push(viewer.close(id));
                placed = true;
            }
            seen.popup_closed && seen.dialog.is_some()
        }))
        .and_then(|seen| check_family(&seen));
    // The placement reached the app as xdg_popup.configure.
    let log = std::fs::read_to_string(dir.join("bridge-app.log")).unwrap_or_default();
    let outcome = outcome.and_then(|()| if log.contains("popup placed") { Ok(()) } else { Err("no placement reached the bridge".into()) });
    finish(outcome, &dir, &["bridge-app.log"]);
}

#[test]
fn the_viewer_shows_them_as_the_desktops_own_popups_and_dialogs() {
    let (Some(bridge), Some(viewer)) = (binary("pw-bridge-wayland"), binary("pw-viewer")) else {
        return println!("popups: the bridge or viewer isn't built (cargo build -p pw-bridge-wayland -p pw-viewer-linux): skipped");
    };
    if !gtk4_python() {
        return println!("popups: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = private_dir("pwd");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    // The session with the app, and the stand-in desktop with its own host.
    let app_addr = host(&runtime, &dir, "app");
    let desk_addr = host(&runtime, &dir, "desk");
    let _app = bridged_app(&bridge, &dir, "app");
    let mut desk = Command::new(&bridge);
    desk.arg("--socket").arg(dir.join("desk.sock")).args(["--wayland-socket", "desk-0"]).env("XDG_RUNTIME_DIR", &dir);
    let _desk = spawn(desk, &dir.join("bridge-desk.log"));
    let started = Instant::now();
    while !dir.join("desk-0").exists() && started.elapsed() < GIVE_UP {
        std::thread::sleep(Duration::from_millis(20));
    }
    // The reference viewer, on the stand-in desktop.
    let mut cmd = Command::new(&viewer);
    cmd.arg("--connect").arg(app_addr.to_string()).arg("--cert").arg(dir.join("app.der")).args(["--audio", "off"]);
    cmd.env("WAYLAND_DISPLAY", "desk-0").env("XDG_RUNTIME_DIR", &dir).env("RUST_LOG", "debug").env_remove("PW_VIEWER_BACKEND");
    let _viewer = spawn(cmd, &dir.join("viewer.log"));

    let mut dismissed = false;
    let outcome = runtime
        .block_on(watch(desk_addr, &dir.join("desk.der"), |viewer, seen, out| {
            // The desktop dismisses the shown popup (as a click outside would).
            if let Some(id) = popup_shown(viewer, seen).filter(|_| !dismissed) {
                out.push(viewer.close(id));
                dismissed = true;
            }
            seen.popup_closed && seen.dialog.is_some()
        }))
        .and_then(|seen| {
            check_family(&seen)?;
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
