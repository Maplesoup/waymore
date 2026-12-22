//! libap: how an app talks to the host.
//!
//! ```no_run
//! let mut conn = pw_libap::Connection::connect("org.example.Hello")?;
//! let window = conn.create_window("Hello", 320, 200)?;
//! let pixels = vec![0xff; 320 * 200 * 4];
//! conn.commit(window, 320, 200, 1.0, &pixels, &[], 0)?;
//! loop {
//!     match conn.next_event() {
//!         pw_libap::Event::CloseRequested { .. } | pw_libap::Event::Disconnected => break,
//!         _ => {}
//!     }
//! }
//! # Ok::<(), pw_libap::Error>(())
//! ```
//!
//! The connection is a Unix socket found through `$POST_WAYLAND_SOCKET`, else
//! `$XDG_RUNTIME_DIR/post-wayland/host.sock`; the app never sees it in the
//! protocol. A reader thread turns host messages into [`Event`]s.
//!
//! Pixels can travel two ways. [`Connection::commit`] copies the damaged
//! rectangles into the message (simple; fine for small changes). For big
//! changes, share a buffer once ([`Connection::add_buffer`], or a
//! [`SharedBuffer`]) and commit rectangles of it
//! ([`Connection::commit_regions`] with [`Source::Shared`]): the host reads
//! them straight from the buffer and says so with [`Event::CommitCopied`],
//! after which the app may change them again. Steady state allocates nothing:
//! messages are encoded into one reused buffer and inline pixels are carved
//! from a reused arena.
//!
//! Audio (decision 20): open a stream ([`Connection::open_audio`]) and write
//! interleaved f32 samples stamped with when they should be heard on the
//! host's monotonic clock ([`now_us`]; apps share it, being on the host's
//! machine). Write a little ahead of time and keep the stamps continuous; the
//! host cuts the samples into 10 ms packets for whichever viewer plays them.
//! A picture can carry the same clock ([`Connection::present_at`]) so viewers
//! keep sound and picture together.
//!
//! # Version 1
//!
//! libap 1 is frozen (docs/design/c-abi.md): later 1.x releases only add.
//! `cargo xtask check-abi` holds this crate to it with cargo-semver-checks,
//! and the C ABI (`include/pw_ap.h`) with its own check.
//!
//! - **Events and errors** are non-exhaustive: each protocol draft may
//!   bring new events, and an event may gain fields. Match with a `_` arm
//!   and with `..`.
//! - **The protocol's types** re-exported here ([`InputEvent`], [`Theme`],
//!   [`Positioner`] and the rest) are the schema's, and grow as it does:
//!   within a protocol version changes are only additive
//!   (docs/design/schema-format.md), so drafts add fields and variants.
//!   Build them with `..Default::default()` where they have one, and match
//!   their enums with a `_` arm. They're the protocol crate's, which this
//!   crate's check doesn't see; `cargo xtask check-schema` holds the schema
//!   to additions.

use std::{
    fs::File,
    io::{IoSlice, Read},
    mem::MaybeUninit,
    os::{
        fd::{AsFd, BorrowedFd},
        unix::{fs::FileExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::Duration,
};

use bytes::BytesMut;
use pw_proto::{
    Deframer, Message, VERSION,
    ap::{self, AppMessage, Commit, HostMessage},
};
/// The C ABI (`include/pw_ap.h`).
pub mod capi;

pub use pw_proto::{
    ap::{
        AUDIO_RATES, AudioStream, BufferId, CaptureCandidate, GpuBuffer, GpuFormat, GpuPlane, LocalWindow as Window, MAX_GPU_PLANES,
        MAX_SEATS, NewWindow, PendingCapability, Region, Seat, Source,
    },
    common::GrantScope,
    common::PixelFormat,
    common::{A11yAction, A11yNode, A11yNodeChange, A11yProperty, A11yTextSelection, A11yUpdate, InputEvent, Key, Modifiers, TextEdit},
    common::{
        AccessibilitySettings, Capability, ColorScheme, ConstraintKind, KeyboardLayout, Menu, MenuItem, MenuItemKind, Positioner,
        Rect as LogicalRect, ScrollArea, ScrollMode, Selection, TextCaret, TextField, TextPurpose, Theme, WindowRole, WindowState,
        WindowStates,
    },
    common::{AppAction, Cursor, CursorImage, CursorKind, CursorShape, IconImage},
    common::{BlockedKind, StatusRecord, WorkState},
};

/// The activation token this app was launched with (`XDG_ACTIVATION_TOKEN`), if any.
pub fn startup_token() -> Option<String> {
    std::env::var("XDG_ACTIVATION_TOKEN").ok().filter(|t| !t.is_empty())
}

/// How long [`Connection::connect`] waits for the host's Welcome.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Why a call failed. More reasons may come in later versions.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("no host socket: set POST_WAYLAND_SOCKET or XDG_RUNTIME_DIR")]
    NoSocket,
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("the host refused the connection or didn't answer")]
    Refused,
    /// An argument libap refuses, or one past the protocol's limits that the
    /// host would refuse (dropping the connection): nothing was sent.
    #[error("{0}")]
    Invalid(&'static str),
}

/// Cuts a title to the protocol's limit, at a character boundary.
fn truncate_title(title: &mut String) {
    let max = pw_proto::records::MAX_TITLE;
    if title.len() > max {
        let end = (0..=max).rev().find(|&i| title.is_char_boundary(i)).unwrap_or(0);
        title.truncate(end);
    }
}

/// Something the host told the app. Every protocol draft may bring more
/// (ignore those you don't know, with a `_` arm), and an event may gain
/// fields (match with `..`).
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Event {
    /// A viewer resized the window: draw at this logical size and scale.
    #[non_exhaustive]
    Configure {
        window: Window,
        width: u32,
        height: u32,
        scale: f64,
        /// The states the viewer has the window in (draft 34).
        states: WindowStates,
    },
    /// The window's latest commit was taken: a good time to draw the next.
    #[non_exhaustive]
    FrameDone { window: Window },
    /// Input for the window. Report the last serial applied in each commit.
    /// `seat`: whose (0 the session's own; else one [`Event::Seats`] named),
    /// each with its own focus and keys held.
    #[non_exhaustive]
    Input { window: Window, serial: u64, event: InputEvent, seat: u32 },
    /// The seats besides seat 0: viewers that are other people, whose input
    /// comes as seats of their own. Whenever they change.
    Seats(Vec<Seat>),
    /// A viewer asked to close the window.
    #[non_exhaustive]
    CloseRequested { window: Window },
    /// The host copied the shared pixels of the window's oldest commit that
    /// named any; that memory may change again.
    #[non_exhaustive]
    CommitCopied { window: Window },
    /// A viewer's assistive technology asked a node of the window's
    /// accessibility tree to act.
    #[non_exhaustive]
    A11yAction { window: Window, action: A11yAction },
    /// The window's accessibility tree didn't hang together, or was past a
    /// limit (ap.proto), and the host dropped it: send it whole (an update
    /// with reset).
    #[non_exhaustive]
    A11yResync { window: Window },
    /// A viewer's screen reader wants per-character geometry for these text
    /// runs: send it in a tree update, and keep it current while they last.
    #[non_exhaustive]
    A11yGeometryRequest { window: Window, nodes: Vec<u64> },
    /// The next 10 ms of a microphone stream ([`Connection::open_microphone`]):
    /// 480 samples, f32 little-endian, mono at 48 kHz ([`mic_samples`] reads
    /// them), received at `pts_us` on the host's clock ([`now_us`]).
    #[non_exhaustive]
    Microphone { stream: MicStream, pts_us: u64, samples: bytes::Bytes },
    /// A microphone stream ended: not granted, revoked, or the limit.
    #[non_exhaustive]
    MicrophoneEnded { stream: MicStream, reason: String },
    /// System clients only: an app wants to capture a window; offer the user
    /// `windows` and answer with [`Connection::capture_picked`]. `desktop`
    /// (draft 39): also offer something on the desktop, answered with
    /// [`Connection::capture_picked_desktop`].
    #[non_exhaustive]
    CapturePick { request: u32, app_id: String, windows: Vec<CaptureCandidate>, desktop: bool },
    /// The capture ([`Connection::open_capture`]) is on: the window's title.
    #[non_exhaustive]
    CaptureStarted { stream: u32, title: String },
    /// The captured window's picture: `width` x `height`, packed BGRX.
    #[non_exhaustive]
    CaptureFrame { stream: u32, width: u32, height: u32, pixels: bytes::Bytes },
    /// The capture is over (refused, not granted, the window gone, revoked).
    /// `desktop` (draft 39): the user picked something on the desktop, for a
    /// capture opened with [`Connection::open_capture_or_desktop`]; capture
    /// it the desktop's way.
    #[non_exhaustive]
    CaptureEnded { stream: u32, reason: String, desktop: bool },
    /// The answer to [`Connection::host_control`], by its id.
    HostControlReply(control::ControlReply),
    /// A window's accessibility tree, whole or its change, while watching
    /// ([`Connection::watch_trees`]): the window's host id and its app's id.
    /// An empty tree (reset, root 0): the window went.
    #[non_exhaustive]
    A11yTreeOf { window: u64, app_id: String, update: A11yUpdate },
    /// Watching is over: not granted, or revoked.
    #[non_exhaustive]
    A11yWatchEnded { reason: String },
    /// Your notification `id` is gone ([`Connection::notify`]): the user
    /// clicked it (`activated`) or dismissed it, you closed it, or it was
    /// never shown (`reason` says why: not granted, too many).
    #[non_exhaustive]
    NotificationClosed { id: u32, activated: bool, reason: String },
    /// Your global shortcut `id` was pressed ([`Connection::register_shortcut`]).
    #[non_exhaustive]
    ShortcutActivated { id: u32 },
    /// Global shortcut `id` isn't (or is no longer) registered: not granted,
    /// another app's, the limit, or revoked.
    #[non_exhaustive]
    ShortcutRefused { id: u32, reason: String },
    /// System clients only (a permission prompt the host runs): the
    /// capability requests waiting for the user, oldest first, after
    /// connecting and whenever they change. Answer with
    /// [`Connection::decide_capability`].
    CapabilitiesPending(Vec<PendingCapability>),
    /// The session's theme: after connecting, and on every change.
    Theme(Box<Theme>),
    /// The session's accessibility settings: after connecting, and on change.
    AccessibilitySettings(AccessibilitySettings),
    /// The driving viewer's keyboard layout (empty: unknown).
    KeyboardLayout(KeyboardLayout),
    /// A seat of another person's keyboard layout (draft 50): its device's,
    /// for the keys that come on that seat (`Event::Input`'s `seat`); until
    /// one comes, a seat types by the driving viewer's.
    #[non_exhaustive]
    SeatKeyboardLayout { seat: u32, layout: KeyboardLayout },
    /// Where the viewer put a popup, in its parent's logical pixels.
    #[non_exhaustive]
    PopupConfigured { window: Window, geometry: LogicalRect },
    #[non_exhaustive]
    MenuChosen { window: Window, menu: u32, item: u32 },
    #[non_exhaustive]
    MenuClosed { window: Window, menu: u32 },
    /// An item of the window's menu bar ([`Connection::set_menu_bar`]) was
    /// chosen (draft 44).
    #[non_exhaustive]
    MenuBarChosen { window: Window, item: u32 },
    /// The person invoked one of the app's actions
    /// ([`Connection::set_actions`]; draft 49), with an activation token for
    /// the window it opens or raises (empty: none; pass it to
    /// [`Connection::activate`]).
    #[non_exhaustive]
    ActionInvoked { action: String, token: String },
    #[non_exhaustive]
    PointerConstraintChanged { window: Window, active: bool },
    /// The session's selection changed: these types can be read.
    #[non_exhaustive]
    ClipboardOffered { selection: Selection, types: Vec<String> },
    /// The host's clipboard broker wants a type this app offered: answer
    /// with [`Connection::clipboard_data`].
    #[non_exhaustive]
    ClipboardRequest { request: u32, selection: Selection, mime: String },
    /// The answer to [`Connection::clipboard_read`] (None: no such type).
    #[non_exhaustive]
    ClipboardContents { request: u32, data: Option<Vec<u8>> },
    /// A drag is over the window (draft 33): its types and allowed actions
    /// (bits: copy 1, move 2, ask 4). Answer with
    /// [`Connection::drag_feedback`], here and at each [`Event::DragMotion`].
    #[non_exhaustive]
    DragEntered { window: Window, x: f64, y: f64, types: Vec<String>, actions: u32 },
    #[non_exhaustive]
    DragMotion { window: Window, x: f64, y: f64 },
    #[non_exhaustive]
    DragLeft { window: Window },
    /// Dropped here with this action: read the types wanted
    /// ([`Connection::clipboard_read`], selection drag), then
    /// [`Connection::finish_drop`].
    #[non_exhaustive]
    Dropped { window: Window, x: f64, y: f64, action: u32 },
    /// Your drag ended with this action (0: cancelled or not taken). After
    /// a move, delete what moved.
    #[non_exhaustive]
    DragEnded { action: u32 },
    /// The answer to [`Connection::request_activation_token`].
    #[non_exhaustive]
    ActivationToken { request: u32, token: Option<String> },
    #[non_exhaustive]
    CapabilityResult { capability: Capability, granted: bool },
    /// The host went away.
    Disconnected,
}

/// A rectangle of a window's buffer, in buffer pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    /// The smallest rectangle holding both.
    pub fn union(self, other: Rect) -> Rect {
        let (x, y) = (self.x.min(other.x), self.y.min(other.y));
        let right = (self.x + self.width).max(other.x + other.width);
        let bottom = (self.y + self.height).max(other.y + other.height);
        Rect { x, y, width: right - x, height: bottom - y }
    }

    /// The part inside a `width`×`height` buffer (None if nothing is).
    pub fn clip(self, width: u32, height: u32) -> Option<Rect> {
        let (right, bottom) = ((self.x + self.width).min(width), (self.y + self.height).min(height));
        (self.x < right && self.y < bottom).then(|| Rect { x: self.x, y: self.y, width: right - self.x, height: bottom - self.y })
    }
}

/// What the event channel carries: events, and wake-ups from a [`Waker`].
enum Item {
    Event(Event),
    Wake,
}

/// Wakes the thread waiting for this connection's events, from any thread
/// (an event loop that also waits on other things, as SDL's does).
#[derive(Clone)]
pub struct Waker(mpsc::Sender<Item>);

impl Waker {
    /// The wait returns as on a timeout ([`Connection::wait_event`] gives
    /// None); a wait that starts later returns at once, once.
    pub fn wake(&self) {
        let _ = self.0.send(Item::Wake);
    }
}

/// A connection to the host.
pub struct Connection {
    stream: UnixStream,
    /// None when events go to a callback (`connect_with`).
    /// Bound: the host's events not yet taken, as the socket's own buffer
    /// would hold them; wake-ups at most one per wake call.
    events: Option<mpsc::Receiver<Item>>,
    /// The host has gone: every later wait says so again at once.
    gone: std::cell::Cell<bool>,
    waker: Option<Waker>,
    last_window: Window,
    last_buffer: BufferId,
    last_stream: AudioStream,
    last_mic: MicStream,
    last_capture: u32,
    /// Audio streams' channel counts, by stream.
    streams: Vec<(AudioStream, u32)>,
    /// The next commit's presentation time.
    next_pts: u64,
    /// Every outgoing message is encoded here.
    out: Vec<u8>,
    /// Inline pixels are carved from here; its memory comes back once the
    /// messages using it are sent.
    arena: BytesMut,
    /// The GPU buffers the host reads (its Welcome).
    gpu_formats: Vec<GpuFormat>,
}

impl Connection {
    /// Connects to the host's default socket as `app_id`.
    pub fn connect(app_id: &str) -> Result<Self, Error> {
        Self::connect_to(&default_socket_path().ok_or(Error::NoSocket)?, app_id)
    }

    /// Connects to the host's socket at `path` as `app_id`; events wait for
    /// [`Connection::next_event`] and friends.
    pub fn connect_to(path: &Path, app_id: &str) -> Result<Self, Error> {
        let (events_tx, events) = mpsc::channel();
        let waker = Waker(events_tx.clone());
        let mut conn = Self::connect_with(path, app_id, move |e| {
            let _ = events_tx.send(Item::Event(e));
        })?;
        conn.events = Some(events);
        conn.waker = Some(waker);
        Ok(conn)
    }

    /// Connects to the host's socket at `path` as `app_id`, handing each event
    /// to `on_event` on libap's reader thread (to feed another event loop).
    /// The `*_event` methods then report [`Event::Disconnected`].
    pub fn connect_with(path: &Path, app_id: &str, on_event: impl FnMut(Event) + Send + 'static) -> Result<Self, Error> {
        if app_id.len() > pw_proto::records::MAX_NAME {
            return Err(Error::Invalid("an app id is at most 256 bytes"));
        }
        let stream = UnixStream::connect(path)?;
        // A host that closes before its welcome refuses, whether the Hello's
        // write or the read of the welcome finds it gone.
        let hello = AppMessage::Hello { version: VERSION, app_id: app_id.to_string() }.encode_delimited();
        match write_all(&stream, &hello) {
            Err(e) if matches!(e.kind(), std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset) => {
                return Err(Error::Refused);
            }
            r => r?,
        }
        let (welcome_tx, welcome_rx) = mpsc::channel();
        let reader = stream.try_clone()?;
        thread::Builder::new().name("libap-reader".into()).spawn(move || read_loop(reader, welcome_tx, on_event))?;
        match welcome_rx.recv_timeout(CONNECT_TIMEOUT) {
            Ok((VERSION, gpu_formats)) => Ok(Self {
                stream,
                events: None,
                gone: std::cell::Cell::new(false),
                waker: None,
                last_window: 0,
                last_buffer: 0,
                last_stream: 0,
                last_mic: 0,
                last_capture: 0,
                streams: Vec::new(),
                next_pts: 0,
                out: Vec::new(),
                arena: BytesMut::new(),
                gpu_formats,
            }),
            _ => Err(Error::Refused),
        }
    }

    /// Opens a window of the given logical size; draw it with [`Connection::commit`].
    pub fn create_window(&mut self, title: &str, width: u32, height: u32) -> Result<Window, Error> {
        self.create(NewWindow { title: title.to_string(), width, height, ..Default::default() })
    }

    /// Opens a window as described (a dialog or utility with a parent and an
    /// offset from it, a popup with a positioner); `window` is filled in.
    pub fn create(&mut self, mut new: NewWindow) -> Result<Window, Error> {
        truncate_title(&mut new.title);
        self.last_window += 1;
        new.window = self.last_window;
        let window = new.window;
        self.send(&AppMessage::CreateWindow(new))?;
        Ok(window)
    }

    /// Opens a dialog belonging to `parent`, `offset` from it if given.
    pub fn create_dialog(
        &mut self,
        parent: Window,
        title: &str,
        width: u32,
        height: u32,
        offset: Option<(f64, f64)>,
    ) -> Result<Window, Error> {
        self.create(NewWindow { title: title.to_string(), width, height, role: WindowRole::Dialog, parent, offset, ..Default::default() })
    }

    /// Opens a popup the viewer places by `positioner` (it says where with
    /// [`Event::PopupConfigured`]); `grab` takes input until dismissed.
    pub fn create_popup(&mut self, parent: Window, positioner: Positioner, grab: bool) -> Result<Window, Error> {
        let (width, height) = (positioner.width.ceil() as u32, positioner.height.ceil() as u32);
        self.create(NewWindow { width, height, role: WindowRole::Popup, parent, positioner: Some(positioner), grab, ..Default::default() })
    }

    /// The window's menu bar, as data (empty: none). Viewers that draw it
    /// natively tell its choices as [`Event::MenuBarChosen`].
    pub fn set_menu_bar(&mut self, window: Window, menu: Menu) -> Result<(), Error> {
        self.send(&AppMessage::SetMenuBar { window, menu })
    }

    /// The window's icon (draft 45): pictures of it at up to 4 sizes, each
    /// 1 to 256 pixels a side, premultiplied BGRA rows top to bottom; none
    /// takes it away. Viewers show it as their platform shows a window's.
    pub fn set_window_icon(&mut self, window: Window, images: &[IconImage]) -> Result<(), Error> {
        let icon = pw_proto::common::Icon { images: images.to_vec() };
        pw_proto::records::icon(&icon).map_err(|_| Error::Invalid("an icon is up to 4 pictures, each 1 to 256 pixels a side, filled"))?;
        self.send(&AppMessage::SetWindowIcon { window, icon })
    }

    /// The app's actions (draft 49), replacing any set before (none: it has
    /// none): what it offers to do beyond its windows, such as "New
    /// window". Viewers offer them where their platform offers a program's
    /// (Windows' jump lists); invoking one comes as [`Event::ActionInvoked`].
    /// At most 16, each with an id of 1 to 64 bytes, different from the
    /// others', and a label of 1 to 256.
    pub fn set_actions(&mut self, actions: &[AppAction]) -> Result<(), Error> {
        let actions = pw_proto::records::actions(actions.to_vec())
            .map_err(|_| Error::Invalid("at most 16 actions, each with a different id of 1 to 64 bytes and a label of 1 to 256"))?;
        self.send(&AppMessage::SetActions { actions })
    }

    /// Shows `items` natively at `anchor`; the answer comes as
    /// [`Event::MenuChosen`] or [`Event::MenuClosed`] with `menu`.
    pub fn show_menu(&mut self, window: Window, menu: u32, items: Menu, anchor: LogicalRect, input_serial: u64) -> Result<(), Error> {
        self.send(&AppMessage::ShowMenu { window, menu, items, anchor, input_serial })
    }

    /// The window's focused text field and caret (`enabled` false: none).
    pub fn set_text_field(&mut self, window: Window, field: TextField, input_serial: u64) -> Result<(), Error> {
        self.send(&AppMessage::SetTextField { window, field, input_serial })
    }

    pub fn set_scroll_areas(&mut self, window: Window, areas: Vec<ScrollArea>) -> Result<(), Error> {
        self.send(&AppMessage::SetScrollAreas { window, areas })
    }

    pub fn constrain_pointer(&mut self, window: Window, kind: ConstraintKind, region: Option<LogicalRect>) -> Result<(), Error> {
        self.send(&AppMessage::PointerConstraint { window, kind, region })
    }

    pub fn warp_pointer(&mut self, window: Window, x: f64, y: f64) -> Result<(), Error> {
        self.send(&AppMessage::WarpPointer { window, x, y })
    }

    pub fn inhibit_shortcuts(&mut self, window: Window, inhibit: bool) -> Result<(), Error> {
        self.send(&AppMessage::InhibitShortcuts { window, inhibit })
    }

    /// Asks for a toplevel to enter (`on`) or leave a state (draft 34):
    /// fullscreen, maximized or minimized. The viewer decides; the states
    /// it gives come with `Event::Configure`.
    pub fn request_window_state(&mut self, window: Window, state: WindowState, on: bool) -> Result<(), Error> {
        self.send(&AppMessage::RequestWindowState { window, state, on })
    }

    /// Copies: offers these types for the selection (the host takes a copy).
    pub fn clipboard_offer(&mut self, selection: Selection, types: Vec<String>, sensitive: bool) -> Result<(), Error> {
        self.send(&AppMessage::ClipboardOffer { selection, types, sensitive })
    }

    /// Answers [`Event::ClipboardRequest`] (None: can't give that type).
    pub fn clipboard_data(&mut self, request: u32, data: Option<Vec<u8>>) -> Result<(), Error> {
        self.send(&AppMessage::ClipboardData { request, data: data.map(bytes::Bytes::from) })
    }

    /// Pastes: asks for the session's selection in `mime`
    /// ([`Event::ClipboardContents`] answers with `request`).
    pub fn clipboard_read(&mut self, request: u32, selection: Selection, mime: &str) -> Result<(), Error> {
        self.send(&AppMessage::ClipboardRead { request, selection, mime: mime.to_string() })
    }

    /// Starts dragging from `window` (draft 33), while the user holds a
    /// pointer button in it: these types, the actions allowed (bits: copy 1,
    /// move 2, ask 4), and an icon for under the pointer if any. The device
    /// runs the drag; [`Event::DragEnded`] says how it went, and the drop's
    /// target reads the types through [`Event::ClipboardRequest`] (selection
    /// drag).
    pub fn start_drag(
        &mut self,
        window: Window,
        types: Vec<String>,
        actions: u32,
        icon: Option<pw_proto::common::CursorImage>,
    ) -> Result<(), Error> {
        self.send(&AppMessage::StartDrag { window, types, actions, icon })
    }

    /// Answers [`Event::DragEntered`] and [`Event::DragMotion`]: a drop here
    /// would be taken as `accepted_type` (None: not taken) with `action`.
    pub fn drag_feedback(&mut self, window: Window, accepted_type: Option<&str>, action: u32) -> Result<(), Error> {
        let accepted_type = accepted_type.unwrap_or_default().to_string();
        let action = if accepted_type.is_empty() { 0 } else { action };
        self.send(&AppMessage::DragFeedback { window, accepted_type, action })
    }

    /// After [`Event::Dropped`] and reading what it wanted: the action taken
    /// (0: nothing).
    pub fn finish_drop(&mut self, window: Window, action: u32) -> Result<(), Error> {
        self.send(&AppMessage::FinishDrop { window, action })
    }

    pub fn request_activation_token(&mut self, request: u32, input_serial: u64) -> Result<(), Error> {
        self.send(&AppMessage::RequestActivationToken { request, input_serial })
    }

    /// Asks for focus with a token (without a valid one the window is only
    /// marked as wanting attention).
    pub fn activate(&mut self, window: Window, token: &str) -> Result<(), Error> {
        self.send(&AppMessage::Activate { window, token: token.to_string() })
    }

    /// Takes focus for a window just opened with the token the app was
    /// launched with (`XDG_ACTIVATION_TOKEN`, which hostrun and `hostctl
    /// token` provide; decision 28), if it has one. Returns whether it did.
    /// Don't pass the variable on to programs this app starts.
    pub fn activate_with_startup_token(&mut self, window: Window) -> Result<bool, Error> {
        match startup_token() {
            Some(token) => self.activate(window, &token).map(|()| true),
            None => Ok(false),
        }
    }

    pub fn request_attention(&mut self, window: Window) -> Result<(), Error> {
        self.send(&AppMessage::RequestAttention { window })
    }

    /// Rings the system bell (draft 36), for `window` (0: none): viewers
    /// ring their device's bell, and flash the window for users with visual
    /// alerts on. Bells closer together than a tenth of a second are dropped.
    pub fn ring_bell(&mut self, window: Window) -> Result<(), Error> {
        self.send(&AppMessage::RingBell { window })
    }

    pub fn request_capability(&mut self, capability: Capability, reason: &str) -> Result<(), Error> {
        self.request_capability_for(capability, reason, &GrantScope::default())
    }

    /// Asks for a capability covering only what `scope` names (draft 25):
    /// the apps whose windows it would act on, and for how long. Ask for no
    /// more than you need: the user sees it in the prompt, and a grant
    /// covering it answers at once.
    pub fn request_capability_for(&mut self, capability: Capability, reason: &str, scope: &GrantScope) -> Result<(), Error> {
        self.send(&AppMessage::RequestCapability { capability, reason: reason.to_string(), scope: scope.clone() })
    }

    /// Opens a microphone stream: what the driving viewer's microphone hears
    /// arrives as [`Event::Microphone`]. Needs [`Capability::Microphone`]
    /// granted (ask with [`Connection::request_capability`]); without it the
    /// host answers [`Event::MicrophoneEnded`]. At most 4 at once.
    pub fn open_microphone(&mut self) -> Result<MicStream, Error> {
        self.last_mic += 1;
        let stream = self.last_mic;
        self.send(&AppMessage::MicrophoneOpen { stream })?;
        Ok(stream)
    }

    pub fn close_microphone(&mut self, stream: MicStream) -> Result<(), Error> {
        self.send(&AppMessage::MicrophoneClose { stream })
    }

    /// A key combination that reaches this app wherever in the session it's
    /// pressed, as [`Event::ShortcutActivated`] (instead of the key): `code` a
    /// W3C KeyboardEvent.code ("KeyK"), `modifiers` the [`Modifiers`] bits held.
    /// Needs [`Capability::GlobalShortcut`]; refused ([`Event::ShortcutRefused`])
    /// without it, if another app holds it, or past 32 an app.
    pub fn register_shortcut(&mut self, id: u32, code: &str, modifiers: u32, description: &str) -> Result<(), Error> {
        self.send(&AppMessage::RegisterShortcut { id, code: code.to_string(), modifiers, description: description.to_string() })
    }

    pub fn unregister_shortcut(&mut self, id: u32) -> Result<(), Error> {
        self.send(&AppMessage::UnregisterShortcut { id })
    }

    /// Shows a notification on the device the user is driving, numbered by
    /// you (the same `id` again replaces it); `urgency` 0 low, 1 normal, 2
    /// critical. It stays until the user clicks or dismisses it or you close
    /// it: [`Event::NotificationClosed`] either way. Needs
    /// [`Capability::Notify`]. The summary is at most 256 bytes, the body 4096.
    pub fn notify(&mut self, id: u32, summary: &str, body: &str, urgency: u32) -> Result<(), Error> {
        self.send(&AppMessage::Notify { id, summary: summary.into(), body: body.into(), urgency })
    }

    /// Sets one of the window's program status records (draft 24): OSC
    /// 7501's, field for field and with its limits (a record with state
    /// `None` clears its id and those beneath it; the default clears all).
    /// Viewers show the most pressing and tell the user when a record starts
    /// waiting on them, finishes or fails while they're elsewhere. The same
    /// record again costs nothing past the socket. A record the protocol
    /// refuses (see `pw_proto::records::status_record`) closes the
    /// connection, as any malformed message does: [`status_report`] reads
    /// OSC 7501's text and drops what the spec says to.
    pub fn set_window_status(&mut self, window: Window, record: &StatusRecord) -> Result<(), Error> {
        self.send(&AppMessage::SetWindowStatus { window, record: record.clone() })
    }

    /// Takes your notification `id` down.
    pub fn close_notification(&mut self, id: u32) -> Result<(), Error> {
        self.send(&AppMessage::CloseNotification { id })
    }

    /// Sets the session's theme, whole (draft 27), as the desktop's theme
    /// switcher would: every app and viewer hears it as [`Event::Theme`]
    /// (this one too), and the host keeps it. Needs [`Capability::Theme`]
    /// (else ignored). A theme the protocol refuses (see
    /// `pw_proto::records::theme`) closes the connection.
    pub fn set_theme(&mut self, theme: Theme) -> Result<(), Error> {
        self.send(&AppMessage::SetTheme(Box::new(theme)))
    }

    /// Watch every window's accessibility tree (or stop), as an in-session
    /// screen reader would: [`Event::A11yTreeOf`] for each, whole, then each
    /// change. Needs [`Capability::AssistiveTechnology`].
    pub fn watch_trees(&mut self, on: bool) -> Result<(), Error> {
        self.send(&AppMessage::A11yWatch { on })
    }

    /// Acts on a node of another app's window while watching (focus it,
    /// press it, set its value); its app hears it as [`Event::A11yAction`].
    pub fn act_on(&mut self, window: u64, action: A11yAction) -> Result<(), Error> {
        self.send(&AppMessage::A11yActOn { window, action })
    }

    /// A control-channel command, the same as hostctl's: list, focus, close,
    /// move or resize the session's windows (needs
    /// [`Capability::WindowControl`]), send input to one
    /// ([`Capability::InputInjection`]), take a screenshot or a colour
    /// ([`Capability::ScreenCapture`]). The answer comes as
    /// [`Event::HostControlReply`] with the request's id.
    pub fn host_control(&mut self, request: control::ControlRequest) -> Result<(), Error> {
        self.send(&AppMessage::HostControl(request))
    }

    /// Asks to capture a window, which the user picks in the host's prompt:
    /// [`Event::CaptureStarted`], then [`Event::CaptureFrame`]s (at most 15 a
    /// second), until [`Event::CaptureEnded`]. Needs
    /// [`Capability::ScreenCapture`]. At most 4 at once.
    pub fn open_capture(&mut self) -> Result<u32, Error> {
        self.capture(false)
    }

    /// As [`Connection::open_capture`], for an app that can also capture
    /// from the desktop the session is shown on (a portal backend serving
    /// apps outside the host; draft 39): the prompt offers that too, and if
    /// the user picks it the capture ends with [`Event::CaptureEnded`]'s
    /// `desktop`.
    pub fn open_capture_or_desktop(&mut self) -> Result<u32, Error> {
        self.capture(true)
    }

    fn capture(&mut self, desktop: bool) -> Result<u32, Error> {
        self.last_capture += 1;
        let stream = self.last_capture;
        self.send(&AppMessage::CaptureOpen { stream, desktop })?;
        Ok(stream)
    }

    pub fn close_capture(&mut self, stream: u32) -> Result<(), Error> {
        self.send(&AppMessage::CaptureClose { stream })
    }

    /// System clients only: the window the user picked for
    /// [`Event::CapturePick`] `request`, or 0 if they didn't share.
    pub fn capture_picked(&mut self, request: u32, window: u64) -> Result<(), Error> {
        self.send(&AppMessage::CapturePicked { request, window, desktop: false })
    }

    /// System clients only: the user picked something on the desktop for
    /// [`Event::CapturePick`] `request`, which offered it (draft 39).
    pub fn capture_picked_desktop(&mut self, request: u32) -> Result<(), Error> {
        self.send(&AppMessage::CapturePicked { request, window: 0, desktop: true })
    }

    /// The user's decision on a capability request ([`Event::CapabilitiesPending`]):
    /// granted (remembered), or refused. Only system clients may send it; the
    /// host closes any other app that does.
    pub fn decide_capability(&mut self, app_id: &str, capability: Capability, granted: bool) -> Result<(), Error> {
        self.decide_capability_for(app_id, capability, granted, &GrantScope::default())
    }

    /// As [`Connection::decide_capability`], a grant covering `scope` (draft 25).
    pub fn decide_capability_for(&mut self, app_id: &str, capability: Capability, granted: bool, scope: &GrantScope) -> Result<(), Error> {
        self.send(&AppMessage::DecideCapability { app_id: app_id.to_string(), capability, granted, scope: scope.clone() })
    }

    /// Has screen readers say `text` now (UIA notifications and their
    /// equivalents); `assertive` interrupts what they're saying.
    pub fn announce(&mut self, window: Window, text: &str, assertive: bool) -> Result<(), Error> {
        self.send(&AppMessage::A11yAnnounce { window, text: text.to_string(), assertive })
    }

    /// The window's own app id, for viewers' window rules, when it isn't the
    /// connection's (empty: the connection's). At most 256 bytes.
    pub fn set_app_id(&mut self, window: Window, app_id: &str) -> Result<(), Error> {
        if app_id.len() > pw_proto::records::MAX_NAME {
            return Err(Error::Invalid("an app id is at most 256 bytes"));
        }
        self.send(&AppMessage::SetAppId { window, app_id: app_id.to_string() })
    }

    /// The pointer's look over the window: a shape from the viewer's theme.
    pub fn set_cursor_shape(&mut self, window: Window, shape: CursorShape) -> Result<(), Error> {
        self.send(&AppMessage::SetCursor { window, cursor: Cursor { cursor: Some(CursorKind::Shape(shape as i32)) } })
    }

    /// The pointer's look over the window: the app's own picture, packed
    /// premultiplied BGRA, `width` x `height` (1 to 256) at `scale`, pointing
    /// from `hotspot` (buffer pixels, inside it).
    pub fn set_cursor_image(
        &mut self,
        window: Window,
        width: u32,
        height: u32,
        scale: f64,
        hotspot: (u32, u32),
        pixels: &[u8],
    ) -> Result<(), Error> {
        let image =
            CursorImage { width, height, scale, hotspot_x: hotspot.0, hotspot_y: hotspot.1, pixels: bytes::Bytes::copy_from_slice(pixels) };
        let cursor = Cursor { cursor: Some(CursorKind::Image(image)) };
        pw_proto::records::cursor(&cursor)
            .map_err(|_| Error::Invalid("a cursor picture is 1 to 256 pixels a side, filled, with its hotspot inside"))?;
        self.send(&AppMessage::SetCursor { window, cursor })
    }

    /// A popup's new placement rules (its anchor moved, or its size
    /// changed): viewers place it again and the answer comes as
    /// [`Event::PopupConfigured`]. Only for a window made as a popup.
    pub fn set_positioner(&mut self, window: Window, positioner: Positioner) -> Result<(), Error> {
        pw_proto::records::positioner(&positioner).map_err(|_| Error::Invalid("a positioner needs an anchor and a size"))?;
        self.send(&AppMessage::SetPositioner { window, positioner })
    }

    /// Titles longer than the protocol allows (4096 bytes) are cut short.
    pub fn set_title(&mut self, window: Window, title: &str) -> Result<(), Error> {
        let mut title = title.to_string();
        truncate_title(&mut title);
        self.send(&AppMessage::SetTitle { window, title })
    }

    /// Shows `pixels` (packed BGRX, `width`×`height`) in the window, sending
    /// only the `damage` rectangles (all of it if empty, or if the size
    /// changed since the last commit, which the host requires).
    #[allow(clippy::too_many_arguments)]
    pub fn commit(
        &mut self,
        window: Window,
        width: u32,
        height: u32,
        scale: f64,
        pixels: &[u8],
        damage: &[Rect],
        input_serial: u64,
    ) -> Result<(), Error> {
        let stride = width as usize * 4;
        if pixels.len() != stride * height as usize {
            return Err(Error::Invalid("pixels aren't width x height x 4 bytes"));
        }
        check_scale(scale)?;
        let full = [Rect { x: 0, y: 0, width, height }];
        let damage = if damage.is_empty() { &full[..] } else { damage };
        let arena = &mut self.arena;
        let regions = damage
            .iter()
            .filter_map(|r| r.clip(width, height))
            .map(|r| {
                arena.reserve(r.width as usize * r.height as usize * 4);
                for y in r.y..r.y + r.height {
                    let row = &pixels[y as usize * stride..][..stride];
                    arena.extend_from_slice(&row[r.x as usize * 4..(r.x + r.width) as usize * 4]);
                }
                Region { x: r.x, y: r.y, width: r.width, height: r.height, source: Source::Inline(arena.split().freeze()) }
            })
            .collect();
        let pts_us = std::mem::take(&mut self.next_pts);
        self.send(&AppMessage::Commit(Commit {
            whole: None,
            window,
            width,
            height,
            scale,
            format: PixelFormat::Bgrx8888,
            regions,
            input_serial,
            pts_us,
        }))
    }

    /// The next commit is meant to be seen at `pts_us` ([`now_us`]'s clock),
    /// as audio stamped the same; viewers then keep the two together.
    pub fn present_at(&mut self, pts_us: u64) {
        self.next_pts = pts_us;
    }

    /// Opens an audio stream of interleaved f32 samples at `rate` (one of
    /// [`AUDIO_RATES`]) with 1 or 2 channels, tied to `window` if given.
    pub fn open_audio(&mut self, window: Option<Window>, rate: u32, channels: u32, name: &str) -> Result<AudioStream, Error> {
        if !AUDIO_RATES.contains(&rate) {
            return Err(Error::Invalid("audio rates are 8, 12, 16, 24 or 48 kHz"));
        }
        if !(1..=2).contains(&channels) {
            return Err(Error::Invalid("audio has 1 or 2 channels"));
        }
        self.last_stream += 1;
        let stream = self.last_stream;
        self.streams.push((stream, channels));
        let open = ap::AudioOpen { stream, window: window.unwrap_or(0), rate, channels, name: name.to_string() };
        self.send(&AppMessage::AudioOpen(open))?;
        Ok(stream)
    }

    /// Sends a stream's next samples (whole sample frames), the first heard at
    /// `pts_us` ([`now_us`]'s clock). Continuous stamps play gaplessly; a jump
    /// starts the stream afresh from there.
    pub fn write_audio(&mut self, stream: AudioStream, pts_us: u64, samples: &[f32]) -> Result<(), Error> {
        let Some(&(_, channels)) = self.streams.iter().find(|(s, _)| *s == stream) else {
            return Err(Error::Invalid("no such audio stream"));
        };
        if !samples.len().is_multiple_of(channels as usize) {
            return Err(Error::Invalid("samples aren't whole frames"));
        }
        self.arena.reserve(samples.len() * 4);
        for s in samples {
            self.arena.extend_from_slice(&s.to_le_bytes());
        }
        let samples = self.arena.split().freeze();
        self.send(&AppMessage::AudioData { stream, pts_us, samples })
    }

    pub fn close_audio(&mut self, stream: AudioStream) -> Result<(), Error> {
        self.streams.retain(|(s, _)| *s != stream);
        self.send(&AppMessage::AudioClose { stream })
    }

    /// Shows a new picture made of `regions` over the previous one (each
    /// region's pixels packed BGRX); the first commit, and any that changes the
    /// size, must include one covering the whole buffer. For callers that have
    /// the changed pixels at hand, such as a bridge reading an app's buffer.
    pub fn commit_regions(
        &mut self,
        window: Window,
        width: u32,
        height: u32,
        scale: f64,
        regions: Vec<Region>,
        input_serial: u64,
    ) -> Result<(), Error> {
        check_scale(scale)?;
        let pts_us = std::mem::take(&mut self.next_pts);
        self.send(&AppMessage::Commit(Commit {
            whole: None,
            window,
            width,
            height,
            scale,
            format: PixelFormat::Bgrx8888,
            regions,
            input_serial,
            pts_us,
        }))
    }

    /// Shows a buffer shared with the host as the window's picture, entire
    /// (draft 38): memory from `offset` with rows `stride` bytes apart
    /// ([`Source::Shared`]), or a GPU buffer's image from (x, y)
    /// ([`Source::Gpu`]); BGRX, `width`×`height`. Only the `damage`
    /// rectangles changed since the previous picture (all of it if empty).
    /// The host may keep the buffer until [`Event::CommitCopied`] for this
    /// commit (one per such commit, in order), so draw into two or three in
    /// turn.
    #[allow(clippy::too_many_arguments)]
    pub fn commit_buffer(
        &mut self,
        window: Window,
        width: u32,
        height: u32,
        scale: f64,
        whole: Source,
        damage: &[Rect],
        input_serial: u64,
    ) -> Result<(), Error> {
        self.commit_buffer_with_format(window, width, height, scale, PixelFormat::Bgrx8888, whole, damage, input_serial)
    }

    /// As [`Connection::commit_buffer`], the buffer in `format`:
    /// [`PixelFormat::Bgra8888Premultiplied`] for a picture with
    /// transparent parts (its fourth byte alpha, its colours premultiplied
    /// by it), which viewers show transparent there. A GPU buffer's must be
    /// the format it was added in.
    #[allow(clippy::too_many_arguments)]
    pub fn commit_buffer_with_format(
        &mut self,
        window: Window,
        width: u32,
        height: u32,
        scale: f64,
        format: PixelFormat,
        whole: Source,
        damage: &[Rect],
        input_serial: u64,
    ) -> Result<(), Error> {
        check_scale(scale)?;
        let damage = damage.iter().filter_map(|r| r.clip(width, height)).map(|r| [r.x, r.y, r.width, r.height]);
        let damage: Vec<[u32; 4]> = damage.collect();
        let regions = Commit::whole_regions(&whole, format, width, height, damage.into_iter())
            .ok_or(Error::Invalid("a whole buffer is shared memory or a GPU buffer, its offsets within 64 bits"))?;
        let pts_us = std::mem::take(&mut self.next_pts);
        self.send(&AppMessage::Commit(Commit { window, width, height, scale, format, regions, input_serial, pts_us, whole: Some(whole) }))
    }

    pub fn destroy_window(&mut self, window: Window) -> Result<(), Error> {
        self.send(&AppMessage::DestroyWindow { window })
    }

    /// Shares a buffer of memory (a memfd or other shared-memory file) with
    /// the host; commits may then name rectangles of it. The host keeps its
    /// own handle, so the app may close `fd` afterwards.
    pub fn add_buffer(&mut self, fd: BorrowedFd<'_>) -> Result<BufferId, Error> {
        self.share(None, &[fd])
    }

    /// The GPU buffers the host reads: per pixel format, the layouts (on
    /// Linux, DRM format modifiers). Empty: share memory.
    pub fn gpu_formats(&self) -> &[GpuFormat] {
        &self.gpu_formats
    }

    /// Shares a buffer of GPU memory (on Linux, a dmabuf: one descriptor per
    /// plane) with the host, which reads the rectangles commits name on the
    /// GPU ([`Source::Gpu`]). It must be a format and layout
    /// [`Connection::gpu_formats`] lists. The host keeps its own handles.
    pub fn add_gpu_buffer(&mut self, buffer: GpuBuffer, planes: &[BorrowedFd<'_>]) -> Result<BufferId, Error> {
        if planes.len() != buffer.planes.len() || !(1..=MAX_GPU_PLANES).contains(&planes.len()) {
            return Err(Error::Invalid("a GPU buffer has one to four planes, a descriptor each"));
        }
        if !self.gpu_formats.iter().any(|f| f.format == buffer.format && f.layouts.contains(&buffer.layout)) {
            return Err(Error::Invalid("the host doesn't read GPU buffers of that format and layout"));
        }
        self.share(Some(buffer), planes)
    }

    fn share(&mut self, gpu: Option<GpuBuffer>, fds: &[BorrowedFd<'_>]) -> Result<BufferId, Error> {
        self.last_buffer += 1;
        let buffer = self.last_buffer;
        self.out.clear();
        AppMessage::AddBuffer { buffer, gpu }.encode_delimited_into(&mut self.out);
        // The descriptors ride with the message's first bytes.
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_GPU_PLANES))];
        let mut control = rustix::net::SendAncillaryBuffer::new(&mut space);
        control.push(rustix::net::SendAncillaryMessage::ScmRights(fds));
        let sent = rustix::net::sendmsg(&self.stream, &[IoSlice::new(&self.out)], &mut control, rustix::net::SendFlags::NOSIGNAL)
            .map_err(std::io::Error::from)?;
        write_all(&self.stream, &self.out[sent..])?;
        Ok(buffer)
    }

    /// The host forgets the buffer once it has handled the commits before this.
    pub fn remove_buffer(&mut self, buffer: BufferId) -> Result<(), Error> {
        self.send(&AppMessage::RemoveBuffer { buffer })
    }

    /// Changes the window's accessibility tree: node changes (properties set
    /// and cleared), ids removed, root and focus; `input_serial` is the last
    /// input it reflects. A tree that doesn't hang together is dropped and
    /// asked for again ([`Event::A11yResync`]).
    pub fn a11y_update(&mut self, window: Window, update: A11yUpdate, input_serial: u64) -> Result<(), Error> {
        self.send(&AppMessage::A11yUpdate { window, update, input_serial })
    }

    /// Waits for the next event (wake-ups don't end this wait).
    pub fn next_event(&self) -> Event {
        loop {
            if let Some(e) = self.wait(None) {
                return e;
            }
        }
    }

    /// The next event if one is waiting.
    pub fn poll_event(&self) -> Option<Event> {
        self.wait(Some(Duration::ZERO))
    }

    /// Waits up to `timeout` for the next event; None on the timeout or
    /// when woken ([`Connection::waker`]).
    pub fn wait_event(&self, timeout: Duration) -> Option<Event> {
        self.wait(Some(timeout))
    }

    /// A [`Waker`] for this connection's waits (None when events go to a
    /// callback).
    pub fn waker(&self) -> Option<Waker> {
        self.waker.clone()
    }

    /// Waits up to `timeout` (None: until an event or a wake-up).
    pub(crate) fn wait(&self, timeout: Option<Duration>) -> Option<Event> {
        let Some(events) = &self.events else { return Some(Event::Disconnected) };
        if self.gone.get() {
            return Some(Event::Disconnected);
        }
        let item = match timeout {
            None => events.recv().map_err(|_| true),
            Some(Duration::ZERO) => events.try_recv().map_err(|e| e == mpsc::TryRecvError::Disconnected),
            Some(t) => events.recv_timeout(t).map_err(|e| e == mpsc::RecvTimeoutError::Disconnected),
        };
        match item {
            Ok(Item::Event(e)) => {
                self.gone.set(e == Event::Disconnected);
                Some(e)
            }
            Ok(Item::Wake) | Err(false) => None,
            // Every sender gone can't happen while the waker's here; kept for safety.
            Err(true) => Some(Event::Disconnected),
        }
    }

    /// Sends `msg` if the host would take it: past the protocol's limits
    /// it's an [`Error::Invalid`] here, where the host would drop the
    /// connection. The host's own decoder judges, so libap and the host never
    /// disagree; commits and audio, the hot paths, are built here from
    /// arguments already checked.
    fn send(&mut self, msg: &AppMessage) -> Result<(), Error> {
        self.out.clear();
        msg.encode_delimited_into(&mut self.out);
        if !matches!(msg, AppMessage::Commit(_) | AppMessage::AudioData { .. }) {
            let prefix = self.out.iter().position(|b| b & 0x80 == 0).map_or(0, |i| i + 1);
            AppMessage::decode(bytes::Bytes::copy_from_slice(&self.out[prefix..])).map_err(|e| match e {
                pw_proto::DecodeError::Invalid(what) | pw_proto::DecodeError::Missing(what) => Error::Invalid(what),
                pw_proto::DecodeError::TooLarge { .. } => Error::Invalid("a message past the protocol's size limit"),
                pw_proto::DecodeError::Wire(_) => Error::Invalid("a message the host can't read"),
            })?;
        }
        Ok(write_all(&self.stream, &self.out)?)
    }
}

/// A picture's scale: finite and above zero, as the host takes it.
fn check_scale(scale: f64) -> Result<(), Error> {
    if scale.is_finite() && scale > 0.0 { Ok(()) } else { Err(Error::Invalid("a scale is finite and above zero")) }
}

/// Writes all of `data`, with no SIGPIPE if the host has gone: an error
/// instead. Rust programs ignore the signal, but C programs on the C ABI
/// (SDL's driver among them) would be killed by it.
fn write_all(stream: &UnixStream, mut data: &[u8]) -> std::io::Result<()> {
    while !data.is_empty() {
        match rustix::net::send(stream, data, rustix::net::SendFlags::NOSIGNAL) {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(n) => data = &data[n..],
            Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

impl Drop for Connection {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

/// The control channel's commands and replies, for
/// [`Connection::host_control`] (VP's types: the same commands hostctl sends).
pub mod control {
    pub use pw_proto::vp::{
        ControlReply, ControlRequest, ListWindows, MoveWindow, PickColor, ResizeWindowCommand, ScriptedInput, WindowCommand, WindowInfo,
        WindowList, control_reply, control_request,
    };
}

/// An OSC 7501 report's pairs (the text after `OSC 7501 ;`, such as
/// `state=blocked:kind=permission:app=claude:msg=...`) as a status record,
/// or none where the spec says to ignore the report. A terminal on libap
/// passes its programs' reports on with this and
/// [`Connection::set_window_status`].
pub fn status_report(pairs: &str) -> Option<StatusRecord> {
    pw_status::osc::parse(pairs.as_bytes())
}

/// A microphone stream, numbered by this connection.
pub type MicStream = u32;

/// An [`Event::Microphone`]'s samples as floats.
pub fn mic_samples(samples: &[u8]) -> impl Iterator<Item = f32> + '_ {
    samples.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b))
}

/// Now on the host's monotonic clock, in microseconds: the clock audio and
/// presentation times use.
pub fn now_us() -> u64 {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    t.tv_sec as u64 * 1_000_000 + t.tv_nsec as u64 / 1_000
}

/// Where the host listens: `$POST_WAYLAND_SOCKET`, else
/// `$XDG_RUNTIME_DIR/post-wayland/host.sock`.
pub fn default_socket_path() -> Option<PathBuf> {
    std::env::var_os("POST_WAYLAND_SOCKET")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_RUNTIME_DIR").map(|d| Path::new(&d).join("post-wayland").join("host.sock")))
}

fn read_loop(mut stream: UnixStream, welcome: mpsc::Sender<(u32, Vec<GpuFormat>)>, mut on_event: impl FnMut(Event)) {
    let mut deframer = Deframer::for_message::<HostMessage>();
    let mut buf = vec![0u8; 64 << 10];
    // Answers to the app's ClipboardReads arriving in parts (draft 46).
    let mut parts = pw_proto::parts::Joiner::default();
    loop {
        let n = match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        deframer.push(&buf[..n]);
        loop {
            let msg = match deframer.next_message() {
                Ok(Some(bytes)) => match HostMessage::decode(bytes) {
                    Ok(msg) => msg,
                    Err(_) => return on_event(Event::Disconnected),
                },
                Ok(None) => break,
                Err(_) => return on_event(Event::Disconnected),
            };
            let event = match msg {
                HostMessage::Welcome { version, gpu_formats } => {
                    let _ = welcome.send((version, gpu_formats));
                    continue;
                }
                ap::HostMessage::Configure { window, width, height, scale, states } => {
                    Event::Configure { window, width, height, scale, states }
                }
                ap::HostMessage::FrameDone { window } => Event::FrameDone { window },
                ap::HostMessage::Input { window, serial, event, seat } => Event::Input { window, serial, event, seat },
                ap::HostMessage::SeatsChanged(seats) => Event::Seats(seats),
                ap::HostMessage::CloseRequested { window } => Event::CloseRequested { window },
                ap::HostMessage::CommitCopied { window } => Event::CommitCopied { window },
                ap::HostMessage::A11yAction { window, action } => Event::A11yAction { window, action },
                ap::HostMessage::A11yResync { window } => Event::A11yResync { window },
                ap::HostMessage::Theme(t) => Event::Theme(t),
                ap::HostMessage::AccessibilitySettings(s) => Event::AccessibilitySettings(s),
                ap::HostMessage::KeyboardLayout(k) => Event::KeyboardLayout(k),
                ap::HostMessage::SeatKeyboardLayout { seat, layout } => Event::SeatKeyboardLayout { seat, layout },
                ap::HostMessage::PopupConfigured { window, geometry } => Event::PopupConfigured { window, geometry },
                ap::HostMessage::MenuChosen { window, menu, item } => Event::MenuChosen { window, menu, item },
                ap::HostMessage::MenuClosed { window, menu } => Event::MenuClosed { window, menu },
                ap::HostMessage::MenuBarChosen { window, item } => Event::MenuBarChosen { window, item },
                ap::HostMessage::ActionInvoked { action, token } => Event::ActionInvoked { action, token },
                ap::HostMessage::PointerConstraintChanged { window, active } => Event::PointerConstraintChanged { window, active },
                ap::HostMessage::ClipboardOffered { selection, types } => Event::ClipboardOffered { selection, types },
                ap::HostMessage::ClipboardRequest { request, selection, mime } => Event::ClipboardRequest { request, selection, mime },
                ap::HostMessage::ClipboardPart { request, data } => {
                    parts.part(request, &data);
                    continue;
                }
                ap::HostMessage::ClipboardContents { request, data } => {
                    Event::ClipboardContents { request, data: parts.last(request, data).map(|d| d.to_vec()) }
                }
                ap::HostMessage::ActivationToken { request, token } => Event::ActivationToken { request, token },
                ap::HostMessage::CapabilityResult { capability, granted } => Event::CapabilityResult { capability, granted },
                ap::HostMessage::A11yGeometryRequest { window, nodes } => Event::A11yGeometryRequest { window, nodes },
                ap::HostMessage::MicrophoneData { stream, pts_us, samples } => Event::Microphone { stream, pts_us, samples },
                ap::HostMessage::MicrophoneEnded { stream, reason } => Event::MicrophoneEnded { stream, reason },
                ap::HostMessage::CapabilitiesPending(pending) => Event::CapabilitiesPending(pending),
                ap::HostMessage::ShortcutActivated { id } => Event::ShortcutActivated { id },
                ap::HostMessage::CapturePick { request, app_id, windows, desktop } => {
                    Event::CapturePick { request, app_id, windows, desktop }
                }
                ap::HostMessage::HostControlReply(reply) => Event::HostControlReply(reply),
                ap::HostMessage::A11yTreeOf { window, app_id, update } => Event::A11yTreeOf { window, app_id, update },
                ap::HostMessage::A11yWatchEnded { reason } => Event::A11yWatchEnded { reason },
                ap::HostMessage::NotificationClosed { id, activated, reason } => Event::NotificationClosed { id, activated, reason },
                ap::HostMessage::CaptureStarted { stream, title } => Event::CaptureStarted { stream, title },
                ap::HostMessage::CaptureFrame { stream, width, height, pixels } => Event::CaptureFrame { stream, width, height, pixels },
                ap::HostMessage::CaptureEnded { stream, reason, desktop } => Event::CaptureEnded { stream, reason, desktop },
                ap::HostMessage::ShortcutRefused { id, reason } => Event::ShortcutRefused { id, reason },
                ap::HostMessage::DragEntered { window, x, y, types, actions } => Event::DragEntered { window, x, y, types, actions },
                ap::HostMessage::DragMotion { window, x, y } => Event::DragMotion { window, x, y },
                ap::HostMessage::DragLeft { window } => Event::DragLeft { window },
                ap::HostMessage::Dropped { window, x, y, action } => Event::Dropped { window, x, y, action },
                ap::HostMessage::DragEnded { action } => Event::DragEnded { action },
            };
            on_event(event);
        }
    }
    on_event(Event::Disconnected);
}

/// A buffer of shared memory to commit from, for apps that don't map memory
/// themselves: write pixels with [`SharedBuffer::write_at`], share it once
/// with [`Connection::add_buffer`], then commit rectangles of it. A memfd,
/// sealed so it can't shrink under the host.
pub struct SharedBuffer {
    file: File,
}

impl SharedBuffer {
    pub fn new(len: u64) -> Result<Self, Error> {
        use rustix::fs::{MemfdFlags, SealFlags};
        let fd = rustix::fs::memfd_create("libap", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING).map_err(std::io::Error::from)?;
        let file = File::from(fd);
        file.set_len(len)?;
        rustix::fs::fcntl_add_seals(&file, SealFlags::SHRINK | SealFlags::SEAL).map_err(std::io::Error::from)?;
        Ok(Self { file })
    }

    /// Writes `data` at `offset` (writing past the end grows the buffer).
    pub fn write_at(&self, offset: u64, data: &[u8]) -> Result<(), Error> {
        Ok(self.file.write_all_at(data, offset)?)
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_titles_are_cut_at_a_character_boundary() {
        let max = pw_proto::records::MAX_TITLE;
        // "é" is two bytes: one straddling the limit goes whole.
        let mut title = format!("{}é", "a".repeat(max - 1));
        truncate_title(&mut title);
        assert_eq!(title, "a".repeat(max - 1));
        let mut short = "Hello".to_string();
        truncate_title(&mut short);
        assert_eq!(short, "Hello");
    }
}
