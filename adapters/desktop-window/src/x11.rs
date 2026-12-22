//! What winit can't tell an X11 window manager: that a dialog belongs to
//! its window (`WM_TRANSIENT_FOR`), said on a connection of our own to the
//! same display (x11rb's, in Rust); and what it can't read from the
//! display: its keyboard layout, as the protocol's table (decision 23).

use winit::{
    raw_window_handle::{HasWindowHandle, RawWindowHandle},
    window::Window,
};
use x11rb::{
    protocol::xproto::{AtomEnum, PropMode},
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

/// The connection, made at the first dialog or layout read, and the
/// layout table told last.
#[derive(Default)]
pub(crate) struct X11 {
    connection: Option<RustConnection>,
    /// Whether the viewer is on an X display, so it has a layout to read.
    on_x11: bool,
    told: Option<pw_proto::common::KeyboardLayout>,
}

impl X11 {
    /// For a viewer on an X display (`on_x11`), or not.
    pub(crate) fn new(on_x11: bool) -> X11 {
        X11 { on_x11, ..X11::default() }
    }

    fn connection(&mut self) -> Option<&RustConnection> {
        if self.connection.is_none() {
            match x11rb::connect(None) {
                Ok((c, _)) => self.connection = Some(c),
                Err(error) => {
                    tracing::warn!(%error, "connecting to the X display");
                    return None;
                }
            }
        }
        self.connection.as_ref()
    }

    /// The display's keyboard layout as a table, if it changed since last
    /// told: its XKB names (`_XKB_RULES_NAMES` on the root window, as
    /// setxkbmap and desktops set them) compiled by xkbcommon, at the
    /// active group of several (us,de with a switch).
    pub(crate) fn layout_changed(&mut self) -> Option<pw_proto::common::KeyboardLayout> {
        if !self.on_x11 {
            return None;
        }
        let table = self.layout().map_err(|error| tracing::debug!(%error, "the X display's keyboard layout")).ok()??;
        if self.told.as_ref() == Some(&table) {
            return None;
        }
        self.told = Some(table.clone());
        Some(table)
    }

    fn layout(&mut self) -> Result<Option<pw_proto::common::KeyboardLayout>, Box<dyn std::error::Error>> {
        use x11rb::{
            connection::Connection as _,
            protocol::{
                xkb::{self, ConnectionExt as _},
                xproto::ConnectionExt as _,
            },
        };
        let Some(c) = self.connection() else { return Ok(None) };
        let root = c.setup().roots[0].root;
        let atom = c.intern_atom(true, b"_XKB_RULES_NAMES")?.reply()?.atom;
        if atom == 0 {
            return Ok(None);
        }
        let names = c.get_property(false, root, atom, AtomEnum::STRING, 0, 1024)?.reply()?.value;
        // rules, model, layout, variant, options: NUL-terminated.
        let names: Vec<String> = names.split(|&b| b == 0).map(|n| String::from_utf8_lossy(n).into_owned()).collect();
        let name = |i: usize| names.get(i).cloned().unwrap_or_default();
        let group = match c.xkb_use_extension(1, 0)?.reply()?.supported {
            true => u32::from(c.xkb_get_state(xkb::ID::USE_CORE_KBD.into())?.reply()?.group),
            false => 0,
        };
        let options = Some(name(4)).filter(|o| !o.is_empty());
        Ok(crate::layout_table::from_names(&name(0), &name(1), &name(2), &name(3), options, group))
    }

    /// Makes `dialog` `parent`'s before winit shows it, so the window
    /// manager places and keeps it over its window from the start. Nothing
    /// when they aren't X11 windows.
    pub(crate) fn transient_for(&mut self, dialog: &Window, parent: &Window) {
        let (Some(dialog), Some(parent)) = (id(dialog), id(parent)) else { return };
        let Some(c) = self.connection() else { return };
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
