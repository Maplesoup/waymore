//! End to end through the real adapters: a libap app on the Unix socket, the
//! session on its shell with zstd, and a viewer over QUIC on localhost. The
//! viewer must see the app's picture, and the app must get the viewer's input
//! and say which input its next picture reflects. The first picture goes
//! inline; the redraw goes through a shared buffer (descriptor passing, the
//! host's mapped read, CommitCopied).

use std::{path::PathBuf, sync::mpsc, time::Duration};

use pw_libap::{Connection, Event as AppEvent, InputEvent, Rect, Region, SharedBuffer, Source};
use pw_proto::vp;
use pw_viewer_sdk::{Effect, Viewer};

const WAIT: Duration = Duration::from_secs(10);

fn server_options() -> pw_quic::server::ServerOptions<pw_fec_rs::ReedSolomon> {
    pw_quic::server::ServerOptions { new_coder: pw_fec_rs::ReedSolomon::default, sender: Default::default() }
}
const W: u32 = 64;
const H: u32 = 48;

/// A test's own directory (tests run in parallel), removed when it's dropped.
struct TempDir(PathBuf);

impl std::ops::Deref for TempDir {
    type Target = std::path::Path;
    fn deref(&self) -> &std::path::Path {
        &self.0
    }
}

impl AsRef<std::path::Path> for TempDir {
    fn as_ref(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_dir(name: &str) -> TempDir {
    let dir = std::env::temp_dir().join(format!("pw-testkit-stack-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

fn pattern(shade: u8) -> Vec<u8> {
    (0..W * H).flat_map(|i| [(i % 251) as u8, (i / W) as u8, shade, 0]).collect()
}

#[test]
fn an_app_reaches_a_viewer_and_input_comes_back() {
    let dir = temp_dir("window");
    let (socket, cert) = (dir.join("host.sock"), dir.join("cert.der"));
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();

    // The host, wired as in host/src/main.rs.
    let addr = runtime.block_on(async {
        let (sink, events) = pw_session_shell::channel();
        let (apps, accept_apps) = pw_ap_socket::bind(&socket, sink.clone()).unwrap();
        let viewers = pw_quic::server::listen("127.0.0.1:0".parse().unwrap(), &cert, sink, server_options()).unwrap();
        tokio::spawn(accept_apps);
        tokio::spawn(viewers.accept);
        let session = pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory());
        tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
        viewers.local_addr
    });

    // The app: draws, waits for input, draws again reporting what it applied.
    let (app_done, app_result) = mpsc::channel();
    let app_socket = socket.clone();
    let app = std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&app_socket, "org.post-wayland.StackTest").unwrap();
        let window = conn.create_window("Stack test", W, H).unwrap();
        conn.commit(window, W, H, 1.0, &pattern(10), &[], 0).unwrap();
        let mut copied = false;
        loop {
            match conn.wait_event(WAIT).expect("an event in time") {
                AppEvent::Input { serial, event: InputEvent::PointerButton { pressed: true, .. }, .. } => {
                    // Redraw part of the window after the click, through a shared buffer.
                    let damage = Rect { x: 0, y: 8, width: W, height: 4 };
                    let mut next = pattern(10);
                    for b in &mut next[(8 * W * 4) as usize..(12 * W * 4) as usize] {
                        *b = 200;
                    }
                    let shared = SharedBuffer::new(next.len() as u64).unwrap();
                    shared.write_at(0, &next).unwrap();
                    let buffer = conn.add_buffer(shared.fd()).unwrap();
                    let source = Source::Shared { buffer, offset: u64::from(damage.y * W * 4), stride: W * 4 };
                    let region = Region { x: damage.x, y: damage.y, width: damage.width, height: damage.height, source };
                    conn.commit_regions(window, W, H, 1.0, vec![region], serial).unwrap();
                    app_done.send(next).unwrap();
                }
                AppEvent::CommitCopied { .. } => copied = true,
                AppEvent::CloseRequested { .. } => {
                    assert!(copied, "the host said it copied the shared pixels");
                    return;
                }
                AppEvent::Disconnected => panic!("the host went away"),
                _ => {}
            }
        }
    });

    // The viewer: the SDK core driven by hand, to watch each step.
    runtime.block_on(async {
        let mut host = pw_quic::client::connect(addr, &std::fs::read(&cert).unwrap(), pw_fec_rs::ReedSolomon::default).await.unwrap();
        let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
        host.outgoing.send(viewer.hello("stack test")).unwrap();
        let mut window = None;
        let mut clicked = false;
        let mut expected = pattern(10);
        loop {
            let msg = tokio::time::timeout(WAIT, host.incoming.recv()).await.expect("the host answers in time").expect("connected");
            for effect in viewer.handle(msg).unwrap() {
                match effect {
                    Effect::Send(m) => host.outgoing.send(m).unwrap(),
                    Effect::WindowAdded(id) => window = Some(id),
                    Effect::Present(id) => {
                        let picture = viewer.window(id).unwrap().picture.clone().unwrap();
                        assert_eq!((picture.width, picture.height), (W, H));
                        if !clicked {
                            assert_eq!(*picture.pixels, expected, "the first picture is the app's");
                            clicked = true;
                            for event in
                                [InputEvent::PointerMotion { x: 3.0, y: 9.0 }, InputEvent::PointerButton { button: 0, pressed: true }]
                            {
                                host.outgoing.send(viewer.input(id, event)).unwrap();
                            }
                            expected = app_result.recv_timeout(WAIT).expect("the app saw the click");
                        } else if picture.input_seq == 2 {
                            assert_eq!(*picture.pixels, expected, "the redraw arrives as the app drew it");
                            host.outgoing.send(vp::ViewerMessage::CloseWindow { window: window.unwrap() }).unwrap();
                            return;
                        }
                    }
                    _ => {}
                }
            }
        }
    });
    app.join().unwrap();
}

/// Audio end to end (decision 20): an app's stream reaches the viewer as Opus
/// datagrams, stamped on the clock its picture is stamped with, and decodes to
/// the app's tone.
#[test]
fn an_apps_audio_reaches_the_viewer_in_step_with_its_picture() {
    use pw_audio::{AudioCodec, AudioDecoder, FRAME_SAMPLES};

    let dir = temp_dir("audio");
    std::fs::create_dir_all(&dir).unwrap();
    let (socket, cert) = (dir.join("host.sock"), dir.join("cert.der"));
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = runtime.block_on(async {
        let (sink, events) = pw_session_shell::channel();
        let (apps, accept_apps) = pw_ap_socket::bind(&socket, sink.clone()).unwrap();
        let viewers = pw_quic::server::listen("127.0.0.1:0".parse().unwrap(), &cert, sink, server_options()).unwrap();
        tokio::spawn(accept_apps);
        tokio::spawn(viewers.accept);
        let session = pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory())
            .with_audio(pw_codec_opus::Opus);
        tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
        viewers.local_addr
    });

    // The viewer attaches first, so it drives and plays the audio.
    let mut host =
        runtime.block_on(pw_quic::client::connect(addr, &std::fs::read(&cert).unwrap(), pw_fec_rs::ReedSolomon::default)).unwrap();
    let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
    host.outgoing.send(viewer.hello("audio test")).unwrap();

    // The app: a picture and 200 ms of 440 Hz stamped from the same instant.
    let app = std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&socket, "org.post-wayland.AudioTest").unwrap();
        // Let the viewer's Hello land first.
        std::thread::sleep(Duration::from_millis(200));
        let window = conn.create_window("Audio test", W, H).unwrap();
        let stream = conn.open_audio(Some(window), 48_000, 2, "Tone").unwrap();
        let pts = pw_libap::now_us() + 50_000;
        conn.present_at(pts);
        conn.commit(window, W, H, 1.0, &pattern(1), &[], 0).unwrap();
        let tone: Vec<f32> = (0..9600).flat_map(|i| [0.5 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin(); 2]).collect();
        conn.write_audio(stream, pts, &tone).unwrap();
        std::thread::sleep(Duration::from_secs(2));
        pts
    });

    let (mut window, mut stream, mut frame_pts, mut packets) = (None, None, None, Vec::new());
    runtime.block_on(async {
        // Given up on even while nothing comes from the host.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while packets.len() < 20 || frame_pts.is_none() {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => break,
                msg = host.incoming.recv() => {
                    let msg = msg.expect("connected");
                    if let vp::HostMessage::Frame(f) = &msg {
                        frame_pts = Some(f.pts_us);
                    }
                    for effect in viewer.handle(msg).unwrap() {
                        match effect {
                            Effect::Send(m) => host.outgoing.send(m).unwrap(),
                            Effect::WindowAdded(id) => window = Some(id),
                            Effect::AudioStarted(s) => stream = Some(s),
                            _ => {}
                        }
                    }
                }
                Some(d) = host.datagrams.recv() => {
                    if let Some(Effect::AudioPacket(p)) = viewer.datagram(d) {
                        packets.push(p);
                    }
                }
                _ = tokio::time::sleep(WAIT) => panic!("audio and picture didn't arrive in time: {} packets", packets.len()),
            }
        }
    });
    let pts = app.join().unwrap();
    let stream = stream.expect("the stream was announced");
    assert_eq!((stream.window, stream.rate, stream.channels, stream.codec), (window.unwrap(), 48_000, 2, vp::AudioCodec::Opus));
    assert_eq!(frame_pts, Some(pts), "the picture carries its timestamp");
    for (k, p) in packets.iter().enumerate() {
        assert_eq!((p.seq, p.pts_us), (k as u64 + 1, pts + k as u64 * 10_000), "10 ms packets from the picture's instant");
    }
    // The tone comes back out of Opus.
    let mut decoder = pw_codec_opus::Opus.decoder(48_000, 2).unwrap();
    let mut out = [0.0; FRAME_SAMPLES];
    let mut energy = 0.0;
    // Decode them all; measure the middle (Opus ramps in and holds back its last few ms).
    for (k, p) in packets.iter().enumerate() {
        decoder.decode(Some(&p.data), &mut out).unwrap();
        if (5..18).contains(&k) {
            energy += out.iter().map(|s| s * s).sum::<f32>() / FRAME_SAMPLES as f32;
        }
    }
    let mean = energy / 13.0;
    assert!((0.09..0.16).contains(&mean), "a 0.5 sine has mean power 0.125, got {mean}");
}

/// The microphone end to end (draft 17): an app granted it opens a stream;
/// the driving viewer is asked, sends 440 Hz as Opus datagrams, and the app
/// hears 440 Hz.
#[test]
fn the_driving_viewers_microphone_reaches_an_app_granted_it() {
    use pw_audio::{AudioCodec, AudioEncoder};

    let dir = temp_dir("mic");
    std::fs::create_dir_all(&dir).unwrap();
    let (socket, cert) = (dir.join("host.sock"), dir.join("cert.der"));
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = runtime.block_on(async {
        let (sink, events) = pw_session_shell::channel();
        let (apps, accept_apps) = pw_ap_socket::bind(&socket, sink.clone()).unwrap();
        let viewers = pw_quic::server::listen("127.0.0.1:0".parse().unwrap(), &cert, sink, server_options()).unwrap();
        tokio::spawn(accept_apps);
        tokio::spawn(viewers.accept);
        let grants = [("org.post-wayland.MicTest".to_string(), pw_proto::common::Capability::Microphone)];
        let session = pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory())
            .with_audio(pw_codec_opus::Opus)
            .with_permissions(pw_session::Permissions::new(grants));
        tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
        viewers.local_addr
    });
    let mut host =
        runtime.block_on(pw_quic::client::connect(addr, &std::fs::read(&cert).unwrap(), pw_fec_rs::ReedSolomon::default)).unwrap();
    let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
    host.outgoing.send(viewer.hello("mic test")).unwrap();

    // The app opens the microphone and collects 60 packets' worth.
    let app = std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&socket, "org.post-wayland.MicTest").unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let stream = conn.open_microphone().unwrap();
        let (mut heard, started) = (Vec::new(), std::time::Instant::now());
        while heard.len() < 60 * 480 && started.elapsed() < WAIT {
            match conn.wait_event(Duration::from_millis(100)) {
                Some(AppEvent::Microphone { stream: s, samples, .. }) if s == stream => heard.extend(pw_libap::mic_samples(&samples)),
                Some(AppEvent::MicrophoneEnded { reason, .. }) => panic!("the microphone was refused: {reason}"),
                _ => {}
            }
        }
        heard
    });

    // The viewer, once asked, sends 1 s of 440 Hz, a packet each 10 ms.
    let mut encoder = pw_codec_opus::Opus.encoder(48_000, 1).unwrap();
    let mut apps_told = None;
    runtime.block_on(async {
        let started = tokio::time::Instant::now();
        let mut sent = 0u32;
        let mut tick = tokio::time::interval(Duration::from_millis(10));
        while sent < 100 && started.elapsed() < WAIT {
            tokio::select! {
                _ = tokio::time::sleep_until(started + WAIT) => break,
                msg = host.incoming.recv() => {
                    for effect in viewer.handle(msg.expect("connected")).unwrap() {
                        match effect {
                            Effect::Send(m) => host.outgoing.send(m).unwrap(),
                            Effect::Microphone { on: true, apps } => apps_told = Some(apps),
                            _ => {}
                        }
                    }
                }
                _ = tick.tick(), if apps_told.is_some() => {
                    let pcm: Vec<f32> = (0..480).map(|i| 0.5 * (2.0 * std::f32::consts::PI * 440.0 * (sent * 480 + i) as f32 / 48_000.0).sin()).collect();
                    let mut packet = Vec::new();
                    encoder.encode(&pcm, &mut packet).unwrap();
                    // Once the app has enough it goes, and the host stops asking.
                    let Some(msg) = viewer.microphone(bytes::Bytes::from(packet)) else { break };
                    host.outgoing.send(msg).unwrap();
                    sent += 1;
                }
            }
        }
    });
    let heard = app.join().unwrap();
    assert_eq!(apps_told.as_deref(), Some(&["org.post-wayland.MicTest".to_string()][..]), "the viewer was asked, for the app");
    assert!(heard.len() >= 60 * 480, "the app heard {} samples", heard.len());
    // Past Opus's ramp-in: the pitch and the level played.
    let tail = &heard[10 * 480..];
    let crossings = tail.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
    let pitch = crossings as f32 / (tail.len() as f32 / 48_000.0);
    let level = (tail.iter().map(|s| s * s).sum::<f32>() / tail.len() as f32).sqrt();
    println!("microphone: the app heard {} samples, {pitch:.0} Hz, level {level:.3}", heard.len());
    assert!((pitch - 440.0).abs() < 440.0 * 0.03 && level > 0.2, "the app heard {pitch:.0} Hz at {level:.3}");
}

/// Global shortcuts end to end (draft 19): an app granted them registers
/// Ctrl+Alt+K; the viewer presses it in another app's window, and the
/// shortcut's app hears it while the window's app doesn't get the key.
#[test]
fn a_global_shortcut_reaches_its_app_from_another_apps_window() {
    let dir = temp_dir("shortcut");
    std::fs::create_dir_all(&dir).unwrap();
    let (socket, cert) = (dir.join("host.sock"), dir.join("cert.der"));
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = runtime.block_on(async {
        let (sink, events) = pw_session_shell::channel();
        let (apps, accept_apps) = pw_ap_socket::bind(&socket, sink.clone()).unwrap();
        let viewers = pw_quic::server::listen("127.0.0.1:0".parse().unwrap(), &cert, sink, server_options()).unwrap();
        tokio::spawn(accept_apps);
        tokio::spawn(viewers.accept);
        let grants = [("org.post-wayland.Caller".to_string(), pw_proto::common::Capability::GlobalShortcut)];
        let session = pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory())
            .with_permissions(pw_session::Permissions::new(grants));
        tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
        viewers.local_addr
    });
    let ctrl_alt = pw_proto::common::Modifiers::CONTROL | pw_proto::common::Modifiers::ALT;
    // The caller: no window, one shortcut.
    let caller_socket = socket.clone();
    let caller = std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&caller_socket, "org.post-wayland.Caller").unwrap();
        conn.register_shortcut(1, "KeyK", ctrl_alt, "Push to talk").unwrap();
        let started = std::time::Instant::now();
        while started.elapsed() < WAIT {
            match conn.wait_event(Duration::from_millis(100)) {
                Some(AppEvent::ShortcutActivated { id, .. }) => return Some(id),
                Some(AppEvent::ShortcutRefused { reason, .. }) => panic!("refused: {reason}"),
                _ => {}
            }
        }
        None
    });
    // The window's app: it reports any key it gets.
    let (keys, got_key) = mpsc::channel();
    let window_socket = socket.clone();
    let editor = std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&window_socket, "org.post-wayland.Editor").unwrap();
        let window = conn.create_window("Editor", W, H).unwrap();
        conn.commit(window, W, H, 1.0, &pattern(1), &[], 0).unwrap();
        let started = std::time::Instant::now();
        while started.elapsed() < Duration::from_secs(3) {
            if let Some(AppEvent::Input { event: InputEvent::Key(k), .. }) = conn.wait_event(Duration::from_millis(100)) {
                let _ = keys.send(k.code);
            }
        }
    });
    let mut host =
        runtime.block_on(pw_quic::client::connect(addr, &std::fs::read(&cert).unwrap(), pw_fec_rs::ReedSolomon::default)).unwrap();
    let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
    host.outgoing.send(viewer.hello("shortcut test")).unwrap();
    runtime.block_on(async {
        let started = std::time::Instant::now();
        let mut sent = false;
        while started.elapsed() < WAIT && !sent {
            let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(100), host.incoming.recv()).await else { continue };
            for effect in viewer.handle(msg).unwrap() {
                match effect {
                    Effect::Send(m) => host.outgoing.send(m).unwrap(),
                    Effect::WindowAdded(w) => {
                        // Give the caller time to register.
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        for pressed in [true, false] {
                            let k = pw_proto::common::Key {
                                code: "KeyK".into(),
                                key: "k".into(),
                                pressed,
                                modifiers: pw_proto::common::Modifiers(ctrl_alt),
                                ..Default::default()
                            };
                            host.outgoing.send(viewer.input(w, InputEvent::Key(k))).unwrap();
                        }
                        sent = true;
                    }
                    _ => {}
                }
            }
        }
    });
    assert_eq!(caller.join().unwrap(), Some(1), "the shortcut's app heard it");
    editor.join().unwrap();
    assert_eq!(got_key.try_recv().ok(), None, "the window's app got the shortcut's key");
}

/// libap's waker: another thread ends a wait for the host's events at once
/// (SDL's driver waits this way instead of polling).
#[test]
fn a_waker_ends_a_wait_for_events_from_another_thread() {
    let dir = temp_dir("waker");
    let socket = dir.join("host.sock");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let (sink, events) = pw_session_shell::channel();
        let (apps, accept_apps) = pw_ap_socket::bind(&socket, sink).unwrap();
        tokio::spawn(accept_apps);
        let session = pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory());
        tokio::spawn(pw_session_shell::run(session, events, apps, pw_testkit::fakes::RecordingViewerPort::default()));
    });
    let conn = Connection::connect_to(&socket, "org.post-wayland.Waker").unwrap();
    // What the host sends an app on connecting (its theme and so on).
    while conn.wait_event(Duration::from_millis(200)).is_some() {}
    let waker = conn.waker().expect("a waker");
    let started = std::time::Instant::now();
    let woke = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        waker.wake();
    });
    assert_eq!(conn.wait_event(WAIT), None, "woken, as on a timeout");
    let waited = started.elapsed();
    assert!(waited >= Duration::from_millis(50) && waited < Duration::from_secs(2), "{waited:?}");
    woke.join().unwrap();
    // Nothing left over: the next wait times out.
    assert_eq!(conn.wait_event(Duration::from_millis(20)), None);
}

/// A small seeded generator (xorshift), so a failing tree can be rebuilt.
struct Seeded(u64);

impl Seeded {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    /// Words with multibyte characters among them.
    fn text(&mut self) -> String {
        const WORDS: &[&str] = &["Save", "naïve", "日本語", "Ünïcödé", "emoji 🦀", "Привет", "a", "", "OK", "e\u{301}"];
        (0..1 + self.below(4)).map(|_| WORDS[self.below(WORDS.len())]).collect::<Vec<_>>().join(" ")
    }
}

/// A text run's node: its characters' lengths and word starts follow its value.
fn text_run(id: u64, value: String) -> pw_proto::common::A11yNode {
    let character_lengths: Vec<u8> = value.chars().map(|c| c.len_utf8() as u8).collect();
    let mut word_starts = Vec::new();
    for (i, c) in value.chars().enumerate() {
        if i < 256 && (i == 0 || value.chars().nth(i - 1) == Some(' ')) && c != ' ' {
            word_starts.push(i as u8);
        }
    }
    pw_proto::common::A11yNode { id, role: "TextRun".into(), value, character_lengths, word_starts, ..Default::default() }
}

/// The app's own model of its tree, changed at random and sent as updates.
struct Model {
    nodes: std::collections::BTreeMap<u64, pw_proto::common::A11yNode>,
    focus: u64,
    next: u64,
}

impl Model {
    const ROOT: u64 = 1;

    fn new(rng: &mut Seeded) -> Self {
        let window = pw_proto::common::A11yNode { id: Self::ROOT, role: "Window".into(), label: "Round trip".into(), ..Default::default() };
        let mut m = Model { nodes: [(Self::ROOT, window)].into(), focus: Self::ROOT, next: 2 };
        for _ in 0..60 {
            m.add(rng);
        }
        m
    }

    /// A new control under a random container: a button, a check box, a
    /// list of items, or a text field with a run and a selection in it.
    fn add(&mut self, rng: &mut Seeded) -> Vec<u64> {
        use pw_proto::common::{A11yNode, A11yTextSelection};
        let containers: Vec<u64> =
            self.nodes.values().filter(|n| ["Window", "List", "Group"].contains(&n.role.as_str())).map(|n| n.id).collect();
        let parent = containers[rng.below(containers.len())];
        let id = self.next;
        let mut added = vec![id];
        let bounds = [rng.below(800) as f64, rng.below(600) as f64, 10.0 + rng.below(200) as f64, 20.0];
        let node = match rng.below(5) {
            0 => A11yNode {
                id,
                role: "Button".into(),
                label: rng.text(),
                actions: 1,
                states: A11yNode::FOCUSABLE,
                bounds,
                ..Default::default()
            },
            1 => A11yNode {
                id,
                role: "CheckBox".into(),
                label: rng.text(),
                states: A11yNode::FOCUSABLE | A11yNode::CHECKED,
                bounds,
                ..Default::default()
            },
            2 => A11yNode { id, role: "List".into(), label: rng.text(), bounds, ..Default::default() },
            3 => A11yNode { id, role: "Group".into(), description: rng.text(), bounds, ..Default::default() },
            _ => {
                let run = id + 1;
                let value = rng.text();
                let chars = value.chars().count() as u32;
                self.nodes.insert(run, text_run(run, value.clone()));
                added.push(run);
                let selection = A11yTextSelection { anchor_node: run, anchor_character: 0, focus_node: run, focus_character: chars };
                A11yNode {
                    id,
                    role: "TextInput".into(),
                    label: rng.text(),
                    value,
                    states: A11yNode::FOCUSABLE | A11yNode::EDITABLE,
                    children: vec![run],
                    text_selection: Some(selection),
                    bounds,
                    ..Default::default()
                }
            }
        };
        self.next = id + added.len() as u64;
        self.nodes.insert(id, node);
        self.nodes.get_mut(&parent).unwrap().children.push(id);
        added
    }

    /// The node and everything under it.
    fn subtree(&self, id: u64, out: &mut Vec<u64>) {
        out.push(id);
        for &child in &self.nodes[&id].children {
            self.subtree(child, out);
        }
    }

    fn whole(&self) -> pw_proto::common::A11yUpdate {
        pw_proto::common::A11yUpdate {
            nodes: self.nodes.values().map(pw_a11y::whole).collect(),
            removed: vec![],
            root: Self::ROOT,
            focus: self.focus,
            reset: true,
        }
    }

    /// One random change, as the update that makes it.
    fn change(&mut self, rng: &mut Seeded) -> pw_proto::common::A11yUpdate {
        let before = self.nodes.clone();
        let mut removed = Vec::new();
        let ids: Vec<u64> = self.nodes.keys().copied().filter(|&id| id != Self::ROOT).collect();
        let pick = ids[rng.below(ids.len())];
        match rng.below(6) {
            0 => {
                let n = self.nodes.get_mut(&pick).unwrap();
                if n.role != "TextRun" {
                    n.label = rng.text();
                }
            }
            1 => {
                // New text in a field: its run, value and selection follow.
                let fields: Vec<u64> = self.nodes.values().filter(|n| n.role == "TextInput").map(|n| n.id).collect();
                if let Some(&field) = fields.get(rng.below(fields.len().max(1))) {
                    let value = rng.text();
                    let run = self.nodes[&field].children[0];
                    let chars = value.chars().count() as u32;
                    self.nodes.insert(run, text_run(run, value.clone()));
                    let f = self.nodes.get_mut(&field).unwrap();
                    f.value = value;
                    f.text_selection = Some(pw_proto::common::A11yTextSelection {
                        anchor_node: run,
                        anchor_character: chars / 2,
                        focus_node: run,
                        focus_character: chars,
                    });
                }
            }
            2 => {
                self.add(rng);
            }
            3 => {
                // Remove a control and all under it (never a field's run alone).
                if self.nodes[&pick].role != "TextRun" && self.nodes.len() > 10 {
                    self.subtree(pick, &mut removed);
                    for id in &removed {
                        self.nodes.remove(id);
                    }
                    for n in self.nodes.values_mut() {
                        n.children.retain(|c| *c != pick);
                    }
                    if removed.contains(&self.focus) {
                        self.focus = Self::ROOT;
                    }
                }
            }
            4 => {
                let focusable: Vec<u64> =
                    self.nodes.values().filter(|n| n.states & pw_proto::common::A11yNode::FOCUSABLE != 0).map(|n| n.id).collect();
                if !focusable.is_empty() {
                    self.focus = focusable[rng.below(focusable.len())];
                }
            }
            _ => {
                let n = self.nodes.get_mut(&pick).unwrap();
                n.states ^= pw_proto::common::A11yNode::CHECKED | pw_proto::common::A11yNode::DISABLED;
                n.bounds[0] += 1.0;
            }
        }
        let nodes: Vec<_> = self
            .nodes
            .values()
            .filter_map(|n| match before.get(&n.id) {
                Some(old) => pw_a11y::diff(old, n),
                None => Some(pw_a11y::whole(n)),
            })
            .collect();
        pw_proto::common::A11yUpdate { nodes, removed, root: Self::ROOT, focus: self.focus, reset: false }
    }
}

/// Accessibility end to end (Stage 3): a tree an app publishes through
/// libap, and every change to it, arrives intact at a viewer whose screen
/// reader runs, through the real host. Text in many scripts, text runs with
/// selections, controls added, changed, focused and removed.
#[test]
fn a_published_tree_arrives_intact_at_a_viewer() {
    let dir = temp_dir("a11y");
    let (socket, cert) = (dir.join("host.sock"), dir.join("cert.der"));
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = runtime.block_on(async {
        let (sink, events) = pw_session_shell::channel();
        let (apps, accept_apps) = pw_ap_socket::bind(&socket, sink.clone()).unwrap();
        let viewers = pw_quic::server::listen("127.0.0.1:0".parse().unwrap(), &cert, sink, server_options()).unwrap();
        tokio::spawn(accept_apps);
        tokio::spawn(viewers.accept);
        let session = pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory());
        tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
        viewers.local_addr
    });

    const STEPS: usize = 40;
    // What the viewer should hold after each step, and its word that it does.
    let (expect_tx, expect_rx) = mpsc::channel::<(usize, pw_proto::common::A11yUpdate)>();
    let (seen_tx, seen_rx) = mpsc::channel::<usize>();
    let app_socket = socket.clone();
    let app = std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&app_socket, "org.post-wayland.TreeTest").unwrap();
        let window = conn.create_window("Tree test", W, H).unwrap();
        conn.commit(window, W, H, 1.0, &pattern(10), &[], 0).unwrap();
        let mut rng = Seeded(0x9e37_79b9_7f4a_7c15);
        let mut model = Model::new(&mut rng);
        // The app's own copy, kept by the same rules as the viewer's.
        let mut expected = pw_a11y::Tree::default();
        for step in 0..=STEPS {
            let update = if step == 0 { model.whole() } else { model.change(&mut rng) };
            expected.apply(&update).unwrap_or_else(|e| panic!("step {step}: the generator made a bad update: {e}"));
            conn.a11y_update(window, update, 0).unwrap();
            expect_tx.send((step, expected.snapshot())).unwrap();
            assert_eq!(seen_rx.recv_timeout(WAIT), Ok(step), "the viewer holds step {step}'s tree");
        }
        drop(conn);
    });

    runtime.block_on(async {
        let mut host = pw_quic::client::connect(addr, &std::fs::read(&cert).unwrap(), pw_fec_rs::ReedSolomon::default).await.unwrap();
        let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
        host.outgoing.send(viewer.hello("tree test")).unwrap();
        host.outgoing.send(viewer.screen_reader(true)).unwrap();
        let mut window = None;
        let mut waiting: Option<(usize, pw_proto::common::A11yUpdate)> = None;
        let deadline = tokio::time::Instant::now() + WAIT * 6;
        loop {
            if waiting.is_none() {
                waiting = expect_rx.try_recv().ok();
            }
            if let (Some((step, want)), Some(id)) = (&waiting, window) {
                let holds = viewer.window(id).unwrap().a11y.snapshot();
                if holds == *want {
                    seen_tx.send(*step).unwrap();
                    if *step == STEPS {
                        break;
                    }
                    waiting = None;
                    continue;
                }
            }
            assert!(tokio::time::Instant::now() < deadline, "the viewer's tree never matched step {:?}", waiting.as_ref().map(|w| w.0));
            let Ok(msg) = tokio::time::timeout(Duration::from_millis(20), host.incoming.recv()).await else { continue };
            for effect in viewer.handle(msg.expect("connected")).unwrap() {
                match effect {
                    Effect::Send(m) => host.outgoing.send(m).unwrap(),
                    Effect::WindowAdded(id) => window = Some(id),
                    _ => {}
                }
            }
        }
    });
    app.join().unwrap();
}

/// What typing cost a viewer: its link's bytes a second (both ways, QUIC's
/// own included), the frames it was sent, and the FrameDones the app heard.
struct TypingCost {
    /// Received, and sent.
    kbit_s: (f64, f64),
    frames: usize,
    frame_dones: usize,
    keys: usize,
}

/// Types `KEYS` characters into a libap app's text field at 6.7 keys a
/// second (one every 150 ms, each held 70 ms, as the budget's typist) from a viewer over
/// QUIC, non-visual or not, through the real host. The app does what a
/// toolkit does for each: its tree's field and run change, its caret moves,
/// and it redraws the character into its 800×600 window.
fn typing_cost(name: &str, non_visual: bool) -> TypingCost {
    use pw_proto::common::{A11yNode, A11yTextSelection, A11yUpdate, Key, TextCaret, TextField};
    const KEYS: usize = 20;
    const WIDTH: u32 = 800;
    const HEIGHT: u32 = 600;
    let dir = temp_dir(name);
    let (socket, cert) = (dir.join("host.sock"), dir.join("cert.der"));
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = runtime.block_on(async {
        let (sink, events) = pw_session_shell::channel();
        let (apps, accept_apps) = pw_ap_socket::bind(&socket, sink.clone()).unwrap();
        let viewers = pw_quic::server::listen("127.0.0.1:0".parse().unwrap(), &cert, sink, server_options()).unwrap();
        tokio::spawn(accept_apps);
        tokio::spawn(viewers.accept);
        let session = pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory());
        tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
        viewers.local_addr
    });

    let app_socket = socket.clone();
    let app = std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&app_socket, "org.post-wayland.TypingTest").unwrap();
        let window = conn.create_window("Typing test", WIDTH, HEIGHT).unwrap();
        let stride = WIDTH * 4;
        let mut pixels = vec![0xf0u8; (stride * HEIGHT) as usize];
        let shared = SharedBuffer::new(pixels.len() as u64).unwrap();
        shared.write_at(0, &pixels).unwrap();
        let buffer = conn.add_buffer(shared.fd()).unwrap();
        let whole = Source::Shared { buffer, offset: 0, stride };
        conn.commit_buffer(window, WIDTH, HEIGHT, 1.0, whole.clone(), &[], 0).unwrap();
        // A dialog's worth of controls, and the field typed into.
        const ROOT: u64 = 1;
        const FIELD: u64 = 20;
        const RUN: u64 = 21;
        let mut nodes: std::collections::BTreeMap<u64, A11yNode> = (2..12)
            .map(|id| {
                let bounds = [10.0, 30.0 * id as f64, 120.0, 24.0];
                let label = format!("Option {id}");
                (id, A11yNode { id, role: "CheckBox".into(), label, states: A11yNode::FOCUSABLE, bounds, ..Default::default() })
            })
            .collect();
        let field = |value: &str| {
            let chars = value.chars().count() as u32;
            let caret = A11yTextSelection { anchor_node: RUN, anchor_character: chars, focus_node: RUN, focus_character: chars };
            A11yNode {
                id: FIELD,
                role: "TextInput".into(),
                label: "Message".into(),
                value: value.into(),
                states: A11yNode::FOCUSABLE | A11yNode::EDITABLE,
                children: vec![RUN],
                text_selection: Some(caret),
                bounds: [10.0, 400.0, 780.0, 24.0],
                ..Default::default()
            }
        };
        nodes.insert(FIELD, field(""));
        nodes.insert(RUN, text_run(RUN, String::new()));
        let mut children: Vec<u64> = (2..12).collect();
        children.push(FIELD);
        let root = A11yNode { id: ROOT, role: "Window".into(), label: "Typing test".into(), children, ..Default::default() };
        nodes.insert(ROOT, root);
        let whole_tree =
            A11yUpdate { nodes: nodes.values().map(pw_a11y::whole).collect(), removed: vec![], root: ROOT, focus: FIELD, reset: true };
        conn.a11y_update(window, whole_tree, 0).unwrap();
        let (mut typed, mut frame_dones) = (String::new(), 0);
        loop {
            match conn.wait_event(WAIT).expect("an event in time") {
                AppEvent::Input { serial, event: InputEvent::Key(Key { key, pressed: true, .. }), .. } => {
                    typed.push_str(&key);
                    // The tree: the field's value and caret, and its run.
                    let (old_field, old_run) = (nodes[&FIELD].clone(), nodes[&RUN].clone());
                    nodes.insert(FIELD, field(&typed));
                    nodes.insert(RUN, text_run(RUN, typed.clone()));
                    let changed = [pw_a11y::diff(&old_field, &nodes[&FIELD]), pw_a11y::diff(&old_run, &nodes[&RUN])];
                    let update = A11yUpdate {
                        nodes: changed.into_iter().flatten().collect(),
                        removed: vec![],
                        root: ROOT,
                        focus: FIELD,
                        reset: false,
                    };
                    conn.a11y_update(window, update, serial).unwrap();
                    // The caret, for predictive echo.
                    let at = typed.chars().count() as f64 * 9.0;
                    let rect = pw_proto::common::Rect { x: 14.0 + at, y: 404.0, width: 1.0, height: 16.0 };
                    let caret = TextCaret { rect: Some(rect), ..Default::default() };
                    let text = TextField {
                        enabled: true,
                        caret: Some(caret),
                        before: typed.clone(),
                        revision: typed.len() as u64,
                        ..Default::default()
                    };
                    conn.set_text_field(window, text, serial).unwrap();
                    // The character drawn: a glyph's worth of pixels.
                    let cell = Rect { x: 14 + 9 * (typed.chars().count() as u32 - 1), y: 404, width: 9, height: 16 };
                    for y in cell.y..cell.y + cell.height {
                        for x in cell.x..cell.x + cell.width {
                            let i = (y * stride + x * 4) as usize;
                            let ink = ((x * 7 + y * 13 + key.as_bytes()[0] as u32) % 5 * 60) as u8;
                            pixels[i..i + 3].fill(ink);
                        }
                    }
                    let start = (cell.y * stride) as usize;
                    shared.write_at(start as u64, &pixels[start..start + (cell.height * stride) as usize]).unwrap();
                    conn.commit_buffer(window, WIDTH, HEIGHT, 1.0, whole.clone(), &[cell], serial).unwrap();
                }
                AppEvent::FrameDone { .. } => frame_dones += 1,
                AppEvent::CloseRequested { .. } => return frame_dones,
                AppEvent::Disconnected => panic!("the host went away"),
                _ => {}
            }
        }
    });

    let (kbit_s, frames, typed) = runtime.block_on(async {
        let mut host = pw_quic::client::connect(addr, &std::fs::read(&cert).unwrap(), pw_fec_rs::ReedSolomon::default).await.unwrap();
        let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
        viewer.set_non_visual(non_visual);
        host.outgoing.send(viewer.hello("typing test")).unwrap();
        if !non_visual {
            // The same trees for both: a visual viewer's screen reader runs.
            host.outgoing.send(viewer.screen_reader(true)).unwrap();
        }
        let (mut window, mut frames, mut keys) = (None, 0, 0);
        let mut text = String::new();
        let mut start = None;
        let mut next_key = tokio::time::Instant::now();
        // A typist holds each key a while: its release, when due.
        let mut release: Option<(tokio::time::Instant, Key)> = None;
        let deadline = tokio::time::Instant::now() + WAIT * 3;
        loop {
            assert!(tokio::time::Instant::now() < deadline, "typing never finished: {keys} keys, the viewer's field holds {text:?}");
            let field = window.and_then(|id| viewer.window(id)).and_then(|w| w.a11y.get(20)).map(|n| n.value.clone());
            match (start, &field) {
                // Attached and settled: the meter starts, and so does typing.
                (None, Some(_)) => {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    while let Ok(msg) = host.incoming.try_recv() {
                        for effect in viewer.handle(msg).unwrap() {
                            if let Effect::Send(m) = effect {
                                host.outgoing.send(m).unwrap();
                            }
                        }
                    }
                    start = Some((tokio::time::Instant::now(), host.udp_bytes()));
                    next_key = tokio::time::Instant::now();
                }
                // Every key's change in the viewer's tree: the meter stops.
                (Some((at, (rx, tx))), Some(value)) if keys == KEYS && release.is_none() && *value == text => {
                    let (rx2, tx2) = host.udp_bytes();
                    let seconds = at.elapsed().as_secs_f64();
                    eprintln!("{name}: {} bytes received and {} sent in {seconds:.2} s", rx2 - rx, tx2 - tx);
                    host.outgoing.send(vp::ViewerMessage::CloseWindow { window: window.unwrap() }).unwrap();
                    let kbit_s = |bytes: u64| bytes as f64 * 8.0 / seconds / 1000.0;
                    break ((kbit_s(rx2 - rx), kbit_s(tx2 - tx)), frames, value.clone());
                }
                _ => {}
            }
            if let (Some(_), Some(id)) = (start, window) {
                let now = tokio::time::Instant::now();
                if let Some((at, key)) = release.take_if(|(at, _)| *at <= now) {
                    debug_assert!(at <= now);
                    host.outgoing.send(viewer.input(id, pw_proto::common::InputEvent::Key(key))).unwrap();
                }
                if keys < KEYS && now >= next_key {
                    let letter = (b'a' + (keys % 26) as u8) as char;
                    let key = |pressed| Key {
                        code: format!("Key{}", letter.to_ascii_uppercase()),
                        key: letter.into(),
                        pressed,
                        ..Default::default()
                    };
                    host.outgoing.send(viewer.input(id, pw_proto::common::InputEvent::Key(key(true)))).unwrap();
                    release = Some((now + Duration::from_millis(70), key(false)));
                    text.push(letter);
                    keys += 1;
                    next_key += Duration::from_millis(150);
                }
            }
            let Ok(msg) = tokio::time::timeout(Duration::from_millis(5), host.incoming.recv()).await else { continue };
            let msg = msg.expect("connected");
            frames += usize::from(matches!(msg, vp::HostMessage::Frame(_)));
            for effect in viewer.handle(msg).unwrap() {
                match effect {
                    Effect::Send(m) => host.outgoing.send(m).unwrap(),
                    Effect::WindowAdded(id) => window = Some(id),
                    _ => {}
                }
            }
        }
    });
    let frame_dones = app.join().unwrap();
    assert_eq!(typed.chars().count(), KEYS);
    TypingCost { kbit_s, frames, frame_dones, keys: KEYS }
}

/// Stage 4's budget (docs/plan.md): a non-visual viewer (draft 42) costs at
/// most 20 kbit/s each way while its user types, counting everything its
/// link carries (QUIC's own bytes and acknowledgements, and the input's
/// repeated datagrams), so typing works over a 20 kbit/s link; meanwhile the
/// app keeps drawing (its commits are taken, though no picture leaves the
/// host). A viewer showing the same window is measured alongside, for scale.
#[test]
fn a_non_visual_viewer_follows_typing_within_its_budget() {
    let shown = typing_cost("typing-visual", false);
    let non_visual = typing_cost("typing-non-visual", true);
    eprintln!(
        "typing at 6.7 keys/s, kbit/s received and sent: non-visual {:.1} and {:.1}, {} frames; showing the window {:.1} and {:.1}, {} frames",
        non_visual.kbit_s.0, non_visual.kbit_s.1, non_visual.frames, shown.kbit_s.0, shown.kbit_s.1, shown.frames
    );
    assert!(shown.frames >= shown.keys, "the visual viewer was sent the redraws ({})", shown.frames);
    assert_eq!(non_visual.frames, 0, "no frames to a non-visual viewer");
    assert!(non_visual.frame_dones >= non_visual.keys, "the app's commits were taken: {} FrameDones", non_visual.frame_dones);
    let (received, sent) = non_visual.kbit_s;
    assert!(received <= 20.0 && sent <= 20.0, "{received:.1} kbit/s received and {sent:.1} sent: past the budget of 20");
}
