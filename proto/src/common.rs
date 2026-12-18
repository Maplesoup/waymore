//! Types shared by AP and VP.

use crate::{DecodeError, required, wire::common::v0 as w};

// Records that are plain data are the generated types themselves (checked
// on decode where it matters; docs/design/schema-format.md).
pub use w::{
    AccessibilitySettings, ColorFilter, Font, KeyLevels, KeyboardLayout, Menu, MenuItem, MenuItemKind, Positioner, PreeditSegment,
    PreeditStyle, Rect, ScrollArea, ScrollMode, TextCaret, TextField, TextPurpose, Theme, ThemeColors, WindowRole,
};
// The theme's colour scheme and a desktop's own settings (draft 27).
pub use w::{Capability, ConstraintKind, Selection};
pub use w::{ColorScheme, Setting, setting::Value as SettingValue};
// What a capability grant covers (draft 25).
pub use w::GrantScope;
// Program status records (draft 24): OSC 7501's.
pub use w::{BlockedKind, StatusRecord, WorkState};
// The pointer's look (draft 9): a CSS shape or the app's picture.
pub use w::{AppAction, Cursor, CursorImage, CursorShape, Icon, IconImage, cursor::Cursor as CursorKind};
pub use w::{FileEntry, FileList};
// A window state an app can ask for (draft 34).
pub use w::WindowState;

/// The states a viewer has a window in (draft 34): told to apps with their
/// size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct WindowStates {
    pub fullscreen: bool,
    pub maximized: bool,
}

/// A window state from the wire: none isn't one.
pub(crate) fn window_state(value: i32) -> Result<WindowState, DecodeError> {
    match WindowState::try_from(value) {
        Ok(WindowState::None) | Err(_) => Err(DecodeError::Invalid("window state")),
        Ok(state) => Ok(state),
    }
}

/// How a picture's bytes are laid out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    /// Blue, green, red, unused: 4 bytes a pixel, rows packed top to bottom.
    Bgrx8888,
    /// As BGRX with the fourth byte alpha, colours premultiplied by it.
    Bgra8888Premultiplied,
}

impl PixelFormat {
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            PixelFormat::Bgrx8888 | PixelFormat::Bgra8888Premultiplied => 4,
        }
    }

    /// The wire value (for records that carry the generated type).
    pub fn to_wire_value(self) -> i32 {
        self.to_wire()
    }

    pub(crate) fn to_wire(self) -> i32 {
        match self {
            PixelFormat::Bgrx8888 => w::PixelFormat::Bgrx8888 as i32,
            PixelFormat::Bgra8888Premultiplied => w::PixelFormat::Bgra8888Premultiplied as i32,
        }
    }

    pub(crate) fn from_wire(v: i32) -> Result<Self, DecodeError> {
        match w::PixelFormat::try_from(v) {
            Ok(w::PixelFormat::Bgrx8888) => Ok(PixelFormat::Bgrx8888),
            Ok(w::PixelFormat::Bgra8888Premultiplied) => Ok(PixelFormat::Bgra8888Premultiplied),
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
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Key {
    /// W3C `KeyboardEvent.code`, e.g. "KeyA".
    pub code: String,
    /// W3C `KeyboardEvent.key` under the viewer's layout, e.g. "a".
    pub key: String,
    pub pressed: bool,
    pub repeat: bool,
    pub modifiers: Modifiers,
    /// The same key in the user's Latin layout, for shortcuts.
    pub shortcut_key: String,
    /// The viewer's input method used it: take no text from it.
    pub composing: bool,
}

/// Text from the viewer's input method, made against the focused field's
/// revision; offsets count Unicode scalar values (decision 23).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextEdit {
    Commit { revision: u64, text: String, delete_before: u32, delete_after: u32 },
    Preedit { revision: u64, text: String, cursor: u32, segments: Vec<PreeditSegment> },
}

impl TextEdit {
    /// A plain commit of `text` at the caret.
    pub fn commit(revision: u64, text: impl Into<String>) -> Self {
        TextEdit::Commit { revision, text: text.into(), delete_before: 0, delete_after: 0 }
    }

    pub fn revision(&self) -> u64 {
        match self {
            TextEdit::Commit { revision, .. } | TextEdit::Preedit { revision, .. } => *revision,
        }
    }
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
    /// Text from the viewer's input method.
    Text(TextEdit),
    /// Unaccelerated movement (while the pointer is locked, or when asked for).
    PointerRelative {
        dx: f64,
        dy: f64,
    },
    /// The keyboard entered (`focused`) or left the window (draft 37).
    KeyboardFocus {
        focused: bool,
    },
}

impl InputEvent {
    /// As the generated type.
    pub fn to_wire(&self) -> w::InputEvent {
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
                shortcut_key: k.shortcut_key.clone(),
                composing: k.composing,
            }),
            InputEvent::Text(edit) => Event::Text(match edit {
                TextEdit::Commit { revision, text, delete_before, delete_after } => w::TextEdit {
                    revision: *revision,
                    edit: Some(w::text_edit::Edit::Commit(w::TextCommit {
                        text: text.clone(),
                        delete_before: *delete_before,
                        delete_after: *delete_after,
                    })),
                },
                TextEdit::Preedit { revision, text, cursor, segments } => w::TextEdit {
                    revision: *revision,
                    edit: Some(w::text_edit::Edit::Preedit(w::TextPreedit {
                        text: text.clone(),
                        cursor: *cursor,
                        segments: segments.clone(),
                    })),
                },
            }),
            InputEvent::PointerRelative { dx, dy } => Event::PointerRelative(w::PointerRelative { dx: *dx, dy: *dy }),
            InputEvent::KeyboardFocus { focused } => Event::KeyboardFocus(w::KeyboardFocus { focused: *focused }),
        };
        w::InputEvent { event: Some(event) }
    }

    /// From the generated type, checked (scripted input carries that type).
    pub fn from_wire(e: Option<w::InputEvent>) -> Result<Self, DecodeError> {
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
                InputEvent::Key(Key {
                    code: k.code,
                    key: k.key,
                    pressed: k.pressed,
                    repeat: k.repeat,
                    modifiers: Modifiers(k.modifiers),
                    shortcut_key: k.shortcut_key,
                    composing: k.composing,
                })
            }
            Event::Text(t) => InputEvent::Text(match required(t.edit, "text edit")? {
                w::text_edit::Edit::Commit(c) if c.text.len() > MAX_INPUT_TEXT => return Err(DecodeError::Invalid("input text")),
                w::text_edit::Edit::Preedit(p) if p.text.len() > MAX_INPUT_TEXT || p.segments.len() > MAX_PREEDIT_SEGMENTS => {
                    return Err(DecodeError::Invalid("input text"));
                }
                w::text_edit::Edit::Commit(c) => {
                    TextEdit::Commit { revision: t.revision, text: c.text, delete_before: c.delete_before, delete_after: c.delete_after }
                }
                w::text_edit::Edit::Preedit(p) => {
                    let len = p.text.chars().count() as u32;
                    if p.cursor > len || p.segments.iter().any(|s| s.start > s.end || s.end > len) {
                        return Err(DecodeError::Invalid("preedit offsets"));
                    }
                    TextEdit::Preedit { revision: t.revision, text: p.text, cursor: p.cursor, segments: p.segments }
                }
            }),
            Event::PointerRelative(r) => InputEvent::PointerRelative { dx: finite(r.dx)?, dy: finite(r.dy)? },
            Event::KeyboardFocus(f) => InputEvent::KeyboardFocus { focused: f.focused },
        })
    }
}

/// The longest text one input-method edit carries, in bytes (pastes go
/// through the clipboard), and the most segments a preedit has.
pub const MAX_INPUT_TEXT: usize = 4_096;
pub const MAX_PREEDIT_SEGMENTS: usize = 64;

/// A coordinate or delta, which must be a real number.
fn finite(v: f64) -> Result<f64, DecodeError> {
    if v.is_finite() { Ok(v) } else { Err(DecodeError::Invalid("non-finite number")) }
}

/// A scale factor: finite and positive.
pub(crate) fn scale(v: f64) -> Result<f64, DecodeError> {
    if v.is_finite() && v > 0.0 { Ok(v) } else { Err(DecodeError::Invalid("scale")) }
}

/// One node of a window's accessibility tree, in AccessKit's vocabulary
/// (decisions 18 and 19). Defaults mean "not set".
#[derive(Clone, Debug, Default, PartialEq)]
pub struct A11yNode {
    pub id: u64,
    /// An AccessKit `Role` name, e.g. "Button", "TextRun".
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
    /// Text runs: each character's length in UTF-8 bytes.
    pub character_lengths: Vec<u8>,
    /// Text runs: the character index where each word starts.
    pub word_starts: Vec<u8>,
    pub text_selection: Option<A11yTextSelection>,
    /// Text runs, the geometry tier: each character's start and advance along
    /// the run, in 1/8 logical pixels from the start of its bounds (widths
    /// empty: not sent; positions empty with widths: each character starts
    /// where the one before ends).
    pub character_positions: Vec<u16>,
    pub character_widths: Vec<u16>,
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
}

/// A caret (anchor = focus) or selection in a text field's runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct A11yTextSelection {
    pub anchor_node: u64,
    pub anchor_character: u32,
    pub focus_node: u64,
    pub focus_character: u32,
}

/// One property of a node, as a change sets it.
#[derive(Clone, Debug, PartialEq)]
pub enum A11yProperty {
    Role(String),
    Label(String),
    Description(String),
    Value(String),
    Bounds([f64; 4]),
    States(u32),
    Children(Vec<u64>),
    Actions(u32),
    CharacterLengths(Vec<u8>),
    WordStarts(Vec<u8>),
    TextSelection(A11yTextSelection),
    CharacterPositions(Vec<u16>),
    CharacterWidths(Vec<u16>),
    /// `delete` widths at `start` become `insert` (keeps the rest of the
    /// geometry through a text change; empty: keeps it all).
    CharacterWidthsSplice {
        start: u32,
        delete: u32,
        insert: Vec<u16>,
    },
    /// `delete` characters at character `start` of the value become `insert`.
    ValueSplice {
        start: u32,
        delete: u32,
        insert: String,
    },
}

/// Which property, for clearing one (the schema's field numbers).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u32)]
pub enum A11yPropertyKind {
    Role = 1,
    Label = 2,
    Description = 3,
    Value = 4,
    Bounds = 5,
    States = 6,
    Children = 7,
    Actions = 8,
    CharacterLengths = 9,
    WordStarts = 10,
    TextSelection = 11,
    CharacterPositions = 13,
    CharacterWidths = 14,
}

impl A11yPropertyKind {
    fn from_wire(v: u32) -> Result<Self, DecodeError> {
        use A11yPropertyKind::*;
        Ok(match v {
            1 => Role,
            2 => Label,
            3 => Description,
            4 => Value,
            5 => Bounds,
            6 => States,
            7 => Children,
            8 => Actions,
            9 => CharacterLengths,
            10 => WordStarts,
            11 => TextSelection,
            13 => CharacterPositions,
            14 => CharacterWidths,
            _ => return Err(DecodeError::Invalid("accessibility property to clear")),
        })
    }
}

/// A node created (from no properties) or changed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct A11yNodeChange {
    pub id: u64,
    pub set: Vec<A11yProperty>,
    pub cleared: Vec<A11yPropertyKind>,
}

impl A11yNodeChange {
    pub(crate) fn to_wire(&self) -> w::A11yNodeChange {
        w::A11yNodeChange {
            id: self.id,
            set: self.set.iter().map(property_to_wire).collect(),
            cleared: self.cleared.iter().map(|k| *k as u32).collect(),
        }
    }

    pub(crate) fn from_wire(c: w::A11yNodeChange) -> Result<Self, DecodeError> {
        if c.id == 0 {
            return Err(DecodeError::Invalid("accessibility node id 0"));
        }
        Ok(A11yNodeChange {
            id: c.id,
            set: c.set.into_iter().map(property_from_wire).collect::<Result<_, _>>()?,
            cleared: c.cleared.into_iter().map(A11yPropertyKind::from_wire).collect::<Result<_, _>>()?,
        })
    }
}

fn property_to_wire(p: &A11yProperty) -> w::A11yProperty {
    use w::a11y_property::Property as V;
    let value = match p {
        A11yProperty::Role(v) => V::Role(v.clone()),
        A11yProperty::Label(v) => V::Label(v.clone()),
        A11yProperty::Description(v) => V::Description(v.clone()),
        A11yProperty::Value(v) => V::Value(v.clone()),
        A11yProperty::Bounds([x, y, width, height]) => V::Bounds(w::A11yRect { x: *x, y: *y, width: *width, height: *height }),
        A11yProperty::States(v) => V::States(*v),
        A11yProperty::Children(ids) => V::Children(w::A11yChildren { ids: ids.clone() }),
        A11yProperty::Actions(v) => V::Actions(*v),
        A11yProperty::CharacterLengths(v) => V::CharacterLengths(v.clone().into()),
        A11yProperty::WordStarts(v) => V::WordStarts(v.clone().into()),
        A11yProperty::TextSelection(t) => V::TextSelection(w::A11yTextSelection {
            anchor_node: t.anchor_node,
            anchor_character: t.anchor_character,
            focus_node: t.focus_node,
            focus_character: t.focus_character,
        }),
        A11yProperty::CharacterPositions(v) => V::CharacterPositions(u16s_to_wire(v)),
        A11yProperty::CharacterWidths(v) => V::CharacterWidths(u16s_to_wire(v)),
        A11yProperty::CharacterWidthsSplice { start, delete, insert } => {
            V::CharacterWidthsSplice(w::A11yWidthsSplice { start: *start, delete: *delete, insert: u16s_to_wire(insert) })
        }
        A11yProperty::ValueSplice { start, delete, insert } => {
            V::ValueSplice(w::A11yTextSplice { start: *start, delete: *delete, insert: insert.clone() })
        }
    };
    w::A11yProperty { property: Some(value) }
}

fn property_from_wire(p: w::A11yProperty) -> Result<A11yProperty, DecodeError> {
    use w::a11y_property::Property as V;
    Ok(match required(p.property, "accessibility property")? {
        V::Role(v) => A11yProperty::Role(v),
        V::Label(v) => A11yProperty::Label(v),
        V::Description(v) => A11yProperty::Description(v),
        V::Value(v) => A11yProperty::Value(v),
        V::Bounds(b) => A11yProperty::Bounds([finite(b.x)?, finite(b.y)?, finite(b.width)?, finite(b.height)?]),
        V::States(v) => A11yProperty::States(v),
        V::Children(c) => A11yProperty::Children(c.ids),
        V::Actions(v) => A11yProperty::Actions(v),
        V::CharacterLengths(v) => A11yProperty::CharacterLengths(v.to_vec()),
        V::WordStarts(v) => A11yProperty::WordStarts(v.to_vec()),
        V::TextSelection(t) => A11yProperty::TextSelection(A11yTextSelection {
            anchor_node: t.anchor_node,
            anchor_character: t.anchor_character,
            focus_node: t.focus_node,
            focus_character: t.focus_character,
        }),
        V::ValueSplice(s) => A11yProperty::ValueSplice { start: s.start, delete: s.delete, insert: s.insert },
        V::CharacterPositions(v) => A11yProperty::CharacterPositions(u16s_from_wire(&v)?),
        V::CharacterWidths(v) => A11yProperty::CharacterWidths(u16s_from_wire(&v)?),
        V::CharacterWidthsSplice(s) => {
            A11yProperty::CharacterWidthsSplice { start: s.start, delete: s.delete, insert: u16s_from_wire(&s.insert)? }
        }
    })
}

fn u16s_to_wire(v: &[u16]) -> bytes::Bytes {
    v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>().into()
}

fn u16s_from_wire(b: &[u8]) -> Result<Vec<u16>, DecodeError> {
    let (pairs, rest) = b.as_chunks::<2>();
    if !rest.is_empty() {
        return Err(DecodeError::Invalid("an odd number of bytes for u16s"));
    }
    Ok(pairs.iter().map(|&c| u16::from_le_bytes(c)).collect())
}

/// A change to a window's accessibility tree; with `reset`, from empty.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct A11yUpdate {
    pub nodes: Vec<A11yNodeChange>,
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
            nodes: self.nodes.iter().map(A11yNodeChange::to_wire).collect(),
            removed: self.removed.clone(),
            root: self.root,
            focus: self.focus,
            reset: self.reset,
        }
    }

    pub(crate) fn from_wire(u: Option<w::A11yUpdate>) -> Result<Self, DecodeError> {
        let u = required(u, "accessibility update")?;
        Ok(A11yUpdate {
            nodes: u.nodes.into_iter().map(A11yNodeChange::from_wire).collect::<Result<_, _>>()?,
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

/// The most planes a GPU buffer has.
pub const MAX_GPU_PLANES: usize = 4;
/// The most layouts offered for one GPU format.
pub const MAX_GPU_LAYOUTS: usize = 64;

/// An image in GPU memory (AP draft 11, VP draft 38): `width` x `height`
/// pixels of `format`, arranged as `layout` says (on Linux, a DRM format
/// modifier), one handle per plane beside the message carrying it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuBuffer {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub layout: u64,
    /// 1 to [`MAX_GPU_PLANES`].
    pub planes: Vec<GpuPlane>,
}

/// Where a GPU buffer's plane starts in its handle's memory, and its pitch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuPlane {
    pub offset: u32,
    pub stride: u32,
}

/// A format read from GPU memory, in these layouts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuFormat {
    pub format: PixelFormat,
    /// At most [`MAX_GPU_LAYOUTS`].
    pub layouts: Vec<u64>,
}

impl GpuBuffer {
    /// 1 to MAX_DIMENSION pixels a side, a known format, 1 to MAX_GPU_PLANES planes.
    pub(crate) fn from_wire(b: w::GpuBuffer) -> Result<Self, DecodeError> {
        if !(1..=crate::MAX_DIMENSION).contains(&b.width) || !(1..=crate::MAX_DIMENSION).contains(&b.height) {
            return Err(DecodeError::Invalid("GPU buffer size"));
        }
        if !(1..=MAX_GPU_PLANES).contains(&b.planes.len()) {
            return Err(DecodeError::Invalid("GPU buffer planes"));
        }
        Ok(GpuBuffer {
            width: b.width,
            height: b.height,
            format: PixelFormat::from_wire(b.format)?,
            layout: b.layout,
            planes: b.planes.into_iter().map(|p| GpuPlane { offset: p.offset, stride: p.stride }).collect(),
        })
    }

    pub(crate) fn to_wire(&self) -> w::GpuBuffer {
        w::GpuBuffer {
            width: self.width,
            height: self.height,
            format: self.format.to_wire(),
            layout: self.layout,
            planes: self.planes.iter().map(|p| w::GpuPlane { offset: p.offset, stride: p.stride }).collect(),
        }
    }
}

impl GpuFormat {
    pub(crate) fn from_wire(f: w::GpuFormat) -> Result<Self, DecodeError> {
        if f.layouts.len() > MAX_GPU_LAYOUTS {
            return Err(DecodeError::Invalid("GPU layouts"));
        }
        Ok(GpuFormat { format: PixelFormat::from_wire(f.format)?, layouts: f.layouts })
    }

    pub(crate) fn to_wire(&self) -> w::GpuFormat {
        w::GpuFormat { format: self.format.to_wire(), layouts: self.layouts.clone() }
    }
}
