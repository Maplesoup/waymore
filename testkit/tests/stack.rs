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
const W: u32 = 64;
const H: u32 = 48;

fn temp_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("pw-testkit-stack-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn pattern(shade: u8) -> Vec<u8> {
    (0..W * H).flat_map(|i| [(i % 251) as u8, (i / W) as u8, shade, 0]).collect()
}

#[test]
fn an_app_reaches_a_viewer_and_input_comes_back() {
    let dir = temp_dir();
    let (socket, cert) = (dir.join("host.sock"), dir.join("cert.der"));
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();

    // The host, wired as in host/src/main.rs.
    let addr = runtime.block_on(async {
        let (sink, events) = pw_session_shell::channel();
        let (apps, accept_apps) = pw_ap_socket::bind(&socket, sink.clone()).unwrap();
        let viewers = pw_quic::server::listen("127.0.0.1:0".parse().unwrap(), &cert, sink).unwrap();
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
        let mut host = pw_quic::client::connect(addr, &std::fs::read(&cert).unwrap()).await.unwrap();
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
