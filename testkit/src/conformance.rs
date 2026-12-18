//! The conformance suite, v0 (Stage 1 gate): every AP and VP message and
//! every lifecycle transition, checked against the host.
//!
//! Each case drives the host through a [`Harness`] and checks what it sends
//! back. The harness records every message that crosses in either direction
//! by its schema name (the envelope's oneof field, read through the schema's
//! descriptors), so [`coverage`] can show the suite exercises every message
//! the schema defines, not just the ones someone remembered.
//!
//! v0 runs against the host's core (`pw_session`, with test ports): the
//! layer every host must agree on. Transport-level messages (frame symbols)
//! are the transport's and covered by its own tests.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

use bytes::Bytes;
use prost::Message as _;
use pw_frame::Uncompressed;
use pw_proto::{
    Message, VERSION, ap,
    common::{
        A11yAction, A11yNode, A11yUpdate, AccessibilitySettings, Capability, ColorScheme, ConstraintKind, InputEvent, Key as KeyEvent,
        KeyLevels, KeyboardLayout, Menu, MenuItem, Modifiers, PixelFormat, Positioner, Rect, ScrollArea, ScrollMode, Selection, TextCaret,
        TextEdit, TextField, Theme, WindowRole,
    },
    vp,
};
use pw_session::{AppId, Effect, Event, Session, ViewerId};
use pw_windows::SharedMemory;

/// Messages the host core doesn't produce: (name, why, where it's covered).
pub const ELSEWHERE: &[(&str, &str)] = &[
    ("vp.HostDatagram.symbol", "frames cut into symbols by the transport adapter: modules/transport and testkit/tests/stack.rs"),
    ("vp.HostMessage.path_loss", "the host's lost packets, told by the transport adapter: modules/transport and testkit/tests/web_page.rs"),
];

/// Shared buffers the cases put contents in, as the app's handles would:
/// memory, and GPU buffers (BGRX images, packed, of the given width), read
/// as a GPU adapter would.
#[derive(Clone, Default)]
pub struct Buffers(Rc<RefCell<Contents>>, Rc<RefCell<GpuImages>>, Rc<RefCell<Vec<Vec<u8>>>>);

/// Each buffer's bytes, by app and buffer id.
type Contents = BTreeMap<(AppId, u32), Vec<u8>>;
/// Each GPU buffer's width and pixels, by app and buffer id.
type GpuImages = BTreeMap<(AppId, u32), (u32, Vec<u8>)>;

/// The formats and layouts the harness's host reads GPU buffers in.
pub fn gpu_formats() -> Vec<ap::GpuFormat> {
    vec![ap::GpuFormat { format: PixelFormat::Bgrx8888, layouts: vec![0] }]
}

impl SharedMemory for Buffers {
    fn read(&mut self, app: AppId, buffer: u32, offset: u64, dst: &mut [u8]) -> Result<(), String> {
        let buffers = self.0.borrow();
        let data = buffers.get(&(app, buffer)).ok_or_else(|| format!("no buffer {buffer}"))?;
        let start = usize::try_from(offset).map_err(|e| e.to_string())?;
        let src = data.get(start..start + dst.len()).ok_or("past the end")?;
        dst.copy_from_slice(src);
        Ok(())
    }

    fn stage_gpu(&mut self, app: AppId, buffer: u32, format: PixelFormat, rect: [u32; 4], slot: usize) -> Result<(), String> {
        let images = self.1.borrow();
        let (width, image) = images.get(&(app, buffer)).ok_or_else(|| format!("no GPU buffer {buffer}"))?;
        let ([x, y, w, h], width) = (rect.map(|v| v as usize), *width as usize);
        if format != PixelFormat::Bgrx8888 || x + w > width || (y + h) * width * 4 > image.len() {
            return Err("outside the GPU buffer".into());
        }
        let mut staged = self.2.borrow_mut();
        if slot == 0 {
            staged.clear();
        }
        staged.push((y..y + h).flat_map(|row| image[(row * width + x) * 4..][..w * 4].iter().copied()).collect());
        Ok(())
    }

    fn read_staged(&mut self, slot: usize, offset: u64, dst: &mut [u8]) -> Result<(), String> {
        let staged = self.2.borrow();
        let start = usize::try_from(offset).map_err(|e| e.to_string())?;
        dst.copy_from_slice(staged.get(slot).and_then(|s| s.get(start..start + dst.len())).ok_or("past a staged region")?);
        Ok(())
    }
}

/// Envelope oneof field numbers to names, from the schema's descriptors
/// (also read by the libap suite, `testkit/tests/libap.rs`).
pub struct Names(BTreeMap<String, BTreeMap<i32, String>>);

impl Names {
    pub fn load() -> Self {
        let set = prost_types::FileDescriptorSet::decode(pw_proto::DESCRIPTORS).expect("the schema's descriptors");
        let mut out = BTreeMap::new();
        for file in &set.file {
            let package = file.package().split('.').next().unwrap_or_default().to_string();
            for message in &file.message_type {
                if !["AppMessage", "HostMessage", "ViewerMessage", "HostDatagram", "ViewerDatagram"].contains(&message.name()) {
                    continue;
                }
                let fields = message.field.iter().filter(|f| f.oneof_index.is_some()).map(|f| (f.number(), f.name().to_string())).collect();
                out.insert(format!("{package}.{}", message.name()), fields);
            }
        }
        Names(out)
    }

    /// Every envelope message the schema defines, as "ap.AppMessage.hello".
    pub fn all(&self) -> BTreeSet<String> {
        self.0.iter().flat_map(|(envelope, fields)| fields.values().map(move |f| format!("{envelope}.{f}"))).collect()
    }

    /// The name of an encoded envelope's message (its first field's tag).
    pub fn name(&self, envelope: &str, encoded: &[u8]) -> String {
        let mut tag = 0u64;
        for (i, b) in encoded.iter().take(10).enumerate() {
            tag |= u64::from(b & 0x7f) << (7 * i);
            if b & 0x80 == 0 {
                break;
            }
        }
        let field = (tag >> 3) as i32;
        let name = self.0.get(envelope).and_then(|f| f.get(&field)).cloned().unwrap_or_else(|| format!("#{field}"));
        format!("{envelope}.{name}")
    }
}

type Core = Session<Uncompressed, Buffers, pw_audio::Raw>;

/// The host under test, and what crossed.
pub struct Harness {
    host: Core,
    pub buffers: Buffers,
    now: u64,
    names: Rc<Names>,
    pub seen: BTreeSet<String>,
}

/// A case's verdict.
pub type Verdict = Result<(), String>;

macro_rules! check {
    ($cond:expr, $($why:tt)+) => {
        if !$cond {
            return Err(format!($($why)+));
        }
    };
}

impl Harness {
    fn new(names: Rc<Names>) -> Self {
        let buffers = Buffers::default();
        let host = Session::with_shared_memory(Uncompressed, buffers.clone())
            .with_audio(pw_audio::Raw)
            .with_token_key([7; 32])
            .with_gpu_formats(gpu_formats())
            .with_transfers("/transfers", pw_files::Limits { read_bytes: 4, ..Default::default() })
            .with_file_serving();
        Harness { host, buffers, now: 1_000_000, names, seen: BTreeSet::new() }
    }

    /// Hands the host an event; records what crossed.
    pub fn event(&mut self, event: Event) -> Vec<Effect> {
        match &event {
            Event::FromApp(_, m) => self.record("ap.AppMessage", &m.encode()),
            Event::FromViewer(_, m) => self.record("vp.ViewerMessage", &m.encode()),
            _ => {}
        }
        self.now += 1_000;
        let out = self.host.handle_at(event, self.now);
        for e in &out {
            match e {
                Effect::ToApp(_, m) => self.record("ap.HostMessage", &m.encode()),
                Effect::ToViewer(_, m) | Effect::PassBuffer { msg: m, .. } => self.record("vp.HostMessage", &m.encode()),
                Effect::DatagramToViewer(_, d) => {
                    let mut buf = Vec::new();
                    d.encode_into(&mut buf);
                    self.record("vp.HostDatagram", &buf);
                }
                _ => {}
            }
        }
        out
    }

    fn record(&mut self, envelope: &str, encoded: &[u8]) {
        self.seen.insert(self.names.name(envelope, encoded));
    }

    /// Lets `ms` milliseconds pass (a wake the host asked for, if due).
    pub fn wait(&mut self, ms: u64) -> Vec<Effect> {
        self.now += ms * 1000;
        self.host.handle_at(Event::Wake, self.now)
    }

    pub fn app_msg(&mut self, app: AppId, msg: ap::AppMessage) -> Vec<Effect> {
        self.event(Event::FromApp(app, msg))
    }

    pub fn viewer_msg(&mut self, viewer: ViewerId, msg: vp::ViewerMessage) -> Vec<Effect> {
        self.event(Event::FromViewer(viewer, msg))
    }

    /// Input sent as a datagram (the transport hands it over as input).
    pub fn input_datagram(&mut self, viewer: ViewerId, input: vp::Input) -> Vec<Effect> {
        let d = vp::ViewerDatagram::Input(input.clone());
        self.record("vp.ViewerDatagram", &d.encode());
        self.event(Event::FromViewer(viewer, vp::ViewerMessage::Input(input)))
    }

    /// The microphone sent as a datagram (as viewers send it).
    pub fn microphone_datagram(&mut self, viewer: ViewerId, packet: vp::MicrophonePacket) -> Vec<Effect> {
        let d = vp::ViewerDatagram::Microphone(packet.clone());
        self.record("vp.ViewerDatagram", &d.encode());
        self.event(Event::FromViewer(viewer, vp::ViewerMessage::Microphone(packet)))
    }

    /// An app connects and says hello; checks the Welcome.
    pub fn app(&mut self, id: u64) -> Result<AppId, String> {
        let app = AppId(id);
        self.event(Event::AppConnected(app));
        let out = self.app_msg(app, ap::AppMessage::Hello { version: VERSION, app_id: format!("org.example.App{id}") });
        check!(
            to_app(&out, app).first() == Some(&&ap::HostMessage::Welcome { version: VERSION, gpu_formats: gpu_formats() }),
            "no Welcome first: {out:?}"
        );
        Ok(app)
    }

    /// A viewer connects and says hello; checks the Welcome.
    pub fn viewer(&mut self, id: u64) -> Result<ViewerId, String> {
        let viewer = ViewerId(id);
        self.event(Event::ViewerConnected(viewer));
        let out = self.viewer_msg(
            viewer,
            vp::ViewerMessage::Hello {
                version: VERSION,
                name: format!("viewer {id}"),
                tiles: None,
                control: false,
                proof: Vec::new(),
                code: String::new(),
                own_seat: false,
                shared_pictures: false,
                passed_buffers: None,
                lossy_frames: false,
                non_visual: false,
            },
        );
        check!(to_viewer(&out, viewer).first() == Some(&&vp::HostMessage::Welcome { version: VERSION }), "no Welcome first: {out:?}");
        Ok(viewer)
    }

    /// A viewer connects and says hello; what the host sent it.
    pub fn attach(&mut self, id: u64) -> (ViewerId, Vec<Effect>) {
        let viewer = ViewerId(id);
        self.event(Event::ViewerConnected(viewer));
        let out = self.viewer_msg(
            viewer,
            vp::ViewerMessage::Hello {
                version: VERSION,
                name: format!("viewer {id}"),
                tiles: None,
                control: false,
                proof: Vec::new(),
                code: String::new(),
                own_seat: false,
                shared_pictures: false,
                passed_buffers: None,
                lossy_frames: false,
                non_visual: false,
            },
        );
        (viewer, out)
    }

    /// The app opens window `local` and draws it; the host's id for it.
    pub fn window(&mut self, app: AppId, local: u32, viewer: ViewerId) -> Result<vp::WindowId, String> {
        let new = ap::NewWindow { window: local, title: "W".into(), width: 4, height: 4, ..Default::default() };
        let out = self.app_msg(app, ap::AppMessage::CreateWindow(new));
        let id = to_viewer(&out, viewer).iter().find_map(|m| if let vp::HostMessage::WindowAdded(a) = m { Some(a.window) } else { None });
        let id = id.ok_or_else(|| format!("no WindowAdded: {out:?}"))?;
        self.app_msg(app, commit(local, 9, 0));
        Ok(id)
    }
}

/// A whole-window inline commit of a 4 x 4 window.
pub fn commit(window: u32, value: u8, input_serial: u64) -> ap::AppMessage {
    ap::AppMessage::Commit(ap::Commit {
        whole: None,
        window,
        width: 4,
        height: 4,
        scale: 1.0,
        format: PixelFormat::Bgrx8888,
        regions: vec![ap::Region { x: 0, y: 0, width: 4, height: 4, source: ap::Source::Inline(Bytes::from(vec![value; 64])) }],
        input_serial,
        pts_us: 0,
    })
}

pub fn to_app(out: &[Effect], app: AppId) -> Vec<&ap::HostMessage> {
    out.iter()
        .filter_map(|e| {
            if let Effect::ToApp(a, m) = e
                && *a == app
            {
                Some(m)
            } else {
                None
            }
        })
        .collect()
}

pub fn to_viewer(out: &[Effect], viewer: ViewerId) -> Vec<&vp::HostMessage> {
    out.iter()
        .filter_map(|e| {
            if let Effect::ToViewer(v, m) = e
                && *v == viewer
            {
                Some(m)
            } else {
                None
            }
        })
        .collect()
}

fn datagrams(out: &[Effect], viewer: ViewerId) -> Vec<&vp::HostDatagram> {
    out.iter()
        .filter_map(|e| {
            if let Effect::DatagramToViewer(v, d) = e
                && *v == viewer
            {
                Some(d)
            } else {
                None
            }
        })
        .collect()
}

fn closed_app(out: &[Effect], app: AppId) -> bool {
    out.iter().any(|e| matches!(e, Effect::CloseApp(a, _) if *a == app))
}

fn closed_viewer(out: &[Effect], viewer: ViewerId) -> bool {
    out.iter().any(|e| matches!(e, Effect::CloseViewer(v, _) if *v == viewer))
}

fn input(seq: u64, window: vp::WindowId, event: InputEvent) -> vp::ViewerMessage {
    vp::ViewerMessage::Input(vp::Input { seq, window, event })
}

fn node(id: u64, role: &str, children: Vec<u64>) -> A11yNode {
    A11yNode { id, role: role.into(), children, ..Default::default() }
}

/// A case: its name and its checks.
pub struct Case {
    pub name: &'static str,
    pub run: fn(&mut Harness) -> Verdict,
}

/// Every case of the suite.
pub fn cases() -> Vec<Case> {
    vec![
        Case { name: "app: hello gets a welcome, then the session's records", run: app_hello },
        Case { name: "app: a protocol draft other than the host's is refused", run: app_wrong_version },
        Case { name: "app: messages before hello, and a second hello, are refused", run: app_out_of_order },
        Case { name: "viewer: hello gets a welcome and the windows; wrong drafts and second hellos are refused", run: viewer_lifecycle },
        Case { name: "window: created, titled, drawn, taken, destroyed", run: window_lifecycle },
        Case { name: "window: commits from shared buffers are copied, and buffers forgotten", run: shared_buffers },
        Case { name: "window: a whole-buffer commit's picture is its buffer, its damage read (draft 38)", run: whole_buffers },
        Case { name: "window: GPU buffers in the layouts offered are read like shared memory; others refused", run: gpu_buffers },
        Case { name: "window: viewers resize and close it; the app decides", run: resize_and_close },
        Case { name: "window: states asked by the app, decided by the driving viewer, told with the size", run: window_states },
        Case { name: "window: the driving viewer's scale, told with the size", run: window_scale },
        Case { name: "bell: to the viewers showing the window, or all; too soon, dropped", run: bell },
        Case { name: "window: a new viewer gets every window and a keyframe; windows outlive viewers", run: windows_outlive_viewers },
        Case { name: "window: frames wait while the transport is full", run: flow },
        Case {
            name: "window: shared pictures only where the transport carries memory, in slots reused once acknowledged",
            run: shared_pictures,
        },
        Case { name: "window: apps' buffers passed to local viewers that take them, released once read (draft 38)", run: passed_buffers },
        Case { name: "window: app ids and cursors, kept for viewers that attach later", run: app_ids_and_cursors },
        Case { name: "window: a popup's new placement rules, kept for viewers that attach later", run: popup_rules },
        Case { name: "input: applied once, in order, whether by stream or datagram", run: input_once },
        Case { name: "accessibility: trees, actions, resync, geometry, announcements, focus datagrams", run: accessibility },
        Case { name: "audio: streams, packets to the driving viewer, routing, preference", run: audio },
        Case { name: "microphone: the grant, the driving viewer asked and heard, the ask following the driver", run: microphone },
        Case { name: "global shortcuts: the grant, a shortcut's key to its app, unregistering", run: global_shortcuts },
        Case { name: "screen capture: the grant, the prompt's pick, frames, closing", run: screen_capture },
        Case { name: "the control channel for apps: each command behind its capability, scoped grants", run: app_control },
        Case { name: "assistive apps: the grant, every tree, acting on a node", run: assistive_apps },
        Case { name: "notifications: the grant, the driving viewer, a click, closing", run: notifications },
        Case { name: "window status: OSC 7501 records to viewers, once per change, kept for a late one, cleared", run: window_status },
        Case { name: "menus: menu bars and their choices, menus shown and answered by the driving viewer", run: menus },
        Case { name: "popups: placed by the driving viewer", run: popups },
        Case { name: "text field: mirrored to the driving viewer", run: text_field },
        Case { name: "scroll areas and pointer: areas, constraints, warps, shortcut inhibit", run: scroll_and_pointer },
        Case { name: "records: keyboard layout, theme, accessibility settings", run: records },
        Case { name: "clipboard: copied from apps and devices, outliving their owners", run: clipboard },
        Case { name: "clipboard: answers too big for one message go in parts (draft 46)", run: clipboard_parts },
        Case { name: "clipboard: files a device offers are pulled into the session for a paste (draft 47)", run: clipboard_files },
        Case { name: "clipboard: an app's copied files are served to a device that pastes them (draft 48)", run: clipboard_served_files },
        Case { name: "drag and drop: from a held button, run by the driving viewer, read from the source, both ways", run: drag_and_drop },
        Case { name: "focus: activation tokens, attention, capabilities", run: activation },
        Case {
            name: "focus: the driving viewer's desktop focus to the app, let go on handoff and leaving, earning no token",
            run: keyboard_focus,
        },
        Case { name: "layout: one authority writes it; control channel", run: layout_and_control },
        Case { name: "control clients: replies only, no windows or frames, never driving", run: control_clients },
        Case { name: "attachment: windows a viewer can't show get no frames until shown", run: hidden_windows },
        Case {
            name: "attachment: a non-visual viewer gets trees from the start and no frames, its apps drawing on (draft 42)",
            run: non_visual_viewers,
        },
        Case { name: "records: a theme that follows the device takes the driving viewer's light or dark", run: theme_follows_device },
        Case { name: "records: an app granted the theme sets it, settings and all, for everyone", run: theme_set_by_an_app },
        Case { name: "seats: another person's viewer types on a seat of its own", run: seats },
        Case {
            name: "system clients: windows marked, apps can't claim it; the permission prompt hears requests and decides",
            run: system_windows,
        },
        Case { name: "an app or viewer going away", run: going_away },
    ]
}

fn app_hello(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let _ = app;
    let app = AppId(2);
    h.event(Event::AppConnected(app));
    let out = h.app_msg(app, ap::AppMessage::Hello { version: VERSION, app_id: "org.example.Two".into() });
    let got = to_app(&out, app);
    check!(
        matches!(got[..], [ap::HostMessage::Welcome { .. }, ap::HostMessage::Theme(_), ap::HostMessage::AccessibilitySettings(_), ..]),
        "records after the welcome: {got:?}"
    );
    Ok(())
}

fn app_wrong_version(h: &mut Harness) -> Verdict {
    let app = AppId(1);
    h.event(Event::AppConnected(app));
    let out = h.app_msg(app, ap::AppMessage::Hello { version: VERSION + 1, app_id: "x".into() });
    check!(closed_app(&out, app), "a future draft accepted: {out:?}");
    Ok(())
}

fn app_out_of_order(h: &mut Harness) -> Verdict {
    let app = AppId(1);
    h.event(Event::AppConnected(app));
    let out = h.app_msg(app, ap::AppMessage::SetTitle { window: 1, title: "x".into() });
    check!(closed_app(&out, app), "a message before hello accepted: {out:?}");
    let app = h.app(2)?;
    let out = h.app_msg(app, ap::AppMessage::Hello { version: VERSION, app_id: "again".into() });
    check!(closed_app(&out, app), "a second hello accepted: {out:?}");
    Ok(())
}

fn viewer_lifecycle(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    let w = h.window(app, 1, v)?;
    let late = ViewerId(2);
    h.event(Event::ViewerConnected(late));
    let out = h.viewer_msg(
        late,
        vp::ViewerMessage::Hello {
            version: VERSION,
            name: "late".into(),
            tiles: None,
            control: false,
            proof: Vec::new(),
            code: String::new(),
            own_seat: false,
            shared_pictures: false,
            passed_buffers: None,
            lossy_frames: false,
            non_visual: false,
        },
    );
    check!(
        to_viewer(&out, late).iter().any(|m| matches!(m, vp::HostMessage::WindowAdded(a) if a.window == w)),
        "the window announced to a late viewer"
    );
    let out = h.viewer_msg(
        late,
        vp::ViewerMessage::Hello {
            version: VERSION,
            name: "again".into(),
            tiles: None,
            control: false,
            proof: Vec::new(),
            code: String::new(),
            own_seat: false,
            shared_pictures: false,
            passed_buffers: None,
            lossy_frames: false,
            non_visual: false,
        },
    );
    check!(closed_viewer(&out, late), "a second hello accepted");
    let wrong = ViewerId(3);
    h.event(Event::ViewerConnected(wrong));
    let out = h.viewer_msg(
        wrong,
        vp::ViewerMessage::Hello {
            version: VERSION + 1,
            name: "future".into(),
            tiles: None,
            control: false,
            proof: Vec::new(),
            code: String::new(),
            own_seat: false,
            shared_pictures: false,
            passed_buffers: None,
            lossy_frames: false,
            non_visual: false,
        },
    );
    check!(closed_viewer(&out, wrong), "a future draft accepted");
    let early = ViewerId(4);
    h.event(Event::ViewerConnected(early));
    let out = h.viewer_msg(early, vp::ViewerMessage::CloseWindow { window: w });
    check!(closed_viewer(&out, early), "a message before hello accepted");
    Ok(())
}

fn window_lifecycle(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    let new = ap::NewWindow { window: 1, title: "First".into(), width: 4, height: 4, ..Default::default() };
    let out = h.app_msg(app, ap::AppMessage::CreateWindow(new));
    let Some(vp::HostMessage::WindowAdded(added)) = to_viewer(&out, v).first().copied() else {
        return Err(format!("no WindowAdded: {out:?}"));
    };
    let w = added.window;
    let out = h.app_msg(app, ap::AppMessage::SetTitle { window: 1, title: "Second".into() });
    check!(to_viewer(&out, v) == [&vp::HostMessage::WindowTitle { window: w, title: "Second".into() }], "title: {out:?}");
    let out = h.app_msg(app, commit(1, 5, 0));
    let frame = to_viewer(&out, v).iter().find_map(|m| if let vp::HostMessage::Frame(f) = m { Some(f.seq) } else { None });
    check!(frame == Some(1), "the first frame: {out:?}");
    check!(to_app(&out, app).contains(&&ap::HostMessage::FrameDone { window: 1 }), "taken at once while frames may go: {out:?}");
    h.viewer_msg(v, vp::ViewerMessage::FrameAck { window: w, seq: 1 });
    let out = h.app_msg(app, ap::AppMessage::DestroyWindow { window: 1 });
    check!(to_viewer(&out, v) == [&vp::HostMessage::WindowRemoved { window: w }], "removed: {out:?}");
    let out = h.app_msg(app, ap::AppMessage::DestroyWindow { window: 1 });
    check!(closed_app(&out, app), "destroying it twice accepted");
    Ok(())
}

fn app_ids_and_cursors(h: &mut Harness) -> Verdict {
    use pw_proto::common::{Cursor, CursorImage, CursorKind, CursorShape};
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    let new = ap::NewWindow { window: 1, width: 4, height: 4, ..Default::default() };
    let out = h.app_msg(app, ap::AppMessage::CreateWindow(new));
    let added = |out: &[Effect], v| {
        to_viewer(out, v)
            .iter()
            .find_map(|m| if let vp::HostMessage::WindowAdded(a) = m { Some((a.window, a.app_id.clone())) } else { None })
    };
    let Some((w, app_id)) = added(&out, v) else { return Err(format!("no WindowAdded: {out:?}")) };
    check!(app_id == "org.example.App1", "a window without its own app id has its app's: {app_id:?}");
    let new = ap::NewWindow { window: 2, width: 4, height: 4, app_id: "org.example.Web".into(), ..Default::default() };
    let out = h.app_msg(app, ap::AppMessage::CreateWindow(new));
    let Some((w2, app_id)) = added(&out, v) else { return Err(format!("no WindowAdded: {out:?}")) };
    check!(app_id == "org.example.Web", "a window's own app id: {app_id:?}");
    let out = h.app_msg(app, ap::AppMessage::SetAppId { window: 1, app_id: "foot".into() });
    check!(to_viewer(&out, v) == [&vp::HostMessage::WindowAppId { window: w, app_id: "foot".into() }], "app id changed: {out:?}");
    let text = Cursor { cursor: Some(CursorKind::Shape(CursorShape::Text as i32)) };
    let picture = Cursor {
        cursor: Some(CursorKind::Image(CursorImage {
            width: 2,
            height: 2,
            scale: 1.0,
            hotspot_x: 1,
            hotspot_y: 1,
            pixels: bytes::Bytes::from(vec![255; 16]),
        })),
    };
    let out = h.app_msg(app, ap::AppMessage::SetCursor { window: 1, cursor: text.clone() });
    check!(to_viewer(&out, v) == [&vp::HostMessage::WindowCursor { window: w, cursor: text.clone() }], "cursor: {out:?}");
    h.app_msg(app, ap::AppMessage::SetCursor { window: 2, cursor: picture.clone() });
    let (late, out) = h.attach(2);
    check!(added(&out, late) == Some((w, "foot".into())), "a late viewer gets the window's app id: {out:?}");
    let cursors: Vec<_> = to_viewer(&out, late).into_iter().filter(|m| matches!(m, vp::HostMessage::WindowCursor { .. })).collect();
    check!(
        cursors
            == [&vp::HostMessage::WindowCursor { window: w, cursor: text }, &vp::HostMessage::WindowCursor { window: w2, cursor: picture }],
        "a late viewer gets the windows' cursors: {cursors:?}"
    );
    let out = h.app_msg(app, ap::AppMessage::SetCursor { window: 9, cursor: Cursor::default() });
    check!(closed_app(&out, app), "a cursor for a window that doesn't exist accepted");
    Ok(())
}

fn popup_rules(h: &mut Harness) -> Verdict {
    use pw_proto::common::{Positioner, Rect, WindowRole};
    let rules = |x| Positioner { anchor: Some(Rect { x, y: 0.0, width: 2.0, height: 2.0 }), width: 4.0, height: 4.0, ..Default::default() };
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    h.app_msg(app, ap::AppMessage::CreateWindow(ap::NewWindow { window: 1, width: 8, height: 8, ..Default::default() }));
    let popup = ap::NewWindow {
        window: 2,
        width: 4,
        height: 4,
        role: WindowRole::Popup,
        parent: 1,
        positioner: Some(rules(1.0)),
        ..Default::default()
    };
    let out = h.app_msg(app, ap::AppMessage::CreateWindow(popup));
    let Some(id) = to_viewer(&out, v).iter().find_map(|m| if let vp::HostMessage::WindowAdded(a) = m { Some(a.window) } else { None })
    else {
        return Err(format!("no WindowAdded: {out:?}"));
    };
    let out = h.app_msg(app, ap::AppMessage::SetPositioner { window: 2, positioner: rules(3.0) });
    check!(
        to_viewer(&out, v) == [&vp::HostMessage::WindowPositioner { window: id, positioner: rules(3.0), rules: 2 }],
        "new rules: {out:?}"
    );
    let (late, out) = h.attach(2);
    let announced = to_viewer(&out, late).iter().find_map(|m| match m {
        vp::HostMessage::WindowAdded(a) if a.window == id => a.positioner,
        _ => None,
    });
    check!(announced == Some(rules(3.0)), "a late viewer gets the latest rules: {announced:?}");
    let out = h.app_msg(app, ap::AppMessage::SetPositioner { window: 1, positioner: rules(1.0) });
    check!(closed_app(&out, app), "rules for a window that isn't a popup accepted");
    Ok(())
}

fn shared_buffers(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    h.buffers.0.borrow_mut().insert((app, 5), vec![7; 64]);
    h.app_msg(app, ap::AppMessage::AddBuffer { buffer: 5, gpu: None });
    h.app_msg(app, ap::AppMessage::CreateWindow(ap::NewWindow { window: 1, width: 4, height: 4, ..Default::default() }));
    let mut c = commit(1, 0, 0);
    if let ap::AppMessage::Commit(c) = &mut c {
        c.regions[0].source = ap::Source::Shared { buffer: 5, offset: 0, stride: 16 };
    }
    let out = h.app_msg(app, c);
    check!(to_app(&out, app).contains(&&ap::HostMessage::CommitCopied { window: 1 }), "copied: {out:?}");
    check!(to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::Frame(_))), "shown");
    let out = h.app_msg(app, ap::AppMessage::RemoveBuffer { buffer: 5 });
    check!(out.contains(&Effect::ForgetBuffer(app, 5)), "forgotten: {out:?}");
    Ok(())
}

fn whole_buffers(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    // A 4x4 picture from offset 16, rows 16 bytes apart, each row's bytes 10 * row + 1.
    let mut memory = vec![0xee; 16];
    memory.extend((0..4u8).flat_map(|row| [10 * row + 1; 16]));
    h.buffers.0.borrow_mut().insert((app, 5), memory);
    h.app_msg(app, ap::AppMessage::AddBuffer { buffer: 5, gpu: None });
    let out = h.app_msg(app, ap::AppMessage::CreateWindow(ap::NewWindow { window: 1, width: 4, height: 4, ..Default::default() }));
    let Some(id) = to_viewer(&out, v).iter().find_map(|m| if let vp::HostMessage::WindowAdded(a) = m { Some(a.window) } else { None })
    else {
        return Err(format!("no window: {out:?}"));
    };
    let whole = ap::Source::Shared { buffer: 5, offset: 16, stride: 16 };
    let commit = |damage: [u32; 4]| {
        let regions = ap::Commit::whole_regions(&whole, PixelFormat::Bgrx8888, 4, 4, std::iter::once(damage)).expect("in range");
        let mut c = commit(1, 0, 0);
        if let ap::AppMessage::Commit(c) = &mut c {
            (c.regions, c.whole) = (regions, Some(whole.clone()));
        }
        c
    };
    // A control client picks colours and reads the host's counters.
    let control = ViewerId(51);
    h.event(Event::ViewerConnected(control));
    let hello = vp::ViewerMessage::Hello {
        version: VERSION,
        name: "hostctl".into(),
        tiles: None,
        control: true,
        proof: Vec::new(),
        code: String::new(),
        own_seat: false,
        shared_pictures: false,
        passed_buffers: None,
        lossy_frames: false,
        non_visual: false,
    };
    h.viewer_msg(control, hello);
    let ask = |h: &mut Harness, command| {
        let out = h.viewer_msg(control, vp::ViewerMessage::Control(vp::ControlRequest { id: 8, command: Some(command) }));
        to_viewer(&out, control).iter().find_map(|m| match m {
            vp::HostMessage::ControlReply(r) if r.id == 8 => r.result.clone(),
            _ => None,
        })
    };
    let red = |h: &mut Harness, y| match ask(h, vp::control_request::Command::PickColor(vp::PickColor { window: id, x: 0, y })) {
        Some(vp::control_reply::Result::Color(c)) => Ok(c >> 24),
        other => Err(format!("no colour: {other:?}")),
    };
    let before = match ask(h, vp::control_request::Command::GetStats(vp::GetStats {})) {
        Some(vp::control_reply::Result::Stats(s)) => s.copied_into_windows,
        other => return Err(format!("no stats: {other:?}")),
    };
    // The window's first picture: all of the buffer, though one pixel is damaged.
    let out = h.app_msg(app, commit([1, 1, 1, 1]));
    check!(to_app(&out, app).iter().filter(|m| matches!(m, ap::HostMessage::CommitCopied { window: 1 })).count() == 1, "copied: {out:?}");
    check!(to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::Frame(_))), "shown");
    check!((red(h, 0)?, red(h, 3)?) == (1, 31), "the buffer's picture, entire: rows 0 and 3 are {} and {}", red(h, 0)?, red(h, 3)?);
    // Then only the damage: rows 2 and 3 change in the buffer, row 2 is damaged.
    h.buffers.0.borrow_mut().get_mut(&(app, 5)).expect("the buffer")[16 + 32..].fill(0x99);
    let out = h.app_msg(app, commit([0, 2, 4, 1]));
    check!(to_app(&out, app).contains(&&ap::HostMessage::CommitCopied { window: 1 }), "copied again: {out:?}");
    check!((red(h, 2)?, red(h, 3)?) == (0x99, 31), "the damaged row read, the other not: {} and {}", red(h, 2)?, red(h, 3)?);
    let after = match ask(h, vp::control_request::Command::GetStats(vp::GetStats {})) {
        Some(vp::control_reply::Result::Stats(s)) => s.copied_into_windows,
        other => return Err(format!("no stats: {other:?}")),
    };
    check!(after - before == 64 + 16, "copied {} bytes into the window, not the picture and then a row", after - before);
    // Damage past the buffer's end closes the app, as any read past it does.
    let out = h.app_msg(app, commit([0, 0, 4, 4]));
    check!(!closed_app(&out, app), "a whole commit in range refused: {out:?}");
    h.buffers.0.borrow_mut().get_mut(&(app, 5)).expect("the buffer").truncate(40);
    let out = h.app_msg(app, commit([0, 3, 4, 1]));
    check!(closed_app(&out, app), "damage past the buffer's end accepted: {out:?}");
    Ok(())
}

fn gpu_buffers(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    // An 8x4 image whose pixels are 9; the window is its right half.
    h.buffers.1.borrow_mut().insert((app, 6), (8, vec![9; 8 * 4 * 4]));
    let gpu = |layout| ap::GpuBuffer {
        width: 8,
        height: 4,
        format: PixelFormat::Bgrx8888,
        layout,
        planes: vec![ap::GpuPlane { offset: 0, stride: 32 }],
    };
    h.app_msg(app, ap::AppMessage::AddBuffer { buffer: 6, gpu: Some(gpu(0)) });
    h.app_msg(app, ap::AppMessage::CreateWindow(ap::NewWindow { window: 1, width: 4, height: 4, ..Default::default() }));
    let mut c = commit(1, 0, 0);
    if let ap::AppMessage::Commit(c) = &mut c {
        c.regions[0].source = ap::Source::Gpu { buffer: 6, x: 4, y: 0 };
    }
    let out = h.app_msg(app, c);
    check!(to_app(&out, app).contains(&&ap::HostMessage::CommitCopied { window: 1 }), "copied: {out:?}");
    check!(to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::Frame(_))), "shown");
    let out = h.app_msg(app, ap::AppMessage::AddBuffer { buffer: 7, gpu: Some(gpu(5)) });
    check!(closed_app(&out, app), "a GPU buffer in a layout the host didn't offer accepted: {out:?}");
    Ok(())
}

fn theme_follows_device(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    h.viewer_msg(v, vp::ViewerMessage::DeviceAppearance { dark: true });
    let follow = Theme { follow_device: true, ..Default::default() };
    let out = h.viewer_msg(v, vp::ViewerMessage::SetTheme(Box::new(follow)));
    check!(
        to_app(&out, app)
            .iter()
            .any(|m| matches!(m, ap::HostMessage::Theme(t) if t.color_scheme() == ColorScheme::Dark && t.follow_device)),
        "the app's theme follows the dark device: {out:?}"
    );
    let out = h.viewer_msg(v, vp::ViewerMessage::DeviceAppearance { dark: false });
    check!(
        to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::Theme(t) if t.color_scheme() == ColorScheme::Light)),
        "and its change to light: {out:?}"
    );
    Ok(())
}

fn hidden_windows(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    let w = h.window(app, 1, v)?;
    h.viewer_msg(v, vp::ViewerMessage::WindowShown { window: w, shown: false });
    let out = h.app_msg(app, commit(1, 21, 0));
    check!(!to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::Frame(_))), "a frame for a hidden window: {out:?}");
    check!(!to_app(&out, app).iter().any(|m| matches!(m, ap::HostMessage::FrameDone { .. })), "its app was asked to draw again: {out:?}");
    let out = h.viewer_msg(v, vp::ViewerMessage::WindowShown { window: 0, shown: true });
    check!(to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::Frame(_))), "shown again: the latest picture: {out:?}");
    Ok(())
}

fn non_visual_viewers(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let shown = h.viewer(1)?;
    let w = h.window(app, 1, shown)?;
    let tree = A11yUpdate { nodes: vec![pw_a11y::whole(&node(1, "Window", vec![]))], root: 1, focus: 1, reset: true, ..Default::default() };
    h.app_msg(app, ap::AppMessage::A11yUpdate { window: 1, update: tree, input_serial: 0 });
    // It offers to take pictures every way, and is sent none.
    let v = ViewerId(2);
    h.event(Event::ViewerConnected(v));
    h.event(Event::ViewerShares(v));
    let hello = vp::ViewerMessage::Hello {
        version: VERSION,
        name: "braille".into(),
        tiles: Some(vp::TileCacheOffer { slots: 64, held: vec![] }),
        control: false,
        proof: Vec::new(),
        code: String::new(),
        own_seat: false,
        shared_pictures: true,
        passed_buffers: Some(vp::PassedBuffers { memory: true, gpu: vec![] }),
        lossy_frames: true,
        non_visual: true,
    };
    let out = h.viewer_msg(v, hello);
    let sent = to_viewer(&out, v);
    check!(sent.iter().any(|m| matches!(m, vp::HostMessage::WindowAdded(a) if a.window == w)), "the window: {out:?}");
    check!(
        sent.iter().any(|m| matches!(m, vp::HostMessage::A11yUpdate { window, update, .. } if *window == w && update.reset)),
        "its tree without asking: {out:?}"
    );
    let pictures = |out: &[Effect]| {
        out.iter().any(|e| {
            matches!(e, Effect::ToViewer(to, vp::HostMessage::Frame(_) | vp::HostMessage::SharedSlot { .. }) if *to == v)
                || matches!(e, Effect::SharePicture { viewer, .. } | Effect::PassBuffer { viewer, .. } if *viewer == v)
        })
    };
    check!(!pictures(&out), "a picture to a non-visual viewer: {out:?}");
    // Alone with it, the app draws on: its commits are taken within a display's frame or so.
    h.event(Event::ViewerGone(shown));
    for value in 30..33 {
        let mut out = h.app_msg(app, commit(1, value, 0));
        out.extend(h.wait(50));
        check!(!pictures(&out), "a picture to a non-visual viewer: {out:?}");
        check!(to_app(&out, app).iter().any(|m| matches!(m, ap::HostMessage::FrameDone { .. })), "commit {value} not taken: {out:?}");
    }
    // Its "screen reader" stopping changes nothing.
    h.viewer_msg(v, vp::ViewerMessage::ScreenReader { active: false });
    let change =
        A11yUpdate { nodes: vec![pw_a11y::whole(&node(1, "Window", vec![]))], root: 1, focus: 1, reset: true, ..Default::default() };
    let out = h.app_msg(app, ap::AppMessage::A11yUpdate { window: 1, update: change, input_serial: 0 });
    check!(to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::A11yUpdate { .. })), "trees stopped: {out:?}");
    Ok(())
}

fn control_clients(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    h.window(app, 1, v)?;
    let control = ViewerId(50);
    h.event(Event::ViewerConnected(control));
    let hello = vp::ViewerMessage::Hello {
        version: VERSION,
        name: "hostctl".into(),
        tiles: None,
        control: true,
        proof: Vec::new(),
        code: String::new(),
        own_seat: false,
        shared_pictures: false,
        passed_buffers: None,
        lossy_frames: false,
        non_visual: false,
    };
    let out = h.viewer_msg(control, hello);
    check!(to_viewer(&out, control) == [&vp::HostMessage::Welcome { version: VERSION }], "a Welcome and nothing else: {out:?}");
    let out = h.app_msg(app, commit(1, 9, 0));
    check!(to_viewer(&out, control).is_empty(), "frames reached a control client: {out:?}");
    let list = vp::ControlRequest { id: 3, command: Some(vp::control_request::Command::ListWindows(vp::ListWindows {})) };
    let out = h.viewer_msg(control, vp::ViewerMessage::Control(list));
    check!(
        matches!(
            to_viewer(&out, control)[..],
            [vp::HostMessage::ControlReply(vp::ControlReply { id: 3, result: Some(vp::control_reply::Result::Windows(_)) })]
        ),
        "the window list: {out:?}"
    );
    // A token for a launch (draft 31), from the driving viewer's recent input;
    // the app spends it and the viewer focuses its window.
    let w = h.window(app, 2, v)?;
    h.viewer_msg(v, input(1, w, InputEvent::PointerMotion { x: 1.0, y: 1.0 }));
    let mint = vp::ControlRequest { id: 4, command: Some(vp::control_request::Command::MintActivationToken(vp::MintActivationToken {})) };
    let out = h.viewer_msg(control, vp::ViewerMessage::Control(mint));
    let token = match to_viewer(&out, control)[..] {
        [vp::HostMessage::ControlReply(vp::ControlReply { id: 4, result: Some(vp::control_reply::Result::ActivationToken(t)) })] => {
            t.clone()
        }
        _ => return Err(format!("no token: {out:?}")),
    };
    let out = h.app_msg(app, ap::AppMessage::Activate { window: 2, token });
    check!(to_viewer(&out, v) == [&vp::HostMessage::FocusWindow { window: w }], "the launched window takes focus: {out:?}");
    let out = h.viewer_msg(control, vp::ViewerMessage::ScreenReader { active: true });
    check!(out.iter().any(|e| matches!(e, Effect::CloseViewer(c, _) if *c == control)), "only control requests: {out:?}");
    Ok(())
}

fn resize_and_close(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    let w = h.window(app, 1, v)?;
    let out = h.viewer_msg(v, vp::ViewerMessage::ResizeWindow { window: w, width: 8, height: 6, states: Default::default(), scale: 1.0 });
    check!(
        to_app(&out, app).iter().any(|m| matches!(m, ap::HostMessage::Configure { window: 1, width: 8, height: 6, .. })),
        "configure: {out:?}"
    );
    let out = h.viewer_msg(v, vp::ViewerMessage::CloseWindow { window: w });
    check!(to_app(&out, app) == [&ap::HostMessage::CloseRequested { window: 1 }], "close requested: {out:?}");
    Ok(())
}

fn window_states(h: &mut Harness) -> Verdict {
    use pw_proto::common::{WindowState, WindowStates};
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    let w = h.window(app, 1, v)?;
    let asked = |state, on| vp::HostMessage::WindowStateRequested { window: w, state, on };
    let out = h.app_msg(app, ap::AppMessage::RequestWindowState { window: 1, state: WindowState::Fullscreen, on: true });
    check!(to_viewer(&out, v) == [&asked(WindowState::Fullscreen, true)], "asked of the driving viewer: {out:?}");
    let fullscreen = WindowStates { fullscreen: true, maximized: false };
    let out = h.viewer_msg(v, vp::ViewerMessage::ResizeWindow { window: w, width: 20, height: 10, states: fullscreen, scale: 1.0 });
    check!(
        to_app(&out, app)
            .iter()
            .any(|m| matches!(m, ap::HostMessage::Configure { window: 1, width: 20, height: 10, states, .. } if *states == fullscreen)),
        "told with its size: {out:?}"
    );
    // A viewer that attaches (and so drives) is asked what the app last wanted.
    let (v2, out) = h.attach(2);
    check!(to_viewer(&out, v2).contains(&&asked(WindowState::Fullscreen, true)), "the new driver asked: {out:?}");
    // The viewer that no longer drives doesn't size windows or set states.
    let out =
        h.viewer_msg(v, vp::ViewerMessage::ResizeWindow { window: w, width: 30, height: 10, states: WindowStates::default(), scale: 1.0 });
    check!(to_app(&out, app).is_empty(), "only the driver's states count: {out:?}");
    // Asking to leave reaches only the driver; a window that isn't the app's is refused.
    let out = h.app_msg(app, ap::AppMessage::RequestWindowState { window: 1, state: WindowState::Fullscreen, on: false });
    check!(to_viewer(&out, v2) == [&asked(WindowState::Fullscreen, false)] && to_viewer(&out, v).is_empty(), "left: {out:?}");
    let out = h.app_msg(app, ap::AppMessage::RequestWindowState { window: 9, state: WindowState::Maximized, on: true });
    check!(closed_app(&out, app), "another window's state: {out:?}");
    Ok(())
}

fn window_scale(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    let w = h.window(app, 1, v)?;
    let resize = |width, scale| vp::ViewerMessage::ResizeWindow { window: w, width, height: 10, states: Default::default(), scale };
    let told = |out: &[Effect], width: u32, want: f64| {
        to_app(out, app)
            .iter()
            .any(|m| matches!(m, ap::HostMessage::Configure { window: 1, width: w, scale, .. } if *w == width && *scale == want))
    };
    let out = h.viewer_msg(v, resize(20, 2.0));
    check!(told(&out, 20, 2.0), "the driver's scale, with the size: {out:?}");
    // Another viewer drives, at its own scale; the first one's no longer counts.
    let (v2, _) = h.attach(2);
    let out = h.viewer_msg(v2, resize(20, 1.0));
    check!(told(&out, 20, 1.0), "the new driver's scale: {out:?}");
    let out = h.viewer_msg(v, resize(20, 1.5));
    check!(to_app(&out, app).is_empty(), "only the driver's scale counts: {out:?}");
    // When the first drives again, the scale it gave is applied, though the
    // size is the same.
    let out = h.event(Event::ViewerGone(v2));
    check!(told(&out, 20, 1.5), "the kept scale applied: {out:?}");
    // A scale beyond any desktop's is nonsense.
    let out = h.viewer_msg(v, resize(20, 9.0));
    check!(closed_viewer(&out, v), "scale 9: {out:?}");
    Ok(())
}

fn bell(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    let w = h.window(app, 1, v)?;
    let (v2, _) = h.attach(2);
    let rung = |out: &[Effect], viewer, window| to_viewer(out, viewer) == [&vp::HostMessage::Bell { window }];
    let out = h.app_msg(app, ap::AppMessage::RingBell { window: 1 });
    check!(rung(&out, v, w) && rung(&out, v2, w), "to the viewers showing it: {out:?}");
    let out = h.app_msg(app, ap::AppMessage::RingBell { window: 1 });
    check!(to_viewer(&out, v).is_empty(), "too soon after the last: {out:?}");
    h.wait(pw_session::BELL_INTERVAL_US / 1000);
    let out = h.app_msg(app, ap::AppMessage::RingBell { window: 0 });
    check!(rung(&out, v, 0) && rung(&out, v2, 0), "for no window, to every viewer: {out:?}");
    h.wait(pw_session::BELL_INTERVAL_US / 1000);
    let out = h.app_msg(app, ap::AppMessage::RingBell { window: 9 });
    check!(closed_app(&out, app), "another app's window: {out:?}");
    Ok(())
}

fn windows_outlive_viewers(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    let w = h.window(app, 1, v)?;
    h.event(Event::ViewerGone(v));
    let (v2, out) = h.attach(2);
    let first = to_viewer(&out, v2).iter().find_map(|m| if let vp::HostMessage::Frame(f) = m { Some(f.clone()) } else { None });
    check!(
        first.as_ref().is_some_and(|f| f.window == w && matches!(f.update, vp::Update::Keyframe { .. })),
        "a keyframe for the new viewer: {first:?}"
    );
    Ok(())
}

fn flow(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    let w = h.window(app, 1, v)?;
    h.viewer_msg(v, vp::ViewerMessage::FrameAck { window: w, seq: 1 });
    h.event(Event::ViewerFlow { viewer: v, open: false });
    let out = h.app_msg(app, commit(1, 3, 0));
    check!(to_viewer(&out, v).iter().all(|m| !matches!(m, vp::HostMessage::Frame(_))), "a frame sent while the transport is full");
    let out = h.event(Event::ViewerFlow { viewer: v, open: true });
    check!(to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::Frame(_))), "the frame once it isn't: {out:?}");
    Ok(())
}

fn shared_pictures(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let hello = |name: &str| vp::ViewerMessage::Hello {
        version: VERSION,
        name: name.into(),
        tiles: None,
        control: false,
        proof: Vec::new(),
        code: String::new(),
        own_seat: false,
        shared_pictures: true,
        passed_buffers: None,
        lossy_frames: false,
        non_visual: false,
    };
    // Asked for over a transport that can't carry memory: encoded frames.
    let remote = ViewerId(1);
    h.event(Event::ViewerConnected(remote));
    h.viewer_msg(remote, hello("remote"));
    let w = h.window(app, 1, remote)?;
    let local = ViewerId(2);
    h.event(Event::ViewerConnected(local));
    h.event(Event::ViewerShares(local));
    let out = h.viewer_msg(local, hello("local"));
    let sent = to_viewer(&out, local);
    let slot = sent
        .iter()
        .find_map(|m| if let vp::HostMessage::SharedSlot { window, slot, size } = m { Some((*window, *slot, *size)) } else { None });
    check!(matches!(slot, Some((x, _, size)) if x == w && size >= 64), "the slot's memory before its first picture: {sent:?}");
    let shared = |out: &[Effect]| {
        to_viewer(out, local).iter().find_map(|m| match m {
            vp::HostMessage::Frame(vp::Frame { update: vp::Update::Shared { slot, .. }, .. }) => Some(*slot),
            _ => None,
        })
    };
    let first = shared(&out).ok_or_else(|| format!("no shared picture: {out:?}"))?;
    check!(
        out.iter().any(|e| matches!(e, Effect::SharePicture { viewer, slot, .. } if *viewer == local && *slot == first)),
        "the picture written into the slot it names"
    );
    // Until acknowledged, the next picture goes in another slot.
    let out = h.app_msg(app, commit(1, 3, 0));
    check!(shared(&out).is_some_and(|s| s != first), "another slot while the first is the viewer's: {out:?}");
    check!(
        to_viewer(&out, remote).iter().all(|m| !matches!(m, vp::HostMessage::Frame(vp::Frame { update: vp::Update::Shared { .. }, .. }))),
        "nothing shared with a viewer whose transport can't carry it"
    );
    Ok(())
}

fn passed_buffers(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let hello = |name: &str| vp::ViewerMessage::Hello {
        version: VERSION,
        name: name.into(),
        tiles: None,
        control: false,
        proof: Vec::new(),
        code: String::new(),
        own_seat: false,
        shared_pictures: true,
        passed_buffers: Some(vp::PassedBuffers { memory: true, gpu: vec![] }),
        lossy_frames: false,
        non_visual: false,
    };
    let local = ViewerId(2);
    h.event(Event::ViewerConnected(local));
    h.event(Event::ViewerShares(local));
    h.viewer_msg(local, hello("local"));
    let out = h.app_msg(app, ap::AppMessage::CreateWindow(ap::NewWindow { window: 1, width: 4, height: 4, ..Default::default() }));
    let Some(w) = to_viewer(&out, local).iter().find_map(|m| if let vp::HostMessage::WindowAdded(a) = m { Some(a.window) } else { None })
    else {
        return Err(format!("no window: {out:?}"));
    };
    for b in [5, 6] {
        h.buffers.0.borrow_mut().insert((app, b), vec![b as u8; 64]);
    }
    let whole = |h: &mut Harness, buffer| {
        let source = ap::Source::Shared { buffer, offset: 0, stride: 16 };
        let mut c = commit(1, 0, 0);
        if let ap::AppMessage::Commit(c) = &mut c {
            c.regions = ap::Commit::whole_regions(&source, PixelFormat::Bgrx8888, 4, 4, std::iter::empty()).expect("in range");
            c.whole = Some(source);
        }
        h.app_msg(app, c)
    };
    let passed = |out: &[Effect]| {
        to_viewer(out, local).iter().find_map(|m| match m {
            vp::HostMessage::Frame(vp::Frame {
                update: vp::Update::Passed { slot, at: vp::PassedAt::Memory { offset: 0, stride: 16 }, .. },
                ..
            }) => Some(*slot),
            _ => None,
        })
    };
    let handed = |out: &[Effect], slot| {
        out.iter().any(|e| {
            matches!(e, Effect::PassBuffer { viewer, app: a, msg: vp::HostMessage::PassedBuffer { window, slot: s, kind: vp::PassedKind::Memory }, .. }
                if *viewer == local && *a == app && *window == w && *s == slot)
        })
    };
    let copied = |out: &[Effect]| to_app(out, app).iter().filter(|m| matches!(m, ap::HostMessage::CommitCopied { window: 1 })).count();
    // The app's buffer, passed with its handle before the frame naming it; not released while the window's picture.
    let out = whole(h, 5);
    let first = passed(&out).ok_or_else(|| format!("not passed: {out:?}"))?;
    check!(handed(&out, first), "the buffer's handle before its frame: {out:?}");
    let out = h.viewer_msg(local, vp::ViewerMessage::FrameAck { window: w, seq: 1 });
    check!(copied(&out) == 0, "released while the window's picture: {out:?}");
    // The next, in another slot; the first released once it's neither the picture nor being read.
    let out = whole(h, 6);
    check!(passed(&out).is_some_and(|s| s != first), "another slot for another buffer: {out:?}");
    check!(copied(&out) == 1, "not released once read and replaced: {out:?}");
    let out = whole(h, 5);
    check!(copied(&out) == 0, "released while the viewer may be reading it: {out:?}");
    let out = h.viewer_msg(local, vp::ViewerMessage::FrameAck { window: w, seq: 2 });
    check!(copied(&out) == 1, "not released once read: {out:?}");
    // Removed while passed: the viewer is told to let it go.
    let out = h.app_msg(app, ap::AppMessage::RemoveBuffer { buffer: 5 });
    check!(
        to_viewer(&out, local).iter().any(|m| matches!(m, vp::HostMessage::PassedBufferGone { window, .. } if *window == w)),
        "a removed buffer still passed: {out:?}"
    );
    // A viewer that can't take buffers attaches: copied from then on, for both.
    let remote = ViewerId(3);
    h.event(Event::ViewerConnected(remote));
    h.viewer_msg(remote, hello("remote"));
    let out = whole(h, 6);
    check!(passed(&out).is_none(), "passed while a viewer can't take it: {out:?}");
    check!(to_viewer(&out, remote).iter().any(|m| matches!(m, vp::HostMessage::Frame(_))), "the other viewer shown it: {out:?}");
    Ok(())
}

fn input_once(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    let w = h.window(app, 1, v)?;
    let motion = |x| InputEvent::PointerMotion { x, y: 1.0 };
    // Seq 2 by datagram before seq 1 by stream, then both again.
    let out2 = h.input_datagram(v, vp::Input { seq: 2, window: w, event: motion(2.0) });
    let out1 = h.viewer_msg(v, input(1, w, motion(1.0)));
    let again =
        [h.viewer_msg(v, input(2, w, motion(2.0))), h.input_datagram(v, vp::Input { seq: 1, window: w, event: motion(1.0) })].concat();
    check!(to_app(&out2, app).is_empty(), "applied out of order");
    let applied: Vec<&ap::HostMessage> = to_app(&out1, app);
    check!(applied.len() == 2, "seq 1 then the held seq 2: {applied:?}");
    check!(matches!(applied[0], ap::HostMessage::Input { event: InputEvent::PointerMotion { x, .. }, .. } if *x == 1.0), "in order");
    check!(to_app(&again, app).is_empty(), "applied twice");
    Ok(())
}

fn accessibility(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    let w = h.window(app, 1, v)?;
    h.viewer_msg(v, vp::ViewerMessage::ScreenReader { active: true });
    let mut run = A11yNode { id: 3, role: "TextRun".into(), value: "ab".into(), character_lengths: vec![1, 1], ..Default::default() };
    run.word_starts = vec![0];
    let nodes = [node(1, "Window", vec![2]), node(2, "Button", vec![3]), run].iter().map(pw_a11y::whole).collect();
    let tree = A11yUpdate { nodes, root: 1, focus: 2, reset: true, ..Default::default() };
    let out = h.app_msg(app, ap::AppMessage::A11yUpdate { window: 1, update: tree, input_serial: 0 });
    check!(to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::A11yUpdate { window, .. } if *window == w)), "the tree: {out:?}");
    check!(datagrams(&out, v).iter().any(|d| matches!(d, vp::HostDatagram::A11yFocus(f) if f.node == 2)), "focus by datagram too");
    let out = h.viewer_msg(v, vp::ViewerMessage::A11yAction { window: w, action: A11yAction::Click { node: 2 } });
    check!(to_app(&out, app) == [&ap::HostMessage::A11yAction { window: 1, action: A11yAction::Click { node: 2 } }], "the action: {out:?}");
    let out = h.viewer_msg(v, vp::ViewerMessage::A11yGeometry { window: w, nodes: vec![3, 2] });
    check!(
        to_app(&out, app) == [&ap::HostMessage::A11yGeometryRequest { window: 1, nodes: vec![3] }],
        "geometry for text runs only: {out:?}"
    );
    let out = h.app_msg(app, ap::AppMessage::A11yAnnounce { window: 1, text: "Saved".into(), assertive: false });
    check!(to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::A11yAnnouncement { text, .. } if text == "Saved")), "announced");
    // A change naming a child that doesn't exist: dropped, and asked for whole.
    let bad = A11yUpdate { nodes: vec![pw_a11y::whole(&node(2, "Button", vec![99]))], root: 1, ..Default::default() };
    let out = h.app_msg(app, ap::AppMessage::A11yUpdate { window: 1, update: bad, input_serial: 0 });
    check!(to_app(&out, app) == [&ap::HostMessage::A11yResync { window: 1 }], "resync: {out:?}");
    check!(!closed_app(&out, app), "a bad tree closes the app");
    Ok(())
}

fn audio(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    h.window(app, 1, v)?;
    let out =
        h.app_msg(app, ap::AppMessage::AudioOpen(ap::AudioOpen { stream: 7, window: 1, rate: 48_000, channels: 1, name: "Beep".into() }));
    check!(to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::AudioStart(_))), "started: {out:?}");
    let samples = Bytes::from(std::iter::repeat_n(0.25f32.to_le_bytes(), 480).flatten().collect::<Vec<u8>>());
    let out = h.app_msg(app, ap::AppMessage::AudioData { stream: 7, pts_us: 2_000_000, samples });
    check!(datagrams(&out, v).iter().any(|d| matches!(d, vp::HostDatagram::Audio(p) if p.pts_us == 2_000_000)), "a packet: {out:?}");
    // A second viewer attaches and drives: it listens, the first stops.
    let (v2, out) = h.attach(2);
    check!(
        to_viewer(&out, v2).iter().any(|m| matches!(m, vp::HostMessage::AudioRouting { listening: true })),
        "the driving viewer listens: {out:?}"
    );
    check!(to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::AudioRouting { listening: false })), "the other stops");
    let out = h.viewer_msg(v, vp::ViewerMessage::AudioPreference { always: true });
    check!(to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::AudioRouting { listening: true })), "always: {out:?}");
    let out = h.app_msg(app, ap::AppMessage::AudioClose { stream: 7 });
    check!(to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::AudioEnd { .. })), "ended: {out:?}");
    Ok(())
}

fn microphone(h: &mut Harness) -> Verdict {
    use pw_audio::{AudioCodec, AudioEncoder};
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    h.window(app, 1, v)?;
    // Without the grant, the stream ends at once and nobody's asked.
    let out = h.app_msg(app, ap::AppMessage::MicrophoneOpen { stream: 1 });
    check!(to_app(&out, app).iter().any(|m| matches!(m, ap::HostMessage::MicrophoneEnded { stream: 1, .. })), "refused: {out:?}");
    check!(!to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::MicrophoneWanted { .. })), "asked anyway: {out:?}");
    let grant = vp::ControlRequest {
        id: 1,
        command: Some(vp::control_request::Command::SetPermission(vp::SetPermission {
            scope: None,
            app_id: "org.example.App1".into(),
            capability: Capability::Microphone as i32,
            granted: true,
        })),
    };
    h.viewer_msg(v, vp::ViewerMessage::Control(grant));
    let out = h.app_msg(app, ap::AppMessage::MicrophoneOpen { stream: 2 });
    check!(
        to_viewer(&out, v)
            .iter()
            .any(|m| matches!(m, vp::HostMessage::MicrophoneWanted { on: true, apps } if apps == &["org.example.App1"])),
        "the driving viewer is asked: {out:?}"
    );
    let mut data = Vec::new();
    pw_audio::Raw.encoder(48_000, 1).map_err(|e| e.to_string())?.encode(&[0.25; 480], &mut data).map_err(|e| e.to_string())?;
    let packet = vp::MicrophonePacket { seq: 1, data: Bytes::from(data) };
    let out = h.viewer_msg(v, vp::ViewerMessage::Microphone(packet.clone()));
    check!(
        to_app(&out, app)
            .iter()
            .any(|m| matches!(m, ap::HostMessage::MicrophoneData { stream: 2, samples, .. } if samples.len() == 480 * 4)),
        "the app hears it: {out:?}"
    );
    // Another viewer drives: it's asked, the first stops and isn't heard.
    let (v2, out) = h.attach(2);
    check!(to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::MicrophoneWanted { on: false, .. })), "the first stops");
    check!(to_viewer(&out, v2).iter().any(|m| matches!(m, vp::HostMessage::MicrophoneWanted { on: true, .. })), "the driver is asked");
    let out = h.microphone_datagram(v, vp::MicrophonePacket { seq: 2, ..packet.clone() });
    check!(to_app(&out, app).is_empty(), "a viewer not asked was heard: {out:?}");
    let out = h.microphone_datagram(v2, packet);
    check!(to_app(&out, app).iter().any(|m| matches!(m, ap::HostMessage::MicrophoneData { .. })), "the driver heard: {out:?}");
    let out = h.app_msg(app, ap::AppMessage::MicrophoneClose { stream: 2 });
    check!(to_viewer(&out, v2).iter().any(|m| matches!(m, vp::HostMessage::MicrophoneWanted { on: false, .. })), "stopped: {out:?}");
    Ok(())
}

fn menus(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    let w = h.window(app, 1, v)?;
    let menu = Menu { items: vec![MenuItem { id: 4, label: "Copy".into(), ..Default::default() }] };
    let out = h.app_msg(app, ap::AppMessage::SetMenuBar { window: 1, menu: menu.clone() });
    check!(to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::WindowMenuBar { .. })), "menu bar: {out:?}");
    // Draft 45: the window's icon, beside its menu bar.
    let icon =
        pw_proto::common::Icon { images: vec![pw_proto::common::IconImage { width: 1, height: 1, pixels: vec![0, 0, 0xff, 0xff].into() }] };
    let out = h.app_msg(app, ap::AppMessage::SetWindowIcon { window: 1, icon: icon.clone() });
    check!(to_viewer(&out, v) == [&vp::HostMessage::WindowIcon { window: w, icon }], "icon: {out:?}");
    // Draft 44: the bar drawn natively, its choices back to the app.
    let out = h.viewer_msg(v, vp::ViewerMessage::MenuBarChoice { window: w, item: 4 });
    check!(to_app(&out, app) == [&ap::HostMessage::MenuBarChosen { window: 1, item: 4 }], "bar's choice: {out:?}");
    // Draft 49: the app's actions, offered to viewers by its app id and
    // invoked from there, with a token for the window it opens.
    let actions = vec![pw_proto::common::AppAction { id: "new".into(), label: "New Window".into() }];
    let out = h.app_msg(app, ap::AppMessage::SetActions { actions: actions.clone() });
    check!(
        to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::AppActions { actions: a, .. } if *a == actions)),
        "actions: {out:?}"
    );
    let app_id = to_viewer(&out, v)
        .iter()
        .find_map(|m| match m {
            vp::HostMessage::AppActions { app_id, .. } => Some(app_id.clone()),
            _ => None,
        })
        .unwrap_or_default();
    let out = h.viewer_msg(v, vp::ViewerMessage::InvokeAction { app_id, action: "new".into() });
    check!(
        to_app(&out, app).iter().any(|m| matches!(m, ap::HostMessage::ActionInvoked { action, .. } if action == "new")),
        "invoked: {out:?}"
    );
    let anchor = Rect { x: 1.0, y: 1.0, width: 1.0, height: 1.0 };
    let out = h.app_msg(app, ap::AppMessage::ShowMenu { window: 1, menu: 7, items: menu.clone(), anchor, input_serial: 0 });
    check!(to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::ShowMenu { menu: 7, .. })), "shown: {out:?}");
    let out = h.viewer_msg(v, vp::ViewerMessage::MenuChoice { window: w, menu: 7, item: 4 });
    check!(to_app(&out, app) == [&ap::HostMessage::MenuChosen { window: 1, menu: 7, item: 4 }], "chosen: {out:?}");
    h.app_msg(app, ap::AppMessage::ShowMenu { window: 1, menu: 8, items: menu, anchor, input_serial: 0 });
    let out = h.viewer_msg(v, vp::ViewerMessage::MenuChoice { window: w, menu: 8, item: 0 });
    check!(to_app(&out, app) == [&ap::HostMessage::MenuClosed { window: 1, menu: 8 }], "dismissed: {out:?}");
    Ok(())
}

fn popups(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    h.window(app, 1, v)?;
    let positioner =
        Positioner { anchor: Some(Rect { x: 0.0, y: 0.0, width: 2.0, height: 2.0 }), width: 3.0, height: 3.0, ..Default::default() };
    let popup = ap::NewWindow {
        window: 2,
        role: WindowRole::Popup,
        parent: 1,
        positioner: Some(positioner),
        width: 3,
        height: 3,
        ..Default::default()
    };
    let out = h.app_msg(app, ap::AppMessage::CreateWindow(popup));
    let Some(vp::HostMessage::WindowAdded(added)) = to_viewer(&out, v).first().copied() else { return Err(format!("no popup: {out:?}")) };
    check!(added.rules == 1, "its first rules: {added:?}");
    let geometry = Rect { x: 0.0, y: 2.0, width: 3.0, height: 3.0 };
    let out = h.viewer_msg(v, vp::ViewerMessage::PopupPlaced { window: added.window, geometry, rules: 1 });
    check!(to_app(&out, app) == [&ap::HostMessage::PopupConfigured { window: 2, geometry }], "placed: {out:?}");
    // New rules cross a placement by the old ones (draft 41): it's dropped,
    // and the placement by the new ones reaches the app.
    h.app_msg(app, ap::AppMessage::SetPositioner { window: 2, positioner: Positioner { width: 5.0, ..positioner } });
    let out = h.viewer_msg(v, vp::ViewerMessage::PopupPlaced { window: added.window, geometry, rules: 1 });
    check!(to_app(&out, app).is_empty(), "a placement by replaced rules dropped: {out:?}");
    let wider = Rect { width: 5.0, ..geometry };
    let out = h.viewer_msg(v, vp::ViewerMessage::PopupPlaced { window: added.window, geometry: wider, rules: 2 });
    check!(to_app(&out, app) == [&ap::HostMessage::PopupConfigured { window: 2, geometry: wider }], "placed again: {out:?}");
    Ok(())
}

fn text_field(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    h.window(app, 1, v)?;
    let field = TextField {
        enabled: true,
        caret: Some(TextCaret { rect: Some(Rect { x: 1.0, y: 1.0, width: 1.0, height: 2.0 }), ..Default::default() }),
        ..Default::default()
    };
    let out = h.app_msg(app, ap::AppMessage::SetTextField { window: 1, field, input_serial: 0 });
    check!(to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::TextField { .. })), "mirrored: {out:?}");
    Ok(())
}

fn scroll_and_pointer(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    let w = h.window(app, 1, v)?;
    let area = ScrollArea {
        id: 1,
        rect: Some(Rect { x: 0.0, y: 0.0, width: 4.0, height: 4.0 }),
        mode: ScrollMode::Remember as i32,
        ..Default::default()
    };
    let out = h.app_msg(app, ap::AppMessage::SetScrollAreas { window: 1, areas: vec![area] });
    check!(to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::ScrollAreas { .. })), "areas: {out:?}");
    let out = h.app_msg(app, ap::AppMessage::PointerConstraint { window: 1, kind: ConstraintKind::Lock, region: None });
    check!(
        to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::PointerConstraint { kind: ConstraintKind::Lock, .. })),
        "lock: {out:?}"
    );
    let out = h.viewer_msg(v, vp::ViewerMessage::ConstraintChanged { window: w, active: true });
    check!(to_app(&out, app) == [&ap::HostMessage::PointerConstraintChanged { window: 1, active: true }], "engaged: {out:?}");
    let out = h.viewer_msg(v, input(1, w, InputEvent::PointerRelative { dx: 3.0, dy: -1.0 }));
    check!(
        to_app(&out, app).iter().any(|m| matches!(m, ap::HostMessage::Input { event: InputEvent::PointerRelative { .. }, .. })),
        "relative motion"
    );
    let out = h.app_msg(app, ap::AppMessage::WarpPointer { window: 1, x: 2.0, y: 2.0 });
    check!(to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::WarpPointer { .. })), "warp: {out:?}");
    let out = h.app_msg(app, ap::AppMessage::InhibitShortcuts { window: 1, inhibit: true });
    check!(to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::ShortcutsInhibited { inhibit: true, .. })), "inhibit: {out:?}");
    Ok(())
}

fn records(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    let layout =
        KeyboardLayout { keys: vec![KeyLevels { code: "KeyQ".into(), levels: vec!["a".into(), "A".into()], dead: vec![false, false] }] };
    let out = h.viewer_msg(v, vp::ViewerMessage::KeyboardLayout(layout.clone()));
    check!(to_app(&out, app) == [&ap::HostMessage::KeyboardLayout(layout)], "the driving viewer's layout to apps: {out:?}");
    let theme = Theme { color_scheme: ColorScheme::Dark as i32, ..Default::default() };
    let out = h.viewer_msg(v, vp::ViewerMessage::SetTheme(Box::new(theme.clone())));
    check!(to_app(&out, app).contains(&&ap::HostMessage::Theme(Box::new(theme.clone()))), "theme to apps");
    check!(to_viewer(&out, v).contains(&&vp::HostMessage::Theme(Box::new(theme))), "and viewers");
    let settings = AccessibilitySettings { sticky_keys: true, ..Default::default() };
    let out = h.viewer_msg(v, vp::ViewerMessage::SetAccessibilitySettings(settings));
    check!(to_app(&out, app).contains(&&ap::HostMessage::AccessibilitySettings(settings)), "settings to apps");
    check!(to_viewer(&out, v).contains(&&vp::HostMessage::AccessibilitySettings(settings)), "and viewers");
    Ok(())
}

fn drag_and_drop(h: &mut Harness) -> Verdict {
    let (a1, a2) = (h.app(1)?, h.app(2)?);
    let v = h.viewer(1)?;
    let (w1, w2) = (h.window(a1, 1, v)?, h.window(a2, 1, v)?);
    let text = || vec!["text/plain".to_string()];
    let start = ap::AppMessage::StartDrag { window: 1, types: text(), actions: 3, icon: None };
    let out = h.app_msg(a1, start.clone());
    check!(to_app(&out, a1) == [&ap::HostMessage::DragEnded { action: 0 }], "no drag without a held button: {out:?}");
    h.viewer_msg(v, input(1, w1, InputEvent::PointerButton { button: 0, pressed: true }));
    let out = h.app_msg(a1, start);
    check!(
        to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::DragStarted { window, .. } if *window == w1)),
        "the device runs it: {out:?}"
    );
    let over = |x| vp::ViewerMessage::DragOver { window: w2, x, y: 1.0, types: Vec::new(), actions: 0 };
    let out = h.viewer_msg(v, over(1.0));
    check!(
        to_app(&out, a2).iter().any(|m| matches!(m, ap::HostMessage::DragEntered { types, .. } if *types == text())),
        "entered: {out:?}"
    );
    let out = h.viewer_msg(v, over(2.0));
    check!(to_app(&out, a2).iter().any(|m| matches!(m, ap::HostMessage::DragMotion { .. })), "moved: {out:?}");
    let out = h.app_msg(a2, ap::AppMessage::DragFeedback { window: 1, accepted_type: "text/plain".into(), action: 1 });
    check!(to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::DragStatus { accepted: true, .. })), "status: {out:?}");
    let out = h.viewer_msg(v, vp::ViewerMessage::DragLeave { window: w2 });
    check!(to_app(&out, a2).iter().any(|m| matches!(m, ap::HostMessage::DragLeft { .. })), "left: {out:?}");
    h.viewer_msg(v, over(3.0));
    let out = h.viewer_msg(v, vp::ViewerMessage::Drop { window: w2, x: 3.0, y: 1.0, action: 1 });
    check!(to_app(&out, a2).iter().any(|m| matches!(m, ap::HostMessage::Dropped { action: 1, .. })), "dropped: {out:?}");
    let out = h.app_msg(a2, ap::AppMessage::ClipboardRead { request: 9, selection: Selection::Drag, mime: "text/plain".into() });
    let fetch =
        to_app(&out, a1).iter().find_map(|m| if let ap::HostMessage::ClipboardRequest { request, .. } = m { Some(*request) } else { None });
    let fetch = fetch.ok_or_else(|| format!("read from the source: {out:?}"))?;
    let out = h.app_msg(a1, ap::AppMessage::ClipboardData { request: fetch, data: Some(Bytes::from_static(b"dragged")) });
    check!(to_app(&out, a2) == [&ap::HostMessage::ClipboardContents { request: 9, data: Some(Bytes::from_static(b"dragged")) }], "{out:?}");
    let out = h.app_msg(a2, ap::AppMessage::FinishDrop { window: 1, action: 1 });
    check!(to_app(&out, a1).first() == Some(&&ap::HostMessage::DragEnded { action: 1 }), "the source hears: {out:?}");
    // A drag leaving the session ends with what the device did.
    h.viewer_msg(v, input(2, w1, InputEvent::PointerButton { button: 0, pressed: true }));
    h.app_msg(a1, ap::AppMessage::StartDrag { window: 1, types: text(), actions: 1, icon: None });
    let out = h.viewer_msg(v, vp::ViewerMessage::DragDone { action: 1 });
    check!(to_app(&out, a1).first() == Some(&&ap::HostMessage::DragEnded { action: 1 }), "done outside: {out:?}");
    Ok(())
}

fn clipboard(h: &mut Harness) -> Verdict {
    let (a1, a2) = (h.app(1)?, h.app(2)?);
    let v = h.viewer(1)?;
    let text = || vec!["text/plain".to_string()];
    let out = h.app_msg(a1, ap::AppMessage::ClipboardOffer { selection: Selection::Clipboard, types: text(), sensitive: false });
    let request =
        to_app(&out, a1).iter().find_map(|m| if let ap::HostMessage::ClipboardRequest { request, .. } = m { Some(*request) } else { None });
    let request = request.ok_or_else(|| format!("copied at once: {out:?}"))?;
    check!(to_app(&out, a2).iter().any(|m| matches!(m, ap::HostMessage::ClipboardOffered { .. })), "other apps hear of it");
    check!(to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::ClipboardOffered { .. })), "and the driving viewer's device");
    h.app_msg(a1, ap::AppMessage::ClipboardData { request, data: Some(Bytes::from_static(b"one")) });
    h.event(Event::AppGone(a1));
    let out = h.app_msg(a2, ap::AppMessage::ClipboardRead { request: 3, selection: Selection::Clipboard, mime: "text/plain".into() });
    check!(
        to_app(&out, a2) == [&ap::HostMessage::ClipboardContents { request: 3, data: Some(Bytes::from_static(b"one")) }],
        "it outlived its app: {out:?}"
    );
    // The device copies: apps hear of it, and a read fetches from the device.
    let out = h.viewer_msg(v, vp::ViewerMessage::ClipboardOffer { selection: Selection::Primary, types: text() });
    let fetch = to_viewer(&out, v)
        .iter()
        .find_map(|m| if let vp::HostMessage::ClipboardRequest { request, .. } = m { Some(*request) } else { None });
    check!(
        to_app(&out, a2).iter().any(|m| matches!(m, ap::HostMessage::ClipboardOffered { selection: Selection::Primary, .. })),
        "apps hear of the device's copy"
    );
    if let Some(fetch) = fetch {
        h.viewer_msg(v, vp::ViewerMessage::ClipboardData { request: fetch, data: Some(Bytes::from_static(b"two")) });
    }
    let out = h.app_msg(a2, ap::AppMessage::ClipboardRead { request: 4, selection: Selection::Primary, mime: "text/plain".into() });
    let fetched = to_viewer(&out, v)
        .iter()
        .find_map(|m| if let vp::HostMessage::ClipboardRequest { request, .. } = m { Some(*request) } else { None });
    let out = match fetched {
        Some(r) => h.viewer_msg(v, vp::ViewerMessage::ClipboardData { request: r, data: Some(Bytes::from_static(b"two")) }),
        None => out,
    };
    check!(
        to_app(&out, a2) == [&ap::HostMessage::ClipboardContents { request: 4, data: Some(Bytes::from_static(b"two")) }],
        "read from the device: {out:?}"
    );
    // The device pastes the session's selection (copied from the app at once).
    let out = h.app_msg(a2, ap::AppMessage::ClipboardOffer { selection: Selection::Clipboard, types: text(), sensitive: false });
    let asked =
        to_app(&out, a2).iter().find_map(|m| if let ap::HostMessage::ClipboardRequest { request, .. } = m { Some(*request) } else { None });
    if let Some(r) = asked {
        h.app_msg(a2, ap::AppMessage::ClipboardData { request: r, data: Some(Bytes::from_static(b"three")) });
    }
    let out = h.viewer_msg(v, vp::ViewerMessage::ClipboardRead { request: 9, selection: Selection::Clipboard, mime: "text/plain".into() });
    check!(
        to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::ClipboardContents { request: 9, .. })),
        "the device got it: {out:?}"
    );
    Ok(())
}

fn clipboard_parts(h: &mut Harness) -> Verdict {
    use pw_proto::records::CLIPBOARD_PART;
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    // An app on draft 45, which can't join parts.
    let old = AppId(2);
    h.event(Event::AppConnected(old));
    h.app_msg(old, ap::AppMessage::Hello { version: 45, app_id: "org.example.Old".into() });
    let png = || vec!["image/png".to_string()];
    // Twice the viewers' message limit, from the device in parts (fetched
    // as it's offered, or as it's read).
    let big: Vec<u8> = (0..(2 << 20) + 5).map(|i| (i % 251) as u8).collect();
    let fetch = |out: &[Effect]| {
        to_viewer(out, v).iter().find_map(|m| if let vp::HostMessage::ClipboardRequest { request, .. } = m { Some(*request) } else { None })
    };
    let offered = h.viewer_msg(v, vp::ViewerMessage::ClipboardOffer { selection: Selection::Clipboard, types: png() });
    let read = ap::AppMessage::ClipboardRead { request: 5, selection: Selection::Clipboard, mime: "image/png".into() };
    let out = h.app_msg(app, read.clone());
    let request = fetch(&offered).or_else(|| fetch(&out)).ok_or_else(|| format!("no fetch from the device: {out:?}"))?;
    h.app_msg(old, read);
    let mut out = Vec::new();
    for part in big.chunks(CLIPBOARD_PART).take(big.len() / CLIPBOARD_PART) {
        out = h.viewer_msg(v, vp::ViewerMessage::ClipboardPart { request, data: Bytes::copy_from_slice(part) });
        check!(to_app(&out, app).is_empty(), "a part answered a read: {out:?}");
    }
    let last = Bytes::copy_from_slice(&big[big.len() / CLIPBOARD_PART * CLIPBOARD_PART..]);
    out.extend(h.viewer_msg(v, vp::ViewerMessage::ClipboardData { request, data: Some(last) }));
    // To the app on draft 46: in parts again, joined the device's data.
    let mut joined = Vec::new();
    let mut ended = false;
    for m in to_app(&out, app) {
        match m {
            ap::HostMessage::ClipboardPart { request: 5, data } if !ended => {
                check!(data.len() <= CLIPBOARD_PART, "a part past the limit");
                joined.extend_from_slice(data);
            }
            ap::HostMessage::ClipboardContents { request: 5, data: Some(data) } if !ended => {
                joined.extend_from_slice(data);
                ended = true;
            }
            m => return Err(format!("unexpected: {m:?}")),
        }
    }
    check!(ended && joined == big, "joined {} of {} bytes", joined.len(), big.len());
    // To the app before it: missing, not a message past its limit.
    check!(
        to_app(&out, old) == [&ap::HostMessage::ClipboardContents { request: 5, data: None }],
        "the old app: {:?}",
        to_app(&out, old).iter().map(|m| std::mem::discriminant(*m)).collect::<Vec<_>>()
    );
    Ok(())
}

fn clipboard_files(h: &mut Harness) -> Verdict {
    use pw_proto::{
        common::{FileEntry, FileList},
        records::{FILE_LIST, encode_file_list},
    };
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    let types = vec![FILE_LIST.to_string(), "text/uri-list".to_string()];
    let offered = h.viewer_msg(v, vp::ViewerMessage::ClipboardOffer { selection: Selection::Clipboard, types });
    // The device's list: a file of 6 bytes, read 4 at a time (the harness's
    // reads), in a folder.
    let folder = FileEntry { path: "d".into(), size: 0, folder: true };
    let file = FileEntry { path: "d/a b".into(), size: 6, folder: false };
    let list = encode_file_list(&FileList { transfer: 9, entries: vec![folder, file] });
    let mut out = offered;
    let mut pasted = false;
    let mut stored = Vec::new();
    for _ in 0..16 {
        let mut next = Vec::new();
        for m in to_viewer(&out, v) {
            match m {
                vp::HostMessage::ClipboardRequest { request, mime, .. } => {
                    let data = (mime == FILE_LIST).then(|| list.clone());
                    next.extend(h.viewer_msg(v, vp::ViewerMessage::ClipboardData { request: *request, data }));
                }
                vp::HostMessage::FileRead { read, transfer: 9, entry: 1, offset, length } => {
                    let bytes = &b"abcdef"[*offset as usize..*offset as usize + *length as usize];
                    next.extend(h.viewer_msg(v, vp::ViewerMessage::FileData { read: *read, data: Some(Bytes::copy_from_slice(bytes)) }));
                }
                m @ vp::HostMessage::FileRead { .. } => return Err(format!("a read of what wasn't offered: {m:?}")),
                _ => {}
            }
        }
        stored.extend(out.iter().filter_map(|e| if let Effect::Store(op) = e { Some(op.clone()) } else { None }));
        if let Some(m) = to_app(&out, app).iter().find(|m| matches!(m, ap::HostMessage::ClipboardContents { request: 6, .. })) {
            let want = ap::HostMessage::ClipboardContents { request: 6, data: Some(Bytes::from_static(b"file:///transfers/1/d\r\n")) };
            check!(**m == want, "the paste's answer: {m:?}");
            pasted = true;
            break;
        }
        if !pasted && next.is_empty() {
            next =
                h.app_msg(app, ap::AppMessage::ClipboardRead { request: 6, selection: Selection::Clipboard, mime: "text/uri-list".into() });
        }
        out = next;
    }
    check!(pasted, "the paste was never answered");
    use pw_files::Store;
    let writes: Vec<(u64, &[u8])> =
        stored.iter().filter_map(|s| if let Store::Write { offset, data, .. } = s { Some((*offset, &data[..])) } else { None }).collect();
    check!(writes == [(0, b"abcd".as_slice()), (4, b"ef".as_slice())], "written: {stored:?}");
    check!(
        stored.first() == Some(&Store::Folder { job: 1, path: String::new() })
            && stored.contains(&Store::Folder { job: 1, path: "d".into() })
            && stored.contains(&Store::File { job: 1, path: "d/a b".into(), size: 6 }),
        "made: {stored:?}"
    );
    Ok(())
}

fn clipboard_served_files(h: &mut Harness) -> Verdict {
    use pw_files::{
        offers::Entry,
        serve::{Serve, Served},
    };
    use pw_proto::records::{FILE_LIST, file_list};
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    let types = vec!["text/uri-list".to_string()];
    let copied = h.app_msg(app, ap::AppMessage::ClipboardOffer { selection: Selection::Clipboard, types, sensitive: false });
    // Offered to the device as their contents too.
    let offered = to_viewer(&copied, v)
        .into_iter()
        .find_map(|m| if let vp::HostMessage::ClipboardOffered { types, .. } = m { Some(types.clone()) } else { None });
    check!(offered.as_deref() == Some(&[FILE_LIST.to_string(), "text/uri-list".to_string()][..]), "offered: {offered:?}");
    // The device reads the list: the app's paths are read, then walked.
    // (The broker asks a copy's first types at once, or at the read.)
    let out = h.viewer_msg(v, vp::ViewerMessage::ClipboardRead { request: 3, selection: Selection::Clipboard, mime: FILE_LIST.into() });
    let asked = |m: &&ap::HostMessage| matches!(m, ap::HostMessage::ClipboardRequest { .. });
    let first = to_app(&copied, app).into_iter().chain(to_app(&out, app)).find(asked).cloned();
    let Some(ap::HostMessage::ClipboardRequest { request, mime, .. }) = first else {
        return Err(format!("the app wasn't asked for its paths: {out:?}"));
    };
    check!(mime == "text/uri-list", "asked for {mime}");
    let data = Some(Bytes::from_static(b"file:///home/me/a%20b.txt\r\n"));
    let out = h.app_msg(app, ap::AppMessage::ClipboardData { request, data });
    let Some(Effect::Serve(Serve::Walk { request: walk, paths })) = out.iter().find(|e| matches!(e, Effect::Serve(_))).cloned() else {
        return Err(format!("not walked: {out:?}"));
    };
    check!(paths == ["/home/me/a b.txt"], "walked {paths:?}");
    let local = "/home/me/a b.txt".to_string();
    let items = vec![vec![Entry { path: "a b.txt".into(), size: 6, folder: false, local: local.clone() }]];
    let out = h.event(Event::Served(Served::Walked { request: walk, items }));
    let Some(vp::HostMessage::ClipboardContents { request: 3, data: Some(list) }) = to_viewer(&out, v).into_iter().next().cloned() else {
        return Err(format!("no list: {out:?}"));
    };
    let list = file_list(&list).map_err(|e| format!("{e:?}"))?;
    check!(list.entries.len() == 1 && list.entries[0].path == "a b.txt" && list.entries[0].size == 6, "list: {list:?}");
    // Its bytes, read where they are.
    let read = vp::ViewerMessage::FileRead { read: 5, transfer: list.transfer, entry: 0, offset: 2, length: 4 };
    let out = h.viewer_msg(v, read);
    let Some(Effect::Serve(Serve::Read { request: r, local: at, offset: 2, length: 4 })) =
        out.iter().find(|e| matches!(e, Effect::Serve(_))).cloned()
    else {
        return Err(format!("not read: {out:?}"));
    };
    check!(at == local, "read {at}");
    let out = h.event(Event::Served(Served::Read { request: r, data: Some(Bytes::from_static(b"cdef")) }));
    let want = vp::HostMessage::FileData { read: 5, data: Some(Bytes::from_static(b"cdef")) };
    check!(to_viewer(&out, v).first() == Some(&&want), "answered: {out:?}");
    // Past the file: missing, without reading.
    let out = h.viewer_msg(v, vp::ViewerMessage::FileRead { read: 6, transfer: list.transfer, entry: 0, offset: 4, length: 4 });
    let want = vp::HostMessage::FileData { read: 6, data: None };
    check!(to_viewer(&out, v).first() == Some(&&want), "past its end: {out:?}");
    Ok(())
}

fn keyboard_focus(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    let w = h.window(app, 1, v)?;
    let focus = |focused| InputEvent::KeyboardFocus { focused };
    let told = |out: &[Effect], on: bool| {
        to_app(out, app).iter().find_map(|m| match m {
            ap::HostMessage::Input { window: 1, event: InputEvent::KeyboardFocus { focused }, serial, seat: 0 } if *focused == on => {
                Some(*serial)
            }
            _ => None,
        })
    };
    let out = h.viewer_msg(v, input(1, w, focus(true)));
    let serial = told(&out, true).ok_or_else(|| format!("the driving viewer's focus reaches the app: {out:?}"))?;
    // The desktop's act, not the user's: no activation token for it.
    let out = h.app_msg(app, ap::AppMessage::RequestActivationToken { request: 1, input_serial: serial });
    check!(
        to_app(&out, app).iter().any(|m| matches!(m, ap::HostMessage::ActivationToken { token: None, .. })),
        "no token for focus: {out:?}"
    );
    // Another viewer attaches and drives: the first's focus is let go.
    let (v2, out) = h.attach(2);
    check!(told(&out, false).is_some(), "the viewer that stopped driving lets it go: {out:?}");
    // A viewer that isn't driving neither takes over by focus nor reaches the app.
    let out = h.viewer_msg(v, input(2, w, focus(true)));
    check!(to_app(&out, app).is_empty(), "a non-driver's focus dropped: {out:?}");
    let out = h.viewer_msg(v2, input(1, w, focus(true)));
    check!(told(&out, true).is_some(), "still the second's to give: {out:?}");
    let out = h.event(Event::ViewerGone(v2));
    check!(told(&out, false).is_some(), "a viewer that leaves lets it go: {out:?}");
    Ok(())
}

fn activation(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    let w = h.window(app, 1, v)?;
    let out = h.viewer_msg(v, input(1, w, InputEvent::PointerButton { button: 0, pressed: true }));
    let serial = to_app(&out, app)
        .iter()
        .find_map(|m| if let ap::HostMessage::Input { serial, .. } = m { Some(*serial) } else { None })
        .ok_or("no input")?;
    let out = h.app_msg(app, ap::AppMessage::RequestActivationToken { request: 1, input_serial: serial });
    let token = to_app(&out, app)
        .iter()
        .find_map(|m| if let ap::HostMessage::ActivationToken { token: Some(t), .. } = m { Some(t.clone()) } else { None });
    let token = token.ok_or_else(|| format!("a token for recent input: {out:?}"))?;
    let out = h.app_msg(app, ap::AppMessage::Activate { window: 1, token: token.clone() });
    check!(to_viewer(&out, v) == [&vp::HostMessage::FocusWindow { window: w }], "focused: {out:?}");
    let out = h.app_msg(app, ap::AppMessage::Activate { window: 1, token });
    check!(to_viewer(&out, v) == [&vp::HostMessage::DemandsAttention { window: w }], "a spent token only asks for attention: {out:?}");
    let out = h.app_msg(app, ap::AppMessage::RequestAttention { window: 1 });
    check!(to_viewer(&out, v) == [&vp::HostMessage::DemandsAttention { window: w }], "attention: {out:?}");
    // Capabilities (draft 15): a request waits for a controlling device; the
    // grant reaches the app and is remembered; a revocation reaches it too.
    let out = h.app_msg(
        app,
        ap::AppMessage::RequestCapability { scope: Default::default(), capability: Capability::ScreenCapture, reason: "share".into() },
    );
    check!(to_app(&out, app).is_empty(), "a request nobody decided was answered: {out:?}");
    let list = vp::ControlRequest { id: 9, command: Some(vp::control_request::Command::ListPermissions(vp::ListPermissions {})) };
    let out = h.viewer_msg(v, vp::ViewerMessage::Control(list));
    check!(
        to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::ControlReply(vp::ControlReply { result: Some(vp::control_reply::Result::Permissions(p)), .. }) if p.pending.len() == 1)),
        "the request pending: {out:?}"
    );
    let set = |granted| vp::ControlRequest {
        id: 10,
        command: Some(vp::control_request::Command::SetPermission(vp::SetPermission {
            scope: None,
            app_id: "org.example.App1".into(),
            capability: Capability::ScreenCapture as i32,
            granted,
        })),
    };
    let out = h.viewer_msg(v, vp::ViewerMessage::Control(set(true)));
    let granted = ap::HostMessage::CapabilityResult { capability: Capability::ScreenCapture, granted: true };
    check!(to_app(&out, app) == [&granted], "the grant reached the app: {out:?}");
    let out = h.app_msg(
        app,
        ap::AppMessage::RequestCapability { scope: Default::default(), capability: Capability::ScreenCapture, reason: "again".into() },
    );
    check!(to_app(&out, app) == [&granted], "remembered: {out:?}");
    let out = h.viewer_msg(v, vp::ViewerMessage::Control(set(false)));
    check!(
        to_app(&out, app) == [&ap::HostMessage::CapabilityResult { capability: Capability::ScreenCapture, granted: false }],
        "revoked: {out:?}"
    );
    Ok(())
}

fn layout_and_control(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let (v1, v2) = (h.viewer(1)?, h.viewer(2)?);
    let w = h.window(app, 1, v1)?;
    let out = h.viewer_msg(v1, vp::ViewerMessage::ClaimLayout);
    check!(to_viewer(&out, v1).iter().any(|m| matches!(m, vp::HostMessage::Layout { authority: true, .. })), "granted: {out:?}");
    let record = vp::LayoutRecord {
        workspaces: vec![vp::Workspace {
            id: 1,
            tiles: Some(vp::LayoutNode { node: Some(vp::layout_node::Node::Window(w)) }),
            ..Default::default()
        }],
        active_workspace: 1,
        focus: w,
        screen_width: 1280.0,
        screen_height: 800.0,
    };
    check!(h.viewer_msg(v2, vp::ViewerMessage::SetLayout(record.clone())).is_empty(), "only the authority writes it");
    let out = h.viewer_msg(v1, vp::ViewerMessage::SetLayout(record.clone()));
    check!(to_viewer(&out, v2).contains(&&vp::HostMessage::Layout { record, authority: false }), "mirrored: {out:?}");
    let list = vp::ControlRequest { id: 5, command: Some(vp::control_request::Command::ListWindows(vp::ListWindows {})) };
    let out = h.viewer_msg(v2, vp::ViewerMessage::Control(list));
    check!(to_viewer(&out, v2).iter().any(|m| matches!(m, vp::HostMessage::ControlReply(r) if r.id == 5)), "replied: {out:?}");
    Ok(())
}

fn system_windows(h: &mut Harness) -> Verdict {
    let v = h.viewer(1)?;
    let prompt = AppId(9);
    h.event(Event::SystemAppConnected(prompt));
    h.app_msg(prompt, ap::AppMessage::Hello { version: VERSION, app_id: "host.prompt".into() });
    let out = h.app_msg(prompt, ap::AppMessage::CreateWindow(ap::NewWindow { window: 1, width: 4, height: 4, ..Default::default() }));
    check!(to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::WindowAdded(a) if a.system)), "marked system: {out:?}");
    let app = h.app(1)?;
    let out = h.app_msg(app, ap::AppMessage::CreateWindow(ap::NewWindow { window: 1, width: 4, height: 4, ..Default::default() }));
    check!(to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::WindowAdded(a) if !a.system)), "an app's isn't");
    // The permission prompt (draft 18): the host's client hears a request
    // and decides it; an app can't.
    let out = h.app_msg(
        app,
        ap::AppMessage::RequestCapability { scope: Default::default(), capability: Capability::Microphone, reason: "calls".into() },
    );
    check!(
        to_app(&out, prompt).iter().any(|m| matches!(m, ap::HostMessage::CapabilitiesPending(p) if p.len() == 1 && p[0].reason == "calls")),
        "the prompt hears it: {out:?}"
    );
    let decide = ap::AppMessage::DecideCapability {
        scope: Default::default(),
        app_id: "org.example.App1".into(),
        capability: Capability::Microphone,
        granted: true,
    };
    let out = h.app_msg(prompt, decide.clone());
    check!(
        to_app(&out, app) == [&ap::HostMessage::CapabilityResult { capability: Capability::Microphone, granted: true }],
        "the decision answers the app: {out:?}"
    );
    let out = h.app_msg(app, decide);
    check!(closed_app(&out, app), "an app decided: {out:?}");
    Ok(())
}

fn screen_capture(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let caller = h.app(2)?;
    let v = h.viewer(1)?;
    let w = h.window(app, 1, v)?;
    let prompt = AppId(9);
    h.event(Event::SystemAppConnected(prompt));
    h.app_msg(prompt, ap::AppMessage::Hello { version: VERSION, app_id: "host.prompt".into() });
    let out = h.app_msg(caller, ap::AppMessage::CaptureOpen { stream: 1, desktop: false });
    check!(to_app(&out, caller).iter().any(|m| matches!(m, ap::HostMessage::CaptureEnded { stream: 1, .. })), "refused without the grant");
    let grant = vp::ControlRequest {
        id: 1,
        command: Some(vp::control_request::Command::SetPermission(vp::SetPermission {
            scope: None,
            app_id: "org.example.App2".into(),
            capability: Capability::ScreenCapture as i32,
            granted: true,
        })),
    };
    h.viewer_msg(v, vp::ViewerMessage::Control(grant));
    let out = h.app_msg(caller, ap::AppMessage::CaptureOpen { stream: 2, desktop: false });
    let request = to_app(&out, prompt).iter().find_map(|m| match m {
        ap::HostMessage::CapturePick { request, windows, .. } if windows.iter().any(|c| c.window == w) => Some(*request),
        _ => None,
    });
    let request = request.ok_or_else(|| format!("the prompt was asked to pick, offering the window: {out:?}"))?;
    let out = h.app_msg(prompt, ap::AppMessage::CapturePicked { request, window: w, desktop: false });
    check!(to_app(&out, caller).iter().any(|m| matches!(m, ap::HostMessage::CaptureStarted { stream: 2, .. })), "started: {out:?}");
    check!(to_app(&out, caller).iter().any(|m| matches!(m, ap::HostMessage::CaptureFrame { stream: 2, .. })), "a frame: {out:?}");
    check!(h.app_msg(caller, ap::AppMessage::CaptureClose { stream: 2 }).is_empty(), "closed quietly");
    // Draft 39: offered the desktop, the user picks it, and the capture ends there.
    let out = h.app_msg(caller, ap::AppMessage::CaptureOpen { stream: 3, desktop: true });
    let request = to_app(&out, prompt).iter().find_map(|m| match m {
        ap::HostMessage::CapturePick { request, desktop: true, .. } => Some(*request),
        _ => None,
    });
    let request = request.ok_or_else(|| format!("the prompt was asked to pick, offering the desktop: {out:?}"))?;
    let out = h.app_msg(prompt, ap::AppMessage::CapturePicked { request, window: 0, desktop: true });
    check!(
        to_app(&out, caller).iter().any(|m| matches!(m, ap::HostMessage::CaptureEnded { stream: 3, desktop: true, .. })),
        "ended for the desktop: {out:?}"
    );
    Ok(())
}

fn app_control(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let tool = h.app(2)?;
    let v = h.viewer(1)?;
    let w = h.window(app, 1, v)?;
    let ask =
        |h: &mut Harness, id, command| h.app_msg(tool, ap::AppMessage::HostControl(vp::ControlRequest { id, command: Some(command) }));
    let list = vp::control_request::Command::ListWindows(vp::ListWindows {});
    let out = ask(h, 1, list.clone());
    check!(
        to_app(&out, tool)
            .iter()
            .any(|m| matches!(m, ap::HostMessage::HostControlReply(r) if matches!(r.result, Some(vp::control_reply::Result::Error(_))))),
        "refused without the grant: {out:?}"
    );
    for capability in [Capability::WindowControl, Capability::InputInjection] {
        let grant = vp::ControlRequest {
            id: 1,
            command: Some(vp::control_request::Command::SetPermission(vp::SetPermission {
                scope: None,
                app_id: "org.example.App2".into(),
                capability: capability as i32,
                granted: true,
            })),
        };
        h.viewer_msg(v, vp::ViewerMessage::Control(grant));
    }
    let out = ask(h, 2, list);
    check!(
        to_app(&out, tool).iter().any(|m| matches!(m, ap::HostMessage::HostControlReply(r) if matches!(&r.result, Some(vp::control_reply::Result::Windows(l)) if l.windows.iter().any(|i| i.window == w)))),
        "the windows listed: {out:?}"
    );
    let event = InputEvent::PointerButton { button: 0, pressed: true }.to_wire();
    let out = ask(h, 3, vp::control_request::Command::Input(vp::ScriptedInput { window: w, event: Some(event.clone()) }));
    check!(to_app(&out, app).iter().any(|m| matches!(m, ap::HostMessage::Input { .. })), "the input reached the window's app: {out:?}");
    check!(
        to_viewer(&out, v)
            .iter()
            .any(|m| matches!(m, vp::HostMessage::AppsInControl { apps } if apps.iter().any(|a| a == "org.example.App2"))),
        "the viewer was told the app is in control: {out:?}"
    );
    // Draft 25: a grant scoped to another app's windows doesn't reach this one.
    let scoped = vp::ControlRequest {
        id: 2,
        command: Some(vp::control_request::Command::SetPermission(vp::SetPermission {
            app_id: "org.example.App2".into(),
            capability: Capability::InputInjection as i32,
            granted: true,
            scope: Some(pw_proto::common::GrantScope { apps: vec!["org.example.Elsewhere".into()], for_seconds: 0 }),
        })),
    };
    h.viewer_msg(v, vp::ViewerMessage::Control(scoped));
    let out = ask(h, 4, vp::control_request::Command::Input(vp::ScriptedInput { window: w, event: Some(event) }));
    check!(
        !to_app(&out, app).iter().any(|m| matches!(m, ap::HostMessage::Input { .. })),
        "a grant for another app's windows reached this one: {out:?}"
    );
    Ok(())
}

fn assistive_apps(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let reader = h.app(2)?;
    let v = h.viewer(1)?;
    let w = h.window(app, 1, v)?;
    let tree = A11yUpdate { nodes: vec![pw_a11y::whole(&node(1, "Button", vec![]))], removed: vec![], root: 1, focus: 1, reset: true };
    h.app_msg(app, ap::AppMessage::A11yUpdate { window: 1, update: tree, input_serial: 0 });
    let out = h.app_msg(reader, ap::AppMessage::A11yWatch { on: true });
    check!(to_app(&out, reader).iter().any(|m| matches!(m, ap::HostMessage::A11yWatchEnded { .. })), "refused without the grant: {out:?}");
    let grant = vp::ControlRequest {
        id: 1,
        command: Some(vp::control_request::Command::SetPermission(vp::SetPermission {
            scope: None,
            app_id: "org.example.App2".into(),
            capability: Capability::AssistiveTechnology as i32,
            granted: true,
        })),
    };
    h.viewer_msg(v, vp::ViewerMessage::Control(grant));
    let out = h.app_msg(reader, ap::AppMessage::A11yWatch { on: true });
    check!(
        to_app(&out, reader)
            .iter()
            .any(|m| matches!(m, ap::HostMessage::A11yTreeOf { window, update, .. } if *window == w && update.nodes.len() == 1)),
        "the window's tree: {out:?}"
    );
    let out = h.app_msg(reader, ap::AppMessage::A11yActOn { window: w, action: A11yAction::Click { node: 1 } });
    check!(to_app(&out, app) == [&ap::HostMessage::A11yAction { window: 1, action: A11yAction::Click { node: 1 } }], "acted: {out:?}");
    Ok(())
}

fn notifications(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    let notify = ap::AppMessage::Notify { id: 4, summary: "Build done".into(), body: String::new(), urgency: 1 };
    let out = h.app_msg(app, notify.clone());
    check!(
        to_app(&out, app).iter().any(|m| matches!(m, ap::HostMessage::NotificationClosed { id: 4, activated: false, .. })),
        "refused without the grant: {out:?}"
    );
    let grant = vp::ControlRequest {
        id: 1,
        command: Some(vp::control_request::Command::SetPermission(vp::SetPermission {
            scope: None,
            app_id: "org.example.App1".into(),
            capability: Capability::Notify as i32,
            granted: true,
        })),
    };
    h.viewer_msg(v, vp::ViewerMessage::Control(grant));
    let out = h.app_msg(app, notify);
    let shown = to_viewer(&out, v).iter().find_map(|m| match m {
        vp::HostMessage::Notification { notification, summary, .. } if summary == "Build done" => Some(*notification),
        _ => None,
    });
    let Some(id) = shown else { return Err(format!("shown on the driving viewer: {out:?}")) };
    let out = h.viewer_msg(v, vp::ViewerMessage::NotificationAnswered { notification: id, activated: true });
    check!(
        to_app(&out, app).iter().any(|m| matches!(m, ap::HostMessage::NotificationClosed { id: 4, activated: true, .. })),
        "the click reached the app: {out:?}"
    );
    h.app_msg(app, ap::AppMessage::Notify { id: 5, summary: "Later".into(), body: String::new(), urgency: 0 });
    let out = h.app_msg(app, ap::AppMessage::CloseNotification { id: 5 });
    check!(
        to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::NotificationWithdrawn { .. })),
        "withdrawn from the viewer: {out:?}"
    );
    Ok(())
}

fn theme_set_by_an_app(h: &mut Harness) -> Verdict {
    use pw_proto::common::{Setting, SettingValue};
    let (switcher, other) = (h.app(1)?, h.app(2)?);
    let v = h.viewer(1)?;
    let icons = Setting {
        namespace: "org.gnome.desktop.interface".into(),
        key: "icon-theme".into(),
        value: Some(SettingValue::Text("Yaru".into())),
    };
    let theme = Theme { color_scheme: ColorScheme::Light as i32, settings: vec![icons], ..Default::default() };
    let out = h.app_msg(switcher, ap::AppMessage::SetTheme(Box::new(theme.clone())));
    check!(to_app(&out, other).is_empty() && to_viewer(&out, v).is_empty(), "ignored without the grant: {out:?}");
    let grant = vp::ControlRequest {
        id: 1,
        command: Some(vp::control_request::Command::SetPermission(vp::SetPermission {
            scope: None,
            app_id: "org.example.App1".into(),
            capability: Capability::Theme as i32,
            granted: true,
        })),
    };
    h.viewer_msg(v, vp::ViewerMessage::Control(grant));
    let out = h.app_msg(switcher, ap::AppMessage::SetTheme(Box::new(theme.clone())));
    check!(to_app(&out, other).contains(&&ap::HostMessage::Theme(Box::new(theme.clone()))), "the other app is told: {out:?}");
    check!(to_viewer(&out, v).contains(&&vp::HostMessage::Theme(Box::new(theme))), "and the viewer: {out:?}");
    Ok(())
}

fn seats(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let v1 = h.viewer(1)?;
    let w = h.window(app, 1, v1)?;
    let guest = ViewerId(2);
    h.event(Event::ViewerConnected(guest));
    let hello = vp::ViewerMessage::Hello {
        version: VERSION,
        name: "guest".into(),
        tiles: None,
        control: false,
        proof: Vec::new(),
        code: String::new(),
        own_seat: true,
        shared_pictures: false,
        passed_buffers: None,
        lossy_frames: false,
        non_visual: false,
    };
    let out = h.viewer_msg(guest, hello);
    let seats = vec![ap::Seat { id: 1, name: "guest".into() }];
    check!(to_app(&out, app).contains(&&ap::HostMessage::SeatsChanged(seats)), "the app hears of the seat: {out:?}");
    let press = |seq| vp::ViewerMessage::Input(vp::Input { seq, window: w, event: InputEvent::PointerButton { button: 0, pressed: true } });
    let out = h.viewer_msg(guest, press(1));
    check!(
        to_app(&out, app).iter().any(|m| matches!(m, ap::HostMessage::Input { seat: 1, .. })),
        "the guest's input is on its seat: {out:?}"
    );
    let out = h.viewer_msg(v1, press(1));
    check!(
        to_app(&out, app).iter().all(|m| matches!(m, ap::HostMessage::Input { seat: 0, .. })),
        "the first viewer's on seat 0, with nothing of the guest's let go: {out:?}"
    );
    let out = h.event(Event::ViewerGone(guest));
    let released = to_app(&out, app).iter().position(|m| matches!(m, ap::HostMessage::Input { seat: 1, .. }));
    let gone = to_app(&out, app).iter().position(|m| *m == &ap::HostMessage::SeatsChanged(Vec::new()));
    check!(released.is_some() && released < gone, "its button let go on its seat, then the seat gone: {out:?}");
    Ok(())
}

fn window_status(h: &mut Harness) -> Verdict {
    use pw_proto::common::{BlockedKind, StatusRecord, WorkState};
    let app = h.app(1)?;
    let v = h.viewer(1)?;
    let w = h.window(app, 1, v)?;
    let blocked = StatusRecord {
        id: "agent".into(),
        state: WorkState::Blocked as i32,
        kind: BlockedKind::Permission as i32,
        app: "claude".into(),
        message: "Allow running the tests?".into(),
        ..Default::default()
    };
    let set = ap::AppMessage::SetWindowStatus { window: 1, record: blocked.clone() };
    let out = h.app_msg(app, set.clone());
    check!(
        to_viewer(&out, v)
            .iter()
            .any(|m| matches!(m, vp::HostMessage::WindowStatus { window, record } if *window == w && *record == blocked)),
        "the viewer was told: {out:?}"
    );
    let out = h.app_msg(app, set);
    check!(!to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::WindowStatus { .. })), "the same again went nowhere: {out:?}");
    let (late, out) = h.attach(2);
    check!(
        to_viewer(&out, late).iter().any(|m| matches!(m, vp::HostMessage::WindowStatus { record, .. } if *record == blocked)),
        "a viewer attaching later got the record: {out:?}"
    );
    let clear = ap::AppMessage::SetWindowStatus { window: 1, record: StatusRecord::default() };
    let out = h.app_msg(app, clear);
    check!(
        to_viewer(&out, v).iter().any(|m| matches!(m, vp::HostMessage::WindowStatus { record, .. } if *record == StatusRecord::default())),
        "the clear reached the viewer: {out:?}"
    );
    Ok(())
}

fn global_shortcuts(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let caller = h.app(2)?;
    let v = h.viewer(1)?;
    let w = h.window(app, 1, v)?;
    let register = ap::AppMessage::RegisterShortcut { id: 3, code: "KeyK".into(), modifiers: 6, description: "Push to talk".into() };
    let out = h.app_msg(caller, register.clone());
    check!(
        to_app(&out, caller).iter().any(|m| matches!(m, ap::HostMessage::ShortcutRefused { id: 3, .. })),
        "refused without the grant: {out:?}"
    );
    let grant = vp::ControlRequest {
        id: 1,
        command: Some(vp::control_request::Command::SetPermission(vp::SetPermission {
            scope: None,
            app_id: "org.example.App2".into(),
            capability: Capability::GlobalShortcut as i32,
            granted: true,
        })),
    };
    h.viewer_msg(v, vp::ViewerMessage::Control(grant));
    check!(h.app_msg(caller, register).is_empty(), "registered");
    let key = |pressed| InputEvent::Key(KeyEvent { code: "KeyK".into(), pressed, modifiers: Modifiers(6), ..Default::default() });
    let out = h.viewer_msg(v, input(1, w, key(true)));
    check!(to_app(&out, caller) == [&ap::HostMessage::ShortcutActivated { id: 3 }], "the shortcut's app hears it: {out:?}");
    check!(to_app(&out, app).is_empty(), "the window got the key too");
    h.app_msg(caller, ap::AppMessage::UnregisterShortcut { id: 3 });
    h.viewer_msg(v, input(2, w, key(false)));
    let out = h.viewer_msg(v, input(3, w, key(true)));
    check!(to_app(&out, app).iter().any(|m| matches!(m, ap::HostMessage::Input { .. })), "unregistered, the window gets it: {out:?}");
    Ok(())
}

fn going_away(h: &mut Harness) -> Verdict {
    let app = h.app(1)?;
    let (v1, v2) = (h.viewer(1)?, h.viewer(2)?);
    let w = h.window(app, 1, v1)?;
    let out = h.event(Event::AppGone(app));
    check!(to_viewer(&out, v1) == [&vp::HostMessage::WindowRemoved { window: w }], "its windows go: {out:?}");
    check!(to_viewer(&out, v2) == [&vp::HostMessage::WindowRemoved { window: w }], "for every viewer");
    let out = h.event(Event::ViewerGone(v2));
    check!(out.iter().all(|e| !matches!(e, Effect::ToViewer(v, _) if *v == v2)), "nothing to a viewer that's gone");
    let _ = TextEdit::commit(0, "");
    Ok(())
}

/// What a run found: each case's verdict, and the messages that crossed.
pub struct Report {
    pub results: Vec<(&'static str, Verdict)>,
    pub seen: BTreeSet<String>,
    pub all: BTreeSet<String>,
}

/// Runs every case, each against a fresh host.
pub fn run() -> Report {
    let names = Rc::new(Names::load());
    let all = names.all();
    let mut seen = BTreeSet::new();
    let mut results = Vec::new();
    for case in cases() {
        let mut h = Harness::new(names.clone());
        let verdict = (case.run)(&mut h);
        seen.extend(h.seen);
        results.push((case.name, verdict));
    }
    Report { results, seen, all }
}

/// The schema's messages no case exercised (besides those covered elsewhere).
pub fn coverage(report: &Report) -> Vec<String> {
    report.all.iter().filter(|m| !report.seen.contains(*m) && !ELSEWHERE.iter().any(|(e, _)| e == m)).cloned().collect()
}
