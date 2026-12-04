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
//!   and told to the host.
//!
//! The composed canvas has no accessibility tree of its own yet; screen
//! readers want per-window mode for now.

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
};
use tokio::sync::mpsc::UnboundedSender;

use crate::{Command, DesktopPresenter, NewNative, Shown};

/// The canvas's own window number (no session window has it).
pub const CANVAS: WindowId = u64::MAX;

/// The canvas's size before the desktop gives it one.
const START_SIZE: (u32, u32) = (1280, 800);

/// A window as the canvas knows it.
struct Known {
    info: desktop::Shown,
    picture: Option<(u32, u32, Arc<Vec<u8>>)>,
}

/// What the presenter and the input translator share.
pub struct Canvas {
    /// Bound: one per session window (the viewer SDK's limit).
    windows: BTreeMap<WindowId, Known>,
    layout: LayoutRecord,
    authority: bool,
    /// Logical size, and buffer pixels per logical pixel.
    size: (u32, u32),
    scale: f64,
    /// Bound: one entry per window shown.
    scene: Vec<Placed>,
    /// The window under the pointer, and the one keys go to.
    pointer: Option<WindowId>,
    focus: Option<WindowId>,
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
        scale: 1.0,
        scene: Vec::new(),
        pointer: None,
        focus: None,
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

    fn rescene(&mut self) {
        let shown: Vec<desktop::Shown> = self.windows.values().map(|k| k.info.clone()).collect();
        self.scene = desktop::scene(&self.layout, &shown, (f64::from(self.size.0), f64::from(self.size.1)));
        // Tiled windows take their tile's size; popups tell the host where they went.
        for p in &self.scene {
            let Some(k) = self.windows.get(&p.id) else { continue };
            let (w, h) = (p.rect.width.round().max(1.0) as u32, p.rect.height.round().max(1.0) as u32);
            if p.tiled && (k.info.width, k.info.height) != (w, h) {
                let _ = self.shell.send(UiEvent::Resize { window: p.id, width: w, height: h });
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
        let w = (f64::from(self.size.0) * self.scale).round() as u32;
        let h = (f64::from(self.size.1) * self.scale).round() as u32;
        (w.max(1), h.max(1))
    }

    /// Where a placed window lands, in buffer pixels: x, y, width, height.
    fn place(&self, p: &Placed) -> (i64, i64, i64, i64) {
        let s = self.scale;
        let (x, y) = ((p.rect.x * s).round() as i64, (p.rect.y * s).round() as i64);
        (x, y, (p.rect.width * s).round().max(1.0) as i64, (p.rect.height * s).round().max(1.0) as i64)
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
        Shown { width: b.size.0, height: b.size.1, scale: self.scale, pixels: b.pixels.clone(), text: None, scroll: None }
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
    }

    /// As the layout's authority: toplevels the layout doesn't hold join the
    /// active workspace's tiles, side by side. Sent to the host if changed.
    fn manage(&mut self) {
        if !self.authority {
            return;
        }
        let mut record = self.layout.clone();
        if record.workspaces.is_empty() {
            record.workspaces.push(vp::Workspace { id: 1, name: "1".into(), tiles: None, floating: Vec::new() });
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
        if new.is_empty() && !self.layout.workspaces.is_empty() {
            return;
        }
        let active = record.active_workspace;
        let Some(ws) = record.workspaces.iter_mut().find(|w| w.id == active).or(None) else { return };
        for id in new {
            let leaf = vp::LayoutNode { node: Some(Node::Window(id)) };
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
        if record != self.layout {
            self.layout = record.clone();
            let _ = self.shell.send(UiEvent::SetLayout(record));
        }
    }

    /// The native window's events, as the session's windows' (see the module docs).
    pub fn translate(&mut self, event: UiEvent) -> Vec<UiEvent> {
        use pw_proto::common::InputEvent as E;
        match event {
            UiEvent::Input { window: CANVAS, event } => match event {
                E::PointerMotion { x, y } => {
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
                E::PointerButton { button, pressed } => {
                    if pressed {
                        // The window clicked takes the keys: its toplevel, unless it's a popup.
                        self.focus = self.pointer;
                    }
                    self.pointer.map(|window| UiEvent::Input { window, event: E::PointerButton { button, pressed } }).into_iter().collect()
                }
                E::PointerLeave => {
                    self.pointer.take().map(|window| UiEvent::Input { window, event: E::PointerLeave }).into_iter().collect()
                }
                event @ (E::Scroll { .. } | E::PointerRelative { .. }) => {
                    self.pointer.map(|window| UiEvent::Input { window, event }).into_iter().collect()
                }
                event => {
                    let target = self.focus.filter(|f| self.windows.contains_key(f)).or_else(|| self.scene.last().map(|p| p.id));
                    target.map(|window| UiEvent::Input { window, event }).into_iter().collect()
                }
            },
            UiEvent::Resize { window: CANVAS, width, height } => {
                self.size = (width.max(1), height.max(1));
                self.rescene();
                Vec::new()
            }
            UiEvent::WindowShown { window: CANVAS, shown } => vec![UiEvent::WindowShown { window: 0, shown }],
            UiEvent::Close { window: CANVAS } | UiEvent::PopupPlaced { window: CANVAS, .. } => Vec::new(),
            other => vec![other],
        }
    }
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
        let mut c = self.canvas.lock().unwrap();
        if relayout {
            c.manage();
            c.rescene();
        }
        let shown = c.compose();
        drop(c);
        self.inner.sink.send(Command::Present(CANVAS, shown));
    }

    /// A window's new picture, in its place on the canvas.
    fn redraw_window(&self, id: WindowId) {
        let shown = self.canvas.lock().unwrap().compose_window(id);
        self.inner.sink.send(Command::Present(CANVAS, shown));
    }
}

impl Presenter for DesktopMode {
    fn window_added(&mut self, w: &RemoteWindow) {
        {
            let mut c = self.canvas.lock().unwrap();
            let info =
                desktop::Shown { id: w.id, width: w.width, height: w.height, role: w.role, parent: w.parent, positioner: w.positioner };
            let picture = w.picture.as_ref().map(|p| (p.width, p.height, p.pixels.clone()));
            if let Some(p) = &w.picture {
                c.scale = c.scale.max(p.scale);
            }
            c.windows.insert(w.id, Known { info, picture });
        }
        self.redraw(true);
    }

    fn window_removed(&mut self, id: WindowId) {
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
            if let Some(p) = &w.picture {
                c.scale = c.scale.max(p.scale);
            }
            resized
        };
        if relayout { self.redraw(true) } else { self.redraw_window(w.id) }
    }

    fn accessibility_changed(&mut self, _: &RemoteWindow, _: &A11yUpdate) {}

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
        }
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
        c.windows.insert(3, Known { info: dialog, picture: Some((300, 50, Arc::new(vec![3; 300 * 50 * 4]))) });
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
        assert!(resizes.contains(&UiEvent::Resize { window: 1, width: 100, height: 100 }), "{resizes:?}");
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
}
