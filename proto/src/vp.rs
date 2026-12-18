//! The viewer protocol: viewer <-> host (`schema/vp.proto`).

use bytes::Bytes;
use prost::Message as _;

use crate::{
    DecodeError, Message,
    common::{
        self, A11yAction, A11yUpdate, AccessibilitySettings, ConstraintKind, InputEvent, KeyboardLayout, Menu, PixelFormat, Positioner,
        Rect, ScrollArea, Selection, TextField, Theme, WindowRole,
    },
    records, required,
    wire::vp::v0 as w,
};

// GPU buffers passed to viewers (draft 38) are described as apps share them.
pub use crate::common::{GpuBuffer, GpuFormat, GpuPlane};

/// The host's id for a window, the same for every viewer.
pub type WindowId = u64;

/// The scales a viewer may give windows (draft 35): a quarter to eight
/// buffer pixels per logical pixel covers every desktop's. Beyond them the
/// message is nonsense and the host closes the viewer, as for a size out of
/// range.
pub const SCALES: std::ops::RangeInclusive<f64> = 0.25..=8.0;

/// Viewer -> host.
#[derive(Clone, Debug, PartialEq)]
pub enum ViewerMessage {
    Hello {
        version: u32,
        name: String,
        /// Its tile cache, if it keeps one (VP draft 8).
        tiles: Option<TileCacheOffer>,
        /// A control client: control requests only (draft 12).
        control: bool,
        /// What an unpaired device brings to be paired: the local proof or a
        /// pairing code (draft 14; empty: none).
        proof: Vec<u8>,
        code: String,
        /// Another person: input as a seat of its own (draft 29).
        own_seat: bool,
        /// Pictures as shared memory where the transport carries it (draft 32).
        shared_pictures: bool,
        /// Apps' own buffers passed through where the transport carries them
        /// (draft 38; None: none).
        passed_buffers: Option<PassedBuffers>,
        /// It decodes lossy frames (H.264, draft 40): without it, the host
        /// sends its windows losslessly whatever the path.
        lossy_frames: bool,
        /// A non-visual viewer (draft 42): trees, input and audio, no
        /// pictures; apps' commits are taken for it at a display's pace.
        non_visual: bool,
    },
    Input(Input),
    FrameAck {
        window: WindowId,
        seq: u64,
    },
    ResizeWindow {
        window: WindowId,
        width: u32,
        height: u32,
        /// The states the viewer has the window in (draft 34).
        states: common::WindowStates,
        /// Its buffer pixels per logical pixel where the window is shown
        /// (draft 35): finite and positive (0 on the wire reads as 1), and
        /// within [`SCALES`] or the host closes the viewer.
        scale: f64,
    },
    CloseWindow {
        window: WindowId,
    },
    /// The viewer's assistive technology asked a node to act.
    A11yAction {
        window: WindowId,
        action: A11yAction,
    },
    /// The viewer's own screen reader started or stopped: trees flow only while it runs.
    ScreenReader {
        active: bool,
    },
    /// Play audio even when not the driving viewer (decision 20).
    AudioPreference {
        always: bool,
    },
    /// The user chose an item of a menu the host showed (0: dismissed).
    MenuChoice {
        window: WindowId,
        menu: u32,
        item: u32,
    },
    /// The user chose an item of the window's menu bar (draft 44).
    MenuBarChoice {
        window: WindowId,
        item: u32,
    },
    /// The person invoked one of an app's actions (draft 49).
    InvokeAction {
        app_id: String,
        action: String,
    },
    /// A leading part of a `ClipboardData` answer (draft 46), at most
    /// [`records::CLIPBOARD_PART`] bytes.
    ClipboardPart {
        request: u32,
        data: Bytes,
    },
    /// The answer to a `FileRead` (draft 47): at most
    /// [`records::CLIPBOARD_PART`] bytes; None: the device couldn't.
    FileData {
        read: u32,
        data: Option<Bytes>,
    },
    /// Bytes of a file the session offered (draft 48), as the host's
    /// [`HostMessage::FileRead`].
    FileRead {
        read: u32,
        transfer: u32,
        entry: u32,
        offset: u64,
        length: u32,
    },
    /// `rules`: which it was placed by (draft 41; 0: not said).
    PopupPlaced {
        window: WindowId,
        geometry: Rect,
        rules: u32,
    },
    ConstraintChanged {
        window: WindowId,
        active: bool,
    },
    KeyboardLayout(KeyboardLayout),
    ClipboardOffer {
        selection: Selection,
        types: Vec<String>,
    },
    ClipboardData {
        request: u32,
        data: Option<Bytes>,
    },
    ClipboardRead {
        request: u32,
        selection: Selection,
        mime: String,
    },
    SetTheme(Box<Theme>),
    SetAccessibilitySettings(AccessibilitySettings),
    /// The layout authority's new layout.
    SetLayout(LayoutRecord),
    ClaimLayout,
    /// Whether it can show the window now (0: every window; draft 13).
    WindowShown {
        window: WindowId,
        shown: bool,
    },
    /// The device's own light or dark preference (draft 16).
    DeviceAppearance {
        dark: bool,
    },
    /// 10 ms of this viewer's microphone (draft 17; sent as a datagram).
    Microphone(MicrophonePacket),
    /// The user clicked or dismissed a notification (draft 23).
    NotificationAnswered {
        notification: u64,
        activated: bool,
    },
    /// A drag on the device is over a session window (draft 33); a drag
    /// from elsewhere on the device brings its types and actions.
    DragOver {
        window: WindowId,
        x: f64,
        y: f64,
        types: Vec<String>,
        actions: u32,
    },
    DragLeave {
        window: WindowId,
    },
    Drop {
        window: WindowId,
        x: f64,
        y: f64,
        action: u32,
    },
    /// The session's drag ended outside its windows (0: cancelled).
    DragDone {
        action: u32,
    },
    Control(ControlRequest),
    /// Per-character geometry wanted for these text runs (the geometry tier).
    A11yGeometry {
        window: WindowId,
        nodes: Vec<u64>,
    },
}

/// Numbered by the viewer from 1; the host applies each once, in order.
#[derive(Clone, Debug, PartialEq)]
pub struct Input {
    pub seq: u64,
    pub window: WindowId,
    pub event: InputEvent,
}

/// Host -> viewer.
#[derive(Clone, Debug, PartialEq)]
pub enum HostMessage {
    Welcome {
        version: u32,
    },
    WindowAdded(AddedWindow),
    WindowRemoved {
        window: WindowId,
    },
    WindowTitle {
        window: WindowId,
        title: String,
    },
    Frame(Frame),
    /// A change to a window's accessibility tree (draft), on the control stream.
    A11yUpdate {
        window: WindowId,
        update: A11yUpdate,
        input_seq: u64,
        /// Counts the window's updates from 1 (see [`A11yFocusChanged`]).
        seq: u64,
    },
    /// An audio stream exists (every viewer hears of every stream).
    AudioStart(AudioStart),
    AudioEnd {
        stream: AudioStreamId,
    },
    /// Whether this viewer now plays audio (it drives, or asked to always).
    AudioRouting {
        listening: bool,
    },
    WindowMenuBar {
        window: WindowId,
        menu: Menu,
    },
    /// The window's icon (no pictures: none; draft 45).
    WindowIcon {
        window: WindowId,
        icon: common::Icon,
    },
    /// The actions of the apps named `app_id` (none: they have none;
    /// draft 49).
    AppActions {
        app_id: String,
        actions: Vec<common::AppAction>,
    },
    /// Bytes of a file the device offered (draft 47): `length` (at most
    /// [`records::CLIPBOARD_PART`]) from `offset` of `transfer`'s `entry`.
    FileRead {
        read: u32,
        transfer: u32,
        entry: u32,
        offset: u64,
        length: u32,
    },
    /// The answer to the viewer's `FileRead` (draft 48), as the viewer's
    /// [`ViewerMessage::FileData`].
    FileData {
        read: u32,
        data: Option<Bytes>,
    },
    ShowMenu {
        window: WindowId,
        menu: u32,
        items: Menu,
        anchor: Rect,
        input_seq: u64,
    },
    TextField {
        window: WindowId,
        field: TextField,
        input_seq: u64,
    },
    ScrollAreas {
        window: WindowId,
        areas: Vec<ScrollArea>,
    },
    PointerConstraint {
        window: WindowId,
        kind: ConstraintKind,
        region: Option<Rect>,
    },
    WarpPointer {
        window: WindowId,
        x: f64,
        y: f64,
    },
    ShortcutsInhibited {
        window: WindowId,
        inhibit: bool,
    },
    Theme(Box<Theme>),
    AccessibilitySettings(AccessibilitySettings),
    ClipboardOffered {
        selection: Selection,
        types: Vec<String>,
    },
    ClipboardRequest {
        request: u32,
        selection: Selection,
        mime: String,
    },
    ClipboardContents {
        request: u32,
        data: Option<Bytes>,
    },
    FocusWindow {
        window: WindowId,
    },
    DemandsAttention {
        window: WindowId,
    },
    Layout {
        record: LayoutRecord,
        authority: bool,
    },
    ControlReply(ControlReply),
    /// An app's announcement, for viewers whose screen reader runs.
    A11yAnnouncement {
        window: WindowId,
        text: String,
        assertive: bool,
        /// From a host-made window.
        system: bool,
    },
    WindowAppId {
        window: WindowId,
        app_id: String,
    },
    /// The pointer's look over the window.
    WindowCursor {
        window: WindowId,
        cursor: common::Cursor,
    },
    /// A popup's new placement rules, numbered `rules` (draft 41).
    WindowPositioner {
        window: WindowId,
        positioner: Positioner,
        rules: u32,
    },
    /// Capture the microphone, for these apps (draft 17), or stop.
    MicrophoneWanted {
        on: bool,
        apps: Vec<String>,
    },
    /// Apps acting on other apps' windows now (draft 25): show it plainly.
    AppsInControl {
        apps: Vec<String>,
    },
    /// Show a notification for an app (draft 23).
    Notification {
        notification: u64,
        app_id: String,
        summary: String,
        body: String,
        urgency: u32,
    },
    NotificationWithdrawn {
        notification: u64,
    },
    /// A window's program status record was set or cleared (draft 24).
    WindowStatus {
        window: u64,
        record: common::StatusRecord,
    },
    /// This viewer's shared slot for a window: its memory (at least `size`
    /// bytes) comes beside the message (draft 32).
    SharedSlot {
        window: WindowId,
        slot: u32,
        size: u64,
    },
    /// A session app started a drag in this window: run it on the device
    /// (draft 33).
    DragStarted {
        window: WindowId,
        types: Vec<String>,
        actions: u32,
        icon: Option<common::CursorImage>,
    },
    /// What the app under the drag said; with `finished`, the outcome of
    /// the device's drop into the session.
    DragStatus {
        window: WindowId,
        accepted: bool,
        action: u32,
        finished: bool,
    },
    /// The window's app asks to enter (`on`) or leave a state (draft 34).
    WindowStateRequested {
        window: WindowId,
        state: common::WindowState,
        on: bool,
    },
    /// An app rang the system bell, for a window (0: none; draft 36).
    Bell {
        window: WindowId,
    },
    /// The packets the host has lost sending on this connection so far
    /// (draft 43): sent by the transport when they rise, for viewers whose
    /// own transport doesn't say what it loses (browsers).
    PathLoss {
        lost_packets: u64,
    },
    /// An app's buffer passed to this viewer as the window's slot `slot`,
    /// its handle beside the message (draft 38).
    PassedBuffer {
        window: WindowId,
        slot: u32,
        kind: PassedKind,
    },
    /// The window's passed buffer `slot` is gone: its handle may go.
    PassedBufferGone {
        window: WindowId,
        slot: u32,
    },
}

/// The apps' buffers a viewer can take (draft 38).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PassedBuffers {
    /// Shared memory.
    pub memory: bool,
    /// GPU buffers it imports: per format (each once), the layouts.
    pub gpu: Vec<common::GpuFormat>,
}

impl PassedBuffers {
    /// Whether it imports GPU buffers of `format` in `layout`.
    pub fn imports(&self, format: PixelFormat, layout: u64) -> bool {
        self.gpu.iter().any(|f| f.format == format && f.layouts.contains(&layout))
    }
}

impl PassedBuffers {
    /// Each format once, each with at most MAX_GPU_LAYOUTS layouts.
    fn from_wire(p: w::PassedBuffers) -> Result<Self, DecodeError> {
        let gpu: Vec<common::GpuFormat> = p.gpu.into_iter().map(common::GpuFormat::from_wire).collect::<Result<_, _>>()?;
        if gpu.iter().enumerate().any(|(i, f)| gpu[..i].iter().any(|g| g.format == f.format)) {
            return Err(DecodeError::Invalid("passed GPU formats"));
        }
        Ok(PassedBuffers { memory: p.memory, gpu })
    }
}

/// What a passed buffer is (draft 38).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PassedKind {
    /// Shared memory, one handle; each frame says where the picture is in it.
    Memory,
    /// GPU memory, one handle per plane, shown as it is.
    Gpu(common::GpuBuffer),
}

/// Where a passed frame's picture is in its buffer (draft 38).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PassedAt {
    /// In memory: rows `stride` bytes apart from `offset` bytes in.
    Memory { offset: u64, stride: u32 },
    /// In a GPU buffer: its top-left pixel at (`x`, `y`) in the image.
    Gpu { x: u32, y: u32 },
}

/// Passed buffers a viewer has per window (draft 38).
pub const PASSED_SLOTS: u32 = 4;

/// Shared slots a viewer has per window (draft 32).
pub const SHARED_SLOTS: u32 = 3;

/// The most a shared slot holds: the largest picture at 8 bytes a pixel.
pub const MAX_SHARED_SIZE: u64 = crate::MAX_DIMENSION as u64 * crate::MAX_DIMENSION as u64 * 8;

/// 10 ms of a viewer's microphone: Opus, 48 kHz mono (draft 17).
#[derive(Clone, Debug, PartialEq)]
pub struct MicrophonePacket {
    pub seq: u64,
    pub data: Bytes,
}

/// Apps named in one AppsInControl, at most.
pub const MAX_IN_CONTROL: usize = 64;

/// Apps named in one MicrophoneWanted, at most.
pub const MAX_MICROPHONE_APPS: usize = 64;

/// A window announced to a viewer (see `schema/vp.proto`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AddedWindow {
    pub window: WindowId,
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub role: WindowRole,
    /// The window it belongs to (0: none).
    pub parent: WindowId,
    pub offset: Option<(f64, f64)>,
    pub positioner: Option<Positioner>,
    /// Which of its rules `positioner` is (draft 41).
    pub rules: u32,
    pub grab: bool,
    /// Made by the host itself: present it distinctly ("System: ...").
    pub system: bool,
    /// For window rules: the app's, or the window's own.
    pub app_id: String,
}

// The layout record and the control channel are plain data: the generated
// types (checked on decode).
pub use w::LayoutRecord;
pub use w::{
    AppCapability, ControlReply, ControlRequest, DeviceInfo, DeviceList, FloatingWindow, GetStats, GetTheme, HostStats, LayoutNode,
    ListDevices, ListPermissions, ListWindows, MintActivationToken, MoveWindow, PairDevice, PairingCode, PendingCapability, PermissionList,
    PickColor, ResizeWindowCommand, Screenshot, ScriptedInput, SetPermission, Split, WindowCommand, WindowInfo, WindowList, Workspace,
    control_reply, control_request, layout_node,
};

fn selection(v: i32) -> Result<Selection, DecodeError> {
    Selection::try_from(v).map_err(|_| DecodeError::Invalid("selection"))
}

fn rect(r: Option<Rect>, what: &'static str) -> Result<Rect, DecodeError> {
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

/// The host's id for an audio stream.
pub type AudioStreamId = u64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioStart {
    pub stream: AudioStreamId,
    /// The window it belongs to, or 0.
    pub window: WindowId,
    /// The app's rate and channels (Opus decodes at any rate; the viewer picks).
    pub rate: u32,
    pub channels: u32,
    pub codec: AudioCodec,
    pub name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioCodec {
    /// 10 ms packets.
    Opus,
}

/// Viewer -> host as an unreliable datagram: input, also sent on the control
/// stream (the host applies each event once).
#[derive(Clone, Debug, PartialEq)]
pub enum ViewerDatagram {
    Input(Input),
    /// The microphone, while the host asks for it (draft 17).
    Microphone(MicrophonePacket),
}

impl Message for ViewerDatagram {
    const MAX_LEN: usize = 64 << 10;

    fn decode(buf: Bytes) -> Result<Self, DecodeError> {
        use w::viewer_datagram::Datagram;
        Ok(match required(w::ViewerDatagram::decode(buf)?.datagram, "datagram")? {
            Datagram::Input(i) => {
                if i.seq == 0 {
                    return Err(DecodeError::Invalid("input seq 0"));
                }
                ViewerDatagram::Input(Input { seq: i.seq, window: i.window, event: InputEvent::from_wire(i.event)? })
            }
            Datagram::Microphone(m) => ViewerDatagram::Microphone(MicrophonePacket { seq: m.seq, data: m.data }),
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

impl ViewerDatagram {
    fn wire(&self) -> w::ViewerDatagram {
        use w::viewer_datagram::Datagram;
        let datagram = match self {
            ViewerDatagram::Input(i) => Datagram::Input(w::Input { seq: i.seq, window: i.window, event: Some(i.event.to_wire()) }),
            ViewerDatagram::Microphone(m) => Datagram::Microphone(w::MicrophonePacket { seq: m.seq, data: m.data.clone() }),
        };
        w::ViewerDatagram { datagram: Some(datagram) }
    }
}

/// Host -> viewer as an unreliable datagram: a late audio packet is worse
/// than a lost one, which the decoder conceals.
#[derive(Clone, Debug, PartialEq)]
pub enum HostDatagram {
    Audio(AudioPacket),
    Symbol(FrameSymbol),
    /// Focus moved, as in the window's tree update `seq` (see `schema/vp.proto`).
    A11yFocus(A11yFocusChanged),
}

/// Focus moved in a window's tree: sent as datagrams, several times, beside
/// the stream update that carries it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct A11yFocusChanged {
    pub window: WindowId,
    pub node: u64,
    pub seq: u64,
}

impl HostDatagram {
    /// Whether late copies help (the transport sends it more than once).
    pub fn repeated(&self) -> bool {
        matches!(self, HostDatagram::A11yFocus(_))
    }
}

/// One symbol of a frame sent as datagrams (see `schema/vp.proto`).
#[derive(Clone, Debug, PartialEq)]
pub struct FrameSymbol {
    pub window: WindowId,
    pub seq: u64,
    pub len: u32,
    pub k: u16,
    pub r: u16,
    pub index: u16,
    pub prev_r: Option<u16>,
    pub data: Bytes,
}

/// How frames arrived, viewer -> host on the feedback stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportFeedback {
    Received { window: WindowId, seq: u64 },
    Delivered { window: WindowId, seq: u64, datagrams: u32, bytes: u32, span_us: u32 },
    Nack { window: WindowId, seq: u64 },
}

impl Message for TransportFeedback {
    const MAX_LEN: usize = 1 << 10;

    fn decode(buf: Bytes) -> Result<Self, DecodeError> {
        use w::transport_feedback::Feedback;
        Ok(match required(w::TransportFeedback::decode(buf)?.feedback, "feedback")? {
            Feedback::Received(f) => TransportFeedback::Received { window: f.window, seq: f.seq },
            Feedback::Delivered(d) => {
                TransportFeedback::Delivered { window: d.window, seq: d.seq, datagrams: d.datagrams, bytes: d.bytes, span_us: d.span_us }
            }
            Feedback::Nack(f) => TransportFeedback::Nack { window: f.window, seq: f.seq },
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

impl TransportFeedback {
    fn wire(&self) -> w::TransportFeedback {
        use w::transport_feedback::Feedback;
        let feedback = match *self {
            TransportFeedback::Received { window, seq } => Feedback::Received(w::FrameRef { window, seq }),
            TransportFeedback::Delivered { window, seq, datagrams, bytes, span_us } => {
                Feedback::Delivered(w::FrameDelivered { window, seq, datagrams, bytes, span_us })
            }
            TransportFeedback::Nack { window, seq } => Feedback::Nack(w::FrameRef { window, seq }),
        };
        w::TransportFeedback { feedback: Some(feedback) }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AudioPacket {
    pub stream: AudioStreamId,
    /// From 1, consecutive (gaps are losses or packets no one listened to).
    pub seq: u64,
    /// When its first sample is heard, on the host's monotonic clock (µs).
    pub pts_us: u64,
    pub data: Bytes,
}

/// A window's picture, whole or as a change to the previous frame.
#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    pub window: WindowId,
    /// From 1 per window per viewer connection; decoded in order.
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub format: PixelFormat,
    /// The last of this viewer's inputs the app had applied (0: none).
    pub input_seq: u64,
    /// When it's meant to be seen, on the clock audio packets use (0: on arrival).
    pub pts_us: u64,
    pub update: Update,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Update {
    Keyframe {
        compression: Compression,
        pixels: Bytes,
    },
    Delta(Delta),
    /// An H.264 access unit (lossy mode; see `schema/vp.proto`).
    Lossy {
        key: bool,
        ring: Ring,
        data: Bytes,
    },
    /// A band of a lossless refresh: `delta` applies to the last lossless
    /// picture, whose rows `first..=last` are then shown.
    Refresh {
        first: u32,
        last: u32,
        delta: Delta,
    },
    /// The whole picture is in the viewer's shared slot `slot` for the
    /// window; only `rows` differ from the previous frame (draft 32).
    Shared {
        slot: u32,
        rows: Vec<RowRun>,
    },
    /// The picture is in the viewer's passed buffer `slot` for the window,
    /// `at` there; only `rows` differ from the previous frame (draft 38).
    Passed {
        slot: u32,
        at: PassedAt,
        rows: Vec<RowRun>,
    },
}

/// Where a lossy picture's rows sit: rows `first..first + len` form a ring
/// rotated by `offset`; the rest are in place.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ring {
    pub first: u32,
    pub len: u32,
    pub offset: u32,
}

/// Zones of rows moved from the previous frame, then changed rows XORed in
/// (see `schema/vp.proto`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Delta {
    pub zones: Vec<Zone>,
    pub rows: Vec<RowRun>,
    pub compression: Compression,
    pub data: Bytes,
    /// Cached tiles put in place, then tiles of the result to keep.
    pub tiles: Vec<TileRef>,
    pub store: Vec<TileRef>,
    /// Against an all-zero picture (no reference).
    pub blank: bool,
}

/// A viewer's tile cache, offered in its Hello: its slots, and (slot, hash)
/// for what it holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TileCacheOffer {
    pub slots: u32,
    pub held: Vec<(u32, u64)>,
}

/// Tile column `x`, row `y`, and a cache slot (see `schema/vp.proto`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TileRef {
    pub x: u32,
    pub y: u32,
    pub slot: u32,
}

/// The most tiles one frame refers to or keeps.
pub const MAX_FRAME_TILES: usize = 1 << 16;

/// Rows `first..=last` take their reference from the previous frame `shift`
/// rows further down (up if negative), or zeros where that falls outside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Zone {
    pub first: u32,
    pub last: u32,
    pub shift: i32,
}

/// Rows `first..=last`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowRun {
    pub first: u32,
    pub last: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Compression {
    #[default]
    None,
    Zstd,
}

impl Compression {
    fn to_wire(self) -> i32 {
        match self {
            Compression::None => w::Compression::None as i32,
            Compression::Zstd => w::Compression::Zstd as i32,
        }
    }

    fn from_wire(v: i32) -> Result<Self, DecodeError> {
        match w::Compression::try_from(v) {
            Ok(w::Compression::None) => Ok(Compression::None),
            Ok(w::Compression::Zstd) => Ok(Compression::Zstd),
            _ => Err(DecodeError::Invalid("compression")),
        }
    }
}

impl Message for ViewerMessage {
    const MAX_LEN: usize = 1 << 20;

    fn decode(buf: Bytes) -> Result<Self, DecodeError> {
        use w::viewer_message::Msg;
        Ok(match required(w::ViewerMessage::decode(buf)?.msg, "viewer message")? {
            Msg::Hello(h) => {
                let tiles = h
                    .tile_cache
                    .map(|t| {
                        if t.held.len() > t.slots.min(1 << 16) as usize || t.held.iter().any(|h| h.slot >= t.slots) {
                            return Err(DecodeError::Invalid("tile cache"));
                        }
                        Ok(TileCacheOffer { slots: t.slots, held: t.held.into_iter().map(|h| (h.slot, h.hash)).collect() })
                    })
                    .transpose()?;
                if h.local_proof.len() > 64 || h.pairing_code.len() > 64 {
                    return Err(DecodeError::Invalid("credentials"));
                }
                ViewerMessage::Hello {
                    version: h.version,
                    name: records::name(h.name, "viewer name")?,
                    tiles,
                    control: h.control_only,
                    proof: h.local_proof.to_vec(),
                    code: h.pairing_code,
                    own_seat: h.own_seat,
                    shared_pictures: h.shared_pictures,
                    passed_buffers: h.passed_buffers.map(PassedBuffers::from_wire).transpose()?,
                    lossy_frames: h.lossy_frames,
                    non_visual: h.non_visual,
                }
            }
            Msg::Input(i) => {
                if i.seq == 0 {
                    return Err(DecodeError::Invalid("input seq 0"));
                }
                ViewerMessage::Input(Input { seq: i.seq, window: i.window, event: InputEvent::from_wire(i.event)? })
            }
            Msg::FrameAck(a) => ViewerMessage::FrameAck { window: a.window, seq: a.seq },
            Msg::ResizeWindow(r) => ViewerMessage::ResizeWindow {
                window: r.window,
                width: r.width,
                height: r.height,
                states: common::WindowStates { fullscreen: r.fullscreen, maximized: r.maximized },
                scale: if r.scale == 0.0 { 1.0 } else { common::scale(r.scale)? },
            },
            Msg::CloseWindow(c) => ViewerMessage::CloseWindow { window: c.window },
            Msg::A11yAction(a) => ViewerMessage::A11yAction { window: a.window, action: A11yAction::from_wire(a.action)? },
            Msg::ScreenReader(s) => ViewerMessage::ScreenReader { active: s.active },
            Msg::AudioPreference(p) => ViewerMessage::AudioPreference { always: p.always },
            Msg::MenuChoice(m) => ViewerMessage::MenuChoice { window: m.window, menu: m.menu, item: m.item },
            Msg::MenuBarChoice(m) => ViewerMessage::MenuBarChoice { window: m.window, item: m.item },
            Msg::InvokeAction(a) => {
                ViewerMessage::InvokeAction { app_id: records::name(a.app_id, "app id")?, action: records::name(a.action, "action")? }
            }
            Msg::ClipboardPart(p) => ViewerMessage::ClipboardPart { request: p.request, data: records::clipboard_part(p.data)? },
            Msg::FileData(d) => {
                let data = present(d.data, d.missing).map(records::clipboard_part).transpose()?;
                ViewerMessage::FileData { read: d.read, data }
            }
            Msg::FileRead(r) => {
                if r.length as usize > records::CLIPBOARD_PART {
                    return Err(DecodeError::Invalid("file read length"));
                }
                ViewerMessage::FileRead { read: r.read, transfer: r.transfer, entry: r.entry, offset: r.offset, length: r.length }
            }
            Msg::PopupPlaced(p) => {
                ViewerMessage::PopupPlaced { window: p.window, geometry: rect(p.geometry, "popup geometry")?, rules: p.rules }
            }
            Msg::ConstraintChanged(c) => ViewerMessage::ConstraintChanged { window: c.window, active: c.active },
            Msg::KeyboardLayout(k) => ViewerMessage::KeyboardLayout(k),
            Msg::ClipboardOffer(o) => {
                ViewerMessage::ClipboardOffer { selection: selection(o.selection)?, types: records::clipboard_types(o.types)? }
            }
            Msg::ClipboardData(d) => ViewerMessage::ClipboardData { request: d.request, data: present(d.data, d.missing) },
            Msg::ClipboardRead(r) => ViewerMessage::ClipboardRead {
                request: r.request,
                selection: selection(r.selection)?,
                mime: records::name(r.r#type, "clipboard type")?,
            },
            Msg::SetTheme(t) => ViewerMessage::SetTheme(Box::new(records::theme(t)?)),
            Msg::SetAccessibilitySettings(a) => ViewerMessage::SetAccessibilitySettings(a),
            Msg::SetLayout(l) => {
                records::layout(&l)?;
                ViewerMessage::SetLayout(l)
            }
            Msg::ClaimLayout(_) => ViewerMessage::ClaimLayout,
            Msg::WindowShown(w) => ViewerMessage::WindowShown { window: w.window, shown: w.shown },
            Msg::DeviceAppearance(a) => ViewerMessage::DeviceAppearance { dark: a.dark },
            Msg::Microphone(m) => ViewerMessage::Microphone(MicrophonePacket { seq: m.seq, data: m.data }),
            Msg::NotificationAnswered(a) => ViewerMessage::NotificationAnswered { notification: a.notification, activated: a.activated },
            Msg::DragOver(d) => ViewerMessage::DragOver {
                window: d.window,
                x: finite(d.x)?,
                y: finite(d.y)?,
                types: records::clipboard_types(d.types)?,
                actions: records::drag_actions(d.actions)?,
            },
            Msg::DragLeave(d) => ViewerMessage::DragLeave { window: d.window },
            Msg::Drop(d) => {
                ViewerMessage::Drop { window: d.window, x: finite(d.x)?, y: finite(d.y)?, action: records::drag_action(d.action)? }
            }
            Msg::DragDone(d) => ViewerMessage::DragDone { action: records::drag_action(d.action)? },
            Msg::Control(c) => {
                records::control(&c)?;
                ViewerMessage::Control(c)
            }
            Msg::A11yGeometry(g) => {
                if g.nodes.len() > crate::ap::MAX_GEOMETRY_NODES {
                    return Err(DecodeError::Invalid("too many nodes for geometry"));
                }
                ViewerMessage::A11yGeometry { window: g.window, nodes: g.nodes }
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

/// Which input a transport also copies as datagrams. Copies can overtake
/// the stream, so a drag's message (a drop, then the pointer leaving the
/// window, must reach apps in that order) is followed by an input on the
/// stream only: the host applies input in order, so that input and every
/// one after it come after the drag's message.
#[derive(Debug, Default)]
pub struct InputCopies {
    stream_only: bool,
}

impl InputCopies {
    /// Whether `msg`, about to go on the stream, is input to copy as
    /// datagrams too.
    pub fn copy(&mut self, msg: &ViewerMessage) -> bool {
        use ViewerMessage::{DragDone, DragLeave, DragOver, Drop, Input};
        self.stream_only |= matches!(msg, DragOver { .. } | DragLeave { .. } | Drop { .. } | DragDone { .. });
        matches!(msg, Input(_)) && !std::mem::take(&mut self.stream_only)
    }
}

impl ViewerMessage {
    fn wire(&self) -> w::ViewerMessage {
        use w::viewer_message::Msg;
        let msg = match self {
            ViewerMessage::Hello {
                version,
                name,
                tiles,
                control,
                proof,
                code,
                own_seat,
                shared_pictures,
                passed_buffers,
                lossy_frames,
                non_visual,
            } => Msg::Hello(w::Hello {
                version: *version,
                lossy_frames: *lossy_frames,
                non_visual: *non_visual,
                own_seat: *own_seat,
                shared_pictures: *shared_pictures,
                passed_buffers: passed_buffers
                    .as_ref()
                    .map(|p| w::PassedBuffers { memory: p.memory, gpu: p.gpu.iter().map(common::GpuFormat::to_wire).collect() }),
                name: name.clone(),
                control_only: *control,
                local_proof: proof.clone().into(),
                pairing_code: code.clone(),
                tile_cache: tiles.as_ref().map(|t| w::TileCache {
                    slots: t.slots,
                    held: t.held.iter().map(|&(slot, hash)| w::TileHeld { slot, hash }).collect(),
                }),
            }),
            ViewerMessage::Input(i) => Msg::Input(w::Input { seq: i.seq, window: i.window, event: Some(i.event.to_wire()) }),
            ViewerMessage::FrameAck { window, seq } => Msg::FrameAck(w::FrameAck { window: *window, seq: *seq }),
            ViewerMessage::ResizeWindow { window, width, height, states, scale } => Msg::ResizeWindow(w::ResizeWindow {
                window: *window,
                width: *width,
                height: *height,
                fullscreen: states.fullscreen,
                maximized: states.maximized,
                scale: *scale,
            }),
            ViewerMessage::CloseWindow { window } => Msg::CloseWindow(w::CloseWindow { window: *window }),
            ViewerMessage::A11yAction { window, action } => {
                Msg::A11yAction(w::A11yActionRequest { window: *window, action: Some(action.to_wire()) })
            }
            ViewerMessage::ScreenReader { active } => Msg::ScreenReader(w::ScreenReader { active: *active }),
            ViewerMessage::AudioPreference { always } => Msg::AudioPreference(w::AudioPreference { always: *always }),
            ViewerMessage::MenuChoice { window, menu, item } => {
                Msg::MenuChoice(w::MenuChoice { window: *window, menu: *menu, item: *item })
            }
            ViewerMessage::MenuBarChoice { window, item } => Msg::MenuBarChoice(w::MenuBarChoice { window: *window, item: *item }),
            ViewerMessage::InvokeAction { app_id, action } => {
                Msg::InvokeAction(w::InvokeAction { app_id: app_id.clone(), action: action.clone() })
            }
            ViewerMessage::ClipboardPart { request, data } => {
                Msg::ClipboardPart(w::ClipboardPart { request: *request, data: data.clone() })
            }
            ViewerMessage::FileData { read, data } => {
                Msg::FileData(w::FileData { read: *read, data: data.clone().unwrap_or_default(), missing: data.is_none() })
            }
            ViewerMessage::FileRead { read, transfer, entry, offset, length } => {
                Msg::FileRead(w::FileRead { read: *read, transfer: *transfer, entry: *entry, offset: *offset, length: *length })
            }
            ViewerMessage::PopupPlaced { window, geometry, rules } => {
                Msg::PopupPlaced(w::PopupPlaced { window: *window, geometry: Some(*geometry), rules: *rules })
            }
            ViewerMessage::ConstraintChanged { window, active } => {
                Msg::ConstraintChanged(w::ConstraintChanged { window: *window, active: *active })
            }
            ViewerMessage::KeyboardLayout(k) => Msg::KeyboardLayout(k.clone()),
            ViewerMessage::ClipboardOffer { selection, types } => {
                Msg::ClipboardOffer(w::ClipboardOffer { selection: *selection as i32, types: types.clone() })
            }
            ViewerMessage::ClipboardData { request, data } => {
                Msg::ClipboardData(w::ClipboardData { request: *request, data: data.clone().unwrap_or_default(), missing: data.is_none() })
            }
            ViewerMessage::ClipboardRead { request, selection, mime } => {
                Msg::ClipboardRead(w::ClipboardRead { request: *request, selection: *selection as i32, r#type: mime.clone() })
            }
            ViewerMessage::SetTheme(t) => Msg::SetTheme((**t).clone()),
            ViewerMessage::SetAccessibilitySettings(a) => Msg::SetAccessibilitySettings(*a),
            ViewerMessage::SetLayout(l) => Msg::SetLayout(l.clone()),
            ViewerMessage::ClaimLayout => Msg::ClaimLayout(w::ClaimLayout {}),
            ViewerMessage::WindowShown { window, shown } => Msg::WindowShown(w::WindowShown { window: *window, shown: *shown }),
            ViewerMessage::DeviceAppearance { dark } => Msg::DeviceAppearance(w::DeviceAppearance { dark: *dark }),
            ViewerMessage::Microphone(m) => Msg::Microphone(w::MicrophonePacket { seq: m.seq, data: m.data.clone() }),
            ViewerMessage::DragOver { window, x, y, types, actions } => {
                Msg::DragOver(w::DragOver { window: *window, x: *x, y: *y, types: types.clone(), actions: *actions })
            }
            ViewerMessage::DragLeave { window } => Msg::DragLeave(w::DragLeave { window: *window }),
            ViewerMessage::Drop { window, x, y, action } => Msg::Drop(w::Drop { window: *window, x: *x, y: *y, action: *action }),
            ViewerMessage::DragDone { action } => Msg::DragDone(w::DragDone { action: *action }),
            ViewerMessage::NotificationAnswered { notification, activated } => {
                Msg::NotificationAnswered(w::NotificationAnswered { notification: *notification, activated: *activated })
            }
            ViewerMessage::Control(c) => Msg::Control(c.clone()),
            ViewerMessage::A11yGeometry { window, nodes } => Msg::A11yGeometry(w::A11yGeometry { window: *window, nodes: nodes.clone() }),
        };
        w::ViewerMessage { msg: Some(msg) }
    }
}

impl Message for HostMessage {
    /// A full 8K keyframe, uncompressed, is 133 MB.
    const MAX_LEN: usize = 256 << 20;

    fn decode(buf: Bytes) -> Result<Self, DecodeError> {
        use w::host_message::Msg;
        Ok(match required(w::HostMessage::decode(buf)?.msg, "host message")? {
            Msg::Welcome(m) => HostMessage::Welcome { version: m.version },
            Msg::WindowAdded(a) => {
                let role = WindowRole::try_from(a.role).map_err(|_| DecodeError::Invalid("window role"))?;
                let offset = match (a.offset_x, a.offset_y) {
                    (Some(x), Some(y)) => Some((finite(x)?, finite(y)?)),
                    (None, None) => None,
                    _ => return Err(DecodeError::Invalid("half an offset")),
                };
                if let Some(p) = &a.positioner {
                    records::positioner(p)?;
                }
                HostMessage::WindowAdded(AddedWindow {
                    window: a.window,
                    title: records::title(a.title)?,
                    width: a.width,
                    height: a.height,
                    role,
                    parent: a.parent,
                    offset,
                    positioner: a.positioner,
                    rules: a.rules,
                    grab: a.grab,
                    system: a.system,
                    app_id: records::name(a.app_id, "app id")?,
                })
            }
            Msg::WindowRemoved(r) => HostMessage::WindowRemoved { window: r.window },
            Msg::WindowTitle(t) => HostMessage::WindowTitle { window: t.window, title: records::title(t.title)? },
            Msg::Frame(f) => HostMessage::Frame(Frame::from_wire(f)?),
            Msg::A11yUpdate(u) => {
                HostMessage::A11yUpdate { window: u.window, update: A11yUpdate::from_wire(u.update)?, input_seq: u.input_seq, seq: u.seq }
            }
            Msg::AudioStart(s) => HostMessage::AudioStart(AudioStart {
                stream: s.stream,
                window: s.window,
                rate: s.rate,
                channels: s.channels,
                codec: AudioCodec::from_wire(s.codec)?,
                name: records::name(s.name, "audio stream name")?,
            }),
            Msg::AudioEnd(e) => HostMessage::AudioEnd { stream: e.stream },
            Msg::AudioRouting(r) => HostMessage::AudioRouting { listening: r.listening },
            Msg::WindowMenuBar(m) => {
                let menu = m.menu.unwrap_or_default();
                records::menu(&menu)?;
                HostMessage::WindowMenuBar { window: m.window, menu }
            }
            Msg::ShowMenu(m) => {
                let items = required(m.items, "menu items")?;
                records::menu(&items)?;
                HostMessage::ShowMenu {
                    window: m.window,
                    menu: m.menu,
                    items,
                    anchor: rect(m.anchor, "menu anchor")?,
                    input_seq: m.input_seq,
                }
            }
            Msg::TextField(t) => {
                let field = t.field.unwrap_or_default();
                records::text_field(&field)?;
                HostMessage::TextField { window: t.window, field, input_seq: t.input_seq }
            }
            Msg::ScrollAreas(a) => {
                records::scroll_areas(&a.areas)?;
                HostMessage::ScrollAreas { window: a.window, areas: a.areas }
            }
            Msg::PointerConstraint(c) => HostMessage::PointerConstraint {
                window: c.window,
                kind: ConstraintKind::try_from(c.kind).map_err(|_| DecodeError::Invalid("constraint kind"))?,
                region: c.region.map(|r| records::rect(&r).map(|()| r)).transpose()?,
            },
            Msg::WarpPointer(p) => HostMessage::WarpPointer { window: p.window, x: finite(p.x)?, y: finite(p.y)? },
            Msg::ShortcutsInhibited(i) => HostMessage::ShortcutsInhibited { window: i.window, inhibit: i.inhibit },
            Msg::Theme(t) => HostMessage::Theme(Box::new(records::theme(t)?)),
            Msg::AccessibilitySettings(a) => HostMessage::AccessibilitySettings(a),
            Msg::ClipboardOffered(o) => {
                HostMessage::ClipboardOffered { selection: selection(o.selection)?, types: records::clipboard_types(o.types)? }
            }
            Msg::ClipboardRequest(r) => {
                HostMessage::ClipboardRequest { request: r.request, selection: selection(r.selection)?, mime: r.r#type }
            }
            Msg::ClipboardContents(c) => HostMessage::ClipboardContents { request: c.request, data: present(c.data, c.missing) },
            Msg::FocusWindow(f) => HostMessage::FocusWindow { window: f.window },
            Msg::DemandsAttention(a) => HostMessage::DemandsAttention { window: a.window },
            Msg::Layout(l) => {
                let record = l.record.unwrap_or_default();
                records::layout(&record)?;
                HostMessage::Layout { record, authority: l.authority }
            }
            Msg::ControlReply(r) => {
                records::control_reply(&r)?;
                HostMessage::ControlReply(r)
            }
            Msg::A11yAnnouncement(a) => {
                if a.text.is_empty() || a.text.len() > crate::ap::MAX_ANNOUNCEMENT {
                    return Err(DecodeError::Invalid("announcement length"));
                }
                HostMessage::A11yAnnouncement { window: a.window, text: a.text, assertive: a.assertive, system: a.system }
            }
            Msg::WindowAppId(a) => HostMessage::WindowAppId { window: a.window, app_id: records::name(a.app_id, "app id")? },
            Msg::WindowCursor(c) => {
                let cursor = c.cursor.unwrap_or_default();
                records::cursor(&cursor)?;
                HostMessage::WindowCursor { window: c.window, cursor }
            }
            Msg::WindowPositioner(p) => {
                let positioner = p.positioner.ok_or(DecodeError::Missing("positioner"))?;
                records::positioner(&positioner)?;
                HostMessage::WindowPositioner { window: p.window, positioner, rules: p.rules }
            }
            Msg::Notification(n) => {
                if n.summary.len() > crate::ap::MAX_SUMMARY || n.body.len() > crate::ap::MAX_BODY || n.urgency > 2 {
                    return Err(DecodeError::Invalid("a notification's summary, body or urgency"));
                }
                HostMessage::Notification {
                    notification: n.notification,
                    app_id: records::name(n.app_id, "app id")?,
                    summary: n.summary,
                    body: n.body,
                    urgency: n.urgency,
                }
            }
            Msg::NotificationWithdrawn(w) => HostMessage::NotificationWithdrawn { notification: w.notification },
            Msg::WindowStatus(s) => {
                let record = s.record.unwrap_or_default();
                records::status_record(&record)?;
                HostMessage::WindowStatus { window: s.window, record }
            }
            Msg::MicrophoneWanted(m) => {
                if m.apps.len() > MAX_MICROPHONE_APPS {
                    return Err(DecodeError::Invalid("too many apps using the microphone"));
                }
                let apps = m.apps.into_iter().map(|a| records::name(a, "app id")).collect::<Result<_, _>>()?;
                HostMessage::MicrophoneWanted { on: m.on, apps }
            }
            Msg::AppsInControl(c) => {
                if c.apps.len() > MAX_IN_CONTROL {
                    return Err(DecodeError::Invalid("too many apps in control"));
                }
                HostMessage::AppsInControl { apps: c.apps.into_iter().map(|a| records::name(a, "app id")).collect::<Result<_, _>>()? }
            }
            Msg::SharedSlot(s) => {
                if s.slot >= SHARED_SLOTS || s.size == 0 || s.size > MAX_SHARED_SIZE {
                    return Err(DecodeError::Invalid("shared slot"));
                }
                HostMessage::SharedSlot { window: s.window, slot: s.slot, size: s.size }
            }
            Msg::PassedBuffer(p) => {
                if p.slot >= PASSED_SLOTS {
                    return Err(DecodeError::Invalid("passed buffer slot"));
                }
                let kind = match required(p.kind, "passed buffer kind")? {
                    w::passed_buffer::Kind::Memory(w::PassedMemory {}) => PassedKind::Memory,
                    w::passed_buffer::Kind::Gpu(g) => PassedKind::Gpu(common::GpuBuffer::from_wire(g)?),
                };
                HostMessage::PassedBuffer { window: p.window, slot: p.slot, kind }
            }
            Msg::PassedBufferGone(g) => {
                if g.slot >= PASSED_SLOTS {
                    return Err(DecodeError::Invalid("passed buffer slot"));
                }
                HostMessage::PassedBufferGone { window: g.window, slot: g.slot }
            }
            Msg::DragStarted(d) => HostMessage::DragStarted {
                window: d.window,
                types: records::clipboard_types(d.types)?,
                actions: records::drag_actions(d.actions)?,
                icon: records::drag_icon(d.icon)?,
            },
            Msg::DragStatus(d) => HostMessage::DragStatus {
                window: d.window,
                accepted: d.accepted,
                action: records::drag_action(d.action)?,
                finished: d.finished,
            },
            Msg::Bell(b) => HostMessage::Bell { window: b.window },
            Msg::PathLoss(p) => HostMessage::PathLoss { lost_packets: p.lost_packets },
            Msg::FileRead(r) => {
                if r.length as usize > records::CLIPBOARD_PART {
                    return Err(DecodeError::Invalid("file read length"));
                }
                HostMessage::FileRead { read: r.read, transfer: r.transfer, entry: r.entry, offset: r.offset, length: r.length }
            }
            Msg::FileData(d) => {
                let data = present(d.data, d.missing).map(records::clipboard_part).transpose()?;
                HostMessage::FileData { read: d.read, data }
            }
            Msg::WindowIcon(m) => {
                let icon = m.icon.unwrap_or_default();
                records::icon(&icon)?;
                HostMessage::WindowIcon { window: m.window, icon }
            }
            Msg::AppActions(m) => {
                HostMessage::AppActions { app_id: records::name(m.app_id, "app id")?, actions: records::actions(m.actions)? }
            }
            Msg::WindowStateRequested(r) => {
                HostMessage::WindowStateRequested { window: r.window, state: common::window_state(r.state)?, on: r.on }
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
            HostMessage::Welcome { version } => Msg::Welcome(w::Welcome { version: *version }),
            HostMessage::WindowAdded(a) => Msg::WindowAdded(w::WindowAdded {
                window: a.window,
                title: a.title.clone(),
                width: a.width,
                height: a.height,
                role: a.role as i32,
                parent: a.parent,
                offset_x: a.offset.map(|o| o.0),
                offset_y: a.offset.map(|o| o.1),
                positioner: a.positioner,
                grab: a.grab,
                system: a.system,
                app_id: a.app_id.clone(),
                rules: a.rules,
            }),
            HostMessage::WindowRemoved { window } => Msg::WindowRemoved(w::WindowRemoved { window: *window }),
            HostMessage::WindowTitle { window, title } => Msg::WindowTitle(w::WindowTitle { window: *window, title: title.clone() }),
            HostMessage::Frame(f) => Msg::Frame(f.to_wire()),
            HostMessage::A11yUpdate { window, update, input_seq, seq } => {
                Msg::A11yUpdate(w::A11yTreeUpdate { window: *window, update: Some(update.to_wire()), input_seq: *input_seq, seq: *seq })
            }
            HostMessage::AudioStart(s) => Msg::AudioStart(w::AudioStart {
                stream: s.stream,
                window: s.window,
                rate: s.rate,
                channels: s.channels,
                codec: s.codec.to_wire(),
                name: s.name.clone(),
            }),
            HostMessage::AudioEnd { stream } => Msg::AudioEnd(w::AudioEnd { stream: *stream }),
            HostMessage::AudioRouting { listening } => Msg::AudioRouting(w::AudioRouting { listening: *listening }),
            HostMessage::WindowMenuBar { window, menu } => {
                Msg::WindowMenuBar(w::WindowMenuBar { window: *window, menu: Some(menu.clone()) })
            }
            HostMessage::ShowMenu { window, menu, items, anchor, input_seq } => Msg::ShowMenu(w::ShowMenu {
                window: *window,
                menu: *menu,
                items: Some(items.clone()),
                anchor: Some(*anchor),
                input_seq: *input_seq,
            }),
            HostMessage::TextField { window, field, input_seq } => {
                Msg::TextField(w::TextFieldChanged { window: *window, field: Some(field.clone()), input_seq: *input_seq })
            }
            HostMessage::ScrollAreas { window, areas } => Msg::ScrollAreas(w::WindowScrollAreas { window: *window, areas: areas.clone() }),
            HostMessage::PointerConstraint { window, kind, region } => {
                Msg::PointerConstraint(w::WindowConstraint { window: *window, kind: *kind as i32, region: *region })
            }
            HostMessage::WarpPointer { window, x, y } => Msg::WarpPointer(w::WarpPointer { window: *window, x: *x, y: *y }),
            HostMessage::ShortcutsInhibited { window, inhibit } => {
                Msg::ShortcutsInhibited(w::WindowShortcutsInhibited { window: *window, inhibit: *inhibit })
            }
            HostMessage::Theme(t) => Msg::Theme((**t).clone()),
            HostMessage::AccessibilitySettings(a) => Msg::AccessibilitySettings(*a),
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
            HostMessage::FocusWindow { window } => Msg::FocusWindow(w::WindowFocus { window: *window }),
            HostMessage::DemandsAttention { window } => Msg::DemandsAttention(w::WindowAttention { window: *window }),
            HostMessage::Layout { record, authority } => {
                Msg::Layout(w::LayoutChanged { record: Some(record.clone()), authority: *authority })
            }
            HostMessage::ControlReply(r) => Msg::ControlReply(r.clone()),
            HostMessage::A11yAnnouncement { window, text, assertive, system } => {
                Msg::A11yAnnouncement(w::A11yAnnouncement { window: *window, text: text.clone(), assertive: *assertive, system: *system })
            }
            HostMessage::WindowAppId { window, app_id } => Msg::WindowAppId(w::WindowAppId { window: *window, app_id: app_id.clone() }),
            HostMessage::WindowCursor { window, cursor } => {
                Msg::WindowCursor(w::WindowCursor { window: *window, cursor: Some(cursor.clone()) })
            }
            HostMessage::WindowPositioner { window, positioner, rules } => {
                Msg::WindowPositioner(w::WindowPositioner { window: *window, positioner: Some(*positioner), rules: *rules })
            }
            HostMessage::MicrophoneWanted { on, apps } => Msg::MicrophoneWanted(w::MicrophoneWanted { on: *on, apps: apps.clone() }),
            HostMessage::AppsInControl { apps } => Msg::AppsInControl(w::AppsInControl { apps: apps.clone() }),
            HostMessage::Notification { notification, app_id, summary, body, urgency } => Msg::Notification(w::Notification {
                notification: *notification,
                app_id: app_id.clone(),
                summary: summary.clone(),
                body: body.clone(),
                urgency: *urgency,
            }),
            HostMessage::NotificationWithdrawn { notification } => {
                Msg::NotificationWithdrawn(w::NotificationWithdrawn { notification: *notification })
            }
            HostMessage::WindowStatus { window, record } => {
                Msg::WindowStatus(w::WindowStatusChanged { window: *window, record: Some(record.clone()) })
            }
            HostMessage::SharedSlot { window, slot, size } => Msg::SharedSlot(w::SharedSlot { window: *window, slot: *slot, size: *size }),
            HostMessage::PassedBuffer { window, slot, kind } => Msg::PassedBuffer(w::PassedBuffer {
                window: *window,
                slot: *slot,
                kind: Some(match kind {
                    PassedKind::Memory => w::passed_buffer::Kind::Memory(w::PassedMemory {}),
                    PassedKind::Gpu(g) => w::passed_buffer::Kind::Gpu(g.to_wire()),
                }),
            }),
            HostMessage::PassedBufferGone { window, slot } => Msg::PassedBufferGone(w::PassedBufferGone { window: *window, slot: *slot }),
            HostMessage::DragStarted { window, types, actions, icon } => {
                Msg::DragStarted(w::DragStarted { window: *window, types: types.clone(), actions: *actions, icon: icon.clone() })
            }
            HostMessage::DragStatus { window, accepted, action, finished } => {
                Msg::DragStatus(w::DragStatus { window: *window, accepted: *accepted, action: *action, finished: *finished })
            }
            HostMessage::Bell { window } => Msg::Bell(w::Bell { window: *window }),
            HostMessage::PathLoss { lost_packets } => Msg::PathLoss(w::PathLoss { lost_packets: *lost_packets }),
            HostMessage::WindowIcon { window, icon } => Msg::WindowIcon(w::WindowIcon { window: *window, icon: Some(icon.clone()) }),
            HostMessage::AppActions { app_id, actions } => {
                Msg::AppActions(w::AppActions { app_id: app_id.clone(), actions: actions.clone() })
            }
            HostMessage::FileRead { read, transfer, entry, offset, length } => {
                Msg::FileRead(w::FileRead { read: *read, transfer: *transfer, entry: *entry, offset: *offset, length: *length })
            }
            HostMessage::FileData { read, data } => {
                Msg::FileData(w::FileData { read: *read, data: data.clone().unwrap_or_default(), missing: data.is_none() })
            }
            HostMessage::WindowStateRequested { window, state, on } => {
                Msg::WindowStateRequested(w::WindowStateRequested { window: *window, state: *state as i32, on: *on })
            }
        };
        w::HostMessage { msg: Some(msg) }
    }
}

impl Frame {
    fn from_wire(f: w::Frame) -> Result<Self, DecodeError> {
        use w::frame::Update as U;
        if f.seq == 0 {
            return Err(DecodeError::Invalid("frame seq 0"));
        }
        if !(1..=crate::MAX_DIMENSION).contains(&f.width) || !(1..=crate::MAX_DIMENSION).contains(&f.height) {
            return Err(DecodeError::Invalid("frame size"));
        }
        let update = match required(f.update, "frame update")? {
            U::Keyframe(k) => Update::Keyframe { compression: Compression::from_wire(k.compression)?, pixels: k.pixels },
            U::Delta(d) => Update::Delta(Delta::from_wire(d)?),
            U::Lossy(l) => {
                let ring = l.ring.map(|r| Ring { first: r.first, len: r.len, offset: r.offset }).unwrap_or_default();
                if ring.len > 0 && (ring.offset >= ring.len || u64::from(ring.first) + u64::from(ring.len) > u64::from(f.height)) {
                    return Err(DecodeError::Invalid("ring"));
                }
                Update::Lossy { key: l.key, ring, data: l.data }
            }
            U::Refresh(r) => {
                if r.first > r.last || r.last >= f.height {
                    return Err(DecodeError::Invalid("refresh band"));
                }
                Update::Refresh { first: r.first, last: r.last, delta: Delta::from_wire(required(r.delta, "refresh delta")?)? }
            }
            U::Shared(p) => {
                // Rows in order, within the picture, not overlapping.
                let mut next = 0u32;
                for r in &p.rows {
                    if r.first < next || r.first > r.last || r.last >= f.height {
                        return Err(DecodeError::Invalid("shared rows"));
                    }
                    next = r.last + 1;
                }
                if p.slot >= SHARED_SLOTS {
                    return Err(DecodeError::Invalid("shared slot"));
                }
                Update::Shared { slot: p.slot, rows: p.rows.into_iter().map(|r| RowRun { first: r.first, last: r.last }).collect() }
            }
            U::Passed(p) => {
                let mut next = 0u32;
                for r in &p.rows {
                    if r.first < next || r.first > r.last || r.last >= f.height {
                        return Err(DecodeError::Invalid("passed rows"));
                    }
                    next = r.last + 1;
                }
                // Stride 0: in a GPU buffer, within the largest image. Else in
                // memory: rows that fit the stride, and a picture whose end
                // fits 64 bits.
                let at = if p.stride == 0 {
                    let fits = |at: u32, len: u32| at.checked_add(len).is_some_and(|end| end <= crate::MAX_DIMENSION);
                    if p.offset != 0 || !fits(p.x, f.width) || !fits(p.y, f.height) {
                        return Err(DecodeError::Invalid("passed picture"));
                    }
                    PassedAt::Gpu { x: p.x, y: p.y }
                } else {
                    let row = u64::from(f.width) * PixelFormat::from_wire(f.format)?.bytes_per_pixel() as u64;
                    let end = u64::from(p.stride)
                        .checked_mul(u64::from(f.height.saturating_sub(1)))
                        .and_then(|rows| rows.checked_add(p.offset)?.checked_add(row));
                    if u64::from(p.stride) < row || end.is_none() || p.x != 0 || p.y != 0 {
                        return Err(DecodeError::Invalid("passed picture"));
                    }
                    PassedAt::Memory { offset: p.offset, stride: p.stride }
                };
                if p.slot >= PASSED_SLOTS {
                    return Err(DecodeError::Invalid("passed picture"));
                }
                Update::Passed { slot: p.slot, at, rows: p.rows.into_iter().map(|r| RowRun { first: r.first, last: r.last }).collect() }
            }
        };
        Ok(Frame {
            window: f.window,
            seq: f.seq,
            width: f.width,
            height: f.height,
            scale: common::scale(f.scale)?,
            format: PixelFormat::from_wire(f.format)?,
            input_seq: f.input_seq,
            pts_us: f.pts_us,
            update,
        })
    }

    pub(crate) fn to_wire(&self) -> w::Frame {
        use w::frame::Update as U;
        let update = match &self.update {
            Update::Keyframe { compression, pixels } => {
                U::Keyframe(w::Keyframe { compression: compression.to_wire(), pixels: pixels.clone() })
            }
            Update::Delta(d) => U::Delta(d.to_wire()),
            Update::Lossy { key, ring, data } => U::Lossy(w::LossyFrame {
                key: *key,
                ring: Some(w::Ring { first: ring.first, len: ring.len, offset: ring.offset }),
                data: data.clone(),
            }),
            Update::Refresh { first, last, delta } => {
                U::Refresh(w::RefreshBand { first: *first, last: *last, delta: Some(delta.to_wire()) })
            }
            Update::Shared { slot, rows } => {
                U::Shared(w::SharedPicture { slot: *slot, rows: rows.iter().map(|r| w::RowRun { first: r.first, last: r.last }).collect() })
            }
            Update::Passed { slot, at, rows } => {
                let (offset, stride, x, y) = match *at {
                    PassedAt::Memory { offset, stride } => (offset, stride, 0, 0),
                    PassedAt::Gpu { x, y } => (0, 0, x, y),
                };
                U::Passed(w::PassedPicture {
                    slot: *slot,
                    offset,
                    stride,
                    x,
                    y,
                    rows: rows.iter().map(|r| w::RowRun { first: r.first, last: r.last }).collect(),
                })
            }
        };
        w::Frame {
            window: self.window,
            seq: self.seq,
            width: self.width,
            height: self.height,
            scale: self.scale,
            format: self.format.to_wire(),
            input_seq: self.input_seq,
            pts_us: self.pts_us,
            update: Some(update),
        }
    }
}

impl Delta {
    fn from_wire(d: w::Delta) -> Result<Self, DecodeError> {
        Ok(Delta {
            zones: d.zones.into_iter().map(|z| Zone { first: z.first, last: z.last, shift: z.shift }).collect(),
            rows: d.rows.into_iter().map(|r| RowRun { first: r.first, last: r.last }).collect(),
            compression: Compression::from_wire(d.compression)?,
            data: d.data,
            tiles: tile_refs(d.tiles)?,
            store: tile_refs(d.store)?,
            blank: d.blank,
        })
    }

    fn to_wire(&self) -> w::Delta {
        w::Delta {
            zones: self.zones.iter().map(|z| w::Zone { first: z.first, last: z.last, shift: z.shift }).collect(),
            rows: self.rows.iter().map(|r| w::RowRun { first: r.first, last: r.last }).collect(),
            compression: self.compression.to_wire(),
            data: self.data.clone(),
            tiles: self.tiles.iter().map(|t| w::TileRef { x: t.x, y: t.y, slot: t.slot }).collect(),
            store: self.store.iter().map(|t| w::TileRef { x: t.x, y: t.y, slot: t.slot }).collect(),
            blank: self.blank,
        }
    }
}

fn tile_refs(refs: Vec<w::TileRef>) -> Result<Vec<TileRef>, DecodeError> {
    if refs.len() > MAX_FRAME_TILES {
        return Err(DecodeError::Invalid("too many tiles in a frame"));
    }
    Ok(refs.into_iter().map(|t| TileRef { x: t.x, y: t.y, slot: t.slot }).collect())
}

impl AudioCodec {
    fn to_wire(self) -> i32 {
        match self {
            AudioCodec::Opus => w::AudioCodec::Opus as i32,
        }
    }

    fn from_wire(v: i32) -> Result<Self, DecodeError> {
        match w::AudioCodec::try_from(v) {
            Ok(w::AudioCodec::Opus) => Ok(AudioCodec::Opus),
            _ => Err(DecodeError::Invalid("audio codec")),
        }
    }
}

impl Message for HostDatagram {
    /// A QUIC datagram is at most a path MTU.
    const MAX_LEN: usize = 64 << 10;

    fn decode(buf: Bytes) -> Result<Self, DecodeError> {
        use w::host_datagram::Datagram;
        Ok(match required(w::HostDatagram::decode(buf)?.datagram, "datagram")? {
            Datagram::Audio(a) => {
                if a.seq == 0 {
                    return Err(DecodeError::Invalid("audio packet seq 0"));
                }
                HostDatagram::Audio(AudioPacket { stream: a.stream, seq: a.seq, pts_us: a.pts_us, data: a.data })
            }
            Datagram::Symbol(s) => {
                let small = |v: u32| u16::try_from(v).map_err(|_| DecodeError::Invalid("symbol count"));
                let (k, r, index) = (small(s.k)?, small(s.r)?, small(s.index)?);
                let prev_r = s.prev_r.map(small).transpose()?;
                if s.seq == 0 || k == 0 || u32::from(index) >= u32::from(k) + u32::from(r) || u32::from(k) + u32::from(r) > 65_535 {
                    return Err(DecodeError::Invalid("frame symbol"));
                }
                if s.data.is_empty() || s.data.len() % 2 != 0 || (s.len as usize) > usize::from(k) * s.data.len() {
                    return Err(DecodeError::Invalid("frame symbol size"));
                }
                HostDatagram::Symbol(FrameSymbol { window: s.window, seq: s.seq, len: s.len, k, r, index, prev_r, data: s.data })
            }
            Datagram::A11yFocus(f) => {
                if f.seq == 0 || f.node == 0 {
                    return Err(DecodeError::Invalid("focus datagram"));
                }
                HostDatagram::A11yFocus(A11yFocusChanged { window: f.window, node: f.node, seq: f.seq })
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

impl HostDatagram {
    fn wire(&self) -> w::HostDatagram {
        use w::host_datagram::Datagram;
        let datagram = match self {
            HostDatagram::Audio(a) => {
                Datagram::Audio(w::AudioPacket { stream: a.stream, seq: a.seq, pts_us: a.pts_us, data: a.data.clone() })
            }
            HostDatagram::Symbol(s) => Datagram::Symbol(w::FrameSymbol {
                window: s.window,
                seq: s.seq,
                len: s.len,
                k: s.k.into(),
                r: s.r.into(),
                index: s.index.into(),
                prev_r: s.prev_r.map(u32::from),
                data: s.data.clone(),
            }),
            HostDatagram::A11yFocus(f) => Datagram::A11yFocus(w::A11yFocusChanged { window: f.window, node: f.node, seq: f.seq }),
        };
        w::HostDatagram { datagram: Some(datagram) }
    }

    /// Encodes into `out` (cleared first), undelimited: a datagram is one message.
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        out.clear();
        self.wire().encode(out).expect("a Vec grows to fit");
    }

    /// Appends the encoding to `out` (an arena a datagram is split from), undelimited.
    pub fn encode_to(&self, out: &mut bytes::BytesMut) {
        self.wire().encode(out).expect("a BytesMut grows to fit");
    }

    /// The encoded length.
    pub fn encoded_len(&self) -> usize {
        self.wire().encoded_len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_sized_writes_what_encode_does_at_the_length_it_says() {
        let frame = HostMessage::Frame(Frame {
            window: 3,
            seq: 9,
            width: 2,
            height: 1,
            scale: 1.0,
            format: PixelFormat::Bgrx8888,
            input_seq: 4,
            pts_us: 5,
            update: Update::Keyframe { compression: Compression::None, pixels: bytes::Bytes::from_static(&[1, 2, 3, 4, 5, 6, 7, 8]) },
        });
        let mut out = bytes::BytesMut::new();
        let len = frame.encode_sized(|len, encode| {
            out.reserve(len);
            encode(&mut out);
            len
        });
        assert_eq!((len, &out[..]), (frame.encode().len(), &frame.encode()[..]));
        let focus = HostDatagram::A11yFocus(A11yFocusChanged { window: 1, node: 2, seq: 3 });
        let encoded = focus.encode_sized(|len, encode| {
            let mut b = bytes::BytesMut::with_capacity(len);
            encode(&mut b);
            assert_eq!(b.len(), len);
            b.freeze()
        });
        assert_eq!(&encoded[..], &focus.encode()[..]);
    }
    use crate::common::{Key, Modifiers};

    fn round_trip<M: Message + PartialEq + std::fmt::Debug>(m: M) {
        let bytes = Bytes::from(m.encode());
        assert_eq!(M::decode(bytes).unwrap(), m);
    }

    #[test]
    fn every_message_round_trips() {
        round_trip(ViewerMessage::Hello {
            version: crate::VERSION,
            name: "laptop".into(),
            tiles: None,
            control: false,
            proof: Vec::new(),
            code: String::new(),
            own_seat: false,
            shared_pictures: false,
            passed_buffers: None,
            lossy_frames: false,
            non_visual: false,
        });
        round_trip(ViewerMessage::Hello {
            version: crate::VERSION,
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
        });
        round_trip(ViewerMessage::Input(Input { seq: 7, window: 3, event: InputEvent::PointerMotion { x: 1.5, y: 2.25 } }));
        round_trip(ViewerMessage::Input(Input {
            seq: 8,
            window: 3,
            event: InputEvent::Key(Key {
                code: "KeyQ".into(),
                key: "я".into(),
                pressed: true,
                repeat: false,
                modifiers: Modifiers(2),
                shortcut_key: "q".into(),
                composing: false,
            }),
        }));
        round_trip(ViewerMessage::Input(Input { seq: 9, window: 3, event: InputEvent::Text(crate::common::TextEdit::commit(4, "é")) }));
        let preedit = crate::common::TextEdit::Preedit {
            revision: 5,
            text: "にほん".into(),
            cursor: 3,
            segments: vec![crate::common::PreeditSegment { start: 0, end: 3, style: crate::common::PreeditStyle::Underline as i32 }],
        };
        round_trip(ViewerMessage::Input(Input { seq: 11, window: 3, event: InputEvent::Text(preedit) }));
        round_trip(ViewerMessage::Input(Input { seq: 12, window: 3, event: InputEvent::PointerRelative { dx: -1.5, dy: 2.0 } }));
        round_trip(ViewerMessage::Input(Input { seq: 10, window: 3, event: InputEvent::PointerLeave }));
        round_trip(ViewerMessage::Input(Input { seq: 13, window: 3, event: InputEvent::KeyboardFocus { focused: true } }));
        round_trip(ViewerMessage::Input(Input { seq: 14, window: 3, event: InputEvent::KeyboardFocus { focused: false } }));
        round_trip(ViewerMessage::FrameAck { window: 3, seq: 9 });
        round_trip(ViewerMessage::ResizeWindow { window: 3, width: 800, height: 600, states: Default::default(), scale: 1.0 });
        let states = common::WindowStates { fullscreen: true, maximized: true };
        round_trip(ViewerMessage::ResizeWindow { window: 3, width: 800, height: 600, states, scale: 1.25 });
        // Draft 35: a scale left out (an older viewer's) reads as 1; a
        // nonsense one is refused.
        let unscaled = ViewerMessage::ResizeWindow { window: 3, width: 8, height: 6, states, scale: 0.0 };
        let read = ViewerMessage::decode(Bytes::from(unscaled.encode())).unwrap();
        assert!(matches!(read, ViewerMessage::ResizeWindow { scale: 1.0, .. }), "{read:?}");
        for scale in [-1.0, f64::NAN, f64::INFINITY] {
            let bad = ViewerMessage::ResizeWindow { window: 3, width: 8, height: 6, states, scale };
            assert!(ViewerMessage::decode(Bytes::from(bad.encode())).is_err(), "scale {scale}");
        }
        round_trip(ViewerMessage::CloseWindow { window: 3 });
        round_trip(HostMessage::Welcome { version: crate::VERSION });
        round_trip(HostMessage::WindowAdded(AddedWindow {
            window: 3,
            title: "Paint".into(),
            width: 800,
            height: 600,
            ..Default::default()
        }));
        round_trip(HostMessage::WindowRemoved { window: 3 });
        round_trip(HostMessage::WindowTitle { window: 3, title: "x".into() });
        use crate::common::{A11yNodeChange, A11yProperty as P, A11yPropertyKind, A11yTextSelection};
        let node = A11yNodeChange {
            id: 2,
            set: vec![
                P::Role("TextRun".into()),
                P::Value("héllo".into()),
                P::Bounds([1.0, 2.0, 30.0, 20.0]),
                P::Children(vec![3, 4]),
                P::CharacterLengths(vec![1, 2, 1, 1, 1]),
                P::WordStarts(vec![0]),
                P::TextSelection(A11yTextSelection { anchor_node: 2, anchor_character: 1, focus_node: 2, focus_character: 3 }),
                P::ValueSplice { start: 1, delete: 2, insert: "a".into() },
            ],
            cleared: vec![A11yPropertyKind::Description],
        };
        let update = A11yUpdate { nodes: vec![node], removed: vec![9], root: 1, focus: 2, reset: false };
        round_trip(HostMessage::A11yUpdate { window: 3, update, input_seq: 7, seq: 2 });
        round_trip(ViewerMessage::A11yAction { window: 3, action: A11yAction::SetValue { node: 2, value: "hi".into() } });
        round_trip(ViewerMessage::A11yAction { window: 3, action: A11yAction::Click { node: 2 } });
        round_trip(ViewerMessage::ScreenReader { active: true });
        round_trip(ViewerMessage::AudioPreference { always: true });
        round_trip(HostMessage::AudioStart(AudioStart {
            stream: 4,
            window: 3,
            rate: 48000,
            channels: 2,
            codec: AudioCodec::Opus,
            name: "Music".into(),
        }));
        round_trip(HostMessage::AudioEnd { stream: 4 });
        round_trip(HostMessage::AudioRouting { listening: true });
        round_trip(HostDatagram::Audio(AudioPacket { stream: 4, seq: 1, pts_us: 99, data: Bytes::from_static(b"opus") }));
        round_trip(ViewerDatagram::Input(Input { seq: 3, window: 1, event: InputEvent::PointerLeave }));
        let packet = MicrophonePacket { seq: 4, data: Bytes::from_static(&[1, 2, 3]) };
        round_trip(ViewerDatagram::Microphone(packet.clone()));
        round_trip(ViewerMessage::Microphone(packet));
        round_trip(HostMessage::MicrophoneWanted { on: true, apps: vec!["org.example.Call".into()] });
        round_trip(HostMessage::AppsInControl { apps: vec!["org.waymore.claude".into()] });
        round_trip(HostMessage::Bell { window: 3 });
        round_trip(HostMessage::PathLoss { lost_packets: 12 });
        let picture = |side: u32| common::IconImage { width: side, height: side, pixels: vec![7; (side * side * 4) as usize].into() };
        round_trip(HostMessage::WindowIcon { window: 3, icon: common::Icon { images: vec![picture(16), picture(32)] } });
        for bad in [
            common::Icon { images: vec![picture(16); crate::records::MAX_ICON_IMAGES + 1] },
            common::Icon { images: vec![picture(crate::records::MAX_ICON_SIDE + 1)] },
            common::Icon { images: vec![common::IconImage { width: 2, height: 2, pixels: vec![0; 15].into() }] },
            common::Icon { images: vec![common::IconImage { width: 0, height: 2, pixels: Bytes::new() }] },
        ] {
            let message = HostMessage::WindowIcon { window: 3, icon: bad };
            assert!(HostMessage::decode(Bytes::from(message.encode())).is_err(), "icons are checked");
        }
        let action = |id: &str, label: &str| common::AppAction { id: id.into(), label: label.into() };
        round_trip(HostMessage::AppActions { app_id: "org.example.Editor".into(), actions: vec![action("new", "New Window")] });
        round_trip(HostMessage::AppActions { app_id: "org.example.Editor".into(), actions: Vec::new() });
        round_trip(ViewerMessage::InvokeAction { app_id: "org.example.Editor".into(), action: "new".into() });
        for bad in [
            vec![action("a", "A"); crate::records::MAX_ACTIONS + 1],
            vec![action("", "A")],
            vec![action("a", "")],
            vec![action(&"a".repeat(crate::records::MAX_ACTION_ID + 1), "A")],
            vec![action("a", "A"), action("a", "B")],
        ] {
            let message = HostMessage::AppActions { app_id: "x".into(), actions: bad };
            assert!(HostMessage::decode(Bytes::from(message.encode())).is_err(), "actions are checked");
        }
        let crowd = HostMessage::AppsInControl { apps: vec!["a".into(); MAX_IN_CONTROL + 1] };
        assert!(HostMessage::decode(Bytes::from(crowd.encode())).is_err(), "the apps in control are bounded");
        round_trip(HostMessage::Notification {
            notification: 3,
            app_id: "org.example.Build".into(),
            summary: "Build done".into(),
            body: "42 tests passed".into(),
            urgency: 1,
        });
        round_trip(HostMessage::NotificationWithdrawn { notification: 3 });
        let working = common::StatusRecord {
            id: "build".into(),
            state: common::WorkState::Working as i32,
            progress: Some(30),
            app: "cargo".into(),
            message: "Compiling".into(),
            ..Default::default()
        };
        round_trip(HostMessage::WindowStatus { window: 2, record: working.clone() });
        round_trip(HostMessage::WindowStatus { window: 2, record: common::StatusRecord { id: "build".into(), ..Default::default() } });
        for bad in [
            common::StatusRecord { state: 99, ..working.clone() },
            common::StatusRecord { progress: Some(101), ..working.clone() },
            common::StatusRecord { kind: common::BlockedKind::Question as i32, ..working.clone() },
            common::StatusRecord { state: common::WorkState::Done as i32, ..working.clone() },
            common::StatusRecord { id: "a//b".into(), ..working.clone() },
            common::StatusRecord { id: "a/b/c/d/e/f/g/h/i".into(), ..working.clone() },
            common::StatusRecord { app: "has space".into(), ..working.clone() },
            common::StatusRecord { message: "two\nlines".into(), ..working.clone() },
            common::StatusRecord { message: "x".repeat(records::MAX_STATUS_MESSAGE + 1), ..working.clone() },
            common::StatusRecord { state: common::WorkState::None as i32, ..working.clone() },
        ] {
            let m = HostMessage::WindowStatus { window: 2, record: bad };
            assert!(HostMessage::decode(Bytes::from(m.encode())).is_err(), "refused: {m:?}");
        }
        round_trip(ViewerMessage::NotificationAnswered { notification: 3, activated: true });
        let crowd = HostMessage::MicrophoneWanted { on: true, apps: vec!["a".into(); MAX_MICROPHONE_APPS + 1] };
        assert!(HostMessage::decode(Bytes::from(crowd.encode())).is_err(), "the apps named are bounded");
        round_trip(HostDatagram::Symbol(FrameSymbol {
            window: 1,
            seq: 2,
            len: 2,
            k: 1,
            r: 1,
            index: 1,
            prev_r: Some(0),
            data: Bytes::from_static(b"ab"),
        }));
        round_trip(TransportFeedback::Delivered { window: 1, seq: 2, datagrams: 20, bytes: 24_000, span_us: 900 });
        round_trip(TransportFeedback::Nack { window: 1, seq: 3 });
        round_trip(TransportFeedback::Received { window: 1, seq: 4 });
        round_trip(HostMessage::Frame(Frame {
            window: 3,
            seq: 1,
            width: 2,
            height: 1,
            scale: 1.0,
            format: PixelFormat::Bgrx8888,
            input_seq: 0,
            pts_us: 0,
            update: Update::Keyframe { compression: Compression::None, pixels: Bytes::from_static(&[1, 2, 3, 4, 5, 6, 7, 8]) },
        }));
        round_trip(HostMessage::Frame(Frame {
            window: 3,
            seq: 2,
            width: 2,
            height: 4,
            scale: 1.5,
            format: PixelFormat::Bgrx8888,
            input_seq: 8,
            pts_us: 0,
            update: Update::Delta(Delta {
                zones: vec![Zone { first: 0, last: 3, shift: -2 }],
                rows: vec![RowRun { first: 0, last: 1 }],
                compression: Compression::Zstd,
                data: Bytes::from_static(b"xyz"),
                ..Default::default()
            }),
        }));
    }

    #[test]
    fn lossy_frames_and_refresh_bands_round_trip_and_are_checked() {
        let frame = |update| {
            HostMessage::Frame(Frame {
                window: 1,
                seq: 3,
                width: 4,
                height: 10,
                scale: 1.0,
                format: PixelFormat::Bgrx8888,
                input_seq: 0,
                pts_us: 0,
                update,
            })
        };
        round_trip(frame(Update::Lossy { key: true, ring: Ring { first: 2, len: 8, offset: 3 }, data: Bytes::from_static(b"au") }));
        let delta = Delta {
            zones: vec![Zone { first: 0, last: 9, shift: 0 }],
            rows: vec![],
            compression: Compression::None,
            data: Bytes::new(),
            ..Default::default()
        };
        round_trip(frame(Update::Refresh { first: 0, last: 4, delta: delta.clone() }));
        let bad_ring = frame(Update::Lossy { key: true, ring: Ring { first: 4, len: 8, offset: 0 }, data: Bytes::new() });
        assert!(HostMessage::decode(Bytes::from(bad_ring.encode())).is_err(), "a ring past the bottom");
        let bad_band = frame(Update::Refresh { first: 5, last: 10, delta });
        assert!(HostMessage::decode(Bytes::from(bad_band.encode())).is_err(), "a band past the bottom");
    }

    #[test]
    fn the_input_after_a_drags_message_goes_on_the_stream_only() {
        let input = |seq| ViewerMessage::Input(Input { seq, window: 1, event: InputEvent::PointerLeave });
        let mut copies = InputCopies::default();
        assert!(copies.copy(&input(1)));
        assert!(!copies.copy(&ViewerMessage::FrameAck { window: 1, seq: 2 }), "not input");
        assert!(copies.copy(&input(2)), "a frame's ack orders nothing");
        for drag in [
            ViewerMessage::DragOver { window: 1, x: 0.0, y: 0.0, types: Vec::new(), actions: 0 },
            ViewerMessage::DragLeave { window: 1 },
            ViewerMessage::Drop { window: 1, x: 0.0, y: 0.0, action: 1 },
            ViewerMessage::DragDone { action: 0 },
        ] {
            assert!(!copies.copy(&drag));
            assert!(!copies.copy(&ViewerMessage::FrameAck { window: 1, seq: 3 }));
            assert!(!copies.copy(&input(3)), "after {drag:?}");
            assert!(copies.copy(&input(4)), "only the next");
        }
    }

    #[test]
    fn delimited_messages_deframe() {
        let msgs = [ViewerMessage::FrameAck { window: 1, seq: 2 }, ViewerMessage::CloseWindow { window: 300 }];
        let mut d = crate::Deframer::for_message::<ViewerMessage>();
        for m in &msgs {
            d.push(&m.encode_delimited());
        }
        for m in msgs {
            assert_eq!(ViewerMessage::decode(d.next_message().unwrap().unwrap()).unwrap(), m);
        }
        assert_eq!(d.pending(), 0);
    }

    #[test]
    fn decoded_payloads_borrow_the_received_buffer() {
        let frame = HostMessage::Frame(Frame {
            window: 1,
            seq: 1,
            width: 1,
            height: 1,
            scale: 1.0,
            format: PixelFormat::Bgrx8888,
            input_seq: 0,
            pts_us: 0,
            update: Update::Keyframe { compression: Compression::None, pixels: Bytes::from(vec![9; 4096]) },
        });
        let buf = Bytes::from(frame.encode());
        let range = buf.as_ptr_range();
        let HostMessage::Frame(Frame { update: Update::Keyframe { pixels, .. }, .. }) = HostMessage::decode(buf.clone()).unwrap() else {
            panic!("not a keyframe")
        };
        assert!(range.contains(&pixels.as_ptr()), "pixels were copied");
    }

    #[test]
    fn invalid_values_are_refused() {
        let bad = w::ViewerMessage { msg: Some(w::viewer_message::Msg::Input(w::Input { seq: 0, window: 1, event: None })) };
        assert!(ViewerMessage::decode(bad.encode_to_vec().into()).is_err());
        let frame = |width, height| w::Frame { seq: 1, width, height, scale: 1.0, format: 1, ..Default::default() };
        let no_update = w::HostMessage { msg: Some(w::host_message::Msg::Frame(frame(1, 1))) };
        assert!(matches!(HostMessage::decode(no_update.encode_to_vec().into()), Err(DecodeError::Missing("frame update"))));
        for (width, height) in [(0, 1), (1, 0), (crate::MAX_DIMENSION + 1, 1), (1, u32::MAX)] {
            let big = w::HostMessage { msg: Some(w::host_message::Msg::Frame(frame(width, height))) };
            assert!(matches!(HostMessage::decode(big.encode_to_vec().into()), Err(DecodeError::Invalid("frame size"))), "{width}x{height}");
        }
        assert!(ViewerMessage::decode(Bytes::new()).is_err(), "an empty message has no variant");
        let typed = |n| {
            let event = InputEvent::Text(common::TextEdit::commit(1, "a".repeat(n)));
            ViewerMessage::decode(Bytes::from(ViewerMessage::Input(Input { seq: 1, window: 1, event }).encode())).is_ok()
        };
        assert!(typed(common::MAX_INPUT_TEXT) && !typed(common::MAX_INPUT_TEXT + 1), "input text has a limit");
    }
}
