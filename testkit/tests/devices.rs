//! Device identity end to end (draft 14, Stage 2's security tests): a host
//! that admits only paired devices, the real `hostctl` (paired by the local
//! proof), and viewer devices over QUIC with certificates of their own.
//! Needs hostctl built (`cargo build -p pw-hostctl`); skipped otherwise.
//! Every process gets its own config and runtime directories: nothing here
//! touches the user's.

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};

use pw_libap::{Connection, Event as AppEvent, InputEvent};
use pw_session::{Device, ports::HostStore};
use pw_viewer_sdk::{Effect, Viewer};

const WAIT: Duration = Duration::from_secs(10);

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

fn hostctl() -> Option<PathBuf> {
    ["debug", "release"].iter().map(|p| root().join("target").join(p).join("hostctl")).find(|p| p.exists())
}

/// The devices the host stored, as a file would keep them.
#[derive(Clone, Default)]
struct Kept(Arc<Mutex<Vec<Device>>>);

impl HostStore for Kept {
    fn store_devices(&mut self, devices: &[Device]) {
        *self.0.lock().unwrap() = devices.to_vec();
    }

    fn store_grants(&mut self, _: &[pw_session::Grant]) {}
    fn store_records(&mut self, _: &pw_proto::common::Theme, _: &pw_proto::common::AccessibilitySettings) {}
}

/// A viewer device: its own certificate (in `dir`) and the SDK core.
struct Device_ {
    host: pw_quic::client::HostConnection,
    viewer: Viewer<pw_codec_zstd::Zstd>,
}

async fn attach(addr: SocketAddr, cert: &Path, dir: &Path, code: &str) -> Device_ {
    let device = pw_quic::device::DeviceCert::load_or_create(dir).unwrap();
    let host = pw_quic::client::connect_as(addr, &std::fs::read(cert).unwrap(), &device, pw_fec_rs::ReedSolomon::default).await.unwrap();
    let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
    viewer.set_credentials(Vec::new(), code.into());
    host.outgoing.send(viewer.hello("test device")).unwrap();
    Device_ { host, viewer }
}

impl Device_ {
    /// Handles messages until a picture shows (Ok(true)) or the host closes
    /// the connection (Ok(false)).
    async fn shown(&mut self) -> Result<bool, String> {
        loop {
            let msg = match tokio::time::timeout(WAIT, self.host.incoming.recv()).await {
                Err(_) => return Err("nothing in time".into()),
                Ok(None) => return Ok(false),
                Ok(Some(m)) => m,
            };
            for effect in self.viewer.handle(msg).map_err(|e| e.to_string())? {
                match effect {
                    Effect::Send(m) => {
                        let _ = self.host.outgoing.send(m);
                    }
                    Effect::Present(_) => return Ok(true),
                    _ => {}
                }
            }
        }
    }

    /// Until the host closes the connection.
    async fn closed(&mut self) -> bool {
        tokio::time::timeout(WAIT, async {
            while let Some(msg) = self.host.incoming.recv().await {
                let _ = self.viewer.handle(msg);
            }
        })
        .await
        .is_ok()
    }
}

#[test]
fn only_paired_devices_attach_watchers_cannot_act_and_revoked_ones_are_cut_off() {
    let Some(hostctl) = hostctl() else { return println!("devices: hostctl isn't built (cargo build -p pw-hostctl): skipped") };
    let dir = std::env::temp_dir().join(format!("pwd{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (socket, cert) = (dir.join("host.sock"), dir.join("host.der"));
    // The host, with identity as host/src/main.rs wires it.
    let proof = [0x5a; 32];
    pw_quic::device::write_local_proof(&dir.join("post-wayland").join("local-proof"), &proof).unwrap();
    let kept = Kept::default();
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let store = kept.clone();
    let addr = runtime.block_on(async move {
        let (sink, events) = pw_session_shell::channel();
        let (apps, accept_apps) = pw_ap_socket::bind(&socket, sink.clone()).unwrap();
        let options = pw_quic::server::ServerOptions { new_coder: pw_fec_rs::ReedSolomon::default, sender: Default::default() };
        let viewers = pw_quic::server::listen("127.0.0.1:0".parse().unwrap(), &cert, sink, options).unwrap();
        tokio::spawn(accept_apps);
        tokio::spawn(viewers.accept);
        let identity = pw_session::Identity::new(Vec::new(), [3; 32], proof);
        let session =
            pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory()).with_identity(identity);
        tokio::spawn(pw_session_shell::run_with_store(session, events, apps, viewers.server, store));
        viewers.local_addr
    });
    let (socket, cert) = (dir.join("host.sock"), dir.join("host.der"));
    // An app with a window; it reports any input it gets.
    let (inputs, got_input) = std::sync::mpsc::channel();
    let app_socket = socket.clone();
    std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&app_socket, "org.waymore.DevicesTest").unwrap();
        let window = conn.create_window("Secured", 4, 4).unwrap();
        conn.commit(window, 4, 4, 1.0, &[9; 64], &[], 0).unwrap();
        loop {
            match conn.wait_event(Duration::from_millis(100)) {
                Some(AppEvent::Input { event, .. }) => {
                    let _ = inputs.send(event);
                }
                Some(AppEvent::Disconnected) => return,
                _ => {}
            }
        }
    });
    let ctl = |args: &[&str], home: &Path| {
        let out = Command::new(&hostctl)
            .arg("--connect")
            .arg(addr.to_string())
            .arg("--cert")
            .arg(&cert)
            .args(args)
            .env("XDG_CONFIG_HOME", home)
            .env("XDG_RUNTIME_DIR", home)
            .output()
            .unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    // hostctl on the host's machine pairs itself with the local proof.
    let (ok, _, err) = ctl(&["list"], &dir);
    assert!(ok, "hostctl with the local proof: {err}");
    assert_eq!(kept.0.lock().unwrap().len(), 1, "hostctl's device was paired and stored");
    // hostctl elsewhere (no proof) is refused.
    let elsewhere = dir.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let (ok, _, _) = ctl(&["list"], &elsewhere);
    assert!(!ok, "an unpaired hostctl got in");
    let (ok, code, err) = ctl(&["pair", "--view-only", "--name", "phone"], &dir);
    assert!(ok, "pair: {err}");
    let code = code.trim().to_string();
    runtime.block_on(async {
        // A device without pairing, and one with a wrong code: refused.
        let mut stranger = attach(addr, &cert, &dir.join("stranger"), "").await;
        assert!(!stranger.shown().await.unwrap(), "an unpaired device saw the session");
        let mut guesser = attach(addr, &cert, &dir.join("guesser"), "AAAA-BBBB-CCCC-DDDD").await;
        assert!(!guesser.shown().await.unwrap(), "a wrong code got in");
        // The phone pairs with the code to watch: it sees the window...
        let mut phone = attach(addr, &cert, &dir.join("phone"), &code).await;
        assert!(phone.shown().await.unwrap(), "the paired phone sees the session");
        // ...but its clicks never reach the app.
        let window = phone.viewer.windows().next().map(|w| w.id).unwrap();
        phone.host.outgoing.send(phone.viewer.input(window, InputEvent::PointerButton { button: 0, pressed: true })).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(got_input.try_recv().is_err(), "a watching device's input reached the app");
        // Unpairing it ends its connection now.
        let (_, list, _) = ctl(&["devices"], &dir);
        let phone_id =
            list.lines().find(|l| l.contains("phone")).and_then(|l| l.split_whitespace().next()).expect("the phone listed").to_string();
        let (ok, _, err) = ctl(&["revoke", &phone_id], &dir);
        assert!(ok, "revoke: {err}");
        assert!(phone.closed().await, "the revoked phone's connection ended");
        // And it can't come back with the spent code.
        let mut again = attach(addr, &cert, &dir.join("phone"), &code).await;
        assert!(!again.shown().await.unwrap(), "a revoked device came back");
    });
    let kept = kept.0.lock().unwrap();
    assert_eq!(kept.len(), 1, "only hostctl's device is left: {:?}", kept.iter().map(|d| &d.name).collect::<Vec<_>>());
    drop(kept);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A host process, killed when dropped.
struct Host(std::process::Child);

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The real host, in `dir`'s runtime, state and config directories,
/// listening on loopback; returns it and where viewers reach it.
fn real_host(host: &Path, dir: &Path) -> (Host, SocketAddr) {
    real_host_with(host, dir, &[])
}

/// As [`real_host`], with more arguments.
fn real_host_with(host: &Path, dir: &Path, args: &[&str]) -> (Host, SocketAddr) {
    let listen = dir.join("run/post-wayland/host-listen");
    let _ = std::fs::remove_file(&listen);
    let child = Host(
        Command::new(host)
            .args(["--listen", "127.0.0.1:0", "--prompt", "off"])
            .args(args)
            .envs([("XDG_RUNTIME_DIR", dir.join("run")), ("XDG_STATE_HOME", dir.join("state")), ("XDG_CONFIG_HOME", dir.join("config"))])
            .stdout(std::process::Stdio::null())
            .stderr(std::fs::File::create(dir.join("host.log")).unwrap())
            .spawn()
            .unwrap(),
    );
    let started = std::time::Instant::now();
    loop {
        if let Some(addr) = std::fs::read_to_string(&listen).ok().and_then(|a| a.trim().parse().ok()) {
            return (child, addr);
        }
        if started.elapsed() > WAIT {
            drop(child);
            panic!("the host didn't start: {}", std::fs::read_to_string(dir.join("host.log")).unwrap_or_default());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Connects as the device in `device_dir`, trusting `trust`, with a pairing
/// code (or none): whether the host welcomes it (Err if the handshake fails).
async fn welcomed(addr: SocketAddr, trust: &pw_quic::trust::Trust, device_dir: &Path, code: &str) -> Result<bool, String> {
    let device = pw_quic::device::DeviceCert::load_or_create(device_dir).unwrap();
    let client = pw_quic::client::Client::trusting(trust, Some(&device), pw_fec_rs::ReedSolomon::default).unwrap();
    let mut host = client.connect(addr).await.map_err(|e| e.to_string())?;
    let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
    viewer.set_credentials(Vec::new(), code.into());
    host.outgoing.send(viewer.hello("phone")).unwrap();
    let first = tokio::time::timeout(WAIT, host.incoming.recv()).await.map_err(|_| "no answer")?;
    Ok(matches!(first, Some(pw_proto::vp::HostMessage::Welcome { .. })))
}

#[test]
fn a_restarted_host_keeps_its_key_and_its_paired_devices() {
    let host = ["debug", "release"].iter().map(|p| root().join("target").join(p).join("pw-host")).find(|p| p.exists());
    let (Some(host), Some(hostctl)) = (host, hostctl()) else {
        return println!("devices: pw-host or hostctl isn't built: skipped");
    };
    let dir = std::env::temp_dir().join(format!("pwk{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (first, addr) = real_host(&host, &dir);
    // hostctl, on the host's machine, makes a code and shows the fingerprint.
    let out = Command::new(&hostctl)
        .args(["--connect", &addr.to_string(), "pair", "--name", "phone"])
        .envs([("XDG_RUNTIME_DIR", dir.join("run")), ("XDG_CONFIG_HOME", dir.join("config"))])
        .output()
        .unwrap();
    let (code, said) = (String::from_utf8_lossy(&out.stdout).trim().to_string(), String::from_utf8_lossy(&out.stderr).to_string());
    let fingerprint = said.split_whitespace().skip_while(|w| *w != "--fingerprint").nth(1).unwrap_or_default().to_string();
    println!("devices: hostctl pair said: {said}");
    let fingerprint = pw_quic::trust::parse_fingerprint(&fingerprint).expect("hostctl pair shows the fingerprint");
    let cert = std::fs::read(dir.join("run/post-wayland/host-cert.der")).unwrap();
    assert_eq!(fingerprint, pw_quic::device::key_of(&cert), "the fingerprint is the host certificate's");
    let trust = pw_quic::trust::Trust::Fingerprint(fingerprint);
    let phone = dir.join("phone");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let outcome = runtime.block_on(async {
        // Another machine, with only the fingerprint and the code.
        if !welcomed(addr, &trust, &phone, &code).await? {
            return Err("the phone wasn't paired by fingerprint and code".to_string());
        }
        // A host with another key isn't trusted.
        let wrong = pw_quic::trust::Trust::Fingerprint([7; 32]);
        if welcomed(addr, &wrong, &dir.join("other"), "").await.is_ok() {
            return Err("a device trusted a host by the wrong fingerprint".into());
        }
        Ok(())
    });
    drop(first);
    if let Err(e) = outcome {
        panic!("{e}\n{}", std::fs::read_to_string(dir.join("host.log")).unwrap_or_default());
    }
    // The host restarts: same key, the phone still paired, no code needed.
    let (second, addr) = real_host(&host, &dir);
    let again = std::fs::read(dir.join("run/post-wayland/host-cert.der")).unwrap();
    let outcome = runtime.block_on(welcomed(addr, &trust, &phone, ""));
    drop(second);
    assert_eq!(cert, again, "the host's certificate changed across a restart");
    assert_eq!(outcome, Ok(true), "the paired phone wasn't welcomed after the restart");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn grants_given_at_setup_are_kept_like_any_other() {
    let host = ["debug", "release"].iter().map(|p| root().join("target").join(p).join("pw-host")).find(|p| p.exists());
    let (Some(host), Some(hostctl)) = (host, hostctl()) else {
        return println!("devices: pw-host or hostctl isn't built: skipped");
    };
    let dir = std::env::temp_dir().join(format!("pwgr{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let list = |addr: SocketAddr| {
        let out = Command::new(&hostctl)
            .args(["--connect", &addr.to_string(), "permissions"])
            .envs([("XDG_RUNTIME_DIR", dir.join("run")), ("XDG_CONFIG_HOME", dir.join("config"))])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    // A screen reader granted at setup, no prompt needed (decision 19).
    let (first, addr) = real_host_with(&host, &dir, &["--grant", "org.gnome.Orca=assistive-technology"]);
    let granted = list(addr);
    drop(first);
    // Kept across a restart without the flag.
    let (second, addr) = real_host(&host, &dir);
    let kept = list(addr);
    drop(second);
    let _ = std::fs::remove_dir_all(&dir);
    println!("devices: granted at setup:\n{granted}");
    assert!(granted.contains("org.gnome.Orca") && granted.contains("assistive-technology"), "{granted}");
    assert!(kept.contains("org.gnome.Orca"), "not kept: {kept}");
}

/// Local VP (Stage 3): the real host also listens on a Unix socket for
/// viewers on its machine. One of the host's user, with the local proof,
/// attaches without QUIC or TLS, sees the window and drives it; without the
/// proof it's refused like any unpaired device.
#[test]
fn a_viewer_on_the_hosts_machine_attaches_over_the_local_socket() {
    let Some(host) = ["debug", "release"].iter().map(|p| root().join("target").join(p).join("pw-host")).find(|p| p.exists()) else {
        return println!("devices: pw-host isn't built: skipped");
    };
    let dir = std::env::temp_dir().join(format!("pwl{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (child, _) = real_host(&host, &dir);
    let run = dir.join("run/post-wayland");
    let (inputs, got_input) = std::sync::mpsc::channel();
    let app_socket = run.join("host.sock");
    std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&app_socket, "org.waymore.LocalTest").unwrap();
        let window = conn.create_window("Local", 4, 4).unwrap();
        // Its picture is a whole buffer (AP draft 38), which local viewers are passed as it is.
        let buffer = pw_libap::SharedBuffer::new(64).unwrap();
        buffer.write_at(0, &[9; 64]).unwrap();
        let id = conn.add_buffer(buffer.fd()).unwrap();
        let whole = pw_libap::Source::Shared { buffer: id, offset: 0, stride: 16 };
        conn.commit_buffer(window, 4, 4, 1.0, whole, &[], 0).unwrap();
        loop {
            match conn.wait_event(Duration::from_millis(100)) {
                Some(AppEvent::Input { event, .. }) => {
                    let _ = inputs.send(event);
                }
                Some(AppEvent::Disconnected) => return,
                _ => {}
            }
        }
    });
    let proof = pw_quic::device::read_local_proof(&run.join("local-proof"));
    assert_eq!(proof.len(), 32, "the host wrote its local proof");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let outcome: Result<(), String> = runtime.block_on(async {
        // Handles messages until a picture shows (true) or the host closes (false).
        async fn shown(host: &mut pw_vp_local::LocalConnection, viewer: &mut Viewer<pw_codec_zstd::Zstd>) -> Result<bool, String> {
            loop {
                let msg = match tokio::time::timeout(WAIT, host.incoming.recv()).await {
                    Err(_) => return Err("nothing in time".into()),
                    Ok(None) => return Ok(false),
                    Ok(Some(m)) => m,
                };
                // A viewer that takes apps' buffers is passed them (draft 38): nothing copied or encoded.
                if let pw_proto::vp::HostMessage::Frame(f) = &msg
                    && matches!(viewer.hello(""), pw_proto::vp::ViewerMessage::Hello { passed_buffers: Some(_), .. })
                    && !matches!(f.update, pw_proto::vp::Update::Passed { .. })
                {
                    return Err(format!("a viewer taking apps' buffers got {:?}", f.update));
                }
                for effect in viewer.handle(msg).map_err(|e| e.to_string())? {
                    match effect {
                        Effect::Send(m) => {
                            let _ = host.outgoing.send(m);
                        }
                        Effect::Present(_) => return Ok(true),
                        _ => {}
                    }
                }
            }
        }
        let socket = run.join("viewer.sock");
        // Without the proof: the user's own, but not shown the session.
        let mut host = pw_vp_local::connect(&socket).await.map_err(|e| e.to_string())?;
        let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
        host.outgoing.send(viewer.hello("no proof")).unwrap();
        if shown(&mut host, &mut viewer).await? {
            return Err("a local viewer without the proof saw the session".into());
        }
        // With it: shown, and its click reaches the app.
        let mut host = pw_vp_local::connect(&socket).await.map_err(|e| e.to_string())?;
        let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
        viewer.set_credentials(proof, String::new());
        // Taking apps' buffers: the app's 9s, from its own buffer.
        viewer.set_shared_slots(Some(Box::new(host.shared.clone())));
        host.outgoing.send(viewer.hello("local")).unwrap();
        if !shown(&mut host, &mut viewer).await? {
            return Err("the local viewer with the proof was refused".into());
        }
        let picture = viewer.windows().next().and_then(|w| w.picture.clone()).ok_or("no picture")?;
        if picture.pixels[..] != [9; 64] {
            return Err(format!("the passed picture is {:?}", &picture.pixels[..]));
        }
        let window = viewer.windows().next().map(|w| w.id).ok_or("no window")?;
        host.outgoing.send(viewer.input(window, InputEvent::PointerButton { button: 0, pressed: true })).unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        match got_input.try_recv() {
            Ok(InputEvent::PointerButton { pressed: true, .. }) => {}
            other => return Err(format!("the click didn't reach the app: {other:?}")),
        }
        // The host's counters (draft 38): the picture went from the app's
        // buffer to the viewer without the host copying it
        // (docs/design/zero-copy.md).
        use pw_proto::vp::{ControlRequest, GetStats, HostMessage, ViewerMessage, control_reply, control_request};
        let ask = ControlRequest { id: 41, command: Some(control_request::Command::GetStats(GetStats {})) };
        host.outgoing.send(ViewerMessage::Control(ask)).unwrap();
        loop {
            match tokio::time::timeout(WAIT, host.incoming.recv()).await {
                Ok(Some(HostMessage::ControlReply(r))) if r.id == 41 => match r.result {
                    Some(control_reply::Result::Stats(stats)) => {
                        println!("devices: the local path copied {stats:?}");
                        let copies = (stats.copied_into_windows, stats.copied_into_slots);
                        break if copies == (0, 0) { Ok(()) } else { Err(format!("copied {copies:?}, not (0, 0)")) };
                    }
                    other => break Err(format!("stats: {other:?}")),
                },
                Ok(Some(_)) => {}
                _ => break Err("no stats in time".into()),
            }
        }
    });
    drop(child);
    if let Err(e) = outcome {
        panic!("{e}\n{}", std::fs::read_to_string(dir.join("host.log")).unwrap_or_default());
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A local viewer attached to the real host at `run`, taking apps' buffers.
async fn local_viewer(run: &Path) -> Result<(pw_vp_local::LocalConnection, Viewer<pw_codec_zstd::Zstd>), String> {
    let proof = pw_quic::device::read_local_proof(&run.join("local-proof"));
    let host = pw_vp_local::connect(&run.join("viewer.sock")).await.map_err(|e| e.to_string())?;
    let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
    viewer.set_credentials(proof, String::new());
    viewer.set_shared_slots(Some(Box::new(host.shared.clone())));
    host.outgoing.send(viewer.hello("local")).unwrap();
    Ok((host, viewer))
}

/// Handles the host's messages until at least `frames` frames have come and
/// none for `settle`: how many came. Each must be passed (draft 38).
async fn passed_frames(
    host: &mut pw_vp_local::LocalConnection,
    viewer: &mut Viewer<pw_codec_zstd::Zstd>,
    frames: usize,
    settle: Duration,
) -> Result<usize, String> {
    let (started, mut changed, mut passed) = (std::time::Instant::now(), std::time::Instant::now(), 0);
    while passed < frames || changed.elapsed() < settle {
        if started.elapsed() > Duration::from_secs(30) {
            return Err(format!("{passed} passed frames in time"));
        }
        let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(50), host.incoming.recv()).await else { continue };
        if let pw_proto::vp::HostMessage::Frame(f) = &msg {
            if !matches!(f.update, pw_proto::vp::Update::Passed { .. }) {
                return Err(format!("frame {} wasn't passed: {:?}", f.seq, f.update));
            }
            passed += 1;
            changed = std::time::Instant::now();
        }
        for effect in viewer.handle(msg).map_err(|e| e.to_string())? {
            if let Effect::Send(m) = effect {
                let _ = host.outgoing.send(m);
            }
        }
    }
    Ok(passed)
}

/// A local viewer that imports GPU buffers in `formats` (draft 38).
async fn local_viewer_importing(
    run: &Path,
    formats: Vec<pw_proto::ap::GpuFormat>,
) -> Result<(pw_vp_local::LocalConnection, Viewer<pw_codec_zstd::Zstd>), String> {
    let proof = pw_quic::device::read_local_proof(&run.join("local-proof"));
    let mut host = pw_vp_local::connect(&run.join("viewer.sock")).await.map_err(|e| e.to_string())?;
    host.shared.import_gpu(formats);
    let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
    viewer.set_credentials(proof, String::new());
    viewer.set_shared_slots(Some(Box::new(host.shared.clone())));
    host.outgoing.send(viewer.hello("compositor")).unwrap();
    Ok((host, viewer))
}

/// A presenter of passed GPU buffers, as a compositor is: the buffers it
/// was given (as the app shared them, with their descriptors), by window
/// and slot (Bound: PASSED_SLOTS a window, as the SDK says).
type Imported = std::collections::BTreeMap<(u64, u32), pw_ap_socket::Held>;

/// Handles the host's messages as a compositor would, until at least
/// `frames` frames have come and none for `settle`: how many came. Each
/// must be in a passed GPU buffer, which it takes and shows (draft 38).
async fn gpu_frames(
    host: &mut pw_vp_local::LocalConnection,
    viewer: &mut Viewer<pw_codec_zstd::Zstd>,
    imported: &mut Imported,
    frames: usize,
    settle: Duration,
) -> Result<usize, String> {
    let (started, mut changed, mut passed) = (std::time::Instant::now(), std::time::Instant::now(), 0);
    while passed < frames || changed.elapsed() < settle {
        if started.elapsed() > Duration::from_secs(30) {
            return Err(format!("{passed} frames in GPU buffers in time"));
        }
        let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(50), host.incoming.recv()).await else { continue };
        if let pw_proto::vp::HostMessage::Frame(f) = &msg {
            if !matches!(f.update, pw_proto::vp::Update::Passed { at: pw_proto::vp::PassedAt::Gpu { .. }, .. }) {
                return Err(format!("frame {} wasn't in a GPU buffer: {:?}", f.seq, f.update));
            }
            passed += 1;
            changed = std::time::Instant::now();
        }
        for effect in viewer.handle(msg).map_err(|e| e.to_string())? {
            match effect {
                Effect::Send(m) => {
                    let _ = host.outgoing.send(m);
                }
                Effect::GpuBuffer { window, slot } => {
                    let desc = viewer.window(window).and_then(|w| w.gpu_buffers[slot as usize].clone()).ok_or("no description")?;
                    let fds = host.gpu.take(window, slot).ok_or("no descriptors")?;
                    imported.insert((window, slot), pw_ap_socket::Held { desc, fds, imported: None });
                }
                Effect::GpuBufferGone { window, slot } => {
                    imported.remove(&(window, slot));
                }
                // Shown at once: the buffer before it is the app's again.
                Effect::Present(window) => {
                    let seq = viewer.window(window).and_then(|w| w.picture.as_ref()).map_or(0, |p| p.seq);
                    if let Some(m) = viewer.shown(window, seq) {
                        let _ = host.outgoing.send(m);
                    }
                }
                _ => {}
            }
        }
    }
    Ok(passed)
}

/// The host's copy counters (draft 38): into windows, into slots.
async fn host_copies(host: &mut pw_vp_local::LocalConnection) -> Result<(u64, u64), String> {
    use pw_proto::vp::{ControlRequest, GetStats, HostMessage, ViewerMessage, control_reply, control_request};
    let ask = ControlRequest { id: 42, command: Some(control_request::Command::GetStats(GetStats {})) };
    host.outgoing.send(ViewerMessage::Control(ask)).unwrap();
    loop {
        match tokio::time::timeout(WAIT, host.incoming.recv()).await {
            Ok(Some(HostMessage::ControlReply(r))) if r.id == 42 => {
                return match r.result {
                    Some(control_reply::Result::Stats(stats)) => Ok((stats.copied_into_windows, stats.copied_into_slots)),
                    other => Err(format!("stats: {other:?}")),
                };
            }
            Ok(Some(_)) => {}
            _ => return Err("no stats in time".into()),
        }
    }
}

/// Zero copy through the bridge (AP and VP draft 38): foot, a Wayland app,
/// draws into its own wl_shm buffers; the bridge commits them whole, and the
/// real host passes them to a local viewer without copying a byte, frame
/// after frame as it prints.
#[test]
fn a_bridged_apps_buffers_reach_a_local_viewer_uncopied() {
    let built = |name: &str| ["debug", "release"].iter().map(|p| root().join("target").join(p).join(name)).find(|p| p.exists());
    let (Some(host), Some(bridge)) = (built("pw-host"), built("pw-bridge-wayland")) else {
        return println!("devices: pw-host or pw-bridge-wayland isn't built: skipped");
    };
    if !Command::new("sh").args(["-c", "command -v foot"]).output().is_ok_and(|o| o.status.success()) {
        return println!("devices: foot isn't installed: skipped");
    }
    let dir = std::env::temp_dir().join(format!("pwb{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (child, _) = real_host(&host, &dir);
    let run = dir.join("run/post-wayland");
    let Some(bus) = pw_testkit::bus::PrivateBus::start(&dir) else {
        return println!("devices: no dbus-daemon: skipped");
    };
    let mut cmd = Command::new(&bridge);
    bus.apply(&mut cmd);
    cmd.env("XDG_RUNTIME_DIR", dir.join("run"))
        .arg("--socket")
        .arg(run.join("host.sock"))
        .args(["--x11", "off", "--", "foot", "sh", "-c", "for i in $(seq 40); do echo line $i; sleep 0.03; done; sleep 60"])
        .stdout(std::process::Stdio::null())
        .stderr(std::fs::File::create(dir.join("bridge.log")).unwrap());
    let bridged = pw_testkit::process::Running::spawn(cmd).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let outcome: Result<(), String> = runtime.block_on(async {
        let (mut host, mut viewer) = local_viewer(&run).await?;
        // Until the window has shown 40 lines' worth of frames and settled.
        let passed = passed_frames(&mut host, &mut viewer, 10, Duration::from_millis(1500)).await?;
        let picture = viewer.windows().next().and_then(|w| w.picture.clone()).ok_or("no picture")?;
        if picture.pixels.chunks(4).all(|p| p == &picture.pixels[..4]) {
            return Err("the picture is blank".into());
        }
        let copies = host_copies(&mut host).await?;
        println!("devices: foot through the bridge, {passed} passed frames, copied {copies:?}");
        if copies == (0, 0) { Ok(()) } else { Err(format!("copied {copies:?}, not (0, 0)")) }
    });
    drop(bridged);
    drop(child);
    if let Err(e) = outcome {
        let log = |f: &str| std::fs::read_to_string(dir.join(f)).unwrap_or_default();
        panic!("{e}\nhost:\n{}\nbridge:\n{}", log("host.log"), log("bridge.log"));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Zero copy from SDL's software framebuffer (draft 38): the waymore driver
/// copies each update into a picture of memory shared with the host and
/// commits it whole, so the host passes it to local viewers uncopied. (SDL
/// uses the driver's framebuffer without a GPU, or with acceleration off as
/// here; else it draws window surfaces with its GLES renderer, the GPU path.) A
/// viewer attaching later reads the latest picture whole from the app's
/// buffer: so every picture must hold what changed since it was last
/// written, not just the update it was written for.
#[test]
fn an_sdl_apps_framebuffer_reaches_local_viewers_uncopied() {
    let app = root().join("target/sdl/checkers");
    let Some(host) = ["debug", "release"].iter().map(|p| root().join("target").join(p).join("pw-host")).find(|p| p.exists()) else {
        return println!("devices: pw-host isn't built: skipped");
    };
    if !app.exists() {
        return println!("devices: SDL with the waymore driver isn't built (backends/sdl/build.sh): skipped");
    }
    let dir = std::env::temp_dir().join(format!("pws{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (child, _) = real_host(&host, &dir);
    let run = dir.join("run/post-wayland");
    let mut cmd = Command::new(&app);
    cmd.env("SDL_VIDEO_DRIVER", "waymore")
        .env("SDL_FRAMEBUFFER_ACCELERATION", "0")
        .env("POST_WAYLAND_SOCKET", run.join("host.sock"))
        .env("XDG_RUNTIME_DIR", dir.join("run"))
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DISPLAY")
        .stdin(std::process::Stdio::null())
        .stdout(std::fs::File::create(dir.join("app.out")).unwrap())
        .stderr(std::fs::File::create(dir.join("app.log")).unwrap());
    let sdl = pw_testkit::process::Running::spawn(cmd).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let outcome: Result<(), String> = runtime.block_on(async {
        let (mut host, mut viewer) = local_viewer(&run).await?;
        passed_frames(&mut host, &mut viewer, 1, Duration::from_millis(500)).await?;
        let window = viewer.windows().next().map(|w| w.id).ok_or("no window")?;
        // Clicks paint 16 px squares, each updating only its square, each
        // from the next picture in turn.
        let red = |viewer: &Viewer<pw_codec_zstd::Zstd>, x: usize, y: usize| {
            viewer.window(window).and_then(|w| w.picture.clone()).is_some_and(|p| {
                let at = (y * p.width as usize + x) * 4;
                p.pixels[at..at + 3] == [0x00, 0x00, 0xff]
            })
        };
        let squares = [(8.0, 8.0), (40.0, 8.0), (72.0, 8.0), (104.0, 8.0), (8.0, 40.0)];
        for &(x, y) in &squares {
            host.outgoing.send(viewer.input(window, InputEvent::PointerMotion { x, y })).unwrap();
            host.outgoing.send(viewer.input(window, InputEvent::PointerButton { button: 0, pressed: true })).unwrap();
            host.outgoing.send(viewer.input(window, InputEvent::PointerButton { button: 0, pressed: false })).unwrap();
            passed_frames(&mut host, &mut viewer, 1, Duration::from_millis(300)).await?;
            if !red(&viewer, x as usize, y as usize) {
                return Err(format!("no square at ({x}, {y})"));
            }
        }
        // A viewer attaching now is passed the latest picture, every row of it.
        let (mut late_host, mut late) = local_viewer(&run).await?;
        passed_frames(&mut late_host, &mut late, 1, Duration::from_millis(500)).await?;
        let mine = viewer.window(window).and_then(|w| w.picture.clone()).ok_or("no picture")?;
        let theirs = late.windows().next().and_then(|w| w.picture.clone()).ok_or("no picture for the late viewer")?;
        if theirs.pixels[..] != mine.pixels[..] {
            return Err("the latest picture in the app's buffer isn't what the first viewer shows".into());
        }
        // Resized: SDL makes a new framebuffer, the driver pictures of the new
        // size; the old ones are let go only once the host holds a new one.
        // (The viewer attached last drives, so sizes windows.)
        late_host.outgoing.send(late.resize(window, 192, 160)).unwrap();
        let resized = |v: &Viewer<pw_codec_zstd::Zstd>| {
            v.window(window).and_then(|w| w.picture.clone()).is_some_and(|p| (p.width, p.height) == (192, 160))
        };
        let started = std::time::Instant::now();
        while !resized(&viewer) || !resized(&late) {
            if started.elapsed() > WAIT {
                return Err("not resized".into());
            }
            passed_frames(&mut host, &mut viewer, 0, Duration::from_millis(50)).await?;
            passed_frames(&mut late_host, &mut late, 0, Duration::from_millis(50)).await?;
        }
        let copies = host_copies(&mut host).await?;
        println!("devices: SDL's framebuffer, copied {copies:?}");
        if copies == (0, 0) { Ok(()) } else { Err(format!("copied {copies:?}, not (0, 0)")) }
    });
    drop(sdl);
    drop(child);
    if let Err(e) = outcome {
        let log = |f: &str| std::fs::read_to_string(dir.join(f)).unwrap_or_default();
        panic!("{e}\nhost:\n{}\napp:\n{}{}", log("host.log"), log("app.out"), log("app.log"));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Stage 3's performance gate (VP draft 38; docs/design/zero-copy.md): on
/// the local path, no CPU copy of frame data. SDL's checkers, drawn with its
/// GLES renderer through the waymore driver, swap GBM buffers the host
/// passes to a local viewer that imports them, as a compositor does; the
/// viewer reads them back on the GPU only to check them. Clicks paint
/// squares, and the host's copy counters stay at 0.
#[test]
fn an_sdl_apps_gpu_pictures_reach_a_compositor_uncopied() {
    let app = root().join("target/sdl/checkers");
    let Some(host) = ["debug", "release"].iter().map(|p| root().join("target").join(p).join("pw-host")).find(|p| p.exists()) else {
        return println!("devices: pw-host isn't built: skipped");
    };
    if !app.exists() {
        return println!("devices: SDL with the waymore driver isn't built (backends/sdl/build.sh): skipped");
    }
    // SDL's GL makes GBM buffers on a render node; without one (Mesa's
    // software EGL alone, as in a container) its swaps are memory.
    if pw_ap_socket::render_node().is_none() {
        return println!("devices: no render node for SDL's GBM buffers: skipped");
    }
    let mut gpu = match pw_ap_socket::Gpu::new() {
        Ok(gpu) => gpu,
        Err(e) => return println!("devices: no GPU to import with ({e}): skipped"),
    };
    let dir = std::env::temp_dir().join(format!("pwg{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (child, _) = real_host(&host, &dir);
    let run = dir.join("run/post-wayland");
    let mut cmd = Command::new(&app);
    cmd.env("SDL_VIDEO_DRIVER", "waymore")
        .env("POST_WAYLAND_SOCKET", run.join("host.sock"))
        .env("XDG_RUNTIME_DIR", dir.join("run"))
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DISPLAY")
        .stdin(std::process::Stdio::null())
        .stdout(std::fs::File::create(dir.join("app.out")).unwrap())
        .stderr(std::fs::File::create(dir.join("app.log")).unwrap());
    let sdl = pw_testkit::process::Running::spawn(cmd).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let outcome: Result<(), String> = runtime.block_on(async {
        let (mut host, mut viewer) = local_viewer_importing(&run, gpu.formats().to_vec()).await?;
        let mut imported = Imported::new();
        gpu_frames(&mut host, &mut viewer, &mut imported, 1, Duration::from_millis(500)).await?;
        let window = viewer.windows().next().map(|w| w.id).ok_or("no window")?;
        // A pixel of the picture, read back from the buffer it's in.
        let mut pixel = |viewer: &Viewer<pw_codec_zstd::Zstd>, imported: &mut Imported, x: u32, y: u32| -> Result<[u8; 4], String> {
            let p = viewer.window(window).and_then(|w| w.picture.clone()).ok_or("no picture")?;
            let at = p.gpu.ok_or("not in a GPU buffer")?;
            let held = imported.get_mut(&(window, at.slot)).ok_or("its buffer wasn't passed")?;
            let mut px = [0u8; 4];
            gpu.read(held, [at.x + x, at.y + y, 1, 1], &mut px)?;
            Ok(px)
        };
        let squares = [(8.0, 8.0), (40.0, 8.0), (72.0, 8.0), (104.0, 8.0), (8.0, 40.0), (40.0, 40.0), (72.0, 40.0), (104.0, 40.0)];
        for &(x, y) in &squares {
            host.outgoing.send(viewer.input(window, InputEvent::PointerMotion { x, y })).unwrap();
            host.outgoing.send(viewer.input(window, InputEvent::PointerButton { button: 0, pressed: true })).unwrap();
            host.outgoing.send(viewer.input(window, InputEvent::PointerButton { button: 0, pressed: false })).unwrap();
            gpu_frames(&mut host, &mut viewer, &mut imported, 1, Duration::from_millis(300)).await?;
            let px = pixel(&viewer, &mut imported, x as u32, y as u32)?;
            if px[..3] != [0x00, 0x00, 0xff] {
                return Err(format!("no square at ({x}, {y}): {px:?}"));
            }
        }
        // Every square still there, in the latest picture.
        for &(x, y) in &squares {
            let px = pixel(&viewer, &mut imported, x as u32, y as u32)?;
            if px[..3] != [0x00, 0x00, 0xff] {
                return Err(format!("the square at ({x}, {y}) went: {px:?}"));
            }
        }
        let copies = host_copies(&mut host).await?;
        println!("devices: SDL's GPU pictures, {} buffers passed, copied {copies:?}", imported.len());
        if copies == (0, 0) { Ok(()) } else { Err(format!("copied {copies:?}, not (0, 0)")) }
    });
    drop(sdl);
    drop(child);
    if let Err(e) = outcome {
        let log = |f: &str| std::fs::read_to_string(dir.join(f)).unwrap_or_default();
        panic!("{e}\nhost:\n{}\napp:\n{}{}", log("host.log"), log("app.out"), log("app.log"));
    }
    let _ = std::fs::remove_dir_all(&dir);
}
