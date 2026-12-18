//! The clipboard between the session and the browser's device, as far as a
//! page may take part (docs/design/web-viewer.md, Clipboard):
//!
//! - The session's clipboard, when it has text, HTML or a PNG, is read at
//!   once and written to the device's (now if the page has focus, else when
//!   it next has).
//! - The device's comes with pasting: the paste shortcut is held back for
//!   the browser's `paste` event, whose text is offered to the session
//!   before the shortcut goes on, so the app pastes it. Where the person
//!   already allowed reading the clipboard, it's also read on focus.
//!
//! Text, HTML and PNG images both ways, and files pasted into the page as
//! their contents (draft 47, `files.rs`); browsers have no primary
//! selection.

use pw_proto::common::{InputEvent, Selection};
use wasm_bindgen::prelude::*;

#[wasm_bindgen(module = "/js/clipboard.js")]
extern "C" {
    #[wasm_bindgen(js_name = clipboardWrite)]
    pub(crate) fn clipboard_write(text: Option<String>, html: Option<String>, png: Option<Vec<u8>>) -> js_sys::Promise;
    #[wasm_bindgen(js_name = clipboardReadIfAllowed)]
    pub(crate) fn clipboard_read_if_allowed() -> js_sys::Promise;
}

/// The types the device's text is offered as.
pub const OFFERED: [&str; 2] = ["text/plain;charset=utf-8", "text/plain"];

/// Rich text and images, as the session and browsers both name them.
pub const HTML: &str = "text/html";
pub const PNG: &str = "image/png";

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

/// The session's copy, as the page writes it to the device: its text,
/// HTML and PNG, whichever it had.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Copy {
    pub text: Option<String>,
    pub html: Option<String>,
    pub png: Option<Vec<u8>>,
}

/// The types read from the session's copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Text,
    Html,
    Png,
}

/// What the page knows of the clipboard, shared by the screen and its
/// listeners.
#[derive(Default)]
pub struct Clipboard {
    /// The device's text last offered to the session (or written from it),
    /// so the same text isn't offered again.
    pub device: Option<String>,
    /// The device's HTML pasted with it, if any.
    pub device_html: Option<String>,
    /// Whether the device's paste had an image (its `File` the screen's,
    /// read for the session's `image/png`).
    pub device_png: bool,
    /// The session's reads in flight: their requests and kinds. Bound: one
    /// per kind; a newer copy replaces them.
    reading: Vec<(u32, Kind)>,
    /// What they've brought so far.
    got: Copy,
    pub next_request: u32,
    /// The session's copy not yet written (the page wasn't focused).
    pub unwritten: Option<Copy>,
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
        self.device_html = None;
        self.device_png = false;
        self.device = Some(text);
        true
    }

    /// A paste from the device: its text, HTML, whether it had an image,
    /// and its files' list. The types to offer the session, None if
    /// there's nothing new (text alone that it has already). The file list
    /// first, so it's taken as copied; the paths' type beside it for apps
    /// to ask for (the host answers them).
    pub fn device_paste(
        &mut self,
        text: Option<String>,
        html: Option<String>,
        png: bool,
        files: Option<bytes::Bytes>,
    ) -> Option<Vec<String>> {
        let text = text.filter(|t| !t.is_empty() && t.len() <= MAX_TEXT);
        let html = html.filter(|h| !h.is_empty() && h.len() <= MAX_TEXT);
        if html.is_none() && !png && files.is_none() {
            return self.device_text(text?).then(|| OFFERED.iter().map(|t| t.to_string()).collect());
        }
        let mut types = Vec::new();
        if files.is_some() {
            types.extend([pw_proto::records::FILE_LIST.to_string(), "text/uri-list".to_string()]);
        }
        if html.is_some() {
            types.push(HTML.to_string());
        }
        if png {
            types.push(PNG.to_string());
        }
        if text.is_some() {
            types.extend(OFFERED.iter().map(|t| t.to_string()));
        }
        (self.device, self.device_html, self.device_png, self.files) = (text, html, png, files);
        Some(types)
    }

    /// The session's clipboard changed: the reads to make (request, type)
    /// of the text, HTML and PNG it has.
    pub fn session_offered(&mut self, selection: Selection, types: &[String]) -> Vec<(u32, String)> {
        self.reading.clear();
        self.got = Copy::default();
        if selection != Selection::Clipboard {
            return Vec::new();
        }
        let html = types.iter().find(|t| t.eq_ignore_ascii_case(HTML) || t.to_ascii_lowercase().starts_with("text/html;"));
        let png = types.iter().find(|t| t.eq_ignore_ascii_case(PNG));
        let wanted = [(Kind::Text, text_type(types)), (Kind::Html, html.map(String::as_str)), (Kind::Png, png.map(String::as_str))];
        let mut reads = Vec::new();
        for (kind, mime) in wanted {
            let Some(mime) = mime else { continue };
            self.next_request = self.next_request.wrapping_add(1);
            self.reading.push((self.next_request, kind));
            reads.push((self.next_request, mime.to_string()));
        }
        reads
    }

    /// One of the session's reads answered: once all have, the copy to
    /// write to the device, unless it's only the text the device has.
    pub fn session_data(&mut self, request: u32, data: Option<&[u8]>) -> Option<Copy> {
        let i = self.reading.iter().position(|r| r.0 == request)?;
        let (_, kind) = self.reading.remove(i);
        let data = data.filter(|d| d.len() <= MAX_TEXT);
        match (kind, data) {
            (Kind::Text, Some(d)) => self.got.text = Some(String::from_utf8_lossy(d).into_owned()),
            (Kind::Html, Some(d)) => self.got.html = Some(String::from_utf8_lossy(d).into_owned()),
            (Kind::Png, Some(d)) => self.got.png = Some(d.to_vec()),
            (_, None) => {}
        }
        if !self.reading.is_empty() {
            return None;
        }
        let copy = std::mem::take(&mut self.got);
        let only_text = copy.html.is_none() && copy.png.is_none();
        if copy.text.is_none() && only_text || only_text && copy.text == self.device {
            return None;
        }
        (self.device, self.device_html, self.device_png, self.files) = (copy.text.clone(), None, false, None);
        Some(copy)
    }

    /// The device's data for the session's request: its file list, HTML or
    /// text (its image is read from its `File` by the screen).
    pub fn answer_data(&self, selection: Selection, mime: &str) -> Option<bytes::Bytes> {
        if selection == Selection::Drag {
            let text = OFFERED.iter().any(|t| t.eq_ignore_ascii_case(mime));
            return match &self.dropped {
                (Some(list), _) if mime == pw_proto::records::FILE_LIST => Some(list.clone()),
                (_, Some(t)) if text => Some(bytes::Bytes::copy_from_slice(t.as_bytes())),
                _ => None,
            };
        }
        if selection != Selection::Clipboard {
            return None;
        }
        if mime == pw_proto::records::FILE_LIST {
            return self.files.clone();
        }
        if mime.eq_ignore_ascii_case(HTML) {
            return self.device_html.as_ref().map(|h| bytes::Bytes::copy_from_slice(h.as_bytes()));
        }
        let text_mime = OFFERED.iter().any(|t| t.eq_ignore_ascii_case(mime));
        text_mime.then_some(self.device.as_ref()).flatten().map(|t| bytes::Bytes::copy_from_slice(t.as_bytes()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasted_and_dropped_files_answer_with_their_lists() {
        let list = pw_proto::records::FILE_LIST;
        let mut c = Clipboard::default();
        let types = c.device_paste(None, None, false, Some(bytes::Bytes::from_static(b"list")));
        assert_eq!(types.unwrap(), [list, "text/uri-list"]);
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
    fn the_sessions_text_html_and_png_are_written_together_once_all_have_come() {
        let mut c = Clipboard::default();
        let types: Vec<String> = ["image/png", "text/html", "text/plain;charset=utf-8", "x/other"].map(String::from).into();
        let reads = c.session_offered(Selection::Clipboard, &types);
        let mimes: Vec<&str> = reads.iter().map(|r| r.1.as_str()).collect();
        assert_eq!(mimes, ["text/plain;charset=utf-8", "text/html", "image/png"]);
        assert_eq!(c.session_data(reads[2].0, Some(b"png")), None);
        assert_eq!(c.session_data(99, Some(b"stray")), None);
        assert_eq!(c.session_data(reads[1].0, None), None, "HTML missing: left out");
        let copy = c.session_data(reads[0].0, Some(b"words")).expect("all came");
        assert_eq!(copy, Copy { text: Some("words".into()), html: None, png: Some(b"png".to_vec()) });
        // The same text alone, again: the device has it.
        let reads = c.session_offered(Selection::Clipboard, &types[2..3]);
        assert_eq!(c.session_data(reads[0].0, Some(b"words")), None);
        assert!(c.session_offered(Selection::Primary, &types).is_empty());
    }

    #[test]
    fn a_paste_offers_its_html_image_and_text() {
        let mut c = Clipboard::default();
        let types = c.device_paste(Some("hi".into()), Some("<b>hi</b>".into()), true, None).unwrap();
        assert_eq!(types, ["text/html", "image/png", "text/plain;charset=utf-8", "text/plain"]);
        assert_eq!(c.answer_data(Selection::Clipboard, "text/html").as_deref(), Some(&b"<b>hi</b>"[..]));
        assert!(c.device_png);
        // Its text alone again: the device has it.
        assert_eq!(c.device_paste(Some("hi".into()), None, false, None), None, "the same text as the device's");
        assert!(c.device_text("other".into()));
        assert!(!c.device_png && c.answer_data(Selection::Clipboard, "text/html").is_none());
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
        let text = |c: &mut Clipboard, request, data: &[u8]| c.session_data(request, Some(data)).and_then(|copy| copy.text);
        assert!(c.session_offered(Selection::Primary, &types(&["text/plain"])).is_empty(), "no primary selection here");
        assert!(c.session_offered(Selection::Clipboard, &types(&["x/other"])).is_empty());
        let reads = c.session_offered(Selection::Clipboard, &types(&["text/plain", "text/plain;charset=utf-8"]));
        assert_eq!(reads.len(), 1);
        let (request, mime) = reads[0].clone();
        assert_eq!(mime, "text/plain;charset=utf-8");
        assert_eq!(text(&mut c, request + 1, b"stale"), None, "only the answer awaited");
        assert_eq!(text(&mut c, request, b"from the app").as_deref(), Some("from the app"));
        assert_eq!(text(&mut c, request, b"again"), None, "answered once");
        assert!(!c.device_text("from the app".into()), "the session's own text isn't offered back");
        assert!(c.device_text("from the browser".into()));
        assert!(!c.device_text("from the browser".into()), "nor the same text twice");
        assert!(!c.device_text(String::new()));
        assert_eq!(c.answer_data(Selection::Clipboard, "TEXT/PLAIN").as_deref(), Some(&b"from the browser"[..]));
        assert_eq!(c.answer_data(Selection::Clipboard, "image/png"), None);
        assert_eq!(c.answer_data(Selection::Primary, "text/plain"), None);
        let request = c.session_offered(Selection::Clipboard, &types(&["text/plain"]))[0].0;
        assert_eq!(text(&mut c, request, b"from the browser"), None, "an echo of the device's own text isn't written back");
        let request = c.session_offered(Selection::Clipboard, &types(&["text/plain"]))[0].0;
        assert_eq!(text(&mut c, request, &vec![b'x'; MAX_TEXT + 1]), None, "too much text");
    }
}
