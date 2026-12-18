//! Drag and drop on Windows (draft 33), for the winit backend: the
//! session's drags run as Windows' own, and Windows programs' drags reach
//! the session's windows. The X11 backend's counterpart is
//! `x11_clipboard/dnd.rs`.
//!
//! | session | Windows |
//! |---|---|
//! | `text/plain;charset=utf-8` | `CF_UNICODETEXT` |
//! | `text/html` | "HTML Format" (`cf_html.rs`) |
//! | `text/uri-list` | `CF_HDROP`: the files' paths as `file://` URIs |
//!
//! - **The session's drag.** Its text and HTML are read from the host
//!   first (Windows asks a drag's data on the thread of a window of ours,
//!   which mustn't block on the network), then Windows runs the drag
//!   (`SHDoDragDrop`: the shell's data object and drop source, its cursors
//!   and its drag image), and its outcome is the session's `DragDone`,
//!   unless it was dropped on a session window, whose app finishes it.
//!   Its files (draft 48) are read the same way: their paths read through
//!   the SDK, which pulls them into this device's transfers folder first,
//!   so a drag of files starts once they've come.
//! - **Windows programs' drags** onto a session window: each window is a
//!   drop target of ours (winit's, which takes files only, is off). It
//!   offers the session the types above that the drag has, and answers
//!   Windows with what the app said (`DragStatus`, kept by the presenter
//!   in [`STATUS`], since the session's own drag runs in Windows' modal
//!   loop, where this backend's commands wait). The drop's data is taken
//!   from the drag at the drop, for the session's reads after.
#![allow(unsafe_code)]

use std::{
    cell::{Cell, RefCell},
    mem::ManuallyDrop,
    rc::Rc,
    sync::Mutex,
};

use pw_proto::{common::Selection, vp::WindowId};
use pw_viewer_sdk::UiEvent;
use tokio::sync::mpsc::UnboundedSender;
use windows::{
    Win32::{
        Foundation::{HGLOBAL, HWND, POINT, POINTL},
        Graphics::Gdi::ScreenToClient,
        System::{
            Com::{DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL},
            DataExchange::RegisterClipboardFormatW,
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
            Ole::{
                CF_HDROP, CF_UNICODETEXT, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_MOVE, DROPEFFECT_NONE, IDropSource, IDropTarget,
                IDropTarget_Impl, OleInitialize, RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop,
            },
            SystemServices::MODIFIERKEYS_FLAGS,
        },
        UI::{
            HiDpi::GetDpiForWindow,
            Shell::{DragQueryFileW, HDROP, SHCreateDataObject, SHDoDragDrop},
        },
    },
    core::{Ref, implement, w},
};

const TEXT: &str = "text/plain;charset=utf-8";
const HTML: &str = "text/html";
const URIS: &str = "text/uri-list";

/// The largest of any type taken from a drag (as the clipboard's).
const MAX_DATA: usize = 16 << 20;

/// Files one drag carries; past it, the rest are left out.
const MAX_FILES: usize = 1024;

/// The session's drag reads its data with request numbers of their own,
/// apart from the clipboard's (`windows_clipboard.rs` counts from 1).
pub(crate) const FIRST_REQUEST: u32 = 1 << 31;

/// Draft 33's actions.
const COPY: u32 = 1;
const MOVE: u32 = 2;

/// What the session's app said about a drag over its window (window,
/// accepted, action), as the presenter heard it: read by the drop targets.
pub(crate) static STATUS: Mutex<Option<(WindowId, bool, u32)>> = Mutex::new(None);

/// Kept by the presenter as `DragStatus` comes (on its own thread).
pub(crate) fn status(window: WindowId, accepted: bool, action: u32) {
    if let Ok(mut s) = STATUS.lock() {
        *s = Some((window, accepted, action));
    }
}

/// The effect Windows is told for a drag over `window`: what its app said.
fn effect_for(window: WindowId, allowed: DROPEFFECT) -> DROPEFFECT {
    let said = STATUS.lock().ok().and_then(|s| *s).filter(|s| s.0 == window && s.1).map(|s| s.2);
    let wanted = match said {
        Some(a) if a & MOVE != 0 && a & COPY == 0 => DROPEFFECT_MOVE,
        Some(a) if a != 0 => DROPEFFECT_COPY,
        _ => DROPEFFECT_NONE,
    };
    if allowed.0 & wanted.0 != 0 { wanted } else { DROPEFFECT_NONE }
}

fn actions_of(effect: DROPEFFECT) -> u32 {
    (if effect.0 & DROPEFFECT_COPY.0 != 0 { COPY } else { 0 }) | (if effect.0 & DROPEFFECT_MOVE.0 != 0 { MOVE } else { 0 })
}

fn effect_of(actions: u32) -> DROPEFFECT {
    DROPEFFECT((if actions & COPY != 0 { DROPEFFECT_COPY.0 } else { 0 }) | (if actions & MOVE != 0 { DROPEFFECT_MOVE.0 } else { 0 }))
}

/// The session's drag, its data being read before Windows runs it.
struct Pending {
    window: WindowId,
    actions: u32,
    /// Bound: the three types carried.
    waiting: Vec<(u32, &'static str)>,
    /// Bound: the three types carried.
    got: Vec<(&'static str, Vec<u8>)>,
}

/// Shared by the drags and the windows' drop targets (one thread: the
/// event loop's, where OLE calls the targets).
struct Shared {
    ui: UnboundedSender<UiEvent>,
    html: u16,
    /// The session's drag is running in Windows' loop: a drag over a session
    /// window is its own then (no types), and whether it dropped on one.
    running: Cell<bool>,
    dropped_inside: Cell<bool>,
    /// What a Windows program's drop carried, by type, for the session's
    /// reads. Bound: the three types carried, each at most [`MAX_DATA`].
    dropped: RefCell<Vec<(&'static str, Vec<u8>)>>,
    /// The files that drop carried, for their list (draft 47). Bound:
    /// MAX_FILES.
    paths: RefCell<Vec<std::path::PathBuf>>,
    offered: crate::offered::OfferedFiles,
}

/// The drags of the backend's windows.
pub(crate) struct Drags {
    shared: Rc<Shared>,
    pending: RefCell<Option<Pending>>,
    last_request: Cell<u32>,
}

impl Drags {
    /// OLE on this thread (the event loop's), for drop targets and drags.
    pub(crate) fn start(ui: UnboundedSender<UiEvent>, offered: crate::offered::OfferedFiles) -> Option<Drags> {
        // SAFETY: once per thread before OLE's use; S_FALSE if already.
        if let Err(e) = unsafe { OleInitialize(None) } {
            tracing::warn!(error = %e, "no OLE: drags aren't carried");
            return None;
        }
        // SAFETY: a constant name.
        let html = u16::try_from(unsafe { RegisterClipboardFormatW(w!("HTML Format")) }).unwrap_or(0);
        let shared = Rc::new(Shared {
            ui,
            html,
            running: Cell::new(false),
            dropped_inside: Cell::new(false),
            dropped: RefCell::default(),
            paths: RefCell::default(),
            offered,
        });
        Some(Drags { shared, pending: RefCell::default(), last_request: Cell::new(FIRST_REQUEST) })
    }

    /// Makes the window a drop target for the session's window `remote`.
    pub(crate) fn add(&self, hwnd: isize, remote: WindowId) {
        let target: IDropTarget = Target { shared: self.shared.clone(), hwnd, remote, types: RefCell::default() }.into();
        // SAFETY: a live window of this thread; OLE keeps its reference.
        if let Err(e) = unsafe { RegisterDragDrop(HWND(hwnd as *mut _), &target) } {
            tracing::warn!(error = %e, "a window isn't a drop target");
        }
    }

    /// The window is going: no longer a drop target.
    pub(crate) fn remove(&self, hwnd: isize) {
        // SAFETY: a window of this thread, registered by `add` (an error if not).
        let _ = unsafe { RevokeDragDrop(HWND(hwnd as *mut _)) };
    }

    /// A session app started a drag in `window`: its text and HTML are read
    /// from the host; once they've come, Windows runs it ([`Drags::contents`]).
    pub(crate) fn start_drag(&self, window: WindowId, types: &[String], actions: u32) {
        let text = types.iter().find(|t| *t == TEXT).or_else(|| types.iter().find(|t| t.starts_with("text/plain")));
        let html = types.iter().find(|t| *t == HTML || t.starts_with("text/html;"));
        let uris = types.iter().find(|t| *t == URIS);
        let mut pending = Pending { window, actions, waiting: Vec::new(), got: Vec::new() };
        for (kind, mime) in [(TEXT, text), (HTML, html), (URIS, uris)] {
            let Some(mime) = mime else { continue };
            let request = self.last_request.get().wrapping_add(1).max(FIRST_REQUEST);
            self.last_request.set(request);
            pending.waiting.push((request, kind));
            let _ = self.shared.ui.send(UiEvent::ClipboardRead { request, selection: Selection::Drag, mime: mime.clone() });
        }
        if pending.waiting.is_empty() {
            // Nothing Windows' programs take: the drag can't go out.
            tracing::debug!(?types, "a session drag of no type Windows carries");
            let _ = self.shared.ui.send(UiEvent::DragDone { action: 0 });
            return;
        }
        *self.pending.borrow_mut() = Some(pending);
    }

    /// The host's answer to one of the drag's reads; when the last has come,
    /// the drag runs on Windows (`hwnd_of` gives the window it started in).
    /// False if the request wasn't the drag's.
    pub(crate) fn contents(&self, request: u32, data: Option<Vec<u8>>, hwnd_of: impl FnOnce(WindowId) -> Option<isize>) -> bool {
        let mut slot = self.pending.borrow_mut();
        let Some(pending) = slot.as_mut() else { return false };
        let Some(i) = pending.waiting.iter().position(|w| w.0 == request) else { return false };
        let (_, kind) = pending.waiting.remove(i);
        if let Some(data) = data.filter(|d| d.len() <= MAX_DATA) {
            pending.got.push((kind, data));
        }
        if !pending.waiting.is_empty() {
            return true;
        }
        let pending = slot.take().expect("checked above");
        drop(slot);
        let action = match hwnd_of(pending.window) {
            Some(hwnd) if !pending.got.is_empty() => self.run(hwnd, &pending),
            _ => Some(0),
        };
        if let Some(action) = action {
            let _ = self.shared.ui.send(UiEvent::DragDone { action });
        }
        true
    }

    /// Runs the session's drag on Windows, in its modal loop: the action it
    /// ended with, or None if it was dropped on a session window (whose
    /// app's `FinishDrop` ends it).
    fn run(&self, hwnd: isize, pending: &Pending) -> Option<u32> {
        // SAFETY: the shell's own data object, given memory it then owns.
        let data: IDataObject = match unsafe { SHCreateDataObject(None, None, None) } {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(error = %e, "no data object for a drag");
                return Some(0);
            }
        };
        for (kind, bytes) in &pending.got {
            let (format, payload) = match *kind {
                TEXT => {
                    let text = String::from_utf8_lossy(bytes);
                    let wide: Vec<u16> = text.encode_utf16().chain([0]).collect();
                    (CF_UNICODETEXT.0, wide.iter().flat_map(|u| u.to_le_bytes()).collect::<Vec<u8>>())
                }
                // This device's copies (the host's own paths are left out).
                URIS => match drop_files(&crate::files::windows_paths_of(bytes)) {
                    Some(files) => (CF_HDROP.0, files),
                    None => continue,
                },
                _ if self.shared.html != 0 => {
                    let mut html = crate::cf_html::encode(&String::from_utf8_lossy(bytes));
                    html.push(0);
                    (self.shared.html, html)
                }
                _ => continue,
            };
            if let Err(e) = set_data(&data, format, &payload) {
                tracing::warn!(error = %e, kind, "a drag's data");
            }
        }
        self.shared.running.set(true);
        self.shared.dropped_inside.set(false);
        // SAFETY: a live window of this thread, the data object above, and
        // the shell's default drop source.
        let effect = unsafe { SHDoDragDrop(Some(HWND(hwnd as *mut _)), &data, None::<&IDropSource>, effect_of(pending.actions)) };
        self.shared.running.set(false);
        if self.shared.dropped_inside.get() {
            return None;
        }
        Some(effect.map_or(0, actions_of))
    }

    /// The session reads a Windows program's drop: what it carried.
    pub(crate) fn read(&self, mime: &str) -> Option<Vec<u8>> {
        if mime == pw_proto::records::FILE_LIST {
            let paths = self.shared.paths.borrow();
            return (!paths.is_empty()).then(|| self.shared.offered.offer(&paths)).flatten().map(|b| b.to_vec());
        }
        let kind = if mime.starts_with("text/plain") {
            TEXT
        } else if mime.starts_with(HTML) {
            HTML
        } else if mime == URIS {
            URIS
        } else {
            return None;
        };
        self.shared.dropped.borrow().iter().find(|d| d.0 == kind).map(|d| d.1.clone())
    }
}

/// `paths` as `CF_HDROP` has them: a `DROPFILES` header, then each path in
/// UTF-16 ending in a NUL, then a NUL. None if there are none.
fn drop_files(paths: &[String]) -> Option<Vec<u8>> {
    if paths.is_empty() {
        return None;
    }
    // pFiles (the list's offset: the header's size), pt (x, y), fNC, fWide.
    let mut out = Vec::new();
    for field in [20u32, 0, 0, 0, 1] {
        out.extend_from_slice(&field.to_le_bytes());
    }
    for path in paths {
        out.extend(path.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
    }
    out.extend_from_slice(&[0, 0]);
    Some(out)
}

/// Puts `payload` in the data object as `format`, in global memory it owns.
fn set_data(data: &IDataObject, format: u16, payload: &[u8]) -> windows::core::Result<()> {
    // SAFETY: memory allocated, filled within its size and handed over.
    unsafe {
        let global = GlobalAlloc(GMEM_MOVEABLE, payload.len())?;
        let at = GlobalLock(global).cast::<u8>();
        if at.is_null() {
            return Err(windows::core::Error::from_thread());
        }
        std::ptr::copy_nonoverlapping(payload.as_ptr(), at, payload.len());
        let _ = GlobalUnlock(global);
        let medium =
            STGMEDIUM { tymed: TYMED_HGLOBAL.0 as u32, u: STGMEDIUM_0 { hGlobal: global }, pUnkForRelease: ManuallyDrop::new(None) };
        data.SetData(&format_etc(format), &medium, true)
    }
}

fn format_etc(format: u16) -> FORMATETC {
    FORMATETC { cfFormat: format, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 }
}

/// A drag's data as `format`, at most [`MAX_DATA`] bytes.
fn get_data(data: &IDataObject, format: u16) -> Option<Vec<u8>> {
    // SAFETY: the medium is read within its size while locked, then released.
    unsafe {
        let mut medium = data.GetData(&format_etc(format)).ok()?;
        let global: HGLOBAL = medium.u.hGlobal;
        let size = GlobalSize(global);
        let at = GlobalLock(global).cast::<u8>();
        let bytes = (!at.is_null() && size <= MAX_DATA).then(|| std::slice::from_raw_parts(at, size).to_vec());
        if !at.is_null() {
            let _ = GlobalUnlock(global);
        }
        ReleaseStgMedium(&mut medium);
        bytes
    }
}

/// Whether the drag has `format`.
fn has(data: &IDataObject, format: u16) -> bool {
    // SAFETY: a query.
    format != 0 && unsafe { data.QueryGetData(&format_etc(format)) }.is_ok()
}

/// A drop's files' paths.
fn files(data: &IDataObject) -> Option<Vec<std::path::PathBuf>> {
    // SAFETY: the medium's HDROP is read while held, then released.
    unsafe {
        let mut medium = data.GetData(&format_etc(CF_HDROP.0)).ok()?;
        let drop = HDROP(medium.u.hGlobal.0);
        let count = DragQueryFileW(drop, u32::MAX, None).min(MAX_FILES as u32);
        let mut paths = Vec::with_capacity(count as usize);
        for i in 0..count {
            let len = DragQueryFileW(drop, i, None) as usize;
            let mut name = vec![0u16; len + 1];
            DragQueryFileW(drop, i, Some(&mut name));
            paths.push(std::path::PathBuf::from(String::from_utf16_lossy(&name[..len])));
        }
        ReleaseStgMedium(&mut medium);
        (!paths.is_empty()).then_some(paths)
    }
}

/// A session window as a drop target.
#[implement(IDropTarget)]
struct Target {
    shared: Rc<Shared>,
    hwnd: isize,
    remote: WindowId,
    /// The types of the drag over it (none: the session's own, or one of
    /// nothing it carries). Bound: the three types carried.
    types: RefCell<Option<Vec<String>>>,
}

impl Target {
    /// The screen point in the window's logical pixels.
    fn logical(&self, pt: &POINTL) -> (f64, f64) {
        let mut p = POINT { x: pt.x, y: pt.y };
        // SAFETY: a live window of this thread, and a point on the stack.
        let dpi = unsafe {
            let _ = ScreenToClient(HWND(self.hwnd as *mut _), &mut p);
            GetDpiForWindow(HWND(self.hwnd as *mut _))
        };
        let scale = if dpi == 0 { 1.0 } else { f64::from(dpi) / 96.0 };
        (f64::from(p.x) / scale, f64::from(p.y) / scale)
    }

    fn over(&self, pt: &POINTL, allowed: DROPEFFECT, effect: *mut DROPEFFECT) {
        let types = self.types.borrow().clone();
        let answer = match types {
            Some(types) => {
                let (x, y) = self.logical(pt);
                let _ = self.shared.ui.send(UiEvent::DragOver { window: self.remote, x, y, types, actions: actions_of(allowed) });
                effect_for(self.remote, allowed)
            }
            None => DROPEFFECT_NONE,
        };
        if !effect.is_null() {
            // SAFETY: OLE's out parameter.
            unsafe { *effect = answer };
        }
    }
}

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(&self, data: Ref<IDataObject>, _: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> windows::core::Result<()> {
        let types = if self.shared.running.get() {
            // The session's own drag: the session knows its types.
            Some(Vec::new())
        } else {
            data.as_ref()
                .map(|d| {
                    let mut types = Vec::new();
                    if has(d, CF_UNICODETEXT.0) {
                        types.push(TEXT.to_string());
                    }
                    if has(d, self.shared.html) {
                        types.push(HTML.to_string());
                    }
                    if has(d, CF_HDROP.0) {
                        // The files' contents (draft 47), and their paths.
                        types.push(pw_proto::records::FILE_LIST.to_string());
                        types.push(URIS.to_string());
                    }
                    types
                })
                .filter(|t| !t.is_empty())
        };
        *self.types.borrow_mut() = types;
        // SAFETY: OLE's in-out parameter: the effects the source allows.
        let allowed = if effect.is_null() { DROPEFFECT_COPY } else { unsafe { *effect } };
        self.over(pt, allowed, effect);
        Ok(())
    }

    fn DragOver(&self, _: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> windows::core::Result<()> {
        // SAFETY: as in DragEnter.
        let allowed = if effect.is_null() { DROPEFFECT_COPY } else { unsafe { *effect } };
        self.over(pt, allowed, effect);
        Ok(())
    }

    fn DragLeave(&self) -> windows::core::Result<()> {
        if self.types.borrow_mut().take().is_some() {
            let _ = self.shared.ui.send(UiEvent::DragLeave { window: self.remote });
        }
        Ok(())
    }

    fn Drop(&self, data: Ref<IDataObject>, _: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> windows::core::Result<()> {
        // SAFETY: as in DragEnter.
        let allowed = if effect.is_null() { DROPEFFECT_COPY } else { unsafe { *effect } };
        let Some(types) = self.types.borrow_mut().take() else {
            if !effect.is_null() {
                // SAFETY: OLE's out parameter.
                unsafe { *effect = DROPEFFECT_NONE };
            }
            return Ok(());
        };
        if self.shared.running.get() {
            self.shared.dropped_inside.set(true);
        } else if let Some(d) = data.as_ref() {
            // Taken now: the drag's data is gone once Drop returns.
            let mut dropped = self.shared.dropped.borrow_mut();
            dropped.clear();
            self.shared.paths.borrow_mut().clear();
            for t in &types {
                let got = match t.as_str() {
                    TEXT => get_data(d, CF_UNICODETEXT.0).map(|b| {
                        let units: Vec<u16> = b.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).take_while(|&u| u != 0).collect();
                        (TEXT, String::from_utf16_lossy(&units).into_bytes())
                    }),
                    HTML => get_data(d, self.shared.html).and_then(|b| crate::cf_html::decode(&b)).map(|h| (HTML, h.into_bytes())),
                    URIS => files(d).map(|paths| {
                        let list = crate::files::uri_list(&paths);
                        *self.shared.paths.borrow_mut() = paths;
                        (URIS, list)
                    }),
                    _ => None,
                };
                dropped.extend(got);
            }
        }
        let answer = effect_for(self.remote, allowed);
        let (x, y) = self.logical(pt);
        let action = match actions_of(answer) {
            0 => actions_of(allowed) & COPY,
            a => a,
        };
        let _ = self.shared.ui.send(UiEvent::Drop { window: self.remote, x, y, action });
        if !effect.is_null() {
            // SAFETY: OLE's out parameter.
            unsafe { *effect = if answer == DROPEFFECT_NONE { effect_of(action) } else { answer } };
        }
        Ok(())
    }
}
