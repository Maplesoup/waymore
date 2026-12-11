//! The web viewer's page in headless Chromium (docs/design/web-viewer.md):
//! served from localhost (a secure context), it pairs this browser's own
//! WebCrypto key with a one-time code over WebTransport, shows an app's
//! window with its pixels exactly and its accessibility tree mirrored for
//! screen readers, and a click and a key made through the DOM, and a screen
//! reader's press of a mirrored button, reach the app; and the app's audio
//! plays (to Chromium's fake device); and the clipboard goes both ways. Needs the page built (`scripts/web.sh`) and Chromium;
//! skipped otherwise. Chromium gets a home, profile and cache of its own in a
//! temporary directory: nothing here touches the user's.

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

use pw_libap::{Connection, Event as AppEvent, InputEvent};
use pw_proto::common::{A11yAction, A11yNode, A11yUpdate, Selection};

const WAIT: Duration = Duration::from_secs(30);

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

fn page() -> Option<PathBuf> {
    let dir = root().join("target").join("web");
    dir.join("pw_viewer_web_bg.wasm").exists().then_some(dir)
}

fn chromium() -> Option<PathBuf> {
    ["/usr/bin/chromium", "/usr/bin/chromium-browser", "/usr/bin/google-chrome-stable"].iter().map(PathBuf::from).find(|p| p.exists())
}

/// Serves `dir`'s files (by name only) and takes the page's reports (POST
/// /report, a JSON body each) into `reports`.
fn serve(dir: PathBuf, reports: mpsc::Sender<serde_json::Value>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (dir, reports) = (dir.clone(), reports.clone());
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() {
                    return;
                }
                let mut parts = line.split_whitespace();
                let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or("/"));
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).is_err() || header.trim().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = header.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        length = value.trim().parse().unwrap_or(0);
                    }
                }
                let mut stream = stream;
                if method == "POST" && path == "/report" {
                    let mut body = vec![0; length];
                    let _ = reader.read_exact(&mut body);
                    if let Ok(value) = serde_json::from_slice(&body) {
                        let _ = reports.send(value);
                    }
                    let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
                    return;
                }
                let name = path.split(['?', '#']).next().unwrap_or("").trim_start_matches('/');
                let name = if name.is_empty() { "index.html" } else { name };
                // Files under the page's directory (wasm-bindgen's snippets are in
                // subdirectories), never above it.
                let inside = name.split('/').all(|part| !part.is_empty() && part != "." && part != "..");
                let file = inside.then(|| std::fs::read(dir.join(name)).ok()).flatten();
                let Some(body) = file else {
                    let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    return;
                };
                let kind = match name.rsplit('.').next() {
                    Some("html") => "text/html; charset=utf-8",
                    Some("js") => "text/javascript",
                    Some("wasm") => "application/wasm",
                    _ => "application/octet-stream",
                };
                let head =
                    format!("HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            });
        }
    });
    port
}

/// What the app heard, in order.
#[derive(Debug)]
enum Heard {
    Input(InputEvent),
    Action(A11yAction),
    /// The device offered its clipboard (these types).
    Offered(Vec<String>),
    /// The device's clipboard, as the app read it.
    Pasted(Vec<u8>),
}

/// The test's directory, removed when dropped (if the test fails too).
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Chromium in a process group of its own, the whole group killed when
/// dropped (its renderer and helpers outlive the browser's own process for
/// a moment, writing to the profile), and waited for.
struct Browser(std::process::Child);

impl Drop for Browser {
    fn drop(&mut self) {
        let group = format!("-{}", self.0.id());
        let _ = Command::new("kill").args(["-KILL", "--", &group]).stderr(Stdio::null()).status();
        let _ = self.0.wait();
        // Gone when no process is left in the group to signal.
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until
            && Command::new("kill").args(["-0", "--", &group]).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
        {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[test]
fn the_page_in_chromium_pairs_its_own_key_by_code_shows_a_window_and_its_input_reaches_the_app() {
    let Some(page) = page() else { return println!("web_page: the page isn't built (scripts/web.sh): skipped") };
    let Some(chromium) = chromium() else { return println!("web_page: no Chromium: skipped") };
    let dir = std::env::temp_dir().join(format!("pwwebpage{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // Dropped last: after Chromium, which writes its profile until killed.
    let _scratch = Scratch(dir.clone());
    let (socket, cert) = (dir.join("host.sock"), dir.join("host.der"));
    // A host that admits only paired devices, and a code for the browser.
    let mut identity = pw_session::Identity::new(Vec::new(), [3; 32], [0x5a; 32]);
    let code = identity.new_code(pw_session::Role::Control, "", 0);
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let app_socket = socket.clone();
    let vp = runtime.block_on(async move {
        let (sink, events) = pw_session_shell::channel();
        let (apps, accept_apps) = pw_ap_socket::bind(&socket, sink.clone()).unwrap();
        let options = pw_quic::server::ServerOptions { new_coder: pw_fec_rs::ReedSolomon::default, sender: Default::default() };
        let viewers = pw_quic::server::listen("127.0.0.1:0".parse().unwrap(), &cert, sink, options).unwrap();
        tokio::spawn(accept_apps);
        tokio::spawn(viewers.accept);
        let session = pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory())
            .with_identity(identity)
            .with_audio(pw_codec_opus::Opus);
        tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
        viewers.local_addr
    });
    let hash = std::fs::read_to_string(dir.join("web-cert-hash")).unwrap();
    // An app with a window; it reports any input it gets.
    let (inputs, got_input) = mpsc::channel();
    std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&app_socket, "org.waymore.WebPageTest").unwrap();
        let window = conn.create_window("In a browser", 48, 32).unwrap();
        let pixels: Vec<u8> = (0..48 * 32).flat_map(|i| [(i % 48) as u8, (i / 48) as u8, 0x80, 0xff]).collect();
        conn.commit(window, 48, 32, 1.0, &pixels, &[], 0).unwrap();
        // Its accessibility tree: a button (focused) and a checked checkbox.
        let node = |id, role: &str, label: &str, states, actions, children: Vec<u64>| {
            pw_a11y::whole(&A11yNode { id, role: role.into(), label: label.into(), states, actions, children, ..Default::default() })
        };
        let tree = A11yUpdate {
            nodes: vec![
                node(1, "Window", "In a browser", 0, 0, vec![2, 3]),
                node(2, "Button", "Allow", A11yNode::FOCUSABLE, A11yNode::CAN_FOCUS | A11yNode::CAN_CLICK, vec![]),
                node(3, "CheckBox", "Remember", A11yNode::FOCUSABLE | A11yNode::CHECKED, A11yNode::CAN_CLICK, vec![]),
            ],
            removed: vec![],
            root: 1,
            focus: 2,
            reset: true,
        };
        conn.a11y_update(window, tree, 0).unwrap();
        // And a 440 Hz tone, played in real time, kept 60 ms ahead.
        let stream = conn.open_audio(Some(window), 48_000, 2, "Tone").unwrap();
        let start = pw_libap::now_us() + 20_000;
        let mut written = 0u64;
        let mut chunk = [0.0f32; 960];
        loop {
            while start + written * 1_000_000 / 48_000 < pw_libap::now_us() + 60_000 {
                for (i, pair) in chunk.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                    let t = (written + i as u64) as f32 / 48_000.0;
                    pair.fill(0.5 * (std::f32::consts::TAU * 440.0 * t).sin());
                }
                conn.write_audio(stream, start + written * 1_000_000 / 48_000, &chunk).unwrap();
                written += 480;
            }
            match conn.wait_event(Duration::from_millis(10)) {
                Some(AppEvent::Input { event, .. }) => {
                    let _ = inputs.send(Heard::Input(event));
                }
                Some(AppEvent::A11yAction { action, .. }) => {
                    // After the screen reader's press, the app copies.
                    if action == (A11yAction::Click { node: 2 }) {
                        conn.clipboard_offer(Selection::Clipboard, vec!["text/plain;charset=utf-8".into()], false).unwrap();
                    }
                    let _ = inputs.send(Heard::Action(action));
                }
                Some(AppEvent::ClipboardRequest { request, .. }) => conn.clipboard_data(request, Some(b"from the app".to_vec())).unwrap(),
                Some(AppEvent::ClipboardOffered { selection: Selection::Clipboard, types, .. }) => {
                    conn.clipboard_read(7, Selection::Clipboard, "text/plain;charset=utf-8").unwrap();
                    let _ = inputs.send(Heard::Offered(types));
                }
                Some(AppEvent::ClipboardContents { request: 7, data, .. }) => {
                    let _ = inputs.send(Heard::Pasted(data.unwrap_or_default()));
                }
                Some(AppEvent::Disconnected) => return,
                _ => {}
            }
        }
    });
    let (reports, report) = mpsc::channel();
    let port = serve(page, reports);
    let url = format!("http://127.0.0.1:{port}/index.html#host={vp}&hash={}&code={code}&name=chromium&selftest", hash.trim());
    let home = dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let log = dir.join("chromium.log");
    // The page's reports in order; its console lines are kept, printed as
    // they come and again if a step never arrives.
    let mut said = Vec::new();
    let mut next = |step: &str| -> serde_json::Value {
        let until = Instant::now() + WAIT;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match report.recv_timeout(left) {
                Ok(value) if value["step"] == "log" => {
                    println!("web_page: page {}: {}", value["level"], value["text"]);
                    said.push(format!("{}: {}", value["level"], value["text"]));
                }
                Ok(value) => {
                    assert_eq!(value["step"], step, "the page's steps in order: {value}");
                    return value;
                }
                Err(e) => panic!("the page's {step} step ({e}); the page said:\n{}", said.join("\n")),
            }
        }
    };
    // Its own session bus, so it never reaches the desktop's (portals,
    // keyrings, screensavers).
    let Some(bus) = pw_testkit::bus::PrivateBus::start(&dir) else {
        return println!("web_page: no dbus-daemon: skipped");
    };
    let run = dir.join("run");
    std::fs::create_dir_all(&run).unwrap();
    let no_alsa = dir.join("alsa.conf");
    std::fs::write(&no_alsa, "").unwrap();
    let mut chromium = Command::new(chromium);
    std::os::unix::process::CommandExt::process_group(&mut chromium, 0);
    bus.apply(&mut chromium);
    let _browser = Browser(
        chromium
            .args(["--headless=new", "--no-first-run", "--no-default-browser-check", "--disable-extensions", "--disable-gpu"])
            // The page's console, in Chromium's log, for when it fails.
            .args(["--enable-logging=stderr", "--log-level=0", "--password-store=basic"])
            // Audio to Chromium's fake device (which keeps time), never the
            // desktop's: and nothing for it to find if it looked.
            .args(["--disable-audio-output", "--disable-audio-input", "--autoplay-policy=no-user-gesture-required"])
            .env("PULSE_SERVER", "unix:/nonexistent")
            .env("PIPEWIRE_RUNTIME_DIR", &run)
            .env("ALSA_CONFIG_PATH", &no_alsa)
            // Its clipboard its own (headless), and no desktop to reach.
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .arg(format!("--user-data-dir={}", dir.join("profile").display()))
            .arg(&url)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("XDG_RUNTIME_DIR", &run)
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
    );
    // The window, as the canvas shows it: the app's BGRX as RGBA.
    let shown = next("shown");
    println!("web_page: {shown}");
    assert_eq!(shown["step"], "shown");
    assert_eq!(shown["title"], "In a browser");
    assert_eq!(shown["label"], "In a browser", "the canvas is labelled for screen readers");
    assert_eq!((shown["width"].as_u64(), shown["height"].as_u64()), (Some(48), Some(32)));
    assert_eq!(shown["first"], serde_json::json!([0x80, 0, 0, 255]));
    assert_eq!(shown["last"], serde_json::json!([0x80, 31, 47, 255]));
    // The accessibility tree, mirrored into the canvas for screen readers.
    let tree = next("a11y");
    println!("web_page: {tree}");
    assert_eq!(tree["step"], "a11y");
    assert_eq!(
        tree["nodes"],
        serde_json::json!([
            {"role": "application", "label": "In a browser", "checked": null},
            {"role": "button", "label": "Allow", "checked": null},
            {"role": "checkbox", "label": "Remember", "checked": "true"},
        ])
    );
    assert_eq!(tree["focused"], "Allow", "the canvas points screen readers at the app's focus");
    // A click and the A key, through the DOM, reach the app as the protocol has them.
    let (mut clicked, mut keyed, mut typed, mut actions) = (false, false, false, Vec::new());
    let until = Instant::now() + WAIT;
    while !(clicked && keyed && typed) && Instant::now() < until {
        match got_input.recv_timeout(Duration::from_millis(200)) {
            Ok(Heard::Input(InputEvent::PointerButton { button: 0, pressed: true })) => clicked = true,
            Ok(Heard::Input(InputEvent::Key(k))) if k.code == "KeyA" && k.key == "a" && k.pressed => keyed = true,
            Ok(Heard::Input(InputEvent::Text(pw_proto::common::TextEdit::Commit { text, .. }))) if text == "a" => typed = true,
            Ok(Heard::Action(action)) => actions.push(action),
            _ => {}
        }
    }
    // The screen reader pressed the mirrored button: the app's own action.
    let until = Instant::now() + WAIT;
    while !actions.contains(&A11yAction::Click { node: 2 }) && Instant::now() < until {
        if let Ok(Heard::Action(action)) = got_input.recv_timeout(Duration::from_millis(200)) {
            actions.push(action);
        }
    }
    assert!(actions.contains(&A11yAction::Click { node: 2 }), "pressing the mirrored button clicked it in the app: {actions:?}");
    next("input");
    // The app's tone, as the page's audio worklet played it: Opus decoded
    // in the page, through the SDK's playout, at 440 Hz.
    let audio = next("audio");
    println!("web_page: {audio}");
    let (audible, crossings) = (audio["audible"].as_f64().unwrap_or(0.0), audio["crossings"].as_f64().unwrap_or(0.0));
    assert!(audible >= 24_000.0, "half a second of the tone was played: {audio}");
    let hz = crossings / (audible / 48_000.0);
    assert!((420.0..460.0).contains(&hz), "the tone played at 440 Hz, not {hz:.0}: {audio}");
    assert!((0.3..1.0).contains(&audio["peak"].as_f64().unwrap_or(0.0)), "at its level (0.5): {audio}");
    // The app copied: the page wrote its text to the browser's clipboard.
    let copied = next("clipboard");
    println!("web_page: {copied}");
    assert_eq!(copied["written"], serde_json::json!(["from the app"]), "the session's clipboard reached the device's");
    // The page pasted (Ctrl+V and the browser's paste event): the device's
    // text reached the app before the shortcut did, so the app pastes it.
    next("pasted");
    let mut heard = Vec::new();
    let until = Instant::now() + WAIT;
    while !heard.iter().any(|h| matches!(h, Heard::Pasted(_))) && Instant::now() < until {
        if let Ok(h) = got_input.recv_timeout(Duration::from_millis(200)) {
            heard.push(h);
        }
    }
    let at = |f: &dyn Fn(&Heard) -> bool| heard.iter().position(f);
    let offered = at(&|h| matches!(h, Heard::Offered(t) if t.iter().any(|t| t.starts_with("text/plain"))));
    let shortcut = at(
        &|h| matches!(h, Heard::Input(InputEvent::Key(k)) if k.code == "KeyV" && k.pressed && k.modifiers.contains(pw_proto::common::Modifiers::CONTROL)),
    );
    assert!(offered.is_some() && offered < shortcut, "the device's text offered before Ctrl+V: {heard:?}");
    assert!(heard.iter().any(|h| matches!(h, Heard::Pasted(d) if d == b"from the browser")), "the app read the device's text: {heard:?}");
    assert!(clicked, "the click reached the app");
    assert!(keyed, "the A key reached the app");
    assert!(typed, "the A key's text reached the app");
    drop(_browser);
    drop(runtime);
}
