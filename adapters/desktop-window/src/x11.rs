//! What winit can't tell an X11 window manager: that a dialog belongs to
//! its window (`WM_TRANSIENT_FOR`), said on a connection of our own to the
//! same display (x11rb's, in Rust).

use winit::{
    raw_window_handle::{HasWindowHandle, RawWindowHandle},
    window::Window,
};
use x11rb::{
    protocol::xproto::{AtomEnum, PropMode},
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

/// The connection, made at the first dialog.
#[derive(Default)]
pub(crate) struct X11 {
    connection: Option<RustConnection>,
}

impl X11 {
    /// Makes `dialog` `parent`'s before winit shows it, so the window
    /// manager places and keeps it over its window from the start. Nothing
    /// when they aren't X11 windows.
    pub(crate) fn transient_for(&mut self, dialog: &Window, parent: &Window) {
        let (Some(dialog), Some(parent)) = (id(dialog), id(parent)) else { return };
        if self.connection.is_none() {
            match x11rb::connect(None) {
                Ok((c, _)) => self.connection = Some(c),
                Err(error) => return tracing::warn!(%error, "connecting to the X display for a dialog's parent"),
            }
        }
        let Some(c) = &self.connection else { return };
        // winit shows the window on a connection of its own: synced, so the
        // server has the parent first.
        let said = c
            .change_property32(PropMode::REPLACE, dialog, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, &[parent])
            .map_err(|e| e.to_string())
            .and_then(|_| c.sync().map_err(|e| e.to_string()));
        if let Err(error) = said {
            tracing::warn!(error, "telling the X window manager a dialog's parent");
            // Connected again for the next one (the display may have restarted).
            self.connection = None;
        }
    }
}

/// A winit window's X11 id, if it's an X11 window.
pub(crate) fn id(window: &Window) -> Option<u32> {
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Xlib(h) => u32::try_from(h.window).ok(),
        RawWindowHandle::Xcb(h) => Some(h.window.get()),
        _ => None,
    }
}
