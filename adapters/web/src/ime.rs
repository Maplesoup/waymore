//! The browser's input method on a window's canvas (decision 23): a canvas
//! isn't editable, so browsers give it no composition, and an input
//! method's text (Japanese, Chinese, a phone's keyboard) never reached the
//! session. Chromium's EditContext gives one to the canvas itself, so focus,
//! and what screen readers are pointed at (`aria-activedescendant`), stay
//! as they are: its composition goes as the protocol's preedit and its end
//! as the commit, and text it inserts outside one (an emoji picker,
//! dictation) as a commit. Browsers without EditContext (Firefox, Safari)
//! keep keys and their text only.
//!
//! The context's text is only what's being composed: emptied after each
//! commit, so the page holds none of the app's text.

use std::{cell::RefCell, rc::Rc};

use js_sys::Reflect;
use pw_proto::common::{InputEvent, TextEdit};
use wasm_bindgen::{JsCast, JsValue};

use crate::screen::{Listener, listen};

/// The most UTF-16 units a composition holds (more than any input
/// method's); past it, what's composed is cut there.
const COMPOSED: usize = 1024;

#[derive(Default)]
struct Composing {
    /// What's composed, in UTF-16 units as EditContext counts (Bound:
    /// COMPOSED).
    text: Vec<u16>,
    active: bool,
}

/// Gives `canvas` an EditContext, if the browser has them, whose text
/// reaches `send` as the input method's. Whether it did.
pub(crate) fn attach(canvas: &web_sys::HtmlCanvasElement, listeners: &mut Vec<Listener>, send: Rc<dyn Fn(InputEvent)>) -> bool {
    let Some(window) = web_sys::window() else { return false };
    let Ok(class) = Reflect::get(&window, &"EditContext".into()).and_then(|c| c.dyn_into::<js_sys::Function>()) else { return false };
    let Ok(context) = Reflect::construct(&class, &js_sys::Array::new()) else { return false };
    if Reflect::set(canvas, &"editContext".into(), &context).is_err() {
        return false;
    }
    let state = Rc::new(RefCell::new(Composing::default()));
    let target: web_sys::EventTarget = context.clone().unchecked_into();
    let target = &target;
    let s = state.clone();
    listen(target, "compositionstart", listeners, move |_| {
        let mut s = s.borrow_mut();
        s.active = true;
        s.text.clear();
    });
    let (s, out, ctx) = (state.clone(), send.clone(), context.clone());
    listen(target, "textupdate", listeners, move |e| {
        let number = |name: &str| Reflect::get(&e, &name.into()).ok().and_then(|v| v.as_f64()).unwrap_or(0.0).max(0.0) as usize;
        let text = Reflect::get(&e, &"text".into()).ok().and_then(|v| v.as_string()).unwrap_or_default();
        let (start, end, selection) = (number("updateRangeStart"), number("updateRangeEnd"), number("selectionStart"));
        let mut s = s.borrow_mut();
        if !s.active {
            // Inserted outside a composition: a commit of its own.
            drop(s);
            if !text.is_empty() {
                out(InputEvent::Text(TextEdit::commit(0, text)));
            }
            empty(&ctx);
            return;
        }
        let len = s.text.len();
        let (start, end) = (start.min(len), end.min(len).max(start.min(len)));
        s.text.splice(start..end, text.encode_utf16());
        s.text.truncate(COMPOSED);
        let composed = String::from_utf16_lossy(&s.text);
        // The protocol's cursor counts characters.
        let cursor = String::from_utf16_lossy(&s.text[..selection.min(s.text.len())]).chars().count() as u32;
        out(InputEvent::Text(TextEdit::Preedit { revision: 0, text: composed, cursor, segments: Vec::new() }));
    });
    let (s, out, ctx) = (state, send, context);
    listen(target, "compositionend", listeners, move |_| {
        let mut s = s.borrow_mut();
        s.active = false;
        let composed = String::from_utf16_lossy(&s.text);
        s.text.clear();
        drop(s);
        // Its end commits what was composed (none: it was cancelled).
        out(InputEvent::Text(match composed.is_empty() {
            true => TextEdit::Preedit { revision: 0, text: String::new(), cursor: 0, segments: Vec::new() },
            false => TextEdit::commit(0, composed),
        }));
        empty(&ctx);
    });
    true
}

/// The input method's candidates shown by the window: the context's
/// control bounds, the canvas's place on the screen.
pub(crate) fn place(canvas: &web_sys::HtmlCanvasElement) {
    let Ok(context) = Reflect::get(canvas, &"editContext".into()) else { return };
    if context.is_null() || context.is_undefined() {
        return;
    }
    let rect = canvas.get_bounding_client_rect();
    let Ok(dom_rect) = web_sys::DomRect::new_with_x_and_y_and_width_and_height(rect.x(), rect.y(), rect.width(), rect.height()) else {
        return;
    };
    call(&context, "updateControlBounds", &[dom_rect.into()]);
}

/// The caret (logical pixels in the window, as the canvas's CSS pixels)
/// as the context's selection bounds, so candidates show by it.
pub(crate) fn caret(canvas: &web_sys::HtmlCanvasElement, [x, y, width, height]: [f64; 4]) {
    let Ok(context) = Reflect::get(canvas, &"editContext".into()) else { return };
    if context.is_null() || context.is_undefined() {
        return;
    }
    let at = canvas.get_bounding_client_rect();
    let Ok(rect) = web_sys::DomRect::new_with_x_and_y_and_width_and_height(at.x() + x, at.y() + y, width, height) else { return };
    call(&context, "updateSelectionBounds", &[rect.into()]);
}

/// Empties the context, so it holds none of the app's text.
fn empty(context: &JsValue) {
    let len = Reflect::get(context, &"text".into()).ok().and_then(|t| t.as_string()).map_or(0, |t| t.encode_utf16().count());
    call(context, "updateText", &[0.into(), (len as u32).into(), "".into()]);
    call(context, "updateSelection", &[0.into(), 0.into()]);
}

fn call(target: &JsValue, name: &str, args: &[JsValue]) {
    if let Ok(f) = Reflect::get(target, &name.into()).and_then(|f| f.dyn_into::<js_sys::Function>()) {
        let _ = f.apply(target, &args.iter().collect::<js_sys::Array>());
    }
}
