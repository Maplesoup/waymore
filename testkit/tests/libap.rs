//! The conformance suite extended to libap (Stage 3): every message and
//! every error path, from the app's side.
//!
//! libap talks to a scripted host here, on a real Unix socket: the test
//! reads what each call sends, decoded as the host decodes it, and sends
//! every message the host can, checking the event each becomes. Coverage is
//! read from the traffic by the schema's descriptors, as in the host's suite
//! (`testkit/src/conformance.rs`), so every AP message crossing in either
//! direction is shown, not just the ones someone remembered.
//!
//! The error paths: no host, a host that refuses (closes, answers another
//! draft, or never answers), arguments libap refuses, arguments past the
//! protocol's limits (libap refuses or cuts them, never sending what the
//! host's decoder refuses, which would cost the app its connection), a host
//! that sends garbage or goes away (the app is told, and told again if it
//! asks again), and a C app writing to a host that went away (an error, not
//! SIGPIPE).

use std::{
    collections::{BTreeSet, VecDeque},
    io::{IoSliceMut, Write},
    mem::MaybeUninit,
    os::{
        fd::OwnedFd,
        unix::net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use bytes::Bytes;
use pw_libap::{
    A11yAction, A11yUpdate, AccessibilitySettings, Capability, CaptureCandidate, Connection, ConstraintKind, CursorShape, Error, Event,
    GpuBuffer, GpuFormat, GpuPlane, GrantScope, IconImage, KeyboardLayout, LogicalRect, Menu, MenuItem, PendingCapability, Positioner,
    Region, ScrollArea, Seat, Selection, SharedBuffer, Source, TextField, Theme, WindowRole, WindowState, WindowStates, control,
};
use pw_proto::{
    Deframer, Message, VERSION,
    ap::{AppMessage, HostMessage},
    common::{InputEvent, PixelFormat},
    records,
};
use pw_testkit::conformance::Names;
use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags};

/// Messages libap never sends or never gets, and why.
const NOT_LIBAPS: &[(&str, &str)] = &[];

/// A GPU format the scripted host offers, so GPU buffers can be shared.
fn offered() -> GpuFormat {
    GpuFormat { format: PixelFormat::Bgrx8888, layouts: vec![0] }
}

/// The scripted host's socket, and what crossed it.
struct Host {
    listener: UnixListener,
    path: PathBuf,
    names: Arc<Names>,
    seen: Arc<Mutex<BTreeSet<String>>>,
}

impl Host {
    fn new(dir: &Path, name: &str, names: Arc<Names>, seen: Arc<Mutex<BTreeSet<String>>>) -> Self {
        let path = dir.join(name);
        let listener = UnixListener::bind(&path).unwrap();
        Host { listener, path, names, seen }
    }

    fn accept(&self) -> Peer {
        let (stream, _) = self.listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        Peer {
            stream,
            deframer: Deframer::for_message::<AppMessage>(),
            buf: vec![0; 64 << 10],
            fds: VecDeque::new(),
            names: self.names.clone(),
            seen: self.seen.clone(),
        }
    }

    /// A connected app: libap's Hello read, the Welcome sent.
    fn connect(&self, app_id: &str) -> (Connection, Peer) {
        let (path, id) = (self.path.clone(), app_id.to_string());
        let app = thread::spawn(move || Connection::connect_to(&path, &id));
        let mut peer = self.accept();
        match peer.recv() {
            Ok(AppMessage::Hello { version: VERSION, app_id: id }) if id == app_id => {}
            other => panic!("libap's hello: {other:?}"),
        }
        peer.send(HostMessage::Welcome { version: VERSION, gpu_formats: vec![offered()] });
        (app.join().unwrap().expect("connected"), peer)
    }
}

/// The host's end of one app's connection.
struct Peer {
    stream: UnixStream,
    deframer: Deframer,
    buf: Vec<u8>,
    fds: VecDeque<OwnedFd>,
    names: Arc<Names>,
    seen: Arc<Mutex<BTreeSet<String>>>,
}

impl Peer {
    /// The next message libap sent, decoded as the host decodes it (Err: the
    /// host would refuse it, or nothing came).
    fn recv(&mut self) -> Result<AppMessage, String> {
        loop {
            match self.deframer.next_message() {
                Ok(Some(bytes)) => {
                    let name = self.names.name("ap.AppMessage", &bytes);
                    self.seen.lock().unwrap().insert(name.clone());
                    return AppMessage::decode(bytes).map_err(|e| format!("{name}, which the host refuses: {e}"));
                }
                Ok(None) => {}
                Err(e) => return Err(format!("framing: {e}")),
            }
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(8))];
            let mut control = RecvAncillaryBuffer::new(&mut space);
            let got = rustix::net::recvmsg(&self.stream, &mut [IoSliceMut::new(&mut self.buf)], &mut control, RecvFlags::CMSG_CLOEXEC);
            for m in control.drain() {
                if let RecvAncillaryMessage::ScmRights(fds) = m {
                    self.fds.extend(fds);
                }
            }
            match got {
                Ok(r) if r.bytes == 0 => return Err("libap closed the connection".into()),
                Ok(r) => self.deframer.push(&self.buf[..r.bytes]),
                Err(e) => return Err(format!("nothing came: {e}")),
            }
        }
    }

    /// True if libap sends nothing within a moment.
    fn quiet(&mut self) -> bool {
        self.stream.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        let got = self.recv();
        self.stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        got.is_err_and(|e| e.starts_with("nothing came"))
    }

    fn send(&mut self, msg: HostMessage) {
        let body = msg.encode();
        self.seen.lock().unwrap().insert(self.names.name("ap.HostMessage", &body));
        self.stream.write_all(&msg.encode_delimited()).unwrap();
    }
}

/// A call's result and what it sent, which must match the pattern.
macro_rules! sends {
    ($peer:expr, $call:expr, $pat:pat $(if $guard:expr)?) => {{
        let result = $call;
        match $peer.recv() {
            Ok($pat) $(if $guard)? => {}
            other => panic!("{}\n  sent {other:?}", stringify!($call)),
        }
        result.expect(stringify!($call))
    }};
}

fn dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("{name}{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn positioner(x: f64) -> Positioner {
    Positioner { anchor: Some(LogicalRect { x, y: 0.0, width: 2.0, height: 2.0 }), width: 4.0, height: 3.0, ..Default::default() }
}

/// Every call sends the message it says, with its arguments.
fn calls(conn: &mut Connection, peer: &mut Peer) {
    let w = sends!(peer, conn.create_window("Hello", 320, 200),
        AppMessage::CreateWindow(n) if n.window == 1 && n.title == "Hello" && (n.width, n.height) == (320, 200) && n.role == WindowRole::Toplevel);
    let dialog = sends!(peer, conn.create_dialog(w, "Sure?", 100, 50, Some((5.0, 6.0))),
        AppMessage::CreateWindow(n) if n.role == WindowRole::Dialog && n.parent == w && n.offset == Some((5.0, 6.0)) && n.title == "Sure?");
    let popup = sends!(peer, conn.create_popup(w, positioner(1.0), true),
        AppMessage::CreateWindow(n) if n.role == WindowRole::Popup && n.parent == w && n.grab && n.positioner == Some(positioner(1.0))
            && (n.width, n.height) == (4, 3));
    let other = sends!(peer, conn.create(pw_libap::NewWindow { title: "Other".into(), width: 9, height: 9, app_id: "org.example.Other".into(), ..Default::default() }),
        AppMessage::CreateWindow(n) if n.app_id == "org.example.Other");
    sends!(peer, conn.set_title(w, "Title"), AppMessage::SetTitle { window, title } if window == w && title == "Title");
    sends!(peer, conn.set_app_id(w, "org.example.App"), AppMessage::SetAppId { window, app_id } if window == w && app_id == "org.example.App");
    sends!(peer, conn.set_cursor_shape(w, CursorShape::Pointer), AppMessage::SetCursor { window, .. } if window == w);
    sends!(peer, conn.set_cursor_image(w, 2, 2, 1.0, (1, 1), &[0xff; 16]), AppMessage::SetCursor { window, .. } if window == w);
    sends!(peer, conn.set_positioner(popup, positioner(2.0)),
        AppMessage::SetPositioner { window, positioner: p } if window == popup && p == positioner(2.0));
    sends!(peer, conn.commit(w, 2, 2, 1.0, &[7; 16], &[], 3),
        AppMessage::Commit(c) if c.window == w && (c.width, c.height, c.input_serial) == (2, 2, 3) && c.regions.len() == 1
            && matches!(&c.regions[0].source, Source::Inline(p) if p.len() == 16));
    conn.present_at(1234);
    sends!(peer, conn.commit(w, 2, 2, 2.0, &[7; 16], &[pw_libap::Rect { x: 1, y: 1, width: 1, height: 1 }], 4),
        AppMessage::Commit(c) if c.pts_us == 1234 && c.scale == 2.0 && c.regions.len() == 1 && (c.regions[0].x, c.regions[0].width) == (1, 1));

    let memory = SharedBuffer::new(64).unwrap();
    let buffer = sends!(peer, conn.add_buffer(memory.fd()), AppMessage::AddBuffer { gpu: None, .. });
    assert_eq!(peer.fds.drain(..).count(), 1, "the buffer's descriptor rides with it");
    let shared = Region { x: 0, y: 0, width: 2, height: 2, source: Source::Shared { buffer, offset: 0, stride: 8 } };
    sends!(peer, conn.commit_regions(w, 2, 2, 1.0, vec![shared.clone()], 5),
        AppMessage::Commit(c) if c.regions == [shared.clone()] && c.input_serial == 5);
    // Draft 38: the buffer is the picture, the damage's pixels found in it.
    let whole = Source::Shared { buffer, offset: 8, stride: 16 };
    let damaged = Region { x: 1, y: 1, width: 1, height: 1, source: Source::Shared { buffer, offset: 8 + 16 + 4, stride: 16 } };
    sends!(peer, conn.commit_buffer(w, 2, 2, 1.0, whole.clone(), &[pw_libap::Rect { x: 1, y: 1, width: 1, height: 1 }], 6),
        AppMessage::Commit(c) if c.whole == Some(whole.clone()) && c.regions == [damaged.clone()] && c.input_serial == 6);
    assert_eq!(conn.gpu_formats(), [offered()]);
    let gpu = GpuBuffer { width: 4, height: 4, format: PixelFormat::Bgrx8888, layout: 0, planes: vec![GpuPlane { offset: 0, stride: 16 }] };
    let gpu_buffer = sends!(peer, conn.add_gpu_buffer(gpu.clone(), &[memory.fd()]),
        AppMessage::AddBuffer { gpu: Some(g), .. } if g == gpu);
    assert_eq!(peer.fds.drain(..).count(), 1, "one descriptor a plane");
    sends!(peer, conn.remove_buffer(gpu_buffer), AppMessage::RemoveBuffer { buffer } if buffer == gpu_buffer);

    sends!(peer, conn.a11y_update(w, A11yUpdate::default(), 6), AppMessage::A11yUpdate { window, input_serial: 6, .. } if window == w);
    sends!(peer, conn.announce(w, "Saved", true), AppMessage::A11yAnnounce { window, text, assertive: true } if window == w && text == "Saved");
    let stream =
        sends!(peer, conn.open_audio(Some(w), 48_000, 2, "music"), AppMessage::AudioOpen(o) if o.rate == 48_000 && o.channels == 2);
    sends!(peer, conn.write_audio(stream, 10_000, &[0.25; 960]), AppMessage::AudioData { stream: s, .. } if s == stream);
    sends!(peer, conn.close_audio(stream), AppMessage::AudioClose { stream: s } if s == stream);
    let mic = sends!(peer, conn.open_microphone(), AppMessage::MicrophoneOpen { .. });
    sends!(peer, conn.close_microphone(mic), AppMessage::MicrophoneClose { stream } if stream == mic);
    sends!(peer, conn.register_shortcut(4, "KeyK", 1, "Search"),
        AppMessage::RegisterShortcut { id: 4, code, modifiers: 1, description } if code == "KeyK" && description == "Search");
    sends!(peer, conn.unregister_shortcut(4), AppMessage::UnregisterShortcut { id: 4 });
    sends!(peer, conn.notify(8, "Done", "It built", 1), AppMessage::Notify { id: 8, summary, body, urgency: 1 } if summary == "Done" && body == "It built");
    sends!(peer, conn.close_notification(8), AppMessage::CloseNotification { id: 8 });
    let status = pw_libap::status_report("state=working").unwrap();
    sends!(peer, conn.set_window_status(w, &status), AppMessage::SetWindowStatus { window, .. } if window == w);
    let dark = Theme { color_scheme: pw_libap::ColorScheme::Dark as i32, ..Default::default() };
    sends!(peer, conn.set_theme(dark.clone()), AppMessage::SetTheme(t) if *t == dark);
    sends!(peer, conn.watch_trees(true), AppMessage::A11yWatch { on: true });
    sends!(
        peer,
        conn.act_on(77, A11yAction::Click { node: 2 }),
        AppMessage::A11yActOn { window: 77, action: A11yAction::Click { node: 2 } }
    );
    let list = control::ControlRequest { id: 3, command: Some(control::control_request::Command::ListWindows(control::ListWindows {})) };
    sends!(peer, conn.host_control(list.clone()), AppMessage::HostControl(r) if r == list);
    let capture = sends!(peer, conn.open_capture(), AppMessage::CaptureOpen { desktop: false, .. });
    sends!(peer, conn.close_capture(capture), AppMessage::CaptureClose { stream } if stream == capture);
    let either = sends!(peer, conn.open_capture_or_desktop(), AppMessage::CaptureOpen { desktop: true, stream } if stream != capture);
    sends!(peer, conn.close_capture(either), AppMessage::CaptureClose { stream } if stream == either);
    sends!(peer, conn.capture_picked(5, 99), AppMessage::CapturePicked { request: 5, window: 99, desktop: false });
    sends!(peer, conn.capture_picked_desktop(6), AppMessage::CapturePicked { request: 6, window: 0, desktop: true });
    sends!(peer, conn.decide_capability("org.example.Rec", Capability::Microphone, true),
        AppMessage::DecideCapability { app_id, capability: Capability::Microphone, granted: true, .. } if app_id == "org.example.Rec");
    let scope = GrantScope { apps: vec!["org.example.Tool".into()], ..Default::default() };
    sends!(peer, conn.decide_capability_for("org.example.Rec", Capability::WindowControl, false, &scope),
        AppMessage::DecideCapability { granted: false, scope: s, .. } if s == scope);

    let menu = Menu { items: vec![MenuItem { id: 4, label: "Copy".into(), ..Default::default() }] };
    sends!(peer, conn.set_menu_bar(w, menu.clone()), AppMessage::SetMenuBar { window, menu: m } if window == w && m == menu);
    let picture = IconImage { width: 2, height: 1, pixels: vec![0xff; 8].into() };
    sends!(peer, conn.set_window_icon(w, std::slice::from_ref(&picture)),
        AppMessage::SetWindowIcon { window, icon } if window == w && icon.images == [picture]);
    let actions = vec![pw_libap::AppAction { id: "new".into(), label: "New Window".into() }];
    sends!(peer, conn.set_actions(&actions), AppMessage::SetActions { actions: a } if a == actions);
    let anchor = LogicalRect { x: 1.0, y: 2.0, width: 3.0, height: 4.0 };
    sends!(peer, conn.show_menu(w, 7, menu.clone(), anchor, 9),
        AppMessage::ShowMenu { window, menu: 7, items, anchor: a, input_serial: 9 } if window == w && items == menu && a == anchor);
    let field = TextField { enabled: true, before: "hello".into(), ..Default::default() };
    sends!(peer, conn.set_text_field(w, field.clone(), 10), AppMessage::SetTextField { field: f, input_serial: 10, .. } if f == field);
    let area = ScrollArea { id: 1, rect: Some(anchor), ..Default::default() };
    sends!(peer, conn.set_scroll_areas(w, vec![area]), AppMessage::SetScrollAreas { areas, .. } if areas == [area]);
    sends!(
        peer,
        conn.constrain_pointer(w, ConstraintKind::Lock, None),
        AppMessage::PointerConstraint { kind: ConstraintKind::Lock, region: None, .. }
    );
    sends!(peer, conn.warp_pointer(w, 1.5, 2.5), AppMessage::WarpPointer { x, y, .. } if (x, y) == (1.5, 2.5));
    sends!(peer, conn.inhibit_shortcuts(w, true), AppMessage::InhibitShortcuts { inhibit: true, .. });
    sends!(
        peer,
        conn.request_window_state(w, WindowState::Fullscreen, true),
        AppMessage::RequestWindowState { state: WindowState::Fullscreen, on: true, .. }
    );
    sends!(peer, conn.clipboard_offer(Selection::Primary, vec!["text/plain".into()], true),
        AppMessage::ClipboardOffer { selection: Selection::Primary, types, sensitive: true } if types == ["text/plain"]);
    sends!(peer, conn.clipboard_data(11, Some(b"hi".to_vec())), AppMessage::ClipboardData { request: 11, data: Some(d) } if d[..] == b"hi"[..]);
    sends!(peer, conn.clipboard_read(12, Selection::Clipboard, "text/plain"),
        AppMessage::ClipboardRead { request: 12, selection: Selection::Clipboard, mime } if mime == "text/plain");
    sends!(peer, conn.start_drag(w, vec!["text/uri-list".into()], 3, None), AppMessage::StartDrag { types, actions: 3, icon: None, .. } if types == ["text/uri-list"]);
    sends!(peer, conn.drag_feedback(w, Some("text/plain"), 1), AppMessage::DragFeedback { accepted_type, action: 1, .. } if accepted_type == "text/plain");
    sends!(peer, conn.drag_feedback(w, None, 1), AppMessage::DragFeedback { accepted_type, action: 0, .. } if accepted_type.is_empty());
    sends!(peer, conn.finish_drop(w, 2), AppMessage::FinishDrop { action: 2, .. });
    sends!(peer, conn.request_activation_token(13, 21), AppMessage::RequestActivationToken { request: 13, input_serial: 21 });
    sends!(peer, conn.activate(w, "token"), AppMessage::Activate { token, .. } if token == "token");
    sends!(peer, conn.request_attention(w), AppMessage::RequestAttention { window } if window == w);
    sends!(peer, conn.ring_bell(w), AppMessage::RingBell { window } if window == w);
    sends!(peer, conn.request_capability(Capability::Notify, "to say it built"),
        AppMessage::RequestCapability { capability: Capability::Notify, reason, .. } if reason == "to say it built");
    sends!(peer, conn.request_capability_for(Capability::WindowControl, "to tile", &scope),
        AppMessage::RequestCapability { scope: s, .. } if s == scope);
    for window in [popup, dialog, other] {
        sends!(peer, conn.destroy_window(window), AppMessage::DestroyWindow { window: x } if x == window);
    }
    assert!(peer.quiet(), "nothing more");
}

/// What an event should be.
type Wanted = Box<dyn Fn(&Event) -> bool>;

/// An event of this variant whose fields named are these values. Events'
/// variants are non-exhaustive (fields may be added), so the suite matches
/// them rather than building them; the values are taken first.
macro_rules! event {
    ($variant:ident { $($field:ident: $value:expr),* $(,)? }) => {{
        let want = ($($value,)*);
        Box::new(move |e: &Event| match e {
            Event::$variant { $($field,)* .. } => want == ($($field.clone(),)*),
            _ => false,
        }) as Wanted
    }};
}

/// This event exactly.
macro_rules! is {
    ($want:expr) => {{
        let want = $want;
        Box::new(move |e: &Event| *e == want) as Wanted
    }};
}

/// Every message the host sends becomes the event it says.
fn events(conn: &mut Connection, peer: &mut Peer) {
    let geometry = LogicalRect { x: 1.0, y: 2.0, width: 3.0, height: 4.0 };
    let states = WindowStates { fullscreen: true, ..Default::default() };
    let theme = Theme { color_scheme: pw_libap::ColorScheme::Dark as i32, ..Default::default() };
    let settings = AccessibilitySettings { sticky_keys: true, ..Default::default() };
    let layout =
        KeyboardLayout { keys: vec![pw_proto::common::KeyLevels { code: "KeyQ".into(), levels: vec!["a".into()], dead: vec![false] }] };
    let samples = Bytes::from(vec![0u8; 480 * 4]);
    let pending = PendingCapability {
        app_id: "org.example.Rec".into(),
        capability: Capability::Microphone,
        reason: "to record".into(),
        scope: GrantScope::default(),
        program: "rec".into(),
        allowed_for: String::new(),
    };
    let candidate = CaptureCandidate { window: 4, title: "Doc".into(), app_id: "org.example.Doc".into() };
    let reply =
        control::ControlReply { id: 3, result: Some(control::control_reply::Result::Windows(control::WindowList { windows: vec![] })) };
    let pixels = Bytes::from(vec![9u8; 2 * 2 * 4]);
    let pairs: Vec<(HostMessage, Wanted)> = vec![
        (
            HostMessage::Configure { window: 1, width: 640, height: 480, scale: 1.5, states },
            event!(Configure { window: 1, width: 640, height: 480, scale: 1.5, states: states }),
        ),
        (HostMessage::FrameDone { window: 2 }, event!(FrameDone { window: 2 })),
        (
            HostMessage::Input { window: 3, serial: 4, event: InputEvent::PointerMotion { x: 5.0, y: 6.0 }, seat: 7 },
            event!(Input { window: 3, serial: 4, event: InputEvent::PointerMotion { x: 5.0, y: 6.0 }, seat: 7 }),
        ),
        (HostMessage::SeatsChanged(vec![Seat { id: 1, name: "Sam".into() }]), is!(Event::Seats(vec![Seat { id: 1, name: "Sam".into() }]))),
        (HostMessage::CloseRequested { window: 8 }, event!(CloseRequested { window: 8 })),
        (HostMessage::CommitCopied { window: 9 }, event!(CommitCopied { window: 9 })),
        (
            HostMessage::A11yAction { window: 10, action: A11yAction::Focus { node: 11 } },
            event!(A11yAction { window: 10, action: A11yAction::Focus { node: 11 } }),
        ),
        (HostMessage::A11yResync { window: 12 }, event!(A11yResync { window: 12 })),
        (HostMessage::Theme(Box::new(theme.clone())), is!(Event::Theme(Box::new(theme)))),
        (HostMessage::AccessibilitySettings(settings), is!(Event::AccessibilitySettings(settings))),
        (HostMessage::KeyboardLayout(layout.clone()), is!(Event::KeyboardLayout(layout.clone()))),
        (
            HostMessage::SeatKeyboardLayout { seat: 2, layout: layout.clone() },
            event!(SeatKeyboardLayout { seat: 2, layout: layout.clone() }),
        ),
        (HostMessage::PopupConfigured { window: 13, geometry }, event!(PopupConfigured { window: 13, geometry: geometry })),
        (HostMessage::MenuChosen { window: 14, menu: 15, item: 16 }, event!(MenuChosen { window: 14, menu: 15, item: 16 })),
        (HostMessage::MenuClosed { window: 17, menu: 18 }, event!(MenuClosed { window: 17, menu: 18 })),
        (HostMessage::MenuBarChosen { window: 17, item: 18 }, event!(MenuBarChosen { window: 17, item: 18 })),
        (
            HostMessage::ActionInvoked { action: "new".into(), token: "t".into() },
            event!(ActionInvoked { action: "new".to_string(), token: "t".to_string() }),
        ),
        (HostMessage::PointerConstraintChanged { window: 19, active: true }, event!(PointerConstraintChanged { window: 19, active: true })),
        (
            HostMessage::ClipboardOffered { selection: Selection::Primary, types: vec!["text/plain".into()] },
            event!(ClipboardOffered { selection: Selection::Primary, types: vec!["text/plain".into()] }),
        ),
        (
            HostMessage::ClipboardRequest { request: 20, selection: Selection::Clipboard, mime: "text/html".into() },
            event!(ClipboardRequest { request: 20, selection: Selection::Clipboard, mime: "text/html".into() }),
        ),
        (
            HostMessage::ClipboardContents { request: 21, data: Some(Bytes::from_static(b"hi")) },
            event!(ClipboardContents { request: 21, data: Some(b"hi".to_vec()) }),
        ),
        (HostMessage::ClipboardContents { request: 22, data: None }, event!(ClipboardContents { request: 22, data: None })),
        (
            HostMessage::ActivationToken { request: 23, token: Some("t".into()) },
            event!(ActivationToken { request: 23, token: Some("t".into()) }),
        ),
        (
            HostMessage::CapabilityResult { capability: Capability::Notify, granted: true },
            event!(CapabilityResult { capability: Capability::Notify, granted: true }),
        ),
        (
            HostMessage::A11yGeometryRequest { window: 24, nodes: vec![25, 26] },
            event!(A11yGeometryRequest { window: 24, nodes: vec![25, 26] }),
        ),
        (
            HostMessage::MicrophoneData { stream: 27, pts_us: 28, samples: samples.clone() },
            event!(Microphone { stream: 27, pts_us: 28, samples: samples }),
        ),
        (
            HostMessage::MicrophoneEnded { stream: 29, reason: "revoked".into() },
            event!(MicrophoneEnded { stream: 29, reason: "revoked".into() }),
        ),
        (HostMessage::CapabilitiesPending(vec![pending.clone()]), is!(Event::CapabilitiesPending(vec![pending]))),
        (HostMessage::ShortcutActivated { id: 30 }, event!(ShortcutActivated { id: 30 })),
        (HostMessage::ShortcutRefused { id: 31, reason: "taken".into() }, event!(ShortcutRefused { id: 31, reason: "taken".into() })),
        (
            HostMessage::CapturePick { request: 32, app_id: "org.example.Rec".into(), windows: vec![candidate.clone()], desktop: true },
            event!(CapturePick { request: 32, app_id: "org.example.Rec".into(), windows: vec![candidate], desktop: true }),
        ),
        (HostMessage::CaptureStarted { stream: 33, title: "Doc".into() }, event!(CaptureStarted { stream: 33, title: "Doc".into() })),
        (
            HostMessage::CaptureFrame { stream: 34, width: 2, height: 2, pixels: pixels.clone() },
            event!(CaptureFrame { stream: 34, width: 2, height: 2, pixels: pixels }),
        ),
        (
            HostMessage::CaptureEnded { stream: 35, reason: "closed".into(), desktop: true },
            event!(CaptureEnded { stream: 35, reason: "closed".into(), desktop: true }),
        ),
        (HostMessage::HostControlReply(reply.clone()), is!(Event::HostControlReply(reply))),
        (
            HostMessage::A11yTreeOf { window: 36, app_id: "org.example.Doc".into(), update: A11yUpdate::default() },
            event!(A11yTreeOf { window: 36, app_id: "org.example.Doc".into(), update: A11yUpdate::default() }),
        ),
        (HostMessage::A11yWatchEnded { reason: "revoked".into() }, event!(A11yWatchEnded { reason: "revoked".into() })),
        (
            HostMessage::NotificationClosed { id: 37, activated: true, reason: "clicked".into() },
            event!(NotificationClosed { id: 37, activated: true, reason: "clicked".into() }),
        ),
        (
            HostMessage::DragEntered { window: 38, x: 1.0, y: 2.0, types: vec!["text/plain".into()], actions: 3 },
            event!(DragEntered { window: 38, x: 1.0, y: 2.0, types: vec!["text/plain".into()], actions: 3 }),
        ),
        (HostMessage::DragMotion { window: 39, x: 3.0, y: 4.0 }, event!(DragMotion { window: 39, x: 3.0, y: 4.0 })),
        (HostMessage::DragLeft { window: 40 }, event!(DragLeft { window: 40 })),
        (HostMessage::Dropped { window: 41, x: 5.0, y: 6.0, action: 2 }, event!(Dropped { window: 41, x: 5.0, y: 6.0, action: 2 })),
        (HostMessage::DragEnded { action: 1 }, event!(DragEnded { action: 1 })),
    ];
    for (msg, want) in pairs {
        let what = format!("{msg:?}");
        peer.send(msg);
        let got = conn.wait_event(Duration::from_secs(5));
        assert!(got.as_ref().is_some_and(&want), "after {what}: {got:?}");
    }
    // An answer in parts (draft 46) is one event, joined; parts of another
    // answer between them don't mix.
    let part = |request, b: u8| HostMessage::ClipboardPart { request, data: Bytes::from(vec![b; records::CLIPBOARD_PART]) };
    peer.send(part(42, 1));
    peer.send(part(43, 7));
    peer.send(part(42, 2));
    peer.send(HostMessage::ClipboardContents { request: 42, data: Some(Bytes::from_static(b"end")) });
    let got = conn.wait_event(Duration::from_secs(5));
    let mut want = vec![1; records::CLIPBOARD_PART];
    want.extend(vec![2; records::CLIPBOARD_PART]);
    want.extend_from_slice(b"end");
    assert!(matches!(&got, Some(Event::ClipboardContents { request: 42, data: Some(d), .. }) if *d == want), "joined");
    peer.send(HostMessage::ClipboardContents { request: 43, data: None });
    let got = conn.wait_event(Duration::from_secs(5));
    assert!(matches!(got, Some(Event::ClipboardContents { request: 43, data: None, .. })), "missing, parts dropped: {got:?}");
    assert_eq!(conn.poll_event(), None, "nothing more");
}

/// Arguments libap refuses itself: an error, and nothing sent.
fn refused(conn: &mut Connection, peer: &mut Peer) {
    let w = sends!(peer, conn.create_window("Refusals", 10, 10), AppMessage::CreateWindow(_));
    let invalid = |r: Result<(), Error>, what: &str| assert!(matches!(r, Err(Error::Invalid(_))), "{what}: {r:?}");
    invalid(conn.set_app_id(w, &"a".repeat(records::MAX_NAME + 1)), "a long app id");
    invalid(conn.commit(w, 2, 2, 1.0, &[0; 15], &[], 0), "pixels short of the size");
    invalid(conn.open_audio(None, 44_100, 2, "cd").map(drop), "a rate the protocol doesn't carry");
    invalid(conn.open_audio(None, 48_000, 6, "surround").map(drop), "six channels");
    invalid(conn.write_audio(999, 0, &[0.0; 2]), "an unknown stream");
    let stream = sends!(peer, conn.open_audio(None, 48_000, 2, "stereo"), AppMessage::AudioOpen(_));
    invalid(conn.write_audio(stream, 0, &[0.0; 3]), "half a frame");
    invalid(conn.set_cursor_image(w, 0, 0, 1.0, (0, 0), &[]), "an empty cursor");
    invalid(conn.set_cursor_image(w, 2, 2, 1.0, (5, 5), &[0; 16]), "a hotspot outside");
    invalid(conn.set_positioner(w, Positioner::default()), "a positioner with no anchor");
    let memory = SharedBuffer::new(64).unwrap();
    let gpu = |format, planes: usize| GpuBuffer {
        width: 4,
        height: 4,
        format,
        layout: 0,
        planes: vec![GpuPlane { offset: 0, stride: 16 }; planes],
    };
    let fd = memory.fd();
    invalid(conn.add_gpu_buffer(gpu(PixelFormat::Bgrx8888, 0), &[]).map(drop), "no planes");
    invalid(conn.add_gpu_buffer(gpu(PixelFormat::Bgrx8888, 2), &[fd]).map(drop), "a descriptor short");
    invalid(conn.add_gpu_buffer(gpu(PixelFormat::Bgra8888Premultiplied, 1), &[fd]).map(drop), "a format not offered");
    assert!(peer.quiet(), "nothing sent for any of them");
    // Too long to connect with: refused before connecting.
    let long = "a".repeat(records::MAX_NAME + 1);
    let r = Connection::connect_to(Path::new("/nonexistent"), &long);
    assert!(matches!(r, Err(Error::Invalid(_))), "a long app id: {:?}", r.err());
}

/// Arguments past the protocol's limits: refused or cut by libap, never
/// sent as something the host's decoder refuses (which would cost the app
/// its connection). Returns what got through.
fn limits(conn: &mut Connection, peer: &mut Peer) -> Vec<String> {
    let w = sends!(peer, conn.create_window("Limits", 10, 10), AppMessage::CreateWindow(_));
    let mut bad = Vec::new();
    let long = "a".repeat(records::MAX_NAME + 1);
    let many = |n: usize| (0..n).map(|i| format!("type/{i}")).collect::<Vec<_>>();
    let items = |n: u32| Menu { items: (0..n).map(|id| MenuItem { id, label: "x".into(), ..Default::default() }).collect() };
    let icon = |side: u32| IconImage { width: side, height: side, pixels: vec![0; (side * side * 4) as usize].into() };
    let action = |id: &str| pw_libap::AppAction { id: id.into(), label: "A".into() };
    type Try<'a> = (&'a str, Box<dyn FnOnce(&mut Connection) -> Result<(), Error>>);
    let tries: Vec<Try> = vec![
        ("a title too long", Box::new(move |c| c.set_title(w, &"t".repeat(records::MAX_TITLE + 1)))),
        ("a new window's title too long", Box::new(|c| c.create_window(&"t".repeat(records::MAX_TITLE + 1), 1, 1).map(drop))),
        (
            "a new window's app id too long",
            Box::new({
                let long = long.clone();
                move |c| c.create(pw_libap::NewWindow { width: 1, height: 1, app_id: long, ..Default::default() }).map(drop)
            }),
        ),
        (
            "a popup with no anchor",
            Box::new(move |c| c.create_popup(w, Positioner { width: 2.0, height: 2.0, ..Default::default() }, false).map(drop)),
        ),
        ("a scale of zero", Box::new(move |c| c.commit(w, 1, 1, 0.0, &[0; 4], &[], 0))),
        ("a scale not a number", Box::new(move |c| c.commit_regions(w, 1, 1, f64::NAN, vec![], 0))),
        ("a whole buffer that's inline", Box::new(move |c| c.commit_buffer(w, 1, 1, 1.0, Source::Inline(Bytes::new()), &[], 0))),
        (
            "too many clipboard types",
            Box::new(move |c| c.clipboard_offer(Selection::Clipboard, many(records::MAX_CLIPBOARD_TYPES + 1), false)),
        ),
        (
            "a clipboard type too long",
            Box::new({
                let long = long.clone();
                move |c| c.clipboard_offer(Selection::Clipboard, vec![long], false)
            }),
        ),
        ("the drag selection offered", Box::new(move |c| c.clipboard_offer(Selection::Drag, vec!["text/plain".into()], false))),
        (
            "a clipboard read's type too long",
            Box::new({
                let long = long.clone();
                move |c| c.clipboard_read(1, Selection::Clipboard, &long)
            }),
        ),
        ("too many drag types", Box::new(move |c| c.start_drag(w, many(records::MAX_CLIPBOARD_TYPES + 1), 1, None))),
        ("drag actions beyond the three", Box::new(move |c| c.start_drag(w, vec!["text/plain".into()], 0xff, None))),
        ("a drop's action beyond the three", Box::new(move |c| c.finish_drop(w, 0xff))),
        ("too many menu items", Box::new(move |c| c.set_menu_bar(w, items(records::MAX_MENU_ITEMS as u32 + 1)))),
        ("too many icon pictures", Box::new(move |c| c.set_window_icon(w, &vec![icon(1); records::MAX_ICON_IMAGES + 1]))),
        ("an icon picture too big", Box::new(move |c| c.set_window_icon(w, &[icon(records::MAX_ICON_SIDE + 1)]))),
        ("too many actions", Box::new(move |c| c.set_actions(&(0..17).map(|i| action(&i.to_string())).collect::<Vec<_>>()))),
        ("an action without a label", Box::new(move |c| c.set_actions(&[pw_libap::AppAction { id: "a".into(), label: String::new() }]))),
        ("actions with one id", Box::new(move |c| c.set_actions(&[action("a"), action("a")]))),
        (
            "an icon picture short of its pixels",
            Box::new(move |c| c.set_window_icon(w, &[IconImage { width: 2, height: 2, pixels: vec![0; 15].into() }])),
        ),
        (
            "too many items in a shown menu",
            Box::new(move |c| {
                c.show_menu(w, 1, items(records::MAX_MENU_ITEMS as u32 + 1), LogicalRect { x: 0.0, y: 0.0, width: 1.0, height: 1.0 }, 0)
            }),
        ),
        (
            "surrounding text too long",
            Box::new(move |c| c.set_text_field(w, TextField { before: "s".repeat(records::MAX_SURROUNDING + 1), ..Default::default() }, 0)),
        ),
        (
            "too many scroll areas",
            Box::new(move |c| {
                c.set_scroll_areas(w, (0..=records::MAX_SCROLL_AREAS as u32).map(|id| ScrollArea { id, ..Default::default() }).collect())
            }),
        ),
        (
            "a pointer region of negative size",
            Box::new(move |c| {
                c.constrain_pointer(w, ConstraintKind::Confine, Some(LogicalRect { x: 0.0, y: 0.0, width: -1.0, height: 1.0 }))
            }),
        ),
        ("a warp to nowhere", Box::new(move |c| c.warp_pointer(w, f64::NAN, 0.0))),
        (
            "a key code too long",
            Box::new({
                let long = long.clone();
                move |c| c.register_shortcut(1, &long, 0, "x")
            }),
        ),
        ("a notification's summary too long", Box::new(move |c| c.notify(1, &"s".repeat(64 << 10), "", 1))),
        ("a notification's urgency beyond critical", Box::new(move |c| c.notify(1, "s", "", 9))),
        (
            "an audio stream's name too long",
            Box::new({
                let long = long.clone();
                move |c| c.open_audio(None, 48_000, 1, &long).map(drop)
            }),
        ),
        ("an announcement too long", Box::new(move |c| c.announce(w, &"a".repeat(64 << 10), false))),
        (
            "a decision for an app id too long",
            Box::new({
                let long = long.clone();
                move |c| c.decide_capability(&long, Capability::Notify, true)
            }),
        ),
        ("a request for no capability", Box::new(move |c| c.request_capability(Capability::Unspecified, "nothing"))),
        (
            "a theme's font of negative size",
            Box::new(move |c| {
                c.set_theme(Theme {
                    interface_font: Some(pw_proto::common::Font { family: "Sans".into(), size: -1.0, ..Default::default() }),
                    ..Default::default()
                })
            }),
        ),
    ];
    for (what, call) in tries {
        let result = call(conn);
        if result.is_ok() || !peer.quiet() {
            match peer.recv_after(result.is_ok()) {
                Ok(_) => {}
                Err(e) => bad.push(format!("{what}: sent {e}")),
            }
        }
    }
    bad
}

impl Peer {
    /// What a call sent, if it said it sent anything (an error with nothing
    /// sent is fine).
    fn recv_after(&mut self, sent: bool) -> Result<(), String> {
        if !sent {
            return Err("an error, yet sent something".into());
        }
        self.recv().map(drop)
    }
}

/// The host goes: the app is told, told again if it asks again, and its
/// calls fail rather than panic.
fn host_goes(host: &Host) {
    let (mut conn, peer) = host.connect("org.example.Gone");
    drop(peer);
    assert_eq!(conn.wait_event(Duration::from_secs(5)), Some(Event::Disconnected));
    let asked = Instant::now();
    assert_eq!(conn.wait_event(Duration::from_secs(2)), Some(Event::Disconnected), "asked again, told again");
    assert!(asked.elapsed() < Duration::from_secs(1), "told at once: {:?}", asked.elapsed());
    assert_eq!(conn.poll_event(), Some(Event::Disconnected), "and again, without waiting");
    let mut failed = false;
    for _ in 0..10 {
        failed |= conn.create_window("After", 1, 1).is_err();
    }
    assert!(failed, "writing to a host that's gone fails");
}

/// What the host sends that libap can't read ends the connection, told.
fn garbage(host: &Host) {
    let (conn, mut peer) = host.connect("org.example.Garbage");
    peer.stream.write_all(&[3, 0xff, 0xff, 0xff]).unwrap();
    assert_eq!(conn.wait_event(Duration::from_secs(5)), Some(Event::Disconnected), "a malformed message");

    let (conn, mut peer) = host.connect("org.example.Huge");
    // A length beyond the host message limit (a varint of 16 MB).
    peer.stream.write_all(&[0x80, 0x80, 0x80, 0x08]).unwrap();
    assert_eq!(conn.wait_event(Duration::from_secs(5)), Some(Event::Disconnected), "a message past the limit");

    let (conn, mut peer) = host.connect("org.example.Invalid");
    // Well formed, but a capture frame whose pixels don't fill it.
    peer.send(HostMessage::CaptureFrame { stream: 1, width: 4, height: 4, pixels: Bytes::from_static(&[0; 4]) });
    assert_eq!(conn.wait_event(Duration::from_secs(5)), Some(Event::Disconnected), "a message the decoder refuses");
}

/// Connecting to a host that isn't there, or that refuses.
fn refusing(host: &Host, dir: &Path) {
    let r = Connection::connect_to(&dir.join("nobody"), "org.example.Alone");
    assert!(matches!(r, Err(Error::Io(_))), "no socket: {:?}", r.err());

    let path = host.path.clone();
    let app = thread::spawn(move || {
        let started = Instant::now();
        (Connection::connect_to(&path, "org.example.Closed").err(), started.elapsed())
    });
    drop(host.accept());
    let (err, took) = app.join().unwrap();
    assert!(matches!(err, Some(Error::Refused)), "closed before the welcome: {err:?}");
    assert!(took < Duration::from_secs(2), "told at once, not on the timeout: {took:?}");

    let path = host.path.clone();
    let app = thread::spawn(move || Connection::connect_to(&path, "org.example.Old").err());
    let mut peer = host.accept();
    peer.recv().unwrap();
    peer.send(HostMessage::Welcome { version: VERSION + 1, gpu_formats: vec![] });
    let err = app.join().unwrap();
    assert!(matches!(err, Some(Error::Refused)), "another draft: {err:?}");
}

#[test]
fn libap_sends_and_reads_every_message_and_takes_every_error_path() {
    let dir = dir("pwlibap");
    let names = Arc::new(Names::load());
    let seen = Arc::new(Mutex::new(BTreeSet::new()));
    let host = Host::new(&dir, "host.sock", names.clone(), seen.clone());

    let (mut conn, mut peer) = host.connect("org.example.Conformance");
    calls(&mut conn, &mut peer);
    events(&mut conn, &mut peer);
    refused(&mut conn, &mut peer);
    let bad = limits(&mut conn, &mut peer);
    host_goes(&host);
    garbage(&host);
    refusing(&host, &dir);

    let seen = seen.lock().unwrap();
    let missing: Vec<_> =
        names.all().into_iter().filter(|m| m.starts_with("ap.") && !seen.contains(m) && !NOT_LIBAPS.iter().any(|(n, _)| n == m)).collect();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(bad.is_empty(), "libap sent what the host refuses:\n  {}", bad.join("\n  "));
    assert!(missing.is_empty(), "AP messages libap's suite never saw cross: {missing:?}");
}

/// A host that never answers: refused once the wait is over.
#[test]
fn a_host_that_never_answers_is_a_refusal_in_time() {
    let dir = dir("pwlibapsilent");
    let names = Arc::new(Names::load());
    let host = Host::new(&dir, "host.sock", names, Arc::default());
    let path = host.path.clone();
    let app = thread::spawn(move || {
        let started = Instant::now();
        (Connection::connect_to(&path, "org.example.Waiting").err(), started.elapsed())
    });
    let _peer = host.accept();
    let (err, took) = app.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(matches!(err, Some(Error::Refused)), "{err:?}");
    assert!(took >= pw_libap::CONNECT_TIMEOUT && took < pw_libap::CONNECT_TIMEOUT + Duration::from_secs(2), "{took:?}");
}

/// A C program built against libap's static library in `dir`, or None
/// (skipped) without a C compiler or the library.
fn c_program(dir: &Path, name: &str, code: &str) -> Option<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf();
    let lib = root.join("target/debug/libpw_libap.a");
    if !lib.exists() || std::process::Command::new("cc").arg("--version").output().is_err() {
        println!("libap: no cc or no target/debug/libpw_libap.a (cargo build -p pw-libap): skipped");
        return None;
    }
    let source = dir.join(format!("{name}.c"));
    std::fs::write(&source, code).unwrap();
    let program = dir.join(name);
    let built = std::process::Command::new("cc")
        .args(["-std=c11", "-Wall", "-I"])
        .arg(root.join("lib/ap/include"))
        .arg(&source)
        .arg(&lib)
        .args(["-lpthread", "-ldl", "-lm", "-o"])
        .arg(&program)
        .output()
        .unwrap();
    assert!(built.status.success(), "{}", String::from_utf8_lossy(&built.stderr));
    Some(program)
}

/// Draft 38 from C: a memory buffer shared and committed whole with damage,
/// and a GPU buffer committed whole (as SDL's driver does at every swap).
#[test]
fn a_c_app_commits_whole_buffers() {
    let dir = dir("pwlibapw");
    let code = r#"#define _GNU_SOURCE
#include <stdio.h>
#include <unistd.h>
#include <sys/mman.h>
#include <pw_ap.h>
int main(void) {
    struct PwApConnection *conn = pw_ap_connect("org.example.Whole");
    if (!conn) { puts("no connection"); return 2; }
    uint32_t window = pw_ap_create_window(conn, "Whole", 4, 4);
    int fd = memfd_create("whole", 0);
    if (ftruncate(fd, 4096) != 0) return 3;
    uint32_t buffer = pw_ap_add_buffer(conn, fd);
    struct PwApRect damage = { 1, 2, 2, 1 };
    int failed = !window || !buffer || pw_ap_commit_buffer(conn, window, buffer, 64, 32, 4, 4, 1.0, &damage, 1, 7) != 0;
    uint32_t offset = 0, stride = 16;
    uint32_t gpu = pw_ap_add_gpu_buffer(conn, 4, 4, 0, 0, 1, &fd, &offset, &stride);
    failed |= !gpu || pw_ap_commit_gpu(conn, window, gpu, 4, 4, 1.0, NULL, 0, 8) != 0;
    failed |= pw_ap_add_buffer(conn, -1) != 0;
    printf("failed: %d (%s)\n", failed, pw_ap_last_error());
    pw_ap_disconnect(conn);
    return failed;
}
"#;
    let Some(program) = c_program(&dir, "whole", code) else { return };
    let names = Arc::new(Names::load());
    let host = Host::new(&dir, "host.sock", names, Arc::default());
    let child =
        std::process::Command::new(&program).env("POST_WAYLAND_SOCKET", &host.path).stdout(std::process::Stdio::piped()).spawn().unwrap();
    let mut peer = host.accept();
    peer.recv().unwrap();
    peer.send(HostMessage::Welcome { version: VERSION, gpu_formats: vec![offered()] });
    let mut got = Vec::new();
    while let Ok(m) = peer.recv() {
        got.push(m);
    }
    let out = child.wait_with_output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(out.status.success(), "{:?}: {}", out.status, String::from_utf8_lossy(&out.stdout));
    let commits: Vec<_> = got.iter().filter_map(|m| if let AppMessage::Commit(c) = m { Some(c) } else { None }).collect();
    assert_eq!(commits.len(), 2, "{got:?}");
    let (memory, gpu) = (commits[0], commits[1]);
    let Some(Source::Shared { buffer, offset: 64, stride: 32 }) = memory.whole else { panic!("{memory:?}") };
    // Row 2 at 64 + 2 * 32, pixel 1 at 4 bytes a pixel.
    let damaged = Region { x: 1, y: 2, width: 2, height: 1, source: Source::Shared { buffer, offset: 64 + 64 + 4, stride: 32 } };
    assert_eq!((memory.regions.as_slice(), memory.input_serial), (&[damaged][..], 7));
    let Some(Source::Gpu { x: 0, y: 0, .. }) = gpu.whole else { panic!("{gpu:?}") };
    assert_eq!((gpu.regions.len(), gpu.regions[0].width, gpu.regions[0].height, gpu.input_serial), (1, 4, 4, 8), "no damage: all of it");
}

/// A C app (which, unlike a Rust one, doesn't ignore SIGPIPE) writing to a
/// host that went away gets an error, not killed by the signal.
#[test]
fn a_c_app_writing_to_a_host_that_went_gets_an_error_not_sigpipe() {
    let dir = dir("pwlibapc");
    let code = r#"#define _GNU_SOURCE
#include <signal.h>
#include <stdio.h>
#include <sys/mman.h>
#include <pw_ap.h>
int main(void) {
    /* As a C program starts, whatever its parent ignored. */
    struct sigaction was;
    sigaction(SIGPIPE, NULL, &was);
    printf("inherited ignored: %d\n", was.sa_handler == SIG_IGN);
    signal(SIGPIPE, SIG_DFL);
    struct PwApConnection *conn = pw_ap_connect("org.example.Gone");
    if (!conn) { puts("no connection"); return 2; }
    struct PwApEvent event = { .size = sizeof event };
    /* Wait for the host to go, then write. */
    while (pw_ap_next_event(conn, &event, 5000) > 0 && event.kind != PwApEventDisconnected) {}
    int failed = 0;
    for (int i = 0; i < 10; i++) failed |= pw_ap_set_title(conn, 1, "after") != 0;
    printf("a title: %s\n", pw_ap_last_error());
    /* Sharing a buffer sends with its descriptor, another way out. */
    int fd = memfd_create("gone", 0);
    uint32_t offset = 0, stride = 16;
    failed &= pw_ap_add_gpu_buffer(conn, 4, 4, 0, 0, 1, &fd, &offset, &stride) == 0;
    printf("a buffer: %s\n", pw_ap_last_error());
    printf("failed: %d\n", failed);
    pw_ap_disconnect(conn);
    return failed ? 0 : 1;
}
"#;
    let Some(program) = c_program(&dir, "gone", code) else { return };
    let names = Arc::new(Names::load());
    let host = Host::new(&dir, "host.sock", names, Arc::default());
    let child =
        std::process::Command::new(&program).env("POST_WAYLAND_SOCKET", &host.path).stdout(std::process::Stdio::piped()).spawn().unwrap();
    let mut peer = host.accept();
    peer.recv().unwrap();
    peer.send(HostMessage::Welcome { version: VERSION, gpu_formats: vec![offered()] });
    drop(peer);
    let out = child.wait_with_output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(out.status.signal(), None, "killed by a signal (13 is SIGPIPE): {:?}", out.status);
    assert!(out.status.success(), "{:?}: {}", out.status, String::from_utf8_lossy(&out.stdout));
}
