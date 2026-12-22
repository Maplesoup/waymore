//! Desktop mode: the whole session as one desktop in one full-screen native
//! window, laid out by the session layout record, instead of each remote
//! window as a native window of its own. Its window manager and input are
//! the viewer SDK's (`pw_viewer_sdk::canvas`: tiling, workspaces, Super
//! keys, mirroring another viewer's layout, the magnifier's view and the
//! on-screen keyboard's input); this is the drawing:
//!
//! - [`DesktopMode`] is the presenter: it keeps every window's latest
//!   picture, composes them into one canvas where the SDK places them
//!   (nearest neighbour, bottom to top; a window's predicted scroll shifts
//!   its rows as it's composed, as a window of its own is painted), paints
//!   the on-screen keyboard over
//!   the canvas's foot, and shows the canvas as a single native window, made
//!   full screen.
//! - [`Canvas::translate`] sits between the native window and the viewer
//!   shell, passing the native window's events through the SDK's.
//!
//! For screen readers, each placed window's tree is grafted under the
//! canvas's window where the window is drawn (`a11y::Grafts`); actions
//! there go to that window.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use pw_proto::common::{A11yUpdate, Selection, WindowRole};
use pw_proto::vp::{LayoutRecord, WindowId};
pub use pw_viewer_sdk::canvas::{CANVAS, OSK};
use pw_viewer_sdk::{
    Presenter, RemoteWindow, UiEvent,
    canvas::{self as core, START_SIZE},
    desktop,
    osk::Keyboard,
    predict::TextOverlay,
};
use tokio::sync::mpsc::UnboundedSender;

use crate::{Command, DesktopPresenter, NewNative, Scroll, Shown, Sink};

/// A window's latest picture: its size in pixels, its pixels, and the
/// scroll predicted over it.
struct Picture {
    width: u32,
    height: u32,
    pixels: Arc<Vec<u8>>,
    /// Premultiplied BGRA: blended over what's under it (else copied).
    alpha: bool,
    scroll: Option<Scroll>,
}

impl Picture {
    /// `w`'s picture, if it has one, with its predicted scroll.
    fn of(w: &RemoteWindow) -> Option<Picture> {
        w.picture.as_ref().map(|p| Picture {
            width: p.width,
            height: p.height,
            pixels: p.pixels.clone(),
            alpha: p.alpha(),
            scroll: Scroll::of(w),
        })
    }
}

/// What the presenter and the input translator share.
pub struct Canvas {
    /// The SDK's window manager and input.
    core: core::Canvas,
    /// Bound: one per session window (the viewer SDK's limit); each
    /// window's latest picture, if it has one.
    pictures: BTreeMap<WindowId, Option<Picture>>,
    /// Where composed canvases go (the backend), and the colour filter
    /// they're painted through; none in tests.
    sink: Option<Sink>,
    filter: Option<pw_viewer_sdk::visual::Filter>,
    /// The cursor size last told the backend (outer None: none yet).
    cursor_size: Option<Option<f64>>,
    /// The fonts the on-screen keyboard's labels are in.
    fonts: Option<crate::echo::Fonts>,
    shell: UnboundedSender<UiEvent>,
    /// Two composed canvases, kept so a window's new picture recomposes
    /// only its place: the one shown last (which the backend may still be
    /// drawing from) and the other, composed into next.
    buffers: [Composed; 2],
    current: usize,
    /// Bound: one per session window, removed with it; each window's
    /// cursor, if it set one.
    cursors: BTreeMap<WindowId, pw_proto::common::Cursor>,
    /// The window whose cursor the canvas shows (outer None: none told yet).
    cursor_of: Option<Option<WindowId>>,
    /// Predictive echo: the text predicted in a window (only the one keys
    /// go to has any), and the window's logical size, drawn by the backend
    /// over the canvas where the window is.
    echo: Option<(WindowId, TextOverlay, (f64, f64))>,
    /// What the input aids hold, in words ([`pw_viewer_sdk::aids::Held`]),
    /// shown in the canvas's top-right corner while there is any.
    held: Option<String>,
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

/// The canvas, shared by [`DesktopMode`] and the translator.
pub type Shared = Arc<Mutex<Canvas>>;

/// A canvas whose window-level events (sizes, the layout, popup places) go
/// to the viewer shell through `shell`.
pub fn canvas(shell: UnboundedSender<UiEvent>) -> Shared {
    Arc::new(Mutex::new(Canvas {
        core: core::Canvas::default(),
        pictures: BTreeMap::new(),
        sink: None,
        filter: None,
        cursor_size: None,
        fonts: None,
        shell,
        buffers: Default::default(),
        current: 0,
        cursors: BTreeMap::new(),
        cursor_of: None,
        echo: None,
        held: None,
    }))
}

impl Canvas {
    /// Where translated events go: the viewer shell.
    pub fn shell(&self) -> UnboundedSender<UiEvent> {
        self.shell.clone()
    }

    /// The native window's events, as the session's windows' (the SDK's
    /// translation, after what its window management sent), with what that
    /// changed drawn.
    pub fn translate(&mut self, event: UiEvent) -> Vec<UiEvent> {
        let out = self.core.translate(event);
        let mut sent = self.core.take_sent();
        sent.extend(out);
        self.draw();
        self.show_cursor(None);
        sent
    }

    /// Shows the cursor of the window under the pointer (the default's over
    /// none), if that's another window's than shown, or `changed`'s, whose
    /// cursor changed.
    fn show_cursor(&mut self, changed: Option<WindowId>) {
        let under = self.core.pointer();
        if self.cursor_of == Some(under) && (changed.is_none() || changed != under) {
            return;
        }
        self.cursor_of = Some(under);
        let cursor = under.and_then(|w| self.cursors.get(&w)).cloned().unwrap_or_default();
        if let Some(sink) = &self.sink {
            sink.send(Command::Cursor(CANVAS, cursor));
        }
    }

    /// After the SDK's canvas was told something: what it sent goes to the
    /// shell, and what it asks is drawn.
    fn settle(&mut self) {
        for event in self.core.take_sent() {
            let _ = self.shell.send(event);
        }
        self.draw();
        // A window come, gone or moved under the pointer.
        self.show_cursor(None);
    }

    /// Draws what the SDK's canvas asks.
    fn draw(&mut self) {
        let redraw = self.core.take_redraw();
        if redraw.all {
            self.redraw();
        } else {
            for id in redraw.windows {
                self.redraw_window(id);
            }
        }
        if redraw.keyboard {
            self.redraw_osk();
        }
    }

    /// The keyboard's panel again, and its tree (a key lit, or labels shifted).
    fn redraw_osk(&mut self) {
        let shown = self.compose_window_rect(self.core.panel_place());
        if let Some(sink) = &self.sink {
            sink.send(Command::Present(CANVAS, Shown { filter: self.filter, ..shown }));
            if let Some(kb) = self.core.keyboard() {
                let (w, h) = (f64::from(self.core.size().0), self.core.panel_height());
                sink.send(Command::GraftA11y(CANVAS, OSK, kb.tree(w, h)));
            }
        }
    }

    /// Where what the aids hold is shown (buffer pixels), if anything is:
    /// the canvas's top-right corner, over the windows and unmagnified, as
    /// the keyboard is.
    fn held_place(&self) -> Option<(i64, i64, i64, i64)> {
        let text = self.held.as_deref()?;
        let scale = self.core.desk_scale();
        let size = (HELD_TEXT * scale) as f32;
        let wide = self.fonts.as_ref().and_then(|f| f.label_width(text, size)).unwrap_or(text.chars().count() as f32 * size * 0.55);
        let (pad, margin) = ((HELD_PAD * scale).round() as i64, (HELD_MARGIN * scale).round() as i64);
        let (w, h) = (wide.ceil() as i64 + 2 * pad, (HELD_TEXT * 1.8 * scale).round() as i64);
        let canvas = i64::from(self.core.buffer_size().0);
        Some(((canvas - margin - w).max(0), margin, w.min(canvas), h))
    }

    /// What the input aids hold changed (None: nothing): its corner of the
    /// canvas composed again, where it was and where it is.
    fn set_held(&mut self, held: Option<String>) {
        if held == self.held {
            return;
        }
        let before = self.held_place();
        self.held = held;
        let rect = match (before, self.held_place()) {
            (Some(a), Some(b)) => {
                let (x0, y0) = (a.0.min(b.0), a.1.min(b.1));
                Some((x0, y0, (a.0 + a.2).max(b.0 + b.2) - x0, (a.1 + a.3).max(b.1 + b.3) - y0))
            }
            (a, b) => a.or(b),
        };
        let Some(rect) = rect else { return };
        let shown = self.compose_window_rect(rect);
        if let Some(sink) = &self.sink {
            sink.send(Command::Present(CANVAS, Shown { filter: self.filter, ..shown }));
        }
    }

    /// Composes and shows the canvas, with where each window is for screen
    /// readers.
    fn redraw(&mut self) {
        let shown = self.compose();
        let places = self
            .core
            .places()
            .into_iter()
            .map(|p| crate::a11y::Place { window: p.window, rect: [p.rect.x, p.rect.y, p.rect.width, p.rect.height], size: p.size })
            .collect();
        if let Some(sink) = &self.sink {
            sink.send(Command::Present(CANVAS, Shown { filter: self.filter, ..shown }));
            sink.send(Command::GraftPlaces(CANVAS, places, self.core.focus().unwrap_or(0)));
        }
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
    /// The predicted text where its window is on the canvas (logical
    /// pixels, as the canvas is painted): moved to its place and stretched
    /// as its picture is; none if the window isn't shown.
    fn echo_on_canvas(&self) -> Option<TextOverlay> {
        let (id, overlay, (width, height)) = self.echo.as_ref()?;
        let p = self.core.scene().iter().find(|p| p.id == *id)?;
        let r = self.core.on_canvas(p.rect);
        Some(overlay.placed((r.x, r.y), (r.width / width.max(1.0), r.height / height.max(1.0))))
    }

    fn compose(&mut self) -> Shown {
        self.compose_into(None)
    }

    /// After window `id`'s new picture: only its place is recomposed (the
    /// windows it overlaps redrawn there, in order); the whole canvas if
    /// the size changed or it isn't placed.
    fn compose_window(&mut self, id: WindowId) -> Shown {
        let rect = self.core.scene().iter().find(|p| p.id == id).map(|p| self.core.place(p));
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
        let size = self.core.buffer_size();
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
            scale: self.core.desk_scale(),
            pixels: b.pixels.clone(),
            // Opaque: translucent windows are blended into it.
            alpha: false,
            text: self.echo_on_canvas(),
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
        let places: Vec<(WindowId, (i64, i64, i64, i64))> = self.core.scene().iter().map(|p| (p.id, self.core.place(p))).collect();
        let keyboard = self.core.keyboard().map(|kb| (*kb, self.core.panel_place(), self.fonts.clone()));
        let held = self.held_place().zip(self.held.clone());
        let fonts = self.fonts.clone();
        let scale = self.core.desk_scale();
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
            let Some(picture) = self.pictures.get(&id).and_then(Option::as_ref) else { continue };
            let (pw, ph, stride) = (picture.width, picture.height, picture.width as usize * 4);
            let own = |r: usize| picture.pixels.get(r * stride..(r + 1) * stride);
            // This window's part of the clip.
            let (ox0, oy0, ox1, oy1) = (x0.max(cx0), y0.max(cy0), (x0 + dw).min(cx1), (y0 + dh).min(cy1));
            if ox0 >= ox1 || oy0 >= oy1 {
                continue;
            }
            for y in oy0..oy1 {
                let sy = (((y - y0) * i64::from(ph)) / dh) as usize;
                // Under a predicted scroll, the row shifted into its place.
                let Some(src_row) = (match &picture.scroll {
                    Some(s) => s.row(sy, own),
                    None => own(sy),
                }) else {
                    continue;
                };
                let dst_row = &mut pixels[y as usize * width as usize * 4..][..width as usize * 4];
                for x in ox0..ox1 {
                    let sx = (((x - x0) * i64::from(pw)) / dw) as usize;
                    let (src, dst) = (&src_row[sx * 4..][..4], &mut dst_row[x as usize * 4..][..4]);
                    if picture.alpha {
                        // Premultiplied, over the (opaque) canvas.
                        let a = u32::from(src[3]);
                        for c in 0..3 {
                            dst[c] = (u32::from(src[c]) + (u32::from(dst[c]) * (255 - a) + 127) / 255).min(255) as u8;
                        }
                    } else {
                        dst.copy_from_slice(src);
                    }
                }
            }
        }
        // The keyboard over the windows' feet.
        if let Some((kb, place, fonts)) = keyboard {
            paint_keyboard(pixels, width as usize, &kb, place, (cx0, cy0, cx1, cy1), scale, fonts.as_ref());
        }
        // What the aids hold, over everything.
        if let Some(((x, y, w, h), text)) = held {
            let (x0, y0, x1, y1) = (x.max(cx0), y.max(cy0), (x + w).min(cx1), (y + h).min(cy1));
            for row in y0..y1 {
                for col in x0..x1 {
                    pixels[(row as usize * width as usize + col as usize) * 4..][..4].copy_from_slice(&HELD_PANEL);
                }
            }
            if let Some(fonts) = &fonts {
                fonts.label(pixels, width as usize, (x, y, w, h), (cx0, cy0, cx1, cy1), &text, (HELD_TEXT * scale) as f32, [0xff; 3]);
            }
        }
    }
}

/// What the aids hold: its text's height, the panel's padding beside it and
/// its margin from the canvas's corner (logical pixels), and its colour
/// (BGRA: the keyboard's latched accent, under white text).
const HELD_TEXT: f64 = 14.0;
const HELD_PAD: f64 = 10.0;
const HELD_MARGIN: f64 = 8.0;
const HELD_PANEL: [u8; 4] = [0xe4, 0x84, 0x35, 0xff];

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
            app_id: crate::jump_list::DESKTOP_APP_ID.into(),
            width: START_SIZE.0,
            height: START_SIZE.1,
            role: WindowRole::Toplevel,
            parent: 0,
            positioner: None,
            rules: 0,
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

    /// Tells the SDK's canvas something, then sends what it sent and draws
    /// what it asks.
    fn with<T>(&self, f: impl FnOnce(&mut core::Canvas) -> T) -> T {
        let mut c = self.canvas.lock().unwrap();
        let out = f(&mut c.core);
        c.settle();
        out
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
        self.canvas.lock().unwrap().redraw();
    }

    /// The session focuses a window (a spent activation token: an app's
    /// action invoked, a launch): the canvas comes forward, and the window
    /// takes its keys.
    fn focus(&mut self, w: &RemoteWindow) {
        self.inner.sink.send(Command::Activate(CANVAS, None));
        self.with(|c| c.activate(w.id));
    }

    fn state_requested(&mut self, w: &RemoteWindow, state: pw_proto::common::WindowState, on: bool) {
        // Fullscreen is the workspace's fullscreen window; tiles already fill
        // their place (maximized) and minimizing isn't a layout's yet.
        if state == pw_proto::common::WindowState::Fullscreen && w.role == WindowRole::Toplevel && w.parent == 0 {
            self.with(|c| {
                c.set_fullscreen(w.id, on);
                c.relayout();
            });
        }
    }

    fn settings_changed(&mut self, settings: &pw_proto::common::AccessibilitySettings) {
        self.inner.settings_changed(settings);
        let mut c = self.canvas.lock().unwrap();
        let filtered = c.filter != self.inner.filter;
        c.filter = self.inner.filter;
        // The magnifier zooms the canvas, and windows are asked to stay sharp;
        // the on-screen keyboard takes the canvas's foot.
        c.core.set_magnifier(settings.magnifier);
        if c.core.set_osk(settings.on_screen_keyboard) && !settings.on_screen_keyboard {
            self.inner.sink.send(Command::GraftGone(CANVAS, OSK));
        }
        // Large cursors, magnified with the screen: the canvas is the screen.
        let size = pw_viewer_sdk::visual::cursor_size(settings.cursor_size, c.core.zoom(), crate::cursor::desktop_size());
        if c.cursor_size != Some(size) {
            c.cursor_size = Some(size);
            self.inner.sink.send(Command::CursorSize(size));
        }
        c.settle();
        if filtered {
            // The canvas again (the backend repaints it all through the new filter).
            c.redraw();
        }
    }

    /// The magnifier follows the text caret.
    fn window_changed(&mut self, w: &RemoteWindow) {
        let caret = w.text_field.as_ref().and_then(|(f, _)| f.caret.as_ref()).and_then(|caret| caret.rect);
        self.with(|c| c.caret_moved(w.id, caret));
    }

    fn window_added(&mut self, w: &RemoteWindow) {
        let info = desktop::Shown {
            id: w.id,
            width: w.width,
            height: w.height,
            role: w.role,
            parent: w.parent,
            positioner: w.positioner,
            rules: w.rules,
        };
        self.canvas.lock().unwrap().pictures.insert(w.id, Picture::of(w));
        self.with(|c| c.window_added(info));
    }

    fn window_removed(&mut self, id: WindowId) {
        self.inner.sink.send(Command::GraftGone(CANVAS, id));
        self.inner.alert_gone(id);
        {
            let mut c = self.canvas.lock().unwrap();
            c.pictures.remove(&id);
            c.cursors.remove(&id);
            if c.echo.as_ref().is_some_and(|e| e.0 == id) {
                c.echo = None;
            }
        }
        self.with(|c| c.window_removed(id));
    }

    fn title_changed(&mut self, _: &RemoteWindow) {}

    /// The canvas's title says so while apps are in control (draft 25).
    fn apps_in_control(&mut self, apps: &[String]) {
        self.inner.apps_in_control(apps);
        let title = if apps.is_empty() { "Session".to_string() } else { format!("[{}] Session", crate::in_control_words(apps)) };
        self.inner.sink.send(Command::Title(CANVAS, title));
    }

    /// Shown in the canvas's corner, each change said by the screen reader.
    fn aids_held(&mut self, held: &pw_viewer_sdk::aids::Held, before: &pw_viewer_sdk::aids::Held) {
        self.canvas.lock().unwrap().set_held(held.shown());
        if let Some(told) = held.told(before) {
            self.inner.sink.send(Command::Announce(CANVAS, told, false));
        }
    }

    /// The canvas's own title says so while this device's microphone is on.
    fn microphone_in_use(&mut self, apps: &[String]) {
        let title = if apps.is_empty() { "Session".to_string() } else { format!("[Microphone on: {}] Session", apps.join(", ")) };
        self.inner.sink.send(Command::Title(CANVAS, title));
    }

    fn present(&mut self, w: &RemoteWindow) {
        {
            let mut c = self.canvas.lock().unwrap();
            let Some(picture) = c.pictures.get_mut(&w.id) else { return };
            // The SDK presents a window again when its predictions change.
            *picture = Picture::of(w);
            match &w.text_prediction {
                Some(text) => c.echo = Some((w.id, text.clone(), (f64::from(w.width), f64::from(w.height)))),
                None if c.echo.as_ref().is_some_and(|e| e.0 == w.id) => c.echo = None,
                None => {}
            }
        }
        self.with(|c| c.window_drawn(w.id, w.width, w.height));
    }

    fn accessibility_changed(&mut self, w: &RemoteWindow, update: &A11yUpdate) {
        self.inner.sink.send(Command::GraftA11y(CANVAS, w.id, update.clone()));
        // The magnifier follows the accessibility focus when it moves.
        let focus = w.a11y.focus();
        let bounds = w.a11y.get(focus).map(|n| n.bounds);
        self.with(|c| c.focus_moved(w.id, focus, bounds));
    }

    fn announce(&mut self, _: &RemoteWindow, text: &str, assertive: bool) {
        self.inner.sink.send(Command::Announce(CANVAS, text.to_string(), assertive));
    }

    fn layout_changed(&mut self, record: &LayoutRecord, authority: bool) {
        self.with(|c| c.layout_changed(record, authority));
    }

    fn repositioned(&mut self, w: &RemoteWindow) {
        self.with(|c| c.repositioned(w.id, w.positioner, w.rules));
    }

    fn cursor(&mut self, w: &RemoteWindow, cursor: &pw_proto::common::Cursor) {
        // The canvas shows the cursor of the window under the pointer.
        let mut c = self.canvas.lock().unwrap();
        c.cursors.insert(w.id, cursor.clone());
        c.show_cursor(Some(w.id));
    }

    fn clipboard_offered(&mut self, selection: Selection, types: &[String]) {
        self.inner.clipboard_offered(selection, types);
    }

    fn notification(&mut self, n: &pw_viewer_sdk::Notification) {
        self.inner.notification(n);
    }

    fn app_actions(&mut self, app_id: &str, actions: &[pw_proto::common::AppAction]) {
        self.inner.app_actions(app_id, actions);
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
        let focused = self.inner.focus.get() == Some(CANVAS) && self.canvas.lock().unwrap().core.focus() == Some(w.id);
        self.inner.tell(CANVAS, w, record, before, focused);
    }

    fn clipboard_request(&mut self, request: u32, selection: Selection, mime: &str) -> bool {
        self.inner.clipboard_request(request, selection, mime)
    }

    fn clipboard_contents(&mut self, request: u32, data: Option<&[u8]>) {
        self.inner.clipboard_contents(request, data);
    }

    fn file_read(&mut self, read: u32, transfer: u32, entry: u32, offset: u64, length: u32) -> bool {
        self.inner.file_read(read, transfer, entry, offset, length)
    }

    fn file_store(&mut self, op: &pw_files::Store) {
        self.inner.file_store(op);
    }

    /// The app's answer to a device's drag over its window, which the
    /// display sees over the canvas: the canvas's (Windows' drop target
    /// answers with it), while the drag is over that window, and its end.
    fn drag_status(&mut self, window: WindowId, accepted: bool, action: u32, finished: bool) {
        let over = self.canvas.lock().unwrap().core.dragging() == Some(window);
        if over || finished {
            self.inner.drag_status(CANVAS, accepted, action, finished);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pw_proto::common::InputEvent as E;

    /// An authority's canvas of `size` (logical, at scale 1) showing
    /// `windows` (each a toplevel, or as given, its picture filled with its
    /// number), laid out.
    fn shared(size: (u32, u32), windows: &[desktop::Shown]) -> Shared {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let shared = canvas(tx);
        {
            let mut c = shared.lock().unwrap();
            c.core.layout_changed(&LayoutRecord::default(), true);
            c.core.translate(UiEvent::Resize { window: CANVAS, width: size.0, height: size.1, scale: 1.0, states: Default::default() });
            for w in windows {
                let (pw, ph) = (w.width, w.height);
                c.pictures.insert(w.id, Some(plain(pw, ph, vec![w.id as u8; (pw * ph * 4) as usize])));
                c.core.window_added(w.clone());
            }
            c.core.take_sent();
            c.core.take_redraw();
        }
        shared
    }

    /// A picture with nothing predicted over it.
    fn plain(width: u32, height: u32, pixels: Vec<u8>) -> Picture {
        Picture { width, height, pixels: Arc::new(pixels), alpha: false, scroll: None }
    }

    fn toplevel(id: WindowId, width: u32, height: u32) -> desktop::Shown {
        desktop::Shown { id, width, height, role: WindowRole::Toplevel, parent: 0, positioner: None, rules: 0 }
    }

    #[test]
    fn tiles_are_composed_in_their_places_magnified_and_under_the_keyboard() {
        let shared = shared((200, 100), &[toplevel(1, 10, 10), toplevel(2, 10, 10)]);
        let mut c = shared.lock().unwrap();
        // The left half is window 1's, the right half 2's.
        let shown = c.compose();
        assert_eq!((shown.pixels[0], shown.pixels[150 * 4]), (1, 2));
        // Magnified twice, the pointer near the right edge: canvas pixel 20
        // shows layout x 105 (window 2's), and pixel 0 layout x 95 (window 1's),
        // composed at the desktop's scale.
        c.core.set_magnifier(2.0);
        c.translate(UiEvent::Input { window: CANVAS, event: E::PointerMotion { x: 190.0, y: 50.0 } });
        let shown = c.compose();
        assert_eq!((shown.pixels[0], shown.pixels[20 * 4], shown.pixels[199 * 4]), (1, 2, 2));
        assert_eq!((shown.width, shown.height, shown.scale), (200, 100, 1.0));
        // The on-screen keyboard over the canvas's foot: the panel's colour in its corner.
        c.core.set_magnifier(0.0);
        c.core.set_osk(true);
        let shown = c.compose();
        let at = (99 * 200 + 1) * 4;
        assert_eq!(shown.pixels[at..at + 3], [0x22, 0x1e, 0x1e]);
    }

    #[test]
    fn what_the_aids_hold_is_shown_in_the_corner_and_goes() {
        let shared = shared((200, 100), &[toplevel(1, 10, 10)]);
        let mut c = shared.lock().unwrap();
        let at = |x: usize, y: usize| (y * 200 + x) * 4;
        let (narrow, wide) = ("Shift latched", "Shift latched · Ctrl locked");
        // Two canvases are kept, so after a whole compose the next is whole
        // too: each check below follows one that recomposed only a corner.
        c.compose();
        c.set_held(Some(wide.into()));
        c.set_held(Some("Alt latched".into()));
        // Shown: the corner's panel over window 1, recomposed just there
        // and the same as composing it all; on the canvas that last showed
        // the wider panel too.
        c.set_held(Some(narrow.into()));
        let (x, y, w, h) = c.held_place().unwrap();
        assert_eq!((x + w, y), (200 - 8, 8), "top right: {:?}", (x, y, w, h));
        assert!(x > 0 && h > 0);
        let partial = c.buffers[c.current].pixels.clone();
        assert_eq!(partial[at(190, 12)..][..4], HELD_PANEL);
        assert_eq!(partial[at(190, 50)], 1, "the window beneath, elsewhere");
        assert_eq!(partial[at(60, 12)], 1, "where only the wider was");
        assert_eq!(*partial, *c.compose().pixels);
        // Gone: the window again, where either was.
        c.set_held(Some(wide.into()));
        assert!(c.held_place().unwrap().2 > w);
        c.set_held(None);
        assert_eq!(c.held_place(), None);
        let partial = c.buffers[c.current].pixels.clone();
        assert_eq!((partial[at(190, 12)], partial[at(60, 12)]), (1, 1));
        assert_eq!(*partial, *c.compose().pixels);
    }

    #[test]
    fn predicted_text_is_drawn_where_its_window_is() {
        let shared = shared((200, 100), &[toplevel(1, 10, 10), toplevel(2, 10, 10)]);
        let mut c = shared.lock().unwrap();
        // Window 2 (the right half: 100 × 100 at x 100, its picture 10 × 10)
        // has a character predicted at its x 4: on the canvas, x 140,
        // stretched ten times.
        let cell = pw_viewer_sdk::predict::Cell { x: 4.0, w: 1.0, ch: Some('x') };
        let overlay = TextOverlay {
            y: 2.0,
            h: 1.0,
            cells: vec![cell],
            cursor_x: 5.0,
            cursor_w: 1.0,
            from_x: 4.0,
            font: String::new(),
            size: 0.0,
            color: 0,
        };
        c.echo = Some((2, overlay.clone(), (10.0, 10.0)));
        let text = c.compose().text.expect("the prediction drawn");
        assert_eq!((text.cells[0].x, text.cells[0].w, text.y, text.h, text.cursor_x), (140.0, 10.0, 20.0, 10.0, 150.0));
        // Its window gone from the screen (another workspace's): not drawn.
        c.echo = Some((3, overlay, (10.0, 10.0)));
        assert_eq!(c.compose().text, None);
    }

    #[test]
    fn a_predicted_scroll_shifts_its_windows_rows_where_it_is_composed() {
        let shared = shared((100, 100), &[toplevel(1, 10, 10)]);
        let mut c = shared.lock().unwrap();
        // Picture row y is filled with y + 1; its rows 2..8 scroll, two rows
        // ahead of the picture, uncovering two the region showed before.
        let pixels = (0..10u8).flat_map(|y| [y + 1; 10 * 4]).collect();
        let rows = [(6, vec![99; 40]), (7, vec![98; 40])].into_iter().collect();
        let scroll = Scroll { offset: 2, region: (2, 8), rows };
        c.pictures.insert(1, Some(Picture { scroll: Some(scroll), ..plain(10, 10, pixels) }));
        // The window fills the canvas, each picture row ten canvas rows.
        let row = |shown: &Shown, y: usize| shown.pixels[y * 100 * 4];
        let shifted = c.compose_window(1);
        let rows: Vec<u8> = (0..10).map(|r| row(&shifted, r * 10 + 5)).collect();
        assert_eq!(rows, [1, 2, 5, 6, 7, 8, 99, 98, 9, 10], "the region shifted, the rows around it still");
        // Composed whole, the same.
        c.buffers = Default::default();
        assert!(c.compose().pixels == shifted.pixels);
    }

    #[test]
    #[cfg(all(unix, not(target_vendor = "apple")))]
    fn the_cursor_is_the_windows_under_the_pointer() {
        use pw_proto::common::{Cursor, CursorKind, CursorShape};
        let shared = shared((200, 100), &[toplevel(1, 10, 10), toplevel(2, 10, 10)]);
        let mut c = shared.lock().unwrap();
        let (tx, commands) = smithay_client_toolkit::reexports::calloop::channel::channel();
        c.sink = Some(Sink::Wayland(tx));
        let shape = |s: CursorShape| Cursor { cursor: Some(CursorKind::Shape(s as i32)) };
        // What the canvas was told to show since last asked.
        let told = || -> Vec<Cursor> {
            std::iter::from_fn(|| commands.try_recv().ok())
                .filter_map(|c| match c {
                    Command::Cursor(CANVAS, cursor) => Some(cursor),
                    _ => None,
                })
                .collect()
        };
        let set = |c: &mut Canvas, id: WindowId, cursor: Cursor| {
            c.cursors.insert(id, cursor);
            c.show_cursor(Some(id));
        };
        let over = |c: &mut Canvas, x: f64| {
            c.translate(UiEvent::Input { window: CANVAS, event: E::PointerMotion { x, y: 50.0 } });
        };
        // Window 1 (the left half) a crosshair, then 2 (the right) none: the
        // pointer over neither yet, the default either way.
        set(&mut c, 1, shape(CursorShape::Crosshair));
        set(&mut c, 2, shape(CursorShape::None));
        assert_eq!(told(), [Cursor::default()]);
        over(&mut c, 150.0);
        assert_eq!(told(), [shape(CursorShape::None)], "over 2");
        over(&mut c, 160.0);
        assert_eq!(told(), [], "still over 2: nothing new");
        over(&mut c, 50.0);
        assert_eq!(told(), [shape(CursorShape::Crosshair)], "over 1: its, though 2 set its last");
        set(&mut c, 2, shape(CursorShape::Text));
        assert_eq!(told(), [], "2 isn't under the pointer");
        set(&mut c, 1, shape(CursorShape::Wait));
        assert_eq!(told(), [shape(CursorShape::Wait)], "1 is");
        c.translate(UiEvent::Input { window: CANVAS, event: E::PointerLeave });
        assert_eq!(told(), [Cursor::default()], "over no window");
    }

    /// A window with transparent parts (premultiplied BGRA) is blended over
    /// what's under it; an opaque one covers it.
    #[test]
    fn a_translucent_window_shows_what_is_under_it() {
        let dialog = desktop::Shown { id: 3, width: 300, height: 50, role: WindowRole::Dialog, parent: 1, positioner: None, rules: 0 };
        let shared = shared((400, 200), &[toplevel(1, 10, 10), toplevel(2, 10, 10), dialog]);
        let mut c = shared.lock().unwrap();
        let middle = ((100 * 400 + 200) * 4) as usize;
        // Window 1 white, opaque; the dialog over it half-transparent black
        // (premultiplied 0, 0, 0, 128): grey, half of white.
        c.pictures.insert(1, Some(plain(10, 10, vec![255; 10 * 10 * 4])));
        let half: Vec<u8> = [0, 0, 0, 128].repeat(300 * 50);
        c.pictures.insert(3, Some(Picture { alpha: true, ..plain(300, 50, half.clone()) }));
        let shown = c.compose();
        assert_eq!(shown.pixels[middle - 4 * 10..][..3], [127, 127, 127], "over window 1");
        assert!(!shown.alpha, "the canvas itself is opaque");
        // Clear (all zero) shows window 1 as it is; opaque covers it.
        c.pictures.insert(3, Some(Picture { alpha: true, ..plain(300, 50, vec![0; 300 * 50 * 4]) }));
        c.buffers = Default::default();
        assert_eq!(c.compose().pixels[middle - 4 * 10..][..3], [255, 255, 255]);
        c.pictures.insert(3, Some(plain(300, 50, half)));
        c.buffers = Default::default();
        assert_eq!(c.compose().pixels[middle - 4 * 10..][..3], [0, 0, 0], "the same pixels said opaque: black");
    }

    #[test]
    fn a_mirror_is_letterboxed() {
        let shared = shared((1000, 400), &[toplevel(1, 640, 800), toplevel(2, 640, 800)]);
        let mut c = shared.lock().unwrap();
        let tiles = pw_proto::vp::LayoutNode {
            node: Some(pw_proto::vp::layout_node::Node::Split(pw_proto::vp::Split {
                vertical: false,
                sizes: vec![1.0, 1.0],
                children: [1, 2].map(|id| pw_proto::vp::LayoutNode { node: Some(pw_proto::vp::layout_node::Node::Window(id)) }).to_vec(),
            })),
        };
        let record = LayoutRecord {
            workspaces: vec![pw_proto::vp::Workspace { id: 1, tiles: Some(tiles), ..Default::default() }],
            active_workspace: 1,
            screen_width: 1280.0,
            screen_height: 800.0,
            ..Default::default()
        };
        c.core.layout_changed(&record, false);
        let shown = c.compose();
        let px = |x: usize, y: usize| shown.pixels[(y * 1000 + x) * 4];
        assert_eq!((px(100, 10), px(200, 10), px(600, 10), px(900, 10)), (0x20, 1, 2, 0x20), "letterboxed");
    }

    #[test]
    fn a_windows_new_picture_recomposes_its_place_as_a_full_compose_would() {
        // A dialog of window 1, centred on it and wide enough to cover both tiles' edge.
        let dialog = desktop::Shown { id: 3, width: 300, height: 50, role: WindowRole::Dialog, parent: 1, positioner: None, rules: 0 };
        let shared = shared((400, 200), &[toplevel(1, 10, 10), toplevel(2, 10, 10), dialog]);
        let mut c = shared.lock().unwrap();
        let before = c.compose();
        assert_eq!(before.pixels[((100 * 400 + 200) * 4) as usize], 3, "the dialog on top in the middle");
        // Window 1 draws anew: only its place is recomposed, the dialog still on top.
        c.pictures.insert(1, Some(plain(10, 10, vec![7; 10 * 10 * 4])));
        let partial = c.compose_window(1);
        // Window 2 next, the other canvas behind by window 1's place.
        c.pictures.insert(2, Some(plain(10, 10, vec![8; 10 * 10 * 4])));
        let partial2 = c.compose_window(2);
        c.buffers = Default::default();
        let full = c.compose();
        assert!(partial2.pixels == full.pixels, "a canvas that caught up differs from a full compose");
        c.pictures.insert(2, Some(plain(10, 10, vec![2; 10 * 10 * 4])));
        c.buffers = Default::default();
        let full = c.compose();
        assert!(partial.pixels == full.pixels, "a partial compose differs from a full one");
        assert_eq!(partial.pixels[((100 * 400 + 200) * 4) as usize], 3);
        assert_eq!((partial.pixels[0], partial.pixels[(399 * 4) as usize]), (7, 2));
        // At 4K, a small window's new picture costs a fraction of the canvas.
        c.translate(UiEvent::Resize { window: CANVAS, width: 3840, height: 2160, scale: 1.0, states: Default::default() });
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
}
