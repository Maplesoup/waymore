//! The clipboard and drags through both C ABIs (draft 33): an app on
//! libap's C ABI and a viewer on the viewer SDK's, over the local socket.
//! The app copies and the viewer pastes; the app drags out, the viewer
//! reads it and moves it; the viewer drags in, the app takes it. (Here
//! rather than in testkit: calling the C ABIs takes `unsafe`, which only the
//! C ABI crates may use. Its own binary: the app finds the host through the
//! environment.)

#![allow(unsafe_code)]

use std::{
    ffi::{CStr, CString, c_char},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use pw_libap::capi::{
    PwApConnection, PwApEvent, PwApEventKind as A, pw_ap_clipboard_contents, pw_ap_clipboard_data, pw_ap_clipboard_offer,
    pw_ap_clipboard_read, pw_ap_commit, pw_ap_connect, pw_ap_create_window, pw_ap_disconnect, pw_ap_drag_feedback, pw_ap_finish_drop,
    pw_ap_next_event, pw_ap_start_drag,
};
use pw_viewer_capi::{
    PwViewer, PwViewerEvent, PwViewerEventKind as V, pw_viewer_button, pw_viewer_clipboard_contents, pw_viewer_clipboard_data,
    pw_viewer_clipboard_read, pw_viewer_connect_local, pw_viewer_disconnect, pw_viewer_drag_done, pw_viewer_drag_over, pw_viewer_drop,
    pw_viewer_next_event, pw_viewer_pointer,
};

const COPIED: &[u8] = b"copied in the app";
const DRAGGED_OUT: &[u8] = b"dragged from the app";
const DRAGGED_IN: &[u8] = b"dragged from the device";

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

fn text(chars: &[c_char]) -> String {
    // SAFETY: the ABIs NUL-terminate their strings within the array.
    unsafe { CStr::from_ptr(chars.as_ptr()) }.to_string_lossy().into_owned()
}

/// Both ends, each answering the other's reads as it goes: the app with
/// what it copied or drags, the viewer with what the device drags in.
struct Ends {
    app: *mut PwApConnection,
    viewer: *mut PwViewer,
}

impl Ends {
    /// Pumps both ends until `want` says an event is the one (within five
    /// seconds); the app's events go to `want` as `Ok`, the viewer's as `Err`.
    fn until(&self, mut want: impl FnMut(Result<&PwApEvent, &PwViewerEvent>) -> bool) -> bool {
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(5) {
            // SAFETY: all-zero events are valid ones to fill.
            let (mut a, mut v): (PwApEvent, PwViewerEvent) = unsafe { (std::mem::zeroed(), std::mem::zeroed()) };
            (a.size, v.size) = (size_of::<PwApEvent>() as u32, size_of::<PwViewerEvent>() as u32);
            // SAFETY: live ends; the events are of their types.
            if unsafe { pw_ap_next_event(self.app, &mut a, 10) } == 1 {
                if a.kind == A::PwApEventClipboardRequest {
                    let data = if a.button == 2 { DRAGGED_OUT } else { COPIED };
                    // SAFETY: a live connection and a slice.
                    assert_eq!(unsafe { pw_ap_clipboard_data(self.app, a.serial as u32, data.as_ptr(), data.len()) }, 0);
                }
                if want(Ok(&a)) {
                    return true;
                }
            }
            // SAFETY: as above.
            if unsafe { pw_viewer_next_event(self.viewer, &mut v, 10) } == 1 {
                if v.kind == V::PwViewerEventClipboardRequest {
                    // SAFETY: a live viewer and a slice.
                    let sent = unsafe { pw_viewer_clipboard_data(self.viewer, v.input_seq as u32, DRAGGED_IN.as_ptr(), DRAGGED_IN.len()) };
                    assert_eq!(sent, 0);
                }
                if want(Err(&v)) {
                    return true;
                }
            }
        }
        false
    }
}

/// The viewer's copy of its latest read's data for `request`.
fn viewer_contents(viewer: *mut PwViewer, request: u32) -> Vec<u8> {
    let mut out = vec![0u8; 64];
    // SAFETY: a live viewer; `out` has room for its length.
    let n = unsafe { pw_viewer_clipboard_contents(viewer, request, out.as_mut_ptr(), out.len()) };
    out.truncate(usize::try_from(n).expect("contents for the request"));
    out
}

#[test]
fn the_clipboard_and_drags_cross_both_c_abis() {
    let dir: PathBuf = std::env::temp_dir().join(format!("pwcc{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    host(&runtime, &dir);
    // SAFETY: this test is the binary's only one: nothing else reads the environment.
    unsafe { std::env::set_var("POST_WAYLAND_SOCKET", dir.join("host.sock")) };
    // SAFETY: NUL-terminated strings, a buffer of 8 x 4 x 4 bytes and no rectangles.
    let (app, window) = unsafe {
        let app = pw_ap_connect(c"org.waymore.CClipboard".as_ptr());
        assert!(!app.is_null(), "the app connected");
        let window = pw_ap_create_window(app, c"Clipboard C".as_ptr(), 8, 4);
        assert_eq!(pw_ap_commit(app, window, 8, 4, 1.0, [9u8; 128].as_ptr(), std::ptr::null(), 0, 0), 0);
        (app, window)
    };
    let socket = CString::new(dir.join("viewer.sock").to_str().unwrap()).unwrap();
    // SAFETY: NUL-terminated strings.
    let viewer = unsafe { pw_viewer_connect_local(socket.as_ptr(), c"c-clipboard".as_ptr()) };
    assert!(!viewer.is_null(), "the viewer connected");
    let ends = Ends { app, viewer };
    let mut seen = 0;
    assert!(ends.until(|e| matches!(e, Err(v) if v.kind == V::PwViewerEventWindowAdded && { seen = v.window; true })), "the window");
    // Clicked into: the app has the keys, and copies.
    // SAFETY: a live viewer and connection; NUL-terminated strings.
    unsafe {
        pw_viewer_pointer(viewer, seen, 2.0, 1.0);
        pw_viewer_button(viewer, seen, 0, true);
        pw_viewer_button(viewer, seen, 0, false);
        assert_eq!(pw_ap_clipboard_offer(app, 0, c"text/plain;charset=utf-8\ntext/plain".as_ptr(), false), 0);
    }

    // 1. The viewer pastes the app's copy.
    let mut types = String::new();
    assert!(
        ends.until(
            |e| matches!(e, Err(v) if v.kind == V::PwViewerEventClipboardOffered && v.state == 0 && { types = text(&v.title); true })
        ),
        "the app's copy offered to the device"
    );
    assert_eq!(types, "text/plain;charset=utf-8\ntext/plain");
    // SAFETY: a live viewer; a NUL-terminated string.
    assert_eq!(unsafe { pw_viewer_clipboard_read(viewer, 1, 0, c"text/plain;charset=utf-8".as_ptr()) }, 0);
    assert!(ends.until(|e| matches!(e, Err(v) if v.kind == V::PwViewerEventClipboardContents && v.input_seq == 1 && v.on)), "pasted");
    assert_eq!(viewer_contents(viewer, 1), COPIED);

    // 2. The app's drag, from a held button: the device reads it and moves it.
    // SAFETY: as above.
    unsafe {
        pw_viewer_button(viewer, seen, 0, true);
    }
    assert!(ends.until(|e| matches!(e, Ok(a) if a.kind == A::PwApEventInput && a.pressed)), "the press reached the app");
    // SAFETY: as above.
    assert_eq!(unsafe { pw_ap_start_drag(app, window, c"text/plain;charset=utf-8".as_ptr(), 3) }, 0);
    let mut started = (0, String::new(), 0);
    assert!(
        ends.until(
            |e| matches!(e, Err(v) if v.kind == V::PwViewerEventDragStarted && { started = (v.window, text(&v.title), v.state); true })
        ),
        "the device runs the app's drag"
    );
    assert_eq!(started, (seen, "text/plain;charset=utf-8".to_string(), 3));
    // SAFETY: as above.
    assert_eq!(unsafe { pw_viewer_clipboard_read(viewer, 2, 2, c"text/plain;charset=utf-8".as_ptr()) }, 0);
    assert!(ends.until(|e| matches!(e, Err(v) if v.kind == V::PwViewerEventClipboardContents && v.input_seq == 2)), "the drag read");
    assert_eq!(viewer_contents(viewer, 2), DRAGGED_OUT);
    // SAFETY: as above.
    assert_eq!(unsafe { pw_viewer_drag_done(viewer, 2) }, 0);
    assert!(ends.until(|e| matches!(e, Ok(a) if a.kind == A::PwApEventDragEnded && a.button == 2)), "the app hears it moved");

    // 3. The device's drag into the window: the app takes it.
    // SAFETY: as above.
    assert_eq!(unsafe { pw_viewer_drag_over(viewer, seen, 3.0, 2.0, c"text/plain;charset=utf-8".as_ptr(), 1) }, 0);
    let mut entered = String::new();
    assert!(
        ends.until(|e| matches!(e, Ok(a) if a.kind == A::PwApEventDragEntered && a.window == window && { entered = text(&a.text); true })),
        "the drag entered the app's window"
    );
    assert_eq!(entered, "text/plain;charset=utf-8");
    // SAFETY: as above.
    assert_eq!(unsafe { pw_ap_drag_feedback(app, window, c"text/plain;charset=utf-8".as_ptr(), 1) }, 0);
    assert!(
        ends.until(|e| matches!(e, Err(v) if v.kind == V::PwViewerEventDragStatus && v.on && v.state == 1 && v.progress == 0)),
        "the device hears the app would take it"
    );
    // SAFETY: as above.
    assert_eq!(unsafe { pw_viewer_drop(viewer, seen, 3.0, 2.0, 1) }, 0);
    assert!(ends.until(|e| matches!(e, Ok(a) if a.kind == A::PwApEventDropped && a.button == 1)), "dropped on the app");
    // SAFETY: as above.
    assert_eq!(unsafe { pw_ap_clipboard_read(app, 3, 2, c"text/plain;charset=utf-8".as_ptr()) }, 0);
    let mut length = 0;
    assert!(
        ends.until(
            |e| matches!(e, Ok(a) if a.kind == A::PwApEventClipboardContents && a.serial == 3 && a.granted && { length = a.width; true })
        ),
        "the app read the drop"
    );
    let mut out = vec![0u8; length as usize];
    // SAFETY: a live connection; `out` has room for the length.
    let n = unsafe { pw_ap_clipboard_contents(app, 3, out.as_mut_ptr(), out.len()) };
    assert_eq!((n, out.as_slice()), (DRAGGED_IN.len() as isize, DRAGGED_IN));
    // SAFETY: as above.
    assert_eq!(unsafe { pw_ap_finish_drop(app, window, 1) }, 0);
    assert!(
        ends.until(|e| matches!(e, Err(v) if v.kind == V::PwViewerEventDragStatus && v.on && v.progress == 100)),
        "the device hears the app took it"
    );

    // SAFETY: from their connects, not used again.
    unsafe {
        pw_viewer_disconnect(viewer);
        pw_ap_disconnect(app);
    }
    let _ = std::fs::remove_dir_all(&dir);
}
