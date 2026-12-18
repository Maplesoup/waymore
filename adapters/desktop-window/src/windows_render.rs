//! Files the session copied, on Windows' clipboard (draft 48): `CF_HDROP`
//! put there by delayed rendering, so nothing is pulled until a program
//! pastes. Windows then asks the clipboard's owner, a message-only window
//! of ours on a thread of its own, which reads the session's
//! `text/uri-list` through the viewer SDK (`Viewer::paste`: the files
//! pulled into this device's transfers folder first, the paths there in
//! the answer) and renders the paths it's given. Only that thread and the
//! pasting program wait, never winit's: the reason the clipboard's other
//! types are put at once (`windows_clipboard.rs`).
#![allow(unsafe_code)]

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use clipboard_win::{formats, options::NoClear, raw};
use pw_proto::common::Selection;
use pw_viewer_sdk::UiEvent;
use tokio::sync::mpsc::UnboundedSender;
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::{DataExchange::SetClipboardData, LibraryLoader::GetModuleHandleW},
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, HWND_MESSAGE, MSG, RegisterClassW, WINDOW_EX_STYLE,
            WINDOW_STYLE, WM_RENDERFORMAT, WNDCLASSW,
        },
    },
    core::w,
};

const URI_LIST: &str = "text/uri-list";

/// Requests of renders (the session's answers routed here by number):
/// below the drags' ([`crate::windows_drag::FIRST_REQUEST`]), above the
/// clipboard's own, which count up from 1.
pub(crate) const FIRST_REQUEST: u32 = 1 << 29;

/// How long a paste waits for its files to arrive; the pasting program is
/// held meanwhile, as it would be by a slow disk. At the limit the paste
/// gets nothing and the pull goes on into the transfers folder.
const RENDER_WAIT: Duration = Duration::from_secs(300);

/// What the owner's thread needs while rendering.
struct Rendering {
    ui: UnboundedSender<UiEvent>,
    answers: mpsc::Receiver<(u32, Option<Vec<u8>>)>,
    next: u32,
    /// The clipboard's sequence number after this viewer last set it, kept
    /// current so a render isn't taken for a copy on Windows.
    ours: Arc<AtomicU32>,
}

/// One per process: the window procedure finds it here.
static RENDERING: Mutex<Option<Rendering>> = Mutex::new(None);

/// The owner window: the clipboard is opened for it when the session's
/// files are put there.
pub(crate) struct Owner {
    hwnd: isize,
    answers: mpsc::Sender<(u32, Option<Vec<u8>>)>,
}

impl Owner {
    /// Starts the owner's thread; None if its window can't be made.
    pub(crate) fn start(ui: UnboundedSender<UiEvent>, ours: Arc<AtomicU32>) -> Option<Owner> {
        let (tx, answers) = mpsc::channel();
        let (made, window) = mpsc::channel();
        std::thread::Builder::new()
            .name("clipboard-owner".into())
            .spawn(move || {
                let Some(hwnd) = window_of_its_own() else {
                    let _ = made.send(None);
                    return;
                };
                *RENDERING.lock().unwrap_or_else(|e| e.into_inner()) = Some(Rendering { ui, answers, next: FIRST_REQUEST, ours });
                let _ = made.send(Some(hwnd.0 as isize));
                let mut msg = MSG::default();
                // SAFETY: `msg` is ours to fill; the loop ends at WM_QUIT (0) or an error (-1).
                while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
                    // SAFETY: a message this thread's queue gave.
                    unsafe { DispatchMessageW(&msg) };
                }
            })
            .ok()?;
        let hwnd = window.recv().ok().flatten();
        if hwnd.is_none() {
            tracing::warn!("no clipboard owner: the session's files aren't put on Windows' clipboard");
        }
        Some(Owner { hwnd: hwnd?, answers: tx })
    }

    /// The window to open the clipboard for, so Windows asks it to render.
    pub(crate) fn hwnd(&self) -> clipboard_win::types::HWND {
        self.hwnd as clipboard_win::types::HWND
    }

    /// Puts `CF_HDROP` to be rendered when pasted; the clipboard is open
    /// for [`Owner::hwnd`] and emptied.
    pub(crate) fn offer_files(&self) {
        // SAFETY: no memory passed (None: delayed rendering); the caller has
        // the clipboard open for this window.
        let _ = unsafe { SetClipboardData(formats::CF_HDROP, None) };
    }

    /// Takes the session's answer to a render's read; any other answer is
    /// given back.
    pub(crate) fn answered(&self, request: u32, data: Option<Vec<u8>>) -> Option<Option<Vec<u8>>> {
        if !(FIRST_REQUEST..crate::windows_drag::FIRST_REQUEST).contains(&request) {
            return Some(data);
        }
        let _ = self.answers.send((request, data));
        None
    }
}

fn window_of_its_own() -> Option<HWND> {
    // SAFETY: the module this code is in.
    let instance = unsafe { GetModuleHandleW(None) }.ok()?;
    let class = WNDCLASSW {
        lpfnWndProc: Some(procedure),
        hInstance: instance.into(),
        lpszClassName: w!("WaymoreClipboardOwner"),
        ..Default::default()
    };
    // SAFETY: a class whose name and procedure are static.
    if unsafe { RegisterClassW(&class) } == 0 {
        return None;
    }
    // SAFETY: a message-only window of the class just registered.
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("WaymoreClipboardOwner"),
            w!(""),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance.into()),
            None,
        )
    }
    .ok()
}

extern "system" fn procedure(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_RENDERFORMAT && wparam.0 as u32 == formats::CF_HDROP {
        render();
        return LRESULT(0);
    }
    // Everything else (WM_RENDERALLFORMATS among it: as this viewer goes,
    // the files it never pulled go from the clipboard) as Windows does it.
    // SAFETY: the arguments this procedure was given.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Reads the session's paths through the SDK, which pulls the files first,
/// and gives them to the program pasting.
fn render() {
    let mut guard = RENDERING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(r) = guard.as_mut() else { return };
    let request = r.next;
    r.next = if r.next + 1 >= crate::windows_drag::FIRST_REQUEST { FIRST_REQUEST } else { r.next + 1 };
    // Answers to renders given up on.
    while r.answers.try_recv().is_ok() {}
    if r.ui.send(UiEvent::ClipboardRead { request, selection: Selection::Clipboard, mime: URI_LIST.into() }).is_err() {
        return;
    }
    let started = Instant::now();
    let data = loop {
        let Some(left) = RENDER_WAIT.checked_sub(started.elapsed()) else {
            tracing::warn!("the session's files took too long to arrive: the paste gets none");
            return;
        };
        match r.answers.recv_timeout(left) {
            Ok((answered, data)) if answered == request => break data,
            Ok(_) => continue,
            Err(_) => return,
        }
    };
    let paths = crate::files::windows_paths_of(data.as_deref().unwrap_or_default());
    if paths.is_empty() {
        return tracing::debug!("the session had no files for the paste");
    }
    tracing::debug!(files = paths.len(), "the session's files rendered for a paste");
    // Windows' clipboard is open for the program pasting: only set.
    if let Err(e) = raw::set_file_list_with(&paths, NoClear) {
        tracing::warn!(error = %e, "the session's files not rendered");
    }
    if let Some(now) = raw::seq_num() {
        r.ours.store(now.get(), Ordering::Relaxed);
    }
}
