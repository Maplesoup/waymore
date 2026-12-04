//! Checks on the plain-data records (the generated types re-exported in
//! [`crate::common`]): what a decoder refuses so module cores can trust them.

use crate::{
    DecodeError,
    common::{Menu, Positioner, Rect, ScrollArea, TextField},
};

/// Most scalar values of surrounding text each side of the caret.
pub const MAX_SURROUNDING: usize = 1_024;
/// Most items in a menu, all submenus counted.
pub const MAX_MENU_ITEMS: usize = 4_096;
/// Most scroll areas a window declares.
pub const MAX_SCROLL_AREAS: usize = 256;
/// The longest name or identifier (an app id, a MIME type, a stream, viewer
/// or font name), in bytes.
pub const MAX_NAME: usize = 256;
/// The longest window title, in bytes.
pub const MAX_TITLE: usize = 4_096;
/// The most MIME types one clipboard offer lists.
pub const MAX_CLIPBOARD_TYPES: usize = 64;

/// The largest cursor picture, in pixels a side.
pub const MAX_CURSOR_SIDE: u32 = 256;

/// A cursor: a known shape, or a picture 1 to [`MAX_CURSOR_SIDE`] a side
/// whose pixels fill it exactly, with its hotspot inside and a positive
/// finite scale.
pub fn cursor(c: &crate::common::Cursor) -> Result<(), DecodeError> {
    use crate::common::{CursorKind, CursorShape};
    match &c.cursor {
        None => Ok(()),
        Some(CursorKind::Shape(s)) => CursorShape::try_from(*s).map(|_| ()).map_err(|_| DecodeError::Invalid("cursor shape")),
        Some(CursorKind::Image(i)) => {
            let sides = (1..=MAX_CURSOR_SIDE).contains(&i.width) && (1..=MAX_CURSOR_SIDE).contains(&i.height);
            if !sides || i.pixels.len() != i.width as usize * i.height as usize * 4 {
                return Err(DecodeError::Invalid("cursor picture size"));
            }
            if i.hotspot_x >= i.width || i.hotspot_y >= i.height {
                return Err(DecodeError::Invalid("cursor hotspot"));
            }
            if finite(i.scale)? <= 0.0 {
                return Err(DecodeError::Invalid("cursor scale"));
            }
            Ok(())
        }
    }
}

/// A window status: a known state, progress within 0 to 100, a message
/// no longer than [`MAX_NAME`].
pub fn window_status(s: &crate::common::WindowStatus) -> Result<(), DecodeError> {
    crate::common::WorkState::try_from(s.state).map_err(|_| DecodeError::Invalid("work state"))?;
    if s.progress.is_some_and(|p| p > 100) {
        return Err(DecodeError::Invalid("progress past 100"));
    }
    if s.message.len() > MAX_NAME {
        return Err(DecodeError::Invalid("status message"));
    }
    Ok(())
}

/// A name or identifier no longer than [`MAX_NAME`].
pub fn name(s: String, what: &'static str) -> Result<String, DecodeError> {
    if s.len() > MAX_NAME { Err(DecodeError::Invalid(what)) } else { Ok(s) }
}

/// A title no longer than [`MAX_TITLE`].
pub fn title(s: String) -> Result<String, DecodeError> {
    if s.len() > MAX_TITLE { Err(DecodeError::Invalid("window title")) } else { Ok(s) }
}

/// A clipboard offer's types: at most [`MAX_CLIPBOARD_TYPES`], each a name.
pub fn clipboard_types(types: Vec<String>) -> Result<Vec<String>, DecodeError> {
    if types.len() > MAX_CLIPBOARD_TYPES || types.iter().any(|t| t.len() > MAX_NAME) {
        return Err(DecodeError::Invalid("clipboard types"));
    }
    Ok(types)
}

fn finite(v: f64) -> Result<f64, DecodeError> {
    if v.is_finite() { Ok(v) } else { Err(DecodeError::Invalid("non-finite number")) }
}

pub fn rect(r: &Rect) -> Result<(), DecodeError> {
    for v in [r.x, r.y, r.width, r.height] {
        finite(v)?;
    }
    if r.width < 0.0 || r.height < 0.0 {
        return Err(DecodeError::Invalid("negative rectangle"));
    }
    Ok(())
}

/// Item ids unique (0 isn't one) across the menu and its submenus.
pub fn menu(m: &Menu) -> Result<(), DecodeError> {
    let mut ids = std::collections::BTreeSet::new();
    let mut stack = vec![m];
    while let Some(m) = stack.pop() {
        for item in &m.items {
            if item.id == 0 && item.kind() != crate::common::MenuItemKind::Separator || item.id != 0 && !ids.insert(item.id) {
                return Err(DecodeError::Invalid("menu item ids"));
            }
            if ids.len() > MAX_MENU_ITEMS {
                return Err(DecodeError::Invalid("menu too large"));
            }
            stack.extend(item.submenu.as_ref());
        }
    }
    Ok(())
}

pub fn text_field(f: &TextField) -> Result<(), DecodeError> {
    if let Some(c) = &f.caret
        && let Some(r) = &c.rect
    {
        rect(r)?;
        finite(c.font_size)?;
    }
    if f.caret.as_ref().is_some_and(|c| c.font.len() > MAX_NAME) {
        return Err(DecodeError::Invalid("caret font"));
    }
    let (before, after) = (f.before.chars().count(), f.after.chars().count());
    if before > MAX_SURROUNDING || after > MAX_SURROUNDING {
        return Err(DecodeError::Invalid("surrounding text"));
    }
    let anchor = i64::from(f.selection_anchor);
    if anchor < -(before as i64) || anchor > after as i64 {
        return Err(DecodeError::Invalid("selection outside the surrounding text"));
    }
    if f.hints & 1 != 0 && !(f.before.is_empty() && f.after.is_empty()) {
        return Err(DecodeError::Invalid("a sensitive field with surrounding text"));
    }
    Ok(())
}

pub fn positioner(p: &Positioner) -> Result<(), DecodeError> {
    rect(p.anchor.as_ref().ok_or(DecodeError::Missing("positioner anchor"))?)?;
    finite(p.offset_x)?;
    finite(p.offset_y)?;
    if !(finite(p.width)? > 0.0 && finite(p.height)? > 0.0) {
        return Err(DecodeError::Invalid("positioner size"));
    }
    Ok(())
}

pub fn scroll_areas(areas: &[ScrollArea]) -> Result<(), DecodeError> {
    if areas.len() > MAX_SCROLL_AREAS {
        return Err(DecodeError::Invalid("too many scroll areas"));
    }
    for a in areas {
        rect(a.rect.as_ref().ok_or(DecodeError::Missing("scroll area rectangle"))?)?;
        for v in [a.position, a.range, a.page] {
            if finite(v)? < 0.0 {
                return Err(DecodeError::Invalid("scroll position"));
            }
        }
    }
    Ok(())
}

/// Most nesting in a layout's tile tree.
pub const MAX_LAYOUT_DEPTH: usize = 32;

/// Splits with one relative size per child (positive), every node set,
/// workspace ids unique, floating rectangles valid, the tree not too deep.
pub fn layout(r: &crate::vp::LayoutRecord) -> Result<(), DecodeError> {
    use crate::vp::layout_node::Node;
    let mut ids = std::collections::BTreeSet::new();
    for ws in &r.workspaces {
        if !ids.insert(ws.id) {
            return Err(DecodeError::Invalid("workspace ids"));
        }
        for f in &ws.floating {
            rect(f.rect.as_ref().ok_or(DecodeError::Missing("floating rectangle"))?)?;
        }
        let mut stack: Vec<(&crate::vp::LayoutNode, usize)> = ws.tiles.iter().map(|t| (t, 0)).collect();
        while let Some((node, depth)) = stack.pop() {
            if depth > MAX_LAYOUT_DEPTH {
                return Err(DecodeError::Invalid("layout too deep"));
            }
            match node.node.as_ref().ok_or(DecodeError::Missing("layout node"))? {
                Node::Window(_) => {}
                Node::Split(s) => {
                    if s.sizes.len() != s.children.len() || s.sizes.iter().any(|v| !(v.is_finite() && *v > 0.0)) {
                        return Err(DecodeError::Invalid("split sizes"));
                    }
                    stack.extend(s.children.iter().map(|c| (c, depth + 1)));
                }
            }
        }
    }
    Ok(())
}

/// A command present, and a scripted input event a valid one.
pub fn control(c: &crate::vp::ControlRequest) -> Result<(), DecodeError> {
    use crate::vp::control_request::Command;
    match c.command.as_ref().ok_or(DecodeError::Missing("control command"))? {
        Command::Input(i) => crate::common::InputEvent::from_wire(i.event.clone()).map(|_| ()),
        Command::Move(m) if !(m.x.is_finite() && m.y.is_finite()) => Err(DecodeError::Invalid("non-finite number")),
        _ => Ok(()),
    }
}
