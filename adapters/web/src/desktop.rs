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
//!   (`CANVAS`), translated by the SDK before it reaches the shell. The
//!   canvas's cursor is the window's under the pointer, the default over
//!   none.
//! - The on-screen keyboard is drawn across the canvas's foot.
//! - A button (top left, hidden while full screen) makes the page full
//!   screen and locks the keyboard where the browser can (Keyboard Lock),
//!   so keys it keeps otherwise (Super, Ctrl+W) reach the session; holding
//!   Esc leaves (`js/fullscreen.js`).
//! - Beside it, an Actions button while the focused window's app has
//!   actions (draft 49), which opens them as a menu, as a panel's title's
//!   button does.
//! - For screen readers, each placed window's tree is mirrored inside the
//!   canvas (its fallback content) in a group named by its title, and the
//!   keyboard's buttons likewise; the canvas's active descendant is the
//!   focused window's focus.
//!
//! - Drops on the canvas (text, files) are the canvas window's, given by
//!   the SDK's canvas to the window under them.
//!
//! The rest (the clipboard, an app's copied files as a download,
//! announcements, the microphone's word) is the panels' screen's.

use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

use pw_proto::{
    common::{A11yUpdate, AppAction, Selection, WindowRole, WindowState, WindowStates},
    vp::{LayoutRecord, WindowId},
};
use pw_viewer_sdk::{
    A11yTree, Presenter, RemoteWindow, UiEvent,
    canvas::{CANVAS, Canvas, OSK},
    desktop,
    osk::Keyboard,
};
use tokio::sync::mpsc;
use wasm_bindgen::{JsCast, prelude::*};
use web_sys::{CanvasRenderingContext2d, Document, HtmlCanvasElement, HtmlElement};

use crate::{
    menus::{self, MenuView},
    screen::{Listener, Mirror, Painted, Screen, active_descendant, listen, mirror_tree},
};

#[wasm_bindgen(module = "/js/fullscreen.js")]
extern "C" {
    #[wasm_bindgen(js_name = offerFullscreen)]
    fn offer_fullscreen(button: &HtmlElement, canvas: &HtmlCanvasElement, said: &HtmlElement);
}

/// What shows where no window is.
const BACKGROUND: &str = "#202020";

/// A session window as the desktop keeps it.
struct Window {
    /// Its latest picture, on a canvas of its own, with predictive echo
    /// drawn over it as in a panel. Bound: one picture of the window.
    picture: Painted,
    /// Its tree mirrored for screen readers, in a group named by its title,
    /// and its focused node.
    group: HtmlElement,
    mirror: Mirror,
    focus: u64,
    /// Its app, whose actions the Actions button offers while it's focused.
    app_id: String,
    /// Its focused text field's caret (logical pixels in the window).
    caret: Option<pw_proto::common::Rect>,
    /// And its text before and after the caret, as the session mirrors it.
    text: (String, String),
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
    /// Bound: one per session window, removed with it; each window's
    /// cursor, if it set one, and as CSS has it at `cursor_size`.
    cursors: BTreeMap<WindowId, (pw_proto::common::Cursor, String)>,
    /// Large cursors: the size to show cursors at (None: the browser's).
    cursor_size: Option<f64>,
    /// The window whose cursor the canvas shows (outer None: none yet).
    cursor_of: Option<Option<WindowId>>,
    /// The menu an app last showed, while it's open (one at a time, as
    /// desktops have them).
    popup: Option<MenuView>,
    /// The page's element, which menus go in.
    root: HtmlElement,
    /// The Actions button, shown while the focused window's app has actions.
    actions: HtmlElement,
    /// Bound: one list per app, at most the protocol's actions each (the
    /// panels' screen keeps it, from the session).
    known: Rc<RefCell<BTreeMap<String, Vec<AppAction>>>>,
    /// The focused app's actions as a menu, while it's open.
    actions_menu: Option<MenuView>,
    /// The caret the input method was last told (logical pixels on the
    /// canvas), so its candidates show by it.
    caret: Option<[f64; 4]>,
    /// The canvas's input method, if the browser gives it one, and the
    /// text it was last told (the focused window's field's).
    ime: Option<crate::ime::Handle>,
    told: (String, String),
}

impl Desk {
    /// After the SDK's canvas was told something: what it sent goes to the
    /// shell, and what it asks is drawn.
    fn settle(&mut self) {
        for event in self.core.take_sent() {
            let _ = self.ui.send(event);
        }
        self.draw();
        // A window come, gone or moved under the pointer.
        self.show_cursor(None);
        self.show_actions();
    }

    /// The focused window's app's actions, if it has any.
    fn focused_actions(&self) -> Option<(WindowId, String, Vec<AppAction>)> {
        let id = self.core.focus()?;
        let app_id = &self.windows.get(&id)?.app_id;
        let list = self.known.borrow().get(app_id).filter(|l| !l.is_empty()).cloned()?;
        Some((id, app_id.clone(), list))
    }

    /// The Actions button shown while the focused window's app has actions.
    fn show_actions(&self) {
        let some = self
            .core
            .focus()
            .and_then(|id| self.windows.get(&id))
            .is_some_and(|w| self.known.borrow().get(&w.app_id).is_some_and(|l| !l.is_empty()));
        if self.actions.hidden() == some {
            self.actions.set_hidden(!some);
        }
    }

    /// Shows the cursor of the window under the pointer (the default over
    /// none), if that's another window's than shown, or `changed`'s, whose
    /// cursor changed.
    fn show_cursor(&mut self, changed: Option<WindowId>) {
        let under = self.core.pointer();
        if self.cursor_of == Some(under) && (changed.is_none() || changed != under) {
            return;
        }
        self.cursor_of = Some(under);
        let css = under.and_then(|w| self.cursors.get(&w)).map_or("default", |(_, css)| css.as_str());
        let _ = self.canvas.style().set_property("cursor", css);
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
        self.tell_caret();
    }

    /// The caret of the window keys go to, where it's shown on the canvas,
    /// to the input method if it moved, so its candidates show by it.
    fn tell_caret(&mut self) {
        let caret = self.core.focus().and_then(|id| {
            let r = self.core.window_on_canvas(id, self.windows.get(&id)?.caret?)?;
            Some([r.x, r.y, r.width, r.height])
        });
        if caret != self.caret {
            self.caret = caret;
            if let Some(caret) = caret {
                crate::ime::caret(&self.canvas, caret);
            }
        }
        // And its text, for the input method's edits around the caret.
        let text = self.core.focus().and_then(|id| self.windows.get(&id)).map_or(("", ""), |w| (w.text.0.as_str(), w.text.1.as_str()));
        if let Some(ime) = &self.ime
            && text != (self.told.0.as_str(), self.told.1.as_str())
        {
            let (before, after) = text;
            crate::ime::field(ime, before, after);
            self.told = (before.to_string(), after.to_string());
        }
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
            let Some(window) = self.windows.get(&p.id).filter(|w| w.picture.size != (0, 0)) else { continue };
            let (px, py, pw, ph) = self.core.place(p);
            let _ = c.draw_image_with_html_canvas_element_and_dw_and_dh(&window.picture.canvas, px as f64, py as f64, pw as f64, ph as f64);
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
        // Full screen with the keyboard locked, so keys the browser keeps
        // (Super, Ctrl+W) reach the session: a person's button.
        let button: HtmlElement = document.create_element("button").map_err(|_| "no button")?.unchecked_into();
        button.set_class_name("fullscreen");
        button.set_text_content(Some("Full screen"));
        let said: HtmlElement = document.create_element("p").map_err(|_| "no paragraph")?.unchecked_into();
        said.set_class_name("sr-only");
        let _ = said.set_attribute("role", "status");
        // Before the canvas, which takes every key (Tab included): the
        // first stop tabbing into the page.
        // The focused window's app's actions (draft 49), beside it.
        let actions: HtmlElement = document.create_element("button").map_err(|_| "no button")?.unchecked_into();
        actions.set_class_name("actions");
        actions.set_text_content(Some("Actions"));
        let _ = actions.set_attribute("aria-label", "Actions");
        let _ = actions.set_attribute("aria-haspopup", "menu");
        actions.set_hidden(true);
        let buttons: HtmlElement = document.create_element("div").map_err(|_| "no div")?.unchecked_into();
        buttons.set_class_name("desktop-buttons");
        let _ = buttons.append_child(&button);
        let _ = buttons.append_child(&actions);
        let _ = inner.root().insert_before(&buttons, Some(&canvas));
        let _ = inner.root().append_child(&said);
        offer_fullscreen(&button, &canvas, &said);
        let context: CanvasRenderingContext2d = canvas.get_context("2d").ok().flatten().ok_or("no 2D context")?.unchecked_into();
        let desk = Rc::new(RefCell::new(Desk {
            core: Canvas::default(),
            ui,
            document,
            canvas: canvas.clone(),
            context,
            windows: BTreeMap::new(),
            keyboard: None,
            cursors: BTreeMap::new(),
            cursor_size: None,
            cursor_of: None,
            popup: None,
            root: inner.root().clone(),
            actions: actions.clone(),
            known: inner.known_actions(),
            actions_menu: None,
            caret: None,
            ime: None,
            told: Default::default(),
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
                d.show_cursor(None);
                d.show_actions();
            }
        });
        let mut listeners = Vec::new();
        {
            let (desk, button) = (desk.clone(), actions.clone());
            listen(actions.as_ref(), "click", &mut listeners, move |_| {
                // One open at a time: the last goes (with the desk let go).
                let open = desk.borrow_mut().actions_menu.take();
                drop(open);
                let (document, ui, canvas, root, focused) = {
                    let d = desk.borrow();
                    (d.document.clone(), d.ui.clone(), d.canvas.clone(), d.root.clone(), d.focused_actions())
                };
                let Some((window, app_id, list)) = focused else { return };
                let r = button.get_bounding_client_rect();
                // Built with the desk let go: its focus moving runs the page's listeners.
                let panel = menus::Panel { document: &document, ui: &ui, window, frame: &root, canvas: canvas.as_ref() };
                let view = MenuView::actions(&panel, &app_id, &list, (r.left(), r.bottom()));
                desk.borrow_mut().actions_menu = Some(view);
            });
        }
        let page_height = web_sys::window().and_then(|w| w.inner_height().ok()).and_then(|h| h.as_f64()).unwrap_or(800.0);
        let ime = inner.listen_input(&canvas, CANVAS, page_height as u32, &mut listeners);
        desk.borrow_mut().ime = ime;
        // Drops too: the SDK's canvas gives them to the window under them.
        inner.listen_drops(&canvas, CANVAS, &mut listeners);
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

    /// Whether a Mac's Command key is the session's Ctrl (the panels' screen's setting, whose key listeners the desk uses).
    pub fn set_command_as_control(&self, on: bool) {
        self.inner.set_command_as_control(on);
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
            let picture = Painted::new(d.document.create_element("canvas").expect("a canvas").unchecked_into());
            let group: HtmlElement = d.document.create_element("div").expect("a div").unchecked_into();
            let _ = group.set_attribute("role", "group");
            let _ = group.set_attribute("aria-label", &w.title);
            let window =
                Window { picture, group, mirror: Mirror::new(), focus: 0, app_id: w.app_id.clone(), caret: None, text: Default::default() };
            d.windows.insert(w.id, window);
        }
        let info = desktop::Shown {
            id: w.id,
            width: w.width,
            height: w.height,
            role: w.role,
            parent: w.parent,
            positioner: w.positioner,
            rules: w.rules,
        };
        self.with(|c| c.window_added(info));
        self.present(w);
    }

    fn window_removed(&mut self, id: WindowId) {
        {
            let mut d = self.desk.borrow_mut();
            d.windows.remove(&id);
            d.cursors.remove(&id);
            if d.popup.as_ref().is_some_and(|p| p.window() == id) {
                d.popup = None;
            }
        }
        self.with(|c| c.window_removed(id));
    }

    /// A menu an app shows, drawn at its anchor in its window's place (the
    /// SDK's `menu` module, as the panels' are; no menu bars here yet).
    fn show_menu(&mut self, w: &RemoteWindow, menu: u32, items: &pw_proto::common::Menu, anchor: pw_proto::common::Rect) {
        let (document, ui, canvas, shown) = {
            let mut d = self.desk.borrow_mut();
            d.popup = None;
            let shown = d.core.window_on_canvas(w.id, anchor);
            (d.document.clone(), d.ui.clone(), d.canvas.clone(), shown)
        };
        let Some(shown) = shown else {
            let _ = ui.send(UiEvent::MenuChoice { window: w.id, menu, item: 0 });
            return;
        };
        let page = canvas.get_bounding_client_rect();
        let at = (page.left() + shown.x, page.top() + shown.y + shown.height);
        // Built with the desk let go: its focus moving runs the page's listeners.
        let panel = menus::Panel { document: &document, ui: &ui, window: w.id, frame: self.inner.root(), canvas: canvas.as_ref() };
        let view = MenuView::popup(&panel, menu, items.clone(), at);
        self.desk.borrow_mut().popup = Some(view);
    }

    fn title_changed(&mut self, w: &RemoteWindow) {
        if let Some(window) = self.desk.borrow().windows.get(&w.id) {
            let _ = window.group.set_attribute("aria-label", &w.title);
        }
    }

    fn present(&mut self, w: &RemoteWindow) {
        // The picture, with what's predicted over it (the SDK presents a
        // window again when its prediction changes), then its place redrawn.
        let painted = self.desk.borrow_mut().windows.get_mut(&w.id).and_then(|window| window.picture.paint(w));
        if painted.is_some() {
            self.with(|c| c.window_drawn(w.id, w.width, w.height));
        }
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
        if let Some(window) = self.desk.borrow_mut().windows.get_mut(&w.id) {
            window.caret = caret.filter(|_| w.text_field.as_ref().is_some_and(|(f, _)| f.enabled));
            let (before, after) = crate::screen::field_text(w);
            if (before, after) != (window.text.0.as_str(), window.text.1.as_str()) {
                window.text = (before.to_string(), after.to_string());
            }
        }
        self.with(|c| c.caret_moved(w.id, caret));
    }

    fn layout_changed(&mut self, record: &LayoutRecord, authority: bool) {
        self.with(|c| c.layout_changed(record, authority));
    }

    fn repositioned(&mut self, w: &RemoteWindow) {
        self.with(|c| c.repositioned(w.id, w.positioner, w.rules));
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
        // Large cursors, magnified with the screen: every window's cursor
        // again at the new size, and the one shown.
        let mut d = self.desk.borrow_mut();
        let size = crate::cursor::size(settings.cursor_size, d.core.zoom());
        if size != d.cursor_size {
            d.cursor_size = size;
            let document = d.document.clone();
            for (cursor, css) in d.cursors.values_mut() {
                *css = crate::cursor::css(&document, cursor, size);
            }
            d.cursor_of = None;
            d.show_cursor(None);
        }
    }

    /// The page's word on the microphone (the panels' screen's).
    fn microphone_in_use(&mut self, apps: &[String]) {
        self.inner.microphone_in_use(apps);
    }

    /// What the input aids hold (the panels' screen's notice and words).
    fn aids_held(&mut self, held: &pw_viewer_sdk::aids::Held, before: &pw_viewer_sdk::aids::Held) {
        self.inner.aids_held(held, before);
    }

    fn focus(&mut self, _w: &RemoteWindow) {
        let _ = self.desk.borrow().canvas.focus();
    }

    fn app_actions(&mut self, app_id: &str, actions: &[AppAction]) {
        // Kept by the panels' screen, whose map the desk shares.
        self.inner.app_actions(app_id, actions);
        // An open menu of what's changed goes (its items were the old
        // ones), dropped with the desk let go, as its focus moving runs the
        // page's listeners.
        let open = self.desk.borrow_mut().actions_menu.take();
        drop(open);
        self.desk.borrow().show_actions();
    }

    fn clipboard_offered(&mut self, selection: Selection, types: &[String]) {
        self.inner.clipboard_offered(selection, types);
    }

    fn clipboard_request(&mut self, request: u32, selection: Selection, mime: &str) -> bool {
        self.inner.clipboard_request(request, selection, mime)
    }

    fn file_read(&mut self, read: u32, transfer: u32, entry: u32, offset: u64, length: u32) -> bool {
        self.inner.file_read(read, transfer, entry, offset, length)
    }

    fn clipboard_contents(&mut self, request: u32, data: Option<&[u8]>) {
        self.inner.clipboard_contents(request, data);
    }

    /// An app's copied files, pulled for the panels' screen's download.
    fn file_store(&mut self, op: &pw_files::Store) {
        self.inner.file_store(op);
    }

    fn announce(&mut self, w: &RemoteWindow, text: &str, assertive: bool) {
        self.inner.announce(w, text, assertive);
    }

    /// Kept for when the pointer is over the window.
    fn cursor(&mut self, w: &RemoteWindow, cursor: &pw_proto::common::Cursor) {
        let mut d = self.desk.borrow_mut();
        let css = crate::cursor::css(&d.document, cursor, d.cursor_size);
        d.cursors.insert(w.id, (cursor.clone(), css));
        d.show_cursor(Some(w.id));
    }
}
