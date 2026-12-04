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

    /// The canvas's picture: every placed window's picture in its place.
    fn compose(&self) -> Shown {
        let (width, height) = ((f64::from(self.size.0) * self.scale).round() as u32, (f64::from(self.size.1) * self.scale).round() as u32);
        let (width, height) = (width.max(1), height.max(1));
        let mut pixels = vec![0x20u8; (width * height * 4) as usize];
        for p in &self.scene {
            let Some((pw, ph, src)) = self.windows.get(&p.id).and_then(|k| k.picture.as_ref()) else { continue };
            let (x0, y0) = ((p.rect.x * self.scale).round() as i64, (p.rect.y * self.scale).round() as i64);
            let (dw, dh) = ((p.rect.width * self.scale).round().max(1.0) as i64, (p.rect.height * self.scale).round().max(1.0) as i64);
            let columns: Vec<usize> = (0..dw).map(|dx| ((dx * i64::from(*pw)) / dw) as usize).collect();
            for dy in 0..dh {
                let y = y0 + dy;
                if y < 0 || y >= i64::from(height) {
                    continue;
                }
                let sy = ((dy * i64::from(*ph)) / dh) as usize;
                let src_row = &src[sy * *pw as usize * 4..][..*pw as usize * 4];
                let dst_row = &mut pixels[y as usize * width as usize * 4..][..width as usize * 4];
                for (dx, &sx) in columns.iter().enumerate() {
                    let x = x0 + dx as i64;
                    if x >= 0 && x < i64::from(width) {
                        dst_row[x as usize * 4..][..4].copy_from_slice(&src_row[sx * 4..][..4]);
                    }
                }
            }
        }
        Shown { width, height, scale: self.scale, pixels: Arc::new(pixels), text: None, scroll: None }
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
        self.redraw(relayout);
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
