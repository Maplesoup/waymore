//! The app protocol: app <-> host on the same machine (`schema/ap.proto`).

use bytes::Bytes;
use prost::Message as _;

use crate::{
    DecodeError, Message,
    common::{
        self, A11yAction, A11yUpdate, AccessibilitySettings, Capability, ConstraintKind, InputEvent, KeyboardLayout, Menu, PixelFormat,
        Positioner, Rect, ScrollArea, Selection, TextField, Theme, WindowRole,
    },
    records, required,
    wire::ap::v0 as w,
};

/// An app's own number for one of its windows (from 1).
pub type LocalWindow = u32;

/// App -> host.
#[derive(Clone, Debug, PartialEq)]
pub enum AppMessage {
    Hello {
        version: u32,
        app_id: String,
    },
    CreateWindow(NewWindow),
    SetTitle {
        window: LocalWindow,
        title: String,
    },
    Commit(Commit),
    DestroyWindow {
        window: LocalWindow,
    },
    /// Shares a buffer of memory, or of GPU memory (`gpu`, draft 11); its
    /// handles travel beside the message (see `schema/ap.proto`).
    AddBuffer {
        buffer: BufferId,
        gpu: Option<GpuBuffer>,
    },
    RemoveBuffer {
        buffer: BufferId,
    },
    /// A change to the window's accessibility tree (draft).
    A11yUpdate {
        window: LocalWindow,
        update: A11yUpdate,
        input_serial: u64,
    },
    /// Opens an audio stream of interleaved f32 PCM (decision 20).
    AudioOpen(AudioOpen),
    /// The stream's next samples; `pts_us` is when the first is heard, on the
    /// host's monotonic clock.
    AudioData {
        stream: AudioStream,
        pts_us: u64,
        samples: Bytes,
    },
    AudioClose {
        stream: AudioStream,
    },
    /// Opens a microphone stream (draft 12; needs the microphone capability).
    MicrophoneOpen {
        stream: u32,
    },
    MicrophoneClose {
        stream: u32,
    },
    /// A global shortcut (draft 19; needs the global-shortcut capability).
    RegisterShortcut {
        id: u32,
        code: String,
        modifiers: u32,
        description: String,
    },
    UnregisterShortcut {
        id: u32,
    },
    /// A control-channel command (draft 21), each behind its capability.
    HostControl(crate::vp::ControlRequest),
    /// A notification on the driving viewer's device (draft 23; needs notify).
    Notify {
        id: u32,
        summary: String,
        body: String,
        urgency: u32,
    },
    CloseNotification {
        id: u32,
    },
    /// Sets the session's theme, whole (draft 27; needs the theme capability).
    SetTheme(Box<Theme>),
    /// Starts a drag from the window (draft 33): types, allowed actions, icon.
    StartDrag {
        window: LocalWindow,
        types: Vec<String>,
        actions: u32,
        icon: Option<common::CursorImage>,
    },
    /// Would take a drop here as this type with this action (empty: no).
    DragFeedback {
        window: LocalWindow,
        accepted_type: String,
        action: u32,
    },
    /// The drop is handled: the action taken (0: nothing).
    /// Enter (`on`) or leave a window state (draft 34).
    RequestWindowState {
        window: LocalWindow,
        state: common::WindowState,
        on: bool,
    },
    /// Ring the system bell, for a window (0: none; draft 36).
    RingBell {
        window: LocalWindow,
    },
    /// The window's icon (no pictures: none; draft 45).
    SetWindowIcon {
        window: LocalWindow,
        icon: common::Icon,
    },
    /// The app's actions, replacing any before (draft 49).
    SetActions {
        actions: Vec<common::AppAction>,
    },
    FinishDrop {
        window: LocalWindow,
        action: u32,
    },
    /// A program status record for the window, or a clear (draft 24; OSC 7501's).
    SetWindowStatus {
        window: u32,
        record: common::StatusRecord,
    },
    /// Watch every window's tree, or stop (draft 22; assistive technology).
    A11yWatch {
        on: bool,
    },
    /// Act on a node of another app's window (draft 22; assistive technology).
    A11yActOn {
        window: u64,
        action: A11yAction,
    },
    /// Asks to capture a window the user picks (draft 20; needs screen
    /// capture); `desktop` (draft 39): the prompt also offers something on
    /// the desktop, which the app captures itself.
    CaptureOpen {
        stream: u32,
        desktop: bool,
    },
    CaptureClose {
        stream: u32,
    },
    /// The window the user picked for a capture (0: none; system clients
    /// only), or `desktop`: something on the desktop (draft 39).
    CapturePicked {
        request: u32,
        window: u64,
        desktop: bool,
    },
    /// The user's decision on a capability request (draft 18; system clients only).
    DecideCapability {
        app_id: String,
        capability: Capability,
        granted: bool,
        /// What a grant covers (draft 25).
        scope: common::GrantScope,
    },
    /// The window's menu bar as data (empty: none).
    SetMenuBar {
        window: LocalWindow,
        menu: Menu,
    },
    /// Shows a menu at `anchor`; the driving viewer answers (MenuChosen / MenuClosed).
    ShowMenu {
        window: LocalWindow,
        menu: u32,
        items: Menu,
        anchor: Rect,
        input_serial: u64,
    },
    /// The window's focused text field and caret.
    SetTextField {
        window: LocalWindow,
        field: TextField,
        input_serial: u64,
    },
    SetScrollAreas {
        window: LocalWindow,
        areas: Vec<ScrollArea>,
    },
    PointerConstraint {
        window: LocalWindow,
        kind: ConstraintKind,
        region: Option<Rect>,
    },
    WarpPointer {
        window: LocalWindow,
        x: f64,
        y: f64,
    },
    InhibitShortcuts {
        window: LocalWindow,
        inhibit: bool,
    },
    ClipboardOffer {
        selection: Selection,
        types: Vec<String>,
        sensitive: bool,
    },
    /// The answer to a ClipboardRequest (None: the app can't give that type).
    ClipboardData {
        request: u32,
        data: Option<Bytes>,
    },
    ClipboardRead {
        request: u32,
        selection: Selection,
        mime: String,
    },
    RequestActivationToken {
        request: u32,
        input_serial: u64,
    },
    Activate {
        window: LocalWindow,
        token: String,
    },
    RequestAttention {
        window: LocalWindow,
    },
    RequestCapability {
        capability: Capability,
        reason: String,
        /// What it asks to cover (draft 25).
        scope: common::GrantScope,
    },
    /// Something for screen readers to say now (see `schema/ap.proto`).
    A11yAnnounce {
        window: LocalWindow,
        text: String,
        assertive: bool,
    },
    /// The window's own app id (empty: the app's).
    SetAppId {
        window: LocalWindow,
        app_id: String,
    },
    /// The pointer's look over the window.
    SetCursor {
        window: LocalWindow,
        cursor: crate::common::Cursor,
    },
    /// A popup's new placement rules.
    SetPositioner {
        window: LocalWindow,
        positioner: Positioner,
    },
}

/// A window to create (see `schema/ap.proto`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NewWindow {
    pub window: LocalWindow,
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub role: WindowRole,
    /// The app's window this one belongs to (0: none).
    pub parent: LocalWindow,
    /// Where it would like to be relative to its parent.
    pub offset: Option<(f64, f64)>,
    /// A popup's placement rules.
    pub positioner: Option<Positioner>,
    pub grab: bool,
    /// The window's own app id, if not the app's (empty: the app's).
    pub app_id: String,
}

/// An app's own number for one of its audio streams.
pub type AudioStream = u32;

/// The sample rates audio streams may use (Opus's, so the host never resamples).
pub const AUDIO_RATES: [u32; 5] = [8000, 12000, 16000, 24000, 48000];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioOpen {
    pub stream: AudioStream,
    /// The window the stream belongs to, or 0.
    pub window: LocalWindow,
    /// One of [`AUDIO_RATES`].
    pub rate: u32,
    /// 1 or 2.
    pub channels: u32,
    pub name: String,
}

/// An app's own number for a buffer it shared.
pub type BufferId = u32;

pub use crate::common::{GpuBuffer, GpuFormat, GpuPlane, MAX_GPU_LAYOUTS, MAX_GPU_PLANES};

/// A new picture for a window; regions replace parts of the previous one.
#[derive(Clone, Debug, PartialEq)]
pub struct Commit {
    pub window: LocalWindow,
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub format: PixelFormat,
    pub regions: Vec<Region>,
    pub input_serial: u64,
    /// When the picture is meant to be seen (host monotonic clock, µs); 0: now.
    pub pts_us: u64,
    /// Draft 38: the picture is this buffer's image, entire (`Shared` from
    /// its offset, or `Gpu` from its position; never `Inline`), and the
    /// regions are its damage, their sources derived from it
    /// ([`Commit::whole_regions`]). The host may hold the buffer until
    /// CommitCopied.
    pub whole: Option<Source>,
}

impl Commit {
    /// A whole-buffer commit's regions: each damage rectangle `[x, y, width,
    /// height]` with its pixels' place in `whole` (all of the picture if
    /// there's no damage). None if `whole` is inline or a place overflows.
    pub fn whole_regions(
        whole: &Source,
        format: PixelFormat,
        width: u32,
        height: u32,
        damage: impl ExactSizeIterator<Item = [u32; 4]>,
    ) -> Option<Vec<Region>> {
        let bpp = format.bytes_per_pixel() as u64;
        let region = |[x, y, w, h]: [u32; 4]| {
            let source = match *whole {
                Source::Inline(_) => return None,
                Source::Shared { buffer, offset, stride } => Source::Shared {
                    buffer,
                    offset: offset.checked_add(u64::from(y) * u64::from(stride))?.checked_add(u64::from(x) * bpp)?,
                    stride,
                },
                Source::Gpu { buffer, x: bx, y: by } => Source::Gpu { buffer, x: bx.checked_add(x)?, y: by.checked_add(y)? },
            };
            Some(Region { x, y, width: w, height: h, source })
        };
        if damage.len() == 0 {
            return Some(vec![region([0, 0, width, height])?]);
        }
        damage.map(region).collect()
    }
}

/// A rectangle of the buffer and its new pixels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub source: Source,
}

/// Where a region's pixels are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// In the message, rows packed.
    Inline(Bytes),
    /// In a shared buffer: the top-left pixel at `offset` bytes, rows `stride` apart.
    Shared { buffer: BufferId, offset: u64, stride: u32 },
    /// In a GPU buffer, the top-left pixel at (`x`, `y`) in its image.
    Gpu { buffer: BufferId, x: u32, y: u32 },
}

impl Source {
    /// The shared or GPU buffer the pixels are in (none if inline).
    pub fn buffer(&self) -> Option<BufferId> {
        match *self {
            Source::Inline(_) => None,
            Source::Shared { buffer, .. } | Source::Gpu { buffer, .. } => Some(buffer),
        }
    }
}

/// Host -> app.
#[derive(Clone, Debug, PartialEq)]
pub enum HostMessage {
    Welcome {
        version: u32,
        /// The GPU buffers the host can read (each format once; empty: none).
        gpu_formats: Vec<GpuFormat>,
    },
    Configure {
        window: LocalWindow,
        width: u32,
        height: u32,
        scale: f64,
        /// The states the driving viewer has it in (draft 34).
        states: common::WindowStates,
    },
    FrameDone {
        window: LocalWindow,
    },
    Input {
        window: LocalWindow,
        serial: u64,
        event: InputEvent,
        /// Whose (draft 29): 0 the session's own seat, else one SeatsChanged named.
        seat: u32,
    },
    CloseRequested {
        window: LocalWindow,
    },
    /// The shared pixels of the window's oldest commit naming any were copied.
    CommitCopied {
        window: LocalWindow,
    },
    /// A viewer's assistive technology asked a node of the window's tree to act.
    A11yAction {
        window: LocalWindow,
        action: A11yAction,
    },
    /// The window's tree didn't hang together and was dropped: send it whole.
    A11yResync {
        window: LocalWindow,
    },
    Theme(Box<Theme>),
    AccessibilitySettings(AccessibilitySettings),
    KeyboardLayout(KeyboardLayout),
    /// A seat of another person's keyboard layout (draft 50; `seat` never 0,
    /// which is [`HostMessage::KeyboardLayout`]'s).
    SeatKeyboardLayout {
        seat: u32,
        layout: KeyboardLayout,
    },
    PopupConfigured {
        window: LocalWindow,
        geometry: Rect,
    },
    MenuChosen {
        window: LocalWindow,
        menu: u32,
        item: u32,
    },
    MenuClosed {
        window: LocalWindow,
        menu: u32,
    },
    /// An item of the window's menu bar was chosen (draft 44).
    MenuBarChosen {
        window: LocalWindow,
        item: u32,
    },
    /// One of the app's actions was invoked (draft 49), with an activation
    /// token (empty: none).
    ActionInvoked {
        action: String,
        token: String,
    },
    /// A leading part of a `ClipboardContents` answer (draft 46), at most
    /// [`records::CLIPBOARD_PART`] bytes.
    ClipboardPart {
        request: u32,
        data: Bytes,
    },
    PointerConstraintChanged {
        window: LocalWindow,
        active: bool,
    },
    ClipboardOffered {
        selection: Selection,
        types: Vec<String>,
    },
    ClipboardRequest {
        request: u32,
        selection: Selection,
        mime: String,
    },
    /// The answer to ClipboardRead (None: no such type).
    ClipboardContents {
        request: u32,
        data: Option<Bytes>,
    },
    /// The answer to RequestActivationToken (None: not recent user input).
    ActivationToken {
        request: u32,
        token: Option<String>,
    },
    CapabilityResult {
        capability: Capability,
        granted: bool,
    },
    /// Send per-character geometry for these text runs, and keep it current.
    A11yGeometryRequest {
        window: LocalWindow,
        nodes: Vec<u64>,
    },
    /// The next 10 ms of a microphone stream: 480 f32 LE mono samples at
    /// 48 kHz, received at `pts_us` on the host's clock (draft 12).
    MicrophoneData {
        stream: u32,
        pts_us: u64,
        samples: Bytes,
    },
    /// The stream is closed (not granted, revoked, the limit).
    MicrophoneEnded {
        stream: u32,
        reason: String,
    },
    /// To system clients: the requests waiting for a decision (draft 18).
    CapabilitiesPending(Vec<PendingCapability>),
    /// The app's global shortcut was pressed (draft 19).
    ShortcutActivated {
        id: u32,
    },
    /// The shortcut isn't (or no longer) registered.
    ShortcutRefused {
        id: u32,
        reason: String,
    },
    /// To system clients: offer the user these windows to capture (draft 20).
    CapturePick {
        request: u32,
        app_id: String,
        windows: Vec<CaptureCandidate>,
        /// Also offer something on the desktop (draft 39).
        desktop: bool,
    },
    CaptureStarted {
        stream: u32,
        title: String,
    },
    /// The captured window's picture, packed BGRX.
    CaptureFrame {
        stream: u32,
        width: u32,
        height: u32,
        pixels: Bytes,
    },
    CaptureEnded {
        stream: u32,
        reason: String,
        /// The user picked something on the desktop: the app captures
        /// there itself (draft 39).
        desktop: bool,
    },
    /// The answer to a HostControl (draft 21).
    HostControlReply(crate::vp::ControlReply),
    /// A window's tree or its change, for an app watching (draft 22); an
    /// empty tree: the window went.
    A11yTreeOf {
        window: u64,
        app_id: String,
        update: A11yUpdate,
    },
    A11yWatchEnded {
        reason: String,
    },
    /// The notification is gone: clicked (`activated`), dismissed, closed,
    /// or never shown (`reason`).
    NotificationClosed {
        id: u32,
        activated: bool,
        reason: String,
    },
    /// The seats besides seat 0 (draft 29), at most [`MAX_SEATS`].
    SeatsChanged(Vec<Seat>),
    /// A drag is over the window (draft 33): its types and allowed actions.
    DragEntered {
        window: LocalWindow,
        x: f64,
        y: f64,
        types: Vec<String>,
        actions: u32,
    },
    DragMotion {
        window: LocalWindow,
        x: f64,
        y: f64,
    },
    DragLeft {
        window: LocalWindow,
    },
    /// Dropped here: read the drag selection, then FinishDrop.
    Dropped {
        window: LocalWindow,
        x: f64,
        y: f64,
        action: u32,
    },
    /// The app's drag ended with this action (0: cancelled or not taken).
    DragEnded {
        action: u32,
    },
}

/// A seat of its own, for a viewer that's another person (draft 29).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seat {
    pub id: u32,
    pub name: String,
}

/// The most seats besides seat 0 (draft 29).
pub const MAX_SEATS: usize = 16;

/// A program's name from the wire, within [`MAX_PROGRAM`].
fn program(s: String) -> Result<String, DecodeError> {
    if s.len() > MAX_PROGRAM { Err(DecodeError::Invalid("a program's name")) } else { Ok(s) }
}

/// A grant's scope from the wire (absent: any app, until revoked), checked.
fn scope(s: Option<common::GrantScope>) -> Result<common::GrantScope, DecodeError> {
    let s = s.unwrap_or_default();
    records::grant_scope(&s)?;
    Ok(s)
}

/// A notification's summary and body, at most (bytes).
pub const MAX_SUMMARY: usize = 256;
pub const MAX_BODY: usize = 4096;

/// A window a capture may take.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureCandidate {
    pub window: u64,
    pub title: String,
    pub app_id: String,
}

/// Windows offered in one CapturePick at most.
pub const MAX_CAPTURE_CANDIDATES: usize = 64;

/// A capability request waiting for the user's decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingCapability {
    pub app_id: String,
    pub capability: Capability,
    pub reason: String,
    /// What it asks to cover (draft 25).
    pub scope: common::GrantScope,
    /// Who is asking, and who the app id's grant is for already (draft 26;
    /// display strings, at most [`MAX_PROGRAM`] bytes).
    pub program: String,
    pub allowed_for: String,
}

/// The longest program name in a PendingCapability.
pub const MAX_PROGRAM: usize = 512;

/// Requests in one CapabilitiesPending at most, and a reason's length.
pub const MAX_PENDING: usize = 64;
pub const MAX_REASON: usize = 512;

/// The longest announcement, in bytes.
pub const MAX_ANNOUNCEMENT: usize = 4096;
/// The most text runs one geometry request names.
pub const MAX_GEOMETRY_NODES: usize = 1024;

fn selection(v: i32) -> Result<Selection, DecodeError> {
    Selection::try_from(v).map_err(|_| DecodeError::Invalid("selection"))
}

fn rect(r: Option<common::Rect>, what: &'static str) -> Result<Rect, DecodeError> {
    let r = required(r, what)?;
    records::rect(&r)?;
    Ok(r)
}

fn finite(v: f64) -> Result<f64, DecodeError> {
    if v.is_finite() { Ok(v) } else { Err(DecodeError::Invalid("non-finite number")) }
}

fn present(data: Bytes, missing: bool) -> Option<Bytes> {
    (!missing).then_some(data)
}

impl Message for AppMessage {
    /// A full 8K commit is 133 MB.
    const MAX_LEN: usize = 256 << 20;

    fn decode(buf: Bytes) -> Result<Self, DecodeError> {
        use w::app_message::Msg;
        Ok(match required(w::AppMessage::decode(buf)?.msg, "app message")? {
            Msg::Hello(h) => AppMessage::Hello { version: h.version, app_id: records::name(h.app_id, "app id")? },
            Msg::CreateWindow(c) => {
                let role = WindowRole::try_from(c.role).map_err(|_| DecodeError::Invalid("window role"))?;
                let offset = match (c.offset_x, c.offset_y) {
                    (Some(x), Some(y)) => Some((finite(x)?, finite(y)?)),
                    (None, None) => None,
                    _ => return Err(DecodeError::Invalid("half an offset")),
                };
                if let Some(p) = &c.positioner {
                    records::positioner(p)?;
                }
                if role == WindowRole::Popup && (c.parent == 0 || c.positioner.is_none()) {
                    return Err(DecodeError::Invalid("a popup needs a parent and a positioner"));
                }
                AppMessage::CreateWindow(NewWindow {
                    window: c.window,
                    title: records::title(c.title)?,
                    width: c.width,
                    height: c.height,
                    role,
                    parent: c.parent,
                    offset,
                    positioner: c.positioner,
                    grab: c.grab,
                    app_id: records::name(c.app_id, "app id")?,
                })
            }
            Msg::SetTitle(s) => AppMessage::SetTitle { window: s.window, title: records::title(s.title)? },
            Msg::Commit(c) => {
                let format = PixelFormat::from_wire(c.format)?;
                let whole = c.whole.map(|w| -> Result<Source, DecodeError> {
                    match required(w.source, "whole buffer")? {
                        w::whole_buffer::Source::Shared(s) => Ok(Source::Shared { buffer: s.buffer, offset: s.offset, stride: s.stride }),
                        w::whole_buffer::Source::Gpu(g) => Ok(Source::Gpu { buffer: g.buffer, x: g.x, y: g.y }),
                    }
                });
                let whole = whole.transpose()?;
                let regions = match &whole {
                    None => c.regions.into_iter().map(Region::from_wire).collect::<Result<_, _>>()?,
                    Some(_) if c.regions.iter().any(|r| r.source.is_some()) => {
                        return Err(DecodeError::Invalid("a whole-buffer commit's regions carry no pixels"));
                    }
                    Some(whole) => {
                        let damage = c.regions.iter().map(|r| [r.x, r.y, r.width, r.height]);
                        Commit::whole_regions(whole, format, c.width, c.height, damage)
                            .ok_or(DecodeError::Invalid("a damage rectangle past the whole buffer's offsets"))?
                    }
                };
                AppMessage::Commit(Commit {
                    window: c.window,
                    width: c.width,
                    height: c.height,
                    scale: common::scale(c.scale)?,
                    format,
                    regions,
                    input_serial: c.input_serial,
                    pts_us: c.pts_us,
                    whole,
                })
            }
            Msg::DestroyWindow(d) => AppMessage::DestroyWindow { window: d.window },
            Msg::AddBuffer(b) => AppMessage::AddBuffer { buffer: b.buffer, gpu: b.gpu.map(GpuBuffer::from_wire).transpose()? },
            Msg::RemoveBuffer(b) => AppMessage::RemoveBuffer { buffer: b.buffer },
            Msg::A11yUpdate(u) => {
                AppMessage::A11yUpdate { window: u.window, update: A11yUpdate::from_wire(u.update)?, input_serial: u.input_serial }
            }
            Msg::AudioOpen(o) => {
                if !AUDIO_RATES.contains(&o.rate) {
                    return Err(DecodeError::Invalid("audio rate"));
                }
                if !(1..=2).contains(&o.channels) {
                    return Err(DecodeError::Invalid("audio channels"));
                }
                AppMessage::AudioOpen(AudioOpen {
                    stream: o.stream,
                    window: o.window,
                    rate: o.rate,
                    channels: o.channels,
                    name: records::name(o.name, "audio stream name")?,
                })
            }
            Msg::AudioData(d) => AppMessage::AudioData { stream: d.stream, pts_us: d.pts_us, samples: d.samples },
            Msg::AudioClose(c) => AppMessage::AudioClose { stream: c.stream },
            Msg::MicrophoneOpen(m) => AppMessage::MicrophoneOpen { stream: m.stream },
            Msg::MicrophoneClose(m) => AppMessage::MicrophoneClose { stream: m.stream },
            Msg::RegisterShortcut(r) => AppMessage::RegisterShortcut {
                id: r.id,
                code: records::name(r.code, "key code")?,
                modifiers: r.modifiers,
                description: records::name(r.description, "shortcut description")?,
            },
            Msg::UnregisterShortcut(u) => AppMessage::UnregisterShortcut { id: u.id },
            Msg::HostControl(c) => {
                let request = c.request.ok_or(DecodeError::Missing("control request"))?;
                records::control(&request)?;
                AppMessage::HostControl(request)
            }
            Msg::A11yWatch(w) => AppMessage::A11yWatch { on: w.on },
            Msg::Notify(n) => {
                if n.summary.len() > MAX_SUMMARY || n.body.len() > MAX_BODY || n.urgency > 2 {
                    return Err(DecodeError::Invalid("a notification's summary, body or urgency"));
                }
                AppMessage::Notify { id: n.id, summary: n.summary, body: n.body, urgency: n.urgency }
            }
            Msg::CloseNotification(c) => AppMessage::CloseNotification { id: c.id },
            Msg::SetTheme(t) => AppMessage::SetTheme(Box::new(records::theme(t.theme.unwrap_or_default())?)),
            Msg::StartDrag(d) => AppMessage::StartDrag {
                window: d.window,
                types: records::clipboard_types(d.types)?,
                actions: records::drag_actions(d.actions)?,
                icon: records::drag_icon(d.icon)?,
            },
            Msg::DragFeedback(f) => AppMessage::DragFeedback {
                window: f.window,
                accepted_type: if f.accepted_type.len() > records::MAX_NAME {
                    return Err(DecodeError::Invalid("drag type"));
                } else {
                    f.accepted_type
                },
                action: records::drag_action(f.action)?,
            },
            Msg::FinishDrop(f) => AppMessage::FinishDrop { window: f.window, action: records::drag_action(f.action)? },
            Msg::RequestWindowState(r) => {
                AppMessage::RequestWindowState { window: r.window, state: common::window_state(r.state)?, on: r.on }
            }
            Msg::SetWindowStatus(s) => {
                let record = s.record.unwrap_or_default();
                records::status_record(&record)?;
                AppMessage::SetWindowStatus { window: s.window, record }
            }
            Msg::A11yActOn(a) => AppMessage::A11yActOn { window: a.window, action: A11yAction::from_wire(a.action)? },
            Msg::CaptureOpen(c) => AppMessage::CaptureOpen { stream: c.stream, desktop: c.desktop },
            Msg::CaptureClose(c) => AppMessage::CaptureClose { stream: c.stream },
            Msg::CapturePicked(p) => AppMessage::CapturePicked { request: p.request, window: p.window, desktop: p.desktop },
            Msg::DecideCapability(d) => AppMessage::DecideCapability {
                app_id: records::name(d.app_id, "app id")?,
                capability: Capability::try_from(d.capability)
                    .ok()
                    .filter(|c| *c != Capability::Unspecified)
                    .ok_or(DecodeError::Invalid("capability"))?,
                granted: d.granted,
                scope: scope(d.scope)?,
            },
            Msg::SetMenuBar(m) => {
                let menu = m.menu.unwrap_or_default();
                records::menu(&menu)?;
                AppMessage::SetMenuBar { window: m.window, menu }
            }
            Msg::ShowMenu(m) => {
                let items = required(m.items, "menu items")?;
                records::menu(&items)?;
                AppMessage::ShowMenu {
                    window: m.window,
                    menu: m.menu,
                    items,
                    anchor: rect(m.anchor, "menu anchor")?,
                    input_serial: m.input_serial,
                }
            }
            Msg::SetTextField(t) => {
                let field = t.field.unwrap_or_default();
                records::text_field(&field)?;
                AppMessage::SetTextField { window: t.window, field, input_serial: t.input_serial }
            }
            Msg::SetScrollAreas(a) => {
                records::scroll_areas(&a.areas)?;
                AppMessage::SetScrollAreas { window: a.window, areas: a.areas }
            }
            Msg::PointerConstraint(c) => {
                let kind = ConstraintKind::try_from(c.kind).map_err(|_| DecodeError::Invalid("constraint kind"))?;
                let region = c.region.map(|r| records::rect(&r).map(|()| r)).transpose()?;
                AppMessage::PointerConstraint { window: c.window, kind, region }
            }
            Msg::WarpPointer(p) => AppMessage::WarpPointer { window: p.window, x: finite(p.x)?, y: finite(p.y)? },
            Msg::InhibitShortcuts(i) => AppMessage::InhibitShortcuts { window: i.window, inhibit: i.inhibit },
            Msg::ClipboardOffer(o) => AppMessage::ClipboardOffer {
                selection: selection(o.selection)?,
                types: records::clipboard_types(o.types)?,
                sensitive: o.sensitive,
            },
            Msg::ClipboardData(d) => AppMessage::ClipboardData { request: d.request, data: present(d.data, d.missing) },
            Msg::ClipboardRead(r) => AppMessage::ClipboardRead {
                request: r.request,
                selection: selection(r.selection)?,
                mime: records::name(r.r#type, "clipboard type")?,
            },
            Msg::RequestActivationToken(r) => AppMessage::RequestActivationToken { request: r.request, input_serial: r.input_serial },
            Msg::Activate(a) => AppMessage::Activate { window: a.window, token: a.token },
            Msg::RequestAttention(r) => AppMessage::RequestAttention { window: r.window },
            Msg::RingBell(r) => AppMessage::RingBell { window: r.window },
            Msg::SetWindowIcon(m) => {
                let icon = m.icon.unwrap_or_default();
                records::icon(&icon)?;
                AppMessage::SetWindowIcon { window: m.window, icon }
            }
            Msg::SetActions(m) => AppMessage::SetActions { actions: records::actions(m.actions)? },
            Msg::RequestCapability(r) => AppMessage::RequestCapability {
                capability: Capability::try_from(r.capability)
                    .ok()
                    .filter(|c| *c != Capability::Unspecified)
                    .ok_or(DecodeError::Invalid("capability"))?,
                reason: r.reason,
                scope: scope(r.scope)?,
            },
            Msg::A11yAnnounce(a) => {
                if a.text.is_empty() || a.text.len() > MAX_ANNOUNCEMENT {
                    return Err(DecodeError::Invalid("announcement length"));
                }
                AppMessage::A11yAnnounce { window: a.window, text: a.text, assertive: a.assertive }
            }
            Msg::SetAppId(s) => AppMessage::SetAppId { window: s.window, app_id: records::name(s.app_id, "app id")? },
            Msg::SetCursor(s) => {
                let cursor = s.cursor.unwrap_or_default();
                records::cursor(&cursor)?;
                AppMessage::SetCursor { window: s.window, cursor }
            }
            Msg::SetPositioner(s) => {
                let positioner = s.positioner.ok_or(DecodeError::Missing("positioner"))?;
                records::positioner(&positioner)?;
                AppMessage::SetPositioner { window: s.window, positioner }
            }
        })
    }

    fn encode(&self) -> Vec<u8> {
        self.wire().encode_to_vec()
    }

    fn encode_sized<T>(&self, f: impl FnOnce(usize, &mut dyn FnMut(&mut bytes::BytesMut)) -> T) -> T {
        let wire = self.wire();
        f(wire.encoded_len(), &mut |out| wire.encode(out).expect("the writer has room for encoded_len bytes or grows"))
    }

    fn encode_delimited(&self) -> Vec<u8> {
        self.wire().encode_length_delimited_to_vec()
    }

    fn encode_delimited_into(&self, out: &mut Vec<u8>) {
        self.wire().encode_length_delimited(out).expect("a Vec grows to fit");
    }
}

impl AppMessage {
    fn wire(&self) -> w::AppMessage {
        use w::app_message::Msg;
        let msg = match self {
            AppMessage::Hello { version, app_id } => Msg::Hello(w::Hello { version: *version, app_id: app_id.clone() }),
            AppMessage::CreateWindow(n) => Msg::CreateWindow(w::CreateWindow {
                window: n.window,
                title: n.title.clone(),
                width: n.width,
                height: n.height,
                role: n.role as i32,
                parent: n.parent,
                offset_x: n.offset.map(|o| o.0),
                offset_y: n.offset.map(|o| o.1),
                positioner: n.positioner,
                grab: n.grab,
                app_id: n.app_id.clone(),
            }),
            AppMessage::SetTitle { window, title } => Msg::SetTitle(w::SetTitle { window: *window, title: title.clone() }),
            AppMessage::Commit(c) => Msg::Commit(w::Commit {
                window: c.window,
                width: c.width,
                height: c.height,
                scale: c.scale,
                format: c.format.to_wire(),
                // A whole-buffer commit's regions are only its damage.
                regions: match c.whole {
                    None => c.regions.iter().map(Region::to_wire).collect(),
                    Some(_) => {
                        c.regions.iter().map(|r| w::Region { x: r.x, y: r.y, width: r.width, height: r.height, source: None }).collect()
                    }
                },
                input_serial: c.input_serial,
                pts_us: c.pts_us,
                whole: c.whole.as_ref().and_then(|whole| {
                    let source = match *whole {
                        Source::Inline(_) => return None,
                        Source::Shared { buffer, offset, stride } => {
                            w::whole_buffer::Source::Shared(w::SharedPixels { buffer, offset, stride })
                        }
                        Source::Gpu { buffer, x, y } => w::whole_buffer::Source::Gpu(w::GpuPixels { buffer, x, y }),
                    };
                    Some(w::WholeBuffer { source: Some(source) })
                }),
            }),
            AppMessage::DestroyWindow { window } => Msg::DestroyWindow(w::DestroyWindow { window: *window }),
            AppMessage::AddBuffer { buffer, gpu } => {
                Msg::AddBuffer(w::AddBuffer { buffer: *buffer, gpu: gpu.as_ref().map(GpuBuffer::to_wire) })
            }
            AppMessage::RemoveBuffer { buffer } => Msg::RemoveBuffer(w::RemoveBuffer { buffer: *buffer }),
            AppMessage::A11yUpdate { window, update, input_serial } => {
                Msg::A11yUpdate(w::A11yTreeUpdate { window: *window, update: Some(update.to_wire()), input_serial: *input_serial })
            }
            AppMessage::AudioOpen(o) => Msg::AudioOpen(w::AudioOpen {
                stream: o.stream,
                window: o.window,
                rate: o.rate,
                channels: o.channels,
                name: o.name.clone(),
            }),
            AppMessage::AudioData { stream, pts_us, samples } => {
                Msg::AudioData(w::AudioData { stream: *stream, pts_us: *pts_us, samples: samples.clone() })
            }
            AppMessage::AudioClose { stream } => Msg::AudioClose(w::AudioClose { stream: *stream }),
            AppMessage::MicrophoneOpen { stream } => Msg::MicrophoneOpen(w::MicrophoneOpen { stream: *stream }),
            AppMessage::MicrophoneClose { stream } => Msg::MicrophoneClose(w::MicrophoneClose { stream: *stream }),
            AppMessage::RegisterShortcut { id, code, modifiers, description } => Msg::RegisterShortcut(w::RegisterShortcut {
                id: *id,
                code: code.clone(),
                modifiers: *modifiers,
                description: description.clone(),
            }),
            AppMessage::UnregisterShortcut { id } => Msg::UnregisterShortcut(w::UnregisterShortcut { id: *id }),
            AppMessage::HostControl(r) => Msg::HostControl(w::HostControl { request: Some(r.clone()) }),
            AppMessage::A11yWatch { on } => Msg::A11yWatch(w::A11yWatch { on: *on }),
            AppMessage::Notify { id, summary, body, urgency } => {
                Msg::Notify(w::Notify { id: *id, summary: summary.clone(), body: body.clone(), urgency: *urgency })
            }
            AppMessage::CloseNotification { id } => Msg::CloseNotification(w::CloseNotification { id: *id }),
            AppMessage::SetTheme(t) => Msg::SetTheme(w::SetTheme { theme: Some((**t).clone()) }),
            AppMessage::StartDrag { window, types, actions, icon } => {
                Msg::StartDrag(w::StartDrag { window: *window, types: types.clone(), actions: *actions, icon: icon.clone() })
            }
            AppMessage::DragFeedback { window, accepted_type, action } => {
                Msg::DragFeedback(w::DragFeedback { window: *window, accepted_type: accepted_type.clone(), action: *action })
            }
            AppMessage::FinishDrop { window, action } => Msg::FinishDrop(w::FinishDrop { window: *window, action: *action }),
            AppMessage::RequestWindowState { window, state, on } => {
                Msg::RequestWindowState(w::RequestWindowState { window: *window, state: *state as i32, on: *on })
            }
            AppMessage::SetWindowStatus { window, record } => {
                Msg::SetWindowStatus(w::SetWindowStatus { window: *window, record: Some(record.clone()) })
            }
            AppMessage::A11yActOn { window, action } => Msg::A11yActOn(w::A11yActOn { window: *window, action: Some(action.to_wire()) }),
            AppMessage::CaptureOpen { stream, desktop } => Msg::CaptureOpen(w::CaptureOpen { stream: *stream, desktop: *desktop }),
            AppMessage::CaptureClose { stream } => Msg::CaptureClose(w::CaptureClose { stream: *stream }),
            AppMessage::CapturePicked { request, window, desktop } => {
                Msg::CapturePicked(w::CapturePicked { request: *request, window: *window, desktop: *desktop })
            }
            AppMessage::DecideCapability { app_id, capability, granted, scope } => Msg::DecideCapability(w::DecideCapability {
                app_id: app_id.clone(),
                capability: *capability as i32,
                granted: *granted,
                scope: Some(scope.clone()),
            }),
            AppMessage::SetMenuBar { window, menu } => Msg::SetMenuBar(w::SetMenuBar { window: *window, menu: Some(menu.clone()) }),
            AppMessage::ShowMenu { window, menu, items, anchor, input_serial } => Msg::ShowMenu(w::ShowMenu {
                window: *window,
                menu: *menu,
                items: Some(items.clone()),
                anchor: Some(*anchor),
                input_serial: *input_serial,
            }),
            AppMessage::SetTextField { window, field, input_serial } => {
                Msg::SetTextField(w::SetTextField { window: *window, field: Some(field.clone()), input_serial: *input_serial })
            }
            AppMessage::SetScrollAreas { window, areas } => {
                Msg::SetScrollAreas(w::SetScrollAreas { window: *window, areas: areas.clone() })
            }
            AppMessage::PointerConstraint { window, kind, region } => {
                Msg::PointerConstraint(w::PointerConstraint { window: *window, kind: *kind as i32, region: *region })
            }
            AppMessage::WarpPointer { window, x, y } => Msg::WarpPointer(w::WarpPointer { window: *window, x: *x, y: *y }),
            AppMessage::InhibitShortcuts { window, inhibit } => {
                Msg::InhibitShortcuts(w::InhibitShortcuts { window: *window, inhibit: *inhibit })
            }
            AppMessage::ClipboardOffer { selection, types, sensitive } => {
                Msg::ClipboardOffer(w::ClipboardOffer { selection: *selection as i32, types: types.clone(), sensitive: *sensitive })
            }
            AppMessage::ClipboardData { request, data } => {
                Msg::ClipboardData(w::ClipboardData { request: *request, data: data.clone().unwrap_or_default(), missing: data.is_none() })
            }
            AppMessage::ClipboardRead { request, selection, mime } => {
                Msg::ClipboardRead(w::ClipboardRead { request: *request, selection: *selection as i32, r#type: mime.clone() })
            }
            AppMessage::RequestActivationToken { request, input_serial } => {
                Msg::RequestActivationToken(w::RequestActivationToken { request: *request, input_serial: *input_serial })
            }
            AppMessage::Activate { window, token } => Msg::Activate(w::Activate { window: *window, token: token.clone() }),
            AppMessage::RequestAttention { window } => Msg::RequestAttention(w::RequestAttention { window: *window }),
            AppMessage::RingBell { window } => Msg::RingBell(w::RingBell { window: *window }),
            AppMessage::SetWindowIcon { window, icon } => {
                Msg::SetWindowIcon(w::SetWindowIcon { window: *window, icon: Some(icon.clone()) })
            }
            AppMessage::SetActions { actions } => Msg::SetActions(w::SetActions { actions: actions.clone() }),
            AppMessage::RequestCapability { capability, reason, scope } => Msg::RequestCapability(w::RequestCapability {
                capability: *capability as i32,
                reason: reason.clone(),
                scope: Some(scope.clone()),
            }),
            AppMessage::A11yAnnounce { window, text, assertive } => {
                Msg::A11yAnnounce(w::A11yAnnounce { window: *window, text: text.clone(), assertive: *assertive })
            }
            AppMessage::SetAppId { window, app_id } => Msg::SetAppId(w::SetAppId { window: *window, app_id: app_id.clone() }),
            AppMessage::SetCursor { window, cursor } => Msg::SetCursor(w::SetCursor { window: *window, cursor: Some(cursor.clone()) }),
            AppMessage::SetPositioner { window, positioner } => {
                Msg::SetPositioner(w::SetPositioner { window: *window, positioner: Some(*positioner) })
            }
        };
        w::AppMessage { msg: Some(msg) }
    }
}

impl Message for HostMessage {
    const MAX_LEN: usize = 1 << 20;

    fn decode(buf: Bytes) -> Result<Self, DecodeError> {
        use w::host_message::Msg;
        Ok(match required(w::HostMessage::decode(buf)?.msg, "host message")? {
            Msg::Welcome(m) => {
                if m.gpu_formats.len() > 2 {
                    return Err(DecodeError::Invalid("GPU formats"));
                }
                let gpu_formats: Vec<GpuFormat> = m.gpu_formats.into_iter().map(GpuFormat::from_wire).collect::<Result<_, _>>()?;
                if gpu_formats.len() == 2 && gpu_formats[0].format == gpu_formats[1].format {
                    return Err(DecodeError::Invalid("a GPU format offered twice"));
                }
                HostMessage::Welcome { version: m.version, gpu_formats }
            }
            Msg::Configure(c) => {
                let states = common::WindowStates { fullscreen: c.fullscreen, maximized: c.maximized };
                HostMessage::Configure { window: c.window, width: c.width, height: c.height, scale: common::scale(c.scale)?, states }
            }
            Msg::FrameDone(f) => HostMessage::FrameDone { window: f.window },
            Msg::Input(i) => {
                HostMessage::Input { window: i.window, serial: i.serial, event: InputEvent::from_wire(i.event)?, seat: i.seat }
            }
            Msg::Seats(m) => {
                if m.seats.len() > MAX_SEATS {
                    return Err(DecodeError::Invalid("more seats than the limit"));
                }
                let seats: Vec<Seat> = m
                    .seats
                    .into_iter()
                    .map(|s| Ok(Seat { id: s.id, name: records::name(s.name, "seat name")? }))
                    .collect::<Result<_, DecodeError>>()?;
                if seats.iter().enumerate().any(|(i, a)| a.id == 0 || seats[..i].iter().any(|b| b.id == a.id)) {
                    return Err(DecodeError::Invalid("a seat numbered 0 or twice"));
                }
                HostMessage::SeatsChanged(seats)
            }
            Msg::DragEntered(d) => HostMessage::DragEntered {
                window: d.window,
                x: finite(d.x)?,
                y: finite(d.y)?,
                types: records::clipboard_types(d.types)?,
                actions: records::drag_actions(d.actions)?,
            },
            Msg::DragMotion(d) => HostMessage::DragMotion { window: d.window, x: finite(d.x)?, y: finite(d.y)? },
            Msg::DragLeft(d) => HostMessage::DragLeft { window: d.window },
            Msg::Dropped(d) => {
                HostMessage::Dropped { window: d.window, x: finite(d.x)?, y: finite(d.y)?, action: records::drag_action(d.action)? }
            }
            Msg::DragEnded(d) => HostMessage::DragEnded { action: records::drag_action(d.action)? },
            Msg::CloseRequested(c) => HostMessage::CloseRequested { window: c.window },
            Msg::CommitCopied(c) => HostMessage::CommitCopied { window: c.window },
            Msg::A11yAction(a) => HostMessage::A11yAction { window: a.window, action: A11yAction::from_wire(a.action)? },
            Msg::A11yResync(r) => HostMessage::A11yResync { window: r.window },
            Msg::Theme(t) => HostMessage::Theme(Box::new(records::theme(t.theme.unwrap_or_default())?)),
            Msg::AccessibilitySettings(s) => HostMessage::AccessibilitySettings(s.settings.unwrap_or_default()),
            Msg::KeyboardLayout(k) if k.seat != 0 => HostMessage::SeatKeyboardLayout { seat: k.seat, layout: k.layout.unwrap_or_default() },
            Msg::KeyboardLayout(k) => HostMessage::KeyboardLayout(k.layout.unwrap_or_default()),
            Msg::PopupConfigured(p) => HostMessage::PopupConfigured { window: p.window, geometry: rect(p.geometry, "popup geometry")? },
            Msg::MenuChosen(m) => HostMessage::MenuChosen { window: m.window, menu: m.menu, item: m.item },
            Msg::MenuClosed(m) => HostMessage::MenuClosed { window: m.window, menu: m.menu },
            Msg::MenuBarChosen(m) => HostMessage::MenuBarChosen { window: m.window, item: m.item },
            Msg::ActionInvoked(a) => HostMessage::ActionInvoked {
                action: records::name(a.action, "action")?,
                token: records::name(a.token, "activation token")?,
            },
            Msg::ClipboardPart(p) => HostMessage::ClipboardPart { request: p.request, data: records::clipboard_part(p.data)? },
            Msg::PointerConstraintChanged(c) => HostMessage::PointerConstraintChanged { window: c.window, active: c.active },
            Msg::ClipboardOffered(o) => {
                HostMessage::ClipboardOffered { selection: selection(o.selection)?, types: records::clipboard_types(o.types)? }
            }
            Msg::ClipboardRequest(r) => {
                HostMessage::ClipboardRequest { request: r.request, selection: selection(r.selection)?, mime: r.r#type }
            }
            Msg::ClipboardContents(c) => HostMessage::ClipboardContents { request: c.request, data: present(c.data, c.missing) },
            Msg::ActivationToken(t) => HostMessage::ActivationToken { request: t.request, token: (!t.token.is_empty()).then_some(t.token) },
            Msg::CapabilityResult(c) => HostMessage::CapabilityResult {
                capability: Capability::try_from(c.capability).map_err(|_| DecodeError::Invalid("capability"))?,
                granted: c.granted,
            },
            Msg::A11yGeometry(g) => {
                if g.nodes.len() > MAX_GEOMETRY_NODES {
                    return Err(DecodeError::Invalid("too many nodes for geometry"));
                }
                HostMessage::A11yGeometryRequest { window: g.window, nodes: g.nodes }
            }
            Msg::MicrophoneData(d) => HostMessage::MicrophoneData { stream: d.stream, pts_us: d.pts_us, samples: d.samples },
            Msg::ShortcutActivated(a) => HostMessage::ShortcutActivated { id: a.id },
            Msg::CapturePick(p) => {
                if p.windows.len() > MAX_CAPTURE_CANDIDATES {
                    return Err(DecodeError::Invalid("too many windows to pick from"));
                }
                let windows = p
                    .windows
                    .into_iter()
                    .map(|c| {
                        Ok(CaptureCandidate {
                            window: c.window,
                            title: records::title(c.title)?,
                            app_id: records::name(c.app_id, "app id")?,
                        })
                    })
                    .collect::<Result<_, DecodeError>>()?;
                HostMessage::CapturePick { request: p.request, app_id: records::name(p.app_id, "app id")?, windows, desktop: p.desktop }
            }
            Msg::CaptureStarted(c) => HostMessage::CaptureStarted { stream: c.stream, title: records::title(c.title)? },
            Msg::HostControlReply(r) => {
                let reply = r.reply.ok_or(DecodeError::Missing("control reply"))?;
                records::control_reply(&reply)?;
                HostMessage::HostControlReply(reply)
            }
            Msg::A11yTreeOf(t) => HostMessage::A11yTreeOf {
                window: t.window,
                app_id: records::name(t.app_id, "app id")?,
                update: A11yUpdate::from_wire(t.update)?,
            },
            Msg::A11yWatchEnded(e) => HostMessage::A11yWatchEnded { reason: records::name(e.reason, "watch end reason")? },
            Msg::NotificationClosed(c) => {
                HostMessage::NotificationClosed { id: c.id, activated: c.activated, reason: records::name(c.reason, "reason")? }
            }
            Msg::CaptureFrame(f) => {
                if !(1..=crate::MAX_DIMENSION).contains(&f.width)
                    || !(1..=crate::MAX_DIMENSION).contains(&f.height)
                    || f.pixels.len() != f.width as usize * f.height as usize * 4
                {
                    return Err(DecodeError::Invalid("a capture frame's size"));
                }
                HostMessage::CaptureFrame { stream: f.stream, width: f.width, height: f.height, pixels: f.pixels }
            }
            Msg::CaptureEnded(e) => {
                HostMessage::CaptureEnded { stream: e.stream, reason: records::name(e.reason, "capture end reason")?, desktop: e.desktop }
            }
            Msg::ShortcutRefused(r) => HostMessage::ShortcutRefused { id: r.id, reason: records::name(r.reason, "refusal reason")? },
            Msg::CapabilitiesPending(c) => {
                if c.pending.len() > MAX_PENDING {
                    return Err(DecodeError::Invalid("too many pending requests"));
                }
                let pending = c
                    .pending
                    .into_iter()
                    .map(|p| {
                        if p.reason.len() > MAX_REASON {
                            return Err(DecodeError::Invalid("a reason too long"));
                        }
                        Ok(PendingCapability {
                            app_id: records::name(p.app_id, "app id")?,
                            capability: Capability::try_from(p.capability).map_err(|_| DecodeError::Invalid("capability"))?,
                            reason: p.reason,
                            scope: scope(p.scope)?,
                            program: program(p.program)?,
                            allowed_for: program(p.allowed_for)?,
                        })
                    })
                    .collect::<Result<_, _>>()?;
                HostMessage::CapabilitiesPending(pending)
            }
            Msg::MicrophoneEnded(e) => {
                HostMessage::MicrophoneEnded { stream: e.stream, reason: records::name(e.reason, "microphone end reason")? }
            }
        })
    }

    fn encode(&self) -> Vec<u8> {
        self.wire().encode_to_vec()
    }

    fn encode_sized<T>(&self, f: impl FnOnce(usize, &mut dyn FnMut(&mut bytes::BytesMut)) -> T) -> T {
        let wire = self.wire();
        f(wire.encoded_len(), &mut |out| wire.encode(out).expect("the writer has room for encoded_len bytes or grows"))
    }

    fn encode_delimited(&self) -> Vec<u8> {
        self.wire().encode_length_delimited_to_vec()
    }

    fn encode_delimited_into(&self, out: &mut Vec<u8>) {
        self.wire().encode_length_delimited(out).expect("a Vec grows to fit");
    }
}

impl HostMessage {
    fn wire(&self) -> w::HostMessage {
        use w::host_message::Msg;
        let msg = match self {
            HostMessage::Welcome { version, gpu_formats } => {
                Msg::Welcome(w::Welcome { version: *version, gpu_formats: gpu_formats.iter().map(GpuFormat::to_wire).collect() })
            }
            HostMessage::Configure { window, width, height, scale, states } => Msg::Configure(w::Configure {
                window: *window,
                width: *width,
                height: *height,
                scale: *scale,
                fullscreen: states.fullscreen,
                maximized: states.maximized,
            }),
            HostMessage::FrameDone { window } => Msg::FrameDone(w::FrameDone { window: *window }),
            HostMessage::Input { window, serial, event, seat } => {
                Msg::Input(w::Input { window: *window, serial: *serial, event: Some(event.to_wire()), seat: *seat })
            }
            HostMessage::DragEntered { window, x, y, types, actions } => {
                Msg::DragEntered(w::DragEntered { window: *window, x: *x, y: *y, types: types.clone(), actions: *actions })
            }
            HostMessage::DragMotion { window, x, y } => Msg::DragMotion(w::DragMotion { window: *window, x: *x, y: *y }),
            HostMessage::DragLeft { window } => Msg::DragLeft(w::DragLeft { window: *window }),
            HostMessage::Dropped { window, x, y, action } => Msg::Dropped(w::Dropped { window: *window, x: *x, y: *y, action: *action }),
            HostMessage::DragEnded { action } => Msg::DragEnded(w::DragEnded { action: *action }),
            HostMessage::SeatsChanged(seats) => {
                Msg::Seats(w::SeatsChanged { seats: seats.iter().map(|s| w::Seat { id: s.id, name: s.name.clone() }).collect() })
            }
            HostMessage::CloseRequested { window } => Msg::CloseRequested(w::CloseRequested { window: *window }),
            HostMessage::CommitCopied { window } => Msg::CommitCopied(w::CommitCopied { window: *window }),
            HostMessage::A11yAction { window, action } => {
                Msg::A11yAction(w::A11yActionRequest { window: *window, action: Some(action.to_wire()) })
            }
            HostMessage::A11yResync { window } => Msg::A11yResync(w::A11yResync { window: *window }),
            HostMessage::Theme(t) => Msg::Theme(w::ThemeChanged { theme: Some((**t).clone()) }),
            HostMessage::AccessibilitySettings(s) => Msg::AccessibilitySettings(w::AccessibilitySettingsChanged { settings: Some(*s) }),
            HostMessage::KeyboardLayout(k) => Msg::KeyboardLayout(w::KeyboardLayoutChanged { layout: Some(k.clone()), seat: 0 }),
            HostMessage::SeatKeyboardLayout { seat, layout } => {
                Msg::KeyboardLayout(w::KeyboardLayoutChanged { layout: Some(layout.clone()), seat: *seat })
            }
            HostMessage::PopupConfigured { window, geometry } => {
                Msg::PopupConfigured(w::PopupConfigured { window: *window, geometry: Some(*geometry) })
            }
            HostMessage::MenuChosen { window, menu, item } => Msg::MenuChosen(w::MenuChosen { window: *window, menu: *menu, item: *item }),
            HostMessage::MenuClosed { window, menu } => Msg::MenuClosed(w::MenuClosed { window: *window, menu: *menu }),
            HostMessage::MenuBarChosen { window, item } => Msg::MenuBarChosen(w::MenuBarChosen { window: *window, item: *item }),
            HostMessage::ActionInvoked { action, token } => {
                Msg::ActionInvoked(w::ActionInvoked { action: action.clone(), token: token.clone() })
            }
            HostMessage::ClipboardPart { request, data } => Msg::ClipboardPart(w::ClipboardPart { request: *request, data: data.clone() }),
            HostMessage::PointerConstraintChanged { window, active } => {
                Msg::PointerConstraintChanged(w::PointerConstraintChanged { window: *window, active: *active })
            }
            HostMessage::ClipboardOffered { selection, types } => {
                Msg::ClipboardOffered(w::ClipboardOffered { selection: *selection as i32, types: types.clone() })
            }
            HostMessage::ClipboardRequest { request, selection, mime } => {
                Msg::ClipboardRequest(w::ClipboardRequest { request: *request, selection: *selection as i32, r#type: mime.clone() })
            }
            HostMessage::ClipboardContents { request, data } => Msg::ClipboardContents(w::ClipboardContents {
                request: *request,
                data: data.clone().unwrap_or_default(),
                missing: data.is_none(),
            }),
            HostMessage::ActivationToken { request, token } => {
                Msg::ActivationToken(w::ActivationToken { request: *request, token: token.clone().unwrap_or_default() })
            }
            HostMessage::CapabilityResult { capability, granted } => {
                Msg::CapabilityResult(w::CapabilityResult { capability: *capability as i32, granted: *granted })
            }
            HostMessage::A11yGeometryRequest { window, nodes } => {
                Msg::A11yGeometry(w::A11yGeometryRequest { window: *window, nodes: nodes.clone() })
            }
            HostMessage::MicrophoneData { stream, pts_us, samples } => {
                Msg::MicrophoneData(w::MicrophoneData { stream: *stream, pts_us: *pts_us, samples: samples.clone() })
            }
            HostMessage::ShortcutActivated { id } => Msg::ShortcutActivated(w::ShortcutActivated { id: *id }),
            HostMessage::CapturePick { request, app_id, windows, desktop } => Msg::CapturePick(w::CapturePick {
                request: *request,
                app_id: app_id.clone(),
                desktop: *desktop,
                windows: windows
                    .iter()
                    .map(|c| w::CaptureCandidate { window: c.window, title: c.title.clone(), app_id: c.app_id.clone() })
                    .collect(),
            }),
            HostMessage::CaptureStarted { stream, title } => {
                Msg::CaptureStarted(w::CaptureStarted { stream: *stream, title: title.clone() })
            }
            HostMessage::HostControlReply(r) => Msg::HostControlReply(w::HostControlReply { reply: Some(r.clone()) }),
            HostMessage::A11yTreeOf { window, app_id, update } => {
                Msg::A11yTreeOf(w::A11yTreeOf { window: *window, app_id: app_id.clone(), update: Some(update.to_wire()) })
            }
            HostMessage::A11yWatchEnded { reason } => Msg::A11yWatchEnded(w::A11yWatchEnded { reason: reason.clone() }),
            HostMessage::NotificationClosed { id, activated, reason } => {
                Msg::NotificationClosed(w::NotificationClosed { id: *id, activated: *activated, reason: reason.clone() })
            }
            HostMessage::CaptureFrame { stream, width, height, pixels } => {
                Msg::CaptureFrame(w::CaptureFrame { stream: *stream, width: *width, height: *height, pixels: pixels.clone() })
            }
            HostMessage::CaptureEnded { stream, reason, desktop } => {
                Msg::CaptureEnded(w::CaptureEnded { stream: *stream, reason: reason.clone(), desktop: *desktop })
            }
            HostMessage::ShortcutRefused { id, reason } => Msg::ShortcutRefused(w::ShortcutRefused { id: *id, reason: reason.clone() }),
            HostMessage::CapabilitiesPending(pending) => Msg::CapabilitiesPending(w::CapabilitiesPending {
                pending: pending
                    .iter()
                    .map(|p| w::PendingCapability {
                        app_id: p.app_id.clone(),
                        capability: p.capability as i32,
                        reason: p.reason.clone(),
                        scope: Some(p.scope.clone()),
                        program: p.program.clone(),
                        allowed_for: p.allowed_for.clone(),
                    })
                    .collect(),
            }),
            HostMessage::MicrophoneEnded { stream, reason } => {
                Msg::MicrophoneEnded(w::MicrophoneEnded { stream: *stream, reason: reason.clone() })
            }
        };
        w::HostMessage { msg: Some(msg) }
    }
}

impl Region {
    fn from_wire(r: w::Region) -> Result<Self, DecodeError> {
        use w::region::Source as S;
        let source = match required(r.source, "region pixels")? {
            S::Pixels(p) => Source::Inline(p),
            S::Shared(s) => Source::Shared { buffer: s.buffer, offset: s.offset, stride: s.stride },
            S::Gpu(g) => Source::Gpu { buffer: g.buffer, x: g.x, y: g.y },
        };
        Ok(Region { x: r.x, y: r.y, width: r.width, height: r.height, source })
    }

    fn to_wire(&self) -> w::Region {
        use w::region::Source as S;
        let source = match &self.source {
            Source::Inline(p) => S::Pixels(p.clone()),
            Source::Shared { buffer, offset, stride } => S::Shared(w::SharedPixels { buffer: *buffer, offset: *offset, stride: *stride }),
            Source::Gpu { buffer, x, y } => S::Gpu(w::GpuPixels { buffer: *buffer, x: *x, y: *y }),
        };
        w::Region { x: self.x, y: self.y, width: self.width, height: self.height, source: Some(source) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_titles_and_type_lists_have_limits() {
        use records::{MAX_CLIPBOARD_TYPES, MAX_NAME, MAX_TITLE};
        let decodes = |m: AppMessage| AppMessage::decode(Bytes::from(m.encode())).is_ok();
        let hello = |n| AppMessage::Hello { version: crate::VERSION, app_id: "a".repeat(n) };
        assert!(decodes(hello(MAX_NAME)) && !decodes(hello(MAX_NAME + 1)));
        let title = |n| AppMessage::SetTitle { window: 1, title: "t".repeat(n) };
        assert!(decodes(title(MAX_TITLE)) && !decodes(title(MAX_TITLE + 1)));
        let offer =
            |n| AppMessage::ClipboardOffer { selection: Selection::Clipboard, types: vec!["text/plain".into(); n], sensitive: false };
        assert!(decodes(offer(MAX_CLIPBOARD_TYPES)) && !decodes(offer(MAX_CLIPBOARD_TYPES + 1)));
        let read = |n| AppMessage::ClipboardRead { request: 1, selection: Selection::Clipboard, mime: "m".repeat(n) };
        assert!(decodes(read(MAX_NAME)) && !decodes(read(MAX_NAME + 1)));
    }

    #[test]
    fn every_message_round_trips() {
        let msgs = [
            AppMessage::Hello { version: crate::VERSION, app_id: "a".into() },
            AppMessage::RingBell { window: 2 },
            AppMessage::RingBell { window: 0 },
            AppMessage::SetWindowIcon {
                window: 2,
                icon: common::Icon { images: vec![common::IconImage { width: 2, height: 1, pixels: vec![9; 8].into() }] },
            },
            AppMessage::SetWindowIcon { window: 2, icon: common::Icon::default() },
            AppMessage::SetActions { actions: vec![common::AppAction { id: "new-window".into(), label: "New Window".into() }] },
            AppMessage::SetActions { actions: Vec::new() },
            AppMessage::AddBuffer { buffer: 3, gpu: None },
            AppMessage::AddBuffer {
                buffer: 4,
                gpu: Some(GpuBuffer {
                    width: 64,
                    height: 32,
                    format: PixelFormat::Bgrx8888,
                    layout: 0x0200_0000_0000_0001,
                    planes: vec![GpuPlane { offset: 0, stride: 256 }, GpuPlane { offset: 8192, stride: 64 }],
                }),
            },
            AppMessage::RemoveBuffer { buffer: 3 },
            AppMessage::Commit(Commit {
                whole: None,
                window: 1,
                width: 4,
                height: 2,
                scale: 1.5,
                format: PixelFormat::Bgrx8888,
                regions: vec![
                    Region { x: 0, y: 0, width: 1, height: 1, source: Source::Inline(Bytes::from_static(&[1, 2, 3, 4])) },
                    Region { x: 1, y: 0, width: 3, height: 2, source: Source::Shared { buffer: 3, offset: 4096, stride: 16 } },
                    Region { x: 0, y: 1, width: 1, height: 1, source: Source::Gpu { buffer: 4, x: 10, y: 20 } },
                ],
                input_serial: 9,
                pts_us: 1_000_000,
            }),
            AppMessage::AudioOpen(AudioOpen { stream: 1, window: 1, rate: 48000, channels: 2, name: "Music".into() }),
            AppMessage::AudioData { stream: 1, pts_us: 5, samples: Bytes::from_static(&[0; 8]) },
            AppMessage::AudioClose { stream: 1 },
            AppMessage::MicrophoneOpen { stream: 2 },
            AppMessage::MicrophoneClose { stream: 2 },
            AppMessage::DecideCapability {
                app_id: "org.example.App".into(),
                capability: Capability::Microphone,
                granted: true,
                scope: common::GrantScope { apps: vec!["org.mozilla.firefox".into()], for_seconds: 3600 },
            },
            AppMessage::RegisterShortcut { id: 1, code: "KeyK".into(), modifiers: 6, description: "Push to talk".into() },
            AppMessage::UnregisterShortcut { id: 1 },
            AppMessage::CaptureOpen { stream: 1, desktop: true },
            AppMessage::CaptureClose { stream: 1 },
            AppMessage::CapturePicked { request: 2, window: 9, desktop: false },
            AppMessage::CapturePicked { request: 3, window: 0, desktop: true },
            AppMessage::A11yWatch { on: true },
            AppMessage::Notify { id: 1, summary: "Build done".into(), body: "42 tests passed".into(), urgency: 1 },
            AppMessage::CloseNotification { id: 1 },
            AppMessage::SetWindowStatus {
                window: 1,
                record: common::StatusRecord {
                    id: "tests/unit".into(),
                    state: common::WorkState::Blocked as i32,
                    kind: common::BlockedKind::Permission as i32,
                    progress: Some(40),
                    app: "claude".into(),
                    title: "Tests".into(),
                    message: "Allow running the tests?".into(),
                },
            },
            AppMessage::A11yActOn { window: 9, action: A11yAction::Click { node: 3 } },
            AppMessage::HostControl(crate::vp::ControlRequest {
                id: 3,
                command: Some(crate::vp::control_request::Command::ListWindows(crate::vp::ListWindows {})),
            }),
        ];
        for m in msgs {
            assert_eq!(AppMessage::decode(Bytes::from(m.encode())).unwrap(), m);
        }
        let welcome = HostMessage::Welcome {
            version: crate::VERSION,
            gpu_formats: vec![GpuFormat { format: PixelFormat::Bgrx8888, layouts: vec![0, 0x0200_0000_0000_0001] }],
        };
        let data = HostMessage::MicrophoneData { stream: 2, pts_us: 9, samples: Bytes::from_static(&[0; 8]) };
        let ended = HostMessage::MicrophoneEnded { stream: 2, reason: "not granted".into() };
        let pending = HostMessage::CapabilitiesPending(vec![PendingCapability {
            app_id: "org.example.App".into(),
            capability: Capability::Microphone,
            reason: "calls".into(),
            scope: common::GrantScope { apps: vec![], for_seconds: 60 },
            program: "/usr/bin/call".into(),
            allowed_for: "/usr/bin/old-call".into(),
        }]);
        let shortcut = HostMessage::ShortcutActivated { id: 1 };
        let refused = HostMessage::ShortcutRefused { id: 1, reason: "taken".into() };
        let pick = HostMessage::CapturePick {
            request: 2,
            app_id: "org.example.Call".into(),
            windows: vec![CaptureCandidate { window: 9, title: "Notes".into(), app_id: "org.example.Notes".into() }],
            desktop: true,
        };
        let started = HostMessage::CaptureStarted { stream: 1, title: "Notes".into() };
        let frame = HostMessage::CaptureFrame { stream: 1, width: 1, height: 1, pixels: Bytes::from_static(&[1, 2, 3, 0]) };
        let over = HostMessage::CaptureEnded { stream: 1, reason: "closed".into(), desktop: false };
        let reply =
            HostMessage::HostControlReply(crate::vp::ControlReply { id: 3, result: Some(crate::vp::control_reply::Result::Ok(true)) });
        let tree = HostMessage::A11yTreeOf {
            window: 9,
            app_id: "org.example.Notes".into(),
            update: A11yUpdate { reset: true, ..Default::default() },
        };
        let unwatched = HostMessage::A11yWatchEnded { reason: "revoked".into() };
        let closed = HostMessage::NotificationClosed { id: 1, activated: true, reason: String::new() };
        for m in [pick, started, frame, over, reply, tree, unwatched, closed] {
            assert_eq!(HostMessage::decode(Bytes::from(m.encode())).unwrap(), m);
        }
        for m in [
            HostMessage::CommitCopied { window: 1 },
            HostMessage::FrameDone { window: 1 },
            welcome,
            data,
            ended,
            pending,
            shortcut,
            refused,
        ] {
            assert_eq!(HostMessage::decode(Bytes::from(m.encode())).unwrap(), m);
        }
    }

    #[test]
    fn gpu_buffers_and_formats_have_limits() {
        let add = |width, planes: usize| {
            let gpu = crate::wire::common::v0::GpuBuffer {
                width,
                height: 8,
                format: 1,
                planes: vec![crate::wire::common::v0::GpuPlane::default(); planes],
                ..Default::default()
            };
            let m = w::AppMessage { msg: Some(w::app_message::Msg::AddBuffer(w::AddBuffer { buffer: 1, gpu: Some(gpu) })) };
            AppMessage::decode(m.encode_to_vec().into())
        };
        assert!(add(8, 1).is_ok());
        assert!(matches!(add(0, 1), Err(DecodeError::Invalid("GPU buffer size"))));
        assert!(matches!(add(8, 0), Err(DecodeError::Invalid("GPU buffer planes"))));
        assert!(matches!(add(8, MAX_GPU_PLANES + 1), Err(DecodeError::Invalid("GPU buffer planes"))));
        let welcome = |formats: Vec<crate::wire::common::v0::GpuFormat>| {
            let m = w::HostMessage { msg: Some(w::host_message::Msg::Welcome(w::Welcome { version: 1, gpu_formats: formats })) };
            HostMessage::decode(m.encode_to_vec().into())
        };
        let format = |format, layouts: usize| crate::wire::common::v0::GpuFormat { format, layouts: vec![0; layouts] };
        assert!(welcome(vec![format(1, MAX_GPU_LAYOUTS), format(2, 1)]).is_ok());
        assert!(matches!(welcome(vec![format(1, MAX_GPU_LAYOUTS + 1)]), Err(DecodeError::Invalid("GPU layouts"))));
        assert!(matches!(welcome(vec![format(1, 1), format(1, 1)]), Err(DecodeError::Invalid("a GPU format offered twice"))));
        assert!(matches!(welcome(vec![format(1, 1), format(2, 1), format(1, 1)]), Err(DecodeError::Invalid("GPU formats"))));
    }

    #[test]
    fn audio_streams_use_opus_rates_and_one_or_two_channels() {
        let open = |rate, channels| {
            let m = w::AppMessage {
                msg: Some(w::app_message::Msg::AudioOpen(w::AudioOpen { stream: 1, rate, channels, ..Default::default() })),
            };
            AppMessage::decode(m.encode_to_vec().into())
        };
        assert!(open(48000, 2).is_ok());
        assert!(matches!(open(44100, 2), Err(DecodeError::Invalid("audio rate"))));
        assert!(matches!(open(48000, 6), Err(DecodeError::Invalid("audio channels"))));
    }

    #[test]
    fn a_region_needs_pixels() {
        let commit = w::AppMessage {
            msg: Some(w::app_message::Msg::Commit(w::Commit {
                scale: 1.0,
                format: 1,
                regions: vec![w::Region { width: 1, height: 1, ..Default::default() }],
                ..Default::default()
            })),
        };
        assert!(matches!(AppMessage::decode(commit.encode_to_vec().into()), Err(DecodeError::Missing("region pixels"))));
    }

    /// Draft 38: a whole-buffer commit's regions are damage; each region's
    /// pixels are found in the buffer, and none is all of it.
    #[test]
    fn a_whole_buffer_commits_damage_finds_its_pixels_in_the_buffer() {
        let decode = |whole: w::whole_buffer::Source, regions: Vec<w::Region>| {
            let commit = w::Commit {
                width: 8,
                height: 4,
                scale: 1.0,
                format: 1,
                regions,
                whole: Some(w::WholeBuffer { source: Some(whole) }),
                ..Default::default()
            };
            match AppMessage::decode(w::AppMessage { msg: Some(w::app_message::Msg::Commit(commit)) }.encode_to_vec().into()) {
                Ok(AppMessage::Commit(c)) => Ok(c),
                Ok(other) => panic!("{other:?}"),
                Err(e) => Err(e),
            }
        };
        let shared = w::whole_buffer::Source::Shared(w::SharedPixels { buffer: 3, offset: 100, stride: 64 });
        let damage = w::Region { x: 2, y: 1, width: 3, height: 2, source: None };
        let c = decode(shared, vec![damage.clone()]).unwrap();
        assert_eq!(c.whole, Some(Source::Shared { buffer: 3, offset: 100, stride: 64 }));
        // Row 1 at 100 + 64, pixel 2 at 4 bytes a pixel.
        assert_eq!(c.regions, [Region { x: 2, y: 1, width: 3, height: 2, source: Source::Shared { buffer: 3, offset: 172, stride: 64 } }]);
        // No damage: the whole picture.
        let c = decode(shared, vec![]).unwrap();
        assert_eq!(c.regions, [Region { x: 0, y: 0, width: 8, height: 4, source: Source::Shared { buffer: 3, offset: 100, stride: 64 } }]);
        let gpu = w::whole_buffer::Source::Gpu(w::GpuPixels { buffer: 5, x: 10, y: 20 });
        let c = decode(gpu, vec![damage.clone()]).unwrap();
        assert_eq!(c.regions[0].source, Source::Gpu { buffer: 5, x: 12, y: 21 });
        // Pixels in a whole-buffer commit's region, or an offset past u64, are refused.
        let with_pixels = w::Region { source: Some(w::region::Source::Pixels(Bytes::from_static(&[0; 24]))), ..damage.clone() };
        assert!(matches!(decode(shared, vec![with_pixels]), Err(DecodeError::Invalid(_))));
        let far = w::whole_buffer::Source::Shared(w::SharedPixels { buffer: 3, offset: u64::MAX - 8, stride: 64 });
        assert!(matches!(decode(far, vec![damage]), Err(DecodeError::Invalid(_))));
        // And they go back as they came.
        let c = decode(w::whole_buffer::Source::Gpu(w::GpuPixels { buffer: 5, x: 0, y: 0 }), vec![]).unwrap();
        let again = AppMessage::decode(AppMessage::Commit(c.clone()).encode().into()).unwrap();
        assert_eq!(again, AppMessage::Commit(c));
    }
}
