//! Processes the end-to-end tests run (hosts' bridges, viewers, players),
//! kept to the test:
//!
//! - Each is the head of a process group of its own, and the whole group is
//!   stopped with it, so what it started ends too: a bridge's apps, its
//!   PipeWire, bus and Xwayland. An app a bridge launched just before the
//!   test ended would otherwise outlive it, fail to reach the gone bridge's
//!   Wayland socket and fall back to X11 on the display the bridge had, by
//!   then another test's bridge's (a stray window in that test's session).
//! - None sees the desktop's displays (`DISPLAY`, `WAYLAND_DISPLAY`) or its
//!   choice of toolkit backends unless the test gives it them: a process
//!   that can't reach the stand-in desktop a test gave it never falls back
//!   to the real one.

use std::{
    ffi::OsStr,
    process::{Child, Command},
    time::{Duration, Instant},
};

/// The desktop's settings a test's process never inherits.
const DESKTOP: [&str; 6] = ["DISPLAY", "WAYLAND_DISPLAY", "GDK_BACKEND", "QT_QPA_PLATFORM", "SDL_VIDEODRIVER", "SDL_VIDEO_DRIVER"];

/// How long a stopped group's head has to exit before the group is killed.
const GRACE: Duration = Duration::from_secs(1);

/// A process and its group, stopped when dropped: TERM to the group, then
/// KILL to what's left once the head has exited or after [`GRACE`].
pub struct Running(Child);

impl Running {
    /// Starts `cmd` as the head of a process group of its own, without the
    /// desktop's displays unless `cmd` sets them.
    pub fn spawn(mut cmd: Command) -> std::io::Result<Running> {
        use std::os::unix::process::CommandExt;
        for name in DESKTOP {
            if !cmd.get_envs().any(|(k, _)| k == OsStr::new(name)) {
                cmd.env_remove(name);
            }
        }
        cmd.process_group(0);
        cmd.spawn().map(Running)
    }

    /// The head's process id.
    pub fn id(&self) -> u32 {
        self.0.id()
    }

    /// The head's stdout, if it was piped (once).
    pub fn stdout(&mut self) -> Option<std::process::ChildStdout> {
        self.0.stdout.take()
    }

    /// The head's stdin, if it was piped (once).
    pub fn stdin(&mut self) -> Option<std::process::ChildStdin> {
        self.0.stdin.take()
    }

    /// Kills the head alone, without a word (SIGKILL), and waits for it:
    /// what it started is left as a crash would leave it (until the drop).
    pub fn kill_head(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let group = rustix::process::Pid::from_raw(self.0.id() as i32);
        if let Some(group) = group {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::TERM);
        }
        let started = Instant::now();
        while started.elapsed() < GRACE && !matches!(self.0.try_wait(), Ok(Some(_))) {
            std::thread::sleep(Duration::from_millis(10));
        }
        // What's left of the group (the head may have gone first).
        if let Some(group) = group {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_desktops_displays_are_left_out_unless_given() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo \"${DISPLAY-none} ${WAYLAND_DISPLAY-none} ${GDK_BACKEND-none}\""]);
        cmd.env("WAYLAND_DISPLAY", "stand-in-0").stdout(std::process::Stdio::piped());
        let mut running = Running::spawn(cmd).unwrap();
        let mut text = String::new();
        std::io::Read::read_to_string(running.0.stdout.as_mut().unwrap(), &mut text).unwrap();
        assert_eq!(text.trim(), "none stand-in-0 none");
    }

    #[test]
    fn what_it_started_ends_with_it() {
        let dir = std::env::temp_dir().join(format!("pwproc{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pid = dir.join("pid");
        // A child that outlives its parent unless its group is stopped.
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(format!("sleep 30 & echo $! > {}; wait", pid.display()));
        let running = Running::spawn(cmd).unwrap();
        let started = Instant::now();
        while std::fs::read_to_string(&pid).map_or(true, |p| p.trim().is_empty()) && started.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let child: i32 = std::fs::read_to_string(&pid).unwrap().trim().parse().unwrap();
        drop(running);
        let started = Instant::now();
        let gone = || std::fs::read_to_string(format!("/proc/{child}/stat")).map_or(true, |s| s.contains(") Z "));
        while !gone() && started.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(gone(), "the child {child} outlived the stopped group");
    }
}
