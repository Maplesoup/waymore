//! Runs an app in the session host instead of the desktop's compositor
//! (migration step 1, "coexist"): the app survives the compositor and the
//! viewer, and can be reached from other machines, while the local window
//! manager still tiles it and applies its rules.
//!
//!     hostrun foot
//!     hostrun -- chromium --ozone-platform=wayland
//!
//! Starts what isn't running yet, each in the background with its log in
//! `$XDG_RUNTIME_DIR/post-wayland/`: the host (if its app socket doesn't
//! answer), the Wayland bridge on a fixed socket (`waymore-0`, if nothing
//! listens there) and a viewer (if none holds the viewer lock). Then it
//! becomes the app, with `WAYLAND_DISPLAY` pointing at the bridge. The
//! programs are looked for beside hostrun, then on `PATH`.
//!
//! With `--x11-desktop`, a whole X11 desktop (Xfce, MATE, i3) or an X11-only
//! app runs as one host window instead: hostrun starts a rootful Xwayland on
//! the bridge (one window holding an X screen) on a free display, and the
//! command runs on that display:
//!
//!     hostrun --x11-desktop -- startxfce4

use std::{
    ffi::OsString,
    fs::{File, OpenOptions},
    os::unix::{net::UnixStream, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use clap::Parser;

#[derive(Parser)]
#[command(name = "hostrun", about = "Run an app in the session host")]
struct Args {
    /// The bridge's Wayland socket, a name in $XDG_RUNTIME_DIR.
    #[arg(long, default_value = "waymore-0")]
    wayland_socket: String,
    /// Output scale and XKB layout for a bridge this starts (match the desktop).
    #[arg(long)]
    scale: Option<f64>,
    #[arg(long)]
    kb_layout: Option<String>,
    /// Don't start a viewer (another machine attaches, or you run one yourself).
    #[arg(long)]
    no_viewer: bool,
    /// Run the command on an X screen of its own in one host window (a
    /// rootful Xwayland on the bridge): for X11 desktops and X11-only apps.
    #[arg(long)]
    x11_desktop: bool,
    /// The X screen's size, in pixels.
    #[arg(long, default_value = "1920x1080", requires = "x11_desktop")]
    x11_size: String,
    /// The app and its arguments.
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<OsString>,
}

/// How long a started host or bridge has to come up.
const READY: Duration = Duration::from_secs(10);

fn main() -> Result<()> {
    let args = Args::parse();
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR isn't set")?);
    let state = runtime.join("post-wayland");
    std::fs::create_dir_all(&state).with_context(|| format!("making {}", state.display()))?;

    let host_socket = std::env::var_os("POST_WAYLAND_SOCKET").map_or_else(|| state.join("host.sock"), PathBuf::from);
    if !answers(&host_socket) {
        start("pw-host", &[], &state)?;
        wait_for(&host_socket, "the host")?;
    }
    let wayland = runtime.join(&args.wayland_socket);
    let started_bridge = !answers(&wayland);
    if started_bridge {
        let mut bridge: Vec<OsString> = vec!["--wayland-socket".into(), args.wayland_socket.clone().into()];
        if let Some(scale) = args.scale {
            bridge.extend(["--scale".into(), scale.to_string().into()]);
        }
        if let Some(layout) = &args.kb_layout {
            bridge.extend(["--kb-layout".into(), layout.into()]);
        }
        start("pw-bridge-wayland", &bridge, &state)?;
        wait_for(&wayland, "the Wayland bridge")?;
    }
    if !args.no_viewer && !viewer_running(&state.join("viewer.lock")) {
        start("pw-viewer", &[], &state)?;
    }

    let (program, rest) = args.command.split_first().context("no command")?;
    if args.x11_desktop {
        let display = free_display(Path::new("/tmp/.X11-unix"), Path::new("/tmp")).context("no free X display")?;
        let xwayland = [format!(":{display}"), "-geometry".into(), args.x11_size.clone(), "-noreset".into()].map(OsString::from);
        start_with("Xwayland", &xwayland, &state, &[("WAYLAND_DISPLAY", args.wayland_socket.as_str())])?;
        wait_for(&Path::new("/tmp/.X11-unix").join(format!("X{display}")), "Xwayland")?;
        // Inside the X desktop, apps use X (and its window manager).
        let error = Command::new(program).args(rest).env("DISPLAY", format!(":{display}")).env_remove("WAYLAND_DISPLAY").exec();
        bail!("running {}: {error}", program.to_string_lossy());
    }
    // X11 apps go to the bridge's Xwayland; without one they'd bypass the
    // host, so without DISPLAY they fail visibly instead.
    let mut app = Command::new(program);
    app.args(rest).env("WAYLAND_DISPLAY", &args.wayland_socket);
    match bridge_x11_display(&runtime.join(format!("{}.x11", args.wayland_socket)), started_bridge) {
        Some(display) => app.env("DISPLAY", display),
        None => app.env_remove("DISPLAY"),
    };
    let error = app.exec();
    bail!("running {}: {error}", program.to_string_lossy())
}

/// The bridge's X11 display (`:N`), which it writes beside its Wayland
/// socket once its Xwayland is up (waiting a little for a bridge just started).
fn bridge_x11_display(file: &Path, wait: bool) -> Option<String> {
    let start = Instant::now();
    loop {
        if let Some(display) = std::fs::read_to_string(file).ok().map(|d| d.trim().to_string()).filter(|d| d.starts_with(':')) {
            return Some(display);
        }
        if !wait || start.elapsed() > Duration::from_secs(3) {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Something accepts connections on this Unix socket.
fn answers(socket: &Path) -> bool {
    UnixStream::connect(socket).is_ok()
}

fn wait_for(socket: &Path, what: &str) -> Result<()> {
    let start = Instant::now();
    while !answers(socket) {
        if start.elapsed() > READY {
            bail!("{what} didn't come up on {} (see its log beside it)", socket.display());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// Viewers hold the lock shared while they run; if it can be taken
/// exclusively, none does.
fn viewer_running(lock: &Path) -> bool {
    let Ok(file) = OpenOptions::new().create(true).truncate(false).write(true).open(lock) else { return false };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(_) => true,
    }
}

/// The first X display from 10 with neither a socket in `sockets` nor a
/// lock file in `locks` (`/tmp/.X<n>-lock`).
fn free_display(sockets: &Path, locks: &Path) -> Option<u32> {
    (10..1000).find(|n| !sockets.join(format!("X{n}")).exists() && !locks.join(format!(".X{n}-lock")).exists())
}

/// Starts `name` in the background, in its own process group (so the
/// terminal's Ctrl-C doesn't reach it), logging to `<state>/<name>.log`.
fn start(name: &str, args: &[OsString], state: &Path) -> Result<()> {
    start_with(name, args, state, &[])
}

/// As [`start`], with these variables set.
fn start_with(name: &str, args: &[OsString], state: &Path, env: &[(&str, &str)]) -> Result<()> {
    let program = find(name);
    let log = File::create(state.join(format!("{name}.log"))).with_context(|| format!("making {name}'s log"))?;
    let child = Command::new(&program)
        .args(args)
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .process_group(0)
        .spawn()
        .with_context(|| format!("starting {}", program.display()))?;
    eprintln!("hostrun: started {name} (pid {})", child.id());
    Ok(())
}

/// Beside this program (a build directory, an install prefix), else `PATH`.
fn find(name: &str) -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(name)))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_held_shared_lock_means_a_viewer_runs() {
        let dir = std::env::temp_dir().join(format!("hostrun-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let lock = dir.join("viewer.lock");
        assert!(!viewer_running(&lock), "nobody holds it");
        let viewer = OpenOptions::new().create(true).truncate(false).write(true).open(&lock).unwrap();
        viewer.lock_shared().unwrap();
        assert!(viewer_running(&lock), "a viewer holds it shared");
        let second = OpenOptions::new().write(true).open(&lock).unwrap();
        second.lock_shared().unwrap();
        drop(viewer);
        assert!(viewer_running(&lock), "another still does");
        drop(second);
        assert!(!viewer_running(&lock), "both gone");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn x_displays_in_use_are_skipped() {
        let dir = std::env::temp_dir().join(format!("hostrun-x-{}", std::process::id()));
        let (sockets, locks) = (dir.join("sockets"), dir.join("locks"));
        std::fs::create_dir_all(&sockets).unwrap();
        std::fs::create_dir_all(&locks).unwrap();
        assert_eq!(free_display(&sockets, &locks), Some(10));
        std::fs::write(sockets.join("X10"), b"").unwrap();
        std::fs::write(locks.join(".X11-lock"), b"").unwrap();
        assert_eq!(free_display(&sockets, &locks), Some(12), "a socket or a lock means taken");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_a_listening_socket_answers() {
        let dir = std::env::temp_dir().join(format!("hostrun-sock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s");
        assert!(!answers(&path));
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        assert!(answers(&path));
        drop(listener);
        assert!(!answers(&path), "a stale socket file doesn't answer");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
