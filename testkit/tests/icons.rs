//! Windows' icons (draft 45, docs/design/window-icons.md) from a bridged
//! app: foot through the Wayland bridge, with data directories of the
//! test's own whose `foot.desktop` names an icon the test drew, and an icon
//! named `foot` it drew in other colours. A foot that sets its window's own
//! icon (`xdg-toplevel-icon-v1`, by the name `foot`) is shown with that;
//! an older one with its desktop file's. Either way the viewer is told
//! those pictures exactly. Needs the bridge built (`cargo build -p
//! pw-bridge-wayland`) and foot; skipped otherwise.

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

fn bridge() -> Option<PathBuf> {
    ["debug", "release"].iter().map(|p| root().join("target").join(p).join("pw-bridge-wayland")).find(|p| p.exists())
}

fn installed(app: &str) -> bool {
    Command::new("sh").args(["-c", &format!("command -v {app}")]).output().is_ok_and(|o| o.status.success())
}

/// A square PNG of one colour, straight RGBA.
fn png(path: &Path, side: u32, rgba: [u8; 4]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut encoder = png::Encoder::new(std::fs::File::create(path).unwrap(), side, side);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header().unwrap().write_image_data(&rgba.repeat((side * side) as usize)).unwrap();
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_bridged_apps_window_has_the_icon_its_desktop_file_names() {
    let Some(bridge) = bridge() else { return println!("icons: the bridge isn't built (cargo build -p pw-bridge-wayland): skipped") };
    if !installed("foot") {
        return println!("icons: no foot: skipped");
    }
    let dir = std::env::temp_dir().join(format!("pwicon{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _scratch = Scratch(dir.clone());
    // The test's data first (its foot.desktop before the system's), then the
    // system's, which foot needs; the user's own left out.
    let data = dir.join("data");
    std::fs::create_dir_all(data.join("applications")).unwrap();
    std::fs::write(data.join("applications/foot.desktop"), "[Desktop Entry]\nType=Application\nName=Foot\nIcon=waymore-test-icon\n")
        .unwrap();
    png(&data.join("icons/hicolor/16x16/apps/waymore-test-icon.png"), 16, [0xff, 0, 0, 0xff]);
    png(&data.join("icons/hicolor/48x48/apps/waymore-test-icon.png"), 48, [0, 0, 0xff, 0x80]);
    // The icon foot names as its window's own (found before the system's).
    png(&data.join("icons/hicolor/16x16/apps/foot.png"), 16, [0, 0xff, 0, 0xff]);
    png(&data.join("icons/hicolor/48x48/apps/foot.png"), 48, [0xff, 0xff, 0, 0x80]);
    let foot = String::from_utf8_lossy(&Command::new("sh").args(["-c", "command -v foot"]).output().unwrap().stdout).trim().to_string();
    let own = std::fs::read(&foot).is_ok_and(|b| b.windows(b"xdg_toplevel_icon".len()).any(|w| w == b"xdg_toplevel_icon"));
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
    let bus = pw_testkit::bus::PrivateBus::start(&dir).expect("a private bus");
    let mut cmd = Command::new(&bridge);
    bus.apply(&mut cmd);
    let system = std::env::var("XDG_DATA_DIRS").ok().filter(|d| !d.is_empty()).unwrap_or("/usr/local/share:/usr/share".into());
    cmd.env("XDG_DATA_DIRS", format!("{}:{system}", data.display())).env("XDG_DATA_HOME", dir.join("home"));
    cmd.arg("--socket").arg(&socket).args(["--x11", "off", "--", "foot", "--app-id=foot", "sh", "-c", "sleep 30"]);
    cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    let _bridge = Running::spawn(cmd).expect("the bridge");
    let icon = runtime.block_on(async {
        let mut host = pw_quic::client::connect(addr, &std::fs::read(&cert).unwrap(), pw_fec_rs::ReedSolomon::default).await.ok()?;
        let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
        host.outgoing.send(viewer.hello("icons")).ok()?;
        let started = Instant::now();
        while started.elapsed() < GIVE_UP {
            let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(100), host.incoming.recv()).await else { continue };
            for effect in viewer.handle(msg).ok()? {
                if let Effect::Send(m) = effect {
                    host.outgoing.send(m).ok()?;
                }
            }
            if let Some(w) = viewer.windows().find(|w| !w.icon.images.is_empty()) {
                return Some((w.app_id.clone(), w.icon.clone()));
            }
        }
        None
    });
    let (app_id, icon) = icon.expect("the window's icon reached the viewer");
    assert_eq!(app_id, "foot");
    let sides: Vec<(u32, u32)> = icon.images.iter().map(|i| (i.width, i.height)).collect();
    assert_eq!(sides, [(16, 16), (48, 48)], "16 for 16, 48 for 32, 48 and 256");
    if own {
        assert_eq!(&icon.images[0].pixels[..4], [0, 0xff, 0, 0xff], "foot's own: green, as BGRA");
        assert_eq!(&icon.images[1].pixels[..4], [0, 0x80, 0x80, 0x80], "foot's own: half-transparent yellow, premultiplied");
    } else {
        assert_eq!(&icon.images[0].pixels[..4], [0, 0, 0xff, 0xff], "the desktop file's: red, as BGRA");
        assert_eq!(&icon.images[1].pixels[..4], [0x80, 0, 0, 0x80], "the desktop file's: half-transparent blue, premultiplied");
    }
    drop(runtime);
}
