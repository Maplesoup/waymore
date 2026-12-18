//! Apps' actions (draft 49, docs/design/app-actions.md) from a bridged app:
//! foot through the Wayland bridge, with data directories of the test's
//! own whose `foot.desktop` declares an action. A viewer is told foot's
//! actions by its app id, invokes one, and the bridge runs its `Exec`
//! with an activation token the session minted for that viewer. Needs the
//! bridge built (`cargo build -p pw-bridge-wayland`) and foot; skipped
//! otherwise.

use std::{
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use pw_testkit::process::Running;
use pw_viewer_sdk::{Effect, Viewer};

const GIVE_UP: Duration = Duration::from_secs(20);

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_bridged_apps_desktop_actions_reach_viewers_and_run_when_invoked() {
    let Some(bridge) = ["debug", "release"].iter().map(|p| root().join("target").join(p).join("pw-bridge-wayland")).find(|p| p.exists())
    else {
        return println!("actions: the bridge isn't built (cargo build -p pw-bridge-wayland): skipped");
    };
    if !Command::new("sh").args(["-c", "command -v foot"]).output().is_ok_and(|o| o.status.success()) {
        return println!("actions: no foot: skipped");
    }
    let dir = std::env::temp_dir().join(format!("pwactions{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("data/applications")).unwrap();
    let _scratch = Scratch(dir.clone());
    let token_file = dir.join("token");
    let desktop = format!(
        "[Desktop Entry]\nType=Application\nName=Foot\nExec=foot\nActions=mark;broken;\n\n\
         [Desktop Action mark]\nName=Leave a Mark\nExec=sh -c \"printenv XDG_ACTIVATION_TOKEN > {0}.part; mv {0}.part {0}\"\n\n\
         [Desktop Action broken]\nName=No command\n",
        token_file.display()
    );
    std::fs::write(dir.join("data/applications/foot.desktop"), desktop).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let (socket, cert) = (dir.join("host.sock"), dir.join("host.der"));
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
    let bus = pw_testkit::bus::PrivateBus::start(&dir).expect("a private bus");
    let mut cmd = Command::new(&bridge);
    bus.apply(&mut cmd);
    let system = std::env::var("XDG_DATA_DIRS").ok().filter(|d| !d.is_empty()).unwrap_or("/usr/local/share:/usr/share".into());
    cmd.env("XDG_DATA_DIRS", format!("{}:{system}", dir.join("data").display()))
        .env("XDG_DATA_HOME", dir.join("home"))
        .env_remove("XDG_ACTIVATION_TOKEN");
    cmd.arg("--socket").arg(&socket).args(["--x11", "off", "--", "foot", "--app-id=foot", "sh", "-c", "sleep 30"]);
    cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    let _bridge = Running::spawn(cmd).expect("the bridge");
    // The viewer (driving: it attached last) is told foot's actions and
    // invokes the one it has.
    let offered = runtime.block_on(async {
        let mut host = pw_quic::client::connect(addr, &std::fs::read(&cert).unwrap(), pw_fec_rs::ReedSolomon::default).await.ok()?;
        let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
        host.outgoing.send(viewer.hello("actions")).ok()?;
        let started = Instant::now();
        while started.elapsed() < GIVE_UP {
            let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(100), host.incoming.recv()).await else { continue };
            for effect in viewer.handle(msg).ok()? {
                match effect {
                    Effect::Send(m) => host.outgoing.send(m).ok()?,
                    Effect::AppActions { app_id, actions } if app_id == "foot" && !actions.is_empty() => {
                        host.outgoing.send(viewer.invoke_action(app_id, actions[0].id.clone())).ok()?;
                        // Kept open while the bridge runs it.
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        return Some(actions);
                    }
                    _ => {}
                }
            }
        }
        None
    });
    let actions = offered.expect("foot's actions reached the viewer");
    let labels: Vec<(&str, &str)> = actions.iter().map(|a| (a.id.as_str(), a.label.as_str())).collect();
    assert_eq!(labels, [("mark", "Leave a Mark")], "the action with a command");
    let started = Instant::now();
    let token = loop {
        if let Ok(t) = std::fs::read_to_string(&token_file) {
            break t.trim().to_string();
        }
        assert!(started.elapsed() < GIVE_UP, "the action's command never ran");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(token.len(), 32, "run with the session's activation token: {token:?}");
    drop(runtime);
}
