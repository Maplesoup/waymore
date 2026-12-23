//! The web viewer's page in headless Chromium (docs/design/web-viewer.md):
//! served from localhost (a secure context), it pairs this browser's own
//! WebCrypto key with a one-time code over WebTransport, shows an app's
//! window with its pixels exactly and its accessibility tree mirrored for
//! screen readers, and a click and a key made through the DOM, and a screen
//! reader's press of a mirrored button, reach the app; and the app's audio
//! plays (to Chromium's fake device); and the clipboard goes both ways; and
//! the device's microphone (Chromium's fake one, playing a tone from a file)
//! reaches an app granted it, shown while it's on and stopped after. Needs
//! the page built (`scripts/web.sh`) and Chromium; skipped otherwise. Chromium gets a home, profile and cache of its own in a
//! temporary directory: nothing here touches the user's.

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener},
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
    /// What the app heard from the device's microphone (48 kHz mono).
    Microphone(Vec<f32>),
    /// The session refused the app the microphone.
    MicrophoneEnded(String),
}

/// What the fake microphone plays: 3 s of `hz` at half level, 48 kHz mono
/// 16-bit WAV (Chromium loops it; a whole number of cycles, so seamlessly).
fn tone_wav(hz: f32) -> Vec<u8> {
    let samples: Vec<i16> =
        (0..3 * 48_000).map(|i| (0.5 * (std::f32::consts::TAU * hz * i as f32 / 48_000.0).sin() * f32::from(i16::MAX)) as i16).collect();
    let data = samples.len() as u32 * 2;
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&48_000u32.to_le_bytes());
    wav.extend_from_slice(&(48_000u32 * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data.to_le_bytes());
    for s in samples {
        wav.extend_from_slice(&s.to_le_bytes());
    }
    wav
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

/// The page's reports in order; its console lines are kept, printed as
/// they come and again if a step never arrives.
struct Reports {
    report: mpsc::Receiver<serde_json::Value>,
    said: Vec<String>,
}

impl Reports {
    fn next(&mut self, step: &str) -> serde_json::Value {
        let until = Instant::now() + WAIT;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match self.report.recv_timeout(left) {
                Ok(value) if value["step"] == "log" => {
                    println!("web_page: page {}: {}", value["level"], value["text"]);
                    self.said.push(format!("{}: {}", value["level"], value["text"]));
                }
                Ok(value) => {
                    assert_eq!(value["step"], step, "the page's steps in order: {value}");
                    return value;
                }
                Err(e) => panic!("the page's {step} step ({e}); the page said:\n{}", self.said.join("\n")),
            }
        }
    }
}

/// Chromium runs one test at a time: the page's audio is real time, and
/// several browsers at once starve it.
static ONE_BROWSER: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Chromium on `url`, headless, with a home, profile, session bus and
/// runtime directory of its own in `dir` (so it never reaches the desktop's
/// portals, keyrings or screensavers), its audio and microphone fake ones;
/// None without a dbus-daemon. Dropping it kills Chromium, then the bus,
/// then lets the next test's Chromium start.
fn launch(
    chromium: &Path,
    dir: &Path,
    url: &str,
    extra: &[&str],
) -> Option<(Browser, pw_testkit::bus::PrivateBus, std::sync::MutexGuard<'static, ()>)> {
    let turn = ONE_BROWSER.lock().unwrap_or_else(|e| e.into_inner());
    let bus = pw_testkit::bus::PrivateBus::start(dir)?;
    let (home, run) = (dir.join("home"), dir.join("run"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&run).unwrap();
    let no_alsa = dir.join("alsa.conf");
    std::fs::write(&no_alsa, "").unwrap();
    let tone = dir.join("microphone.wav");
    std::fs::write(&tone, tone_wav(660.0)).unwrap();
    let mut chromium = Command::new(chromium);
    std::os::unix::process::CommandExt::process_group(&mut chromium, 0);
    bus.apply(&mut chromium);
    let browser = Browser(
        chromium
            .args(["--headless=new", "--no-first-run", "--no-default-browser-check", "--disable-extensions", "--disable-gpu"])
            .arg("--window-size=800,600")
            // The page's console, in Chromium's log, for when it fails.
            .args(["--enable-logging=stderr", "--log-level=0", "--password-store=basic"])
            // Audio to Chromium's fake device (which keeps time), never the
            // desktop's: and nothing for it to find if it looked. The
            // microphone its fake one, playing the tone, allowed without a
            // prompt (a person answers it otherwise).
            .args(["--disable-audio-output", "--autoplay-policy=no-user-gesture-required"])
            .args(["--use-fake-device-for-media-stream", "--use-fake-ui-for-media-stream"])
            .arg(format!("--use-file-for-fake-audio-capture={}", tone.display()))
            .env("PULSE_SERVER", "unix:/nonexistent")
            .env("PIPEWIRE_RUNTIME_DIR", &run)
            .env("ALSA_CONFIG_PATH", &no_alsa)
            // Its clipboard its own (headless), and no desktop to reach.
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .arg(format!("--user-data-dir={}", dir.join("profile").display()))
            .args(extra)
            .arg(url)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("XDG_RUNTIME_DIR", &run)
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(dir.join("chromium.log")).unwrap())
            .spawn()
            .unwrap(),
    );
    Some((browser, bus, turn))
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
            .with_audio(pw_codec_opus::Opus)
            .with_permissions(pw_session::Permissions::new([(
                "org.waymore.WebPageTest".to_string(),
                pw_proto::common::Capability::Microphone,
            )]));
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
        let (mut mic, mut heard) = (None, Vec::new());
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
                    // M asks for the microphone again, N stops asking.
                    match &event {
                        InputEvent::Key(k) if k.pressed && k.code == "KeyM" => mic = Some(conn.open_microphone().unwrap()),
                        InputEvent::Key(k) if k.pressed && k.code == "KeyN" => {
                            if let Some(stream) = mic.take() {
                                conn.close_microphone(stream).unwrap();
                            }
                        }
                        _ => {}
                    }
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
                    // Then it listens: 0.7 s of the device's microphone.
                    mic = Some(conn.open_microphone().unwrap());
                }
                Some(AppEvent::Microphone { stream, samples, .. }) if Some(stream) == mic => {
                    heard.extend(pw_libap::mic_samples(&samples));
                    if heard.len() >= 70 * 480 {
                        conn.close_microphone(stream).unwrap();
                        mic = None;
                        let _ = inputs.send(Heard::Microphone(std::mem::take(&mut heard)));
                    }
                }
                Some(AppEvent::MicrophoneEnded { reason, .. }) => {
                    let _ = inputs.send(Heard::MicrophoneEnded(reason));
                }
                Some(AppEvent::Disconnected) => return,
                _ => {}
            }
        }
    });
    let (reports, report) = mpsc::channel();
    let port = serve(page, reports);
    let url = format!("http://127.0.0.1:{port}/index.html#host={vp}&hash={}&code={code}&name=chromium&selftest", hash.trim());
    let mut reports = Reports { report, said: Vec::new() };
    let mut next = |step: &str| reports.next(step);
    let Some(_browser) = launch(&chromium, &dir, &url, &[]) else { return println!("web_page: no dbus-daemon: skipped") };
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
    let (audible, period) = (audio["audible"].as_f64().unwrap_or(0.0), audio["period"].as_f64().unwrap_or(0.0));
    assert!(audible >= 24_000.0, "half a second of the tone was played: {audio}");
    // By the median period between rising crossings, which a skip (the
    // playout catching up after the page stalled) doesn't move, where
    // crossings over time would read it as a higher pitch.
    let hz = 48_000.0 / period.max(1.0);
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
    // The app opened the microphone: the page says so, plainly and to
    // screen readers, and the app hears the device's 660 Hz.
    let shown = next("microphone");
    println!("web_page: {shown}");
    assert_eq!(shown["text"], "Microphone on: heard by org.waymore.WebPageTest", "the page says who hears it: {shown}");
    assert_eq!(shown["role"], "status");
    let until = Instant::now() + WAIT;
    let heard = loop {
        match got_input.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(Heard::Microphone(samples)) => break samples,
            Ok(Heard::MicrophoneEnded(reason)) => panic!("the session refused the app the microphone: {reason}"),
            Ok(_) => {}
            Err(e) => panic!("the app heard no microphone ({e})"),
        }
    };
    // Past the start (Opus's ramp-in, the capture starting): pitch and level.
    let tail = &heard[20 * 480..];
    // By the median period between rising crossings, as the page's tone.
    let rising: Vec<usize> = tail.windows(2).enumerate().filter(|(_, w)| w[0] < 0.0 && w[1] >= 0.0).map(|(i, _)| i).collect();
    let mut periods: Vec<usize> = rising.windows(2).map(|p| p[1] - p[0]).collect();
    periods.sort_unstable();
    let pitch = 48_000.0 / periods.get(periods.len() / 2).copied().unwrap_or(1) as f32;
    let level = (tail.iter().map(|s| s * s).sum::<f32>() / tail.len() as f32).sqrt();
    println!("web_page: the app heard the microphone: {} samples, {pitch:.0} Hz, level {level:.3}", heard.len());
    assert!((pitch - 660.0).abs() < 660.0 * 0.03, "the app heard the device's 660 Hz, not {pitch:.0}");
    assert!(level > 0.05, "at a level ({level:.3})");
    // It closed it: the page says so, and the device's microphone stopped.
    let off = next("microphone off");
    println!("web_page: {off}");
    assert_eq!(off["hidden"], true, "the page no longer says it's on: {off}");
    assert_eq!(off["ended"], true, "the device's microphone stopped: {off}");
    // Asked again, the person refuses: the page says so, and why, until the
    // app stops asking.
    let blocked = next("microphone blocked");
    println!("web_page: {blocked}");
    assert_eq!(
        blocked["text"],
        "Microphone blocked by the browser: org.waymore.WebPageTest can't hear you. Allow the microphone in this site's settings"
    );
    let unasked = next("microphone unasked");
    assert_eq!(unasked["hidden"], true, "said only while asked: {unasked}");
    assert_eq!(unasked["streams"], 1, "no stream opened when refused: {unasked}");
    assert!(clicked, "the click reached the app");
    assert!(keyed, "the A key reached the app");
    assert!(typed, "the A key's text reached the app");
    drop(_browser);
    drop(runtime);
}

/// Lossy windows in the page: a host told always to send lossy frames (VA-API
/// H.264) sends the page an app's two pictures, the second predicted from the
/// first, which WebCodecs decodes (the SDK waiting for each); the page shows
/// the app's picture closely, in its own colours (the stream says how they
/// were converted; browsers would assume BT.709). Skipped without VA-API
/// encoding. (The lossless refresh after, only in `auto`, is the lossless
/// path the other test covers, queued behind a decoding picture in the SDK's.)
#[test]
fn the_page_decodes_lossy_windows_through_webcodecs() {
    use pw_frame::VideoCodec;
    let Some(page) = page() else { return println!("web_page: the page isn't built (scripts/web.sh): skipped") };
    let Some(chromium) = chromium() else { return println!("web_page: no Chromium: skipped") };
    let (width, height) = (320u32, 200u32);
    if let Err(e) = pw_codec_ffmpeg::FfmpegH264::default().encoder(width, height) {
        return println!("web_page: no H.264 encoder ({e}): skipped");
    }
    let dir = std::env::temp_dir().join(format!("pwweblossy{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _scratch = Scratch(dir.clone());
    let (socket, cert) = (dir.join("host.sock"), dir.join("host.der"));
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
            .with_video(pw_codec_ffmpeg::FfmpegH264::default(), pw_session::CodecMode::Lossy);
        tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
        viewers.local_addr
    });
    let hash = std::fs::read_to_string(dir.join("web-cert-hash")).unwrap();
    // Smooth gradients (what H.264 keeps well), the second brighter.
    let gradient = move |shift: u32| -> Vec<u8> {
        (0..width * height)
            .flat_map(|i| [((i % width) * 200 / width + shift) as u8, ((i / width) * 200 / height + shift) as u8, 0x60, 0xff])
            .collect()
    };
    let second = gradient(20);
    std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&app_socket, "org.waymore.WebLossyTest").unwrap();
        let window = conn.create_window("Lossy", width, height).unwrap();
        conn.commit(window, width, height, 1.0, &gradient(0), &[], 0).unwrap();
        // The second when the page has shown the first (it presses B).
        loop {
            match conn.wait_event(Duration::from_millis(100)) {
                Some(AppEvent::Input { event: InputEvent::Key(k), .. }) if k.pressed && k.code == "KeyB" => {
                    conn.commit(window, width, height, 1.0, &gradient(20), &[], 0).unwrap();
                }
                Some(AppEvent::Disconnected) => return,
                _ => {}
            }
        }
    });
    let (reports, report) = mpsc::channel();
    let port = serve(page, reports);
    let url = format!("http://127.0.0.1:{port}/index.html#host={vp}&hash={}&code={code}&name=chromium&selftest=lossy", hash.trim());
    let mut reports = Reports { report, said: Vec::new() };
    let Some(_browser) = launch(&chromium, &dir, &url, &[]) else { return println!("web_page: no dbus-daemon: skipped") };
    // The app's BGRX as the canvas's RGBA.
    let rgba: Vec<i32> = second.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0], 255].map(i32::from)).collect();
    let pixels = |value: &serde_json::Value| -> Vec<i32> {
        value["pixels"].as_array().unwrap().iter().map(|v| v.as_i64().unwrap() as i32).collect()
    };
    let psnr = |got: &[i32]| {
        let mse = got.iter().zip(&rgba).map(|(a, b)| f64::from((a - b).pow(2))).sum::<f64>() / got.len() as f64;
        10.0 * (255.0f64.powi(2) / mse.max(1e-9)).log10()
    };
    let lossy = reports.next("lossy");
    let shown = pixels(&lossy);
    println!("web_page: WebCodecs decoded {}; the picture within {:.1} dB", lossy["decoded"], psnr(&shown));
    assert_eq!((lossy["width"].as_u64(), lossy["height"].as_u64()), (Some(320), Some(200)));
    assert!(lossy["decoded"].as_u64() >= Some(2), "both pictures decoded by WebCodecs: {}", lossy["decoded"]);
    assert_eq!(shown.len(), rgba.len());
    assert!(psnr(&shown) > 40.0, "close to the app's picture: {:.1} dB", psnr(&shown));
    drop(_browser);
    drop(runtime);
}

/// A UDP relay to `to` that counts the bytes it carries each way (to `to`,
/// from it): what the page's connection costs, as a network sees it. If
/// `lossy`, it loses every fifth packet from `to` after the first 40.
fn counting_relay(to: std::net::SocketAddr, lossy: bool) -> (std::net::SocketAddr, std::sync::Arc<[std::sync::atomic::AtomicU64; 2]>) {
    use std::{net::UdpSocket, sync::atomic::Ordering};
    let outer = UdpSocket::bind("127.0.0.1:0").unwrap();
    let inner = UdpSocket::bind("127.0.0.1:0").unwrap();
    inner.connect(to).unwrap();
    let addr = outer.local_addr().unwrap();
    let counts = std::sync::Arc::new([std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)]);
    let peer = std::sync::Arc::new(std::sync::Mutex::new(None));
    let (outer2, inner2, counts2, peer2) = (outer.try_clone().unwrap(), inner.try_clone().unwrap(), counts.clone(), peer.clone());
    std::thread::spawn(move || {
        let mut buf = [0u8; 65536];
        while let Ok((n, from)) = outer2.recv_from(&mut buf) {
            *peer2.lock().unwrap() = Some(from);
            counts2[0].fetch_add(n as u64, Ordering::Relaxed);
            let _ = inner2.send(&buf[..n]);
        }
    });
    let counts3 = counts.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 65536];
        let mut packets = 0u64;
        while let Ok(n) = inner.recv(&mut buf) {
            counts3[1].fetch_add(n as u64, Ordering::Relaxed);
            packets += 1;
            if lossy && packets > 40 && packets.is_multiple_of(5) {
                continue;
            }
            if let Some(to) = *peer.lock().unwrap() {
                let _ = outer.send_to(&buf[..n], to);
            }
        }
    });
    (addr, counts)
}

/// The page non-visual (`&nonvisual`, VP draft 42; docs/design/
/// non-visual-viewer.md): the app's picture never reaches it, its window's
/// panel is plain and its tree mirrored; typed into, 20 keys at a typist's
/// pace, the field the mirror shows follows, the app keeps drawing (told
/// each picture was taken), and the connection carries at most 20 kbit/s
/// each way, by the browser's own counters.
#[test]
fn the_page_non_visual_follows_typing_without_pictures_within_its_budget() {
    non_visual_typing(false);
}

/// As above on a path losing a fifth of what the host sends: Chromium
/// doesn't say what its WebTransport loses, but the host does (`PathLoss`,
/// draft 43), so the page copies input to datagrams, as natively, and every
/// key still arrives (the budget is a clean path's).
#[test]
fn the_page_non_visual_copies_input_when_the_host_says_the_path_loses() {
    non_visual_typing(true);
}

fn non_visual_typing(lossy: bool) {
    use pw_proto::common::Key;
    use std::sync::atomic::Ordering;
    let Some(page) = page() else { return println!("web_page: the page isn't built (scripts/web.sh): skipped") };
    let Some(chromium) = chromium() else { return println!("web_page: no Chromium: skipped") };
    let (width, height) = (400u32, 300u32);
    let dir = std::env::temp_dir().join(format!("pwwebnv{}{}", u8::from(lossy), std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _scratch = Scratch(dir.clone());
    let (socket, cert) = (dir.join("host.sock"), dir.join("host.der"));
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
        let session =
            pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory()).with_identity(identity);
        tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
        viewers.local_addr
    });
    let hash = std::fs::read_to_string(dir.join("web-cert-hash")).unwrap();
    let (vp, carried) = counting_relay(vp, lossy);
    // A red window with a button and the field typed into; each key goes
    // into the field and is drawn, and the app counts pictures taken.
    let (counts, counted) = mpsc::channel();
    std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&app_socket, "org.waymore.WebNonVisualTest").unwrap();
        let window = conn.create_window("Not seen", width, height).unwrap();
        let mut pixels: Vec<u8> = [0, 0, 0xc0, 0xff].repeat((width * height) as usize);
        conn.commit(window, width, height, 1.0, &pixels, &[], 0).unwrap();
        let field = |value: &str| A11yNode {
            id: 3,
            role: "TextInput".into(),
            label: "Message".into(),
            value: value.into(),
            states: A11yNode::FOCUSABLE | A11yNode::EDITABLE,
            ..Default::default()
        };
        let button = A11yNode { id: 2, role: "Button".into(), label: "Send".into(), states: A11yNode::FOCUSABLE, ..Default::default() };
        let root = A11yNode { id: 1, role: "Window".into(), label: "Not seen".into(), children: vec![2, 3], ..Default::default() };
        let tree = A11yUpdate {
            nodes: [root, button, field("")].iter().map(pw_a11y::whole).collect(),
            removed: vec![],
            root: 1,
            focus: 3,
            reset: true,
        };
        conn.a11y_update(window, tree, 0).unwrap();
        let (mut typed, mut drawn, mut taken) = (String::new(), 0u32, 0u32);
        loop {
            match conn.wait_event(Duration::from_millis(100)) {
                Some(AppEvent::Input { serial, event: InputEvent::Key(Key { key, pressed: true, .. }), .. }) => {
                    let old = field(&typed);
                    typed.push_str(&key);
                    let update = A11yUpdate {
                        nodes: pw_a11y::diff(&old, &field(&typed)).into_iter().collect(),
                        removed: vec![],
                        root: 1,
                        focus: 3,
                        reset: false,
                    };
                    conn.a11y_update(window, update, serial).unwrap();
                    // A character's cell drawn.
                    let x = 10 * typed.len() as u32;
                    for y in 140..156 {
                        let at = ((y * width + x) * 4) as usize;
                        pixels[at..at + 32].fill(0xff);
                    }
                    conn.commit(window, width, height, 1.0, &pixels, &[], serial).unwrap();
                    drawn += 1;
                    let _ = counts.send((drawn, taken));
                }
                Some(AppEvent::FrameDone { .. }) => {
                    taken += 1;
                    let _ = counts.send((drawn, taken));
                }
                Some(AppEvent::Disconnected) => return,
                _ => {}
            }
        }
    });
    let (reports, report) = mpsc::channel();
    let port = serve(page, reports);
    let url =
        format!("http://127.0.0.1:{port}/index.html#host={vp}&hash={}&code={code}&name=chromium&nonvisual&selftest=nonvisual", hash.trim());
    let mut reports = Reports { report, said: Vec::new() };
    let Some(_browser) = launch(&chromium, &dir, &url, &[]) else { return println!("web_page: no dbus-daemon: skipped") };
    let plain = reports.next("plain");
    println!("web_page: {plain}");
    assert_eq!((plain["width"].as_u64(), plain["height"].as_u64()), (Some(400), Some(300)), "the panel the window's size");
    let colours = plain["colours"].as_array().unwrap();
    assert_eq!(colours.len(), 1, "plain, one colour: {colours:?}");
    assert_ne!(colours[0], "192,0,0,255", "not the app's picture");
    assert_eq!(
        plain["nodes"],
        serde_json::json!([
            { "role": "application", "label": "Not seen" },
            { "role": "button", "label": "Send" },
            { "role": "textbox", "label": "Message" }
        ]),
        "the tree mirrored"
    );
    reports.next("typing");
    let bytes = || [0, 1].map(|i| carried[i].load(Ordering::Relaxed) as f64);
    let (started, before) = (Instant::now(), bytes());
    let typed = reports.next("typed");
    let (seconds, after) = (started.elapsed().as_secs_f64(), bytes());
    println!("web_page: {typed}");
    assert_eq!(typed["field"], typed["typed"], "the mirrored field follows the typing");
    assert_eq!(&typed["colours"], &plain["colours"], "still plain");
    let [up, down] = [0, 1].map(|i| (after[i] - before[i]) * 8.0 / 1000.0 / seconds);
    println!("web_page: typing over {seconds:.2} s: {down:.1} kbit/s down, {up:.1} up; {} keys copied", typed["repeated"]);
    if lossy {
        assert!(typed["repeated"].as_u64() > Some(0), "the host's losses told, input copied");
    } else {
        assert_eq!(typed["repeated"], 0, "a clean path: no copies");
        assert!(down <= 20.0, "{down:.1} kbit/s down");
        assert!(up <= 20.0, "{up:.1} kbit/s up");
    }
    // Every picture the app drew taken, so it kept drawing.
    let until = Instant::now() + WAIT;
    let (mut drawn, mut taken) = (0, 0);
    while (drawn < 20 || taken < drawn) && Instant::now() < until {
        if let Ok((d, t)) = counted.recv_timeout(Duration::from_millis(100)) {
            (drawn, taken) = (d, t);
        }
    }
    assert_eq!(drawn, 20, "the app heard every key");
    assert!(taken >= drawn, "each picture taken ({taken} of {drawn})");
    drop(_browser);
    drop(runtime);
}

/// Predictive echo in the page: a terminal-like window (8 × 16 cells, a
/// white block caret it reports as its text field's) is typed into. The app
/// answers the first character, confirming the predictor, and holds back
/// the second, which the page draws at once at the caret in the caret's
/// colour, moving the caret on; when the app answers, its picture replaces
/// the prediction exactly. A third it takes without drawing (a password
/// field): predicted, then taken away when its answer, changing only a
/// status row, comes with the caret where it was.
#[test]
fn the_page_draws_predictive_echo_until_the_app_answers() {
    echo(false);
}

/// The same on the desktop's canvas (`&desktop`): the window tiled over the
/// page, its picture stretched to its place with the prediction drawn on it.
#[test]
fn the_desktop_draws_predictive_echo_until_the_app_answers() {
    echo(true);
}

fn echo(desktop: bool) {
    use pw_proto::common::{Rect as LogicalRect, TextCaret, TextEdit, TextField};
    let Some(page) = page() else { return println!("web_page: the page isn't built (scripts/web.sh): skipped") };
    let Some(chromium) = chromium() else { return println!("web_page: no Chromium: skipped") };
    const W: u32 = 160;
    const H: u32 = 40;
    let dir = std::env::temp_dir().join(format!("pwwebecho{}{}", if desktop { "desk" } else { "" }, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _scratch = Scratch(dir.clone());
    let (socket, cert) = (dir.join("host.sock"), dir.join("host.der"));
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
        let session =
            pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory()).with_identity(identity);
        tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
        viewers.local_addr
    });
    let hash = std::fs::read_to_string(dir.join("web-cert-hash")).unwrap();
    // The terminal with `typed` characters (each a grey box) and the caret
    // after them; with `status`, a status row below.
    let screen = |typed: usize, status: bool| -> Vec<u8> {
        let mut pixels = [0x20, 0x20, 0x20, 0xff].repeat((W * H) as usize);
        if status {
            for p in pixels[(32 * W * 4) as usize..(36 * W * 4) as usize].as_chunks_mut::<4>().0 {
                p[..3].fill(0x40);
            }
        }
        let mut fill = |x0: u32, colour: u8| {
            for y in 12..28 {
                for x in x0..x0 + 8 {
                    pixels[((y * W + x) * 4) as usize..][..3].fill(colour);
                }
            }
        };
        for n in 0..typed as u32 {
            fill(8 + 8 * n, 0x80);
        }
        fill(8 + 8 * typed as u32, 0xff);
        pixels
    };
    let (answered, hidden) = (screen(2, false), screen(2, true));
    std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&app_socket, "org.waymore.WebEchoTest").unwrap();
        let window = conn.create_window("Echo", W, H).unwrap();
        let answer = |conn: &mut Connection, typed: usize, serial: u64| {
            conn.commit(window, W, H, 1.0, &screen(typed.min(2), typed > 2), &[], serial).unwrap();
            let typed = typed.min(2);
            let rect = LogicalRect { x: f64::from(8 + 8 * typed as u32), y: 12.0, width: 8.0, height: 16.0 };
            let caret = TextCaret { rect: Some(rect), ..Default::default() };
            conn.set_text_field(window, TextField { enabled: true, caret: Some(caret), ..Default::default() }, serial).unwrap();
        };
        answer(&mut conn, 0, 0);
        let mut typed = 0;
        loop {
            match conn.wait_event(Duration::from_millis(100)) {
                Some(AppEvent::Input { event: InputEvent::Text(TextEdit::Commit { text, .. }), serial, .. }) => {
                    typed += text.chars().count();
                    // The first answered at once; the second held; the third
                    // (not drawn) answered after a while.
                    if typed == 1 {
                        answer(&mut conn, typed, serial);
                    } else if typed == 3 {
                        std::thread::sleep(Duration::from_millis(300));
                        answer(&mut conn, typed, serial);
                    }
                }
                Some(AppEvent::Input { event: InputEvent::Key(k), serial, .. }) if k.pressed && k.code == "F2" => {
                    answer(&mut conn, typed, serial);
                }
                Some(AppEvent::Disconnected) => return,
                _ => {}
            }
        }
    });
    let (reports, report) = mpsc::channel();
    let port = serve(page, reports);
    let url = format!(
        "http://127.0.0.1:{port}/index.html#host={vp}&hash={}&code={code}&name=chromium{}&selftest=echo",
        hash.trim(),
        if desktop { "&desktop" } else { "" }
    );
    let mut reports = Reports { report, said: Vec::new() };
    let Some(_browser) = launch(&chromium, &dir, &url, &[]) else { return println!("web_page: no dbus-daemon: skipped") };
    let predicted = reports.next("predicted");
    println!("web_page: predicted {predicted}");
    // The second cell holds a glyph in the caret's colour over the background.
    let bright = predicted["bright"].as_u64().unwrap();
    assert!((4..100).contains(&bright), "a glyph drawn in the second cell: {bright} of 128 pixels bright");
    assert_eq!(predicted["caret"], serde_json::json!([255, 255, 255, 255]), "the caret moved on a cell");
    assert_eq!(predicted["answered"], serde_json::json!([0x80, 0x80, 0x80, 255]), "the app's own first character");
    let shown = reports.next("answered");
    let shown: Vec<u8> = shown["pixels"].as_array().unwrap().iter().map(|v| v.as_u64().unwrap() as u8).collect();
    let rgba: Vec<u8> = answered.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0], 255]).collect();
    let wrong = shown.iter().zip(&rgba).filter(|(a, b)| a != b).count();
    assert_eq!(wrong, 0, "the app's answer replaced the prediction exactly ({wrong} values differ)");
    let after = reports.next("hidden");
    assert_eq!(after["predicted"], true, "the third character was predicted");
    let shown: Vec<u8> = after["pixels"].as_array().unwrap().iter().map(|v| v.as_u64().unwrap() as u8).collect();
    let rgba: Vec<u8> = hidden.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0], 255]).collect();
    let wrong = shown.iter().zip(&rgba).filter(|(a, b)| a != b).count();
    assert_eq!(wrong, 0, "the missed prediction was taken away ({wrong} values differ)");
    drop(_browser);
    drop(runtime);
}

/// Windows' cursors in the page: an app's two windows, "Picture" with its
/// own picture (8 × 4 at scale 2: half-transparent red, then opaque blue;
/// its hotspot at (6, 2)) and "Shape" with the crosshair. Each panel's
/// canvas has its window's cursor: the picture as the browser shows it,
/// straight RGBA at its logical size (4 × 2, the hotspot (3, 1)), decoded
/// back by the page; the shape by its CSS name.
#[test]
fn the_pages_cursors_are_the_windows() {
    cursors(false, false, false);
}

/// As [`the_pages_cursors_are_the_windows`], with large cursors (the
/// settings' `cursor_size` 48, twice the browser's 24): the crosshair is
/// the SDK's drawing, as SVG, 48 pixels with its hotspot in the middle,
/// falling back to the browser's own; the picture shown twice the size, 8
/// × 4 with its hotspot (6, 2).
#[test]
fn the_pages_large_cursors_are_drawn_at_the_settings_size() {
    cursors(false, true, false);
}

/// As [`the_pages_cursors_are_the_windows`], on a screen of two pixels a
/// CSS pixel: the picture offered twice (`image-set()`), at 4 × 2 and at
/// its own 8 × 4 pixels for 2x, the hotspot (3, 1) in CSS pixels.
#[test]
fn the_pages_cursor_pictures_are_sharp_on_a_dense_screen() {
    cursors(false, false, true);
}

/// Large cursors on a screen of two pixels a CSS pixel: the crosshair's SVG
/// and the enlarged picture offered at twice their pixels too.
#[test]
fn the_pages_large_cursors_are_sharp_on_a_dense_screen() {
    cursors(false, true, true);
}

/// As [`the_pages_cursors_are_the_windows`], in desktop mode: the canvas
/// has the cursor of the window under the pointer, back again over the
/// first, and the default once the pointer leaves.
#[test]
fn the_desktops_cursor_is_the_windows_under_the_pointer() {
    cursors(true, false, false);
}

/// The desktop's, with large cursors.
#[test]
fn the_desktops_large_cursors_are_drawn_at_the_settings_size() {
    cursors(true, true, false);
}

fn cursors(desktop: bool, large: bool, dense: bool) {
    let Some(page) = page() else { return println!("web_page: the page isn't built (scripts/web.sh): skipped") };
    let Some(chromium) = chromium() else { return println!("web_page: no Chromium: skipped") };
    let dir = std::env::temp_dir().join(format!(
        "pwwebcursor{}{}{}{}",
        if desktop { "desk" } else { "" },
        if large { "large" } else { "" },
        if dense { "dense" } else { "" },
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _scratch = Scratch(dir.clone());
    let (socket, cert) = (dir.join("host.sock"), dir.join("host.der"));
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
        let settings = pw_proto::common::AccessibilitySettings { cursor_size: if large { 48.0 } else { 0.0 }, ..Default::default() };
        let session = pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory())
            .with_identity(identity)
            .with_records(Default::default(), settings);
        tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
        viewers.local_addr
    });
    let hash = std::fs::read_to_string(dir.join("web-cert-hash")).unwrap();
    std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&app_socket, "org.waymore.WebCursorTest").unwrap();
        let mut windows = Vec::new();
        for (title, colour) in [("Picture", [0, 0, 0xc0, 0xff]), ("Shape", [0, 0xc0, 0, 0xff])] {
            let window = conn.create_window(title, 100, 100).unwrap();
            conn.commit(window, 100, 100, 1.0, &colour.repeat(100 * 100), &[], 0).unwrap();
            windows.push((window, colour));
        }
        // Premultiplied BGRA: the left half half-transparent red, the right opaque blue.
        let picture: Vec<u8> = (0..8 * 4).flat_map(|i| if i % 8 < 4 { [0, 0, 128, 128] } else { [255, 0, 0, 255] }).collect();
        conn.set_cursor_image(windows[0].0, 8, 4, 2.0, (6, 2), &picture).unwrap();
        conn.set_cursor_shape(windows[1].0, pw_proto::common::CursorShape::Crosshair).unwrap();
        loop {
            match conn.wait_event(Duration::from_millis(100)) {
                Some(AppEvent::Configure { window, width, height, scale, .. }) => {
                    let Some(&(_, colour)) = windows.iter().find(|w| w.0 == window) else { continue };
                    let (w, h) = ((f64::from(width) * scale).round() as u32, (f64::from(height) * scale).round() as u32);
                    conn.commit(window, w, h, scale, &colour.repeat((w * h) as usize), &[], 0).unwrap();
                }
                Some(AppEvent::Disconnected) => return,
                _ => {}
            }
        }
    });
    let (reports, report) = mpsc::channel();
    let port = serve(page, reports);
    let url = format!(
        "http://127.0.0.1:{port}/index.html#host={vp}&hash={}&code={code}&name=chromium{}&selftest=cursors",
        hash.trim(),
        if desktop { "&desktop" } else { "" }
    );
    let mut reports = Reports { report, said: Vec::new() };
    let extra: &[&str] = if dense { &["--force-device-scale-factor=2"] } else { &[] };
    let Some(_browser) = launch(&chromium, &dir, &url, extra) else { return println!("web_page: no dbus-daemon: skipped") };
    let shown = reports.next("cursors");
    // Each picture once, or on a dense screen with one at twice its pixels
    // too; their pixels as `pixels`' are at their own size.
    let sharp = |p: &serde_json::Value| {
        let sharp = p["sharp"].as_array().cloned().unwrap_or_default();
        if !dense {
            assert!(sharp.is_empty(), "one picture at one pixel a CSS pixel: {sharp:?}");
            return None;
        }
        assert_eq!(p["devicePixelRatio"], 2, "Chromium two pixels a CSS pixel");
        assert_eq!(sharp.len(), 1, "a sharp picture beside it");
        let s = sharp[0].clone();
        assert_eq!(s["density"], 2);
        assert_eq!(
            (&s["width"], &s["height"]),
            (&serde_json::json!(p["width"].as_i64().unwrap() * 2), &serde_json::json!(p["height"].as_i64().unwrap() * 2))
        );
        Some(s)
    };
    let shape = &shown["shape"];
    if large {
        // The SDK's crosshair: black bars outlined white, its middle open.
        assert_eq!(
            (&shape["width"], &shape["height"], &shape["hotspot"], &shape["fallback"]),
            (&serde_json::json!(48), &serde_json::json!(48), &serde_json::json!([24, 24]), &serde_json::json!("crosshair")),
            "Shape's drawn at the settings' size"
        );
        let px: Vec<i64> = shape["pixels"].as_array().unwrap().iter().map(|v| v.as_i64().unwrap()).collect();
        let px = px.as_chunks::<4>().0;
        let (black, white) = (px.iter().filter(|p| **p == [0, 0, 0, 255]).count(), px.iter().filter(|p| **p == [255; 4]).count());
        assert!(black > 100 && white > 100, "{black} black and {white} white pixels");
        assert_eq!(px[24 * 48 + 24][3], 0, "the crosshair's middle open");
        if let Some(s) = sharp(shape) {
            let px: Vec<i64> = s["pixels"].as_array().unwrap().iter().map(|v| v.as_i64().unwrap()).collect();
            assert_eq!(px.as_chunks::<4>().0[48 * 96 + 48][3], 0, "the sharp crosshair's middle open");
        }
    } else {
        assert_eq!(*shape, "crosshair", "Shape's cursor, by its CSS name");
    }
    // Twice the size with large cursors.
    let k = if large { 2 } else { 1 };
    let picture = &shown["picture"];
    assert_eq!(
        (&picture["width"], &picture["height"], &picture["hotspot"]),
        (&serde_json::json!(4 * k), &serde_json::json!(2 * k), &serde_json::json!([3 * k, k])),
        "Picture's at its logical size, its hotspot with it: {picture}"
    );
    let as_drawn = |picture: &serde_json::Value, k: usize| {
        let pixels: Vec<i64> = picture["pixels"].as_array().unwrap().iter().map(|v| v.as_i64().unwrap()).collect();
        let (red, blue) = ([255, 0, 0, 128], [0, 0, 255, 255]);
        let row = [vec![red; 2 * k], vec![blue; 2 * k]].concat().concat();
        let off = pixels.iter().zip(row.repeat(2 * k)).filter(|(a, b)| (**a - b).abs() > 1).count();
        assert_eq!(off, 0, "the picture straight RGBA, as the app drew it: {pixels:?}");
    };
    as_drawn(picture, k);
    // At 2x, the app's own pixels (scale 2: 8 × 4), and large twice that.
    if let Some(s) = sharp(picture) {
        as_drawn(&s, 2 * k);
    }
    if desktop {
        assert_eq!(shown["back"], true, "Picture's again back over it");
        assert_eq!(shown["left"], "default", "the default once the pointer left");
    }
    drop(_browser);
    drop(runtime);
}

/// Desktop mode in the page (`&desktop`): the session as one desktop on a
/// canvas filling the page, laid out by the viewer SDK's window manager. An
/// app's two windows, driven, tile side by side at half the page each (the
/// app redraws at the size it's given), each one's tree mirrored in a group
/// named by its title; a click goes to the window under it in its own
/// points and the keys follow it, and Super+Left moves them to the other
/// window, the canvas's active descendant with them; Super+Left itself goes
/// to no app.
#[test]
fn the_page_shows_the_session_as_one_desktop() {
    let Some(page) = page() else { return println!("web_page: the page isn't built (scripts/web.sh): skipped") };
    let Some(chromium) = chromium() else { return println!("web_page: no Chromium: skipped") };
    let dir = std::env::temp_dir().join(format!("pwwebdesk{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _scratch = Scratch(dir.clone());
    let (socket, cert) = (dir.join("host.sock"), dir.join("host.der"));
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
        let session =
            pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory()).with_identity(identity);
        tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
        viewers.local_addr
    });
    let hash = std::fs::read_to_string(dir.join("web-cert-hash")).unwrap();
    // Two windows, red and green, each with a button; drawn at whatever size
    // they're given. What input reaches which: (window's title, what).
    let (heard, hear) = mpsc::channel::<(&str, String)>();
    std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&app_socket, "org.waymore.WebDesktopTest").unwrap();
        let colours = [("Left", [0, 0, 0xc0, 0xff]), ("Right", [0, 0xc0, 0, 0xff])];
        let mut windows = Vec::new();
        for (title, colour) in colours {
            let window = conn.create_window(title, 100, 100).unwrap();
            conn.commit(window, 100, 100, 1.0, &colour.repeat(100 * 100), &[], 0).unwrap();
            let node = |id, role: &str, label: &str, children: Vec<u64>| {
                let (states, actions) = if role == "Button" { (A11yNode::FOCUSABLE, A11yNode::CAN_CLICK) } else { (0, 0) };
                pw_a11y::whole(&A11yNode { id, role: role.into(), label: label.into(), states, actions, children, ..Default::default() })
            };
            let tree = A11yUpdate {
                nodes: vec![node(1, "Window", title, vec![2]), node(2, "Button", &format!("{title} button"), vec![])],
                removed: vec![],
                root: 1,
                focus: 2,
                reset: true,
            };
            conn.a11y_update(window, tree, 0).unwrap();
            windows.push((window, title, colour));
        }
        let mut at = (0.0, 0.0);
        loop {
            match conn.wait_event(Duration::from_millis(100)) {
                Some(AppEvent::Configure { window, width, height, scale, .. }) => {
                    let Some(&(_, _, colour)) = windows.iter().find(|w| w.0 == window) else { continue };
                    let (w, h) = ((f64::from(width) * scale).round() as u32, (f64::from(height) * scale).round() as u32);
                    conn.commit(window, w, h, scale, &colour.repeat((w * h) as usize), &[], 0).unwrap();
                }
                Some(AppEvent::Input { window, event, .. }) => {
                    let Some(&(_, title, _)) = windows.iter().find(|w| w.0 == window) else { continue };
                    match event {
                        InputEvent::PointerMotion { x, y } => at = (x, y),
                        InputEvent::PointerButton { pressed: true, .. } => drop(heard.send((title, format!("click {} {}", at.0, at.1)))),
                        InputEvent::Key(k) if k.pressed => drop(heard.send((title, format!("key {}", k.code)))),
                        _ => {}
                    }
                }
                Some(AppEvent::Disconnected) => return,
                _ => {}
            }
        }
    });
    let (reports, report) = mpsc::channel();
    let port = serve(page, reports);
    let url =
        format!("http://127.0.0.1:{port}/index.html#host={vp}&hash={}&code={code}&name=chromium&desktop&selftest=desktop", hash.trim());
    let mut reports = Reports { report, said: Vec::new() };
    let Some(_browser) = launch(&chromium, &dir, &url, &[]) else { return println!("web_page: no dbus-daemon: skipped") };
    let tiled = reports.next("tiled");
    println!("web_page: {tiled}");
    assert_eq!(tiled["left"], serde_json::json!([0xc0, 0, 0, 255]), "the left half the red window's");
    assert_eq!(tiled["right"], serde_json::json!([0, 0xc0, 0, 255]), "the right half the green window's");
    let groups = tiled["groups"].as_array().unwrap();
    for title in ["Left", "Right"] {
        let group = groups.iter().find(|g| g["label"] == title).unwrap_or_else(|| panic!("{title}'s group: {groups:?}"));
        assert_eq!(group["buttons"], serde_json::json!([format!("{title} button")]), "its tree mirrored in it");
    }
    let (width, height) = (tiled["width"].as_f64().unwrap(), tiled["height"].as_f64().unwrap());
    let input = reports.next("input");
    assert_eq!(input["clicked"], "Right button", "the canvas's active descendant follows the keys to the window clicked");
    assert_eq!(input["active"], "Left button", "and to the one Super+Left moved them to");
    // Full screen with the keyboard locked: offered by this Chromium; a
    // button first in the tab order; full screen first, then the lock, then
    // the keys to the session; its button hidden meanwhile; said; let go.
    let full = reports.next("fullscreen");
    println!("web_page: {full}");
    assert_eq!(full["offered"], serde_json::json!({ "fullscreen": true, "lock": true }), "Chromium offers both");
    assert_eq!(full["before"], serde_json::json!({ "hidden": false, "name": "Full screen", "tabFirst": true }));
    assert_eq!(full["entered"]["calls"], serde_json::json!(["fullscreen", "lock"]), "the lock asks for full screen first");
    assert_eq!((&full["entered"]["hidden"], &full["entered"]["focused"]), (&serde_json::json!(true), &serde_json::json!(true)));
    assert_eq!(full["entered"]["said"], "Full screen: every key goes to the session. Hold Escape to leave.");
    assert_eq!(full["left"]["calls"], serde_json::json!(["fullscreen", "lock", "unlock"]));
    assert_eq!((&full["left"]["hidden"], &full["left"]["said"]), (&serde_json::json!(false), &serde_json::json!("Left full screen.")));
    let mut got = Vec::new();
    while let Ok(event) = hear.recv_timeout(Duration::from_secs(2)) {
        got.push(event);
        if got.len() == 3 {
            break;
        }
    }
    println!("web_page: the app heard {got:?}");
    // (The page's pointer offsets are whole pixels.)
    let click = format!("click {} {}", (width * 3.0 / 4.0).floor() - width / 2.0, (height / 2.0).floor());
    assert_eq!(
        got,
        [("Right", click), ("Right", "key KeyK".to_string()), ("Left", "key KeyL".to_string())],
        "the click in the right window's own points, keys to it, then (Super+Left, the window manager's) to the left"
    );
    drop(_browser);
    drop(runtime);
}

/// A pairing link (`hostctl pair --web`): the host serves the page itself
/// over HTTPS where viewers connect, with its own certificate, and the
/// files only by exact path, under a content security policy; the page,
/// opened at `https://<host>/#code=…` with nothing else in the link, asks
/// its host for the certificate browsers pin, attaches to it, and pairs by
/// the code (the app hears what it types: an unpaired browser is refused).
/// Nothing the page does breaks the policy.
/// Menus as data in the page: an app's window with a menu bar (File, Edit
/// with Zoom's radio items, a disabled Help) drawn as an ARIA menubar, each
/// item with its role and states; walked by F10 and arrows to Large, whose
/// choice reaches the app; and its context menu, shown at a right click,
/// chosen from by a click and dismissed by Escape and by the focus leaving,
/// each answer the app's.
#[test]
fn the_pages_menus_are_aria_menus_whose_choices_reach_the_app() {
    menus(false);
}

/// The same context menus on the desktop's canvas (`&desktop`), at the
/// click in the window's place.
#[test]
fn the_desktops_context_menus_are_aria_menus_whose_choices_reach_the_app() {
    menus(true);
}

fn menus(desktop: bool) {
    use pw_libap::{LogicalRect, Menu, MenuItem, MenuItemKind};
    use serde_json::json;
    let Some(page) = page() else { return println!("web_page: the page isn't built (scripts/web.sh): skipped") };
    let Some(chromium) = chromium() else { return println!("web_page: no Chromium: skipped") };
    let dir = std::env::temp_dir().join(format!("pwwebmenu{}{}", if desktop { "desk" } else { "" }, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _scratch = Scratch(dir.clone());
    let (socket, cert) = (dir.join("host.sock"), dir.join("host.der"));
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
        let session =
            pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory()).with_identity(identity);
        tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
        viewers.local_addr
    });
    let hash = std::fs::read_to_string(dir.join("web-cert-hash")).unwrap();
    let item = |id, label: &str| MenuItem { id, label: label.into(), ..Default::default() };
    let kind = |kind: MenuItemKind, item: MenuItem| MenuItem { kind: kind as i32, ..item };
    let sub = |id, label: &str, items| MenuItem { submenu: Some(Menu { items }), ..kind(MenuItemKind::Submenu, item(id, label)) };
    let separator = kind(MenuItemKind::Separator, item(0, ""));
    let zoom = sub(
        102,
        "Zoom",
        vec![kind(MenuItemKind::Radio, item(20, "Small")), MenuItem { checked: true, ..kind(MenuItemKind::Radio, item(21, "Large")) }],
    );
    let bar = Menu {
        items: vec![
            sub(
                100,
                "File",
                vec![item(1, "New"), MenuItem { accelerator: "Ctrl+O".into(), ..item(2, "Open…") }, separator.clone(), item(3, "Quit")],
            ),
            sub(
                101,
                "Edit",
                vec![
                    MenuItem { accelerator: "Ctrl+C".into(), ..item(10, "Copy") },
                    MenuItem { disabled: true, ..item(11, "Paste") },
                    separator,
                    MenuItem { checked: true, ..kind(MenuItemKind::Check, item(12, "Word wrap")) },
                    zoom,
                ],
            ),
            MenuItem { disabled: true, ..sub(103, "Help", vec![item(30, "About")]) },
        ],
    };
    let context = Menu { items: vec![MenuItem { disabled: true, ..item(40, "Cut") }, item(41, "Copy")] };
    // What the app heard: "bar <item>", "menu <menu> <item>", "menu <menu> closed".
    let (heard, hear) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&app_socket, "org.waymore.WebMenuTest").unwrap();
        let window = conn.create_window("Menus", 200, 100).unwrap();
        conn.set_menu_bar(window, bar).unwrap();
        let picture =
            |side: u32| pw_libap::IconImage { width: side, height: side, pixels: [0, 0x80, 0, 0x80].repeat((side * side) as usize).into() };
        conn.set_window_icon(window, &[picture(16), picture(32)]).unwrap();
        conn.commit(window, 200, 100, 1.0, &[0xd0; 200 * 100 * 4], &[], 0).unwrap();
        let (mut at, mut shown) = ((0.0, 0.0), 0);
        loop {
            let said = match conn.wait_event(Duration::from_millis(100)) {
                Some(AppEvent::Input { event: InputEvent::PointerMotion { x, y }, .. }) => {
                    at = (x, y);
                    continue;
                }
                Some(AppEvent::Input { event: InputEvent::PointerButton { button: 2, pressed: true }, serial, .. }) => {
                    shown += 1;
                    let anchor = LogicalRect { x: at.0, y: at.1, width: 1.0, height: 1.0 };
                    conn.show_menu(window, shown, context.clone(), anchor, serial).unwrap();
                    continue;
                }
                Some(AppEvent::MenuBarChosen { item, .. }) => format!("bar {item}"),
                Some(AppEvent::MenuChosen { menu, item, .. }) => format!("menu {menu} {item}"),
                Some(AppEvent::MenuClosed { menu, .. }) => format!("menu {menu} closed"),
                Some(AppEvent::Disconnected) => return,
                _ => continue,
            };
            let _ = heard.send(said);
        }
    });
    let (reports, report) = mpsc::channel();
    let port = serve(page, reports);
    let url = format!(
        "http://127.0.0.1:{port}/index.html#host={vp}&hash={}&code={code}&name=chromium&selftest=menus{}",
        hash.trim(),
        if desktop { "&desktop" } else { "" }
    );
    let mut reports = Reports { report, said: Vec::new() };
    let Some(_browser) = launch(&chromium, &dir, &url, &[]) else { return println!("web_page: no dbus-daemon: skipped") };
    let next_heard = || hear.recv_timeout(WAIT).expect("the app heard the menus' answer");
    if !desktop {
        walked_bar(&mut reports);
        assert_eq!(next_heard(), "bar 21", "Large reached the app");
    }
    let popup = reports.next("popup");
    println!("web_page: popup {popup}");
    assert_eq!(popup["focused"], true, "the menu has the keys");
    let at: Vec<f64> = popup["at"].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
    // Below the click by its 1-pixel anchor (stretched with the window on the desktop).
    assert!(at[0].abs() < 1.5 && (0.5..8.0).contains(&at[1]), "at the click, below its anchor: {at:?}");
    let items: Vec<_> =
        popup["items"].as_array().unwrap().iter().map(|i| (i["label"].as_str().unwrap(), i["disabled"].as_bool().unwrap())).collect();
    assert_eq!(items, [("Cut", true), ("Copy", false)]);
    let left = reports.next("left");
    println!("web_page: left {left}");
    assert_eq!(
        (&left["chosen"], &left["escaped"], &left["left"], &left["focused"]),
        (&json!("canvas"), &json!(true), &json!(true), &json!("canvas"))
    );
    assert_eq!(next_heard(), "menu 1 41", "Copy reached the app");
    assert_eq!(next_heard(), "menu 2 closed", "Escape dismissed it");
    assert_eq!(next_heard(), "menu 3 closed", "the focus leaving dismissed it");
    drop(_browser);
    drop(runtime);
}

/// An app's copied files (draft 48) onto the device as a download: the
/// page offers them while the session's clipboard has them, pulls them
/// through the files core into its memory when Download is pressed, and
/// hands the browser one ZIP of a note and a folder of 300 KiB, which an
/// unzipper of its own (Python's) finds whole and byte for byte the app's.
#[test]
fn an_apps_copied_files_are_downloaded_from_the_page() {
    downloads(false);
}

/// The same in desktop mode (`&desktop`), the notice over the desktop.
#[test]
fn an_apps_copied_files_are_downloaded_from_the_desktop() {
    downloads(true);
}

fn downloads(desktop: bool) {
    use serde_json::json;
    let Some(page) = page() else { return println!("web_page: the page isn't built (scripts/web.sh): skipped") };
    let Some(chromium) = chromium() else { return println!("web_page: no Chromium: skipped") };
    let Some(app) = ["debug", "release"].iter().map(|p| root().join("target").join(p).join("examples/clipboard")).find(|p| p.exists())
    else {
        return println!("web_page: the clipboard example isn't built (cargo build -p pw-libap --example clipboard): skipped");
    };
    let dir = std::env::temp_dir().join(format!("pwwebdownload{}{}", if desktop { "desk" } else { "" }, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let session_files = dir.join("session");
    std::fs::create_dir_all(session_files.join("photos")).unwrap();
    let _scratch = Scratch(dir.clone());
    let big: Vec<u8> = (0..300 * 1024 + 7).map(|i| (i % 239) as u8).collect();
    std::fs::write(session_files.join("photos/big.raw"), &big).unwrap();
    std::fs::write(session_files.join("a note.txt"), b"remember the tea").unwrap();
    let (socket, cert) = (dir.join("host.sock"), dir.join("host.der"));
    let mut identity = pw_session::Identity::new(Vec::new(), [3; 32], [0x5a; 32]);
    let code = identity.new_code(pw_session::Role::Control, "", 0);
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let state = dir.join("state");
    let vp = runtime.block_on(async move {
        let (sink, events) = pw_session_shell::channel();
        let (apps, accept_apps) = pw_ap_socket::bind(&socket, sink.clone()).unwrap();
        let options = pw_quic::server::ServerOptions { new_coder: pw_fec_rs::ReedSolomon::default, sender: Default::default() };
        let viewers = pw_quic::server::listen("127.0.0.1:0".parse().unwrap(), &cert, sink, options).unwrap();
        tokio::spawn(accept_apps);
        tokio::spawn(viewers.accept);
        let session = pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory())
            .with_identity(identity)
            .with_file_serving();
        let store = pw_device_file::StateFiles::new(state);
        tokio::spawn(pw_session_shell::run_with_store(session, events, apps, viewers.server, store));
        viewers.local_addr
    });
    let hash = std::fs::read_to_string(dir.join("web-cert-hash")).unwrap();
    let (reports, report) = mpsc::channel();
    let port = serve(page, reports);
    let url = format!(
        "http://127.0.0.1:{port}/index.html#host={vp}&hash={}&code={code}&name=chromium&selftest=downloads{}",
        hash.trim(),
        if desktop { "&desktop" } else { "" }
    );
    let mut reports = Reports { report, said: Vec::new() };
    let Some(_browser) = launch(&chromium, &dir, &url, &[]) else { return println!("web_page: no dbus-daemon: skipped") };
    // The app copies once the page is there, so the page is the viewer offered it.
    std::thread::sleep(Duration::from_millis(500));
    let mut cmd = std::process::Command::new(&app);
    cmd.arg(session_files.join("a note.txt"))
        .arg(session_files.join("photos"))
        .env("POST_WAYLAND_SOCKET", dir.join("host.sock"))
        .env("XDG_RUNTIME_DIR", &dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null());
    let _app = pw_testkit::process::Running::spawn(cmd).unwrap();
    let notice = reports.next("notice");
    assert_eq!(notice, json!({"step": "notice", "label": "Copied files", "role": "group", "button": "Download"}));
    let got = reports.next("downloaded");
    assert_eq!(got["name"], "Copied files.zip");
    let hex = got["hex"].as_str().unwrap();
    let bytes: Vec<u8> = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()).collect();
    let (zip, out) = (dir.join("got.zip"), dir.join("unzipped"));
    std::fs::write(&zip, &bytes).unwrap();
    let unzip = std::process::Command::new("python3")
        .args(["-I", "-c", "import sys, zipfile; z = zipfile.ZipFile(sys.argv[1]); assert z.testzip() is None; z.extractall(sys.argv[2]); print(sorted(z.namelist()))"])
        .arg(&zip)
        .arg(&out)
        .output()
        .unwrap();
    let names = String::from_utf8_lossy(&unzip.stdout);
    assert!(unzip.status.success(), "the ZIP didn't unzip: {}", String::from_utf8_lossy(&unzip.stderr));
    assert_eq!(names.trim(), "['a note.txt', 'photos/', 'photos/big.raw']");
    assert_eq!(std::fs::read(out.join("a note.txt")).unwrap(), b"remember the tea");
    assert!(std::fs::read(out.join("photos/big.raw")).unwrap() == big, "the folder's file, byte for byte");
    drop(_browser);
    drop(runtime);
}

/// An app's actions (draft 49) behind its window's Actions button: an
/// ARIA menu of its labels, whose choice reaches the app as the action
/// invoked with a token; the button hidden once the app has none.
#[test]
fn an_apps_actions_are_a_menu_behind_its_windows_actions_button() {
    actions(false);
}

/// The same in desktop mode (`&desktop`): the desktop's Actions button,
/// for the focused window's app.
#[test]
fn an_apps_actions_are_a_menu_behind_the_desktops_actions_button() {
    actions(true);
}

fn actions(desktop: bool) {
    use serde_json::json;
    let Some(page) = page() else { return println!("web_page: the page isn't built (scripts/web.sh): skipped") };
    let Some(chromium) = chromium() else { return println!("web_page: no Chromium: skipped") };
    let dir = std::env::temp_dir().join(format!("pwwebactions{}{}", if desktop { "desk" } else { "" }, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _scratch = Scratch(dir.clone());
    let (socket, cert) = (dir.join("host.sock"), dir.join("host.der"));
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
        let session =
            pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory()).with_identity(identity);
        tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
        viewers.local_addr
    });
    let hash = std::fs::read_to_string(dir.join("web-cert-hash")).unwrap();
    // What the app heard: the action invoked and its token's length.
    let (heard, hear) = mpsc::channel::<(String, usize)>();
    std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&app_socket, "org.waymore.WebActionsTest").unwrap();
        let window = conn.create_window("Actions", 200, 100).unwrap();
        let action = |id: &str, label: &str| pw_libap::AppAction { id: id.into(), label: label.into() };
        conn.set_actions(&[action("note", "Take a Note"), action("new-window", "New Window")]).unwrap();
        conn.commit(window, 200, 100, 1.0, &[0xd0; 200 * 100 * 4], &[], 0).unwrap();
        loop {
            match conn.wait_event(Duration::from_millis(100)) {
                Some(AppEvent::ActionInvoked { action, token, .. }) => {
                    // Taken away after: the page hides the button.
                    conn.set_actions(&[]).unwrap();
                    let _ = heard.send((action, token.len()));
                }
                Some(AppEvent::Disconnected) => return,
                _ => {}
            }
        }
    });
    let (reports, report) = mpsc::channel();
    let port = serve(page, reports);
    let url = format!(
        "http://127.0.0.1:{port}/index.html#host={vp}&hash={}&code={code}&name=chromium&selftest=actions{}",
        hash.trim(),
        if desktop { "&desktop" } else { "" }
    );
    let mut reports = Reports { report, said: Vec::new() };
    let Some(_browser) = launch(&chromium, &dir, &url, &[]) else { return println!("web_page: no dbus-daemon: skipped") };
    let button = reports.next("button");
    assert_eq!((&button["label"], &button["haspopup"]), (&json!("Actions"), &json!("menu")), "the button: {button}");
    let menu = reports.next("menu");
    println!("web_page: actions {menu}");
    assert_eq!(menu["label"], "Actions");
    let items: Vec<_> =
        menu["items"].as_array().unwrap().iter().map(|i| (i["role"].as_str().unwrap(), i["label"].as_str().unwrap())).collect();
    assert_eq!(items, [("menuitem", "Take a Note"), ("menuitem", "New Window")]);
    assert_eq!(menu["focused"], true, "the menu has the keys");
    assert!((0.0..4.0).contains(&menu["below"].as_f64().unwrap()), "below the button: {menu}");
    let (action, token) = hear.recv_timeout(WAIT).expect("the app heard its action invoked");
    assert_eq!((action.as_str(), token > 0), ("new-window", true), "New Window, with a token");
    assert_eq!(reports.next("gone")["hidden"], true);
    drop(_browser);
    drop(runtime);
}

/// Sticky keys on: Shift tapped on the page's window is shown latched at
/// the page's corner and said by its live region; A then types a capital
/// at the app, Shift's latch let go, the notice gone and nothing more said.
#[test]
fn what_sticky_keys_holds_is_shown_and_said_on_the_page() {
    held(false);
}

/// The same in desktop mode (`&desktop`).
#[test]
fn what_sticky_keys_holds_is_shown_and_said_on_the_desktop() {
    held(true);
}

fn held(desktop: bool) {
    use serde_json::json;
    let Some(page) = page() else { return println!("web_page: the page isn't built (scripts/web.sh): skipped") };
    let Some(chromium) = chromium() else { return println!("web_page: no Chromium: skipped") };
    let dir = std::env::temp_dir().join(format!("pwwebheld{}{}", if desktop { "desk" } else { "" }, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _scratch = Scratch(dir.clone());
    let (socket, cert) = (dir.join("host.sock"), dir.join("host.der"));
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
        let settings = pw_proto::common::AccessibilitySettings { sticky_keys: true, ..Default::default() };
        let session = pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory())
            .with_identity(identity)
            .with_records(Default::default(), settings);
        tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
        viewers.local_addr
    });
    let hash = std::fs::read_to_string(dir.join("web-cert-hash")).unwrap();
    // The app's keys: code, pressed, and Shift's bit.
    let (heard, hear) = mpsc::channel::<(String, bool, bool)>();
    std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&app_socket, "org.waymore.WebHeldTest").unwrap();
        let window = conn.create_window("Held", 200, 100).unwrap();
        conn.commit(window, 200, 100, 1.0, &[0xd0; 200 * 100 * 4], &[], 0).unwrap();
        loop {
            match conn.wait_event(Duration::from_millis(100)) {
                Some(AppEvent::Input { event: InputEvent::Key(k), .. }) => {
                    let shift = k.modifiers.contains(pw_proto::common::Modifiers::SHIFT);
                    let _ = heard.send((k.code, k.pressed, shift));
                }
                Some(AppEvent::Disconnected) => return,
                _ => {}
            }
        }
    });
    let (reports, report) = mpsc::channel();
    let port = serve(page, reports);
    let url = format!(
        "http://127.0.0.1:{port}/index.html#host={vp}&hash={}&code={code}&name=chromium&selftest=held{}",
        hash.trim(),
        if desktop { "&desktop" } else { "" }
    );
    let mut reports = Reports { report, said: Vec::new() };
    let Some(_browser) = launch(&chromium, &dir, &url, &[]) else { return println!("web_page: no dbus-daemon: skipped") };
    let latched = reports.next("latched");
    assert_eq!((&latched["shown"], &latched["said"]), (&json!("Shift latched"), &json!("Shift latched")), "{latched}");
    let gone = reports.next("let go");
    assert_eq!((&gone["hidden"], &gone["said"]), (&json!(true), &json!("Shift latched")), "the latch let go unsaid: {gone}");
    let keys: Vec<_> = (0..4).map(|_| hear.recv_timeout(WAIT).expect("the app's keys")).collect();
    assert_eq!(
        keys,
        [("ShiftLeft".into(), true, false), ("KeyA".into(), true, true), ("KeyA".into(), false, true), ("ShiftLeft".into(), false, false)],
        "A inside Shift's press and release"
    );
    drop(_browser);
    drop(runtime);
}

/// The browser's keyboard layout (the Keyboard API's layout map: headless
/// Chromium's is US) reaches the session's apps as the driving viewer's
/// table (decision 23), first levels only.
#[test]
fn the_browsers_keyboard_layout_reaches_apps() {
    let Some(page) = page() else { return println!("web_page: the page isn't built (scripts/web.sh): skipped") };
    let Some(chromium) = chromium() else { return println!("web_page: no Chromium: skipped") };
    let dir = std::env::temp_dir().join(format!("pwweblayout{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _scratch = Scratch(dir.clone());
    let (socket, cert) = (dir.join("host.sock"), dir.join("host.der"));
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
        let session =
            pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory()).with_identity(identity);
        tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
        viewers.local_addr
    });
    let hash = std::fs::read_to_string(dir.join("web-cert-hash")).unwrap();
    let (heard, hear) = mpsc::channel::<pw_proto::common::KeyboardLayout>();
    std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&app_socket, "org.waymore.WebLayoutTest").unwrap();
        let window = conn.create_window("Layout", 200, 100).unwrap();
        conn.commit(window, 200, 100, 1.0, &[0xd0; 200 * 100 * 4], &[], 0).unwrap();
        loop {
            match conn.wait_event(Duration::from_millis(100)) {
                Some(AppEvent::KeyboardLayout(layout)) => {
                    let _ = heard.send(layout);
                }
                Some(AppEvent::Disconnected) => return,
                _ => {}
            }
        }
    });
    let (reports, _report) = mpsc::channel();
    let port = serve(page, reports);
    let url = format!("http://127.0.0.1:{port}/index.html#host={vp}&hash={}&code={code}&name=chromium", hash.trim());
    let Some(_browser) = launch(&chromium, &dir, &url, &[]) else { return println!("web_page: no dbus-daemon: skipped") };
    let layout = hear.recv_timeout(WAIT).expect("the browser's layout, at the app");
    let level = |code: &str| layout.keys.iter().find(|k| k.code == code).map(|k| k.levels.clone());
    assert_eq!(level("KeyY"), Some(vec!["y".to_string()]), "{layout:?}");
    assert_eq!(level("Slash"), Some(vec!["/".to_string()]), "{layout:?}");
    assert!(layout.keys.len() >= 47 && layout.keys.iter().all(|k| k.levels.len() == 1), "{layout:?}");
    drop(_browser);
    drop(runtime);
}

/// The browser's input method (decision 23) through the canvas's
/// EditContext: a composition reaches the app as preedit then the commit,
/// text inserted outside one as a commit, and the keys the input method
/// takes come marked composing; the app's caret is the context's selection
/// bounds, so candidates show by it. (Headless Chromium has no input method:
/// the page's self-test fires its events on the EditContext.)
#[test]
fn the_browsers_input_method_reaches_apps() {
    ime(false);
}

/// The same on the desktop's canvas (`&desktop`), beside another window:
/// the caret is told where the focused window shows it on the canvas.
#[test]
fn the_browsers_input_method_on_the_desktop_reaches_apps() {
    ime(true);
}

fn ime(desktop: bool) {
    use pw_proto::common::TextEdit;
    let Some(page) = page() else { return println!("web_page: the page isn't built (scripts/web.sh): skipped") };
    let Some(chromium) = chromium() else { return println!("web_page: no Chromium: skipped") };
    let dir = std::env::temp_dir().join(format!("pwwebime{}{}", if desktop { "desk" } else { "" }, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _scratch = Scratch(dir.clone());
    let (socket, cert) = (dir.join("host.sock"), dir.join("host.der"));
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
        let session =
            pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory()).with_identity(identity);
        tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
        viewers.local_addr
    });
    let hash = std::fs::read_to_string(dir.join("web-cert-hash")).unwrap();
    // What the app heard until Q: keys (code, composing) and text.
    let (heard, hear) = mpsc::channel::<Vec<String>>();
    std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&app_socket, "org.waymore.WebImeTest").unwrap();
        // On the desktop, a window first, so the text field's isn't at the
        // canvas's corner.
        if desktop {
            let other = conn.create_window("Other", 200, 100).unwrap();
            conn.commit(other, 200, 100, 1.0, &[0x80; 200 * 100 * 4], &[], 0).unwrap();
        }
        let window = conn.create_window("Ime", 200, 100).unwrap();
        conn.commit(window, 200, 100, 1.0, &[0xd0; 200 * 100 * 4], &[], 0).unwrap();
        // A focused text field, its caret at (30, 40), 2 by 16.
        let caret = pw_proto::common::TextCaret {
            rect: Some(pw_proto::common::Rect { x: 30.0, y: 40.0, width: 2.0, height: 16.0 }),
            ..Default::default()
        };
        let field = pw_proto::common::TextField { enabled: true, caret: Some(caret), ..Default::default() };
        conn.set_text_field(window, field.clone(), 0).unwrap();
        let mut got = Vec::new();
        loop {
            match conn.wait_event(Duration::from_millis(100)) {
                // Q ends the first round: then the field has 日本 before
                // its caret. W ends the second.
                Some(AppEvent::Input { event: InputEvent::Key(k), .. }) if k.code == "KeyQ" || k.code == "KeyW" => {
                    if k.pressed {
                        let _ = heard.send(std::mem::take(&mut got));
                    }
                    if k.pressed && k.code == "KeyQ" {
                        conn.set_text_field(window, pw_proto::common::TextField { before: "日本".into(), ..field.clone() }, 0).unwrap();
                    }
                }
                Some(AppEvent::Input { event: InputEvent::Key(k), .. }) => {
                    got.push(format!(
                        "key {} {} {}",
                        k.code,
                        if k.pressed { "down" } else { "up" },
                        if k.composing { "composing" } else { "" }
                    ));
                }
                Some(AppEvent::Input { event: InputEvent::Text(TextEdit::Preedit { text, cursor, .. }), .. }) => {
                    got.push(format!("preedit {text} {cursor}"));
                }
                Some(AppEvent::Input { event: InputEvent::Text(TextEdit::Commit { text, delete_before, delete_after, .. }), .. }) => {
                    got.push(match (delete_before, delete_after) {
                        (0, 0) => format!("commit {text}"),
                        (b, a) => format!("commit {text} deleting {b} before {a} after"),
                    });
                }
                Some(AppEvent::Disconnected) => return,
                _ => {}
            }
        }
    });
    let (reports, report) = mpsc::channel();
    let port = serve(page, reports);
    let url = format!(
        "http://127.0.0.1:{port}/index.html#host={vp}&hash={}&code={code}&name=chromium&selftest=ime{}",
        hash.trim(),
        if desktop { "&desktop" } else { "" }
    );
    let mut reports = Reports { report, said: Vec::new() };
    let Some(_browser) = launch(&chromium, &dir, &url, &[]) else { return println!("web_page: no dbus-daemon: skipped") };
    assert_eq!(reports.next("editcontext")["has"], true, "Chromium gives the canvas an EditContext");
    // On the desktop, the window tiled on the canvas's right half.
    let caret = reports.next("caret");
    let x = if desktop { caret["width"].as_f64().unwrap() / 2.0 + 30.0 } else { 30.0 };
    assert_eq!(caret["rect"], serde_json::json!([x, 40.0, 2.0, 16.0].map(|v: f64| v as i64)), "the app's caret, for candidates: {caret}");
    reports.next("typed");
    let got = hear.recv_timeout(WAIT).expect("the app's input");
    assert_eq!(
        got,
        [
            "key KeyN down composing",
            "preedit に 1",
            "key KeyN up composing",
            "preedit にほ 2",
            "preedit 日本 2",
            "commit 日本",
            "commit 😀",
        ],
    );
    // The field's text in the context, and an input method's correction
    // of 本 to 語 (its range around the caret): a commit with its deletion.
    assert_eq!(reports.next("surrounding")["text"], "日本", "the field's text in the EditContext");
    reports.next("corrected");
    let got = hear.recv_timeout(WAIT).expect("the app's input");
    // (Q's own text first: a key's commit follows it.)
    assert_eq!(got, ["commit q", "commit 語 deleting 1 before 0 after"]);
    drop(_browser);
    drop(runtime);
}

/// `&command=control` (a Mac's default): Cmd+C, as a Mac's browser
/// reports it, reaches the app as Ctrl+C, and Control+Left as Super+Left.
#[test]
fn a_macs_command_key_is_the_sessions_control() {
    command_key(Some("control"));
}

/// Not on a Mac, by default: Meta and Control reach the app as they are.
#[test]
fn elsewhere_meta_and_control_are_as_they_are() {
    command_key(None);
}

fn command_key(command: Option<&str>) {
    let Some(page) = page() else { return println!("web_page: the page isn't built (scripts/web.sh): skipped") };
    let Some(chromium) = chromium() else { return println!("web_page: no Chromium: skipped") };
    let dir = std::env::temp_dir().join(format!("pwwebcommand{}{}", command.unwrap_or(""), std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _scratch = Scratch(dir.clone());
    let (socket, cert) = (dir.join("host.sock"), dir.join("host.der"));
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
        let session =
            pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory()).with_identity(identity);
        tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
        viewers.local_addr
    });
    let hash = std::fs::read_to_string(dir.join("web-cert-hash")).unwrap();
    // The app's key presses until Q: code, and its Ctrl and Super bits.
    let (heard, hear) = mpsc::channel::<Vec<(String, bool, bool)>>();
    std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&app_socket, "org.waymore.WebCommandTest").unwrap();
        let window = conn.create_window("Command", 200, 100).unwrap();
        conn.commit(window, 200, 100, 1.0, &[0xd0; 200 * 100 * 4], &[], 0).unwrap();
        let mut pressed = Vec::new();
        loop {
            match conn.wait_event(Duration::from_millis(100)) {
                Some(AppEvent::Input { event: InputEvent::Key(k), .. }) if k.pressed && k.code == "KeyQ" => {
                    let _ = heard.send(std::mem::take(&mut pressed));
                }
                Some(AppEvent::Input { event: InputEvent::Key(k), .. }) if k.pressed => {
                    use pw_proto::common::Modifiers;
                    pressed.push((k.code, k.modifiers.contains(Modifiers::CONTROL), k.modifiers.contains(Modifiers::META)));
                }
                Some(AppEvent::Disconnected) => return,
                _ => {}
            }
        }
    });
    let (reports, report) = mpsc::channel();
    let port = serve(page, reports);
    let url = format!(
        "http://127.0.0.1:{port}/index.html#host={vp}&hash={}&code={code}&name=chromium&selftest=command{}",
        hash.trim(),
        command.map(|c| format!("&command={c}")).unwrap_or_default()
    );
    let mut reports = Reports { report, said: Vec::new() };
    let Some(_browser) = launch(&chromium, &dir, &url, &[]) else { return println!("web_page: no dbus-daemon: skipped") };
    reports.next("typed");
    let pressed = hear.recv_timeout(WAIT).expect("the app's keys");
    let s = |c: &str, ctrl, sup| (c.to_string(), ctrl, sup);
    if command.is_some() {
        assert_eq!(
            pressed,
            [s("ControlLeft", true, false), s("KeyC", true, false), s("MetaLeft", false, true), s("ArrowLeft", false, true)],
            "Cmd+C as Ctrl+C, Control+Left as Super+Left"
        );
    } else {
        assert_eq!(
            pressed,
            [s("MetaLeft", false, true), s("KeyC", false, true), s("ControlLeft", true, false), s("ArrowLeft", true, false)],
            "as they were"
        );
    }
    drop(_browser);
    drop(runtime);
}

/// The windowed page's menu bar: its ARIA, and its walk to Large.
fn walked_bar(reports: &mut Reports) {
    use serde_json::json;
    let bar = reports.next("bar");
    // Chromium's headless screen is 1:1, so the 16-pixel picture, green at half strength unpremultiplied.
    assert_eq!(bar["icon"], json!([16, 16, 0, 0xff, 0, 0x80]), "the window's icon in its title");
    println!("web_page: bar {bar}");
    let row = &bar["lists"][0];
    assert_eq!((&row["role"], &row["label"]), (&json!("menubar"), &json!("Menu bar")));
    let labels: Vec<_> = row["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| (i["label"].as_str().unwrap(), i["disabled"].as_bool().unwrap(), i["expanded"].clone()))
        .collect();
    assert_eq!(
        labels,
        [("File", false, json!("false")), ("Edit", false, json!("false")), ("Help", true, json!("false"))],
        "the row: each item opens a menu"
    );
    let walked = reports.next("walked");
    println!("web_page: walked {walked}");
    assert_eq!(
        walked["walked"],
        json!(["File", "New", "Copy", "Word wrap", "Zoom", "Small", "Large", "canvas"]),
        "F10, Down, Right, Down, Down, Right, Down, Enter"
    );
    assert_eq!(walked["after"], 1, "only the bar's row left once chosen");
    let open = walked["open"].as_array().unwrap();
    assert_eq!(open.len(), 3, "the row, Edit and Zoom: {open:?}");
    let edit = &open[1];
    assert_eq!((&edit["role"], &edit["label"]), (&json!("menu"), &json!("Edit")));
    let edit: Vec<_> = edit["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            (
                i["role"].as_str().unwrap(),
                i["label"].as_str().unwrap(),
                i["checked"].clone(),
                i["disabled"].as_bool().unwrap(),
                i["expanded"].clone(),
                i["accel"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        edit,
        [
            ("menuitem", "Copy", json!(null), false, json!(null), "Ctrl+C"),
            ("menuitem", "Paste", json!(null), true, json!(null), ""),
            ("separator", "", json!(null), false, json!(null), ""),
            ("menuitemcheckbox", "Word wrap", json!("true"), false, json!(null), ""),
            ("menuitem", "Zoom", json!(null), false, json!("true"), ""),
        ]
    );
    let zoom: Vec<_> = open[2]["items"].as_array().unwrap().iter().map(|i| (i["role"].as_str().unwrap(), i["checked"].clone())).collect();
    assert_eq!(zoom, [("menuitemradio", json!("false")), ("menuitemradio", json!("true"))]);
}

#[test]
fn a_pairing_link_opens_the_page_the_host_serves_and_pairs_the_browser() {
    let Some(page) = page() else { return println!("web_page: the page isn't built (scripts/web.sh): skipped") };
    let Some(chromium) = chromium() else { return println!("web_page: no Chromium: skipped") };
    let dir = std::env::temp_dir().join(format!("pwwebpair{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _scratch = Scratch(dir.clone());
    let (socket, cert) = (dir.join("host.sock"), dir.join("host.der"));
    let key = pw_quic::trust::HostKey::load_or_create(&dir.join("key")).unwrap();
    let fingerprint = pw_quic::device::key_of(&key.cert);
    let mut identity = pw_session::Identity::new(Vec::new(), [3; 32], [0x5a; 32]);
    let code = identity.new_code(pw_session::Role::Control, "", 0);
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let app_socket = socket.clone();
    let files = pw_quic::page::Page::load(&page).unwrap();
    let served = runtime.block_on(async move {
        let (sink, events) = pw_session_shell::channel();
        let (apps, accept_apps) = pw_ap_socket::bind(&socket, sink.clone()).unwrap();
        let options = pw_quic::server::ServerOptions { new_coder: pw_fec_rs::ReedSolomon::default, sender: Default::default() };
        let viewers = pw_quic::server::listen_with("127.0.0.1:0".parse().unwrap(), &key, &cert, sink, options).unwrap();
        let page = pw_quic::page::serve(viewers.local_addr, &key, viewers.web.clone(), files).await.unwrap();
        tokio::spawn(page.accept);
        tokio::spawn(accept_apps);
        tokio::spawn(viewers.accept);
        let session =
            pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory()).with_identity(identity);
        tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
        page.local_addr
    });
    // Over HTTPS, pinned to the host's certificate as native viewers pin it.
    let get = |path: &str| runtime.block_on(pw_quic::page::get(served, fingerprint, path)).unwrap();
    let index = get("/");
    assert_eq!((index.status, index.header("content-type")), (200, Some("text/html; charset=utf-8")));
    assert_eq!(index.body, std::fs::read(page.join("index.html")).unwrap());
    let policy = index.header("content-security-policy").unwrap_or_default().to_string();
    assert!(policy.starts_with("default-src 'none'") && policy.contains("connect-src 'self'"), "{policy}");
    assert_eq!(get("/pw_viewer_web_bg.wasm").header("content-type"), Some("application/wasm"));
    let hash = String::from_utf8(get("/web-cert-hash").body).unwrap();
    assert_eq!(hash, std::fs::read_to_string(dir.join("web-cert-hash")).unwrap(), "the hash browsers pin");
    for missing in ["/nothing.js", "/../Cargo.toml", "/snippets"] {
        assert_eq!(get(missing).status, 404, "{missing}");
    }
    // An app's window; it reports the keys it gets.
    let (keys, typed) = mpsc::channel();
    std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&app_socket, "org.waymore.WebPairTest").unwrap();
        let window = conn.create_window("Paired", 48, 32).unwrap();
        conn.commit(window, 48, 32, 1.0, &[0x30, 0x60, 0x90, 0xff].repeat(48 * 32), &[], 0).unwrap();
        loop {
            match conn.wait_event(Duration::from_millis(100)) {
                Some(AppEvent::Input { event: InputEvent::Key(k), .. }) if k.pressed => drop(keys.send(k.code)),
                Some(AppEvent::Disconnected) => return,
                _ => {}
            }
        }
    });
    // The link as hostctl pair --web prints it (and a self-test that types P).
    // The browser asks a person once whether to trust the host's own
    // certificate; Chromium here is told to.
    let url = format!("https://{served}/#code={code}&selftest=pair");
    let Some(_browser) = launch(&chromium, &dir, &url, &["--ignore-certificate-errors"]) else {
        return println!("web_page: no dbus-daemon: skipped");
    };
    let log = || std::fs::read_to_string(dir.join("chromium.log")).unwrap_or_default();
    match typed.recv_timeout(WAIT) {
        Ok(key) => assert_eq!(key, "KeyP"),
        Err(_) => panic!("the paired browser's key never reached the app; Chromium said:\n{}", log()),
    }
    // Its audio worklet (a blob) and WebAssembly ran under the policy: give
    // the page a moment more, then look for what it refused.
    std::thread::sleep(Duration::from_millis(500));
    let refused: Vec<_> =
        log().lines().filter(|l| l.contains("Content Security Policy") || l.contains("Refused to")).map(String::from).collect();
    assert!(refused.is_empty(), "the policy refused the page something: {refused:#?}");
    drop(_browser);
    drop(runtime);
}

/// A page the host served reconnects by itself across the host restarting:
/// the real host, killed and started again where it was (same address and
/// kept key), gives browsers a new certificate, and the page asks it for its
/// hash before connecting again, rather than pinning the one it loaded with
/// (as it would a reissue's, every 9 to 13 days). Pairing is off, so only
/// the certificate counts.
#[test]
fn a_page_the_host_served_reconnects_after_the_host_restarts_with_a_new_certificate() {
    let Some(page) = page() else { return println!("web_page: the page isn't built (scripts/web.sh): skipped") };
    let Some(chromium) = chromium() else { return println!("web_page: no Chromium: skipped") };
    let Some(host) = ["debug", "release"].iter().map(|p| root().join("target").join(p).join("pw-host")).find(|p| p.exists()) else {
        return println!("web_page: pw-host isn't built: skipped");
    };
    let dir = std::env::temp_dir().join(format!("pwwebrestart{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _scratch = Scratch(dir.clone());
    let (state, socket) = (dir.join("run/post-wayland"), dir.join("app.sock"));
    // The host on `listen` with an app whose window is `colour` (BGRA),
    // reporting the keys it gets: the host (killed when dropped), where it
    // listens and the hash browsers pin.
    let start = |listen: &str, colour: [u8; 4], keys: mpsc::Sender<String>| {
        let _ = std::fs::remove_file(state.join("host-listen"));
        let child = HostProcess(
            Command::new(&host)
                .args(["--listen", listen, "--prompt", "off", "--devices", "off", "--codec", "zstd", "--local-viewers", "off"])
                .arg("--socket")
                .arg(&socket)
                .arg("--web-page")
                .arg(&page)
                .envs([
                    ("XDG_RUNTIME_DIR", dir.join("run")),
                    ("XDG_STATE_HOME", dir.join("state")),
                    ("XDG_CONFIG_HOME", dir.join("config")),
                ])
                .stdout(Stdio::null())
                .stderr(std::fs::File::create(dir.join("host.log")).unwrap())
                .spawn()
                .unwrap(),
        );
        let started = Instant::now();
        let addr: SocketAddr = loop {
            if let Some(addr) = std::fs::read_to_string(state.join("host-listen")).ok().and_then(|a| a.trim().parse().ok()) {
                break addr;
            }
            assert!(
                started.elapsed() < WAIT,
                "the host didn't start: {}",
                std::fs::read_to_string(dir.join("host.log")).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        let app_socket = socket.clone();
        std::thread::spawn(move || {
            let mut conn = Connection::connect_to(&app_socket, "org.waymore.WebRestartTest").unwrap();
            let window = conn.create_window("Restarted", 48, 32).unwrap();
            conn.commit(window, 48, 32, 1.0, &colour.repeat(48 * 32), &[], 0).unwrap();
            loop {
                match conn.wait_event(Duration::from_millis(100)) {
                    Some(AppEvent::Input { event: InputEvent::Key(k), .. }) if k.pressed => drop(keys.send(k.code)),
                    Some(AppEvent::Disconnected) => return,
                    _ => {}
                }
            }
        });
        (child, addr, std::fs::read_to_string(state.join("web-cert-hash")).unwrap())
    };
    let (keys, typed) = mpsc::channel();
    // Red, then green.
    let (first, served, hash) = start("127.0.0.1:0", [0, 0, 0xc0, 0xff], keys.clone());
    let url = format!("https://{served}/#selftest=reconnect");
    let Some(_browser) = launch(&chromium, &dir, &url, &["--ignore-certificate-errors"]) else {
        return println!("web_page: no dbus-daemon: skipped");
    };
    let log = || std::fs::read_to_string(dir.join("chromium.log")).unwrap_or_default();
    assert_eq!(typed.recv_timeout(WAIT).unwrap_or_else(|_| panic!("the first host's app heard nothing:\n{}", log())), "KeyR");
    // The host is killed, and starts again where it was, with a new
    // certificate for browsers; the page finds the host gone (its idle
    // timeout) and reconnects.
    drop(first);
    let (_second, again, rehash) = start(&served.to_string(), [0, 0xc0, 0, 0xff], keys);
    assert_eq!(again, served);
    assert_ne!(hash, rehash, "a new certificate for browsers");
    match typed.recv_timeout(Duration::from_secs(60)) {
        Ok(key) => assert_eq!(key, "KeyG", "the page reconnected to the restarted host by itself"),
        Err(_) => panic!("the page never reached the restarted host; Chromium said:\n{}", log()),
    }
    drop(_browser);
}

/// A host process, killed when dropped.
struct HostProcess(std::process::Child);

impl Drop for HostProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Files pasted into the page (draft 47): a browser gives the page the
/// pasted `File`s, which it offers to the session as their contents; the
/// app pasting `text/uri-list` gets paths in the host's transfers folder,
/// their bytes read from the page's `File`s in the pieces the host asks.
/// Then a file dropped on the window: the device's drag into the session,
/// its file pulled as the app reads the drop.
#[test]
fn files_pasted_or_dropped_into_the_page_are_pulled_into_the_session() {
    files(false);
}

/// The same on the desktop's canvas (`&desktop`): the paste goes to the
/// window with the keys, and the drop to the window under it (the SDK's
/// canvas gives the canvas's drags to the windows under them).
#[test]
fn files_pasted_or_dropped_on_the_desktop_are_pulled_into_the_session() {
    files(true);
}

fn files(desktop: bool) {
    let Some(page) = page() else { return println!("web_page: the page isn't built (scripts/web.sh): skipped") };
    let Some(chromium) = chromium() else { return println!("web_page: no Chromium: skipped") };
    let dir = std::env::temp_dir().join(format!("pwwebfiles{}{}", if desktop { "desk" } else { "" }, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _scratch = Scratch(dir.clone());
    let (socket, cert) = (dir.join("host.sock"), dir.join("host.der"));
    let mut identity = pw_session::Identity::new(Vec::new(), [3; 32], [0x5a; 32]);
    let code = identity.new_code(pw_session::Role::Control, "", 0);
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let (app_socket, transfers) = (socket.clone(), dir.join("transfers"));
    let root = transfers.to_str().unwrap().to_string();
    let vp = runtime.block_on(async move {
        let (sink, events) = pw_session_shell::channel();
        let (apps, accept_apps) = pw_ap_socket::bind(&socket, sink.clone()).unwrap();
        let options = pw_quic::server::ServerOptions { new_coder: pw_fec_rs::ReedSolomon::default, sender: Default::default() };
        let viewers = pw_quic::server::listen("127.0.0.1:0".parse().unwrap(), &cert, sink, options).unwrap();
        tokio::spawn(accept_apps);
        tokio::spawn(viewers.accept);
        let session = pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory())
            .with_identity(identity)
            .with_transfers(root, pw_files::Limits::default());
        let store =
            pw_device_file::StateFiles::new(transfers.with_file_name("state")).with_transfers(pw_device_file::TransferDir::at(transfers));
        tokio::spawn(pw_session_shell::run_with_store(session, events, apps, viewers.server, store));
        viewers.local_addr
    });
    let hash = std::fs::read_to_string(dir.join("web-cert-hash")).unwrap();
    let (pasted, paste) = mpsc::channel::<Vec<(String, Vec<u8>)>>();
    std::thread::spawn(move || {
        const URIS: &str = "text/uri-list";
        let mut conn = Connection::connect_to(&app_socket, "org.waymore.WebFilesTest").unwrap();
        let window = conn.create_window("Files", 200, 100).unwrap();
        conn.commit(window, 200, 100, 1.0, &[0xd0; 200 * 100 * 4], &[], 0).unwrap();
        let read = |data: Option<Vec<u8>>| -> Vec<(String, Vec<u8>)> {
            let paths = pw_files::serve::paths_of(URIS, &data.unwrap_or_default());
            paths.iter().map(|p| (p.clone(), std::fs::read(p).unwrap_or_default())).collect()
        };
        loop {
            match conn.wait_event(Duration::from_millis(100)) {
                Some(AppEvent::DragEntered { types, .. }) => {
                    let wanted = types.iter().any(|t| t == URIS).then_some(URIS);
                    conn.drag_feedback(window, wanted, 1).unwrap();
                }
                Some(AppEvent::Dropped { .. }) => conn.clipboard_read(10, Selection::Drag, URIS).unwrap(),
                Some(AppEvent::ClipboardContents { request: 10, data, .. }) => {
                    let files = read(data);
                    conn.finish_drop(window, if files.is_empty() { 0 } else { 1 }).unwrap();
                    let _ = pasted.send(files);
                }
                Some(AppEvent::ClipboardOffered { selection: Selection::Clipboard, types, .. }) if types.iter().any(|t| t == URIS) => {
                    conn.clipboard_read(9, Selection::Clipboard, URIS).unwrap();
                }
                Some(AppEvent::ClipboardContents { request: 9, data, .. }) => {
                    let _ = pasted.send(read(data));
                    conn.set_title(window, "Pasted").unwrap();
                }
                Some(AppEvent::Disconnected) => return,
                _ => {}
            }
        }
    });
    let (reports, report) = mpsc::channel();
    let port = serve(page, reports);
    let url = format!(
        "http://127.0.0.1:{port}/index.html#host={vp}&hash={}&code={code}&name=chromium&selftest=files{}",
        hash.trim(),
        if desktop { "&desktop" } else { "" }
    );
    let mut reports = Reports { report, said: Vec::new() };
    let Some(_browser) = launch(&chromium, &dir, &url, &[]) else { return println!("web_page: no dbus-daemon: skipped") };
    let said = reports.next("pasted");
    assert_eq!(said["files"], 2, "the paste carried two files: {said}");
    let files = paste.recv_timeout(WAIT).expect("the app pasted the page's files");
    let big: Vec<u8> = (0..300 * 1024 + 7).map(|i| (i % 241) as u8).collect();
    let names: Vec<String> = files.iter().map(|(p, _)| p.rsplit('/').next().unwrap_or_default().to_string()).collect();
    assert_eq!(names, ["a note.txt", "big.raw"], "{files:?}");
    assert!(files.iter().all(|(p, _)| p.starts_with(dir.join("transfers").to_str().unwrap())), "in the transfers folder");
    assert_eq!(files[0].1, b"remember the bread");
    assert!(files[1].1 == big, "big.raw arrived whole ({} bytes)", files[1].1.len());
    reports.next("dropped");
    let dropped = paste.recv_timeout(WAIT).expect("the app read the page's drop");
    assert_eq!(dropped.len(), 1, "{dropped:?}");
    assert!(dropped[0].0.ends_with("/dropped.txt") && dropped[0].0.starts_with(dir.join("transfers").to_str().unwrap()), "{dropped:?}");
    assert_eq!(dropped[0].1, b"dropped on the page");
    drop(_browser);
    drop(runtime);
}

/// The page's clipboard carries rich text and images both ways: the app's
/// copy of text, HTML and a PNG is written to the browser's clipboard as
/// one item of the three, and a paste of text, HTML and a PNG picture
/// reaches the app as those types.
#[test]
fn the_pages_clipboard_carries_html_and_images_both_ways() {
    const PNG: [u8; 74] = [
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 2, 0, 0, 0, 2, 8, 6, 0, 0, 0, 114, 182, 13, 36, 0, 0, 0, 17,
        73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 0, 66, 255, 25, 96, 12, 0, 67, 206, 7, 249, 88, 237, 102, 160, 0, 0, 0, 0, 73, 69, 78,
        68, 174, 66, 96, 130,
    ];
    let Some(page) = page() else { return println!("web_page: the page isn't built (scripts/web.sh): skipped") };
    let Some(chromium) = chromium() else { return println!("web_page: no Chromium: skipped") };
    let dir = std::env::temp_dir().join(format!("pwwebrich{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _scratch = Scratch(dir.clone());
    let (socket, cert) = (dir.join("host.sock"), dir.join("host.der"));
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
        let session =
            pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory()).with_identity(identity);
        tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
        viewers.local_addr
    });
    let hash = std::fs::read_to_string(dir.join("web-cert-hash")).unwrap();
    let (heard, hear) = mpsc::channel::<(String, Vec<u8>)>();
    std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&app_socket, "org.waymore.WebRichTest").unwrap();
        let window = conn.create_window("Rich", 200, 100).unwrap();
        conn.commit(window, 200, 100, 1.0, &[0xd0; 200 * 100 * 4], &[], 0).unwrap();
        let types = ["text/plain;charset=utf-8", "text/html", "image/png"].map(String::from).to_vec();
        conn.clipboard_offer(Selection::Clipboard, types, false).unwrap();
        loop {
            match conn.wait_event(Duration::from_millis(100)) {
                Some(AppEvent::ClipboardRequest { request, mime, .. }) => {
                    let data: Vec<u8> = match mime.as_str() {
                        "text/html" => b"<b>copied</b> in the session".to_vec(),
                        "image/png" => PNG.to_vec(),
                        _ => b"copied in the session".to_vec(),
                    };
                    conn.clipboard_data(request, Some(data)).unwrap();
                }
                Some(AppEvent::ClipboardOffered { selection: Selection::Clipboard, types, .. }) => {
                    for (request, mime) in [(21, "text/html"), (22, "image/png"), (23, "text/plain;charset=utf-8")] {
                        if types.iter().any(|t| t == mime) {
                            conn.clipboard_read(request, Selection::Clipboard, mime).unwrap();
                        }
                    }
                }
                Some(AppEvent::ClipboardContents { request, data, .. }) => {
                    let mime = match request {
                        21 => "text/html",
                        22 => "image/png",
                        _ => "text/plain",
                    };
                    let _ = heard.send((mime.to_string(), data.unwrap_or_default()));
                }
                Some(AppEvent::Disconnected) => return,
                _ => {}
            }
        }
    });
    let (reports, report) = mpsc::channel();
    let port = serve(page, reports);
    let url = format!("http://127.0.0.1:{port}/index.html#host={vp}&hash={}&code={code}&name=chromium&selftest=rich", hash.trim());
    let mut reports = Reports { report, said: Vec::new() };
    let Some(_browser) = launch(&chromium, &dir, &url, &[]) else { return println!("web_page: no dbus-daemon: skipped") };
    let written = reports.next("written");
    let item = &written["items"][0];
    assert_eq!(item["text/plain"], "copied in the session", "{written}");
    assert_eq!(item["text/html"], "<b>copied</b> in the session", "{written}");
    assert_eq!(item["image/png"], serde_json::json!(PNG.to_vec()), "{written}");
    reports.next("pasted");
    let mut got = std::collections::BTreeMap::new();
    while got.len() < 3 {
        let (mime, data) = hear.recv_timeout(WAIT).expect("the app read the paste's types");
        got.insert(mime, data);
    }
    assert_eq!(got["text/plain"], b"pasted words");
    assert_eq!(got["text/html"], b"<i>pasted</i> words");
    assert_eq!(got["image/png"], PNG);
    drop(_browser);
    drop(runtime);
}
