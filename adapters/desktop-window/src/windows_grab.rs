//! The keyboard grab on Windows: while a window that grabs is in front
//! (desktop mode's canvas, or a window whose app asked, as a VM client's
//! or a remote desktop's do), the keys Windows keeps for itself go to the
//! session instead, as keyboard-shortcuts-inhibit gives them on Wayland
//! and the Keyboard Lock API in the web page.
//!
//! Windows never shows its own windows those keys, so they're taken before
//! it acts on them, by a low-level keyboard hook (`WH_KEYBOARD_LL`) and
//! handed to winit's loop as [`Grabbed`] keys. The hook has a thread of its
//! own, doing nothing but wait for its calls, since a hook that answers
//! late (winit's thread busy drawing) is skipped, or dropped, by Windows.
//! And Windows doesn't call a process's low-level hook for keys going to
//! its own windows once it has registered for raw keyboard input, as winit
//! does for device events (seen in the VM: other processes' hooks still
//! see them), so the backend turns those off (`winit_app::run`). It takes:
//!
//! - the Windows keys (so nothing held with them is Windows' shortcut
//!   either: Windows never saw them down);
//! - Tab, Escape and F4 with Alt, and Escape with Control (switching
//!   windows, the Start menu, closing the window).
//!
//! The way out: nothing pressed while Control and Alt are both held is
//! taken (Ctrl+Alt+Tab is Windows' switcher; Ctrl+Alt+Delete is never an
//! app's). A key whose press was taken has its release taken too, wherever
//! the keys are by then, so the session never sees a key stuck down.

#![allow(unsafe_code)]

use std::sync::Mutex;

use windows::Win32::{
    Foundation::{LPARAM, LRESULT, WPARAM},
    System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
    UI::{
        Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL, VK_ESCAPE, VK_F4, VK_LWIN, VK_MENU, VK_RWIN, VK_TAB},
        WindowsAndMessaging::{
            CallNextHookEx, GetForegroundWindow, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_ALTDOWN, LLKHF_EXTENDED, LLKHF_UP, MSG,
            PostQuitMessage, PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_QUIT,
        },
    },
};
use winit::event_loop::EventLoopProxy;

use crate::Command;

/// The most windows grabbing at once (desktop mode's canvas and apps').
const MAX_WINDOWS: usize = 64;
/// The most taken keys held at once.
const MAX_HELD: usize = 16;

/// A key taken from Windows for the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Grabbed {
    /// The window in front as it was pressed (its handle).
    pub hwnd: isize,
    /// Its scan code as winit has them (0xE000 added for extended keys).
    pub scan: u32,
    pub pressed: bool,
    /// Windows' repeat of a key held down.
    pub repeat: bool,
    /// What Windows calls it (a virtual-key code).
    pub vk: u16,
}

impl Grabbed {
    /// Its W3C key value (only keys this takes are named).
    pub(crate) fn key(&self) -> &'static str {
        match self.vk {
            v if v == VK_LWIN.0 || v == VK_RWIN.0 => "Meta",
            v if v == VK_TAB.0 => "Tab",
            v if v == VK_ESCAPE.0 => "Escape",
            v if v == VK_F4.0 => "F4",
            _ => "Unidentified",
        }
    }

    pub(crate) fn is_meta(&self) -> bool {
        self.vk == VK_LWIN.0 || self.vk == VK_RWIN.0
    }
}

struct State {
    proxy: EventLoopProxy<Command>,
    /// The hook's thread (its id), while it runs.
    thread: Option<u32>,
    /// Bound: MAX_WINDOWS; past it a window's grab is refused (logged).
    windows: Vec<isize>,
    /// The keys whose presses were taken (their scan codes), so their
    /// releases are. Bound: MAX_HELD; past it the oldest is forgotten.
    held: Vec<u32>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn state() -> std::sync::MutexGuard<'static, Option<State>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The window `hwnd` grabs the keyboard while it's in front, or no longer.
pub(crate) fn set(proxy: &EventLoopProxy<Command>, hwnd: isize, on: bool) {
    let mut guard = state();
    let s = guard.get_or_insert_with(|| State { proxy: proxy.clone(), thread: None, windows: Vec::new(), held: Vec::new() });
    if on {
        if !s.windows.contains(&hwnd) {
            if s.windows.len() == MAX_WINDOWS {
                tracing::warn!("too many windows grabbing the keyboard: this one doesn't");
                return;
            }
            s.windows.push(hwnd);
        }
        if s.thread.is_none() {
            let (started, thread) = std::sync::mpsc::channel();
            let spawned = std::thread::Builder::new().name("keyboard grab".into()).spawn(move || run(started));
            // Its id, once its hook is set (None: it couldn't be).
            s.thread = spawned.ok().and_then(|_| thread.recv().ok().flatten());
        }
        return;
    }
    s.windows.retain(|&w| w != hwnd);
    // The hook stays while a taken key is still down, so its release is taken too.
    if s.windows.is_empty() && s.held.is_empty() {
        stop(s);
    }
}

/// Ends the hook's thread, if it runs.
fn stop(s: &mut State) {
    if let Some(thread) = s.thread.take() {
        // SAFETY: posts to a thread of ours, with no pointers.
        let _ = unsafe { PostThreadMessageW(thread, WM_QUIT, WPARAM(0), LPARAM(0)) };
    }
}

/// The hook's thread: sets it, waits for its calls until told to quit,
/// then removes it.
fn run(started: std::sync::mpsc::Sender<Option<u32>>) {
    // SAFETY: `hook` is a valid LowLevelKeyboardProc for the life of the
    // program; the module is this executable.
    let set = unsafe {
        let module = GetModuleHandleW(None).ok();
        SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook), module.map(Into::into), 0)
    };
    let hook = match set {
        Ok(hook) => hook,
        Err(e) => {
            tracing::warn!(error = %e, "no keyboard hook: Windows keeps its shortcuts");
            let _ = started.send(None);
            return;
        }
    };
    // SAFETY: no arguments.
    let _ = started.send(Some(unsafe { GetCurrentThreadId() }));
    tracing::info!("keyboard grab on");
    let mut msg = MSG::default();
    // SAFETY: `msg` is ours to fill; the loop ends at WM_QUIT (0) or an error (-1).
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {}
    // SAFETY: the hook this thread set, removed once.
    let _ = unsafe { UnhookWindowsHookEx(hook) };
    tracing::info!("keyboard grab off");
}

/// Whether the key is down (asked of Windows as the hook runs).
fn down(vk: u16) -> bool {
    // SAFETY: reads the key's state; no pointers.
    unsafe { GetAsyncKeyState(i32::from(vk)) as u16 & 0x8000 != 0 }
}

/// The hook's decision, from a key's event: taken (and sent to winit's
/// loop for the session), or Windows'.
fn take(k: &KBDLLHOOKSTRUCT) -> bool {
    let mut guard = state();
    let Some(s) = guard.as_mut() else { return false };
    let up = k.flags.0 & LLKHF_UP.0 != 0;
    let scan = k.scanCode | if k.flags.0 & LLKHF_EXTENDED.0 != 0 { 0xE000 } else { 0 };
    let vk = k.vkCode as u16;
    // SAFETY: no arguments; the window in front, or null.
    let front = unsafe { GetForegroundWindow() }.0 as isize;
    let repeat = !up && s.held.contains(&scan);
    let taken = if up {
        let was = s.held.iter().position(|&h| h == scan);
        was.map(|i| s.held.remove(i)).is_some()
    } else if repeat {
        true
    } else {
        let alt = k.flags.0 & LLKHF_ALTDOWN.0 != 0 || down(VK_MENU.0);
        let control = down(VK_CONTROL.0);
        let windows_keeps = vk == VK_LWIN.0
            || vk == VK_RWIN.0
            || (alt && (vk == VK_TAB.0 || vk == VK_ESCAPE.0 || vk == VK_F4.0))
            || (control && vk == VK_ESCAPE.0);
        let taken = s.windows.contains(&front) && windows_keeps && !(alt && control);
        if taken {
            if s.held.len() == MAX_HELD {
                s.held.remove(0);
            }
            s.held.push(scan);
        }
        taken
    };
    if !taken {
        return false;
    }
    let _ = s.proxy.send_event(Command::GrabbedKey(Grabbed { hwnd: front, scan, pressed: !up, repeat, vk }));
    // The last window let go while this key was down: the hook goes with it.
    if up && s.windows.is_empty() && s.held.is_empty() && s.thread.take().is_some() {
        // SAFETY: no arguments; this is the hook's thread.
        unsafe { PostQuitMessage(0) };
    }
    true
}

unsafe extern "system" fn hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, `lparam` points at the event's
        // KBDLLHOOKSTRUCT, valid for this call.
        let k = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        if take(k) {
            return LRESULT(1);
        }
    }
    // SAFETY: passing the event on, as every hook must that doesn't take it.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}
