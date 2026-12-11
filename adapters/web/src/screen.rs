//! The page's screen: each remote window a panel with chrome the viewer
//! draws (its title, a close button; moved by its title, resized from its
//! corner), its picture on a canvas, and input from the canvas's DOM events
//! as the protocol has it (decision 23: `KeyboardEvent.code` and `.key` are
//! already W3C's).

use std::collections::BTreeMap;

use pw_proto::{
    common::{A11yUpdate, InputEvent, WindowStates},
    vp::WindowId,
};
use pw_viewer_sdk::{Presenter, RemoteWindow, UiEvent};
use tokio::sync::mpsc;
use wasm_bindgen::{Clamped, JsCast, prelude::*};
use web_sys::{CanvasRenderingContext2d, Document, HtmlCanvasElement, HtmlElement, ImageData};

/// A wheel's line, in logical pixels (as the desktop viewer's).
const LINE_PIXELS: f64 = 40.0;
/// Where new windows go: each a step down and right of the last.
const CASCADE: (i32, i32) = (32, 32);
const FIRST: (i32, i32) = (24, 24);

type Listener = Closure<dyn FnMut(web_sys::Event)>;

/// A remote window's panel.
struct Panel {
    frame: HtmlElement,
    title: HtmlElement,
    canvas: HtmlCanvasElement,
    context: CanvasRenderingContext2d,
    /// The picture as the canvas takes it (RGBA), kept between frames.
    rgba: Vec<u8>,
    /// The canvas's buffer size, in picture pixels.
    size: (u32, u32),
    /// Kept alive while the panel's elements may call them.
    _listeners: Vec<Listener>,
    resize: (web_sys::ResizeObserver, Closure<dyn FnMut(js_sys::Array)>),
}

/// The page's [`Presenter`]: panels in `root`, input sent to `ui`.
pub struct Screen {
    document: Document,
    root: HtmlElement,
    ui: mpsc::UnboundedSender<UiEvent>,
    panels: BTreeMap<WindowId, Panel>,
    next: (i32, i32),
}

fn element<T: JsCast>(document: &Document, tag: &str) -> T {
    document.create_element(tag).expect("a known element").unchecked_into()
}

fn px(v: impl std::fmt::Display) -> String {
    format!("{v}px")
}

impl Screen {
    /// Panels go in the element with id `root_id`.
    pub fn new(root_id: &str, ui: mpsc::UnboundedSender<UiEvent>) -> Result<Screen, String> {
        let document = web_sys::window().and_then(|w| w.document()).ok_or("no document")?;
        let root = document.get_element_by_id(root_id).ok_or_else(|| format!("no element #{root_id}"))?.unchecked_into();
        Ok(Screen { document, root, ui, panels: BTreeMap::new(), next: FIRST })
    }

    /// Where a new window goes: beside its parent if it has one, else the
    /// next step of the cascade.
    fn place(&mut self, window: &RemoteWindow) -> (i32, i32) {
        if let (Some(parent), Some((x, y))) = (self.panels.get(&window.parent), window.offset) {
            let (left, top) = (parent.frame.offset_left(), parent.frame.offset_top());
            return (left + x as i32, top + parent.title.offset_height() + y as i32);
        }
        let at = self.next;
        self.next = (at.0 + CASCADE.0, at.1 + CASCADE.1);
        if self.next.1 > 400 {
            self.next = FIRST;
        }
        at
    }
}

/// The text a key types, if any: a single character, unless a shortcut
/// modifier is held (AltGr's characters type, though browsers report it as
/// Control and Alt on some systems).
fn typed(event: &web_sys::KeyboardEvent) -> Option<String> {
    let key = event.key();
    let shortcut = (event.ctrl_key() || event.meta_key()) && !event.get_modifier_state("AltGraph");
    (key.chars().count() == 1 && !shortcut).then_some(key)
}

fn listen(target: &web_sys::EventTarget, name: &str, listeners: &mut Vec<Listener>, f: impl FnMut(web_sys::Event) + 'static) {
    let listener = Closure::<dyn FnMut(web_sys::Event)>::new(f);
    target.add_event_listener_with_callback(name, listener.as_ref().unchecked_ref()).expect("listening");
    listeners.push(listener);
}

impl Presenter for Screen {
    fn window_added(&mut self, window: &RemoteWindow) {
        let id = window.id;
        let (left, top) = self.place(window);
        let frame: HtmlElement = element(&self.document, "section");
        frame.set_class_name("window");
        let style = frame.style();
        let _ = style.set_property("left", &px(left));
        let _ = style.set_property("top", &px(top));
        let title: HtmlElement = element(&self.document, "header");
        let name: HtmlElement = element(&self.document, "span");
        name.set_text_content(Some(&window.title));
        let close: HtmlElement = element(&self.document, "button");
        close.set_text_content(Some("×"));
        let _ = close.set_attribute("aria-label", "Close");
        let _ = title.append_child(&name);
        let _ = title.append_child(&close);
        let canvas: HtmlCanvasElement = element(&self.document, "canvas");
        let _ = canvas.set_attribute("tabindex", "0");
        let _ = canvas.set_attribute("role", "application");
        let _ = canvas.set_attribute("aria-roledescription", "remote window");
        let _ = canvas.set_attribute("aria-label", &window.title);
        let _ = frame.set_attribute("aria-label", &window.title);
        canvas.set_width(window.width.max(1));
        canvas.set_height(window.height.max(1));
        let _ = canvas.style().set_property("width", &px(window.width));
        let _ = canvas.style().set_property("height", &px(window.height));
        let _ = frame.append_child(&title);
        let _ = frame.append_child(&canvas);
        let _ = self.root.append_child(&frame);
        let context: CanvasRenderingContext2d = canvas.get_context("2d").ok().flatten().expect("a 2D context").unchecked_into();

        let mut listeners = Vec::new();
        let input = {
            let ui = self.ui.clone();
            move |event: InputEvent| {
                let _ = ui.send(UiEvent::Input { window: id, event });
            }
        };
        let target: &web_sys::EventTarget = canvas.as_ref();
        let send = input.clone();
        listen(target, "pointermove", &mut listeners, move |e| {
            let e: web_sys::MouseEvent = e.unchecked_into();
            send(InputEvent::PointerMotion { x: f64::from(e.offset_x()), y: f64::from(e.offset_y()) });
        });
        let (send, focus) = (input.clone(), canvas.clone());
        listen(target, "pointerdown", &mut listeners, move |e| {
            let e: web_sys::PointerEvent = e.unchecked_into();
            e.prevent_default();
            let _ = focus.focus();
            let _ = focus.set_pointer_capture(e.pointer_id());
            send(InputEvent::PointerMotion { x: f64::from(e.offset_x()), y: f64::from(e.offset_y()) });
            send(InputEvent::PointerButton { button: e.button().max(0) as u32, pressed: true });
        });
        let send = input.clone();
        listen(target, "pointerup", &mut listeners, move |e| {
            let e: web_sys::PointerEvent = e.unchecked_into();
            send(InputEvent::PointerButton { button: e.button().max(0) as u32, pressed: false });
        });
        let send = input.clone();
        listen(target, "pointerleave", &mut listeners, move |_| send(InputEvent::PointerLeave));
        let (send, height) = (input.clone(), window.height);
        listen(target, "wheel", &mut listeners, move |e| {
            let e: web_sys::WheelEvent = e.unchecked_into();
            e.prevent_default();
            let unit = match e.delta_mode() {
                web_sys::WheelEvent::DOM_DELTA_LINE => LINE_PIXELS,
                web_sys::WheelEvent::DOM_DELTA_PAGE => f64::from(height),
                _ => 1.0,
            };
            send(InputEvent::Scroll { dx: e.delta_x() * unit, dy: e.delta_y() * unit });
        });
        listen(target, "contextmenu", &mut listeners, |e| e.prevent_default());
        for (name, pressed) in [("keydown", true), ("keyup", false)] {
            let send = input.clone();
            listen(target, name, &mut listeners, move |e| {
                let e: web_sys::KeyboardEvent = e.unchecked_into();
                e.prevent_default();
                let modifiers = pw_viewer_sdk::keys::modifiers(e.shift_key(), e.ctrl_key(), e.alt_key(), e.meta_key());
                let text = if pressed { typed(&e) } else { None };
                for event in pw_viewer_sdk::keys::events(e.code(), e.key(), pressed, e.repeat(), modifiers, text.as_deref()) {
                    send(event);
                }
            });
        }
        for (name, focused) in [("focus", true), ("blur", false)] {
            let send = input.clone();
            listen(target, name, &mut listeners, move |_| send(InputEvent::KeyboardFocus { focused }));
        }
        let ui = self.ui.clone();
        listen(close.as_ref(), "click", &mut listeners, move |_| {
            let _ = ui.send(UiEvent::Close { window: id });
        });
        // Moved by its title: the viewer's own, nothing to tell the session.
        let dragging = std::rc::Rc::new(std::cell::Cell::new(None::<(i32, i32)>));
        let (from, header) = (dragging.clone(), title.clone());
        listen(title.as_ref(), "pointerdown", &mut listeners, move |e| {
            let e: web_sys::PointerEvent = e.unchecked_into();
            from.set(Some((e.client_x(), e.client_y())));
            let _ = header.set_pointer_capture(e.pointer_id());
        });
        let (from, moved) = (dragging.clone(), frame.clone());
        listen(title.as_ref(), "pointermove", &mut listeners, move |e| {
            let e: web_sys::PointerEvent = e.unchecked_into();
            if let Some((x, y)) = from.get() {
                let (dx, dy) = (e.client_x() - x, e.client_y() - y);
                let _ = moved.style().set_property("left", &px(moved.offset_left() + dx));
                let _ = moved.style().set_property("top", &px(moved.offset_top() + dy));
                from.set(Some((e.client_x(), e.client_y())));
            }
        });
        let from = dragging;
        listen(title.as_ref(), "pointerup", &mut listeners, move |_| from.set(None));
        // Resized from its corner (CSS): the canvas's new logical size goes to the app.
        let (ui, shown) = (self.ui.clone(), std::cell::Cell::new((window.width, window.height)));
        let observer = Closure::<dyn FnMut(js_sys::Array)>::new(move |entries: js_sys::Array| {
            let Some(entry) = entries.get(0).dyn_into::<web_sys::ResizeObserverEntry>().ok() else { return };
            let rect = entry.content_rect();
            let size = (rect.width().round().max(1.0) as u32, rect.height().round().max(1.0) as u32);
            if size != shown.get() {
                shown.set(size);
                let scale = web_sys::window().map_or(1.0, |w| w.device_pixel_ratio());
                let _ = ui.send(UiEvent::Resize { window: id, width: size.0, height: size.1, scale, states: WindowStates::default() });
            }
        });
        let resize = web_sys::ResizeObserver::new(observer.as_ref().unchecked_ref()).expect("a resize observer");
        resize.observe(&canvas);
        // Draw at the device's pixel density, so text stays sharp.
        let scale = web_sys::window().map_or(1.0, |w| w.device_pixel_ratio());
        if scale != 1.0 {
            let _ = self.ui.send(UiEvent::Resize {
                window: id,
                width: window.width,
                height: window.height,
                scale,
                states: WindowStates::default(),
            });
        }
        self.panels.insert(
            id,
            Panel {
                frame,
                title: name,
                canvas,
                context,
                rgba: Vec::new(),
                size: (0, 0),
                _listeners: listeners,
                resize: (resize, observer),
            },
        );
    }

    fn window_removed(&mut self, id: WindowId) {
        if let Some(panel) = self.panels.remove(&id) {
            panel.resize.0.disconnect();
            panel.frame.remove();
        }
    }

    fn title_changed(&mut self, window: &RemoteWindow) {
        if let Some(panel) = self.panels.get(&window.id) {
            panel.title.set_text_content(Some(&window.title));
            let _ = panel.canvas.set_attribute("aria-label", &window.title);
            let _ = panel.frame.set_attribute("aria-label", &window.title);
        }
    }

    fn present(&mut self, window: &RemoteWindow) {
        let (Some(panel), Some(picture)) = (self.panels.get_mut(&window.id), window.picture.as_ref()) else { return };
        if picture.gpu.is_some() || picture.pixels.is_empty() {
            return;
        }
        let (width, height) = (picture.width, picture.height);
        let mut rows = match picture.damage {
            Some([_, y, _, h]) if panel.size == (width, height) => y.min(height)..(y + h).min(height),
            _ => 0..height,
        };
        if panel.size != (width, height) {
            panel.canvas.set_width(width);
            panel.canvas.set_height(height);
            let _ = panel.canvas.style().set_property("width", &px(window.width));
            let _ = panel.canvas.style().set_property("height", &px(window.height));
            panel.rgba.resize(width as usize * height as usize * 4, 0);
            panel.size = (width, height);
            rows = 0..height;
        }
        if rows.is_empty() {
            return;
        }
        // BGRX to RGBA, the damaged rows only.
        let stride = width as usize * 4;
        let span = rows.start as usize * stride..rows.end as usize * stride;
        for (out, bgrx) in panel.rgba[span.clone()].as_chunks_mut::<4>().0.iter_mut().zip(picture.pixels[span.clone()].as_chunks::<4>().0) {
            *out = [bgrx[2], bgrx[1], bgrx[0], 0xff];
        }
        match ImageData::new_with_u8_clamped_array_and_sh(Clamped(&panel.rgba[span]), width, rows.end - rows.start) {
            Ok(image) => {
                let _ = panel.context.put_image_data(&image, 0.0, f64::from(rows.start));
            }
            Err(e) => tracing::warn!(error = ?e, "a picture the canvas didn't take"),
        }
    }

    fn accessibility_changed(&mut self, _window: &RemoteWindow, _update: &A11yUpdate) {
        // The tree's mirror into the DOM (docs/design/web-viewer.md) is next.
    }

    fn focus(&mut self, window: &RemoteWindow) {
        if let Some(panel) = self.panels.get(&window.id) {
            let _ = panel.canvas.focus();
        }
    }
}
