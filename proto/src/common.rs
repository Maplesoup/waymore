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

/// One node of a window's accessibility tree, in AccessKit's vocabulary
/// (draft, decisions 18 and 19).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct A11yNode {
    pub id: u64,
    /// An AccessKit `Role` name, e.g. "Button".
    pub role: String,
    pub label: String,
    pub description: String,
    pub value: String,
    /// Logical pixels from the window's top-left corner: x, y, width, height.
    pub bounds: [f64; 4],
    /// [`A11yNode::FOCUSABLE`] and friends.
    pub states: u32,
    pub children: Vec<u64>,
    /// [`A11yNode::CAN_FOCUS`] and friends.
    pub actions: u32,
}

impl A11yNode {
    pub const FOCUSABLE: u32 = 1;
    pub const DISABLED: u32 = 2;
    pub const CHECKED: u32 = 4;
    pub const MIXED: u32 = 8;
    pub const EXPANDED: u32 = 16;
    pub const COLLAPSED: u32 = 32;
    pub const SELECTED: u32 = 64;
    pub const EDITABLE: u32 = 128;
    pub const MULTILINE: u32 = 256;
    pub const READ_ONLY: u32 = 512;
    pub const PROTECTED: u32 = 1024;
    pub const OFFSCREEN: u32 = 2048;
    pub const REQUIRED: u32 = 4096;

    pub const CAN_FOCUS: u32 = 1;
    pub const CAN_CLICK: u32 = 2;
    pub const CAN_SET_VALUE: u32 = 4;

    pub fn has(&self, state: u32) -> bool {
        self.states & state == state
    }

    pub(crate) fn to_wire(&self) -> w::A11yNode {
        let [x, y, width, height] = self.bounds;
        w::A11yNode {
            id: self.id,
            role: self.role.clone(),
            label: self.label.clone(),
            description: self.description.clone(),
            value: self.value.clone(),
            bounds: Some(w::A11yRect { x, y, width, height }),
            states: self.states,
            children: self.children.clone(),
            actions: self.actions,
        }
    }

    pub(crate) fn from_wire(n: w::A11yNode) -> Result<Self, DecodeError> {
        let b = n.bounds.unwrap_or_default();
        let bounds = [finite(b.x)?, finite(b.y)?, finite(b.width)?, finite(b.height)?];
        if n.id == 0 {
            return Err(DecodeError::Invalid("accessibility node id 0"));
        }
        Ok(A11yNode {
            id: n.id,
            role: n.role,
            label: n.label,
            description: n.description,
            value: n.value,
            bounds,
            states: n.states,
            children: n.children,
            actions: n.actions,
        })
    }
}

/// A change to a window's accessibility tree; with `reset`, the whole tree.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct A11yUpdate {
    pub nodes: Vec<A11yNode>,
    pub removed: Vec<u64>,
    /// 0: the tree is empty.
    pub root: u64,
    /// 0: no node has focus.
    pub focus: u64,
    pub reset: bool,
}

impl A11yUpdate {
    pub(crate) fn to_wire(&self) -> w::A11yUpdate {
        w::A11yUpdate {
            nodes: self.nodes.iter().map(A11yNode::to_wire).collect(),
            removed: self.removed.clone(),
            root: self.root,
            focus: self.focus,
            reset: self.reset,
        }
    }

    pub(crate) fn from_wire(u: Option<w::A11yUpdate>) -> Result<Self, DecodeError> {
        let u = required(u, "accessibility update")?;
        Ok(A11yUpdate {
            nodes: u.nodes.into_iter().map(A11yNode::from_wire).collect::<Result<_, _>>()?,
            removed: u.removed,
            root: u.root,
            focus: u.focus,
            reset: u.reset,
        })
    }
}

/// Something an assistive technology asked a node to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum A11yAction {
    Focus { node: u64 },
    Click { node: u64 },
    SetValue { node: u64, value: String },
}

impl A11yAction {
    pub fn node(&self) -> u64 {
        match self {
            A11yAction::Focus { node } | A11yAction::Click { node } | A11yAction::SetValue { node, .. } => *node,
        }
    }

    pub(crate) fn to_wire(&self) -> w::A11yAction {
        use w::a11y_action::Action;
        let action = match self {
            A11yAction::Focus { .. } => Action::Focus(w::A11yFocus {}),
            A11yAction::Click { .. } => Action::Click(w::A11yClick {}),
            A11yAction::SetValue { value, .. } => Action::SetValue(value.clone()),
        };
        w::A11yAction { node: self.node(), action: Some(action) }
    }

    pub(crate) fn from_wire(a: Option<w::A11yAction>) -> Result<Self, DecodeError> {
        use w::a11y_action::Action;
        let a = required(a, "accessibility action")?;
        let node = a.node;
        Ok(match required(a.action, "accessibility action")? {
            Action::Focus(_) => A11yAction::Focus { node },
            Action::Click(_) => A11yAction::Click { node },
            Action::SetValue(value) => A11yAction::SetValue { node, value },
        })
    }
}
