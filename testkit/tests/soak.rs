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

/// The plan's soak as separate processes with real apps: the host
/// (`pw-host`), the Wayland bridge running a GTK entry and foot printing
/// without pause, headless sway as the device's desktop, and the reference
/// viewer on it, started, typed through and stopped again and again
/// (alternately over local VP and QUIC, alternately ended with SIGTERM and
/// SIGKILL). Sway's virtual keyboard (wtype) types and deletes in the
/// entry. Every 10 s it samples each process's resident memory, open file
/// descriptors and threads, and in the end fits a line through the samples
/// after the first quarter: the host's and the bridge's memory may not grow
/// by more than 5% (plus 2 MB) over that span, nor their descriptors or
/// threads at all beyond a small allowance.
///
/// Run by hand (on a dedicated runner for the plan's 72 hours); needs the
/// binaries built, sway, wtype, foot and GTK 4's Python bindings:
///
///     cargo build --release --workspace
///     PW_SOAK_SECS=259200 PW_SOAK_CSV=soak.csv cargo test -p pw-testkit --release --test soak processes -- --ignored --nocapture
#[test]
#[ignore]
fn processes_stay_flat_over_a_long_session_with_real_apps_and_viewers() {
    use std::{path::Path, process::Command};

    use pw_testkit::process::Running;

    let env = |name: &str, default: u64| std::env::var(name).ok().and_then(|s| s.parse().ok()).unwrap_or(default);
    let secs = env("PW_SOAK_SECS", 300);
    let (attached_ms, detached_ms) = (env("PW_SOAK_ATTACHED_MS", 6000), env("PW_SOAK_DETACHED_MS", 2000));
    // The processes' log level (PW_SOAK_LOG=debug to look into a failure).
    let level = std::env::var("PW_SOAK_LOG").unwrap_or_else(|_| "warn".into());
    let level = level.as_str();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf();
    let profile = if cfg!(debug_assertions) { "debug" } else { "release" };
    let bin = |name: &str| [profile, "release", "debug"].iter().map(|p| root.join("target").join(p).join(name)).find(|p| p.exists());
    let (Some(host), Some(bridge), Some(viewer)) = (bin("pw-host"), bin("pw-bridge-wayland"), bin("pw-viewer")) else {
        return println!("soak: pw-host, pw-bridge-wayland or pw-viewer isn't built: skipped");
    };
    let have = |program: &str, arg: &str| Command::new(program).arg(arg).output().is_ok();
    if !have("sway", "--version") || !have("wtype", "-h") || !have("foot", "--version") {
        return println!("soak: sway, wtype or foot isn't installed: skipped");
    }
    let dir = std::env::temp_dir().join(format!("pwsoak{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for sub in ["run", "state", "config", "sway", "viewer"] {
        std::fs::create_dir_all(dir.join(sub)).unwrap();
    }
    let bus = pw_testkit::bus::PrivateBus::start(&dir);
    let address = bus.as_ref().map_or("unix:path=/nonexistent".to_string(), |b| b.address().to_string());
    let log = |name: &str| std::fs::File::create(dir.join(name)).unwrap();
    let isolated = |program: &Path| {
        let mut cmd = Command::new(program);
        cmd.env("DBUS_SESSION_BUS_ADDRESS", &address).env("AT_SPI_BUS_ADDRESS", &address);
        cmd.envs([("XDG_STATE_HOME", dir.join("state")), ("XDG_CONFIG_HOME", dir.join("config"))]);
        cmd
    };
    let wait = |what: &str, mut done: Box<dyn FnMut() -> bool + '_>| {
        let started = Instant::now();
        while !done() {
            assert!(started.elapsed() < Duration::from_secs(30), "soak: {what} didn't happen");
            std::thread::sleep(Duration::from_millis(50));
        }
    };

    // The host.
    let listen = dir.join("run/post-wayland/host-listen");
    let mut cmd = isolated(&host);
    cmd.args(["--listen", "127.0.0.1:0", "--prompt", "off"]).env("XDG_RUNTIME_DIR", dir.join("run")).env("RUST_LOG", level);
    cmd.stdout(log("host.log")).stderr(log("host.err"));
    let host = Running::spawn(cmd).unwrap();
    wait("the host listening", Box::new(|| std::fs::read_to_string(&listen).is_ok()));
    let addr = std::fs::read_to_string(&listen).unwrap().trim().to_string();

    // The bridge, with a GTK entry and foot printing all the time.
    let mut cmd = isolated(&bridge);
    cmd.arg("--socket").arg(dir.join("run/post-wayland/host.sock")).args(["--wayland-socket", "soak-0"]);
    cmd.arg("--").args(["python3", root.join("testkit/apps/entry.py").to_str().unwrap()]);
    cmd.envs([("GTK_THEME", "Adwaita"), ("GSETTINGS_BACKEND", "memory"), ("RUST_LOG", level)]).env("XDG_RUNTIME_DIR", dir.join("run"));
    cmd.stdout(log("bridge.log")).stderr(log("bridge.err"));
    let bridge = Running::spawn(cmd).unwrap();
    wait("the bridge's socket", Box::new(|| dir.join("run/soak-0").exists()));
    let mut cmd = isolated(Path::new("foot"));
    cmd.args(["-o", "main.font=monospace:size=10", "sh", "-c", "while :; do date +%T.%N; seq 1 20; sleep 0.05; done"]);
    cmd.env("XDG_RUNTIME_DIR", dir.join("run")).env("WAYLAND_DISPLAY", "soak-0");
    cmd.stdout(log("foot.log")).stderr(log("foot.err"));
    let foot = Running::spawn(cmd).unwrap();

    // The device's desktop: sway, headless.
    std::fs::write(dir.join("sway/config"), "output HEADLESS-1 resolution 1280x800\nxwayland disable\n").unwrap();
    let mut cmd = Command::new("sway");
    cmd.arg("-c").arg(dir.join("sway/config")).env("XDG_RUNTIME_DIR", dir.join("sway")).env("SWAYSOCK", dir.join("sway/sway.sock"));
    cmd.envs([("WLR_BACKENDS", "headless"), ("WLR_RENDERER", "pixman"), ("WLR_LIBINPUT_NO_DEVICES", "1")]);
    cmd.stdout(log("sway.log")).stderr(log("sway.err"));
    let _sway = Running::spawn(cmd).unwrap();
    let display = || {
        std::fs::read_dir(dir.join("sway"))
            .ok()?
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .find(|n| n.starts_with("wayland-") && !n.ends_with(".lock"))
    };
    wait("sway", Box::new(|| display().is_some() && dir.join("sway/sway.sock").exists()));
    let desk = dir.join("sway").join(display().unwrap());
    let on_sway = |program: &str| {
        let mut cmd = Command::new(program);
        cmd.env("XDG_RUNTIME_DIR", dir.join("sway")).env("WAYLAND_DISPLAY", &desk).env("SWAYSOCK", dir.join("sway/sway.sock"));
        cmd
    };
    // Both windows (the entry's and foot's): one mapped late takes sway's
    // focus, so typing waits for both.
    let entry_shown = || {
        let out = on_sway("swaymsg").args(["-t", "get_tree"]).output().map(|o| String::from_utf8_lossy(&o.stdout).replace(' ', ""));
        out.is_ok_and(|t| t.contains("\"app_id\":\"org.waymore.EntryTest\"") && t.contains("\"app_id\":\"foot\""))
    };

    // Samples of every process but sway's, by name: (seconds, name, KiB, fds, threads).
    let status = |pid: u32, field: &str| {
        std::fs::read_to_string(format!("/proc/{pid}/status"))
            .ok()?
            .lines()
            .find_map(|l| l.strip_prefix(field).and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok()))
    };
    let children = |of: u32| -> Vec<u32> {
        std::fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok())
            .filter(|&pid| status(pid, "PPid:") == Some(u64::from(of)))
            .collect()
    };
    let comm = |pid: u32| std::fs::read_to_string(format!("/proc/{pid}/comm")).map(|s| s.trim().to_string()).unwrap_or_default();
    let watched = || {
        let mut out = vec![("host".to_string(), host.id()), ("bridge".to_string(), bridge.id()), ("foot".to_string(), foot.id())];
        for pid in children(bridge.id()) {
            out.push((comm(pid), pid));
        }
        out
    };
    let mut samples: Vec<(f64, String, u64, u64, u64)> = Vec::new();
    let mut csv = std::env::var_os("PW_SOAK_CSV").map(|p| std::fs::File::create(p).unwrap());
    if let Some(f) = csv.as_mut() {
        use std::io::Write;
        let _ = writeln!(f, "seconds,process,rss_kib,fds,threads");
    }

    let started = Instant::now();
    let (mut cycles, mut attached, mut typed) = (0u64, 0u64, 0u64);
    let mut next_sample = Instant::now();
    let typed_now =
        || std::fs::read_to_string(dir.join("bridge.log")).map_or(0, |l| l.lines().filter(|l| *l == "text: abc").count() as u64);
    while started.elapsed() < Duration::from_secs(secs) {
        cycles += 1;
        // A viewer: over local VP, or over QUIC trusting the host's certificate.
        let mut cmd = on_sway(viewer.to_str().unwrap());
        if cycles % 2 == 1 {
            cmd.arg("--local");
        } else {
            cmd.args(["--connect", &addr]).arg("--cert").arg(dir.join("run/post-wayland/host-cert.der"));
        }
        cmd.args(["--audio", "off", "--no-notifications"]).env("XDG_RUNTIME_DIR", dir.join("run")).env("RUST_LOG", level);
        cmd.env("DBUS_SESSION_BUS_ADDRESS", &address).env("AT_SPI_BUS_ADDRESS", &address);
        cmd.envs([("XDG_STATE_HOME", dir.join("viewer")), ("XDG_CONFIG_HOME", dir.join("viewer"))]).env_remove("PW_VIEWER_BACKEND");
        cmd.stdout(log("viewer.log")).stderr(log("viewer.err"));
        // WAYLAND_DISPLAY is the viewer's desktop, not the bridge's.
        let mut running = Running::spawn(cmd).unwrap();
        let shown_at = Instant::now();
        while !entry_shown() && shown_at.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(100));
        }
        if entry_shown() {
            attached += 1;
            let before = typed_now();
            let typing = Instant::now();
            // The desktop's own failures (swaymsg or wtype exiting badly), to
            // tell them from ours when typing misses.
            let mut desk_failed = 0;
            let mut ran = |cmd: &mut Command| {
                if !cmd.output().is_ok_and(|o| o.status.success()) {
                    desk_failed += 1;
                }
            };
            while typing.elapsed() < Duration::from_millis(attached_ms) {
                // The entry has the keys, and starts empty (Control+A, Backspace).
                // wtype waits first: a new virtual keyboard's first keys can
                // be lost while sway switches to its keymap.
                ran(on_sway("swaymsg").arg("[app_id=\"org.waymore.EntryTest\"] focus"));
                ran(on_sway("wtype").args(["-s", "400", "-M", "ctrl", "a", "-m", "ctrl", "-k", "BackSpace"]));
                ran(on_sway("wtype").args(["-s", "400", "-d", "20", "abc", "-k", "BackSpace", "-k", "BackSpace", "-k", "BackSpace"]));
                std::thread::sleep(Duration::from_millis(200));
            }
            if typed_now() > before {
                typed += 1;
            } else {
                let log = std::fs::read_to_string(dir.join("bridge.log")).unwrap_or_default();
                let last: Vec<&str> = log.lines().filter(|l| l.starts_with("text: ")).rev().take(4).collect();
                let route = if cycles % 2 == 1 { "local" } else { "QUIC" };
                let focused = on_sway("swaymsg").args(["-t", "get_tree"]).output().ok().and_then(|o| {
                    let tree: serde_json::Value = serde_json::from_slice(&o.stdout).ok()?;
                    fn find(n: &serde_json::Value) -> Option<String> {
                        if n["focused"] == true {
                            return Some(n["app_id"].as_str().unwrap_or("(none)").to_string());
                        }
                        n["nodes"].as_array().into_iter().chain(n["floating_nodes"].as_array()).flatten().find_map(find)
                    }
                    find(&tree)
                });
                println!(
                    "soak: cycle {cycles} ({route}, the last viewer {}) typed nothing whole; the entry last said {last:?}; desktop commands failed: {desk_failed}; sway's focus: {focused:?}",
                    if cycles % 4 == 1 { "killed" } else { "stopped" }
                );
                // Its viewer's log, kept with PW_SOAK_KEEP.
                let _ = std::fs::copy(dir.join("viewer.log"), dir.join(format!("viewer-missed-{cycles}.log")));
            }
        }
        // Ended as a user would, or as a crash would.
        if cycles % 4 == 0 {
            running.kill_head();
        }
        drop(running);
        std::thread::sleep(Duration::from_millis(detached_ms));
        if Instant::now() >= next_sample {
            let t = started.elapsed().as_secs_f64();
            for (name, pid) in watched() {
                let fds = std::fs::read_dir(format!("/proc/{pid}/fd")).map_or(0, |d| d.count() as u64);
                let (Some(rss), Some(threads)) = (status(pid, "VmRSS:"), status(pid, "Threads:")) else { continue };
                if let Some(f) = csv.as_mut() {
                    use std::io::Write;
                    let _ = writeln!(f, "{t:.0},{name},{rss},{fds},{threads}");
                }
                samples.push((t, name, rss, fds, threads));
            }
            next_sample += Duration::from_secs(10);
        }
    }
    let alive = |r: &Running| std::path::Path::new(&format!("/proc/{}", r.id())).exists();
    let (host_alive, bridge_alive) = (alive(&host), alive(&bridge));
    drop(foot);
    drop(bridge);
    drop(host);

    // A least-squares line through each process's samples after the first quarter.
    let fit = |name: &str, value: fn(&(f64, String, u64, u64, u64)) -> f64| {
        let points: Vec<(f64, f64)> = samples.iter().filter(|s| s.1 == name && s.0 >= secs as f64 / 4.0).map(|s| (s.0, value(s))).collect();
        let n = points.len() as f64;
        if n < 3.0 {
            return None;
        }
        let (mx, my) = (points.iter().map(|p| p.0).sum::<f64>() / n, points.iter().map(|p| p.1).sum::<f64>() / n);
        let sxx: f64 = points.iter().map(|p| (p.0 - mx).powi(2)).sum();
        let sxy: f64 = points.iter().map(|p| (p.0 - mx) * (p.1 - my)).sum();
        let span = points.last().unwrap().0 - points[0].0;
        Some((my, sxy / sxx * span))
    };
    println!("soak: {secs} s, {cycles} viewers started, {attached} shown, {typed} typed through");
    let mut names: Vec<&String> = samples.iter().map(|s| &s.1).collect();
    names.sort();
    names.dedup();
    let mut failures = Vec::new();
    for name in names {
        let rss = fit(name, |s| s.2 as f64);
        let fds = fit(name, |s| s.3 as f64);
        let threads = fit(name, |s| s.4 as f64);
        let (Some((mean, grew)), Some((fd_mean, fd_grew)), Some((th_mean, th_grew))) = (rss, fds, threads) else { continue };
        println!(
            "soak: {name:>12}: RSS {:.1} MB, fitted growth {:+.2} MB; fds {fd_mean:.1} ({fd_grew:+.1}); threads {th_mean:.1} ({th_grew:+.1})",
            mean / 1024.0,
            grew / 1024.0
        );
        if name == "host" || name == "bridge" {
            if grew > mean / 20.0 + 2048.0 {
                failures.push(format!("{name}'s memory grew {:.1} MB over the run", grew / 1024.0));
            }
            if fd_grew > 4.0 || th_grew > 2.0 {
                failures.push(format!("{name}'s descriptors or threads grew: {fd_grew:+.1}, {th_grew:+.1}"));
            }
        }
    }
    // PW_SOAK_KEEP=1 keeps the logs.
    if std::env::var_os("PW_SOAK_KEEP").is_none() {
        let _ = std::fs::remove_dir_all(&dir);
    } else {
        println!("soak: logs kept in {}", dir.display());
    }
    assert!(host_alive && bridge_alive, "the host and the bridge lived through it");
    assert!(attached * 10 >= cycles * 9, "most viewers showed the session: {attached} of {cycles}");
    assert!(typed * 10 >= attached * 9, "typing reached the entry while attached: {typed} of {attached}");
    assert!(failures.is_empty(), "{failures:?}");
}
