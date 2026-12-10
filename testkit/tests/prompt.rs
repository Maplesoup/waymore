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
            if let Some(AppEvent::CapabilityResult { capability, granted, .. }) = conn.wait_event(Duration::from_millis(100)) {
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
                    // The accessibility lint: a first-party app that fails doesn't ship.
                    let problems = pw_a11y::lint::lint(&w.a11y);
                    if !problems.is_empty() {
                        return Err(format!("the prompt fails the accessibility lint: {problems:?}"));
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

#[test]
fn the_prompt_picks_the_window_a_capture_gets() {
    let Some(prompt) = prompt_binary() else { return println!("prompt: pw-prompt isn't built (cargo build -p pw-prompt): skipped") };
    let dir = std::env::temp_dir().join(format!("pwcap{}", std::process::id()));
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
        let grants = [("org.waymore.Recorder".to_string(), Capability::ScreenCapture)];
        let session = pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory())
            .with_permissions(pw_session::Permissions::new(grants));
        tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
        viewers.local_addr
    });
    // The window to share: "Notes", one flat colour.
    let notes_socket = socket.clone();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let notes_stop = stop.clone();
    let notes = std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&notes_socket, "org.waymore.Notes").unwrap();
        let window = conn.create_window("Notes", 40, 30).unwrap();
        conn.commit(window, 40, 30, 1.0, &[0x11, 0x88, 0xee, 0xff].repeat(40 * 30), &[], 0).unwrap();
        while !notes_stop.load(std::sync::atomic::Ordering::Relaxed) {
            let _ = conn.wait_event(Duration::from_millis(100));
        }
    });
    // The recorder: asks to capture twice; reports what it gets.
    let rec_socket = socket.clone();
    let (got, gets) = std::sync::mpsc::channel();
    let recorder = std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&rec_socket, "org.waymore.Recorder").unwrap();
        std::thread::sleep(Duration::from_millis(500));
        conn.open_capture().unwrap();
        let started = Instant::now();
        let mut second = false;
        while started.elapsed() < WAIT {
            match conn.wait_event(Duration::from_millis(100)) {
                Some(AppEvent::CaptureStarted { title, .. }) => got.send(format!("started {title}")).unwrap(),
                Some(AppEvent::CaptureFrame { width, height, pixels, .. }) => {
                    got.send(format!("frame {width}x{height} {:02x}{:02x}{:02x}", pixels[2], pixels[1], pixels[0])).unwrap();
                    if !second {
                        second = true;
                        conn.open_capture().unwrap();
                    }
                }
                Some(AppEvent::CaptureEnded { stream, reason, .. }) => {
                    got.send(format!("ended {stream}: {reason}")).unwrap();
                    return;
                }
                _ => {}
            }
        }
    });
    let outcome: Result<Vec<String>, String> = runtime.block_on(async {
        let mut host = pw_quic::client::connect(addr, &std::fs::read(&cert).unwrap(), pw_fec_rs::ReedSolomon::default)
            .await
            .map_err(|e| e.to_string())?;
        let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
        host.outgoing.send(viewer.hello("sharing")).map_err(|e| e.to_string())?;
        host.outgoing.send(viewer.screen_reader(true)).map_err(|e| e.to_string())?;
        let (mut heard, mut step, started) = (Vec::new(), 0, Instant::now());
        while started.elapsed() < WAIT {
            if let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(100), host.incoming.recv()).await {
                for effect in viewer.handle(msg).map_err(|e| e.to_string())? {
                    if let Effect::Send(m) = effect {
                        host.outgoing.send(m).map_err(|e| e.to_string())?;
                    }
                }
            }
            while let Ok(h) = gets.try_recv() {
                heard.push(h);
            }
            let picker = viewer.windows().find(|w| w.system && w.picture.is_some() && w.a11y.nodes().any(|n| n.role == "List"));
            match step {
                // Press the "Notes" row through the tree.
                0 => {
                    let Some(w) = picker else { continue };
                    let Some(row) = w.a11y.nodes().find(|n| n.role == "ListItem" && n.label.starts_with("Notes")).map(|n| n.id) else {
                        continue;
                    };
                    println!(
                        "prompt: the picker lists {:?}",
                        w.a11y.nodes().filter(|n| n.role == "ListItem").map(|n| &n.label).collect::<Vec<_>>()
                    );
                    let problems = pw_a11y::lint::lint(&w.a11y);
                    if !problems.is_empty() {
                        return Err(format!("the picker fails the accessibility lint: {problems:?}"));
                    }
                    host.outgoing.send(viewer.a11y_action(w.id, A11yAction::Click { node: row })).map_err(|e| e.to_string())?;
                    step = 1;
                }
                // The second request: Escape doesn't share.
                1 if heard.iter().any(|h| h.starts_with("frame")) => {
                    let Some(w) = picker else { continue };
                    let id = w.id;
                    let key = |pressed| InputEvent::Key(Key { code: "Escape".into(), key: "Escape".into(), pressed, ..Default::default() });
                    for pressed in [true, false] {
                        host.outgoing.send(viewer.input(id, key(pressed))).map_err(|e| e.to_string())?;
                    }
                    step = 2;
                }
                2 if heard.iter().any(|h| h.starts_with("ended")) => return Ok(heard),
                _ => {}
            }
        }
        Err(format!("stopped at step {step}, having heard {heard:?}"))
    });
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = (notes.join(), recorder.join());
    drop(runtime);
    let _ = std::fs::remove_dir_all(&dir);
    let heard = outcome.unwrap();
    println!("prompt: the recorder heard {heard:?}");
    assert!(heard.contains(&"started Notes".to_string()), "{heard:?}");
    assert!(heard.contains(&"frame 40x30 ee8811".to_string()), "the window's pixels: {heard:?}");
    assert!(heard.iter().any(|h| h.starts_with("ended 2") && h.contains("didn't share")), "{heard:?}");
}
