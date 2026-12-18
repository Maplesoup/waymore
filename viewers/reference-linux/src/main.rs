//! The reference windowed viewer: each remote window as a native window on
//! the local desktop, or (`--desktop`) the whole session as one full-screen
//! desktop laid out by the session layout. Composition root only:
//! configuration and wiring.
//!
//!     pw-viewer                                    # the host on this machine
//!     pw-viewer --connect 192.0.2.5:4433 --fingerprint 3f2a-… --pair CODE   # once, from another machine
//!     pw-viewer --connect 192.0.2.5:4433                                     # from then on
//!     pw-viewer --desktop
//!     pw-viewer --local                            # the host on this machine, over its Unix socket
//!     pw-viewer --connect 192.0.2.5:4433 --check   # can QUIC get there? (says what's in the way if not)

use std::{net::SocketAddr, path::PathBuf};

use anyhow::Context;
use clap::Parser;

#[derive(Parser)]
struct Args {
    /// The host's VP address.
    #[arg(long, default_value_t = SocketAddr::from(([127, 0, 0, 1], pw_quic::DEFAULT_PORT)))]
    connect: SocketAddr,
    /// Attach to the host on this machine over its local socket (no QUIC or
    /// TLS; the kernel vouches for the user), by default
    /// $XDG_RUNTIME_DIR/post-wayland/viewer.sock.
    #[arg(long, conflicts_with_all = ["cert", "fingerprint", "pair"])]
    local: bool,
    /// The local socket, with --local.
    #[arg(long, value_name = "SOCKET", requires = "local")]
    local_socket: Option<PathBuf>,
    /// The host's certificate (DER) [default: the fingerprint given or
    /// remembered for this address, else $XDG_RUNTIME_DIR/post-wayland/host-cert.der].
    #[arg(long)]
    cert: Option<PathBuf>,
    /// The host's fingerprint, as `hostctl pair` shows it there (remembered
    /// for this address from then on).
    #[arg(long, conflicts_with = "cert")]
    fingerprint: Option<String>,
    /// This viewer's name, shown to the host.
    #[arg(long, default_value = "reference-linux")]
    name: String,
    /// Audio: play it while this viewer is the one in use (driving), always,
    /// or never (decision 20).
    #[arg(long, value_enum, default_value_t = Audio::Driving)]
    audio: Audio,
    /// Let the session hear this device's microphone while you drive it and
    /// an app granted the microphone listens (draft 17). Off unless given.
    #[arg(long)]
    microphone: bool,
    /// Don't show apps' notifications through the desktop's notification
    /// service (they wait at the host instead).
    #[arg(long)]
    no_notifications: bool,
    /// Pair this device with a code from `hostctl pair` on a device that
    /// controls the session (needed once, from another machine).
    #[arg(long)]
    pair: Option<String>,
    /// The host's local proof [default: $XDG_RUNTIME_DIR/post-wayland/local-proof]
    /// (hostrun --ssh brings a remote host's over SSH).
    #[arg(long)]
    proof_file: Option<std::path::PathBuf>,
    /// Desktop mode: the whole session in one full-screen window, laid out
    /// by the session layout (this viewer its authority while you use it).
    #[arg(long)]
    desktop: bool,
    /// Another person: your input reaches apps as a seat of your own, with
    /// your own focus and keys held, so you and whoever else is attached can
    /// type into different windows at once. You don't take the session over
    /// from them (draft 29).
    #[arg(long)]
    own_seat: bool,
    /// Non-visual: accessibility trees, input and audio, and no pictures
    /// (draft 42), for a screen reader or braille display on a poor link.
    /// Windows are shown plain, in the theme's background; the desktop's
    /// screen reader reads them and they take input as ever.
    #[arg(long, conflicts_with = "desktop")]
    non_visual: bool,
    /// Only check that the host can be reached over QUIC, and say what's in
    /// the way if not (exit status 1); attaches nothing and pairs nothing.
    #[arg(long, conflicts_with_all = ["local", "pair", "desktop"])]
    check: bool,
}

/// How this viewer reaches the host.
#[derive(Clone)]
enum Route {
    Quic(std::sync::Arc<pw_quic::client::Client<pw_fec_rs::ReedSolomon>>, SocketAddr),
    Local(PathBuf),
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Audio {
    Driving,
    Always,
    Off,
}

/// `$XDG_RUNTIME_DIR/post-wayland/viewer.lock`, locked shared: any number
/// of viewers hold it; a launcher that can lock it exclusively knows none runs.
fn viewer_lock() -> Option<std::fs::File> {
    let dir = std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join("post-wayland");
    std::fs::create_dir_all(&dir).ok()?;
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("viewer.lock")).ok()?;
    file.lock_shared().ok()?;
    Some(file)
}

/// `--check`: one handshake with the host and a probe beside it
/// (`pw_quic::check`), remembering nothing.
fn check(args: &Args) -> anyhow::Result<()> {
    let known_hosts = pw_quic::device::default_device_dir().map(|dir| pw_quic::trust::known_hosts_path(&dir));
    let recall = if args.fingerprint.is_some() { None } else { known_hosts.as_deref() };
    let trust = pw_quic::trust::resolve(args.connect, args.cert.as_deref(), args.fingerprint.as_deref(), recall)?;
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let found = runtime.block_on(pw_quic::check::check(args.connect, &trust, std::time::Duration::from_secs(5)));
    println!("{}", found.explain(args.connect));
    if !found.reached() {
        std::process::exit(1);
    }
    Ok(())
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let args = Args::parse();
    if args.check {
        return check(&args);
    }
    // Held shared while this viewer runs, so a launcher (hostrun) can tell one is.
    let _running = viewer_lock();
    // This device's own certificate (made on first use), the host it trusts,
    // and the host's local proof if it runs here as this user.
    let local = match (args.local, args.local_socket.clone()) {
        (false, _) => None,
        (true, Some(path)) => Some(path),
        (true, None) => Some(pw_vp_local::default_path().context("no XDG_RUNTIME_DIR for the local socket")?),
    };
    let route = match local {
        Some(path) => Route::Local(path),
        None => {
            let device_dir = pw_quic::device::default_device_dir().context("no place for this device's certificate: set HOME")?;
            let known_hosts = pw_quic::trust::known_hosts_path(&device_dir);
            let trust = pw_quic::trust::resolve(args.connect, args.cert.as_deref(), args.fingerprint.as_deref(), Some(&known_hosts))?;
            let device = pw_quic::device::DeviceCert::load_or_create(&device_dir)?;
            // One client for every connection: reconnects resume with 0-RTT.
            let client = pw_quic::client::Client::trusting(&trust, Some(&device), pw_fec_rs::ReedSolomon::default)?;
            Route::Quic(std::sync::Arc::new(client), args.connect)
        }
    };
    // The proof given, else this machine's host's: over the local socket, or
    // to a host on this machine only (another machine's must never learn it).
    let proof = match (&args.proof_file, &route) {
        (Some(path), _) => pw_quic::device::read_local_proof(path),
        (None, Route::Local(_)) => {
            pw_quic::device::default_local_proof_path().map(|p| pw_quic::device::read_local_proof(&p)).unwrap_or_default()
        }
        (None, Route::Quic(_, addr)) => pw_quic::device::local_proof_for(*addr),
    };
    let (ui_tx, ui_rx) = tokio::sync::mpsc::unbounded_channel();
    if args.audio == Audio::Always {
        ui_tx.send(pw_viewer_sdk::UiEvent::AudioPreference { always: true })?;
    }
    let speaker = match args.audio {
        Audio::Off => None,
        _ => pw_audio_cpal::CpalSpeaker::open(pw_codec_opus::Opus).inspect_err(|e| tracing::warn!(error = %e, "no audio")).ok(),
    };
    // The microphone, only if asked for: its packets go through the UI channel.
    let speaker = match (speaker, args.microphone) {
        (Some(s), true) => {
            use pw_audio::AudioCodec;
            let mic = ui_tx.clone();
            Some(s.with_microphone(pw_codec_opus::Opus.encoder(pw_audio::PLAY_RATE, 1)?, move |packet| {
                let _ = mic.send(pw_viewer_sdk::UiEvent::Microphone(packet));
            }))
        }
        (speaker, _) => speaker,
    };
    let appearance = ui_tx.clone();
    let (notifier, notifications) = pw_desktop_window::notify::Notifier::new(ui_tx.clone());
    let notify = !args.no_notifications;
    // Desktop mode: the native window's events pass through the canvas's
    // translator on their way to the shell.
    let (backend_tx, mut backend_rx) = tokio::sync::mpsc::unbounded_channel();
    let canvas = pw_desktop_window::desktop_mode::canvas(ui_tx.clone());
    let to_backend = if args.desktop { backend_tx } else { ui_tx };
    // Apps' copied files pasted on the device are pulled here first (draft
    // 48): a folder per viewer process, made at the first.
    let transfers = pw_device_file::default_transfers().map(|base| pw_device_file::TransferDir::for_this_host(&base));
    let transfers_root = transfers.as_ref().and_then(|t| t.root().to_str().map(str::to_string));
    pw_desktop_window::run(to_backend, move |mut presenter| {
        if notify {
            presenter.set_notifier(notifier);
        }
        if let Some(mut dir) = transfers {
            presenter.set_file_store(Box::new(move |op| dir.apply(op)));
        }
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("a tokio runtime");
            let quit = presenter.clone();
            // The desktop's light or dark, for a theme that follows the device.
            runtime.spawn(pw_desktop_window::appearance::watch(appearance));
            if notify {
                runtime.spawn(notifications);
            }
            let result: anyhow::Result<()> = runtime.block_on(async {
                let connect = move || {
                    let route = route.clone();
                    async move {
                        Ok::<_, anyhow::Error>(match route {
                            Route::Quic(client, addr) => {
                                let host = client.connect(addr).await?;
                                pw_viewer_shell::HostChannels {
                                    incoming: host.incoming,
                                    datagrams: host.datagrams,
                                    outgoing: host.outgoing,
                                    shared: None,
                                }
                            }
                            Route::Local(path) => {
                                let host =
                                    pw_vp_local::connect(&path).await.with_context(|| format!("connecting to {}", path.display()))?;
                                pw_viewer_shell::HostChannels {
                                    incoming: host.incoming,
                                    datagrams: host.datagrams,
                                    outgoing: host.outgoing,
                                    shared: Some(Box::new(host.shared)),
                                }
                            }
                        })
                    }
                };
                let mut viewer = pw_viewer_sdk::Viewer::with_video(pw_codec_zstd::Zstd::new(1)?, pw_codec_ffmpeg::FfmpegH264::default());
                viewer.set_text_measure(Box::new(presenter.fonts()));
                viewer.set_credentials(proof, args.pair.unwrap_or_default());
                viewer.set_own_seat(args.own_seat);
                viewer.set_non_visual(args.non_visual);
                if let Some(root) = transfers_root.clone() {
                    viewer.set_transfers(root, pw_files::Limits::default());
                }
                if args.desktop {
                    viewer.set_desktop_mode(true);
                    let (shell_tx, translated) = (canvas.lock().unwrap().shell(), canvas.clone());
                    tokio::spawn(async move {
                        while let Some(event) = backend_rx.recv().await {
                            for e in translated.lock().unwrap().translate(event) {
                                let _ = shell_tx.send(e);
                            }
                        }
                    });
                    let desktop = pw_desktop_window::desktop_mode::DesktopMode::new(presenter, canvas);
                    pw_viewer_shell::run_reconnecting(viewer, &args.name, connect, ui_rx, desktop, speaker).await?;
                } else {
                    pw_viewer_shell::run_reconnecting(viewer, &args.name, connect, ui_rx, presenter, speaker).await?;
                }
                Ok(())
            });
            if let Err(e) = result {
                tracing::error!(error = %e, "viewer stopped");
            }
            quit.quit();
        });
    })?;
    Ok(())
}
