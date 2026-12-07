//! hostctl end to end: a host (wired as host/src/main.rs), an app through
//! libap, and the real `hostctl` binary as a control-only client. Needs it
//! built (`cargo build -p pw-hostctl`); skipped otherwise.

use std::{
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

fn hostctl() -> Option<PathBuf> {
    ["debug", "release"].iter().map(|p| root().join("target").join(p).join("hostctl")).find(|p| p.exists())
}

#[test]
fn hostctl_lists_screenshots_and_resizes_windows() {
    let Some(hostctl) = hostctl() else { return println!("hostctl: not built (cargo build -p pw-hostctl): skipped") };
    let dir = std::env::temp_dir().join(format!("pwh{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (socket, cert) = (dir.join("host.sock"), dir.join("host.der"));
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
    // An app with one 4x2 window: red on the left, blue on the right.
    let mut app = pw_libap::Connection::connect_to(&socket, "org.waymore.HostctlTest").unwrap();
    let window = app.create_window("Controlled", 4, 2).unwrap();
    let mut pixels = Vec::new();
    for _ in 0..2 {
        pixels.extend_from_slice(&[0, 0, 255, 0, 0, 0, 255, 0, 255, 0, 0, 0, 255, 0, 0, 0]);
    }
    app.commit(window, 4, 2, 1.0, &pixels, &[], 0).unwrap();
    let run = |args: &[&str]| {
        let out = Command::new(&hostctl)
            .arg("--connect")
            .arg(addr.to_string())
            .arg("--cert")
            .arg(&cert)
            .args(args)
            .env("XDG_CONFIG_HOME", &dir)
            .env("XDG_RUNTIME_DIR", &dir)
            .output()
            .unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    // The commit reaches the host asynchronously: list until the window shows.
    let started = Instant::now();
    let listed = loop {
        let (ok, out, err) = run(&["list"]);
        assert!(ok, "hostctl list failed: {err}");
        if out.contains("Controlled") || started.elapsed() > Duration::from_secs(5) {
            break out;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(listed.contains("org.waymore.HostctlTest") && listed.contains("4x2"), "list: {listed}");
    let id = listed.split_whitespace().next().unwrap().to_string();
    let (ok, out, err) = run(&["pick", &id, "3", "1"]);
    assert!(ok && out.trim() == "0000ffff", "pick: {out} {err}");
    let shot = dir.join("shot.png");
    let (ok, _, err) = run(&["screenshot", &id, shot.to_str().unwrap()]);
    assert!(ok, "screenshot: {err}");
    let decoder = png::Decoder::new(std::fs::File::open(&shot).unwrap());
    let mut reader = decoder.read_info().unwrap();
    let mut rgba = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut rgba).unwrap();
    assert_eq!((info.width, info.height), (4, 2));
    assert_eq!(&rgba[..4], &[255, 0, 0, 255], "red at the top left");
    let (ok, _, err) = run(&["resize", &id, "640", "480"]);
    assert!(ok, "resize: {err}");
    let started = Instant::now();
    let mut configured = false;
    while !configured && started.elapsed() < Duration::from_secs(5) {
        configured = matches!(app.wait_event(Duration::from_millis(100)), Some(pw_libap::Event::Configure { width: 640, height: 480, .. }));
    }
    assert!(configured, "the app wasn't asked for 640x480");
    // The capability broker: the app asks, hostctl sees it waiting and grants it.
    app.request_capability(pw_libap::Capability::ScreenCapture, "record a tutorial").unwrap();
    let started = Instant::now();
    let waiting = loop {
        let (ok, out, err) = run(&["permissions"]);
        assert!(ok, "permissions: {err}");
        if out.contains("record a tutorial") || started.elapsed() > Duration::from_secs(5) {
            break out;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(waiting.contains("org.waymore.HostctlTest") && waiting.contains("screen-capture"), "pending: {waiting}");
    let (ok, _, err) = run(&["grant", "org.waymore.HostctlTest", "screen-capture"]);
    assert!(ok, "grant: {err}");
    let started = Instant::now();
    let mut granted = false;
    while !granted && started.elapsed() < Duration::from_secs(5) {
        granted = matches!(
            app.wait_event(Duration::from_millis(100)),
            Some(pw_libap::Event::CapabilityResult { capability: pw_libap::Capability::ScreenCapture, granted: true })
        );
    }
    assert!(granted, "the grant didn't reach the app");
    let (ok, _, err) = run(&["grant", "org.waymore.HostctlTest", "root"]);
    assert!(!ok && err.contains("capability"), "an unknown capability: {err}");
    let (ok, _, err) = run(&["close", "999"]);
    assert!(!ok && err.contains("no such window"), "a window that isn't there: {err}");
    // The theme (draft 28), as a desktop's theme switcher sets it: the app
    // is told, and it reads back as set.
    let (ok, _, err) =
        run(&["theme", "set", "color-scheme=dark", "accent=#7aa2f7", "interface-font=Inter 11", "org.omarchy.theme.gaps=10"]);
    assert!(ok, "theme set: {err}");
    let started = Instant::now();
    let mut told = None;
    while told.is_none() && started.elapsed() < Duration::from_secs(5) {
        if let Some(pw_libap::Event::Theme(t)) = app.wait_event(Duration::from_millis(100))
            && t.color_scheme() == pw_proto::common::ColorScheme::Dark
        {
            told = Some(t);
        }
    }
    let told = told.expect("the app wasn't told the new theme");
    assert_eq!(told.colors.as_ref().map(|c| c.accent), Some(0x7aa2f7ff));
    assert_eq!(told.settings.len(), 1, "{told:?}");
    let (ok, _, err) = run(&["theme", "unset", "org.omarchy.theme.gaps"]);
    assert!(ok, "theme unset: {err}");
    let (ok, out, err) = run(&["theme"]);
    assert!(ok, "theme: {err}");
    assert_eq!(out.lines().collect::<Vec<_>>(), ["color-scheme=dark", "accent=#7aa2f7ff", "interface-font=Inter 11"], "{out}");
    let (ok, _, err) = run(&["theme", "set", "color-scheme=purple"]);
    assert!(!ok && err.contains("colour scheme"), "nonsense: {err}");
    let _ = std::fs::remove_dir_all(&dir);
}
