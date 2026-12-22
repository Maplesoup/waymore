//! The reference web viewer's composition root (docs/design/web-viewer.md):
//! the viewer SDK's core with a pure-Rust zstd, attached over the browser's
//! WebTransport as this browser's device, its windows panels in the page.
//! Built to WebAssembly by `scripts/web.sh`; `web/` is the page around it.

use wasm_bindgen::prelude::*;

/// Attaches to the host at `host` (`address:port`) whose certificate for
/// browsers has the SHA-256 `cert_hash` (hex), as `name`, putting windows in
/// the element `#root`, and stays attached. `code`, if not empty, is a
/// one-time code that pairs this browser's device key with the host.
/// `desktop`: the session as one desktop filling the page (desktop mode)
/// rather than each window a panel. `non_visual`: no pictures (VP draft 42,
/// docs/design/non-visual-viewer.md), for a screen reader or braille
/// display on a poor link: the windows' panels plain, their trees mirrored
/// as ever. `hash_url`, if not empty, is where the
/// host that served the page says the hash it has browsers pin now (it
/// changes when the host restarts and every 9 to 13 days), asked before
/// every connection, so the page reconnects across both. `command`: what a
/// Mac's Command key is to the session, "control" (its Ctrl, and Control
/// its Super: `pw_viewer_sdk::keys::command_as_control`) or "super" (as
/// it is); anything else, the default: "control" in a browser on a Mac.
// JavaScript's call, positional, is the page's options.
#[allow(clippy::too_many_arguments)]
#[wasm_bindgen]
pub async fn start(
    host: String,
    cert_hash: String,
    name: String,
    code: String,
    desktop: bool,
    non_visual: bool,
    hash_url: String,
    command: String,
) -> Result<(), JsValue> {
    let pinned = std::rc::Rc::new(std::cell::Cell::new(unhex(&cert_hash).ok_or("the host's certificate hash isn't 64 hex digits")?));
    let (ui, ui_rx) = tokio::sync::mpsc::unbounded_channel();
    let mic = ui.clone();
    // Lossy windows decoded by WebCodecs, where the browser has it (the
    // host is told otherwise, and keeps the windows lossless).
    let video = pw_web::video::WebVideo::new(ui.clone());
    let screen = if desktop {
        Presenter::Desktop(pw_web::desktop::WebDesktop::new("root", ui)?)
    } else {
        Presenter::Panels(pw_web::screen::Screen::new("root", ui)?)
    };
    let command = match command.as_str() {
        "control" => Some(true),
        "super" => Some(false),
        _ => None,
    };
    if let Some(on) = command {
        match &screen {
            Presenter::Panels(s) => s.set_command_as_control(on),
            Presenter::Desktop(d) => d.set_command_as_control(on),
        }
    }
    let mut viewer = pw_viewer_sdk::Viewer::with_video(pw_codec_ruzstd::Ruzstd::default(), video);
    // Predictive echo measures text in the browser's fonts.
    viewer.set_text_measure(Box::new(pw_web::echo::WebMeasure));
    viewer.set_credentials(Vec::new(), code);
    // A page can't tell whether a screen reader runs, so it always takes the
    // accessibility trees (decision 18): a few kbit/s while typing.
    let _ = viewer.screen_reader(true);
    // In desktop mode, this viewer may lay the session out (its authority
    // while it's driven).
    viewer.set_desktop_mode(desktop);
    viewer.set_non_visual(non_visual);
    // An app's copied files (draft 48), pulled into the page's memory when
    // the person downloads them.
    viewer.set_transfers(pw_web::downloads::ROOT, pw_web::downloads::limits());
    // The session's audio, decoded by Opus in Rust (libopus won't build
    // here), and the microphone while the session asks, which the browser
    // asks the person for.
    let encoder = pw_audio::AudioCodec::encoder(&pw_codec_opus_pure::OpusPure, pw_audio::PLAY_RATE, 1).map_err(|e| e.to_string())?;
    let speaker = pw_web::speaker::WebSpeaker::open(pw_codec_opus_pure::OpusPure)
        .with_microphone(encoder, move |packet| drop(mic.send(pw_viewer_sdk::UiEvent::Microphone(packet))))
        .on_microphone_refused({
            let status = match &screen {
                Presenter::Panels(s) => s.microphone_status(),
                Presenter::Desktop(d) => d.microphone_status(),
            };
            move |reason, apps| status.refused(reason, apps)
        });
    let connect = || {
        let (host, pinned, hash_url) = (host.clone(), pinned.clone(), hash_url.clone());
        async move {
            if !hash_url.is_empty() {
                match pw_web::transport::fetch_text(&hash_url).await.map(|t| unhex(t.trim())) {
                    Ok(Some(hash)) => pinned.set(hash),
                    // Unreachable (the connection would fail too) or
                    // garbled: the last hash known.
                    Ok(None) => pw_web::log("the host's certificate hash isn't 64 hex digits: trying the last one"),
                    Err(e) => pw_web::log(&format!("the host's certificate hash: {e}: trying the last one")),
                }
            }
            let hash = pinned.get();
            let path = pw_web::device::proof_path(&hash, pw_web::unix_ms()).await?;
            let host = pw_web::transport::connect(&format!("https://{host}{path}"), &hash, pw_fec_rs::ReedSolomon::default()).await?;
            pw_web::log("attached");
            // The shell's channels; the closer goes with the last of them,
            // detaching when the shell is done with the connection.
            let (outgoing, closer) = (host.outgoing, host.closer);
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            wasm_bindgen_futures::spawn_local(async move {
                let _closer = closer;
                while let Some(msg) = rx.recv().await {
                    if outgoing.send(msg).is_err() {
                        break;
                    }
                }
            });
            Ok::<_, String>(pw_viewer_shell::HostChannels {
                incoming: host.incoming,
                datagrams: host.datagrams,
                outgoing: tx,
                shared: None,
            })
        }
    };
    match screen {
        Presenter::Panels(screen) => pw_viewer_shell::run_reconnecting_on(&Browser, viewer, &name, connect, ui_rx, screen, speaker).await,
        Presenter::Desktop(desktop) => {
            pw_viewer_shell::run_reconnecting_on(&Browser, viewer, &name, connect, ui_rx, desktop, speaker).await
        }
    }
    .map_err(|e| JsValue::from(e.to_string()))
}

/// The page's screen: windows as panels, or the session as one desktop.
enum Presenter {
    Panels(pw_web::screen::Screen),
    Desktop(pw_web::desktop::WebDesktop),
}

/// The browser's clock and timers, for the viewer shell.
struct Browser;

impl pw_viewer_shell::Runtime for Browser {
    fn now_ms(&self) -> u64 {
        pw_web::now_us() / 1000
    }

    fn sleep_ms(&self, ms: u64) -> impl Future<Output = ()> {
        pw_web::sleep_ms(ms.min(u64::from(u32::MAX)) as u32)
    }
}

fn unhex(text: &str) -> Option<[u8; 32]> {
    let mut out = [0; 32];
    if text.len() != 64 || !text.is_ascii() {
        return None;
    }
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}
