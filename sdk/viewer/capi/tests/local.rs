//! The C viewer SDK on the local socket: `pw_viewer_connect_local` attaches
//! to a host on this machine with no QUIC, sees a libap app's window and
//! its picture, and clicks into it. (Here rather than in testkit: calling
//! the C ABI takes `unsafe`, which only the C ABI crates may use.)

#![allow(unsafe_code)]

use std::{
    ffi::CString,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use pw_viewer_capi::{
    PwViewerEvent, PwViewerEventKind, pw_viewer_button, pw_viewer_connect_local, pw_viewer_disconnect, pw_viewer_next_event,
    pw_viewer_pointer,
};

fn host(runtime: &tokio::runtime::Runtime, dir: &Path) {
    runtime.block_on(async {
        let (sink, events) = pw_session_shell::channel();
        let (apps, accept_apps) = pw_ap_socket::bind(&dir.join("host.sock"), sink.clone()).unwrap();
        let (local, accept_local) = pw_vp_local::listen(&dir.join("viewer.sock"), sink).unwrap();
        tokio::spawn(accept_apps);
        tokio::spawn(accept_local);
        let session = pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory());
        tokio::spawn(pw_session_shell::run(session, events, apps, local));
    });
}

/// The next event of `kind`, within five seconds.
fn wait_for(viewer: *mut pw_viewer_capi::PwViewer, kind: PwViewerEventKind) -> Option<PwViewerEvent> {
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(5) {
        // SAFETY: an all-zero event is a valid one to fill (None, empty strings).
        let mut e: PwViewerEvent = unsafe { std::mem::zeroed() };
        // SAFETY: `viewer` is live; `e` is a PwViewerEvent.
        if unsafe { pw_viewer_next_event(viewer, &mut e, 100) } == 1 && e.kind == kind {
            return Some(e);
        }
    }
    None
}

#[test]
fn the_c_viewer_attaches_over_the_local_socket() {
    let dir: PathBuf = std::env::temp_dir().join(format!("pwcl{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    host(&runtime, &dir);
    let mut app = pw_libap::Connection::connect_to(&dir.join("host.sock"), "org.waymore.CLocal").unwrap();
    let window = app.create_window("Local C", 8, 4).unwrap();
    app.commit(window, 8, 4, 1.0, &[9; 128], &[], 0).unwrap();

    let socket = CString::new(dir.join("viewer.sock").to_str().unwrap()).unwrap();
    let name = CString::new("c-local").unwrap();
    // SAFETY: NUL-terminated strings.
    let viewer = unsafe { pw_viewer_connect_local(socket.as_ptr(), name.as_ptr()) };
    assert!(!viewer.is_null(), "connected");
    let added = wait_for(viewer, PwViewerEventKind::PwViewerEventWindowAdded).expect("the window");
    let picture = wait_for(viewer, PwViewerEventKind::PwViewerEventPicture).expect("its picture");
    assert_eq!((picture.window, picture.width, picture.height), (added.window, 8, 4));
    // SAFETY: `viewer` is live.
    unsafe {
        pw_viewer_pointer(viewer, added.window, 2.0, 1.0);
        pw_viewer_button(viewer, added.window, 0, true);
    }
    let started = Instant::now();
    let mut pressed = false;
    while !pressed && started.elapsed() < Duration::from_secs(5) {
        pressed = matches!(
            app.wait_event(Duration::from_millis(100)),
            Some(pw_libap::Event::Input { event: pw_libap::InputEvent::PointerButton { button: 0, pressed: true }, .. })
        );
    }
    assert!(pressed, "the click reached the app");
    // SAFETY: from pw_viewer_connect_local, not used again.
    unsafe { pw_viewer_disconnect(viewer) };
    let _ = std::fs::remove_dir_all(&dir);
}
