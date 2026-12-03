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
    if !answers(&wayland) {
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
    // X11 apps would bypass the host: without DISPLAY they fail visibly instead.
    let error = Command::new(program).args(rest).env("WAYLAND_DISPLAY", &args.wayland_socket).env_remove("DISPLAY").exec();
    bail!("running {}: {error}", program.to_string_lossy())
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

/// Starts `name` in the background, in its own process group (so the
/// terminal's Ctrl-C doesn't reach it), logging to `<state>/<name>.log`.
fn start(name: &str, args: &[OsString], state: &Path) -> Result<()> {
    let program = find(name);
    let log = File::create(state.join(format!("{name}.log"))).with_context(|| format!("making {name}'s log"))?;
    let child = Command::new(&program)
        .args(args)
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
