//! Types shared by AP and VP.

use crate::{DecodeError, required, wire::common::v0 as w};

/// How a picture's bytes are laid out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    /// Blue, green, red, unused: 4 bytes a pixel, rows packed top to bottom.
    Bgrx8888,
}

impl PixelFormat {
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            PixelFormat::Bgrx8888 => 4,
        }
    }

    pub(crate) fn to_wire(self) -> i32 {
        match self {
            PixelFormat::Bgrx8888 => w::PixelFormat::Bgrx8888 as i32,
        }
    }

    pub(crate) fn from_wire(v: i32) -> Result<Self, DecodeError> {
        match w::PixelFormat::try_from(v) {
            Ok(w::PixelFormat::Bgrx8888) => Ok(PixelFormat::Bgrx8888),
            _ => Err(DecodeError::Invalid("pixel format")),
        }
    }
}

/// Modifier keys held during a key event.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers(pub u32);

impl Modifiers {
    pub const SHIFT: u32 = 1;
    pub const CONTROL: u32 = 2;
    pub const ALT: u32 = 4;
    pub const META: u32 = 8;

    pub fn contains(self, bits: u32) -> bool {
        self.0 & bits == bits
    }
}

/// A physical key; text comes separately as [`InputEvent::Text`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Key {
    /// W3C `KeyboardEvent.code`, e.g. "KeyA".
    pub code: String,
    /// W3C `KeyboardEvent.key` under the viewer's layout, e.g. "a".
    pub key: String,
    pub pressed: bool,
    pub repeat: bool,
    pub modifiers: Modifiers,
}

/// One input event aimed at a window; coordinates in logical pixels.
#[derive(Clone, Debug, PartialEq)]
pub enum InputEvent {
    PointerMotion {
        x: f64,
        y: f64,
    },
    PointerLeave,
    /// `button` as W3C `MouseEvent.button` (0 primary, 1 auxiliary, 2 secondary).
    PointerButton {
        button: u32,
        pressed: bool,
    },
    /// Positive `dy` scrolls down, positive `dx` right.
    Scroll {
        dx: f64,
        dy: f64,
    },
    Key(Key),
    /// Text the viewer's input method committed.
    Text(String),
}

impl InputEvent {
    pub(crate) fn to_wire(&self) -> w::InputEvent {
        use w::input_event::Event;
        let event = match self {
            InputEvent::PointerMotion { x, y } => Event::PointerMotion(w::PointerMotion { x: *x, y: *y }),
            InputEvent::PointerLeave => Event::PointerLeave(w::PointerLeave {}),
            InputEvent::PointerButton { button, pressed } => Event::PointerButton(w::PointerButton { button: *button, pressed: *pressed }),
            InputEvent::Scroll { dx, dy } => Event::Scroll(w::Scroll { dx: *dx, dy: *dy }),
            InputEvent::Key(k) => Event::Key(w::Key {
                code: k.code.clone(),
                key: k.key.clone(),
                pressed: k.pressed,
                repeat: k.repeat,
                modifiers: k.modifiers.0,
            }),
            InputEvent::Text(text) => Event::Text(w::Text { text: text.clone() }),
        };
        w::InputEvent { event: Some(event) }
    }

    pub(crate) fn from_wire(e: Option<w::InputEvent>) -> Result<Self, DecodeError> {
        use w::input_event::Event;
        Ok(match required(required(e, "input event")?.event, "input event")? {
            Event::PointerMotion(m) => InputEvent::PointerMotion { x: finite(m.x)?, y: finite(m.y)? },
            Event::PointerLeave(_) => InputEvent::PointerLeave,
            Event::PointerButton(b) => InputEvent::PointerButton { button: b.button, pressed: b.pressed },
            Event::Scroll(s) => InputEvent::Scroll { dx: finite(s.dx)?, dy: finite(s.dy)? },
            Event::Key(k) => {
                if k.code.is_empty() {
                    return Err(DecodeError::Missing("key code"));
                }
                InputEvent::Key(Key { code: k.code, key: k.key, pressed: k.pressed, repeat: k.repeat, modifiers: Modifiers(k.modifiers) })
            }
            Event::Text(t) => InputEvent::Text(t.text),
        })
    }
}

/// A coordinate or delta, which must be a real number.
fn finite(v: f64) -> Result<f64, DecodeError> {
    if v.is_finite() { Ok(v) } else { Err(DecodeError::Invalid("non-finite number")) }
}

/// A scale factor: finite and positive.
pub(crate) fn scale(v: f64) -> Result<f64, DecodeError> {
    if v.is_finite() && v > 0.0 { Ok(v) } else { Err(DecodeError::Invalid("scale")) }
}
