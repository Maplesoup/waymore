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

pub use pw_a11y::{Tree as A11yTree, TreeError};
use pw_frame::{Decompressor, FrameError, NoVideo, VideoCodec, VideoDecoder, VideoError, apply_delta, apply_delta_into, video};
use pw_proto::{
    VERSION,
    common::{
        A11yAction, A11yUpdate, AccessibilitySettings, ConstraintKind, InputEvent, KeyboardLayout, Menu, Positioner, Rect, ScrollArea,
        Selection, TextField, Theme, WindowRole,
    },
    vp::{self, AudioStreamId, HostDatagram, HostMessage, Update, ViewerMessage, WindowId},
};

/// Frames held for a window not yet announced (its frames travel on another
/// stream than the announcement, so they can arrive first).
pub const MAX_EARLY_FRAMES: usize = 64;

/// A window of the session, as this viewer has it.
#[derive(Clone, Debug, PartialEq)]
pub struct RemoteWindow {
    pub id: WindowId,
    pub title: String,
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
    pub grab: bool,
    /// What it shows besides pixels: its menu bar as data, its focused text
    /// field and caret (on the driving viewer, with the input it reflects),
    /// its scroll areas, a pointer constraint, whether shortcuts go to it.
    pub menu_bar: Menu,
    pub text_field: Option<(TextField, u64)>,
    pub scroll_areas: Vec<ScrollArea>,
    pub constraint: (ConstraintKind, Option<Rect>),
    pub inhibit_shortcuts: bool,
    /// Made by the host itself (a permission prompt, the lock screen):
    /// present it distinctly, "System: ...", so apps can't pass for one.
    pub system: bool,
    /// The last tree update applied (its `seq`), and a focus move that came
    /// ahead of its update by datagram: (the update's seq, the node).
    a11y_seq: u64,
    focus_ahead: Option<(u64, u64)>,
    /// Text runs whose geometry this viewer asked for.
    geometry_asked: std::collections::BTreeSet<u64>,
}

impl RemoteWindow {
    fn new(a: vp::AddedWindow) -> Self {
        Self {
            id: a.window,
            title: a.title,
            width: a.width,
            height: a.height,
            picture: None,
            a11y: A11yTree::default(),
            role: a.role,
            parent: a.parent,
            offset: a.offset,
            positioner: a.positioner,
            grab: a.grab,
            menu_bar: Menu::default(),
            text_field: None,
            scroll_areas: Vec::new(),
            constraint: (ConstraintKind::None, None),
            inhibit_shortcuts: false,
            system: a.system,
            a11y_seq: 0,
            focus_ahead: None,
            geometry_asked: Default::default(),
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
    /// Shared with the presenter, which should drop it once drawn: the next
    /// delta then changes it in place.
    pub pixels: Arc<Vec<u8>>,
}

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
    ControlReply(vp::ControlReply),
    /// Say this through the platform's screen reader (`system`: from a
    /// host-made window, so say so).
    Announce {
        window: WindowId,
        text: String,
        assertive: bool,
        system: bool,
    },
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
}

/// Something the user did, for the shell to pass on (sent by a platform adapter).
#[derive(Clone, Debug, PartialEq)]
pub enum UiEvent {
    Input {
        window: WindowId,
        event: InputEvent,
    },
    Resize {
        window: WindowId,
        width: u32,
        height: u32,
    },
    Close {
        window: WindowId,
    },
    /// The platform's assistive technology asked a node to act.
    A11yAction {
        window: WindowId,
        action: A11yAction,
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
    /// Where the platform put a popup, in its parent's logical pixels.
    PopupPlaced {
        window: WindowId,
        geometry: Rect,
    },
    /// The platform engaged or released a window's pointer constraint.
    ConstraintChanged {
        window: WindowId,
        active: bool,
    },
}

/// Shows remote windows (implemented by a platform adapter: one native window
/// per remote window, decision 11's per-window mode).
pub trait Presenter {
    fn window_added(&mut self, window: &RemoteWindow);
    fn window_removed(&mut self, id: WindowId);
    fn title_changed(&mut self, window: &RemoteWindow);
    /// The window has a new picture; a presenter slower than this shows only the newest.
    fn present(&mut self, window: &RemoteWindow);
    /// The window's accessibility tree changed by `update` (valid: the core checked it).
    fn accessibility_changed(&mut self, window: &RemoteWindow, update: &A11yUpdate);
    /// The window's menu bar, text field, scroll areas, constraint or
    /// shortcut inhibit changed.
    fn window_changed(&mut self, _window: &RemoteWindow) {}
    /// Show a menu natively; the platform answers through
    /// [`UiEvent::MenuChoice`].
    fn show_menu(&mut self, _window: &RemoteWindow, _menu: u32, _items: &Menu, _anchor: Rect) {}
    fn warp_pointer(&mut self, _window: &RemoteWindow, _x: f64, _y: f64) {}
    fn focus(&mut self, _window: &RemoteWindow) {}
    fn demand_attention(&mut self, _window: &RemoteWindow) {}
    /// Have the platform's screen reader say `text` now (interrupting if
    /// assertive). A system window's announcements must be told apart.
    fn announce(&mut self, _window: &RemoteWindow, _text: &str, _assertive: bool) {}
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
    lossless: Option<Vec<u8>>,
    decoded: Vec<u8>,
}

impl<Dec> Default for WindowVideo<Dec> {
    fn default() -> Self {
        Self { decoder: None, lossless: None, decoded: Vec::new() }
    }
}

pub struct Viewer<D, V: VideoCodec = NoVideo> {
    video_codec: V,
    video: BTreeMap<WindowId, WindowVideo<V::Decoder>>,
    welcomed: bool,
    windows: BTreeMap<WindowId, RemoteWindow>,
    early: BTreeMap<WindowId, Vec<vp::Frame>>,
    /// The highest window id announced (ids increase and aren't reused).
    max_announced: WindowId,
    last_input: u64,
    streams: BTreeMap<AudioStreamId, vp::AudioStart>,
    listening: bool,
    /// Whether the platform's screen reader runs (it gets geometry).
    screen_reader: bool,
    theme: Theme,
    settings: AccessibilitySettings,
    layout: (vp::LayoutRecord, bool),
    decompressor: D,
    scratch: Vec<u8>,
    /// A delta's decompressed rows.
    xor: Vec<u8>,
    pictures: Pictures,
}

/// Picture buffers coming back from the presenter.
#[derive(Default)]
struct Pictures {
    /// Replaced pictures the presenter may still hold.
    retired: Vec<Arc<Vec<u8>>>,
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
            theme: Theme::default(),
            settings: AccessibilitySettings::default(),
            layout: (vp::LayoutRecord::default(), false),
            decompressor,
            scratch: Vec::new(),
            xor: Vec::new(),
            pictures: Pictures::default(),
        }
    }

    /// The first message to send.
    pub fn hello(&self, name: &str) -> ViewerMessage {
        ViewerMessage::Hello { version: VERSION, name: name.to_string() }
    }

    pub fn window(&self, id: WindowId) -> Option<&RemoteWindow> {
        self.windows.get(&id)
    }

    pub fn windows(&self) -> impl Iterator<Item = &RemoteWindow> {
        self.windows.values()
    }

    pub fn handle(&mut self, msg: HostMessage) -> Result<Vec<Effect>, ViewerError> {
        let mut out = Vec::new();
        if !self.welcomed {
            return match msg {
                HostMessage::Welcome { version: VERSION } => {
                    self.welcomed = true;
                    Ok(vec![Effect::Welcomed])
                }
                HostMessage::Welcome { version } => Err(ViewerError::Version(version)),
                // Frames travel on their own streams and can overtake the Welcome.
                HostMessage::Frame(frame) => self.hold(frame).map(|()| Vec::new()),
                _ => Err(ViewerError::NotWelcomed),
            };
        }
        match msg {
            HostMessage::Welcome { .. } => {}
            HostMessage::WindowAdded(added) => {
                let window = added.window;
                self.max_announced = self.max_announced.max(window);
                self.windows.insert(window, RemoteWindow::new(added));
                out.push(Effect::WindowAdded(window));
                for frame in self.early.remove(&window).unwrap_or_default() {
                    self.frame(frame, &mut out)?;
                }
            }
            HostMessage::WindowRemoved { window } => {
                self.early.remove(&window);
                self.video.remove(&window);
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
                if let Some(w) = self.windows.get_mut(&window) {
                    w.a11y.apply(&update).map_err(|error| ViewerError::A11y { window, error })?;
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
                    out.push(Effect::A11yChanged { window, update, input_seq });
                    if self.screen_reader
                        && let Some(nodes) = geometry_wanted(w)
                    {
                        out.push(Effect::Send(ViewerMessage::A11yGeometry { window, nodes }));
                    }
                }
            }
            HostMessage::A11yAnnouncement { window, text, assertive, system } => {
                if self.windows.contains_key(&window) {
                    out.push(Effect::Announce { window, text, assertive, system });
                }
            }
            HostMessage::AudioStart(start) => {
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
            HostMessage::WindowMenuBar { window, menu } => self.change(window, |w| w.menu_bar = menu, &mut out),
            HostMessage::TextField { window, field, input_seq } => {
                let field = field.enabled.then_some((field, input_seq));
                self.change(window, |w| w.text_field = field, &mut out);
            }
            HostMessage::ScrollAreas { window, areas } => self.change(window, |w| w.scroll_areas = areas, &mut out),
            HostMessage::PointerConstraint { window, kind, region } => self.change(window, |w| w.constraint = (kind, region), &mut out),
            HostMessage::ShortcutsInhibited { window, inhibit } => self.change(window, |w| w.inhibit_shortcuts = inhibit, &mut out),
            HostMessage::ShowMenu { window, menu, items, anchor, .. } => {
                if self.windows.contains_key(&window) {
                    out.push(Effect::ShowMenu { window, menu, items, anchor });
                }
            }
            HostMessage::WarpPointer { window, x, y } => out.push(Effect::WarpPointer { window, x, y }),
            HostMessage::FocusWindow { window } => out.push(Effect::FocusWindow(window)),
            HostMessage::DemandsAttention { window } => out.push(Effect::DemandsAttention(window)),
            HostMessage::Theme(theme) => {
                self.theme = *theme;
                out.push(Effect::ThemeChanged);
            }
            HostMessage::AccessibilitySettings(settings) => {
                self.settings = settings;
                out.push(Effect::SettingsChanged);
            }
            HostMessage::Layout { record, authority } => {
                self.layout = (record, authority);
                out.push(Effect::LayoutChanged);
            }
            HostMessage::ClipboardOffered { selection, types } => out.push(Effect::ClipboardOffered { selection, types }),
            HostMessage::ClipboardRequest { request, selection, mime } => out.push(Effect::ClipboardRequest { request, selection, mime }),
            HostMessage::ClipboardContents { request, data } => out.push(Effect::ClipboardContents { request, data }),
            HostMessage::ControlReply(reply) => out.push(Effect::ControlReply(reply)),
            HostMessage::Frame(frame) => {
                if self.windows.contains_key(&frame.window) {
                    self.frame(frame, &mut out)?;
                } else if frame.window <= self.max_announced {
                    // A removed window's frame, still in flight when it went.
                } else {
                    self.hold(frame)?;
                }
            }
        }
        Ok(out)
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

    /// Ask to play audio even when not driving (or stop asking).
    pub fn audio_preference(&self, always: bool) -> ViewerMessage {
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

    /// Where this viewer put a popup, in its parent's logical pixels.
    pub fn popup_placed(&self, window: WindowId, geometry: Rect) -> ViewerMessage {
        ViewerMessage::PopupPlaced { window, geometry }
    }

    /// The pointer constraint was engaged or released (the escape combination).
    pub fn constraint_changed(&self, window: WindowId, active: bool) -> ViewerMessage {
        ViewerMessage::ConstraintChanged { window, active }
    }

    pub fn keyboard_layout(&self, layout: KeyboardLayout) -> ViewerMessage {
        ViewerMessage::KeyboardLayout(layout)
    }

    /// The device's clipboard changed.
    pub fn clipboard_offer(&self, selection: Selection, types: Vec<String>) -> ViewerMessage {
        ViewerMessage::ClipboardOffer { selection, types }
    }

    /// Answers [`Effect::ClipboardRequest`].
    pub fn clipboard_data(&self, request: u32, data: Option<bytes::Bytes>) -> ViewerMessage {
        ViewerMessage::ClipboardData { request, data }
    }

    /// The device pastes the session's selection.
    pub fn clipboard_read(&self, request: u32, selection: Selection, mime: String) -> ViewerMessage {
        ViewerMessage::ClipboardRead { request, selection, mime }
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
    pub fn input(&mut self, window: WindowId, event: InputEvent) -> ViewerMessage {
        self.last_input += 1;
        ViewerMessage::Input(vp::Input { seq: self.last_input, window, event })
    }

    /// The user resized the window (logical size).
    pub fn resize(&mut self, window: WindowId, width: u32, height: u32) -> ViewerMessage {
        if let Some(w) = self.windows.get_mut(&window) {
            (w.width, w.height) = (width, height);
        }
        ViewerMessage::ResizeWindow { window, width, height }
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
        if !active {
            for w in self.windows.values_mut() {
                w.geometry_asked.clear();
            }
        }
        ViewerMessage::ScreenReader { active }
    }

    /// Keeps a frame of a window not yet announced.
    fn hold(&mut self, frame: vp::Frame) -> Result<(), ViewerError> {
        let early = self.early.entry(frame.window).or_default();
        if early.len() == MAX_EARLY_FRAMES {
            return Err(ViewerError::TooEarly(frame.window));
        }
        early.push(frame);
        Ok(())
    }

    fn frame(&mut self, frame: vp::Frame, out: &mut Vec<Effect>) -> Result<(), ViewerError> {
        let Self { windows, video, video_codec, decompressor, scratch, xor, pictures, .. } = self;
        let window = windows.get_mut(&frame.window).expect("caller checked");
        let expected = window.picture.as_ref().map_or(1, |p| p.seq + 1);
        if frame.seq != expected {
            return Err(ViewerError::OutOfOrder { window: frame.window, got: frame.seq, expected });
        }
        let err = |error| ViewerError::Frame { window: frame.window, seq: frame.seq, error };
        let verr = |error| ViewerError::Video { window: frame.window, seq: frame.seq, error };
        let (width, height) = (frame.width, frame.height);
        let stride = width as usize * frame.format.bytes_per_pixel();
        let len = stride * height as usize;
        let same_size = |p: &Picture| (p.width, p.height) == (width, height);
        let state = video.entry(frame.window).or_default();
        let prev = window.picture.take();
        let pixels = match frame.update {
            Update::Keyframe { compression, pixels: data } => {
                state.lossless = None;
                let mut target = pictures.reuse(prev);
                let buf = Arc::get_mut(&mut target).expect("unshared");
                buf.resize(len, 0);
                decompressor.decompress_into(compression, &data, buf).map_err(err)?;
                target
            }
            Update::Delta(d) => {
                let changed: usize = d.rows.iter().map(|r| (r.last.saturating_sub(r.first) + 1) as usize).sum();
                xor.resize(changed * stride, 0);
                decompressor.decompress_into(d.compression, &d.data, xor).map_err(err)?;
                if let Some(mut lossless) = state.lossless.take().filter(|l| l.len() == len) {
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
            Update::Lossy { key, ring, data } => {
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
                    state.decoder = Some((video_codec.decoder(width, height).map_err(verr)?, width, height));
                }
                let (decoder, _, _) = state.decoder.as_mut().expect("made above");
                decoder.decode(&data, &mut state.decoded).map_err(verr)?;
                if state.decoded.len() != len {
                    return Err(err(FrameError::WrongSize { got: state.decoded.len(), expected: len }));
                }
                let mut target = pictures.reuse(prev);
                let buf = Arc::get_mut(&mut target).expect("unshared");
                buf.resize(len, 0);
                video::unpack(&ring, &state.decoded, stride, buf);
                target
            }
            Update::Refresh { first, last, delta: d } => {
                let (Some(lossless), Some(prev)) = (state.lossless.as_mut().filter(|l| l.len() == len), prev.filter(same_size)) else {
                    return Err(err(FrameError::NoReference));
                };
                let changed: usize = d.rows.iter().map(|r| (r.last.saturating_sub(r.first) + 1) as usize).sum();
                xor.resize(changed * stride, 0);
                decompressor.decompress_into(d.compression, &d.data, xor).map_err(err)?;
                apply_delta(lossless, scratch, width, height, &d.zones, &d.rows, xor).map_err(err)?;
                // The lossy picture, with the band's rows made lossless.
                let mut target = pictures.writable(prev.pixels);
                let buf = Arc::get_mut(&mut target).expect("unshared");
                let rows = first as usize * stride..(last as usize + 1) * stride;
                buf[rows.clone()].copy_from_slice(&lossless[rows]);
                if last + 1 == height {
                    state.lossless = None;
                }
                target
            }
        };
        window.picture = Some(Picture { width, height, scale: frame.scale, seq: frame.seq, input_seq: frame.input_seq, pixels });
        out.push(Effect::Send(ViewerMessage::FrameAck { window: frame.window, seq: frame.seq }));
        out.push(Effect::Present(frame.window));
        Ok(())
    }
}

/// How far beyond the window, above and below, text runs get geometry: about
/// a screen, so reading on doesn't wait for it (the geometry tier).
const GEOMETRY_MARGIN_SCREENS: f64 = 1.0;

/// Text runs in view or within a screen of it that have no geometry and
/// weren't asked about yet (marked asked); None if there are none. Runs the
/// tree no longer holds are forgotten.
fn geometry_wanted(w: &mut RemoteWindow) -> Option<Vec<u64>> {
    let tree = &w.a11y;
    w.geometry_asked.retain(|&id| tree.get(id).is_some());
    let height = f64::from(w.height.max(1));
    let (top, bottom) = (-height * GEOMETRY_MARGIN_SCREENS, height * (1.0 + GEOMETRY_MARGIN_SCREENS));
    let wanted: Vec<u64> = tree
        .nodes()
        .filter(|n| n.role == "TextRun" && n.character_widths.is_empty() && !w.geometry_asked.contains(&n.id))
        .filter(|n| n.bounds[1] < bottom && n.bounds[1] + n.bounds[3] > top)
        .map(|n| n.id)
        .take(pw_proto::ap::MAX_GEOMETRY_NODES)
        .collect();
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

    fn welcomed() -> Viewer<Uncompressed> {
        let mut v = Viewer::new(Uncompressed);
        assert_eq!(v.handle(HostMessage::Welcome { version: VERSION }), Ok(vec![Effect::Welcomed]));
        v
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
        send(&mut v, enc.encode_for(&picture(&first), &mut Uncompressed, &FakeVideo, CodecMode::Auto, &PathNow::default(), 0));
        assert_eq!(shown(&v), picture(&first).to_packed());
        // Scrolled by 5 rows with new ones below: too much for the path, so lossy.
        let scrolled: Vec<u8> = (5..45).map(|i| i * 3 + 1).collect();
        let update = enc.encode_for(&picture(&scrolled), &mut Uncompressed, &FakeVideo, CodecMode::Auto, &slow, 1);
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
        send(&mut v, enc.encode_for(&picture(&next), &mut Uncompressed, &FakeVideo, CodecMode::Auto, &PathNow::default(), now));
        assert_eq!(shown(&v), picture(&next).to_packed());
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
        });
        v.handle(frame(2, delta)).unwrap();
        assert_eq!(&v.window(7).unwrap().picture.as_ref().unwrap().pixels[..], &[5, 6, 7, 8, 9, 9, 9, 9]);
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
}
