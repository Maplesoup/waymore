//! The session's clipboard on Windows, both ways, for the winit backend
//! (decision 27: the driving viewer's device is a party to the session's
//! broker), as text (Windows has no primary selection, and drags aren't
//! carried yet). The X11 backend's counterpart is `x11_clipboard.rs`.
//!
//! - **Desktop to session.** A listener (`AddClipboardFormatListener`, on
//!   a thread of its own) hears every change: one with text is offered to
//!   the host as `text/plain;charset=utf-8`, and the host's reads of it are
//!   answered from the clipboard as it is then.
//! - **Session to desktop.** When the session's clipboard changes to one
//!   with text, its text is read from the host at once and put on Windows'
//!   clipboard (Windows' delayed rendering would answer a paste on the
//!   thread of a window of ours, blocking it on the network). The change
//!   this makes is known by the clipboard's sequence number and not
//!   offered back.

use std::{
    cell::Cell,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};

use pw_proto::common::Selection;
use pw_viewer_sdk::UiEvent;
use tokio::sync::mpsc::UnboundedSender;

const TEXT: &str = "text/plain;charset=utf-8";

/// How long after a change of Windows' clipboard more are taken as its.
const COALESCE: std::time::Duration = std::time::Duration::from_millis(30);

/// Tries to open the clipboard, which another program may hold for a moment.
const OPEN_ATTEMPTS: usize = 10;

/// The largest text taken from Windows' clipboard for the session (the
/// host's own limit on a selection's data is larger).
const MAX_TEXT: usize = 16 << 20;

pub(crate) struct Clipboard {
    ui: UnboundedSender<UiEvent>,
    /// The clipboard's sequence number after this viewer last set it.
    ours: Arc<AtomicU32>,
    /// The host's read of the session's text, waiting (its request).
    reading: Cell<Option<u32>>,
    last_request: Cell<u32>,
}

impl Clipboard {
    /// Starts listening to Windows' clipboard; None if it can't be.
    pub(crate) fn start(ui: UnboundedSender<UiEvent>) -> Option<Clipboard> {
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
                    let now = clipboard_win::raw::seq_num().map_or(0, |n| n.get());
                    if now == mine.load(Ordering::Relaxed) {
                        continue; // our own
                    }
                    if !clipboard_win::raw::is_format_avail(clipboard_win::formats::CF_UNICODETEXT) {
                        continue;
                    }
                    tracing::debug!("Windows' clipboard has new text: offered to the session");
                    let offer = UiEvent::ClipboardOffer { selection: Selection::Clipboard, types: vec![TEXT.to_string()] };
                    if listening.send(offer).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        ready.recv().ok().filter(|&ok| ok)?;
        Some(Clipboard { ui, ours, reading: Cell::new(None), last_request: Cell::new(0) })
    }

    /// The session's clipboard changed: its text, if it has any, is read
    /// from the host for Windows'.
    pub(crate) fn offered(&self, selection: Selection, types: Vec<String>) {
        if selection != Selection::Clipboard {
            return;
        }
        let text = types.iter().find(|t| *t == TEXT).or_else(|| types.iter().find(|t| t.starts_with("text/plain")));
        let Some(mime) = text.cloned() else { return };
        let request = self.last_request.get().wrapping_add(1);
        self.last_request.set(request);
        self.reading.set(Some(request));
        let _ = self.ui.send(UiEvent::ClipboardRead { request, selection, mime });
    }

    /// The host's answer to a read: put on Windows' clipboard, unless a
    /// newer read has been asked since.
    pub(crate) fn contents(&self, request: u32, data: Option<Vec<u8>>) {
        if self.reading.get() != Some(request) {
            return;
        }
        self.reading.set(None);
        let Some(text) = data.and_then(|d| String::from_utf8(d).ok()) else { return };
        let set = clipboard_win::Clipboard::new_attempts(OPEN_ATTEMPTS).and_then(|_open| clipboard_win::raw::set_string(&text));
        match set {
            Ok(()) => self.ours.store(clipboard_win::raw::seq_num().map_or(0, |n| n.get()), Ordering::Relaxed),
            Err(e) => tracing::warn!(error = %e, "the session's text couldn't be put on Windows' clipboard"),
        }
    }

    /// The host reads what this device offered: Windows' clipboard's text now.
    pub(crate) fn request(&self, request: u32, selection: Selection, mime: String) {
        let text = (selection == Selection::Clipboard && mime.starts_with("text/plain"))
            .then(|| clipboard_win::get_clipboard_string().ok())
            .flatten()
            .filter(|t| t.len() <= MAX_TEXT);
        let _ = self.ui.send(UiEvent::ClipboardData { request, data: text.map(bytes::Bytes::from) });
    }
}
