//! Golden images (Stage 1 gate): a fixed set of Wayland apps rendered
//! through the bridge, the host and a viewer core match reference pictures.
//!
//! Needs the bridge built (`cargo build -p pw-bridge-wayland`) and the apps
//! installed (foot, zenity); without them it says so and passes. Fonts come
//! from the system, so references are made per machine:
//! `PW_UPDATE_GOLDEN=1 cargo test -p pw-testkit --test golden` writes them.
//! A picture matches if at most 0.5% of its pixels differ by more than 16 in
//! a channel (antialiasing may differ in a pixel here and there).

use std::{
    path::{Path, PathBuf},
    process::{Child, Command},
    time::{Duration, Instant},
};

use pw_viewer_sdk::{Effect, Viewer};

const SETTLE: Duration = Duration::from_millis(1500);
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

/// An app: its name, the command after the bridge's `--`, extra environment.
type App = (&'static str, Vec<String>, Vec<(&'static str, &'static str)>);

/// The apps.
fn apps() -> Vec<App> {
    let golden = root().join("testkit/golden");
    let foot = vec![
        "foot".into(),
        format!("--config={}", golden.join("foot.ini").display()),
        "--window-size-chars=60x8".into(),
        golden.join("text.sh").display().to_string(),
    ];
    let zenity = vec!["zenity".into(), "--info".into(), "--title=Golden".into(), "--text=A fixed dialog for golden images.".into()];
    // GTK follows the user's theme: pin it. (It also follows the desktop's
    // light or dark and icons through the settings portal: the test's own
    // bus has none, so it's GTK's defaults.)
    vec![("foot", foot, vec![]), ("zenity", zenity, vec![("GTK_THEME", "Adwaita"), ("GSETTINGS_BACKEND", "memory")])]
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Runs the host and the bridge with `command`; the first window's picture
/// once it has stopped changing: (width, height, BGRX).
fn capture(bridge: &Path, command: &[String], env: &[(&str, &str)], dir: &Path) -> Option<(u32, u32, Vec<u8>)> {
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
    // A bus of the test's own: zenity never reaches the desktop's.
    let bus = pw_testkit::bus::PrivateBus::start(dir)?;
    let mut cmd = Command::new(bridge);
    bus.apply(&mut cmd);
    cmd.arg("--socket").arg(&socket).args(["--x11", "off", "--"]).args(command).envs(env.iter().copied());
    let _bridge = Running(cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().ok()?);
    runtime.block_on(async {
        let mut host = pw_quic::client::connect(addr, &std::fs::read(&cert).unwrap(), pw_fec_rs::ReedSolomon::default).await.ok()?;
        let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
        host.outgoing.send(viewer.hello("golden")).ok()?;
        let (started, mut changed) = (Instant::now(), Instant::now());
        let mut window = None;
        while started.elapsed() < GIVE_UP {
            match tokio::time::timeout(Duration::from_millis(100), host.incoming.recv()).await {
                Ok(Some(msg)) => {
                    for effect in viewer.handle(msg).ok()? {
                        match effect {
                            Effect::Send(m) => host.outgoing.send(m).ok()?,
                            Effect::Present(id) if window.is_none_or(|w| w == id) => {
                                window = Some(id);
                                changed = Instant::now();
                            }
                            _ => {}
                        }
                    }
                }
                Ok(None) => return None,
                Err(_) => {}
            }
            if let Some(p) = window.filter(|_| changed.elapsed() > SETTLE).and_then(|w| viewer.window(w)).and_then(|w| w.picture.clone()) {
                return Some((p.width, p.height, p.pixels.to_vec()));
            }
        }
        None
    })
}

fn read_png(path: &Path) -> Option<(u32, u32, Vec<u8>)> {
    let decoder = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(path).ok()?));
    let mut reader = decoder.read_info().ok()?;
    let mut rgb = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut rgb).ok()?;
    let bgrx = rgb[..info.buffer_size()].as_chunks::<3>().0.iter().flat_map(|p| [p[2], p[1], p[0], 0]).collect();
    Some((info.width, info.height, bgrx))
}

fn write_png(path: &Path, (w, h, bgrx): &(u32, u32, Vec<u8>)) {
    let file = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    let mut encoder = png::Encoder::new(file, *w, *h);
    encoder.set_color(png::ColorType::Rgb);
    let rgb: Vec<u8> = bgrx.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0]]).collect();
    encoder.write_header().unwrap().write_image_data(&rgb).unwrap();
}

#[test]
fn wayland_apps_through_the_bridge_match_their_golden_images() {
    let Some(bridge) = bridge() else {
        println!("golden: the bridge isn't built (cargo build -p pw-bridge-wayland): skipped");
        return;
    };
    let update = std::env::var_os("PW_UPDATE_GOLDEN").is_some();
    let dir = std::env::temp_dir().join(format!("pw-golden-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut failures = Vec::new();
    for (name, command, env) in apps() {
        if !installed(&command[0]) {
            println!("golden: {name}: {} isn't installed: skipped", command[0]);
            continue;
        }
        let reference = root().join("testkit/golden").join(format!("{name}.png"));
        let case = dir.join(name);
        std::fs::create_dir_all(&case).unwrap();
        let Some(got) = capture(&bridge, &command, &env, &case) else {
            failures.push(format!("{name}: no settled picture"));
            continue;
        };
        if update || !reference.exists() {
            write_png(&reference, &got);
            println!("golden: {name}: wrote {} ({}x{})", reference.display(), got.0, got.1);
            continue;
        }
        let want = read_png(&reference).expect("a readable reference");
        if (want.0, want.1) != (got.0, got.1) {
            failures.push(format!("{name}: {}x{} against the reference's {}x{}", got.0, got.1, want.0, want.1));
            write_png(&dir.join(format!("{name}-got.png")), &got);
            continue;
        }
        let differ = got
            .2
            .as_chunks::<4>()
            .0
            .iter()
            .zip(want.2.as_chunks::<4>().0)
            .filter(|(a, b)| a[..3].iter().zip(&b[..3]).any(|(x, y)| x.abs_diff(*y) > 16))
            .count();
        let pixels = (got.0 * got.1) as usize;
        println!("golden: {name}: {differ} of {pixels} pixels differ");
        if differ * 200 > pixels {
            write_png(&dir.join(format!("{name}-got.png")), &got);
            failures.push(format!("{name}: {differ} of {pixels} pixels differ (picture in {})", dir.display()));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    let _ = std::fs::remove_dir_all(&dir);
}
