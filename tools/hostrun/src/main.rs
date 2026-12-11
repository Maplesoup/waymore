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
//! becomes the app, with `WAYLAND_DISPLAY` pointing at the bridge (and its
//! sound at the bridge's own PipeWire, which carries it to the session). The
//! programs are looked for beside hostrun, then on `PATH`.
//!
//! With `--x11-desktop`, a whole X11 desktop (Xfce, MATE, i3) or an X11-only
//! app runs as one host window instead: hostrun starts a rootful Xwayland on
//! the bridge (one window holding an X screen) on a free display, and the
//! command runs on that display:
//!
//!     hostrun --x11-desktop -- startxfce4
//!
//! With `--ssh [user@]box`, the app runs on another machine's host and a
//! viewer here attaches to it: SSH runs hostrun there (which starts that
//! host if it isn't running, listening only on the address SSH arrived on,
//! and the bridge, and the app, detached), and brings back the host's
//! address, certificate and local proof; the viewer then connects over QUIC
//! with them. QUIC is UDP, which SSH doesn't carry, so the host must be
//! reachable there: a public address is refused unless `--allow-public`,
//! and before the viewer starts, a check (`pw-viewer --check`) says whether
//! QUIC gets there and, if not, what's in the way. SSH has
//! authenticated you as that machine's user, so the proof pairs this device
//! there as control: no pairing step.
//!
//!     hostrun --ssh me@box -- foot

use std::{
    ffi::OsString,
    fs::{File, OpenOptions},
    net::{IpAddr, SocketAddr},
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
    /// Run the app on another machine's host (`[user@]host`, as ssh takes it)
    /// and attach a viewer here.
    #[arg(long)]
    ssh: Option<String>,
    /// The ssh program, and hostrun on the other machine.
    #[arg(long, default_value = "ssh")]
    ssh_program: String,
    #[arg(long, default_value = "hostrun")]
    remote_hostrun: String,
    /// The port a host started on the other machine listens on for viewers.
    #[arg(long, default_value_t = 4433)]
    remote_port: u16,
    /// With --ssh: print where the host is (address, certificate and proof
    /// files) instead of starting a viewer.
    #[arg(long)]
    print_endpoint: bool,
    /// With --ssh: let the other machine's host listen on a public address,
    /// when SSH reaches it on one (paired devices only, but on the internet).
    #[arg(long)]
    allow_public: bool,
    /// With --ssh: don't check that QUIC reaches the other machine's host
    /// before starting the viewer.
    #[arg(long)]
    no_check: bool,
    /// The other machine's half of --ssh (run by it, over SSH).
    #[arg(long, hide = true)]
    serve_ssh: bool,
    /// The app and its arguments.
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<OsString>,
}

/// How long a started host or bridge has to come up.
const READY: Duration = Duration::from_secs(10);

/// The line the other machine's half prints: address, certificate and proof (hex).
const ENDPOINT: &str = "waymore-endpoint";

fn main() -> Result<()> {
    let args = Args::parse();
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR isn't set")?);
    let state = runtime.join("post-wayland");
    std::fs::create_dir_all(&state).with_context(|| format!("making {}", state.display()))?;
    if let Some(target) = &args.ssh {
        return over_ssh(&args, target, &state);
    }

    // Over SSH, the host listens only where this SSH session arrived.
    let arrived = if args.serve_ssh {
        let ip = ssh_arrival(std::env::var("SSH_CONNECTION").ok().as_deref())?;
        refuse_public(ip, args.allow_public)?;
        Some(ip)
    } else {
        None
    };
    let host_socket = std::env::var_os("POST_WAYLAND_SOCKET").map_or_else(|| state.join("host.sock"), PathBuf::from);
    if !answers(&host_socket) {
        let listen: Vec<OsString> = match arrived {
            Some(ip) => vec!["--listen".into(), SocketAddr::new(ip, args.remote_port).to_string().into()],
            None => Vec::new(),
        };
        let _ = std::fs::remove_file(state.join("host-listen"));
        start("pw-host", &listen, &state)?;
        wait_for(&host_socket, "the host")?;
    }
    if let Some(arrived) = arrived {
        print_endpoint(&state, arrived, args.allow_public)?;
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
    if !args.no_viewer && !args.serve_ssh && !viewer_running(&state.join("viewer.lock")) {
        // Over the host's local socket when it serves one (no QUIC, TLS or
        // erasure coding on this machine); else over QUIC on loopback.
        let local: Vec<OsString> = if answers(&state.join("viewer.sock")) { vec!["--local".into()] } else { Vec::new() };
        start("pw-viewer", &local, &state)?;
    }

    let (program, rest) = args.command.split_first().context("no command")?;
    let mut app = Command::new(program);
    app.args(rest);
    if args.x11_desktop {
        let display = free_display(Path::new("/tmp/.X11-unix"), Path::new("/tmp")).context("no free X display")?;
        let xwayland = [format!(":{display}"), "-geometry".into(), args.x11_size.clone(), "-noreset".into()].map(OsString::from);
        start_with("Xwayland", &xwayland, &state, &[("WAYLAND_DISPLAY", args.wayland_socket.as_str())])?;
        wait_for(&Path::new("/tmp/.X11-unix").join(format!("X{display}")), "Xwayland")?;
        // Inside the X desktop, apps use X (and its window manager).
        app.env("DISPLAY", format!(":{display}")).env_remove("WAYLAND_DISPLAY");
    } else {
        // X11 apps go to the bridge's Xwayland; without one they'd bypass the
        // host, so without DISPLAY they fail visibly instead.
        app.env("WAYLAND_DISPLAY", &args.wayland_socket);
        match bridge_x11_display(&runtime.join(format!("{}.x11", args.wayland_socket)), started_bridge) {
            Some(display) => app.env("DISPLAY", display),
            None => app.env_remove("DISPLAY"),
        };
    }
    // Sound goes to the bridge's own PipeWire (native and PulseAudio),
    // which carries it to the session, if it runs one.
    let pulse = runtime.join(format!("{}-pulse", args.wayland_socket));
    if bridge_audio(&pulse, started_bridge) {
        app.env("PIPEWIRE_REMOTE", format!("{}-pipewire", args.wayland_socket));
        app.env("PULSE_SERVER", format!("unix:{}", pulse.display()));
    }
    // And its session bus to the bridge's own, which carries notifications
    // to the session and forwards the desktop's services, if it runs one.
    let bus = runtime.join(format!("{}-bus", args.wayland_socket));
    if bridge_audio(&bus, started_bridge) {
        app.env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}", bus.display()));
    }
    // Its window takes focus when it opens (decision 28): a token from the
    // user's recent input, if hostctl can mint one; else it asks for attention.
    match activation_token() {
        Some(token) => {
            app.env("XDG_ACTIVATION_TOKEN", token);
        }
        None => {
            app.env_remove("XDG_ACTIVATION_TOKEN");
        }
    }
    if args.serve_ssh {
        // Detached, so it outlives the SSH session that started it.
        let log = File::create(state.join("app.log"))?;
        let child = app.stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log).process_group(0).spawn()?;
        eprintln!("hostrun: {} runs there (pid {})", program.to_string_lossy(), child.id());
        return Ok(());
    }
    let error = app.exec();
    bail!("running {}: {error}", program.to_string_lossy())
}

/// The other machine's half of --ssh: where to reach its host, its
/// certificate and its local proof, on one line.
fn print_endpoint(state: &Path, arrived: IpAddr, allow_public: bool) -> Result<()> {
    let start = Instant::now();
    let listen = loop {
        if let Some(addr) =
            std::fs::read_to_string(state.join("host-listen")).ok().and_then(|a| a.trim().parse::<std::net::SocketAddr>().ok())
        {
            break addr;
        }
        if start.elapsed() > READY {
            bail!("the host here didn't say where it listens (an older host?)");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let endpoint = endpoint(listen, arrived)?;
    refuse_public(endpoint.ip(), allow_public)?;
    let cert = std::fs::read(state.join("host-cert.der")).context("the host's certificate")?;
    let proof = std::fs::read(state.join("local-proof")).context("the host's local proof (is it checking devices?)")?;
    println!("{ENDPOINT} {endpoint} {} {}", hex(&cert), hex(&proof));
    use std::io::Write;
    std::io::stdout().flush()?;
    Ok(())
}

/// The address this SSH session arrived on, from `SSH_CONNECTION` (client
/// address and port, server address and port): the network the other
/// machine's host is offered on, so a host reached over a private network
/// (Tailscale, WireGuard, a LAN) isn't put on the internet as well.
fn ssh_arrival(ssh_connection: Option<&str>) -> Result<IpAddr> {
    let connection = ssh_connection.context("SSH_CONNECTION isn't set: --serve-ssh runs over SSH")?;
    let field = connection.split_whitespace().nth(2).with_context(|| format!("SSH_CONNECTION is {connection:?}"))?;
    let ip: IpAddr = field.parse().with_context(|| format!("SSH arrived on {field}, which a host can't listen on"))?;
    Ok(ip.to_canonical())
}

/// Reachable only from this machine or a private network: loopback, private
/// IPv4 (RFC 1918), shared address space (RFC 6598: Tailscale's, and some
/// carriers' NAT), link-local, and IPv6 unique local (Tailscale's too) and
/// link-local addresses.
fn is_private(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_loopback() || v4.is_private() || v4.is_link_local() || (a == 100 && (64..128).contains(&b))
        }
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

fn refuse_public(ip: IpAddr, allow_public: bool) -> Result<()> {
    if !allow_public && !is_private(ip) {
        bail!(
            "SSH reached this machine on {ip}, a public address: its host would answer on the internet (paired devices only). \
             Connect over a private network (Tailscale, WireGuard, a LAN), or pass --allow-public"
        );
    }
    Ok(())
}

/// Where a viewer reaches a host listening on `listen` when SSH arrived on
/// `arrived`: the address it listens on, or the one SSH arrived on if it
/// listens on every address. A host only on loopback can't be reached from
/// another machine.
fn endpoint(listen: SocketAddr, arrived: IpAddr) -> Result<SocketAddr> {
    let ip = if listen.ip().is_unspecified() { arrived } else { listen.ip() };
    if ip.is_loopback() && !arrived.is_loopback() {
        bail!("the host here only listens on {listen}: restart it with --listen {}", SocketAddr::new(arrived, listen.port()));
    }
    Ok(SocketAddr::new(ip, listen.port()))
}

/// SSH got there, but QUIC may not (it's UDP): checks the host answers at
/// `addr` with its certificate (`pw-viewer --check`), and says what's in
/// the way if not.
fn check_reach(addr: SocketAddr, cert: &Path, host: &str) -> Result<()> {
    let out = Command::new(find("pw-viewer"))
        .arg("--connect")
        .arg(addr.to_string())
        .arg("--cert")
        .arg(cert)
        .arg("--check")
        .stdin(Stdio::null())
        .output()
        .context("running pw-viewer --check")?;
    let said = String::from_utf8_lossy(&out.stdout);
    let said = said.trim();
    if !out.status.success() {
        let why = if said.is_empty() { String::from_utf8_lossy(&out.stderr).trim().to_string() } else { said.to_string() };
        bail!("SSH reached {host}, but the session can't: {why} (--no-check to try anyway)");
    }
    eprintln!("hostrun: {said}");
    Ok(())
}

/// This machine's half of --ssh: run hostrun there, keep what it says,
/// and attach a viewer (or print where).
fn over_ssh(args: &Args, target: &str, state: &Path) -> Result<()> {
    let mut remote = Command::new(&args.ssh_program);
    remote.arg(target).arg("--").arg(&args.remote_hostrun).arg("--serve-ssh");
    remote.args(["--wayland-socket", &args.wayland_socket, "--remote-port", &args.remote_port.to_string()]);
    if args.allow_public {
        remote.arg("--allow-public");
    }
    if args.x11_desktop {
        remote.args(["--x11-desktop", "--x11-size", &args.x11_size]);
    }
    remote.arg("--").args(&args.command);
    let out = remote.stdin(Stdio::null()).stderr(Stdio::inherit()).output().with_context(|| format!("running {}", args.ssh_program))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let Some(line) = text.lines().find(|l| l.starts_with(ENDPOINT)) else {
        bail!("{target} didn't say where its host is (exit {}); is hostrun installed there?", out.status);
    };
    let fields: Vec<&str> = line.split_whitespace().collect();
    let [_, addr, cert, proof] = fields[..] else { bail!("{target} said something unexpected: {line}") };
    let (addr, cert, proof) = (
        addr.parse::<SocketAddr>().with_context(|| format!("{target} said its host is at {addr}"))?,
        unhex(cert).context("its certificate")?,
        unhex(proof).context("its proof")?,
    );
    let host = target.rsplit('@').next().unwrap_or(target);
    if addr.ip().is_loopback() && !std::net::ToSocketAddrs::to_socket_addrs(&(host, 22)).is_ok_and(|mut a| a.all(|a| a.ip().is_loopback()))
    {
        bail!("SSH reached {host} through a tunnel to its loopback, which its host's QUIC can't follow: ssh to an address it has");
    }
    let dir = state.join("remote");
    std::fs::create_dir_all(&dir)?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    let (cert_path, proof_path) = (dir.join(format!("{host}.der")), dir.join(format!("{host}.proof")));
    std::fs::write(&cert_path, cert)?;
    std::fs::write(&proof_path, proof)?;
    std::fs::set_permissions(&proof_path, std::fs::Permissions::from_mode(0o600))?;
    if !args.no_check {
        check_reach(addr, &cert_path, host)?;
    }
    if args.print_endpoint || args.no_viewer {
        println!("{addr} {} {}", cert_path.display(), proof_path.display());
        return Ok(());
    }
    let mut viewer = Command::new(find("pw-viewer"));
    viewer.arg("--connect").arg(addr.to_string()).arg("--cert").arg(&cert_path).arg("--proof-file").arg(&proof_path);
    viewer.args(["--name", host]);
    let error = viewer.exec();
    bail!("running the viewer: {error}")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    s.len().is_multiple_of(2).then_some(())?;
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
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

/// The bridge carries sound: its PipeWire's PulseAudio socket answers
/// (waiting a little for a bridge just started).
fn bridge_audio(pulse: &Path, wait: bool) -> bool {
    let start = Instant::now();
    while !answers(pulse) {
        if !wait || start.elapsed() > Duration::from_secs(3) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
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

/// `hostctl token`'s token, if it gives one within two seconds.
fn activation_token() -> Option<String> {
    let mut child =
        Command::new(find("hostctl")).arg("token").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(None) if started.elapsed() < std::time::Duration::from_secs(2) => std::thread::sleep(std::time::Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut out = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take()?, &mut out).ok()?;
    let token = out.trim();
    (!token.is_empty() && token.len() <= 256 && token.bytes().all(|b| b.is_ascii_graphic())).then(|| token.to_string())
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
    fn the_host_is_offered_where_ssh_arrived() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert_eq!(ssh_arrival(Some("100.101.1.2 50000 100.64.0.7 22")).unwrap(), ip("100.64.0.7"));
        assert_eq!(ssh_arrival(Some("::ffff:10.0.0.2 50000 ::ffff:10.0.0.1 22")).unwrap(), ip("10.0.0.1"), "mapped IPv4 as IPv4");
        assert!(ssh_arrival(None).is_err(), "not over SSH");
        assert!(ssh_arrival(Some("10.0.0.2 50000")).is_err(), "no server address");
        assert!(ssh_arrival(Some("fe80::2 50000 fe80::1%eth0 22")).is_err(), "scoped addresses can't be listened on");

        let addr = |s: &str| s.parse::<SocketAddr>().unwrap();
        assert_eq!(
            endpoint(addr("0.0.0.0:4433"), ip("192.168.1.5")).unwrap(),
            addr("192.168.1.5:4433"),
            "every address: where SSH arrived"
        );
        assert_eq!(endpoint(addr("100.64.0.7:4433"), ip("192.168.1.5")).unwrap(), addr("100.64.0.7:4433"), "the address it listens on");
        assert!(endpoint(addr("127.0.0.1:4433"), ip("192.168.1.5")).is_err(), "loopback only, SSH from elsewhere");
        assert_eq!(endpoint(addr("127.0.0.1:4433"), ip("127.0.0.1")).unwrap(), addr("127.0.0.1:4433"));
    }

    #[test]
    fn public_addresses_are_refused_unless_allowed() {
        for private in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.0.9",
            "169.254.1.1",
            "100.64.0.1",
            "100.127.255.254",
            "::1",
            "fd7a:115c:a1e0::1",
            "fe80::1",
            "::ffff:192.168.0.9",
        ] {
            assert!(is_private(private.parse().unwrap()), "{private}");
            assert!(refuse_public(private.parse().unwrap(), false).is_ok(), "{private}");
        }
        for public in ["8.8.8.8", "100.63.255.255", "100.128.0.0", "172.32.0.1", "2001:db8::1", "2606:4700::1111", "::ffff:8.8.8.8"] {
            assert!(!is_private(public.parse().unwrap()), "{public}");
            assert!(refuse_public(public.parse().unwrap(), false).is_err(), "{public}");
            assert!(refuse_public(public.parse().unwrap(), true).is_ok(), "{public} when allowed");
        }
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
