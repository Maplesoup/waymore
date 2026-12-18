//! Files dragged from the desktop where it gives only their paths (winit's
//! `HoveredFile` and `DroppedFile`: X11, Windows, macOS), as the session's
//! device drags (draft 33) of `text/uri-list`.
//!
//! winit gives a file at a time and says nothing when a batch ends: hovered
//! files start a drag over their window (the first one; the type is the same
//! for all), dropped files are collected and the drop goes when the loop is
//! about to wait, and the session's read of the drag is answered with the
//! files' `file://` URIs. A drag with no hover first (a platform that sends
//! only drops) starts when the drop goes.

use std::path::{Path, PathBuf};

use pw_proto::vp::WindowId;
use pw_viewer_sdk::UiEvent;

/// Files one drag carries; past it, the rest are left out.
pub const MAX_FILES: usize = 1024;

/// The type a file drag offers.
pub const URI_LIST: &str = "text/uri-list";

/// The copy action: the desktop's files stay where they are.
const COPY: u32 = 1;

/// A file drag from the desktop: Bound: one at a time; its paths, Bound:
/// [`MAX_FILES`].
#[derive(Debug, Default)]
pub struct FileDrag {
    /// The window it's over.
    window: Option<WindowId>,
    /// Where the pointer last was, and in which window (kept between drags).
    pointer: Option<(WindowId, (f64, f64))>,
    /// Told to the session (a DragOver sent).
    begun: bool,
    paths: Vec<PathBuf>,
    /// Dropped (the paths are the dropped ones), and the Drop sent.
    dropped: bool,
    sent: bool,
}

impl FileDrag {
    /// The pointer is at `at` in `window`: where a drag there is.
    pub fn pointer(&mut self, window: WindowId, at: (f64, f64)) {
        self.pointer = Some((window, at));
    }

    /// Where in its window the drag is: the pointer's last place there.
    fn at(&self) -> (f64, f64) {
        self.pointer.filter(|(w, _)| Some(*w) == self.window).map_or((0.0, 0.0), |(_, at)| at)
    }

    fn restart(&mut self, window: WindowId, out: &mut impl FnMut(UiEvent)) {
        if self.window.is_some_and(|w| w != window) && self.begun && !self.sent {
            out(UiEvent::DragLeave { window: self.window.unwrap_or_default() });
        }
        *self = FileDrag { window: Some(window), pointer: self.pointer, ..FileDrag::default() };
    }

    fn begin(&mut self, out: &mut impl FnMut(UiEvent)) {
        let Some(window) = self.window.filter(|_| !self.begun) else { return };
        self.begun = true;
        let (x, y) = self.at();
        // The files' contents (draft 47), and their paths.
        let types = vec![pw_proto::records::FILE_LIST.into(), URI_LIST.into()];
        out(UiEvent::DragOver { window, x, y, types, actions: COPY });
    }

    /// A file is dragged over `window`.
    pub fn hovered(&mut self, window: WindowId, path: &Path, mut out: impl FnMut(UiEvent)) {
        if self.window != Some(window) || self.dropped {
            self.restart(window, &mut out);
        }
        self.begin(&mut out);
        if self.paths.len() < MAX_FILES {
            self.paths.push(path.to_path_buf());
        }
    }

    /// The files left `window` without a drop.
    pub fn cancelled(&mut self, window: WindowId, mut out: impl FnMut(UiEvent)) {
        if self.window == Some(window) && !self.dropped {
            if self.begun {
                out(UiEvent::DragLeave { window });
            }
            *self = FileDrag { pointer: self.pointer, ..FileDrag::default() };
        }
    }

    /// A file is dropped on `window`.
    pub fn dropped(&mut self, window: WindowId, path: &Path, mut out: impl FnMut(UiEvent)) {
        if self.window != Some(window) || self.sent {
            self.restart(window, &mut out);
        }
        if !self.dropped {
            self.dropped = true;
            self.paths.clear();
        }
        if self.paths.len() < MAX_FILES {
            self.paths.push(path.to_path_buf());
        }
    }

    /// The loop is about to wait: a batch of dropped files is complete.
    pub fn flush(&mut self, mut out: impl FnMut(UiEvent)) {
        let Some(window) = self.window.filter(|_| self.dropped && !self.sent) else { return };
        self.begin(&mut out);
        self.sent = true;
        let (x, y) = self.at();
        out(UiEvent::Drop { window, x, y, action: COPY });
    }

    /// The session reads the drag as `mime`: the dropped files' URIs.
    pub fn read(&self, mime: &str) -> Option<Vec<u8>> {
        (self.sent && mime == URI_LIST).then(|| uri_list(&self.paths))
    }

    /// The dropped files, once the drop has gone (for their list, draft 47).
    pub fn dropped_paths(&self) -> Option<&[PathBuf]> {
        self.sent.then_some(self.paths.as_slice())
    }

    /// The drop was taken (or not): the drag is over.
    pub fn finished(&mut self, window: WindowId) {
        if self.window == Some(window) && self.sent {
            *self = FileDrag { pointer: self.pointer, ..FileDrag::default() };
        }
    }
}

/// `paths` as a `text/uri-list` (RFC 2483): `file://` URIs, CRLF-ended,
/// bytes outside RFC 3986's unreserved set (and `/`) percent-encoded.
pub fn uri_list(paths: &[PathBuf]) -> Vec<u8> {
    uri_list_for(paths, cfg!(windows))
}

/// A `text/uri-list` of this device's files as Windows' paths
/// (`file:///C:/dir/a%20b.txt` is `C:\dir\a b.txt`); URIs without a drive
/// left out.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_paths_of(uris: &[u8]) -> Vec<String> {
    pw_files::serve::paths_of("text/uri-list", uris)
        .into_iter()
        .filter_map(|p| {
            let p = p.strip_prefix('/')?;
            let b = p.as_bytes();
            (b.len() > 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'/').then(|| p.replace('/', "\\"))
        })
        .collect()
}

/// As [`uri_list`]; `windows`: paths are Windows' (`C:\dir\a.txt` is
/// `file:///C:/dir/a.txt`, its separators slashes and its drive kept).
fn uri_list_for(paths: &[PathBuf], windows: bool) -> Vec<u8> {
    let mut out = Vec::new();
    for path in paths {
        out.extend_from_slice(b"file://");
        let bytes = path.as_os_str().as_encoded_bytes();
        let drive = windows && bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
        if drive {
            out.push(b'/');
            out.extend_from_slice(&bytes[..2]);
        }
        for &b in &bytes[if drive { 2 } else { 0 }..] {
            let b = if windows && b == b'\\' { b'/' } else { b };
            if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
                out.push(b);
            } else {
                out.extend_from_slice(format!("%{b:02X}").as_bytes());
            }
        }
        out.extend_from_slice(b"\r\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_paths_come_back_from_their_uris() {
        let uris = uri_list_for(&[PathBuf::from(r"C:\Users\me\a b.txt"), PathBuf::from(r"D:\t\é")], true);
        assert_eq!(windows_paths_of(&uris), [r"C:\Users\me\a b.txt", r"D:\t\é"]);
        assert!(windows_paths_of(b"file:///home/me/a.txt\r\nfile:///C:\r\n").is_empty());
    }

    #[test]
    fn windows_paths_are_file_uris_with_their_drive() {
        let paths = [PathBuf::from("C:\\Users\\me\\a b.txt")];
        assert_eq!(uri_list_for(&paths, true), b"file:///C:/Users/me/a%20b.txt\r\n");
    }

    fn run(f: impl FnOnce(&mut FileDrag, &mut Vec<UiEvent>)) -> (FileDrag, Vec<UiEvent>) {
        let (mut drag, mut out) = (FileDrag::default(), Vec::new());
        f(&mut drag, &mut out);
        (drag, out)
    }

    #[test]
    fn hovered_then_dropped_files_are_one_drag_whose_read_is_their_uris() {
        let (drag, out) = run(|d, out| {
            d.pointer(3, (10.0, 20.0));
            d.hovered(3, Path::new("/tmp/a b.txt"), |e| out.push(e));
            d.hovered(3, Path::new("/tmp/c.txt"), |e| out.push(e));
            d.dropped(3, Path::new("/tmp/a b.txt"), |e| out.push(e));
            d.dropped(3, Path::new("/tmp/c.txt"), |e| out.push(e));
            assert_eq!(d.read(URI_LIST), None, "not before the drop goes");
            d.flush(|e| out.push(e));
            d.flush(|e| out.push(e));
        });
        let over = UiEvent::DragOver {
            window: 3,
            x: 10.0,
            y: 20.0,
            types: vec![pw_proto::records::FILE_LIST.into(), URI_LIST.into()],
            actions: 1,
        };
        assert_eq!(out, [over, UiEvent::Drop { window: 3, x: 10.0, y: 20.0, action: 1 }]);
        assert_eq!(drag.read(URI_LIST).as_deref(), Some(b"file:///tmp/a%20b.txt\r\nfile:///tmp/c.txt\r\n".as_slice()));
        assert_eq!(drag.read("text/plain"), None);
    }

    #[test]
    fn a_drop_with_no_hover_starts_its_drag_and_a_cancelled_hover_leaves() {
        let (mut drag, out) = run(|d, out| {
            d.dropped(4, Path::new("/x"), |e| out.push(e));
            d.flush(|e| out.push(e));
        });
        assert!(matches!(out[..], [UiEvent::DragOver { window: 4, .. }, UiEvent::Drop { window: 4, .. }]), "{out:?}");
        drag.finished(4);
        assert_eq!(drag.read(URI_LIST), None, "over");
        let mut out = Vec::new();
        drag.hovered(5, Path::new("/y"), |e| out.push(e));
        drag.cancelled(5, |e| out.push(e));
        drag.cancelled(5, |e| out.push(e));
        assert!(matches!(out[..], [UiEvent::DragOver { window: 5, .. }, UiEvent::DragLeave { window: 5 }]), "{out:?}");
    }

    #[test]
    fn a_hover_moving_to_another_window_leaves_the_first_and_files_are_bounded() {
        let mut drag = FileDrag::default();
        let mut out = Vec::new();
        drag.hovered(1, Path::new("/a"), |e| out.push(e));
        drag.hovered(2, Path::new("/a"), |e| out.push(e));
        assert!(matches!(
            out[..],
            [UiEvent::DragOver { window: 1, .. }, UiEvent::DragLeave { window: 1 }, UiEvent::DragOver { window: 2, .. }]
        ));
        for i in 0..MAX_FILES + 5 {
            drag.dropped(2, Path::new(&format!("/f{i}")), |_| {});
        }
        drag.flush(|_| {});
        let list = drag.read(URI_LIST).unwrap();
        assert_eq!(list.split(|&b| b == b'\n').filter(|l| !l.is_empty()).count(), MAX_FILES, "the rest left out");
    }
}
