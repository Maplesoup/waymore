//! Desktop mode's window manager and input (pure): the whole session as one
//! desktop on one canvas, laid out by the session layout record (the
//! scene, [`crate::desktop`]), shared by every viewer that offers desktop
//! mode. The viewer composes the windows' pictures where [`Canvas::scene`]
//! puts them and shows the canvas full screen; this decides everything else.
//!
//! - [`Canvas::translate`] sits between the canvas and the viewer shell:
//!   pointer events go to the window under the pointer (in its own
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
//! - The magnifier (decision 18) views the canvas, following the pointer,
//!   the text caret and the accessibility focus; windows are asked to draw
//!   sharper while it zooms. The on-screen keyboard takes the canvas's foot.
//!
//! What it sends the shell (sizes, the layout, popups' places, input from a
//! moved view) it queues for the caller to take after each call
//! ([`Canvas::take_sent`]), and what needs drawing again it notes
//! ([`Canvas::take_redraw`]).

use std::collections::BTreeMap;

use pw_proto::{
    common::{InputEvent, Rect, WindowRole, WindowStates},
    vp::{self, LayoutRecord, WindowId, layout_node::Node},
};

use crate::{
    UiEvent,
    desktop::{self, Placed},
    magnify::{self, Magnifier},
    osk::{self, Keyboard},
};

/// The canvas's own window number (no session window has it).
pub const CANVAS: WindowId = u64::MAX;
/// The on-screen keyboard's, for its accessibility tree under the canvas
/// (grafts want small ids; the host counts its windows from 1, and won't
/// reach this).
pub const OSK: WindowId = 1 << 48;

/// The canvas's size before the viewer gives it one.
pub const START_SIZE: (u32, u32) = (1280, 800);

/// Keys window management took, remembered for their releases, at most.
const SWALLOWED: usize = 8;
/// The smallest a window is resized to, in logical pixels.
const MIN_SIZE: f64 = 50.0;

/// A window as the canvas knows it.
struct Known {
    info: desktop::Shown,
    /// The states last given the window (draft 34), and the scale (draft 35).
    states: WindowStates,
    scale: f64,
}

/// A window being moved (or resized) with the pointer.
#[derive(Clone, Copy, Debug)]
struct Drag {
    window: WindowId,
    resize: bool,
    from: (f64, f64),
    rect: Rect,
}

/// What to draw again since the viewer last asked.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Redraw {
    /// The whole canvas: laid out again, or its view moved.
    pub all: bool,
    /// Bound: one per session window (a window listed once); only these
    /// windows' places, for their new pictures.
    pub windows: Vec<WindowId>,
    /// The on-screen keyboard's panel and tree (a key lit, labels shifted).
    pub keyboard: bool,
}

/// A window's place on the canvas, for assistive technology: where it's
/// drawn (logical pixels of the canvas) and its own size there.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Place {
    pub window: WindowId,
    pub rect: Rect,
    pub size: (f64, f64),
}

/// Desktop mode's state (see the module docs).
pub struct Canvas {
    /// Bound: one per session window (the viewer's `ViewerLimits::windows`).
    windows: BTreeMap<WindowId, Known>,
    layout: LayoutRecord,
    authority: bool,
    /// Logical size.
    size: (u32, u32),
    /// The display's pixels per logical pixel where the canvas is shown:
    /// what it's composed at, and what windows are told to draw at (draft
    /// 35; more while magnified, to stay sharp).
    desk_scale: f64,
    /// The magnifier's setting, and its view of the canvas, which places,
    /// composing and input go through.
    magnify: f64,
    magnifier: Magnifier,
    /// The caret and focus last followed, so only their moves move the
    /// view: (window, caret rectangle) and (window, focused node).
    followed_caret: Option<(WindowId, [f64; 4])>,
    followed_focus: Option<(WindowId, u64)>,
    /// The pointer on the canvas as the display gives it (None: off it),
    /// so a view moved under it tells the app where it is now.
    native_pointer: Option<(f64, f64)>,
    /// The on-screen keyboard while the setting's on, shown across the
    /// canvas's foot (the layout gets the screen above it), and whether the
    /// pointer is over it.
    osk: Option<Keyboard>,
    over_osk: bool,
    /// Bound: one entry per window shown.
    scene: Vec<Placed>,
    /// The window under the pointer, and the one keys go to.
    pointer: Option<WindowId>,
    focus: Option<WindowId>,
    /// The window a device's drag over the canvas is over (draft 33).
    dragging: Option<WindowId>,
    /// The drag's types, which each window it enters is given (displays
    /// give them as the drag comes onto the canvas).
    /// Bound: the protocol's `MAX_CLIPBOARD_TYPES`, the rest dropped (as
    /// the SDK sends no more).
    drag_types: Vec<String>,
    /// Whether the display gave the canvas the keyboard, and the window
    /// last told it has it (draft 37).
    canvas_focused: bool,
    told_focus: Option<WindowId>,
    /// Window management (as the authority): where the pointer is in the
    /// layout, whether Super is held, a move or resize under way, and the
    /// keys whose presses it took (their releases are taken too).
    at: (f64, f64),
    super_held: bool,
    drag: Option<Drag>,
    /// Bound: SWALLOWED; the oldest goes past it.
    swallowed: Vec<String>,
    /// Bound: what one call makes (a few events per window); the caller
    /// takes them after each.
    sent: Vec<UiEvent>,
    redraw: Redraw,
}

impl Default for Canvas {
    fn default() -> Self {
        Canvas {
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
            osk: None,
            over_osk: false,
            scene: Vec::new(),
            pointer: None,
            dragging: None,
            drag_types: Vec::new(),
            focus: None,
            canvas_focused: false,
            told_focus: None,
            at: (0.0, 0.0),
            super_held: false,
            drag: None,
            swallowed: Vec::new(),
            sent: Vec::new(),
            redraw: Redraw::default(),
        }
    }
}

impl Canvas {
    /// What it sent the shell since last asked (sizes, the layout, popups'
    /// places, input from a moved view).
    pub fn take_sent(&mut self) -> Vec<UiEvent> {
        std::mem::take(&mut self.sent)
    }

    /// What to draw again since last asked.
    pub fn take_redraw(&mut self) -> Redraw {
        std::mem::take(&mut self.redraw)
    }

    /// Where each shown window goes, bottom to top (logical pixels of the
    /// layout; [`Canvas::place`] puts them on the canvas).
    pub fn scene(&self) -> &[Placed] {
        &self.scene
    }

    /// Logical size.
    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// The display's pixels per logical pixel.
    pub fn desk_scale(&self) -> f64 {
        self.desk_scale
    }

    /// The magnifier's zoom now (1 when it isn't magnifying).
    pub fn zoom(&self) -> f64 {
        self.magnifier.view().zoom
    }

    /// The window under the pointer (none over the on-screen keyboard, or
    /// where no window is), whose cursor the canvas shows.
    pub fn pointer(&self) -> Option<WindowId> {
        self.pointer
    }

    /// The window a device's drag over the canvas is over: its app's
    /// answers (`DragStatus`) are the canvas's to give the display.
    pub fn dragging(&self) -> Option<WindowId> {
        self.dragging
    }

    /// The window keys go to (the last clicked, or the topmost).
    pub fn focus(&self) -> Option<WindowId> {
        self.focus.filter(|f| self.windows.contains_key(f)).or_else(|| self.scene.last().map(|p| p.id))
    }

    /// The layout record as this viewer has it.
    pub fn layout(&self) -> &LayoutRecord {
        &self.layout
    }

    /// The on-screen keyboard, while it's shown.
    pub fn keyboard(&self) -> Option<&Keyboard> {
        self.osk.as_ref()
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

    /// Lays the canvas out again (as the authority, placing new windows
    /// first), and draws it all.
    pub fn relayout(&mut self) {
        self.manage();
        self.rescene();
        self.redraw.all = true;
    }

    fn rescene(&mut self) {
        let shown: Vec<desktop::Shown> = self.windows.values().map(|k| k.info.clone()).collect();
        let (screen, _, _) = self.view();
        self.scene = desktop::scene(&self.layout, &shown, screen);
        // A window come or gone may change which has the keyboard.
        let told = self.tell_focus();
        self.sent.extend(told);
        // And which is under a pointer that hasn't moved (a desktop's
        // pointer is often over the canvas before any window is): the one
        // now under it hears it there, and the one it left that it left, so
        // a wheel or click goes where it shows.
        if !self.over_osk
            && let Some((x, y)) = self.native_pointer
        {
            let (x, y) = self.to_layout(x, y);
            if desktop::hit(&self.scene, x, y).map(|u| u.0) != self.pointer {
                self.at = (x, y);
                let heard = self.pointer_at(x, y);
                self.sent.extend(heard);
            }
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
            let states = WindowStates { fullscreen: p.id == fullscreen, maximized: false };
            let size = if p.tiled { (w, h) } else { (k.info.width, k.info.height) };
            // Magnified, windows draw at more than the display's scale, so
            // zoomed text stays sharp (within a budget).
            let scale = magnify::sharp_scale(self.desk_scale, self.magnifier.view().zoom, size);
            if (p.tiled && (k.info.width, k.info.height) != (w, h)) || k.states != states || k.scale != scale {
                (k.states, k.scale) = (states, scale);
                self.sent.push(UiEvent::Resize { window: p.id, width: size.0, height: size.1, scale, states });
            }
            if matches!(k.info.role, WindowRole::Popup | WindowRole::Tooltip)
                && let Some(parent) = self.scene.iter().find(|q| q.id == k.info.parent)
            {
                let geometry = Rect { x: p.rect.x - parent.rect.x, y: p.rect.y - parent.rect.y, ..p.rect };
                self.sent.push(UiEvent::PopupPlaced { window: p.id, geometry, rules: k.info.rules });
            }
        }
    }

    /// The canvas's size in display pixels.
    pub fn buffer_size(&self) -> (u32, u32) {
        let w = (f64::from(self.size.0) * self.desk_scale).round() as u32;
        let h = (f64::from(self.size.1) * self.desk_scale).round() as u32;
        (w.max(1), h.max(1))
    }

    /// Where a placed window lands, in display pixels: x, y, width, height.
    pub fn place(&self, p: &Placed) -> (i64, i64, i64, i64) {
        let r = self.on_canvas(p.rect);
        let s = self.desk_scale;
        let (x, y) = ((r.x * s).round() as i64, (r.y * s).round() as i64);
        (x, y, (r.width * s).round().max(1.0) as i64, (r.height * s).round().max(1.0) as i64)
    }

    /// A rectangle of the layout on the canvas, in logical pixels: where
    /// it's shown, through the magnifier.
    pub fn on_canvas(&self, r: Rect) -> Rect {
        self.magnifier.view().shown_rect(self.on_screen(r))
    }

    /// A rectangle in a shown window's coordinates (as its pointer events
    /// have them) on the canvas, in logical pixels, through the magnifier:
    /// where to show what the window anchors there (its menus).
    pub fn window_on_canvas(&self, window: WindowId, r: Rect) -> Option<Rect> {
        let p = self.scene.iter().find(|p| p.id == window)?;
        Some(self.on_canvas(Rect { x: p.rect.x + r.x, y: p.rect.y + r.y, ..r }))
    }

    /// A rectangle of the layout on the canvas unmagnified (the screen the
    /// magnifier views).
    fn on_screen(&self, r: Rect) -> Rect {
        let (_, f, (ox, oy)) = self.view();
        Rect { x: ox + r.x * f, y: oy + r.y * f, width: r.width * f, height: r.height * f }
    }

    /// The canvas less the on-screen keyboard's panel: the screen windows
    /// are laid out on and the magnifier views (logical pixels).
    pub fn screen(&self) -> (f64, f64) {
        let (w, h) = (f64::from(self.size.0), f64::from(self.size.1));
        (w, h - self.panel_height())
    }

    /// The on-screen keyboard's panel's height (logical; 0 without it).
    pub fn panel_height(&self) -> f64 {
        let (w, h) = (f64::from(self.size.0), f64::from(self.size.1));
        if self.osk.is_some() { osk::panel_height(w, h) } else { 0.0 }
    }

    /// The keyboard's panel in display pixels: x, y, width, height.
    pub fn panel_place(&self) -> (i64, i64, i64, i64) {
        let s = self.desk_scale;
        let top = (self.screen().1 * s).round() as i64;
        let (w, h) = self.buffer_size();
        (0, top, i64::from(w), i64::from(h) - top)
    }

    /// Where each shown window is on the canvas, and the keyboard's panel,
    /// for assistive technology.
    pub fn places(&self) -> Vec<Place> {
        self.scene
            .iter()
            .filter_map(|p| {
                let k = self.windows.get(&p.id)?;
                Some(Place { window: p.id, rect: self.on_canvas(p.rect), size: (f64::from(k.info.width), f64::from(k.info.height)) })
            })
            .chain(self.osk.map(|_| {
                let (w, top, h) = (f64::from(self.size.0), self.screen().1, self.panel_height());
                Place { window: OSK, rect: Rect { x: 0.0, y: top, width: w, height: h }, size: (w, h) }
            }))
            .collect()
    }

    /// A session window to show (or shown anew): laid out again.
    pub fn window_added(&mut self, info: desktop::Shown) {
        let (states, scale) = self.windows.get(&info.id).map_or((WindowStates::default(), 1.0), |k| (k.states, k.scale));
        self.windows.insert(info.id, Known { info, states, scale });
        self.relayout();
    }

    /// A window gone: laid out again.
    pub fn window_removed(&mut self, id: WindowId) {
        self.windows.remove(&id);
        if self.focus == Some(id) {
            self.focus = None;
        }
        if self.pointer == Some(id) {
            self.pointer = None;
        }
        self.relayout();
    }

    /// A window's new picture, at its (logical) size: only its place drawn
    /// again, unless its size changed (laid out again).
    pub fn window_drawn(&mut self, id: WindowId, width: u32, height: u32) {
        let Some(k) = self.windows.get_mut(&id) else { return };
        if (k.info.width, k.info.height) != (width, height) {
            (k.info.width, k.info.height) = (width, height);
            self.relayout();
        } else if !self.redraw.windows.contains(&id) {
            self.redraw.windows.push(id);
        }
    }

    /// A popup's new rules (numbered `rules`, draft 41): laid out again.
    pub fn repositioned(&mut self, id: WindowId, positioner: Option<pw_proto::common::Positioner>, rules: u32) {
        if let Some(k) = self.windows.get_mut(&id) {
            (k.info.positioner, k.info.rules) = (positioner, rules);
        }
        self.relayout();
    }

    /// The session's layout, and whether this viewer is its authority.
    pub fn layout_changed(&mut self, record: &LayoutRecord, authority: bool) {
        self.layout = record.clone();
        self.authority = authority;
        self.relayout();
    }

    /// The on-screen keyboard setting: shown or hidden, and the screen
    /// above it laid out again. Whether it changed.
    pub fn set_osk(&mut self, on: bool) -> bool {
        if on == self.osk.is_some() {
            return false;
        }
        self.osk = on.then(Keyboard::default);
        self.over_osk = false;
        self.magnifier.set(self.magnify, self.screen());
        self.relayout();
        self.redraw.keyboard = self.osk.is_some();
        true
    }

    /// The events a key of the keyboard gave, for the window keys go to.
    fn keyed(&self, events: Vec<InputEvent>) -> Vec<UiEvent> {
        let target = self.focus();
        target.map_or_else(Vec::new, |window| events.into_iter().map(|event| UiEvent::Input { window, event }).collect())
    }

    /// The magnifier setting: windows are asked for their new sharp scales.
    /// Whether the view changed (then it's all drawn again).
    pub fn set_magnifier(&mut self, setting: f64) -> bool {
        self.magnify = setting;
        let moved = self.magnifier.set(setting, self.screen());
        if moved {
            self.rescene();
            self.redraw.all = true;
        }
        moved
    }

    /// Window `id`'s text caret is at `r` (its logical pixels; None: no
    /// text field): magnified, a caret that moved is pushed into view.
    /// Whether the view moved.
    pub fn caret_moved(&mut self, id: WindowId, r: Option<Rect>) -> bool {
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
    pub fn focus_moved(&mut self, id: WindowId, focus: u64, bounds: Option<[f64; 4]>) -> bool {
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
        if moved {
            self.redraw.all = true;
        }
        // The pointer, unmoved, is over another place now: the window under
        // it hears so, as though it had moved there, so a click goes where
        // it shows.
        if moved && let Some((x, y)) = self.native_pointer {
            let (x, y) = self.to_layout(x, y);
            self.at = (x, y);
            let heard = self.pointer_at(x, y);
            self.sent.extend(heard);
        }
        moved
    }

    /// The pointer at layout point `(x, y)`: leaving the window it was over
    /// for the one there, in that window's coordinates.
    /// The window a drag was over, left if it isn't `now` (and still shown).
    fn drag_left(&mut self, now: Option<WindowId>) -> Option<UiEvent> {
        let last = self.dragging.filter(|&l| Some(l) != now)?;
        self.dragging = now;
        self.windows.contains_key(&last).then_some(UiEvent::DragLeave { window: last })
    }

    fn pointer_at(&mut self, x: f64, y: f64) -> Vec<UiEvent> {
        let mut out = Vec::new();
        let under = desktop::hit(&self.scene, x, y);
        if let Some(last) = self.pointer.filter(|&l| Some(l) != under.map(|u| u.0)) {
            out.push(UiEvent::Input { window: last, event: InputEvent::PointerLeave });
        }
        self.pointer = under.map(|u| u.0);
        if let Some((window, x, y)) = under {
            out.push(UiEvent::Input { window, event: InputEvent::PointerMotion { x, y } });
        }
        out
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
        self.redraw.keyboard = true;
        Some(self.keyed(events))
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
            self.sent.push(UiEvent::SetLayout(record));
        }
    }

    /// Window management's keys and drags; true when it took the event.
    fn manage_input(&mut self, event: &InputEvent) -> bool {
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
                            self.sent.push(UiEvent::Close { window });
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

    /// The session gives `window` the focus (a spent activation token, draft
    /// 31: an app's action invoked, or a launch): it takes the keys, and the
    /// layout's authority shows its workspace and floats it above the others.
    pub fn activate(&mut self, window: WindowId) {
        if !self.windows.contains_key(&window) {
            return;
        }
        self.focus = Some(window);
        if self.authority {
            let mut record = self.layout.clone();
            let holds = |ws: &vp::Workspace| {
                ws.fullscreen == window || ws.floating.iter().any(|f| f.window == window) || tiles_hold(ws.tiles.as_ref(), window)
            };
            if let Some(ws) = record.workspaces.iter().find(|ws| holds(ws)) {
                record.active_workspace = ws.id;
            }
            record.focus = window;
            self.publish(record);
        }
        let told = self.tell_focus();
        self.sent.extend(told);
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
        if let Some(ws) = record.workspaces.iter_mut().find(|w| w.id == active) {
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
            self.redraw.all = true;
            self.sent.push(UiEvent::SetLayout(record));
        }
    }

    /// The canvas's events, as the session's windows' (see the module
    /// docs). What window management sent meanwhile (the layout, sizes) is
    /// [`Canvas::take_sent`]'s, to go to the shell first.
    pub fn translate(&mut self, event: UiEvent) -> Vec<UiEvent> {
        let mut out = self.translate_event(event);
        out.extend(self.tell_focus());
        out
    }

    /// The window keys go to, if the canvas has the keyboard.
    fn keyboard_window(&self) -> Option<WindowId> {
        let target = self.focus();
        target.filter(|_| self.canvas_focused)
    }

    /// Tells the window that lost the keyboard and the one that has it now
    /// (draft 37), when that changed: a click, Super+arrows, or the display
    /// focusing the canvas or something else.
    fn tell_focus(&mut self) -> Vec<UiEvent> {
        let now = self.keyboard_window();
        if now == self.told_focus {
            return Vec::new();
        }
        let gone = self.told_focus.filter(|w| self.windows.contains_key(w));
        self.told_focus = now;
        let lost = gone.map(|window| UiEvent::Input { window, event: InputEvent::KeyboardFocus { focused: false } });
        let got = now.map(|window| UiEvent::Input { window, event: InputEvent::KeyboardFocus { focused: true } });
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
                    self.redraw.all = true;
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
                    let target = self.focus();
                    target.map(|window| UiEvent::Input { window, event }).into_iter().collect()
                }
            },
            UiEvent::Resize { window: CANVAS, width, height, scale, .. } => {
                self.size = (width.max(1), height.max(1));
                self.desk_scale = scale;
                self.magnifier.set(self.magnify, self.screen());
                // As the authority, the layout says its new screen.
                self.relayout();
                Vec::new()
            }
            UiEvent::WindowShown { window: CANVAS, shown } => vec![UiEvent::WindowShown { window: 0, shown }],
            UiEvent::Close { window: CANVAS } | UiEvent::PopupPlaced { window: CANVAS, .. } => Vec::new(),
            // A device's drag over the canvas is over the window under it.
            UiEvent::DragOver { window: CANVAS, x, y, types, actions } => {
                let (x, y) = self.to_layout(x, y);
                let under = desktop::hit(&self.scene, x, y);
                if !types.is_empty() {
                    self.drag_types.clear();
                    self.drag_types.extend(types.into_iter().take(pw_proto::records::MAX_CLIPBOARD_TYPES));
                }
                let entered = under.is_some_and(|u| self.dragging != Some(u.0));
                let mut out: Vec<UiEvent> = self.drag_left(under.map(|u| u.0)).into_iter().collect();
                self.dragging = under.map(|u| u.0);
                if let Some((window, x, y)) = under {
                    // Its types as it enters a window; then where it is.
                    let types = if entered { self.drag_types.clone() } else { Vec::new() };
                    out.push(UiEvent::DragOver { window, x, y, types, actions });
                }
                out
            }
            UiEvent::DragLeave { window: CANVAS } => self.drag_left(None).into_iter().collect(),
            // Dropped on the window it's over; off every window, it left.
            UiEvent::Drop { window: CANVAS, x, y, action } => {
                let (x, y) = self.to_layout(x, y);
                let under = desktop::hit(&self.scene, x, y).filter(|u| Some(u.0) == self.dragging);
                match under {
                    Some((window, x, y)) => {
                        self.dragging = None;
                        vec![UiEvent::Drop { window, x, y, action }]
                    }
                    None => self.drag_left(None).into_iter().collect(),
                }
            }
            other => vec![other],
        }
    }
}

/// Takes `window` out of every workspace.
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

#[cfg(test)]
mod tests {
    use super::*;
    use pw_proto::common::{InputEvent as E, Key, Modifiers};

    fn shown(id: WindowId, width: u32, height: u32) -> desktop::Shown {
        desktop::Shown { id, width, height, role: WindowRole::Toplevel, parent: 0, positioner: None, rules: 0 }
    }

    /// An authority's canvas of `size` with toplevels `(id, width, height)`,
    /// laid out, and what that sent taken.
    fn authority(size: (u32, u32), windows: &[(WindowId, u32, u32)]) -> Canvas {
        let mut c = Canvas { size, authority: true, ..Canvas::default() };
        for &(id, w, h) in windows {
            c.windows.insert(id, Known { info: shown(id, w, h), states: Default::default(), scale: 1.0 });
        }
        c.relayout();
        c
    }

    fn canvas_input(event: E) -> UiEvent {
        UiEvent::Input { window: CANVAS, event }
    }

    fn layouts(events: Vec<UiEvent>) -> Vec<LayoutRecord> {
        events.into_iter().filter_map(|e| if let UiEvent::SetLayout(r) = e { Some(r) } else { None }).collect()
    }

    #[test]
    fn a_drag_over_the_canvas_is_over_the_window_under_it_and_drops_there() {
        let mut c = authority((200, 100), &[(1, 10, 10), (2, 10, 10)]);
        c.take_sent();
        let middle =
            |c: &Canvas, id| c.scene.iter().find(|p| p.id == id).map(|p| (p.rect.x, p.rect.y, p.rect.width, p.rect.height)).unwrap();
        let ((x1, y1, w1, _), (x2, y2, ..)) = (middle(&c, 1), middle(&c, 2));
        let types = vec!["text/plain;charset=utf-8".to_string()];
        let over = |c: &mut Canvas, x, y| c.translate(UiEvent::DragOver { window: CANVAS, x, y, types: types.clone(), actions: 1 });
        // Into the first, its own coordinates.
        assert_eq!(over(&mut c, x1 + 5.0, y1 + 6.0), [UiEvent::DragOver { window: 1, x: 5.0, y: 6.0, types: types.clone(), actions: 1 }]);
        // Moved within it: no types again (the display gave them once).
        let moved = c.translate(UiEvent::DragOver { window: CANVAS, x: x1 + 6.0, y: y1 + 6.0, types: Vec::new(), actions: 1 });
        assert_eq!(moved, [UiEvent::DragOver { window: 1, x: 6.0, y: 6.0, types: Vec::new(), actions: 1 }]);
        // Across to the second: the first left first, the second given the
        // drag's types though the display gave none this time.
        assert_eq!(
            c.translate(UiEvent::DragOver { window: CANVAS, x: x2 + 3.0, y: y2 + 4.0, types: Vec::new(), actions: 1 }),
            [UiEvent::DragLeave { window: 1 }, UiEvent::DragOver { window: 2, x: 3.0, y: 4.0, types: types.clone(), actions: 1 }]
        );
        // Dropped there.
        assert_eq!(
            c.translate(UiEvent::Drop { window: CANVAS, x: x2 + 3.0, y: y2 + 4.0, action: 1 }),
            [UiEvent::Drop { window: 2, x: 3.0, y: 4.0, action: 1 }]
        );
        // A drag that leaves the canvas leaves its window, and a drop after
        // drops nothing; one dropped on another window than it was over
        // only leaves that one.
        over(&mut c, x1 + 5.0, y1 + 6.0);
        assert_eq!(c.translate(UiEvent::DragLeave { window: CANVAS }), [UiEvent::DragLeave { window: 1 }]);
        assert_eq!(c.translate(UiEvent::Drop { window: CANVAS, x: x1 + w1 / 2.0, y: y1 + 1.0, action: 1 }), []);
        over(&mut c, x2 + 3.0, y2 + 4.0);
        assert_eq!(c.translate(UiEvent::Drop { window: CANVAS, x: x1 + 5.0, y: y1 + 6.0, action: 1 }), [UiEvent::DragLeave { window: 2 }]);
        // A window gone meanwhile isn't told it was left.
        over(&mut c, x1 + 5.0, y1 + 6.0);
        c.windows.remove(&1);
        assert_eq!(c.translate(UiEvent::DragLeave { window: CANVAS }), []);
    }

    #[test]
    fn the_window_keys_go_to_hears_it_has_the_keyboard_while_the_canvas_has_it() {
        let mut c = authority((200, 100), &[(1, 10, 10)]);
        c.take_sent();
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
        let told = |c: &mut Canvas, event: E| {
            let out = c.translate(canvas_input(event));
            focus_of(c.take_sent().into_iter().chain(out).collect())
        };
        assert!(told(&mut c, E::PointerMotion { x: 50.0, y: 20.0 }).is_empty(), "the canvas hasn't the keyboard");
        assert_eq!(told(&mut c, E::KeyboardFocus { focused: true }), [(1, true)], "the display focused the canvas");
        assert_eq!(told(&mut c, E::KeyboardFocus { focused: true }), [], "once");
        // A second window tiles to the right: with none clicked yet, the
        // newest has the keys. A click on the first moves them back.
        c.window_added(shown(2, 10, 10));
        assert_eq!(focus_of(c.take_sent()), [(1, false), (2, true)], "told as the window came, before any input");
        let left = c.scene.iter().find(|p| p.id == 1).map(|p| (p.rect.x + 5.0, p.rect.y + 5.0)).expect("placed");
        assert_eq!(told(&mut c, E::PointerMotion { x: left.0, y: left.1 }), []);
        assert_eq!(told(&mut c, E::PointerButton { button: 0, pressed: true }), [(2, false), (1, true)]);
        told(&mut c, E::PointerButton { button: 0, pressed: false });
        // Super+Right moves them on.
        let key =
            |code: &str, pressed| E::Key(Key { code: code.into(), pressed, modifiers: Modifiers(Modifiers::META), ..Default::default() });
        assert_eq!(told(&mut c, key("ArrowRight", true)), [(1, false), (2, true)]);
        told(&mut c, key("ArrowRight", false));
        // The display focused something else.
        assert_eq!(told(&mut c, E::KeyboardFocus { focused: false }), [(2, false)]);
        assert_eq!(told(&mut c, key("ArrowLeft", true)), [], "no keyboard, nothing told");
    }

    #[test]
    fn a_point_in_a_window_is_shown_where_its_pointer_events_come_from() {
        let mut c = authority((200, 100), &[(1, 10, 10), (2, 10, 10)]);
        c.take_sent();
        // The right tile's (5, 5), as the pointer there is told to it.
        let told = c.translate(canvas_input(E::PointerMotion { x: 150.0, y: 20.0 })).into_iter().find_map(|e| match e {
            UiEvent::Input { window, event: E::PointerMotion { x, y } } => Some((window, x, y)),
            _ => None,
        });
        let (window, x, y) = told.expect("the pointer reached a window");
        let shown = c.window_on_canvas(window, Rect { x, y, width: 1.0, height: 1.0 }).expect("shown");
        assert_eq!((shown.x, shown.y), (150.0, 20.0));
        assert_eq!(c.window_on_canvas(99, Rect::default()), None, "no such window");
    }

    #[test]
    fn super_keys_and_drags_manage_windows_and_go_no_further() {
        let mut c = authority((200, 100), &[(1, 10, 10), (2, 10, 10)]);
        c.take_sent();
        let key = |code: &str, pressed, modifiers| {
            canvas_input(E::Key(Key { code: code.into(), pressed, modifiers: Modifiers(modifiers), ..Default::default() }))
        };
        // Click window 2 for focus, then Super+Shift+2 sends it to workspace 2.
        c.translate(canvas_input(E::PointerMotion { x: 150.0, y: 20.0 }));
        c.translate(canvas_input(E::PointerButton { button: 0, pressed: true }));
        c.translate(canvas_input(E::PointerButton { button: 0, pressed: false }));
        assert!(c.translate(key("MetaLeft", true, 0)).len() == 1, "Super alone still reaches the session");
        let meta_shift = Modifiers::META | Modifiers::SHIFT;
        assert!(c.translate(key("Digit2", true, meta_shift)).is_empty(), "taken");
        assert!(c.translate(key("Digit2", false, meta_shift)).is_empty(), "its release too");
        let record = layouts(c.take_sent()).pop().expect("the layout sent");
        let ws2 = record.workspaces.iter().find(|w| w.id == 2).expect("workspace 2 made");
        assert!(tiles_hold(ws2.tiles.as_ref(), 2) && !tiles_hold(record.workspaces[0].tiles.as_ref(), 2), "{record:?}");
        assert!(c.scene.iter().all(|p| p.id != 2), "off the screen");
        assert!(c.take_redraw().all, "drawn again");
        // Super+2 shows workspace 2.
        c.translate(key("Digit2", true, Modifiers::META));
        assert_eq!(layouts(c.take_sent()).pop().map(|r| r.active_workspace), Some(2));
        assert!(c.scene.iter().any(|p| p.id == 2) && c.scene.iter().all(|p| p.id != 1));
        // Super+drag floats window 2 and moves it; Super+right-drag resizes it.
        c.translate(canvas_input(E::PointerMotion { x: 50.0, y: 50.0 }));
        assert!(c.translate(canvas_input(E::PointerButton { button: 0, pressed: true })).is_empty());
        assert!(c.translate(canvas_input(E::PointerMotion { x: 60.0, y: 55.0 })).is_empty());
        assert!(c.translate(canvas_input(E::PointerButton { button: 0, pressed: false })).is_empty());
        let floated = |c: &Canvas| c.layout.workspaces.iter().flat_map(|w| &w.floating).find(|f| f.window == 2).and_then(|f| f.rect);
        assert_eq!(floated(&c), Some(Rect { x: 10.0, y: 5.0, width: 200.0, height: 100.0 }), "moved by (10, 5)");
        c.translate(canvas_input(E::PointerButton { button: 2, pressed: true }));
        c.translate(canvas_input(E::PointerMotion { x: 0.0, y: 0.0 }));
        c.translate(canvas_input(E::PointerButton { button: 2, pressed: false }));
        assert_eq!(
            floated(&c).map(|r| (r.width, r.height)),
            Some((140.0, 50.0)),
            "resized by the drag (-60, -55), no shorter than the least"
        );
        // Without Super, clicks reach the window.
        c.translate(key("MetaLeft", false, 0));
        let out = c.translate(canvas_input(E::PointerButton { button: 0, pressed: true }));
        assert_eq!(out, [UiEvent::Input { window: 2, event: E::PointerButton { button: 0, pressed: true } }]);
    }

    #[test]
    fn magnified_the_canvas_follows_the_pointer_caret_and_focus_and_windows_draw_sharper() {
        let mut c = authority((200, 100), &[(1, 100, 100), (2, 100, 100)]);
        c.take_sent();
        c.take_redraw();
        let rect = |x, y, width, height| Rect { x, y, width, height };
        // Twice: the tiles are asked to draw at 2, to stay sharp.
        assert!(c.set_magnifier(2.0));
        assert!(c.take_redraw().all);
        let resizes = c.take_sent();
        assert!(
            resizes.contains(&UiEvent::Resize { window: 1, width: 100, height: 100, scale: 2.0, states: Default::default() }),
            "{resizes:?}"
        );
        // The pointer near the right edge: the view follows it, and the
        // point under it is where it would be unmagnified.
        let out = c.translate(canvas_input(E::PointerMotion { x: 190.0, y: 50.0 }));
        assert_eq!(out, [UiEvent::Input { window: 2, event: E::PointerMotion { x: 90.0, y: 50.0 } }]);
        assert_eq!(c.magnifier.view(), magnify::View { x: 95.0, y: 25.0, zoom: 2.0 });
        assert!(c.take_redraw().all, "the view moved");
        // Placed magnified: window 2's left edge (layout x 100) is at canvas 10.
        let p2 = c.scene.iter().find(|p| p.id == 2).unwrap().clone();
        assert_eq!(c.place(&p2).0, 10);
        // A caret moving off the view (window 2's x 60 is the layout's 160)
        // is pushed in with a margin; the same caret again moves nothing.
        c.translate(canvas_input(E::PointerMotion { x: 0.0, y: 0.0 }));
        c.take_sent();
        assert!(c.caret_moved(2, Some(rect(60.0, 10.0, 2.0, 16.0))));
        assert_eq!(c.magnifier.view().x, 160.0 + 2.0 + 10.0 - 100.0);
        // The pointer, still at the canvas's corner, is over layout x 72 now:
        // window 1 hears so.
        assert_eq!(c.take_sent(), [UiEvent::Input { window: 1, event: E::PointerMotion { x: 72.0, y: 0.0 } }]);
        // The pointer takes the view back; the caret unmoved doesn't take it again.
        c.translate(canvas_input(E::PointerMotion { x: 0.0, y: 0.0 }));
        assert!(!c.caret_moved(2, Some(rect(60.0, 10.0, 2.0, 16.0))), "not moved");
        // The accessibility focus too, once per node.
        c.translate(canvas_input(E::PointerMotion { x: 0.0, y: 0.0 }));
        assert!(c.focus_moved(1, 5, Some([10.0, 60.0, 20.0, 20.0])));
        assert_eq!(c.magnifier.view().y, 80.0 + 5.0 - 50.0);
        c.translate(canvas_input(E::PointerMotion { x: 0.0, y: 0.0 }));
        assert!(!c.focus_moved(1, 5, Some([10.0, 60.0, 20.0, 20.0])), "the same node");
        // Off: the whole canvas, and windows back at the display's scale.
        c.take_sent();
        assert!(c.set_magnifier(0.0));
        assert_eq!(c.magnifier.view(), magnify::View::WHOLE);
        let resizes = c.take_sent();
        assert!(resizes.iter().any(|e| matches!(e, UiEvent::Resize { window: 1, scale, .. } if *scale == 1.0)), "{resizes:?}");
        assert!(!c.caret_moved(2, Some(rect(0.0, 0.0, 2.0, 16.0))), "unmagnified, nothing follows");
    }

    #[test]
    fn the_on_screen_keyboard_takes_the_canvas_foot_and_types_into_the_focused_window() {
        use pw_proto::common::{A11yAction, TextEdit};
        let mut c = authority((300, 200), &[(1, 300, 200)]);
        c.take_sent();
        // On: an 80-pixel panel (four fifths of a 20-pixel unit, five rows),
        // and the window tiled in the 120 above it.
        assert!(c.set_osk(true));
        assert!(!c.set_osk(true), "once");
        assert_eq!(c.layout.screen_height, 120.0);
        assert_eq!(c.panel_place(), (0, 120, 300, 80));
        let redraw = c.take_redraw();
        assert!(redraw.all && redraw.keyboard, "{redraw:?}");
        let resizes = c.take_sent();
        assert!(resizes.iter().any(|e| matches!(e, UiEvent::Resize { window: 1, width: 300, height: 120, .. })), "{resizes:?}");
        assert_eq!(c.places().last().map(|p| (p.window, p.rect.y, p.rect.height)), Some((OSK, 120.0, 80.0)));
        // The pointer from the window onto the keyboard: the window hears it
        // leave; a press and release on A type an a into it.
        c.translate(canvas_input(E::PointerMotion { x: 50.0, y: 50.0 }));
        let key = |code: &str| {
            Keyboard::keys(300.0, 80.0).find(|((r, col), _)| Keyboard::cap(*r, *col).unwrap().code == code).map(|(_, r)| r).unwrap()
        };
        let a = key("KeyA");
        let (x, y) = (a.x + a.width / 2.0, 120.0 + a.y + a.height / 2.0);
        let out = c.translate(canvas_input(E::PointerMotion { x, y }));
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
        c.take_redraw();
        let out = c.translate(canvas_input(E::PointerButton { button: 0, pressed: true }));
        assert_eq!(typed(out), [(true, "a".into()), (true, "text a".into())]);
        assert!(c.take_redraw().keyboard, "the key lit");
        // Released off the panel, the key is still let go.
        c.translate(canvas_input(E::PointerMotion { x: 50.0, y: 50.0 }));
        let out = c.translate(canvas_input(E::PointerButton { button: 0, pressed: false }));
        assert_eq!(typed(out), [(false, "a".into())]);
        // Assistive technology clicks a button: pressed and released.
        let tree = c.osk.unwrap().tree(300.0, 80.0);
        let b =
            tree.nodes.iter().find(|n| n.set.iter().any(|p| matches!(p, pw_proto::common::A11yProperty::Label(l) if l == "b"))).unwrap().id;
        let out = c.translate(UiEvent::A11yAction { window: OSK, action: A11yAction::Click { node: b } });
        assert_eq!(typed(out), [(true, "b".into()), (true, "text b".into()), (false, "b".into())]);
        // Off: the whole canvas is the screen again.
        assert!(c.set_osk(false));
        assert_eq!(c.layout.screen_height, 200.0);
    }

    #[test]
    fn the_authority_tiles_new_windows_and_input_goes_where_the_pointer_is() {
        let mut c = authority((200, 100), &[(1, 10, 10), (2, 10, 10)]);
        let sent = c.take_sent();
        let record = layouts(sent.clone()).pop().expect("the layout written");
        assert_eq!(
            record.workspaces[0].tiles.as_ref().map(|t| matches!(&t.node, Some(Node::Split(s)) if s.children.len() == 2)),
            Some(true)
        );
        assert!(sent.contains(&UiEvent::Resize { window: 1, width: 100, height: 100, scale: 1.0, states: Default::default() }), "{sent:?}");
        // The left half is window 1's, the right half 2's.
        let places: Vec<_> = c.scene.iter().map(|p| (p.id, c.place(p))).collect();
        assert_eq!(places, [(1, (0, 0, 100, 100)), (2, (100, 0, 100, 100))]);
        // A new picture draws only its place; a new size lays out again.
        c.window_drawn(1, 100, 100);
        assert!(c.take_redraw().all, "its tile's size, new to it");
        c.window_drawn(1, 100, 100);
        c.window_drawn(1, 100, 100);
        assert_eq!(c.take_redraw(), Redraw { windows: vec![1], ..Redraw::default() });
        c.window_drawn(1, 90, 100);
        assert!(c.take_redraw().all);
        // Pointer and keys.
        let out = c.translate(canvas_input(E::PointerMotion { x: 150.0, y: 20.0 }));
        assert_eq!(out, [UiEvent::Input { window: 2, event: E::PointerMotion { x: 50.0, y: 20.0 } }]);
        let out = c.translate(canvas_input(E::PointerMotion { x: 10.0, y: 20.0 }));
        assert_eq!(out[0], UiEvent::Input { window: 2, event: E::PointerLeave }, "leaving 2 for 1");
        c.translate(canvas_input(E::PointerButton { button: 0, pressed: true }));
        let key = E::Key(Key { code: "KeyA".into(), pressed: true, ..Default::default() });
        assert_eq!(c.translate(canvas_input(key.clone())), [UiEvent::Input { window: 1, event: key }], "keys to the window clicked");
        assert_eq!(c.translate(UiEvent::WindowShown { window: CANVAS, shown: false }), [UiEvent::WindowShown { window: 0, shown: false }]);
        assert_eq!(c.translate(UiEvent::ScreenReader { active: true }), [UiEvent::ScreenReader { active: true }], "the rest passes");
        // A window gone: laid out again, the pointer and keys no longer its.
        c.window_removed(1);
        assert!(c.focus.is_none() && c.scene.iter().all(|p| p.id != 1));
    }

    #[test]
    fn windows_coming_and_going_under_a_still_pointer_hear_it() {
        // The pointer on the canvas before any window is.
        let mut c = authority((200, 100), &[]);
        assert_eq!(c.translate(canvas_input(E::PointerMotion { x: 150.0, y: 20.0 })), []);
        // A window comes under it: it hears the pointer there, and a wheel goes to it.
        c.window_added(shown(1, 10, 10));
        let heard: Vec<_> = c.take_sent().into_iter().filter(|e| matches!(e, UiEvent::Input { .. })).collect();
        assert!(heard.contains(&UiEvent::Input { window: 1, event: E::PointerMotion { x: 150.0, y: 20.0 } }), "{heard:?}");
        let wheel = E::Scroll { dx: 0.0, dy: 15.0 };
        assert_eq!(c.translate(canvas_input(wheel.clone())), [UiEvent::Input { window: 1, event: wheel.clone() }]);
        // A second tiles to the right, under the pointer: 1 hears it leave, 2 come.
        c.window_added(shown(2, 10, 10));
        let pointer: Vec<_> = c
            .take_sent()
            .into_iter()
            .filter(|e| matches!(e, UiEvent::Input { event: E::PointerMotion { .. } | E::PointerLeave, .. }))
            .collect();
        assert_eq!(
            pointer,
            [
                UiEvent::Input { window: 1, event: E::PointerLeave },
                UiEvent::Input { window: 2, event: E::PointerMotion { x: 50.0, y: 20.0 } }
            ]
        );
        assert_eq!(c.translate(canvas_input(wheel.clone())), [UiEvent::Input { window: 2, event: wheel }]);
        // Another layout with the same window under it tells nothing again.
        c.relayout();
        assert!(!c.take_sent().iter().any(|e| matches!(e, UiEvent::Input { event: E::PointerMotion { .. }, .. })));
        // Gone from under it (1 keeps its half): the gone window hears
        // nothing, and a wheel goes nowhere.
        c.window_removed(2);
        assert!(!c.take_sent().iter().any(|e| matches!(e, UiEvent::Input { event: E::PointerMotion { .. } | E::PointerLeave, .. })));
        assert_eq!(c.translate(canvas_input(E::Scroll { dx: 0.0, dy: 15.0 })), []);
    }

    #[test]
    fn a_mirror_lays_the_layout_out_at_the_authoritys_screen_scaled_to_fit() {
        // The authority's 1280x800 halved onto 1000x400: 640x400, centred (180 to each side).
        let mut c = Canvas { size: (1000, 400), ..Canvas::default() };
        for id in [1, 2] {
            c.windows.insert(id, Known { info: shown(id, 640, 800), states: Default::default(), scale: 1.0 });
        }
        let tiles = vp::LayoutNode {
            node: Some(Node::Split(vp::Split {
                vertical: false,
                sizes: vec![1.0, 1.0],
                children: vec![vp::LayoutNode { node: Some(Node::Window(1)) }, vp::LayoutNode { node: Some(Node::Window(2)) }],
            })),
        };
        let record = LayoutRecord {
            workspaces: vec![vp::Workspace { id: 1, tiles: Some(tiles), ..Default::default() }],
            active_workspace: 1,
            screen_width: 1280.0,
            screen_height: 800.0,
            ..Default::default()
        };
        c.layout_changed(&record, false);
        assert!(c.take_sent().is_empty(), "a mirror sizes, places and writes nothing");
        let places: Vec<_> = c.scene.iter().map(|p| (p.id, c.place(p))).collect();
        assert_eq!(places, [(1, (180, 0, 320, 400)), (2, (500, 0, 320, 400))]);
        // The pointer maps back to the window's own points (its size the authority's tile).
        let out = c.translate(canvas_input(E::PointerMotion { x: 600.0, y: 100.0 }));
        assert_eq!(out, [UiEvent::Input { window: 2, event: E::PointerMotion { x: 200.0, y: 200.0 } }]);
        assert!(c.translate(canvas_input(E::PointerMotion { x: 50.0, y: 100.0 })).len() == 1, "left 2");
        // Without the authority's screen, it lays out at its own (as before draft 30).
        c.layout.screen_width = 0.0;
        c.rescene();
        assert_eq!(c.scene[0].rect.width, 500.0);
    }

    #[test]
    fn the_session_focusing_a_window_shows_its_workspace_and_gives_it_the_keys() {
        let mut c = authority((200, 100), &[(1, 10, 10), (2, 10, 10)]);
        let key = |code: &str| {
            canvas_input(E::Key(Key { code: code.into(), pressed: true, modifiers: Modifiers(Modifiers::META), ..Default::default() }))
        };
        c.translate(canvas_input(E::KeyboardFocus { focused: true }));
        c.focus = Some(2);
        // 2 to workspace 2, then back to workspace 1, where 1 is.
        c.translate(canvas_input(E::Key(Key {
            code: "Digit2".into(),
            pressed: true,
            modifiers: Modifiers(Modifiers::META | Modifiers::SHIFT),
            ..Default::default()
        })));
        c.translate(key("Digit1"));
        c.activate(1);
        c.take_sent();
        assert_eq!((c.layout.active_workspace, c.focus), (1, Some(1)));
        // The session focuses 2: its workspace shown, the focus the layout's,
        // and 1 told it lost the keys, 2 that it has them.
        c.activate(2);
        let sent = c.take_sent();
        let record = layouts(sent.clone()).pop().expect("written");
        assert_eq!((record.active_workspace, record.focus), (2, 2));
        assert_eq!(c.focus, Some(2));
        let focus = |window, focused| UiEvent::Input { window, event: E::KeyboardFocus { focused } };
        assert!(sent.contains(&focus(1, false)) && sent.contains(&focus(2, true)), "{sent:?}");
        // Again: nothing changes. A window gone (or never there): nothing.
        c.activate(2);
        assert!(c.take_sent().is_empty());
        c.activate(9);
        assert!(c.take_sent().is_empty());
        assert_eq!(c.focus, Some(2));
        // A mirror: the keys only (the authority writes the layout).
        c.authority = false;
        c.activate(1);
        assert_eq!(c.take_sent(), [focus(2, false), focus(1, true)]);
        assert_eq!(c.layout.active_workspace, 2);
    }

    #[test]
    fn the_authority_writes_its_screen_and_keys_close_fullscreen_and_move_the_focus() {
        let mut c = authority((200, 100), &[(1, 10, 10), (2, 10, 10), (3, 10, 10)]);
        let last_layout = |events: Vec<UiEvent>| layouts(events).pop();
        let record = last_layout(c.take_sent()).expect("written");
        assert_eq!((record.screen_width, record.screen_height), (200.0, 100.0), "its screen, for mirrors");
        c.translate(UiEvent::Resize { window: CANVAS, width: 300, height: 120, scale: 1.0, states: Default::default() });
        let record = last_layout(c.take_sent()).expect("written again");
        assert_eq!((record.screen_width, record.screen_height), (300.0, 120.0), "and when it changes");
        let key = |code: &str| {
            canvas_input(E::Key(Key { code: code.into(), pressed: true, modifiers: Modifiers(Modifiers::META), ..Default::default() }))
        };
        // Three tiles side by side: 1, 2, 3. The focus on 1, then right twice.
        c.focus = Some(1);
        assert!(c.translate(key("ArrowRight")).is_empty(), "taken");
        assert_eq!(c.focus, Some(2));
        c.translate(key("ArrowRight"));
        assert_eq!(c.focus, Some(3));
        c.translate(key("ArrowRight"));
        assert_eq!(c.focus, Some(3), "nothing further right");
        assert_eq!(last_layout(c.take_sent()).map(|r| r.focus), Some(3), "the focus is the layout's");
        // Super+F: 3 covers the screen, sized to it; again, back to its tile.
        c.translate(key("KeyF"));
        assert_eq!(c.layout.workspaces[0].fullscreen, 3);
        assert_eq!(c.scene.last().map(|p| (p.id, p.rect.width, p.rect.height)), Some((3, 300.0, 120.0)));
        let fullscreen = WindowStates { fullscreen: true, maximized: false };
        assert!(
            c.take_sent().contains(&UiEvent::Resize { window: 3, width: 300, height: 120, scale: 1.0, states: fullscreen }),
            "told it's fullscreen"
        );
        c.translate(key("KeyF"));
        assert_eq!(c.layout.workspaces[0].fullscreen, 0);
        let back = c.take_sent();
        assert!(
            back.iter().any(|e| matches!(e, UiEvent::Resize { window: 3, states, .. } if *states == Default::default())),
            "and that it's not: {back:?}"
        );
        // An app asks (draft 34): the same, and asking again changes nothing.
        c.set_fullscreen(2, true);
        assert_eq!(c.layout.workspaces[0].fullscreen, 2);
        assert!(c.take_sent().contains(&UiEvent::Resize { window: 2, width: 300, height: 120, scale: 1.0, states: fullscreen }));
        c.set_fullscreen(2, true);
        assert!(c.take_sent().is_empty(), "already fullscreen");
        c.set_fullscreen(2, false);
        assert_eq!(c.layout.workspaces[0].fullscreen, 0);
        c.take_sent();
        // The display's scale changes (draft 35): every window is told.
        c.translate(UiEvent::Resize { window: CANVAS, width: 300, height: 120, scale: 2.0, states: Default::default() });
        let scaled = c.take_sent();
        for id in 1..=3 {
            assert!(
                scaled.iter().any(|e| matches!(e, UiEvent::Resize { window, scale, .. } if *window == id && *scale == 2.0)),
                "{scaled:?}"
            );
        }
        // Super+W asks the focused window's app to close it.
        assert!(c.translate(key("KeyW")).is_empty());
        assert!(c.take_sent().contains(&UiEvent::Close { window: 3 }));
        // Not the authority: Super+W is the session's.
        c.authority = false;
        assert_eq!(c.translate(key("KeyW")).len(), 1);
    }
}
