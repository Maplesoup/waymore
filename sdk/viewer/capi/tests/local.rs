//! The C viewer SDK on the local socket: `pw_viewer_connect_local` attaches
//! to a host on this machine with no QUIC, sees a libap app's window and
//! its picture, and clicks into it; `pw_viewer_connect_local_importing`
//! takes apps' GPU buffers as they are. (Here rather than in testkit:
//! calling the C ABI takes `unsafe`, which only the C ABI crates may use.)

#![allow(unsafe_code)]

use std::{
    ffi::CString,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use pw_viewer_capi::{
    PwViewerEvent, PwViewerEventKind, PwViewerGpuBuffer, PwViewerGpuFormat, PwViewerGpuPicture, pw_viewer_button, pw_viewer_connect_local,
    pw_viewer_connect_local_importing, pw_viewer_disconnect, pw_viewer_gpu_buffer, pw_viewer_gpu_picture, pw_viewer_next_event,
    pw_viewer_picture, pw_viewer_picture_format, pw_viewer_pointer,
};

fn host(runtime: &tokio::runtime::Runtime, dir: &Path) {
    host_reading(runtime, dir, Vec::new());
}

/// A host on `dir`'s sockets that says it reads GPU buffers of these
/// formats (it never reads those passed through).
fn host_reading(runtime: &tokio::runtime::Runtime, dir: &Path, gpu: Vec<pw_proto::ap::GpuFormat>) {
    runtime.block_on(async {
        let (sink, events) = pw_session_shell::channel();
        let (apps, accept_apps) = pw_ap_socket::bind(&dir.join("host.sock"), sink.clone()).unwrap();
        let (local, accept_local) = pw_vp_local::listen(&dir.join("viewer.sock"), sink).unwrap();
        tokio::spawn(accept_apps);
        tokio::spawn(accept_local);
        let session =
            pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory()).with_gpu_formats(gpu);
        tokio::spawn(pw_session_shell::run(session, events, apps, local));
    });
}

/// The next event of `kind`, within five seconds.
fn wait_for(viewer: *mut pw_viewer_capi::PwViewer, kind: PwViewerEventKind) -> Option<PwViewerEvent> {
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(5) {
        // SAFETY: an all-zero event is a valid one to fill (None, empty strings).
        let mut e: PwViewerEvent = unsafe { std::mem::zeroed() };
        e.size = size_of::<PwViewerEvent>() as u32;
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

/// The app's next CommitCopied within `wait`.
fn released(app: &mut pw_libap::Connection, wait: Duration) -> bool {
    let started = Instant::now();
    while started.elapsed() < wait {
        if matches!(app.wait_event(Duration::from_millis(20)), Some(pw_libap::Event::CommitCopied { .. })) {
            return true;
        }
    }
    false
}

/// Draft 38: a viewer that imports GPU buffers gets the app's own, with
/// their descriptors, and says when it shows each picture by getting it;
/// only then does the app get the buffer of the picture before back.
#[test]
fn the_c_viewer_shows_apps_gpu_buffers_as_they_are() {
    use pw_proto::common::PixelFormat;
    let dir: PathBuf = std::env::temp_dir().join(format!("pwcg{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    host_reading(&runtime, &dir, vec![pw_proto::ap::GpuFormat { format: PixelFormat::Bgrx8888, layouts: vec![0] }]);
    let mut app = pw_libap::Connection::connect_to(&dir.join("host.sock"), "org.waymore.CGpu").unwrap();
    let window = app.create_window("GPU", 4, 4).unwrap();
    // Two "GPU buffers" (memory standing in for dmabufs: passed through, the
    // host never reads them), each byte telling which.
    let desc = pw_proto::ap::GpuBuffer {
        width: 4,
        height: 4,
        format: PixelFormat::Bgrx8888,
        layout: 0,
        planes: vec![pw_proto::ap::GpuPlane { offset: 0, stride: 16 }],
    };
    let memory: Vec<pw_libap::SharedBuffer> = (1..=2u8)
        .map(|n| {
            let b = pw_libap::SharedBuffer::new(64).unwrap();
            b.write_at(0, &[n; 64]).unwrap();
            b
        })
        .collect();
    let buffers: Vec<_> = memory.iter().map(|m| app.add_gpu_buffer(desc.clone(), &[m.fd()]).unwrap()).collect();
    let commit = |app: &mut pw_libap::Connection, buffer| {
        app.commit_buffer(window, 4, 4, 1.0, pw_libap::Source::Gpu { buffer, x: 0, y: 0 }, &[], 0).unwrap();
    };
    commit(&mut app, buffers[0]);

    let socket = CString::new(dir.join("viewer.sock").to_str().unwrap()).unwrap();
    let name = CString::new("c-gpu").unwrap();
    let modifiers = [0u64];
    let formats = [PwViewerGpuFormat { fourcc: u32::from_le_bytes(*b"XR24"), modifiers: modifiers.as_ptr(), modifier_count: 1 }];
    // SAFETY: NUL-terminated strings; one format with one modifier.
    let viewer = unsafe { pw_viewer_connect_local_importing(socket.as_ptr(), name.as_ptr(), formats.as_ptr(), formats.len()) };
    assert!(!viewer.is_null(), "connected");
    let added = wait_for(viewer, PwViewerEventKind::PwViewerEventWindowAdded).expect("the window");
    // The buffer, to import: the app's description and its memory.
    let gpu_buffer = |slot: u32| {
        let mut b = PwViewerGpuBuffer { size: size_of::<PwViewerGpuBuffer>() as u32, ..Default::default() };
        // SAFETY: `viewer` is live; `b` is writable.
        assert_eq!(unsafe { pw_viewer_gpu_buffer(viewer, added.window, slot, &mut b) }, 0);
        let mut byte = [0u8];
        // SAFETY: the descriptor is the SDK's, open until the slot's next event.
        let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(b.fds[0]) };
        rustix::io::pread(fd, &mut byte, 0).unwrap();
        (b, byte[0])
    };
    let next = |expect: u8| {
        let e = wait_for(viewer, PwViewerEventKind::PwViewerEventGpuBuffer).expect("a buffer");
        let (b, byte) = gpu_buffer(e.state);
        assert_eq!((b.width, b.height, b.fourcc, b.modifier, b.planes, b.strides[0], byte), (4, 4, formats[0].fourcc, 0, 1, 16, expect));
        let p = wait_for(viewer, PwViewerEventKind::PwViewerEventGpuPicture).expect("a picture in it");
        assert_eq!((p.window, p.width, p.height), (added.window, 4, 4));
        e.state
    };
    let show = || {
        let mut p = PwViewerGpuPicture { size: size_of::<PwViewerGpuPicture>() as u32, ..Default::default() };
        // SAFETY: `viewer` is live; `p` is writable.
        assert_eq!(unsafe { pw_viewer_gpu_picture(viewer, added.window, &mut p) }, 0);
        p
    };
    let first = next(1);
    assert_eq!(show().slot, first);
    // The second: the app gets the first back only once the viewer shows it.
    commit(&mut app, buffers[1]);
    let second = next(2);
    assert_ne!(first, second);
    assert!(!released(&mut app, Duration::from_millis(300)), "the first is on screen still");
    let p = show();
    assert_eq!((p.slot, p.x, p.y, p.width, p.height, p.damage_y, p.damage_height), (second, 0, 0, 4, 4, 0, 4));
    assert!(released(&mut app, Duration::from_secs(5)), "shown: the first is the app's again");
    // SAFETY: from pw_viewer_connect_local_importing, not used again.
    unsafe { pw_viewer_disconnect(viewer) };
    let _ = std::fs::remove_dir_all(&dir);
}

/// A picture with transparent parts (an app's premultiplied BGRA buffer)
/// reaches the C viewer so: `AR24`, its alpha bytes as the app drew them,
/// beside an opaque window's `XR24`.
#[test]
fn the_c_viewer_is_told_which_pictures_have_transparent_parts() {
    let dir: PathBuf = std::env::temp_dir().join(format!("pwca{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    host(&runtime, &dir);
    let mut app = pw_libap::Connection::connect_to(&dir.join("host.sock"), "org.waymore.CAlpha").unwrap();
    let opaque = app.create_window("Opaque", 2, 2).unwrap();
    app.commit(opaque, 2, 2, 1.0, &[9; 16], &[], 0).unwrap();
    // Half-transparent red, then clear, transparent pixels (premultiplied).
    let translucent = app.create_window("Translucent", 2, 2).unwrap();
    let drawn: [u8; 16] = [0, 0, 128, 128, 0, 0, 0, 0, 0, 0, 128, 128, 0, 0, 0, 0];
    let file = dir.join("buffer");
    std::fs::write(&file, drawn).unwrap();
    let fd = std::fs::File::open(&file).unwrap();
    let buffer = app.add_buffer(std::os::fd::AsFd::as_fd(&fd)).unwrap();
    let whole = pw_libap::Source::Shared { buffer, offset: 0, stride: 8 };
    app.commit_buffer_with_format(translucent, 2, 2, 1.0, pw_libap::PixelFormat::Bgra8888Premultiplied, whole, &[], 0).unwrap();

    let socket = CString::new(dir.join("viewer.sock").to_str().unwrap()).unwrap();
    let name = CString::new("c-alpha").unwrap();
    // SAFETY: NUL-terminated strings.
    let viewer = unsafe { pw_viewer_connect_local(socket.as_ptr(), name.as_ptr()) };
    assert!(!viewer.is_null(), "connected");
    let mut seen = std::collections::BTreeMap::new();
    let started = Instant::now();
    while seen.len() < 2 && started.elapsed() < Duration::from_secs(5) {
        let Some(e) = wait_for(viewer, PwViewerEventKind::PwViewerEventPicture) else { break };
        let (mut pixels, mut width, mut height) = (std::ptr::null(), 0, 0);
        // SAFETY: `viewer` is live; the out pointers are writable.
        assert_eq!(unsafe { pw_viewer_picture(viewer, e.window, &mut pixels, &mut width, &mut height) }, 0);
        // SAFETY: the SDK's picture, `width` x `height` pixels of 4 bytes.
        let pixels = unsafe { std::slice::from_raw_parts(pixels, (width * height * 4) as usize) }.to_vec();
        // SAFETY: `viewer` is live.
        let format = unsafe { pw_viewer_picture_format(viewer, e.window) };
        seen.insert(format.to_le_bytes(), pixels);
    }
    assert_eq!(seen.get(b"XR24"), Some(&vec![9; 16]), "the opaque window: {seen:?}");
    assert_eq!(seen.get(b"AR24"), Some(&drawn.to_vec()), "the translucent one, its alpha kept: {seen:?}");
    // SAFETY: `viewer` is live.
    assert_eq!(unsafe { pw_viewer_picture_format(viewer, 999) }, 0, "no picture, no format");
    // SAFETY: from pw_viewer_connect_local, not used again.
    unsafe { pw_viewer_disconnect(viewer) };
    let _ = std::fs::remove_dir_all(&dir);
}
