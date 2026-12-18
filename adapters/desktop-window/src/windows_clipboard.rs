//! The session's clipboard on Windows, both ways, for the winit backend
//! (decision 27: the driving viewer's device is a party to the session's
//! broker): text, rich text and images (Windows has no primary selection,
//! and drags aren't carried yet). The X11 backend's counterpart is
//! `x11_clipboard.rs`.
//!
//! | session | Windows |
//! |---|---|
//! | `text/plain;charset=utf-8` | `CF_UNICODETEXT` |
//! | `text/html` | "HTML Format" (its fragment; clipboard-win writes the header) |
//! | `image/png` | "PNG" (browsers', Snipping Tool's) as is, else the bitmap (`clip_image.rs`) |
//!
//! - **Desktop to session.** A listener (`AddClipboardFormatListener`, on
//!   a thread of its own) hears every change, and offers the host the types
//!   it has; the host's reads are answered from the clipboard as it is then.
//! - **Session to desktop.** When the session's clipboard changes, each type
//!   above that it has is read from the host at once, and when all have come
//!   they go on Windows' clipboard together (Windows' delayed rendering would
//!   answer a paste on the thread of a window of ours, blocking it on the
//!   network). An image goes as PNG and as a bitmap, for programs that take
//!   only bitmaps (Paint, Office). The change this makes is known by the
//!   clipboard's sequence number and not offered back.
//! - **The session's files** (draft 48) are the exception: pulled only when
//!   pasted, so `CF_HDROP` goes by delayed rendering, answered by an owner
//!   window on a thread of its own (`windows_render.rs`).

use std::{
    cell::RefCell,
    num::NonZeroU32,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};

use clipboard_win::{formats, options::NoClear, raw};
use pw_proto::common::Selection;
use pw_viewer_sdk::UiEvent;
use tokio::sync::mpsc::UnboundedSender;

use crate::clip_image;

const TEXT: &str = "text/plain;charset=utf-8";
const HTML: &str = "text/html";
const PNG: &str = "image/png";
const URI_LIST: &str = "text/uri-list";
use pw_proto::records::FILE_LIST;

/// How long after a change of Windows' clipboard more are taken as its.
const COALESCE: std::time::Duration = std::time::Duration::from_millis(30);

/// Tries to open the clipboard, which another program may hold for a moment.
const OPEN_ATTEMPTS: usize = 10;

/// The largest of any type taken from Windows' clipboard for the session
/// (the host's own limit on a selection's data is larger).
const MAX_DATA: usize = 16 << 20;

/// The types carried, as Windows has them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Text,
    Html,
    Png,
    /// Files copied in Explorer (`CF_HDROP`): their contents (draft 47) and
    /// their paths.
    Files,
}

/// Windows' registered formats for HTML and PNG.
#[derive(Clone, Copy)]
struct Formats {
    html: Option<NonZeroU32>,
    png: Option<NonZeroU32>,
}

impl Formats {
    fn register() -> Self {
        Formats { html: formats::Html::new().and_then(|h| NonZeroU32::new(h.code())), png: raw::register_format("PNG") }
    }

    fn has(&self, kind: Kind) -> bool {
        match kind {
            Kind::Text => raw::is_format_avail(formats::CF_UNICODETEXT),
            Kind::Html => self.html.is_some_and(|f| raw::is_format_avail(f.get())),
            Kind::Png => self.png.is_some_and(|f| raw::is_format_avail(f.get())) || raw::is_format_avail(formats::CF_BITMAP),
            Kind::Files => raw::is_format_avail(formats::CF_HDROP),
        }
    }

    /// The session's types Windows' clipboard has now.
    fn offer(&self) -> Vec<String> {
        let mut types: Vec<String> = [(Kind::Text, TEXT), (Kind::Html, HTML), (Kind::Png, PNG)]
            .into_iter()
            .filter(|(k, _)| self.has(*k))
            .map(|(_, m)| m.to_string())
            .collect();
        // The list first, so it's taken as copied (the host reads a copy's
        // first types at once).
        if self.has(Kind::Files) {
            types.splice(0..0, [FILE_LIST.to_string(), URI_LIST.to_string()]);
        }
        types
    }
}

/// The session's types being read from the host for Windows' clipboard.
#[derive(Default)]
struct Reading {
    /// Bound: one per kind (three); a newer offer replaces them all.
    waiting: Vec<(u32, Kind)>,
    /// Bound: one per kind.
    got: Vec<(Kind, Vec<u8>)>,
    /// The session offers files (rendered when pasted).
    files: bool,
}

pub(crate) struct Clipboard {
    ui: UnboundedSender<UiEvent>,
    formats: Formats,
    /// The clipboard's sequence number after this viewer last set it.
    ours: Arc<AtomicU32>,
    reading: RefCell<Reading>,
    last_request: std::cell::Cell<u32>,
    offered: crate::offered::OfferedFiles,
    /// The owner of the session's files on Windows' clipboard; None if its
    /// window couldn't be made.
    owner: Option<crate::windows_render::Owner>,
}

impl Clipboard {
    /// Starts listening to Windows' clipboard; None if it can't be.
    pub(crate) fn start(ui: UnboundedSender<UiEvent>, offered: crate::offered::OfferedFiles) -> Option<Clipboard> {
        let formats = Formats::register();
        let ours = Arc::new(AtomicU32::new(0));
        let (listening, mine) = (ui.clone(), ours.clone());
        let (started, ready) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || {
                let mut monitor = match clipboard_win::Monitor::new() {
                    Ok(m) => {
                        let _ = started.send(true);
                        m
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "no clipboard listener: the session's clipboard stays its own");
                        let _ = started.send(false);
                        return;
                    }
                };
                while let Ok(true) = monitor.recv() {
                    // A program's copy may change it more than once (a
                    // format at a time): one offer for the lot.
                    std::thread::sleep(COALESCE);
                    while let Ok(true) = monitor.try_recv() {}
                    let now = raw::seq_num().map_or(0, |n| n.get());
                    if now == mine.load(Ordering::Relaxed) {
                        continue; // our own
                    }
                    let types = formats.offer();
                    if types.is_empty() {
                        continue;
                    }
                    tracing::debug!(?types, "Windows' clipboard changed: offered to the session");
                    if listening.send(UiEvent::ClipboardOffer { selection: Selection::Clipboard, types }).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        ready.recv().ok().filter(|&ok| ok)?;
        let owner = crate::windows_render::Owner::start(ui.clone(), ours.clone());
        Some(Clipboard { ui, formats, ours, reading: RefCell::default(), last_request: Default::default(), offered, owner })
    }

    /// The session's clipboard changed: what Windows can take of it is
    /// read from the host.
    pub(crate) fn offered(&self, selection: Selection, types: Vec<String>) {
        if selection != Selection::Clipboard {
            return;
        }
        let text = types.iter().find(|t| *t == TEXT).or_else(|| types.iter().find(|t| t.starts_with("text/plain")));
        let html = types.iter().find(|t| *t == HTML || t.starts_with("text/html;"));
        let png = types.iter().find(|t| *t == PNG);
        let mut reading = self.reading.borrow_mut();
        // The session's file list itself is the SDK's (the presenter
        // doesn't pass it on): its paths, read through the SDK, pull them.
        *reading = Reading { files: self.owner.is_some() && types.iter().any(|t| t == URI_LIST), ..Reading::default() };
        for (kind, mime) in [(Kind::Text, text), (Kind::Html, html), (Kind::Png, png)] {
            let Some(mime) = mime else { continue };
            let request = self.last_request.get().wrapping_add(1);
            self.last_request.set(request);
            reading.waiting.push((request, kind));
            let _ = self.ui.send(UiEvent::ClipboardRead { request, selection, mime: mime.clone() });
        }
        if reading.waiting.is_empty() && reading.files {
            drop(reading);
            self.put(Vec::new(), true);
        }
    }

    /// The host's answer to a read; when the last of an offer's has come,
    /// they go on Windows' clipboard together.
    pub(crate) fn contents(&self, request: u32, data: Option<Vec<u8>>) {
        let data = match &self.owner {
            Some(o) => match o.answered(request, data) {
                Some(data) => data,
                None => return,
            },
            None => data,
        };
        let mut reading = self.reading.borrow_mut();
        let Some(i) = reading.waiting.iter().position(|w| w.0 == request) else { return };
        let (_, kind) = reading.waiting.remove(i);
        if let Some(data) = data {
            reading.got.push((kind, data));
        }
        if !reading.waiting.is_empty() {
            return;
        }
        let got = std::mem::take(&mut reading.got);
        let files = reading.files;
        drop(reading);
        if !got.is_empty() || files {
            self.put(got, files);
        }
    }

    /// Puts `got` on Windows' clipboard, with the session's files to be
    /// rendered when pasted if `files`.
    fn put(&self, got: Vec<(Kind, Vec<u8>)>, files: bool) {
        // Converted before the clipboard is opened, so it's held briefly.
        let bitmap = got.iter().find(|g| g.0 == Kind::Png).and_then(|g| clip_image::png_to_bmp(&g.1));
        // Opened for the owner window when there are files: emptying it
        // then makes that window the owner Windows asks to render them.
        let owner = self.owner.as_ref().filter(|_| files);
        let open = match owner {
            Some(o) => clipboard_win::Clipboard::new_attempts_for(o.hwnd(), OPEN_ATTEMPTS),
            None => clipboard_win::Clipboard::new_attempts(OPEN_ATTEMPTS),
        };
        let set = open.and_then(|_open| {
            raw::empty()?;
            if let Some(o) = owner {
                o.offer_files();
            }
            for (kind, data) in &got {
                match kind {
                    Kind::Text => {
                        if let Ok(text) = std::str::from_utf8(data) {
                            raw::set_string_with(text, NoClear)?;
                        }
                    }
                    Kind::Html => {
                        if let (Some(f), Ok(html)) = (self.formats.html, std::str::from_utf8(data)) {
                            raw::set_html_with(f.get(), html, NoClear)?;
                        }
                    }
                    Kind::Png => {
                        if let Some(f) = self.formats.png {
                            raw::set_without_clear(f.get(), data)?;
                        }
                        if let Some(bitmap) = &bitmap {
                            raw::set_bitmap_with(bitmap, NoClear)?;
                        }
                    }
                    // Never read at once: rendered when pasted (above).
                    Kind::Files => {}
                }
            }
            Ok(())
        });
        match set {
            Ok(()) => self.ours.store(raw::seq_num().map_or(0, |n| n.get()), Ordering::Relaxed),
            Err(e) => tracing::warn!(error = %e, "the session's clipboard couldn't be put on Windows'"),
        }
    }

    /// The host reads what this device offered: Windows' clipboard now.
    pub(crate) fn request(&self, request: u32, selection: Selection, mime: String) {
        let data = (selection == Selection::Clipboard).then(|| self.read(&mime)).flatten().filter(|d| d.len() <= MAX_DATA);
        let _ = self.ui.send(UiEvent::ClipboardData { request, data: data.map(bytes::Bytes::from) });
    }

    fn read(&self, mime: &str) -> Option<Vec<u8>> {
        if mime.starts_with("text/plain") {
            return clipboard_win::get_clipboard_string().ok().map(String::into_bytes);
        }
        let _open = clipboard_win::Clipboard::new_attempts(OPEN_ATTEMPTS).ok()?;
        let mut out = Vec::new();
        match mime {
            FILE_LIST | URI_LIST => {
                let mut names: Vec<String> = Vec::new();
                clipboard_win::Getter::read_clipboard(&formats::FileList, &mut names).ok()?;
                let paths: Vec<std::path::PathBuf> = names.into_iter().map(Into::into).collect();
                let paths = &paths[..paths.len().min(crate::files::MAX_FILES)];
                return match mime {
                    FILE_LIST => self.offered.offer(paths).map(|b| b.to_vec()),
                    _ => Some(crate::files::uri_list(paths)),
                };
            }
            HTML => {
                raw::get_html(self.formats.html?.get(), &mut out).ok()?;
            }
            PNG => match self.formats.png.filter(|f| raw::is_format_avail(f.get())) {
                Some(f) => {
                    raw::get_vec(f.get(), &mut out).ok()?;
                }
                None => {
                    let mut bmp = Vec::new();
                    raw::get_bitmap(&mut bmp).ok()?;
                    out = clip_image::bmp_to_png(&bmp)?;
                }
            },
            _ => return None,
        }
        Some(out)
    }
}
