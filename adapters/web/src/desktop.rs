//! Desktop mode in the page: the whole session as one desktop on one canvas
//! filling the page, laid out by the session layout record, instead of each
//! remote window as a panel of its own. Its window manager and input are the
//! viewer SDK's (`pw_viewer_sdk::canvas`: tiling, workspaces, Super keys,
//! mirroring another viewer's layout, the magnifier's view and the on-screen
//! keyboard's input), as the desktop viewer's desktop mode has them; this is
//! the drawing:
//!
//! - Each window's latest picture is kept on a canvas of its own (never
//!   shown), drawn onto the desktop's canvas where the SDK places it,
//!   bottom to top, without smoothing; a new picture redraws only its place.
//! - The page's input on the desktop canvas is the canvas window's
//!   (`CANVAS`), translated by the SDK before it reaches the shell.
//! - The on-screen keyboard is drawn across the canvas's foot.
//! - For screen readers, each placed window's tree is mirrored inside the
//!   canvas (its fallback content) in a group named by its title, and the
//!   keyboard's buttons likewise; the canvas's active descendant is the
//!   focused window's focus.
//!
//! The rest (the clipboard, announcements, the microphone's word) is the
//! panels' screen's.

use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

use pw_proto::{
    common::{A11yUpdate, Selection, WindowRole, WindowState, WindowStates},
    vp::{LayoutRecord, WindowId},
};
use pw_viewer_sdk::{
    A11yTree, Presenter, RemoteWindow, UiEvent,
    canvas::{CANVAS, Canvas, OSK},
    desktop,
    osk::Keyboard,
};
use tokio::sync::mpsc;
use wasm_bindgen::{Clamped, JsCast, prelude::*};
use web_sys::{CanvasRenderingContext2d, Document, HtmlCanvasElement, HtmlElement, ImageData};

use crate::screen::{Listener, Mirror, Screen, active_descendant, mirror_tree};

/// What shows where no window is.
const BACKGROUND: &str = "#202020";

/// A session window as the desktop keeps it.
struct Window {
    /// Its latest picture (RGBA), on a canvas of its own, and the RGBA kept
    /// between pictures. Bound: one picture of the window.
    picture: HtmlCanvasElement,
    context: CanvasRenderingContext2d,
    rgba: Vec<u8>,
    size: (u32, u32),
    /// Its tree mirrored for screen readers, in a group named by its title,
    /// and its focused node.
    group: HtmlElement,
    mirror: Mirror,
    focus: u64,
}

/// The desktop's state, shared by the presenter and the translator.
struct Desk {
    core: Canvas,
    /// The viewer shell.
    ui: mpsc::UnboundedSender<UiEvent>,
    document: Document,
    canvas: HtmlCanvasElement,
    context: CanvasRenderingContext2d,
    /// Bound: one per session window (the viewer SDK's limit).
    windows: BTreeMap<WindowId, Window>,
    /// The on-screen keyboard's tree, mirrored, while it's shown.
    keyboard: Option<(A11yTree, Mirror, HtmlElement)>,
}

impl Desk {
    /// After the SDK's canvas was told something: what it sent goes to the
    /// shell, and what it asks is drawn.
    fn settle(&mut self) {
        for event in self.core.take_sent() {
            let _ = self.ui.send(event);
        }
        self.draw();
    }

    fn draw(&mut self) {
        let redraw = self.core.take_redraw();
        let (width, height) = self.core.buffer_size();
        let resized = (self.canvas.width(), self.canvas.height()) != (width, height);
        if resized {
            self.canvas.set_width(width);
            self.canvas.set_height(height);
        }
        if redraw.all || resized {
            self.compose(None);
            self.mirror_places();
        } else {
            for id in redraw.windows {
                if let Some(p) = self.core.scene().iter().find(|p| p.id == id) {
                    self.compose(Some(self.core.place(p)));
                }
            }
            if redraw.keyboard {
                self.compose(Some(self.core.panel_place()));
            }
        }
        if redraw.keyboard {
            self.mirror_keyboard();
        }
        // Keys may have gone to another window (a click, Super+arrows).
        self.point_at_focus();
    }

    /// Draws the canvas within `clip` (display pixels: x, y, width, height;
    /// None: all of it): the background, each placed window's picture in its
    /// place, bottom to top, and the keyboard over their feet.
    fn compose(&self, clip: Option<(i64, i64, i64, i64)>) {
        let c = &self.context;
        let (width, height) = self.core.buffer_size();
        let (x, y, w, h) = clip.unwrap_or((0, 0, i64::from(width), i64::from(height)));
        c.save();
        c.begin_path();
        c.rect(x as f64, y as f64, w as f64, h as f64);
        c.clip();
        c.set_image_smoothing_enabled(false);
        c.set_fill_style_str(BACKGROUND);
        c.fill_rect(x as f64, y as f64, w as f64, h as f64);
        for p in self.core.scene() {
            let Some(window) = self.windows.get(&p.id).filter(|w| w.size != (0, 0)) else { continue };
            let (px, py, pw, ph) = self.core.place(p);
            let _ = c.draw_image_with_html_canvas_element_and_dw_and_dh(&window.picture, px as f64, py as f64, pw as f64, ph as f64);
        }
        if let Some(kb) = self.core.keyboard() {
            draw_keyboard(c, kb, self.core.panel_place(), self.core.desk_scale());
        }
        c.restore();
    }

    /// The windows' mirrors inside the canvas, in the scene's order (bottom
    /// to top), and the keyboard's after them; the focused window's focus
    /// the canvas's active descendant.
    fn mirror_places(&self) {
        let groups = js_sys::Array::new();
        for p in self.core.scene() {
            if let Some(window) = self.windows.get(&p.id) {
                groups.push(&window.group);
            }
        }
        if let Some((_, _, group)) = &self.keyboard {
            groups.push(group);
        }
        self.canvas.replace_children_with_node(&groups);
        self.point_at_focus();
    }

    /// The canvas's active descendant: the focus of the window keys go to.
    fn point_at_focus(&self) {
        match self.core.focus().and_then(|id| self.windows.get(&id).map(|w| (id, w))) {
            Some((id, window)) => active_descendant(&self.canvas, id, window.focus, &window.mirror),
            None => active_descendant(&self.canvas, 0, 0, &Mirror::new()),
        }
    }

    /// The keyboard's tree mirrored again (its labels shift with Shift), or
    /// gone with it.
    fn mirror_keyboard(&mut self) {
        let Some(kb) = self.core.keyboard() else {
            if self.keyboard.take().is_some() {
                self.mirror_places();
            }
            return;
        };
        let update = kb.tree(f64::from(self.core.size().0), self.core.panel_height());
        let (tree, mirror, group) = self.keyboard.get_or_insert_with(|| {
            let group: HtmlElement = self.document.create_element("div").expect("a div").unchecked_into();
            let _ = group.set_attribute("role", "group");
            let _ = group.set_attribute("aria-label", "On-screen keyboard");
            (A11yTree::default(), Mirror::new(), group)
        });
        if tree.apply(&update).is_err() {
            *tree = A11yTree::default();
            let _ = tree.apply(&update);
        }
        match mirror_tree(&self.document, mirror, OSK, tree) {
            Some(root) => group.replace_children_with_node_1(&root),
            None => group.replace_children_with_node_0(),
        }
        self.mirror_places();
    }
}

/// The on-screen keyboard's panel at `place` (display pixels): keys with a
/// gap between, lit ones in the accent, locked ones brighter, labels over
/// them (the desktop viewer's colours).
fn draw_keyboard(c: &CanvasRenderingContext2d, kb: &Keyboard, place: (i64, i64, i64, i64), scale: f64) {
    let (px, py, pw, ph) = (place.0 as f64, place.1 as f64, place.2 as f64, place.3 as f64);
    c.set_fill_style_str("#1e1e22");
    c.fill_rect(px, py, pw, ph);
    let gap = (2.0 * scale).round();
    c.set_text_align("center");
    c.set_text_baseline("middle");
    for ((row, col), r) in Keyboard::keys(pw, ph) {
        let (x, y) = (px + r.x.round() + gap, py + r.y.round() + gap);
        let (w, h) = ((r.width.round() - 2.0 * gap).max(1.0), (r.height.round() - 2.0 * gap).max(1.0));
        let colour = if kb.locked(row, col) {
            "#62a0ea"
        } else if kb.lit(row, col) {
            "#3584e4"
        } else {
            "#3a3a42"
        };
        c.set_fill_style_str(colour);
        c.fill_rect(x, y, w, h);
        c.set_fill_style_str("#eeeeee");
        c.set_font(&format!("{}px sans-serif", (h * 0.45).max(6.0).round()));
        let _ = c.fill_text(kb.label(row, col), x + w / 2.0, y + h / 2.0);
    }
}

/// The desktop-mode presenter (see the module docs).
pub struct WebDesktop {
    inner: Screen,
    desk: Rc<RefCell<Desk>>,
    /// Kept alive while the canvas may call them.
    _listeners: Vec<Listener>,
    _resize: (web_sys::ResizeObserver, Closure<dyn FnMut(js_sys::Array)>),
}

impl WebDesktop {
    /// The desktop's canvas fills the element with id `root_id`; what it
    /// means for the session goes to the shell through `ui`.
    pub fn new(root_id: &str, ui: mpsc::UnboundedSender<UiEvent>) -> Result<WebDesktop, String> {
        // The page's events pass through the SDK's canvas on their way to the shell.
        let (to_canvas, mut from_page) = mpsc::unbounded_channel();
        let inner = Screen::new(root_id, to_canvas.clone())?;
        let document = inner.document().clone();
        let canvas: HtmlCanvasElement = document.create_element("canvas").map_err(|_| "no canvas")?.unchecked_into();
        canvas.set_class_name("desktop");
        let _ = canvas.set_attribute("tabindex", "0");
        let _ = canvas.set_attribute("role", "application");
        let _ = canvas.set_attribute("aria-roledescription", "remote desktop");
        let _ = canvas.set_attribute("aria-label", "Session");
        let _ = inner.root().append_child(&canvas);
        let context: CanvasRenderingContext2d = canvas.get_context("2d").ok().flatten().ok_or("no 2D context")?.unchecked_into();
        let desk = Rc::new(RefCell::new(Desk {
            core: Canvas::default(),
            ui,
            document,
            canvas: canvas.clone(),
            context,
            windows: BTreeMap::new(),
            keyboard: None,
        }));
        let translator = desk.clone();
        wasm_bindgen_futures::spawn_local(async move {
            while let Some(event) = from_page.recv().await {
                let mut d = translator.borrow_mut();
                let out = d.core.translate(event);
                for event in d.core.take_sent().into_iter().chain(out) {
                    let _ = d.ui.send(event);
                }
                d.draw();
            }
        });
        let mut listeners = Vec::new();
        let page_height = web_sys::window().and_then(|w| w.inner_height().ok()).and_then(|h| h.as_f64()).unwrap_or(800.0);
        inner.listen_input(&canvas, CANVAS, page_height as u32, &mut listeners);
        // The canvas's size (logical) and the device's pixel density are the
        // desktop's: tiles take their share of it.
        let resized = to_canvas.clone();
        let observer = Closure::<dyn FnMut(js_sys::Array)>::new(move |entries: js_sys::Array| {
            let Some(entry) = entries.get(0).dyn_into::<web_sys::ResizeObserverEntry>().ok() else { return };
            let rect = entry.content_rect();
            let scale = web_sys::window().map_or(1.0, |w| w.device_pixel_ratio());
            let (width, height) = (rect.width().round().max(1.0) as u32, rect.height().round().max(1.0) as u32);
            let _ = resized.send(UiEvent::Resize { window: CANVAS, width, height, scale, states: WindowStates::default() });
        });
        let resize = web_sys::ResizeObserver::new(observer.as_ref().unchecked_ref()).map_err(|_| "no resize observer")?;
        resize.observe(&canvas);
        Ok(WebDesktop { inner, desk, _listeners: listeners, _resize: (resize, observer) })
    }

    /// The page's word on the microphone, for the speaker to say it's refused.
    pub fn microphone_status(&self) -> crate::screen::MicrophoneStatus {
        self.inner.microphone_status()
    }

    /// Tells the SDK's canvas something, then sends what it sent and draws
    /// what it asks.
    fn with<T>(&self, f: impl FnOnce(&mut Canvas) -> T) -> T {
        let mut d = self.desk.borrow_mut();
        let out = f(&mut d.core);
        d.settle();
        out
    }
}

impl Presenter for WebDesktop {
    fn window_added(&mut self, w: &RemoteWindow) {
        {
            let mut d = self.desk.borrow_mut();
            let picture: HtmlCanvasElement = d.document.create_element("canvas").expect("a canvas").unchecked_into();
            let context = picture.get_context("2d").ok().flatten().expect("a 2D context").unchecked_into();
            let group: HtmlElement = d.document.create_element("div").expect("a div").unchecked_into();
            let _ = group.set_attribute("role", "group");
            let _ = group.set_attribute("aria-label", &w.title);
            let window = Window { picture, context, rgba: Vec::new(), size: (0, 0), group, mirror: Mirror::new(), focus: 0 };
            d.windows.insert(w.id, window);
        }
        let info = desktop::Shown { id: w.id, width: w.width, height: w.height, role: w.role, parent: w.parent, positioner: w.positioner };
        self.with(|c| c.window_added(info));
        self.present(w);
    }

    fn window_removed(&mut self, id: WindowId) {
        self.desk.borrow_mut().windows.remove(&id);
        self.with(|c| c.window_removed(id));
    }

    fn title_changed(&mut self, w: &RemoteWindow) {
        if let Some(window) = self.desk.borrow().windows.get(&w.id) {
            let _ = window.group.set_attribute("aria-label", &w.title);
        }
    }

    fn present(&mut self, w: &RemoteWindow) {
        {
            let mut d = self.desk.borrow_mut();
            let Some(window) = d.windows.get_mut(&w.id) else { return };
            let Some(picture) = w.picture.as_ref().filter(|p| p.gpu.is_none() && !p.pixels.is_empty()) else { return };
            let (width, height) = (picture.width, picture.height);
            let mut rows = match picture.damage {
                Some([_, y, _, h]) if window.size == (width, height) => y.min(height)..(y + h).min(height),
                _ => 0..height,
            };
            if window.size != (width, height) {
                window.picture.set_width(width);
                window.picture.set_height(height);
                window.rgba.resize(width as usize * height as usize * 4, 0);
                window.size = (width, height);
                rows = 0..height;
            }
            if !rows.is_empty() {
                let stride = width as usize * 4;
                let span = rows.start as usize * stride..rows.end as usize * stride;
                crate::screen::to_rgba(&mut window.rgba[span.clone()], &picture.pixels[span.clone()]);
                if let Ok(image) = ImageData::new_with_u8_clamped_array_and_sh(Clamped(&window.rgba[span]), width, rows.end - rows.start) {
                    let _ = window.context.put_image_data(&image, 0.0, f64::from(rows.start));
                }
            }
        }
        self.with(|c| c.window_drawn(w.id, w.width, w.height));
    }

    fn accessibility_changed(&mut self, w: &RemoteWindow, _update: &A11yUpdate) {
        {
            let mut d = self.desk.borrow_mut();
            let d = &mut *d;
            let Some(window) = d.windows.get_mut(&w.id) else { return };
            match mirror_tree(&d.document, &mut window.mirror, w.id, &w.a11y) {
                Some(root) => window.group.replace_children_with_node_1(&root),
                None => window.group.replace_children_with_node_0(),
            }
            window.focus = w.a11y.focus();
            d.point_at_focus();
        }
        // The magnifier follows the accessibility focus when it moves.
        let focus = w.a11y.focus();
        let bounds = w.a11y.get(focus).map(|n| n.bounds);
        self.with(|c| c.focus_moved(w.id, focus, bounds));
    }

    /// The magnifier follows the text caret.
    fn window_changed(&mut self, w: &RemoteWindow) {
        let caret = w.text_field.as_ref().and_then(|(f, _)| f.caret.as_ref()).and_then(|caret| caret.rect);
        self.with(|c| c.caret_moved(w.id, caret));
    }

    fn layout_changed(&mut self, record: &LayoutRecord, authority: bool) {
        self.with(|c| c.layout_changed(record, authority));
    }

    fn repositioned(&mut self, w: &RemoteWindow) {
        self.with(|c| c.repositioned(w.id, w.positioner));
    }

    fn state_requested(&mut self, w: &RemoteWindow, state: WindowState, on: bool) {
        // Fullscreen is the workspace's fullscreen window; tiles already fill
        // their place (maximized) and minimizing isn't a layout's yet.
        if state == WindowState::Fullscreen && w.role == WindowRole::Toplevel && w.parent == 0 {
            self.with(|c| {
                c.set_fullscreen(w.id, on);
                c.relayout();
            });
        }
    }

    fn settings_changed(&mut self, settings: &pw_proto::common::AccessibilitySettings) {
        self.with(|c| {
            c.set_magnifier(settings.magnifier);
            c.set_osk(settings.on_screen_keyboard);
        });
    }

    /// The page's word on the microphone (the panels' screen's).
    fn microphone_in_use(&mut self, apps: &[String]) {
        self.inner.microphone_in_use(apps);
    }

    fn focus(&mut self, _w: &RemoteWindow) {
        let _ = self.desk.borrow().canvas.focus();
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

    fn announce(&mut self, w: &RemoteWindow, text: &str, assertive: bool) {
        self.inner.announce(w, text, assertive);
    }
}
