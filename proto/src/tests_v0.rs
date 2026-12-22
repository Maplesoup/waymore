//! Round trips and refusals for the v0 additions (decisions 8, 11, 12, 15,
//! 16, 18, 21-23, 26-28).

use bytes::Bytes;

use crate::{
    DecodeError, Message, ap,
    common::{
        AccessibilitySettings, Capability, ColorScheme, ConstraintKind, InputEvent, KeyLevels, KeyboardLayout, Menu, MenuItem,
        MenuItemKind, Positioner, Rect, ScrollArea, ScrollMode, Selection, TextCaret, TextField, Theme, ThemeColors, WindowRole,
    },
    vp,
};

fn rt<M: Message + PartialEq + std::fmt::Debug>(m: M) {
    assert_eq!(M::decode(Bytes::from(m.encode())).unwrap(), m);
}

fn rect() -> Rect {
    Rect { x: 1.0, y: 2.0, width: 30.0, height: 20.0 }
}

fn menu() -> Menu {
    let sub = Menu { items: vec![MenuItem { id: 3, label: "Recent".into(), ..Default::default() }] };
    Menu {
        items: vec![
            MenuItem { id: 1, label: "Open".into(), accelerator: "Ctrl+O".into(), ..Default::default() },
            MenuItem { id: 0, kind: MenuItemKind::Separator as i32, ..Default::default() },
            MenuItem { id: 2, label: "Recent".into(), kind: MenuItemKind::Submenu as i32, submenu: Some(sub), ..Default::default() },
        ],
    }
}

fn field() -> TextField {
    TextField {
        enabled: true,
        caret: Some(TextCaret { rect: Some(rect()), font: "Inter".into(), font_size: 13.0, color: 0x202020ff, ..Default::default() }),
        before: "hello ".into(),
        after: "world".into(),
        selection_anchor: -6,
        revision: 4,
        ..Default::default()
    }
}

fn positioner() -> Positioner {
    Positioner { anchor: Some(rect()), anchor_edge: 2, gravity: 2, width: 200.0, height: 300.0, adjust: 0b1111, ..Default::default() }
}

#[test]
fn every_app_message_round_trips() {
    let new = ap::NewWindow {
        window: 2,
        title: "Find".into(),
        width: 300,
        height: 120,
        role: WindowRole::Dialog,
        parent: 1,
        offset: Some((40.0, 30.0)),
        ..Default::default()
    };
    let popup =
        ap::NewWindow { window: 3, role: WindowRole::Popup, parent: 1, positioner: Some(positioner()), grab: true, ..Default::default() };
    for m in [
        ap::AppMessage::CreateWindow(new),
        ap::AppMessage::CreateWindow(popup),
        ap::AppMessage::SetMenuBar { window: 1, menu: menu() },
        ap::AppMessage::ShowMenu { window: 1, menu: 7, items: menu(), anchor: rect(), input_serial: 9 },
        ap::AppMessage::SetTextField { window: 1, field: field(), input_serial: 9 },
        ap::AppMessage::SetScrollAreas {
            window: 1,
            areas: vec![ScrollArea {
                id: 1,
                rect: Some(rect()),
                mode: ScrollMode::Beyond as i32,
                position: 10.0,
                range: 900.0,
                page: 20.0,
            }],
        },
        ap::AppMessage::PointerConstraint { window: 1, kind: ConstraintKind::Lock, region: None },
        ap::AppMessage::WarpPointer { window: 1, x: 3.0, y: 4.0 },
        ap::AppMessage::InhibitShortcuts { window: 1, inhibit: true },
        ap::AppMessage::ClipboardOffer { selection: Selection::Primary, types: vec!["text/plain".into()], sensitive: true },
        ap::AppMessage::ClipboardData { request: 3, data: Some(Bytes::from_static(b"hi")) },
        ap::AppMessage::ClipboardData { request: 4, data: None },
        ap::AppMessage::ClipboardRead { request: 5, selection: Selection::Clipboard, mime: "image/png".into() },
        ap::AppMessage::RequestActivationToken { request: 1, input_serial: 9 },
        ap::AppMessage::Activate { window: 1, token: "t".into() },
        ap::AppMessage::RequestAttention { window: 1 },
        ap::AppMessage::RequestCapability { capability: Capability::ScreenCapture, reason: "share".into(), scope: Default::default() },
        ap::AppMessage::RequestCapability {
            capability: Capability::InputInjection,
            reason: "fill a form".into(),
            scope: crate::common::GrantScope { apps: vec!["org.mozilla.firefox".into()], for_seconds: 3600 },
        },
    ] {
        rt(m);
    }
    for m in [
        ap::HostMessage::Theme(Box::new(Theme {
            color_scheme: ColorScheme::Dark as i32,
            colors: Some(ThemeColors { accent: 0x3388ffff, ..Default::default() }),
            ..Default::default()
        })),
        ap::HostMessage::AccessibilitySettings(AccessibilitySettings { sticky_keys: true, magnifier: 2.0, ..Default::default() }),
        ap::HostMessage::KeyboardLayout(KeyboardLayout {
            keys: vec![KeyLevels { code: "KeyQ".into(), levels: vec!["a".into(), "A".into()], dead: vec![false, false] }],
        }),
        ap::HostMessage::SeatKeyboardLayout {
            seat: 2,
            layout: KeyboardLayout { keys: vec![KeyLevels { code: "KeyY".into(), levels: vec!["z".into()], dead: vec![] }] },
        },
        ap::HostMessage::PopupConfigured { window: 3, geometry: rect() },
        ap::HostMessage::MenuChosen { window: 1, menu: 7, item: 2 },
        ap::HostMessage::MenuClosed { window: 1, menu: 7 },
        ap::HostMessage::PointerConstraintChanged { window: 1, active: false },
        ap::HostMessage::ClipboardOffered { selection: Selection::Clipboard, types: vec!["text/plain".into()] },
        ap::HostMessage::ClipboardRequest { request: 3, selection: Selection::Clipboard, mime: "text/plain".into() },
        ap::HostMessage::ClipboardContents { request: 5, data: None },
        ap::HostMessage::ActivationToken { request: 1, token: Some("t".into()) },
        ap::HostMessage::ActivationToken { request: 2, token: None },
        ap::HostMessage::CapabilityResult { capability: Capability::Notify, granted: false },
    ] {
        rt(m);
    }
}

#[test]
fn every_viewer_protocol_addition_round_trips() {
    let layout = vp::LayoutRecord {
        workspaces: vec![vp::Workspace {
            id: 1,
            name: "1".into(),
            tiles: Some(vp::LayoutNode {
                node: Some(vp::layout_node::Node::Split(vp::Split {
                    vertical: false,
                    sizes: vec![0.6, 0.4],
                    children: vec![
                        vp::LayoutNode { node: Some(vp::layout_node::Node::Window(1)) },
                        vp::LayoutNode { node: Some(vp::layout_node::Node::Window(2)) },
                    ],
                })),
            }),
            floating: vec![vp::FloatingWindow { window: 3, rect: Some(rect()) }],
            fullscreen: 2,
        }],
        active_workspace: 1,
        focus: 2,
        screen_width: 1920.0,
        screen_height: 1080.0,
    };
    let control = vp::ControlRequest {
        id: 1,
        command: Some(vp::control_request::Command::Input(vp::ScriptedInput {
            window: 1,
            event: Some(InputEvent::PointerMotion { x: 1.0, y: 2.0 }.to_wire()),
        })),
    };
    for m in [
        vp::ViewerMessage::MenuChoice { window: 1, menu: 7, item: 0 },
        vp::ViewerMessage::PopupPlaced { window: 3, geometry: rect(), rules: 4 },
        vp::ViewerMessage::ConstraintChanged { window: 1, active: true },
        vp::ViewerMessage::KeyboardLayout(KeyboardLayout::default()),
        vp::ViewerMessage::ClipboardOffer { selection: Selection::Clipboard, types: vec!["text/plain".into()] },
        vp::ViewerMessage::ClipboardData { request: 1, data: Some(Bytes::from_static(b"x")) },
        vp::ViewerMessage::ClipboardRead { request: 2, selection: Selection::Primary, mime: "text/plain".into() },
        vp::ViewerMessage::SetTheme(Box::new(Theme { color_scheme: ColorScheme::Dark as i32, ..Default::default() })),
        vp::ViewerMessage::SetAccessibilitySettings(AccessibilitySettings::default()),
        vp::ViewerMessage::SetLayout(layout.clone()),
        vp::ViewerMessage::ClaimLayout,
        vp::ViewerMessage::Control(control),
    ] {
        rt(m);
    }
    let added = vp::AddedWindow {
        window: 4,
        title: "menu".into(),
        width: 200,
        height: 300,
        role: WindowRole::Popup,
        parent: 1,
        positioner: Some(positioner()),
        rules: 3,
        grab: true,
        ..Default::default()
    };
    for m in [
        vp::HostMessage::WindowAdded(added),
        vp::HostMessage::WindowMenuBar { window: 1, menu: menu() },
        vp::HostMessage::ShowMenu { window: 1, menu: 7, items: menu(), anchor: rect(), input_seq: 3 },
        vp::HostMessage::TextField { window: 1, field: field(), input_seq: 3 },
        vp::HostMessage::ScrollAreas { window: 1, areas: vec![] },
        vp::HostMessage::PointerConstraint { window: 1, kind: ConstraintKind::Confine, region: Some(rect()) },
        vp::HostMessage::WarpPointer { window: 1, x: 1.0, y: 1.0 },
        vp::HostMessage::ShortcutsInhibited { window: 1, inhibit: false },
        vp::HostMessage::Theme(Box::default()),
        vp::HostMessage::AccessibilitySettings(AccessibilitySettings::default()),
        vp::HostMessage::ClipboardOffered { selection: Selection::Clipboard, types: vec![] },
        vp::HostMessage::ClipboardRequest { request: 1, selection: Selection::Clipboard, mime: "text/plain".into() },
        vp::HostMessage::ClipboardContents { request: 2, data: Some(Bytes::from_static(b"y")) },
        vp::HostMessage::FocusWindow { window: 1 },
        vp::HostMessage::DemandsAttention { window: 1 },
        vp::HostMessage::Layout { record: layout, authority: true },
        vp::HostMessage::ControlReply(vp::ControlReply { id: 1, result: Some(vp::control_reply::Result::Ok(true)) }),
    ] {
        rt(m);
    }
}

fn app(msg: crate::wire::ap::v0::app_message::Msg) -> Result<ap::AppMessage, DecodeError> {
    use prost::Message as _;
    ap::AppMessage::decode(crate::wire::ap::v0::AppMessage { msg: Some(msg) }.encode_to_vec().into())
}

#[test]
fn malformed_records_are_refused() {
    use crate::wire::ap::v0 as w;
    // A popup without a positioner.
    let popup = w::CreateWindow { window: 2, parent: 1, role: WindowRole::Popup as i32, ..Default::default() };
    assert!(app(w::app_message::Msg::CreateWindow(popup)).is_err());
    // Duplicate menu item ids.
    let dup = Menu { items: vec![MenuItem { id: 1, ..Default::default() }, MenuItem { id: 1, ..Default::default() }] };
    assert!(app(w::app_message::Msg::SetMenuBar(w::SetMenuBar { window: 1, menu: Some(dup) })).is_err());
    // A sensitive field that leaks its text.
    let leak = TextField { enabled: true, hints: 1, before: "hunter2".into(), ..Default::default() };
    assert!(app(w::app_message::Msg::SetTextField(w::SetTextField { window: 1, field: Some(leak), input_serial: 0 })).is_err());
    // A selection outside the surrounding text.
    let outside = TextField { enabled: true, before: "ab".into(), selection_anchor: -3, ..Default::default() };
    assert!(app(w::app_message::Msg::SetTextField(w::SetTextField { window: 1, field: Some(outside), input_serial: 0 })).is_err());
    // A split whose sizes don't match its children.
    let bad = vp::LayoutRecord {
        workspaces: vec![vp::Workspace {
            id: 1,
            tiles: Some(vp::LayoutNode { node: Some(vp::layout_node::Node::Split(vp::Split { sizes: vec![1.0], ..Default::default() })) }),
            ..Default::default()
        }],
        ..Default::default()
    };
    assert!(crate::records::layout(&bad).is_err());
    // A screen that isn't one (draft 30).
    for (w, h) in [(f64::NAN, 1.0), (-1.0, 1.0), (1.0, 16385.0)] {
        let bad = vp::LayoutRecord { screen_width: w, screen_height: h, ..Default::default() };
        assert!(crate::records::layout(&bad).is_err(), "{w}x{h}");
    }
    // A capability that isn't one.
    assert!(
        app(w::app_message::Msg::RequestCapability(w::RequestCapability { capability: 0, reason: String::new(), scope: None })).is_err()
    );
    // A scope naming too many apps.
    let crowd = crate::common::GrantScope { apps: vec!["a".into(); crate::records::MAX_SCOPE_APPS + 1], for_seconds: 0 };
    assert!(
        app(w::app_message::Msg::RequestCapability(w::RequestCapability { capability: 1, reason: String::new(), scope: Some(crowd) }))
            .is_err()
    );
}

#[test]
fn the_accessibility_tiers_round_trip() {
    use crate::common::{A11yNodeChange, A11yProperty, A11yPropertyKind, A11yUpdate};
    let geometry = A11yNodeChange {
        id: 5,
        set: vec![A11yProperty::CharacterPositions(vec![0, 60, 120]), A11yProperty::CharacterWidths(vec![60, 60, 300])],
        cleared: vec![A11yPropertyKind::CharacterPositions],
    };
    let update = A11yUpdate { nodes: vec![geometry], root: 1, ..Default::default() };
    rt(ap::AppMessage::A11yUpdate { window: 1, update: update.clone(), input_serial: 3 });
    rt(ap::AppMessage::A11yAnnounce { window: 1, text: "3 results".into(), assertive: false });
    rt(ap::HostMessage::A11yGeometryRequest { window: 1, nodes: vec![5, 6] });
    rt(vp::ViewerMessage::A11yGeometry { window: 2, nodes: vec![5] });
    rt(vp::HostMessage::A11yUpdate { window: 2, update, input_seq: 1, seq: 9 });
    rt(vp::HostMessage::A11yAnnouncement { window: 2, text: "Allow access?".into(), assertive: true, system: true });
    rt(vp::HostMessage::WindowAdded(vp::AddedWindow { window: 2, system: true, ..Default::default() }));
    let focus = vp::HostDatagram::A11yFocus(vp::A11yFocusChanged { window: 2, node: 7, seq: 9 });
    assert!(focus.repeated());
    let mut buf = Vec::new();
    focus.encode_into(&mut buf);
    assert_eq!(vp::HostDatagram::decode(Bytes::from(buf)).unwrap(), focus);
    // An empty announcement is refused.
    use crate::wire::ap::v0 as w;
    assert!(app(w::app_message::Msg::A11yAnnounce(w::A11yAnnounce { window: 1, text: String::new(), assertive: false })).is_err());
}

#[test]
fn the_tile_cache_round_trips() {
    let delta = vp::Delta {
        zones: vec![vp::Zone { first: 0, last: 63, shift: 0 }],
        rows: vec![vp::RowRun { first: 0, last: 63 }],
        compression: vp::Compression::None,
        data: Bytes::from(vec![0u8; 64 * 64 * 4]),
        tiles: vec![vp::TileRef { x: 0, y: 0, slot: 7 }],
        store: vec![vp::TileRef { x: 0, y: 0, slot: 8 }],
        blank: true,
    };
    let frame = vp::Frame {
        window: 1,
        seq: 1,
        width: 64,
        height: 64,
        scale: 1.0,
        format: crate::common::PixelFormat::Bgrx8888,
        input_seq: 0,
        pts_us: 0,
        update: vp::Update::Delta(delta),
    };
    rt(vp::HostMessage::Frame(frame));
    let tiles = Some(vp::TileCacheOffer { slots: 2048, held: vec![(3, 0xdead_beef_0123_4567)] });
    rt(vp::ViewerMessage::Hello {
        version: crate::VERSION,
        name: "v".into(),
        tiles,
        control: false,
        proof: Vec::new(),
        code: String::new(),
        own_seat: false,
        shared_pictures: false,
        passed_buffers: None,
        lossy_frames: false,
        non_visual: false,
    });
    // Holding a slot it doesn't have is refused.
    use crate::wire::vp::v0 as w;
    use prost::Message as _;
    let cache = w::TileCache { slots: 2, held: vec![w::TileHeld { slot: 2, hash: 1 }] };
    let bad = w::ViewerMessage {
        msg: Some(w::viewer_message::Msg::Hello(w::Hello {
            version: 1,
            name: String::new(),
            tile_cache: Some(cache),
            control_only: false,
            ..Default::default()
        })),
    };
    assert!(vp::ViewerMessage::decode(bad.encode_to_vec().into()).is_err());
}

#[test]
fn app_ids_and_cursors_round_trip_and_bad_pictures_are_refused() {
    use crate::common::{Cursor, CursorImage, CursorKind, CursorShape};
    use crate::wire::ap::v0 as w;
    let image = |width: u32, height: u32, len: usize| CursorImage {
        width,
        height,
        scale: 2.0,
        hotspot_x: 1,
        hotspot_y: 2,
        pixels: Bytes::from(vec![7; len]),
    };
    let picture = Cursor { cursor: Some(CursorKind::Image(image(4, 3, 48))) };
    let text = Cursor { cursor: Some(CursorKind::Shape(CursorShape::Text as i32)) };
    rt(ap::AppMessage::CreateWindow(ap::NewWindow {
        window: 1,
        width: 10,
        height: 10,
        app_id: "chrome-abc-Default".into(),
        ..Default::default()
    }));
    rt(ap::AppMessage::SetAppId { window: 1, app_id: "foot".into() });
    rt(ap::AppMessage::SetCursor { window: 1, cursor: text.clone() });
    rt(ap::AppMessage::SetCursor { window: 1, cursor: picture.clone() });
    rt(ap::AppMessage::SetCursor { window: 1, cursor: Cursor::default() });
    rt(vp::HostMessage::WindowAdded(vp::AddedWindow { window: 2, app_id: "foot".into(), ..Default::default() }));
    rt(vp::HostMessage::WindowAppId { window: 2, app_id: "org.gnome.Nautilus".into() });
    rt(vp::HostMessage::WindowCursor { window: 2, cursor: picture });
    rt(vp::HostMessage::WindowCursor { window: 2, cursor: text });

    let set = |cursor| app(w::app_message::Msg::SetCursor(w::SetCursor { window: 1, cursor: Some(cursor) }));
    let with = |i: CursorImage| Cursor { cursor: Some(CursorKind::Image(i)) };
    assert!(set(with(image(4, 3, 47))).is_err(), "pixels that don't fill the picture");
    assert!(set(with(image(0, 3, 0))).is_err(), "an empty picture");
    assert!(set(with(image(257, 1, 257 * 4))).is_err(), "a picture past 256 pixels a side");
    assert!(set(with(image(256, 256, 256 * 256 * 4))).is_ok(), "the largest picture");
    assert!(set(with(CursorImage { hotspot_x: 4, ..image(4, 3, 48) })).is_err(), "a hotspot outside");
    assert!(set(with(CursorImage { scale: 0.0, ..image(4, 3, 48) })).is_err(), "no scale");
    assert!(set(with(CursorImage { scale: f64::NAN, ..image(4, 3, 48) })).is_err(), "a scale that isn't a number");
    assert!(set(Cursor { cursor: Some(CursorKind::Shape(99)) }).is_err(), "an unknown shape");
    assert!(app(w::app_message::Msg::SetAppId(w::SetAppId { window: 1, app_id: "x".repeat(257) })).is_err(), "a long app id");
}

#[test]
fn draft_10_popups_get_new_rules() {
    use crate::common::{Positioner, Rect};
    use crate::wire::ap::v0 as w;
    let rules = Positioner {
        anchor: Some(Rect { x: 4.0, y: 8.0, width: 10.0, height: 2.0 }),
        anchor_edge: 2,
        gravity: 2,
        adjust: 9,
        width: 120.0,
        height: 40.0,
        ..Default::default()
    };
    rt(ap::AppMessage::SetPositioner { window: 2, positioner: rules });
    rt(vp::HostMessage::WindowPositioner { window: 3, positioner: rules, rules: 2 });
    let set = |p: Option<Positioner>| app(w::app_message::Msg::SetPositioner(w::SetPositioner { window: 2, positioner: p }));
    assert!(set(None).is_err(), "no rules");
    assert!(set(Some(Positioner { width: 0.0, ..rules })).is_err(), "an empty popup");
    assert!(set(Some(Positioner { anchor: None, ..rules })).is_err(), "no anchor");
}

#[test]
fn draft_11_gpu_buffers() {
    use crate::ap::{GpuBuffer, GpuFormat, GpuPlane};
    use crate::common::PixelFormat;
    let gpu =
        GpuBuffer { width: 800, height: 600, format: PixelFormat::Bgrx8888, layout: 0, planes: vec![GpuPlane { offset: 0, stride: 3200 }] };
    rt(ap::AppMessage::AddBuffer { buffer: 1, gpu: Some(gpu) });
    rt(ap::HostMessage::Welcome {
        version: crate::VERSION,
        gpu_formats: vec![
            GpuFormat { format: PixelFormat::Bgrx8888, layouts: vec![0] },
            GpuFormat { format: PixelFormat::Bgra8888Premultiplied, layouts: vec![0] },
        ],
    });
}

#[test]
fn draft_13_windows_a_viewer_cant_show() {
    rt(vp::ViewerMessage::WindowShown { window: 4, shown: false });
    rt(vp::ViewerMessage::WindowShown { window: 0, shown: true });
}

#[test]
fn draft_16_the_theme_follows_the_device() {
    rt(vp::ViewerMessage::DeviceAppearance { dark: true });
    let theme = crate::common::Theme { follow_device: true, color_scheme: ColorScheme::Light as i32, ..Default::default() };
    rt(vp::HostMessage::Theme(Box::new(theme)));
}

#[test]
fn draft_27_the_theme_set_by_the_desktop() {
    use crate::common::{Setting, SettingValue};
    use crate::wire::{ap::v0 as wap, common::v0 as wc};
    let setting = |namespace: &str, key: &str, value| Setting { namespace: namespace.into(), key: key.into(), value: Some(value) };
    let theme = Theme {
        color_scheme: ColorScheme::Dark as i32,
        settings: vec![
            setting("org.gnome.desktop.interface", "icon-theme", SettingValue::Text("Yaru-blue".into())),
            setting("org.omarchy.theme", "gaps", SettingValue::Integer(10)),
            setting("org.omarchy.theme", "corner-radius", SettingValue::Number(8.5)),
            setting("org.omarchy.theme", "blur", SettingValue::Flag(true)),
        ],
        ..Default::default()
    };
    rt(ap::AppMessage::SetTheme(Box::new(theme.clone())));
    rt(ap::HostMessage::Theme(Box::new(theme.clone())));
    rt(vp::ViewerMessage::SetTheme(Box::new(theme.clone())));
    rt(vp::HostMessage::Theme(Box::new(theme.clone())));

    // A record kept before draft 27 (bool dark = 1, true) reads as dark.
    let old = <wc::Theme as prost::Message>::decode(&[0x08, 0x01][..]).unwrap();
    assert_eq!(old.color_scheme(), ColorScheme::Dark);

    let set = |t: Theme| app(wap::app_message::Msg::SetTheme(wap::SetTheme { theme: Some(t) }));
    assert!(set(theme.clone()).is_ok());
    let with = |s: Vec<Setting>| Theme { settings: s, ..theme.clone() };
    let text = |v: &str| setting("org.example", "k", SettingValue::Text(v.into()));
    assert!(set(with(vec![text(&"x".repeat(crate::records::MAX_SETTING_TEXT))])).is_ok(), "text at the limit");
    assert!(set(with(vec![text(&"x".repeat(crate::records::MAX_SETTING_TEXT + 1))])).is_err(), "text past it");
    assert!(set(with(vec![text("a"); crate::records::MAX_SETTINGS])).is_ok(), "settings at the limit");
    assert!(set(with(vec![text("a"); crate::records::MAX_SETTINGS + 1])).is_err(), "past it");
    assert!(set(with(vec![setting("", "k", SettingValue::Flag(true))])).is_err(), "no namespace");
    assert!(set(with(vec![setting("org/example", "k", SettingValue::Flag(true))])).is_err(), "a path for a namespace");
    assert!(set(with(vec![setting("org.example", "k y", SettingValue::Flag(true))])).is_err(), "a space in a key");
    assert!(set(with(vec![setting("org.example", "k", SettingValue::Number(f64::NAN))])).is_err(), "not a number");
    assert!(set(with(vec![Setting { namespace: "org.example".into(), key: "k".into(), value: None }])).is_err(), "no value");
    assert!(set(Theme { color_scheme: 3, ..Default::default() }).is_err(), "an unknown colour scheme");
    assert!(set(Theme { text_scale: -1.0, ..Default::default() }).is_err(), "a negative text scale");
    let terminal = Some(ThemeColors { terminal: vec![0; 17], ..Default::default() });
    assert!(set(Theme { colors: terminal, ..Default::default() }).is_err(), "17 terminal colours");
}

#[test]
fn draft_28_the_theme_on_the_control_channel() {
    use crate::vp::{ControlReply, ControlRequest, GetTheme, control_reply, control_request::Command};
    use crate::wire::vp::v0 as wvp;
    let theme = Theme { color_scheme: ColorScheme::Light as i32, text_scale: 1.25, ..Default::default() };
    rt(vp::ViewerMessage::Control(ControlRequest { id: 1, command: Some(Command::GetTheme(GetTheme {})) }));
    rt(vp::ViewerMessage::Control(ControlRequest { id: 2, command: Some(Command::SetTheme(Box::new(theme.clone()))) }));
    rt(vp::HostMessage::ControlReply(ControlReply { id: 1, result: Some(control_reply::Result::Theme(Box::new(theme.clone()))) }));
    rt(ap::AppMessage::HostControl(ControlRequest { id: 3, command: Some(Command::SetTheme(Box::new(theme.clone()))) }));
    rt(ap::HostMessage::HostControlReply(ControlReply { id: 3, result: Some(control_reply::Result::Theme(Box::new(theme))) }));
    // A theme the protocol refuses is refused in a control request or reply too.
    let bad = Theme { text_scale: f64::NAN, ..Default::default() };
    let control = |c: Command| {
        let m = wvp::ViewerMessage { msg: Some(wvp::viewer_message::Msg::Control(ControlRequest { id: 4, command: Some(c) })) };
        vp::ViewerMessage::decode(Bytes::from(prost::Message::encode_to_vec(&m)))
    };
    assert!(control(Command::SetTheme(Box::new(bad.clone()))).is_err(), "in a request");
    let reply = wvp::HostMessage {
        msg: Some(wvp::host_message::Msg::ControlReply(ControlReply {
            id: 4,
            result: Some(control_reply::Result::Theme(Box::new(bad.clone()))),
        })),
    };
    assert!(vp::HostMessage::decode(Bytes::from(prost::Message::encode_to_vec(&reply))).is_err(), "in a reply");
    let set = app(crate::wire::ap::v0::app_message::Msg::HostControl(crate::wire::ap::v0::HostControl {
        request: Some(ControlRequest { id: 5, command: Some(Command::SetTheme(Box::new(bad))) }),
    }));
    assert!(set.is_err(), "from an app");
}

#[test]
fn draft_29_seats() {
    use crate::wire::ap::v0 as wap;
    rt(vp::ViewerMessage::Hello {
        version: crate::VERSION,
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
    });
    rt(ap::HostMessage::Input { window: 1, serial: 2, event: InputEvent::PointerLeave, seat: 3 });
    rt(ap::HostMessage::SeatsChanged(vec![ap::Seat { id: 1, name: "guest".into() }, ap::Seat { id: 4, name: String::new() }]));
    rt(ap::HostMessage::SeatsChanged(Vec::new()));
    let seats = |seats: Vec<wap::Seat>| {
        let m = wap::HostMessage { msg: Some(wap::host_message::Msg::Seats(wap::SeatsChanged { seats })) };
        ap::HostMessage::decode(Bytes::from(prost::Message::encode_to_vec(&m)))
    };
    let seat = |id: u32| wap::Seat { id, name: "s".into() };
    assert!(seats((1..=ap::MAX_SEATS as u32).map(seat).collect()).is_ok(), "at the limit");
    assert!(seats((1..=ap::MAX_SEATS as u32 + 1).map(seat).collect()).is_err(), "past it");
    assert!(seats(vec![seat(0)]).is_err(), "seat 0 is the session's own, never listed");
    assert!(seats(vec![seat(2), seat(2)]).is_err(), "twice");
    assert!(seats(vec![wap::Seat { id: 1, name: "x".repeat(crate::records::MAX_NAME + 1) }]).is_err(), "a name too long");
}

#[test]
fn draft_31_activation_tokens_on_the_control_channel() {
    use vp::{ControlReply, ControlRequest, MintActivationToken, control_reply, control_request::Command};
    rt(vp::ViewerMessage::Control(ControlRequest { id: 1, command: Some(Command::MintActivationToken(MintActivationToken {})) }));
    rt(vp::HostMessage::ControlReply(ControlReply { id: 1, result: Some(control_reply::Result::ActivationToken("0123abcd".into())) }));
}

#[test]
fn draft_32_shared_pictures() {
    use vp::{Frame, HostMessage, RowRun, Update};
    rt(HostMessage::SharedSlot { window: 3, slot: 2, size: 4096 });
    let frame = |update| Frame {
        window: 3,
        seq: 1,
        width: 8,
        height: 8,
        scale: 1.0,
        format: crate::common::PixelFormat::Bgrx8888,
        input_seq: 0,
        pts_us: 0,
        update,
    };
    rt(HostMessage::Frame(frame(Update::Shared { slot: 1, rows: vec![RowRun { first: 0, last: 2 }, RowRun { first: 5, last: 7 }] })));
    // Rows out of order, past the picture, or a slot that isn't one: refused.
    for bad in [
        Update::Shared { slot: 0, rows: vec![RowRun { first: 4, last: 5 }, RowRun { first: 2, last: 3 }] },
        Update::Shared { slot: 0, rows: vec![RowRun { first: 0, last: 8 }] },
        Update::Shared { slot: vp::SHARED_SLOTS, rows: vec![] },
    ] {
        assert!(HostMessage::decode(Bytes::from(HostMessage::Frame(frame(bad)).encode())).is_err());
    }
    assert!(HostMessage::decode(Bytes::from(HostMessage::SharedSlot { window: 3, slot: 0, size: 0 }.encode())).is_err(), "empty");
}

#[test]
fn draft_38_passed_buffers() {
    use crate::common::{GpuBuffer, GpuFormat, GpuPlane, PixelFormat};
    use vp::{Frame, HostMessage, PassedAt, PassedBuffers, PassedKind, RowRun, Update, ViewerMessage};
    rt(HostMessage::PassedBuffer { window: 3, slot: 3, kind: PassedKind::Memory });
    let gpu = GpuBuffer {
        width: 64,
        height: 32,
        format: PixelFormat::Bgrx8888,
        layout: 0x0100_0000_0000_0001,
        planes: vec![GpuPlane { offset: 0, stride: 256 }, GpuPlane { offset: 8192, stride: 64 }],
    };
    rt(HostMessage::PassedBuffer { window: 3, slot: 0, kind: PassedKind::Gpu(gpu.clone()) });
    rt(HostMessage::PassedBufferGone { window: 3, slot: 1 });
    let hello = |passed_buffers| ViewerMessage::Hello {
        version: crate::VERSION,
        name: "local".into(),
        tiles: None,
        control: false,
        proof: Vec::new(),
        code: String::new(),
        own_seat: false,
        shared_pictures: true,
        passed_buffers,
        lossy_frames: false,
        non_visual: false,
    };
    rt(hello(Some(PassedBuffers { memory: true, gpu: vec![] })));
    let formats = vec![
        GpuFormat { format: PixelFormat::Bgrx8888, layouts: vec![0, 0x0100_0000_0000_0001] },
        GpuFormat { format: PixelFormat::Bgra8888Premultiplied, layouts: vec![0] },
    ];
    let passed = PassedBuffers { memory: false, gpu: formats };
    assert!(passed.imports(PixelFormat::Bgrx8888, 0x0100_0000_0000_0001));
    assert!(!passed.imports(PixelFormat::Bgra8888Premultiplied, 0x0100_0000_0000_0001));
    rt(hello(Some(passed)));
    // A format twice, or too many layouts: refused.
    let twice = vec![GpuFormat { format: PixelFormat::Bgrx8888, layouts: vec![0] }; 2];
    let many = vec![GpuFormat { format: PixelFormat::Bgrx8888, layouts: vec![0; crate::ap::MAX_GPU_LAYOUTS + 1] }];
    for gpu in [twice, many] {
        let bad = hello(Some(PassedBuffers { memory: true, gpu }));
        assert!(ViewerMessage::decode(Bytes::from(bad.encode())).is_err(), "{bad:?}");
    }
    let frame = |update| Frame {
        window: 3,
        seq: 1,
        width: 8,
        height: 8,
        scale: 1.0,
        format: crate::common::PixelFormat::Bgrx8888,
        input_seq: 0,
        pts_us: 0,
        update,
    };
    let memory = |offset, stride| PassedAt::Memory { offset, stride };
    let rows = vec![RowRun { first: 0, last: 2 }, RowRun { first: 5, last: 7 }];
    rt(HostMessage::Frame(frame(Update::Passed { slot: 2, at: memory(4096, 64), rows: rows.clone() })));
    rt(HostMessage::Frame(frame(Update::Passed { slot: 1, at: PassedAt::Gpu { x: 16, y: 4 }, rows })));
    let edge = crate::MAX_DIMENSION - 8;
    rt(HostMessage::Frame(frame(Update::Passed { slot: 1, at: PassedAt::Gpu { x: edge, y: edge }, rows: vec![] })));
    // Rows out of order or past the picture, a slot that isn't one, rows
    // narrower than the picture's, a picture ending past 64 bits, or one
    // past the largest GPU image: refused.
    for bad in [
        Update::Passed { slot: 0, at: memory(0, 32), rows: vec![RowRun { first: 4, last: 5 }, RowRun { first: 2, last: 3 }] },
        Update::Passed { slot: 0, at: memory(0, 32), rows: vec![RowRun { first: 0, last: 8 }] },
        Update::Passed { slot: vp::PASSED_SLOTS, at: memory(0, 32), rows: vec![] },
        Update::Passed { slot: vp::PASSED_SLOTS, at: PassedAt::Gpu { x: 0, y: 0 }, rows: vec![] },
        Update::Passed { slot: 0, at: memory(0, 31), rows: vec![] },
        Update::Passed { slot: 0, at: memory(u64::MAX - 100, 32), rows: vec![] },
        Update::Passed { slot: 0, at: PassedAt::Gpu { x: edge + 1, y: 0 }, rows: vec![] },
        Update::Passed { slot: 0, at: PassedAt::Gpu { x: 0, y: edge + 1 }, rows: vec![] },
        Update::Passed { slot: 0, at: PassedAt::Gpu { x: u32::MAX, y: 0 }, rows: vec![] },
    ] {
        assert!(HostMessage::decode(Bytes::from(HostMessage::Frame(frame(bad.clone())).encode())).is_err(), "{bad:?}");
    }
    rt(HostMessage::Frame(frame(Update::Passed { slot: 0, at: memory(u64::MAX - 7 * 32 - 32, 32), rows: vec![] })));
    // On the wire, a place in memory and in a GPU image at once: refused.
    let wire = |offset, stride, x, y| {
        let mut f = frame(Update::Passed { slot: 0, at: memory(0, 32), rows: vec![] }).to_wire();
        f.update = Some(crate::wire::vp::v0::frame::Update::Passed(crate::wire::vp::v0::PassedPicture {
            slot: 0,
            offset,
            stride,
            x,
            y,
            rows: vec![],
        }));
        let msg = crate::wire::vp::v0::HostMessage { msg: Some(crate::wire::vp::v0::host_message::Msg::Frame(f)) };
        HostMessage::decode(Bytes::from(prost::Message::encode_to_vec(&msg)))
    };
    assert!(wire(0, 32, 0, 0).is_ok());
    assert!(wire(0, 0, 1, 1).is_ok());
    for (offset, stride, x, y) in [(64, 0, 0, 0), (0, 32, 1, 0), (0, 32, 0, 1)] {
        assert!(wire(offset, stride, x, y).is_err(), "{offset} {stride} {x} {y}");
    }
    let mut bad_gpu = gpu;
    bad_gpu.planes.clear();
    for bad in [
        HostMessage::PassedBuffer { window: 3, slot: 4, kind: PassedKind::Memory },
        HostMessage::PassedBufferGone { window: 3, slot: 4 },
        HostMessage::PassedBuffer { window: 3, slot: 0, kind: PassedKind::Gpu(bad_gpu) },
    ] {
        assert!(HostMessage::decode(Bytes::from(bad.encode())).is_err(), "{bad:?}");
    }
}

#[test]
fn draft_33_drag_and_drop() {
    use crate::common::CursorImage;
    let icon = CursorImage { width: 2, height: 1, scale: 1.0, hotspot_x: 1, hotspot_y: 0, pixels: vec![7; 8].into() };
    let types = vec!["text/plain".to_string(), "text/uri-list".to_string()];
    rt(ap::AppMessage::StartDrag { window: 1, types: types.clone(), actions: 3, icon: Some(icon.clone()) });
    rt(ap::AppMessage::DragFeedback { window: 1, accepted_type: "text/plain".into(), action: 1 });
    rt(ap::AppMessage::FinishDrop { window: 1, action: 2 });
    rt(ap::HostMessage::DragEntered { window: 1, x: 2.5, y: 3.0, types: types.clone(), actions: 7 });
    rt(ap::HostMessage::DragMotion { window: 1, x: 4.0, y: 5.0 });
    rt(ap::HostMessage::DragLeft { window: 1 });
    rt(ap::HostMessage::Dropped { window: 1, x: 4.0, y: 5.0, action: 1 });
    rt(ap::HostMessage::DragEnded { action: 0 });
    rt(vp::HostMessage::DragStarted { window: 9, types: types.clone(), actions: 1, icon: Some(icon.clone()) });
    rt(vp::HostMessage::DragStatus { window: 9, accepted: true, action: 2, finished: true });
    rt(vp::ViewerMessage::DragOver { window: 9, x: 1.0, y: 2.0, types: types.clone(), actions: 3 });
    rt(vp::ViewerMessage::DragLeave { window: 9 });
    rt(vp::ViewerMessage::Drop { window: 9, x: 1.0, y: 2.0, action: 4 });
    rt(vp::ViewerMessage::DragDone { action: 0 });
    rt(vp::ViewerMessage::DragDone { action: 2 });
    // Actions beyond the three, two actions taken at once, a bad icon or too many types: refused.
    let refused = |m: ap::AppMessage| ap::AppMessage::decode(Bytes::from(m.encode())).is_err();
    assert!(refused(ap::AppMessage::StartDrag { window: 1, types: types.clone(), actions: 8, icon: None }));
    assert!(refused(ap::AppMessage::FinishDrop { window: 1, action: 3 }));
    let bad = CursorImage { pixels: vec![0; 4].into(), ..icon };
    assert!(refused(ap::AppMessage::StartDrag { window: 1, types: types.clone(), actions: 1, icon: Some(bad) }));
    let many = vec!["a/b".to_string(); crate::records::MAX_CLIPBOARD_TYPES + 1];
    assert!(refused(ap::AppMessage::StartDrag { window: 1, types: many, actions: 1, icon: None }));
    assert!(
        vp::ViewerMessage::decode(Bytes::from(
            vp::ViewerMessage::DragOver { window: 9, x: f64::NAN, y: 0.0, types: vec![], actions: 0 }.encode()
        ))
        .is_err()
    );
}
