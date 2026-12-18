//! X11 apps through the bridge (rootless Xwayland): each X11 window becomes
//! a window of its own at the host, as Wayland toplevels and popups do.
//!
//! - **The X server.** Xwayland is started on a free display when the
//!   bridge starts (unless `--x11 off`), and Smithay's X11 window manager
//!   runs on it. Its display goes to the launched command as `DISPLAY` and
//!   into `$XDG_RUNTIME_DIR/<wayland socket>.x11` for `hostrun`.
//! - **Windows.** A managed window is mapped at the root's origin, sized by
//!   the viewer, and becomes a toplevel (a dialog of the window it's
//!   transient for) once Xwayland ties it to a wl_surface. Override-redirect
//!   windows (menus, tooltips) place themselves on the root, so they become
//!   popups of the app's toplevel, anchored at that point.
//! - **Apps.** All X11 clients share Xwayland's one Wayland connection, so
//!   the bridge tells them apart by `_NET_WM_PID`: each process is an app of
//!   its own at the host, closed with its last window.
//! - **Focus.** The seat's keyboard goes to X11 windows through Smithay's
//!   X11 focus target, which also sets X's input focus.
//!
//! - **The clipboard.** X11 apps' selections (the window manager's) are
//!   joined with the seat's and the session's (see `clipboard.rs`).
//!
//! Not yet: X11 cursors, and scaling for X11 apps (they draw at 1x).

use std::{borrow::Cow, sync::Arc};

use smithay::{
    backend::input::InputTime,
    input::{
        Seat,
        dnd::{DndFocus, OfferData, Source},
        keyboard::{KeyboardTarget, KeysymHandle, ModifiersState},
        pointer::{
            AxisFrame, ButtonEvent, GestureHoldBeginEvent, GestureHoldEndEvent, GesturePinchBeginEvent, GesturePinchEndEvent,
            GesturePinchUpdateEvent, GestureSwipeBeginEvent, GestureSwipeEndEvent, GestureSwipeUpdateEvent, MotionEvent, PointerTarget,
            RelativeMotionEvent,
        },
    },
    reexports::wayland_server::{DisplayHandle, protocol::wl_surface::WlSurface},
    utils::{IsAlive, Logical, Point, Rectangle, Serial},
    wayland::{
        seat::WaylandFocus,
        selection::{SelectionTarget, data_device::WlOfferData},
        xwayland_shell::{XWaylandShellHandler, XWaylandShellState},
    },
    xwayland::{
        X11Surface, X11Wm, XwmHandler,
        xwm::{Reorder, ResizeEdge, WmWindowProperty, XwmDndSource, XwmId, XwmOfferData},
    },
};
use std::os::fd::OwnedFd;

use tracing::{debug, info, warn};

use crate::{
    bridge::{Bridge, Shell},
    clipboard,
};

/// Where the seat's keyboard is: a Wayland surface, or an X11 window (which
/// also takes X's input focus).
// Smithay's X11Surface holds its atoms inline; boxing it would allocate at
// every focus clone, on the input path.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
pub enum Focus {
    Wayland(WlSurface),
    X11(X11Surface),
}

impl Focus {
    pub fn surface(&self) -> Option<WlSurface> {
        match self {
            Focus::Wayland(s) => Some(s.clone()),
            Focus::X11(x) => x.wl_surface(),
        }
    }
}

impl IsAlive for Focus {
    fn alive(&self) -> bool {
        match self {
            Focus::Wayland(s) => s.alive(),
            Focus::X11(x) => x.alive(),
        }
    }
}

impl WaylandFocus for Focus {
    fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        match self {
            Focus::Wayland(s) => Some(Cow::Borrowed(s)),
            Focus::X11(x) => x.wl_surface().map(Cow::Owned),
        }
    }
}

/// The pointer's focus is a window's too: an X11 window's, so a drag over
/// it speaks XDND to it (through Smithay's window manager); otherwise the
/// same as its wl_surface.
macro_rules! both {
    ($self:ident, $f:ident($($arg:expr),*)) => {
        match $self {
            Focus::Wayland(s) => PointerTarget::$f(s, $($arg),*),
            Focus::X11(x) => PointerTarget::$f(x, $($arg),*),
        }
    };
}

impl PointerTarget<Bridge> for Focus {
    /// An X11 window the pointer enters goes to the top of the X stack: X
    /// windows all sit at the root's origin here (each its own window at
    /// the viewer), and the X server gives the pointer to the topmost under
    /// it, which must be the one entered.
    fn enter(&self, seat: &Seat<Bridge>, data: &mut Bridge, event: &MotionEvent) {
        if let (Focus::X11(x), Some(wm)) = (self, data.xwm.as_mut()) {
            let _ = wm.raise_window(x);
        }
        both!(self, enter(seat, data, event))
    }
    fn motion(&self, seat: &Seat<Bridge>, data: &mut Bridge, event: &MotionEvent) {
        both!(self, motion(seat, data, event))
    }
    fn relative_motion(&self, seat: &Seat<Bridge>, data: &mut Bridge, event: &RelativeMotionEvent) {
        both!(self, relative_motion(seat, data, event))
    }
    fn button(&self, seat: &Seat<Bridge>, data: &mut Bridge, event: &ButtonEvent) {
        both!(self, button(seat, data, event))
    }
    fn axis(&self, seat: &Seat<Bridge>, data: &mut Bridge, frame: AxisFrame) {
        both!(self, axis(seat, data, frame))
    }
    fn frame(&self, seat: &Seat<Bridge>, data: &mut Bridge) {
        both!(self, frame(seat, data))
    }
    fn gesture_swipe_begin(&self, seat: &Seat<Bridge>, data: &mut Bridge, event: &GestureSwipeBeginEvent) {
        both!(self, gesture_swipe_begin(seat, data, event))
    }
    fn gesture_swipe_update(&self, seat: &Seat<Bridge>, data: &mut Bridge, event: &GestureSwipeUpdateEvent) {
        both!(self, gesture_swipe_update(seat, data, event))
    }
    fn gesture_swipe_end(&self, seat: &Seat<Bridge>, data: &mut Bridge, event: &GestureSwipeEndEvent) {
        both!(self, gesture_swipe_end(seat, data, event))
    }
    fn gesture_pinch_begin(&self, seat: &Seat<Bridge>, data: &mut Bridge, event: &GesturePinchBeginEvent) {
        both!(self, gesture_pinch_begin(seat, data, event))
    }
    fn gesture_pinch_update(&self, seat: &Seat<Bridge>, data: &mut Bridge, event: &GesturePinchUpdateEvent) {
        both!(self, gesture_pinch_update(seat, data, event))
    }
    fn gesture_pinch_end(&self, seat: &Seat<Bridge>, data: &mut Bridge, event: &GesturePinchEndEvent) {
        both!(self, gesture_pinch_end(seat, data, event))
    }
    fn gesture_hold_begin(&self, seat: &Seat<Bridge>, data: &mut Bridge, event: &GestureHoldBeginEvent) {
        both!(self, gesture_hold_begin(seat, data, event))
    }
    fn gesture_hold_end(&self, seat: &Seat<Bridge>, data: &mut Bridge, event: &GestureHoldEndEvent) {
        both!(self, gesture_hold_end(seat, data, event))
    }
    fn leave(&self, seat: &Seat<Bridge>, data: &mut Bridge, serial: Serial, time: InputTime) {
        both!(self, leave(seat, data, serial, time))
    }
}

/// A drag's offer to a Wayland client or an X11 window.
pub enum Offer<S: Source> {
    Wayland(WlOfferData<S>),
    X11(XwmOfferData<S>),
}

impl<S: Source> OfferData for Offer<S> {
    fn disable(&self) {
        match self {
            Offer::Wayland(o) => o.disable(),
            Offer::X11(o) => o.disable(),
        }
    }
    fn drop(&self) {
        match self {
            Offer::Wayland(o) => o.drop(),
            Offer::X11(o) => o.drop(),
        }
    }
    fn validated(&self) -> bool {
        match self {
            Offer::Wayland(o) => o.validated(),
            Offer::X11(o) => o.validated(),
        }
    }
}

/// A drag over a window: `wl_data_device` for Wayland clients, XDND for
/// X11 windows (an offer of the other kind is never theirs).
impl DndFocus<Bridge> for Focus {
    type OfferData<S>
        = Offer<S>
    where
        S: Source;

    fn enter<S: Source>(
        &self,
        data: &mut Bridge,
        dh: &DisplayHandle,
        source: Arc<S>,
        seat: &Seat<Bridge>,
        location: Point<f64, Logical>,
        serial: &Serial,
    ) -> Option<Offer<S>> {
        match self {
            Focus::Wayland(s) => DndFocus::enter(s, data, dh, source, seat, location, serial).map(Offer::Wayland),
            Focus::X11(x) => DndFocus::enter(x, data, dh, source, seat, location, serial).map(Offer::X11),
        }
    }

    fn motion<S: Source>(
        &self,
        data: &mut Bridge,
        offer: Option<&mut Offer<S>>,
        seat: &Seat<Bridge>,
        location: Point<f64, Logical>,
        time: InputTime,
    ) {
        match (self, offer) {
            (Focus::Wayland(s), Some(Offer::Wayland(o))) => DndFocus::motion(s, data, Some(o), seat, location, time),
            (Focus::Wayland(s), None) => DndFocus::motion::<S>(s, data, None, seat, location, time),
            (Focus::X11(x), Some(Offer::X11(o))) => DndFocus::motion(x, data, Some(o), seat, location, time),
            (Focus::X11(x), None) => DndFocus::motion::<S>(x, data, None, seat, location, time),
            _ => {}
        }
    }

    fn leave<S: Source>(&self, data: &mut Bridge, offer: Option<&mut Offer<S>>, seat: &Seat<Bridge>) {
        match (self, offer) {
            (Focus::Wayland(s), Some(Offer::Wayland(o))) => DndFocus::leave(s, data, Some(o), seat),
            (Focus::Wayland(s), None) => DndFocus::leave::<S>(s, data, None, seat),
            (Focus::X11(x), Some(Offer::X11(o))) => DndFocus::leave(x, data, Some(o), seat),
            (Focus::X11(x), None) => DndFocus::leave::<S>(x, data, None, seat),
            _ => {}
        }
    }

    fn drop<S: Source>(&self, data: &mut Bridge, offer: Option<&mut Offer<S>>, seat: &Seat<Bridge>) {
        match (self, offer) {
            (Focus::Wayland(s), Some(Offer::Wayland(o))) => DndFocus::drop(s, data, Some(o), seat),
            (Focus::Wayland(s), None) => DndFocus::drop::<S>(s, data, None, seat),
            (Focus::X11(x), Some(Offer::X11(o))) => DndFocus::drop(x, data, Some(o), seat),
            (Focus::X11(x), None) => DndFocus::drop::<S>(x, data, None, seat),
            _ => {}
        }
    }
}

impl KeyboardTarget<Bridge> for Focus {
    fn enter(&self, seat: &Seat<Bridge>, data: &mut Bridge, keys: Vec<KeysymHandle<'_>>, serial: Serial) {
        match self {
            Focus::Wayland(s) => KeyboardTarget::enter(s, seat, data, keys, serial),
            Focus::X11(x) => KeyboardTarget::enter(x, seat, data, keys, serial),
        }
    }

    fn leave(&self, seat: &Seat<Bridge>, data: &mut Bridge, serial: Serial) {
        match self {
            Focus::Wayland(s) => KeyboardTarget::leave(s, seat, data, serial),
            Focus::X11(x) => KeyboardTarget::leave(x, seat, data, serial),
        }
    }

    fn key(
        &self,
        seat: &Seat<Bridge>,
        data: &mut Bridge,
        key: KeysymHandle<'_>,
        state: smithay::backend::input::KeyState,
        serial: Serial,
        time: InputTime,
    ) {
        match self {
            Focus::Wayland(s) => KeyboardTarget::key(s, seat, data, key, state, serial, time),
            Focus::X11(x) => KeyboardTarget::key(x, seat, data, key, state, serial, time),
        }
    }

    /// The viewer's repeat of a held key (`bridge::viewer_repeats`): the
    /// key pressed again, which Wayland clients of every version and
    /// Xwayland take as a repeat (Smithay's own would reach only
    /// `wl_keyboard` v10 clients).
    fn key_repeat(&self, seat: &Seat<Bridge>, data: &mut Bridge, key: KeysymHandle<'_>, serial: Serial, time: InputTime) {
        let pressed = smithay::backend::input::KeyState::Pressed;
        match self {
            Focus::Wayland(s) => KeyboardTarget::key(s, seat, data, key, pressed, serial, time),
            Focus::X11(x) => KeyboardTarget::key(x, seat, data, key, pressed, serial, time),
        }
    }

    fn modifiers(&self, seat: &Seat<Bridge>, data: &mut Bridge, modifiers: ModifiersState, serial: Serial) {
        match self {
            Focus::Wayland(s) => KeyboardTarget::modifiers(s, seat, data, modifiers, serial),
            Focus::X11(x) => KeyboardTarget::modifiers(x, seat, data, modifiers, serial),
        }
    }
}

/// Where a managed X11 window sits on the root: its origin, the viewer's size.
pub fn root_rect(width: i32, height: i32) -> Rectangle<i32, Logical> {
    Rectangle::new((0, 0).into(), (width.max(1), height.max(1)).into())
}

impl XWaylandShellHandler for Bridge {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        &mut self.xwayland_shell_state
    }

    /// Xwayland tied an X11 window to a wl_surface: from its next commit it's
    /// a window here like any other.
    fn surface_associated(&mut self, _: XwmId, surface: WlSurface, window: X11Surface) {
        if !window.is_mapped() && !window.is_override_redirect() {
            return;
        }
        self.x11_associated(window, surface);
    }
}

impl XwmHandler for Bridge {
    fn xwm_state(&mut self, _: XwmId) -> &mut X11Wm {
        self.xwm.as_mut().expect("the window manager runs once it has an id")
    }

    fn new_window(&mut self, _: XwmId, _: X11Surface) {}

    // Window states (draft 34): asked of the host; the viewer's answer comes
    // with Configure, which sets _NET_WM_STATE.
    fn fullscreen_request(&mut self, _: XwmId, window: X11Surface) {
        self.x11_state_request(&window, pw_libap::WindowState::Fullscreen, true);
    }

    fn unfullscreen_request(&mut self, _: XwmId, window: X11Surface) {
        self.x11_state_request(&window, pw_libap::WindowState::Fullscreen, false);
    }

    fn maximize_request(&mut self, _: XwmId, window: X11Surface) {
        self.x11_state_request(&window, pw_libap::WindowState::Maximized, true);
    }

    fn unmaximize_request(&mut self, _: XwmId, window: X11Surface) {
        self.x11_state_request(&window, pw_libap::WindowState::Maximized, false);
    }

    fn minimize_request(&mut self, _: XwmId, window: X11Surface) {
        self.x11_state_request(&window, pw_libap::WindowState::Minimized, true);
    }
    fn new_override_redirect_window(&mut self, _: XwmId, _: X11Surface) {}

    fn map_window_request(&mut self, _: XwmId, window: X11Surface) {
        let size = window.geometry().size;
        let rect = root_rect(size.w, size.h);
        if let Err(e) = window.set_mapped(true).and_then(|_| window.configure(rect)) {
            return warn!(error = %e, "mapping an X11 window");
        }
        debug!(title = %window.title(), class = %window.class(), "X11 window mapped");
        if let Some(surface) = window.wl_surface() {
            self.x11_associated(window, surface);
        }
    }

    fn mapped_override_redirect_window(&mut self, _: XwmId, window: X11Surface) {
        if let Some(surface) = window.wl_surface() {
            self.x11_associated(window, surface);
        }
    }

    fn unmapped_window(&mut self, _: XwmId, window: X11Surface) {
        if !window.is_override_redirect() {
            let _ = window.set_mapped(false);
        }
        self.x11_gone(&window);
    }

    fn destroyed_window(&mut self, _: XwmId, window: X11Surface) {
        self.x11_gone(&window);
    }

    /// Windows may size themselves until a viewer sizes them; they don't move.
    fn configure_request(
        &mut self,
        _: XwmId,
        window: X11Surface,
        _: Option<i32>,
        _: Option<i32>,
        w: Option<u32>,
        h: Option<u32>,
        _: Option<Reorder>,
    ) {
        if self.x11_shown(&window) {
            // The viewer decides the size of a shown window: tell it the one it has.
            let geometry = window.geometry();
            let _ = window.configure(root_rect(geometry.size.w, geometry.size.h));
            return;
        }
        let geometry = window.geometry();
        let rect = root_rect(w.map_or(geometry.size.w, |w| w as i32), h.map_or(geometry.size.h, |h| h as i32));
        let _ = window.configure(rect);
    }

    fn configure_notify(&mut self, _: XwmId, _: X11Surface, _: Rectangle<i32, Logical>, _: Option<u32>) {}

    fn property_notify(&mut self, _: XwmId, window: X11Surface, property: WmWindowProperty) {
        match property {
            WmWindowProperty::Title => self.x11_title_changed(&window),
            WmWindowProperty::Icon => self.x11_icon_changed(&window),
            _ => {}
        }
    }

    fn resize_request(&mut self, _: XwmId, _: X11Surface, _: u32, _: ResizeEdge) {}
    fn move_request(&mut self, _: XwmId, _: X11Surface, _: u32) {}

    /// An X11 app started a drag: the bridge runs it (as its app's at the
    /// host, `bridge/drag.rs`).
    fn xdnd_requested(
        &mut self,
        _: XwmId,
        _: &DisplayHandle,
        source: XwmDndSource,
        seat: Seat<Bridge>,
        serial: Serial,
        type_: smithay::input::dnd::GrabType,
    ) {
        self.x11_drag_requested(source, seat, serial, type_);
    }

    /// X11 apps paste the session's selection, and Wayland clients'.
    fn allow_selection_access(&mut self, _: XwmId, _: SelectionTarget) -> bool {
        true
    }

    /// An X11 app pastes: a Wayland client's copy is read from it, the
    /// session's from the host.
    fn send_selection(&mut self, _: XwmId, target: SelectionTarget, mime: String, fd: OwnedFd) {
        self.x11_pastes(target, mime, fd);
    }

    /// An X11 app copied: offered to the host, and the seat's selection, so
    /// Wayland clients paste it (read from the app).
    fn new_selection(&mut self, _: XwmId, target: SelectionTarget, types: Vec<String>) {
        self.x11_copied(target, types);
    }

    /// The X11 app that copied went: the session keeps its copy.
    fn cleared_selection(&mut self, _: XwmId, target: SelectionTarget) {
        if self.owners[clipboard::index(target)] == clipboard::Owner::X11 {
            self.owners[clipboard::index(target)] = clipboard::Owner::Session;
        }
    }

    fn disconnected(&mut self, _: XwmId) {
        warn!("the X11 window manager lost Xwayland; X11 apps are gone");
        self.xwm = None;
    }
}

impl Bridge {
    /// Makes `types` (None: nothing) the X selection, the window manager its
    /// owner, so X11 apps paste through it.
    pub(crate) fn x11_selection(&mut self, target: SelectionTarget, types: Option<Vec<String>>) {
        if let Some(xwm) = self.xwm.as_mut()
            && let Err(e) = xwm.new_selection(target, types)
        {
            warn!(error = %e, ?target, "telling X11 apps of a copy");
        }
    }

    /// A Wayland client pastes an X11 app's copy: read from it.
    pub(crate) fn read_x11_selection(&mut self, target: SelectionTarget, mime: String, fd: OwnedFd) {
        if let Some(xwm) = self.xwm.as_mut()
            && let Err(e) = xwm.send_selection(target, mime, fd)
        {
            debug!(error = ?e, ?target, "reading an X11 app's copy");
        }
    }

    /// Starts Xwayland and, once it's ready, the window manager; then
    /// `then` runs with its display number (None if it couldn't start).
    pub fn start_x11(&mut self, then: impl FnOnce(&mut Bridge, Option<u32>) + 'static) {
        use smithay::xwayland::{XWayland, XWaylandEvent};
        let spawned = XWayland::spawn(
            &self.display_handle,
            None,
            std::iter::empty::<(String, String)>(),
            std::iter::empty::<&str>(),
            true,
            std::process::Stdio::null(),
            std::process::Stdio::null(),
            |_| (),
        );
        let (xwayland, client) = match spawned {
            Ok(x) => x,
            Err(e) => {
                warn!(error = %e, "no Xwayland: X11 apps can't run");
                return then(self, None);
            }
        };
        let mut then = Some(then);
        let inserted = self.handle.insert_source(xwayland, move |event, _, bridge| match event {
            XWaylandEvent::Ready { x11_socket, display_number } => {
                bridge.x11_display = Some(display_number);
                match X11Wm::start_wm(bridge.handle.clone(), &bridge.display_handle, x11_socket, client.clone()) {
                    Ok(wm) => {
                        info!(display = display_number, "X11 apps run with DISPLAY=:{display_number}");
                        bridge.xwm = Some(wm);
                        if let Some(then) = then.take() {
                            then(bridge, Some(display_number));
                        }
                    }
                    Err(e) => {
                        warn!(error = %e, "no X11 window manager: X11 apps can't run");
                        if let Some(then) = then.take() {
                            then(bridge, None);
                        }
                    }
                }
            }
            XWaylandEvent::Error => {
                warn!("Xwayland didn't start: X11 apps can't run");
                if let Some(then) = then.take() {
                    then(bridge, None);
                }
            }
        });
        if let Err(e) = inserted {
            warn!(error = %e.error, "Xwayland's events");
        }
    }

    /// Raises the X11 window taking the keyboard and marks it the active
    /// one (None: the keyboard went to a Wayland window).
    pub fn x11_activate(&mut self, window: Option<&X11Surface>) {
        for w in self.windows.iter() {
            if let Shell::X11(x, _) = &w.shell
                && !x.is_override_redirect()
            {
                let _ = x.set_activated(Some(x) == window);
            }
        }
        if let (Some(wm), Some(window)) = (self.xwm.as_mut(), window) {
            let _ = wm.raise_window(window);
        }
    }
}
