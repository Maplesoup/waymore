//! The winit backend (X11; Windows and macOS later): one winit window per
//! remote window, drawn with softbuffer, AccessKit through accesskit_winit.
//!
//! Popups are borderless windows placed here ([`pw_viewer_sdk::place::place`]
//! against the parent's monitor), override-redirect on X11 so the window
//! manager leaves them alone, which also means they never take the
//! keyboard: keys go from their toplevel to its newest menu. A menu (a
//! popup with a grab) is dismissed as a desktop would: by a press in
//! another of the session's windows, or its toplevel losing focus (a click
//! anywhere else) and not getting it straight back.
//!
//! Windows are transparent where their pictures are (premultiplied BGRA,
//! painted as is; softbuffer passes alpha on a 32-bit X11 visual).
//!
//! A dialog (a window with a parent that isn't a popup) is its window's on
//! X11, `WM_TRANSIENT_FOR` (`crate::x11`, as winit can't say so) and the
//! dialog window type, so the window manager keeps it over its window.
//!
//! On an X display drags go both ways by XDND (`crate::x11_clipboard`'s
//! `dnd`): the desktop's over the session's windows, and the session's out
//! to the desktop, run while its button is held (the pointer's motion and
//! release are the drag's then, not the app's). Elsewhere files dragged in
//! from the desktop (winit gives their paths) are the session's device
//! drags of `text/uri-list` (`crate::files`).

use std::{
    collections::{BTreeMap, HashMap},
    num::NonZeroU32,
    rc::Rc,
    time::{Duration, Instant},
};

use pw_proto::{
    common::{InputEvent, Positioner, Rect, TextEdit},
    vp::WindowId,
};
use pw_viewer_sdk::UiEvent;
use tokio::sync::mpsc;
use winit::{
    application::ApplicationHandler,
    dpi::{LogicalPosition, LogicalSize, PhysicalPosition},
    event::{ElementState, Ime, KeyEvent as WinitKey, MouseButton, MouseScrollDelta, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    keyboard::{Key, ModifiersState, NamedKey, PhysicalKey},
    platform::modifier_supplement::KeyEventExtModifierSupplement,
    window::{Window, WindowId as NativeId},
};

use crate::{A11yRequest, Command, DesktopPresenter, Error, LINE_PIXELS, NewNative, Shown, Sink, a11y, cursor, echo, keys, paint};

/// How long a toplevel that lost the keyboard has to get it back before
/// its menus close (`App::unfocused`): a window manager's own moves of
/// focus take well under a millisecond, and a menu closing this late after
/// a click elsewhere looks immediate.
const FOCUS_SETTLES: Duration = Duration::from_millis(100);

pub fn run(ui: mpsc::UnboundedSender<UiEvent>, start: impl FnOnce(DesktopPresenter)) -> Result<(), Error> {
    let event_loop = EventLoop::<Command>::with_user_event().build()?;
    // Nothing here reads device events, and on Windows the raw keyboard
    // input winit registers for them keeps the process's own low-level
    // keyboard hook from being called for keys to its windows, so the
    // keyboard grab (windows_grab) would never see a key.
    #[cfg(windows)]
    event_loop.listen_device_events(winit::event_loop::DeviceEvents::Never);
    let proxy = event_loop.create_proxy();
    let fonts = echo::Fonts::default();
    let focus = crate::Focus::default();
    // On an X display, its clipboard and primary selection are the session's
    // (x11_clipboard).
    #[cfg(all(unix, not(target_vendor = "apple")))]
    let on_x11 = {
        use winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
        event_loop.display_handle().is_ok_and(|d| matches!(d.as_raw(), RawDisplayHandle::Xlib(_) | RawDisplayHandle::Xcb(_)))
    };
    #[cfg(all(unix, not(target_vendor = "apple")))]
    let clipboard = on_x11.then(|| crate::x11_clipboard::Clipboard::start(ui.clone())).flatten();
    // On Windows, its clipboard is (windows_clipboard).
    // Files this device offers (draft 47): its clipboard's and drags'.
    let offered = crate::offered::OfferedFiles::new(ui.clone());
    #[cfg(windows)]
    let clipboard = crate::windows_clipboard::Clipboard::start(ui.clone(), offered.clone());
    // And its drags (windows_drag), by OLE on this thread.
    #[cfg(windows)]
    let drags = crate::windows_drag::Drags::start(ui.clone(), offered.clone());
    #[cfg(any(all(unix, not(target_vendor = "apple")), windows))]
    let has_clipboard = clipboard.is_some();
    #[cfg(not(any(all(unix, not(target_vendor = "apple")), windows)))]
    let has_clipboard = false;
    start(DesktopPresenter {
        sink: Sink::Winit(proxy.clone(), has_clipboard),
        fonts: fonts.clone(),
        microphone: Default::default(),
        in_control: Default::default(),
        held: Default::default(),
        notifier: None,
        focus: focus.clone(),
        filter: None,
        menu_bars: HashMap::new(),
        icons: HashMap::new(),
        fields: HashMap::new(),
        files: offered.clone(),
        file_store: None,
        jump_lists: None,
    });
    let mut app = App {
        focus,
        fonts,
        ui,
        proxy,
        screen_reader: false,
        context: None,
        windows: HashMap::new(),
        by_remote: BTreeMap::new(),
        menus: Vec::new(),
        unfocused: None,
        moved: Vec::new(),
        modifiers: ModifiersState::empty(),
        composing: false,
        columns: Vec::new(),
        files: Default::default(),
        offered,
        cursor_size: None,
        themed: Default::default(),
        #[cfg(any(windows, target_vendor = "apple"))]
        dark: None,
        #[cfg(all(unix, not(target_vendor = "apple")))]
        x11: crate::x11::X11::new(on_x11),
        #[cfg(windows)]
        layouts: Default::default(),
        #[cfg(windows)]
        meta_grabbed: false,
        #[cfg(any(all(unix, not(target_vendor = "apple")), windows))]
        clipboard,
        #[cfg(windows)]
        drags,
    };
    // The X display's or Windows' keyboard layout, for bridges (decision
    // 23); again whenever a window takes the keyboard (and on Windows at
    // keys too, as its layout switches by window), if it changed.
    #[cfg(any(all(unix, not(target_vendor = "apple")), windows))]
    app.tell_layout();
    event_loop.run_app(&mut app)?;
    Ok(())
}

struct Native {
    remote: WindowId,
    window: Rc<Window>,
    surface: softbuffer::Surface<Rc<Window>, Rc<Window>>,
    /// The window it belongs to (0: none), and where in it, if it's a
    /// popup of it (in its logical pixels, where the app was told it is),
    /// and so where on the screen (it moves with it: `follow_parents`).
    parent: WindowId,
    placed: Option<(Rect, LogicalPosition<f64>)>,
    /// The picture waiting to be drawn.
    shown: Option<Shown>,
    /// Something has been drawn (else a redraw paints the background).
    drawn: bool,
    title: String,
    /// AccessKit's view of the window, and the tree it serves.
    accesskit: accesskit_winit::Adapter,
    tree: pw_a11y::Tree,
    announcer: a11y::Announcer,
    /// Desktop mode's canvas: the windows grafted under it.
    grafts: Option<a11y::Grafts>,
    /// A visual alert shows until then (draft 36).
    flash_until: Option<Instant>,
    /// The session's cursor for it, kept to show again at a new size.
    cursor: Option<pw_proto::common::Cursor>,
}

/// winit names its key codes after W3C KeyboardEvent.code, except Super for Meta.
fn code_name(code: winit::keyboard::KeyCode) -> String {
    match format!("{code:?}").as_str() {
        "SuperLeft" => "MetaLeft".to_string(),
        "SuperRight" => "MetaRight".to_string(),
        other => other.to_string(),
    }
}

struct App {
    /// Predictive echo's fonts.
    fonts: echo::Fonts,
    ui: mpsc::UnboundedSender<UiEvent>,
    proxy: EventLoopProxy<Command>,
    /// The platform's screen reader is on (AccessKit asked for a tree): the
    /// host sends trees only while it is.
    screen_reader: bool,
    context: Option<softbuffer::Context<Rc<Window>>>,
    windows: HashMap<NativeId, Native>,
    by_remote: BTreeMap<WindowId, NativeId>,
    /// The window with the keys, for the presenter.
    focus: crate::Focus,
    /// Open menus (popups with a grab), oldest first.
    menus: Vec<WindowId>,
    /// A toplevel that lost the keyboard, and when its menus close unless
    /// it has it back by then: a window manager may take focus and give it
    /// straight back (GNOME's does as it maps a window, which would close a
    /// menu the app opened before the window was shown).
    unfocused: Option<(WindowId, Instant)>,
    /// `follow_parents`' scratch: the popups it moved.
    moved: Vec<(WindowId, LogicalPosition<f64>)>,
    modifiers: ModifiersState,
    /// The device's input method is composing (its preedit is shown in the
    /// app): keys are its, and type nothing themselves.
    composing: bool,
    /// Painting's scratch.
    columns: Vec<Option<usize>>,
    /// Files dragged in from the desktop.
    files: crate::files::FileDrag,
    /// Files this device offers (draft 47), as the presenter has them.
    offered: crate::offered::OfferedFiles,
    /// Large cursors: the size to show them at (None: the desktop's), and
    /// the theme's shapes drawn for it.
    cursor_size: Option<f64>,
    themed: cursor::Themed,
    /// The desktop's light or dark as last told (Windows and macOS say it
    /// through winit; on X11 the portal does, `appearance`).
    #[cfg(any(windows, target_vendor = "apple"))]
    dark: Option<bool>,
    /// What's said to X11's window manager beside winit.
    #[cfg(all(unix, not(target_vendor = "apple")))]
    x11: crate::x11::X11,
    /// Windows' keyboard layout, told when it changes (decision 23).
    #[cfg(windows)]
    layouts: crate::windows_layout::Layouts,
    /// A Windows key the keyboard grab took is down (Windows, and so
    /// winit, never saw it): Meta is held for the session.
    #[cfg(windows)]
    meta_grabbed: bool,
    /// The X display's clipboard, if winit is on one.
    #[cfg(all(unix, not(target_vendor = "apple")))]
    clipboard: Option<crate::x11_clipboard::Clipboard>,
    /// Windows' clipboard.
    #[cfg(windows)]
    clipboard: Option<crate::windows_clipboard::Clipboard>,
    /// Windows' drags: the session's run there, and its windows are drop
    /// targets of ours.
    #[cfg(windows)]
    drags: Option<crate::windows_drag::Drags>,
}

/// Shrinks and centres a new window not wholly inside its monitor's work
/// area (`fit`), before it's shown.
fn keep_on_screen(window: &Window) {
    let Some(monitor) = window.current_monitor() else { return };
    let scale = window.scale_factor();
    let logical = |x: f64| x / scale;
    #[cfg(windows)]
    let area = crate::windows::work_area(window);
    #[cfg(not(windows))]
    let area = None::<(i32, i32, i32, i32)>;
    let area = match area {
        Some((x, y, w, h)) => crate::fit::Area {
            x: logical(f64::from(x)),
            y: logical(f64::from(y)),
            width: logical(f64::from(w)),
            height: logical(f64::from(h)),
        },
        None => {
            let (at, size) = (monitor.position(), monitor.size());
            crate::fit::Area::share_of(crate::fit::Area {
                x: logical(f64::from(at.x)),
                y: logical(f64::from(at.y)),
                width: logical(f64::from(size.width)),
                height: logical(f64::from(size.height)),
            })
        }
    };
    let Ok(at) = window.outer_position() else { return };
    let (outer, inner) = (window.outer_size(), window.inner_size());
    let outer = crate::fit::Area {
        x: logical(f64::from(at.x)),
        y: logical(f64::from(at.y)),
        width: logical(f64::from(outer.width)),
        height: logical(f64::from(outer.height)),
    };
    if let Some(((w, h), (x, y))) = crate::fit::fit(outer, (logical(f64::from(inner.width)), logical(f64::from(inner.height))), area) {
        tracing::debug!(width = w, height = h, x, y, "a new window kept on its monitor");
        let _ = window.request_inner_size(LogicalSize::new(w, h));
        window.set_outer_position(LogicalPosition::new(x, y));
    }
}

impl App {
    fn send(&self, event: UiEvent) {
        let _ = self.ui.send(event);
    }

    /// Tells the session the desktop's light or dark when it's new (for a
    /// theme that follows the device).
    #[cfg(any(windows, target_vendor = "apple"))]
    fn appearance(&mut self, theme: Option<winit::window::Theme>) {
        let dark = theme.map(|t| t == winit::window::Theme::Dark);
        if let Some(dark) = dark.filter(|_| dark != self.dark) {
            self.dark = Some(dark);
            self.send(UiEvent::Appearance { dark });
        }
    }

    /// The session's drag runs on the X display: the pointer is the drag's.
    #[cfg(all(unix, not(target_vendor = "apple")))]
    fn dragging(&self) -> bool {
        self.clipboard.as_ref().is_some_and(|c| c.dragging())
    }

    fn native(&self, id: WindowId) -> Option<&Native> {
        self.by_remote.get(&id).and_then(|n| self.windows.get(n))
    }

    /// The toplevel a window belongs to, through its popups' parents.
    fn root(&self, mut id: WindowId) -> WindowId {
        while let Some(n) = self.native(id).filter(|n| n.placed.is_some()) {
            id = n.parent;
        }
        id
    }

    /// Where a popup goes: placed against its parent's monitor, in its
    /// parent's logical pixels, and the screen position that is (None when
    /// the platform won't say where windows are: winit on Wayland).
    fn place(&self, parent: WindowId, rules: &Positioner) -> Option<(Rect, LogicalPosition<f64>)> {
        let parent = self.native(parent)?;
        let scale = parent.window.scale_factor();
        let size = parent.window.inner_size().to_logical::<f64>(scale);
        let origin = parent.window.inner_position().ok().map(|p| p.to_logical::<f64>(scale));
        let space = match (origin, parent.window.current_monitor()) {
            (Some(o), Some(m)) => {
                let (at, size) = (m.position().to_logical::<f64>(scale), m.size().to_logical::<f64>(scale));
                Rect { x: at.x - o.x, y: at.y - o.y, width: size.width, height: size.height }
            }
            _ => Rect { x: 0.0, y: 0.0, width: size.width, height: size.height },
        };
        let rect = pw_viewer_sdk::place::place(rules, space);
        let o = origin.unwrap_or_default();
        tracing::debug!(?rect, x = o.x + rect.x, y = o.y + rect.y, "popup placed on the screen");
        Some((rect, LogicalPosition::new(o.x + rect.x, o.y + rect.y)))
    }

    fn add(&mut self, event_loop: &ActiveEventLoop, new: NewNative) {
        // Announced again after a reconnect: the window it was stays.
        if let Some(native) = self.by_remote.get(&new.id).and_then(|n| self.windows.get_mut(n)) {
            native.window.set_title(&new.title);
            native.title = new.title;
            native.tree = pw_a11y::Tree::default();
            let _ = native.window.request_inner_size(LogicalSize::new(new.width, new.height));
            return;
        }
        // Invisible until AccessKit's adapter is attached (it must come first).
        // Transparent (on X11 a 32-bit visual), as a window may have
        // transparent parts, a menu's rounded corners; an opaque picture is
        // painted opaque (paint).
        let mut attrs = Window::default_attributes()
            .with_title(new.title.clone())
            .with_inner_size(LogicalSize::new(new.width, new.height))
            .with_transparent(true)
            .with_visible(false);
        let placed = new.positioner.as_ref().filter(|_| new.is_popup()).and_then(|rules| self.place(new.parent, rules));
        if let Some((rect, at)) = placed {
            attrs = attrs.with_decorations(false).with_position(at).with_inner_size(LogicalSize::new(rect.width, rect.height));
            #[cfg(all(unix, not(target_vendor = "apple")))]
            {
                use winit::platform::x11::{WindowAttributesExtX11, WindowType};
                let kind = if new.grab { WindowType::PopupMenu } else { WindowType::Tooltip };
                attrs = attrs.with_override_redirect(true).with_x11_window_type(vec![kind]);
            }
        }
        // A dialog: its window's (below, once it exists), of the dialog type.
        let dialog_of = (placed.is_none() && new.parent != 0).then(|| self.root(new.parent)).filter(|&p| self.native(p).is_some());
        #[cfg(all(unix, not(target_vendor = "apple")))]
        if dialog_of.is_some() {
            use winit::platform::x11::{WindowAttributesExtX11, WindowType};
            attrs = attrs.with_x11_window_type(vec![WindowType::Dialog]);
        }
        // The app's id, so the local window manager's rules match it as if it ran here.
        #[cfg(all(unix, not(target_vendor = "apple")))]
        if !new.app_id.is_empty() {
            use winit::platform::x11::WindowAttributesExtX11;
            attrs = WindowAttributesExtX11::with_name(attrs, new.app_id.clone(), new.app_id.clone());
            attrs = winit::platform::wayland::WindowAttributesExtWayland::with_name(attrs, new.app_id.clone(), new.app_id.clone());
        }
        // On Windows popups and dialogs are owned by their window: kept
        // above it, minimised with it and off the taskbar; tooltips don't
        // take the keys.
        #[cfg(windows)]
        {
            use winit::platform::windows::WindowAttributesExtWindows;
            let owner = match placed {
                Some(_) => Some(new.parent),
                None => dialog_of,
            };
            if let Some(hwnd) = owner.and_then(|o| self.native(o)).and_then(|n| crate::windows::hwnd(&n.window)) {
                attrs = attrs.with_owner_window(hwnd).with_skip_taskbar(true);
            }
            if placed.is_some() && !new.grab {
                attrs = attrs.with_active(false);
            }
            // Its drop target is ours (windows_drag), not winit's (files only).
            attrs = attrs.with_drag_and_drop(false);
        }
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Rc::new(w),
            Err(e) => return tracing::error!(error = %e, "creating a window"),
        };
        // Kept on its monitor: a size the session kept from a bigger or
        // less scaled screen, or where the desktop put it, may run off.
        if placed.is_none() {
            keep_on_screen(&window);
        }
        let accesskit = accesskit_winit::Adapter::with_event_loop_proxy(event_loop, &window, self.proxy.clone());
        // On the taskbar with its app's other windows, before it shows; a
        // drop target for the session's window.
        #[cfg(windows)]
        if let Some(hwnd) = crate::windows::hwnd(&window) {
            crate::windows_taskbar::group(hwnd, &new.app_id);
            if let Some(d) = &self.drags {
                d.add(hwnd, new.id);
            }
        }
        #[cfg(all(unix, not(target_vendor = "apple")))]
        if let Some(parent) = dialog_of.and_then(|p| self.native(p)).map(|n| n.window.clone()) {
            self.x11.transient_for(&window, &parent);
        }
        #[cfg(not(any(all(unix, not(target_vendor = "apple")), windows)))]
        let _ = dialog_of;
        #[cfg(any(windows, target_vendor = "apple"))]
        self.appearance(window.theme());
        // The device's input method composes for the session (decision 23).
        window.set_ime_allowed(true);
        window.set_visible(true);
        let context = match &self.context {
            Some(c) => c,
            None => match softbuffer::Context::new(window.clone()) {
                Ok(c) => self.context.insert(c),
                Err(e) => return tracing::error!(error = %e, "starting softbuffer"),
            },
        };
        let surface = match softbuffer::Surface::new(context, window.clone()) {
            Ok(s) => s,
            Err(e) => return tracing::error!(error = %e, "making a surface"),
        };
        if let Some((rect, _)) = placed {
            self.send(UiEvent::PopupPlaced { window: new.id, geometry: rect, rules: new.rules });
            if new.grab {
                self.menus.push(new.id);
            }
        }
        // A drop target on an X display.
        #[cfg(all(unix, not(target_vendor = "apple")))]
        if let (Some(c), Some(xid)) = (&self.clipboard, crate::x11::id(&window)) {
            c.window(xid, Some((new.id, window.scale_factor())));
        }
        self.by_remote.insert(new.id, window.id());
        self.windows.insert(
            window.id(),
            Native {
                remote: new.id,
                window,
                surface,
                parent: new.parent,
                placed,
                shown: None,
                drawn: false,
                title: new.title,
                accesskit,
                tree: pw_a11y::Tree::default(),
                grafts: None,
                announcer: Default::default(),
                flash_until: None,
                cursor: None,
            },
        );
    }

    /// Popups move with their windows, staying where their apps were told
    /// they are (as a desktop's own popups do): from a window the window
    /// manager placed only after its popup was made (one open as the viewer
    /// attaches), or one moved since. winit says nothing of either on some
    /// window managers (GNOME's), but their X events wake the loop, so this
    /// runs once they're over; it asks where windows are only while popups
    /// are open.
    fn follow_parents(&mut self) {
        for native in self.windows.values() {
            let Some((rect, at)) = native.placed else { continue };
            let Some(parent) = self.native(native.parent) else { continue };
            let Ok(origin) = parent.window.inner_position() else { continue };
            let origin = origin.to_logical::<f64>(parent.window.scale_factor());
            let now = LogicalPosition::new(origin.x + rect.x, origin.y + rect.y);
            if now != at {
                tracing::debug!(window = native.remote, x = now.x, y = now.y, "popup moved with its window");
                native.window.set_outer_position(now);
                self.moved.push((native.remote, now));
            }
        }
        for (id, now) in self.moved.drain(..) {
            if let Some(native) = self.by_remote.get(&id).and_then(|n| self.windows.get_mut(n)) {
                native.placed = native.placed.map(|(rect, _)| (rect, now));
            }
        }
    }

    /// Dismisses the menus that aren't `keep` or one of its parents (all of
    /// them for `keep` 0) and belong to `root` (any for 0).
    fn dismiss_menus(&self, keep: WindowId, root: WindowId) {
        let mut kept = Vec::new();
        let mut id = keep;
        while id != 0 {
            kept.push(id);
            id = self.native(id).filter(|n| n.placed.is_some()).map_or(0, |n| n.parent);
        }
        for &menu in self.menus.iter().rev() {
            if !kept.contains(&menu) && (root == 0 || self.root(menu) == root) {
                tracing::debug!(menu, keep, root, "menu dismissed");
                self.send(UiEvent::Close { window: menu });
            }
        }
    }

    /// Shows a window's cursor: at the large-cursor size if one is set.
    fn apply_cursor(&mut self, event_loop: &ActiveEventLoop, id: WindowId) {
        let Some(native) = self.by_remote.get(&id).and_then(|n| self.windows.get(n)) else { return };
        let Some(cursor) = native.cursor.clone() else { return };
        let cursor = cursor::sized(&cursor, self.cursor_size, native.window.scale_factor(), &mut self.themed);
        let look = cursor::look(&cursor);
        match &look {
            cursor::Look::Picture { width, height, .. } => tracing::debug!(window = id, width, height, "cursor picture"),
            other => tracing::debug!(window = id, look = ?other, "cursor"),
        }
        let Some(native) = self.native(id) else { return };
        match look {
            cursor::Look::Hidden => native.window.set_cursor_visible(false),
            cursor::Look::Shape(icon) => {
                native.window.set_cursor_visible(true);
                native.window.set_cursor(icon);
            }
            cursor::Look::Picture { rgba, width, height, hotspot } => {
                match winit::window::CustomCursor::from_rgba(rgba, width, height, hotspot.0, hotspot.1) {
                    Ok(source) => {
                        native.window.set_cursor_visible(true);
                        native.window.set_cursor(event_loop.create_custom_cursor(source));
                    }
                    Err(e) => tracing::debug!(error = %e, "a cursor picture winit refused"),
                }
            }
        }
    }

    fn redraw(native: &mut Native, fonts: &echo::Fonts, columns: &mut Vec<Option<usize>>) {
        // Nothing new: the compositor still shows the last buffer.
        if native.drawn && native.shown.is_none() {
            return;
        }
        let size = native.window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else { return };
        if native.surface.resize(w, h).is_err() {
            return;
        }
        let Ok(mut buffer) = native.surface.buffer_mut() else { return };
        let (bw, bh) = (size.width as usize, size.height as usize);
        // Painted through the flash's filter while a visual alert shows.
        let flashing = native.flash_until.is_some();
        let base = native.shown.as_ref().and_then(|s| s.filter);
        if let Some(s) = native.shown.as_mut().filter(|_| flashing) {
            s.filter = Some(pw_viewer_sdk::visual::flashed(base));
        }
        paint::paint(&mut buffer, bw, bh, native.window.scale_factor(), native.shown.as_ref(), fonts, columns);
        if let Some(s) = native.shown.as_mut() {
            s.filter = base;
        }
        match buffer.present() {
            Ok(()) => {
                native.drawn = true;
                // Let the SDK have the picture back (kept while a flash
                // shows, to paint it plainly after).
                if !flashing {
                    native.shown = None;
                }
            }
            Err(e) => tracing::warn!(error = %e, "presenting"),
        }
    }

    /// The window grabs the keyboard while it's in front, or no longer.
    #[cfg(windows)]
    fn grab(&mut self, id: WindowId, on: bool) {
        if let Some(hwnd) = self.native(id).and_then(|n| crate::windows::hwnd(&n.window)) {
            crate::windows_grab::set(&self.proxy, hwnd, on);
        }
    }

    /// A key the grab took from Windows, for the window it was pressed in.
    #[cfg(windows)]
    fn grabbed_key(&mut self, key: crate::windows_grab::Grabbed) {
        use winit::platform::scancode::PhysicalKeyExtScancode;
        if key.is_meta() {
            self.meta_grabbed = key.pressed;
        }
        let window = self.windows.values().find(|n| crate::windows::hwnd(&n.window) == Some(key.hwnd)).map(|n| n.remote);
        let (Some(window), PhysicalKey::Code(code)) = (window, PhysicalKey::from_scancode(key.scan)) else { return };
        let root = self.root(window);
        let window = self.menus.iter().rev().copied().find(|&m| self.root(m) == root).unwrap_or(window);
        self.key_events(window, code_name(code), key.key().to_string(), key.pressed, key.repeat, self.modifiers(), None);
    }

    /// The window's menu bar, as Windows' own; its client area kept the
    /// size it was as the bar comes or goes.
    #[cfg(windows)]
    fn menu_bar(&mut self, id: WindowId, menu: &pw_proto::common::Menu) {
        let Some(native) = self.native(id) else { return };
        let Some(hwnd) = crate::windows::hwnd(&native.window) else { return };
        let size = native.window.inner_size();
        if crate::windows_menu::set_bar(&self.ui, hwnd, id, menu) {
            let _ = native.window.request_inner_size(size);
        }
    }

    /// Elsewhere winit's desktops have no menu bars of their own (macOS's is
    /// the program's, not yet the window's): not drawn.
    #[cfg(not(windows))]
    fn menu_bar(&mut self, _id: WindowId, _menu: &pw_proto::common::Menu) {}

    /// The window's icon as the desktop shows a window's: on Windows its
    /// small icon (the title bar, at 16 logical pixels) and big one (the
    /// taskbar and Alt+Tab, at 32); on X11 the biggest (`_NET_WM_ICON`,
    /// which desktops scale). No pictures: the program's own again.
    fn icon(&mut self, id: WindowId, icon: &pw_proto::common::Icon) {
        let Some(native) = self.native(id) else { return };
        let scale = native.window.scale_factor();
        let at = |side: f64| crate::icon::nearest(icon, side * scale).and_then(crate::icon::to_winit);
        #[cfg(windows)]
        {
            use winit::platform::windows::WindowExtWindows;
            native.window.set_window_icon(at(16.0));
            native.window.set_taskbar_icon(at(32.0));
        }
        #[cfg(not(windows))]
        native.window.set_window_icon(at(f64::from(pw_proto::records::MAX_ICON_SIDE)));
    }

    /// A menu the window's app shows, as Windows' own, run until chosen from
    /// or dismissed, and the answer sent.
    #[cfg(windows)]
    fn show_menu(&mut self, id: WindowId, menu: u32, items: &pw_proto::common::Menu, anchor: pw_proto::common::Rect) {
        let shown = self.native(id).and_then(|n| crate::windows::hwnd(&n.window).map(|h| (h, n.window.scale_factor())));
        let item = shown.map_or(0, |(hwnd, scale)| crate::windows_menu::show(hwnd, items, anchor, scale));
        self.send(UiEvent::MenuChoice { window: id, menu, item });
    }

    /// Not drawn elsewhere yet: answered as dismissed, so the app isn't
    /// left waiting.
    #[cfg(not(windows))]
    fn show_menu(&mut self, id: WindowId, menu: u32, _items: &pw_proto::common::Menu, _anchor: pw_proto::common::Rect) {
        self.send(UiEvent::MenuChoice { window: id, menu, item: 0 });
    }

    fn modifiers(&self) -> pw_proto::common::Modifiers {
        let m = self.modifiers;
        #[cfg(windows)]
        let meta = m.super_key() || self.meta_grabbed;
        #[cfg(not(windows))]
        let meta = m.super_key();
        keys::modifiers(m.shift_key(), m.control_key(), m.alt_key(), meta)
    }

    fn key(&self, window: WindowId, key: WinitKey) {
        // A toplevel's keys go to its newest menu (override-redirect popups never have the keyboard).
        let root = self.root(window);
        let window = self.menus.iter().rev().copied().find(|&m| self.root(m) == root).unwrap_or(window);
        let pressed = key.state == ElementState::Pressed;
        let PhysicalKey::Code(code) = key.physical_key else {
            // No key, only text (Windows' VK_PACKET: typing tools, remote
            // desktops' Unicode): the text alone.
            if let Some(text) = key.text.as_deref().filter(|t| pressed && !self.composing && !t.chars().any(char::is_control)) {
                self.send(UiEvent::Input { window, event: InputEvent::Text(TextEdit::commit(0, text)) });
            }
            return;
        };
        // winit's names are W3C's, but for the space bar (W3C's key is " ")
        // and Super (W3C's Meta).
        // A key the layout gives nothing with these modifiers (Ctrl+Alt+A on
        // a US layout) is its key without them, as browsers have it.
        let logical = match (&key.logical_key, key.key_without_modifiers()) {
            (Key::Named(NamedKey::Space), _) => " ".to_string(),
            (Key::Named(NamedKey::Super), _) => "Meta".to_string(),
            (Key::Character(s), _) => s.to_string(),
            (Key::Named(n), _) => format!("{n:?}"),
            (Key::Dead(_), _) => "Dead".to_string(),
            (_, Key::Character(s)) => s.to_string(),
            _ => "Unidentified".to_string(),
        };
        // The text with every modifier applied: winit's `text` ignores
        // Control, so Ctrl+C typed "c" (control characters aren't text).
        // Alt alone types nothing but on macOS, whose Option types; both
        // together are Windows' AltGr, which types. Meta (Super, the
        // Windows key, Command) never types: its keys are shortcuts.
        let m = self.modifiers();
        let alt_alone = m.contains(pw_proto::common::Modifiers::ALT)
            && !m.contains(pw_proto::common::Modifiers::CONTROL)
            && !cfg!(target_vendor = "apple");
        let shortcut = alt_alone || m.contains(pw_proto::common::Modifiers::META);
        let text = key.text_with_all_modifiers().filter(|_| !shortcut);
        self.key_events(window, code_name(code), logical, pressed, key.repeat, m, text);
    }

    /// The X display's or Windows' keyboard layout to the session, if it
    /// changed.
    #[cfg(any(all(unix, not(target_vendor = "apple")), windows))]
    fn tell_layout(&mut self) {
        #[cfg(windows)]
        let table = self.layouts.changed();
        #[cfg(not(windows))]
        let table = self.x11.layout_changed();
        if let Some(table) = table {
            tracing::debug!(keys = table.keys.len(), "the device's keyboard layout");
            self.send(UiEvent::KeyboardLayout(table));
        }
    }

    /// A key's events for the session, from `window`.
    #[allow(clippy::too_many_arguments)]
    fn key_events(
        &self,
        window: WindowId,
        code: String,
        logical: String,
        pressed: bool,
        repeat: bool,
        m: pw_proto::common::Modifiers,
        text: Option<&str>,
    ) {
        for event in keys::events(code, logical, pressed, repeat, m, text) {
            // On a Mac, Command is the session's Ctrl (and Control its
            // Super), as people's shortcuts there are Command's; a setting
            // to leave it be comes with a macOS viewer.
            #[cfg(target_os = "macos")]
            let event = pw_viewer_sdk::keys::command_as_control(event);
            let mut event = event;
            // While the input method composes, its keys type nothing.
            match &mut event {
                InputEvent::Key(k) if self.composing => k.composing = true,
                InputEvent::Text(_) if self.composing => continue,
                _ => {}
            }
            self.send(UiEvent::Input { window, event });
        }
    }

    /// The device's input method: its composition shown in the app as
    /// preedit, its result committed (decision 23).
    fn ime(&mut self, window: WindowId, ime: Ime) {
        let edit = match ime {
            Ime::Preedit(text, cursor) => {
                let was = std::mem::replace(&mut self.composing, !text.is_empty());
                if text.is_empty() && !was {
                    return;
                }
                // winit's cursor is a byte offset; the protocol's counts characters.
                let cursor = cursor.map_or(text.chars().count(), |(at, _)| text[..at.min(text.len())].chars().count());
                TextEdit::Preedit { revision: 0, text, cursor: cursor as u32, segments: Vec::new() }
            }
            Ime::Commit(text) => {
                self.composing = false;
                TextEdit::commit(0, text)
            }
            Ime::Disabled if self.composing => {
                self.composing = false;
                TextEdit::Preedit { revision: 0, text: String::new(), cursor: 0, segments: Vec::new() }
            }
            Ime::Enabled | Ime::Disabled => return,
        };
        let root = self.root(window);
        let window = self.menus.iter().rev().copied().find(|&m| self.root(m) == root).unwrap_or(window);
        self.send(UiEvent::Input { window, event: InputEvent::Text(edit) });
    }

    fn accessibility(&mut self, id: NativeId, request: A11yRequest) {
        let Some(native) = self.windows.get_mut(&id) else { return };
        match request {
            A11yRequest::InitialTree => {
                let scale = native.window.scale_factor();
                let (tree, title, announcer) = (&native.tree, &native.title, &native.announcer);
                match &native.grafts {
                    Some(grafts) => {
                        for u in grafts.full(title, announcer, scale) {
                            native.accesskit.update_if_active(|| u);
                        }
                    }
                    None => native.accesskit.update_if_active(|| a11y::full(tree, title, announcer, scale)),
                }
                if !self.screen_reader {
                    self.screen_reader = true;
                    self.send(UiEvent::ScreenReader { active: true });
                }
            }
            A11yRequest::Action(request) => {
                // In desktop mode, for the window whose subtree it's in.
                let target = match &native.grafts {
                    Some(grafts) if request.target_tree != accesskit::TreeId::ROOT => grafts.action(&request),
                    _ => a11y::action(&request).map(|a| (native.remote, a)),
                };
                if let Some((window, action)) = target {
                    self.send(UiEvent::A11yAction { window, action });
                }
            }
            A11yRequest::Deactivated => {
                if self.screen_reader {
                    self.screen_reader = false;
                    self.send(UiEvent::ScreenReader { active: false });
                }
            }
        }
    }
}

impl ApplicationHandler<Command> for App {
    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {}

    /// winit gives dropped files one at a time: the batch is complete now.
    /// Flashes that are over are painted plainly; the loop wakes for the next.
    /// A toplevel that lost the keyboard and hasn't it back: its menus close.
    /// Popups follow their windows.
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.files.flush(|e| drop(self.ui.send(e)));
        self.follow_parents();
        let now = Instant::now();
        let mut next = None;
        match self.unfocused {
            Some((window, t)) if t <= now => {
                self.unfocused = None;
                self.dismiss_menus(0, window);
            }
            Some((_, t)) => next = Some(t),
            None => {}
        }
        for native in self.windows.values_mut() {
            match native.flash_until {
                Some(t) if t <= now => {
                    native.flash_until = None;
                    native.window.request_redraw();
                }
                Some(t) => next = Some(next.map_or(t, |n: Instant| n.min(t))),
                None => {}
            }
        }
        event_loop.set_control_flow(next.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, command: Command) {
        match command {
            Command::Add(new) => self.add(event_loop, new),
            Command::Cursor(id, cursor) => {
                let Some(native) = self.by_remote.get(&id).and_then(|n| self.windows.get_mut(n)) else { return };
                native.cursor = Some(cursor);
                self.apply_cursor(event_loop, id);
            }
            Command::CursorSize(size) => {
                self.cursor_size = size;
                let ids: Vec<WindowId> = self.windows.values().filter(|n| n.cursor.is_some()).map(|n| n.remote).collect();
                for id in ids {
                    self.apply_cursor(event_loop, id);
                }
            }
            // A popup's new rules: placed again and moved there.
            Command::Reposition(id, positioner, rules) => {
                let Some(parent) = self.native(id).filter(|n| n.placed.is_some()).map(|n| n.parent) else { return };
                let Some((rect, at)) = self.place(parent, &positioner) else { return };
                let native = self.by_remote.get(&id).and_then(|n| self.windows.get_mut(n)).expect("found");
                native.placed = Some((rect, at));
                native.window.set_outer_position(at);
                let _ = native.window.request_inner_size(LogicalSize::new(rect.width, rect.height));
                self.send(UiEvent::PopupPlaced { window: id, geometry: rect, rules });
            }
            Command::Remove(id) => {
                #[cfg(windows)]
                self.grab(id, false);
                self.menus.retain(|&m| m != id);
                if let Some(native) = self.by_remote.remove(&id).and_then(|n| self.windows.remove(&n)) {
                    #[cfg(all(unix, not(target_vendor = "apple")))]
                    if let (Some(c), Some(xid)) = (&self.clipboard, crate::x11::id(&native.window)) {
                        c.window(xid, None);
                    }
                    #[cfg(windows)]
                    if let (Some(d), Some(hwnd)) = (&self.drags, crate::windows::hwnd(&native.window)) {
                        d.remove(hwnd);
                    }
                    drop(native);
                }
            }
            Command::State(id, state, on) => {
                use pw_proto::common::WindowState as S;
                if let Some(native) = self.by_remote.get(&id).and_then(|n| self.windows.get(n)) {
                    match state {
                        S::Fullscreen => native.window.set_fullscreen(on.then_some(winit::window::Fullscreen::Borderless(None))),
                        S::Maximized => native.window.set_maximized(on),
                        S::Minimized if on => native.window.set_minimized(true),
                        S::Minimized | S::None => {}
                    }
                }
            }
            Command::Fullscreen(id) => {
                if let Some(native) = self.by_remote.get(&id).and_then(|n| self.windows.get(n)) {
                    native.window.set_fullscreen(Some(winit::window::Fullscreen::Borderless(None)));
                }
                // The keyboard grab, as on Wayland: while it's in front, the
                // desktop's own shortcuts reach the session.
                #[cfg(windows)]
                self.grab(id, true);
            }
            #[cfg(windows)]
            Command::Grab(id, on) => self.grab(id, on),
            #[cfg(windows)]
            Command::GrabbedKey(key) => self.grabbed_key(key),
            Command::MenuBar(id, menu) => self.menu_bar(id, &menu),
            Command::Icon(id, icon) => self.icon(id, &icon),
            // The input method's candidates by the caret.
            Command::TextField(id, field) => {
                if let (Some(native), Some(r)) = (self.native(id), field.and_then(|f| f.caret?.rect)) {
                    native.window.set_ime_cursor_area(
                        winit::dpi::LogicalPosition::new(r.x, r.y),
                        winit::dpi::LogicalSize::new(r.width.max(1.0), r.height.max(1.0)),
                    );
                }
            }
            Command::ShowMenu(id, menu, items, anchor) => self.show_menu(id, menu, &items, anchor),
            Command::Title(id, title) => {
                if let Some(native) = self.by_remote.get(&id).and_then(|n| self.windows.get_mut(n)) {
                    native.window.set_title(&title);
                    native.title = title;
                }
            }
            Command::A11y(id, update) => {
                if let Some(native) = self.by_remote.get(&id).and_then(|n| self.windows.get_mut(n)) {
                    // The core checked it; apply to the copy AccessKit is served from.
                    if native.tree.apply(&update).is_ok() {
                        let scale = native.window.scale_factor();
                        let (tree, title, announcer) = (&native.tree, &native.title, &native.announcer);
                        native.accesskit.update_if_active(|| a11y::incremental(tree, &update, title, announcer, scale));
                    }
                }
            }
            Command::GraftA11y(canvas, window, update) => {
                if let Some(native) = self.by_remote.get(&canvas).and_then(|n| self.windows.get_mut(n)) {
                    let scale = native.window.scale_factor();
                    let grafts = native.grafts.get_or_insert_default();
                    for u in grafts.update(window, &update, &native.title, &native.announcer, scale) {
                        native.accesskit.update_if_active(|| u);
                    }
                }
            }
            Command::GraftPlaces(canvas, places, focus) => {
                if let Some(native) = self.by_remote.get(&canvas).and_then(|n| self.windows.get_mut(n)) {
                    let scale = native.window.scale_factor();
                    let grafts = native.grafts.get_or_insert_default();
                    for u in grafts.place(places, focus, &native.title, &native.announcer, scale) {
                        native.accesskit.update_if_active(|| u);
                    }
                }
            }
            Command::GraftGone(canvas, window) => {
                if let Some(grafts) = self.by_remote.get(&canvas).and_then(|n| self.windows.get_mut(n)).and_then(|n| n.grafts.as_mut()) {
                    grafts.remove(window);
                }
            }
            Command::Announce(id, text, assertive) => {
                if let Some(native) = self.by_remote.get(&id).and_then(|n| self.windows.get_mut(n)) {
                    native.announcer.say(&text, assertive);
                    let (tree, announcer) = (&native.tree, &native.announcer);
                    native.accesskit.update_if_active(|| a11y::announcement(tree, announcer));
                }
            }
            // winit has no system bell; visual alerts still flash.
            Command::Bell(id) => tracing::debug!(window = id, "a bell (no bell here)"),
            Command::Flash(id) => {
                if let Some(native) = self.by_remote.get(&id).and_then(|n| self.windows.get_mut(n)) {
                    native.flash_until = Some(Instant::now() + Duration::from_millis(pw_viewer_sdk::visual::FLASH_MS));
                }
            }
            Command::Attention(id) => {
                if let Some(native) = self.by_remote.get(&id).and_then(|n| self.windows.get(n)) {
                    native.window.request_user_attention(Some(winit::window::UserAttentionType::Informational));
                }
            }
            // winit takes a token only as a window is made: focus as it can.
            Command::Activate(id, _token) => {
                if let Some(native) = self.by_remote.get(&id).and_then(|n| self.windows.get(n)) {
                    native.window.focus_window();
                }
            }
            Command::AccessKit(event) => {
                let request = match event.window_event {
                    accesskit_winit::WindowEvent::InitialTreeRequested => A11yRequest::InitialTree,
                    accesskit_winit::WindowEvent::ActionRequested(request) => A11yRequest::Action(request),
                    accesskit_winit::WindowEvent::AccessibilityDeactivated => A11yRequest::Deactivated,
                };
                self.accessibility(event.window_id, request);
            }
            // The clipboard's, primary selection's and a drag's: the X
            // display's (asked only when there's one, or for a drag:
            // DesktopPresenter::clipboard_request).
            #[cfg(all(unix, not(target_vendor = "apple")))]
            Command::ClipboardRequest(request, selection, mime) if self.clipboard.is_some() => {
                if let Some(c) = &self.clipboard {
                    c.request(request, selection, mime);
                }
            }
            // Windows' clipboard; a drag's reads are the files dragged in.
            #[cfg(windows)]
            Command::ClipboardRequest(request, selection, mime)
                if selection != pw_proto::common::Selection::Drag && self.clipboard.is_some() =>
            {
                if let Some(c) = &self.clipboard {
                    c.request(request, selection, mime);
                }
            }
            // A drag's reads on Windows: what a Windows program dropped.
            #[cfg(windows)]
            Command::ClipboardRequest(request, pw_proto::common::Selection::Drag, mime) if self.drags.is_some() => {
                let data = self.drags.as_ref().and_then(|d| d.read(&mime)).map(bytes::Bytes::from);
                self.send(UiEvent::ClipboardData { request, data });
            }
            // A drag's reads elsewhere: the files dragged in.
            Command::ClipboardRequest(request, pw_proto::common::Selection::Drag, mime) => {
                let data = match self.files.dropped_paths() {
                    Some(paths) if mime == pw_proto::records::FILE_LIST => self.offered.offer(paths),
                    _ => self.files.read(&mime).map(bytes::Bytes::from),
                };
                self.send(UiEvent::ClipboardData { request, data });
            }
            #[cfg(any(all(unix, not(target_vendor = "apple")), windows))]
            Command::ClipboardOffered(selection, types) => {
                if let Some(c) = &self.clipboard {
                    c.offered(selection, types);
                }
            }
            // The session's drag's data, read before Windows runs it; on
            // Windows its drag runs here then, in Windows' modal loop.
            #[cfg(windows)]
            Command::ClipboardContents(request, data) if request >= crate::windows_drag::FIRST_REQUEST => {
                if let Some(d) = &self.drags {
                    let hwnd_of = |id| self.native(id).and_then(|n| crate::windows::hwnd(&n.window));
                    d.contents(request, data, hwnd_of);
                }
            }
            #[cfg(any(all(unix, not(target_vendor = "apple")), windows))]
            Command::ClipboardContents(request, data) => {
                if let Some(c) = &self.clipboard {
                    c.contents(request, data);
                }
            }
            #[cfg(all(unix, not(target_vendor = "apple")))]
            Command::DragStarted(window, types, actions, icon) => match &self.clipboard {
                Some(c) => c.drag_start(window, types, actions, icon),
                None => self.send(UiEvent::DragDone { action: 0 }),
            },
            #[cfg(windows)]
            Command::DragStarted(window, types, actions, icon) => match &self.drags {
                Some(d) => d.start_drag(window, &types, actions, icon),
                None => self.send(UiEvent::DragDone { action: 0 }),
            },
            #[cfg(not(any(all(unix, not(target_vendor = "apple")), windows)))]
            Command::DragStarted(..) => self.send(UiEvent::DragDone { action: 0 }),
            Command::DragStatus(window, accepted, action, finished) => {
                if finished {
                    self.files.finished(window);
                }
                #[cfg(all(unix, not(target_vendor = "apple")))]
                if let Some(c) = &self.clipboard {
                    c.drag_status(window, accepted, action, finished);
                }
                #[cfg(not(all(unix, not(target_vendor = "apple"))))]
                let _ = (accepted, action);
            }
            // winit has no keyboard grab (Windows' is this backend's own):
            // the desktop keeps its shortcuts.
            #[cfg(not(windows))]
            Command::Grab(..) => {}
            Command::Constrain(..) | Command::Accessibility(..) => {}
            // No clipboard here (none on macOS yet, or no X clipboard):
            // the session's isn't carried to the device.
            Command::ClipboardRequest(request, ..) => self.send(UiEvent::ClipboardData { request, data: None }),
            #[cfg(not(any(all(unix, not(target_vendor = "apple")), windows)))]
            Command::ClipboardOffered(..) | Command::ClipboardContents(..) => {}
            Command::Present(id, shown) => {
                if let Some(native) = self.by_remote.get(&id).and_then(|n| self.windows.get_mut(n)) {
                    native.shown = Some(shown);
                    native.window.request_redraw();
                }
            }
            Command::Quit => event_loop.exit(),
        }
    }

    fn window_event(&mut self, _event_loop: &ActiveEventLoop, id: NativeId, event: WindowEvent) {
        let Some(native) = self.windows.get_mut(&id) else { return };
        native.accesskit.process_event(&native.window, &event);
        let (remote, scale, popup) = (native.remote, native.window.scale_factor(), native.placed.is_some());
        let logical = |p: PhysicalPosition<f64>| (p.x / scale, p.y / scale);
        match event {
            WindowEvent::RedrawRequested => Self::redraw(native, &self.fonts, &mut self.columns),
            WindowEvent::CloseRequested => self.send(UiEvent::Close { window: remote }),
            // Minimized or covered (where the platform says): the host sends it no frames.
            WindowEvent::Occluded(occluded) => self.send(UiEvent::WindowShown { window: remote, shown: !occluded }),
            // A popup's size is its positioner's (placed above). A new
            // scale comes as a resize too, and goes with it (draft 35).
            WindowEvent::Resized(size) if !popup => {
                let (w, h) = ((f64::from(size.width) / scale).round() as u32, (f64::from(size.height) / scale).round() as u32);
                if w > 0 && h > 0 {
                    let states = self.windows.get(&id).map_or_else(Default::default, |n| pw_proto::common::WindowStates {
                        fullscreen: n.window.fullscreen().is_some(),
                        maximized: n.window.is_maximized(),
                    });
                    self.send(UiEvent::Resize { window: remote, width: w, height: h, scale, states });
                }
            }
            WindowEvent::Focused(true) => {
                tracing::debug!(window = remote, "focused");
                #[cfg(any(all(unix, not(target_vendor = "apple")), windows))]
                self.tell_layout();
                self.focus.set(Some(remote));
                if self.unfocused.is_some_and(|(w, _)| w == remote) {
                    self.unfocused = None;
                }
                // The app shows itself active (draft 37).
                self.send(UiEvent::Input { window: remote, event: InputEvent::KeyboardFocus { focused: true } });
            }
            // Focus went to another program: its menus close, unless it
            // comes straight back (`unfocused`).
            WindowEvent::Focused(false) => {
                tracing::debug!(window = remote, "unfocused");
                if self.focus.get() == Some(remote) {
                    self.focus.set(None);
                }
                self.send(UiEvent::Input { window: remote, event: InputEvent::KeyboardFocus { focused: false } });
                // Another toplevel's wait is over: it hasn't the keyboard.
                if !popup
                    && let Some((before, _)) = self.unfocused.replace((remote, Instant::now() + FOCUS_SETTLES))
                    && before != remote
                {
                    self.dismiss_menus(0, before);
                }
            }
            // The drop target's scale with it (X11's).
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                #[cfg(all(unix, not(target_vendor = "apple")))]
                if let (Some(c), Some(xid)) = (&self.clipboard, crate::x11::id(&native.window)) {
                    c.window(xid, Some((remote, scale_factor)));
                }
                #[cfg(not(all(unix, not(target_vendor = "apple"))))]
                let _ = scale_factor;
            }
            // While the session's drag runs on the X display the pointer is
            // the drag's: its motion moves it, the release drops it.
            #[cfg(all(unix, not(target_vendor = "apple")))]
            WindowEvent::CursorMoved { .. } | WindowEvent::CursorLeft { .. } | WindowEvent::MouseInput { .. } if self.dragging() => {
                if let Some(c) = &self.clipboard {
                    match event {
                        WindowEvent::CursorMoved { .. } => c.drag_motion(),
                        WindowEvent::MouseInput { state: ElementState::Released, .. } => c.drag_release(),
                        _ => {}
                    }
                }
            }
            WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
            WindowEvent::KeyboardInput { event, .. } => {
                // Its layout switched (Win+Space, the language bar): the
                // table first, so the key's typed by the new one.
                #[cfg(windows)]
                self.tell_layout();
                self.key(remote, event)
            }
            WindowEvent::Ime(ime) => self.ime(remote, ime),
            WindowEvent::CursorMoved { position, .. } => {
                let (x, y) = logical(position);
                self.files.pointer(remote, (x, y));
                self.send(UiEvent::Input { window: remote, event: InputEvent::PointerMotion { x, y } });
            }
            WindowEvent::CursorLeft { .. } => self.send(UiEvent::Input { window: remote, event: InputEvent::PointerLeave }),
            WindowEvent::MouseInput { state, button, .. } => {
                let button = match button {
                    MouseButton::Left => 0,
                    MouseButton::Middle => 1,
                    MouseButton::Right => 2,
                    MouseButton::Back => 3,
                    MouseButton::Forward => 4,
                    MouseButton::Other(n) => u32::from(n),
                };
                let pressed = state == ElementState::Pressed;
                if pressed {
                    self.dismiss_menus(remote, 0);
                }
                self.send(UiEvent::Input { window: remote, event: InputEvent::PointerButton { button, pressed } });
            }
            WindowEvent::MouseWheel { delta, .. } => {
                // winit: positive is up/left; W3C: positive scrolls down/right.
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (-f64::from(x) * LINE_PIXELS, -f64::from(y) * LINE_PIXELS),
                    MouseScrollDelta::PixelDelta(p) => (-p.x / scale, -p.y / scale),
                };
                self.send(UiEvent::Input { window: remote, event: InputEvent::Scroll { dx, dy } });
            }
            WindowEvent::HoveredFile(path) => self.files.hovered(remote, &path, |e| drop(self.ui.send(e))),
            WindowEvent::HoveredFileCancelled => self.files.cancelled(remote, |e| drop(self.ui.send(e))),
            WindowEvent::DroppedFile(path) => self.files.dropped(remote, &path, |e| drop(self.ui.send(e))),
            #[cfg(any(windows, target_vendor = "apple"))]
            WindowEvent::ThemeChanged(theme) => self.appearance(Some(theme)),
            _ => {}
        }
    }
}
