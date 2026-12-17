//! What's said to Windows beside winit.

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
