//! The reference windowed viewer for Windows: each remote window as a
//! native window on the Windows desktop, or (`--desktop`) the whole session
//! as one full-screen desktop laid out by the session layout. Composition
//! root only: configuration and wiring.
//!
//!     pw-viewer-windows --connect 192.0.2.5:4433 --fingerprint 3f2a-… --pair CODE   # once
//!     pw-viewer-windows --connect 192.0.2.5:4433                                     # from then on
//!     pw-viewer-windows --connect 192.0.2.5:4433 --desktop
//!     pw-viewer-windows --connect 192.0.2.5:4433 --check   # can QUIC get there?
//!
//! Apps' actions (draft 49) are their taskbar buttons' jump lists' tasks,
//! which run this viewer again with `--action APP ACTION`: handed to the
//! viewer already running with the same arguments, else run as it.
//!
//! Unlike the Linux viewer: lossy windows are decoded by Windows' own H.264
//! decoder (Media Foundation; without it, the Hello says no lossy frames and
//! the host keeps every window lossless), lossless ones and sound in pure
//! Rust (ruzstd, opus-pure); apps' notifications are Windows' toasts; the
//! desktop's light or dark comes from Windows through winit.
//! The device's certificate and remembered hosts are in `%APPDATA%\post-wayland`.

use std::{net::SocketAddr, path::PathBuf};

use anyhow::Context;
use clap::Parser;

#[derive(Parser)]
struct Args {
    /// The host's VP address.
    #[arg(long)]
    connect: SocketAddr,
    /// The host's certificate (DER) [default: the fingerprint given or
    /// remembered for this address].
    #[arg(long)]
    cert: Option<PathBuf>,
    /// The host's fingerprint, as `hostctl pair` shows it there (remembered
    /// for this address from then on).
    #[arg(long, conflicts_with = "cert")]
    fingerprint: Option<String>,
    /// This viewer's name, shown to the host.
    #[arg(long, default_value = "reference-windows")]
    name: String,
    /// Audio: play it while this viewer is the one in use (driving), always,
    /// or never (decision 20).
    #[arg(long, value_enum, default_value_t = Audio::Driving)]
    audio: Audio,
    /// Let the session hear this device's microphone while you drive it and
    /// an app granted the microphone listens (draft 17). Off unless given.
    #[arg(long)]
    microphone: bool,
    /// Pair this device with a code from `hostctl pair` on a device that
    /// controls the session (needed once).
    #[arg(long)]
    pair: Option<String>,
    /// Desktop mode: the whole session in one full-screen window, laid out
    /// by the session layout (this viewer its authority while you use it).
    #[arg(long)]
    desktop: bool,
    /// Another person: your input reaches apps as a seat of your own, with
    /// your own focus and keys held (draft 29).
    #[arg(long)]
    own_seat: bool,
    /// Non-visual: accessibility trees, input and audio, and no pictures
    /// (draft 42), for a screen reader (Narrator, NVDA, JAWS) on a poor link.
    #[arg(long, conflicts_with = "desktop")]
    non_visual: bool,
    /// Don't show apps' notifications as Windows' (toasts): they wait at
    /// the host instead.
    #[arg(long)]
    no_notifications: bool,
    /// Only check that the host can be reached over QUIC, and say what's in
    /// the way if not (exit status 1); attaches nothing and pairs nothing.
    #[arg(long, conflicts_with_all = ["pair", "desktop"])]
    check: bool,
    /// Invoke an app's action (draft 49), as its jump list's tasks do:
    /// handed to the viewer already running with these arguments, else
    /// invoked by this one once attached.
    #[arg(long, num_args = 2, value_names = ["APP_ID", "ACTION"], conflicts_with = "check")]
    action: Option<Vec<String>>,
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Audio {
    Driving,
    Always,
    Off,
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
    // A jump list's task: to the viewer already running, if one is.
    let given: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    let relaunch = pw_desktop_window::jump_list::relaunch_args(&given);
    let pending = args.action.as_ref().and_then(|a| Some((a.first()?.clone(), a.get(1)?.clone())));
    if let Some((app_id, action)) = &pending
        && pw_desktop_window::jump_list::pass_on(&relaunch, app_id, action)
    {
        tracing::info!(%app_id, %action, "handed to the viewer already running");
        return Ok(());
    }
    // This device's own certificate (made on first use) and the host it trusts.
    let device_dir = pw_quic::device::default_device_dir().context("no place for this device's certificate: set APPDATA")?;
    let known_hosts = pw_quic::trust::known_hosts_path(&device_dir);
    let trust = pw_quic::trust::resolve(args.connect, args.cert.as_deref(), args.fingerprint.as_deref(), Some(&known_hosts))?;
    let device = pw_quic::device::DeviceCert::load_or_create(&device_dir)?;
    // One client for every connection: reconnects resume with 0-RTT.
    let client = std::sync::Arc::new(pw_quic::client::Client::trusting(&trust, Some(&device), pw_fec_rs::ReedSolomon::default)?);
    let addr = args.connect;
    // Started once: each window's decoder is made as its lossy pictures come.
    let video = pw_codec_mf::MediaFoundation::new();
    let (ui_tx, ui_rx) = tokio::sync::mpsc::unbounded_channel();
    if args.audio == Audio::Always {
        ui_tx.send(pw_viewer_sdk::UiEvent::AudioPreference { always: true })?;
    }
    let speaker = match args.audio {
        Audio::Off => None,
        _ => pw_audio_cpal::CpalSpeaker::open(pw_codec_opus_pure::OpusPure).inspect_err(|e| tracing::warn!(error = %e, "no audio")).ok(),
    };
    // The microphone, only if asked for: its packets go through the UI channel.
    let speaker = match (speaker, args.microphone) {
        (Some(s), true) => {
            use pw_audio::AudioCodec;
            let mic = ui_tx.clone();
            Some(s.with_microphone(pw_codec_opus_pure::OpusPure.encoder(pw_audio::PLAY_RATE, 1)?, move |packet| {
                let _ = mic.send(pw_viewer_sdk::UiEvent::Microphone(packet));
            }))
        }
        (speaker, _) => speaker,
    };
    // Desktop mode: the native window's events pass through the canvas's
    // translator on their way to the shell.
    let (notifier, notifications) = pw_desktop_window::notify::Notifier::new(ui_tx.clone());
    // Apps' actions in their jump lists, and the pipe their tasks reach this viewer on.
    let jump_lists = pw_desktop_window::jump_list::JumpLists::new(ui_tx.clone(), relaunch, pending, args.desktop);
    let notify = !args.no_notifications;
    let (backend_tx, mut backend_rx) = tokio::sync::mpsc::unbounded_channel();
    let canvas = pw_desktop_window::desktop_mode::canvas(ui_tx.clone());
    let to_backend = if args.desktop { backend_tx } else { ui_tx };
    // An app's files pasted here are pulled into a folder of this viewer's
    // own (draft 48).
    let transfers = pw_device_file::default_transfers().map(|base| pw_device_file::TransferDir::for_this_host(&base));
    let transfers_root = transfers.as_ref().and_then(|t| t.uri_root());
    pw_desktop_window::run(to_backend, move |mut presenter| {
        if notify {
            presenter.set_notifier(notifier);
        }
        presenter.set_jump_lists(jump_lists);
        if let Some(mut dir) = transfers {
            presenter.set_file_store(Box::new(move |op| dir.apply(op)));
        }
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("a tokio runtime");
            if notify {
                runtime.spawn(notifications);
            }
            let quit = presenter.clone();
            let result: anyhow::Result<()> = runtime.block_on(async {
                let connect = move || {
                    let client = client.clone();
                    async move {
                        let host = client.connect(addr).await?;
                        Ok::<_, anyhow::Error>(pw_viewer_shell::HostChannels {
                            incoming: host.incoming,
                            datagrams: host.datagrams,
                            outgoing: host.outgoing,
                            shared: None,
                        })
                    }
                };
                let mut viewer = pw_viewer_sdk::Viewer::with_video(pw_codec_ruzstd::Ruzstd::default(), video);
                viewer.set_text_measure(Box::new(presenter.fonts()));
                viewer.set_credentials(Vec::new(), args.pair.unwrap_or_default());
                viewer.set_own_seat(args.own_seat);
                viewer.set_non_visual(args.non_visual);
                if let Some(root) = transfers_root {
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
