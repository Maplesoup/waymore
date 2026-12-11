//! `hostrun --ssh` end to end: a stand-in `ssh` runs the other machine's
//! half here (its own runtime and state directories), the real hostrun
//! starts a host listening where SSH arrived (loopback here), a bridge and
//! a GTK app there, and brings back the host's address, certificate and
//! local proof; hostrun checks QUIC gets there (`pw-viewer --check`); a
//! device with a certificate of its own then attaches with them, paired by
//! the proof (no pairing step), and sees the app. Needs hostrun, pw-host,
//! pw-viewer and the bridge built, and GTK 4's Python bindings; skipped
//! otherwise.

use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use pw_viewer_sdk::{Effect, Viewer};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

fn binary(name: &str) -> Option<PathBuf> {
    let p = root().join("target").join("debug").join(name);
    p.exists().then_some(p)
}

/// Kills the processes the other machine's half started (it names them on stderr).
fn stop_started(stderr: &str) {
    for pid in stderr.lines().filter_map(|l| l.split("(pid ").nth(1)).filter_map(|r| r.trim_end_matches(')').parse::<i32>().ok()) {
        if let Some(pid) = rustix::process::Pid::from_raw(pid) {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
        }
    }
}

/// A stand-in ssh: drops the target and runs the command "there", with
/// `SSH_CONNECTION` as sshd sets it.
fn stand_in_ssh(dir: &Path, there: &Path, connection: &str) -> PathBuf {
    let ssh = dir.join("ssh");
    std::fs::write(
        &ssh,
        format!(
            "#!/bin/sh\nshift\n[ \"$1\" = \"--\" ] && shift\nexec env SSH_CONNECTION='{connection}' XDG_RUNTIME_DIR={0} XDG_STATE_HOME={0} XDG_CONFIG_HOME={0} \"$@\"\n",
            there.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    ssh
}

/// SSH reaching the other machine on a public address: hostrun there refuses
/// before starting anything, saying how to go on.
#[test]
fn hostrun_over_ssh_refuses_a_public_address() {
    let Some(hostrun) = binary("hostrun") else {
        return println!("remote: hostrun isn't built: skipped");
    };
    let dir = std::env::temp_dir().join(format!("pwr{}-public", std::process::id()));
    let (there, here) = (dir.join("there"), dir.join("here"));
    for d in [&there, &here] {
        std::fs::create_dir_all(d).unwrap();
    }
    let ssh = stand_in_ssh(&dir, &there, "203.0.113.5 50000 198.51.100.7 22");
    let out = Command::new(&hostrun)
        .args(["--ssh", "me@198.51.100.7", "--ssh-program"])
        .arg(&ssh)
        .arg("--remote-hostrun")
        .arg(&hostrun)
        .args(["--print-endpoint", "--", "true"])
        .env("XDG_RUNTIME_DIR", &here)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let started = stderr.contains("hostrun: started") || there.join("post-wayland").join("pw-host.log").exists();
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(!out.status.success(), "refused");
    assert!(stderr.contains("198.51.100.7, a public address") && stderr.contains("--allow-public"), "says why and how: {stderr}");
    assert!(!started, "started nothing there");
}

/// SSH gets there but QUIC doesn't: the other machine names a host where
/// nothing listens, and hostrun's check says so instead of starting a
/// viewer that would wait in vain.
#[test]
fn hostrun_over_ssh_says_when_quic_cant_get_there() {
    let (Some(hostrun), Some(_)) = (binary("hostrun"), binary("pw-viewer")) else {
        return println!("remote: hostrun or pw-viewer isn't built: skipped");
    };
    let dir = std::env::temp_dir().join(format!("pwr{}-unreached", std::process::id()));
    let here = dir.join("here");
    std::fs::create_dir_all(&here).unwrap();
    let closed = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let key = pw_quic::trust::HostKey::ephemeral().unwrap();
    let hex = |b: &[u8]| b.iter().map(|b| format!("{b:02x}")).collect::<String>();
    // The stand-in ssh: the other machine's half, as if its host were at `closed`.
    let ssh = dir.join("ssh");
    std::fs::write(&ssh, format!("#!/bin/sh\necho waymore-endpoint {closed} {} {}\n", hex(&key.cert), hex(b"proof"))).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = Command::new(&hostrun)
        .args(["--ssh", "me@127.0.0.1", "--ssh-program"])
        .arg(&ssh)
        .args(["--print-endpoint", "--", "true"])
        .env("XDG_RUNTIME_DIR", &here)
        .output()
        .unwrap();
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned());
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(!out.status.success(), "stopped: {stdout}");
    assert!(stderr.contains(&format!("nothing listens on UDP port {}", closed.port())), "says what's in the way: {stderr}");
    assert!(stderr.contains("--no-check"), "and how to try anyway: {stderr}");
    assert!(stdout.is_empty(), "no endpoint given: {stdout}");
}

#[test]
fn hostrun_over_ssh_attaches_to_the_other_machines_app() {
    let (Some(hostrun), Some(_), Some(_), Some(_)) =
        (binary("hostrun"), binary("pw-host"), binary("pw-bridge-wayland"), binary("pw-viewer"))
    else {
        return println!("remote: hostrun, pw-host, pw-viewer or the bridge isn't built: skipped");
    };
    let gtk = Command::new("python3").args(["-c", "import gi; gi.require_version('Gtk', '4.0')"]).status().is_ok_and(|s| s.success());
    if !gtk {
        return println!("remote: GTK 4's Python bindings aren't installed: skipped");
    }
    let dir = std::env::temp_dir().join(format!("pwr{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (there, here) = (dir.join("there"), dir.join("here"));
    for d in [&there, &here] {
        std::fs::create_dir_all(d).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let ssh = stand_in_ssh(&dir, &there, "127.0.0.1 50000 127.0.0.1 22");
    let port = std::net::UdpSocket::bind("0.0.0.0:0").unwrap().local_addr().unwrap().port();
    let out = Command::new(&hostrun)
        .args(["--ssh", "me@127.0.0.1", "--ssh-program"])
        .arg(&ssh)
        .arg("--remote-hostrun")
        .arg(&hostrun)
        .args(["--remote-port", &port.to_string(), "--print-endpoint", "--", "python3"])
        .arg(root().join("testkit/apps/gpu.py"))
        .envs([("GTK_THEME", "Adwaita"), ("GSETTINGS_BACKEND", "memory"), ("GSK_RENDERER", "cairo")])
        .env("XDG_RUNTIME_DIR", &here)
        .output()
        .unwrap();
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned());
    let result = std::panic::catch_unwind(|| {
        assert!(out.status.success(), "hostrun --ssh failed: {stderr}");
        let fields: Vec<&str> = stdout.split_whitespace().collect();
        let [addr, cert, proof] = fields[..] else { panic!("unexpected endpoint: {stdout}") };
        assert_eq!(addr, format!("127.0.0.1:{port}"), "reached where SSH arrived, on the port asked for");
        let listening = std::fs::read_to_string(there.join("post-wayland").join("host-listen")).unwrap();
        assert_eq!(listening.trim(), addr, "the host listens only there, not on every address");
        let (addr, cert, proof) = (addr.parse().unwrap(), std::fs::read(cert).unwrap(), std::fs::read(proof).unwrap());
        // A device here, with its own certificate, attaches with the proof.
        let device = pw_quic::device::DeviceCert::load_or_create(&here.join("device")).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let colour = runtime.block_on(async {
            let mut host = pw_quic::client::connect_as(addr, &cert, &device, pw_fec_rs::ReedSolomon::default).await.unwrap();
            let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
            viewer.set_credentials(proof, String::new());
            host.outgoing.send(viewer.hello("laptop")).unwrap();
            loop {
                let msg = tokio::time::timeout(Duration::from_secs(20), host.incoming.recv())
                    .await
                    .expect("a picture in time")
                    .expect("admitted");
                for effect in viewer.handle(msg).unwrap() {
                    match effect {
                        Effect::Send(m) => host.outgoing.send(m).unwrap(),
                        Effect::Present(id) => {
                            let p = viewer.window(id).unwrap().picture.clone().unwrap();
                            let at = ((p.height / 2 * p.width + p.width / 2) * 4) as usize;
                            if p.pixels[at..at + 3] == [90, 30, 200] {
                                return true;
                            }
                        }
                        _ => {}
                    }
                }
            }
        });
        assert!(colour, "the other machine's app, as it drew it");
        let devices = std::fs::read_to_string(there.join("post-wayland").join("devices")).unwrap_or_default();
        assert!(devices.contains("laptop"), "this device was paired there by the proof: {devices:?}");
    });
    stop_started(&stderr);
    std::thread::sleep(Duration::from_millis(300));
    let _ = std::fs::remove_dir_all(&dir);
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}
