//! The session host. Apps connect on a Unix socket (AP); viewers connect over
//! QUIC (VP), or on this machine over a Unix socket of their own (local VP).
//! Composition root only: configuration and wiring.
//!
//!     pw-host                       # viewers on this machine only
//!     pw-host --listen 0.0.0.0:4433 # viewers on the network (paired devices only)
//!
//! Browsers load the web viewer's page from the same address over HTTPS
//! (TCP), when the page is found: `hostctl pair --web` makes a link to it.

use std::{net::SocketAddr, path::PathBuf};

use anyhow::Context;
use clap::Parser;

#[derive(Parser)]
struct Args {
    /// Where viewers connect (QUIC), and browsers load the web viewer's page
    /// (HTTPS).
    #[arg(long, default_value_t = SocketAddr::from(([127, 0, 0, 1], pw_quic::DEFAULT_PORT)))]
    listen: SocketAddr,
    /// The web viewer's page (scripts/web.sh builds it) [default: `web`
    /// beside the directory this program is in (target/web for a build
    /// here), else /usr/share/post-wayland/web]; `off` for none.
    #[arg(long)]
    web_page: Option<PathBuf>,
    /// Where viewers on this machine connect without QUIC [default:
    /// $XDG_RUNTIME_DIR/post-wayland/viewer.sock]; `off` for none.
    #[arg(long)]
    local_viewers: Option<PathBuf>,
    /// Where apps connect [default: $POST_WAYLAND_SOCKET or $XDG_RUNTIME_DIR/post-wayland/host.sock].
    #[arg(long)]
    socket: Option<PathBuf>,
    /// Where to write the certificate viewers pin [default: $XDG_RUNTIME_DIR/post-wayland/host-cert.der].
    #[arg(long)]
    cert: Option<PathBuf>,
    /// Where files pasted or dropped from devices are pulled to, a folder
    /// per host (draft 47) [default: $XDG_CACHE_HOME/post-wayland/transfers];
    /// `off` for none (apps get the device's own paths, as before, and
    /// apps' copied files aren't served to devices, draft 48).
    #[arg(long)]
    transfers: Option<PathBuf>,
    /// zstd level for frame payloads.
    #[arg(long, default_value_t = 1)]
    zstd_level: i32,
    /// Frames as datagrams with forward error correction (off: every frame
    /// on its window's stream, for comparison).
    #[arg(long, default_value = "on", value_parser = ["on", "off"])]
    fec: String,
    /// Cap bytes in flight by the measured delivery rate, and pace frames by
    /// it (off: the congestion window alone, for comparison).
    #[arg(long, default_value = "on", value_parser = ["on", "off"])]
    rate_control: String,
    /// How windows are coded: lossless, switching to H.264 while the path is
    /// too slow (auto); lossless only (zstd); or H.264 always (h264).
    #[arg(long, default_value = "auto", value_parser = ["auto", "zstd", "h264"])]
    codec: String,
    /// The QP lossy frames start from (0-51, lower is finer).
    #[arg(long, default_value_t = 22)]
    h264_qp: u32,
    /// Let apps share GPU buffers, read on the GPU (off: apps share memory,
    /// for comparison).
    #[arg(long, default_value = "on", value_parser = ["on", "off"])]
    gpu_buffers: String,
    /// Admit only paired viewer devices (this user's own on this machine pair
    /// themselves; others with a code from `hostctl pair`). Off: any client
    /// that can reach the host, as before draft 14 (a client checks the
    /// host's certificate; the host checks nothing).
    #[arg(long, default_value = "on", value_parser = ["on", "off"])]
    devices: String,
    /// The permission prompt (`pw-prompt`, beside this program or on PATH),
    /// run as the host's own client so apps' capability requests can be
    /// answered on the driving viewer.
    #[arg(long, default_value = "on", value_parser = ["on", "off"])]
    prompt: String,
    /// Grant an app id a capability at setup, remembered like any grant
    /// (e.g. `--grant org.gnome.Orca=assistive-technology`, so a screen
    /// reader needs no visual prompt, decision 19). Repeatable.
    #[arg(long = "grant", value_name = "APP_ID=CAPABILITY")]
    grants: Vec<String>,
}

/// 32 bytes from the operating system's random source.
fn random_bytes() -> anyhow::Result<[u8; 32]> {
    use std::io::Read;
    let mut bytes = [0; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let args = Args::parse();
    let socket = args.socket.or_else(pw_ap_socket::default_socket_path).context("no socket path: pass --socket or set XDG_RUNTIME_DIR")?;
    let cert = args.cert.or_else(pw_quic::default_cert_path).context("no certificate path: pass --cert or set XDG_RUNTIME_DIR")?;

    // Device identity first: the local proof must be in place before anything
    // can connect (hostrun starts a viewer as soon as the app socket answers).
    // What outlives the host: paired devices and capability grants.
    let state = pw_device_file::default_dir().context("no place for the host's state: set HOME or XDG_STATE_HOME")?;
    let mut grants = pw_device_file::load_grants(&state.join("grants"));
    for g in &args.grants {
        let (app_id, name) = g.split_once('=').with_context(|| format!("--grant {g}: APP_ID=CAPABILITY"))?;
        let capability = pw_permissions::by_name(name).with_context(|| format!("--grant {g}: no capability {name:?}"))?;
        if !grants.iter().any(|g| g.app_id == app_id && g.capability == capability) {
            grants.push(pw_session::Grant::lasting(app_id, capability));
        }
    }
    let permissions = pw_session::Permissions::new(grants);
    let identity = if args.devices == "on" {
        let proof = random_bytes()?;
        let proof_path = pw_quic::device::default_local_proof_path().context("no XDG_RUNTIME_DIR for the local proof")?;
        pw_quic::device::write_local_proof(&proof_path, &proof)?;
        let identity = pw_session::Identity::new(pw_device_file::load(&state.join("devices")), random_bytes()?, proof);
        tracing::info!(paired = identity.devices().len(), state = %state.display(), "admitting paired devices");
        Some(identity)
    } else {
        None
    };
    let records = pw_device_file::load_records(&state.join("records"));
    let mut store = pw_device_file::StateFiles::new(state.clone());
    let transfers = match args.transfers.or_else(pw_device_file::default_transfers) {
        // Made at the first transfer.
        Some(base) if base.as_os_str() != "off" => Some(pw_device_file::TransferDir::for_this_host(&base)),
        _ => None,
    };
    let transfers_root = transfers.as_ref().and_then(|t| t.root().to_str().map(str::to_string));
    if !args.grants.is_empty() {
        use pw_session::ports::HostStore;
        store.store_grants(&permissions.lasting());
    }
    let (sink, events) = pw_session_shell::channel();
    let (apps, accept_apps) = pw_ap_socket::bind_with(&socket, sink.clone(), args.gpu_buffers == "on")
        .with_context(|| format!("listening on {}", socket.display()))?;
    let options = pw_quic::server::ServerOptions {
        new_coder: pw_fec_rs::ReedSolomon::default,
        sender: pw_transport::SenderConfig { fec: args.fec == "on", rate_control: args.rate_control == "on", ..Default::default() },
    };
    // The host's own key, kept across restarts: devices that trust it keep trusting it.
    let key = pw_quic::trust::HostKey::load_or_create(&state).context("the host's key")?;
    let fingerprint = pw_quic::trust::fingerprint_text(&key.fingerprint());
    let local = match args.local_viewers {
        Some(p) if p.as_os_str() == "off" => None,
        Some(p) => Some(p),
        None => pw_vp_local::default_path(),
    };
    let (local_viewers, accept_local) = match &local {
        Some(path) => {
            let (port, accept) =
                pw_vp_local::listen(path, sink.clone()).with_context(|| format!("listening for local viewers on {}", path.display()))?;
            (Some(port), Some(accept))
        }
        None => (None, None),
    };
    let viewers = pw_quic::server::listen_with(args.listen, &key, &cert, sink, options).context("listening for viewers")?;
    tracing::info!(viewers = %viewers.local_addr, apps = %socket.display(), cert = %cert.display(), %fingerprint, "host ready");
    // Where viewers reach it, beside the certificate, for launchers (hostrun --ssh).
    if let Some(dir) = cert.parent() {
        let _ = std::fs::write(dir.join("host-listen"), viewers.local_addr.to_string());
    }
    tokio::spawn(accept_apps);
    if args.prompt == "on" {
        let beside = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join("pw-prompt"))).filter(|p| p.exists());
        let prompt = beside.unwrap_or_else(|| PathBuf::from("pw-prompt"));
        pw_ap_socket::run_system_client(prompt, socket.clone(), apps.system_clients());
    }
    let page_dir = match args.web_page {
        Some(p) if p.as_os_str() == "off" => None,
        Some(p) => Some(p),
        None => std::env::current_exe()
            .ok()
            .and_then(|e| Some(e.parent()?.parent()?.join("web")))
            .into_iter()
            .chain([PathBuf::from("/usr/share/post-wayland/web")])
            .find(|d| d.join("index.html").exists()),
    };
    if let Some(dir) = page_dir {
        let page = pw_quic::page::Page::load(&dir).with_context(|| format!("the web viewer's page in {}", dir.display()))?;
        let serving =
            pw_quic::page::serve(viewers.local_addr, &key, viewers.web.clone(), page).await.context("serving the web viewer's page")?;
        tracing::info!(page = %serving.local_addr, dir = %dir.display(), "the web viewer's page (https)");
        tokio::spawn(serving.accept);
    }
    tokio::spawn(viewers.accept);
    if let Some(accept) = accept_local {
        tracing::info!(local = %local.as_deref().unwrap_or(std::path::Path::new("")).display(), "local viewers");
        tokio::spawn(accept);
    }
    let mode = match args.codec.as_str() {
        "zstd" => pw_session::CodecMode::Lossless,
        "h264" => pw_session::CodecMode::Lossy,
        _ => pw_session::CodecMode::Auto,
    };
    let video = pw_codec_ffmpeg::FfmpegH264 { qp: args.h264_qp, device: None };
    let session = pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(args.zstd_level)?, apps.shared_memory())
        .with_video(video, mode)
        .with_audio(pw_codec_opus::Opus)
        .with_token_key(random_bytes()?)
        .with_gpu_formats(apps.gpu_formats())
        .with_permissions(permissions);
    let session = match records {
        Some((theme, settings)) => session.with_records(theme, settings),
        None => session,
    };
    let session = match identity {
        Some(identity) => session.with_identity(identity),
        None => session,
    };
    let (session, store) = match (transfers, transfers_root) {
        (Some(dir), Some(root)) => {
            (session.with_transfers(root, pw_files::Limits::default()).with_file_serving(), store.with_transfers(dir))
        }
        _ => (session, store),
    };
    let viewers = pw_session::ports::Joined(viewers.server, local_viewers.unwrap_or_default());
    pw_session_shell::run_with_store(session, events, apps, viewers, store).await;
    Ok(())
}
