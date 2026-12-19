//! What's said to Windows beside winit.
//!
//! The work area is Win32's (`GetMonitorInfoW`), so this module allows
//! `unsafe` (as the crate's other Windows modules do, 2026-12-17): the one
//! call reads into a local it's given the size of.
#![allow(unsafe_code)]

use winit::{
    raw_window_handle::{HasWindowHandle, RawWindowHandle},
    window::Window,
};

/// A window's handle, as winit's Windows attributes take it.
pub(crate) fn hwnd(window: &Window) -> Option<winit::platform::windows::HWND> {
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

/// The work area (the monitor less the taskbar and docked bars) of the
/// monitor `window` is on: x, y, width and height in physical pixels.
pub(crate) fn work_area(window: &Window) -> Option<(i32, i32, i32, i32)> {
    use windows::Win32::{
        Foundation::HWND,
        Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow},
    };
    let hwnd = HWND(hwnd(window)? as *mut _);
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    // SAFETY: a window's handle (or none: the nearest monitor), and a local
    // MONITORINFO whose size is given.
    let ok = unsafe { GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info) }.as_bool();
    let r = info.rcWork;
    (ok && r.right > r.left && r.bottom > r.top).then_some((r.left, r.top, r.right - r.left, r.bottom - r.top))
}
