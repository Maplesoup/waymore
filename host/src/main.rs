//! The session host. Apps connect on a Unix socket (AP); viewers connect over
//! QUIC (VP). Composition root only: configuration and wiring.
//!
//!     pw-host                       # viewers on this machine only
//!     pw-host --listen 0.0.0.0:4433 # viewers on the network (no device auth until Stage 2)

use std::{net::SocketAddr, path::PathBuf};

use anyhow::Context;
use clap::Parser;

#[derive(Parser)]
struct Args {
    /// Where viewers connect (QUIC).
    #[arg(long, default_value_t = SocketAddr::from(([127, 0, 0, 1], pw_quic::DEFAULT_PORT)))]
    listen: SocketAddr,
    /// Where apps connect [default: $POST_WAYLAND_SOCKET or $XDG_RUNTIME_DIR/post-wayland/host.sock].
    #[arg(long)]
    socket: Option<PathBuf>,
    /// Where to write the certificate viewers pin [default: $XDG_RUNTIME_DIR/post-wayland/host-cert.der].
    #[arg(long)]
    cert: Option<PathBuf>,
    /// zstd level for frame payloads.
    #[arg(long, default_value_t = 1)]
    zstd_level: i32,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let args = Args::parse();
    let socket = args.socket.or_else(pw_ap_socket::default_socket_path).context("no socket path: pass --socket or set XDG_RUNTIME_DIR")?;
    let cert = args.cert.or_else(pw_quic::default_cert_path).context("no certificate path: pass --cert or set XDG_RUNTIME_DIR")?;

    let (sink, events) = pw_session_shell::channel();
    let (apps, accept_apps) = pw_ap_socket::bind(&socket, sink.clone()).with_context(|| format!("listening on {}", socket.display()))?;
    let viewers = pw_quic::server::listen(args.listen, &cert, sink).context("listening for viewers")?;
    tracing::info!(viewers = %viewers.local_addr, apps = %socket.display(), cert = %cert.display(), "host ready");
    tokio::spawn(accept_apps);
    tokio::spawn(viewers.accept);
    let session = pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(args.zstd_level)?, apps.shared_memory())
        .with_audio(pw_codec_opus::Opus);
    pw_session_shell::run(session, events, apps, viewers.server).await;
    Ok(())
}
