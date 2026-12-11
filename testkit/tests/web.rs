//! VP over WebTransport (docs/design/web-viewer.md), natively: a client that
//! connects as a browser does (pinning the host's certificate for browsers by
//! its hash, proving its device key in the CONNECT request) attaches to an
//! in-process host on the same port native viewers use, sees a window and
//! clicks in it; browsers without a good proof are refused as unknown
//! devices, and other paths aren't served.

use std::{net::SocketAddr, path::Path, time::Duration};

use pw_libap::{Connection, Event as AppEvent};
use pw_proto::common::InputEvent;
use pw_quic::web::BrowserKey;
use pw_viewer_sdk::{Effect, Viewer};

const WAIT: Duration = Duration::from_secs(10);

/// A browser-style device attached over WebTransport, with the SDK core.
struct Browser {
    host: pw_quic::client::HostConnection,
    viewer: Viewer<pw_codec_zstd::Zstd>,
}

async fn attach(addr: SocketAddr, hash: [u8; 32], key: Option<&BrowserKey>) -> Result<Browser, pw_quic::QuicError> {
    let host = pw_quic::client::connect_web(addr, hash, key, pw_fec_rs::ReedSolomon::default).await?;
    let viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
    host.outgoing.send(viewer.hello("a browser")).unwrap();
    Ok(Browser { host, viewer })
}

impl Browser {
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
                    Effect::Present(window)
                        if self.viewer.window(window).and_then(|w| w.picture.as_ref()).is_some_and(|p| p.width == 96) =>
                    {
                        return Ok(true);
                    }
                    _ => {}
                }
            }
        }
    }
}

fn hash_in(dir: &Path) -> [u8; 32] {
    let text = std::fs::read_to_string(dir.join("web-cert-hash")).expect("the host wrote the browsers' certificate hash");
    pw_quic::web::unhex(text.trim()).expect("hex SHA-256")
}

#[test]
fn a_browser_attaches_over_webtransport_on_the_vp_port_by_its_signed_device_key() {
    let dir = std::env::temp_dir().join(format!("pwweb{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (socket, cert) = (dir.join("host.sock"), dir.join("host.der"));
    let browser = BrowserKey::generate().unwrap();
    let paired = pw_session::Device { key: browser.key(), name: "a browser".into(), role: pw_session::Role::Control, paired_at: 0 };
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let addr = runtime.block_on(async {
        let (sink, events) = pw_session_shell::channel();
        let (apps, accept_apps) = pw_ap_socket::bind(&socket, sink.clone()).unwrap();
        let options = pw_quic::server::ServerOptions { new_coder: pw_fec_rs::ReedSolomon::default, sender: Default::default() };
        let viewers = pw_quic::server::listen("127.0.0.1:0".parse().unwrap(), &cert, sink, options).unwrap();
        tokio::spawn(accept_apps);
        tokio::spawn(viewers.accept);
        let identity = pw_session::Identity::new(vec![paired], [3; 32], [0x5a; 32]);
        let session =
            pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory()).with_identity(identity);
        tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
        viewers.local_addr
    });
    let hash = hash_in(&dir);
    // An app with a window; it reports any input it gets.
    let (inputs, got_input) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut conn = Connection::connect_to(&socket, "org.waymore.WebTest").unwrap();
        let window = conn.create_window("Over WebTransport", 96, 64).unwrap();
        let pixels: Vec<u8> = (0..96 * 64).flat_map(|i| [(i % 96) as u8, (i / 96) as u8, 0x80, 0xff]).collect();
        conn.commit(window, 96, 64, 1.0, &pixels, &[], 0).unwrap();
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
    runtime.block_on(async {
        // The paired browser sees the window, picture and all...
        let mut paired = attach(addr, hash, Some(&browser)).await.expect("the paired browser connects");
        assert!(paired.shown().await.unwrap(), "the paired browser sees the window");
        let window = paired.viewer.windows().next().unwrap();
        let (id, picture) = (window.id, window.picture.as_ref().expect("a picture").pixels.to_vec());
        assert_eq!(&picture[..8], &[0, 0, 0x80, 0xff, 1, 0, 0x80, 0xff], "the app's pixels, as committed");
        assert_eq!(&picture[(96 * 63 + 95) * 4..][..4], &[95, 63, 0x80, 0xff]);
        // ...and its clicks reach the app.
        paired.host.outgoing.send(paired.viewer.input(id, InputEvent::PointerButton { button: 0, pressed: true })).unwrap();
        let got = tokio::task::spawn_blocking(move || got_input.recv_timeout(WAIT)).await.unwrap();
        assert!(matches!(got, Ok(pw_libap::InputEvent::PointerButton { pressed: true, .. })), "the click reached the app: {got:?}");
        // Without a proof, or with someone else's key: unknown devices, refused.
        let mut anonymous = attach(addr, hash, None).await.expect("connects, as an unknown device");
        assert!(!anonymous.shown().await.unwrap(), "a browser without a proof saw the session");
        let stranger = BrowserKey::generate().unwrap();
        let mut unpaired = attach(addr, hash, Some(&stranger)).await.expect("connects, as an unknown device");
        assert!(!unpaired.shown().await.unwrap(), "an unpaired browser saw the session");
        // Pinning another hash: the handshake fails.
        assert!(attach(addr, [9; 32], Some(&browser)).await.is_err(), "a browser pinning another certificate connected");
    });
    // A proof made for another moment is refused (the host's own check, as
    // the unit tests cover the rest: replays, other certificates).
    let stale = browser.prove(&hash, 1_000).path();
    let web = pw_quic::web::Proof::parse(&stale).unwrap();
    assert_eq!(web.verify(&[Some(hash)], 1_000 + 200_000), Err(pw_quic::web::Refused::Time));
    drop(runtime);
    let _ = std::fs::remove_dir_all(&dir);
}
