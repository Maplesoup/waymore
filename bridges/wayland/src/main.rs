//! The Wayland bridge: runs Wayland apps against the host. A separate process
//! that speaks AP like any app (decision 3: legacy is wrapped by a bridge,
//! never added to the core).
//!
//!     pw-bridge-wayland -- foot
//!     pw-bridge-wayland --scale 1.5 -- chromium --ozone-platform=wayland
//!     pw-bridge-wayland --wayland-socket waymore-0     # serve any app started with WAYLAND_DISPLAY=waymore-0

mod a11y;
mod actions;
mod audio;
mod bridge;
mod bus;
mod capture;
mod cast;
mod clipboard;
mod cursor;
mod gpu;
mod icons;
mod layout;
mod settings;
mod status;
mod text_input;
mod x11;

use std::path::PathBuf;

use clap::Parser;

#[derive(Parser)]
struct Args {
    /// The host's AP socket [default: $POST_WAYLAND_SOCKET or $XDG_RUNTIME_DIR/post-wayland/host.sock].
    #[arg(long)]
    socket: Option<PathBuf>,
    /// The Wayland socket apps connect to, a name in $XDG_RUNTIME_DIR [default: the first free wayland-N].
    #[arg(long)]
    wayland_socket: Option<String>,
    /// Output scale offered to apps.
    #[arg(long, default_value_t = 1.0)]
    scale: f64,
    /// XKB layout, variant and options, until the driving viewer sends its
    /// layout table (decision 23), and again if it sends an empty one.
    #[arg(long, default_value = "us")]
    kb_layout: String,
    #[arg(long, default_value = "")]
    kb_variant: String,
    #[arg(long)]
    kb_options: Option<String>,
    /// Apps' own key repeat: delay in ms and rate per second. Off by default
    /// (rate 0): the viewer repeats held keys (decision 23), since an app
    /// repeating them runs on when a release arrives late.
    #[arg(long, default_value_t = 500)]
    repeat_delay: i32,
    #[arg(long, default_value_t = 0)]
    repeat_rate: i32,
    /// Run X11 apps too (rootless Xwayland on a free display).
    #[arg(long, default_value = "on", value_parser = ["on", "off"])]
    x11: String,
    /// Carry apps' sound to the session (a PipeWire of the bridge's own,
    /// which apps it launches play to).
    #[arg(long, default_value = "on", value_parser = ["on", "off"])]
    audio: String,
    /// Give apps a session bus of the bridge's own, which carries their
    /// notifications to the session and forwards the desktop's services.
    #[arg(long, default_value = "on", value_parser = ["on", "off"])]
    bus: String,
    /// Another desktop service (a D-Bus name) to forward to apps' bus.
    #[arg(long = "forward")]
    forward: Vec<String>,
    /// A command to launch inside the bridge, e.g. `-- foot`.
    #[arg(last = true)]
    command: Vec<String>,
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,smithay=warn".into()))
        .init();
    let args = Args::parse();
    let options = bridge::Options {
        socket: args.socket,
        wayland_socket: args.wayland_socket,
        scale: args.scale,
        kb_layout: args.kb_layout,
        kb_variant: args.kb_variant,
        kb_options: args.kb_options.filter(|o| !o.is_empty()),
        repeat_delay: args.repeat_delay,
        repeat_rate: args.repeat_rate,
        x11: args.x11 == "on",
        audio: args.audio == "on",
        bus: args.bus == "on",
        forward: args.forward,
    };
    bridge::run(options, args.command)
}
