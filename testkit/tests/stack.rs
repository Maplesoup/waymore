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
                Some(AppEvent::ShortcutActivated { id }) => return Some(id),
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
