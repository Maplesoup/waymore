//! The browser's input method on a window's canvas (decision 23): a canvas
//! isn't editable, so browsers give it no composition, and an input
//! method's text (Japanese, Chinese, a phone's keyboard) never reached the
//! session. Chromium's EditContext gives one to the canvas itself, so focus,
//! and what screen readers are pointed at (`aria-activedescendant`), stay
//! as they are. Browsers without EditContext (Firefox, Safari) keep keys
//! and their text only.
//!
//! The context holds the focused field's text around the caret as the
//! session mirrors it (none for a sensitive field), so an input method can
//! work on it: its composition goes as the protocol's preedit and its end
//! as the commit, text it replaces around the caret (autocorrect, a
//! conversion redone, an emoji picker, dictation) as a commit with its
//! deletions (`edit_context`).

use std::{cell::RefCell, rc::Rc};

use js_sys::Reflect;
use pw_proto::common::InputEvent;
use wasm_bindgen::{JsCast, JsValue};

use crate::{
    edit_context::{Context, Reset},
    screen::{Listener, listen},
};

/// A canvas's input method: its EditContext and what it holds.
pub(crate) struct Ime {
    context: JsValue,
    model: Context,
}

pub(crate) type Handle = Rc<RefCell<Ime>>;

/// Gives `canvas` an EditContext, if the browser has them, whose text
/// reaches `send` as the input method's.
pub(crate) fn attach(canvas: &web_sys::HtmlCanvasElement, listeners: &mut Vec<Listener>, send: Rc<dyn Fn(InputEvent)>) -> Option<Handle> {
    let window = web_sys::window()?;
    let class = Reflect::get(&window, &"EditContext".into()).ok()?.dyn_into::<js_sys::Function>().ok()?;
    let context = Reflect::construct(&class, &js_sys::Array::new()).ok()?;
    Reflect::set(canvas, &"editContext".into(), &context).ok()?;
    let ime = Rc::new(RefCell::new(Ime { context: context.clone(), model: Context::default() }));
    let target: web_sys::EventTarget = context.unchecked_into();
    let target = &target;
    let i = ime.clone();
    listen(target, "compositionstart", listeners, move |_| i.borrow_mut().model.composition_start());
    let (i, out) = (ime.clone(), send.clone());
    listen(target, "textupdate", listeners, move |e| {
        let number = |name: &str| Reflect::get(&e, &name.into()).ok().and_then(|v| v.as_f64()).unwrap_or(0.0).max(0.0) as usize;
        let text = Reflect::get(&e, &"text".into()).ok().and_then(|v| v.as_string()).unwrap_or_default();
        let (start, end, selection) = (number("updateRangeStart"), number("updateRangeEnd"), number("selectionStart"));
        let edits = i.borrow_mut().model.update(start, end, &text, selection);
        for edit in edits {
            out(InputEvent::Text(edit));
        }
    });
    let (i, out) = (ime.clone(), send);
    listen(target, "compositionend", listeners, move |_| {
        let (edits, reset) = i.borrow_mut().model.composition_end();
        for edit in edits {
            out(InputEvent::Text(edit));
        }
        if let Some(reset) = reset {
            set(&i.borrow().context, &reset);
        }
    });
    Some(ime)
}

/// The focused field's text as the session mirrors it (`before` and
/// `after` the caret; none: no field, or a sensitive one).
pub(crate) fn field(ime: &Handle, before: &str, after: &str) {
    let mut ime = ime.borrow_mut();
    if let Some(reset) = ime.model.field(before, after) {
        set(&ime.context, &reset);
    }
}

/// The browser's context set to the model's text and caret.
fn set(context: &JsValue, reset: &Reset) {
    let len = Reflect::get(context, &"text".into()).ok().and_then(|t| t.as_string()).map_or(0, |t| t.encode_utf16().count());
    call(context, "updateText", &[0.into(), (len as u32).into(), reset.text.as_str().into()]);
    call(context, "updateSelection", &[(reset.selection as u32).into(), (reset.selection as u32).into()]);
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

fn call(target: &JsValue, name: &str, args: &[JsValue]) {
    if let Ok(f) = Reflect::get(target, &name.into()).and_then(|f| f.dyn_into::<js_sys::Function>()) {
        let _ = f.apply(target, &args.iter().collect::<js_sys::Array>());
    }
}
