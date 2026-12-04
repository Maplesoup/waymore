//! A D-Bus of a test's own, serving as both the session bus and the
//! accessibility bus, with an accessibility registry, so processes a test
//! runs (bridges, their apps, viewers) never reach the desktop's buses: no
//! test app registers with the desktop's screen reader, no notification
//! shows on it, and nothing a test starts can take over the desktop's
//! sockets. The bus starts no services (the standard session config would
//! start an accessibility bus launcher, which takes over the desktop's
//! socket) and sees only the test's runtime directory.

use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

/// The bus and its registry; both end when it's dropped.
pub struct PrivateBus {
    address: String,
    children: Vec<Child>,
}

fn found(paths: &[&str]) -> Option<PathBuf> {
    paths.iter().map(PathBuf::from).find(|p| p.exists())
}

/// A test's process: ends when the test's thread ends, even if the test
/// panics before dropping it (setpriv's parent-death signal).
fn command(program: &Path) -> Command {
    if Path::new("/usr/bin/setpriv").exists() {
        let mut c = Command::new("setpriv");
        c.args(["--pdeathsig", "TERM"]).arg(program);
        c
    } else {
        Command::new(program)
    }
}

impl PrivateBus {
    /// Starts one with its socket in `dir`; None if dbus-daemon isn't
    /// installed. Without at-spi2-registryd there's no registry, so
    /// accessibility trees aren't read, but nothing reaches the desktop's.
    pub fn start(dir: &Path) -> Option<PrivateBus> {
        let dbus = found(&["/usr/bin/dbus-daemon"])?;
        let socket = dir.join("bus");
        let address = format!("unix:path={}", socket.display());
        let config = dir.join("bus.conf");
        std::fs::write(
            &config,
            format!(
                "<!DOCTYPE busconfig PUBLIC \"-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN\" \
                 \"http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd\">\n\
                 <busconfig><type>session</type><listen>{address}</listen>\
                 <policy context=\"default\"><allow send_destination=\"*\" eavesdrop=\"true\"/>\
                 <allow eavesdrop=\"true\"/><allow own=\"*\"/></policy></busconfig>\n"
            ),
        )
        .ok()?;
        let quiet = || Stdio::null();
        let daemon = command(&dbus)
            .arg(format!("--config-file={}", config.display()))
            .args(["--nofork", "--nopidfile"])
            .env("XDG_RUNTIME_DIR", dir)
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env_remove("AT_SPI_BUS_ADDRESS")
            .stdin(quiet())
            .stdout(quiet())
            .stderr(quiet())
            .spawn()
            .ok()?;
        let mut bus = PrivateBus { address, children: vec![daemon] };
        let started = Instant::now();
        while std::os::unix::net::UnixStream::connect(&socket).is_err() {
            if started.elapsed() > Duration::from_secs(10) {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if let Some(registryd) = found(&["/usr/lib/at-spi2-registryd", "/usr/libexec/at-spi2-registryd"]) {
            let mut cmd = command(&registryd);
            bus.apply(&mut cmd);
            if let Ok(child) = cmd.env("XDG_RUNTIME_DIR", dir).stdin(quiet()).stdout(quiet()).stderr(quiet()).spawn() {
                bus.children.push(child);
                bus.wait_for_registry();
            }
        }
        Some(bus)
    }

    /// Until the registry owns its name (busctl's word), or a few seconds.
    fn wait_for_registry(&self) {
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(10) {
            let listed = Command::new("busctl").arg(format!("--address={}", self.address)).args(["list", "--no-pager"]).output();
            match listed {
                Ok(out) if String::from_utf8_lossy(&out.stdout).contains("org.a11y.atspi.Registry") => return,
                Ok(_) => std::thread::sleep(Duration::from_millis(10)),
                // No busctl: give it a moment.
                Err(_) => return std::thread::sleep(Duration::from_millis(200)),
            }
        }
    }

    /// The bus's address.
    pub fn address(&self) -> &str {
        &self.address
    }

    /// Points `cmd` (and what it runs) at this bus for both the session and
    /// accessibility.
    pub fn apply<'c>(&self, cmd: &'c mut Command) -> &'c mut Command {
        cmd.env("DBUS_SESSION_BUS_ADDRESS", &self.address).env("AT_SPI_BUS_ADDRESS", &self.address)
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        for child in self.children.iter_mut().rev() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
