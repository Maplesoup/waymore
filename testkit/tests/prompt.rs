//! The permission prompt end to end (decision 8, draft 18): a host as
//! host/src/main.rs wires it, with the real `pw-prompt` as its system
//! client. An app asks for the microphone; a viewer with a screen reader
//! sees the prompt as a system window, drawn, its tree a dialog with two
//! buttons; pressing Allow through the tree grants it, and the app hears.
//! A second request is refused from the keyboard (Escape).
//!
//! Needs pw-prompt built (`cargo build -p pw-prompt`); skipped otherwise.

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use pw_libap::{Capability, Connection, Event as AppEvent};
use pw_proto::common::{A11yAction, InputEvent, Key};
use pw_viewer_sdk::{Effect, Viewer};

const WAIT: Duration = Duration::from_secs(20);

fn prompt_binary() -> Option<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf();
    ["debug", "release"].iter().map(|p| root.join("target").join(p).join("pw-prompt")).find(|p| p.exists())
}

#[test]
fn the_prompt_shows_requests_and_its_answer_reaches_the_app() {
    let Some(prompt) = prompt_binary() else { return println!("prompt: pw-prompt isn't built (cargo build -p pw-prompt): skipped") };
    let dir = std::env::temp_dir().join(format!("pwprompt{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (socket, cert) = (dir.join("host.sock"), dir.join("cert.der"));
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = runtime.block_on(async {
        let (sink, events) = pw_session_shell::channel();
        let (apps, accept_apps) = pw_ap_socket::bind(&socket, sink.clone()).unwrap();
        let options = pw_quic::server::ServerOptions { new_coder: pw_fec_rs::ReedSolomon::default, sender: Default::default() };
        let viewers = pw_quic::server::listen("127.0.0.1:0".parse().unwrap(), &cert, sink, options).unwrap();
        tokio::spawn(accept_apps);
        tokio::spawn(viewers.accept);
        pw_ap_socket::run_system_client(prompt, socket.clone(), apps.system_clients());
        let session = pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory());
        tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
        viewers.local_addr
    });

    // The app asks twice: the answers come back here.
    let app_socket = socket.clone();
    let (answers, answered) = std::sync::mpsc::channel();
    let app = std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&app_socket, "org.waymore.PromptTest").unwrap();
        std::thread::sleep(Duration::from_millis(300));
        conn.request_capability(Capability::Microphone, "for calls").unwrap();
        let started = Instant::now();
        let mut asked_second = false;
        while started.elapsed() < WAIT {
            if let Some(AppEvent::CapabilityResult { capability, granted }) = conn.wait_event(Duration::from_millis(100)) {
                answers.send((capability, granted)).unwrap();
                if !asked_second {
                    asked_second = true;
                    conn.request_capability(Capability::ScreenCapture, "to share a window").unwrap();
                } else {
                    return;
                }
            }
        }
    });

    let outcome: Result<(), String> = runtime.block_on(async {
        let mut host = pw_quic::client::connect(addr, &std::fs::read(&cert).unwrap(), pw_fec_rs::ReedSolomon::default)
            .await
            .map_err(|e| e.to_string())?;
        let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
        host.outgoing.send(viewer.hello("deciding")).map_err(|e| e.to_string())?;
        host.outgoing.send(viewer.screen_reader(true)).map_err(|e| e.to_string())?;
        let (mut step, started) = (0, Instant::now());
        while started.elapsed() < WAIT && step < 4 {
            if let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(100), host.incoming.recv()).await {
                for effect in viewer.handle(msg).map_err(|e| e.to_string())? {
                    if let Effect::Send(m) = effect {
                        host.outgoing.send(m).map_err(|e| e.to_string())?;
                    }
                }
            }
            let shown = viewer.windows().find(|w| w.system && w.picture.is_some() && w.a11y.nodes().any(|n| n.role == "Button"));
            match step {
                // The first request: drawn (the Allow button's blue), its tree
                // a dialog naming the app and the capability; Allow pressed
                // through the tree.
                0 => {
                    let Some(w) = shown.filter(|w| w.title.contains("microphone")) else { continue };
                    let blue =
                        w.picture.as_ref().is_some_and(|p| p.pixels.as_chunks::<4>().0.iter().any(|px| px[..3] == [0xd0, 0x6f, 0x2f]));
                    let labels: Vec<&str> = w.a11y.nodes().map(|n| n.label.as_str()).collect();
                    println!("prompt: shown as {:?}, nodes {labels:?}", w.title);
                    if !blue {
                        return Err("the prompt's picture has no Allow button".into());
                    }
                    if !labels.iter().any(|l| l.contains("org.waymore.PromptTest wants to use your microphone")) {
                        return Err(format!("the dialog doesn't say who wants what: {labels:?}"));
                    }
                    let allow = w.a11y.nodes().find(|n| n.label == "Allow").map(|n| n.id).ok_or("no Allow button")?;
                    host.outgoing.send(viewer.a11y_action(w.id, A11yAction::Click { node: allow })).map_err(|e| e.to_string())?;
                    step = 1;
                }
                1 => {
                    if let Ok(answer) = answered.try_recv() {
                        if answer != (Capability::Microphone, true) {
                            return Err(format!("the app heard {answer:?}"));
                        }
                        step = 2;
                    }
                }
                // The second: Escape, which doesn't allow.
                2 => {
                    let Some(w) = shown.filter(|w| w.title.contains("capture your screen")) else { continue };
                    let id = w.id;
                    let key = |pressed| InputEvent::Key(Key { code: "Escape".into(), key: "Escape".into(), pressed, ..Default::default() });
                    for pressed in [true, false] {
                        host.outgoing.send(viewer.input(id, key(pressed))).map_err(|e| e.to_string())?;
                    }
                    step = 3;
                }
                _ => {
                    if let Ok(answer) = answered.try_recv() {
                        if answer != (Capability::ScreenCapture, false) {
                            return Err(format!("the app heard {answer:?}"));
                        }
                        step = 4;
                    }
                }
            }
        }
        if step < 4 {
            return Err(format!("stopped at step {step}"));
        }
        // With nothing waiting, the prompt's window goes.
        let started = Instant::now();
        while viewer.windows().any(|w| w.system) && started.elapsed() < WAIT {
            if let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(100), host.incoming.recv()).await {
                viewer.handle(msg).map_err(|e| e.to_string())?;
            }
        }
        if viewer.windows().any(|w| w.system) {
            return Err("the prompt stayed with nothing waiting".into());
        }
        Ok(())
    });
    let _ = app.join();
    drop(runtime);
    let _ = std::fs::remove_dir_all(&dir);
    outcome.unwrap();
}
