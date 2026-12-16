//! hostctl: the session's control channel (decision 15) from the command
//! line, the same commands on every host. It connects as a control-only
//! client (VP draft 12), so it gets no windows, frames or audio and never
//! becomes the viewer the user drives.
//!
//!     hostctl list
//!     hostctl focus 3
//!     hostctl resize 3 1280 800
//!     hostctl screenshot 3 shot.png
//!
//!     hostctl type 3 'hello, world'      # as xdotool type: key presses, US layout
//!     hostctl key 3 Enter
//!     hostctl click 3 120 40
//!
//! Window numbers are the host's, as `list` prints them. Scripted input
//! goes to the window's app as if typed or clicked on the driving viewer.
//!
//! Devices (draft 14): hostctl presents this device's certificate and, on
//! the host's machine, the host's local proof; elsewhere pair it once with
//! `--pair CODE`. `hostctl pair` makes a code for another device, `devices`
//! lists the paired ones and `revoke` unpairs one, ending its connections.
//!
//! The theme (draft 28): `hostctl theme` prints it as `key=value` lines,
//! and `hostctl theme set key=value...` changes what it names, as a
//! desktop's theme switcher would (see `theme.rs`).

mod theme;

use std::{net::SocketAddr, path::PathBuf, time::Duration};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use pw_proto::{
    VERSION,
    common::{Capability, InputEvent, Key, Modifiers, PixelFormat},
    vp::{self, control_reply::Result as Reply, control_request::Command as Request},
};

#[derive(Parser)]
#[command(name = "hostctl", about = "Control the session host's windows")]
struct Args {
    /// The host's viewer address.
    #[arg(long, default_value_t = SocketAddr::from(([127, 0, 0, 1], pw_quic::DEFAULT_PORT)))]
    connect: SocketAddr,
    /// The host's certificate [default: the fingerprint given or remembered
    /// for this address, else $XDG_RUNTIME_DIR/post-wayland/host-cert.der].
    #[arg(long)]
    cert: Option<PathBuf>,
    /// The host's fingerprint, as `hostctl pair` shows it there (remembered
    /// for this address from then on).
    #[arg(long, conflicts_with = "cert")]
    fingerprint: Option<String>,
    /// Pair this device first, with a code from `hostctl pair` on a device
    /// that controls the session.
    #[arg(long)]
    pair: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// The session's windows: number, role, app id, size and title.
    List,
    /// Focus a window on the viewer the user is driving.
    Focus { window: u64 },
    /// Ask a window's app to close it.
    Close { window: u64 },
    /// Close a window's app at once.
    Kill { window: u64 },
    /// Move a window in the session layout (logical pixels).
    Move { window: u64, x: f64, y: f64 },
    /// Resize a window (logical pixels).
    Resize { window: u64, width: u32, height: u32 },
    /// Switch the session layout's workspace.
    Workspace { id: u32 },
    /// Save a window's picture as a PNG.
    Screenshot { window: u64, file: PathBuf },
    /// A pixel's colour, as RRGGBBAA.
    Pick { window: u64, x: u32, y: u32 },
    /// Type text into a window: a key press and release per character, as
    /// on a US keyboard (Shift for capitals and symbols).
    Type { window: u64, text: String },
    /// Press and release a key: its W3C code ("Enter", "KeyA", "ArrowDown").
    Key {
        window: u64,
        code: String,
        /// Held while it's pressed: shift, control, alt, meta (comma-separated).
        #[arg(long, default_value = "")]
        with: String,
    },
    /// Click in a window at (x, y) logical pixels.
    Click {
        window: u64,
        x: f64,
        y: f64,
        /// 0 primary, 1 middle, 2 secondary.
        #[arg(long, default_value_t = 0)]
        button: u32,
    },
    /// A one-time code (good for five minutes) to pair another device.
    Pair {
        /// The device may only watch: no input, resizing, closing, clipboard or control.
        #[arg(long)]
        view_only: bool,
        /// What to call it.
        #[arg(long, default_value = "")]
        name: String,
        /// Print a link that pairs a browser: the host's own page, with the
        /// code (the host serves the page over HTTPS where viewers connect).
        #[arg(long)]
        web: bool,
        /// The host's address in the link, as the browser reaches it (a
        /// name or address, with or without a port) [default: the address
        /// hostctl connected to, else the one the host listens on, else
        /// this machine's name].
        #[arg(long, requires = "web")]
        address: Option<String>,
        /// The link opens the page non-visual (VP draft 42): accessibility
        /// trees, input and audio, no pictures, for a screen reader or
        /// braille display on a poor link.
        #[arg(long, requires = "web")]
        non_visual: bool,
    },
    /// The paired devices.
    Devices,
    /// Unpair a device (by its id, as `devices` prints it); its connections end.
    Revoke { device: String },
    /// Capability grants, requests waiting for a decision, and the audit log.
    Permissions,
    /// Grant an app (by app id) a capability: screen-capture, global-shortcut,
    /// notify, file-pick, input-injection, window-control,
    /// assistive-technology, microphone, clipboard-history or theme.
    ///
    /// --only limits it to some apps' windows (app ids, comma-separated);
    /// --for makes it last a while (90s, 30m, 1h) instead of until revoked.
    Grant {
        app_id: String,
        capability: String,
        #[arg(long, value_delimiter = ',')]
        only: Vec<String>,
        #[arg(long = "for", value_parser = parse_duration)]
        for_seconds: Option<u32>,
    },
    /// Revoke a capability from an app, or refuse its request.
    Deny { app_id: String, capability: String },
    /// An activation token for an app you're about to launch, so its
    /// window takes focus (pass it as XDG_ACTIVATION_TOKEN). Minted from
    /// your recent input on the viewer you're using; without any, refused.
    Token,
    /// The host's counters: frame bytes it has copied on the CPU, into its
    /// windows' pictures and into local viewers' slots.
    Stats,
    /// The session's theme, as key=value lines; or change it (every app
    /// and viewer is told).
    Theme {
        #[command(subcommand)]
        action: Option<ThemeAction>,
    },
}

#[derive(Subcommand)]
enum ThemeAction {
    /// Set fields and settings (key=value), keeping the rest: color-scheme
    /// (dark, light, default), high-contrast, reduce-motion, follow-device,
    /// text-scale, the colour roles (accent=#7aa2f7, background, foreground,
    /// surface, muted, border, selection, link, success, warning, error,
    /// cursor), terminal (16 colours, comma-separated), interface-font,
    /// document-font, monospace-font ('Inter 11'); a name with dots is a
    /// desktop's own setting (org.omarchy.theme.gaps=10).
    Set {
        /// Start from an empty theme instead of the session's.
        #[arg(long)]
        replace: bool,
        #[arg(required = true)]
        edits: Vec<String>,
    },
    /// Clear fields, or remove settings, by name.
    Unset {
        #[arg(required = true)]
        names: Vec<String>,
    },
}

/// How long the host has to answer.
const ANSWER: Duration = Duration::from_secs(5);

/// What to send for a command: one request, or a script of input.
fn requests(command: &Command) -> Result<Vec<Request>> {
    let input = |window: u64, event: InputEvent| Request::Input(vp::ScriptedInput { window, event: Some(event.to_wire()) });
    let key = |code: &str, key: &str, modifiers: u32, pressed| {
        InputEvent::Key(Key { code: code.into(), key: key.into(), pressed, modifiers: Modifiers(modifiers), ..Default::default() })
    };
    Ok(match command {
        Command::Type { window, text } => {
            let mut out = Vec::new();
            for ch in text.chars() {
                let (code, shift) = pw_keymap::us_key(ch).with_context(|| format!("no key types {ch:?} on a US keyboard"))?;
                let mods = if shift { Modifiers::SHIFT } else { 0 };
                if shift {
                    out.push(input(*window, key("ShiftLeft", "Shift", mods, true)));
                }
                for pressed in [true, false] {
                    out.push(input(*window, key(code, &ch.to_string(), mods, pressed)));
                }
                if shift {
                    out.push(input(*window, key("ShiftLeft", "Shift", 0, false)));
                }
            }
            out
        }
        Command::Key { window, code, with } => {
            let held: Vec<(&str, u32)> = with
                .split(',')
                .filter(|m| !m.is_empty())
                .map(|m| match m.trim() {
                    "shift" => Ok(("ShiftLeft", Modifiers::SHIFT)),
                    "control" | "ctrl" => Ok(("ControlLeft", Modifiers::CONTROL)),
                    "alt" => Ok(("AltLeft", Modifiers::ALT)),
                    "meta" | "super" => Ok(("MetaLeft", Modifiers::META)),
                    other => Err(anyhow::anyhow!("no modifier {other:?}")),
                })
                .collect::<Result<_>>()?;
            let mods = held.iter().fold(0, |m, (_, bit)| m | bit);
            let mut out: Vec<Request> = held.iter().map(|(c, _)| input(*window, key(c, c, mods, true))).collect();
            for pressed in [true, false] {
                out.push(input(*window, key(code, code, mods, pressed)));
            }
            out.extend(held.iter().rev().map(|(c, _)| input(*window, key(c, c, 0, false))));
            out
        }
        Command::Click { window, x, y, button } => vec![
            input(*window, InputEvent::PointerMotion { x: *x, y: *y }),
            input(*window, InputEvent::PointerButton { button: *button, pressed: true }),
            input(*window, InputEvent::PointerButton { button: *button, pressed: false }),
        ],
        other => vec![request(other)],
    })
}

/// "90s", "30m", "1h" or plain seconds, as seconds.
fn parse_duration(s: &str) -> Result<u32, String> {
    let (n, unit) = s.trim().split_at(s.trim().find(|c: char| !c.is_ascii_digit()).unwrap_or(s.trim().len()));
    let n: u32 = n.parse().map_err(|_| format!("{s:?} isn't a duration (90s, 30m, 1h)"))?;
    let scale = match unit {
        "" | "s" => 1,
        "m" | "min" => 60,
        "h" => 3600,
        _ => return Err(format!("{s:?}: s, m or h")),
    };
    n.checked_mul(scale).filter(|&t| t > 0).ok_or_else(|| format!("{s:?} is out of range"))
}

/// A grant's scope in words (" for org.mozilla.firefox, for 1 h"), or nothing.
fn scope_words(s: Option<&pw_proto::common::GrantScope>) -> String {
    s.map(pw_permissions::describe).unwrap_or_default()
}

fn request(command: &Command) -> Request {
    match *command {
        Command::List => Request::ListWindows(vp::ListWindows {}),
        Command::Focus { window } => Request::Focus(vp::WindowCommand { window }),
        Command::Close { window } => Request::Close(vp::WindowCommand { window }),
        Command::Kill { window } => Request::ForceQuit(vp::WindowCommand { window }),
        Command::Move { window, x, y } => Request::Move(vp::MoveWindow { window, x, y }),
        Command::Resize { window, width, height } => Request::Resize(vp::ResizeWindowCommand { window, width, height }),
        Command::Workspace { id } => Request::SwitchWorkspace(id),
        Command::Screenshot { window, .. } => Request::Screenshot(vp::WindowCommand { window }),
        Command::Pick { window, x, y } => Request::PickColor(vp::PickColor { window, x, y }),
        Command::Pair { view_only, ref name, .. } => Request::PairDevice(vp::PairDevice { view_only, name: name.clone() }),
        Command::Devices => Request::ListDevices(vp::ListDevices {}),
        Command::Revoke { ref device } => Request::RevokeDevice(device.clone()),
        Command::Permissions => Request::ListPermissions(vp::ListPermissions {}),
        Command::Grant { ref app_id, ref capability, ref only, for_seconds } => Request::SetPermission(vp::SetPermission {
            app_id: app_id.clone(),
            capability: capability_by_name(capability) as i32,
            granted: true,
            scope: Some(pw_proto::common::GrantScope { apps: only.clone(), for_seconds: for_seconds.unwrap_or(0) }),
        }),
        Command::Deny { ref app_id, ref capability } => Request::SetPermission(vp::SetPermission {
            app_id: app_id.clone(),
            capability: capability_by_name(capability) as i32,
            granted: false,
            scope: None,
        }),
        // Read first; an edit is set once read (main).
        Command::Theme { .. } => Request::GetTheme(vp::GetTheme {}),
        Command::Token => Request::MintActivationToken(vp::MintActivationToken {}),
        Command::Stats => Request::GetStats(vp::GetStats {}),
        Command::Type { .. } | Command::Key { .. } | Command::Click { .. } => unreachable!("scripts are several requests"),
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = Args::parse();
    let device_dir = pw_quic::device::default_device_dir().context("no place for this device's certificate: set HOME")?;
    let known_hosts = pw_quic::trust::known_hosts_path(&device_dir);
    let trust = pw_quic::trust::resolve(args.connect, args.cert.as_deref(), args.fingerprint.as_deref(), Some(&known_hosts))?;
    let device = pw_quic::device::DeviceCert::load_or_create(&device_dir)?;
    let proof = pw_quic::device::local_proof_for(args.connect);
    let mut host = pw_quic::client::Client::trusting(&trust, Some(&device), pw_fec_rs::ReedSolomon::default)?
        .connect(args.connect)
        .await
        .with_context(|| format!("connecting to the host at {}", args.connect))?;
    let hello = vp::ViewerMessage::Hello {
        version: VERSION,
        name: "hostctl".into(),
        tiles: None,
        control: true,
        proof,
        code: args.pair.clone().unwrap_or_default(),
        own_seat: false,
        shared_pictures: false,
        passed_buffers: None,
        lossy_frames: false,
        non_visual: false,
    };
    host.outgoing.send(hello)?;
    let mut reply = ask(&mut host, requests(&args.command)?, 0).await?;
    // A theme edit: the session's theme (or none), changed, set whole.
    if let (Command::Theme { action: Some(action) }, Some(Reply::Theme(current))) = (&args.command, &reply) {
        let mut edited = (**current).clone();
        match action {
            ThemeAction::Set { replace, edits } => {
                if *replace {
                    edited = Default::default();
                }
                theme::apply(&mut edited, edits)?;
            }
            ThemeAction::Unset { names } => {
                for name in names {
                    theme::edit(&mut edited, name, None)?;
                }
            }
        }
        pw_proto::records::check_theme(&edited).map_err(|e| anyhow::anyhow!("the theme would be refused: {e}"))?;
        reply = ask(&mut host, vec![Request::SetTheme(Box::new(edited))], 1).await?;
    }
    host.close();
    match reply {
        Some(Reply::Ok(_)) => {}
        Some(Reply::Error(e)) => bail!("{e}"),
        Some(Reply::Windows(list)) => {
            for w in list.windows {
                let role = vp_role(w.role);
                let parent = if w.parent != 0 { format!(" (of {})", w.parent) } else { String::new() };
                println!("{:>4}  {role:<8} {:<32} {:>5}x{:<5} {}{parent}", w.window, w.app_id, w.width, w.height, w.title);
            }
        }
        Some(Reply::Screenshot(shot)) => {
            let Command::Screenshot { file, .. } = &args.command else { bail!("a screenshot nobody asked for") };
            save_png(&shot, file)?;
            println!("{}x{} saved to {}", shot.width, shot.height, file.display());
        }
        Some(Reply::Color(c)) => println!("{c:08x}"),
        Some(Reply::ActivationToken(token)) => println!("{token}"),
        Some(Reply::Stats(stats)) => {
            println!("copied_into_windows={}", stats.copied_into_windows);
            println!("copied_into_slots={}", stats.copied_into_slots);
        }
        Some(Reply::PairingCode(code)) => {
            let fingerprint = match &trust {
                pw_quic::trust::Trust::Cert(cert) => pw_quic::device::key_of(cert),
                pw_quic::trust::Trust::Fingerprint(f) => *f,
            };
            let listening = pw_quic::default_cert_path()
                .and_then(|c| std::fs::read_to_string(c.with_file_name("host-listen")).ok())
                .and_then(|a| a.trim().parse::<SocketAddr>().ok());
            if let Command::Pair { web: true, ref address, non_visual, .. } = args.command {
                let machine = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
                let at = link_address(address.as_deref(), args.connect, listening, machine.trim());
                println!("https://{at}/#code={}{}", code.code, if non_visual { "&nonvisual" } else { "" });
                eprintln!("good for {} s, once: open it on the new device.", code.expires_in_s);
                eprintln!("The browser asks once whether to trust this host's certificate; its SHA-256 fingerprint is");
                eprintln!("  {}", fingerprint.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":"));
                if listening.is_some_and(|a| a.ip().is_loopback()) {
                    eprintln!("note: the host listens only on this machine; start it with --listen <address>:{}", pw_quic::DEFAULT_PORT);
                }
                return Ok(());
            }
            let fingerprint = pw_quic::trust::fingerprint_text(&fingerprint);
            println!("{}", code.code);
            eprintln!("good for {} s, once. On the new device, run its viewer (or hostctl) with:", code.expires_in_s);
            eprintln!("  pw-viewer --connect <this machine>:{} --fingerprint {fingerprint} --pair {}", args.connect.port(), code.code);
            eprintln!("(the fingerprint is this host's; it stays the same across restarts)");
            if listening.is_some_and(|a| a.ip().is_loopback()) {
                eprintln!("note: the host listens only on this machine; start it with --listen 0.0.0.0:{}", pw_quic::DEFAULT_PORT);
            }
        }
        Some(Reply::Permissions(p)) => {
            println!("granted:");
            for g in &p.grants {
                let program = if g.program.is_empty() { String::new() } else { format!(" (to {})", g.program) };
                println!("  {:<40} {}{}{program}", g.app_id, capability_name(g.capability), scope_words(g.scope.as_ref()));
            }
            println!("waiting for a decision (hostctl grant / deny):");
            for r in &p.pending {
                let program = if r.program.is_empty() { String::new() } else { format!(" (from {})", r.program) };
                println!(
                    "  {:<40} {}{}{program}  \"{}\"",
                    r.app_id,
                    capability_name(r.capability),
                    scope_words(r.scope.as_ref()),
                    r.reason
                );
                if !r.allowed_for.is_empty() {
                    println!("  {:<40} careful: allowed before for another program ({})", "", r.allowed_for);
                }
            }
            println!("log:");
            for l in &p.log {
                println!("  {l}");
            }
        }
        Some(Reply::Devices(list)) => {
            for d in list.devices {
                let role = if d.view_only { "view" } else { "control" };
                let this = if d.this_device { "  (this device)" } else { "" };
                println!("{}  {role:<8} {}{this}", d.id, d.name);
            }
        }
        Some(Reply::Theme(t)) => {
            for line in theme::lines(&t) {
                println!("{line}");
            }
        }
        None => bail!("an empty reply"),
    }
    Ok(())
}

/// Sends requests (a script) in order, numbered after `after`: the first
/// error, or the last's reply.
async fn ask(host: &mut pw_quic::client::HostConnection, script: Vec<Request>, after: u64) -> Result<Option<Reply>> {
    let last = after + script.len() as u64;
    for (i, command) in script.into_iter().enumerate() {
        host.outgoing.send(vp::ViewerMessage::Control(vp::ControlRequest { id: after + i as u64 + 1, command: Some(command) }))?;
    }
    tokio::time::timeout(ANSWER, async {
        while let Some(msg) = host.incoming.recv().await {
            match msg {
                vp::HostMessage::ControlReply(r) if matches!(r.result, Some(Reply::Error(_))) || r.id == last => return Ok(r.result),
                vp::HostMessage::Welcome { version } if version != VERSION => bail!("the host speaks draft {version}, hostctl {VERSION}"),
                _ => {}
            }
        }
        bail!("the host closed the connection (this device may not be paired: pair it with --pair CODE; or an older host)")
    })
    .await
    .context("the host didn't answer")?
}

/// The protocol's capability named as people type it (unknown: unspecified, which the host refuses).
fn capability_by_name(name: &str) -> Capability {
    CAPABILITIES.iter().find(|(n, _)| *n == name).map_or(Capability::Unspecified, |(_, c)| *c)
}

/// Where a pairing link's browser reaches the host (`host:port`): the
/// address given (with the host's port if it has none), else the one
/// hostctl connected to unless that's this machine, else the one the host
/// listens on unless that's any address, else this machine's name.
fn link_address(given: Option<&str>, connected: SocketAddr, listening: Option<SocketAddr>, machine: &str) -> String {
    let port = listening.map_or(connected.port(), |l| l.port());
    if let Some(given) = given {
        // An address with a port, or name:port (not a bare IPv6 address).
        let has_port = given.parse::<SocketAddr>().is_ok()
            || given.rsplit_once(':').is_some_and(|(name, port)| !name.contains(':') && port.parse::<u16>().is_ok());
        return match (has_port, given.parse::<std::net::IpAddr>()) {
            (true, _) => given.to_string(),
            (false, Ok(ip)) => SocketAddr::new(ip, port).to_string(),
            (false, Err(_)) => format!("{given}:{port}"),
        };
    }
    if !connected.ip().is_loopback() {
        return connected.to_string();
    }
    match listening {
        Some(l) if !l.ip().is_unspecified() => l.to_string(),
        _ if !machine.is_empty() => format!("{machine}:{port}"),
        _ => SocketAddr::from(([127, 0, 0, 1], port)).to_string(),
    }
}

fn capability_name(value: i32) -> &'static str {
    CAPABILITIES.iter().find(|(_, c)| *c as i32 == value).map_or("unknown", |(n, _)| n)
}

const CAPABILITIES: [(&str, Capability); 10] = [
    ("screen-capture", Capability::ScreenCapture),
    ("global-shortcut", Capability::GlobalShortcut),
    ("notify", Capability::Notify),
    ("file-pick", Capability::FilePick),
    ("input-injection", Capability::InputInjection),
    ("window-control", Capability::WindowControl),
    ("assistive-technology", Capability::AssistiveTechnology),
    ("microphone", Capability::Microphone),
    ("clipboard-history", Capability::ClipboardHistory),
    ("theme", Capability::Theme),
];

fn vp_role(role: i32) -> &'static str {
    use pw_proto::common::WindowRole;
    match WindowRole::try_from(role) {
        Ok(WindowRole::Dialog) => "dialog",
        Ok(WindowRole::Utility) => "utility",
        Ok(WindowRole::Popup) => "popup",
        Ok(WindowRole::Tooltip) => "tooltip",
        _ => "window",
    }
}

/// A screenshot (BGRX or premultiplied BGRA) as an RGBA PNG.
fn save_png(shot: &vp::Screenshot, file: &PathBuf) -> Result<()> {
    let (w, h) = (shot.width as usize, shot.height as usize);
    if shot.pixels.len() != w * h * 4 {
        bail!("a screenshot of {} bytes for {w}x{h}", shot.pixels.len());
    }
    let opaque = shot.format != PixelFormat::Bgra8888Premultiplied.to_wire_value();
    let rgba: Vec<u8> = shot.pixels.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0], if opaque { 255 } else { p[3] }]).collect();
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(std::fs::File::create(file)?), shot.width, shot.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(&rgba)?;
    Ok(())
}

#[cfg(test)]
mod script_tests {
    use super::*;

    #[test]
    fn a_pairing_link_names_the_host_as_the_browser_reaches_it() {
        let local = SocketAddr::from(([127, 0, 0, 1], 4433));
        let tailnet: SocketAddr = "100.64.1.2:4433".parse().unwrap();
        let any: SocketAddr = "0.0.0.0:5000".parse().unwrap();
        // Connected from elsewhere: that address.
        assert_eq!(link_address(None, tailnet, None, "box"), "100.64.1.2:4433");
        // On the host's machine: where it listens, unless that's anywhere.
        assert_eq!(link_address(None, local, Some(tailnet), "box"), "100.64.1.2:4433");
        assert_eq!(link_address(None, local, Some(any), "box"), "box:5000");
        assert_eq!(link_address(None, local, None, ""), "127.0.0.1:4433");
        // Given: as given, with the host's port if it has none.
        assert_eq!(link_address(Some("box.tail1234.ts.net"), local, Some(any), "box"), "box.tail1234.ts.net:5000");
        assert_eq!(link_address(Some("box:7000"), local, Some(any), "box"), "box:7000");
        assert_eq!(link_address(Some("192.168.1.9"), local, None, "box"), "192.168.1.9:4433");
        assert_eq!(link_address(Some("fd7a:115c::5"), local, None, "box"), "[fd7a:115c::5]:4433");
        assert_eq!(link_address(Some("[fd7a:115c::5]:9"), local, None, "box"), "[fd7a:115c::5]:9");
    }

    #[test]
    fn typing_and_clicking_are_scripts_of_input() {
        // "Hi" is Shift, H down, H up, Shift up, then I down and up.
        let script = requests(&Command::Type { window: 3, text: "Hi".into() }).unwrap();
        assert_eq!(script.len(), 6);
        let click = requests(&Command::Click { window: 3, x: 1.0, y: 2.0, button: 0 }).unwrap();
        assert_eq!(click.len(), 3, "move, press, release");
    }
}
