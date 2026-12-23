//! The Wayland backend (smithay-client-toolkit): each remote window as the
//! desktop's own kind of window.
//!
//! - Toplevels are xdg_toplevels with the window's app id; dialogs (any
//!   non-popup window with a parent) are children of their parent
//!   (xdg_toplevel.set_parent), so the desktop floats them over it.
//! - Popups are xdg_popups of their parent, placed by the compositor from
//!   the app's own rules (AP's positioner is xdg-positioner's), so a menu is
//!   never clipped at its window's edge and flips or slides at the screen's.
//!   Where it went goes back as `PopupPlaced`. A popup waits for its parent
//!   to be mapped (xdg-shell asks that; a viewer attaching to a session
//!   learns of a window and its open menu at once). A menu (a popup with a grab)
//!   takes the desktop's popup grab with the latest input's serial; when the
//!   desktop dismisses it (a click outside) the app is asked to close it.
//! - Pictures are drawn into shared memory at the compositor's preferred
//!   scale, fractional ones exactly (wp_fractional_scale + wp_viewporter).
//! - Cursors: shapes through cursor-shape-v1 (the desktop's theme), an
//!   app's pictures as cursor surfaces.
//! - Accessibility: an AccessKit (AT-SPI) adapter per toplevel, as winit's.
//!
//! Commands from the presenter arrive on a calloop channel beside the
//! Wayland connection, on this thread.

use std::collections::BTreeMap;

use pw_proto::{
    common::{CursorKind, InputEvent, Positioner, Rect},
    vp::WindowId,
};
use pw_viewer_sdk::UiEvent;
use smithay_client_toolkit::{
    activation::{ActivationHandler, ActivationState, RequestData},
    compositor::{CompositorHandler, CompositorState, Surface},
    delegate_activation, delegate_compositor, delegate_keyboard, delegate_output, delegate_pointer, delegate_registry, delegate_seat,
    delegate_shm, delegate_xdg_popup, delegate_xdg_shell, delegate_xdg_window,
    output::{OutputHandler, OutputState},
    reexports::{
        calloop::{
            EventLoop, LoopHandle, channel,
            timer::{TimeoutAction, Timer},
        },
        calloop_wayland_source::WaylandSource,
        client::{
            Connection, Dispatch, EventQueue, Proxy, QueueHandle,
            globals::{GlobalList, registry_queue_init},
            protocol::{wl_keyboard::WlKeyboard, wl_output, wl_pointer::WlPointer, wl_seat::WlSeat, wl_shm, wl_surface::WlSurface},
        },
        protocols::{
            wp::{
                cursor_shape::v1::client::wp_cursor_shape_device_v1::{Shape, WpCursorShapeDeviceV1},
                fractional_scale::v1::client::{
                    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
                    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
                },
                keyboard_shortcuts_inhibit::zv1::client::{
                    zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1,
                    zwp_keyboard_shortcuts_inhibitor_v1::{self, ZwpKeyboardShortcutsInhibitorV1},
                },
                pointer_constraints::zv1::client::{
                    zwp_confined_pointer_v1::{self, ZwpConfinedPointerV1},
                    zwp_locked_pointer_v1::{self, ZwpLockedPointerV1},
                    zwp_pointer_constraints_v1::{Lifetime, ZwpPointerConstraintsV1},
                },
                relative_pointer::zv1::client::{
                    zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1,
                    zwp_relative_pointer_v1::{self, ZwpRelativePointerV1},
                },
                text_input::zv3::client::{
                    zwp_text_input_manager_v3::ZwpTextInputManagerV3,
                    zwp_text_input_v3::{self, ZwpTextInputV3},
                },
                viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
            },
            xdg::shell::client::{xdg_positioner, xdg_surface},
            xdg::system_bell::v1::client::xdg_system_bell_v1::XdgSystemBellV1,
            xdg::{
                shell::client::xdg_toplevel::XdgToplevel,
                toplevel_icon::v1::client::{
                    xdg_toplevel_icon_manager_v1::XdgToplevelIconManagerV1, xdg_toplevel_icon_v1::XdgToplevelIconV1,
                },
            },
        },
    },
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers},
        pointer::{PointerEvent, PointerEventKind, PointerHandler, cursor_shape::CursorShapeManager},
    },
    shell::{
        WaylandSurface,
        xdg::{
            XdgPositioner, XdgShell, XdgSurface,
            popup::{ConfigureKind, Popup, PopupConfigure, PopupHandler},
            window::{Window, WindowConfigure, WindowDecorations, WindowHandler},
        },
    },
    shm::{
        Shm, ShmHandler,
        slot::{Buffer, SlotPool},
    },
};
use tokio::sync::mpsc;
use winit::window::CursorIcon;

mod clipboard;
mod text_input;

use crate::{A11yRequest, Command, DesktopPresenter, Error, LINE_PIXELS, NewNative, Shown, Sink, a11y, cursor, echo, keys, paint};

/// The presenter's way into this loop.
pub type Sender = channel::Sender<Command>;

/// A Wayland desktop that has what this backend needs.
pub struct Connected {
    conn: Connection,
    globals: GlobalList,
    queue: EventQueue<State>,
}

/// Connects to the desktop and checks it has xdg-shell and shared memory
/// (else the caller falls back to winit, before anything has started).
pub fn connect() -> Result<Connected, String> {
    let conn = Connection::connect_to_env().map_err(|e| e.to_string())?;
    let (globals, queue) = registry_queue_init::<State>(&conn).map_err(|e| e.to_string())?;
    let names: Vec<String> = globals.contents().clone_list().into_iter().map(|g| g.interface).collect();
    for needed in ["wl_compositor", "xdg_wm_base", "wl_shm"] {
        if !names.iter().any(|n| n == needed) {
            return Err(format!("the compositor has no {needed}"));
        }
    }
    Ok(Connected { conn, globals, queue })
}

pub fn run(connected: Connected, ui: mpsc::UnboundedSender<UiEvent>, start: impl FnOnce(DesktopPresenter)) -> Result<(), Error> {
    let Connected { conn, globals, queue } = connected;
    let qh = queue.handle();
    let wayland = |e: &dyn std::fmt::Display| Error::Wayland(e.to_string());
    let mut event_loop: EventLoop<State> = EventLoop::try_new().map_err(|e| wayland(&e))?;
    WaylandSource::new(conn, queue).insert(event_loop.handle()).map_err(|e| wayland(&e))?;
    let (tx, rx) = channel::channel::<Command>();
    event_loop
        .handle()
        .insert_source(rx, |event, _, state: &mut State| match event {
            channel::Event::Msg(command) => state.command(command),
            channel::Event::Closed => state.exit = true,
        })
        .map_err(|e| wayland(&e.error))?;

    let compositor = CompositorState::bind(&globals, &qh).map_err(|e| wayland(&e))?;
    let xdg = XdgShell::bind(&globals, &qh).map_err(|e| wayland(&e))?;
    let shm = Shm::bind(&globals, &qh).map_err(|e| wayland(&e))?;
    let pool = SlotPool::new(1 << 22, &shm).map_err(|e| wayland(&e))?;
    let viewporter = globals.bind::<WpViewporter, State, ()>(&qh, 1..=1, ()).ok();
    let fractional = globals.bind::<WpFractionalScaleManagerV1, State, ()>(&qh, 1..=1, ()).ok();
    let shapes = CursorShapeManager::bind(&globals, &qh).ok();
    let inhibitor = globals.bind::<ZwpKeyboardShortcutsInhibitManagerV1, State, ()>(&qh, 1..=1, ()).ok();
    let constraints = globals.bind::<ZwpPointerConstraintsV1, State, ()>(&qh, 1..=1, ()).ok();
    let relative = globals.bind::<ZwpRelativePointerManagerV1, State, ()>(&qh, 1..=1, ()).ok();
    let clipboard = clipboard::Clipboard::bind(&globals, &qh);
    let fonts = echo::Fonts::default();
    let activation = ActivationState::bind(&globals, &qh).ok();
    let bell = globals.bind::<XdgSystemBellV1, State, ()>(&qh, 1..=1, ()).ok();
    let toplevel_icons = globals.bind::<XdgToplevelIconManagerV1, State, ()>(&qh, 1..=1, ()).ok();
    let text_input_manager = globals.bind::<ZwpTextInputManagerV3, State, ()>(&qh, 1..=1, ()).ok();
    let focus = crate::Focus::default();
    start(DesktopPresenter {
        sink: Sink::Wayland(tx.clone()),
        fonts: fonts.clone(),
        microphone: Default::default(),
        in_control: Default::default(),
        held: Default::default(),
        notifier: None,
        focus: focus.clone(),
        filter: None,
        menu_bars: Default::default(),
        icons: Default::default(),
        fields: Default::default(),
        files: crate::offered::OfferedFiles::new(ui.clone()),
        file_store: None,
        jump_lists: None,
    });
    let mut state = State {
        registry: RegistryState::new(&globals),
        seats: SeatState::new(&globals, &qh),
        outputs: OutputState::new(&globals, &qh),
        compositor,
        xdg,
        shm,
        pool,
        viewporter: viewporter.zip(fractional),
        shapes,
        inhibitor,
        shortcuts: BTreeMap::new(),
        wanted_grabs: Default::default(),
        constraints,
        relative,
        relative_pointer: None,
        constrained: None,
        qh,
        tx,
        ui,
        fonts,
        columns: Vec::new(),
        natives: BTreeMap::new(),
        pending: Vec::new(),
        seat: None,
        keyboard: None,
        pointer: None,
        shape_device: None,
        cursor_surface: None,
        cursor_buffer: None,
        modifiers: Modifiers::default(),
        repeat_info: Some((600, std::time::Duration::from_millis(40))),
        held: None,
        keyboard_focus: None,
        focus,
        activation,
        pointer_focus: None,
        enter_serial: 0,
        input_serial: 0,
        reposition_token: 0,
        clipboard,
        bell,
        toplevel_icons,
        text_input_manager,
        text_input: None,
        text_fields: BTreeMap::new(),
        icons: BTreeMap::new(),
        evdev_keycodes: true,
        layout: (None, 0, None),
        cursor_size: None,
        themed: Default::default(),
        handle: event_loop.handle(),
        screen_reader: false,
        exit: false,
    };
    // The clipboard's devices at once, for the seats there already (later
    // ones at `new_seat`), before a seat has any device: a desktop (GNOME's
    // Mutter) that focused the window before then never tells a data device
    // made later of its selections, until the keyboard moves.
    let qh = state.qh.clone();
    for seat in state.seats.seats().collect::<Vec<_>>() {
        state.clipboard.seat(&qh, &seat);
    }
    tracing::info!(
        fractional = state.viewporter.is_some(),
        cursor_shapes = state.shapes.is_some(),
        "showing windows on the Wayland desktop"
    );
    while !state.exit {
        event_loop.dispatch(None, &mut state).map_err(|e| wayland(&e))?;
    }
    Ok(())
}

enum Shell {
    Window(Window),
    Popup(Popup),
}

struct Native {
    remote: WindowId,
    /// A popup's rules (draft 41) its last configure answered, and the last
    /// reposition asked (its token and rules): a configure for that token
    /// answers them, one for an earlier token rules since replaced.
    rules: u32,
    asked: Option<(u32, u32)>,
    /// The scale's objects come first: destroyed before the surface.
    viewport: Option<WpViewport>,
    fractional: Option<WpFractionalScaleV1>,
    shell: Shell,
    /// The window it belongs to (0: none).
    parent: WindowId,
    /// Logical size: the desktop's, else the one asked for.
    size: (u32, u32),
    /// Buffer pixels per logical pixel, and whether the desktop has said.
    scale: f64,
    scale_known: bool,
    configured: bool,
    /// The desktop said it can't be seen (xdg-shell's suspended: minimized,
    /// another workspace, the screen locked): the host sends it no frames.
    suspended: bool,
    /// Its first picture is committed: popups of it may be made.
    mapped: bool,
    /// A frame callback is outstanding: draw when it fires.
    waiting: bool,
    /// Needs drawing (a picture, size or scale), once it can be.
    dirty: bool,
    /// The picture to draw (kept after drawing until the scale is known,
    /// to redraw it sharp then).
    shown: Option<Shown>,
    buffer: Option<Buffer>,
    title: String,
    cursor: Option<pw_proto::common::Cursor>,
    /// Toplevels only.
    accesskit: Option<accesskit_unix::Adapter>,
    tree: pw_a11y::Tree,
    announcer: a11y::Announcer,
    /// Desktop mode's canvas: the windows grafted under it.
    grafts: Option<a11y::Grafts>,
    /// What changed (picture pixels) since the buffer was last drawn: None
    /// nothing, Some(None) anything, Some(Some(rect)) that rectangle.
    damage: Option<Option<[u32; 4]>>,
    /// The buffer size and scale last drawn at (a change repaints it all),
    /// and whether predictions were drawn over it (the next paint covers them).
    drawn_at: (i32, i32, u64),
    /// The states the desktop configured it in (draft 34).
    states: pw_proto::common::WindowStates,
    /// The size, states and scale (as bits) last told the host, which
    /// starts a window at scale 1.
    told: ((u32, u32), pw_proto::common::WindowStates, u64),
    /// The colour filter the kept buffer was painted through (a flash's,
    /// while flashing).
    drawn_filter: Option<pw_viewer_sdk::visual::Filter>,
    /// Its buffer is ARGB8888, for a picture with transparent parts (else
    /// XRGB8888, which the desktop knows is opaque).
    drawn_alpha: bool,
    /// A visual alert is showing (draft 36), and which: a later flash's
    /// timer ends it, not an earlier one's.
    flashing: bool,
    flashes: u64,
    overlaid: bool,
}

impl Native {
    fn surface(&self) -> &WlSurface {
        match &self.shell {
            Shell::Window(w) => w.wl_surface(),
            Shell::Popup(p) => p.wl_surface(),
        }
    }

    fn xdg_surface(&self) -> &xdg_surface::XdgSurface {
        match &self.shell {
            Shell::Window(w) => w.xdg_surface(),
            Shell::Popup(p) => p.xdg_surface(),
        }
    }
}

impl Drop for Native {
    fn drop(&mut self) {
        if let Some(v) = self.viewport.take() {
            v.destroy();
        }
        if let Some(f) = self.fractional.take() {
            f.destroy();
        }
    }
}

/// AccessKit's handlers for one window: they run on AccessKit's thread and
/// post here.
#[derive(Clone)]
struct A11yHandler {
    tx: Sender,
    window: WindowId,
}

impl A11yHandler {
    fn post(&self, request: A11yRequest) {
        let _ = self.tx.send(Command::Accessibility(self.window, request));
    }
}

impl accesskit::ActivationHandler for A11yHandler {
    fn request_initial_tree(&mut self) -> Option<accesskit::TreeUpdate> {
        // Built on this loop's thread, from the mirror, and given through update_if_active.
        self.post(A11yRequest::InitialTree);
        None
    }
}

impl accesskit::ActionHandler for A11yHandler {
    fn do_action(&mut self, request: accesskit::ActionRequest) {
        self.post(A11yRequest::Action(request));
    }
}

impl accesskit::DeactivationHandler for A11yHandler {
    fn deactivate_accessibility(&mut self) {
        self.post(A11yRequest::Deactivated);
    }
}

struct Pending {
    new: NewNative,
    shown: Option<Shown>,
    cursor: Option<pw_proto::common::Cursor>,
}

pub struct State {
    registry: RegistryState,
    seats: SeatState,
    outputs: OutputState,
    compositor: CompositorState,
    xdg: XdgShell,
    shm: Shm,
    pool: SlotPool,
    /// Both, for exact fractional scales.
    viewporter: Option<(WpViewporter, WpFractionalScaleManagerV1)>,
    shapes: Option<CursorShapeManager>,
    /// keyboard-shortcuts-inhibit, and the windows grabbing the desktop's
    /// shortcuts: desktop mode's canvas, and windows whose apps asked.
    /// Bound: one per native window.
    inhibitor: Option<ZwpKeyboardShortcutsInhibitManagerV1>,
    shortcuts: BTreeMap<WindowId, ZwpKeyboardShortcutsInhibitorV1>,
    /// Bound: one per native window.
    /// Windows whose apps want the desktop's shortcuts, applied as soon as
    /// both the window and the seat exist (either may come after the ask).
    wanted_grabs: std::collections::BTreeSet<WindowId>,
    /// pointer-constraints and relative-pointer: the window whose app locks
    /// or confines the pointer (one at a time, as the protocol has it), whether
    /// the desktop has done it, and relative motion for it while it has.
    constraints: Option<ZwpPointerConstraintsV1>,
    relative: Option<ZwpRelativePointerManagerV1>,
    relative_pointer: Option<ZwpRelativePointerV1>,
    constrained: Option<Constrained>,
    qh: QueueHandle<State>,
    tx: Sender,
    ui: mpsc::UnboundedSender<UiEvent>,
    fonts: echo::Fonts,
    /// Painting's scratch.
    columns: Vec<Option<usize>>,
    natives: BTreeMap<WindowId, Native>,
    /// Popups waiting for their parent to be mapped, with what arrived for
    /// them meanwhile (a picture, a cursor).
    pending: Vec<Pending>,
    seat: Option<WlSeat>,
    keyboard: Option<WlKeyboard>,
    pointer: Option<WlPointer>,
    shape_device: Option<WpCursorShapeDeviceV1>,
    /// An app's cursor picture, and its scale's viewport.
    cursor_surface: Option<(WlSurface, Option<WpViewport>)>,
    cursor_buffer: Option<Buffer>,
    modifiers: Modifiers,
    keyboard_focus: Option<WindowId>,
    /// `keyboard_focus`, for the presenter.
    focus: crate::Focus,
    /// xdg-activation: urgency (a token for no input, which the desktop
    /// takes as asking for attention) and focus from a notification's token.
    activation: Option<ActivationState>,
    pointer_focus: Option<WindowId>,
    /// The pointer's enter serial (for its cursor), and the latest input's
    /// (for a menu's grab).
    enter_serial: u32,
    input_serial: u32,
    /// The last xdg_popup.reposition token used.
    reposition_token: u32,
    /// The desktop's clipboard and primary selection.
    clipboard: clipboard::Clipboard,
    /// The desktop's system bell, if it has one (draft 36).
    bell: Option<XdgSystemBellV1>,
    /// xdg-toplevel-icon, if the desktop has it, and each window's icon
    /// (draft 45) with the buffers the desktop reads it from.
    /// Bound: one per remote window, removed with it.
    toplevel_icons: Option<XdgToplevelIconManagerV1>,
    icons: BTreeMap<WindowId, (pw_proto::common::Icon, Vec<Buffer>)>,
    /// text-input-v3, if the desktop has it: the seat's text input (the
    /// desktop's input method, decision 23), and each window's focused text
    /// field it's told. Bound: one field per remote window, removed with it.
    text_input_manager: Option<ZwpTextInputManagerV3>,
    text_input: Option<text_input::TextInput>,
    text_fields: BTreeMap<WindowId, pw_proto::common::TextField>,
    /// Whether the desktop's keymap numbers keys as evdev does (a real
    /// keyboard's), or its own way (a virtual keyboard's).
    evdev_keycodes: bool,
    /// The desktop's last keymap from a real keyboard (a virtual one's says
    /// nothing of the layout), its active layout, and the table told to the
    /// session (decision 23).
    layout: (Option<String>, u32, Option<pw_proto::common::KeyboardLayout>),
    /// Large cursors: the size to show them at (None: the desktop's, by
    /// cursor-shape), and the theme's shapes drawn for it.
    cursor_size: Option<f64>,
    themed: cursor::Themed,
    /// The event loop, for flashes' and key repeat's timers.
    handle: LoopHandle<'static, State>,
    /// The desktop's key repeat (delay in ms, interval), None when off.
    repeat_info: Option<(u32, std::time::Duration)>,
    /// The key held and its timer: its repeats pace the SDK's (see
    /// `pw_viewer_sdk::aids`). Timed on this thread, beside the
    /// compositor's events, so a release read stops them.
    held: Option<(KeyEvent, smithay_client_toolkit::reexports::calloop::RegistrationToken)>,
    screen_reader: bool,
    exit: bool,
}

impl State {
    fn send(&self, event: UiEvent) {
        let _ = self.ui.send(event);
    }

    fn by_surface(&self, surface: &WlSurface) -> Option<WindowId> {
        self.natives.values().find(|n| n.surface() == surface).map(|n| n.remote)
    }

    fn command(&mut self, command: Command) {
        match command {
            Command::Add(new) => self.add(new),
            Command::Cursor(id, cursor) => {
                if let Some(n) = self.natives.get_mut(&id) {
                    n.cursor = Some(cursor);
                } else if let Some(p) = self.pending.iter_mut().find(|p| p.new.id == id) {
                    p.cursor = Some(cursor);
                }
                if self.pointer_focus == Some(id) {
                    self.apply_cursor(id);
                }
            }
            Command::Reposition(id, positioner, rules) => self.reposition(id, positioner, rules),
            Command::ClipboardOffered(selection, types) => self.session_selection(selection, types),
            Command::ClipboardRequest(request, selection, mime) => self.read_desktop_selection(request, selection, mime),
            Command::ClipboardContents(request, data) => self.paste_contents(request, data),
            Command::DragStarted(id, types, actions, icon) => self.start_session_drag(id, types, actions, icon),
            Command::DragStatus(id, accepted, action, finished) => self.drag_status(id, accepted, action, finished),
            Command::Remove(id) => {
                self.text_fields.remove(&id);
                self.remove(id);
            }
            Command::TextField(id, field) => {
                match field {
                    Some(f) => self.text_fields.insert(id, f),
                    None => self.text_fields.remove(&id),
                };
                if let Some(ti) = self.text_input.as_mut().filter(|ti| ti.entered == Some(id)) {
                    ti.tell(self.text_fields.get(&id));
                }
            }
            Command::State(id, state, on) => {
                use pw_proto::common::WindowState as S;
                if let Some(Shell::Window(w)) = self.natives.get(&id).map(|n| &n.shell) {
                    match (state, on) {
                        (S::Fullscreen, true) => w.set_fullscreen(None),
                        (S::Fullscreen, false) => w.unset_fullscreen(),
                        (S::Maximized, true) => w.set_maximized(),
                        (S::Maximized, false) => w.unset_maximized(),
                        (S::Minimized, true) => w.set_minimized(),
                        (S::Minimized, false) | (S::None, _) => {}
                    }
                }
            }
            Command::Fullscreen(id) => {
                if let Some(Shell::Window(w)) = self.natives.get(&id).map(|n| &n.shell) {
                    w.set_fullscreen(None);
                    // The keyboard grab: while it has the keyboard, the desktop's
                    // own shortcuts reach the session (the desktop may keep one
                    // to get out, and says when the grab is on).
                    self.grab(id, true);
                }
            }
            Command::Grab(id, on) => self.grab(id, on),
            Command::Constrain(id, kind) => self.constrain(id, kind),
            // A Wayland desktop has no menu bars or menus of its own to show
            // them in: not drawn here yet. A menu the app shows is answered
            // as dismissed, so it isn't left waiting.
            Command::MenuBar(..) => {}
            Command::Icon(id, icon) => {
                self.icons.insert(id, (icon, Vec::new()));
                if let Some(Shell::Window(w)) = self.natives.get(&id).map(|n| &n.shell) {
                    let (toplevel, surface) = (w.xdg_toplevel().clone(), w.wl_surface().clone());
                    self.set_icon(id, &toplevel);
                    surface.commit();
                }
            }
            Command::ShowMenu(id, menu, ..) => self.send(UiEvent::MenuChoice { window: id, menu, item: 0 }),
            Command::Title(id, title) => {
                if let Some(n) = self.natives.get_mut(&id) {
                    if let Shell::Window(w) = &n.shell {
                        w.set_title(title.clone());
                    }
                    n.title = title;
                }
            }
            Command::Present(id, shown) => {
                if let Some(n) = self.natives.get_mut(&id) {
                    // Pictures not drawn yet add up.
                    n.damage = match (n.damage, shown.damage) {
                        (None, d) => Some(d),
                        (Some(Some(a)), Some(b)) => Some(Some(union(a, b))),
                        _ => Some(None),
                    };
                    n.shown = Some(shown);
                    n.dirty = true;
                    self.draw(id);
                } else if let Some(p) = self.pending.iter_mut().find(|p| p.new.id == id) {
                    p.shown = Some(shown);
                }
            }
            Command::A11y(id, update) => {
                let Some(n) = self.natives.get_mut(&id) else { return };
                // The core checked it; apply to the copy AccessKit is served from.
                if n.tree.apply(&update).is_ok()
                    && let Some(adapter) = &mut n.accesskit
                {
                    let (tree, title, announcer, scale) = (&n.tree, &n.title, &n.announcer, n.scale);
                    adapter.update_if_active(|| a11y::incremental(tree, &update, title, announcer, scale));
                }
            }
            Command::GraftA11y(canvas, window, update) => {
                let Some(n) = self.natives.get_mut(&canvas) else { return };
                let grafts = n.grafts.get_or_insert_default();
                let updates = grafts.update(window, &update, &n.title, &n.announcer, n.scale);
                if let Some(adapter) = &mut n.accesskit {
                    for u in updates {
                        adapter.update_if_active(|| u);
                    }
                }
            }
            Command::GraftPlaces(canvas, places, focus) => {
                let Some(n) = self.natives.get_mut(&canvas) else { return };
                let grafts = n.grafts.get_or_insert_default();
                let updates = grafts.place(places, focus, &n.title, &n.announcer, n.scale);
                if let Some(adapter) = &mut n.accesskit {
                    for u in updates {
                        adapter.update_if_active(|| u);
                    }
                }
            }
            Command::GraftGone(canvas, window) => {
                if let Some(grafts) = self.natives.get_mut(&canvas).and_then(|n| n.grafts.as_mut()) {
                    grafts.remove(window);
                }
            }
            Command::Announce(id, text, assertive) => {
                let Some(n) = self.natives.get_mut(&id) else { return };
                n.announcer.say(&text, assertive);
                if let Some(adapter) = &mut n.accesskit {
                    let (tree, announcer) = (&n.tree, &n.announcer);
                    adapter.update_if_active(|| a11y::announcement(tree, announcer));
                }
            }
            Command::CursorSize(size) => {
                self.cursor_size = size;
                if let Some(id) = self.pointer_focus {
                    self.apply_cursor(id);
                }
            }
            Command::Bell(id) => {
                if let Some(bell) = &self.bell {
                    bell.ring(self.natives.get(&id).map(|n| n.surface()));
                }
            }
            Command::Flash(id) => self.flash(id),
            Command::Attention(id) => {
                if let (Some(activation), Some(n)) = (&self.activation, self.natives.get(&id)) {
                    let data = RequestData { app_id: None, seat_and_serial: None, surface: Some(n.surface().clone()) };
                    activation.request_token(&self.qh, data);
                }
            }
            Command::Activate(id, token) => {
                if let (Some(activation), Some(n)) = (&self.activation, self.natives.get(&id)) {
                    let surface = n.surface().clone();
                    match token {
                        Some(token) => activation.activate::<State>(&surface, token),
                        // No token from the notification service: the desktop may only mark it.
                        None => {
                            activation.request_token(&self.qh, RequestData { app_id: None, seat_and_serial: None, surface: Some(surface) })
                        }
                    }
                }
            }
            Command::Accessibility(id, request) => self.accessibility(id, request),
            Command::AccessKit(_) => {}
            Command::Quit => self.exit = true,
        }
    }

    fn add(&mut self, new: NewNative) {
        // Announced again after a reconnect: the window it was stays.
        if let Some(n) = self.natives.get_mut(&new.id) {
            if let Shell::Window(w) = &n.shell {
                w.set_title(new.title.clone());
            }
            n.title = new.title;
            n.tree = pw_a11y::Tree::default();
            return;
        }
        // A popup of a window not mapped yet (or itself waiting) waits for it.
        let parent_waits = self.pending.iter().any(|p| p.new.id == new.parent);
        if new.is_popup() && (parent_waits || self.natives.get(&new.parent).is_some_and(|n| !n.mapped)) {
            self.pending.push(Pending { new, shown: None, cursor: None });
            return;
        }
        let surface = match Surface::new(&self.compositor, &self.qh) {
            Ok(s) => s,
            Err(e) => return tracing::error!(error = %e, "making a surface"),
        };
        let wl_surface = surface.wl_surface().clone();
        let (viewport, fractional) = match &self.viewporter {
            Some((viewporter, fractional)) => (
                Some(viewporter.get_viewport(&wl_surface, &self.qh, ())),
                Some(fractional.get_fractional_scale(&wl_surface, &self.qh, wl_surface.clone())),
            ),
            None => (None, None),
        };
        let mut accesskit = None;
        let shell = match self.natives.get(&new.parent).filter(|_| new.is_popup()) {
            Some(parent) => {
                let Some(positioner) = new.positioner.as_ref().and_then(|p| self.positioner(p)) else { return };
                let popup = match Popup::from_surface(Some(parent.xdg_surface()), &positioner, &self.qh, surface, &self.xdg) {
                    Ok(p) => p,
                    Err(e) => return tracing::error!(error = %e, "making a popup"),
                };
                // A menu takes the desktop's popup grab (before its first commit).
                if new.grab
                    && let Some(seat) = &self.seat
                {
                    popup.xdg_popup().grab(seat, self.input_serial);
                }
                popup.wl_surface().commit();
                Shell::Popup(popup)
            }
            None => {
                if new.is_popup() {
                    tracing::warn!(window = new.id, parent = new.parent, "a popup whose parent isn't shown: shown as a window");
                }
                let window = self.xdg.create_window(surface, WindowDecorations::RequestServer, &self.qh);
                window.set_title(new.title.clone());
                if !new.app_id.is_empty() {
                    window.set_app_id(new.app_id.clone());
                }
                if let Some(Shell::Window(parent)) = self.natives.get(&new.parent).map(|n| &n.shell) {
                    window.set_parent(Some(parent));
                }
                self.set_icon(new.id, window.xdg_toplevel());
                window.commit();
                let handler = A11yHandler { tx: self.tx.clone(), window: new.id };
                accesskit = Some(accesskit_unix::Adapter::new(handler.clone(), handler.clone(), handler));
                Shell::Window(window)
            }
        };
        let scale = self.outputs.outputs().filter_map(|o| self.outputs.info(&o)).map(|i| i.scale_factor).max().unwrap_or(1);
        self.natives.insert(
            new.id,
            Native {
                remote: new.id,
                rules: new.rules,
                asked: None,
                viewport,
                fractional,
                shell,
                parent: new.parent,
                size: (new.width.max(1), new.height.max(1)),
                scale: f64::from(scale),
                scale_known: false,
                configured: false,
                suspended: false,
                mapped: false,
                waiting: false,
                dirty: true,
                shown: None,
                buffer: None,
                title: new.title,
                cursor: None,
                accesskit,
                tree: pw_a11y::Tree::default(),
                grafts: None,
                damage: Some(None),
                drawn_at: (0, 0, 0),
                states: Default::default(),
                told: ((new.width.max(1), new.height.max(1)), Default::default(), 1f64.to_bits()),
                drawn_filter: None,
                drawn_alpha: false,
                flashing: false,
                flashes: 0,
                overlaid: false,
                announcer: Default::default(),
            },
        );
        // Its app asked for the desktop's shortcuts before it was made.
        if self.wanted_grabs.contains(&new.id) {
            self.grab(new.id, true);
        }
    }

    /// xdg-positioner's rules from AP's (the same rules, as integers).
    fn positioner(&self, p: &Positioner) -> Option<XdgPositioner> {
        use xdg_positioner::{Anchor, ConstraintAdjustment, Gravity};
        let positioner = match XdgPositioner::new(&self.xdg) {
            Ok(p) => p,
            Err(e) => {
                tracing::error!(error = %e, "making a positioner");
                return None;
            }
        };
        let px = |v: f64| v.round() as i32;
        positioner.set_size(px(p.width).max(1), px(p.height).max(1));
        let a = p.anchor.unwrap_or_default();
        positioner.set_anchor_rect(px(a.x), px(a.y), px(a.width).max(0), px(a.height).max(0));
        let edges = |bits: u32| match (bits & 3, bits & 12) {
            (1, 0) => 1,
            (2, 0) => 2,
            (0, 4) => 3,
            (0, 8) => 4,
            (1, 4) => 5,
            (2, 4) => 6,
            (1, 8) => 7,
            (2, 8) => 8,
            _ => 0,
        };
        positioner.set_anchor(Anchor::try_from(edges(p.anchor_edge)).unwrap_or(Anchor::None));
        positioner.set_gravity(Gravity::try_from(edges(p.gravity)).unwrap_or(Gravity::None));
        positioner.set_offset(px(p.offset_x), px(p.offset_y));
        positioner.set_constraint_adjustment(ConstraintAdjustment::from_bits_truncate(p.adjust & 0x3f));
        Some(positioner)
    }

    /// A popup's new rules: the desktop places it again (xdg_popup.reposition,
    /// xdg-shell 3) and its configure says where, as for a new popup.
    fn reposition(&mut self, id: WindowId, rules: Positioner, number: u32) {
        if let Some(p) = self.pending.iter_mut().find(|p| p.new.id == id) {
            (p.new.positioner, p.new.rules) = (Some(rules), number);
            return;
        }
        let Some(Shell::Popup(popup)) = self.natives.get(&id).map(|n| &n.shell) else { return };
        if popup.xdg_popup().version() < 3 {
            return tracing::debug!(window = id, "the desktop's xdg-shell can't move a popup (before version 3)");
        }
        let Some(positioner) = self.positioner(&rules) else { return };
        self.reposition_token = self.reposition_token.wrapping_add(1);
        popup.reposition(&positioner, self.reposition_token);
        if let Some(n) = self.natives.get_mut(&id) {
            n.asked = Some((self.reposition_token, number));
        }
    }

    /// Makes the popups that were waiting for `parent` to be mapped.
    fn add_waiting(&mut self, parent: WindowId) {
        let (ready, waiting): (Vec<Pending>, Vec<Pending>) =
            std::mem::take(&mut self.pending).into_iter().partition(|p| p.new.parent == parent);
        self.pending = waiting;
        for Pending { new, shown, cursor } in ready {
            let id = new.id;
            self.add(new);
            if let Some(cursor) = cursor {
                self.command(Command::Cursor(id, cursor));
            }
            if let Some(shown) = shown {
                self.command(Command::Present(id, shown));
            }
        }
    }

    /// Removes a window, its popups first (Wayland wants the topmost gone first).
    fn remove(&mut self, id: WindowId) {
        self.pending.retain(|p| p.new.id != id);
        let children: Vec<WindowId> =
            self.natives.values().filter(|n| n.parent == id && matches!(n.shell, Shell::Popup(_))).map(|n| n.remote).collect();
        for child in children {
            self.remove(child);
        }
        self.wanted_grabs.remove(&id);
        if let Some(grab) = self.shortcuts.remove(&id) {
            grab.destroy();
        }
        if self.constrained.as_ref().is_some_and(|c| c.window == id)
            && let Some(c) = self.constrained.take()
        {
            c.handle.destroy();
        }
        self.icons.remove(&id);
        if self.natives.remove(&id).is_some() {
            if self.keyboard_focus == Some(id) {
                self.keyboard_focus = None;
                self.focus.set(None);
                self.hold(None);
            }
            if self.pointer_focus == Some(id) {
                self.pointer_focus = None;
            }
        }
    }

    /// Draws a window's picture if it has one to draw and the desktop can take it.
    fn draw(&mut self, id: WindowId) {
        let Some(n) = self.natives.get_mut(&id) else { return };
        if !n.configured || n.waiting || !n.dirty {
            return;
        }
        // Nothing to draw yet but the window must show something to be mapped.
        if n.shown.is_none() && n.buffer.is_some() {
            n.dirty = false;
            return;
        }
        let (lw, lh) = n.size;
        let (bw, bh, scale) = match n.viewport {
            Some(_) => ((f64::from(lw) * n.scale).round() as u32, (f64::from(lh) * n.scale).round() as u32, n.scale),
            None => {
                let s = n.scale.round().max(1.0);
                (lw * s as u32, lh * s as u32, s)
            }
        };
        let (bw, bh, stride) = (bw.max(1) as i32, bh.max(1) as i32, bw.max(1) as i32 * 4);
        let pool = &mut self.pool;
        let alpha = n.shown.as_ref().is_some_and(|s| s.alpha);
        if n.buffer.as_ref().is_some_and(|b| (b.height(), b.stride()) != (bh, stride) || b.canvas(pool).is_none() || n.drawn_alpha != alpha)
        {
            n.buffer = None;
        }
        // The buffer kept (free again, the compositor done with it) holds the
        // frame drawn last: only what changed since needs painting; a new one
        // needs everything.
        let mut damage = n.damage.take().unwrap_or(Some([0, 0, 0, 0]));
        let base = n.shown.as_ref().and_then(|s| s.filter);
        let filter = if n.flashing { Some(pw_viewer_sdk::visual::flashed(base)) } else { base };
        if n.buffer.is_none() || n.drawn_at != (bw, bh, scale.to_bits()) || n.overlaid || n.drawn_filter != filter {
            damage = None;
        }
        n.drawn_filter = filter;
        n.drawn_at = (bw, bh, scale.to_bits());
        n.overlaid = n.shown.as_ref().is_some_and(|s| s.text.is_some() || s.scroll.is_some());
        if n.buffer.is_none() {
            let format = if alpha { wl_shm::Format::Argb8888 } else { wl_shm::Format::Xrgb8888 };
            match pool.create_buffer(bw, bh, stride, format) {
                Ok((b, _)) => (n.buffer, n.drawn_alpha) = (Some(b), alpha),
                Err(e) => return tracing::warn!(error = %e, "a window buffer"),
            }
        }
        let buffer = n.buffer.as_ref().expect("made above");
        let Some(canvas) = buffer.canvas(pool) else { return };
        let Ok(pixels) = bytemuck::try_cast_slice_mut::<u8, u32>(canvas) else {
            return tracing::warn!("a misaligned shared-memory buffer");
        };
        let region = n.shown.as_ref().and_then(|s| paint::damaged(s, damage, bw as usize, bh as usize, scale));
        // Painted through the flash's filter while it shows.
        if let Some(s) = n.shown.as_mut() {
            s.filter = filter;
        }
        paint::paint_rows(pixels, bw as usize, bh as usize, scale, n.shown.as_ref(), &self.fonts, &mut self.columns, region);
        if let Some(s) = n.shown.as_mut() {
            s.filter = base;
        }
        let surface = n.surface().clone();
        match region {
            Some([x0, y0, x1, y1]) => surface.damage_buffer(x0 as i32, y0 as i32, (x1 - x0) as i32, (y1 - y0) as i32),
            None => surface.damage_buffer(0, 0, bw, bh),
        }
        match &n.viewport {
            Some(v) => v.set_destination(lw as i32, lh as i32),
            None => surface.set_buffer_scale(scale as i32),
        }
        surface.frame(&self.qh, surface.clone());
        if let Err(e) = buffer.attach_to(&surface) {
            return tracing::warn!(error = ?e, "attaching a buffer");
        }
        surface.commit();
        n.waiting = true;
        n.dirty = false;
        // A popup's picture of another size than the desktop gave it: its
        // app drew it for a placement the desktop hasn't said yet (the
        // bridge answers new rules at once), so it's kept for that configure
        // to draw it again at its size.
        let early = matches!(n.shell, Shell::Popup(_))
            && n.shown.as_ref().is_some_and(|s| {
                let logical = |px: u32| (f64::from(px) / s.scale).round() as u32;
                (logical(s.width), logical(s.height)) != n.size
            });
        if n.scale_known && !n.flashing && !early {
            // Let the SDK have the picture back (kept while a flash shows,
            // to paint it plainly after).
            n.shown = None;
        }
        if !std::mem::replace(&mut n.mapped, true) {
            self.add_waiting(id);
        }
    }

    fn scale_changed(&mut self, surface: &WlSurface, scale: f64) {
        let Some(id) = self.by_surface(surface) else { return };
        let n = self.natives.get_mut(&id).expect("found");
        let changed = n.scale != scale;
        (n.scale, n.scale_known) = (scale, true);
        if changed && n.shown.is_some() {
            n.dirty = true;
            self.draw(id);
        } else if !n.dirty {
            // Drawn at this scale already: let the SDK have the picture back.
            n.shown = None;
        }
        self.tell_size(id);
    }

    /// Starts a visual alert on a window: its next paint (the picture the
    /// presenter sends after) is inverted, and a timer ends it.
    fn flash(&mut self, id: WindowId) {
        let Some(n) = self.natives.get_mut(&id) else { return };
        n.flashing = true;
        n.flashes += 1;
        let which = n.flashes;
        let timer = Timer::from_duration(std::time::Duration::from_millis(pw_viewer_sdk::visual::FLASH_MS));
        let ends = self.handle.insert_source(timer, move |_, _, state| {
            state.unflash(id, which);
            TimeoutAction::Drop
        });
        if let Err(e) = ends {
            tracing::warn!(error = %e, "a flash's timer");
            self.unflash(id, which);
        }
    }

    /// Ends a flash (unless a later one started), painting the window plainly.
    fn unflash(&mut self, id: WindowId, which: u64) {
        let Some(n) = self.natives.get_mut(&id) else { return };
        if n.flashes != which {
            return;
        }
        n.flashing = false;
        if n.shown.is_some() {
            n.dirty = true;
            self.draw(id);
        }
    }

    /// Tells the host a toplevel's size, states and scale (draft 35: the
    /// app draws at the desktop's scale while this viewer drives), when
    /// they've changed since it was last told.
    fn tell_size(&mut self, id: WindowId) {
        let Some(n) = self.natives.get_mut(&id) else { return };
        let now = (n.size, n.states, n.scale.to_bits());
        if !matches!(n.shell, Shell::Window(_)) || n.told == now {
            return;
        }
        n.told = now;
        let _ = self.ui.send(UiEvent::Resize { window: id, width: n.size.0, height: n.size.1, scale: n.scale, states: n.states });
    }

    /// Locks or confines the pointer to a window (or lets it go), as its app asked.
    fn constrain(&mut self, id: WindowId, kind: pw_proto::common::ConstraintKind) {
        use pw_proto::common::ConstraintKind as K;
        let wanted = kind != K::None;
        match &self.constrained {
            Some(c) if c.window == id && c.kind == kind => return,
            Some(c) if c.window != id && !wanted => return,
            _ => {}
        }
        if let Some(c) = self.constrained.take() {
            c.handle.destroy();
            if c.active {
                self.send(UiEvent::ConstraintChanged { window: c.window, active: false });
            }
        }
        if !wanted {
            return;
        }
        let (Some(manager), Some(pointer)) = (&self.constraints, &self.pointer) else {
            return tracing::info!("the desktop has no pointer-constraints: the pointer stays free");
        };
        let Some(n) = self.natives.get(&id) else { return };
        let surface = n.surface().clone();
        let handle = match kind {
            K::Lock => ConstraintHandle::Locked(manager.lock_pointer(&surface, pointer, None, Lifetime::Persistent, &self.qh, id)),
            _ => ConstraintHandle::Confined(manager.confine_pointer(&surface, pointer, None, Lifetime::Persistent, &self.qh, id)),
        };
        self.constrained = Some(Constrained { window: id, kind, handle, active: false });
    }

    /// Grabs (or lets go of) the desktop's keyboard shortcuts for a window.
    /// Sets the toplevel's icon (draft 45) to its remote window's, taken
    /// on its next commit: each square picture as a buffer the desktop reads
    /// (premultiplied BGRA is ARGB8888's bytes), kept while it's the icon;
    /// no pictures, none (the desktop's own choice again).
    fn set_icon(&mut self, id: WindowId, toplevel: &XdgToplevel) {
        let (Some(manager), Some((icon, buffers))) = (&self.toplevel_icons, self.icons.get_mut(&id)) else { return };
        if icon.images.is_empty() {
            buffers.clear();
            return manager.set_icon(toplevel, None);
        }
        let made = manager.create_icon(&self.qh, ());
        let mut kept = Vec::with_capacity(icon.images.len());
        // The protocol takes square pictures only.
        for image in icon.images.iter().filter(|i| i.width == i.height && i.width > 0) {
            let side = image.width as i32;
            let Ok((buffer, canvas)) = self.pool.create_buffer(side, side, side * 4, wl_shm::Format::Argb8888) else { continue };
            let Some(row) = canvas.get_mut(..image.pixels.len()) else { continue };
            row.copy_from_slice(&image.pixels);
            made.add_buffer(buffer.wl_buffer(), 1);
            kept.push(buffer);
        }
        manager.set_icon(toplevel, (!kept.is_empty()).then_some(&made));
        made.destroy();
        *buffers = kept;
    }

    fn grab(&mut self, id: WindowId, on: bool) {
        if !on {
            self.wanted_grabs.remove(&id);
            if let Some(grab) = self.shortcuts.remove(&id) {
                grab.destroy();
            }
            return;
        }
        self.wanted_grabs.insert(id);
        if self.shortcuts.contains_key(&id) {
            return;
        }
        let Some(Shell::Window(w)) = self.natives.get(&id).map(|n| &n.shell) else { return };
        match (&self.inhibitor, &self.seat) {
            (Some(manager), Some(seat)) => {
                let grab = manager.inhibit_shortcuts(w.wl_surface(), seat, &self.qh, ());
                self.shortcuts.insert(id, grab);
            }
            (None, _) => tracing::info!("the desktop has no keyboard-shortcuts-inhibit: its shortcuts stay its own"),
            _ => {}
        }
    }

    fn accessibility(&mut self, id: WindowId, request: A11yRequest) {
        let Some(n) = self.natives.get_mut(&id) else { return };
        match request {
            A11yRequest::InitialTree => {
                if let Some(adapter) = &mut n.accesskit {
                    let (tree, title, announcer, scale) = (&n.tree, &n.title, &n.announcer, n.scale);
                    match &n.grafts {
                        Some(grafts) => {
                            for u in grafts.full(title, announcer, scale) {
                                adapter.update_if_active(|| u);
                            }
                        }
                        None => adapter.update_if_active(|| a11y::full(tree, title, announcer, scale)),
                    }
                }
                if !self.screen_reader {
                    self.screen_reader = true;
                    self.send(UiEvent::ScreenReader { active: true });
                }
            }
            A11yRequest::Action(request) => {
                // In desktop mode, for the window whose subtree it's in.
                let target = match &n.grafts {
                    Some(grafts) if request.target_tree != accesskit::TreeId::ROOT => grafts.action(&request),
                    _ => a11y::action(&request).map(|a| (id, a)),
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

    /// Shows the window's cursor while the pointer is over it.
    fn apply_cursor(&mut self, id: WindowId) {
        let Some(pointer) = &self.pointer else { return };
        let serial = self.enter_serial;
        let cursor = self.natives.get(&id).and_then(|n| n.cursor.clone()).unwrap_or_default();
        // Large cursors: a size the desktop wouldn't draw makes a picture.
        let scale = self.natives.get(&id).map_or(1.0, |n| n.scale);
        let cursor = cursor::sized(&cursor, self.cursor_size, scale, &mut self.themed);
        if let Some(CursorKind::Image(image)) = &cursor.cursor {
            return self.picture_cursor(image);
        }
        match cursor::look(&cursor) {
            cursor::Look::Hidden => pointer.set_cursor(serial, None, 0, 0),
            cursor::Look::Shape(icon) => match &self.shape_device {
                Some(device) => device.set_shape(serial, shape(icon)),
                None => tracing::debug!("no cursor-shape-v1: the desktop's cursor stays"),
            },
            cursor::Look::Picture { .. } => unreachable!("handled above"),
        }
    }

    /// An app's own cursor: its premultiplied BGRA is wl_shm's ARGB8888 as is.
    fn picture_cursor(&mut self, image: &pw_proto::common::CursorImage) {
        let Some(pointer) = self.pointer.clone() else { return };
        if self.cursor_surface.is_none() {
            let surface = self.compositor.create_surface(&self.qh);
            let viewport = self.viewporter.as_ref().map(|(v, _)| v.get_viewport(&surface, &self.qh, ()));
            self.cursor_surface = Some((surface, viewport));
        }
        let (surface, viewport) = self.cursor_surface.as_ref().expect("made above");
        let (w, h) = (image.width as i32, image.height as i32);
        let Ok((buffer, canvas)) = self.pool.create_buffer(w, h, w * 4, wl_shm::Format::Argb8888) else { return };
        canvas.copy_from_slice(&image.pixels);
        let logical = |v: u32| ((f64::from(v) / image.scale).round() as i32).max(1);
        match viewport {
            Some(v) => v.set_destination(logical(image.width), logical(image.height)),
            None => surface.set_buffer_scale(1),
        }
        let at = |v: u32| if viewport.is_some() { (f64::from(v) / image.scale).round() as i32 } else { v as i32 };
        pointer.set_cursor(self.enter_serial, Some(surface), at(image.hotspot_x), at(image.hotspot_y));
        surface.damage_buffer(0, 0, w, h);
        if buffer.attach_to(surface).is_ok() {
            surface.commit();
        }
        self.cursor_buffer = Some(buffer);
    }

    /// Holds `key` (pressed), or lets go of the key held (None): while
    /// held, the desktop's repeat sends it again as a repeat each interval
    /// past the delay.
    fn hold(&mut self, key: Option<KeyEvent>) {
        if let Some((_, token)) = self.held.take() {
            self.handle.remove(token);
        }
        let (Some(key), Some((delay, gap))) = (key, self.repeat_info) else { return };
        let timer = Timer::from_duration(std::time::Duration::from_millis(u64::from(delay)));
        let repeat = move |_, _: &mut (), state: &mut State| match &state.held {
            Some((key, _)) => {
                let key = key.clone();
                state.key(&key, true, true);
                TimeoutAction::ToDuration(gap)
            }
            None => TimeoutAction::Drop,
        };
        match self.handle.insert_source(timer, repeat) {
            Ok(token) => self.held = Some((key, token)),
            Err(e) => tracing::warn!(error = %e, "no key repeat timer"),
        }
    }

    /// A key pressed, released or repeated (sctk's repeats, which pace the
    /// SDK's: see `pw_viewer_sdk::aids`).
    fn key(&mut self, event: &KeyEvent, pressed: bool, repeat: bool) {
        let Some(window) = self.keyboard_focus else { return };
        let m = self.modifiers;
        // A real keyboard's key by its keycode; a virtual keyboard's by its
        // symbol, with Shift around it where a US keyboard needs it (apps
        // and bridges play keys by code).
        let (code, shift) = if self.evdev_keycodes {
            (pw_keymap::code_from_evdev(event.raw_code), false)
        } else {
            let name = event.keysym.name().map(|n| n.trim_start_matches("XK_").to_string()).unwrap_or_default();
            pw_keymap::code_for_symbol(&name, event.keysym.key_char()).map_or((None, false), |(c, s)| (Some(c), s && !m.shift))
        };
        let Some(code) = code else {
            return tracing::debug!(evdev = event.raw_code, keysym = ?event.keysym, "a key with no W3C code");
        };
        // The desktop's time beside the log's shows how late keys are read.
        tracing::debug!(code, pressed, time = event.time, "key");
        let key = key_name(event.keysym, event.utf8.as_deref());
        let modifiers = keys::modifiers(m.shift || shift, m.ctrl, m.alt, m.logo);
        let shifted = |pressed: bool| {
            keys::events("ShiftLeft".into(), "Shift".into(), pressed, false, keys::modifiers(pressed, m.ctrl, m.alt, m.logo), None)
        };
        let mut events = Vec::new();
        if shift && pressed && !repeat {
            events.extend(shifted(true));
        }
        events.extend(keys::events(code.to_string(), key, pressed, repeat, modifiers, event.utf8.as_deref()));
        if shift && !pressed {
            events.extend(shifted(false));
        }
        for event in events {
            self.send(UiEvent::Input { window, event });
        }
    }
}

/// W3C's `key`: a named key's name, else the character the layout makes.
fn key_name(keysym: Keysym, utf8: Option<&str>) -> String {
    if let Some(name) = keysym.name().and_then(|n| keys::named_key(n.trim_start_matches("XK_"))) {
        return name.to_string();
    }
    match keysym.key_char().filter(|c| !c.is_control()) {
        Some(c) => c.to_string(),
        None => utf8.filter(|t| !t.chars().any(char::is_control)).map_or_else(|| "Unidentified".to_string(), str::to_string),
    }
}

/// A CSS cursor as cursor-shape-v1's (the same names).
fn shape(icon: CursorIcon) -> Shape {
    match icon {
        CursorIcon::ContextMenu => Shape::ContextMenu,
        CursorIcon::Help => Shape::Help,
        CursorIcon::Pointer => Shape::Pointer,
        CursorIcon::Progress => Shape::Progress,
        CursorIcon::Wait => Shape::Wait,
        CursorIcon::Cell => Shape::Cell,
        CursorIcon::Crosshair => Shape::Crosshair,
        CursorIcon::Text => Shape::Text,
        CursorIcon::VerticalText => Shape::VerticalText,
        CursorIcon::Alias => Shape::Alias,
        CursorIcon::Copy => Shape::Copy,
        CursorIcon::Move => Shape::Move,
        CursorIcon::NoDrop => Shape::NoDrop,
        CursorIcon::NotAllowed => Shape::NotAllowed,
        CursorIcon::Grab => Shape::Grab,
        CursorIcon::Grabbing => Shape::Grabbing,
        CursorIcon::EResize => Shape::EResize,
        CursorIcon::NResize => Shape::NResize,
        CursorIcon::NeResize => Shape::NeResize,
        CursorIcon::NwResize => Shape::NwResize,
        CursorIcon::SResize => Shape::SResize,
        CursorIcon::SeResize => Shape::SeResize,
        CursorIcon::SwResize => Shape::SwResize,
        CursorIcon::WResize => Shape::WResize,
        CursorIcon::EwResize => Shape::EwResize,
        CursorIcon::NsResize => Shape::NsResize,
        CursorIcon::NeswResize => Shape::NeswResize,
        CursorIcon::NwseResize => Shape::NwseResize,
        CursorIcon::ColResize => Shape::ColResize,
        CursorIcon::RowResize => Shape::RowResize,
        CursorIcon::AllScroll => Shape::AllScroll,
        CursorIcon::ZoomIn => Shape::ZoomIn,
        CursorIcon::ZoomOut => Shape::ZoomOut,
        _ => Shape::Default,
    }
}

/// Linux's button codes (BTN_LEFT, 0x110, on) as the protocol's numbers.
fn button(code: u32) -> u32 {
    match code {
        0x110 => 0,
        0x112 => 1,
        0x111 => 2,
        0x113 => 3,
        0x114 => 4,
        other => other.saturating_sub(0x110),
    }
}

impl CompositorHandler for State {
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &WlSurface, factor: i32) {
        // Whole scales only without fractional scaling.
        if self.viewporter.is_none() {
            self.scale_changed(surface, f64::from(factor));
        }
    }

    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: wl_output::Transform) {}

    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &WlSurface, _time: u32) {
        let Some(id) = self.by_surface(surface) else { return };
        let n = self.natives.get_mut(&id).expect("found");
        n.waiting = false;
        self.draw(id);
    }

    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: &wl_output::WlOutput) {}
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: &wl_output::WlOutput) {}
}

impl WindowHandler for State {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, window: &Window) {
        if let Some(id) = self.natives.values().find(|n| matches!(&n.shell, Shell::Window(w) if w == window)).map(|n| n.remote) {
            self.send(UiEvent::Close { window: id });
        }
    }

    fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, window: &Window, configure: WindowConfigure, _serial: u32) {
        let Some(id) = self.natives.values().find(|n| matches!(&n.shell, Shell::Window(w) if w == window)).map(|n| n.remote) else {
            return;
        };
        let n = self.natives.get_mut(&id).expect("found");
        let size = match configure.new_size {
            (Some(w), Some(h)) => (w.get(), h.get()),
            _ => n.size,
        };
        use smithay_client_toolkit::reexports::csd_frame::WindowState as Xdg;
        let states = pw_proto::common::WindowStates {
            fullscreen: configure.state.contains(Xdg::FULLSCREEN),
            maximized: configure.state.contains(Xdg::MAXIMIZED),
        };
        (n.size, n.states) = (size, states);
        self.tell_size(id);
        let n = self.natives.get_mut(&id).expect("found");
        let suspended = configure.state.contains(smithay_client_toolkit::reexports::csd_frame::WindowState::SUSPENDED);
        if suspended != n.suspended {
            n.suspended = suspended;
            let _ = self.ui.send(UiEvent::WindowShown { window: id, shown: !suspended });
        }
        n.configured = true;
        n.dirty = true;
        self.draw(id);
    }
}

impl PopupHandler for State {
    fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, popup: &Popup, config: PopupConfigure) {
        let Some(id) = self.natives.values().find(|n| matches!(&n.shell, Shell::Popup(p) if p == popup)).map(|n| n.remote) else {
            return;
        };
        let n = self.natives.get_mut(&id).expect("found");
        n.size = (config.width.max(1) as u32, config.height.max(1) as u32);
        n.configured = true;
        n.dirty = true;
        // The rules it answers: the last reposition's, once the desktop says
        // so; else those it answered before (so the host drops it, if they
        // were replaced since).
        if let (ConfigureKind::Reposition { token }, Some((asked, rules))) = (&config.kind, n.asked)
            && *token == asked
        {
            (n.rules, n.asked) = (rules, None);
        }
        let rules = n.rules;
        let geometry = Rect {
            x: f64::from(config.position.0),
            y: f64::from(config.position.1),
            width: f64::from(n.size.0),
            height: f64::from(n.size.1),
        };
        // Whether it waits for a frame: the move shows with its next commit.
        tracing::debug!(window = id, ?geometry, rules, waiting = n.waiting, "popup placed by the desktop");
        self.send(UiEvent::PopupPlaced { window: id, geometry, rules });
        self.draw(id);
    }

    /// The desktop dismissed it (a click outside): the app closes it.
    fn done(&mut self, _: &Connection, _: &QueueHandle<Self>, popup: &Popup) {
        if let Some(id) = self.natives.values().find(|n| matches!(&n.shell, Shell::Popup(p) if p == popup)).map(|n| n.remote) {
            tracing::debug!(window = id, "popup dismissed by the desktop");
            self.send(UiEvent::Close { window: id });
        }
    }
}

impl SeatHandler for State {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }

    /// The clipboard's devices at once (see `run`).
    fn new_seat(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: WlSeat) {
        self.clipboard.seat(qh, &seat);
    }

    fn new_capability(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: WlSeat, capability: Capability) {
        let first = self.seat.is_none();
        self.seat = Some(seat.clone());
        // Grabs asked for before the seat came.
        if first {
            for id in self.wanted_grabs.clone() {
                self.grab(id, true);
            }
        }
        self.clipboard.seat(qh, &seat);
        if capability == Capability::Keyboard && self.keyboard.is_none() {
            // Not sctk's repeating keyboard: 0.19 drops presses with repeat
            // off (fixed in 0.20, docs/upstream.md); this adapter times
            // repeats itself (`State::hold`).
            match self.seats.get_keyboard(qh, &seat, None) {
                Ok(k) => self.keyboard = Some(k),
                Err(e) => tracing::warn!(error = %e, "no keyboard"),
            }
            if self.text_input.is_none()
                && let Some(manager) = &self.text_input_manager
            {
                self.text_input = Some(text_input::TextInput::new(manager.get_text_input(&seat, qh, ())));
            }
        }
        if capability == Capability::Pointer && self.pointer.is_none() {
            match self.seats.get_pointer(qh, &seat) {
                Ok(p) => {
                    self.shape_device = self.shapes.as_ref().map(|s| s.get_shape_device(&p, qh));
                    self.relative_pointer = self.relative.as_ref().map(|r| r.get_relative_pointer(&p, qh, ()));
                    self.pointer = Some(p);
                }
                Err(e) => tracing::warn!(error = %e, "no pointer"),
            }
        }
    }

    fn remove_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlSeat, capability: Capability) {
        if capability == Capability::Keyboard
            && let Some(k) = self.keyboard.take()
        {
            k.release();
        }
        if capability == Capability::Pointer
            && let Some(p) = self.pointer.take()
        {
            if let Some(d) = self.shape_device.take() {
                d.destroy();
            }
            p.release();
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlSeat) {}
}

impl State {
    /// The desktop's layout as a table for the session, if it changed.
    fn tell_layout(&mut self) {
        let Some(table) = self.layout.0.clone().and_then(|k| crate::layout_table::from_keymap(k, self.layout.1)) else { return };
        if self.layout.2.as_ref() != Some(&table) {
            tracing::debug!(keys = table.keys.len(), group = self.layout.1, "the desktop's keyboard layout");
            self.layout.2 = Some(table.clone());
            self.send(UiEvent::KeyboardLayout(table));
        }
    }
}

impl KeyboardHandler for State {
    fn enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlKeyboard, surface: &WlSurface, serial: u32, _: &[u32], _: &[Keysym]) {
        self.keyboard_focus = self.by_surface(surface);
        self.focus.set(self.keyboard_focus);
        // The enter's serial lets the viewer set the selection: the session's, if it changed meanwhile.
        self.input_serial = serial;
        if self.keyboard_focus.is_some() {
            self.set_waiting_selections();
        }
        if let Some(adapter) = self.keyboard_focus.and_then(|id| self.natives.get_mut(&id)).and_then(|n| n.accesskit.as_mut()) {
            adapter.update_window_focus_state(true);
        }
        // The app shows itself active (draft 37).
        if let Some(window) = self.keyboard_focus {
            self.send(UiEvent::Input { window, event: InputEvent::KeyboardFocus { focused: true } });
        }
    }

    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlKeyboard, surface: &WlSurface, _: u32) {
        if let Some(id) = self.by_surface(surface) {
            if let Some(adapter) = self.natives.get_mut(&id).and_then(|n| n.accesskit.as_mut()) {
                adapter.update_window_focus_state(false);
            }
            if self.keyboard_focus == Some(id) {
                self.keyboard_focus = None;
                self.focus.set(None);
                self.hold(None);
            }
            self.send(UiEvent::Input { window: id, event: InputEvent::KeyboardFocus { focused: false } });
        }
    }

    fn press_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlKeyboard, serial: u32, event: KeyEvent) {
        self.input_serial = serial;
        self.key(&event, true, false);
        // Modifiers don't repeat, nor stop the key held from repeating.
        if !event.keysym.is_modifier_key() {
            self.hold(Some(event));
        }
    }

    fn release_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlKeyboard, _: u32, event: KeyEvent) {
        if self.held.as_ref().is_some_and(|(held, _)| held.raw_code == event.raw_code) {
            self.hold(None);
        }
        self.key(&event, false, false);
    }

    fn update_modifiers(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlKeyboard, _: u32, modifiers: Modifiers, group: u32) {
        self.modifiers = modifiers;
        // Another of the desktop's layouts (us,de with a switch).
        if group != self.layout.1 {
            self.layout.1 = group;
            self.tell_layout();
        }
    }

    /// A virtual keyboard's keymap numbers keys its own way: their codes
    /// come from their symbols then.
    fn update_keymap(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        keymap: smithay_client_toolkit::seat::keyboard::Keymap<'_>,
    ) {
        let text = keymap.as_string();
        self.evdev_keycodes = pw_keymap::evdev_keycodes(&text);
        tracing::debug!(evdev = self.evdev_keycodes, "the desktop's keymap");
        if self.evdev_keycodes {
            self.layout.0 = Some(text);
            self.tell_layout();
        }
    }

    /// The desktop's key repeat: the SDK repeats held keys at it.
    fn update_repeat_info(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        info: smithay_client_toolkit::seat::keyboard::RepeatInfo,
    ) {
        use smithay_client_toolkit::seat::keyboard::RepeatInfo;
        let (delay_ms, rate) = match info {
            RepeatInfo::Repeat { rate, delay } => (delay, rate.get()),
            RepeatInfo::Disable => (0, 0),
        };
        self.repeat_info = (rate > 0).then(|| (delay_ms, std::time::Duration::from_micros(1_000_000 / u64::from(rate))));
        if self.repeat_info.is_none() {
            self.hold(None);
        }
        self.send(UiEvent::KeyRepeat { delay_ms, rate });
    }
}

impl PointerHandler for State {
    fn pointer_frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlPointer, events: &[PointerEvent]) {
        for e in events {
            let Some(window) = self.by_surface(&e.surface) else { continue };
            let (x, y) = e.position;
            let event = match e.kind {
                PointerEventKind::Enter { serial } => {
                    (self.pointer_focus, self.enter_serial) = (Some(window), serial);
                    self.apply_cursor(window);
                    InputEvent::PointerMotion { x, y }
                }
                PointerEventKind::Leave { .. } => {
                    if self.pointer_focus == Some(window) {
                        self.pointer_focus = None;
                    }
                    InputEvent::PointerLeave
                }
                PointerEventKind::Motion { .. } => InputEvent::PointerMotion { x, y },
                PointerEventKind::Press { button: code, serial, .. } => {
                    self.input_serial = serial;
                    InputEvent::PointerButton { button: button(code), pressed: true }
                }
                PointerEventKind::Release { button: code, .. } => InputEvent::PointerButton { button: button(code), pressed: false },
                PointerEventKind::Axis { horizontal, vertical, .. } => {
                    // Wheels in lines (notches), touchpads in pixels; both positive down/right, as W3C's.
                    let delta = |a: smithay_client_toolkit::seat::pointer::AxisScroll| {
                        if a.discrete != 0 { f64::from(a.discrete) * LINE_PIXELS } else { a.absolute }
                    };
                    let (dx, dy) = (delta(horizontal), delta(vertical));
                    if dx == 0.0 && dy == 0.0 {
                        continue;
                    }
                    InputEvent::Scroll { dx, dy }
                }
            };
            self.send(UiEvent::Input { window, event });
        }
    }
}

impl OutputHandler for State {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl ShmHandler for State {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for State {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

/// A window's pointer constraint on the desktop.
struct Constrained {
    window: WindowId,
    kind: pw_proto::common::ConstraintKind,
    handle: ConstraintHandle,
    /// The desktop has locked or confined it.
    active: bool,
}

enum ConstraintHandle {
    Locked(ZwpLockedPointerV1),
    Confined(ZwpConfinedPointerV1),
}

impl ConstraintHandle {
    fn destroy(self) {
        match self {
            ConstraintHandle::Locked(l) => l.destroy(),
            ConstraintHandle::Confined(c) => c.destroy(),
        }
    }
}

impl State {
    /// The desktop locked or confined the pointer (or let it go): the session hears.
    fn constraint_active(&mut self, window: WindowId, active: bool) {
        let Some(c) = self.constrained.as_mut().filter(|c| c.window == window) else { return };
        if c.active != active {
            c.active = active;
            tracing::info!(window, active, "pointer constraint");
            self.send(UiEvent::ConstraintChanged { window, active });
        }
    }
}

impl Dispatch<ZwpPointerConstraintsV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwpPointerConstraintsV1,
        _: <ZwpPointerConstraintsV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpLockedPointerV1, WindowId> for State {
    fn event(
        state: &mut Self,
        _: &ZwpLockedPointerV1,
        event: zwp_locked_pointer_v1::Event,
        window: &WindowId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_locked_pointer_v1::Event::Locked => state.constraint_active(*window, true),
            zwp_locked_pointer_v1::Event::Unlocked => state.constraint_active(*window, false),
            _ => {}
        }
    }
}

impl Dispatch<ZwpConfinedPointerV1, WindowId> for State {
    fn event(
        state: &mut Self,
        _: &ZwpConfinedPointerV1,
        event: zwp_confined_pointer_v1::Event,
        window: &WindowId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_confined_pointer_v1::Event::Confined => state.constraint_active(*window, true),
            zwp_confined_pointer_v1::Event::Unconfined => state.constraint_active(*window, false),
            _ => {}
        }
    }
}

impl Dispatch<ZwpTextInputManagerV3, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwpTextInputManagerV3,
        _: <ZwpTextInputManagerV3 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// The desktop's input method on the window with the keys: enabled there
/// and told its field; its edits, at each `done`, the window's text.
impl Dispatch<ZwpTextInputV3, ()> for State {
    fn event(state: &mut Self, _: &ZwpTextInputV3, event: zwp_text_input_v3::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        let window = match &event {
            zwp_text_input_v3::Event::Enter { surface } => state.by_surface(surface),
            _ => None,
        };
        let Some(ti) = state.text_input.as_mut() else { return };
        match event {
            zwp_text_input_v3::Event::Enter { .. } => {
                ti.entered = window;
                if let Some(id) = window {
                    ti.enable(state.text_fields.get(&id));
                }
            }
            zwp_text_input_v3::Event::Leave { .. } => {
                let left = ti.entered.take();
                ti.object.disable();
                ti.object.commit();
                // What it was composing goes with it.
                if std::mem::take(&mut ti.composing)
                    && let Some(window) = left
                {
                    let edit = pw_proto::common::TextEdit::Preedit { revision: 0, text: String::new(), cursor: 0, segments: Vec::new() };
                    state.send(UiEvent::Input { window, event: InputEvent::Text(edit) });
                }
            }
            zwp_text_input_v3::Event::PreeditString { text, cursor_begin, .. } => {
                ti.pending.preedit = text.filter(|t| !t.is_empty()).map(|t| (t, cursor_begin));
            }
            zwp_text_input_v3::Event::CommitString { text } => ti.pending.commit = text,
            zwp_text_input_v3::Event::DeleteSurroundingText { before_length, after_length } => {
                ti.pending.delete = (before_length, after_length);
            }
            zwp_text_input_v3::Event::Done { .. } => {
                let edits = ti.done();
                if let Some(window) = ti.entered {
                    tracing::debug!(edits = edits.len(), "the desktop's input method");
                    for edit in edits {
                        state.send(UiEvent::Input { window, event: InputEvent::Text(edit) });
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpRelativePointerManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwpRelativePointerManagerV1,
        _: <ZwpRelativePointerManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpRelativePointerV1, ()> for State {
    /// Unaccelerated motion goes to the window whose pointer is locked, while it is.
    fn event(
        state: &mut Self,
        _: &ZwpRelativePointerV1,
        event: zwp_relative_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_relative_pointer_v1::Event::RelativeMotion { dx_unaccel, dy_unaccel, .. } = event
            && let Some(c) = state.constrained.as_ref().filter(|c| c.active)
        {
            let window = c.window;
            state.send(UiEvent::Input { window, event: pw_proto::common::InputEvent::PointerRelative { dx: dx_unaccel, dy: dy_unaccel } });
        }
    }
}

impl Dispatch<ZwpKeyboardShortcutsInhibitManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwpKeyboardShortcutsInhibitManagerV1,
        _: <ZwpKeyboardShortcutsInhibitManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpKeyboardShortcutsInhibitorV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwpKeyboardShortcutsInhibitorV1,
        event: zwp_keyboard_shortcuts_inhibitor_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_keyboard_shortcuts_inhibitor_v1::Event::Active => {
                tracing::info!("keyboard grab on: the desktop's shortcuts go to the session")
            }
            zwp_keyboard_shortcuts_inhibitor_v1::Event::Inactive => tracing::info!("keyboard grab off"),
            _ => {}
        }
    }
}

impl Dispatch<XdgToplevelIconManagerV1, ()> for State {
    // The sizes the desktop prefers: viewers are sent up to four, all given.
    fn event(
        _: &mut Self,
        _: &XdgToplevelIconManagerV1,
        _: <XdgToplevelIconManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<XdgToplevelIconV1, ()> for State {
    fn event(_: &mut Self, _: &XdgToplevelIconV1, _: <XdgToplevelIconV1 as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<XdgSystemBellV1, ()> for State {
    fn event(_: &mut Self, _: &XdgSystemBellV1, _: <XdgSystemBellV1 as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<WpViewporter, ()> for State {
    fn event(_: &mut Self, _: &WpViewporter, _: <WpViewporter as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<WpViewport, ()> for State {
    fn event(_: &mut Self, _: &WpViewport, _: <WpViewport as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<WpFractionalScaleManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &WpFractionalScaleManagerV1,
        _: <WpFractionalScaleManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpFractionalScaleV1, WlSurface> for State {
    fn event(
        state: &mut Self,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        surface: &WlSurface,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            // In 120ths.
            state.scale_changed(surface, f64::from(scale) / 120.0);
        }
    }
}

delegate_compositor!(State);
delegate_output!(State);
delegate_shm!(State);
delegate_seat!(State);
delegate_keyboard!(State);
delegate_pointer!(State);
delegate_xdg_shell!(State);
delegate_xdg_window!(State);
delegate_xdg_popup!(State);
delegate_registry!(State);
delegate_activation!(State);

impl ActivationHandler for State {
    type RequestData = RequestData;

    /// A token for no input: activating with it asks for attention.
    fn new_token(&mut self, token: String, data: &RequestData) {
        if let (Some(activation), Some(surface)) = (&self.activation, &data.surface) {
            activation.activate::<State>(surface, token);
        }
    }
}

/// The smallest rectangle (x, y, width, height) holding both.
fn union(a: [u32; 4], b: [u32; 4]) -> [u32; 4] {
    let (x0, y0) = (a[0].min(b[0]), a[1].min(b[1]));
    let (x1, y1) = ((a[0] + a[2]).max(b[0] + b[2]), (a[1] + a[3]).max(b[1] + b[3]));
    [x0, y0, x1 - x0, y1 - y0]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_get_w3c_names_or_their_characters() {
        assert_eq!(key_name(Keysym::BackSpace, None), "Backspace");
        assert_eq!(key_name(Keysym::Return, Some("\r")), "Enter");
        assert_eq!(key_name(Keysym::y, Some("y")), "y");
        // Released keys have no text; their character still names them.
        assert_eq!(key_name(Keysym::y, None), "y");
    }

    #[test]
    fn buttons_and_cursors_map_one_to_one() {
        assert_eq!([0x110, 0x111, 0x112, 0x113, 0x114].map(button), [0, 2, 1, 3, 4]);
        assert_eq!(shape(CursorIcon::Text), Shape::Text);
        assert_eq!(shape(CursorIcon::NwseResize), Shape::NwseResize);
    }
}
