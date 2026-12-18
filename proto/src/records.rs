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
/// The most bytes of one `ClipboardPart` (draft 46): a leading part of
/// selection data too big for one message.
pub const CLIPBOARD_PART: usize = 256 << 10;
/// The most bytes of one answer joined from parts (the clipboard broker's
/// most kept of a type); past it the answer is missing.
pub const MAX_CLIPBOARD_JOINED: usize = 16 << 20;
/// The most answers whose parts one receiver joins at once; past it the
/// oldest is dropped, its answer missing.
pub const MAX_CLIPBOARD_JOINING: usize = 64;
/// The type whose data is a [`crate::common::FileList`] (draft 47).
pub const FILE_LIST: &str = "application/vnd.waymore.file-list";
/// The most entries one file list has.
pub const MAX_FILE_ENTRIES: usize = 4_096;
/// The longest path in a file list, in bytes.
pub const MAX_FILE_PATH: usize = 4_096;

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

/// The most actions an app offers (draft 49), and the longest id and
/// label of one.
pub const MAX_ACTIONS: usize = 16;
pub const MAX_ACTION_ID: usize = 64;

/// An app's actions: at most [`MAX_ACTIONS`], each with an id of 1 to
/// [`MAX_ACTION_ID`] bytes and a label of 1 to [`MAX_NAME`], their ids
/// different.
pub fn actions(a: Vec<crate::common::AppAction>) -> Result<Vec<crate::common::AppAction>, DecodeError> {
    if a.len() > MAX_ACTIONS {
        return Err(DecodeError::Invalid("too many actions"));
    }
    for (i, x) in a.iter().enumerate() {
        if !(1..=MAX_ACTION_ID).contains(&x.id.len()) || !(1..=MAX_NAME).contains(&x.label.len()) {
            return Err(DecodeError::Invalid("action id or label"));
        }
        if a[..i].iter().any(|y| y.id == x.id) {
            return Err(DecodeError::Invalid("action ids repeated"));
        }
    }
    Ok(a)
}

/// The most pictures an icon has (draft 45).
pub const MAX_ICON_IMAGES: usize = 4;
/// The largest icon picture, in pixels a side.
pub const MAX_ICON_SIDE: u32 = 256;

/// An icon: up to [`MAX_ICON_IMAGES`] pictures, each 1 to
/// [`MAX_ICON_SIDE`] a side, whose pixels fill it exactly.
pub fn icon(i: &crate::common::Icon) -> Result<(), DecodeError> {
    if i.images.len() > MAX_ICON_IMAGES {
        return Err(DecodeError::Invalid("icon pictures"));
    }
    for p in &i.images {
        let sides = (1..=MAX_ICON_SIDE).contains(&p.width) && (1..=MAX_ICON_SIDE).contains(&p.height);
        if !sides || p.pixels.len() != p.width as usize * p.height as usize * 4 {
            return Err(DecodeError::Invalid("icon picture size"));
        }
    }
    Ok(())
}

/// Drag actions' bits (draft 33): copy, move, ask.
pub const DRAG_ACTIONS: u32 = 7;

/// A set of drag actions (draft 33).
pub fn drag_actions(a: u32) -> Result<u32, DecodeError> {
    if a & !DRAG_ACTIONS != 0 { Err(DecodeError::Invalid("drag actions")) } else { Ok(a) }
}

/// One drag action, or none (draft 33).
pub fn drag_action(a: u32) -> Result<u32, DecodeError> {
    if matches!(a, 0 | 1 | 2 | 4) { Ok(a) } else { Err(DecodeError::Invalid("drag action")) }
}

/// A drag's icon: a picture as a cursor's (draft 33).
pub fn drag_icon(icon: Option<crate::common::CursorImage>) -> Result<Option<crate::common::CursorImage>, DecodeError> {
    let Some(icon) = icon else { return Ok(None) };
    let c = crate::common::Cursor { cursor: Some(crate::common::CursorKind::Image(icon)) };
    cursor(&c)?;
    let Some(crate::common::CursorKind::Image(icon)) = c.cursor else { unreachable!("made above") };
    Ok(Some(icon))
}

/// OSC 7501's limits on a status record (revision 0.4): an id's bytes,
/// segments and depth, an app's bytes, a title's and a message's decoded
/// bytes, and the records a window keeps.
pub const MAX_STATUS_ID: usize = 128;
pub const MAX_STATUS_SEGMENT: usize = 32;
pub const MAX_STATUS_DEPTH: usize = 8;
pub const MAX_STATUS_APP: usize = 32;
pub const MAX_STATUS_TITLE: usize = 192;
pub const MAX_STATUS_MESSAGE: usize = 2048;
pub const MAX_STATUS_RECORDS: usize = 64;

/// OSC 7501's characters for id segments and app names.
fn status_word(s: &str, max: usize) -> bool {
    (1..=max).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.+-".contains(&b))
}

/// A status id: empty (the root), or 1 to [`MAX_STATUS_DEPTH`] segments
/// joined by "/", [`MAX_STATUS_ID`] bytes in all.
pub fn status_id(id: &str) -> bool {
    id.is_empty()
        || (id.len() <= MAX_STATUS_ID
            && id.split('/').count() <= MAX_STATUS_DEPTH
            && id.split('/').all(|s| status_word(s, MAX_STATUS_SEGMENT)))
}

/// Text OSC 7501 allows in a title or message: no control characters.
pub fn status_text(s: &str, max: usize) -> bool {
    s.len() <= max && !s.chars().any(char::is_control)
}

/// A status record as OSC 7501 allows it: a good id; a known state (none
/// clears, and a clear carries nothing else); a kind only when blocked;
/// progress 0 to 100 only when working or blocked; a good app name; title
/// and message within their limits, with no control characters.
pub fn status_record(r: &crate::common::StatusRecord) -> Result<(), DecodeError> {
    use crate::common::{BlockedKind, StatusRecord, WorkState};
    let bad = |what| Err(DecodeError::Invalid(what));
    if !status_id(&r.id) {
        return bad("status id");
    }
    let Ok(state) = WorkState::try_from(r.state) else { return bad("work state") };
    let Ok(kind) = BlockedKind::try_from(r.kind) else { return bad("blocked kind") };
    if state == WorkState::None {
        return if *r == (StatusRecord { id: r.id.clone(), ..Default::default() }) { Ok(()) } else { bad("a clear carries only an id") };
    }
    if kind != BlockedKind::Unspecified && state != WorkState::Blocked {
        return bad("a kind on a record that isn't blocked");
    }
    if r.progress.is_some_and(|p| p > 100 || !matches!(state, WorkState::Working | WorkState::Blocked)) {
        return bad("status progress");
    }
    if !(r.app.is_empty() || status_word(&r.app, MAX_STATUS_APP)) {
        return bad("status app");
    }
    if !status_text(&r.title, MAX_STATUS_TITLE) || !status_text(&r.message, MAX_STATUS_MESSAGE) {
        return bad("status title or message");
    }
    Ok(())
}

/// The most apps a grant's scope names.
pub const MAX_SCOPE_APPS: usize = 16;

/// A grant's scope: at most [`MAX_SCOPE_APPS`] app ids, each a name.
pub fn grant_scope(s: &crate::common::GrantScope) -> Result<(), DecodeError> {
    if s.apps.len() > MAX_SCOPE_APPS || s.apps.iter().any(|a| a.is_empty() || a.len() > MAX_NAME) {
        return Err(DecodeError::Invalid("a grant's apps"));
    }
    Ok(())
}

/// A name or identifier no longer than [`MAX_NAME`].
pub fn name(s: String, what: &'static str) -> Result<String, DecodeError> {
    if s.len() > MAX_NAME { Err(DecodeError::Invalid(what)) } else { Ok(s) }
}

/// The most settings a theme carries (draft 27), and a text value's length.
pub const MAX_SETTINGS: usize = 128;
pub const MAX_SETTING_TEXT: usize = 1_024;
/// The terminal colours a theme has at most.
pub const MAX_TERMINAL_COLOURS: usize = 16;

/// A setting's namespace or key: ASCII letters, digits and "._-", 1 to
/// [`MAX_NAME`] bytes.
fn setting_name(s: &str) -> bool {
    (1..=MAX_NAME).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// A theme as the schema allows it: a known colour scheme; finite,
/// non-negative text scale and font sizes; fonts' names within [`MAX_NAME`];
/// at most [`MAX_TERMINAL_COLOURS`]; at most [`MAX_SETTINGS`] settings,
/// each with a good namespace and key and a value (text within
/// [`MAX_SETTING_TEXT`], numbers finite).
pub fn theme(t: crate::common::Theme) -> Result<crate::common::Theme, DecodeError> {
    check_theme(&t)?;
    Ok(t)
}

/// [`theme`]'s checks, on a borrowed theme.
pub fn check_theme(t: &crate::common::Theme) -> Result<(), DecodeError> {
    use crate::common::{ColorScheme, SettingValue};
    ColorScheme::try_from(t.color_scheme).map_err(|_| DecodeError::Invalid("colour scheme"))?;
    if finite(t.text_scale)? < 0.0 {
        return Err(DecodeError::Invalid("text scale"));
    }
    for f in [&t.interface_font, &t.document_font, &t.monospace_font].into_iter().flatten() {
        if f.family.len() > MAX_NAME || finite(f.size)? < 0.0 {
            return Err(DecodeError::Invalid("a theme's font"));
        }
    }
    if t.colors.as_ref().is_some_and(|c| c.terminal.len() > MAX_TERMINAL_COLOURS) {
        return Err(DecodeError::Invalid("terminal colours"));
    }
    if t.settings.len() > MAX_SETTINGS {
        return Err(DecodeError::Invalid("too many settings"));
    }
    for s in &t.settings {
        if !setting_name(&s.namespace) || !setting_name(&s.key) {
            return Err(DecodeError::Invalid("a setting's namespace or key"));
        }
        match &s.value {
            None => return Err(DecodeError::Missing("a setting's value")),
            Some(SettingValue::Text(v)) if v.len() > MAX_SETTING_TEXT => return Err(DecodeError::Invalid("a setting's text")),
            Some(SettingValue::Number(v)) => {
                finite(*v)?;
            }
            Some(_) => {}
        }
    }
    Ok(())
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

/// A file list's bytes, decoded and checked: at most [`MAX_FILE_ENTRIES`]
/// entries, each a [`file_path`]; a path at most once; an entry in a folder
/// after the folder's own.
pub fn file_list(bytes: &[u8]) -> Result<crate::common::FileList, DecodeError> {
    use prost::Message as _;
    let list = crate::common::FileList::decode(bytes)?;
    if list.entries.len() > MAX_FILE_ENTRIES || list.entries.iter().any(|e| !file_path(&e.path)) {
        return Err(DecodeError::Invalid("file list"));
    }
    let mut paths: Vec<&str> = list.entries.iter().map(|e| e.path.as_str()).collect();
    paths.sort_unstable();
    if paths.windows(2).any(|p| p[0] == p[1]) {
        return Err(DecodeError::Invalid("file list repeats a path"));
    }
    // Each entry in a folder comes after that folder's own entry.
    let mut folders: Vec<&str> = Vec::new();
    for e in &list.entries {
        if e.path.rsplit_once('/').is_some_and(|(parent, _)| !folders.contains(&parent)) {
            return Err(DecodeError::Invalid("file list: an entry before its folder"));
        }
        if e.folder {
            folders.push(&e.path);
        }
    }
    Ok(list)
}

/// A file list as its type's bytes (unchecked: [`file_list`] checks).
pub fn encode_file_list(list: &crate::common::FileList) -> bytes::Bytes {
    use prost::Message as _;
    bytes::Bytes::from(list.encode_to_vec())
}

/// Whether `path` may name a file in a file list: relative, `/`-separated,
/// at most [`MAX_FILE_PATH`] bytes, each component a name (not empty, `.`
/// or `..`, without NUL), so it stays inside whatever folder it's put in.
/// Names a platform can't hold (`:` on Windows) are its receiver's to map.
pub fn file_path(path: &str) -> bool {
    path.len() <= MAX_FILE_PATH && !path.is_empty() && path.split('/').all(|c| !c.is_empty() && c != "." && c != ".." && !c.contains('\0'))
}

/// A `ClipboardPart`'s data: at most [`CLIPBOARD_PART`] bytes.
pub fn clipboard_part(data: bytes::Bytes) -> Result<bytes::Bytes, DecodeError> {
    if data.len() > CLIPBOARD_PART { Err(DecodeError::Invalid("clipboard part")) } else { Ok(data) }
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
    for side in [r.screen_width, r.screen_height] {
        if !(side.is_finite() && (0.0..=f64::from(crate::MAX_DIMENSION)).contains(&side)) {
            return Err(DecodeError::Invalid("the layout's screen"));
        }
    }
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
        Command::SetTheme(t) => check_theme(t),
        _ => Ok(()),
    }
}

/// A control reply as a decoder takes it: a theme in it as [`theme`] allows.
pub fn control_reply(r: &crate::vp::ControlReply) -> Result<(), DecodeError> {
    match &r.result {
        Some(crate::vp::control_reply::Result::Theme(t)) => check_theme(t),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod file_tests {
    use proptest::prelude::*;
    use prost::Message as _;

    use super::*;
    use crate::common::{FileEntry, FileList};

    #[test]
    fn file_paths_stay_inside_their_folder() {
        for good in ["a.txt", "dir/a b.txt", "dir/sub/x", "C:", "back\\slash", ".hidden", "..dots", "é/日本"] {
            assert!(file_path(good), "{good:?}");
        }
        for bad in ["", "/etc/passwd", "a/", "a//b", ".", "..", "a/../b", "./a", "a/.", "nul\0x", &"x".repeat(MAX_FILE_PATH + 1)] {
            assert!(!file_path(bad), "{bad:?}");
        }
    }

    #[test]
    fn file_lists_are_checked_as_decoded() {
        let entry = |path: &str| FileEntry { path: path.into(), size: 1, folder: false };
        let encode = |entries: Vec<FileEntry>| FileList { transfer: 3, entries }.encode_to_vec();
        let folder = FileEntry { path: "d".into(), size: 0, folder: true };
        assert_eq!(file_list(&encode(vec![folder, entry("d/a")])).unwrap().entries.len(), 2);
        assert!(file_list(&encode(vec![entry("../a")])).is_err(), "out of its folder");
        assert!(file_list(&encode(vec![entry("a"), entry("a")])).is_err(), "a path twice");
        assert!(file_list(&encode(vec![entry("d/a")])).is_err(), "its folder missing");
        assert!(file_list(&encode(vec![entry("d"), entry("d/a")])).is_err(), "its folder a file");
        assert!(file_list(&encode(vec![entry("a"); MAX_FILE_ENTRIES + 1])).is_err(), "too many");
        assert!(file_list(b"\xff\xff").is_err(), "not a list");
    }

    proptest! {
        /// However it's spelled, a path that passes never leaves its folder:
        /// no component climbs, and none is absolute.
        #[test]
        fn a_passing_path_never_climbs(parts in proptest::collection::vec("[a-z./\\\\:]{0,4}", 1..5)) {
            let path = parts.join("/");
            if file_path(&path) {
                prop_assert!(!path.starts_with('/'));
                prop_assert!(path.split('/').all(|c| c != ".." && c != "." && !c.is_empty()));
            }
        }
    }
}
