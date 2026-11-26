//! Stage 0 spike host. THROWAWAY.
//!
//!     spike-host -- foot
//!
//! starts a headless compositor, launches `foot` inside it, and serves its
//! window to one viewer over QUIC.

mod compositor;
mod net;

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
    /// Don't send small frames as duplicated datagrams (reliable stream only).
    #[arg(long)]
    no_fast_path: bool,
    /// zstd compression level for the software codec.
    #[arg(long, default_value_t = 1)]
    zstd_level: i32,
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
        zstd_level: args.zstd_level,
        fast_path: !args.no_fast_path,
    };
    net::spawn(config, from_compositor, to_compositor);
    compositor::run(to_net, from_net, args.command)
}
