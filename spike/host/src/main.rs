//! Stage 0 spike host. THROWAWAY.
//!
//!     spike-host -- foot
//!
//! starts a headless compositor, launches `foot` inside it, and serves its
//! window to one viewer over QUIC.

mod compositor;
mod net;
mod text_input;

use std::{net::SocketAddr, path::PathBuf};

use anyhow::Result;
use clap::Parser;
use smithay::reexports::calloop::channel;

#[derive(Parser)]
struct Args {
    /// Address the QUIC endpoint listens on.
    #[arg(long, default_value_t = SocketAddr::from(([0, 0, 0, 0], spike_proto::DEFAULT_PORT)))]
    listen: SocketAddr,
    /// Where to write the self-signed certificate the viewer pins.
    #[arg(long)]
    cert: Option<PathBuf>,
    /// Send every frame on the reliable stream only (no FEC-coded datagrams).
    #[arg(long)]
    no_fast_path: bool,
    /// Target chance per frame of losing more FEC symbols than it has repairs
    /// (then it's NACKed and resent). Repairs are sized from the measured loss rate.
    #[arg(long, default_value_t = 1e-3)]
    fec_target: f64,
    /// How window frames are encoded.
    #[arg(long, value_enum, default_value = "auto")]
    codec: net::VideoCodec,
    /// zstd compression level for the zstd codec.
    #[arg(long, default_value_t = 1)]
    zstd_level: i32,
    /// Constant QP for the H.264 codec (lower is sharper and bigger).
    #[arg(long, default_value_t = 22)]
    h264_qp: u32,
    /// QUIC congestion controller for host -> viewer traffic.
    #[arg(long, value_enum, default_value = "bbr")]
    congestion: spike_proto::Congestion,
    /// Don't limit unacknowledged frames to the congestion window.
    #[arg(long)]
    no_backpressure: bool,
    /// Output scale offered to apps (match the viewer's monitor, e.g. 1.5).
    #[arg(long, default_value_t = 1.0)]
    scale: f64,
    /// XKB keyboard layout, variant and options (match the viewer's desktop).
    #[arg(long, default_value = "us")]
    kb_layout: String,
    #[arg(long, default_value = "")]
    kb_variant: String,
    #[arg(long)]
    kb_options: Option<String>,
    /// Key repeat delay in ms and rate per second.
    #[arg(long, default_value_t = 200)]
    repeat_delay: i32,
    #[arg(long, default_value_t = 25)]
    repeat_rate: i32,
    /// Read GPU apps' dmabufs with the CPU instead of importing them through
    /// VA-API (for comparing the two paths).
    #[arg(long)]
    no_gpu_import: bool,
    /// Launch the command when the first viewer attaches, not at start.
    #[arg(long)]
    launch_on_attach: bool,
    /// Command to launch inside the session, e.g. `-- foot`.
    #[arg(last = true)]
    command: Vec<String>,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,smithay=warn".into()),
        )
        .init();
    let args = Args::parse();

    let (to_net, from_compositor) = tokio::sync::mpsc::unbounded_channel();
    let (to_compositor, from_net) = channel::channel();
    let config = net::Config {
        listen: args.listen,
        cert_path: args.cert.unwrap_or_else(spike_proto::default_cert_path),
        codec: args.codec,
        zstd_level: args.zstd_level,
        h264_qp: args.h264_qp,
        fast_path: !args.no_fast_path,
        fec_target: args.fec_target,
        congestion: args.congestion,
        backpressure: !args.no_backpressure,
    };
    net::spawn(config, from_compositor, to_compositor);
    let options = compositor::Options {
        scale: args.scale,
        kb_layout: args.kb_layout,
        kb_variant: args.kb_variant,
        kb_options: args.kb_options.filter(|o| !o.is_empty()),
        repeat_delay: args.repeat_delay,
        repeat_rate: args.repeat_rate,
        launch_on_attach: args.launch_on_attach,
        gpu_encode: matches!(args.codec, net::VideoCodec::H264),
        gpu_import: !args.no_gpu_import,
    };
    compositor::run(to_net, from_net, args.command, options)
}
