//! Sessions and attachment: the host's core state machine.
//!
//! Apps and viewers come and go; windows outlive viewers. Each event from an
//! adapter goes in as an [`Event`]; what the host must send comes out as
//! [`Effect`]s. Per viewer and window, a frame is encoded only when the
//! window has a picture the viewer hasn't seen and fewer than
//! [`MAX_UNACKED`] frames are waiting for the viewer's ack, and while the
//! transport's flow to that viewer is open ([`Event::ViewerFlow`]), so frames are
//! skipped at the source rather than queued. An app hears `FrameDone` once a
//! viewer takes its latest commit, so the slowest path paces drawing and a
//! session with no viewer costs nothing.
//!
//! Audio (decision 20): apps' streams are cut into 10 ms packets, encoded once
//! and sent as datagrams to the viewers that play audio: the one the user is
//! driving (the last to attach or send input) and any that asked to always
//! play it. With no one listening nothing is encoded. Every viewer hears of
//! every stream, so it can show what's playing.
//!
//! Pure: deterministic, no I/O, clocks or randomness. Compression, reading
//! apps' shared buffers and the audio codec are ports passed in at
//! construction. The ports adapters implement are in [`ports`].

mod actions;
mod capture;
mod drag;
mod in_control;
mod microphone;
mod notify;
mod passed;
pub mod ports;
mod prompt;
mod shortcuts;
mod v0;
mod watch;

pub use capture::CAPTURES_PER_APP;
pub use microphone::MIC_STREAMS_PER_APP;
pub use passed::HELD_BUFFERS;
pub use shortcuts::SHORTCUTS_PER_APP;

use std::collections::BTreeMap;

use pw_a11y::Tree;
use pw_arena::Arena;
use pw_audio::{AudioCodec, AudioEncoder, NoAudio, Packetizer};
pub use pw_encode::{CodecMode, PathNow};
use pw_encode::{EncodeScratch, WindowEncoder};
use pw_frame::{Compressor, NoVideo, Pixels, VideoCodec};
pub use pw_identity::{Device, DeviceKey, Identity, Role};
use pw_input::{InputLog, Reorder};
pub use pw_permissions::{Capability, Grant, GrantScope, Permissions};
use pw_proto::{
    OLDEST_APP_VERSION, VERSION, ap,
    vp::{self, WindowId},
};
pub use pw_windows::{AppId, NoSharedMemory, SharedMemory, WindowLimits};
use pw_windows::{MAX_DIMENSION, Window, Windows};

/// A viewer connection, numbered by its adapter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ViewerId(pub u64);

/// Frames per window a viewer may have unacknowledged: only a bound on what
/// the host holds for a viewer that stops acknowledging. The pacing comes
/// from the transport ([`Event::ViewerFlow`]: bytes in flight against the
/// congestion window and the measured delivery rate). A count this low would
/// cap frame rate at count / RTT (3 frames: 20 fps at 150 ms).
pub const MAX_UNACKED: u64 = 16;

/// A display's pace (draft 42): a non-visual viewer takes windows' newest
/// commits at most this often, so apps keep drawing as if it showed their
/// windows, and no faster than a 60 Hz screen would have them.
pub const NON_VISUAL_PACE_US: u64 = 16_667;

/// Audio packets are carved from chunks this big, and at most
/// [`PACKET_BYTES`] of them are kept: a 10 ms Opus packet is about 160 bytes,
/// alive until the transport has sent it.
pub const PACKET_CHUNK: usize = 16 << 10;
pub const PACKET_BYTES: usize = 256 << 10;

/// Something that happened at an adapter.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    AppConnected(AppId),
    /// A client the host itself runs (a permission prompt, the lock screen):
    /// its windows are marked `system`, which no app can claim (decision 18).
    SystemAppConnected(AppId),
    /// The program a connection is, as the host knows it from the kernel
    /// (draft 26): an executable's path, a sandboxed app's id. Comes before
    /// its Hello; capability grants are for the program that asked.
    AppProgram(AppId, String),
    FromApp(AppId, ap::AppMessage),
    AppGone(AppId),
    ViewerConnected(ViewerId),
    /// The device behind a viewer connection: its certificate's key (None:
    /// it presented none). Reported after `ViewerConnected` and before any of
    /// its messages; a session with an [`Identity`] admits only known devices.
    ViewerDevice {
        viewer: ViewerId,
        key: Option<DeviceKey>,
    },
    FromViewer(ViewerId, vp::ViewerMessage),
    /// The transport can carry memory to this viewer (the local socket's;
    /// never the network): it may have shared pictures (draft 32) if it
    /// asks. Reported after `ViewerConnected`, before its Hello.
    ViewerShares(ViewerId),
    ViewerGone(ViewerId),
    /// The transport can take more of this viewer's frames (`open`), or has
    /// as many bytes in flight as the path carries: frames wait at the
    /// source rather than queue (spike finding 63).
    ViewerFlow {
        viewer: ViewerId,
        open: bool,
    },
    /// What the transport measures of a viewer's path (the codec choice).
    ViewerPath {
        viewer: ViewerId,
        path: PathNow,
    },
    /// A time the session asked for ([`Effect::WakeAt`]) has come.
    Wake,
    /// The storage port's answer to an [`Effect::Serve`] (draft 48).
    Served(pw_files::serve::Served),
}

/// Something the host must do.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    ToApp(AppId, ap::HostMessage),
    /// Close the app's connection: it broke the protocol.
    CloseApp(AppId, String),
    /// The app removed a shared buffer and every commit naming it is handled:
    /// the transport may drop its handle.
    ForgetBuffer(AppId, ap::BufferId),
    ToViewer(ViewerId, vp::HostMessage),
    /// Hand the session an [`Event::Wake`] at this time (microseconds, the
    /// clock `handle_at` takes); replaces any earlier request.
    WakeAt(u64),
    /// Send unreliably (a QUIC datagram): late is worse than lost.
    DatagramToViewer(ViewerId, vp::HostDatagram),
    CloseViewer(ViewerId, String),
    /// The paired devices changed: keep them (the host store port).
    StoreDevices(Vec<Device>),
    /// The capability grants changed: keep them.
    StoreGrants(Vec<pw_permissions::Grant>),
    /// The session's theme or accessibility settings changed: keep them.
    StoreRecords(Box<pw_proto::common::Theme>, pw_proto::common::AccessibilitySettings),
    /// Write `rows` of `pixels` into the viewer's shared slot for the window
    /// (draft 32), before the frame naming it is sent. The slot's memory went
    /// with its `SharedSlot` message.
    SharePicture {
        viewer: ViewerId,
        window: WindowId,
        slot: u32,
        pixels: Pixels,
        rows: Vec<vp::RowRun>,
    },
    /// Do this in the transfers folder (draft 47: files pulled from a
    /// device for an app's paste; the host's storage port).
    Store(pw_files::Store),
    /// Walk or read an app's files for a device (draft 48; the storage
    /// port, off the session's loop), answered by [`Event::Served`].
    Serve(pw_files::serve::Serve),
    /// Pass the app's buffer to the viewer with `msg` (a `PassedBuffer`,
    /// draft 38): its handle, from the app's transport, goes beside it.
    PassBuffer {
        viewer: ViewerId,
        app: AppId,
        buffer: ap::BufferId,
        msg: vp::HostMessage,
    },
}

/// After a tree is refused for its size, the app is asked for it whole
/// again at most this often.
pub const A11Y_RESYNC_US: u64 = 30_000_000;

/// Accessibility trees' bytes: per window (with its app), per app and in
/// all; and the windows whose tree was refused for its size (when the app
/// was last asked for it).
#[derive(Debug, Default)]
struct A11yBudget {
    /// Bound: one entry per window with a tree: within Limits::windows.
    windows: BTreeMap<WindowId, (AppId, usize)>,
    /// Bound: one entry per app with trees: Limits::apps.
    per_app: BTreeMap<AppId, usize>,
    total: usize,
    /// Bound: one entry per window: within Limits::windows; removed with the window or when a tree fits.
    refused: BTreeMap<WindowId, u64>,
}

impl A11yBudget {
    /// `app`'s window `id` has a tree of `bytes` now (0: none).
    fn set(&mut self, id: WindowId, app: AppId, bytes: usize) {
        let before = match bytes {
            0 => self.windows.remove(&id).map_or(0, |(_, b)| b),
            _ => self.windows.insert(id, (app, bytes)).map_or(0, |(_, b)| b),
        };
        let mine = self.per_app.entry(app).or_default();
        *mine = *mine - before + bytes;
        self.total = self.total - before + bytes;
        if *mine == 0 {
            self.per_app.remove(&app);
        }
    }

    /// The window is gone.
    fn remove(&mut self, id: WindowId) {
        if let Some(&(app, _)) = self.windows.get(&id) {
            self.set(id, app, 0);
        }
        self.refused.remove(&id);
    }
}

#[derive(Debug, Default)]
struct App {
    greeted: bool,
    /// The draft its Hello spoke (0 until then).
    version: u32,
    /// From its Hello (for the control channel's window list).
    app_id: String,
    /// Run by the host itself (see [`Event::SystemAppConnected`]).
    system: bool,
    /// The program it is, as the host knows it ([`Event::AppProgram`]; empty: not known).
    program: String,
    /// When it last rang the bell that viewers were told of (draft 36).
    last_bell_us: Option<u64>,
    /// Its actions (draft 49).
    /// Bound: records::MAX_ACTIONS, as decoded; replaced whole.
    actions: Vec<pw_proto::common::AppAction>,
    /// When it set them, by the session's count of changes (0: none set).
    actions_set: u64,
}

/// Bells from one app closer together than this are dropped (draft 36): a
/// terminal printing a stream of BELs flashes a viewer ten times a second at
/// most, which stays under the three flashes a second WCAG's seizure
/// guideline allows only for flashes this small and short (a window, a
/// tenth of a second); viewers keep their own flash rate lower still.
pub const BELL_INTERVAL_US: u64 = 100_000;

/// Who an app is, to the broker: its app id and its program.
pub(crate) fn asker(apps: &BTreeMap<AppId, App>, app: AppId) -> pw_permissions::Asker<'_> {
    apps.get(&app).map_or(pw_permissions::Asker::new("", ""), |a| pw_permissions::Asker::new(&a.app_id, &a.program))
}

#[derive(Debug)]
struct Viewer<E> {
    /// When it connected: one that hasn't said Hello within [`HELLO_WITHIN_US`] is closed.
    connected_at: u64,
    /// It said Hello as a viewer of the session (windows, frames, audio, input).
    greeted: bool,
    /// It said Hello as a control client (draft 12): control requests only,
    /// never greeted, so nothing else reaches it and it never drives.
    control: bool,
    /// Its own screen reader runs: it gets accessibility trees.
    screen_reader: bool,
    /// It asked to play audio even when not driving; whether it plays now;
    /// when the user last attached or used it (the latest drives).
    audio_always: bool,
    listening: bool,
    active: u64,
    /// The transport has room for its frames.
    flow_open: bool,
    input: Reorder<vp::Input>,
    log: InputLog,
    /// Bound: `limits.windows`; a host announcing more is an error.
    windows: BTreeMap<WindowId, ViewerWindow<E>>,
    /// What the transport last said about its path.
    path: PathNow,
    /// Its device's keyboard layout, if it sent one (decision 23).
    keyboard: Option<pw_proto::common::KeyboardLayout>,
    /// The model of its tile cache, if it keeps one (VP draft 8).
    tiles: Option<pw_frame::tiles::TileIndex>,
    /// Bound: MAX_HELD; a press past it isn't tracked (nor released on handoff).
    /// Keys and buttons it holds down, and the window it gave the keyboard
    /// (draft 37; one at most), by window: released at the app when another
    /// viewer takes over or it leaves.
    held: Vec<(WindowId, Held)>,
    /// Bound: one per window (Limits::windows), removed with the window.
    /// The size, scale and states it last gave each window: applied while
    /// it drives (the others scale).
    sizes: BTreeMap<WindowId, Size>,
    /// Bound: one per window (Limits::windows), removed with the window.
    /// Windows it can't show now (draft 13): no frames for them until shown.
    hidden: std::collections::BTreeSet<WindowId>,
    /// It can't show any window (its attachment is throttled).
    all_hidden: bool,
    /// Its device, as the transport reported it, and whether that device may
    /// only watch (draft 14: no input, sizes, closing, clipboard or control).
    device: Option<DeviceKey>,
    view_only: bool,
    /// Its device's own light or dark preference, if it said (draft 16).
    dark: Option<bool>,
    /// It shows the session as one desktop (it claimed the layout): while
    /// it drives, it's the layout's authority.
    desktop: bool,
    /// Its seat (draft 29): 0, the session's own, unless it's another person
    /// with a seat of its own (1 to MAX_SEATS), named as it calls itself.
    seat: u32,
    seat_name: String,
    /// Its transport carries memory ([`Event::ViewerShares`]), and whether
    /// it asked for shared pictures there (draft 32): frames then go as
    /// pictures in its slots, not encoded.
    can_share: bool,
    shared: bool,
    /// It decodes lossy frames (draft 40): without it, its frames are
    /// lossless whatever the codec mode.
    lossy: bool,
    /// It's non-visual (draft 42): no frames, trees always, and windows'
    /// commits taken for it at [`NON_VISUAL_PACE_US`], next from `paced_at`.
    non_visual: bool,
    paced_at: u64,
    /// The apps' buffers it takes passed through (draft 38; only where it
    /// takes shared pictures, which follow passed frames whole). Bound: the
    /// formats it imports, each once (checked on decode), MAX_GPU_LAYOUTS
    /// layouts each.
    passes: vp::PassedBuffers,
    /// Its clipboard answers arriving in parts (draft 46). Bound:
    /// `records::MAX_CLIPBOARD_JOINING` answers, each at most
    /// `records::MAX_CLIPBOARD_JOINED` bytes (`pw_proto::parts::Joiner`).
    joining: pw_proto::parts::Joiner,
}

/// A key or button a viewer holds down, or the keyboard it gave a window.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Held {
    Key(pw_proto::common::Key),
    Button(u32),
    Focus,
}

/// Keys and buttons tracked per viewer (more are held only by unusual hands).
const MAX_HELD: usize = 32;

/// One window as one viewer has it.
#[derive(Debug)]
struct ViewerWindow<E> {
    encoder: WindowEncoder<E>,
    /// The last frame sent, and the last acknowledged.
    sent: u64,
    acked: u64,
    /// The commit of the last frame sent.
    commit: u64,
    /// Shared pictures (draft 32): the last picture sent, and the viewer's
    /// slots for the window.
    /// Bound: SHARED_SLOTS, fixed.
    slots: [Slot; vp::SHARED_SLOTS as usize],
    last: Option<Pixels>,
    /// Bound: PASSED_SLOTS, fixed.
    /// Apps' buffers passed to the viewer for the window (draft 38).
    passed: [passed::PassedSlot; vp::PASSED_SLOTS as usize],
    /// The passed frames it may still be showing, with their commits.
    showing: passed::Showing,
}

/// A viewer's shared slot for a window: the picture it holds, the frame
/// that put it there (free once acknowledged), and its memory's size (0:
/// none yet).
#[derive(Debug, Default)]
struct Slot {
    pixels: Option<Pixels>,
    frame: u64,
    size: u64,
}

impl<E> Default for ViewerWindow<E> {
    fn default() -> Self {
        Self {
            encoder: WindowEncoder::default(),
            sent: 0,
            acked: 0,
            commit: 0,
            slots: Default::default(),
            last: None,
            passed: Default::default(),
            showing: Default::default(),
        }
    }
}

/// Slots' memory grows in steps of this much, so a window being resized
/// doesn't get new memory at every frame.
const SLOT_STEP: u64 = 1 << 20;

/// Refresh bands a window may have unacknowledged: a new frame waits behind
/// these at most.
const MAX_BANDS_AHEAD: u64 = 4;

/// An app's audio stream.
struct Stream<E> {
    app: AppId,
    local: ap::AudioStream,
    start: vp::AudioStart,
    packetizer: Packetizer,
    encoder: E,
    /// The last packet's number (packets no one heard count too).
    seq: u64,
}

/// How long a connection has to say Hello before it's closed (10 s): long
/// enough for a handshake on any path, short enough that connections that
/// never say it can't hold the viewer slots.
pub const HELLO_WITHIN_US: u64 = 10_000_000;

/// What the session holds for apps at most (bounded state), beyond the
/// window limits. Past one, an app's request is refused: a stream or window
/// past its limit is an error that closes the app (the protocol guarantees
/// the per-app floors, so a correct app never meets them), a menu is
/// answered closed, and minting a token drops that app's oldest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub windows: WindowLimits,
    /// Audio streams open per app (the protocol's floor: ap.proto, AudioOpen).
    pub streams_per_app: usize,
    /// Audio streams open in the session.
    pub streams: usize,
    /// Microphone streams open in the session (per app: MIC_STREAMS_PER_APP).
    pub mic_streams: usize,
    /// Global shortcuts registered in the session (per app: SHORTCUTS_PER_APP).
    pub shortcuts: usize,
    /// Captures open in the session (per app: CAPTURES_PER_APP).
    pub captures: usize,
    /// Menus shown and not yet answered, per window.
    pub menus_per_window: usize,
    /// Live activation tokens per app.
    pub tokens_per_app: usize,
    pub clipboard: pw_clipboard::ClipboardLimits,
    /// Apps connected at once (bridges count as one each). One more is
    /// closed as it connects. Each app's own state is bounded by the limits
    /// per app here.
    pub apps: usize,
    /// Viewers connected at once: each keeps per window the pictures it has
    /// (old bands while it lags), its input buffers and its window states.
    /// One more is closed as it connects.
    pub viewers: usize,
    /// Video encoders in the session (each holds codec state for its
    /// window's size). A window that would go lossy without one stays
    /// lossless until one is free: they're let go after a window has been
    /// lossless for `pw_encode::REFRESH_SPARES_US`.
    pub video_encoders: usize,
    /// Bytes of accessibility trees ([`pw_a11y::Tree::bytes`]), all of an
    /// app's windows together, and all apps together. An update past either
    /// is refused as a tree past its own limit is (see `a11y_update`).
    pub a11y_bytes_per_app: usize,
    pub a11y_bytes: usize,
    /// Bytes of pictures viewers' encoders keep that the windows no longer
    /// show ([`pw_encode::WindowEncoder::pinned_bytes`]): what a viewer has
    /// while it's behind, a lossy window's lossless picture. Past it,
    /// encoders let go of theirs (the viewer gets a keyframe next): those of
    /// viewers not taking frames first, then the largest.
    pub lagging_bytes: usize,
    /// Bytes of cursor pictures kept for viewers that attach later (shapes
    /// cost nothing and are always kept). A picture past it still reaches
    /// the viewers attached, but isn't kept: later ones see the arrow until
    /// the window's cursor changes, which pointing at it again usually does.
    pub cursor_bytes: usize,
    /// Bytes of windows' program status records kept for viewers that attach
    /// later (each window keeps at most MAX_STATUS_RECORDS). A record past it
    /// still reaches the viewers attached, but isn't kept: later ones don't
    /// hear of it until it's set again.
    pub status_bytes: usize,
}

/// Audio streams an app may have open at once (the protocol's floor).
pub const STREAMS_PER_APP: usize = 64;

impl Default for Limits {
    fn default() -> Self {
        Self {
            windows: WindowLimits::default(),
            streams_per_app: STREAMS_PER_APP,
            streams: 256,
            mic_streams: 64,
            shortcuts: 256,
            captures: 16,
            menus_per_window: 16,
            tokens_per_app: 16,
            clipboard: pw_clipboard::ClipboardLimits::default(),
            apps: 256,
            viewers: 32,
            video_encoders: 8,
            a11y_bytes_per_app: pw_a11y::MAX_TREE_BYTES,
            a11y_bytes: 4 * pw_a11y::MAX_TREE_BYTES,
            lagging_bytes: 512 << 20,
            cursor_bytes: 16 << 20,
            status_bytes: 16 << 20,
        }
    }
}

pub struct Session<C, S = NoSharedMemory, A: AudioCodec = NoAudio, V: VideoCodec = NoVideo> {
    limits: Limits,
    windows: Windows,
    /// Bound: Limits::apps; one more is closed as it connects.
    apps: BTreeMap<AppId, App>,
    /// Bound: Limits::viewers; one more is closed as it connects.
    viewers: BTreeMap<ViewerId, Viewer<V::Encoder>>,
    /// Bound: one per window: Limits::windows.
    /// Per window, the last commit an app was told was taken.
    taken: BTreeMap<WindowId, u64>,
    /// Bound: one per window (Limits::windows), removed with it; each at most HELD_BUFFERS whole-buffer commits, copied ones counted on them.
    /// Per window, the commits naming buffers not yet released (draft 38).
    owed: BTreeMap<WindowId, std::collections::VecDeque<passed::Owe>>,
    /// Bound: one per window (Limits::windows), their bytes within Limits::a11y_bytes_per_app and a11y_bytes (see `a11y_update`).
    /// Per window, its accessibility tree, for viewers that attach later.
    trees: BTreeMap<WindowId, Tree>,
    /// Their bytes against the session's limits.
    a11y: A11yBudget,
    /// Bound: one per window (Limits::windows), defaults not kept; pictures' bytes within Limits::cursor_bytes (past it, not kept).
    /// Per window, its cursor, for viewers that attach later.
    cursors: BTreeMap<WindowId, pw_proto::common::Cursor>,
    /// Bytes of the pictures in `cursors`.
    cursor_bytes: usize,
    /// Bound: one per window with records (Limits::windows), each at most MAX_STATUS_RECORDS (past it the least recently set leaf goes, told to viewers as a clear), their bytes within Limits::status_bytes (past it, a record isn't kept).
    /// Per window, its program status records (draft 24), for viewers that attach later.
    statuses: BTreeMap<WindowId, pw_status::Records>,
    /// Bytes of the records in `statuses`.
    status_bytes: usize,
    /// Bound: vp::MAX_IN_CONTROL (one per app id; past it the oldest goes).
    /// Apps acting on other apps' windows (draft 25), each with when it last acted.
    in_control: Vec<(String, u64)>,
    /// Bound: one per window: Limits::windows.
    /// How many updates each window's tree has had (VP's `seq`).
    tree_seq: BTreeMap<WindowId, u64>,
    last_serial: u64,
    /// Bound: Limits::streams, Limits::streams_per_app per app; another AudioOpen is a protocol error: the app is closed.
    streams: BTreeMap<vp::AudioStreamId, Stream<A::Encoder>>,
    last_stream: vp::AudioStreamId,
    /// Counts attachments and changes of driving viewer.
    activity: u64,
    /// Bound: one AudioData's samples: within the AP message size limit.
    /// Reused per AudioData: the samples as floats, an encoded packet, and
    /// who's listening; packets are carved from an arena.
    pcm: Vec<f32>,
    /// Bound: one encoded packet (10 ms of audio).
    packet: Vec<u8>,
    packets: Arena,
    /// Bound: the greeted viewers: Limits::viewers.
    listeners: Vec<ViewerId>,
    compressor: C,
    /// Encoding's working memory, shared by every window and viewer.
    scratch: EncodeScratch,
    shared: S,
    audio: A,
    video: V,
    mode: CodecMode,
    /// The latest time `handle_at` was given, and the last wake asked for.
    now: u64,
    wake: Option<u64>,
    /// Session-wide records (decisions 11, 12, 18). The theme's settings:
    /// at most records::MAX_SETTINGS, refused past it when decoded.
    theme: pw_proto::common::Theme,
    settings: pw_proto::common::AccessibilitySettings,
    layout: vp::LayoutRecord,
    layout_authority: Option<ViewerId>,
    /// Who sees system clients' windows (the permission prompt): see [`Session::answerer`].
    answered_by: Option<ViewerId>,
    /// Bound: Limits::menus_per_window per window; another ShowMenu gets MenuClosed at once.
    /// Menus shown and not yet answered: (window, the app's menu number) -> the viewer showing it.
    menus: BTreeMap<(WindowId, u32), ViewerId>,
    clipboard: pw_clipboard::Clipboard<AppId, ViewerId>,
    /// Files pulled from devices for apps' pastes (draft 47), when the host
    /// has a folder for them ([`Session::with_transfers`]). Bound:
    /// `pw_files::Limits` (transfers, reads out, pastes waiting).
    files: Option<pw_files::Files<AppId, ViewerId>>,
    /// Apps' files served to devices that paste them (draft 48), if the
    /// storage port reads them.
    serving: Option<pw_files::serve::Serving<ViewerId>>,
    /// Activation tokens (decision 28): the secret key they're derived from
    /// (HMAC-SHA256 of a count: apps mustn't guess other apps' tokens), how
    /// many were minted, and the live ones (token -> minted for, when).
    token_key: [u8; 32],
    tokens_minted: u64,
    /// How many times apps have set actions (draft 49): which set them last.
    actions_changes: u64,
    /// Bytes of frame data written into local viewers' shared-picture slots
    /// so far (with `Windows::copied_bytes`, the host's CPU copies:
    /// docs/design/zero-copy.md).
    copied_into_slots: u64,
    /// Bound: Limits::tokens_per_app per app; minting another drops the app's oldest.
    tokens: BTreeMap<String, (ViewerId, u64, AppId)>,
    /// Bound: RECENT_INPUTS entries; the oldest is dropped.
    /// Recent input: (serial, from, when), oldest first.
    recent_input: std::collections::VecDeque<(u64, ViewerId, u64)>,
    /// The driving viewer when the last event was handled.
    last_driver: Option<ViewerId>,
    /// Whether apps were last told a driving viewer's keyboard layout (not
    /// none), so a driver with none tells them it's unknown.
    layout_told: bool,
    /// Bound: one entry per pixel format, each within MAX_GPU_LAYOUTS (truncated in `set_gpu_formats`).
    /// The GPU buffers the host reads, offered in apps' Welcome.
    gpu_formats: Vec<ap::GpuFormat>,
    /// Which devices may attach, and as what (None: any, as control; for
    /// tests and hosts that leave it to the transport).
    identity: Option<Identity>,
    /// The capability broker (decision 8).
    permissions: Permissions,
    /// Apps' microphone streams and the viewer asked to capture (draft 17).
    mic: microphone::Mic<A::Decoder>,
    /// Bound: pw_permissions::MAX_PENDING (the broker's own bound).
    /// The waiting requests system clients were last told of (draft 18).
    prompted: Vec<(String, pw_proto::common::Capability)>,
    /// Apps' global shortcuts (draft 19).
    shortcuts: shortcuts::Shortcuts,
    /// Apps' screen captures (draft 20).
    captures: capture::Captures,
    /// Bound: watch::WATCHERS (one more is refused).
    /// Apps watching every window's tree (draft 22).
    watchers: Vec<AppId>,
    /// Apps' notifications (draft 23).
    notices: notify::Notices,
    /// The drag running, if any (draft 33): one at a time.
    drag: Option<drag::Drag>,
}

impl<C: Compressor> Session<C> {
    /// A session whose apps can't share buffers (they send pixels inline).
    pub fn new(compressor: C) -> Self {
        Self::with_shared_memory(compressor, NoSharedMemory)
    }
}

impl<C: Compressor, S: SharedMemory> Session<C, S> {
    /// A session that reads apps' shared buffers through `shared`.
    pub fn with_shared_memory(compressor: C, shared: S) -> Self {
        Self {
            limits: Limits::default(),
            windows: Windows::default(),
            apps: BTreeMap::new(),
            viewers: BTreeMap::new(),
            taken: BTreeMap::new(),
            owed: BTreeMap::new(),
            trees: BTreeMap::new(),
            a11y: A11yBudget::default(),
            cursors: BTreeMap::new(),
            cursor_bytes: 0,
            statuses: BTreeMap::new(),
            status_bytes: 0,
            in_control: Vec::new(),
            tree_seq: BTreeMap::new(),
            last_serial: 0,
            streams: BTreeMap::new(),
            last_stream: 0,
            activity: 0,
            pcm: Vec::new(),
            packet: Vec::new(),
            packets: Arena::new(PACKET_CHUNK, PACKET_BYTES),
            listeners: Vec::new(),
            compressor,
            scratch: EncodeScratch::default(),
            shared,
            audio: NoAudio,
            video: NoVideo,
            mode: CodecMode::Auto,
            now: 0,
            wake: None,
            theme: Default::default(),
            settings: Default::default(),
            layout: Default::default(),
            layout_authority: None,
            answered_by: None,
            menus: BTreeMap::new(),
            clipboard: Default::default(),
            files: None,
            serving: None,
            token_key: [0; 32],
            tokens_minted: 0,
            actions_changes: 0,
            copied_into_slots: 0,
            tokens: BTreeMap::new(),
            recent_input: Default::default(),
            last_driver: None,
            layout_told: false,
            gpu_formats: Vec::new(),
            identity: None,
            permissions: Permissions::default(),
            mic: Default::default(),
            prompted: Vec::new(),
            shortcuts: Default::default(),
            captures: Default::default(),
            watchers: Vec::new(),
            notices: Default::default(),
            drag: None,
        }
    }
}

impl<C: Compressor, S: SharedMemory, A: AudioCodec> Session<C, S, A, NoVideo> {
    /// The session with `video` for lossy frames, coding windows by `mode`.
    /// Call before any viewer connects.
    pub fn with_video<V: VideoCodec>(self, video: V, mode: CodecMode) -> Session<C, S, A, V> {
        debug_assert!(self.viewers.is_empty(), "set the video codec before viewers connect");
        Session {
            limits: self.limits,
            windows: self.windows,
            apps: self.apps,
            viewers: BTreeMap::new(),
            taken: self.taken,
            owed: self.owed,
            trees: self.trees,
            a11y: self.a11y,
            cursors: self.cursors,
            cursor_bytes: self.cursor_bytes,
            statuses: self.statuses,
            in_control: self.in_control,
            status_bytes: self.status_bytes,
            tree_seq: self.tree_seq,
            last_serial: self.last_serial,
            streams: self.streams,
            last_stream: self.last_stream,
            activity: self.activity,
            pcm: self.pcm,
            packet: self.packet,
            packets: self.packets,
            listeners: self.listeners,
            compressor: self.compressor,
            scratch: self.scratch,
            shared: self.shared,
            audio: self.audio,
            video,
            mode,
            now: self.now,
            wake: self.wake,
            theme: self.theme,
            settings: self.settings,
            layout: self.layout,
            layout_authority: None,
            answered_by: None,
            menus: BTreeMap::new(),
            clipboard: self.clipboard,
            files: self.files,
            serving: self.serving,
            token_key: self.token_key,
            tokens_minted: self.tokens_minted,
            actions_changes: self.actions_changes,
            copied_into_slots: self.copied_into_slots,
            tokens: self.tokens,
            recent_input: Default::default(),
            last_driver: None,
            layout_told: self.layout_told,
            gpu_formats: self.gpu_formats,
            identity: self.identity,
            permissions: self.permissions,
            mic: Default::default(),
            prompted: Vec::new(),
            shortcuts: Default::default(),
            captures: Default::default(),
            watchers: Vec::new(),
            notices: Default::default(),
            drag: None,
        }
    }
}

impl<C: Compressor, S: SharedMemory, V: VideoCodec> Session<C, S, NoAudio, V> {
    /// The session with `audio` encoding apps' streams.
    pub fn with_audio<A: AudioCodec>(self, audio: A) -> Session<C, S, A, V> {
        Session {
            limits: self.limits,
            windows: self.windows,
            apps: self.apps,
            viewers: self.viewers,
            taken: self.taken,
            owed: self.owed,
            trees: self.trees,
            a11y: self.a11y,
            cursors: self.cursors,
            cursor_bytes: self.cursor_bytes,
            statuses: self.statuses,
            in_control: self.in_control,
            status_bytes: self.status_bytes,
            tree_seq: self.tree_seq,
            last_serial: self.last_serial,
            streams: BTreeMap::new(),
            last_stream: self.last_stream,
            activity: self.activity,
            pcm: self.pcm,
            packet: self.packet,
            packets: self.packets,
            listeners: self.listeners,
            compressor: self.compressor,
            scratch: self.scratch,
            shared: self.shared,
            audio,
            video: self.video,
            mode: self.mode,
            now: self.now,
            wake: self.wake,
            theme: self.theme,
            settings: self.settings,
            layout: self.layout,
            layout_authority: None,
            answered_by: None,
            menus: BTreeMap::new(),
            clipboard: self.clipboard,
            files: self.files,
            serving: self.serving,
            token_key: self.token_key,
            tokens_minted: self.tokens_minted,
            actions_changes: self.actions_changes,
            copied_into_slots: self.copied_into_slots,
            tokens: self.tokens,
            recent_input: Default::default(),
            last_driver: None,
            layout_told: self.layout_told,
            gpu_formats: self.gpu_formats,
            identity: self.identity,
            permissions: self.permissions,
            mic: Default::default(),
            prompted: Vec::new(),
            shortcuts: Default::default(),
            captures: Default::default(),
            watchers: Vec::new(),
            notices: Default::default(),
            drag: None,
        }
    }
}

impl<C: Compressor, S: SharedMemory, A: AudioCodec, V: VideoCodec> Session<C, S, A, V> {
    /// The window model, for inspection.
    pub fn windows(&self) -> &Windows {
        &self.windows
    }

    /// Seeds activation tokens (decision 28): give it a random value, so apps
    /// can't guess the tokens other apps were given.
    /// The same session with other limits (before any app connects).
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self.windows.set_limits(limits.windows);
        self.clipboard = pw_clipboard::Clipboard::with_limits(limits.clipboard);
        self
    }

    /// The session with the GPU buffers its shared-memory port reads (from
    /// its adapter), offered to apps in their Welcome: each format once, at
    /// most MAX_GPU_LAYOUTS layouts each (more are dropped).
    pub fn with_gpu_formats(mut self, formats: Vec<ap::GpuFormat>) -> Self {
        self.gpu_formats.clear();
        for mut f in formats {
            if !self.gpu_formats.iter().any(|g| g.format == f.format) {
                f.layouts.truncate(ap::MAX_GPU_LAYOUTS);
                self.gpu_formats.push(f);
            }
        }
        self
    }

    /// The session with its theme and accessibility settings kept from before.
    pub fn with_records(mut self, theme: pw_proto::common::Theme, settings: pw_proto::common::AccessibilitySettings) -> Self {
        self.theme = theme;
        self.settings = settings;
        self
    }

    /// The session pulling files devices offer into folders under `root`
    /// (absolute: the storage port's; draft 47) when apps paste them.
    /// Without it, a device's file list is passed on as it offered it.
    pub fn with_transfers(mut self, root: impl Into<String>, limits: pw_files::Limits) -> Self {
        self.files = Some(pw_files::Files::new(root, limits));
        self
    }

    /// The session serving apps' copied files to devices that paste them
    /// (draft 48): their paths are offered as a file list, walked and read
    /// by the storage port ([`Effect::Serve`]).
    pub fn with_file_serving(mut self) -> Self {
        self.serving = Some(Default::default());
        self
    }

    /// The session with the capability grants kept from before.
    pub fn with_permissions(mut self, permissions: Permissions) -> Self {
        self.permissions = permissions;
        self
    }

    /// The session admitting only the devices `identity` knows (or pairs).
    pub fn with_identity(mut self, identity: Identity) -> Self {
        self.identity = Some(identity);
        self
    }

    /// The secret key activation tokens are derived from: 32 bytes from the
    /// operating system's random source (the default, zeros, is for tests).
    pub fn with_token_key(mut self, key: [u8; 32]) -> Self {
        self.token_key = key;
        self
    }

    /// Handles an event at the time last given to [`Self::handle_at`].
    pub fn handle(&mut self, event: Event) -> Vec<Effect> {
        self.handle_at(event, self.now)
    }

    /// Handles an event that happened at `now` (microseconds, any monotonic
    /// clock; it only ever moves forward).
    pub fn handle_at(&mut self, event: Event, now: u64) -> Vec<Effect> {
        let mut out = Vec::new();
        self.handle_into(event, now, &mut out);
        out
    }

    /// [`Self::handle_at`], appending the effects to `out`: a shell that
    /// drains and reuses one list allocates none per event.
    pub fn handle_into(&mut self, event: Event, now: u64, out: &mut Vec<Effect>) {
        self.now = self.now.max(now);
        self.expire_grants(out);
        self.drag_idle(out);
        self.close_silent(out);
        self.on_event(event, out);
        self.driver_check(out);
        // Whoever drives now, and whichever streams are open: who captures.
        self.microphone_route(out);
        self.notices_route(out);
        self.in_control_route(out);
        // Requests waiting for a decision: the prompt shows them.
        self.prompt_update(None, out);
        let next = self.next_refresh();
        if let Some(at) = next
            && next != self.wake
        {
            out.push(Effect::WakeAt(at));
        }
        self.wake = next;
    }

    /// The earliest refresh band due later than now.
    fn next_refresh(&self) -> Option<u64> {
        let refresh = self.viewers.values().flat_map(|v| v.windows.values()).filter_map(|w| w.encoder.refresh_at());
        refresh
            .chain(self.captures.next_due())
            .chain(self.in_control_due())
            .chain(self.permissions.next_end())
            .chain(self.viewers.values().filter(|v| !v.greeted && !v.control).map(|v| v.connected_at + HELLO_WITHIN_US))
            .chain(self.non_visual_due())
            .filter(|&at| at > self.now)
            .min()
    }

    /// When a non-visual viewer next takes commits waiting for it (draft 42).
    fn non_visual_due(&self) -> impl Iterator<Item = u64> + '_ {
        let waiting = |v: &Viewer<V::Encoder>| {
            v.windows.iter().any(|(id, vw)| !v.hidden.contains(id) && self.windows.get(*id).is_some_and(|w| w.commits > vw.commit))
        };
        self.viewers.values().filter(move |v| v.greeted && v.non_visual && v.flow_open && !v.all_hidden && waiting(v)).map(|v| v.paced_at)
    }

    fn on_event(&mut self, event: Event, out: &mut Vec<Effect>) {
        match event {
            Event::AppConnected(app) | Event::SystemAppConnected(app)
                if !self.apps.contains_key(&app) && self.apps.len() >= self.limits.apps =>
            {
                out.push(Effect::CloseApp(app, format!("more than {} apps", self.limits.apps)));
            }
            Event::AppConnected(app) => {
                self.apps.insert(app, App::default());
            }
            Event::SystemAppConnected(app) => {
                self.apps.insert(app, App { system: true, ..App::default() });
            }
            Event::AppProgram(app, program) => {
                if let Some(a) = self.apps.get_mut(&app).filter(|a| !a.greeted) {
                    a.program = program.chars().take(pw_permissions::MAX_PROGRAM).collect();
                }
            }
            Event::FromApp(app, msg) => self.on_app(app, msg, out),
            Event::AppGone(app) => self.drop_app(app, out),
            Event::ViewerConnected(viewer) => {
                if !self.viewers.contains_key(&viewer) && self.viewers.len() >= self.limits.viewers {
                    out.push(Effect::CloseViewer(viewer, format!("more than {} viewers", self.limits.viewers)));
                    return;
                }
                self.viewers.insert(
                    viewer,
                    Viewer {
                        connected_at: self.now,
                        greeted: false,
                        control: false,
                        held: Vec::new(),
                        sizes: BTreeMap::new(),
                        hidden: Default::default(),
                        all_hidden: false,
                        device: None,
                        view_only: false,
                        dark: None,
                        desktop: false,
                        seat: 0,
                        seat_name: String::new(),
                        can_share: false,
                        passes: vp::PassedBuffers::default(),
                        shared: false,
                        lossy: false,
                        non_visual: false,
                        paced_at: 0,
                        joining: Default::default(),
                        screen_reader: false,
                        audio_always: false,
                        listening: false,
                        active: 0,
                        flow_open: true,
                        path: PathNow::default(),
                        keyboard: None,
                        tiles: None,
                        input: Reorder::new(1),
                        log: InputLog::default(),
                        windows: BTreeMap::new(),
                    },
                );
            }
            Event::FromViewer(viewer, msg) => self.on_viewer(viewer, msg, out),
            Event::ViewerDevice { viewer, key } => {
                if let Some(v) = self.viewers.get_mut(&viewer) {
                    v.device = key;
                }
            }
            Event::ViewerShares(viewer) => {
                if let Some(v) = self.viewers.get_mut(&viewer) {
                    v.can_share = true;
                }
            }
            Event::ViewerGone(viewer) => self.remove_viewer(viewer, out),
            Event::ViewerFlow { viewer, open } => {
                if let Some(v) = self.viewers.get_mut(&viewer) {
                    v.flow_open = open;
                    if open {
                        self.pump(out);
                    }
                }
            }
            Event::ViewerPath { viewer, path } => {
                if let Some(v) = self.viewers.get_mut(&viewer) {
                    v.path = path;
                }
            }
            Event::Wake => {
                self.captures_due(out);
                self.pump(out);
            }
            Event::Served(served) => {
                let mut serve = Vec::new();
                if let Some(s) = &mut self.serving {
                    s.served(served, &mut serve);
                }
                self.deliver_serving(serve, out);
            }
        }
    }

    fn on_app(&mut self, app: AppId, msg: ap::AppMessage, out: &mut Vec<Effect>) {
        let Some(state) = self.apps.get_mut(&app) else { return };
        if !state.greeted {
            match msg {
                ap::AppMessage::Hello { version, app_id } if (OLDEST_APP_VERSION..=VERSION).contains(&version) => {
                    state.greeted = true;
                    state.version = version;
                    state.app_id = app_id;
                    out.push(Effect::ToApp(app, ap::HostMessage::Welcome { version, gpu_formats: self.gpu_formats.clone() }));
                    self.app_greeted(app, out);
                    if self.apps.get(&app).is_some_and(|a| a.system) {
                        self.prompt_update(Some(app), out);
                        self.capture_picks_to(app, out);
                    }
                }
                ap::AppMessage::Hello { version, .. } => {
                    self.close_app(app, format!("protocol draft {version} isn't one of {OLDEST_APP_VERSION} to {VERSION}"), out)
                }
                _ => self.close_app(app, "the first message must be Hello".into(), out),
            }
            return;
        }
        let result = match msg {
            ap::AppMessage::Hello { .. } => Err("Hello sent twice".to_string()),
            ap::AppMessage::CreateWindow(mut new) => {
                if new.app_id.is_empty() {
                    new.app_id = state.app_id.clone();
                }
                self.windows.create(app, new).map(|id| self.announce(id, out)).map_err(|e| e.to_string())
            }
            ap::AppMessage::SetTitle { window, title } => self
                .windows
                .set_title(app, window, title.clone())
                .map(|id| self.to_viewers_of(id, out, |_| vp::HostMessage::WindowTitle { window: id, title: title.clone() }))
                .map_err(|e| e.to_string()),
            ap::AppMessage::Commit(commit) => match self.windows.commit(app, &mut self.shared, &commit) {
                Ok(committed) => {
                    let id = committed.id;
                    let whole = commit.whole.as_ref().and_then(ap::Source::buffer);
                    if whole.is_some() || commit.regions.iter().any(|r| r.source.buffer().is_some()) {
                        let number = self.windows.get(id).map_or(0, |w| w.commits);
                        if whole.is_some() && self.whole_owed(id) >= HELD_BUFFERS {
                            // Past the bound: copied now, released with the commits before it.
                            self.take_in(id, out);
                            self.owe(id, number, None);
                        } else {
                            self.owe(id, number, whole);
                        }
                    }
                    self.release(id, out);
                    let changed = if self.captures.idle() {
                        None
                    } else {
                        self.windows.iter().find(|w| w.app == app && w.local == commit.window).map(|w| w.id)
                    };
                    if let Some(id) = changed {
                        self.captured_window_changed(id, out);
                    }
                    self.pump(out);
                    Ok(())
                }
                Err(e) => Err(e.to_string()),
            },
            // The transport took the handles when the message arrived. A GPU
            // buffer must be one the host said it reads.
            ap::AppMessage::AddBuffer { gpu: Some(g), .. }
                if !self.gpu_formats.iter().any(|f| f.format == g.format && f.layouts.contains(&g.layout)) =>
            {
                Err(format!("a GPU buffer in {:?} with layout {:#x}, which the host didn't offer", g.format, g.layout))
            }
            ap::AppMessage::AddBuffer { .. } => Ok(()),
            ap::AppMessage::RemoveBuffer { buffer } => {
                // A held picture in it is copied in first (draft 38).
                let holding: Vec<WindowId> = self
                    .windows
                    .iter()
                    .filter(|w| w.app == app && w.held.as_ref().is_some_and(|h| h.whole.buffer() == Some(buffer)))
                    .map(|w| w.id)
                    .collect();
                for id in holding {
                    self.take_in(id, out);
                }
                // Viewers it was passed to let it go (draft 38).
                self.unpass(app, buffer, out);
                self.release_all(out);
                out.push(Effect::ForgetBuffer(app, buffer));
                Ok(())
            }
            ap::AppMessage::A11yUpdate { window, update, input_serial } => {
                self.a11y_update(app, window, update, input_serial, out);
                Ok(())
            }
            ap::AppMessage::DestroyWindow { window } => self
                .windows
                .destroy(app, window)
                .map(|gone| {
                    for w in gone {
                        // What it owes is released uncopied.
                        for _ in 0..self.forgive(w.id) {
                            out.push(Effect::ToApp(app, ap::HostMessage::CommitCopied { window: w.local }));
                        }
                        self.window_removed(w.id, out);
                    }
                })
                .map_err(|e| e.to_string()),
            ap::AppMessage::AudioOpen(open) => self.audio_open(app, open, out),
            ap::AppMessage::AudioData { stream, pts_us, samples } => self.audio_data(app, stream, pts_us, &samples, out),
            ap::AppMessage::MicrophoneOpen { stream } => self.microphone_open(app, stream, out),
            ap::AppMessage::DecideCapability { app_id, capability, granted, scope } => {
                self.decided_by_app(app, &app_id, capability, granted, &scope, out)
            }
            ap::AppMessage::RegisterShortcut { id, code, modifiers, .. } => {
                self.register_shortcut(app, id, code, modifiers, out);
                Ok(())
            }
            ap::AppMessage::CaptureOpen { stream, desktop } => self.capture_open(app, stream, desktop, out),
            ap::AppMessage::Notify { id, summary, body, urgency } => {
                self.notify(app, id, summary, body, urgency, out);
                Ok(())
            }
            // The desktop's theme switcher: without the grant, ignored.
            ap::AppMessage::SetTheme(theme) => {
                if self.permissions.granted(asker(&self.apps, app), Capability::Theme) {
                    self.set_theme(*theme, out);
                }
                Ok(())
            }
            ap::AppMessage::CloseNotification { id } => {
                self.close_notification(app, id, out);
                Ok(())
            }
            ap::AppMessage::A11yWatch { on } => {
                self.a11y_watch(app, on, out);
                Ok(())
            }
            ap::AppMessage::A11yActOn { window, action } => {
                self.a11y_act_on(app, window, action, out);
                Ok(())
            }
            ap::AppMessage::HostControl(request) => {
                self.app_control(app, request, out);
                Ok(())
            }
            ap::AppMessage::CaptureClose { stream } => {
                self.capture_close(app, stream);
                Ok(())
            }
            ap::AppMessage::CapturePicked { request, window, desktop } => self.capture_picked(app, request, window, desktop, out),
            ap::AppMessage::UnregisterShortcut { id } => {
                self.unregister_shortcut(app, id);
                Ok(())
            }
            ap::AppMessage::MicrophoneClose { stream } => {
                self.microphone_close(app, stream);
                Ok(())
            }
            ap::AppMessage::AudioClose { stream } => match self.streams.iter().find(|(_, s)| s.app == app && s.local == stream) {
                Some((&id, _)) => {
                    self.streams.remove(&id);
                    self.to_greeted_viewers(out, |_| vp::HostMessage::AudioEnd { stream: id });
                    Ok(())
                }
                None => Err(format!("audio stream {stream} isn't open")),
            },
            other => self.app_v0(app, other, out),
        };
        if let Err(reason) = result {
            self.close_app(app, reason, out);
        }
    }

    fn on_viewer(&mut self, viewer: ViewerId, msg: vp::ViewerMessage, out: &mut Vec<Effect>) {
        let Some(state) = self.viewers.get_mut(&viewer) else { return };
        if state.control {
            match msg {
                vp::ViewerMessage::Control(request) => self.control_request(viewer, request, out),
                _ => self.close_viewer(viewer, "a control client sends only control requests".into(), out),
            }
            return;
        }
        if !state.greeted {
            // Device identity: only known devices (or ones pairing now) get in.
            let mut own_seat = None;
            if let vp::ViewerMessage::Hello { own_seat: true, name, .. } = &msg {
                own_seat = Some(name.clone());
            }
            if let (vp::ViewerMessage::Hello { version: VERSION, name, proof, code, .. }, Some(identity)) = (&msg, self.identity.as_mut()) {
                match identity.admit(state.device.as_ref(), proof, code, name, self.now) {
                    Ok(admitted) => {
                        state.view_only = admitted.role == Role::View;
                        if admitted.paired {
                            out.push(Effect::StoreDevices(identity.devices().to_vec()));
                        }
                    }
                    Err(refusal) => return self.close_viewer(viewer, refusal.to_string(), out),
                }
            }
            let Some(state) = self.viewers.get_mut(&viewer) else { return };
            match msg {
                vp::ViewerMessage::Hello { version: VERSION, control: true, .. } => {
                    state.control = true;
                    out.push(Effect::ToViewer(viewer, vp::HostMessage::Welcome { version: VERSION }));
                }
                vp::ViewerMessage::Hello { version: VERSION, tiles, shared_pictures, passed_buffers, lossy_frames, non_visual, .. } => {
                    state.greeted = true;
                    state.lossy = lossy_frames;
                    // Non-visual: no pictures of any kind, and trees whether or
                    // not it says its screen reader runs.
                    state.non_visual = non_visual;
                    state.screen_reader = non_visual;
                    // Shared pictures, and apps' buffers, only where the transport carries memory.
                    state.shared = shared_pictures && state.can_share && !non_visual;
                    // Apps' buffers too, where shared pictures follow them (a
                    // picture the viewer may not have read whole needs a whole one).
                    state.passes = passed_buffers.filter(|_| state.shared).unwrap_or_default();
                    // Another person: a seat of its own, while there's one free
                    // (past MAX_SEATS, or watching only, it shares seat 0).
                    let taken: Vec<u32> = self.viewers.values().map(|v| v.seat).filter(|&s| s != 0).collect();
                    let free = (1..=ap::MAX_SEATS as u32).find(|s| !taken.contains(s));
                    let Some(state) = self.viewers.get_mut(&viewer) else { return };
                    if let (Some(name), Some(seat), false) = (own_seat, free, state.view_only) {
                        state.seat = seat;
                        state.seat_name = name;
                    }
                    // Its tile cache: frames may refer to what it holds from the first.
                    state.tiles = tiles.map(|t| {
                        let mut index = pw_frame::tiles::TileIndex::new(t.slots);
                        for (slot, hash) in t.held {
                            index.offer(slot, hash);
                        }
                        index
                    });
                    out.push(Effect::ToViewer(viewer, vp::HostMessage::Welcome { version: VERSION }));
                    // Every window, but system clients' only for whoever answers them.
                    for w in self.windows.iter() {
                        let system = self.apps.get(&w.app).is_some_and(|a| a.system);
                        if !system || self.answered_by == Some(viewer) {
                            state.windows.insert(w.id, ViewerWindow::default());
                            out.push(Effect::ToViewer(viewer, window_added(w, system)));
                        }
                    }
                    if state.non_visual {
                        self.whole_trees(viewer, out);
                    }
                    for s in self.streams.values() {
                        out.push(Effect::ToViewer(viewer, vp::HostMessage::AudioStart(s.start.clone())));
                    }
                    self.viewer_greeted(viewer, out);
                    if self.viewers.get(&viewer).is_some_and(|v| v.seat != 0) {
                        self.seats_changed(out);
                    }
                    // Attaching counts as using it: it drives until another viewer is used.
                    self.take_over(viewer, out);
                    self.pump(out);
                }
                vp::ViewerMessage::Hello { version, .. } => {
                    self.close_viewer(viewer, format!("protocol draft {version} isn't {VERSION}"), out)
                }
                _ => self.close_viewer(viewer, "the first message must be Hello".into(), out),
            }
            return;
        }
        // A device that may only watch acts on nothing: its input, sizes,
        // closes, clipboard, records and layout are dropped, and its control
        // requests refused.
        if state.view_only
            && !matches!(
                msg,
                vp::ViewerMessage::Hello { .. }
                    | vp::ViewerMessage::FrameAck { .. }
                    | vp::ViewerMessage::ScreenReader { .. }
                    | vp::ViewerMessage::AudioPreference { .. }
                    | vp::ViewerMessage::A11yGeometry { .. }
                    | vp::ViewerMessage::WindowShown { .. }
                    // Answered with an error (control_request).
                    | vp::ViewerMessage::Control(_)
            )
        {
            return;
        }
        // Nothing acts on a window it wasn't shown (system clients' windows
        // are shown only to whoever answers them).
        if let Some(window) = names_window(&msg)
            && self.windows.get(window).is_some()
            && !state.windows.contains_key(&window)
        {
            return;
        }
        match msg {
            vp::ViewerMessage::Hello { .. } => self.close_viewer(viewer, "Hello sent twice".into(), out),
            vp::ViewerMessage::Input(input) => {
                // Keyboard focus (draft 37) is the desktop's, not the user's
                // act: desktops focus new windows by themselves, so a viewer
                // that isn't driving takes nothing over with it, and its
                // focus is dropped.
                let focus = matches!(input.event, pw_proto::common::InputEvent::KeyboardFocus { .. });
                // A viewer with a seat of its own doesn't take the session over.
                if state.seat == 0 && self.driver() != Some(viewer) && !focus {
                    self.take_over(viewer, out);
                }
                let driving = self.driver() == Some(viewer);
                let Some(state) = self.viewers.get_mut(&viewer) else { return };
                // A copy too far ahead is dropped (Pushed::TooFarAhead): its
                // stream copy comes in order.
                let shortcuts = &mut self.shortcuts;
                state.input.push(input.seq, input, |_, input| {
                    // A global shortcut goes to its app instead of the window.
                    match shortcuts.take(&input.event) {
                        Some(Some((app, id))) => return out.push(Effect::ToApp(app, ap::HostMessage::ShortcutActivated { id })),
                        Some(None) => return,
                        None => {}
                    }
                    let Some(window) = self.windows.get(input.window) else { return };
                    let focus = matches!(input.event, pw_proto::common::InputEvent::KeyboardFocus { .. });
                    if focus && state.seat == 0 && !driving {
                        return;
                    }
                    self.last_serial += 1;
                    state.log.record(self.last_serial, input.seq);
                    // Activation tokens need the user's own recent input.
                    if !focus {
                        if self.recent_input.len() == v0::RECENT_INPUTS {
                            self.recent_input.pop_front();
                        }
                        self.recent_input.push_back((self.last_serial, viewer, self.now));
                    }
                    track_held(&mut state.held, input.window, &input.event);
                    let msg =
                        ap::HostMessage::Input { window: window.local, serial: self.last_serial, event: input.event, seat: state.seat };
                    out.push(Effect::ToApp(window.app, msg));
                });
            }
            vp::ViewerMessage::FrameAck { window, seq } => {
                let Some(vw) = state.windows.get_mut(&window) else { return };
                if seq > vw.sent {
                    return self.close_viewer(viewer, format!("ack for frame {seq} of window {window}, which wasn't sent"), out);
                }
                vw.acked = vw.acked.max(seq);
                // Buffers it has moved on from may be released (draft 38).
                self.release(window, out);
                self.pump(out);
            }
            vp::ViewerMessage::ResizeWindow { window, width, height, states, scale } => {
                if !(1..=MAX_DIMENSION).contains(&width) || !(1..=MAX_DIMENSION).contains(&height) {
                    return self.close_viewer(viewer, format!("window size {width}x{height} is out of range"), out);
                }
                if !SCALES.contains(&scale) {
                    return self.close_viewer(viewer, format!("scale {scale} is out of range"), out);
                }
                // The driving viewer sizes windows; the others scale its pictures
                // until they drive (their sizes are kept for then).
                if self.windows.get(window).is_none() {
                    return;
                }
                let size = Size { width, height, scale, states };
                state.sizes.insert(window, size);
                if self.driver() == Some(viewer) {
                    self.apply_size(window, size, out);
                }
            }
            vp::ViewerMessage::Microphone(packet) => self.microphone_packet(viewer, packet, out),
            vp::ViewerMessage::NotificationAnswered { notification, activated } => {
                self.notification_answered(viewer, notification, activated, out)
            }
            vp::ViewerMessage::DeviceAppearance { dark } => {
                state.dark = Some(dark);
                self.follow_device(viewer, out);
            }
            vp::ViewerMessage::WindowShown { window: 0, shown } => {
                state.all_hidden = !shown;
                if shown {
                    state.hidden.clear();
                    self.pump(out);
                }
            }
            vp::ViewerMessage::WindowShown { window, shown } => {
                if self.windows.get(window).is_none() {
                    return;
                }
                if shown {
                    state.hidden.remove(&window);
                    self.pump(out);
                } else {
                    state.hidden.insert(window);
                }
            }
            vp::ViewerMessage::CloseWindow { window } => {
                if let Some(w) = self.windows.get(window) {
                    out.push(Effect::ToApp(w.app, ap::HostMessage::CloseRequested { window: w.local }));
                }
            }
            vp::ViewerMessage::ScreenReader { active } => {
                // Trees flow only while the viewer's own screen reader runs
                // (always, to a non-visual viewer); it starts from whole trees.
                let active = active || state.non_visual;
                let started = active && !state.screen_reader;
                state.screen_reader = active;
                if started {
                    self.whole_trees(viewer, out);
                }
            }
            vp::ViewerMessage::AudioPreference { always } => {
                state.audio_always = always;
                self.route_audio(out);
            }
            vp::ViewerMessage::A11yAction { window, action } => {
                // Only nodes the tree has: the app needn't trust viewers' ids.
                // (A window it wasn't shown was dropped above.)
                let known = self.trees.get(&window).is_some_and(|t| t.get(action.node()).is_some());
                if let (true, Some(w)) = (known, self.windows.get(window)) {
                    out.push(Effect::ToApp(w.app, ap::HostMessage::A11yAction { window: w.local, action }));
                }
            }
            other => self.viewer_v0(viewer, other, out),
        }
    }

    /// Sends `viewer` the whole tree of each window it has that has one.
    fn whole_trees(&self, viewer: ViewerId, out: &mut Vec<Effect>) {
        let Some(state) = self.viewers.get(&viewer) else { return };
        for (&id, tree) in self.trees.iter().filter(|(id, t)| !t.is_empty() && state.windows.contains_key(id)) {
            let seq = self.tree_seq.get(&id).copied().unwrap_or(0);
            out.push(Effect::ToViewer(viewer, vp::HostMessage::A11yUpdate { window: id, update: tree.snapshot(), input_seq: 0, seq }));
        }
    }

    /// The viewer the user is driving: the greeted one sharing seat 0 used
    /// last, or with none, the one with a seat of its own used last.
    fn driver(&self) -> Option<ViewerId> {
        let greeted = || self.viewers.iter().filter(|(_, v)| v.greeted);
        greeted()
            .filter(|(_, v)| v.seat == 0)
            .max_by_key(|(_, v)| v.active)
            .or_else(|| greeted().max_by_key(|(_, v)| v.active))
            .map(|(&id, _)| id)
    }

    /// The seats besides seat 0 (draft 29), told to every app.
    fn seats_changed(&mut self, out: &mut Vec<Effect>) {
        let msg = ap::HostMessage::SeatsChanged(self.seats());
        self.to_greeted_apps(out, msg);
    }

    /// Bound: MAX_SEATS (one per viewer with a seat of its own).
    pub(crate) fn seats(&self) -> Vec<ap::Seat> {
        let mut seats: Vec<ap::Seat> =
            self.viewers.values().filter(|v| v.seat != 0).map(|v| ap::Seat { id: v.seat, name: v.seat_name.clone() }).collect();
        seats.sort_by_key(|s| s.id);
        seats
    }

    /// Tells each viewer whose part in audio changed: the driver plays it, as
    /// does any viewer that asked to always. A viewer that stops listening
    /// drops what it had queued.
    fn route_audio(&mut self, out: &mut Vec<Effect>) {
        let driver = self.driver();
        for (&id, state) in self.viewers.iter_mut().filter(|(_, v)| v.greeted) {
            let listening = Some(id) == driver || state.audio_always;
            if listening != state.listening {
                state.listening = listening;
                out.push(Effect::ToViewer(id, vp::HostMessage::AudioRouting { listening }));
            }
        }
    }

    fn audio_open(&mut self, app: AppId, open: ap::AudioOpen, out: &mut Vec<Effect>) -> Result<(), String> {
        if self.streams.values().any(|s| s.app == app && s.local == open.stream) {
            return Err(format!("audio stream {} is already open", open.stream));
        }
        let (per_app, total) = (self.limits.streams_per_app, self.limits.streams);
        if self.streams.values().filter(|s| s.app == app).count() >= per_app {
            return Err(format!("this app already has {per_app} audio streams open"));
        }
        if self.streams.len() >= total {
            return Err(format!("the session already has {total} audio streams open"));
        }
        let encoder = self.audio.encoder(open.rate, open.channels).map_err(|e| e.to_string())?;
        self.last_stream += 1;
        let id = self.last_stream;
        let window =
            if open.window == 0 { 0 } else { self.windows.iter().find(|w| w.app == app && w.local == open.window).map_or(0, |w| w.id) };
        let start =
            vp::AudioStart { stream: id, window, rate: open.rate, channels: open.channels, codec: vp::AudioCodec::Opus, name: open.name };
        self.to_greeted_viewers(out, |_| vp::HostMessage::AudioStart(start.clone()));
        let packetizer = Packetizer::new(open.rate, open.channels);
        self.streams.insert(id, Stream { app, local: open.stream, start, packetizer, encoder, seq: 0 });
        Ok(())
    }

    /// Cuts the samples into packets, encoding each once for every listener.
    fn audio_data(
        &mut self,
        app: AppId,
        stream: ap::AudioStream,
        pts_us: u64,
        samples: &[u8],
        out: &mut Vec<Effect>,
    ) -> Result<(), String> {
        let Self { streams, viewers, pcm, packet, packets, listeners, .. } = self;
        let Some((&id, s)) = streams.iter_mut().find(|(_, s)| s.app == app && s.local == stream) else {
            return Err(format!("audio stream {stream} isn't open"));
        };
        if !samples.len().is_multiple_of(4 * s.start.channels as usize) {
            return Err("audio samples aren't whole frames of f32".into());
        }
        pcm.clear();
        pcm.extend(samples.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)));
        listeners.clear();
        listeners.extend(viewers.iter().filter(|(_, v)| v.greeted && v.listening).map(|(&id, _)| id));
        let Stream { packetizer, encoder, seq, .. } = s;
        packetizer.push(pts_us, pcm, |pts, frame| {
            *seq += 1;
            if listeners.is_empty() || encoder.encode(frame, packet).is_err() {
                return;
            }
            let data = packets.carve(packet);
            for &viewer in listeners.iter() {
                let packet = vp::AudioPacket { stream: id, seq: *seq, pts_us: pts, data: data.clone() };
                out.push(Effect::DatagramToViewer(viewer, vp::HostDatagram::Audio(packet)));
            }
        });
        Ok(())
    }

    /// Sends what frames viewers have room for, then keeps the pictures
    /// lagging viewers pin within bounds.
    fn pump(&mut self, out: &mut Vec<Effect>) {
        self.send_frames(out);
        if self.let_go_of_lagging() {
            // Encoders that let go send their window afresh, if they can now.
            self.send_frames(out);
        }
    }

    /// Keeps the pictures encoders pin within [`Limits::lagging_bytes`]: past
    /// it, resets encoders (viewers not taking frames first, then the
    /// largest) until within. True if it reset any.
    fn let_go_of_lagging(&mut self) -> bool {
        let Self { windows, viewers, limits, .. } = self;
        let pinned = |vw: &ViewerWindow<V::Encoder>, id: WindowId| {
            windows.get(id).and_then(|w| w.picture.as_ref()).map_or(0, |p| vw.encoder.pinned_bytes(&p.pixels))
        };
        let mut total: usize = viewers.values().flat_map(|v| v.windows.iter()).map(|(&id, vw)| pinned(vw, id)).sum();
        let mut reset = false;
        while total > limits.lagging_bytes {
            // The encoder to let go: a stalled viewer's before a moving one's, then the most bytes.
            let mut worst: Option<((bool, usize), ViewerId, WindowId)> = None;
            for (&viewer, state) in viewers.iter() {
                for (&id, vw) in &state.windows {
                    let stalled = !state.flow_open || vw.sent - vw.acked >= MAX_UNACKED;
                    let key = (stalled, pinned(vw, id));
                    if key.1 > 0 && worst.is_none_or(|(k, _, _)| key > k) {
                        worst = Some((key, viewer, id));
                    }
                }
            }
            let Some(((_, bytes), viewer, id)) = worst else { break };
            if let Some(vw) = viewers.get_mut(&viewer).and_then(|v| v.windows.get_mut(&id)) {
                vw.encoder.reset();
                // Its picture goes again, whole.
                vw.commit = 0;
            }
            total -= bytes;
            reset = true;
        }
        reset
    }

    /// Copies a window's held picture into its model (draft 38), releasing
    /// the app's buffer; an app whose buffer no longer holds it is closed.
    pub(crate) fn take_in(&mut self, id: WindowId, out: &mut Vec<Effect>) {
        let Some(w) = self.windows.get(id) else { return };
        let app = w.app;
        match self.windows.take_in(&mut self.shared, id) {
            Ok(true) => self.release(id, out),
            Ok(false) => {}
            Err(e) => self.close_app(app, e.to_string(), out),
        }
    }

    /// Takes in the held pictures some viewer is about to be sent.
    fn take_in_for_viewers(&mut self) -> Option<WindowId> {
        let windows = &self.windows;
        self.viewers.values().filter(|v| v.greeted && v.flow_open && !v.all_hidden && !v.non_visual).find_map(|state| {
            state
                .windows
                .iter()
                .find(|&(&id, vw)| {
                    windows.get(id).and_then(|w| w.held.as_ref()).is_some_and(|h| !h.passed)
                        && !state.hidden.contains(&id)
                        && vw.sent - vw.acked < MAX_UNACKED
                        && (!state.shared || vw.slots.iter().any(|s| s.frame <= vw.acked))
                })
                .map(|(&id, _)| id)
        })
    }

    /// Sends each greeted viewer whatever frames it has room for: new
    /// pictures first, then the next band of any lossless refresh that's due.
    fn send_frames(&mut self, out: &mut Vec<Effect>) {
        // Held pictures (draft 38) go to viewers as they are where all of them
        // take apps' buffers; else they're copied in, only for a viewer about
        // to be sent them.
        let Self { windows, viewers, shared, .. } = self;
        windows.set_passed(|w| passed::passes_through(viewers, shared, w));
        while let Some(id) = self.take_in_for_viewers() {
            self.take_in(id, out);
        }
        let Self { windows, viewers, taken, compressor, scratch, video, mode, now, limits, shared: memory, .. } = self;
        let now = *now;
        // Video encoders: idle ones let go, the rest counted against the limit.
        let mut video_encoders = 0;
        for vw in viewers.values_mut().flat_map(|v| v.windows.values_mut()) {
            vw.encoder.release_idle(now);
            video_encoders += usize::from(vw.encoder.has_video_encoder());
        }
        for (&viewer, state) in viewers.iter_mut().filter(|(_, v)| v.greeted && v.flow_open) {
            if state.non_visual {
                // No pictures: each window's newest commit taken at a
                // display's pace, never copied or encoded.
                if now < state.paced_at {
                    continue;
                }
                let mut took = false;
                for (&id, vw) in state.windows.iter_mut() {
                    let Some(window) = windows.get(id) else { continue };
                    if state.all_hidden || state.hidden.contains(&id) || window.commits <= vw.commit {
                        continue;
                    }
                    vw.commit = window.commits;
                    took = true;
                    let last_taken = taken.entry(id).or_default();
                    if *last_taken < window.commits {
                        *last_taken = window.commits;
                        out.push(Effect::ToApp(window.app, ap::HostMessage::FrameDone { window: window.local }));
                    }
                }
                if took {
                    state.paced_at = now + NON_VISUAL_PACE_US;
                }
                continue;
            }
            for (&id, vw) in state.windows.iter_mut() {
                // A window it can't show gets nothing (and its commits aren't taken for it).
                if state.all_hidden || state.hidden.contains(&id) {
                    continue;
                }
                let Some(window) = windows.get(id) else { continue };
                if let Some(held) = window.held.as_ref().filter(|h| h.passed) {
                    // Draft 38: the app's own buffer, passed as it is; nothing copied.
                    let (buffer, at, gpu) = match held.whole {
                        ap::Source::Shared { buffer, offset, stride } => (buffer, vp::PassedAt::Memory { offset, stride }, false),
                        ap::Source::Gpu { buffer, x, y } => (buffer, vp::PassedAt::Gpu { x, y }, true),
                        ap::Source::Inline(_) => continue,
                    };
                    // Fewer pictures in use than copies in flight: the app's buffers
                    // are what's held. The picture waits, and its FrameDone with it,
                    // so an app that waits for them slows to the viewer's pace; those
                    // it draws meanwhile replace it, released uncopied.
                    if held.commit <= vw.commit || vw.showing.count(vw.acked) >= passed::PASSED_IN_FLIGHT {
                        continue;
                    }
                    // Its slot for the buffer, else a free one (empty, or one it's done with).
                    let slot = vw.passed.iter().position(|s| s.buffer == Some(buffer)).or_else(|| {
                        vw.passed.iter().position(|s| s.buffer.is_none()).or_else(|| vw.passed.iter().position(|s| !s.in_use(vw.acked)))
                    });
                    let Some(slot) = slot else { continue };
                    if vw.passed[slot].buffer != Some(buffer) {
                        let kind = if gpu {
                            // Gone from the app's buffers: not passed (the app's
                            // RemoveBuffer is on its way).
                            let Some(desc) = memory.gpu_buffer(window.app, buffer) else { continue };
                            vp::PassedKind::Gpu(desc)
                        } else {
                            vp::PassedKind::Memory
                        };
                        vw.passed[slot] = passed::PassedSlot { buffer: Some(buffer), named: 0, gpu };
                        let msg = vp::HostMessage::PassedBuffer { window: id, slot: slot as u32, kind };
                        out.push(Effect::PassBuffer { viewer, app: window.app, buffer, msg });
                    }
                    let pw_windows::Meta { width, height, format, scale, input_serial, pts_us } = held.meta;
                    // The rows changed since its previous frame, within the picture.
                    let rows = match windows.rows_since(id, vw.commit) {
                        Some(mut rows) => {
                            rows.retain_mut(|r| {
                                r.last = r.last.min(height - 1);
                                r.first < height
                            });
                            rows
                        }
                        None => vec![vp::RowRun { first: 0, last: height - 1 }],
                    };
                    vw.sent += 1;
                    vw.commit = held.commit;
                    vw.last = None;
                    vw.passed[slot].named = vw.sent;
                    vw.showing.sent(vw.sent, held.commit, gpu);
                    out.push(Effect::ToViewer(
                        viewer,
                        vp::HostMessage::Frame(vp::Frame {
                            window: id,
                            seq: vw.sent,
                            width,
                            height,
                            scale,
                            format,
                            input_seq: state.log.seq_at(input_serial),
                            pts_us,
                            update: vp::Update::Passed { slot: slot as u32, at, rows },
                        }),
                    ));
                    let last_taken = taken.entry(id).or_default();
                    if *last_taken < held.commit {
                        *last_taken = held.commit;
                        out.push(Effect::ToApp(window.app, ap::HostMessage::FrameDone { window: window.local }));
                    }
                    continue;
                }
                let Some(picture) = &window.picture else { continue };
                if state.shared {
                    // Shared pictures: into a slot the viewer is done with; nothing encoded.
                    if picture.commit <= vw.commit || vw.sent - vw.acked >= MAX_UNACKED {
                        continue;
                    }
                    let Some(slot) = vw.slots.iter().position(|s| s.frame <= vw.acked) else { continue };
                    let (width, height) = (picture.pixels.width(), picture.pixels.height());
                    let size = u64::from(width) * u64::from(height) * picture.format.bytes_per_pixel() as u64;
                    let held = &mut vw.slots[slot];
                    if held.size < size {
                        held.size = size.next_multiple_of(SLOT_STEP).min(vp::MAX_SHARED_SIZE);
                        held.pixels = None;
                        out.push(Effect::ToViewer(viewer, vp::HostMessage::SharedSlot { window: id, slot: slot as u32, size: held.size }));
                    }
                    // The slot is brought up to the picture; the viewer copies
                    // what changed since the frame before.
                    let write = picture.pixels.changed_since(held.pixels.as_ref());
                    let rows = picture.pixels.changed_since(vw.last.as_ref());
                    vw.sent += 1;
                    vw.commit = picture.commit;
                    held.frame = vw.sent;
                    held.pixels = Some(picture.pixels.clone());
                    vw.last = Some(picture.pixels.clone());
                    let row_bytes = u64::from(width) * picture.format.bytes_per_pixel() as u64;
                    self.copied_into_slots += write.iter().map(|r| u64::from(r.last - r.first + 1) * row_bytes).sum::<u64>();
                    out.push(Effect::SharePicture { viewer, window: id, slot: slot as u32, pixels: picture.pixels.clone(), rows: write });
                    out.push(Effect::ToViewer(
                        viewer,
                        vp::HostMessage::Frame(vp::Frame {
                            window: id,
                            seq: vw.sent,
                            width,
                            height,
                            scale: picture.scale,
                            format: picture.format,
                            input_seq: state.log.seq_at(picture.input_serial),
                            pts_us: picture.pts_us,
                            update: vp::Update::Shared { slot: slot as u32, rows },
                        }),
                    ));
                    let last_taken = taken.entry(id).or_default();
                    if *last_taken < picture.commit {
                        *last_taken = picture.commit;
                        out.push(Effect::ToApp(window.app, ap::HostMessage::FrameDone { window: window.local }));
                    }
                    continue;
                }
                if picture.commit <= vw.commit {
                    // Nothing new: a refresh band, if one is due and few are in flight.
                    let due = vw.encoder.refresh_at().is_some_and(|at| at <= now) && vw.sent - vw.acked < MAX_BANDS_AHEAD;
                    if due
                        && picture.commit == vw.commit
                        && let Some(update) = vw.encoder.refresh_in(scratch, compressor, &state.path, now)
                    {
                        vw.sent += 1;
                        out.push(Effect::ToViewer(
                            viewer,
                            vp::HostMessage::Frame(vp::Frame {
                                window: id,
                                seq: vw.sent,
                                width: picture.pixels.width(),
                                height: picture.pixels.height(),
                                scale: picture.scale,
                                format: picture.format,
                                input_seq: state.log.seq_at(picture.input_serial),
                                pts_us: 0,
                                update,
                            }),
                        ));
                    }
                    continue;
                }
                if vw.sent - vw.acked >= MAX_UNACKED {
                    continue;
                }
                scratch.set_video_room(video_encoders < limits.video_encoders);
                let had_video = vw.encoder.has_video_encoder();
                // Lossy only for a viewer that decodes it, and a picture
                // without transparent parts (video has no alpha).
                let mode = if state.lossy && picture.format != pw_proto::common::PixelFormat::Bgra8888Premultiplied {
                    *mode
                } else {
                    CodecMode::Lossless
                };
                let update =
                    vw.encoder.encode_for_in(scratch, &picture.pixels, compressor, video, mode, &state.path, now, state.tiles.as_mut());
                video_encoders = video_encoders + usize::from(vw.encoder.has_video_encoder()) - usize::from(had_video);
                vw.sent += 1;
                vw.commit = picture.commit;
                out.push(Effect::ToViewer(
                    viewer,
                    vp::HostMessage::Frame(vp::Frame {
                        window: id,
                        seq: vw.sent,
                        width: picture.pixels.width(),
                        height: picture.pixels.height(),
                        scale: picture.scale,
                        format: picture.format,
                        input_seq: state.log.seq_at(picture.input_serial),
                        pts_us: picture.pts_us,
                        update,
                    }),
                ));
                let last_taken = taken.entry(id).or_default();
                if *last_taken < picture.commit {
                    *last_taken = picture.commit;
                    out.push(Effect::ToApp(window.app, ap::HostMessage::FrameDone { window: window.local }));
                }
            }
        }
    }

    fn announce(&mut self, id: WindowId, out: &mut Vec<Effect>) {
        let Some(window) = self.windows.get(id) else { return };
        let system = self.apps.get(&window.app).is_some_and(|a| a.system);
        let added = window_added(window, system);
        let answerer = self.answered_by;
        for (&viewer, state) in self.viewers.iter_mut().filter(|(_, v)| v.greeted) {
            if !system || answerer == Some(viewer) {
                state.windows.insert(id, ViewerWindow::default());
                out.push(Effect::ToViewer(viewer, added.clone()));
            }
        }
    }

    /// Applies an app's change to a window's tree and passes it to viewers
    /// whose screen reader runs, telling each which of its inputs the change
    /// reflects. A change that doesn't hang together drops the window's tree
    /// (viewers get it empty) and asks the app for it whole: a bridge serves
    /// many windows, so its connection stays up.
    ///
    /// Bounded state: a tree may grow only as far as its own limit, its app's
    /// share ([`Limits::a11y_bytes_per_app`]) and the session's
    /// ([`Limits::a11y_bytes`]) allow. A change past one is refused the same
    /// way, except that asking again at once would loop (the whole tree is too
    /// big too): the app is asked at most every [`A11Y_RESYNC_US`], and the
    /// window's changes are ignored until a whole tree that fits arrives.
    fn a11y_update(
        &mut self,
        app: AppId,
        window: ap::LocalWindow,
        update: pw_proto::common::A11yUpdate,
        input_serial: u64,
        out: &mut Vec<Effect>,
    ) {
        let Some(id) = self.windows.iter().find(|w| w.app == app && w.local == window).map(|w| w.id) else { return };
        let now = self.now;
        if let Some(&asked) = self.a11y.refused.get(&id)
            && !update.reset
        {
            // Changes to a tree the host dropped: ignored, but the app hears again in time.
            if now.saturating_sub(asked) >= A11Y_RESYNC_US {
                self.a11y.refused.insert(id, now);
                out.push(Effect::ToApp(app, ap::HostMessage::A11yResync { window }));
            }
            return;
        }
        let tree = self.trees.entry(id).or_default();
        let before = tree.bytes();
        let app_room = self.limits.a11y_bytes_per_app.saturating_sub(self.a11y.per_app.get(&app).copied().unwrap_or(0));
        let session_room = self.limits.a11y_bytes.saturating_sub(self.a11y.total);
        tree.set_max_bytes(pw_a11y::MAX_TREE_BYTES.min(before + app_room).min(before + session_room));
        let focus_before = tree.focus();
        let update = match tree.apply(&update) {
            Ok(()) => {
                self.a11y.refused.remove(&id);
                update
            }
            Err(error) => {
                *tree = Tree::default();
                if !matches!(error, pw_a11y::TreeError::TooManyBytes(_)) {
                    out.push(Effect::ToApp(app, ap::HostMessage::A11yResync { window }));
                } else if self.a11y.refused.get(&id).is_none_or(|&asked| now.saturating_sub(asked) >= A11Y_RESYNC_US) {
                    self.a11y.refused.insert(id, now);
                    out.push(Effect::ToApp(app, ap::HostMessage::A11yResync { window }));
                }
                pw_proto::common::A11yUpdate { reset: true, ..Default::default() }
            }
        };
        self.a11y.set(id, app, tree.bytes());
        let focus = tree.focus();
        let seq = self.tree_seq.entry(id).or_default();
        *seq += 1;
        let seq = *seq;
        // Apps watching trees get it too.
        self.a11y_watched(id, &update, out);
        // Each reader gets a copy, the last the update itself.
        let mut readers = self.viewers.iter().filter(|(_, v)| v.greeted && v.screen_reader && v.windows.contains_key(&id)).peekable();
        let mut update = Some(update);
        while let Some((&viewer, state)) = readers.next() {
            let input_seq = state.log.seq_at(input_serial);
            let update = if readers.peek().is_some() { update.clone() } else { update.take() }.expect("taken by the last reader only");
            out.push(Effect::ToViewer(viewer, vp::HostMessage::A11yUpdate { window: id, update, input_seq, seq }));
            // Focus moves also go as datagrams (see `A11yFocusChanged`).
            if focus != focus_before && focus != 0 {
                let changed = vp::A11yFocusChanged { window: id, node: focus, seq };
                out.push(Effect::DatagramToViewer(viewer, vp::HostDatagram::A11yFocus(changed)));
            }
        }
    }

    fn window_removed(&mut self, id: WindowId, out: &mut Vec<Effect>) {
        self.captures_window_gone(id, out);
        // Watchers hear it went: an empty tree.
        if self.trees.contains_key(&id) {
            self.a11y_watched(id, &pw_proto::common::A11yUpdate { reset: true, ..Default::default() }, out);
        }
        self.taken.remove(&id);
        self.owed.remove(&id);
        self.trees.remove(&id);
        self.a11y.remove(id);
        self.forget_cursor(id);
        self.forget_statuses(id);
        self.tree_seq.remove(&id);
        self.menus.retain(|(w, _), _| *w != id);
        if v0::remove_from_layout(&mut self.layout, id) {
            self.broadcast_layout(out);
        }
        self.to_viewers_of(id, out, |_| vp::HostMessage::WindowRemoved { window: id });
        for state in self.viewers.values_mut() {
            state.windows.remove(&id);
            state.sizes.remove(&id);
            state.hidden.remove(&id);
            state.held.retain(|(w, _)| *w != id);
        }
    }

    /// Sends to the greeted viewers that have window `id`.
    pub(crate) fn to_viewers_of(&self, id: WindowId, out: &mut Vec<Effect>, msg: impl Fn(ViewerId) -> vp::HostMessage) {
        for (&viewer, _) in self.viewers.iter().filter(|(_, v)| v.greeted && v.windows.contains_key(&id)) {
            out.push(Effect::ToViewer(viewer, msg(viewer)));
        }
    }

    /// Who answers system clients' windows (the permission prompt), so the
    /// only viewer shown them: the one the user drives among those that may
    /// act. A view-only device never; a guest with a seat of its own only
    /// while no viewer shares seat 0.
    fn answerer(&self) -> Option<ViewerId> {
        let able = || self.viewers.iter().filter(|(_, v)| v.greeted && !v.view_only);
        able()
            .filter(|(_, v)| v.seat == 0)
            .max_by_key(|(_, v)| v.active)
            .or_else(|| able().max_by_key(|(_, v)| v.active))
            .map(|(&id, _)| id)
    }

    /// If the answerer changed, system clients' windows move to the new one.
    fn answerer_changed(&mut self, out: &mut Vec<Effect>) {
        let now = self.answerer();
        if now == self.answered_by {
            return;
        }
        let before = std::mem::replace(&mut self.answered_by, now);
        let system: Vec<WindowId> = self.windows.iter().filter(|w| self.apps.get(&w.app).is_some_and(|a| a.system)).map(|w| w.id).collect();
        for id in system {
            if let Some(before) = before {
                self.hide_window(before, id, out);
            }
            if let Some(now) = now {
                self.show_window(now, id, out);
            }
        }
    }

    /// Shows window `id` to `viewer` after it attached: the window, all it
    /// has (menus, cursor, statuses, its tree for a screen reader), and its
    /// picture from the next pump.
    fn show_window(&mut self, viewer: ViewerId, id: WindowId, out: &mut Vec<Effect>) {
        let Some(w) = self.windows.get(id) else { return };
        let added = window_added(w, self.apps.get(&w.app).is_some_and(|a| a.system));
        let Some(state) = self.viewers.get_mut(&viewer).filter(|v| v.greeted && !v.windows.contains_key(&id)) else { return };
        state.windows.insert(id, ViewerWindow::default());
        out.push(Effect::ToViewer(viewer, added));
        self.window_state_to(viewer, id, out);
        if self.viewers.get(&viewer).is_some_and(|v| v.screen_reader)
            && let Some(tree) = self.trees.get(&id).filter(|t| !t.is_empty())
        {
            let seq = self.tree_seq.get(&id).copied().unwrap_or(0);
            out.push(Effect::ToViewer(viewer, vp::HostMessage::A11yUpdate { window: id, update: tree.snapshot(), input_seq: 0, seq }));
        }
        self.pump(out);
    }

    /// Takes window `id` away from `viewer` (the window lives on).
    fn hide_window(&mut self, viewer: ViewerId, id: WindowId, out: &mut Vec<Effect>) {
        let Some(state) = self.viewers.get_mut(&viewer) else { return };
        if state.windows.remove(&id).is_some() {
            state.hidden.remove(&id);
            out.push(Effect::ToViewer(viewer, vp::HostMessage::WindowRemoved { window: id }));
        }
    }

    fn to_greeted_viewers(&self, out: &mut Vec<Effect>, msg: impl Fn(ViewerId) -> vp::HostMessage) {
        for (&viewer, _) in self.viewers.iter().filter(|(_, v)| v.greeted) {
            out.push(Effect::ToViewer(viewer, msg(viewer)));
        }
    }

    fn drop_app(&mut self, app: AppId, out: &mut Vec<Effect>) {
        let Some(gone) = self.apps.remove(&app) else { return };
        self.actions_app_gone(&gone, out);
        self.microphone_app_gone(app);
        self.shortcuts_app_gone(app);
        self.captures_app_gone(app);
        self.watchers.retain(|&w| w != app);
        self.notices_app_gone(app, out);
        let gone: Vec<_> = self.streams.iter().filter(|(_, s)| s.app == app).map(|(&id, _)| id).collect();
        for id in gone {
            self.streams.remove(&id);
            self.to_greeted_viewers(out, |_| vp::HostMessage::AudioEnd { stream: id });
        }
        for id in self.windows.remove_app(app) {
            self.window_removed(id, out);
        }
        let mut clip = Vec::new();
        self.clipboard.gone(pw_clipboard::Party::App(app), &mut clip);
        self.deliver_clipboard(clip, out);
        if let Some(files) = &mut self.files {
            files.app_gone(app);
        }
        self.drag_party_changed(out);
    }

    fn close_app(&mut self, app: AppId, reason: String, out: &mut Vec<Effect>) {
        out.push(Effect::CloseApp(app, reason));
        self.drop_app(app, out);
    }

    /// Closes connections that haven't said Hello in time: otherwise a few
    /// that never do would hold every viewer slot (crypto review W7).
    fn close_silent(&mut self, out: &mut Vec<Effect>) {
        let now = self.now;
        while let Some(viewer) = self
            .viewers
            .iter()
            .find(|(_, v)| !v.greeted && !v.control && now.saturating_sub(v.connected_at) >= HELLO_WITHIN_US)
            .map(|(&id, _)| id)
        {
            self.close_viewer(viewer, "no Hello in time".into(), out);
        }
    }

    fn close_viewer(&mut self, viewer: ViewerId, reason: String, out: &mut Vec<Effect>) {
        out.push(Effect::CloseViewer(viewer, reason));
        self.remove_viewer(viewer, out);
    }

    /// A viewer went: what it held is released, and whoever drives now sizes windows.
    fn remove_viewer(&mut self, viewer: ViewerId, out: &mut Vec<Effect>) {
        let was_driving = self.driver() == Some(viewer);
        self.release_held(viewer, out);
        let had_seat = self.viewers.remove(&viewer).is_some_and(|v| v.seat != 0);
        if had_seat {
            self.seats_changed(out);
        }
        // Buffers passed to it are free (draft 38).
        self.release_all(out);
        self.viewer_left(viewer, out);
        self.drag_party_changed(out);
        self.route_audio(out);
        if was_driving && let Some(next) = self.driver() {
            self.apply_sizes(next, out);
        }
        self.answerer_changed(out);
    }

    /// `viewer` becomes the one the user drives (it attached or was used):
    /// audio follows it, what the last driver held is released, and its
    /// window sizes apply (decision: the active viewer sets sizes, others scale).
    /// Whoever drives now, if that changed: the new driver's records out
    /// (its keyboard layout, its device's selections, ...). A takeover runs
    /// it at once, so they go before the input that took the session over
    /// (its first key typed by its own layout).
    fn driver_check(&mut self, out: &mut Vec<Effect>) {
        let driver = self.driver();
        if driver != self.last_driver {
            self.last_driver = driver;
            // A drag belongs to the device that was driving.
            self.drag_party_changed(out);
            if let Some(v) = driver {
                self.driver_changed(v, out);
            }
        }
    }

    fn take_over(&mut self, viewer: ViewerId, out: &mut Vec<Effect>) {
        let before = self.driver();
        self.activity += 1;
        if let Some(state) = self.viewers.get_mut(&viewer) {
            state.active = self.activity;
        }
        self.route_audio(out);
        self.answerer_changed(out);
        // One with a seat of its own drives only while no viewer shares seat 0.
        let Some(viewer) = self.driver() else { return };
        if before != Some(viewer) {
            // What the last driver held on seat 0 is let go; a seat of its
            // own keeps its keys.
            if let Some(before) = before.filter(|b| self.viewers.get(b).is_some_and(|v| v.seat == 0)) {
                self.release_held(before, out);
            }
            self.apply_sizes(viewer, out);
            self.follow_device(viewer, out);
            // The layout's authority is the desktop the user is driving.
            if self.viewers.get(&viewer).is_some_and(|v| v.desktop) && self.layout_authority != Some(viewer) {
                self.layout_authority = Some(viewer);
                self.broadcast_layout(out);
            }
            self.driver_check(out);
        }
    }

    /// A theme that follows the device takes `viewer`'s light or dark, if it's driving and said.
    fn follow_device(&mut self, viewer: ViewerId, out: &mut Vec<Effect>) {
        let Some(dark) = self.viewers.get(&viewer).and_then(|v| v.dark) else { return };
        if self.theme.follow_device && self.theme.color_scheme() != v0::scheme(dark) && self.driver() == Some(viewer) {
            self.theme.set_color_scheme(v0::scheme(dark));
            self.records_changed(true, out);
        }
    }

    /// The theme (or, if not `theme`, the accessibility settings) changed:
    /// apps and viewers hear of it, and it's kept.
    pub(crate) fn records_changed(&mut self, theme: bool, out: &mut Vec<Effect>) {
        if theme {
            self.to_greeted_apps(out, ap::HostMessage::Theme(Box::new(self.theme.clone())));
            self.to_greeted_viewers(out, |_| vp::HostMessage::Theme(Box::new(self.theme.clone())));
        } else {
            self.to_greeted_apps(out, ap::HostMessage::AccessibilitySettings(self.settings));
            self.to_greeted_viewers(out, |_| vp::HostMessage::AccessibilitySettings(self.settings));
        }
        out.push(Effect::StoreRecords(Box::new(self.theme.clone()), self.settings));
    }

    /// Releases at the apps the keys and buttons `viewer` holds down.
    fn release_held(&mut self, viewer: ViewerId, out: &mut Vec<Effect>) {
        let Some(state) = self.viewers.get_mut(&viewer) else { return };
        let seat = state.seat;
        for (window, held) in std::mem::take(&mut state.held) {
            let Some(w) = self.windows.get(window) else { continue };
            let event = match held {
                Held::Key(key) => pw_proto::common::InputEvent::Key(pw_proto::common::Key { pressed: false, repeat: false, ..key }),
                Held::Button(button) => pw_proto::common::InputEvent::PointerButton { button, pressed: false },
                Held::Focus => pw_proto::common::InputEvent::KeyboardFocus { focused: false },
            };
            self.last_serial += 1;
            out.push(Effect::ToApp(w.app, ap::HostMessage::Input { window: w.local, serial: self.last_serial, event, seat }));
        }
    }

    /// The sizes `viewer` gave windows, where they differ from what the windows have.
    fn apply_sizes(&mut self, viewer: ViewerId, out: &mut Vec<Effect>) {
        let Some(state) = self.viewers.get(&viewer) else { return };
        let sizes: Vec<_> = state.sizes.iter().map(|(&w, &s)| (w, s)).collect();
        for (window, size) in sizes {
            if self.windows.get(window).is_some_and(|w| Size { width: w.width, height: w.height, scale: w.scale, states: w.states } != size)
            {
                self.apply_size(window, size, out);
            }
        }
    }

    fn apply_size(&mut self, window: WindowId, size: Size, out: &mut Vec<Effect>) {
        let Size { width, height, scale, states } = size;
        if let Ok(w) = self.windows.configure(window, width, height, scale, states) {
            out.push(Effect::ToApp(w.app, ap::HostMessage::Configure { window: w.local, width, height, scale, states }));
        }
    }
}

/// What a viewer gave a window: its logical size, scale and states.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Size {
    width: u32,
    height: u32,
    scale: f64,
    states: pw_proto::common::WindowStates,
}

/// The scales a viewer may give windows: the protocol's.
use pw_proto::vp::SCALES;

/// Keeps `held` in step with an input event: presses added (up to
/// MAX_HELD), releases removed. Repeats change nothing.
fn track_held(held: &mut Vec<(WindowId, Held)>, window: WindowId, event: &pw_proto::common::InputEvent) {
    use pw_proto::common::InputEvent as E;
    let (item, pressed) = match event {
        E::Key(k) if !k.repeat => (Held::Key(pw_proto::common::Key { pressed: true, repeat: false, ..k.clone() }), k.pressed),
        E::PointerButton { button, pressed } => (Held::Button(*button), *pressed),
        // One window has the keyboard: given to another, it moved; taken
        // from this one, it's gone (a late leave for another keeps it).
        E::KeyboardFocus { focused } => {
            held.retain(|h| !(h.1 == Held::Focus && (*focused || h.0 == window)));
            if *focused && held.len() < MAX_HELD {
                held.push((window, Held::Focus));
            }
            return;
        }
        _ => return,
    };
    let same = |h: &(WindowId, Held)| match (&h.1, &item) {
        (Held::Key(a), Held::Key(b)) => a.code == b.code,
        (a, b) => a == b,
    };
    match (pressed, held.iter().position(same)) {
        (true, None) if held.len() < MAX_HELD => held.push((window, item)),
        (false, Some(i)) => {
            held.remove(i);
        }
        _ => {}
    }
}

/// The window a viewer's message acts on, if it names one.
fn names_window(msg: &vp::ViewerMessage) -> Option<WindowId> {
    use vp::ViewerMessage as M;
    match msg {
        M::Input(input) => Some(input.window),
        M::ResizeWindow { window, .. }
        | M::CloseWindow { window }
        | M::A11yAction { window, .. }
        | M::MenuChoice { window, .. }
        | M::MenuBarChoice { window, .. }
        | M::PopupPlaced { window, .. }
        | M::ConstraintChanged { window, .. } => Some(*window),
        M::WindowShown { window, .. } if *window != 0 => Some(*window),
        _ => None,
    }
}

fn window_added(w: &Window, system: bool) -> vp::HostMessage {
    vp::HostMessage::WindowAdded(vp::AddedWindow {
        window: w.id,
        title: w.title.clone(),
        width: w.width,
        height: w.height,
        role: w.role,
        parent: w.parent,
        offset: w.offset,
        positioner: w.positioner,
        rules: w.rules,
        grab: w.grab,
        system,
        app_id: w.app_id.clone(),
    })
}

#[cfg(test)]
mod tests;
