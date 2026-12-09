//! Desktop mode: the whole session as one desktop in one full-screen native
//! window, laid out by the session layout record (the SDK's scene), instead
//! of each remote window as a native window of its own.
//!
//! - [`DesktopMode`] is the presenter: it keeps every window's latest
//!   picture, composes them into one canvas by the scene (nearest neighbour,
//!   bottom to top) and shows the canvas as a single native window, made full
//!   screen.
//! - [`Canvas::translate`] sits between the native window and the viewer
//!   shell: pointer events go to the window under the pointer (in its own
//!   coordinates), keys to the window last clicked, the canvas's size sizes
//!   the tiled windows, and hiding the canvas hides every window.
//! - While this viewer is the layout's authority (it is while the user
//!   drives it), a new toplevel joins the active workspace's tiles, side by
//!   side (a first window manager policy); popups are placed by their rules
//!   and told to the host. Super+1 to 9 switches workspace, Super+Shift+1 to
//!   9 moves the focused window to one, Super+drag floats a window and moves
//!   it, Super+right-drag resizes it, Super+W closes the focused window,
//!   Super+F makes it fullscreen (or not), Super+arrows move the focus to
//!   the nearest window that way; those keys and clicks go no further. The
//!   record carries the canvas's size.
//! - While another viewer is the authority, this one mirrors it: the layout
//!   is laid out at the authority's screen and scaled to fit the canvas
//!   (letterboxed), so tiles keep the sizes the authority gave windows, and
//!   input is mapped back (draft 30).
//!
//! For screen readers, each placed window's tree is grafted under the
//! canvas's window where the window is drawn (`a11y::Grafts`); actions
//! there go to that window.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use pw_proto::{
    common::{A11yUpdate, Rect, Selection, WindowRole},
    vp::{self, LayoutRecord, WindowId, layout_node::Node},
};
use pw_viewer_sdk::{
    Presenter, RemoteWindow, UiEvent,
    desktop::{self, Placed},
    magnify::{self, Magnifier},
    osk::{self, Keyboard},
};
use tokio::sync::mpsc::UnboundedSender;

use crate::{Command, DesktopPresenter, NewNative, Shown, Sink};

/// The canvas's own window number (no session window has it).
pub const CANVAS: WindowId = u64::MAX;
/// The on-screen keyboard's, for its accessibility tree under the canvas
/// (grafts want small ids; the host counts its windows from 1, and won't
/// reach this).
const OSK: WindowId = 1 << 48;

/// The canvas's size before the desktop gives it one.
const START_SIZE: (u32, u32) = (1280, 800);

/// A window as the canvas knows it.
struct Known {
    info: desktop::Shown,
    picture: Option<(u32, u32, Arc<Vec<u8>>)>,
    /// The states last given the window (draft 34), and the scale (draft 35).
    states: pw_proto::common::WindowStates,
    scale: f64,
}

/// What the presenter and the input translator share.
pub struct Canvas {
    /// Bound: one per session window (the viewer SDK's limit).
    windows: BTreeMap<WindowId, Known>,
    layout: LayoutRecord,
    authority: bool,
    /// Logical size.
    size: (u32, u32),
    /// The desktop's buffer pixels per logical pixel where the canvas is
    /// shown: what the canvas is composed at, and what windows are told to
    /// draw at (draft 35; more while magnified, to stay sharp).
    desk_scale: f64,
    /// The magnifier (decision 18): its setting, and its view of the
    /// canvas, which places, composing and input go through.
    magnify: f64,
    magnifier: Magnifier,
    /// The caret and focus last followed, so only their moves move the
    /// view: (window, caret rectangle) and (window, focused node).
    followed_caret: Option<(WindowId, [f64; 4])>,
    followed_focus: Option<(WindowId, u64)>,
    /// The pointer on the canvas as the desktop gives it (None: off it),
    /// so a view moved under it tells the app where it is now.
    native_pointer: Option<(f64, f64)>,
    /// Where composed canvases go (the backend), and the colour filter
    /// they're painted through; none in tests.
    sink: Option<Sink>,
    filter: Option<pw_viewer_sdk::visual::Filter>,
    /// The cursor size last told the backend (outer None: none yet).
    cursor_size: Option<Option<f64>>,
    /// The on-screen keyboard while the setting's on, shown in a panel
    /// across the canvas's foot (the layout gets the screen above it),
    /// whether the pointer is over it, and the fonts its labels are in.
    osk: Option<Keyboard>,
    over_osk: bool,
    fonts: Option<crate::echo::Fonts>,
    /// Bound: one entry per window shown.
    scene: Vec<Placed>,
    /// The window under the pointer, and the one keys go to.
    pointer: Option<WindowId>,
    focus: Option<WindowId>,
    /// Whether the desktop gave the canvas the keyboard, and the window
    /// last told it has it (draft 37): the one keys go to, while the
    /// canvas has the keyboard.
    canvas_focused: bool,
    told_focus: Option<WindowId>,
    /// Window management (as the authority): where the pointer is on the
    /// canvas, whether Super is held, a move or resize under way, and the
    /// keys whose presses it took (their releases are taken too).
    at: (f64, f64),
    super_held: bool,
    drag: Option<Drag>,
    /// Bound: SWALLOWED; the oldest goes past it.
    swallowed: Vec<String>,
    shell: UnboundedSender<UiEvent>,
    /// Two composed canvases, kept so a window's new picture recomposes
    /// only its place: the one shown last (which the backend may still be
    /// drawing from) and the other, composed into next.
    buffers: [Composed; 2],
    current: usize,
}

/// A composed canvas and what it hasn't caught up with yet.
struct Composed {
    /// Bound: one canvas picture (its size the desktop's).
    pixels: Arc<Vec<u8>>,
    /// Its size in buffer pixels.
    size: (u32, u32),
    /// Bound: STALE_RECTS; past it, the whole canvas is recomposed instead.
    /// Places composed into the other canvas since this one was (None: all).
    stale: Option<Vec<(i64, i64, i64, i64)>>,
}

/// Places a canvas may fall behind by before it's composed whole instead.
const STALE_RECTS: usize = 16;

impl Default for Composed {
    fn default() -> Self {
        Composed { pixels: Arc::new(Vec::new()), size: (0, 0), stale: None }
    }
}

/// A window being moved (or resized) with the pointer.
#[derive(Clone, Copy, Debug)]
struct Drag {
    window: WindowId,
    resize: bool,
    from: (f64, f64),
    rect: Rect,
}

/// Keys window management took, remembered for their releases, at most.
const SWALLOWED: usize = 8;
/// The smallest a window is resized to, in logical pixels.
const MIN_SIZE: f64 = 50.0;

/// The canvas, shared by [`DesktopMode`] and the translator.
pub type Shared = Arc<Mutex<Canvas>>;

/// A canvas whose window-level events (sizes, the layout, popup places) go
/// to the viewer shell through `shell`.
pub fn canvas(shell: UnboundedSender<UiEvent>) -> Shared {
    Arc::new(Mutex::new(Canvas {
        windows: BTreeMap::new(),
        layout: LayoutRecord::default(),
        authority: false,
        size: START_SIZE,
        desk_scale: 1.0,
        magnify: 0.0,
        magnifier: Magnifier::default(),
        followed_caret: None,
        followed_focus: None,
        native_pointer: None,
        sink: None,
        filter: None,
        cursor_size: None,
        osk: None,
        over_osk: false,
        fonts: None,
        scene: Vec::new(),
        pointer: None,
        focus: None,
        canvas_focused: false,
        told_focus: None,
        at: (0.0, 0.0),
        super_held: false,
        drag: None,
        swallowed: Vec::new(),
        shell,
        buffers: Default::default(),
        current: 0,
    }))
}

impl Canvas {
    /// Where translated events go: the viewer shell.
    pub fn shell(&self) -> UnboundedSender<UiEvent> {
        self.shell.clone()
    }

    /// Whether it mirrors another viewer's layout at that viewer's screen.
    fn mirroring(&self) -> bool {
        !self.authority && self.layout.screen_width > 0.0 && self.layout.screen_height > 0.0
    }

    /// The screen the layout is laid out at (logical pixels), and how that
    /// maps onto the canvas: scale, then offset. The canvas's own when it
    /// doesn't mirror; else the authority's, scaled to fit and centred.
    fn view(&self) -> ((f64, f64), f64, (f64, f64)) {
        let own = self.screen();
        if !self.mirroring() {
            return (own, 1.0, (0.0, 0.0));
        }
        let screen = (self.layout.screen_width, self.layout.screen_height);
        let f = (own.0 / screen.0).min(own.1 / screen.1);
        (screen, f, ((own.0 - screen.0 * f) / 2.0, (own.1 - screen.1 * f) / 2.0))
    }

    /// A point on the canvas as a point of the layout.
    fn to_layout(&self, x: f64, y: f64) -> (f64, f64) {
        let (x, y) = self.magnifier.view().unshown(x, y);
        let (_, f, (ox, oy)) = self.view();
        ((x - ox) / f, (y - oy) / f)
    }

    fn rescene(&mut self) {
        let shown: Vec<desktop::Shown> = self.windows.values().map(|k| k.info.clone()).collect();
        let (screen, _, _) = self.view();
        self.scene = desktop::scene(&self.layout, &shown, screen);
        // A window come or gone may change which has the keyboard.
        for event in self.tell_focus() {
            let _ = self.shell.send(event);
        }
        // A mirror asks nothing of windows: the authority sizes and places them.
        if self.mirroring() {
            return;
        }
        // Tiled windows take their tile's size, the workspace's fullscreen
        // window the screen's (and is told so); popups tell the host where they went.
        let active = self.layout.active_workspace;
        let fullscreen = self.layout.workspaces.iter().find(|ws| ws.id == active).map_or(0, |ws| ws.fullscreen);
        for p in &self.scene {
            let Some(k) = self.windows.get_mut(&p.id) else { continue };
            let (w, h) = (p.rect.width.round().max(1.0) as u32, p.rect.height.round().max(1.0) as u32);
            let states = pw_proto::common::WindowStates { fullscreen: p.id == fullscreen, maximized: false };
            let size = if p.tiled { (w, h) } else { (k.info.width, k.info.height) };
            // Magnified, windows draw at more than the desktop's scale, so
            // zoomed text stays sharp (within a budget).
            let scale = magnify::sharp_scale(self.desk_scale, self.magnifier.view().zoom, size);
            if (p.tiled && (k.info.width, k.info.height) != (w, h)) || k.states != states || k.scale != scale {
                (k.states, k.scale) = (states, scale);
                let _ = self.shell.send(UiEvent::Resize { window: p.id, width: size.0, height: size.1, scale, states });
            }
            if matches!(k.info.role, WindowRole::Popup | WindowRole::Tooltip)
                && let Some(parent) = self.scene.iter().find(|q| q.id == k.info.parent)
            {
                let geometry = Rect { x: p.rect.x - parent.rect.x, y: p.rect.y - parent.rect.y, ..p.rect };
                let _ = self.shell.send(UiEvent::PopupPlaced { window: p.id, geometry });
            }
        }
    }

    /// The canvas's size in buffer pixels.
    fn buffer_size(&self) -> (u32, u32) {
        let w = (f64::from(self.size.0) * self.desk_scale).round() as u32;
        let h = (f64::from(self.size.1) * self.desk_scale).round() as u32;
        (w.max(1), h.max(1))
    }

    /// Where a placed window lands, in buffer pixels: x, y, width, height.
    fn place(&self, p: &Placed) -> (i64, i64, i64, i64) {
        let r = self.on_canvas(p.rect);
        let s = self.desk_scale;
        let (x, y) = ((r.x * s).round() as i64, (r.y * s).round() as i64);
        (x, y, (r.width * s).round().max(1.0) as i64, (r.height * s).round().max(1.0) as i64)
    }

    /// A rectangle of the layout on the canvas, in logical pixels: where
    /// it's shown, through the magnifier.
    fn on_canvas(&self, r: Rect) -> Rect {
        self.magnifier.view().shown_rect(self.on_screen(r))
    }

    /// A rectangle of the layout on the canvas unmagnified (the screen the
    /// magnifier views).
    fn on_screen(&self, r: Rect) -> Rect {
        let (_, f, (ox, oy)) = self.view();
        Rect { x: ox + r.x * f, y: oy + r.y * f, width: r.width * f, height: r.height * f }
    }

    /// The canvas less the on-screen keyboard's panel: the screen windows
    /// are laid out on and the magnifier views (logical pixels).
    fn screen(&self) -> (f64, f64) {
        let (w, h) = (f64::from(self.size.0), f64::from(self.size.1));
        (w, h - self.panel_height())
    }

    fn panel_height(&self) -> f64 {
        let (w, h) = (f64::from(self.size.0), f64::from(self.size.1));
        if self.osk.is_some() { osk::panel_height(w, h) } else { 0.0 }
    }

    /// The keyboard's panel in buffer pixels: x, y, width, height.
    fn panel_place(&self) -> (i64, i64, i64, i64) {
        let s = self.desk_scale;
        let top = (self.screen().1 * s).round() as i64;
        let (w, h) = self.buffer_size();
        (0, top, i64::from(w), i64::from(h) - top)
    }

    /// The on-screen keyboard setting: shown or hidden, and the screen
    /// above it laid out again. Whether it changed.
    fn set_osk(&mut self, on: bool) -> bool {
        if on == self.osk.is_some() {
            return false;
        }
        self.osk = on.then(Keyboard::default);
        self.over_osk = false;
        self.magnifier.set(self.magnify, self.screen());
        true
    }

    /// The events a key of the keyboard gave, for the window keys go to.
    fn keyed(&self, events: Vec<pw_proto::common::InputEvent>) -> Vec<UiEvent> {
        let target = self.focus.filter(|f| self.windows.contains_key(f)).or_else(|| self.scene.last().map(|p| p.id));
        target.map_or_else(Vec::new, |window| events.into_iter().map(|event| UiEvent::Input { window, event }).collect())
    }

    /// The keyboard's panel again, and its tree (a key lit, or labels shifted).
    fn redraw_osk(&mut self) {
        let shown = self.compose_window_rect(self.panel_place());
        if let Some(sink) = &self.sink {
            sink.send(Command::Present(CANVAS, Shown { filter: self.filter, ..shown }));
            if let Some(kb) = &self.osk {
                let (w, h) = (f64::from(self.size.0), self.panel_height());
                sink.send(Command::GraftA11y(CANVAS, OSK, kb.tree(w, h)));
            }
        }
    }

    /// The magnifier setting, or the canvas's size, changed: windows are
    /// asked for their new sharp scales. Whether the view changed.
    fn magnify(&mut self, setting: f64) -> bool {
        self.magnify = setting;
        let moved = self.magnifier.set(setting, self.screen());
        if moved {
            self.rescene();
        }
        moved
    }

    /// Window `id`'s text caret is at `r` (its logical pixels; None: no
    /// text field): magnified, a caret that moved is pushed into view.
    /// Whether the view moved.
    fn caret_moved(&mut self, id: WindowId, r: Option<Rect>) -> bool {
        let Some(r) = r.filter(|_| self.magnifier.magnifying()) else { return false };
        let key = (id, [r.x, r.y, r.width, r.height]);
        if self.followed_caret.replace(key) == Some(key) {
            return false;
        }
        self.follow(id, r)
    }

    /// Window `id`'s accessibility focus is node `focus` (0: none), with
    /// these bounds: magnified, a focus that moved is pushed into view.
    /// Whether the view moved.
    fn focus_moved(&mut self, id: WindowId, focus: u64, bounds: Option<[f64; 4]>) -> bool {
        let Some([x, y, width, height]) = bounds.filter(|_| self.magnifier.magnifying() && focus != 0) else { return false };
        if self.followed_focus.replace((id, focus)) == Some((id, focus)) {
            return false;
        }
        self.follow(id, Rect { x, y, width, height })
    }

    /// Pushes `r` (logical pixels of window `id`) into the magnifier's view,
    /// if the window is placed. Whether the view moved.
    fn follow(&mut self, id: WindowId, r: Rect) -> bool {
        let Some(p) = self.scene.iter().find(|p| p.id == id) else { return false };
        let Some(k) = self.windows.get(&id) else { return false };
        // The window may be drawn at other than its size (a tile it hasn't taken yet).
        let (sx, sy) = (p.rect.width / f64::from(k.info.width.max(1)), p.rect.height / f64::from(k.info.height.max(1)));
        let r = Rect { x: p.rect.x + r.x * sx, y: p.rect.y + r.y * sy, width: r.width * sx, height: r.height * sy };
        let r = self.on_screen(r);
        let moved = self.magnifier.show(r);
        // The pointer, unmoved, is over another place now: the window under
        // it hears so, as though it had moved there, so a click goes where
        // it shows.
        if moved && let Some((x, y)) = self.native_pointer {
            let (x, y) = self.to_layout(x, y);
            self.at = (x, y);
            for e in self.pointer_at(x, y) {
                let _ = self.shell.send(e);
            }
        }
        moved
    }

    /// The pointer at layout point `(x, y)`: leaving the window it was over
    /// for the one there, in that window's coordinates.
    fn pointer_at(&mut self, x: f64, y: f64) -> Vec<UiEvent> {
        use pw_proto::common::InputEvent as E;
        let mut out = Vec::new();
        let under = desktop::hit(&self.scene, x, y);
        if let Some(last) = self.pointer.filter(|&l| Some(l) != under.map(|u| u.0)) {
            out.push(UiEvent::Input { window: last, event: E::PointerLeave });
        }
        self.pointer = under.map(|u| u.0);
        if let Some((window, x, y)) = under {
            out.push(UiEvent::Input { window, event: E::PointerMotion { x, y } });
        }
        out
    }

    /// Lays out (if asked), composes and shows the canvas, with where each
    /// window is for screen readers.
    fn redraw(&mut self, relayout: bool) {
        if relayout {
            self.manage();
            self.rescene();
        }
        let shown = self.compose();
        let places = self
            .scene
            .iter()
            .filter_map(|p| {
                let k = self.windows.get(&p.id)?;
                let r = self.on_canvas(p.rect);
                Some(crate::a11y::Place {
                    window: p.id,
                    rect: [r.x, r.y, r.width, r.height],
                    size: (f64::from(k.info.width), f64::from(k.info.height)),
                })
            })
            .chain(self.osk.map(|_| {
                let (w, top, h) = (f64::from(self.size.0), self.screen().1, self.panel_height());
                crate::a11y::Place { window: OSK, rect: [0.0, top, w, h], size: (w, h) }
            }))
            .collect();
        if let Some(sink) = &self.sink {
            sink.send(Command::Present(CANVAS, Shown { filter: self.filter, ..shown }));
            sink.send(Command::GraftPlaces(CANVAS, places, self.focus.unwrap_or(0)));
        }
    }

    /// The on-screen keyboard's part of the canvas's events: the pointer
    /// over its panel (the window under it left), presses and releases on
    /// its keys, and its buttons' clicks from assistive technology. None:
    /// not the keyboard's.
    fn osk_input(&mut self, event: &UiEvent) -> Option<Vec<UiEvent>> {
        use pw_proto::common::{A11yAction, InputEvent as E};
        let mut kb = self.osk?;
        let ((width, top), height) = (self.screen(), self.panel_height());
        let events = match event {
            UiEvent::Input { window: CANVAS, event: E::PointerMotion { x, y } } => {
                if *y < top {
                    self.over_osk = false;
                    return None;
                }
                self.native_pointer = Some((*x, *y));
                let mut out = Vec::new();
                if !std::mem::replace(&mut self.over_osk, true)
                    && let Some(window) = self.pointer.take()
                {
                    out.push(UiEvent::Input { window, event: E::PointerLeave });
                }
                return Some(out);
            }
            // A key down is let go wherever the pointer comes up.
            UiEvent::Input { window: CANVAS, event: E::PointerButton { button: 0, pressed } }
                if self.over_osk || (!pressed && kb.holding()) =>
            {
                let (x, y) = self.native_pointer?;
                match (pressed, Keyboard::hit(width, height, x, y - top)) {
                    (true, Some((row, col))) => kb.press(row, col),
                    (true, None) => return Some(Vec::new()),
                    (false, _) => kb.release(),
                }
            }
            UiEvent::Input { window: CANVAS, event: E::PointerButton { .. } | E::Scroll { .. } } if self.over_osk => {
                return Some(Vec::new());
            }
            UiEvent::A11yAction { window: OSK, action: A11yAction::Click { node } } => match Keyboard::key_of(*node) {
                Some((row, col)) => {
                    let mut events = kb.press(row, col);
                    events.extend(kb.release());
                    events
                }
                None => return Some(Vec::new()),
            },
            UiEvent::A11yAction { window: OSK, .. } => return Some(Vec::new()),
            _ => return None,
        };
        self.osk = Some(kb);
        self.redraw_osk();
        Some(self.keyed(events))
    }

    /// A window's new picture, in its place on the canvas.
    fn redraw_window(&mut self, id: WindowId) {
        let shown = self.compose_window(id);
        if let Some(sink) = &self.sink {
            sink.send(Command::Present(CANVAS, Shown { filter: self.filter, ..shown }));
        }
    }

    /// The whole canvas: every placed window's picture in its place, bottom
    /// to top.
    fn compose(&mut self) -> Shown {
        self.compose_into(None)
    }

    /// After window `id`'s new picture: only its place is recomposed (the
    /// windows it overlaps redrawn there, in order); the whole canvas if
    /// the size changed or it isn't placed.
    fn compose_window(&mut self, id: WindowId) -> Shown {
        let rect = self.scene.iter().find(|p| p.id == id).map(|p| self.place(p));
        self.compose_into(rect)
    }

    /// Only `rect` (buffer pixels) recomposed.
    fn compose_window_rect(&mut self, rect: (i64, i64, i64, i64)) -> Shown {
        self.compose_into(Some(rect))
    }

    /// Composes `changed` (None: everything) into the canvas not shown last,
    /// with what it missed meanwhile, and shows it; the other then has
    /// `changed` to catch up on.
    fn compose_into(&mut self, changed: Option<(i64, i64, i64, i64)>) -> Shown {
        let size = self.buffer_size();
        let next = 1 - self.current;
        let mut todo = match (&self.buffers[next].stale, changed) {
            (Some(stale), Some(rect)) if self.buffers[next].size == size => {
                let mut todo = stale.clone();
                todo.push(rect);
                Some(todo)
            }
            _ => None,
        };
        if todo.as_ref().is_some_and(|t| t.len() > STALE_RECTS) {
            todo = None;
        }
        match todo {
            Some(rects) => {
                for rect in rects {
                    self.recompose(next, Some(rect), size);
                }
            }
            None => self.recompose(next, None, size),
        }
        self.buffers[next].stale = Some(Vec::new());
        let other = &mut self.buffers[self.current];
        other.stale = match (other.stale.take(), changed) {
            (Some(mut stale), Some(rect)) => {
                stale.push(rect);
                Some(stale)
            }
            _ => None,
        };
        self.current = next;
        let b = &self.buffers[next];
        // What differs from the canvas shown before: the place that changed.
        let damage = changed.filter(|_| size == self.buffers[1 - next].size).map(|(x, y, w, h)| {
            let (x0, y0) = (x.clamp(0, i64::from(size.0)), y.clamp(0, i64::from(size.1)));
            let (x1, y1) = ((x + w).clamp(0, i64::from(size.0)), (y + h).clamp(0, i64::from(size.1)));
            [x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32]
        });
        Shown {
            width: b.size.0,
            height: b.size.1,
            scale: self.desk_scale,
            pixels: b.pixels.clone(),
            text: None,
            scroll: None,
            damage,
            filter: None,
        }
    }

    /// Composes canvas `buffer` within `clip` (buffer pixels; None: all of it).
    fn recompose(&mut self, buffer: usize, clip: Option<(i64, i64, i64, i64)>, (width, height): (u32, u32)) {
        let fresh = (width, height) != self.buffers[buffer].size;
        let clip = if fresh { None } else { clip };
        let (cx0, cy0, cx1, cy1) = match clip {
            Some((x, y, w, h)) => (x.max(0), y.max(0), (x + w).min(i64::from(width)), (y + h).min(i64::from(height))),
            None => (0, 0, i64::from(width), i64::from(height)),
        };
        if cx0 >= cx1 || cy0 >= cy1 {
            return;
        }
        let places: Vec<(WindowId, (i64, i64, i64, i64))> = self.scene.iter().map(|p| (p.id, self.place(p))).collect();
        let keyboard = self.osk.map(|kb| (kb, self.panel_place(), self.fonts.clone()));
        let scale = self.desk_scale;
        let target = &mut self.buffers[buffer];
        // Ours alone unless the backend still holds it from two pictures ago
        // (then it's copied, and still correct).
        let pixels = Arc::make_mut(&mut target.pixels);
        if fresh {
            pixels.clear();
            pixels.resize((width * height * 4) as usize, 0x20);
            target.size = (width, height);
        } else {
            for y in cy0..cy1 {
                pixels[(y as usize * width as usize + cx0 as usize) * 4..][..(cx1 - cx0) as usize * 4].fill(0x20);
            }
        }
        for (id, (x0, y0, dw, dh)) in places {
            let Some((pw, ph, src)) = self.windows.get(&id).and_then(|k| k.picture.as_ref()) else { continue };
            // This window's part of the clip.
            let (ox0, oy0, ox1, oy1) = (x0.max(cx0), y0.max(cy0), (x0 + dw).min(cx1), (y0 + dh).min(cy1));
            if ox0 >= ox1 || oy0 >= oy1 {
                continue;
            }
            for y in oy0..oy1 {
                let sy = (((y - y0) * i64::from(*ph)) / dh) as usize;
                let src_row = &src[sy * *pw as usize * 4..][..*pw as usize * 4];
                let dst_row = &mut pixels[y as usize * width as usize * 4..][..width as usize * 4];
                for x in ox0..ox1 {
                    let sx = (((x - x0) * i64::from(*pw)) / dw) as usize;
                    dst_row[x as usize * 4..][..4].copy_from_slice(&src_row[sx * 4..][..4]);
                }
            }
        }
        // The keyboard over the windows' feet.
        if let Some((kb, place, fonts)) = keyboard {
            paint_keyboard(pixels, width as usize, &kb, place, (cx0, cy0, cx1, cy1), scale, fonts.as_ref());
        }
    }

    /// As the layout's authority: toplevels the layout doesn't hold join the
    /// active workspace's tiles, side by side. Sent to the host if changed.
    fn manage(&mut self) {
        if !self.authority {
            return;
        }
        let mut record = self.layout.clone();
        if record.workspaces.is_empty() {
            record.workspaces.push(vp::Workspace { id: 1, name: "1".into(), tiles: None, floating: Vec::new(), fullscreen: 0 });
            record.active_workspace = 1;
        }
        let held = |r: &LayoutRecord, id: WindowId| {
            r.workspaces.iter().any(|ws| ws.floating.iter().any(|f| f.window == id) || tiles_hold(ws.tiles.as_ref(), id))
        };
        let new: Vec<WindowId> = self
            .windows
            .values()
            .filter(|k| k.info.parent == 0 && k.info.role == WindowRole::Toplevel)
            .map(|k| k.info.id)
            .filter(|&id| !held(&record, id))
            .collect();
        let active = record.active_workspace;
        if let Some(ws) = record.workspaces.iter_mut().find(|w| w.id == active) {
            for id in new {
                add_tile(ws, id);
            }
        }
        // The layout says what screen it's laid out at, for mirrors.
        (record.screen_width, record.screen_height) = self.screen();
        if record != self.layout {
            self.layout = record.clone();
            let _ = self.shell.send(UiEvent::SetLayout(record));
        }
    }

    /// Window management's keys and drags; true when it took the event.
    fn manage_input(&mut self, event: &pw_proto::common::InputEvent) -> bool {
        use pw_proto::common::{InputEvent as E, Modifiers};
        match event {
            E::Key(k) => {
                // Super itself, or the modifiers other keys carry.
                self.super_held = if k.code.starts_with("Meta") { k.pressed } else { k.modifiers.contains(Modifiers::META) };
                if !k.pressed {
                    if let Some(i) = self.swallowed.iter().position(|c| *c == k.code) {
                        self.swallowed.remove(i);
                        return true;
                    }
                    return false;
                }
                if !(self.super_held && self.authority) {
                    return false;
                }
                let digit = k.code.strip_prefix("Digit").and_then(|d| d.parse::<u32>().ok()).filter(|d| (1..=9).contains(d));
                let focus = self.focus.filter(|f| self.windows.contains_key(f));
                match (digit, k.code.as_str()) {
                    (Some(n), _) if k.modifiers.contains(Modifiers::SHIFT) => {
                        if let Some(w) = focus {
                            self.send_to_workspace(w, n);
                        }
                    }
                    (Some(n), _) => self.switch_workspace(n),
                    (None, "KeyW") => {
                        if let Some(window) = focus {
                            let _ = self.shell.send(UiEvent::Close { window });
                        }
                    }
                    (None, "KeyF") => {
                        if let Some(window) = focus.filter(|w| self.windows.get(w).is_some_and(|k| k.info.parent == 0)) {
                            self.toggle_fullscreen(window);
                        }
                    }
                    (None, arrow @ ("ArrowLeft" | "ArrowRight" | "ArrowUp" | "ArrowDown")) => self.move_focus(arrow),
                    _ => return false,
                }
                if self.swallowed.len() == SWALLOWED {
                    self.swallowed.remove(0);
                }
                self.swallowed.push(k.code.clone());
                true
            }
            E::PointerMotion { x, y } => {
                self.at = (*x, *y);
                let Some(d) = self.drag else { return false };
                let (dx, dy) = (x - d.from.0, y - d.from.1);
                let rect = if d.resize {
                    Rect { width: (d.rect.width + dx).max(MIN_SIZE), height: (d.rect.height + dy).max(MIN_SIZE), ..d.rect }
                } else {
                    Rect { x: d.rect.x + dx, y: d.rect.y + dy, ..d.rect }
                };
                self.set_floating(d.window, rect);
                true
            }
            E::PointerButton { button, pressed } if *button == 0 || *button == 2 => {
                if !pressed {
                    return self.drag.take().is_some();
                }
                if !self.super_held || !self.authority {
                    return false;
                }
                let Some((window, _, _)) = desktop::hit(&self.scene, self.at.0, self.at.1) else { return false };
                // A child moves with its toplevel: only toplevels are dragged.
                let Some(k) = self.windows.get(&window).filter(|k| k.info.parent == 0) else { return false };
                let Some(placed) = self.scene.iter().find(|p| p.id == k.info.id) else { return false };
                self.drag = Some(Drag { window, resize: *button == 2, from: self.at, rect: placed.rect });
                self.focus = Some(window);
                self.set_floating(window, placed.rect);
                true
            }
            _ => false,
        }
    }

    /// Makes `window` its workspace's fullscreen window (`on`), or no longer
    /// (an app asked, draft 34); only the layout's authority writes it.
    pub fn set_fullscreen(&mut self, window: WindowId, on: bool) {
        let active = self.layout.active_workspace;
        let now = self.layout.workspaces.iter().find(|w| w.id == active).is_some_and(|ws| ws.fullscreen == window);
        if self.authority && now != on {
            self.toggle_fullscreen(window);
        }
    }

    /// Makes `window` its workspace's fullscreen window, or no longer.
    fn toggle_fullscreen(&mut self, window: WindowId) {
        let mut record = self.layout.clone();
        let active = record.active_workspace;
        if let Some(ws) = record.workspaces.iter_mut().find(|w| w.id == active) {
            ws.fullscreen = if ws.fullscreen == window { 0 } else { window };
        }
        record.focus = window;
        self.publish(record);
    }

    /// The focus to the nearest toplevel shown in the arrow's direction
    /// (from the focused window's centre to theirs), if there's one.
    fn move_focus(&mut self, arrow: &str) {
        let centre = |r: &Rect| (r.x + r.width / 2.0, r.y + r.height / 2.0);
        let toplevel = |id: &WindowId| self.windows.get(id).is_some_and(|k| k.info.parent == 0);
        let Some(from) = self.focus.and_then(|f| self.scene.iter().find(|p| p.id == f)).map(|p| centre(&p.rect)) else {
            if let Some(p) = self.scene.iter().rev().find(|p| toplevel(&p.id)) {
                self.focus = Some(p.id);
            }
            return;
        };
        let best = self
            .scene
            .iter()
            .filter(|p| Some(p.id) != self.focus && toplevel(&p.id))
            .filter_map(|p| {
                let (x, y) = centre(&p.rect);
                let (dx, dy) = (x - from.0, y - from.1);
                let (along, across) = match arrow {
                    "ArrowLeft" => (-dx, dy),
                    "ArrowRight" => (dx, dy),
                    "ArrowUp" => (-dy, dx),
                    _ => (dy, dx),
                };
                (along > 0.0).then_some((along + across.abs() * 2.0, p.id))
            })
            .min_by(|a, b| a.0.total_cmp(&b.0));
        if let Some((_, window)) = best {
            self.focus = Some(window);
            let mut record = self.layout.clone();
            record.focus = window;
            self.publish(record);
        }
    }

    /// Shows workspace `n` (made if it's new), and tells the host.
    fn switch_workspace(&mut self, n: u32) {
        let mut record = self.layout.clone();
        if !record.workspaces.iter().any(|w| w.id == n) {
            record.workspaces.push(vp::Workspace { id: n, name: n.to_string(), tiles: None, floating: Vec::new(), fullscreen: 0 });
        }
        record.active_workspace = n;
        self.publish(record);
    }

    /// Moves `window` to workspace `n`'s tiles.
    fn send_to_workspace(&mut self, window: WindowId, n: u32) {
        let mut record = self.layout.clone();
        unplace(&mut record, window);
        if !record.workspaces.iter().any(|w| w.id == n) {
            record.workspaces.push(vp::Workspace { id: n, name: n.to_string(), tiles: None, floating: Vec::new(), fullscreen: 0 });
        }
        if let Some(ws) = record.workspaces.iter_mut().find(|w| w.id == n) {
            add_tile(ws, window);
        }
        self.publish(record);
    }

    /// Floats `window` at `rect` on the active workspace.
    fn set_floating(&mut self, window: WindowId, rect: Rect) {
        let mut record = self.layout.clone();
        let active = record.active_workspace;
        unplace(&mut record, window);
        if let Some(ws) = record.workspaces.iter_mut().find(|w| w.id == active).or(None) {
            ws.floating.push(vp::FloatingWindow { window, rect: Some(rect) });
        }
        record.focus = window;
        self.publish(record);
    }

    /// A new layout: laid out here at once, and sent to the host.
    fn publish(&mut self, mut record: LayoutRecord) {
        (record.screen_width, record.screen_height) = self.screen();
        if record != self.layout {
            self.layout = record.clone();
            self.rescene();
            let _ = self.shell.send(UiEvent::SetLayout(record));
        }
    }

    /// The native window's events, as the session's windows' (see the module docs).
    pub fn translate(&mut self, event: UiEvent) -> Vec<UiEvent> {
        let mut out = self.translate_event(event);
        out.extend(self.tell_focus());
        out
    }

    /// The window keys go to, if the canvas has the keyboard.
    fn keyboard_window(&self) -> Option<WindowId> {
        let target = self.focus.filter(|f| self.windows.contains_key(f)).or_else(|| self.scene.last().map(|p| p.id));
        target.filter(|_| self.canvas_focused)
    }

    /// Tells the window that lost the keyboard and the one that has it now
    /// (draft 37), when that changed: a click, Super+arrows, or the desktop
    /// focusing the canvas or something else.
    fn tell_focus(&mut self) -> Vec<UiEvent> {
        use pw_proto::common::InputEvent as E;
        let now = self.keyboard_window();
        if now == self.told_focus {
            return Vec::new();
        }
        let gone = self.told_focus.filter(|w| self.windows.contains_key(w));
        self.told_focus = now;
        let lost = gone.map(|window| UiEvent::Input { window, event: E::KeyboardFocus { focused: false } });
        let got = now.map(|window| UiEvent::Input { window, event: E::KeyboardFocus { focused: true } });
        lost.into_iter().chain(got).collect()
    }

    fn translate_event(&mut self, event: UiEvent) -> Vec<UiEvent> {
        use pw_proto::common::InputEvent as E;
        if let Some(out) = self.osk_input(&event) {
            return out;
        }
        // The pointer on the canvas, as a point of the layout (a mirror's is
        // scaled; magnified, the view follows the pointer first).
        let event = match event {
            UiEvent::Input { window: CANVAS, event: E::PointerMotion { x, y } } => {
                self.native_pointer = Some((x, y));
                if self.magnifier.magnifying() && self.magnifier.pointer(x, y) {
                    self.redraw(false);
                }
                let (x, y) = self.to_layout(x, y);
                UiEvent::Input { window: CANVAS, event: E::PointerMotion { x, y } }
            }
            other => other,
        };
        if let UiEvent::Input { window: CANVAS, event } = &event
            && self.manage_input(event)
        {
            return Vec::new();
        }
        match event {
            UiEvent::Input { window: CANVAS, event } => match event {
                E::PointerMotion { x, y } => self.pointer_at(x, y),
                E::PointerButton { button, pressed } => {
                    if pressed {
                        // The window clicked takes the keys: its toplevel, unless it's a popup.
                        self.focus = self.pointer;
                    }
                    self.pointer.map(|window| UiEvent::Input { window, event: E::PointerButton { button, pressed } }).into_iter().collect()
                }
                E::PointerLeave => {
                    self.native_pointer = None;
                    self.pointer.take().map(|window| UiEvent::Input { window, event: E::PointerLeave }).into_iter().collect()
                }
                event @ (E::Scroll { .. } | E::PointerRelative { .. }) => {
                    self.pointer.map(|window| UiEvent::Input { window, event }).into_iter().collect()
                }
                // The canvas's own focus: the window keys go to hears it.
                E::KeyboardFocus { focused } => {
                    self.canvas_focused = focused;
                    Vec::new()
                }
                event => {
                    let target = self.focus.filter(|f| self.windows.contains_key(f)).or_else(|| self.scene.last().map(|p| p.id));
                    target.map(|window| UiEvent::Input { window, event }).into_iter().collect()
                }
            },
            UiEvent::Resize { window: CANVAS, width, height, scale, .. } => {
                self.size = (width.max(1), height.max(1));
                self.desk_scale = scale;
                self.magnifier.set(self.magnify, self.screen());
                // As the authority, the layout says its new screen.
                self.manage();
                self.rescene();
                Vec::new()
            }
            UiEvent::WindowShown { window: CANVAS, shown } => vec![UiEvent::WindowShown { window: 0, shown }],
            UiEvent::Close { window: CANVAS } | UiEvent::PopupPlaced { window: CANVAS, .. } => Vec::new(),
            other => vec![other],
        }
    }
}

/// The on-screen keyboard's panel at `place` (buffer pixels) within
/// `clip`: keys with a gap between, lit ones in the accent, locked ones
/// brighter, labels over them.
fn paint_keyboard(
    pixels: &mut [u8],
    width: usize,
    kb: &Keyboard,
    place: (i64, i64, i64, i64),
    clip: (i64, i64, i64, i64),
    scale: f64,
    fonts: Option<&crate::echo::Fonts>,
) {
    const PANEL: [u8; 3] = [0x1e, 0x1e, 0x22];
    const KEY: [u8; 3] = [0x3a, 0x3a, 0x42];
    const LIT: [u8; 3] = [0x35, 0x84, 0xe4];
    const LOCKED: [u8; 3] = [0x62, 0xa0, 0xea];
    let (px, py, pw, ph) = place;
    let (cx0, cy0, cx1, cy1) = (clip.0.max(px), clip.1.max(py), clip.2.min(px + pw), clip.3.min(py + ph));
    if cx0 >= cx1 || cy0 >= cy1 {
        return;
    }
    let fill = |pixels: &mut [u8], (x0, y0, x1, y1): (i64, i64, i64, i64), [r, g, b]: [u8; 3]| {
        for y in y0.max(cy0)..y1.min(cy1) {
            for x in x0.max(cx0)..x1.min(cx1) {
                pixels[(y as usize * width + x as usize) * 4..][..4].copy_from_slice(&[b, g, r, 0xff]);
            }
        }
    };
    fill(pixels, (px, py, px + pw, py + ph), PANEL);
    let gap = (2.0 * scale).round() as i64;
    for ((row, col), r) in Keyboard::keys(pw as f64, ph as f64) {
        let (x0, y0) = (px + r.x.round() as i64 + gap, py + r.y.round() as i64 + gap);
        let (x1, y1) = (px + (r.x + r.width).round() as i64 - gap, py + (r.y + r.height).round() as i64 - gap);
        let colour = if kb.locked(row, col) {
            LOCKED
        } else if kb.lit(row, col) {
            LIT
        } else {
            KEY
        };
        fill(pixels, (x0, y0, x1, y1), colour);
        if let Some(fonts) = fonts {
            let size = ((y1 - y0) as f32 * 0.45).max(6.0);
            fonts.label(pixels, width, (x0, y0, x1 - x0, y1 - y0), (cx0, cy0, cx1, cy1), kb.label(row, col), size, [0xee; 3]);
        }
    }
}

/// `window` out of every workspace's tiles and floating windows.
fn unplace(record: &mut LayoutRecord, window: WindowId) {
    for ws in &mut record.workspaces {
        if ws.fullscreen == window {
            ws.fullscreen = 0;
        }
    }
    fn prune(node: Option<vp::LayoutNode>, window: WindowId) -> Option<vp::LayoutNode> {
        match node?.node? {
            Node::Window(w) if w == window => None,
            Node::Split(mut s) => {
                let (children, sizes): (Vec<_>, Vec<_>) = s
                    .children
                    .into_iter()
                    .zip(s.sizes.iter().copied().chain(std::iter::repeat(1.0)))
                    .filter_map(|(c, size)| prune(Some(c), window).map(|c| (c, size)))
                    .unzip();
                match children.len() {
                    0 => None,
                    1 => children.into_iter().next(),
                    _ => {
                        (s.children, s.sizes) = (children, sizes);
                        Some(vp::LayoutNode { node: Some(Node::Split(s)) })
                    }
                }
            }
            other => Some(vp::LayoutNode { node: Some(other) }),
        }
    }
    for ws in &mut record.workspaces {
        ws.tiles = prune(ws.tiles.take(), window);
        ws.floating.retain(|f| f.window != window);
    }
}

/// `window` joins a workspace's tiles, side by side.
fn add_tile(ws: &mut vp::Workspace, window: WindowId) {
    let leaf = vp::LayoutNode { node: Some(Node::Window(window)) };
    ws.tiles = Some(match ws.tiles.take().and_then(|t| t.node) {
        None => leaf,
        Some(Node::Split(mut s)) if !s.vertical => {
            s.children.push(leaf);
            s.sizes = vec![1.0; s.children.len()];
            vp::LayoutNode { node: Some(Node::Split(s)) }
        }
        Some(other) => vp::LayoutNode {
            node: Some(Node::Split(vp::Split {
                vertical: false,
                sizes: vec![1.0, 1.0],
                children: vec![vp::LayoutNode { node: Some(other) }, leaf],
            })),
        },
    });
}

fn tiles_hold(node: Option<&vp::LayoutNode>, id: WindowId) -> bool {
    match node.and_then(|n| n.node.as_ref()) {
        Some(Node::Window(w)) => *w == id,
        Some(Node::Split(s)) => s.children.iter().any(|c| tiles_hold(Some(c), id)),
        None => false,
    }
}

/// The desktop-mode presenter (see the module docs).
#[derive(Clone)]
pub struct DesktopMode {
    inner: DesktopPresenter,
    canvas: Shared,
}

impl DesktopMode {
    /// Shows the session through `inner`'s backend as one full-screen window.
    pub fn new(inner: DesktopPresenter, canvas: Shared) -> DesktopMode {
        inner.sink.send(Command::Add(NewNative {
            id: CANVAS,
            title: "Session".into(),
            app_id: "org.post-wayland.Desktop".into(),
            width: START_SIZE.0,
            height: START_SIZE.1,
            role: WindowRole::Toplevel,
            parent: 0,
            positioner: None,
            grab: false,
        }));
        inner.sink.send(Command::Fullscreen(CANVAS));
        {
            let mut c = canvas.lock().unwrap();
            c.sink = Some(inner.sink.clone());
            c.fonts = Some(inner.fonts());
        }
        DesktopMode { inner, canvas }
    }

    /// The fonts predictive echo uses (as [`DesktopPresenter::fonts`]).
    pub fn fonts(&self) -> crate::echo::Fonts {
        self.inner.fonts()
    }

    pub fn quit(&self) {
        self.inner.quit();
    }

    /// Lays out, composes and shows the canvas.
    fn redraw(&self, relayout: bool) {
        self.canvas.lock().unwrap().redraw(relayout);
    }

    /// A window's new picture, in its place on the canvas.
    fn redraw_window(&self, id: WindowId) {
        self.canvas.lock().unwrap().redraw_window(id);
    }
}

impl Presenter for DesktopMode {
    /// The desktop's bell, for the canvas, whichever window rang.
    fn bell(&mut self, _w: Option<&RemoteWindow>) {
        self.inner.sink.send(Command::Bell(CANVAS));
    }

    /// A visual alert flashes the whole canvas: the screen, as the setting says.
    fn flash(&mut self, _w: &RemoteWindow) {
        self.inner.sink.send(Command::Flash(CANVAS));
        self.redraw(false);
    }

    fn state_requested(&mut self, w: &RemoteWindow, state: pw_proto::common::WindowState, on: bool) {
        // Fullscreen is the workspace's fullscreen window; tiles already fill
        // their place (maximized) and minimizing isn't a layout's yet.
        if state == pw_proto::common::WindowState::Fullscreen && w.role == WindowRole::Toplevel && w.parent == 0 {
            self.canvas.lock().unwrap().set_fullscreen(w.id, on);
            self.redraw(true);
        }
    }

    fn settings_changed(&mut self, settings: &pw_proto::common::AccessibilitySettings) {
        self.inner.settings_changed(settings);
        let mut c = self.canvas.lock().unwrap();
        let filtered = c.filter != self.inner.filter;
        c.filter = self.inner.filter;
        // The magnifier zooms the canvas, and windows are asked to stay sharp.
        let moved = c.magnify(settings.magnifier);
        // The on-screen keyboard: its panel, and the screen above it laid out again.
        if c.set_osk(settings.on_screen_keyboard) {
            if c.osk.is_none() {
                self.inner.sink.send(Command::GraftGone(CANVAS, OSK));
            }
            c.redraw(true);
            if c.osk.is_some() {
                c.redraw_osk();
            }
        }
        // Large cursors, magnified with the screen: the canvas is the screen.
        let size = pw_viewer_sdk::visual::cursor_size(settings.cursor_size, c.magnifier.view().zoom, crate::cursor::desktop_size());
        if c.cursor_size != Some(size) {
            c.cursor_size = Some(size);
            self.inner.sink.send(Command::CursorSize(size));
        }
        if filtered || moved {
            // The canvas again (the backend repaints it all through the new filter).
            c.redraw(false);
        }
    }

    /// The magnifier follows the text caret.
    fn window_changed(&mut self, w: &RemoteWindow) {
        let caret = w.text_field.as_ref().and_then(|(f, _)| f.caret.as_ref()).and_then(|caret| caret.rect);
        let mut c = self.canvas.lock().unwrap();
        if c.caret_moved(w.id, caret) {
            c.redraw(false);
        }
    }

    fn window_added(&mut self, w: &RemoteWindow) {
        {
            let mut c = self.canvas.lock().unwrap();
            let info =
                desktop::Shown { id: w.id, width: w.width, height: w.height, role: w.role, parent: w.parent, positioner: w.positioner };
            let picture = w.picture.as_ref().map(|p| (p.width, p.height, p.pixels.clone()));
            let (states, scale) = c.windows.get(&w.id).map_or((Default::default(), 1.0), |k| (k.states, k.scale));
            c.windows.insert(w.id, Known { info, picture, states, scale });
        }
        self.redraw(true);
    }

    fn window_removed(&mut self, id: WindowId) {
        self.inner.sink.send(Command::GraftGone(CANVAS, id));
        self.inner.alert_gone(id);
        {
            let mut c = self.canvas.lock().unwrap();
            c.windows.remove(&id);
            if c.focus == Some(id) {
                c.focus = None;
            }
            if c.pointer == Some(id) {
                c.pointer = None;
            }
        }
        self.redraw(true);
    }

    fn title_changed(&mut self, _: &RemoteWindow) {}

    /// The canvas's title says so while apps are in control (draft 25).
    fn apps_in_control(&mut self, apps: &[String]) {
        self.inner.apps_in_control(apps);
        let title = if apps.is_empty() { "Session".to_string() } else { format!("[{}] Session", crate::in_control_words(apps)) };
        self.inner.sink.send(Command::Title(CANVAS, title));
    }

    /// The canvas's own title says so while this device's microphone is on.
    fn microphone_in_use(&mut self, apps: &[String]) {
        let title = if apps.is_empty() { "Session".to_string() } else { format!("[Microphone on: {}] Session", apps.join(", ")) };
        self.inner.sink.send(Command::Title(CANVAS, title));
    }

    fn present(&mut self, w: &RemoteWindow) {
        let relayout = {
            let mut c = self.canvas.lock().unwrap();
            let Some(k) = c.windows.get_mut(&w.id) else { return };
            let resized = (k.info.width, k.info.height) != (w.width, w.height);
            (k.info.width, k.info.height) = (w.width, w.height);
            k.picture = w.picture.as_ref().map(|p| (p.width, p.height, p.pixels.clone()));
            resized
        };
        if relayout { self.redraw(true) } else { self.redraw_window(w.id) }
    }

    fn accessibility_changed(&mut self, w: &RemoteWindow, update: &A11yUpdate) {
        self.inner.sink.send(Command::GraftA11y(CANVAS, w.id, update.clone()));
        // The magnifier follows the accessibility focus when it moves.
        let focus = w.a11y.focus();
        let bounds = w.a11y.get(focus).map(|n| n.bounds);
        let mut c = self.canvas.lock().unwrap();
        if c.focus_moved(w.id, focus, bounds) {
            c.redraw(false);
        }
    }

    fn announce(&mut self, _: &RemoteWindow, text: &str, assertive: bool) {
        self.inner.sink.send(Command::Announce(CANVAS, text.to_string(), assertive));
    }

    fn layout_changed(&mut self, record: &LayoutRecord, authority: bool) {
        {
            let mut c = self.canvas.lock().unwrap();
            c.layout = record.clone();
            c.authority = authority;
        }
        self.redraw(true);
    }

    fn repositioned(&mut self, w: &RemoteWindow) {
        if let Some(k) = self.canvas.lock().unwrap().windows.get_mut(&w.id) {
            k.info.positioner = w.positioner;
        }
        self.redraw(true);
    }

    fn cursor(&mut self, _: &RemoteWindow, cursor: &pw_proto::common::Cursor) {
        self.inner.sink.send(Command::Cursor(CANVAS, cursor.clone()));
    }

    fn clipboard_offered(&mut self, selection: Selection, types: &[String]) {
        self.inner.clipboard_offered(selection, types);
    }

    fn notification(&mut self, n: &pw_viewer_sdk::Notification) {
        self.inner.notification(n);
    }

    fn notification_withdrawn(&mut self, id: u64) {
        self.inner.notification_withdrawn(id);
    }

    /// Said on the canvas while the window has the canvas's keys and the
    /// canvas the device's; otherwise a notification, and the canvas marked.
    fn status_changed(
        &mut self,
        w: &RemoteWindow,
        record: &pw_proto::common::StatusRecord,
        before: Option<&pw_proto::common::StatusRecord>,
    ) {
        let focused = self.inner.focus.get() == Some(CANVAS) && self.canvas.lock().unwrap().focus == Some(w.id);
        self.inner.tell(CANVAS, w, record, before, focused);
    }

    fn clipboard_request(&mut self, request: u32, selection: Selection, mime: &str) -> bool {
        self.inner.clipboard_request(request, selection, mime)
    }

    fn clipboard_contents(&mut self, request: u32, data: Option<&[u8]>) {
        self.inner.clipboard_contents(request, data);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pw_proto::common::InputEvent as E;

    fn known(id: WindowId, w: u32, h: u32) -> Known {
        Known {
            info: desktop::Shown { id, width: w, height: h, role: WindowRole::Toplevel, parent: 0, positioner: None },
            picture: Some((w, h, Arc::new(vec![id as u8; (w * h * 4) as usize]))),
            states: Default::default(),
            scale: 1.0,
        }
    }

    #[test]
    fn the_window_keys_go_to_hears_it_has_the_keyboard_while_the_canvas_has_it() {
        use pw_proto::common::{Key, Modifiers};
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let shared = canvas(tx);
        let mut c = shared.lock().unwrap();
        c.size = (200, 100);
        c.authority = true;
        c.windows.insert(1, known(1, 10, 10));
        c.manage();
        c.rescene();
        let focus_of = |events: Vec<UiEvent>| {
            events
                .into_iter()
                .filter_map(|e| match e {
                    UiEvent::Input { window, event: E::KeyboardFocus { focused } } => Some((window, focused)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        // Told through what translate returns and what goes to the shell.
        let told = |c: &mut Canvas, rx: &mut tokio::sync::mpsc::UnboundedReceiver<UiEvent>, event: E| {
            let out = c.translate(UiEvent::Input { window: CANVAS, event });
            focus_of(out.into_iter().chain(std::iter::from_fn(|| rx.try_recv().ok())).collect())
        };
        assert!(told(&mut c, &mut rx, E::PointerMotion { x: 50.0, y: 20.0 }).is_empty(), "the canvas hasn't the keyboard");
        assert_eq!(told(&mut c, &mut rx, E::KeyboardFocus { focused: true }), [(1, true)], "the desktop focused the canvas");
        assert_eq!(told(&mut c, &mut rx, E::KeyboardFocus { focused: true }), [], "once");
        // A second window tiles to the right: with none clicked yet, the
        // newest has the keys. A click on the first moves them back.
        c.windows.insert(2, known(2, 10, 10));
        c.manage();
        c.rescene();
        let shell = focus_of(std::iter::from_fn(|| rx.try_recv().ok()).collect());
        assert_eq!(shell, [(1, false), (2, true)], "told as the window came, before any input");
        let left = c.scene.iter().find(|p| p.id == 1).map(|p| (p.rect.x + 5.0, p.rect.y + 5.0)).expect("placed");
        assert_eq!(told(&mut c, &mut rx, E::PointerMotion { x: left.0, y: left.1 }), []);
        assert_eq!(told(&mut c, &mut rx, E::PointerButton { button: 0, pressed: true }), [(2, false), (1, true)]);
        told(&mut c, &mut rx, E::PointerButton { button: 0, pressed: false });
        // Super+Right moves them on.
        let key =
            |code: &str, pressed| E::Key(Key { code: code.into(), pressed, modifiers: Modifiers(Modifiers::META), ..Default::default() });
        assert_eq!(told(&mut c, &mut rx, key("ArrowRight", true)), [(1, false), (2, true)]);
        told(&mut c, &mut rx, key("ArrowRight", false));
        // The desktop focused something else.
        assert_eq!(told(&mut c, &mut rx, E::KeyboardFocus { focused: false }), [(2, false)]);
        assert_eq!(told(&mut c, &mut rx, key("ArrowLeft", true)), [], "no keyboard, nothing told");
    }

    #[test]
    fn super_keys_and_drags_manage_windows_and_go_no_further() {
        use pw_proto::common::{Key, Modifiers};
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let shared = canvas(tx);
        let mut c = shared.lock().unwrap();
        c.size = (200, 100);
        c.authority = true;
        c.windows.insert(1, known(1, 10, 10));
        c.windows.insert(2, known(2, 10, 10));
        c.manage();
        c.rescene();
        while rx.try_recv().is_ok() {}
        let key = |code: &str, pressed, modifiers| UiEvent::Input {
            window: CANVAS,
            event: E::Key(Key { code: code.into(), pressed, modifiers: Modifiers(modifiers), ..Default::default() }),
        };
        let layouts = |rx: &mut tokio::sync::mpsc::UnboundedReceiver<UiEvent>| {
            std::iter::from_fn(|| rx.try_recv().ok())
                .filter_map(|e| if let UiEvent::SetLayout(r) = e { Some(r) } else { None })
                .collect::<Vec<_>>()
        };
        // Click window 2 for focus, then Super+Shift+2 sends it to workspace 2.
        c.translate(UiEvent::Input { window: CANVAS, event: E::PointerMotion { x: 150.0, y: 20.0 } });
        c.translate(UiEvent::Input { window: CANVAS, event: E::PointerButton { button: 0, pressed: true } });
        c.translate(UiEvent::Input { window: CANVAS, event: E::PointerButton { button: 0, pressed: false } });
        assert!(c.translate(key("MetaLeft", true, 0)).len() == 1, "Super alone still reaches the session");
        let meta_shift = Modifiers::META | Modifiers::SHIFT;
        assert!(c.translate(key("Digit2", true, meta_shift)).is_empty(), "taken");
        assert!(c.translate(key("Digit2", false, meta_shift)).is_empty(), "its release too");
        let record = layouts(&mut rx).pop().expect("the layout sent");
        let ws2 = record.workspaces.iter().find(|w| w.id == 2).expect("workspace 2 made");
        assert!(tiles_hold(ws2.tiles.as_ref(), 2) && !tiles_hold(record.workspaces[0].tiles.as_ref(), 2), "{record:?}");
        assert!(c.scene.iter().all(|p| p.id != 2), "off the screen");
        // Super+2 shows workspace 2.
        c.translate(key("Digit2", true, Modifiers::META));
        assert_eq!(layouts(&mut rx).pop().map(|r| r.active_workspace), Some(2));
        assert!(c.scene.iter().any(|p| p.id == 2) && c.scene.iter().all(|p| p.id != 1));
        // Super+drag floats window 2 and moves it; Super+right-drag resizes it.
        c.translate(UiEvent::Input { window: CANVAS, event: E::PointerMotion { x: 50.0, y: 50.0 } });
        assert!(c.translate(UiEvent::Input { window: CANVAS, event: E::PointerButton { button: 0, pressed: true } }).is_empty());
        assert!(c.translate(UiEvent::Input { window: CANVAS, event: E::PointerMotion { x: 60.0, y: 55.0 } }).is_empty());
        assert!(c.translate(UiEvent::Input { window: CANVAS, event: E::PointerButton { button: 0, pressed: false } }).is_empty());
        let floated = |c: &Canvas| c.layout.workspaces.iter().flat_map(|w| &w.floating).find(|f| f.window == 2).and_then(|f| f.rect);
        assert_eq!(floated(&c), Some(Rect { x: 10.0, y: 5.0, width: 200.0, height: 100.0 }), "moved by (10, 5)");
        c.translate(UiEvent::Input { window: CANVAS, event: E::PointerButton { button: 2, pressed: true } });
        c.translate(UiEvent::Input { window: CANVAS, event: E::PointerMotion { x: 0.0, y: 0.0 } });
        c.translate(UiEvent::Input { window: CANVAS, event: E::PointerButton { button: 2, pressed: false } });
        assert_eq!(
            floated(&c).map(|r| (r.width, r.height)),
            Some((140.0, 50.0)),
            "resized by the drag (-60, -55), no shorter than the least"
        );
        // Without Super, clicks reach the window.
        c.translate(key("MetaLeft", false, 0));
        let out = c.translate(UiEvent::Input { window: CANVAS, event: E::PointerButton { button: 0, pressed: true } });
        assert_eq!(out, [UiEvent::Input { window: 2, event: E::PointerButton { button: 0, pressed: true } }]);
    }

    #[test]
    fn magnified_the_canvas_follows_the_pointer_caret_and_focus_and_windows_draw_sharper() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let shared = canvas(tx);
        let mut c = shared.lock().unwrap();
        c.size = (200, 100);
        c.authority = true;
        c.windows.insert(1, known(1, 100, 100));
        c.windows.insert(2, known(2, 100, 100));
        c.manage();
        c.rescene();
        while rx.try_recv().is_ok() {}
        let rect = |x, y, width, height| Rect { x, y, width, height };
        // Twice: the tiles are asked to draw at 2, to stay sharp.
        assert!(c.magnify(2.0));
        let resizes: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(
            resizes.contains(&UiEvent::Resize { window: 1, width: 100, height: 100, scale: 2.0, states: Default::default() }),
            "{resizes:?}"
        );
        // The pointer near the right edge: the view follows it, and the
        // point under it is where it would be unmagnified.
        let out = c.translate(UiEvent::Input { window: CANVAS, event: E::PointerMotion { x: 190.0, y: 50.0 } });
        assert_eq!(out, [UiEvent::Input { window: 2, event: E::PointerMotion { x: 90.0, y: 50.0 } }]);
        assert_eq!(c.magnifier.view(), magnify::View { x: 95.0, y: 25.0, zoom: 2.0 });
        // Composed magnified: canvas pixel 20 shows layout x 105 (window 2's),
        // and pixel 0 layout x 95 (window 1's).
        let shown = c.compose();
        assert_eq!((shown.pixels[0], shown.pixels[20 * 4], shown.pixels[199 * 4]), (1, 2, 2));
        // At the desktop's scale: zoomed, not composed at the windows' 2.
        assert_eq!((shown.width, shown.height, shown.scale), (200, 100, 1.0));
        // A caret moving off the view (window 2's x 60 is the layout's 160)
        // is pushed in with a margin; the same caret again moves nothing.
        c.translate(UiEvent::Input { window: CANVAS, event: E::PointerMotion { x: 0.0, y: 0.0 } });
        while rx.try_recv().is_ok() {}
        assert!(c.caret_moved(2, Some(rect(60.0, 10.0, 2.0, 16.0))));
        assert_eq!(c.magnifier.view().x, 160.0 + 2.0 + 10.0 - 100.0);
        // The pointer, still at the canvas's corner, is over layout x 72 now:
        // window 1 hears so.
        let heard: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(heard, [UiEvent::Input { window: 1, event: E::PointerMotion { x: 72.0, y: 0.0 } }]);
        // The pointer takes the view back; the caret unmoved doesn't take it again.
        c.translate(UiEvent::Input { window: CANVAS, event: E::PointerMotion { x: 0.0, y: 0.0 } });
        assert!(!c.caret_moved(2, Some(rect(60.0, 10.0, 2.0, 16.0))), "not moved");
        // The accessibility focus too, once per node.
        c.translate(UiEvent::Input { window: CANVAS, event: E::PointerMotion { x: 0.0, y: 0.0 } });
        assert!(c.focus_moved(1, 5, Some([10.0, 60.0, 20.0, 20.0])));
        assert_eq!(c.magnifier.view().y, 80.0 + 5.0 - 50.0);
        c.translate(UiEvent::Input { window: CANVAS, event: E::PointerMotion { x: 0.0, y: 0.0 } });
        assert!(!c.focus_moved(1, 5, Some([10.0, 60.0, 20.0, 20.0])), "the same node");
        // Off: the whole canvas, and windows back at the desktop's scale.
        while rx.try_recv().is_ok() {}
        assert!(c.magnify(0.0));
        assert_eq!(c.magnifier.view(), magnify::View::WHOLE);
        let resizes: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(resizes.iter().any(|e| matches!(e, UiEvent::Resize { window: 1, scale, .. } if *scale == 1.0)), "{resizes:?}");
        assert!(!c.caret_moved(2, Some(rect(0.0, 0.0, 2.0, 16.0))), "unmagnified, nothing follows");
    }

    #[test]
    fn the_on_screen_keyboard_takes_the_canvas_foot_and_types_into_the_focused_window() {
        use pw_proto::common::{A11yAction, Key, TextEdit};
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let shared = canvas(tx);
        let mut c = shared.lock().unwrap();
        c.size = (300, 200);
        c.authority = true;
        c.windows.insert(1, known(1, 300, 200));
        c.manage();
        c.rescene();
        // On: an 80-pixel panel (four fifths of a 20-pixel unit, five rows),
        // and the window tiled in the 120 above it.
        assert!(c.set_osk(true));
        c.redraw(true);
        assert_eq!(c.layout.screen_height, 120.0);
        let resizes: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(resizes.iter().any(|e| matches!(e, UiEvent::Resize { window: 1, width: 300, height: 120, .. })), "{resizes:?}");
        // Drawn over the windows' feet: the panel's colour in its corner.
        let shown = c.compose();
        let at = (199 * 300 + 1) * 4;
        assert_eq!(shown.pixels[at..at + 3], [0x22, 0x1e, 0x1e]);
        // The pointer from the window onto the keyboard: the window hears it
        // leave; a press and release on A type an a into it.
        c.translate(UiEvent::Input { window: CANVAS, event: E::PointerMotion { x: 50.0, y: 50.0 } });
        let key = |code: &str| {
            Keyboard::keys(300.0, 80.0).find(|((r, col), _)| Keyboard::cap(*r, *col).unwrap().code == code).map(|(_, r)| r).unwrap()
        };
        let a = key("KeyA");
        let (x, y) = (a.x + a.width / 2.0, 120.0 + a.y + a.height / 2.0);
        let out = c.translate(UiEvent::Input { window: CANVAS, event: E::PointerMotion { x, y } });
        assert_eq!(out, [UiEvent::Input { window: 1, event: E::PointerLeave }]);
        let typed = |out: Vec<UiEvent>| -> Vec<(bool, String)> {
            out.into_iter()
                .map(|e| match e {
                    UiEvent::Input { window: 1, event: E::Key(Key { key, pressed, .. }) } => (pressed, key),
                    UiEvent::Input { window: 1, event: E::Text(TextEdit::Commit { text, .. }) } => (true, format!("text {text}")),
                    other => panic!("{other:?}"),
                })
                .collect()
        };
        let out = c.translate(UiEvent::Input { window: CANVAS, event: E::PointerButton { button: 0, pressed: true } });
        assert_eq!(typed(out), [(true, "a".into()), (true, "text a".into())]);
        // Released off the panel, the key is still let go.
        c.translate(UiEvent::Input { window: CANVAS, event: E::PointerMotion { x: 50.0, y: 50.0 } });
        let out = c.translate(UiEvent::Input { window: CANVAS, event: E::PointerButton { button: 0, pressed: false } });
        assert_eq!(typed(out), [(false, "a".into())]);
        // Assistive technology clicks a button: pressed and released.
        let tree = c.osk.unwrap().tree(300.0, 80.0);
        let b =
            tree.nodes.iter().find(|n| n.set.iter().any(|p| matches!(p, pw_proto::common::A11yProperty::Label(l) if l == "b"))).unwrap().id;
        let out = c.translate(UiEvent::A11yAction { window: OSK, action: A11yAction::Click { node: b } });
        assert_eq!(typed(out), [(true, "b".into()), (true, "text b".into()), (false, "b".into())]);
        // Off: the whole canvas is the screen again.
        assert!(c.set_osk(false));
        c.manage();
        assert_eq!(c.layout.screen_height, 200.0);
    }

    #[test]
    fn a_windows_new_picture_recomposes_its_place_as_a_full_compose_would() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let shared = canvas(tx);
        let mut c = shared.lock().unwrap();
        c.size = (400, 200);
        c.authority = true;
        c.windows.insert(1, known(1, 10, 10));
        c.windows.insert(2, known(2, 10, 10));
        // A dialog of window 1, centred on it and wide enough to cover both tiles' edge.
        let dialog = desktop::Shown { id: 3, width: 300, height: 50, role: WindowRole::Dialog, parent: 1, positioner: None };
        c.windows.insert(
            3,
            Known { info: dialog, picture: Some((300, 50, Arc::new(vec![3; 300 * 50 * 4]))), states: Default::default(), scale: 1.0 },
        );
        c.manage();
        c.rescene();
        let before = c.compose();
        assert_eq!(before.pixels[((100 * 400 + 200) * 4) as usize], 3, "the dialog on top in the middle");
        // Window 1 draws anew: only its place is recomposed, the dialog still on top.
        c.windows.get_mut(&1).unwrap().picture = Some((10, 10, Arc::new(vec![7; 10 * 10 * 4])));
        let partial = c.compose_window(1);
        // Window 2 next, the other canvas behind by window 1's place.
        c.windows.get_mut(&2).unwrap().picture = Some((10, 10, Arc::new(vec![8; 10 * 10 * 4])));
        let partial2 = c.compose_window(2);
        c.buffers = Default::default();
        let full = c.compose();
        assert!(partial2.pixels == full.pixels, "a canvas that caught up differs from a full compose");
        c.windows.get_mut(&2).unwrap().picture = Some((10, 10, Arc::new(vec![2; 10 * 10 * 4])));
        c.buffers = Default::default();
        let full = c.compose();
        assert!(partial.pixels == full.pixels, "a partial compose differs from a full one");
        assert_eq!(partial.pixels[((100 * 400 + 200) * 4) as usize], 3);
        assert_eq!((partial.pixels[0], partial.pixels[(399 * 4) as usize]), (7, 2));
        // At 4K, a small window's new picture costs a fraction of the canvas.
        c.size = (3840, 2160);
        c.rescene();
        c.compose();
        // Steady state, the backend holding the picture shown last.
        let _ = c.compose_window(3);
        let mut held = c.compose_window(3);
        let t = std::time::Instant::now();
        for _ in 0..10 {
            held = c.compose_window(3);
        }
        let partial = t.elapsed() / 10;
        drop(held);
        let t = std::time::Instant::now();
        for _ in 0..10 {
            c.compose();
        }
        println!("desktop mode at 4K: a dialog's picture recomposed in {partial:?}, the whole canvas in {:?}", t.elapsed() / 10);
    }

    #[test]
    fn the_authority_tiles_new_windows_and_input_goes_where_the_pointer_is() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let shared = canvas(tx);
        let mut c = shared.lock().unwrap();
        c.size = (200, 100);
        c.authority = true;
        c.windows.insert(1, known(1, 10, 10));
        c.windows.insert(2, known(2, 10, 10));
        c.manage();
        let Ok(UiEvent::SetLayout(record)) = rx.try_recv() else { panic!("the layout written") };
        assert_eq!(
            record.workspaces[0].tiles.as_ref().map(|t| matches!(&t.node, Some(Node::Split(s)) if s.children.len() == 2)),
            Some(true)
        );
        c.rescene();
        let resizes: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(
            resizes.contains(&UiEvent::Resize { window: 1, width: 100, height: 100, scale: 1.0, states: Default::default() }),
            "{resizes:?}"
        );
        // The canvas: the left half is window 1's, the right half 2's.
        let shown = c.compose();
        assert_eq!((shown.pixels[0], shown.pixels[(150 * 4) as usize]), (1, 2));
        // Pointer and keys.
        let out = c.translate(UiEvent::Input { window: CANVAS, event: E::PointerMotion { x: 150.0, y: 20.0 } });
        assert_eq!(out, [UiEvent::Input { window: 2, event: E::PointerMotion { x: 50.0, y: 20.0 } }]);
        let out = c.translate(UiEvent::Input { window: CANVAS, event: E::PointerMotion { x: 10.0, y: 20.0 } });
        assert_eq!(out[0], UiEvent::Input { window: 2, event: E::PointerLeave }, "leaving 2 for 1");
        c.translate(UiEvent::Input { window: CANVAS, event: E::PointerButton { button: 0, pressed: true } });
        let key = E::Key(pw_proto::common::Key { code: "KeyA".into(), pressed: true, ..Default::default() });
        assert_eq!(
            c.translate(UiEvent::Input { window: CANVAS, event: key.clone() }),
            [UiEvent::Input { window: 1, event: key }],
            "keys to the window clicked"
        );
        assert_eq!(c.translate(UiEvent::WindowShown { window: CANVAS, shown: false }), [UiEvent::WindowShown { window: 0, shown: false }]);
        assert_eq!(c.translate(UiEvent::ScreenReader { active: true }), [UiEvent::ScreenReader { active: true }], "the rest passes");
    }

    #[test]
    fn a_mirror_lays_the_layout_out_at_the_authoritys_screen_scaled_to_fit() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let shared = canvas(tx);
        let mut c = shared.lock().unwrap();
        // The authority's 1280x800 halved onto 1000x400: 640x400, centred (180 to each side).
        c.size = (1000, 400);
        c.windows.insert(1, known(1, 640, 800));
        c.windows.insert(2, known(2, 640, 800));
        let tiles = vp::LayoutNode {
            node: Some(Node::Split(vp::Split {
                vertical: false,
                sizes: vec![1.0, 1.0],
                children: vec![vp::LayoutNode { node: Some(Node::Window(1)) }, vp::LayoutNode { node: Some(Node::Window(2)) }],
            })),
        };
        c.layout = LayoutRecord {
            workspaces: vec![vp::Workspace { id: 1, tiles: Some(tiles), ..Default::default() }],
            active_workspace: 1,
            screen_width: 1280.0,
            screen_height: 800.0,
            ..Default::default()
        };
        c.manage();
        c.rescene();
        assert!(rx.try_recv().is_err(), "a mirror sizes, places and writes nothing");
        let places: Vec<_> = c.scene.iter().map(|p| (p.id, c.place(p))).collect();
        assert_eq!(places, [(1, (180, 0, 320, 400)), (2, (500, 0, 320, 400))]);
        let shown = c.compose();
        let px = |x: usize, y: usize| shown.pixels[(y * 1000 + x) * 4];
        assert_eq!((px(100, 10), px(200, 10), px(600, 10), px(900, 10)), (0x20, 1, 2, 0x20), "letterboxed");
        // The pointer maps back to the window's own points (its size the authority's tile).
        let out = c.translate(UiEvent::Input { window: CANVAS, event: E::PointerMotion { x: 600.0, y: 100.0 } });
        assert_eq!(out, [UiEvent::Input { window: 2, event: E::PointerMotion { x: 200.0, y: 200.0 } }]);
        assert!(c.translate(UiEvent::Input { window: CANVAS, event: E::PointerMotion { x: 50.0, y: 100.0 } }).len() == 1, "left 2");
        // Without the authority's screen, it lays out at its own (as before draft 30).
        c.layout.screen_width = 0.0;
        c.rescene();
        assert_eq!(c.scene[0].rect.width, 500.0);
    }

    #[test]
    fn the_authority_writes_its_screen_and_keys_close_fullscreen_and_move_the_focus() {
        use pw_proto::common::{Key, Modifiers};
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let shared = canvas(tx);
        let mut c = shared.lock().unwrap();
        c.size = (200, 100);
        c.authority = true;
        for id in 1..=3 {
            c.windows.insert(id, known(id, 10, 10));
        }
        c.manage();
        c.rescene();
        let sent = |rx: &mut tokio::sync::mpsc::UnboundedReceiver<UiEvent>| std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
        let last_layout =
            |events: &[UiEvent]| events.iter().rev().find_map(|e| if let UiEvent::SetLayout(r) = e { Some(r.clone()) } else { None });
        let record = last_layout(&sent(&mut rx)).expect("written");
        assert_eq!((record.screen_width, record.screen_height), (200.0, 100.0), "its screen, for mirrors");
        c.translate(UiEvent::Resize { window: CANVAS, width: 300, height: 120, scale: 1.0, states: Default::default() });
        let record = last_layout(&sent(&mut rx)).expect("written again");
        assert_eq!((record.screen_width, record.screen_height), (300.0, 120.0), "and when it changes");
        let key = |code: &str| UiEvent::Input {
            window: CANVAS,
            event: E::Key(Key { code: code.into(), pressed: true, modifiers: Modifiers(Modifiers::META), ..Default::default() }),
        };
        // Three tiles side by side: 1, 2, 3. The focus on 1, then right twice.
        c.focus = Some(1);
        assert!(c.translate(key("ArrowRight")).is_empty(), "taken");
        assert_eq!(c.focus, Some(2));
        c.translate(key("ArrowRight"));
        assert_eq!(c.focus, Some(3));
        c.translate(key("ArrowRight"));
        assert_eq!(c.focus, Some(3), "nothing further right");
        assert_eq!(last_layout(&sent(&mut rx)).map(|r| r.focus), Some(3), "the focus is the layout's");
        // Super+F: 3 covers the screen, sized to it; again, back to its tile.
        c.translate(key("KeyF"));
        assert_eq!(c.layout.workspaces[0].fullscreen, 3);
        assert_eq!(c.scene.last().map(|p| (p.id, p.rect.width, p.rect.height)), Some((3, 300.0, 120.0)));
        let fullscreen = pw_proto::common::WindowStates { fullscreen: true, maximized: false };
        assert!(
            sent(&mut rx).contains(&UiEvent::Resize { window: 3, width: 300, height: 120, scale: 1.0, states: fullscreen }),
            "told it's fullscreen"
        );
        c.translate(key("KeyF"));
        assert_eq!(c.layout.workspaces[0].fullscreen, 0);
        let back = sent(&mut rx);
        assert!(
            back.iter().any(|e| matches!(e, UiEvent::Resize { window: 3, states, .. } if *states == Default::default())),
            "and that it's not: {back:?}"
        );
        // An app asks (draft 34): the same, and asking again changes nothing.
        c.set_fullscreen(2, true);
        assert_eq!(c.layout.workspaces[0].fullscreen, 2);
        assert!(sent(&mut rx).contains(&UiEvent::Resize { window: 2, width: 300, height: 120, scale: 1.0, states: fullscreen }));
        c.set_fullscreen(2, true);
        assert!(sent(&mut rx).is_empty(), "already fullscreen");
        c.set_fullscreen(2, false);
        assert_eq!(c.layout.workspaces[0].fullscreen, 0);
        sent(&mut rx);
        // The desktop's scale changes (draft 35): every window is told.
        c.translate(UiEvent::Resize { window: CANVAS, width: 300, height: 120, scale: 2.0, states: Default::default() });
        let scaled = sent(&mut rx);
        for id in 1..=3 {
            assert!(
                scaled.iter().any(|e| matches!(e, UiEvent::Resize { window, scale, .. } if *window == id && *scale == 2.0)),
                "{scaled:?}"
            );
        }
        // Super+W asks the focused window's app to close it.
        assert!(c.translate(key("KeyW")).is_empty());
        assert!(sent(&mut rx).contains(&UiEvent::Close { window: 3 }));
        // Not the authority: Super+W is the session's.
        c.authority = false;
        assert_eq!(c.translate(key("KeyW")).len(), 1);
    }
}
