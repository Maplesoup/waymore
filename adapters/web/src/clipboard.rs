//! The clipboard between the session and the browser's device, as far as a
//! page may take part (docs/design/web-viewer.md, Clipboard):
//!
//! - The session's clipboard, when it has text, is read at once and written
//!   to the device's (now if the page has focus, else when it next has).
//! - The device's comes with pasting: the paste shortcut is held back for
//!   the browser's `paste` event, whose text is offered to the session
//!   before the shortcut goes on, so the app pastes it. Where the person
//!   already allowed reading the clipboard, it's also read on focus.
//!
//! Text, and files pasted into the page as their contents (draft 47,
//! `files.rs`); browsers have no primary selection.

use pw_proto::common::{InputEvent, Selection};
use wasm_bindgen::prelude::*;

#[wasm_bindgen(module = "/js/clipboard.js")]
extern "C" {
    #[wasm_bindgen(js_name = clipboardWrite)]
    pub(crate) fn clipboard_write(text: &str) -> js_sys::Promise;
    #[wasm_bindgen(js_name = clipboardReadIfAllowed)]
    pub(crate) fn clipboard_read_if_allowed() -> js_sys::Promise;
}

/// The types the device's text is offered as.
pub const OFFERED: [&str; 2] = ["text/plain;charset=utf-8", "text/plain"];

/// The most text taken from or given to the device (the protocol carries
/// more; a page's clipboard is for text a person copies).
pub const MAX_TEXT: usize = 4 << 20;

/// Whether a key press is the device's paste shortcut (Ctrl+V or Cmd+V by
/// the key's US-layout position, as shortcuts are matched; Shift+Insert).
pub fn is_paste(code: &str, ctrl: bool, shift: bool, alt: bool, meta: bool) -> bool {
    let v = pw_viewer_sdk::keys::shortcut_key(code).as_deref() == Some("v");
    (v && (ctrl ^ meta) && !alt && !shift) || (code == "Insert" && shift && !ctrl && !alt && !meta)
}

/// The text type to read from the session's types, if it has one.
pub fn text_type(types: &[String]) -> Option<&str> {
    ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING", "STRING", "TEXT"]
        .into_iter()
        .find_map(|want| types.iter().find(|t| t.eq_ignore_ascii_case(want)).map(String::as_str))
}

/// What the page knows of the clipboard, shared by the screen and its
/// listeners.
#[derive(Default)]
pub struct Clipboard {
    /// The device's text last offered to the session (or written from it),
    /// so the same text isn't offered again.
    pub device: Option<String>,
    /// The session's read in flight: its request.
    pub reading: Option<u32>,
    pub next_request: u32,
    /// The session's text not yet written (the page wasn't focused).
    pub unwritten: Option<String>,
    /// A paste shortcut's input, held for the paste event: its window and
    /// events.
    pub held: Option<(u64, Vec<InputEvent>)>,
    /// The list of the files the device last offered (draft 47).
    pub files: Option<bytes::Bytes>,
    /// What the device's last drop on a window carried: its files' list
    /// and its text, for the session's reads of the drag.
    pub dropped: (Option<bytes::Bytes>, Option<String>),
}

impl Clipboard {
    /// The device's text, if it's new: to offer to the session.
    pub fn device_text(&mut self, text: String) -> bool {
        if text.is_empty() || text.len() > MAX_TEXT || self.device.as_deref() == Some(text.as_str()) {
            return false;
        }
        self.files = None;
        self.device = Some(text);
        true
    }

    /// The session's clipboard changed: the request to read its text with,
    /// if it has text.
    pub fn session_offered(&mut self, selection: Selection, types: &[String]) -> Option<(u32, String)> {
        if selection != Selection::Clipboard {
            return None;
        }
        let mime = text_type(types)?.to_string();
        self.next_request = self.next_request.wrapping_add(1);
        self.reading = Some(self.next_request);
        Some((self.next_request, mime))
    }

    /// The session's text arrived: the text to write to the device, if it's
    /// the answer awaited and not what the device already has.
    pub fn session_text(&mut self, request: u32, data: Option<&[u8]>) -> Option<String> {
        if self.reading != Some(request) {
            return None;
        }
        self.reading = None;
        let data = data.filter(|d| d.len() <= MAX_TEXT)?;
        let text = String::from_utf8_lossy(data).into_owned();
        if self.device.as_deref() == Some(text.as_str()) {
            return None;
        }
        self.device = Some(text.clone());
        Some(text)
    }

    /// The device's pasted files (their list) and text, if any: the types
    /// to offer the session. The list first, so it's taken as copied; the
    /// paths' type beside it for apps to ask for (the host answers them).
    pub fn device_files(&mut self, list: bytes::Bytes, text: Option<String>) -> Vec<String> {
        self.files = Some(list);
        self.device = text.filter(|t| !t.is_empty() && t.len() <= MAX_TEXT);
        let mut types = vec![pw_proto::records::FILE_LIST.to_string(), "text/uri-list".to_string()];
        if self.device.is_some() {
            types.extend(OFFERED.iter().map(|t| t.to_string()));
        }
        types
    }

    /// The device's data for the session's request: its file list, or its text.
    pub fn answer_data(&self, selection: Selection, mime: &str) -> Option<bytes::Bytes> {
        if selection == Selection::Drag {
            let text = OFFERED.iter().any(|t| t.eq_ignore_ascii_case(mime));
            return match &self.dropped {
                (Some(list), _) if mime == pw_proto::records::FILE_LIST => Some(list.clone()),
                (_, Some(t)) if text => Some(bytes::Bytes::copy_from_slice(t.as_bytes())),
                _ => None,
            };
        }
        if selection == Selection::Clipboard && mime == pw_proto::records::FILE_LIST {
            return self.files.clone();
        }
        self.answer(selection, mime).map(|t| bytes::Bytes::copy_from_slice(t.as_bytes()))
    }

    /// The device's text for the session's request, if it has the type.
    pub fn answer(&self, selection: Selection, mime: &str) -> Option<&str> {
        let text_mime = OFFERED.iter().any(|t| t.eq_ignore_ascii_case(mime));
        (selection == Selection::Clipboard && text_mime).then_some(self.device.as_deref()).flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasted_and_dropped_files_answer_with_their_lists() {
        let list = pw_proto::records::FILE_LIST;
        let mut c = Clipboard::default();
        let types = c.device_files(bytes::Bytes::from_static(b"list"), None);
        assert_eq!(types, [list, "text/uri-list"]);
        assert_eq!(c.answer_data(Selection::Clipboard, list).as_deref(), Some(&b"list"[..]));
        assert_eq!(c.answer_data(Selection::Clipboard, "text/plain"), None);
        // Text pasted after: the files are no longer the clipboard's.
        assert!(c.device_text("hi".into()));
        assert_eq!(c.answer_data(Selection::Clipboard, list), None);
        // A drop's, read as the drag's only.
        c.dropped = (Some(bytes::Bytes::from_static(b"dropped")), Some("words".into()));
        assert_eq!(c.answer_data(Selection::Drag, list).as_deref(), Some(&b"dropped"[..]));
        assert_eq!(c.answer_data(Selection::Drag, "text/plain").as_deref(), Some(&b"words"[..]));
        assert_eq!(c.answer_data(Selection::Clipboard, "text/plain").as_deref(), Some(&b"hi"[..]));
    }

    #[test]
    fn the_paste_shortcuts_by_position() {
        assert!(is_paste("KeyV", true, false, false, false));
        assert!(is_paste("KeyV", false, false, false, true), "Cmd+V");
        assert!(is_paste("Insert", false, true, false, false), "Shift+Insert");
        for (code, ctrl, shift, alt, meta) in [
            ("KeyV", false, false, false, false),
            ("KeyV", true, true, false, false),
            ("KeyV", true, false, true, false),
            ("KeyV", true, false, false, true),
            ("KeyC", true, false, false, false),
            ("Insert", true, false, false, false),
        ] {
            assert!(!is_paste(code, ctrl, shift, alt, meta), "{code} {ctrl} {shift} {alt} {meta}");
        }
    }

    #[test]
    fn text_is_read_from_the_session_once_and_offered_from_the_device_once() {
        let mut c = Clipboard::default();
        let types = |t: &[&str]| t.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(c.session_offered(Selection::Primary, &types(&["text/plain"])), None, "no primary selection here");
        assert_eq!(c.session_offered(Selection::Clipboard, &types(&["image/png"])), None);
        let (request, mime) =
            c.session_offered(Selection::Clipboard, &types(&["image/png", "text/plain", "text/plain;charset=utf-8"])).unwrap();
        assert_eq!(mime, "text/plain;charset=utf-8");
        assert_eq!(c.session_text(request + 1, Some(b"stale")), None, "only the answer awaited");
        assert_eq!(c.session_text(request, Some(b"from the app")).as_deref(), Some("from the app"));
        assert_eq!(c.session_text(request, Some(b"again")), None, "answered once");
        assert!(!c.device_text("from the app".into()), "the session's own text isn't offered back");
        assert!(c.device_text("from the browser".into()));
        assert!(!c.device_text("from the browser".into()), "nor the same text twice");
        assert!(!c.device_text(String::new()));
        assert_eq!(c.answer(Selection::Clipboard, "TEXT/PLAIN"), Some("from the browser"));
        assert_eq!(c.answer(Selection::Clipboard, "image/png"), None);
        assert_eq!(c.answer(Selection::Primary, "text/plain"), None);
        let (request, _) = c.session_offered(Selection::Clipboard, &types(&["text/plain"])).unwrap();
        assert_eq!(c.session_text(request, Some(b"from the browser")), None, "an echo of the device's own text isn't written back");
        let (request, _) = c.session_offered(Selection::Clipboard, &types(&["text/plain"])).unwrap();
        assert_eq!(c.session_text(request, Some(&vec![b'x'; MAX_TEXT + 1])), None, "too much text");
    }
}
