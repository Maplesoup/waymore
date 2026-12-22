//! The viewer SDK core: a mirror of the host session as one viewer sees it.
//!
//! Host messages go in ([`Viewer::handle`]); what the viewer must do comes out
//! as [`Effect`]s: send an ack, open or close a native window, show a new
//! picture. Every frame is decoded (deltas need the one before), but showing
//! is the presenter's business: one slower than decoding shows the newest
//! picture and skips the rest. User input goes out through [`Viewer::input`],
//! numbered in the order it happened.
//!
//! Audio: the core tracks the session's streams and whether this viewer plays
//! them (the host decides: decision 20); packets arrive as datagrams
//! ([`Viewer::datagram`]) and go to a [`Speaker`] while it listens.
//!
//! Pure: no I/O, clocks or threads. Decompression is a port
//! ([`pw_frame::Decompressor`]); the presenter, speaker and UI events are the
//! ports a platform adapter implements ([`Presenter`], [`Speaker`], [`UiEvent`]).
//!
//! Steady state allocates nothing: payloads decompress into reused buffers; a
//! delta is applied in place when the presenter has let go of the picture,
//! and otherwise builds the next picture in one pass into a spare buffer
//! taken back from an earlier frame the presenter has since dropped.

use std::{collections::BTreeMap, sync::Arc};

pub mod aids;
pub mod canvas;
pub mod cursor;
pub mod desktop;
pub mod files;
pub mod keys;
pub mod magnify;
pub mod menu;
pub mod osk;
pub mod place;
pub mod predict;
pub mod status;
pub mod visual;

pub use pw_a11y::{Tree as A11yTree, TreeError};
use pw_frame::{
    Decoded, Decompressor, FrameError, NoVideo, VideoCodec, VideoDecoder, VideoError, apply_delta, apply_delta_into, tiles::TileStore,
    video,
};

/// Tile cache slots a viewer keeps by default: 32 MB.
pub const DEFAULT_TILE_SLOTS: u32 = 2048;
use pw_proto::{
    VERSION,
    common::{
        A11yAction, A11yUpdate, AccessibilitySettings, ConstraintKind, InputEvent, KeyboardLayout, Menu, Positioner, Rect, ScrollArea,
        ScrollMode, Selection, TextField, Theme, WindowRole,
    },
    vp::{self, AudioStreamId, HostDatagram, HostMessage, Update, ViewerMessage, WindowId},
};

/// Frames held for a window not yet announced (its frames travel on another
/// stream than the announcement, so they can arrive first).
pub const MAX_EARLY_FRAMES: usize = 64;

/// What a [`Viewer`] holds for the host at most (bounded state). A host that
/// goes past one is broken: the viewer stops with [`ViewerError::Limit`]
/// (and a reconnecting shell starts again).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewerLimits {
    /// Windows at once.
    pub windows: usize,
    /// Audio streams at once.
    pub streams: usize,
    /// Windows not yet announced that frames may be held for.
    pub early_windows: usize,
    /// Frames held for each of them.
    pub early_frames: usize,
    /// Video decoders at once (windows lossy now; a window's goes when it's
    /// lossless again).
    pub video_decoders: usize,
    /// Frames of a window waiting behind a picture its decoder is still
    /// decoding (one that answers later). The host sends few unacknowledged.
    pub frames_waiting: usize,
    /// Bytes of accessibility trees, all windows together.
    pub a11y_bytes: usize,
}

impl Default for ViewerLimits {
    fn default() -> Self {
        // The host's own limits are lower (per app and in all).
        Self {
            windows: 4096,
            streams: 256,
            early_windows: 16,
            early_frames: MAX_EARLY_FRAMES,
            video_decoders: 16,
            frames_waiting: 32,
            a11y_bytes: 4 * pw_a11y::MAX_TREE_BYTES,
        }
    }
}

/// A window of the session, as this viewer has it.
#[derive(Debug)]
pub struct RemoteWindow {
    pub id: WindowId,
    pub title: String,
    /// For the local window manager's rules: give it to the native window
    /// (Wayland's app id, X11's class).
    pub app_id: String,
    /// Logical size, as the host last announced or the viewer last asked.
    pub width: u32,
    pub height: u32,
    pub picture: Option<Picture>,
    /// The window's accessibility tree, which the platform's screen reader
    /// queries locally (decision 18).
    pub a11y: A11yTree,
    /// What it is and where it goes (decisions 16 and 26): its role, the
    /// window it belongs to, an offset from it, a popup's placement rules.
    pub role: WindowRole,
    pub parent: WindowId,
    pub offset: Option<(f64, f64)>,
    pub positioner: Option<Positioner>,
    /// Which of its rules `positioner` is (draft 41): a presenter says the
    /// rules it placed by in [`UiEvent::PopupPlaced`].
    pub rules: u32,
    pub grab: bool,
    /// What it shows besides pixels: its menu bar as data, its icon (draft
    /// 45; no pictures: none), its focused text field and caret (on the
    /// driving viewer, with the input it reflects), its scroll areas, a
    /// pointer constraint, whether shortcuts go to it.
    pub menu_bar: Menu,
    pub icon: pw_proto::common::Icon,
    pub text_field: Option<(TextField, u64)>,
    /// Bound: MAX_SCROLL_AREAS, checked on decode.
    pub scroll_areas: Vec<ScrollArea>,
    pub constraint: (ConstraintKind, Option<Rect>),
    pub inhibit_shortcuts: bool,
    /// Its programs' status records (draft 24, OSC 7501's), as the host
    /// sent them; [`status`] has the most pressing, the words for it and the
    /// rule for telling the user.
    pub status: status::Records,
    /// Made by the host itself (a permission prompt, the lock screen):
    /// present it distinctly, "System: ...", so apps can't pass for one.
    pub system: bool,
    /// The last tree update applied (its `seq`), and a focus move that came
    /// ahead of its update by datagram: (the update's seq, the node).
    a11y_seq: u64,
    focus_ahead: Option<(u64, u64)>,
    /// Bound: text runs asked about; when it outnumbers the tree's nodes, runs no longer in the tree are forgotten (so within the tree's nodes plus one request, MAX_GEOMETRY_NODES).
    /// Text runs whose geometry this viewer asked for, and whether the next
    /// update must look at the whole tree for runs to ask about.
    geometry_asked: std::collections::BTreeSet<u64>,
    geometry_scan: bool,
    /// Predictive echo and scrolling (decisions 21 and 22): what to draw
    /// over the picture now, if anything. The text overlay is in logical
    /// pixels; the scroll is picture rows to shift the scrolling region up
    /// (negative: down), its uncovered rows from [`RemoteWindow::remembered_row`].
    pub text_prediction: Option<predict::TextOverlay>,
    pub scroll_prediction: Option<i64>,
    predict: Predictions,
    /// The GPU buffers passed for it (draft 38), by slot, as the app
    /// described them; the presenter imports each when told
    /// ([`Presenter::gpu_buffer`]). Bound: PASSED_SLOTS, fixed.
    pub gpu_buffers: [Option<vp::GpuBuffer>; vp::PASSED_SLOTS as usize],
    /// The last frame acknowledged, and whether acknowledgements wait for
    /// the presenter to show each frame (from a GPU frame until it shows a
    /// later picture of its own: [`Viewer::shown`]).
    acked: u64,
    awaiting_shown: bool,
}

/// A window's predictors.
#[derive(Debug, Default)]
struct Predictions {
    text: predict::TextPredictor,
    scroll: predict::ScrollPredictor,
    rows: predict::RowCache,
    /// A caret not yet shown: applied once a picture reflects its input.
    caret: Option<predict::Caret>,
}

impl RemoteWindow {
    fn new(a: vp::AddedWindow) -> Self {
        Self {
            id: a.window,
            title: a.title,
            app_id: a.app_id,
            width: a.width,
            height: a.height,
            picture: None,
            a11y: A11yTree::default(),
            role: a.role,
            parent: a.parent,
            offset: a.offset,
            positioner: a.positioner,
            rules: a.rules,
            grab: a.grab,
            menu_bar: Menu::default(),
            icon: Default::default(),
            text_field: None,
            scroll_areas: Vec::new(),
            constraint: (ConstraintKind::None, None),
            inhibit_shortcuts: false,
            status: Default::default(),
            system: a.system,
            a11y_seq: 0,
            gpu_buffers: Default::default(),
            acked: 0,
            awaiting_shown: false,
            focus_ahead: None,
            geometry_asked: Default::default(),
            geometry_scan: true,
            text_prediction: None,
            scroll_prediction: None,
            predict: Predictions::default(),
        }
    }

    /// The scrolling region (picture rows) a scroll prediction shifts.
    pub fn scroll_region(&self) -> Option<(u32, u32)> {
        self.predict.rows.region()
    }

    /// A row the scrolling region showed before, by its position relative to
    /// the region's top (negative: above it), as packed picture pixels.
    pub fn remembered_row(&self, region_row: i64) -> Option<&[u8]> {
        self.predict.rows.row(region_row)
    }

    /// Picture row `y` as it shows under a predicted scroll: the row shifted
    /// into its place, or one the region showed before; the picture's own
    /// with no scroll predicted. None: nothing known to show there (a row
    /// past the picture, or one uncovered that was never seen).
    pub fn predicted_row(&self, y: u32) -> Option<&[u8]> {
        let picture = self.picture.as_ref()?;
        let stride = picture.width as usize * 4;
        let row = |r: i64| -> Option<&[u8]> {
            let r = usize::try_from(r).ok().filter(|&r| r < picture.height as usize)?;
            picture.pixels.get(r * stride..(r + 1) * stride)
        };
        match self.scroll_prediction.zip(self.scroll_region()) {
            Some((offset, (top, bottom))) if (top..bottom).contains(&y) => {
                let from = i64::from(y) + offset;
                if (i64::from(top)..i64::from(bottom)).contains(&from) { row(from) } else { self.remembered_row(from - i64::from(top)) }
            }
            _ => row(i64::from(y)),
        }
    }

    /// Remembered rows that came back into view and matched the app's rows,
    /// and those that didn't.
    pub fn remembered_rows(&self) -> (u64, u64) {
        (self.predict.rows.matched, self.predict.rows.mismatched)
    }

    /// The last text misprediction: predicted caret (x, y), actual (x, y).
    pub fn last_text_miss(&self) -> Option<((f64, f64), (f64, f64))> {
        self.predict.text.last_miss
    }

    /// Predictions confirmed and missed so far: (text, scroll), each (confirmed, missed).
    pub fn prediction_stats(&self) -> ((u64, u64), (u64, u64)) {
        let (t, s) = (&self.predict.text, &self.predict.scroll);
        ((t.confirmed, t.mispredicted), (s.confirmed, s.mispredicted))
    }

    /// How scrolling may be predicted (decision 22): as the app's areas
    /// declare, else remember (confirmation switches it off where wrong).
    fn scroll_mode(&self) -> ScrollMode {
        if self.scroll_areas.is_empty() {
            return ScrollMode::Remember;
        }
        let modes = || self.scroll_areas.iter().map(|a| a.mode());
        if modes().any(|m| m == ScrollMode::Beyond) {
            ScrollMode::Beyond
        } else if modes().any(|m| m == ScrollMode::Remember) {
            ScrollMode::Remember
        } else {
            ScrollMode::None
        }
    }

    /// Recomputes what's predicted over the picture.
    fn predict(&mut self, measure: &dyn predict::TextMeasure) {
        self.text_prediction = self.predict.text.overlay(f64::from(self.width), measure);
        self.scroll_prediction = match self.scroll_mode() {
            ScrollMode::None => None,
            _ => self.predict.scroll.offset().map(|o| self.predict.rows.clamp(o)).filter(|&o| o != 0),
        };
    }

    /// Applies the caret waiting for the picture that shows it.
    fn show_caret(&mut self, measure: &dyn predict::TextMeasure) {
        let shown = self.picture.as_ref().map_or(0, |p| p.input_seq);
        if self.predict.caret.as_ref().is_some_and(|c| c.input_seq <= shown) {
            let caret = self.predict.caret.take();
            self.predict.text.caret(caret, measure);
        }
    }
}

/// A decoded picture: packed BGRX, `width`×`height` buffer pixels at `scale`.
#[derive(Clone, Debug, PartialEq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub seq: u64,
    /// The last of this viewer's inputs it reflects.
    pub input_seq: u64,
    /// Bound: one picture of the window (MAX_DIMENSION a side, checked on decode).
    /// Shared with the presenter, which should drop it once drawn: the next
    /// delta then changes it in place.
    pub pixels: Arc<Vec<u8>>,
    /// What this picture changed from the one before it (x, y, width,
    /// height in picture pixels: rows a delta touched, the whole width);
    /// None: anything may have (a keyframe, video, a new size).
    pub damage: Option<[u32; 4]>,
    /// Draft 38: the picture is in the window's passed GPU buffer, shown as
    /// it is (`pixels` is then empty). Getting it means showing it: tell the
    /// viewer with [`Viewer::shown`] once it's on screen.
    pub gpu: Option<GpuPicture>,
    /// Its pixels' format: BGRX (opaque), or premultiplied BGRA, whose
    /// transparent parts (a menu's rounded corners) should show what's
    /// behind the window ([`Picture::alpha`]).
    pub format: pw_proto::common::PixelFormat,
}

impl Picture {
    /// Whether its fourth byte is alpha (premultiplied BGRA), so the window
    /// has transparent parts.
    pub fn alpha(&self) -> bool {
        self.format == pw_proto::common::PixelFormat::Bgra8888Premultiplied
    }
}

/// Where a picture is in a passed GPU buffer (draft 38): the window's
/// [`RemoteWindow::gpu_buffers`] slot, and its top-left pixel there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuPicture {
    pub slot: u32,
    pub x: u32,
    pub y: u32,
}

/// The most app ids whose actions (draft 49) a viewer keeps: more than a
/// device offers places for.
pub const MAX_ACTION_APPS: usize = 256;

/// The keys a keyboard layout table keeps ([`Viewer::keyboard_layout`]):
/// more than a keyboard's printable keys.
pub const LAYOUT_KEYS: usize = 128;

/// What the viewer must do after a host message.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    Send(ViewerMessage),
    /// The host accepted us.
    Welcomed,
    WindowAdded(WindowId),
    WindowRemoved(WindowId),
    TitleChanged(WindowId),
    /// The window has a new picture to show.
    Present(WindowId),
    /// A GPU buffer was passed for the window as `slot` (draft 38), in
    /// [`RemoteWindow::gpu_buffers`]: import it (its handles are the
    /// transport's).
    GpuBuffer {
        window: WindowId,
        slot: u32,
    },
    /// The window's GPU buffer `slot` is gone: drop what was imported.
    GpuBufferGone {
        window: WindowId,
        slot: u32,
    },
    /// The window's accessibility tree changed (already applied to
    /// [`RemoteWindow::a11y`]); `input_seq` is the last input it reflects.
    A11yChanged {
        window: WindowId,
        update: A11yUpdate,
        input_seq: u64,
    },
    AudioStarted(vp::AudioStart),
    AudioEnded(AudioStreamId),
    /// This viewer started or stopped playing audio.
    AudioRouting {
        listening: bool,
    },
    /// A packet to play.
    AudioPacket(vp::AudioPacket),
    /// Capture the microphone (draft 17) for these apps, or stop: send what
    /// it hears with [`Viewer::microphone`], 10 ms Opus packets at 48 kHz
    /// mono. While on, show that it's in use, and by whom (decision 8).
    Microphone {
        on: bool,
        apps: Vec<String>,
    },
    /// Show a notification (draft 23; the same id again replaces it): answer
    /// with [`Viewer::notification_answered`] when the user clicks or
    /// dismisses it.
    Notification(Notification),
    /// Take a notification down (its app closed it, or another device drives).
    NotificationWithdrawn(u64),
    /// Apps acting on other apps' windows now (draft 25; empty: none): show
    /// it plainly while it isn't empty. [`Viewer::take_back`] gives the user
    /// a key to revoke their control.
    AppsInControl(Vec<String>),
    /// The actions of the apps named `app_id` changed (draft 49; none: they
    /// have none): offer them where the device offers a program's, and
    /// send the person's choice as [`UiEvent::InvokeAction`].
    AppActions {
        app_id: String,
        actions: Vec<pw_proto::common::AppAction>,
    },
    /// A window's status record was set or cleared (draft 24; the window's
    /// records are in [`RemoteWindow::status`]): the report, and the record
    /// with its id before.
    WindowStatus {
        window: WindowId,
        record: pw_proto::common::StatusRecord,
        before: Option<pw_proto::common::StatusRecord>,
    },
    /// A window's menu bar, text field, scroll areas, constraint or shortcut
    /// inhibit changed (read them from [`RemoteWindow`]).
    WindowChanged(WindowId),
    /// Show this menu natively at `anchor`; answer with [`Viewer::menu_choice`].
    ShowMenu {
        window: WindowId,
        menu: u32,
        items: Menu,
        anchor: Rect,
    },
    WarpPointer {
        window: WindowId,
        x: f64,
        y: f64,
    },
    /// Focus this window (an app activated it with a valid token).
    FocusWindow(WindowId),
    /// Flash or badge this window; don't focus it.
    DemandsAttention(WindowId),
    /// An app rang the system bell for this window (0: none; draft 36):
    /// ring the device's bell if `audible` (the session's audio plays
    /// here), and flash the window (every window, for none) if `visual`
    /// (the settings' visual alerts are on).
    Bell {
        window: WindowId,
        audible: bool,
        visual: bool,
    },
    /// The theme, accessibility settings or layout record changed.
    ThemeChanged,
    SettingsChanged,
    LayoutChanged,
    /// The session's selection changed (copy it to the device's clipboard).
    ClipboardOffered {
        selection: Selection,
        types: Vec<String>,
    },
    /// The host wants a type the device offered: answer with [`Viewer::clipboard_data`].
    ClipboardRequest {
        request: u32,
        selection: Selection,
        mime: String,
    },
    ClipboardContents {
        request: u32,
        data: Option<bytes::Bytes>,
    },
    /// The host wants bytes of a file the device offered (draft 47): answer
    /// with [`UiEvent::FileData`] (a presenter that can't, missing).
    FileRead {
        read: u32,
        transfer: u32,
        entry: u32,
        offset: u64,
        length: u32,
    },
    /// Do this in the device's transfers folder (draft 48: an app's files
    /// pulled for the device's paste, [`Viewer::set_transfers`]).
    FileStore(pw_files::Store),
    /// A session app started a drag in this window (draft 33): run it on
    /// the device ([`Presenter::drag_started`]).
    DragStarted {
        window: WindowId,
        types: Vec<String>,
        actions: u32,
        icon: Option<pw_proto::common::CursorImage>,
    },
    /// What the app under the drag said, or (`finished`) how the device's
    /// drop into the session went.
    DragStatus {
        window: WindowId,
        accepted: bool,
        action: u32,
        finished: bool,
    },
    /// The window's app asks to enter (`on`) or leave a state (draft 34):
    /// the presenter decides, and gives the states with the window's size.
    StateRequested {
        window: WindowId,
        state: pw_proto::common::WindowState,
        on: bool,
    },
    ControlReply(vp::ControlReply),
    /// Say this through the platform's screen reader (`system`: from a
    /// host-made window, so say so).
    Announce {
        window: WindowId,
        text: String,
        assertive: bool,
        system: bool,
    },
    /// The window's app id changed ([`RemoteWindow::app_id`]).
    AppIdChanged(WindowId),
    /// Show this cursor while the pointer is over the window, until the next
    /// (the viewer doesn't keep it: the presenter does, with its window).
    Cursor {
        window: WindowId,
        cursor: pw_proto::common::Cursor,
    },
    /// A popup's placement rules changed ([`RemoteWindow::positioner`]):
    /// place it again and answer with [`Viewer::popup_placed`].
    Repositioned(WindowId),
}

/// The host broke the protocol; the connection can't continue.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ViewerError {
    #[error("the host speaks protocol draft {0}, not {VERSION}")]
    Version(u32),
    #[error("message before Welcome")]
    NotWelcomed,
    #[error("frame {got} of window {window} came after {expected}")]
    OutOfOrder { window: WindowId, got: u64, expected: u64 },
    #[error("too many frames for window {0} before it was announced")]
    TooEarly(WindowId),
    #[error("frame {seq} of window {window}: {error}")]
    Frame { window: WindowId, seq: u64, error: FrameError },
    #[error("accessibility tree of window {window}: {error}")]
    A11y { window: WindowId, error: TreeError },
    #[error("frame {seq} of window {window}: {error}")]
    Video { window: WindowId, seq: u64, error: VideoError },
    #[error("the host went past this viewer's limit of {limit} {what}")]
    Limit { what: &'static str, limit: usize },
    #[error("a GPU buffer for window {0} in a format or layout this viewer doesn't import")]
    Unimported(WindowId),
    #[error("frame {seq} of window {window} isn't within a GPU buffer passed for it")]
    NotInGpuBuffer { window: WindowId, seq: u64 },
}

/// An app's notification, to show on this device (draft 23).
#[derive(Clone, Debug, PartialEq)]
pub struct Notification {
    /// The host's number for it: the same again replaces it.
    pub id: u64,
    pub app_id: String,
    pub summary: String,
    pub body: String,
    /// 0 low, 1 normal, 2 critical.
    pub urgency: u32,
}

/// Something the user did, for the shell to pass on (sent by a platform adapter).
#[derive(Clone, Debug, PartialEq)]
pub enum UiEvent {
    /// 10 ms the microphone heard (Opus, 48 kHz mono), from the [`Speaker`]
    /// while it captures.
    Microphone(bytes::Bytes),
    /// A picture a video decoder that answered later decoded for `window`
    /// (packed BGRX at its frame's size), or why it couldn't: for
    /// [`Viewer::video_decoded`].
    VideoDecoded {
        window: WindowId,
        picture: Result<Vec<u8>, String>,
    },
    /// The user clicked (`activated`) or dismissed a notification.
    NotificationAnswered {
        notification: u64,
        activated: bool,
    },
    Input {
        window: WindowId,
        event: InputEvent,
    },
    /// The presenter shows frame `seq` of the window now ([`Viewer::shown`]).
    Shown {
        window: WindowId,
        seq: u64,
    },
    /// The platform's window is now this logical size, in these states
    /// (draft 34; a presenter without states gives the default), at this
    /// scale: its buffer pixels per logical pixel (draft 35; 1 if unknown).
    Resize {
        window: WindowId,
        width: u32,
        height: u32,
        scale: f64,
        states: pw_proto::common::WindowStates,
    },
    Close {
        window: WindowId,
    },
    /// The platform's assistive technology asked a node to act.
    A11yAction {
        window: WindowId,
        action: A11yAction,
    },
    /// The platform's key repeat: the delay in milliseconds and the rate
    /// per second (0: none). The SDK repeats held keys at it (decision 23).
    KeyRepeat {
        delay_ms: u32,
        rate: u32,
    },
    /// The platform's screen reader started or stopped (trees flow only while it runs).
    ScreenReader {
        active: bool,
    },
    /// Play audio even when not the viewer the user is driving.
    AudioPreference {
        always: bool,
    },
    /// The user chose an item of a menu the host showed (0: dismissed it).
    MenuChoice {
        window: WindowId,
        menu: u32,
        item: u32,
    },
    /// The user chose an item of the window's menu bar
    /// ([`RemoteWindow::menu_bar`], drawn natively).
    MenuBarChoice {
        window: WindowId,
        item: u32,
    },
    /// The person invoked one of an app's actions ([`Effect::AppActions`]).
    InvokeAction {
        app_id: String,
        action: String,
    },
    /// Where the platform put a popup, in its parent's logical pixels, by
    /// which of its rules ([`RemoteWindow::rules`] when it placed it: the
    /// platform may answer rules that have since changed, and the host drops
    /// that answer).
    PopupPlaced {
        window: WindowId,
        geometry: Rect,
        rules: u32,
    },
    /// The device's light or dark preference (now, or changed).
    Appearance {
        dark: bool,
    },
    /// The device's keyboard layout as a table (now, or changed; decision 23).
    KeyboardLayout(KeyboardLayout),
    /// The layout's authority writes the layout (desktop mode).
    SetLayout(vp::LayoutRecord),
    /// The platform can (or can't) show the window now: minimized, on
    /// another workspace, the screen locked (0: every window).
    WindowShown {
        window: WindowId,
        shown: bool,
    },
    /// The platform engaged or released a window's pointer constraint.
    ConstraintChanged {
        window: WindowId,
        active: bool,
    },
    /// The device's clipboard (or primary selection) changed: these types can
    /// be read from it (another program on the device copied).
    ClipboardOffer {
        selection: Selection,
        types: Vec<String>,
    },
    /// The device's answer to [`Presenter::clipboard_request`] (None: it
    /// couldn't give that type).
    ClipboardData {
        request: u32,
        data: Option<bytes::Bytes>,
    },
    /// A program on the device pastes the session's selection in this type
    /// (`request` is the presenter's; the answer comes to
    /// [`Presenter::clipboard_contents`]).
    ClipboardRead {
        request: u32,
        selection: Selection,
        mime: String,
    },
    /// A drag on the device is over a session window (draft 33), at logical
    /// coordinates; a drag from another program brings its types and
    /// actions, the session's own none.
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
    /// The answer to [`Presenter::file_read`] (None: it couldn't).
    FileData {
        read: u32,
        data: Option<bytes::Bytes>,
    },
}

/// A non-visual viewer's windows' colour (draft 42), as BGRX: the theme's
/// background, else by its light or dark scheme (dark unless light).
fn plain_colour(theme: &Theme) -> [u8; 4] {
    let rgba = theme.colors.as_ref().map_or(0, |c| c.background);
    let rgba = match rgba {
        0 if theme.color_scheme == pw_proto::common::ColorScheme::Light as i32 => 0xf6f5_f4ff,
        0 => 0x2424_24ff,
        rgba => rgba,
    };
    let [r, g, b, _] = rgba.to_be_bytes();
    [b, g, r, 0xff]
}

/// Types the protocol can carry, in the device's order: none empty or longer
/// than 256 bytes, no repeats, at most 64 (programs list their best first).
fn carried_types(types: Vec<String>) -> Vec<String> {
    let mut kept: Vec<String> = Vec::with_capacity(types.len().min(pw_proto::records::MAX_CLIPBOARD_TYPES));
    for t in types {
        if kept.len() < pw_proto::records::MAX_CLIPBOARD_TYPES
            && !t.is_empty()
            && t.len() <= pw_proto::records::MAX_NAME
            && !kept.contains(&t)
        {
            kept.push(t);
        }
    }
    kept
}

/// One drag action, or none.
fn one_action(action: u32) -> u32 {
    if matches!(action, 1 | 2 | 4) { action } else { 0 }
}

/// The key that takes control back from apps in control (draft 25): its
/// W3C code and the modifiers held, Control+Alt+Escape. See [`Viewer::take_back`].
pub const TAKE_BACK: (&str, u32) = ("Escape", pw_proto::common::Modifiers::CONTROL | pw_proto::common::Modifiers::ALT);

/// The memory of shared pictures (VP draft 32), on transports that carry
/// it (the local socket's adapter implements it): the host's slots for each
/// window, as their `SharedSlot` messages brought them.
pub trait SharedSlots: Send {
    /// Fills `out` from slot `slot` of `window`, from byte `offset`; false if
    /// there's no such slot or it's too short.
    fn read(&mut self, window: WindowId, slot: u32, offset: u64, out: &mut [u8]) -> bool;
    /// The window is gone: its slots (and passed buffers) may go.
    fn forget(&mut self, window: WindowId);
    /// Whether it also holds apps' buffers passed through (draft 38).
    fn takes_passed(&self) -> bool {
        false
    }
    /// Fills `out` from passed buffer `slot` of `window`, from byte
    /// `offset`; false if there's no such buffer or it's too short.
    fn read_passed(&mut self, window: WindowId, slot: u32, offset: u64, out: &mut [u8]) -> bool {
        let _ = (window, slot, offset, out);
        false
    }
    /// The GPU buffers the viewer's presenter imports (draft 38): per
    /// format, the layouts. The presenter is told of each passed with
    /// [`Presenter::gpu_buffer`] and shows pictures in them as they are.
    fn imports_gpu(&self) -> Vec<vp::GpuFormat> {
        Vec::new()
    }
}

/// Shows remote windows (implemented by a platform adapter: one native window
/// per remote window, decision 11's per-window mode).
pub trait Presenter {
    /// The session's accessibility settings changed (their visual aids,
    /// such as the colour filter, are the presenter's to apply); each
    /// window is presented again after.
    fn settings_changed(&mut self, _settings: &AccessibilitySettings) {}
    fn window_added(&mut self, window: &RemoteWindow);
    fn window_removed(&mut self, id: WindowId);
    fn title_changed(&mut self, window: &RemoteWindow);
    /// The window has a new picture; a presenter slower than this shows only the newest.
    /// A picture in a GPU buffer ([`Picture::gpu`]) is shown as it is; once
    /// it's on screen, and each picture after it until one of the SDK's own
    /// is, say so with [`UiEvent::Shown`].
    fn present(&mut self, window: &RemoteWindow);
    /// A GPU buffer was passed for the window as `slot` (draft 38;
    /// [`RemoteWindow::gpu_buffers`]): import it, taking its handles from
    /// the transport. Only for presenters whose transport asks for GPU
    /// buffers ([`SharedSlots::imports_gpu`]).
    fn gpu_buffer(&mut self, _window: &RemoteWindow, _slot: u32) {}
    /// The window's GPU buffer `slot` is gone: drop what was imported (a
    /// window's go with it).
    fn gpu_buffer_gone(&mut self, _window: WindowId, _slot: u32) {}
    /// The window's accessibility tree changed by `update` (valid: the core checked it).
    fn accessibility_changed(&mut self, window: &RemoteWindow, update: &A11yUpdate);
    /// The window's menu bar, icon, text field, scroll areas, constraint or
    /// shortcut inhibit changed.
    fn window_changed(&mut self, _window: &RemoteWindow) {}
    /// Show a menu natively; the platform answers through
    /// [`UiEvent::MenuChoice`].
    fn show_menu(&mut self, _window: &RemoteWindow, _menu: u32, _items: &Menu, _anchor: Rect) {}
    fn warp_pointer(&mut self, _window: &RemoteWindow, _x: f64, _y: f64) {}
    fn focus(&mut self, _window: &RemoteWindow) {}
    fn demand_attention(&mut self, _window: &RemoteWindow) {}
    /// Ring the device's bell (draft 36), for the window if there is one.
    fn bell(&mut self, _window: Option<&RemoteWindow>) {}
    /// Flash the window for a visual alert (draft 36): briefly, about
    /// [`visual::FLASH_MS`]. The shell keeps flashes at most
    /// [`visual::Flashes`] allows.
    fn flash(&mut self, _window: &RemoteWindow) {}
    /// What the input aids hold changed from `before` (sticky keys'
    /// modifiers latched or locked, mouse keys' button; [`aids::Held`]):
    /// show [`aids::Held::shown`] plainly while there is something, and
    /// have the screen reader say [`aids::Held::told`] in the window with
    /// the keys. The shell then gives every window its title again, for
    /// presenters that mark them.
    fn aids_held(&mut self, _held: &aids::Held, _before: &aids::Held) {}
    /// Have the platform's screen reader say `text` now (interrupting if
    /// assertive). A system window's announcements must be told apart.
    fn announce(&mut self, _window: &RemoteWindow, _text: &str, _assertive: bool) {}
    /// The window's app id changed ([`RemoteWindow::app_id`]).
    fn app_id_changed(&mut self, _window: &RemoteWindow) {}
    /// Show this cursor while the pointer is over the window, until the next.
    fn cursor(&mut self, _window: &RemoteWindow, _cursor: &pw_proto::common::Cursor) {}
    /// A popup's placement rules changed ([`RemoteWindow::positioner`]):
    /// place it again and answer through [`UiEvent::PopupPlaced`].
    fn repositioned(&mut self, _window: &RemoteWindow) {}
    /// The session layout record changed (and whether this viewer is its
    /// authority): desktop mode lays the windows out by it.
    fn layout_changed(&mut self, _record: &vp::LayoutRecord, _authority: bool) {}
    /// This viewer captures the microphone for these apps (empty: it
    /// doesn't): show it, plainly (decision 8). The shell then re-announces
    /// every window's title, for presenters that mark them.
    fn microphone_in_use(&mut self, _apps: &[String]) {}
    /// Show an app's notification on the device (the same id again replaces
    /// it); send the user's click or dismissal as
    /// [`UiEvent::NotificationAnswered`]. A presenter that can't show them
    /// leaves them be: they wait at the host.
    fn notification(&mut self, _notification: &Notification) {}
    /// Take a notification down.
    fn notification_withdrawn(&mut self, _id: u64) {}
    /// These apps are acting on other apps' windows (empty: none): show it
    /// plainly, as the microphone in use is shown (decision 8), and say how
    /// to take control back ([`TAKE_BACK`]).
    fn apps_in_control(&mut self, _apps: &[String]) {}
    /// The actions of the apps named `app_id` (draft 49; none: they have
    /// none): offer them where the device offers a program's (Windows' jump
    /// lists), and send the person's choice as [`UiEvent::InvokeAction`].
    fn app_actions(&mut self, _app_id: &str, _actions: &[pw_proto::common::AppAction]) {}
    /// A window's status record was set or cleared (`record`; `before`,
    /// the record with its id before; all of them in
    /// [`RemoteWindow::status`]): show the most pressing ([`status::mark`]),
    /// and tell the user what [`status::alert`] says to, by notification
    /// while another window has the keys, by the screen reader while this
    /// one has.
    fn status_changed(
        &mut self,
        _window: &RemoteWindow,
        _record: &pw_proto::common::StatusRecord,
        _before: Option<&pw_proto::common::StatusRecord>,
    ) {
    }
    /// The session's selection changed: make it the device's (the types are
    /// read when something on the device pastes, through
    /// [`UiEvent::ClipboardRead`]).
    fn clipboard_offered(&mut self, _selection: Selection, _types: &[String]) {}
    /// The host wants a type the device offered. True: the presenter will
    /// answer with [`UiEvent::ClipboardData`]; false (no device clipboard),
    /// the shell answers that it has nothing.
    fn clipboard_request(&mut self, _request: u32, _selection: Selection, _mime: &str) -> bool {
        false
    }
    /// The answer to the presenter's [`UiEvent::ClipboardRead`].
    fn clipboard_contents(&mut self, _request: u32, _data: Option<&[u8]>) {}
    /// The host wants `length` bytes from `offset` of entry `entry` of a
    /// file list the device offered (draft 47; [`files::Offers`]). True:
    /// the presenter will answer with [`UiEvent::FileData`]; false, the
    /// shell answers that it can't.
    fn file_read(&mut self, _read: u32, _transfer: u32, _entry: u32, _offset: u64, _length: u32) -> bool {
        false
    }
    /// Carries out an operation in the device's transfers folder (draft 48:
    /// an app's files pulled for a paste on the device). A presenter given
    /// none ([`Viewer::set_transfers`] not called) never gets one.
    fn file_store(&mut self, _op: &pw_files::Store) {}
    /// A session app started a drag in this window (draft 33): run it as
    /// the window's own drag on the device, its types read through
    /// [`UiEvent::ClipboardRead`] (selection drag), ending in
    /// [`UiEvent::DragDone`] when dropped outside the session or cancelled.
    /// False (no drag and drop here): the shell ends it at once.
    fn drag_started(
        &mut self,
        _window: &RemoteWindow,
        _types: &[String],
        _actions: u32,
        _icon: Option<&pw_proto::common::CursorImage>,
    ) -> bool {
        false
    }
    /// What the app under the drag said (show the right cursor), or with
    /// `finished` the outcome of the device's drop into the session.
    fn drag_status(&mut self, _window: WindowId, _accepted: bool, _action: u32, _finished: bool) {}
    /// The window's app asks to enter (`on`) or leave a state (draft 34):
    /// fullscreen, maximized or minimized. Do it if the platform can, and
    /// give the states the window ends up in with its size
    /// (`UiEvent::Resize`); or ignore it.
    fn state_requested(&mut self, _window: &RemoteWindow, _state: pw_proto::common::WindowState, _on: bool) {}
}

/// Plays audio (implemented by a platform adapter). Packets come only while
/// this viewer listens.
pub trait Speaker {
    fn stream_started(&mut self, start: &vp::AudioStart);
    fn stream_ended(&mut self, stream: AudioStreamId);
    /// Whether this viewer plays audio now; on false, drop what's queued.
    fn listening(&mut self, listening: bool);
    /// A packet arrived (stamp its arrival on the clock the device plays by).
    fn packet(&mut self, packet: vp::AudioPacket);
    /// Capture the microphone (draft 17) for `apps`, or stop: each 10 ms as
    /// an Opus packet (48 kHz mono) through [`UiEvent::Microphone`]. While
    /// on, show that it's in use, and by whom. A device without one ignores it.
    fn microphone(&mut self, on: bool, apps: &[String]) {
        let _ = (on, apps);
    }
}

/// No speaker (None) plays nothing: for a viewer whose output didn't open.
impl<S: Speaker> Speaker for Option<S> {
    fn stream_started(&mut self, start: &vp::AudioStart) {
        if let Some(s) = self {
            s.stream_started(start);
        }
    }
    fn stream_ended(&mut self, stream: AudioStreamId) {
        if let Some(s) = self {
            s.stream_ended(stream);
        }
    }
    fn listening(&mut self, listening: bool) {
        if let Some(s) = self {
            s.listening(listening);
        }
    }
    fn packet(&mut self, packet: vp::AudioPacket) {
        if let Some(s) = self {
            s.packet(packet);
        }
    }

    fn microphone(&mut self, on: bool, apps: &[String]) {
        if let Some(s) = self {
            s.microphone(on, apps);
        }
    }
}

/// For viewers that don't play audio.
pub struct NoSpeaker;

impl Speaker for NoSpeaker {
    fn stream_started(&mut self, _: &vp::AudioStart) {}
    fn stream_ended(&mut self, _: AudioStreamId) {}
    fn listening(&mut self, _: bool) {}
    fn packet(&mut self, _: vp::AudioPacket) {}
}

/// A window's lossy-mode state: its decoder, and while lossy, the last
/// lossless picture (refresh bands patch it; deltas are against it).
struct WindowVideo<Dec> {
    decoder: Option<(Dec, u32, u32)>,
    /// Bound: one picture, while the window is lossy; dropped when it's lossless again.
    lossless: Option<Vec<u8>>,
    /// Bound: one decoded picture, while the window is lossy.
    decoded: Vec<u8>,
    /// A lossy frame its decoder is still decoding (it answered later):
    /// finished by [`Viewer::video_decoded`].
    waiting: Option<vp::Frame>,
    /// Bound: `limits.frames_waiting`, the window's frames behind `waiting`
    /// in order; a host sending more is an error.
    behind: std::collections::VecDeque<vp::Frame>,
}

impl<Dec> Default for WindowVideo<Dec> {
    fn default() -> Self {
        Self { decoder: None, lossless: None, decoded: Vec::new(), waiting: None, behind: Default::default() }
    }
}

/// The viewer's own reads of the session's selection (a file list, draft
/// 48) have this bit; a presenter's paste requests stay below it.
pub const FILES_REQUEST: u32 = 1 << 30;

fn selection_index(selection: Selection) -> usize {
    match selection {
        Selection::Clipboard => 0,
        Selection::Primary => 1,
        Selection::Drag => 2,
    }
}

/// The pulling core's effects as the viewer's.
fn pulled(effects: Vec<pw_files::Effect<(), ()>>, out: &mut Vec<Effect>) {
    use pw_files::Effect as F;
    for e in effects {
        out.push(match e {
            F::FetchList { request, selection } => Effect::Send(ViewerMessage::ClipboardRead {
                request: request | FILES_REQUEST,
                selection,
                mime: pw_proto::records::FILE_LIST.to_string(),
            }),
            F::Read { read, transfer, entry, offset, length, .. } => {
                Effect::Send(ViewerMessage::FileRead { read, transfer, entry, offset, length })
            }
            F::Store(op) => Effect::FileStore(op),
            F::Answer { request, data, .. } => Effect::ClipboardContents { request, data },
        });
    }
}

pub struct Viewer<D, V: VideoCodec = NoVideo> {
    limits: ViewerLimits,
    video_codec: V,
    /// Bound: one per window lossy now, decoders at most `limits.video_decoders` (a host past it is an error); a window's goes when it's lossless again.
    video: BTreeMap<WindowId, WindowVideo<V::Decoder>>,
    welcomed: bool,
    /// Bound: `limits.windows`; a host announcing more is an error.
    windows: BTreeMap<WindowId, RemoteWindow>,
    /// Bound: `limits.early_windows` windows of `limits.early_frames` frames each; a host past either is an error.
    early: BTreeMap<WindowId, Vec<vp::Frame>>,
    /// The highest window id announced (ids increase and aren't reused).
    max_announced: WindowId,
    last_input: u64,
    /// Bound: `limits.streams`; a host starting more is an error.
    streams: BTreeMap<AudioStreamId, vp::AudioStart>,
    listening: bool,
    /// Whether the platform's screen reader runs (it gets geometry).
    screen_reader: bool,
    /// Whether this viewer asked to play audio even when not driving.
    audio_always: bool,
    /// The host asked this viewer to capture the microphone, and the last
    /// packet sent this capture.
    capturing: bool,
    /// Bound: vp::MAX_IN_CONTROL (checked on decode).
    /// Apps in control now (draft 25), as the host last said.
    in_control: Vec<String>,
    /// Apps' actions (draft 49), by app id, as the host last said.
    /// Bound: MAX_ACTION_APPS app ids, each records::MAX_ACTIONS (checked on
    /// decode); past it a new app id's are left out (not offered).
    actions: BTreeMap<String, Vec<pw_proto::common::AppAction>>,
    /// The take-back key was pressed: its release is swallowed.
    taking_back: bool,
    /// Numbers the control requests the viewer sends itself.
    control_id: u64,
    mic_seq: u64,
    /// Bound: one per window: within `limits.windows` (removed with the window).
    /// Windows the platform can't show now (draft 13), and whether it can
    /// show none (the whole viewer hidden): told to the host again on reattaching.
    hidden: std::collections::BTreeSet<WindowId>,
    all_hidden: bool,
    /// Bound: 64 bytes each (the protocol's).
    /// What it brings to be paired (draft 14): the local proof, a pairing code.
    credentials: (Vec<u8>, String),
    /// Its device's light or dark preference, if known (draft 16).
    dark: Option<bool>,
    /// Its device's keyboard layout table, if it has one (Bound:
    /// LAYOUT_KEYS keys of four levels, `keyboard_layout`).
    keyboard: Option<KeyboardLayout>,
    /// It shows the session as one desktop: it claims the layout on every connection.
    desktop: bool,
    /// Another person: input as a seat of its own (draft 29), sent in every Hello.
    own_seat: bool,
    /// A non-visual viewer (draft 42): no pictures from the host; its
    /// windows get plain ones, sent in every Hello.
    non_visual: bool,
    /// The session's apps' files pulled for the device's pastes (draft 48),
    /// if [`Viewer::set_transfers`] gave a folder. Its "apps" are the
    /// device's pastes, its one "device" the host.
    pulling: Option<pw_files::Files<(), ()>>,
    /// The types of the session's selections now (clipboard, primary,
    /// drag), to know a paste of files when one comes.
    /// Bound: three, each as the protocol limits an offer's types.
    session_types: [Vec<String>; 3],
    /// The transport's shared pictures, on this connection (draft 32).
    shared: Option<Box<dyn SharedSlots>>,
    /// Bound: the windows shown before a reattach: within `limits.windows`.
    /// Windows shown before a reattach, not yet announced again.
    stale: std::collections::BTreeSet<WindowId>,
    theme: Theme,
    settings: AccessibilitySettings,
    /// The settings' input aids (sticky, slow and bounce keys, mouse keys,
    /// dwell click).
    aids: aids::InputAids,
    /// The events the aids give, reused.
    /// Bound: what one event or tick gives (a few events), drained at once.
    aided: Vec<aids::Aided>,
    layout: (vp::LayoutRecord, bool),
    decompressor: D,
    /// Measures text for predictive echo (the platform's fonts).
    measure: Box<dyn predict::TextMeasure>,
    /// Tiles frames refer to (VP draft 8); kept across reattaches.
    tiles: TileStore,
    /// Bound: one picture (MAX_DIMENSION a side).
    scratch: Vec<u8>,
    /// Bound: one delta's rows: one picture at most.
    /// A delta's decompressed rows.
    xor: Vec<u8>,
    pictures: Pictures,
}

/// Picture buffers coming back from the presenter.
#[derive(Default)]
struct Pictures {
    /// Bound: MAX_RETIRED; the oldest is let go.
    /// Replaced pictures the presenter may still hold.
    retired: Vec<Arc<Vec<u8>>>,
    /// Bound: MAX_SPARES; others are dropped.
    /// Unshared buffers ready for the next picture.
    spares: Vec<Arc<Vec<u8>>>,
}

/// Retired pictures tracked at most (a presenter holding more is leaking
/// them; they're then left to free themselves).
const MAX_RETIRED: usize = 8;
/// Spare picture buffers kept.
const MAX_SPARES: usize = 2;

impl Pictures {
    fn retire(&mut self, picture: Arc<Vec<u8>>) {
        if self.retired.len() == MAX_RETIRED {
            self.retired.remove(0);
        }
        self.retired.push(picture);
    }

    /// A buffer for a picture whose old contents don't matter: the current
    /// picture's if the presenter let go of it, else a spare.
    fn reuse(&mut self, current: Option<Picture>) -> Arc<Vec<u8>> {
        match current {
            Some(p) if Arc::strong_count(&p.pixels) == 1 => p.pixels,
            Some(p) => {
                self.retire(p.pixels);
                self.spare()
            }
            None => self.spare(),
        }
    }

    /// An unshared buffer holding `pixels`' contents (copied if the presenter
    /// still holds them).
    fn writable(&mut self, pixels: Arc<Vec<u8>>) -> Arc<Vec<u8>> {
        if Arc::strong_count(&pixels) == 1 {
            return pixels;
        }
        let mut next = self.spare();
        let buf = Arc::get_mut(&mut next).expect("unshared");
        buf.clear();
        buf.extend_from_slice(&pixels);
        self.retire(pixels);
        next
    }

    /// An unshared buffer for the next picture (reused if one has come back).
    fn spare(&mut self) -> Arc<Vec<u8>> {
        let mut i = 0;
        while i < self.retired.len() {
            if Arc::strong_count(&self.retired[i]) == 1 {
                let back = self.retired.swap_remove(i);
                if self.spares.len() < MAX_SPARES {
                    self.spares.push(back);
                }
            } else {
                i += 1;
            }
        }
        self.spares.pop().unwrap_or_default()
    }
}

impl<D: Decompressor> Viewer<D> {
    /// A viewer for lossless frames only.
    pub fn new(decompressor: D) -> Self {
        Viewer::with_video(decompressor, NoVideo)
    }
}

impl<D: Decompressor, V: VideoCodec> Viewer<D, V> {
    /// A viewer that also decodes lossy frames with `video`.
    pub fn with_video(decompressor: D, video: V) -> Self {
        Self {
            limits: ViewerLimits::default(),
            video_codec: video,
            video: BTreeMap::new(),
            welcomed: false,
            windows: BTreeMap::new(),
            early: BTreeMap::new(),
            max_announced: 0,
            last_input: 0,
            streams: BTreeMap::new(),
            listening: false,
            screen_reader: false,
            audio_always: false,
            capturing: false,
            in_control: Vec::new(),
            actions: BTreeMap::new(),
            taking_back: false,
            control_id: 0,
            mic_seq: 0,
            hidden: Default::default(),
            all_hidden: false,
            credentials: (Vec::new(), String::new()),
            dark: None,
            keyboard: None,
            desktop: false,
            own_seat: false,
            non_visual: false,
            pulling: None,
            session_types: Default::default(),
            shared: None,
            stale: Default::default(),
            theme: Theme::default(),
            settings: AccessibilitySettings::default(),
            aids: aids::InputAids::default(),
            aided: Vec::new(),
            layout: (vp::LayoutRecord::default(), false),
            decompressor,
            measure: Box::new(predict::CaretCells),
            tiles: TileStore::new(DEFAULT_TILE_SLOTS),
            scratch: Vec::new(),
            xor: Vec::new(),
            pictures: Pictures::default(),
        }
    }

    /// The first message to send.
    pub fn hello(&self, name: &str) -> ViewerMessage {
        let tiles = (self.tiles.capacity() > 0).then(|| vp::TileCacheOffer { slots: self.tiles.capacity(), held: self.tiles.held() });
        let (proof, code) = self.credentials.clone();
        ViewerMessage::Hello {
            version: VERSION,
            name: name.to_string(),
            tiles,
            control: false,
            proof,
            code,
            own_seat: self.own_seat,
            shared_pictures: self.shared.is_some(),
            passed_buffers: self
                .shared
                .as_ref()
                .filter(|s| s.takes_passed())
                .map(|s| vp::PassedBuffers { memory: true, gpu: s.imports_gpu() }),
            lossy_frames: self.video_codec.decodes(),
            non_visual: self.non_visual,
        }
    }

    /// Whether this viewer is another person (draft 29): its input reaches
    /// apps as a seat of its own, and it doesn't take the session over from
    /// the others. Sent in every Hello.
    pub fn set_own_seat(&mut self, own: bool) {
        self.own_seat = own;
    }

    /// Whether this viewer is non-visual (draft 42), for screen-reader and
    /// braille users on poor links: the host sends it accessibility trees,
    /// audio and the rest, but no frames, and keeps apps drawing at a
    /// display's pace. Each window's picture is then a plain one at its
    /// size in the theme's background ([`Viewer::non_visual`]), so a
    /// presenter shows native windows the device's screen reader reads and
    /// that take input as ever. Sent in every Hello.
    pub fn set_non_visual(&mut self, on: bool) {
        self.non_visual = on;
    }

    /// The device's transfers folder (draft 48): the session's apps' copied
    /// files are pulled into folders under `root` (absolute, the
    /// presenter's [`Effect::FileStore`]) when a program on the device
    /// pastes them, and it's given their paths there.
    pub fn set_transfers(&mut self, root: impl Into<String>, limits: pw_files::Limits) {
        self.pulling = Some(pw_files::Files::new(root, limits));
    }

    /// Whether this viewer is non-visual ([`Viewer::set_non_visual`]): a
    /// shell presents a window again after resizing it, as its plain
    /// picture follows its size.
    pub fn non_visual(&self) -> bool {
        self.non_visual
    }

    /// Gives `window` a plain picture at its size and `scale` (a
    /// non-visual viewer's), unless it has one already. True if it's new.
    fn paint_plain(&mut self, window: WindowId, scale: f64) -> bool {
        let colour = plain_colour(&self.theme);
        let Some(w) = self.windows.get_mut(&window) else { return false };
        let side = |logical: u32| ((f64::from(logical) * scale).round() as u32).clamp(1, pw_proto::MAX_DIMENSION);
        let (width, height) = (side(w.width), side(w.height));
        let same = w
            .picture
            .as_ref()
            .is_some_and(|p| p.width == width && p.height == height && p.scale == scale && p.pixels.get(..4) == Some(&colour[..]));
        if same {
            return false;
        }
        let seq = w.picture.as_ref().map_or(0, |p| p.seq);
        // Bound: one picture of the window, at most MAX_DIMENSION a side.
        let pixels = colour.repeat(width as usize * height as usize);
        w.picture = Some(Picture {
            width,
            height,
            scale,
            seq,
            input_seq: 0,
            pixels: Arc::new(pixels),
            damage: None,
            gpu: None,
            format: pw_proto::common::PixelFormat::Bgrx8888,
        });
        true
    }

    /// The connection's shared pictures (draft 32), if its transport carries
    /// memory; set before each Hello (the next connection may not).
    pub fn set_shared_slots(&mut self, slots: Option<Box<dyn SharedSlots>>) {
        self.shared = slots;
    }

    /// What this device brings to be paired, if it isn't yet (draft 14): the
    /// host's local proof (a device of the same user on its machine) and a
    /// pairing code (`hostctl pair`). Sent in every Hello; a paired device's
    /// are ignored. Each at most 64 bytes (longer: dropped).
    pub fn set_credentials(&mut self, proof: Vec<u8>, code: String) {
        self.credentials = (if proof.len() <= 64 { proof } else { Vec::new() }, if code.len() <= 64 { code } else { String::new() });
    }

    /// What to send on (re)connecting: the Hello, and what the host keeps per
    /// connection (a running screen reader, the audio preference).
    pub fn greeting(&self, name: &str) -> Vec<ViewerMessage> {
        let mut out = vec![self.hello(name)];
        if self.screen_reader {
            out.push(ViewerMessage::ScreenReader { active: true });
        }
        if self.audio_always {
            out.push(ViewerMessage::AudioPreference { always: true });
        }
        if self.all_hidden {
            out.push(ViewerMessage::WindowShown { window: 0, shown: false });
        }
        out.extend(self.hidden.iter().map(|&window| ViewerMessage::WindowShown { window, shown: false }));
        if let Some(dark) = self.dark {
            out.push(ViewerMessage::DeviceAppearance { dark });
        }
        if let Some(layout) = &self.keyboard {
            out.push(ViewerMessage::KeyboardLayout(layout.clone()));
        }
        if self.desktop {
            out.push(ViewerMessage::ClaimLayout);
        }
        out
    }

    /// Shows the session as one desktop (desktop mode): claims the layout on
    /// every connection, so it's the layout's authority while it drives.
    pub fn set_desktop_mode(&mut self, desktop: bool) {
        self.desktop = desktop;
    }

    /// The device's own light or dark preference (draft 16): a session whose
    /// theme follows the device takes the driving viewer's.
    pub fn device_appearance(&mut self, dark: bool) -> ViewerMessage {
        self.dark = Some(dark);
        ViewerMessage::DeviceAppearance { dark }
    }

    /// Whether the platform can show a window now (minimized, another
    /// workspace, the screen locked): the host sends a window it can't show no
    /// frames (draft 13). Window 0: every window (the whole viewer).
    /// The presenter shows frame `seq` of the window now (draft 38: needed
    /// once it has shown a picture in a GPU buffer, whose app may draw into
    /// it again only when the window shows a later one). The host is told,
    /// unless it already was.
    pub fn shown(&mut self, window: WindowId, seq: u64) -> Option<ViewerMessage> {
        let w = self.windows.get_mut(&window)?;
        let latest = w.picture.as_ref()?;
        if seq <= w.acked || seq > latest.seq {
            return None;
        }
        // Showing the latest, and it ours: frames are acknowledged as they come again.
        if seq == latest.seq && latest.gpu.is_none() {
            w.awaiting_shown = false;
        }
        w.acked = seq;
        Some(ViewerMessage::FrameAck { window, seq })
    }

    pub fn window_shown(&mut self, window: WindowId, shown: bool) -> ViewerMessage {
        match (window, shown) {
            (0, shown) => {
                self.all_hidden = !shown;
                if shown {
                    self.hidden.clear();
                }
            }
            (w, true) => {
                self.hidden.remove(&w);
            }
            (w, false) if self.windows.contains_key(&w) => {
                self.hidden.insert(w);
            }
            _ => {}
        }
        ViewerMessage::WindowShown { window, shown }
    }

    /// The connection dropped and a new one is starting: forget the old
    /// connection's state, but keep the windows on screen until the host
    /// announces them again. Any it doesn't announce are removed once it
    /// has announced the rest (it sends every window, then the theme).
    /// The same viewer with other limits.
    pub fn with_limits(mut self, limits: ViewerLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Whether the host has welcomed this connection (since
    /// [`Viewer::reattaching`]).
    pub fn welcomed(&self) -> bool {
        self.welcomed
    }

    pub fn reattaching(&mut self) {
        self.stale.extend(self.windows.keys().copied());
        self.windows.clear();
        self.video.clear();
        self.early.clear();
        self.streams.clear();
        (self.max_announced, self.listening, self.welcomed) = (0, false, false);
        // A new connection's input is numbered from 1 again; its host asks
        // for the microphone afresh if it wants it (the shell stops capturing).
        self.last_input = 0;
        self.capturing = false;
    }

    pub fn window(&self, id: WindowId) -> Option<&RemoteWindow> {
        self.windows.get(&id)
    }

    pub fn windows(&self) -> impl Iterator<Item = &RemoteWindow> {
        self.windows.values()
    }

    pub fn handle(&mut self, msg: HostMessage) -> Result<Vec<Effect>, ViewerError> {
        let mut out = Vec::new();
        self.handle_into(msg, &mut out)?;
        Ok(out)
    }

    /// [`Self::handle`], appending the effects to `out`: a shell that drains
    /// and reuses one list allocates none per message. On error, what was
    /// appended is incomplete: drop it.
    pub fn handle_into(&mut self, msg: HostMessage, out: &mut Vec<Effect>) -> Result<(), ViewerError> {
        if !self.welcomed {
            return match msg {
                HostMessage::Welcome { version: VERSION } => {
                    self.welcomed = true;
                    out.push(Effect::Welcomed);
                    Ok(())
                }
                HostMessage::Welcome { version } => Err(ViewerError::Version(version)),
                // Frames travel on their own streams and can overtake the Welcome.
                HostMessage::Frame(frame) => self.hold(frame),
                _ => Err(ViewerError::NotWelcomed),
            };
        }
        match msg {
            HostMessage::Welcome { .. } => {}
            // Its memory came with it, to the transport's SharedSlots.
            HostMessage::SharedSlot { .. } => {}
            // Apps' buffers passed through (draft 38): their handles came with
            // these, to the transport, and go with the latter. GPU buffers are
            // the presenter's to import.
            HostMessage::PassedBuffer { window, slot, kind } => {
                let imports = self.shared.as_ref().map(|s| s.imports_gpu()).unwrap_or_default();
                let Some(w) = self.windows.get_mut(&window) else { return Ok(()) };
                let had = w.gpu_buffers[slot as usize].take().is_some();
                match kind {
                    vp::PassedKind::Gpu(g) => {
                        if !imports.iter().any(|f| f.format == g.format && f.layouts.contains(&g.layout)) {
                            return Err(ViewerError::Unimported(window));
                        }
                        w.gpu_buffers[slot as usize] = Some(g);
                        out.push(Effect::GpuBuffer { window, slot });
                    }
                    vp::PassedKind::Memory if had => out.push(Effect::GpuBufferGone { window, slot }),
                    vp::PassedKind::Memory => {}
                }
            }
            HostMessage::PassedBufferGone { window, slot } => {
                if let Some(w) = self.windows.get_mut(&window)
                    && w.gpu_buffers[slot as usize].take().is_some()
                {
                    out.push(Effect::GpuBufferGone { window, slot });
                }
            }
            HostMessage::WindowAdded(added) => {
                let window = added.window;
                if !self.windows.contains_key(&window) && self.windows.len() >= self.limits.windows {
                    return Err(ViewerError::Limit { what: "windows", limit: self.limits.windows });
                }
                self.stale.remove(&window);
                self.max_announced = self.max_announced.max(window);
                self.windows.insert(window, RemoteWindow::new(added));
                out.push(Effect::WindowAdded(window));
                if self.non_visual && self.paint_plain(window, 1.0) {
                    out.push(Effect::Present(window));
                }
                for frame in self.early.remove(&window).unwrap_or_default() {
                    self.take_frame(frame, out)?;
                }
            }
            HostMessage::WindowRemoved { window } => {
                self.early.remove(&window);
                if let Some(shared) = self.shared.as_mut() {
                    shared.forget(window);
                }
                self.video.remove(&window);
                self.hidden.remove(&window);
                if self.windows.remove(&window).is_some() {
                    out.push(Effect::WindowRemoved(window));
                }
            }
            HostMessage::WindowTitle { window, title } => {
                if let Some(w) = self.windows.get_mut(&window) {
                    w.title = title;
                    out.push(Effect::TitleChanged(window));
                }
            }
            HostMessage::A11yUpdate { window, mut update, input_seq, seq } => {
                // Like frames, trees of removed windows may still be in flight.
                // All trees together stay within the limit (the host's are lower).
                let others: usize = self.windows.iter().filter(|(id, _)| **id != window).map(|(_, w)| w.a11y.bytes()).sum();
                let limit = self.limits.a11y_bytes;
                if let Some(w) = self.windows.get_mut(&window) {
                    w.a11y.set_max_bytes(pw_a11y::MAX_TREE_BYTES.min(limit.saturating_sub(others)));
                    w.a11y.apply(&update).map_err(|error| match error {
                        pw_a11y::TreeError::TooManyBytes(_) if others > 0 => ViewerError::Limit { what: "accessibility bytes", limit },
                        error => ViewerError::A11y { window, error },
                    })?;
                    w.a11y_seq = seq;
                    // A focus move that came ahead by datagram stands until its
                    // own update arrives (older ones mustn't move focus back).
                    match w.focus_ahead {
                        Some((ahead, node)) if ahead > seq => {
                            w.a11y.set_focus(node);
                            // Copies of the tree downstream follow the same focus.
                            update.focus = w.a11y.focus();
                        }
                        _ => w.focus_ahead = None,
                    }
                    let geometry = if self.screen_reader { geometry_wanted(w, &update) } else { None };
                    out.push(Effect::A11yChanged { window, update, input_seq });
                    if let Some(nodes) = geometry {
                        out.push(Effect::Send(ViewerMessage::A11yGeometry { window, nodes }));
                    }
                }
            }
            HostMessage::WindowAppId { window, app_id } => {
                if let Some(w) = self.windows.get_mut(&window) {
                    w.app_id = app_id;
                    out.push(Effect::AppIdChanged(window));
                }
            }
            HostMessage::WindowCursor { window, cursor } => {
                if self.windows.contains_key(&window) {
                    out.push(Effect::Cursor { window, cursor });
                }
            }
            HostMessage::WindowPositioner { window, positioner, rules } => {
                if let Some(w) = self.windows.get_mut(&window).filter(|w| w.positioner.is_some()) {
                    (w.positioner, w.rules) = (Some(positioner), rules);
                    out.push(Effect::Repositioned(window));
                }
            }
            HostMessage::A11yAnnouncement { window, text, assertive, system } => {
                if self.windows.contains_key(&window) {
                    out.push(Effect::Announce { window, text, assertive, system });
                }
            }
            HostMessage::AudioStart(start) => {
                if !self.streams.contains_key(&start.stream) && self.streams.len() >= self.limits.streams {
                    return Err(ViewerError::Limit { what: "audio streams", limit: self.limits.streams });
                }
                self.streams.insert(start.stream, start.clone());
                out.push(Effect::AudioStarted(start));
            }
            HostMessage::AudioEnd { stream } => {
                if self.streams.remove(&stream).is_some() {
                    out.push(Effect::AudioEnded(stream));
                }
            }
            HostMessage::AudioRouting { listening } => {
                self.listening = listening;
                out.push(Effect::AudioRouting { listening });
            }
            HostMessage::MicrophoneWanted { on, apps } => {
                // Each capture counts its packets from 1.
                if on && !self.capturing {
                    self.mic_seq = 0;
                }
                self.capturing = on;
                out.push(Effect::Microphone { on, apps });
            }
            HostMessage::Notification { notification, app_id, summary, body, urgency } => {
                out.push(Effect::Notification(Notification { id: notification, app_id, summary, body, urgency }));
            }
            HostMessage::NotificationWithdrawn { notification } => out.push(Effect::NotificationWithdrawn(notification)),
            HostMessage::AppsInControl { apps } => {
                self.in_control.clone_from(&apps);
                out.push(Effect::AppsInControl(apps));
            }
            HostMessage::AppActions { app_id, actions } => {
                if actions.is_empty() {
                    self.actions.remove(&app_id);
                } else if self.actions.len() < MAX_ACTION_APPS || self.actions.contains_key(&app_id) {
                    self.actions.insert(app_id.clone(), actions.clone());
                } else {
                    return Ok(());
                }
                out.push(Effect::AppActions { app_id, actions });
            }
            HostMessage::WindowStatus { window, record } => {
                if let Some(w) = self.windows.get_mut(&window)
                    && let pw_status::Applied::Changed { before, .. } = w.status.apply(record.clone())
                {
                    out.push(Effect::WindowStatus { window, record, before });
                }
            }
            HostMessage::WindowMenuBar { window, menu } => self.change(window, |w| w.menu_bar = menu, out),
            HostMessage::WindowIcon { window, icon } => self.change(window, |w| w.icon = icon, out),
            HostMessage::TextField { window, field, input_seq } => {
                if let Some(w) = self.windows.get_mut(&window) {
                    let before = w.text_prediction.clone();
                    // The caret for predictive echo, shown with its picture.
                    match field.caret.as_ref().and_then(|c| c.rect.map(|r| (c, r))).filter(|_| field.enabled) {
                        Some((c, r)) => {
                            let known = !field.before.is_empty() || !field.after.is_empty();
                            w.predict.caret = Some(predict::Caret {
                                x: r.x,
                                y: r.y,
                                w: r.width,
                                h: r.height,
                                font: c.font.clone(),
                                size: c.font_size,
                                color: c.color,
                                before: known.then(|| field.before.clone()),
                                input_seq,
                            });
                            w.show_caret(self.measure.as_ref());
                        }
                        None => {
                            w.predict.caret = None;
                            w.predict.text.caret(None, self.measure.as_ref());
                        }
                    }
                    w.predict(self.measure.as_ref());
                    // What's predicted changed with no frame to show it (a
                    // miss the app draws nothing for, as a password field
                    // does): drawn again, the overlay taken away or moved.
                    if w.text_prediction != before && w.picture.is_some() {
                        out.push(Effect::Present(window));
                    }
                }
                let field = field.enabled.then_some((field, input_seq));
                self.change(window, |w| w.text_field = field, out);
            }
            HostMessage::ScrollAreas { window, areas } => self.change(window, |w| w.scroll_areas = areas, out),
            HostMessage::PointerConstraint { window, kind, region } => self.change(window, |w| w.constraint = (kind, region), out),
            HostMessage::ShortcutsInhibited { window, inhibit } => self.change(window, |w| w.inhibit_shortcuts = inhibit, out),
            HostMessage::ShowMenu { window, menu, items, anchor, .. } => {
                if self.windows.contains_key(&window) {
                    out.push(Effect::ShowMenu { window, menu, items, anchor });
                }
            }
            HostMessage::WarpPointer { window, x, y } => out.push(Effect::WarpPointer { window, x, y }),
            HostMessage::FocusWindow { window } => out.push(Effect::FocusWindow(window)),
            HostMessage::DemandsAttention { window } => out.push(Effect::DemandsAttention(window)),
            HostMessage::Bell { window } => out.push(Effect::Bell { window, audible: self.listening, visual: self.settings.visual_alerts }),
            // The transport's (its adapter acts on it): nothing here.
            HostMessage::PathLoss { .. } => {}
            HostMessage::Theme(theme) => {
                self.theme = *theme;
                out.push(Effect::ThemeChanged);
                // A non-visual viewer's plain pictures take the new background.
                if self.non_visual {
                    let ids: Vec<WindowId> = self.windows.keys().copied().collect();
                    for window in ids {
                        let scale = self.windows.get(&window).and_then(|w| w.picture.as_ref()).map_or(1.0, |p| p.scale);
                        if self.paint_plain(window, scale) {
                            out.push(Effect::Present(window));
                        }
                    }
                }
                // After a reattach the window list is complete by now.
                for window in std::mem::take(&mut self.stale) {
                    out.push(Effect::WindowRemoved(window));
                }
            }
            HostMessage::AccessibilitySettings(settings) => {
                let mut aided = std::mem::take(&mut self.aided);
                self.aids.configure(&settings, &mut aided);
                for (window, event) in aided.drain(..) {
                    out.push(Effect::Send(self.input(window, event)));
                }
                self.aided = aided;
                self.settings = settings;
                out.push(Effect::SettingsChanged);
            }
            HostMessage::Layout { record, authority } => {
                self.layout = (record, authority);
                out.push(Effect::LayoutChanged);
            }
            HostMessage::ClipboardOffered { selection, types } => {
                self.session_types[selection_index(selection)] = types.clone();
                out.push(Effect::ClipboardOffered { selection, types })
            }
            HostMessage::ClipboardRequest { request, selection, mime } => out.push(Effect::ClipboardRequest { request, selection, mime }),
            // The session's file list, for a paste of files (draft 48).
            HostMessage::ClipboardContents { request, data } if request & FILES_REQUEST != 0 => {
                let mut fx = Vec::new();
                if let Some(p) = &mut self.pulling {
                    p.list(request & !FILES_REQUEST, data, &mut fx);
                }
                pulled(fx, out);
            }
            HostMessage::ClipboardContents { request, data } => out.push(Effect::ClipboardContents { request, data }),
            HostMessage::FileData { read, data } => {
                let mut fx = Vec::new();
                if let Some(p) = &mut self.pulling {
                    p.data((), read, data, &mut fx);
                }
                pulled(fx, out);
            }
            HostMessage::FileRead { read, transfer, entry, offset, length } => {
                out.push(Effect::FileRead { read, transfer, entry, offset, length })
            }
            HostMessage::DragStarted { window, types, actions, icon } => {
                // The drop's reads of the paths pull files listed (draft 48).
                self.session_types[selection_index(Selection::Drag)] = types.clone();
                if self.windows.contains_key(&window) {
                    out.push(Effect::DragStarted { window, types, actions, icon });
                } else {
                    // Gone already: the drag can't start from it.
                    out.push(Effect::Send(ViewerMessage::DragDone { action: 0 }));
                }
            }
            HostMessage::DragStatus { window, accepted, action, finished } => {
                out.push(Effect::DragStatus { window, accepted, action, finished })
            }
            HostMessage::WindowStateRequested { window, state, on } => {
                if self.windows.contains_key(&window) {
                    out.push(Effect::StateRequested { window, state, on });
                }
            }
            HostMessage::ControlReply(reply) => out.push(Effect::ControlReply(reply)),
            HostMessage::Frame(frame) => {
                if self.windows.contains_key(&frame.window) {
                    self.take_frame(frame, out)?;
                } else if frame.window <= self.max_announced {
                    // A removed window's frame, still in flight when it went.
                } else {
                    self.hold(frame)?;
                }
            }
        }
        Ok(())
    }

    /// A datagram arrived: a packet to play if this viewer listens and knows
    /// its stream (datagrams can overtake the stream's announcement, and
    /// outlive it; those are dropped).
    pub fn datagram(&mut self, datagram: HostDatagram) -> Option<Effect> {
        match datagram {
            HostDatagram::Audio(p) if self.welcomed && self.listening && self.streams.contains_key(&p.stream) => {
                Some(Effect::AudioPacket(p))
            }
            HostDatagram::Audio(_) => None,
            // The transport rebuilds frames from symbols before the core sees them.
            HostDatagram::Symbol(_) => None,
            // Focus moved: move the mirror's now if it holds the node and the
            // update carrying it hasn't come (copies after that change nothing).
            HostDatagram::A11yFocus(f) => {
                let w = self.windows.get_mut(&f.window)?;
                if f.seq <= w.a11y_seq || w.focus_ahead.is_some_and(|(seq, _)| seq >= f.seq) || !w.a11y.set_focus(f.node) {
                    return None;
                }
                w.focus_ahead = Some((f.seq, f.node));
                let update = A11yUpdate { root: w.a11y.root(), focus: f.node, ..Default::default() };
                Some(Effect::A11yChanged { window: f.window, update, input_seq: 0 })
            }
        }
    }

    /// The session's audio streams.
    pub fn audio_streams(&self) -> impl Iterator<Item = &vp::AudioStart> {
        self.streams.values()
    }

    /// Whether this viewer plays audio now.
    pub fn listening(&self) -> bool {
        self.listening
    }

    /// 10 ms of the microphone (Opus, 48 kHz mono) while the host asks for it
    /// ([`Effect::Microphone`]); `None` when it doesn't.
    pub fn microphone(&mut self, data: bytes::Bytes) -> Option<ViewerMessage> {
        if !self.capturing {
            return None;
        }
        self.mic_seq += 1;
        Some(ViewerMessage::Microphone(vp::MicrophonePacket { seq: self.mic_seq, data }))
    }

    /// Ask to play audio even when not driving (or stop asking).
    pub fn audio_preference(&mut self, always: bool) -> ViewerMessage {
        self.audio_always = always;
        ViewerMessage::AudioPreference { always }
    }

    /// Applies a change to a window the host announced.
    fn change(&mut self, window: WindowId, f: impl FnOnce(&mut RemoteWindow), out: &mut Vec<Effect>) {
        if let Some(w) = self.windows.get_mut(&window) {
            f(w);
            out.push(Effect::WindowChanged(window));
        }
    }

    /// The session's theme.
    pub fn theme(&self) -> &Theme {
        &self.theme
    }

    /// The session's accessibility settings (the SDK's aids follow them).
    pub fn accessibility_settings(&self) -> &AccessibilitySettings {
        &self.settings
    }

    /// The session layout record, and whether this viewer is its authority.
    pub fn layout(&self) -> (&vp::LayoutRecord, bool) {
        (&self.layout.0, self.layout.1)
    }

    /// The user chose `item` of a menu the host showed (0: dismissed it).
    pub fn menu_choice(&self, window: WindowId, menu: u32, item: u32) -> ViewerMessage {
        ViewerMessage::MenuChoice { window, menu, item }
    }

    /// The user chose `item` of the window's menu bar (draft 44).
    pub fn menu_bar_choice(&self, window: WindowId, item: u32) -> ViewerMessage {
        ViewerMessage::MenuBarChoice { window, item }
    }

    /// Where this viewer put a popup, in its parent's logical pixels, by
    /// which of its rules ([`RemoteWindow::rules`]).
    pub fn popup_placed(&self, window: WindowId, geometry: Rect, rules: u32) -> ViewerMessage {
        ViewerMessage::PopupPlaced { window, geometry, rules }
    }

    /// The pointer constraint was engaged or released (the escape combination).
    pub fn constraint_changed(&self, window: WindowId, active: bool) -> ViewerMessage {
        ViewerMessage::ConstraintChanged { window, active }
    }

    /// The device's keyboard layout as a table (decision 23), told again
    /// on every connection ([`Viewer::greeting`]), so bridges type as the
    /// device does. Kept within the protocol's limits: the first
    /// [`LAYOUT_KEYS`] keys, four levels each, a level of at most 16 bytes
    /// (longer ones left empty).
    pub fn keyboard_layout(&mut self, mut layout: KeyboardLayout) -> ViewerMessage {
        layout.keys.truncate(LAYOUT_KEYS);
        for key in &mut layout.keys {
            key.levels.truncate(4);
            key.dead.truncate(4);
            for level in &mut key.levels {
                if level.len() > 16 {
                    level.clear();
                }
            }
        }
        self.keyboard = Some(layout.clone());
        ViewerMessage::KeyboardLayout(layout)
    }

    /// The device's clipboard changed. Types the protocol can't carry are
    /// left out (empty or longer than 256 bytes, repeats, past the first 64:
    /// programs list their best first).
    pub fn clipboard_offer(&self, selection: Selection, types: Vec<String>) -> ViewerMessage {
        ViewerMessage::ClipboardOffer { selection, types: carried_types(types) }
    }

    /// A drag on the device is over a session window (draft 33). Types as
    /// for [`Self::clipboard_offer`]; actions beyond copy, move and ask
    /// are left out.
    pub fn drag_over(&self, window: WindowId, x: f64, y: f64, types: Vec<String>, actions: u32) -> ViewerMessage {
        let (x, y) = if x.is_finite() && y.is_finite() { (x, y) } else { (0.0, 0.0) };
        ViewerMessage::DragOver { window, x, y, types: carried_types(types), actions: actions & pw_proto::records::DRAG_ACTIONS }
    }

    pub fn drag_leave(&self, window: WindowId) -> ViewerMessage {
        ViewerMessage::DragLeave { window }
    }

    /// Dropped on a session window with this action (one of copy, move or
    /// ask; anything else is none).
    pub fn drop(&self, window: WindowId, x: f64, y: f64, action: u32) -> ViewerMessage {
        let (x, y) = if x.is_finite() && y.is_finite() { (x, y) } else { (0.0, 0.0) };
        ViewerMessage::Drop { window, x, y, action: one_action(action) }
    }

    /// The session's drag ended outside the session's windows.
    pub fn drag_done(&self, action: u32) -> ViewerMessage {
        ViewerMessage::DragDone { action: one_action(action) }
    }

    /// Answers [`Effect::ClipboardRequest`] with data that fits one
    /// message; [`Viewer::clipboard_answer`] takes any.
    pub fn clipboard_data(&self, request: u32, data: Option<bytes::Bytes>) -> ViewerMessage {
        ViewerMessage::ClipboardData { request, data }
    }

    /// Answers [`Effect::ClipboardRequest`]: the messages to send, in order.
    /// Data bigger than a part goes as `ClipboardPart`s and a last
    /// `ClipboardData` (draft 46), which the host joins.
    pub fn clipboard_answer(&self, request: u32, data: Option<bytes::Bytes>) -> impl Iterator<Item = ViewerMessage> {
        let (parts, last) = match &data {
            Some(d) => {
                let (parts, last) = pw_proto::parts::split(d);
                (parts.collect::<Vec<_>>(), Some(last))
            }
            None => (Vec::new(), None),
        };
        parts
            .into_iter()
            .map(move |data| ViewerMessage::ClipboardPart { request, data })
            .chain(std::iter::once(ViewerMessage::ClipboardData { request, data: last }))
    }

    /// Answers [`Effect::FileRead`] (None: the device couldn't read it).
    pub fn file_data(&self, read: u32, data: Option<bytes::Bytes>) -> ViewerMessage {
        let data = data.filter(|d| d.len() <= pw_proto::records::CLIPBOARD_PART);
        ViewerMessage::FileData { read, data }
    }

    /// The device pastes the session's selection.
    pub fn clipboard_read(&self, request: u32, selection: Selection, mime: String) -> ViewerMessage {
        ViewerMessage::ClipboardRead { request, selection, mime }
    }

    /// The device pastes the session's selection (its request `request`
    /// below [`FILES_REQUEST`]), files too: an app's copied files pasted as
    /// paths (`text/uri-list`, GNOME's) are pulled into the transfers
    /// folder first ([`Viewer::set_transfers`]; draft 48), and the paste
    /// answered ([`Effect::ClipboardContents`]) with their paths there.
    pub fn paste(&mut self, request: u32, selection: Selection, mime: String, out: &mut Vec<Effect>) {
        let files = self.session_types[selection_index(selection)].iter().any(|t| t == pw_proto::records::FILE_LIST);
        match &mut self.pulling {
            Some(p) if files && pw_files::wants_files(&mime) => {
                let mut fx = Vec::new();
                p.paste((), request, &mime, selection, (), &mut fx);
                pulled(fx, out);
            }
            _ => out.push(Effect::Send(ViewerMessage::ClipboardRead { request, selection, mime })),
        }
    }

    pub fn set_theme(&self, theme: Theme) -> ViewerMessage {
        ViewerMessage::SetTheme(Box::new(theme))
    }

    pub fn set_accessibility_settings(&self, settings: AccessibilitySettings) -> ViewerMessage {
        ViewerMessage::SetAccessibilitySettings(settings)
    }

    /// Asks to be the layout's authority.
    pub fn claim_layout(&self) -> ViewerMessage {
        ViewerMessage::ClaimLayout
    }

    /// The authority's new layout.
    pub fn set_layout(&self, record: vp::LayoutRecord) -> ViewerMessage {
        ViewerMessage::SetLayout(record)
    }

    pub fn control(&self, request: vp::ControlRequest) -> ViewerMessage {
        ViewerMessage::Control(request)
    }

    /// Numbers an input event for the host.
    /// The take-back key ([`TAKE_BACK`]) while apps are in control: instead of
    /// reaching the window, it revokes their control capabilities (input
    /// injection, assistive technology, window control, screen capture),
    /// the messages returned here to send. None for any other input (send
    /// it with [`Viewer::input`]). Its release is swallowed too. Works only
    /// on a device that controls the session (others' revocations are
    /// refused).
    pub fn take_back(&mut self, event: &InputEvent) -> Option<Vec<ViewerMessage>> {
        let InputEvent::Key(key) = event else { return None };
        if key.code != TAKE_BACK.0 {
            return None;
        }
        if !key.pressed {
            return std::mem::take(&mut self.taking_back).then(Vec::new);
        }
        let held = key.modifiers.0 & TAKE_BACK.1 == TAKE_BACK.1;
        if !held || self.in_control.is_empty() {
            return None;
        }
        self.taking_back = true;
        use pw_proto::common::Capability;
        let mut out = Vec::new();
        for app_id in &self.in_control {
            for capability in
                [Capability::InputInjection, Capability::AssistiveTechnology, Capability::WindowControl, Capability::ScreenCapture]
            {
                self.control_id += 1;
                let revoke = vp::SetPermission { app_id: app_id.clone(), capability: capability as i32, granted: false, scope: None };
                let command = Some(vp::control_request::Command::SetPermission(revoke));
                out.push(ViewerMessage::Control(vp::ControlRequest { id: self.control_id, command }));
            }
        }
        Some(out)
    }

    /// The apps in control now (draft 25), as the host last said.
    pub fn apps_in_control(&self) -> &[String] {
        &self.in_control
    }

    /// The actions of the apps named `app_id` (draft 49), as the host last
    /// said.
    pub fn app_actions(&self, app_id: &str) -> &[pw_proto::common::AppAction] {
        self.actions.get(app_id).map_or(&[], Vec::as_slice)
    }

    /// The person invoked `action` of the apps named `app_id` (draft 49).
    pub fn invoke_action(&self, app_id: String, action: String) -> ViewerMessage {
        ViewerMessage::InvokeAction { app_id, action }
    }

    pub fn input(&mut self, window: WindowId, event: InputEvent) -> ViewerMessage {
        self.last_input += 1;
        let seq = self.last_input;
        if let Some(w) = self.windows.get_mut(&window) {
            w.predict.text.input(seq, predict::text_effect(&event));
            if let InputEvent::Scroll { dy, .. } = event {
                w.predict.scroll.wheel(seq, dy);
            }
            w.predict(self.measure.as_ref());
        }
        ViewerMessage::Input(vp::Input { seq, window, event })
    }

    /// The user's input at `now_ms` (any origin, the same as for
    /// [`Viewer::aids_tick`]), through the settings' input aids
    /// ([`aids`]): the messages to send, onto `out` (none, one or a few).
    pub fn input_aided(&mut self, now_ms: u64, window: WindowId, event: InputEvent, out: &mut Vec<ViewerMessage>) {
        if !self.aids.active() {
            return out.push(self.input(window, event));
        }
        let mut aided = std::mem::take(&mut self.aided);
        self.aids.input(now_ms, window, event, &mut aided);
        out.extend(aided.drain(..).map(|(w, e)| self.input(w, e)));
        self.aided = aided;
    }

    /// Time passed for the input aids: what's due by `now_ms`, onto `out`.
    pub fn aids_tick(&mut self, now_ms: u64, out: &mut Vec<ViewerMessage>) {
        let mut aided = std::mem::take(&mut self.aided);
        self.aids.tick(now_ms, &mut aided);
        out.extend(aided.drain(..).map(|(w, e)| self.input(w, e)));
        self.aided = aided;
    }

    /// The platform's key repeat (a Wayland desktop's `repeat_info`): the
    /// delay in milliseconds and the rate per second, 0 for none. Held keys
    /// repeat at it unless the settings record says otherwise ([`aids`]).
    pub fn platform_repeat(&mut self, delay_ms: u32, rate: u32) {
        self.aids.platform_repeat(delay_ms, rate);
    }

    /// What sticky keys and mouse keys hold now ([`aids::Held`]), for the
    /// presenter to show; the viewer shell tells it of each change
    /// ([`Presenter::aids_held`]).
    pub fn aids_held(&self) -> aids::Held {
        self.aids.held()
    }

    /// When [`Viewer::aids_tick`] is next due, if the aids wait for time.
    pub fn aids_deadline(&self) -> Option<u64> {
        self.aids.deadline()
    }

    /// How many tiles to keep for frames to refer to (each 16 KB; 0: none).
    /// Takes effect at the next (re)connection.
    pub fn set_tile_slots(&mut self, slots: u32) {
        self.tiles = TileStore::new(slots);
    }

    /// Measures text in the apps' fonts for predictive echo (a platform
    /// adapter); without one, characters advance by the caret's width.
    pub fn set_text_measure(&mut self, measure: Box<dyn predict::TextMeasure>) {
        self.measure = measure;
    }

    /// The user resized the window (logical size).
    /// The user clicked (`activated`) or dismissed a notification.
    pub fn notification_answered(&mut self, notification: u64, activated: bool) -> ViewerMessage {
        ViewerMessage::NotificationAnswered { notification, activated }
    }

    pub fn resize(&mut self, window: WindowId, width: u32, height: u32) -> ViewerMessage {
        self.resize_with_states(window, width, height, Default::default())
    }

    /// The platform's window is this size, in these states (draft 34).
    pub fn resize_with_states(
        &mut self,
        window: WindowId,
        width: u32,
        height: u32,
        states: pw_proto::common::WindowStates,
    ) -> ViewerMessage {
        self.resize_scaled(window, width, height, 1.0, states)
    }

    /// The platform's window is this size, in these states, at this scale
    /// (draft 35): its buffer pixels per logical pixel, which apps draw at
    /// while this viewer drives. A scale that isn't finite and positive is
    /// sent as 1.
    pub fn resize_scaled(
        &mut self,
        window: WindowId,
        width: u32,
        height: u32,
        scale: f64,
        states: pw_proto::common::WindowStates,
    ) -> ViewerMessage {
        if let Some(w) = self.windows.get_mut(&window) {
            (w.width, w.height) = (width, height);
            w.geometry_scan = true;
        }
        let scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
        // A non-visual viewer's plain picture follows the window's size.
        if self.non_visual {
            self.paint_plain(window, scale);
        }
        ViewerMessage::ResizeWindow { window, width, height, states, scale }
    }

    pub fn close(&self, window: WindowId) -> ViewerMessage {
        ViewerMessage::CloseWindow { window }
    }

    /// The platform's assistive technology asked a node to act.
    pub fn a11y_action(&self, window: WindowId, action: A11yAction) -> ViewerMessage {
        ViewerMessage::A11yAction { window, action }
    }

    /// The platform's screen reader started or stopped: the host sends trees
    /// only while it runs (a viewer without one pays nothing for them).
    pub fn screen_reader(&mut self, active: bool) -> ViewerMessage {
        self.screen_reader = active;
        for w in self.windows.values_mut() {
            w.geometry_scan = true;
            if !active {
                w.geometry_asked.clear();
            }
        }
        ViewerMessage::ScreenReader { active }
    }

    /// A frame of a known window: shown now, or queued behind a picture its
    /// decoder is still decoding.
    fn take_frame(&mut self, frame: vp::Frame, out: &mut Vec<Effect>) -> Result<(), ViewerError> {
        let limit = self.limits.frames_waiting;
        match self.video.get_mut(&frame.window).filter(|v| v.waiting.is_some()) {
            Some(v) if v.behind.len() >= limit => Err(ViewerError::Limit { what: "frames waiting on a video decoder", limit }),
            Some(v) => {
                v.behind.push_back(frame);
                Ok(())
            }
            None => self.frame(frame, out, None),
        }
    }

    /// The picture a decoder that answered [`Decoded::Later`] decoded for
    /// `window` (packed BGRX at the frame's size), or its failure: finishes
    /// that frame, then the window's frames behind it, until one waits on
    /// its decoder again. A picture for a window gone, or from before a
    /// reattach, is dropped.
    pub fn video_decoded(&mut self, window: WindowId, picture: Result<Vec<u8>, VideoError>) -> Result<Vec<Effect>, ViewerError> {
        let mut out = Vec::new();
        let Some(frame) = self.video.get_mut(&window).and_then(|v| v.waiting.take()) else { return Ok(out) };
        let seq = frame.seq;
        let picture = picture.map_err(|error| ViewerError::Video { window, seq, error })?;
        let mut behind = self.video.get_mut(&window).map(|v| std::mem::take(&mut v.behind)).unwrap_or_default();
        self.frame(frame, &mut out, Some(picture))?;
        while let Some(next) = behind.pop_front() {
            if let Some(v) = self.video.get_mut(&window).filter(|v| v.waiting.is_some()) {
                // Waiting again: the rest stay behind it.
                behind.push_front(next);
                v.behind = behind;
                break;
            }
            self.frame(next, &mut out, None)?;
        }
        Ok(out)
    }

    /// Keeps a frame of a window not yet announced.
    fn hold(&mut self, frame: vp::Frame) -> Result<(), ViewerError> {
        let limits = self.limits;
        if !self.early.contains_key(&frame.window) && self.early.len() >= limits.early_windows {
            return Err(ViewerError::Limit { what: "windows with frames ahead of their announcement", limit: limits.early_windows });
        }
        let early = self.early.entry(frame.window).or_default();
        if early.len() >= limits.early_frames {
            return Err(ViewerError::TooEarly(frame.window));
        }
        early.push(frame);
        Ok(())
    }

    /// Shows a frame of a known window; `decoded`, its lossy picture when
    /// its decoder answered later (the frame checked and begun before).
    fn frame(&mut self, frame: vp::Frame, out: &mut Vec<Effect>, decoded: Option<Vec<u8>>) -> Result<(), ViewerError> {
        let Self { windows, video, video_codec, decompressor, scratch, xor, pictures, measure, tiles, limits, shared, .. } = self;
        let Some(window) = windows.get_mut(&frame.window) else { return Ok(()) };
        let expected = window.picture.as_ref().map_or(1, |p| p.seq + 1);
        if decoded.is_none() && frame.seq != expected {
            return Err(ViewerError::OutOfOrder { window: frame.window, got: frame.seq, expected });
        }
        let err = |error| ViewerError::Frame { window: frame.window, seq: frame.seq, error };
        let verr = |error| ViewerError::Video { window: frame.window, seq: frame.seq, error };
        let (width, height) = (frame.width, frame.height);
        let stride = width as usize * frame.format.bytes_per_pixel();
        let len = stride * height as usize;
        let same_size = |p: &Picture| (p.width, p.height) == (width, height);
        // A lossless frame ends lossy mode: the window's video state (its
        // decoder, the picture kept for the refresh) goes, so decoders exist
        // only for windows lossy now.
        let lossless_frame =
            matches!(frame.update, Update::Keyframe { .. } | Update::Delta(_) | Update::Shared { .. } | Update::Passed { .. });
        let left_lossy = if lossless_frame { video.remove(&frame.window) } else { None };
        let decoders = video.values().filter(|v| v.decoder.is_some()).count();
        let prev = window.picture.take();
        // A picture in a GPU buffer (draft 38) is the presenter's: frames
        // after it have no picture of ours to change, so they come whole.
        let prev_size = prev.as_ref().map(|p| (p.width, p.height));
        let prev = prev.filter(|p| p.gpu.is_none());
        let mut gpu = None;
        // How far the content scrolled (a delta's), for scroll prediction.
        let mut scrolled = None;
        // A delta's cached tiles to put in place, and new ones to keep.
        let mut tile_ops = None;
        // Rows changed from the picture before (first, last), for the
        // presenter's damage; None: all of it.
        let mut changed_rows: Option<(u32, u32)> = None;
        let rows_of = |zones: &[vp::Zone], rows: &[vp::RowRun], tiles: &[vp::TileRef]| -> Option<(u32, u32)> {
            let spans = zones
                .iter()
                .filter(|z| z.shift != 0)
                .map(|z| (z.first, z.last))
                .chain(rows.iter().map(|r| (r.first, r.last)))
                .chain(tiles.iter().map(|t| (t.y, t.y + pw_frame::tiles::TILE as u32 - 1)));
            spans.fold(None, |acc: Option<(u32, u32)>, (a, b)| Some(acc.map_or((a, b), |(x, y)| (x.min(a), y.max(b)))))
        };
        if !matches!(frame.update, Update::Delta(_) | Update::Refresh { .. }) {
            window.predict.rows.forget();
        }
        let pixels = match frame.update {
            Update::Keyframe { compression, pixels: data } => {
                let mut target = pictures.reuse(prev);
                let buf = Arc::get_mut(&mut target).expect("unshared");
                buf.resize(len, 0);
                decompressor.decompress_into(compression, &data, buf).map_err(err)?;
                target
            }
            Update::Delta(mut d) => {
                let changed: usize = d.rows.iter().map(|r| (r.last.saturating_sub(r.first) + 1) as usize).sum();
                xor.resize(changed * stride, 0);
                decompressor.decompress_into(d.compression, &d.data, xor).map_err(err)?;
                if d.blank {
                    // Against zeros: an attach's first frame, made of cached tiles.
                    window.predict.rows.forget();
                    let mut target = pictures.reuse(prev);
                    let buf = Arc::get_mut(&mut target).expect("unshared");
                    buf.clear();
                    buf.resize(len, 0);
                    apply_delta(buf, scratch, width, height, &d.zones, &d.rows, xor).map_err(err)?;
                    tile_ops = Some((d.tiles, d.store));
                    target
                } else {
                    // Nothing changed at all: an empty span (first past last).
                    changed_rows = Some(rows_of(&d.zones, &d.rows, &d.tiles).unwrap_or((1, 0)));
                    tile_ops = Some((std::mem::take(&mut d.tiles), std::mem::take(&mut d.store)));
                    // Rows this delta scrolls out are remembered first: it's applied in place.
                    let mut kept = left_lossy.and_then(|v| v.lossless);
                    match prev.as_ref().filter(|p| same_size(p) && kept.is_none()) {
                        Some(p) => window.predict.rows.before_delta(&p.pixels, stride, height, &d.zones, &d.rows),
                        None => window.predict.rows.forget(),
                    }
                    scrolled = Some(predict::delta_scroll(&d.zones).map_or(0, |z| z.shift));
                    if kept.is_some() || !prev.as_ref().is_some_and(same_size) {
                        changed_rows = None;
                    }
                    if let Some(mut lossless) = kept.take().filter(|l| l.len() == len) {
                        // Lossless again: the delta is against the picture kept through lossy mode.
                        apply_delta(&mut lossless, scratch, width, height, &d.zones, &d.rows, xor).map_err(err)?;
                        let mut target = pictures.reuse(prev);
                        let buf = Arc::get_mut(&mut target).expect("unshared");
                        buf.clear();
                        buf.extend_from_slice(&lossless);
                        target
                    } else {
                        let Some(prev) = prev.filter(same_size) else {
                            return Err(err(FrameError::NoReference));
                        };
                        let mut pixels = prev.pixels;
                        match Arc::get_mut(&mut pixels) {
                            Some(current) => {
                                apply_delta(current, scratch, width, height, &d.zones, &d.rows, xor).map_err(err)?;
                                pixels
                            }
                            None => {
                                let mut next = pictures.spare();
                                let buf = Arc::get_mut(&mut next).expect("unshared");
                                buf.resize(len, 0);
                                apply_delta_into(&pixels, buf, width, height, &d.zones, &d.rows, xor).map_err(err)?;
                                pictures.retire(pixels);
                                next
                            }
                        }
                    }
                }
            }
            Update::Lossy { key, ring, data } => {
                let state = video.entry(frame.window).or_default();
                if state.decoder.is_none() && decoders >= limits.video_decoders {
                    return Err(ViewerError::Limit { what: "video decoders", limit: limits.video_decoders });
                }
                // Entering lossy mode: keep the lossless picture for the refresh.
                if state.lossless.is_none()
                    && let Some(p) = prev.as_ref().filter(|p| same_size(p))
                {
                    state.lossless = Some(p.pixels.to_vec());
                }
                if !matches!(&state.decoder, Some((_, w, h)) if (*w, *h) == (width, height)) {
                    if !key {
                        return Err(err(FrameError::NoReference));
                    }
                    state.decoder = Some((video_codec.decoder_for(frame.window, width, height).map_err(verr)?, width, height));
                }
                let (decoder, _, _) = state.decoder.as_mut().expect("made above");
                if let Some(picture) = decoded {
                    state.decoded = picture;
                } else if decoder.decode(&data, &mut state.decoded).map_err(verr)? == Decoded::Later {
                    // Its picture comes later (Viewer::video_decoded): the
                    // window keeps the picture it shows, and its frames wait.
                    window.picture = prev;
                    state.waiting = Some(vp::Frame { update: Update::Lossy { key, ring, data }, ..frame });
                    return Ok(());
                }
                if state.decoded.len() != len {
                    return Err(err(FrameError::WrongSize { got: state.decoded.len(), expected: len }));
                }
                let mut target = pictures.reuse(prev);
                let buf = Arc::get_mut(&mut target).expect("unshared");
                buf.resize(len, 0);
                video::unpack(&ring, &state.decoded, stride, buf);
                target
            }
            Update::Shared { slot, rows } => {
                // Rows that changed, from the slot; the rest as the picture
                // before. With none of ours, all of it: the slot holds it whole.
                let Some(slots) = shared.as_mut() else { return Err(err(FrameError::NoReference)) };
                let (mut target, rows) = match prev.filter(same_size) {
                    Some(p) => (pictures.writable(p.pixels), rows),
                    None => {
                        let mut t = pictures.reuse(None);
                        let buf = Arc::get_mut(&mut t).expect("unshared");
                        buf.clear();
                        buf.resize(len, 0);
                        (t, vec![vp::RowRun { first: 0, last: height - 1 }])
                    }
                };
                let buf = Arc::get_mut(&mut target).expect("unshared");
                for r in &rows {
                    let bytes = r.first as usize * stride..(r.last as usize + 1) * stride;
                    if !slots.read(frame.window, slot, bytes.start as u64, &mut buf[bytes]) {
                        return Err(err(FrameError::NoReference));
                    }
                }
                changed_rows = Some(match (rows.first(), rows.last()) {
                    (Some(a), Some(b)) => (a.first, b.last),
                    _ => (1, 0),
                });
                target
            }
            Update::Passed { slot, at: vp::PassedAt::Gpu { x, y }, rows } => {
                // The presenter shows the app's GPU buffer as it is: nothing read.
                // (Sizes and places are at most MAX_DIMENSION: no overflow.)
                let fits = window.gpu_buffers[slot as usize]
                    .as_ref()
                    .is_some_and(|b| b.format == frame.format && x + width <= b.width && y + height <= b.height);
                if !fits {
                    return Err(ViewerError::NotInGpuBuffer { window: frame.window, seq: frame.seq });
                }
                gpu = Some(GpuPicture { slot, x, y });
                if prev_size == Some((width, height)) {
                    changed_rows = Some(match (rows.first(), rows.last()) {
                        (Some(a), Some(b)) => (a.first, b.last),
                        _ => (1, 0),
                    });
                }
                let mut target = pictures.reuse(prev);
                Arc::get_mut(&mut target).expect("unshared").clear();
                target
            }
            Update::Passed { slot, at: vp::PassedAt::Memory { offset, stride: src_stride }, rows } => {
                // Rows that changed, from the app's buffer; the rest as the
                // picture before. With none of ours, all of it: the buffer
                // holds it whole.
                let Some(slots) = shared.as_mut() else { return Err(err(FrameError::NoReference)) };
                let (mut target, rows) = match prev.filter(same_size) {
                    Some(p) => (pictures.writable(p.pixels), rows),
                    None => {
                        let mut t = pictures.reuse(None);
                        let buf = Arc::get_mut(&mut t).expect("unshared");
                        buf.clear();
                        buf.resize(len, 0);
                        (t, vec![vp::RowRun { first: 0, last: height - 1 }])
                    }
                };
                let buf = Arc::get_mut(&mut target).expect("unshared");
                let at = |y: u32| offset + u64::from(y) * u64::from(src_stride);
                for r in &rows {
                    let ok = if src_stride as usize == stride {
                        // Packed both sides: one read for the run.
                        let bytes = r.first as usize * stride..(r.last as usize + 1) * stride;
                        slots.read_passed(frame.window, slot, at(r.first), &mut buf[bytes])
                    } else {
                        (r.first..=r.last).all(|y| {
                            let bytes = y as usize * stride..(y as usize + 1) * stride;
                            slots.read_passed(frame.window, slot, at(y), &mut buf[bytes])
                        })
                    };
                    if !ok {
                        return Err(err(FrameError::NoReference));
                    }
                }
                changed_rows = Some(match (rows.first(), rows.last()) {
                    (Some(a), Some(b)) => (a.first, b.last),
                    _ => (1, 0),
                });
                target
            }
            Update::Refresh { first, last, delta: d } => {
                let state = video.entry(frame.window).or_default();
                let (Some(lossless), Some(prev)) = (state.lossless.as_mut().filter(|l| l.len() == len), prev.filter(same_size)) else {
                    return Err(err(FrameError::NoReference));
                };
                let changed: usize = d.rows.iter().map(|r| (r.last.saturating_sub(r.first) + 1) as usize).sum();
                xor.resize(changed * stride, 0);
                decompressor.decompress_into(d.compression, &d.data, xor).map_err(err)?;
                apply_delta(lossless, scratch, width, height, &d.zones, &d.rows, xor).map_err(err)?;
                // The lossy picture, with the band's rows made lossless.
                changed_rows = Some((first, last));
                let mut target = pictures.writable(prev.pixels);
                let buf = Arc::get_mut(&mut target).expect("unshared");
                let rows = first as usize * stride..(last as usize + 1) * stride;
                buf[rows.clone()].copy_from_slice(&lossless[rows]);
                if last + 1 == height {
                    // The refresh is done: lossless again.
                    video.remove(&frame.window);
                }
                target
            }
        };
        let mut pixels = pixels;
        if let Some((refs, store)) = tile_ops {
            let buf = Arc::get_mut(&mut pixels).expect("a delta's result is unshared");
            for t in &refs {
                if !tiles.paste(t.slot, buf, stride, t.x as usize, t.y as usize) {
                    return Err(err(FrameError::NoReference));
                }
            }
            for t in &store {
                tiles.keep(t.slot, buf, stride, t.x as usize, t.y as usize);
            }
        }
        if scrolled.is_some() {
            window.predict.rows.after_delta(&pixels);
        }
        let damage = changed_rows.map(|(first, last)| {
            if first > last {
                return [0, 0, 0, 0];
            }
            let last = last.min(height.saturating_sub(1));
            [0, first.min(last), width, last.saturating_sub(first) + 1]
        });
        // A GPU buffer is the app's again once the window shows a later
        // picture, so from a GPU frame on, frames are acknowledged as the
        // presenter shows them, until it shows one of ours (Viewer::shown).
        window.awaiting_shown |= gpu.is_some();
        window.picture = Some(Picture {
            width,
            height,
            scale: frame.scale,
            seq: frame.seq,
            input_seq: frame.input_seq,
            pixels,
            damage,
            gpu,
            format: frame.format,
        });
        window.predict.scroll.frame(frame.input_seq, scrolled);
        window.show_caret(measure.as_ref());
        window.predict(measure.as_ref());
        if !window.awaiting_shown {
            window.acked = frame.seq;
            out.push(Effect::Send(ViewerMessage::FrameAck { window: frame.window, seq: frame.seq }));
        }
        out.push(Effect::Present(frame.window));
        Ok(())
    }
}

/// How long to wait before connecting again after `attempt` failed tries:
/// at once, then doubling from 100 ms to at most 2 s (a host restarting, a
/// network coming back: soon, without hammering it).
pub fn reconnect_delay(attempt: u32) -> std::time::Duration {
    match attempt {
        0 => std::time::Duration::ZERO,
        n => std::time::Duration::from_millis((100u64 << (n - 1).min(5)).min(2000)),
    }
}

/// How far beyond the window, above and below, text runs get geometry: about
/// a screen, so reading on doesn't wait for it (the geometry tier).
const GEOMETRY_MARGIN_SCREENS: f64 = 1.0;

/// Text runs in view or within a screen of it that have no geometry and
/// weren't asked about yet (marked asked); None if there are none.
///
/// Only runs `update` touched can newly qualify, so only they are looked
/// at, unless the whole tree must be: after the window's size or the screen
/// reader changed, a new tree, a scan that found more than one request
/// carries, or runs asked about outnumbering the tree's nodes (runs the
/// tree no longer holds are then forgotten, so the set stays bounded).
fn geometry_wanted(w: &mut RemoteWindow, update: &A11yUpdate) -> Option<Vec<u64>> {
    let tree = &w.a11y;
    let height = f64::from(w.height.max(1));
    let (top, bottom) = (-height * GEOMETRY_MARGIN_SCREENS, height * (1.0 + GEOMETRY_MARGIN_SCREENS));
    let asked = &w.geometry_asked;
    let wants = |n: &&pw_proto::common::A11yNode| {
        n.role == "TextRun"
            && n.character_widths.is_empty()
            && !asked.contains(&n.id)
            && n.bounds[1] < bottom
            && n.bounds[1] + n.bounds[3] > top
    };
    let max = pw_proto::ap::MAX_GEOMETRY_NODES;
    let full = w.geometry_scan || update.reset || asked.len() > tree.len();
    let mut wanted: Vec<u64> = if full {
        tree.nodes().filter(wants).map(|n| n.id).take(max + 1).collect()
    } else {
        update.nodes.iter().filter_map(|c| tree.get(c.id)).filter(wants).map(|n| n.id).collect()
    };
    wanted.sort_unstable();
    wanted.dedup();
    w.geometry_scan = wanted.len() > max;
    wanted.truncate(max);
    if full {
        w.geometry_asked.retain(|&id| tree.get(id).is_some());
    } else {
        for id in &update.removed {
            w.geometry_asked.remove(id);
        }
    }
    w.geometry_asked.extend(&wanted);
    (!wanted.is_empty()).then_some(wanted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use pw_frame::Uncompressed;
    use pw_proto::{
        common::PixelFormat,
        vp::{Compression, Delta, RowRun, Zone},
    };

    fn frame(seq: u64, update: Update) -> HostMessage {
        HostMessage::Frame(vp::Frame {
            window: 7,
            seq,
            width: 1,
            height: 2,
            scale: 1.0,
            format: PixelFormat::Bgrx8888,
            input_seq: 0,
            pts_us: 0,
            update,
        })
    }

    #[test]
    fn windows_it_cant_show_are_told_again_on_reattaching() {
        let mut v = welcomed();
        v.handle(HostMessage::WindowAdded(vp::AddedWindow { window: 7, width: 10, height: 10, ..Default::default() })).unwrap();
        assert_eq!(v.window_shown(7, false), ViewerMessage::WindowShown { window: 7, shown: false });
        assert!(v.greeting("v").contains(&ViewerMessage::WindowShown { window: 7, shown: false }), "a new connection hears of it");
        v.window_shown(0, false);
        assert!(v.greeting("v").contains(&ViewerMessage::WindowShown { window: 0, shown: false }));
        v.window_shown(0, true);
        assert!(!v.greeting("v").iter().any(|m| matches!(m, ViewerMessage::WindowShown { .. })), "all shown again");
        v.window_shown(7, false);
        v.handle(HostMessage::WindowRemoved { window: 7 }).unwrap();
        assert!(!v.greeting("v").iter().any(|m| matches!(m, ViewerMessage::WindowShown { .. })), "a window gone is forgotten");
        v.device_appearance(true);
        assert!(v.greeting("v").contains(&ViewerMessage::DeviceAppearance { dark: true }), "its appearance too");
        use pw_proto::common::KeyLevels;
        let long =
            KeyLevels { code: "KeyA".into(), levels: vec!["a".into(), "x".repeat(17), "b".into(), "c".into(), "d".into()], dead: vec![] };
        let sent = v.keyboard_layout(KeyboardLayout { keys: vec![long; LAYOUT_KEYS + 1] });
        let ViewerMessage::KeyboardLayout(kept) = &sent else { panic!("{sent:?}") };
        assert_eq!(
            (kept.keys.len(), &kept.keys[0].levels[..]),
            (LAYOUT_KEYS, &["a".to_string(), String::new(), "b".into(), "c".into()][..])
        );
        assert!(v.greeting("v").contains(&sent), "and its keyboard layout");
    }

    #[test]
    fn apps_actions_are_kept_by_app_id_and_invoked() {
        let mut v = welcomed();
        let action = |id: &str| pw_proto::common::AppAction { id: id.into(), label: id.to_uppercase() };
        let set = |v: &mut Viewer<Uncompressed>, app: &str, actions: Vec<_>| {
            v.handle(HostMessage::AppActions { app_id: app.into(), actions }).unwrap()
        };
        let out = set(&mut v, "editor", vec![action("new")]);
        assert_eq!(out, [Effect::AppActions { app_id: "editor".into(), actions: vec![action("new")] }]);
        assert_eq!(v.app_actions("editor"), [action("new")]);
        assert_eq!(
            v.invoke_action("editor".into(), "new".into()),
            ViewerMessage::InvokeAction { app_id: "editor".into(), action: "new".into() }
        );
        set(&mut v, "editor", Vec::new());
        assert!(v.app_actions("editor").is_empty(), "none now");
        for i in 0..MAX_ACTION_APPS {
            set(&mut v, &format!("app{i}"), vec![action("a")]);
        }
        assert!(set(&mut v, "one-too-many", vec![action("a")]).is_empty(), "past the bound: left out");
        assert!(v.app_actions("one-too-many").is_empty());
        assert_eq!(set(&mut v, "app0", vec![action("b")]).len(), 1, "a known app id's still change");
    }

    fn welcomed() -> Viewer<Uncompressed> {
        let mut v = Viewer::new(Uncompressed);
        assert_eq!(v.handle(HostMessage::Welcome { version: VERSION }), Ok(vec![Effect::Welcomed]));
        v
    }

    /// Slots in plain memory, and the windows forgotten.
    type Slots = BTreeMap<(WindowId, u32), Vec<u8>>;
    struct Memory(std::sync::Arc<std::sync::Mutex<(Slots, Vec<WindowId>)>>);

    impl SharedSlots for Memory {
        fn read(&mut self, window: WindowId, slot: u32, offset: u64, out: &mut [u8]) -> bool {
            let m = self.0.lock().unwrap();
            let Some(mem) = m.0.get(&(window, slot)) else { return false };
            let Some(src) = mem.get(offset as usize..offset as usize + out.len()) else { return false };
            out.copy_from_slice(src);
            true
        }

        fn forget(&mut self, window: WindowId) {
            self.0.lock().unwrap().1.push(window);
        }
    }

    #[test]
    fn drags_start_from_known_windows_and_what_the_device_says_is_kept_in_bounds() {
        let mut v = welcomed();
        v.handle(HostMessage::WindowAdded(vp::AddedWindow { window: 7, width: 1, height: 2, ..Default::default() })).unwrap();
        let types = vec!["text/plain".to_string()];
        let out = v.handle(HostMessage::DragStarted { window: 7, types: types.clone(), actions: 3, icon: None }).unwrap();
        assert_eq!(out, [Effect::DragStarted { window: 7, types: types.clone(), actions: 3, icon: None }]);
        // From a window already gone: ended at once.
        let out = v.handle(HostMessage::DragStarted { window: 8, types: types.clone(), actions: 3, icon: None }).unwrap();
        assert_eq!(out, [Effect::Send(ViewerMessage::DragDone { action: 0 })]);
        // What the device reports, made something the protocol carries.
        let many = vec!["".to_string(), "text/plain".into(), "text/plain".into(), "x".repeat(300)];
        assert_eq!(
            v.drag_over(7, f64::NAN, 1.0, many, 0xff),
            ViewerMessage::DragOver { window: 7, x: 0.0, y: 0.0, types: types.clone(), actions: 7 }
        );
        assert_eq!(v.drop(7, 1.0, 2.0, 3), ViewerMessage::Drop { window: 7, x: 1.0, y: 2.0, action: 0 }, "two actions at once is none");
        assert_eq!(v.drag_done(2), ViewerMessage::DragDone { action: 2 });
    }

    /// Draft 42: a non-visual viewer says so, and gives its windows plain
    /// pictures in the theme's background, at their size and the
    /// platform's scale, so a presenter shows them as ever.
    #[test]
    fn a_non_visual_viewer_paints_its_windows_plain() {
        let mut v = welcomed();
        assert!(matches!(v.hello("v"), ViewerMessage::Hello { non_visual: false, .. }));
        v.set_non_visual(true);
        assert!(matches!(v.hello("v"), ViewerMessage::Hello { non_visual: true, .. }));
        let out = v.handle(HostMessage::WindowAdded(vp::AddedWindow { window: 7, width: 30, height: 20, ..Default::default() })).unwrap();
        assert_eq!(out, [Effect::WindowAdded(7), Effect::Present(7)]);
        let p = v.window(7).unwrap().picture.clone().unwrap();
        assert_eq!((p.width, p.height, p.scale, p.alpha()), (30, 20, 1.0, false));
        assert_eq!(p.pixels.len(), 30 * 20 * 4);
        assert!(p.pixels.chunks(4).all(|px| px == [0x24, 0x24, 0x24, 0xff]), "dark without a theme saying otherwise");
        // Resized at scale 2: the picture follows.
        v.resize_scaled(7, 40, 10, 2.0, Default::default());
        let p = v.window(7).unwrap().picture.clone().unwrap();
        assert_eq!((p.width, p.height, p.scale), (80, 20, 2.0));
        // The theme's background.
        let colors = pw_proto::common::ThemeColors { background: 0x1020_30ff, ..Default::default() };
        let out = v.handle(HostMessage::Theme(Box::new(Theme { colors: Some(colors.clone()), ..Default::default() }))).unwrap();
        assert!(out.contains(&Effect::Present(7)));
        let p = v.window(7).unwrap().picture.clone().unwrap();
        assert_eq!((p.width, p.height, &p.pixels[..4]), (80, 20, &[0x30, 0x20, 0x10, 0xff][..]));
        // The same theme again: nothing to present.
        let out = v.handle(HostMessage::Theme(Box::new(Theme { colors: Some(colors), ..Default::default() }))).unwrap();
        assert!(!out.contains(&Effect::Present(7)));
    }

    #[test]
    fn a_viewer_says_whether_it_decodes_lossy_frames() {
        let says = |hello| matches!(hello, ViewerMessage::Hello { lossy_frames: true, .. });
        assert!(!says(Viewer::new(Uncompressed).hello("v")), "no video codec: lossless only (draft 40)");
        assert!(says(Viewer::with_video(Uncompressed, pw_frame::FakeVideo).hello("v")));
    }

    #[test]
    fn shared_pictures_copy_the_rows_that_changed_from_their_slot() {
        let memory = std::sync::Arc::new(std::sync::Mutex::new((BTreeMap::new(), Vec::new())));
        let mut v = Viewer::new(Uncompressed);
        assert!(matches!(v.hello("v"), ViewerMessage::Hello { shared_pictures: false, .. }), "not asked without memory");
        v.set_shared_slots(Some(Box::new(Memory(memory.clone()))));
        assert!(matches!(v.hello("v"), ViewerMessage::Hello { shared_pictures: true, .. }));
        v.handle(HostMessage::Welcome { version: VERSION }).unwrap();
        v.handle(HostMessage::WindowAdded(vp::AddedWindow { window: 7, width: 1, height: 2, ..Default::default() })).unwrap();
        // 1 x 2 pictures: slot 0 holds rows of 1s and 2s, slot 1 of 3s and 4s.
        memory.lock().unwrap().0.insert((7, 0), [[1; 4], [2; 4]].concat());
        memory.lock().unwrap().0.insert((7, 1), [[3; 4], [4; 4]].concat());
        let out = v.handle(frame(1, Update::Shared { slot: 0, rows: vec![RowRun { first: 0, last: 1 }] })).unwrap();
        assert_eq!(out, [Effect::Send(ViewerMessage::FrameAck { window: 7, seq: 1 }), Effect::Present(7)]);
        assert_eq!(v.window(7).unwrap().picture.as_ref().unwrap().pixels[..], [[1; 4], [2; 4]].concat());
        // Only row 1 changed: row 0 stays as it was, though slot 1's differs.
        v.handle(frame(2, Update::Shared { slot: 1, rows: vec![RowRun { first: 1, last: 1 }] })).unwrap();
        let picture = v.window(7).unwrap().picture.clone().unwrap();
        assert_eq!(picture.pixels[..], [[1; 4], [4; 4]].concat());
        assert_eq!(picture.damage, Some([0, 1, 1, 1]));
        // A slot that isn't there is an error; a window removed is forgotten.
        assert!(v.handle(frame(3, Update::Shared { slot: 2, rows: vec![RowRun { first: 0, last: 0 }] })).is_err());
        v.handle(HostMessage::WindowRemoved { window: 7 }).unwrap();
        assert_eq!(memory.lock().unwrap().1, [7]);
    }

    /// Slots and passed buffers in plain memory (draft 38).
    struct Passing(Memory, std::sync::Arc<std::sync::Mutex<Slots>>);

    impl SharedSlots for Passing {
        fn read(&mut self, window: WindowId, slot: u32, offset: u64, out: &mut [u8]) -> bool {
            self.0.read(window, slot, offset, out)
        }

        fn forget(&mut self, window: WindowId) {
            self.0.forget(window)
        }

        fn takes_passed(&self) -> bool {
            true
        }

        fn read_passed(&mut self, window: WindowId, slot: u32, offset: u64, out: &mut [u8]) -> bool {
            let m = self.1.lock().unwrap();
            let Some(mem) = m.get(&(window, slot)) else { return false };
            let Some(src) = mem.get(offset as usize..offset as usize + out.len()) else { return false };
            out.copy_from_slice(src);
            true
        }
    }

    #[test]
    fn passed_pictures_copy_the_rows_that_changed_from_the_apps_buffer() {
        let memory = std::sync::Arc::new(std::sync::Mutex::new((BTreeMap::new(), Vec::new())));
        let passed = std::sync::Arc::new(std::sync::Mutex::new(BTreeMap::new()));
        let mut v = Viewer::new(Uncompressed);
        v.set_shared_slots(Some(Box::new(Memory(memory.clone()))));
        assert!(matches!(v.hello("v"), ViewerMessage::Hello { passed_buffers: None, .. }), "not asked where buffers can't be read");
        v.set_shared_slots(Some(Box::new(Passing(Memory(memory.clone()), passed.clone()))));
        assert!(
            matches!(v.hello("v"), ViewerMessage::Hello { passed_buffers: Some(vp::PassedBuffers { memory: true, ref gpu }), .. } if gpu.is_empty())
        );
        v.handle(HostMessage::Welcome { version: VERSION }).unwrap();
        v.handle(HostMessage::WindowAdded(vp::AddedWindow { window: 7, width: 1, height: 2, ..Default::default() })).unwrap();
        // The app's buffer: 8 bytes of something else, then rows of 1s and 2s 8 bytes apart.
        passed.lock().unwrap().insert((7, 3), [&[9u8; 8][..], &[1; 4], &[0; 4], &[2; 4]].concat());
        let all = vec![RowRun { first: 0, last: 1 }];
        let memory = |offset, stride| vp::PassedAt::Memory { offset, stride };
        let out = v.handle(frame(1, Update::Passed { slot: 3, at: memory(8, 8), rows: all })).unwrap();
        assert_eq!(out, [Effect::Send(ViewerMessage::FrameAck { window: 7, seq: 1 }), Effect::Present(7)]);
        assert_eq!(v.window(7).unwrap().picture.as_ref().unwrap().pixels[..], [[1; 4], [2; 4]].concat());
        // Only row 1 changed: row 0 stays, though the buffer's differs. Packed rows read in one go.
        passed.lock().unwrap().insert((7, 3), [[5; 4], [6; 4]].concat());
        v.handle(frame(2, Update::Passed { slot: 3, at: memory(0, 4), rows: vec![RowRun { first: 1, last: 1 }] })).unwrap();
        let picture = v.window(7).unwrap().picture.clone().unwrap();
        assert_eq!((&picture.pixels[..], picture.damage), (&[[1; 4], [6; 4]].concat()[..], Some([0, 1, 1, 1])));
        // A buffer that isn't there, or too short, is an error.
        assert!(v.handle(frame(3, Update::Passed { slot: 0, at: memory(0, 4), rows: vec![RowRun { first: 0, last: 0 }] })).is_err());
    }

    /// Takes passed buffers, and imports GPU buffers of BGRX in layout 7.
    struct Importing(Passing);

    impl SharedSlots for Importing {
        fn read(&mut self, window: WindowId, slot: u32, offset: u64, out: &mut [u8]) -> bool {
            self.0.read(window, slot, offset, out)
        }

        fn forget(&mut self, window: WindowId) {
            self.0.forget(window)
        }

        fn takes_passed(&self) -> bool {
            true
        }

        fn read_passed(&mut self, window: WindowId, slot: u32, offset: u64, out: &mut [u8]) -> bool {
            self.0.read_passed(window, slot, offset, out)
        }

        fn imports_gpu(&self) -> Vec<vp::GpuFormat> {
            vec![vp::GpuFormat { format: PixelFormat::Bgrx8888, layouts: vec![0, 7] }]
        }
    }

    /// Draft 38: a picture in a passed GPU buffer is the presenter's to show
    /// as it is; the app gets the buffer back once the window shows a later
    /// picture, so frames are acknowledged as the presenter shows them until
    /// it shows one of the SDK's own again.
    #[test]
    fn gpu_pictures_are_the_presenters_and_acknowledged_once_shown() {
        let memory = std::sync::Arc::new(std::sync::Mutex::new((BTreeMap::new(), Vec::new())));
        let passed = std::sync::Arc::new(std::sync::Mutex::new(BTreeMap::new()));
        let mut v = Viewer::new(Uncompressed);
        v.set_shared_slots(Some(Box::new(Importing(Passing(Memory(memory.clone()), passed.clone())))));
        let ViewerMessage::Hello { passed_buffers: Some(asked), .. } = v.hello("v") else { panic!() };
        assert_eq!(asked.gpu, [vp::GpuFormat { format: PixelFormat::Bgrx8888, layouts: vec![0, 7] }]);
        v.handle(HostMessage::Welcome { version: VERSION }).unwrap();
        v.handle(HostMessage::WindowAdded(vp::AddedWindow { window: 7, width: 1, height: 2, ..Default::default() })).unwrap();
        // An 8x4 buffer as slot 1: the presenter is told to import it.
        let buffer = |layout| vp::GpuBuffer {
            width: 8,
            height: 4,
            format: PixelFormat::Bgrx8888,
            layout,
            planes: vec![vp::GpuPlane { offset: 0, stride: 32 }],
        };
        let pass = |slot, kind| HostMessage::PassedBuffer { window: 7, slot, kind };
        assert_eq!(v.handle(pass(1, vp::PassedKind::Gpu(buffer(7)))).unwrap(), [Effect::GpuBuffer { window: 7, slot: 1 }]);
        assert_eq!(v.window(7).unwrap().gpu_buffers[1], Some(buffer(7)));
        // Frames in it: presented, not acknowledged, nothing read.
        let gpu = |x, y| vp::PassedAt::Gpu { x, y };
        let all = vec![RowRun { first: 0, last: 1 }];
        assert_eq!(v.handle(frame(1, Update::Passed { slot: 1, at: gpu(7, 2), rows: all.clone() })).unwrap(), [Effect::Present(7)]);
        let picture = v.window(7).unwrap().picture.clone().unwrap();
        assert_eq!((picture.gpu, picture.pixels.len(), picture.damage), (Some(GpuPicture { slot: 1, x: 7, y: 2 }), 0, None));
        assert_eq!(
            v.handle(frame(2, Update::Passed { slot: 1, at: gpu(0, 0), rows: vec![RowRun { first: 1, last: 1 }] })).unwrap(),
            [Effect::Present(7)]
        );
        assert_eq!(v.window(7).unwrap().picture.as_ref().unwrap().damage, Some([0, 1, 1, 1]), "rows changed in the buffer");
        // Shown: acknowledged, once, and never ahead of what came.
        assert_eq!(v.shown(7, 1), Some(ViewerMessage::FrameAck { window: 7, seq: 1 }));
        assert_eq!((v.shown(7, 1), v.shown(7, 3), v.shown(9, 1)), (None, None, None));
        // A picture of the SDK's own after it is read whole, whatever rows the
        // frame names, and acknowledged once shown; then frames are as before.
        passed.lock().unwrap().insert((7, 3), [[1; 4], [2; 4]].concat());
        let out = v
            .handle(frame(
                3,
                Update::Passed { slot: 3, at: vp::PassedAt::Memory { offset: 0, stride: 4 }, rows: vec![RowRun { first: 1, last: 1 }] },
            ))
            .unwrap();
        assert_eq!(out, [Effect::Present(7)]);
        let picture = v.window(7).unwrap().picture.clone().unwrap();
        assert_eq!((picture.gpu, &picture.pixels[..], picture.damage), (None, &[[1; 4], [2; 4]].concat()[..], Some([0, 0, 1, 2])));
        // Another in the GPU buffer, then one of ours: showing 3 isn't enough
        // while 4 may be on screen yet.
        let ours = |seq| frame(seq, Update::Passed { slot: 3, at: vp::PassedAt::Memory { offset: 0, stride: 4 }, rows: vec![] });
        assert_eq!(v.handle(frame(4, Update::Passed { slot: 1, at: gpu(0, 0), rows: vec![] })).unwrap(), [Effect::Present(7)]);
        assert_eq!(v.handle(ours(5)).unwrap(), [Effect::Present(7)]);
        assert_eq!(v.shown(7, 3), Some(ViewerMessage::FrameAck { window: 7, seq: 3 }), "2 too");
        assert_eq!(v.handle(ours(6)).unwrap(), [Effect::Present(7)], "4 may still be shown");
        assert_eq!(v.shown(7, 6), Some(ViewerMessage::FrameAck { window: 7, seq: 6 }));
        let out = v.handle(ours(7)).unwrap();
        assert_eq!(out, [Effect::Send(ViewerMessage::FrameAck { window: 7, seq: 7 }), Effect::Present(7)]);
        assert_eq!(v.shown(7, 7), None);
        // Past the buffer, from a slot holding none, or in another format: refused.
        for (slot, at, format) in [
            (1, gpu(8, 0), PixelFormat::Bgrx8888),
            (1, gpu(0, 3), PixelFormat::Bgrx8888),
            (2, gpu(0, 0), PixelFormat::Bgrx8888),
            (1, gpu(0, 0), PixelFormat::Bgra8888Premultiplied),
        ] {
            let mut v2 = Viewer::new(Uncompressed);
            v2.set_shared_slots(Some(Box::new(Importing(Passing(Memory(memory.clone()), passed.clone())))));
            v2.handle(HostMessage::Welcome { version: VERSION }).unwrap();
            v2.handle(HostMessage::WindowAdded(vp::AddedWindow { window: 7, width: 1, height: 2, ..Default::default() })).unwrap();
            v2.handle(pass(1, vp::PassedKind::Gpu(buffer(7)))).unwrap();
            let HostMessage::Frame(mut f) = frame(1, Update::Passed { slot, at, rows: vec![] }) else { unreachable!() };
            f.format = format;
            assert!(
                matches!(v2.handle(HostMessage::Frame(f)), Err(ViewerError::NotInGpuBuffer { window: 7, seq: 1 })),
                "{slot} {at:?} {format:?}"
            );
        }
        // A buffer in a layout it doesn't import: refused.
        assert!(matches!(v.handle(pass(2, vp::PassedKind::Gpu(buffer(9)))), Err(ViewerError::Unimported(7))));
        // Gone, or replaced by memory: the presenter drops what it imported.
        v.handle(pass(0, vp::PassedKind::Gpu(buffer(0)))).unwrap();
        assert_eq!(v.handle(HostMessage::PassedBufferGone { window: 7, slot: 1 }).unwrap(), [Effect::GpuBufferGone { window: 7, slot: 1 }]);
        assert_eq!(v.handle(HostMessage::PassedBufferGone { window: 7, slot: 1 }).unwrap(), []);
        assert_eq!(v.handle(pass(0, vp::PassedKind::Memory)).unwrap(), [Effect::GpuBufferGone { window: 7, slot: 0 }]);
        assert_eq!(v.handle(pass(0, vp::PassedKind::Memory)).unwrap(), []);
    }

    #[test]
    fn the_take_back_key_revokes_the_control_of_apps_in_control_and_only_then() {
        use pw_proto::common::{Key, Modifiers};
        let key = |pressed, modifiers| {
            InputEvent::Key(Key {
                code: "Escape".into(),
                key: "Escape".into(),
                pressed,
                modifiers: Modifiers(modifiers),
                ..Default::default()
            })
        };
        let both = Modifiers::CONTROL | Modifiers::ALT;
        let mut v = welcomed();
        assert_eq!(v.take_back(&key(true, both)), None, "no app in control: the key goes to the window");
        let out = v.handle(HostMessage::AppsInControl { apps: vec!["org.waymore.claude".into()] }).unwrap();
        assert_eq!(out, [Effect::AppsInControl(vec!["org.waymore.claude".into()])]);
        assert_eq!(v.take_back(&key(true, Modifiers::CONTROL)), None, "Control+Escape alone is the app's");
        let revocations = v.take_back(&key(true, both)).expect("taken back");
        assert_eq!(revocations.len(), 4, "input injection, assistive technology, window control, screen capture");
        assert!(revocations.iter().all(|m| matches!(m, ViewerMessage::Control(vp::ControlRequest { command: Some(vp::control_request::Command::SetPermission(p)), .. }) if !p.granted && p.app_id == "org.waymore.claude")));
        assert_eq!(v.take_back(&key(false, both)), Some(vec![]), "its release is swallowed");
        assert_eq!(v.take_back(&key(false, both)), None, "once");
    }

    #[test]
    fn a_windows_status_records_are_kept_and_a_change_says_what_it_replaced() {
        use pw_proto::common::{StatusRecord, WorkState};
        let mut v = welcomed();
        v.handle(HostMessage::WindowAdded(vp::AddedWindow { window: 7, width: 10, height: 10, ..Default::default() })).unwrap();
        let blocked = StatusRecord { id: "agent".into(), state: WorkState::Blocked as i32, message: "Allow?".into(), ..Default::default() };
        let out = v.handle(HostMessage::WindowStatus { window: 7, record: blocked.clone() }).unwrap();
        assert_eq!(out, [Effect::WindowStatus { window: 7, record: blocked.clone(), before: None }]);
        let done = StatusRecord { id: "agent".into(), state: WorkState::Done as i32, ..Default::default() };
        let out = v.handle(HostMessage::WindowStatus { window: 7, record: done.clone() }).unwrap();
        assert_eq!(out, [Effect::WindowStatus { window: 7, record: done.clone(), before: Some(blocked.clone()) }]);
        assert_eq!(v.window(7).unwrap().status.get("agent"), Some(&done));
        assert!(v.handle(HostMessage::WindowStatus { window: 7, record: done }).unwrap().is_empty(), "the same again");
        assert!(v.handle(HostMessage::WindowStatus { window: 9, record: blocked }).unwrap().is_empty(), "an unknown window's is dropped");
    }

    /// A window with a field (2) of two text runs, one in view (3) and one
    /// three screens down (4), and a button (5).
    fn reading_viewer() -> Viewer<Uncompressed> {
        use pw_proto::common::A11yNode;
        let mut v = welcomed();
        v.screen_reader(true);
        v.handle(HostMessage::WindowAdded(vp::AddedWindow { window: 7, width: 100, height: 100, ..Default::default() })).unwrap();
        let run = |id, y| A11yNode {
            id,
            role: "TextRun".into(),
            value: "ab".into(),
            bounds: [0.0, y, 20.0, 10.0],
            character_lengths: vec![1, 1],
            ..Default::default()
        };
        let plain = |id, role: &str, children: Vec<u64>| A11yNode { id, role: role.into(), children, ..Default::default() };
        let nodes =
            [plain(1, "Window", vec![2, 5]), plain(2, "TextInput", vec![3, 4]), run(3, 10.0), run(4, 350.0), plain(5, "Button", vec![])];
        let update = A11yUpdate { nodes: nodes.iter().map(pw_a11y::whole).collect(), root: 1, focus: 2, reset: true, ..Default::default() };
        let out = v.handle(HostMessage::A11yUpdate { window: 7, update, input_seq: 0, seq: 1 }).unwrap();
        assert!(out.contains(&Effect::Send(ViewerMessage::A11yGeometry { window: 7, nodes: vec![3] })), "only the run near view: {out:?}");
        v
    }

    #[test]
    fn geometry_follows_the_runs_an_update_touches_and_a_resize_looks_again() {
        use pw_proto::common::{A11yNodeChange, A11yProperty};
        let mut v = reading_viewer();
        let asked = |out: &[Effect]| {
            out.iter().find_map(|e| match e {
                Effect::Send(ViewerMessage::A11yGeometry { nodes, .. }) => Some(nodes.clone()),
                _ => None,
            })
        };
        // Run 4 (at y = 350, beyond the margin) scrolls into view: asked.
        let moved = A11yNodeChange { id: 4, set: vec![A11yProperty::Bounds([0.0, 120.0, 20.0, 10.0])], cleared: vec![] };
        let update = A11yUpdate { nodes: vec![moved], root: 1, focus: 2, ..Default::default() };
        let out = v.handle(HostMessage::A11yUpdate { window: 7, update, input_seq: 0, seq: 2 }).unwrap();
        assert_eq!(asked(&out), Some(vec![4]));
        // An update touching only the button asks nothing.
        let other = A11yNodeChange { id: 5, set: vec![A11yProperty::Label("OK".into())], cleared: vec![] };
        let update = A11yUpdate { nodes: vec![other.clone()], root: 1, focus: 2, ..Default::default() };
        let out = v.handle(HostMessage::A11yUpdate { window: 7, update, input_seq: 0, seq: 3 }).unwrap();
        assert_eq!(asked(&out), None);
        // A new run far below; a taller window brings it within the margin,
        // and the next update looks at the whole tree.
        let far = pw_a11y::whole(&pw_proto::common::A11yNode {
            id: 6,
            role: "TextRun".into(),
            value: "c".into(),
            bounds: [0.0, 500.0, 20.0, 10.0],
            character_lengths: vec![1],
            ..Default::default()
        });
        let input = A11yNodeChange { id: 2, set: vec![A11yProperty::Children(vec![3, 4, 6])], cleared: vec![] };
        let update = A11yUpdate { nodes: vec![far, input], root: 1, focus: 2, ..Default::default() };
        let out = v.handle(HostMessage::A11yUpdate { window: 7, update, input_seq: 0, seq: 4 }).unwrap();
        assert_eq!(asked(&out), None, "out of reach");
        v.resize(7, 100, 300);
        let update = A11yUpdate { nodes: vec![other], root: 1, focus: 2, ..Default::default() };
        let out = v.handle(HostMessage::A11yUpdate { window: 7, update, input_seq: 0, seq: 5 }).unwrap();
        assert_eq!(asked(&out), Some(vec![6]));
    }

    #[test]
    fn after_a_reattach_windows_stay_until_the_host_has_announced_the_rest() {
        let mut v = welcomed();
        v.screen_reader(true);
        for id in [7, 8] {
            v.handle(HostMessage::WindowAdded(vp::AddedWindow { window: id, width: 1, height: 2, ..Default::default() })).unwrap();
        }
        v.reattaching();
        assert!(v.greeting("v").contains(&ViewerMessage::ScreenReader { active: true }), "the new connection hears of the screen reader");
        assert!(matches!(v.handle(HostMessage::WindowAdded(vp::AddedWindow::default())), Err(ViewerError::NotWelcomed)));
        assert_eq!(v.handle(HostMessage::Welcome { version: VERSION }), Ok(vec![Effect::Welcomed]));
        let out = v.handle(HostMessage::WindowAdded(vp::AddedWindow { window: 7, width: 1, height: 2, ..Default::default() })).unwrap();
        assert_eq!(out, [Effect::WindowAdded(7)]);
        // Window 8 is gone: the theme follows the window list.
        let out = v.handle(HostMessage::Theme(Box::default())).unwrap();
        assert_eq!(out, [Effect::ThemeChanged, Effect::WindowRemoved(8)]);
        assert_eq!(reconnect_delay(0), std::time::Duration::ZERO);
        assert_eq!(reconnect_delay(1), std::time::Duration::from_millis(100));
        assert_eq!(reconnect_delay(9), std::time::Duration::from_secs(2));
    }

    #[test]
    fn typing_is_predicted_at_the_caret_once_a_frame_confirms_it() {
        use pw_proto::common::{Rect, TextCaret, TextEdit, TextField};
        let mut v = welcomed();
        v.handle(HostMessage::WindowAdded(vp::AddedWindow { window: 7, width: 100, height: 40, ..Default::default() })).unwrap();
        v.handle(frame(1, Update::Keyframe { compression: Compression::None, pixels: Bytes::from(vec![0u8; 8]) })).unwrap();
        let caret = |x, seq| HostMessage::TextField {
            window: 7,
            field: TextField {
                enabled: true,
                caret: Some(TextCaret { rect: Some(Rect { x, y: 0.0, width: 8.0, height: 16.0 }), ..Default::default() }),
                ..Default::default()
            },
            input_seq: seq,
        };
        v.handle(caret(0.0, 0)).unwrap();
        let typed = |c: &str, v: &mut Viewer<Uncompressed>| v.input(7, InputEvent::Text(TextEdit::commit(0, c)));
        let ViewerMessage::Input(first) = typed("a", &mut v) else { panic!() };
        assert!(v.window(7).unwrap().text_prediction.is_none(), "nothing confirmed yet");
        // The app's caret moved a cell, but its frame isn't shown yet: no judgement.
        v.handle(caret(8.0, first.seq)).unwrap();
        typed("b", &mut v);
        assert!(v.window(7).unwrap().text_prediction.is_none());
        // The frame reflecting "a" is shown: confirmed, so "b" is predicted at 8.
        let mut shown = frame(2, Update::Keyframe { compression: Compression::None, pixels: Bytes::from(vec![0u8; 8]) });
        if let HostMessage::Frame(f) = &mut shown {
            f.input_seq = first.seq;
        }
        v.handle(shown).unwrap();
        let p = v.window(7).unwrap().text_prediction.clone().expect("predicted");
        assert_eq!((p.from_x, p.cursor_x), (8.0, 16.0));
        assert_eq!(v.window(7).unwrap().prediction_stats().0, (1, 0));
        // The app takes "b" and "c" without moving its caret (a password
        // field). Its frame comes first (drawn with the overlay still on),
        // then its caret: a miss, and the window is drawn again to take the
        // overlay away.
        let ViewerMessage::Input(second) = typed("c", &mut v) else { panic!() };
        let mut drawn = frame(3, Update::Keyframe { compression: Compression::None, pixels: Bytes::from(vec![0u8; 8]) });
        if let HostMessage::Frame(f) = &mut drawn {
            f.input_seq = second.seq;
        }
        v.handle(drawn).unwrap();
        assert!(v.window(7).unwrap().text_prediction.is_some(), "not judged until its caret comes");
        let out = v.handle(caret(8.0, second.seq)).unwrap();
        assert!(v.window(7).unwrap().text_prediction.is_none(), "a miss: nothing predicted");
        assert!(out.contains(&Effect::Present(7)), "drawn again without the overlay: {out:?}");
        // A caret that changes nothing predicted asks for nothing.
        let out = v.handle(caret(8.0, second.seq)).unwrap();
        assert!(!out.contains(&Effect::Present(7)), "{out:?}");
    }

    #[test]
    fn a_focus_datagram_moves_focus_ahead_of_its_update_and_older_updates_dont_move_it_back() {
        let mut v = reading_viewer();
        let focus = |node, seq| HostDatagram::A11yFocus(vp::A11yFocusChanged { window: 7, node, seq });
        assert!(v.datagram(focus(5, 3)).is_some());
        assert_eq!(v.window(7).unwrap().a11y.focus(), 5);
        assert!(v.datagram(focus(5, 3)).is_none(), "a copy changes nothing");
        assert!(v.datagram(focus(99, 4)).is_none(), "a node the mirror lacks waits for the stream");
        // Update 2 (older, still focusing the field) arrives: focus stays.
        let out = v
            .handle(HostMessage::A11yUpdate {
                window: 7,
                update: A11yUpdate { root: 1, focus: 2, ..Default::default() },
                input_seq: 0,
                seq: 2,
            })
            .unwrap();
        assert!(matches!(&out[..], [Effect::A11yChanged { update, .. }] if update.focus == 5));
        assert_eq!(v.window(7).unwrap().a11y.focus(), 5);
        // Update 3 itself: focus as it says, and the datagram is spent.
        v.handle(HostMessage::A11yUpdate {
            window: 7,
            update: A11yUpdate { root: 1, focus: 5, ..Default::default() },
            input_seq: 0,
            seq: 3,
        })
        .unwrap();
        assert!(v.datagram(focus(2, 3)).is_none());
        v.handle(HostMessage::A11yUpdate {
            window: 7,
            update: A11yUpdate { root: 1, focus: 2, ..Default::default() },
            input_seq: 0,
            seq: 4,
        })
        .unwrap();
        assert_eq!(v.window(7).unwrap().a11y.focus(), 2);
    }

    #[test]
    fn geometry_is_asked_once_per_run_and_announcements_pass_through() {
        let mut v = reading_viewer();
        let out = v
            .handle(HostMessage::A11yUpdate {
                window: 7,
                update: A11yUpdate { root: 1, focus: 2, ..Default::default() },
                input_seq: 0,
                seq: 2,
            })
            .unwrap();
        assert!(!out.iter().any(|e| matches!(e, Effect::Send(_))), "already asked");
        let out = v.handle(HostMessage::A11yAnnouncement { window: 7, text: "Saved".into(), assertive: false, system: false }).unwrap();
        assert_eq!(out, [Effect::Announce { window: 7, text: "Saved".into(), assertive: false, system: false }]);
    }

    #[test]
    fn app_ids_and_cursors_reach_the_presenter() {
        use pw_proto::common::{Cursor, CursorKind, CursorShape};
        let mut v = welcomed();
        v.handle(HostMessage::WindowAdded(vp::AddedWindow { window: 7, width: 1, height: 2, app_id: "foot".into(), ..Default::default() }))
            .unwrap();
        assert_eq!(v.window(7).unwrap().app_id, "foot");
        let out = v.handle(HostMessage::WindowAppId { window: 7, app_id: "footclient".into() }).unwrap();
        assert_eq!((out, v.window(7).unwrap().app_id.as_str()), (vec![Effect::AppIdChanged(7)], "footclient"));
        let text = Cursor { cursor: Some(CursorKind::Shape(CursorShape::Text as i32)) };
        let out = v.handle(HostMessage::WindowCursor { window: 7, cursor: text.clone() }).unwrap();
        assert_eq!(out, [Effect::Cursor { window: 7, cursor: text.clone() }]);
        // A removed window's are dropped (they may still be in flight).
        v.handle(HostMessage::WindowRemoved { window: 7 }).unwrap();
        assert!(v.handle(HostMessage::WindowCursor { window: 7, cursor: text }).unwrap().is_empty());
        assert!(v.handle(HostMessage::WindowAppId { window: 7, app_id: "x".into() }).unwrap().is_empty());
    }

    #[test]
    fn a_devices_offer_keeps_within_the_protocol() {
        let v = welcomed();
        let mut types: Vec<String> = (0..80).map(|i| format!("t/{i}")).collect();
        types.insert(1, "t/0".into());
        types.insert(2, "x".repeat(257));
        let ViewerMessage::ClipboardOffer { types, .. } = v.clipboard_offer(Selection::Clipboard, types) else { panic!() };
        assert_eq!((types.len(), types[1].as_str()), (64, "t/1"));
    }

    #[test]
    fn a_popups_new_rules_replace_its_old_and_reach_the_presenter() {
        use pw_proto::common::{Positioner, Rect};
        let rules =
            |x| Positioner { anchor: Some(Rect { x, y: 0.0, width: 1.0, height: 1.0 }), width: 5.0, height: 5.0, ..Default::default() };
        let mut v = welcomed();
        v.handle(HostMessage::WindowAdded(vp::AddedWindow { window: 1, width: 9, height: 9, ..Default::default() })).unwrap();
        let popup = vp::AddedWindow { window: 2, width: 5, height: 5, parent: 1, positioner: Some(rules(1.0)), ..Default::default() };
        v.handle(HostMessage::WindowAdded(popup)).unwrap();
        let out = v.handle(HostMessage::WindowPositioner { window: 2, positioner: rules(3.0), rules: 2 }).unwrap();
        let w = v.window(2).unwrap();
        assert_eq!((out, w.positioner, w.rules), (vec![Effect::Repositioned(2)], Some(rules(3.0)), 2));
        // Not for a window that wasn't a popup, nor one that's gone.
        assert!(v.handle(HostMessage::WindowPositioner { window: 1, positioner: rules(3.0), rules: 2 }).unwrap().is_empty());
        assert_eq!(v.window(1).unwrap().positioner, None);
        assert!(v.handle(HostMessage::WindowPositioner { window: 9, positioner: rules(3.0), rules: 2 }).unwrap().is_empty());
    }

    #[test]
    fn content_seen_before_comes_back_from_the_tile_cache_exactly() {
        use pw_encode::WindowEncoder;
        use pw_frame::{Pixels, tiles::TileIndex};
        // 128 x 128: four tiles. Two pictures that differ everywhere, A B A.
        let pattern = |seed: u8| {
            Pixels::update(
                None,
                128,
                128,
                |_, _| true,
                |y, row| {
                    for (x, b) in row.iter_mut().enumerate() {
                        *b = ((x as u32 * u32::from(seed) + y as u32 * 31 + (x as u32 / 256) * 77) % 251) as u8;
                    }
                },
            )
        };
        let (a, b) = (pattern(3), pattern(5));
        let mut enc = WindowEncoder::default();
        let mut index = TileIndex::new(16);
        let mut v = welcomed();
        v.handle(HostMessage::WindowAdded(vp::AddedWindow { window: 7, width: 128, height: 128, ..Default::default() })).unwrap();
        let mut seq = 0;
        let mut send = |v: &mut Viewer<Uncompressed>, update: Update| {
            seq += 1;
            let f = vp::Frame {
                window: 7,
                seq,
                width: 128,
                height: 128,
                scale: 1.0,
                format: PixelFormat::Bgrx8888,
                input_seq: 0,
                pts_us: 0,
                update,
            };
            v.handle(HostMessage::Frame(f)).unwrap();
        };
        let mode = pw_encode::CodecMode::Lossless;
        let path = pw_encode::PathNow::default();
        let mut frame =
            |p: &Pixels, index: &mut TileIndex| enc.encode_for(p, &mut Uncompressed, &pw_frame::NoVideo, mode, &path, 0, Some(index));
        // The first frame, with a cache: a blank delta keeping every tile.
        let first = frame(&a, &mut index);
        assert!(matches!(&first, Update::Delta(d) if d.blank && d.store.len() == 4 && d.tiles.is_empty()));
        send(&mut v, first);
        let second = frame(&b, &mut index);
        assert!(matches!(&second, Update::Delta(d) if d.store.len() == 4 && d.tiles.is_empty()));
        send(&mut v, second);
        // A again: all four tiles from the cache, no pixels.
        let third = frame(&a, &mut index);
        let Update::Delta(d) = &third else { panic!("{third:?}") };
        assert_eq!(d.tiles.len(), 4);
        assert!(d.data.iter().all(|&b| b == 0), "no pixels left to send (all zero, compressing to nothing)");
        send(&mut v, third);
        assert_eq!(*v.window(7).unwrap().picture.as_ref().unwrap().pixels, a.to_packed());
        // A reattach: the viewer offers its tiles; the first frame is made of them.
        v.reattaching();
        let ViewerMessage::Hello { tiles: Some(offer), .. } = v.greeting("v").remove(0) else { panic!() };
        assert_eq!(offer.held.len(), 8);
        let mut fresh = TileIndex::new(offer.slots);
        for (slot, hash) in offer.held {
            fresh.offer(slot, hash);
        }
        v.handle(HostMessage::Welcome { version: VERSION }).unwrap();
        v.handle(HostMessage::WindowAdded(vp::AddedWindow { window: 7, width: 128, height: 128, ..Default::default() })).unwrap();
        let mut enc = WindowEncoder::default();
        let back = enc.encode_for(&b, &mut Uncompressed, &pw_frame::NoVideo, mode, &path, 0, Some(&mut fresh));
        let Update::Delta(d) = &back else { panic!() };
        assert!(d.blank && d.tiles.len() == 4);
        let f = vp::Frame {
            window: 7,
            seq: 1,
            width: 128,
            height: 128,
            scale: 1.0,
            format: PixelFormat::Bgrx8888,
            input_seq: 0,
            pts_us: 0,
            update: back,
        };
        v.handle(HostMessage::Frame(f)).unwrap();
        assert_eq!(*v.window(7).unwrap().picture.as_ref().unwrap().pixels, b.to_packed());
    }

    #[test]
    fn lossy_frames_then_a_banded_refresh_end_with_the_exact_picture() {
        use pw_encode::{CodecMode, PathNow, REFRESH_DELAY_US, WindowEncoder};
        use pw_frame::{FakeVideo, Pixels};
        let picture = |rows: &[u8]| Pixels::update(None, 4, rows.len() as u32, |_, _| true, |y, row| row.fill(rows[y]));
        let slow = PathNow { rate: Some(100), queued: 0, late: true };
        let mut enc = WindowEncoder::default();
        let mut v = Viewer::with_video(Uncompressed, FakeVideo);
        v.handle(HostMessage::Welcome { version: VERSION }).unwrap();
        v.handle(HostMessage::WindowAdded(vp::AddedWindow { window: 7, title: "t".into(), width: 4, height: 40, ..Default::default() }))
            .unwrap();
        let mut seq = 0;
        let mut send = |v: &mut Viewer<Uncompressed, FakeVideo>, update: Update| {
            seq += 1;
            v.handle(HostMessage::Frame(vp::Frame {
                window: 7,
                seq,
                width: 4,
                height: 40,
                scale: 1.0,
                format: PixelFormat::Bgrx8888,
                input_seq: 0,
                pts_us: 0,
                update,
            }))
            .unwrap();
        };
        let shown = |v: &Viewer<Uncompressed, FakeVideo>| v.window(7).unwrap().picture.as_ref().unwrap().pixels.to_vec();
        let first: Vec<u8> = (0..40).map(|i| i * 3).collect();
        send(&mut v, enc.encode_for(&picture(&first), &mut Uncompressed, &FakeVideo, CodecMode::Auto, &PathNow::default(), 0, None));
        assert_eq!(shown(&v), picture(&first).to_packed());
        // Scrolled by 5 rows with new ones below: too much for the path, so lossy.
        let scrolled: Vec<u8> = (5..45).map(|i| i * 3 + 1).collect();
        let update = enc.encode_for(&picture(&scrolled), &mut Uncompressed, &FakeVideo, CodecMode::Auto, &slow, 1, None);
        assert!(matches!(update, Update::Lossy { .. }));
        send(&mut v, update);
        assert_ne!(shown(&v), picture(&scrolled).to_packed(), "lossy is approximate");
        let mut now = 1 + REFRESH_DELAY_US;
        let mut bands = 0;
        while let Some(update) = enc.refresh(&mut Uncompressed, &slow, now) {
            send(&mut v, update);
            bands += 1;
            now += pw_encode::REFRESH_DRAIN_US;
        }
        assert!(bands > 1, "the refresh went in bands");
        assert_eq!(shown(&v), picture(&scrolled).to_packed(), "the refresh ends with the exact picture");
        // And lossless deltas follow on from it.
        let next: Vec<u8> = (5..45).map(|i| i * 3 + 2).collect();
        send(&mut v, enc.encode_for(&picture(&next), &mut Uncompressed, &FakeVideo, CodecMode::Auto, &PathNow::default(), now, None));
        assert_eq!(shown(&v), picture(&next).to_packed());
    }

    /// The stand-in video codec, its decoder answering later (as the
    /// browser's does): the test hands the pictures back.
    #[derive(Clone, Copy, Default)]
    struct LaterVideo;

    struct LaterDecoder(usize);

    impl VideoDecoder for LaterDecoder {
        fn decode(&mut self, au: &[u8], _: &mut Vec<u8>) -> Result<Decoded, VideoError> {
            if au.len() != self.0 + 1 {
                return Err(VideoError("wrong size".into()));
            }
            Ok(Decoded::Later)
        }
    }

    impl VideoCodec for LaterVideo {
        type Encoder = pw_frame::video::FakeVideoCoder;
        type Decoder = LaterDecoder;
        fn encoder(&self, w: u32, h: u32) -> Result<Self::Encoder, VideoError> {
            pw_frame::FakeVideo.encoder(w, h)
        }
        fn decoder(&self, w: u32, h: u32) -> Result<LaterDecoder, VideoError> {
            Ok(LaterDecoder(w as usize * h as usize * 4))
        }
    }

    #[test]
    fn pictures_decoded_later_show_in_order_with_the_frames_behind_them() {
        use pw_encode::{CodecMode, PathNow, REFRESH_DELAY_US, WindowEncoder};
        use pw_frame::{FakeVideo, Pixels};
        let picture = |rows: &[u8]| Pixels::update(None, 4, rows.len() as u32, |_, _| true, |y, row| row.fill(rows[y]));
        let slow = PathNow { rate: Some(100), queued: 0, late: true };
        let mut enc = WindowEncoder::default();
        let mut v = Viewer::with_video(Uncompressed, LaterVideo);
        v.handle(HostMessage::Welcome { version: VERSION }).unwrap();
        v.handle(HostMessage::WindowAdded(vp::AddedWindow { window: 7, width: 4, height: 40, ..Default::default() })).unwrap();
        let mut seq = 0;
        let mut frame = |update: Update| {
            seq += 1;
            let (width, height, scale, format, input_seq, pts_us) = (4, 40, 1.0, PixelFormat::Bgrx8888, 0, 0);
            HostMessage::Frame(vp::Frame { window: 7, seq, width, height, scale, format, input_seq, pts_us, update })
        };
        // What the stand-in decodes an access unit to.
        let decode = |update: &Update| match update {
            Update::Lossy { data, .. } => data[1..].to_vec(),
            _ => unreachable!(),
        };
        let shown = |v: &Viewer<Uncompressed, LaterVideo>| v.window(7).unwrap().picture.as_ref().map(|p| (p.seq, p.pixels.to_vec()));
        let presented = |out: &[Effect], seq| {
            out.contains(&Effect::Present(7)) && out.contains(&Effect::Send(ViewerMessage::FrameAck { window: 7, seq }))
        };
        let first: Vec<u8> = (0..40).map(|i| i * 3).collect();
        let out =
            v.handle(frame(enc.encode_for(&picture(&first), &mut Uncompressed, &FakeVideo, CodecMode::Auto, &PathNow::default(), 0, None)));
        assert!(presented(&out.unwrap(), 1));
        // Two lossy pictures: the first waits on its decoder, the second behind it.
        let second: Vec<u8> = (5..45).map(|i| i * 3 + 1).collect();
        let third: Vec<u8> = (9..49).map(|i| i * 3 + 2).collect();
        let lossy2 = enc.encode_for(&picture(&second), &mut Uncompressed, &FakeVideo, CodecMode::Auto, &slow, 1, None);
        let lossy3 = enc.encode_for(&picture(&third), &mut Uncompressed, &FakeVideo, CodecMode::Auto, &slow, 2, None);
        let (pic2, pic3) = (decode(&lossy2), decode(&lossy3));
        assert_eq!(v.handle(frame(lossy2)), Ok(vec![]), "nothing shown or acknowledged while it decodes");
        assert_eq!(v.handle(frame(lossy3)), Ok(vec![]), "the next waits behind it");
        assert_eq!(shown(&v).unwrap().0, 1, "the window keeps showing the picture it had");
        // The refresh's bands (lossless) queue behind them too.
        let mut now = 2 + REFRESH_DELAY_US;
        let mut bands = 0;
        while let Some(update) = enc.refresh(&mut Uncompressed, &slow, now) {
            assert_eq!(v.handle(frame(update)), Ok(vec![]));
            bands += 1;
            now += pw_encode::REFRESH_DRAIN_US;
        }
        assert!(bands > 1);
        // The first picture comes: shown, then the second starts decoding.
        let out = v.video_decoded(7, Ok(pic2.clone())).unwrap();
        assert!(presented(&out, 2), "{out:?}");
        assert!(!out.contains(&Effect::Send(ViewerMessage::FrameAck { window: 7, seq: 3 })), "the second still decoding");
        assert_eq!(shown(&v).unwrap().0, 2);
        // The second: shown, and every band behind it, ending exact.
        let out = v.video_decoded(7, Ok(pic3)).unwrap();
        assert!(presented(&out, 3) && presented(&out, 3 + bands), "{out:?}");
        assert_eq!(shown(&v), Some((3 + bands, picture(&third).to_packed())), "the refresh ends with the exact picture");
        // A picture for nothing waiting (late, or from before a reattach) is dropped.
        assert_eq!(v.video_decoded(7, Ok(pic2)), Ok(vec![]));
        assert_eq!(v.video_decoded(9, Ok(Vec::new())), Ok(vec![]));
    }

    #[test]
    fn frames_waiting_on_a_decoder_are_limited_and_failures_are_errors() {
        use pw_encode::{CodecMode, PathNow, WindowEncoder};
        use pw_frame::{FakeVideo, Pixels};
        let limits = ViewerLimits { frames_waiting: 1, ..ViewerLimits::default() };
        let mut v = Viewer::with_video(Uncompressed, LaterVideo).with_limits(limits);
        v.handle(HostMessage::Welcome { version: VERSION }).unwrap();
        v.handle(HostMessage::WindowAdded(vp::AddedWindow { window: 7, width: 4, height: 4, ..Default::default() })).unwrap();
        let mut enc = WindowEncoder::default();
        let slow = PathNow { rate: Some(1), queued: 0, late: true };
        let pic = |n: u8| Pixels::update(None, 4, 4, |_, _| true, |_, row| row.fill(n));
        let mut seq = 0;
        let mut frame = |n: u8, mode| {
            seq += 1;
            let update = enc.encode_for(&pic(n), &mut Uncompressed, &FakeVideo, mode, &slow, u64::from(n), None);
            let (width, height, scale, format, input_seq, pts_us) = (4, 4, 1.0, PixelFormat::Bgrx8888, 0, 0);
            HostMessage::Frame(vp::Frame { window: 7, seq, width, height, scale, format, input_seq, pts_us, update })
        };
        assert_eq!(v.handle(frame(1, CodecMode::Lossy)), Ok(vec![]));
        assert_eq!(v.handle(frame(2, CodecMode::Lossy)), Ok(vec![]), "one may wait");
        assert!(matches!(v.handle(frame(3, CodecMode::Lossy)), Err(ViewerError::Limit { .. })), "a second is past the limit");
        let failed = v.video_decoded(7, Err(VideoError("broken".into())));
        assert!(matches!(failed, Err(ViewerError::Video { window: 7, seq: 1, .. })), "{failed:?}");
    }

    #[test]
    fn audio_packets_play_only_while_listening_to_a_known_stream() {
        let mut v = welcomed();
        let packet = |stream| HostDatagram::Audio(vp::AudioPacket { stream, seq: 1, pts_us: 0, data: Bytes::from_static(b"x") });
        let start = vp::AudioStart { stream: 3, window: 0, rate: 48_000, channels: 2, codec: vp::AudioCodec::Opus, name: "M".into() };
        assert_eq!(v.handle(HostMessage::AudioStart(start.clone())), Ok(vec![Effect::AudioStarted(start)]));
        assert_eq!(v.datagram(packet(3)), None, "not listening yet");
        v.handle(HostMessage::AudioRouting { listening: true }).unwrap();
        assert!(matches!(v.datagram(packet(3)), Some(Effect::AudioPacket(_))));
        assert_eq!(v.datagram(packet(4)), None, "unknown stream");
        assert_eq!(v.handle(HostMessage::AudioEnd { stream: 3 }), Ok(vec![Effect::AudioEnded(3)]));
        assert_eq!(v.datagram(packet(3)), None, "ended");
        assert_eq!(v.audio_preference(true), ViewerMessage::AudioPreference { always: true });
    }

    #[test]
    fn frames_before_their_window_wait_for_it() {
        let mut v = welcomed();
        let key = Update::Keyframe { compression: Compression::None, pixels: Bytes::from_static(&[1, 2, 3, 4, 5, 6, 7, 8]) };
        assert_eq!(v.handle(frame(1, key)), Ok(vec![]));
        let out = v
            .handle(HostMessage::WindowAdded(vp::AddedWindow { window: 7, title: "T".into(), width: 1, height: 2, ..Default::default() }))
            .unwrap();
        assert_eq!(out, [Effect::WindowAdded(7), Effect::Send(ViewerMessage::FrameAck { window: 7, seq: 1 }), Effect::Present(7)]);
        // A delta that moves row 1 up into row 0 and changes row 1.
        let delta = Update::Delta(Delta {
            zones: vec![Zone { first: 0, last: 1, shift: 1 }],
            rows: vec![RowRun { first: 1, last: 1 }],
            compression: Compression::None,
            data: Bytes::from_static(&[9, 9, 9, 9]),
            ..Default::default()
        });
        v.handle(frame(2, delta)).unwrap();
        assert_eq!(&v.window(7).unwrap().picture.as_ref().unwrap().pixels[..], &[5, 6, 7, 8, 9, 9, 9, 9]);
        // Its damage: the rows it moved and changed, the whole width; a keyframe's is all of it.
        assert_eq!(v.window(7).unwrap().picture.as_ref().unwrap().damage, Some([0, 0, 1, 2]));
        let still = Update::Delta(Delta { zones: vec![Zone { first: 0, last: 1, shift: 0 }], ..Default::default() });
        v.handle(frame(3, still)).unwrap();
        assert_eq!(v.window(7).unwrap().picture.as_ref().unwrap().damage, Some([0, 0, 0, 0]), "nothing changed");
        let key = Update::Keyframe { compression: Compression::None, pixels: Bytes::from_static(&[1; 8]) };
        v.handle(frame(4, key)).unwrap();
        assert_eq!(v.window(7).unwrap().picture.as_ref().unwrap().damage, None);
    }

    #[test]
    fn frames_may_overtake_the_welcome() {
        let mut v = Viewer::new(Uncompressed);
        let key = Update::Keyframe { compression: Compression::None, pixels: Bytes::from_static(&[0; 8]) };
        assert_eq!(v.handle(frame(1, key)), Ok(vec![]));
        v.handle(HostMessage::Welcome { version: VERSION }).unwrap();
        let out = v
            .handle(HostMessage::WindowAdded(vp::AddedWindow {
                window: 7,
                title: String::new(),
                width: 1,
                height: 2,
                ..Default::default()
            }))
            .unwrap();
        assert!(out.contains(&Effect::Present(7)));
    }

    #[test]
    fn frames_of_removed_windows_are_dropped() {
        let mut v = welcomed();
        v.handle(HostMessage::WindowAdded(vp::AddedWindow { window: 7, title: String::new(), width: 1, height: 2, ..Default::default() }))
            .unwrap();
        v.handle(HostMessage::WindowRemoved { window: 7 }).unwrap();
        for seq in 1..=MAX_EARLY_FRAMES as u64 + 1 {
            let key = Update::Keyframe { compression: Compression::None, pixels: Bytes::from_static(&[0; 8]) };
            assert_eq!(v.handle(frame(seq, key)), Ok(vec![]));
        }
    }

    #[test]
    fn broken_streams_are_errors() {
        let mut v = Viewer::new(Uncompressed);
        assert_eq!(v.handle(HostMessage::WindowRemoved { window: 1 }), Err(ViewerError::NotWelcomed));
        let mut v = welcomed();
        v.handle(HostMessage::WindowAdded(vp::AddedWindow { window: 7, title: String::new(), width: 1, height: 2, ..Default::default() }))
            .unwrap();
        let key = Update::Keyframe { compression: Compression::None, pixels: Bytes::from_static(&[0; 8]) };
        assert!(matches!(v.handle(frame(2, key.clone())), Err(ViewerError::OutOfOrder { got: 2, expected: 1, .. })));
        let short = Update::Keyframe { compression: Compression::None, pixels: Bytes::from_static(&[0; 7]) };
        assert!(matches!(v.handle(frame(1, short)), Err(ViewerError::Frame { .. })));
    }

    #[test]
    fn pictures_are_changed_in_place_or_built_into_a_spare() {
        let mut v = welcomed();
        v.handle(HostMessage::WindowAdded(vp::AddedWindow { window: 7, title: String::new(), width: 1, height: 2, ..Default::default() }))
            .unwrap();
        let key = Update::Keyframe { compression: Compression::None, pixels: Bytes::from_static(&[1; 8]) };
        v.handle(frame(1, key)).unwrap();
        let first = v.window(7).unwrap().picture.as_ref().unwrap().pixels.as_ptr();
        let delta = |seq| {
            frame(
                seq,
                Update::Delta(Delta {
                    zones: vec![Zone { first: 0, last: 1, shift: 0 }],
                    rows: vec![RowRun { first: 0, last: 0 }],
                    compression: Compression::None,
                    data: Bytes::from_static(&[3; 4]),
                    ..Default::default()
                }),
            )
        };
        // Nobody holds the picture: the delta changes it in place.
        v.handle(delta(2)).unwrap();
        assert_eq!(v.window(7).unwrap().picture.as_ref().unwrap().pixels.as_ptr(), first);
        // The presenter holds it: the next goes into another buffer, and the held one is untouched.
        let held = v.window(7).unwrap().picture.as_ref().unwrap().pixels.clone();
        v.handle(delta(3)).unwrap();
        let now = v.window(7).unwrap().picture.as_ref().unwrap().pixels.clone();
        assert_ne!(now.as_ptr(), held.as_ptr());
        assert_eq!((&held[..4], &now[..4]), (&[2u8; 4][..], &[1u8; 4][..]));
        // Once the presenter lets go, its buffer comes back for the next spare.
        let held_ptr = held.as_ptr();
        drop((held, now));
        let keep = v.window(7).unwrap().picture.as_ref().unwrap().pixels.clone();
        v.handle(delta(4)).unwrap();
        assert_eq!(v.window(7).unwrap().picture.as_ref().unwrap().pixels.as_ptr(), held_ptr, "the dropped buffer was reused");
        drop(keep);
    }

    #[test]
    fn input_is_numbered_in_order() {
        let mut v = welcomed();
        let a = v.input(1, InputEvent::PointerLeave);
        let b = v.input(2, InputEvent::Text(pw_proto::common::TextEdit::commit(0, "x")));
        assert!(matches!((a, b), (ViewerMessage::Input(a), ViewerMessage::Input(b)) if (a.seq, b.seq) == (1, 2)));
    }

    #[test]
    fn the_picture_pool_tracks_and_keeps_at_most_its_limits() {
        let mut pictures = Pictures::default();
        // A presenter holding every picture: only the last few are tracked.
        let held: Vec<Arc<Vec<u8>>> = (0..MAX_RETIRED + 4).map(|i| Arc::new(vec![i as u8; 4])).collect();
        for p in &held {
            pictures.retire(p.clone());
        }
        assert_eq!(pictures.retired.len(), MAX_RETIRED);
        drop(held);
        // All let go: at most MAX_SPARES are kept, one handed out.
        let buf = pictures.reuse(None);
        assert_eq!((buf.len(), pictures.spares.len()), (4, MAX_SPARES - 1));
        assert!(pictures.retired.is_empty());
    }

    #[test]
    fn a_host_past_the_viewers_limits_is_an_error() {
        let limits = ViewerLimits { windows: 2, streams: 1, early_windows: 1, early_frames: 2, ..ViewerLimits::default() };
        let mut v = Viewer::new(Uncompressed).with_limits(limits);
        v.handle(HostMessage::Welcome { version: VERSION }).unwrap();
        let add = |window| HostMessage::WindowAdded(vp::AddedWindow { window, width: 1, height: 2, ..Default::default() });
        v.handle(add(1)).unwrap();
        v.handle(add(2)).unwrap();
        assert_eq!(v.handle(add(3)), Err(ViewerError::Limit { what: "windows", limit: 2 }));
        v.handle(HostMessage::WindowRemoved { window: 2 }).unwrap();
        v.handle(add(3)).expect("room again");

        let start =
            |stream| vp::AudioStart { stream, window: 0, rate: 48_000, channels: 2, codec: vp::AudioCodec::Opus, name: String::new() };
        v.handle(HostMessage::AudioStart(start(1))).unwrap();
        assert!(matches!(v.handle(HostMessage::AudioStart(start(2))), Err(ViewerError::Limit { what: "audio streams", .. })));

        // Frames ahead of their window: one window's worth, two frames each.
        let key = || Update::Keyframe { compression: Compression::None, pixels: Bytes::from_static(&[0; 8]) };
        let early =
            |window, seq| HostMessage::Frame(vp::Frame { window, seq, width: 1, height: 2, scale: 1.0, update: key(), ..frame_fields() });
        v.handle(early(10, 1)).unwrap();
        v.handle(early(10, 2)).unwrap();
        assert_eq!(v.handle(early(10, 3)), Err(ViewerError::TooEarly(10)));
        assert!(matches!(v.handle(early(11, 1)), Err(ViewerError::Limit { limit: 1, .. })));
    }

    #[test]
    fn video_decoders_are_limited_and_go_when_a_window_is_lossless_again() {
        let limits = ViewerLimits { video_decoders: 1, ..ViewerLimits::default() };
        let mut v = Viewer::with_video(Uncompressed, pw_frame::FakeVideo).with_limits(limits);
        v.handle(HostMessage::Welcome { version: VERSION }).unwrap();
        for window in [1, 2] {
            v.handle(HostMessage::WindowAdded(vp::AddedWindow { window, width: 1, height: 2, ..Default::default() })).unwrap();
        }
        // FakeVideo's access unit: a key flag, then the picture.
        let lossy = |window, seq| {
            let update = Update::Lossy { key: true, ring: Default::default(), data: Bytes::from_static(&[1, 0, 0, 0, 0, 0, 0, 0, 0]) };
            HostMessage::Frame(vp::Frame { window, seq, width: 1, height: 2, scale: 1.0, update, ..frame_fields() })
        };
        let key = |window, seq| {
            let update = Update::Keyframe { compression: Compression::None, pixels: Bytes::from_static(&[0; 8]) };
            HostMessage::Frame(vp::Frame { window, seq, width: 1, height: 2, scale: 1.0, update, ..frame_fields() })
        };
        v.handle(lossy(1, 1)).unwrap();
        assert_eq!(v.handle(lossy(2, 1)), Err(ViewerError::Limit { what: "video decoders", limit: 1 }));
        // Window 1 is lossless again: its decoder goes, and window 2 may have one.
        v.handle(key(1, 2)).unwrap();
        v.handle(lossy(2, 1)).expect("room again");
    }

    #[test]
    fn all_accessibility_trees_together_are_limited() {
        use pw_proto::common::A11yNode;
        let limits = ViewerLimits { a11y_bytes: 400, ..ViewerLimits::default() };
        let mut v = welcomed().with_limits(limits);
        v.screen_reader(true);
        let tree = |label: &str| {
            let node = A11yNode { id: 1, role: "Window".into(), label: label.into(), ..Default::default() };
            A11yUpdate { nodes: vec![pw_a11y::whole(&node)], root: 1, reset: true, ..Default::default() }
        };
        for window in [1, 2] {
            v.handle(HostMessage::WindowAdded(vp::AddedWindow { window, width: 1, height: 2, ..Default::default() })).unwrap();
            v.handle(HostMessage::A11yUpdate { window, update: tree(&"x".repeat(100)), input_seq: 0, seq: 1 }).unwrap();
        }
        let big = HostMessage::A11yUpdate { window: 2, update: tree(&"x".repeat(250)), input_seq: 0, seq: 2 };
        assert_eq!(v.handle(big), Err(ViewerError::Limit { what: "accessibility bytes", limit: 400 }));
    }

    fn frame_fields() -> vp::Frame {
        let HostMessage::Frame(f) = frame(1, Update::Keyframe { compression: Compression::None, pixels: Bytes::new() }) else {
            unreachable!()
        };
        f
    }

    #[test]
    fn input_numbering_starts_again_on_each_connection() {
        // The host numbers each connection's input from 1, so a viewer
        // that kept counting would have its input held for a gap that
        // never fills.
        let mut v = welcomed();
        for _ in 0..5 {
            v.input(1, InputEvent::PointerLeave);
        }
        v.reattaching();
        assert!(matches!(v.input(1, InputEvent::PointerLeave), ViewerMessage::Input(i) if i.seq == 1));
    }
}
