//! The soak (Stage 2, "prove it performs": memory flat over a long session
//! with scripted activity and repeated attach/detach). Through the real
//! adapters in one process: a libap app redrawing part of its window on
//! every frame callback (at most 60 a second) and answering each key with a
//! redraw, the session on
//! its shell, and a viewer over QUIC that attaches, types for a while and
//! detaches, again and again. The process's resident memory is sampled; the
//! second half of the run must not grow past a small allowance over the
//! first half's peak.
//!
//! Run by hand (the plan's soak is 72 hours, on a dedicated runner):
//!
//!     PW_SOAK_SECS=600 cargo test -p pw-testkit --release --test soak -- --ignored --nocapture

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use pw_libap::{Connection, Event as AppEvent, InputEvent, Key, Rect};
use pw_viewer_sdk::{Effect, Viewer};

const W: u32 = 640;
const H: u32 = 400;

/// Resident memory, in KiB.
fn rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| s.split_whitespace().nth(1).and_then(|p| p.parse::<u64>().ok()))
        .map_or(0, |pages| pages * 4)
}

#[test]
#[ignore]
fn memory_stays_flat_over_a_long_session_with_repeated_attaches() {
    let env = |name: &str, default: u64| std::env::var(name).ok().and_then(|s| s.parse().ok()).unwrap_or(default);
    let secs = env("PW_SOAK_SECS", 60);
    // How long each attachment lasts, and the gap between them.
    let (attached_ms, detached_ms) = (env("PW_SOAK_ATTACHED_MS", 3000), env("PW_SOAK_DETACHED_MS", 1000));
    let dir = std::env::temp_dir().join(format!("pw-soak-{}", std::process::id()));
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
        let session = pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory());
        tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
        viewers.local_addr
    });

    // The app: a band of its window changes on every frame callback (and at
    // least every 50 ms), and each key repaints a line.
    let stop = Arc::new(AtomicBool::new(false));
    let commits = Arc::new(AtomicU64::new(0));
    let (app_stop, app_commits, app_socket) = (stop.clone(), commits.clone(), socket.clone());
    let app = std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&app_socket, "org.waymore.Soak").unwrap();
        let window = conn.create_window("Soak", W, H).unwrap();
        let mut pixels = vec![0u8; (W * H * 4) as usize];
        conn.commit(window, W, H, 1.0, &pixels, &[], 0).unwrap();
        let (mut frame, mut serial) = (0u32, 0u64);
        // At most 60 pictures a second, as a display would take them.
        let mut last = Instant::now();
        while !app_stop.load(Ordering::Relaxed) {
            let draw = match conn.wait_event(Duration::from_millis(50)) {
                Some(AppEvent::FrameDone { .. }) | None => true,
                Some(AppEvent::Input { serial: s, event: InputEvent::Key(_), .. }) => {
                    serial = s;
                    true
                }
                Some(AppEvent::Disconnected) => panic!("the app lost the host"),
                _ => false,
            };
            if !draw {
                continue;
            }
            if let Some(wait) = Duration::from_micros(16_667).checked_sub(last.elapsed()) {
                std::thread::sleep(wait);
            }
            last = Instant::now();
            frame = frame.wrapping_add(1);
            let y = (frame * 8) % (H - 16);
            for row in y..y + 16 {
                let start = (row * W * 4) as usize;
                pixels[start..start + (W * 4) as usize].fill((frame % 251) as u8);
            }
            conn.commit(window, W, H, 1.0, &pixels, &[Rect { x: 0, y, width: W, height: 16 }], serial).unwrap();
            app_commits.fetch_add(1, Ordering::Relaxed);
        }
    });

    let started = Instant::now();
    let mut samples: Vec<(f64, u64)> = Vec::new();
    let (mut attaches, mut keys, mut pictures) = (0u64, 0u64, 0u64);
    runtime.block_on(async {
        let client = pw_quic::client::Client::new(&std::fs::read(&cert).unwrap(), pw_fec_rs::ReedSolomon::default).unwrap();
        // One viewer throughout, as a real one that reconnects (its tile cache carries over).
        let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
        // The tile cache fills towards its bound (2048 slots of 16 KB) as new
        // content arrives: PW_SOAK_TILES=0 leaves it out, to tell its growth apart.
        viewer.set_tile_slots(env("PW_SOAK_TILES", u64::from(pw_viewer_sdk::DEFAULT_TILE_SLOTS)) as u32);
        let mut next_sample = Instant::now();
        while started.elapsed() < Duration::from_secs(secs) {
            if attaches > 0 {
                viewer.reattaching();
            }
            let mut host = client.connect(addr).await.unwrap();
            for m in viewer.greeting("soak") {
                host.outgoing.send(m).unwrap();
            }
            attaches += 1;
            // Attached for 3 s, typing a key every 100 ms.
            let attached = Instant::now();
            let mut window = None;
            let mut next_key = Instant::now();
            while attached.elapsed() < Duration::from_millis(attached_ms) {
                if let Some(w) = window
                    && Instant::now() >= next_key
                {
                    for pressed in [true, false] {
                        let key = Key { code: "KeyA".into(), key: "a".into(), pressed, ..Default::default() };
                        host.outgoing.send(viewer.input(w, InputEvent::Key(key))).unwrap();
                    }
                    keys += 1;
                    next_key += Duration::from_millis(100);
                }
                let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(20), host.incoming.recv()).await else { continue };
                for effect in viewer.handle(msg).unwrap() {
                    match effect {
                        Effect::Send(m) => {
                            let _ = host.outgoing.send(m);
                        }
                        Effect::WindowAdded(id) => window = Some(id),
                        Effect::Present(_) => pictures += 1,
                        _ => {}
                    }
                }
            }
            host.close();
            // Detached for 1 s: the app idles, the host holds its window.
            tokio::time::sleep(Duration::from_millis(detached_ms)).await;
            if Instant::now() >= next_sample {
                samples.push((started.elapsed().as_secs_f64(), rss_kib()));
                next_sample += Duration::from_secs(10);
            }
        }
    });
    stop.store(true, Ordering::Relaxed);
    app.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    let half = samples.len() / 2;
    let first_peak = samples[..half.max(1)].iter().map(|s| s.1).max().unwrap_or(0);
    let second_peak = samples[half..].iter().map(|s| s.1).max().unwrap_or(0);
    let last = samples.last().map_or(0, |s| s.1);
    println!(
        "soak: {secs} s, {attaches} attaches, {keys} keys, {} commits, {pictures} pictures; RSS first half peak {first_peak} KiB, second half peak {second_peak} KiB, last {last} KiB",
        commits.load(Ordering::Relaxed)
    );
    for (t, kib) in &samples {
        println!("soak: {t:>7.0} s  {kib} KiB");
    }
    assert!(attaches >= secs * 1000 / (attached_ms + detached_ms) / 2, "the viewer kept attaching");
    // Flat: the second half may not climb past the first half's peak by more than 5%.
    assert!(second_peak <= first_peak + first_peak / 20, "memory grew: {first_peak} -> {second_peak} KiB");
}
