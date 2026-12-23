//! The compositor half: a headless Smithay compositor that never renders and
//! never touches pixels. Each client buffer is shared with the host once (its
//! shm pool's descriptor through libap, or a dmabuf's planes when the host
//! reads GPU buffers: `gpu.rs`); each commit shows the window's picture in
//! that buffer whole, cropped to the window geometry, naming the damaged
//! rectangles (AP draft 38). The host reads those from there with one copy
//! when a viewer needs them, or passes the buffer to local viewers uncopied
//! (VP draft 38). Popups are
//! windows of their own (role popup, with their parent and xdg-positioner's
//! rules as AP's positioner), so viewers show them as the desktop's popups,
//! unclipped by their parent; where a viewer put one comes back as
//! PopupConfigured and goes to the app as xdg_popup.configure. Toplevels
//! with a parent are dialogs of it.
//!
//! A buffer goes back to its client once it's no longer the latest on its
//! surface and the host has copied every commit naming it (CommitCopied), as
//! Weston holds the buffer it shows. A window's frame callbacks fire when the
//! host says its last commit was taken (FrameDone), so apps draw at the pace
//! viewers consume and go idle when none is attached. Input from the host
//! goes to the Wayland seat, and each commit reports the last input applied.
//!
//! Each Wayland client is an app of its own to the host: its own AP
//! connection, opened when its first window shows, named by its app id
//! (else its process's name), and closed when it disconnects. So legacy apps
//! get their own identity, limits and grants, and the host closing one (a
//! protocol error) disconnects only that client. The clipboard and primary
//! selection stay on the bridge's own connection: the seat has one selection
//! for all its clients.

mod drag;

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    ffi::OsString,
    path::PathBuf,
    sync::Arc,
    time::Instant,
};

use anyhow::{Context, Result};
use pw_libap::{
    BufferId, Connection, ConstraintKind, CursorShape, Event as ApEvent, IconImage, InputEvent, LogicalRect, NewWindow, PixelFormat,
    Positioner, Region, Source, TextCaret, TextField, Window as ApWindow, WindowRole, WindowState, WindowStates,
};

use crate::{
    bus, gpu, layout, status,
    text_input::{CaretChange, TextInputs},
};
use smithay::{
    backend::{
        allocator::{Buffer as _, dmabuf::Dmabuf},
        input::{Axis, AxisSource, ButtonState, KeyState},
    },
    delegate_dispatch2,
    desktop::{PopupKind, utils::send_frames_surface_tree},
    input::{
        Seat, SeatHandler, SeatState,
        keyboard::{FilterResult, Keycode, XkbConfig},
        pointer::{AxisFrame, ButtonEvent, CursorImageStatus, CursorImageSurfaceData, MotionEvent},
    },
    output::{Mode as OutputMode, Output, PhysicalProperties, Scale, Subpixel},
    reexports::{
        calloop::{
            EventLoop, Interest, LoopHandle, LoopSignal, Mode, PostAction,
            channel::Event as ChannelEvent,
            generic::Generic,
            timer::{TimeoutAction, Timer},
        },
        wayland_protocols::wp::text_input::zv3::server::{
            zwp_text_input_manager_v3::{self, ZwpTextInputManagerV3},
            zwp_text_input_v3::{self, ZwpTextInputV3},
        },
        wayland_protocols::xdg::{
            decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode,
            shell::server::{xdg_positioner, xdg_toplevel},
        },
        wayland_server::{
            Client, DataInit, Display, DisplayHandle, New, Resource,
            backend::{ClientData, ClientId, DisconnectReason, ObjectId},
            protocol::{wl_buffer::WlBuffer, wl_seat, wl_shm, wl_surface::WlSurface},
        },
    },
    utils::{SERIAL_COUNTER, Serial, Transform},
    wayland::{
        Dispatch2, GlobalDispatch2,
        buffer::BufferHandler,
        compositor::{
            BufferAssignment, CompositorClientState, CompositorHandler, CompositorState, Damage, SurfaceAttributes, get_role,
            send_surface_state, with_states,
        },
        cursor_shape::CursorShapeManagerState,
        dmabuf::{DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier, get_dmabuf},
        fractional_scale::{FractionalScaleHandler, FractionalScaleManagerState, with_fractional_scale},
        output::{OutputHandler, OutputManagerState},
        selection::{
            SelectionHandler, SelectionSource, SelectionTarget,
            data_device::{
                DataDeviceState, clear_data_device_selection, request_data_device_client_selection, set_data_device_focus,
                set_data_device_selection,
            },
            primary_selection::{
                PrimarySelectionHandler, PrimarySelectionState, clear_primary_selection, request_primary_client_selection,
                set_primary_focus, set_primary_selection,
            },
        },
        shell::xdg::{
            PopupSurface, PositionerState, SurfaceCachedState, ToplevelSurface, XdgShellHandler, XdgShellState, XdgToplevelSurfaceData,
            decoration::{XdgDecorationHandler, XdgDecorationState},
        },
        shm::{ShmHandler, ShmState, with_buffer_fd},
        socket::ListeningSocketSource,
        viewporter::{ViewportCachedState, ViewporterState},
    },
};
use tracing::{debug, info, warn};

use crate::{
    a11y, audio,
    capture::{self, Crop, Layout, Rect},
    clipboard, cursor,
    x11::{Focus, root_rect},
};
use smithay::{
    wayland::xwayland_shell::XWaylandShellState,
    xwayland::{X11Surface, X11Wm, xwm::WmWindowType},
};

/// Cursor surfaces' pictures kept (most apps use a handful).
const CURSOR_PICTURES: usize = 64;

/// Logical size offered to new windows until a viewer configures one.
const INITIAL_SIZE: (i32, i32) = (1280, 800);
/// Logical pixels per wheel notch in AP scroll events (the reference viewer's
/// line), and Wayland's value per notch (libinput's 15 degrees).
const NOTCH_PIXELS: f64 = 40.0;
const WAYLAND_NOTCH: f64 = 15.0;
/// How long a commit without a new buffer waits for its frame callbacks.
const IDLE_FRAME: std::time::Duration = std::time::Duration::from_millis(16);

/// How the bridge presents itself to apps.
pub struct Options {
    pub socket: Option<std::path::PathBuf>,
    /// The Wayland socket's name in $XDG_RUNTIME_DIR (None: the first free wayland-N).
    pub wayland_socket: Option<String>,
    /// Output scale: apps that support fractional scaling draw at exactly this.
    pub scale: f64,
    pub kb_layout: String,
    pub kb_variant: String,
    pub kb_options: Option<String>,
    /// Apps' own key repeat: delay (ms) and rate (per second; 0, the default, off: the viewer repeats keys).
    pub repeat_delay: i32,
    pub repeat_rate: i32,
    /// Run X11 apps too (rootless Xwayland).
    pub x11: bool,
    /// Carry apps' audio (a PipeWire of the bridge's own).
    pub audio: bool,
    /// Give apps a session bus of the bridge's own, and more names to forward.
    pub bus: bool,
    pub forward: Vec<String>,
}

/// A surface's latest buffer: where its picture is.
#[derive(Clone)]
struct Shown {
    id: BufferId,
    place: Place,
    crop: Crop,
    /// Its pixels' format: premultiplied BGRA from an ARGB buffer, so
    /// viewers show its transparent parts (a menu's rounded corners) so.
    format: PixelFormat,
}

/// Where a buffer's pixels are for the host.
#[derive(Clone, Copy)]
enum Place {
    /// Shared memory, laid out so.
    Memory(Layout),
    /// A GPU buffer, read by pixel position.
    Gpu,
}

/// What a window is on the Wayland side.
// Smithay's X11Surface holds its atoms inline; boxing it would allocate per clone.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Shell {
    Toplevel(ToplevelSurface),
    Popup(PopupSurface),
    /// An X11 window (managed, or override-redirect: a menu), and the
    /// wl_surface Xwayland draws it on.
    X11(X11Surface, WlSurface),
}

/// The app a window belongs to: its Wayland client, and for X11 windows
/// (all on Xwayland's one connection) the X client's process (else 0).
pub(crate) type AppKey = (ClientId, u32);

pub(crate) struct Window {
    pub(crate) shell: Shell,
    /// The app it belongs to.
    client: AppKey,
    /// The AP window (numbered by its app's connection), once the surface
    /// has shown a buffer, and the bridge's own handle for it (what the
    /// accessibility reader names it by).
    ap: Option<ApWindow>,
    handle: u32,
    /// The AP window it was made a child of: the host removes it with that one.
    parent: Option<ApWindow>,
    /// A popup that asked for a grab (a menu): it takes the keyboard.
    grab: bool,
    /// Where the window geometry starts in the surface (logical pixels).
    origin: (i32, i32),
    /// Buffer pixels per logical pixel.
    ratio: f64,
    shown: Option<Shown>,
    /// The size of the last picture the host has whole.
    sent: Option<(u32, u32)>,
    /// The fullscreen and maximized states its app asked for (sent to the
    /// host once the window shows, if asked before).
    wanted: WindowStates,
    /// The scale its client was told to draw at (draft 35: the driving
    /// viewer's, with the size; until then the bridge's own).
    scale: f64,
    /// An activation token from elsewhere (the host's, through
    /// `XDG_ACTIVATION_TOKEN`) its app spent before the window showed:
    /// spent at the host once it does. Bound: one; a later one replaces it.
    token: Option<String>,
    /// Its client set an icon of its own (xdg-toplevel-icon-v1), to send
    /// at its next commit.
    icon_set: bool,
}

impl Window {
    fn new(shell: Shell, client: AppKey, ratio: f64) -> Window {
        Window {
            shell,
            client,
            ap: None,
            handle: 0,
            parent: None,
            grab: false,
            origin: (0, 0),
            ratio,
            shown: None,
            sent: None,
            wanted: WindowStates::default(),
            scale: ratio,
            token: None,
            icon_set: false,
        }
    }

    fn surface(&self) -> &WlSurface {
        match &self.shell {
            Shell::Toplevel(t) => t.wl_surface(),
            Shell::Popup(p) => p.wl_surface(),
            Shell::X11(_, s) => s,
        }
    }

    fn toplevel(&self) -> Option<&ToplevelSurface> {
        match &self.shell {
            Shell::Toplevel(t) => Some(t),
            Shell::Popup(_) | Shell::X11(..) => None,
        }
    }
}

/// A Wayland client as an app of the host's.
struct App {
    conn: Connection,
    /// The last host input applied to it, reported with its commits.
    input_serial: u64,
    /// Its buffers shared with the host, by wl_buffer and by AP id.
    buffer_ids: HashMap<ObjectId, BufferId>,
    shared: BTreeMap<BufferId, Shared>,
    /// Commits sent, oldest first, with the buffers each named.
    in_flight: VecDeque<(ApWindow, Vec<BufferId>)>,
    /// Whether it may show notifications (from its bus), and one held while asked.
    notices: Notices,
    /// Bound: 32 (the host's limit for an app's global shortcuts; more aren't bound).
    /// Global shortcuts its portal sessions bound, registered with the host.
    shortcuts: Vec<PortalShortcut>,
    /// Bound: records::MAX_ACTIONS (actions.rs keeps no more).
    /// Its actions (draft 49), from its desktop file: run when invoked.
    actions: Vec<crate::actions::DesktopAction>,
    /// The global-shortcut capability was asked for.
    shortcuts_asked: bool,
    next_shortcut: u32,
}

/// A global shortcut a portal session bound (`bus`), as registered with the host.
struct PortalShortcut {
    ap_id: u32,
    session: String,
    id: String,
    code: &'static str,
    modifiers: u32,
    description: String,
}

/// A window an app shares through the screen-cast portal (`bus`, `cast`).
struct Sharing {
    client: AppKey,
    session: String,
    /// The AP capture (None: waiting for the screen-capture capability).
    stream: Option<u32>,
    /// The picture's size, once one came.
    size: (u32, u32),
    /// The portal was told it's shared.
    started: bool,
}

/// An app's notify capability, as far as the bridge knows.
#[derive(Default)]
enum Notices {
    #[default]
    Unasked,
    /// Asked; the notification that asked (id, summary, body, urgency), sent once granted.
    Asked(Option<(u32, String, String, u32)>),
    Granted,
    Refused,
}

/// Which connection a host event came on.
#[derive(Clone)]
enum From {
    /// The bridge's own (the clipboard).
    Bridge,
    App(AppKey),
    /// An app that only plays sound (no client here), by its process.
    Alone(u32),
}

/// Who an app's audio stream goes through.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Owner {
    App(AppKey),
    Alone(u32),
}

/// A relay in a bridged terminal: its process, the window it speaks for
/// (once that has shown), and its records.
struct Relay {
    pid: u32,
    target: Option<(AppKey, ApWindow)>,
    records: pw_status::Records,
}

/// An app stream of the bridge's PipeWire, carried as an AP audio stream.
struct Playing {
    owner: Owner,
    stream: pw_libap::AudioStream,
    /// When its next sample is to be heard (host clock, microseconds).
    next_pts: u64,
}

/// A client buffer shared with the host.
struct Shared {
    buffer: WlBuffer,
    /// Commits naming it that the host hasn't copied yet.
    in_flight: u32,
    /// The latest buffer of its surface (the host may need it whole again).
    latest: bool,
    /// Released to the client and not committed since.
    released: bool,
}

pub struct Bridge {
    start: Instant,
    pub(crate) display_handle: DisplayHandle,
    pub(crate) handle: LoopHandle<'static, Bridge>,
    signal: LoopSignal,
    /// The bridge's own connection (the seat's selections), and each
    /// client's (Bound: one per connected client with a window).
    main: Connection,
    apps: HashMap<AppKey, App>,
    /// Where the host listens, and where its events go, for new apps.
    socket: PathBuf,
    host_events: smithay::reexports::calloop::channel::Sender<(From, ApEvent)>,
    last_handle: u32,
    /// Toplevels, popups and X11 windows, in the order they were made.
    pub(crate) windows: Vec<Window>,
    /// The X11 window manager, once Xwayland runs, and Xwayland's shell.
    pub(crate) xwm: Option<X11Wm>,
    /// Its display, whose lock and sockets are removed on the way out.
    pub(crate) x11_display: Option<u32>,
    /// What apps the bridge launches are run with (its displays aside).
    launch: Launch,
    pub(crate) xwayland_shell_state: XWaylandShellState,
    /// The window the pointer was last over (an app's cursor is for it), and
    /// the cursor surface it uses, if a picture.
    pointer_window: Option<(AppKey, ApWindow)>,
    cursor_surface: Option<WlSurface>,
    /// Small surfaces' last pictures, which may become cursors (an app may
    /// draw one before naming it its cursor): oldest first.
    cursor_pictures: VecDeque<(ObjectId, cursor::Picture)>,
    output: Output,
    scale: f64,
    /// Keys held back from the focused client because their text comes as
    /// the viewer's commit instead (`Bridge::text_or_key`), by evdev code,
    /// so their releases are held back too, with their seats (`seat_key`;
    /// Bound: HELD_BACK; past it a key goes to the client as before).
    held_back: Vec<(usize, u32)>,
    /// The text the last key each seat sent as a key means, so the commit
    /// the viewer sends with it isn't typed too (`Bridge::text_or_key`;
    /// Bound: SEATS, one per seat).
    echo: [Option<char>; SEATS],
    /// Apps' text-input objects, for their carets (predictive echo).
    text_inputs: TextInputs,
    a11y: tokio::sync::mpsc::UnboundedSender<a11y::Request>,
    /// Surfaces that committed without a new buffer, waiting for frame callbacks.
    idle_frames: Vec<WlSurface>,
    /// linux-dmabuf, offered when the host reads GPU buffers.
    gpu: gpu::Gpu,

    compositor_state: CompositorState,
    xdg_shell_state: XdgShellState,
    shm_state: ShmState,
    seat_state: SeatState<Bridge>,
    data_device_state: DataDeviceState,
    primary_selection_state: PrimarySelectionState,
    keyboard_shortcuts_inhibit_state: smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitState,
    _pointer_constraints_state: smithay::wayland::pointer_constraints::PointerConstraintsState,
    _relative_pointer_state: smithay::wayland::relative_pointer::RelativePointerManagerState,
    /// xdg-activation: a client asking to activate a window (its terminal's
    /// bell, a finished download) asks the host for attention to it.
    activation_state: smithay::wayland::xdg_activation::XdgActivationState,
    /// Surfaces whose clients lock or confine the pointer, and how (Bound:
    /// one constraint per surface and pointer, as the protocol allows; one
    /// gone is noticed at its surface's next commit).
    constrained: Vec<(WlSurface, ConstraintKind)>,
    /// Clients' pastes of the session's selection waiting on the host, by
    /// request (Bound: clipboard::MAX_PASTES; past it, a paste gets nothing).
    pastes: BTreeMap<u32, std::os::fd::OwnedFd>,
    last_paste: u32,
    /// Who copied the clipboard and the primary selection last
    /// (clipboard::Owner): where a paste is read from.
    pub(crate) owners: [clipboard::Owner; 2],
    /// Reads of a client's selection or drag for the host finish here (with
    /// the app whose connection answers; None: the bridge's own).
    clipboard_reads: smithay::reexports::calloop::channel::Sender<(Option<AppKey>, u32, Option<Vec<u8>>)>,
    /// Drags between clients and the session (draft 33).
    drag: drag::Drags,
    /// Disconnecting clients say so here.
    clients_gone: smithay::reexports::calloop::channel::Sender<ClientId>,
    seat: Seat<Bridge>,
    /// Seats of their own for viewers that are other people (AP draft 29),
    /// by the host's seat number; a slot whose seat went (None) is given to
    /// the next. Bound: pw_libap's MAX_SEATS slots, as seats can't be taken
    /// out of a Wayland display (input past it goes to the bridge's seat).
    seats: Vec<(Option<u32>, Seat<Bridge>)>,
    /// The toplevel each seat's keyboard is in, shown active (Bound: one per
    /// seat, the bridge's and `seats`).
    focused: Vec<(Seat<Bridge>, WlSurface)>,
    /// Modifiers each seat's keyboard holds only because keys came saying
    /// so (`Bridge::match_modifiers`), as `pw_proto::common::Modifiers`
    /// bits (Bound: one per seat, the bridge's and `seats`).
    added_modifiers: Vec<(Seat<Bridge>, u32)>,
    /// The keymap and repeat, for seats made later.
    keyboard: (String, String, Option<String>, i32, i32),
    /// The driving viewer's layout table as a keymap (`layout`), over
    /// `keyboard`'s, for every seat and seats made later.
    layout_keymap: Option<String>,
    /// What each seat's spare keys type, by `seat_key` then slot
    /// (`layout::spare_key`; Bound: SEATS by layout::SPARES, the oldest
    /// bound's slot given to the next character at the limit; a seat's
    /// emptied when its person goes), and each seat's next slot to give.
    spares: [[Option<char>; layout::SPARES]; SEATS],
    next_spare: [usize; SEATS],
    /// Seats of other people's own layouts as keymaps (AP draft 50), by the
    /// host's seat id (Bound: pw_libap::MAX_SEATS, as `seats`; one past
    /// them is dropped, its seat typing by the driving viewer's).
    seat_keymaps: Vec<(u32, String)>,
    /// The bridge's PipeWire, apps' audio streams carried (Bound:
    /// audio::STREAMS, as the PipeWire thread captures at most that many),
    /// and the connections of apps that only play sound (Bound: one per
    /// such stream).
    audio: Option<audio::Daemon>,
    /// Apps' session bus (`bus`).
    bus: Option<bus::Bus>,
    /// Bound: status::MAX_RELAYS (the socket closes more as they connect).
    /// Relays in bridged terminals (`status`): the window each speaks for,
    /// once it has reported, and the records it set there, whose work ends
    /// when it goes.
    relays: HashMap<u64, Relay>,
    playing: HashMap<u32, Playing>,
    alone: HashMap<u32, Connection>,
    /// Apps' recordings in the bridge's PipeWire, as microphone streams
    /// (Bound: audio::STREAMS, as the PipeWire thread tracks at most that
    /// many), and the last microphone packet's stamp (each stream gets it).
    recording: HashMap<u32, (Owner, pw_libap::MicStream)>,
    mic_pts: u64,
    /// Surfaces whose clients hold the keyboard's shortcuts (Bound: one
    /// inhibitor per surface and seat, as the protocol allows; gone with it).
    inhibited: Vec<WlSurface>,
    /// Apps' icons by app id, from their desktop files (draft 45).
    icons: crate::icons::Icons,
    /// Windows shared through the screen-cast portal, by the bridge's
    /// number for each (Bound: one per screen-cast session, which the bus
    /// bounds; the host allows each app 4 captures, the PipeWire thread
    /// cast::CASTS sources).
    sharing: HashMap<u32, Sharing>,
    last_sharing: u32,
}

pub fn run(options: Options, command: Vec<String>) -> Result<()> {
    let mut event_loop: EventLoop<'static, Bridge> = EventLoop::try_new()?;
    let display: Display<Bridge> = Display::new()?;
    let dh = display.handle();

    // The host connection; its events wake this loop.
    let (host_events, ap_rx) = smithay::reexports::calloop::channel::channel::<(From, ApEvent)>();
    let socket =
        options.socket.clone().or_else(pw_libap::default_socket_path).context("no host socket: pass --socket or set XDG_RUNTIME_DIR")?;
    let ap_tx = host_events.clone();
    let conn = Connection::connect_with(&socket, "org.post-wayland.WaylandBridge", move |e| {
        let _ = ap_tx.send((From::Bridge, e));
    })
    .with_context(|| format!("connecting to the host at {}", socket.display()))?;

    let _decorations = XdgDecorationState::new::<Bridge>(&dh);
    let _outputs = OutputManagerState::new_with_xdg_output::<Bridge>(&dh);
    let _viewporter = ViewporterState::new::<Bridge>(&dh);
    let _fractional_scale = FractionalScaleManagerState::new::<Bridge>(&dh);
    // Clients' system bells (draft 36): a terminal's BEL, GTK's beep.
    let _system_bell = smithay::wayland::xdg_system_bell::XdgSystemBellState::new::<Bridge>(&dh);
    let _cursor_shape = CursorShapeManagerState::new::<Bridge>(&dh);
    // Windows' own icons (draft 45), at the sizes viewers show.
    let mut toplevel_icons = smithay::wayland::xdg_toplevel_icon::XdgToplevelIconManager::new::<Bridge>(&dh);
    toplevel_icons.replace_icon_sizes([16, 32, 48, 256]);

    let mut seat_state = SeatState::new();
    let mut seat: Seat<Bridge> = seat_state.new_wl_seat(&dh, "post-wayland");
    let xkb =
        XkbConfig { layout: &options.kb_layout, variant: &options.kb_variant, options: options.kb_options.clone(), ..XkbConfig::default() };
    if let Err(e) = seat.add_keyboard(xkb, options.repeat_delay, options.repeat_rate) {
        warn!("keymap with options {:?} failed ({e}); retrying without options", options.kb_options);
        let xkb = XkbConfig { layout: &options.kb_layout, variant: &options.kb_variant, ..XkbConfig::default() };
        seat.add_keyboard(xkb, options.repeat_delay, options.repeat_rate)?;
    }
    viewer_repeats(&seat, options.repeat_rate);
    seat.add_pointer();

    let output = Output::new(
        "post-wayland-0".into(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: "post-wayland".into(),
            model: "bridge".into(),
            serial_number: String::new(),
        },
    );
    let _output_global = output.create_global::<Bridge>(&dh);
    // Our own text-input-v3 (see text_input.rs): apps report their caret.
    dh.create_global::<Bridge, ZwpTextInputManagerV3, _>(1, TextInput);
    let mode = OutputMode { size: (1920, 1080).into(), refresh: 60_000 };
    let scale = if options.scale == 1.0 { Scale::Integer(1) } else { Scale::Fractional(options.scale) };
    output.change_current_state(Some(mode), Some(Transform::Normal), Some(scale), Some((0, 0).into()));
    output.set_preferred(mode);

    let listening = match &options.wayland_socket {
        Some(name) => ListeningSocketSource::with_name(name).with_context(|| format!("listening on Wayland socket {name}"))?,
        None => ListeningSocketSource::new_auto()?,
    };
    let socket_name: OsString = listening.socket_name().to_os_string();
    let handle = event_loop.handle();
    handle
        .insert_source(listening, |stream, _, bridge| {
            let state = ClientState { compositor_state: Default::default(), gone: bridge.clients_gone.clone() };
            if let Err(e) = bridge.display_handle.insert_client(stream, Arc::new(state)) {
                warn!("client insert failed: {e}");
            }
        })
        .map_err(|e| e.error)?;
    handle
        .insert_source(Generic::new(display, Interest::READ, Mode::Level), |_, display, bridge| {
            // SAFETY: the display is never dropped while the source is registered.
            #[allow(unsafe_code)]
            unsafe {
                display.get_mut().dispatch_clients(bridge).unwrap()
            };
            Ok(PostAction::Continue)
        })
        .map_err(|e| e.error)?;
    handle
        .insert_source(ap_rx, |event, _, bridge| match event {
            ChannelEvent::Msg((source, event)) => bridge.handle_host(source, event),
            ChannelEvent::Closed => bridge.signal.stop(),
        })
        .map_err(|e| e.error)?;
    // Apps' accessibility trees, read on their own thread.
    let (a11y_tx, a11y_rx) = smithay::reexports::calloop::channel::channel::<a11y::Output>();
    let a11y = a11y::spawn(a11y_tx);
    handle
        .insert_source(a11y_rx, |event, _, bridge| {
            if let ChannelEvent::Msg(output) = event {
                bridge.a11y_output(output);
            }
        })
        .map_err(|e| e.error)?;
    // Clients that disconnected: their apps' connections close.
    let (clients_gone, gone) = smithay::reexports::calloop::channel::channel::<ClientId>();
    handle
        .insert_source(gone, |event, _, bridge| {
            if let ChannelEvent::Msg(client) = event {
                let before = bridge.apps.len();
                bridge.apps.retain(|key, _| key.0 != client);
                bridge.drag_client_gone(&client);
                if bridge.apps.len() < before {
                    info!(?client, "a client left: its apps' connections closed");
                    bridge.sharing_orphaned();
                }
            }
        })
        .map_err(|e| e.error)?;

    // SIGTERM and SIGINT end the loop like the host going away, so Xwayland's
    // lock and sockets are removed on the way out (a self-pipe: blocking the
    // signals instead would block them in every app launched from here).
    let (stop_read, stop_write) = std::os::unix::net::UnixStream::pair()?;
    for signal in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
        signal_hook::low_level::pipe::register(signal, stop_write.try_clone()?)?;
    }
    handle
        .insert_source(Generic::new(stop_read, Interest::READ, Mode::Level), |_, _, bridge| {
            info!("asked to stop");
            bridge.signal.stop();
            Ok(PostAction::Remove)
        })
        .map_err(|e| e.error)?;

    // Clients' answers to the session's drags (their sources).
    let (source_events, source_rx) = smithay::reexports::calloop::channel::channel::<(u32, drag::SourceEvent)>();
    handle.insert_source(source_rx, |event, _, bridge| drag::on_source_event(event, bridge)).map_err(|e| e.error)?;

    // Reads of clients' selections for the host, done on threads.
    let (clipboard_reads, read_done) = smithay::reexports::calloop::channel::channel::<(Option<AppKey>, u32, Option<Vec<u8>>)>();
    handle
        .insert_source(read_done, |event, _, bridge| {
            if let ChannelEvent::Msg((to, request, data)) = event {
                bridge.answer_read(to, request, data);
            }
        })
        .map_err(|e| e.error)?;

    let gpu = gpu::Gpu::offer(&dh, conn.gpu_formats());
    let xwayland_shell_state = XWaylandShellState::new::<Bridge>(&dh);
    let mut bridge = Bridge {
        start: Instant::now(),
        compositor_state: CompositorState::new::<Bridge>(&dh),
        xdg_shell_state: XdgShellState::new::<Bridge>(&dh),
        shm_state: ShmState::new::<Bridge>(&dh, vec![]),
        data_device_state: DataDeviceState::new::<Bridge>(&dh),
        primary_selection_state: PrimarySelectionState::new::<Bridge>(&dh),
        keyboard_shortcuts_inhibit_state: smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitState::new::<Bridge>(&dh),
        _pointer_constraints_state: smithay::wayland::pointer_constraints::PointerConstraintsState::new::<Bridge>(&dh),
        _relative_pointer_state: smithay::wayland::relative_pointer::RelativePointerManagerState::new::<Bridge>(&dh),
        activation_state: smithay::wayland::xdg_activation::XdgActivationState::new::<Bridge>(&dh),
        constrained: Vec::new(),
        pastes: BTreeMap::new(),
        last_paste: 0,
        owners: Default::default(),
        clipboard_reads,
        drag: drag::Drags::new(source_events),
        display_handle: dh,
        handle: handle.clone(),
        signal: event_loop.get_signal(),
        main: conn,
        apps: HashMap::new(),
        socket: socket.clone(),
        host_events,
        last_handle: 0,
        clients_gone,
        windows: Vec::new(),
        xwm: None,
        x11_display: None,
        launch: Launch { socket_name: socket_name.clone(), audio: None, bus: None },
        xwayland_shell_state,
        pointer_window: None,
        cursor_surface: None,
        cursor_pictures: VecDeque::new(),
        output,
        scale: options.scale,
        text_inputs: TextInputs::new(SEATS),
        held_back: Vec::new(),
        echo: [None; SEATS],
        a11y,
        idle_frames: Vec::new(),
        gpu,
        seat_state,
        seat,
        seats: Vec::new(),
        focused: Vec::new(),
        added_modifiers: Vec::new(),
        layout_keymap: None,
        spares: [[None; layout::SPARES]; SEATS],
        next_spare: [0; SEATS],
        seat_keymaps: Vec::new(),
        keyboard: (
            options.kb_layout.clone(),
            options.kb_variant.clone(),
            options.kb_options.clone(),
            options.repeat_delay,
            options.repeat_rate,
        ),
        audio: None,
        bus: None,
        relays: HashMap::new(),
        playing: HashMap::new(),
        alone: HashMap::new(),
        recording: HashMap::new(),
        mic_pts: 0,
        inhibited: Vec::new(),
        icons: crate::icons::Icons::new(),
        sharing: HashMap::new(),
        last_sharing: 0,
    };
    // Apps' audio, through a PipeWire of the bridge's own.
    if options.audio
        && let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)
    {
        let (audio_tx, audio_rx) = smithay::reexports::calloop::channel::channel::<audio::Output>();
        handle
            .insert_source(audio_rx, |event, _, bridge| {
                if let ChannelEvent::Msg(output) = event {
                    bridge.audio_output(output);
                }
            })
            .map_err(|e| e.error)?;
        match audio::Daemon::start(&runtime, &socket_name.to_string_lossy(), audio_tx) {
            Ok(daemon) => bridge.audio = Some(daemon),
            Err(e) => warn!(error = %e, "audio: couldn't start a PipeWire (is it installed?); apps' sound stays on this machine"),
        }
    }
    bridge.launch.audio = bridge.audio.as_ref().map(|a| (a.remote.clone(), a.pulse.clone()));
    // Apps' session bus: notifications to the session, the desktop's services forwarded.
    if options.bus
        && let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)
    {
        let (bus_tx, bus_rx) = smithay::reexports::calloop::channel::channel::<bus::FromBus>();
        handle
            .insert_source(bus_rx, |event, _, bridge| {
                if let ChannelEvent::Msg(asked) = event {
                    bridge.bus_asked(asked);
                }
            })
            .map_err(|e| e.error)?;
        let forward = bus::FORWARDED.iter().map(|s| s.to_string()).chain(options.forward.iter().cloned()).collect();
        // Screen casts need the bridge's PipeWire, for their sources.
        let pipewire = bridge.audio.as_ref().map(|a| runtime.join(&a.remote));
        match bus::Bus::start(&runtime, &socket_name.to_string_lossy(), forward, pipewire, bus_tx) {
            Ok(b) => bridge.bus = Some(b),
            Err(e) => warn!(error = %e, "bus: no session bus of the bridge's own (is dbus-daemon installed?); apps use the desktop's"),
        }
    }
    bridge.launch.bus = bridge.bus.as_ref().map(|b| b.address.clone());
    let env = bridge.launch.clone();
    // Program status from relays inside bridged terminals.
    let status_socket = std::env::var_os("XDG_RUNTIME_DIR").map(|d| status::path(std::path::Path::new(&d), &socket_name.to_string_lossy()));
    if let Some(path) = &status_socket {
        let (status_tx, status_rx) = smithay::reexports::calloop::channel::channel::<status::Relayed>();
        handle
            .insert_source(status_rx, |event, _, bridge| {
                if let ChannelEvent::Msg(relayed) = event {
                    bridge.relayed(relayed);
                }
            })
            .map_err(|e| e.error)?;
        if let Err(e) = status::serve(path, status_tx) {
            warn!(error = %e, "status: no socket for relays in terminals");
        }
    }

    info!(host = %socket.display(), wayland = ?socket_name, "bridge ready: run Wayland apps with WAYLAND_DISPLAY={}", socket_name.to_string_lossy());
    // X11 apps' display, written beside the Wayland socket for hostrun.
    let display_file = std::env::var_os("XDG_RUNTIME_DIR").map(|d| PathBuf::from(d).join(format!("{}.x11", socket_name.to_string_lossy())));
    if options.x11 {
        let file = display_file.clone();
        bridge.start_x11(move |_, display| {
            if let (Some(display), Some(file)) = (display, &file)
                && let Err(e) = std::fs::write(file, format!(":{display}\n"))
            {
                warn!(error = %e, "writing the X11 display beside the Wayland socket");
            }
            launch(&command, &env, display, None);
        });
    } else {
        launch(&command, &env, None, None);
    }
    event_loop.run(None, &mut bridge, |bridge| {
        let _ = bridge.display_handle.flush_clients();
    })?;
    for file in display_file.into_iter().chain(status_socket) {
        let _ = std::fs::remove_file(file);
    }
    // Smithay removes these when its Xwayland source is dropped, but the event
    // loop's sources aren't dropped before the process ends.
    if let Some(display) = bridge.x11_display {
        let _ = std::fs::remove_file(format!("/tmp/.X11-unix/X{display}"));
        let _ = std::fs::remove_file(format!("/tmp/.X{display}-lock"));
    }
    // The PipeWire thread and daemon end with the bridge, as does the bus.
    drop(bridge.audio.take());
    drop(bridge.bus.take());
    info!("the host went away");
    Ok(())
}

/// The host ended an app's microphone stream (not granted, most likely).
fn microphone_refused(who: &str, reason: &str) {
    warn!(app = %who, %reason, "audio: an app records but hears nothing (grant it: hostctl grant APP_ID microphone)");
}

/// A process's parent, from /proc.
fn parent_pid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // After the command name, which is in parentheses and may hold anything.
    stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()
}

/// What apps the bridge launches are run with: its Wayland display, and
/// its PipeWire (native and PulseAudio) and session bus if it runs them.
#[derive(Clone)]
struct Launch {
    socket_name: OsString,
    audio: Option<(String, PathBuf)>,
    bus: Option<String>,
}

/// Runs the command on the bridge's display, its X11 display if it has one,
/// and its PipeWire and bus if it runs them; with an activation token for
/// the window it opens, if it has one (draft 31).
fn launch(command: &[String], env: &Launch, x11: Option<u32>, token: Option<&str>) {
    if let Some((program, args)) = command.split_first() {
        let mut cmd = std::process::Command::new(program);
        cmd.args(args).env("WAYLAND_DISPLAY", &env.socket_name);
        if let Some(bus) = &env.bus {
            cmd.env("DBUS_SESSION_BUS_ADDRESS", bus);
        }
        if let Some((remote, pulse)) = &env.audio {
            cmd.env("PIPEWIRE_REMOTE", remote).env("PULSE_SERVER", format!("unix:{}", pulse.display()));
        }
        // Without one, the bridge's own goes on (hostrun's, for its launch).
        if let Some(token) = token {
            cmd.env("XDG_ACTIVATION_TOKEN", token);
        }
        match x11 {
            Some(display) => cmd.env("DISPLAY", format!(":{display}")),
            None => cmd.env_remove("DISPLAY"),
        };
        match cmd.spawn() {
            Ok(child) => info!(pid = child.id(), %program, "launched"),
            Err(e) => warn!(%program, "launch failed: {e}"),
        }
    }
}

impl App {
    fn register(&mut self, buffer: &WlBuffer, id: BufferId) {
        self.buffer_ids.insert(buffer.id(), id);
        self.shared.insert(id, Shared { buffer: buffer.clone(), in_flight: 0, latest: false, released: false });
    }

    fn mark_latest(&mut self, id: BufferId) {
        let s = self.shared.get_mut(&id).expect("registered");
        (s.latest, s.released) = (true, false);
    }
}

/// Keys repeat from the viewer (decision 23), as the seat's compositor-side
/// repeats: Smithay's keyboard takes a press of a key already down as
/// nothing, and passes these on (`x11::Focus::key_repeat`). Unless apps
/// repeat keys themselves (a repeat rate set): then the viewer's repeats
/// are dropped.
fn viewer_repeats(seat: &Seat<Bridge>, apps_rate: i32) {
    if let Some(keyboard) = seat.get_keyboard() {
        keyboard.set_compositor_side_repeat(apps_rate == 0);
    }
}

impl Bridge {
    /// Input events' time: since the bridge started.
    fn now(&self) -> smithay::backend::input::InputTime {
        smithay::backend::input::InputTime::from_micros(self.start.elapsed().as_micros() as u64)
    }

    /// An app's text caret moved (or went): its window's text field, for
    /// viewers' predictive echo. The rectangle is surface-local; the
    /// picture starts at the window geometry.
    fn caret_changed(&mut self, surface: &WlSurface, change: CaretChange) {
        let Some((client, ap, origin)) = self
            .window_index(surface)
            .and_then(|i| self.windows[i].ap.map(|ap| (self.windows[i].client.clone(), ap, self.windows[i].origin)))
        else {
            return;
        };
        let field = match change {
            CaretChange::Moved(r) => TextField {
                enabled: true,
                caret: Some(TextCaret {
                    rect: Some(LogicalRect {
                        x: f64::from(r.loc.x - origin.0),
                        y: f64::from(r.loc.y - origin.1),
                        width: f64::from(r.size.w),
                        height: f64::from(r.size.h),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
            CaretChange::Gone => TextField::default(),
        };
        let Some(app) = self.apps.get_mut(&client) else { return };
        if let Err(e) = app.conn.set_text_field(ap, field, app.input_serial) {
            self.app_failed(&client, e);
        }
    }

    fn window_index(&self, surface: &WlSurface) -> Option<usize> {
        self.windows.iter().position(|w| w.surface() == surface)
    }

    /// A shown window's client and AP window.
    fn shown(&self, surface: &WlSurface) -> Option<(AppKey, ApWindow)> {
        self.window_index(surface).and_then(|i| self.windows[i].ap.map(|ap| (self.windows[i].client.clone(), ap)))
    }

    fn by_ap(&self, client: &AppKey, ap: ApWindow) -> Option<&Window> {
        self.windows.iter().find(|w| w.ap == Some(ap) && w.client == *client)
    }

    fn by_handle(&self, handle: u32) -> Option<&Window> {
        self.windows.iter().find(|w| w.ap.is_some() && w.handle == handle)
    }

    /// The client's app, connecting it to the host first if it's new: named
    /// by `app_id`, else by its process's name.
    fn ensure_app(&mut self, client: &AppKey, app_id: &str) -> bool {
        if self.apps.contains_key(client) {
            return true;
        }
        let name = if app_id.is_empty() || app_id.len() > pw_proto::records::MAX_NAME {
            let pid = match client.1 {
                0 => self.display_handle.backend_handle().get_client_credentials(client.0.clone()).ok().map(|c| c.pid as u32),
                pid => Some(pid),
            };
            pid.and_then(|pid| std::fs::read_to_string(format!("/proc/{pid}/comm")).ok())
                .map(|n| n.trim().to_string())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "wayland-client".into())
        } else {
            app_id.to_string()
        };
        let events = self.host_events.clone();
        let source = From::App(client.clone());
        match Connection::connect_with(&self.socket, &name, move |e| {
            let _ = events.send((source.clone(), e));
        }) {
            Ok(conn) => {
                info!(?client, app = %name, "a client connected to the host as an app of its own");
                let mut app = App {
                    conn,
                    input_serial: 0,
                    buffer_ids: HashMap::new(),
                    shared: BTreeMap::new(),
                    in_flight: VecDeque::new(),
                    notices: Notices::default(),
                    shortcuts: Vec::new(),
                    shortcuts_asked: false,
                    next_shortcut: 0,
                    actions: self.icons.actions(&name).to_vec(),
                };
                // Its desktop file's actions, offered by viewers (draft 49).
                if !app.actions.is_empty() {
                    let offered: Vec<_> = app.actions.iter().map(|a| a.action.clone()).collect();
                    if let Err(e) = app.conn.set_actions(&offered) {
                        warn!(?client, error = %e, "the app's actions weren't offered");
                    }
                }
                self.apps.insert(client.clone(), app);
                true
            }
            Err(e) => {
                warn!(?client, error = %e, "the host refused the client's app");
                false
            }
        }
    }

    /// The person invoked one of an app's actions (draft 49): its desktop
    /// file's command runs, as a launcher would run it, with the token for
    /// the window it opens.
    fn action_invoked(&mut self, client: &AppKey, action: &str, token: &str) {
        let Some(found) = self.apps.get(client).and_then(|a| a.actions.iter().find(|x| x.action.id == action)) else { return };
        info!(?client, %action, command = ?found.command, "an app's action invoked");
        launch(&found.command, &self.launch, self.x11_display, Some(token).filter(|t| !t.is_empty()));
    }

    /// What the bridge's PipeWire heard.
    fn audio_output(&mut self, output: audio::Output) {
        match output {
            audio::Output::Opened { node, pid, name } => self.audio_opened(node, pid, &name),
            audio::Output::Samples { node, samples } => {
                if let Some(p) = self.playing.get_mut(&node) {
                    // Heard as soon as it can be; stamps run on from the last
                    // unless they've drifted (a pause, or the bridge behind).
                    let now = pw_libap::now_us();
                    if p.next_pts.abs_diff(now) > 20_000 {
                        p.next_pts = now;
                    }
                    let pts = p.next_pts;
                    p.next_pts += (samples.len() as u64 / u64::from(audio::CHANNELS)) * 1_000_000 / u64::from(audio::RATE);
                    let (owner, stream) = (p.owner.clone(), p.stream);
                    let result = match &owner {
                        Owner::App(key) => self.apps.get_mut(key).map(|a| a.conn.write_audio(stream, pts, &samples)),
                        Owner::Alone(pid) => self.alone.get_mut(pid).map(|c| c.write_audio(stream, pts, &samples)),
                    };
                    match result {
                        Some(Ok(())) => {}
                        // Its app is gone.
                        None => {
                            self.playing.remove(&node);
                        }
                        Some(Err(e)) => match owner {
                            Owner::App(key) => self.app_failed(&key, e),
                            Owner::Alone(pid) => {
                                warn!(pid, error = %e, "audio: lost a sound-only app at the host");
                                self.alone.remove(&pid);
                                self.playing.retain(|_, p| p.owner != Owner::Alone(pid));
                            }
                        },
                    }
                }
                if let Some(daemon) = &self.audio {
                    daemon.recycle(samples);
                }
            }
            audio::Output::Closed { node } => {
                let Some(p) = self.playing.remove(&node) else { return };
                if let Some(conn) = self.audio_connection_open(&p.owner) {
                    let _ = conn.close_audio(p.stream);
                }
                self.alone_done(&p.owner);
            }
            audio::Output::CastReady { cast, node } => {
                let Some(s) = self.sharing.get_mut(&cast) else { return };
                s.started = true;
                info!(cast, node, "cast: a shared window's source is ready");
                if let Some(bus) = &self.bus {
                    bus.tell(bus::ToBus::CastStarted { session: s.session.clone(), node, width: s.size.0, height: s.size.1 });
                }
            }
            audio::Output::CastFailed { cast } => self.sharing_ended(cast, false),
            audio::Output::RecordOpened { node, pid, name } => self.record_opened(node, pid, &name),
            audio::Output::RecordClosed { node } => {
                let Some((owner, stream)) = self.recording.remove(&node) else { return };
                if let Some(conn) = self.audio_connection_open(&owner) {
                    let _ = conn.close_microphone(stream);
                }
                self.alone_done(&owner);
            }
        }
    }

    /// An app stream appeared in the bridge's PipeWire. It belongs to the app
    /// of the process that plays it, or of the nearest process above it that
    /// is one (a browser plays from a helper process); tied to the app's
    /// first window. A process that's no app here becomes an app of its own
    /// that only plays sound.
    fn audio_opened(&mut self, node: u32, pid: u32, name: &str) {
        let owner = self.audio_owner(pid);
        let window = match &owner {
            Owner::App(key) => self.windows.iter().find(|w| w.client == *key && w.parent.is_none()).and_then(|w| w.ap),
            Owner::Alone(_) => None,
        };
        let Some(conn) = self.audio_connection(&owner) else { return };
        match conn.open_audio(window, audio::RATE, audio::CHANNELS, name) {
            Ok(stream) => {
                info!(node, pid, ?owner, %name, "audio: an app's stream reaches the session");
                self.playing.insert(node, Playing { owner, stream, next_pts: 0 });
            }
            Err(e) => warn!(node, error = %e, "audio: couldn't open the stream at the host"),
        }
    }

    /// An app began recording in the bridge's PipeWire: a microphone stream
    /// on its app's connection (as for its sound, by process), which the
    /// host refuses unless that app id was granted the microphone.
    fn record_opened(&mut self, node: u32, pid: u32, name: &str) {
        let owner = self.audio_owner(pid);
        let Some(conn) = self.audio_connection(&owner) else { return };
        match conn.open_microphone() {
            Ok(stream) => {
                info!(node, pid, ?owner, %name, "audio: an app records: it hears the session's microphone if granted");
                self.recording.insert(node, (owner, stream));
            }
            Err(e) => warn!(node, error = %e, "audio: couldn't open a microphone stream at the host"),
        }
    }

    /// The connection audio of `owner` goes through: its app's, or for a
    /// process that's no app here, one of its own (made on first use, named
    /// by its process).
    fn audio_connection(&mut self, owner: &Owner) -> Option<&mut Connection> {
        match owner {
            Owner::App(key) => self.apps.get_mut(key).map(|a| &mut a.conn),
            Owner::Alone(pid) => {
                if !self.alone.contains_key(pid) {
                    let app_name = std::fs::read_to_string(format!("/proc/{pid}/comm"))
                        .map(|n| n.trim().to_string())
                        .ok()
                        .filter(|n| !n.is_empty() && n.len() <= pw_proto::records::MAX_NAME)
                        .unwrap_or_else(|| "audio-client".into());
                    let (events, source) = (self.host_events.clone(), From::Alone(*pid));
                    match Connection::connect_with(&self.socket, &app_name, move |e| {
                        let _ = events.send((source.clone(), e));
                    }) {
                        Ok(conn) => {
                            info!(pid, app = %app_name, "audio: a process with no window, as an app of its own (sound only)");
                            self.alone.insert(*pid, conn);
                        }
                        Err(e) => {
                            warn!(pid, error = %e, "audio: the host refused a sound-only app");
                            return None;
                        }
                    }
                }
                self.alone.get_mut(pid)
            }
        }
    }

    /// `owner`'s connection if it's open (never making one).
    fn audio_connection_open(&mut self, owner: &Owner) -> Option<&mut Connection> {
        match owner {
            Owner::App(key) => self.apps.get_mut(key).map(|a| &mut a.conn),
            Owner::Alone(pid) => self.alone.get_mut(pid),
        }
    }

    /// A sound-only app with nothing open any more ends.
    fn alone_done(&mut self, owner: &Owner) {
        if let Owner::Alone(pid) = owner
            && !self.playing.values().any(|p| p.owner == *owner)
            && !self.recording.values().any(|(o, _)| o == owner)
        {
            self.alone.remove(pid);
        }
    }

    /// What the session's microphone heard, from any of the apps' streams
    /// (each gets the same packets, stamped alike): to the source, once.
    fn microphone_heard(&mut self, pts_us: u64, samples: &[u8]) {
        if pts_us == self.mic_pts {
            return;
        }
        self.mic_pts = pts_us;
        if let Some(daemon) = &self.audio {
            daemon.heard(pw_libap::mic_samples(samples));
        }
    }

    /// The app process `pid` plays for: it, or its nearest ancestor that has
    /// an app here; else itself, alone.
    fn audio_owner(&self, pid: u32) -> Owner {
        let pids: HashMap<u32, AppKey> = self
            .apps
            .keys()
            .filter_map(|key| {
                let p = match key.1 {
                    0 => self.display_handle.backend_handle().get_client_credentials(key.0.clone()).ok().map(|c| c.pid as u32)?,
                    u32::MAX => return None,
                    p => p,
                };
                Some((p, key.clone()))
            })
            .collect();
        let mut p = pid;
        for _ in 0..32 {
            if let Some(key) = pids.get(&p) {
                return Owner::App(key.clone());
            }
            match parent_pid(p) {
                Some(parent) if parent > 1 => p = parent,
                _ => break,
            }
        }
        Owner::Alone(pid)
    }

    /// What a relay in a bridged terminal said: a report goes to the window
    /// of its terminal (the relay's nearest ancestor with a client here;
    /// of that client's toplevels, the newest), kept until that window shows
    /// if it hasn't yet; when the relay goes, the working and blocked
    /// records it set end, as at a shell prompt.
    fn relayed(&mut self, relayed: status::Relayed) {
        match relayed {
            status::Relayed::Report { relay, pid, pairs } => {
                let Some(record) = pw_status::osc::parse(pairs.as_bytes()) else {
                    debug!(relay, %pairs, "status: a report OSC 7501 says to ignore");
                    return;
                };
                let r = self.relays.entry(relay).or_insert_with(|| Relay { pid, target: None, records: pw_status::Records::default() });
                if r.records.apply(record.clone()) == pw_status::Applied::Unchanged {
                    return;
                }
                if self.relays[&relay].target.is_some() {
                    self.send_status(relay, &[record]);
                } else {
                    self.resolve_relays();
                }
            }
            status::Relayed::Gone { relay } => {
                let Some(r) = self.relays.get_mut(&relay) else { return };
                let ended: Vec<_> =
                    r.records.end_work().into_iter().map(|id| pw_libap::StatusRecord { id, ..Default::default() }).collect();
                self.send_status(relay, &ended);
                self.relays.remove(&relay);
            }
        }
    }

    /// Finds the windows of relays that have none yet, and sends each found
    /// its records so far.
    fn resolve_relays(&mut self) {
        let waiting: Vec<(u64, u32)> = self.relays.iter().filter(|(_, r)| r.target.is_none()).map(|(&id, r)| (id, r.pid)).collect();
        for (relay, pid) in waiting {
            let Owner::App(client) = self.audio_owner(pid) else { continue };
            let window = self.windows.iter().rev().find(|w| w.client == client && w.parent.is_none()).and_then(|w| w.ap);
            let Some(window) = window else { continue };
            let r = self.relays.get_mut(&relay).expect("just listed");
            r.target = Some((client, window));
            let records: Vec<_> = r.records.iter().cloned().collect();
            debug!(relay, pid, window, records = records.len(), "status: a relay speaks for a window");
            self.send_status(relay, &records);
        }
    }

    fn send_status(&mut self, relay: u64, records: &[pw_libap::StatusRecord]) {
        let Some((client, window)) = self.relays.get(&relay).and_then(|r| r.target.clone()) else { return };
        for record in records {
            if let Some(app) = self.apps.get_mut(&client)
                && let Err(e) = app.conn.set_window_status(window, record)
            {
                self.app_failed(&client, e);
                return;
            }
        }
    }

    /// What apps asked on their bus: a notification goes to the session as
    /// the caller's app's (its nearest ancestor with a client here), asking
    /// for the notify capability first.
    fn bus_asked(&mut self, asked: bus::FromBus) {
        let pid = match &asked {
            bus::FromBus::Notify { pid, .. }
            | bus::FromBus::Close { pid, .. }
            | bus::FromBus::BindShortcuts { pid, .. }
            | bus::FromBus::StartCast { pid, .. } => *pid,
            bus::FromBus::CloseSession { session } => return self.portal_session_closed(session.clone()),
        };
        let Owner::App(client) = self.audio_owner(pid) else {
            if let (bus::FromBus::Notify { id, .. }, Some(bus)) = (&asked, &self.bus) {
                debug!(pid, "bus: a notification from a process with no window here");
                bus.tell(bus::ToBus::Closed { id: *id, activated: false, reason: bus::CLOSED_BY_CALL });
            }
            if let (bus::FromBus::StartCast { session, .. }, Some(bus)) = (&asked, &self.bus) {
                debug!(pid, "cast: a screen cast asked by a process with no window here");
                bus.tell(bus::ToBus::CastRefused { session: session.clone(), cancelled: false });
            }
            return;
        };
        if let (bus::FromBus::StartCast { session, .. }, true) = (&asked, self.apps.contains_key(&client)) {
            // Shared once the capability is (asked each time: the host
            // answers at once if it's granted already).
            self.last_sharing += 1;
            self.sharing.insert(
                self.last_sharing,
                Sharing { client: client.clone(), session: session.clone(), stream: None, size: (0, 0), started: false },
            );
        }
        let Some(app) = self.apps.get_mut(&client) else { return };
        let sent = match asked {
            bus::FromBus::CloseSession { .. } => Ok(()),
            bus::FromBus::StartCast { .. } => {
                app.conn.request_capability(pw_libap::Capability::ScreenCapture, "to share a window it asked to")
            }
            bus::FromBus::BindShortcuts { session, shortcuts, .. } => (|| {
                // Bound again: the session's earlier bindings go.
                for old in app.shortcuts.iter().filter(|s| s.session == session) {
                    app.conn.unregister_shortcut(old.ap_id)?;
                }
                app.shortcuts.retain(|s| s.session != session);
                for (id, description, trigger) in shortcuts {
                    let Some((code, modifiers)) = pw_keymap::trigger(&trigger) else {
                        debug!(%id, %trigger, "bus: a global shortcut with no trigger the session knows");
                        continue;
                    };
                    if app.shortcuts.len() >= 32 {
                        break;
                    }
                    app.next_shortcut += 1;
                    let ap_id = app.next_shortcut;
                    app.conn.register_shortcut(ap_id, code, modifiers, &description)?;
                    app.shortcuts.push(PortalShortcut { ap_id, session: session.clone(), id, code, modifiers, description });
                }
                if !app.shortcuts_asked {
                    app.shortcuts_asked = true;
                    app.conn.request_capability(pw_libap::Capability::GlobalShortcut, "for the keyboard shortcuts it asked for")?;
                }
                Ok(())
            })(),
            bus::FromBus::Close { id, .. } => app.conn.close_notification(id),
            bus::FromBus::Notify { id, summary, body, urgency, .. } => match &mut app.notices {
                Notices::Granted => app.conn.notify(id, &summary, &body, urgency),
                Notices::Refused => {
                    if let Some(bus) = &self.bus {
                        bus.tell(bus::ToBus::Closed { id, activated: false, reason: bus::CLOSED_BY_CALL });
                    }
                    Ok(())
                }
                Notices::Asked(held) => {
                    // The newer replaces the one held.
                    *held = Some((id, summary, body, urgency));
                    Ok(())
                }
                Notices::Unasked => {
                    app.notices = Notices::Asked(Some((id, summary, body, urgency)));
                    app.conn.request_capability(pw_libap::Capability::Notify, "to show its notifications on your device")
                }
            },
        };
        if let Err(e) = sent {
            self.app_failed(&client, e);
        }
    }

    /// A portal session's shortcuts go (it closed, or its caller left).
    fn portal_session_closed(&mut self, session: String) {
        let mut failed = Vec::new();
        for (client, app) in &mut self.apps {
            for gone in app.shortcuts.iter().filter(|s| s.session == session) {
                if app.conn.unregister_shortcut(gone.ap_id).is_err() {
                    failed.push(client.clone());
                }
            }
            app.shortcuts.retain(|s| s.session != session);
        }
        let shared: Vec<u32> = self.sharing.iter().filter(|(_, s)| s.session == session).map(|(&n, _)| n).collect();
        for n in shared {
            let Some(s) = self.sharing.remove(&n) else { continue };
            if let (Some(stream), Some(app)) = (s.stream, self.apps.get_mut(&s.client))
                && app.conn.close_capture(stream).is_err()
            {
                failed.push(s.client.clone());
            }
            if let Some(daemon) = &self.audio {
                daemon.cast_close(n);
            }
        }
        for client in failed {
            self.app_failed(&client, "the host went");
        }
    }

    /// Sharing `n` is over (the capture ended, or its source failed): its
    /// source goes, and the portal hears (refused if it never started:
    /// `cancelled` when the user chose not to share).
    fn sharing_ended(&mut self, n: u32, cancelled: bool) {
        let Some(s) = self.sharing.remove(&n) else { return };
        info!(cast = n, started = s.started, "cast: a shared window's sharing ended");
        if let Some(daemon) = &self.audio {
            daemon.cast_close(n);
        }
        if let (Some(stream), Some(app)) = (s.stream, self.apps.get_mut(&s.client)) {
            let _ = app.conn.close_capture(stream);
        }
        if let Some(bus) = &self.bus {
            bus.tell(if s.started {
                bus::ToBus::CastEnded { session: s.session }
            } else {
                bus::ToBus::CastRefused { session: s.session, cancelled }
            });
        }
    }

    /// Sharings whose apps are gone end.
    fn sharing_orphaned(&mut self) {
        let gone: Vec<u32> = self.sharing.iter().filter(|(_, s)| !self.apps.contains_key(&s.client)).map(|(&n, _)| n).collect();
        for n in gone {
            self.sharing_ended(n, false);
        }
    }

    /// A capability granted or refused: a notification held for it goes, or
    /// doesn't; global shortcuts refused for want of it are bound again.
    fn capability_result(&mut self, client: &AppKey, capability: pw_libap::Capability, granted: bool) {
        if capability == pw_libap::Capability::ScreenCapture {
            // Sharings waiting for it: the user picks the window now, or they're refused.
            let waiting: Vec<u32> =
                self.sharing.iter().filter(|(_, s)| s.client == *client && s.stream.is_none()).map(|(&n, _)| n).collect();
            for n in waiting {
                if !granted {
                    self.sharing_ended(n, false);
                    continue;
                }
                let Some(app) = self.apps.get_mut(client) else { return };
                match app.conn.open_capture() {
                    Ok(stream) => {
                        if let Some(s) = self.sharing.get_mut(&n) {
                            s.stream = Some(stream);
                        }
                    }
                    Err(e) => return self.app_failed(client, e),
                }
            }
            return;
        }
        if capability == pw_libap::Capability::GlobalShortcut && granted {
            let Some(app) = self.apps.get_mut(client) else { return };
            let again: Vec<(u32, &'static str, u32, String)> =
                app.shortcuts.iter().map(|s| (s.ap_id, s.code, s.modifiers, s.description.clone())).collect();
            for (id, code, modifiers, description) in again {
                if let Err(e) = app.conn.register_shortcut(id, code, modifiers, &description) {
                    return self.app_failed(client, e);
                }
            }
            return;
        }
        if capability != pw_libap::Capability::Notify {
            return;
        }
        let Some(app) = self.apps.get_mut(client) else { return };
        let held = match std::mem::replace(&mut app.notices, if granted { Notices::Granted } else { Notices::Refused }) {
            Notices::Asked(held) => held,
            _ => None,
        };
        let Some((id, summary, body, urgency)) = held else { return };
        if granted {
            if let Err(e) = app.conn.notify(id, &summary, &body, urgency) {
                self.app_failed(client, e);
            }
        } else if let Some(bus) = &self.bus {
            bus.tell(bus::ToBus::Closed { id, activated: false, reason: bus::CLOSED_BY_CALL });
        }
    }

    /// The host closed a client's app, or refused what it sent: the client is
    /// disconnected (its windows are gone from the session).
    fn app_failed(&mut self, client: &AppKey, e: impl std::fmt::Display) {
        warn!(?client, error = %e, "lost the client's app at the host; disconnecting the client");
        self.apps.remove(client);
        self.sharing_orphaned();
        if client.1 != 0 {
            // An X11 app: close its windows (Xwayland, which every X11 app shares, stays).
            for w in &self.windows {
                if let Shell::X11(x, _) = &w.shell
                    && w.client == *client
                {
                    let _ = x.close();
                }
            }
            return;
        }
        let error = smithay::reexports::wayland_server::backend::protocol::ProtocolError {
            code: 0,
            object_id: 1,
            object_interface: "wl_display".into(),
            message: format!("the session host closed this app: {e}"),
        };
        self.display_handle.backend_handle().kill_client(client.0.clone(), DisconnectReason::ProtocolError(error));
    }

    /// An X11 window tied to its wl_surface: a window here (once). Its app is
    /// its X client's process (`_NET_WM_PID`; without one, an app of its own).
    pub(crate) fn x11_associated(&mut self, window: X11Surface, surface: WlSurface) {
        if self.windows.iter().any(|w| matches!(&w.shell, Shell::X11(x, _) if *x == window)) {
            return;
        }
        let Some(client) = surface.client().map(|c| c.id()) else { return };
        // A drag's icon (or maybe one): its picture is the drag's.
        if self.x11_hold(&window, &surface) {
            return;
        }
        let process = window.pid().filter(|p| *p != 0).unwrap_or(u32::MAX);
        debug!(title = %window.title(), class = %window.class(), process, menu = window.is_override_redirect(), kind = ?window.window_type(), "X11 window");
        // _NET_WM_STATE set before mapping: asked for once it shows.
        let wanted = WindowStates { fullscreen: window.is_fullscreen(), maximized: window.is_maximized() };
        let mut w = Window::new(Shell::X11(window, surface), (client, process), 1.0);
        w.wanted = wanted;
        self.windows.push(w);
    }

    /// An X11 window's app asks for a state (EWMH's _NET_WM_STATE).
    pub(crate) fn x11_state_request(&mut self, window: &X11Surface, state: WindowState, on: bool) {
        let surface = self.windows.iter().find_map(|w| match &w.shell {
            Shell::X11(x, s) if x == window => Some(s.clone()),
            _ => None,
        });
        if let Some(surface) = surface {
            self.state_request(&surface, state, on);
        }
    }

    /// An X11 window went (unmapped or destroyed); its app closes with its last window.
    pub(crate) fn x11_gone(&mut self, window: &X11Surface) {
        self.x11_icon_gone(window);
        let Some(i) = self.windows.iter().position(|w| matches!(&w.shell, Shell::X11(x, _) if x == window)) else { return };
        let key = self.windows[i].client.clone();
        self.window_gone(i);
        if !self.windows.iter().any(|w| w.client == key) && self.apps.remove(&key).is_some() {
            info!(process = key.1, "an X11 app's last window went: its connection closed");
            self.sharing_orphaned();
        }
    }

    /// Whether the X11 window is shown at the host (the viewer sizes it).
    pub(crate) fn x11_shown(&self, window: &X11Surface) -> bool {
        self.windows.iter().any(|w| w.ap.is_some() && matches!(&w.shell, Shell::X11(x, _) if x == window))
    }

    pub(crate) fn x11_title_changed(&mut self, window: &X11Surface) {
        let Some((client, ap)) = self
            .windows
            .iter()
            .find(|w| matches!(&w.shell, Shell::X11(x, _) if x == window))
            .and_then(|w| w.ap.map(|ap| (w.client.clone(), ap)))
        else {
            return;
        };
        let Some(app) = self.apps.get_mut(&client) else { return };
        if let Err(e) = app.conn.set_title(ap, &window.title()) {
            self.app_failed(&client, e);
        }
    }

    /// The accessibility reader's update or announcement, sent by the window's app.
    fn a11y_output(&mut self, output: a11y::Output) {
        let handle = match &output {
            a11y::Output::Update { window, .. } | a11y::Output::Announce { window, .. } => *window,
        };
        let Some((client, ap)) = self.by_handle(handle).and_then(|w| w.ap.map(|ap| (w.client.clone(), ap))) else { return };
        let Some(app) = self.apps.get_mut(&client) else { return };
        let sent = match output {
            a11y::Output::Update { update, .. } => app.conn.a11y_update(ap, update, app.input_serial),
            a11y::Output::Announce { text, assertive, .. } => app.conn.announce(ap, &text, assertive),
        };
        if let Err(e) = sent {
            self.app_failed(&client, e);
        }
    }

    /// The app id of a window's toplevel (a popup's root's).
    fn window_app_id(&self, index: usize) -> String {
        let root = match &self.windows[index].shell {
            Shell::Toplevel(t) => return Self::app_id(t),
            Shell::Popup(p) => smithay::desktop::find_popup_root_surface(&PopupKind::Xdg(p.clone())).ok(),
            Shell::X11(x, _) => return x.class(),
        };
        root.and_then(|r| self.windows.iter().find(|w| *w.surface() == r)).and_then(Window::toplevel).map(Self::app_id).unwrap_or_default()
    }

    fn app_id(toplevel: &ToplevelSurface) -> String {
        with_states(toplevel.wl_surface(), |states| {
            states.data_map.get::<XdgToplevelSurfaceData>().and_then(|d| d.lock().unwrap().app_id.clone()).unwrap_or_default()
        })
    }

    /// Sends the pointer's window a cursor surface's picture, with its hotspot.
    fn send_cursor_picture(&mut self, surface: &WlSurface) {
        let Some((client, window)) = self.pointer_window.clone() else { return };
        let Some(picture) = self.cursor_pictures.iter().rev().find(|(id, _)| *id == surface.id()).map(|(_, p)| p.clone()) else { return };
        let hotspot = with_states(surface, |states| {
            states.data_map.get::<CursorImageSurfaceData>().map(|d| d.lock().unwrap().hotspot).unwrap_or_default()
        });
        let to_buffer = |v: i32| (f64::from(v.max(0)) * picture.scale).round() as u32;
        let hotspot = (to_buffer(hotspot.x).min(picture.width - 1), to_buffer(hotspot.y).min(picture.height - 1));
        let (w, h, s) = (picture.width, picture.height, picture.scale);
        let Some(app) = self.apps.get_mut(&client) else { return };
        if let Err(e) = app.conn.set_cursor_image(window, w, h, s, hotspot, &picture.pixels) {
            self.app_failed(&client, e);
        }
    }

    fn title(toplevel: &ToplevelSurface) -> String {
        with_states(toplevel.wl_surface(), |states| {
            states.data_map.get::<XdgToplevelSurfaceData>().and_then(|d| d.lock().unwrap().title.clone()).unwrap_or_default()
        })
    }

    /// Fires the frame callbacks of `surface` and its subsurfaces.
    fn send_frames(&self, surface: &WlSurface) {
        send_frames_surface_tree(surface, &self.output, self.start.elapsed(), None, |_, _| Some(self.output.clone()));
    }

    fn handle_host(&mut self, source: From, event: ApEvent) {
        let client = match source {
            From::Bridge => return self.handle_bridge_event(event),
            From::App(client) => client,
            From::Alone(pid) => {
                match event {
                    ApEvent::Disconnected => {
                        self.alone.remove(&pid);
                        self.playing.retain(|_, p| p.owner != Owner::Alone(pid));
                        self.recording.retain(|_, (o, _)| *o != Owner::Alone(pid));
                    }
                    ApEvent::Microphone { pts_us, samples, .. } => self.microphone_heard(pts_us, &samples),
                    ApEvent::MicrophoneEnded { reason, .. } => microphone_refused(&format!("pid {pid}"), &reason),
                    _ => {}
                }
                return;
            }
        };
        match event {
            // Popups are sized by their positioner (PopupConfigured), not configured.
            ApEvent::Configure { window, width, height, scale, states, .. } => match self.by_ap(&client, window).map(|w| &w.shell) {
                Some(Shell::Toplevel(t)) => {
                    // The scale first, so the configure that follows is drawn at it.
                    let t = t.clone();
                    if let Some(w) = self.windows.iter_mut().find(|w| w.ap == Some(window) && w.client == client)
                        && w.scale != scale
                    {
                        w.scale = scale;
                        tell_scale(t.wl_surface(), scale);
                    }
                    t.with_pending_state(|s| {
                        s.size = Some((width as i32, height as i32).into());
                        for (state, on) in
                            [(xdg_toplevel::State::Fullscreen, states.fullscreen), (xdg_toplevel::State::Maximized, states.maximized)]
                        {
                            if on {
                                s.states.set(state);
                            } else {
                                s.states.unset(state);
                            }
                        }
                    });
                    t.send_pending_configure();
                }
                Some(Shell::X11(x, _)) if !x.is_override_redirect() => {
                    let _ = x.set_fullscreen(states.fullscreen);
                    let _ = x.set_maximized(states.maximized);
                    let _ = x.configure(root_rect(width as i32, height as i32));
                }
                _ => {}
            },
            ApEvent::PopupConfigured { window, geometry, .. } => {
                let Some(Shell::Popup(popup)) = self.by_ap(&client, window).map(|w| &w.shell) else { return };
                let rect = popup_rect(&geometry);
                let changed = popup.with_pending_state(|s| std::mem::replace(&mut s.geometry, rect) != rect);
                debug!(window, ?rect, changed, "popup placed");
                if changed && popup.is_initial_configure_sent() {
                    let _ = popup.send_configure();
                }
            }
            // The viewer locked (or let go of) the pointer: so does the constraint here.
            ApEvent::PointerConstraintChanged { window, active, .. } => {
                let Some(surface) = self.by_ap(&client, window).map(|w| w.surface().clone()) else { return };
                let pointer = self.seat.get_pointer().expect("the seat has a pointer");
                smithay::wayland::pointer_constraints::with_pointer_constraint(&surface, &pointer, |c| match c {
                    Some(c) if active => c.activate(),
                    Some(c) if c.is_active() => c.deactivate(),
                    _ => {}
                });
            }
            ApEvent::FrameDone { window, .. } => {
                let Some(surface) = self.by_ap(&client, window).map(|w| w.surface().clone()) else { return };
                self.send_frames(&surface);
            }
            ApEvent::Input { window, serial, event, seat, .. } => {
                let seat = self.seat_for(seat);
                self.handle_input(&client, window, event, &seat);
                if let Some(app) = self.apps.get_mut(&client) {
                    app.input_serial = serial;
                }
            }
            ApEvent::A11yAction { window, action, .. } => {
                if let Some(handle) = self.by_ap(&client, window).map(|w| w.handle) {
                    let _ = self.a11y.send(a11y::Request::Action { window: handle, action });
                }
            }
            ApEvent::A11yResync { window, .. } => {
                warn!(window, "the host dropped this window's accessibility tree; sending it whole");
                if let Some(handle) = self.by_ap(&client, window).map(|w| w.handle) {
                    let _ = self.a11y.send(a11y::Request::Resync { window: handle });
                }
            }
            ApEvent::A11yGeometryRequest { window, nodes, .. } => {
                if let Some(handle) = self.by_ap(&client, window).map(|w| w.handle) {
                    let _ = self.a11y.send(a11y::Request::Geometry { window: handle, nodes });
                }
            }
            // For a popup: the viewer dismissed it (a click outside, Escape).
            ApEvent::CloseRequested { window, .. } => match self.by_ap(&client, window).map(|w| &w.shell) {
                Some(Shell::Popup(p)) => {
                    debug!(window, "popup dismissed by the viewer");
                    p.send_popup_done();
                }
                Some(Shell::Toplevel(t)) => t.send_close(),
                Some(Shell::X11(x, _)) => {
                    let _ = x.close();
                }
                None => {}
            },
            ApEvent::CommitCopied { window, .. } => {
                let Some(app) = self.apps.get_mut(&client) else { return };
                let Some(i) = app.in_flight.iter().position(|(w, _)| *w == window) else {
                    return warn!(window, "CommitCopied for no commit");
                };
                let (_, ids) = app.in_flight.remove(i).expect("found");
                for &id in &ids {
                    if let Some(s) = app.shared.get_mut(&id) {
                        s.in_flight -= 1;
                    }
                }
                for id in ids {
                    self.maybe_release(&client, id);
                }
            }
            // The host closed the app (after an error of ours), unless we did.
            ApEvent::Disconnected => {
                if self.apps.contains_key(&client) {
                    self.app_failed(&client, "the host closed the connection");
                }
            }
            // Drags (draft 33; bridge/drag.rs).
            ApEvent::DragEntered { window, x, y, types, actions, .. } => self.drag_entered(&client, window, x, y, types, actions),
            ApEvent::DragMotion { window, x, y, .. } => self.drag_motion(&client, window, x, y),
            ApEvent::DragLeft { window, .. } => self.drag_left(&client, window),
            ApEvent::Dropped { window, x, y, .. } => self.drag_dropped(&client, window, x, y),
            ApEvent::DragEnded { action, .. } => self.drag_ended(&client, action),
            ApEvent::ClipboardRequest { request, selection: pw_libap::Selection::Drag, mime, .. } => {
                self.read_drag_source(&client, request, mime)
            }
            ApEvent::ClipboardContents { request, data, .. } => self.drag_contents(request, data),
            // The seat's selections and the theme (the settings portal) are
            // the bridge connection's (an app's connection reads only drags);
            // the rest isn't mapped to Wayland yet (xdg-activation).
            ApEvent::ClipboardRequest { .. }
            | ApEvent::ClipboardOffered { .. }
            | ApEvent::Theme(_)
            | ApEvent::AccessibilitySettings(_)
            | ApEvent::KeyboardLayout(_)
            | ApEvent::SeatKeyboardLayout { .. }
            | ApEvent::MenuChosen { .. }
            | ApEvent::MenuClosed { .. }
            | ApEvent::ActivationToken { .. }
            | ApEvent::CapabilitiesPending(_)
            | ApEvent::ShortcutRefused { .. }
            | ApEvent::CapturePick { .. }
            | ApEvent::HostControlReply(_)
            | ApEvent::A11yTreeOf { .. }
            | ApEvent::A11yWatchEnded { .. }
            // The bridge's own connection hears of seats for all.
            | ApEvent::Seats(_) => {}
            ApEvent::ActionInvoked { action, token, .. } => self.action_invoked(&client, &action, &token),
            ApEvent::CapabilityResult { capability, granted, .. } => self.capability_result(&client, capability, granted),
            // A window shared through the portal: its pictures feed its source.
            ApEvent::CaptureStarted { stream, title, .. } => debug!(?client, stream, %title, "cast: the user picked a window to share"),
            ApEvent::CaptureFrame { stream, width, height, pixels, .. } => {
                let found = self.sharing.iter_mut().find(|(_, s)| s.client == client && s.stream == Some(stream));
                if let (Some((&n, s)), Some(daemon)) = (found, &self.audio) {
                    s.size = (width, height);
                    daemon.cast_frame(n, width, height, pixels);
                }
            }
            ApEvent::CaptureEnded { stream, reason, .. } => {
                let found = self.sharing.iter().find(|(_, s)| s.client == client && s.stream == Some(stream)).map(|(&n, _)| n);
                if let Some(n) = found {
                    debug!(?client, stream, %reason, "cast: the capture ended");
                    // Ended before it started: the user didn't pick a window.
                    self.sharing_ended(n, true);
                }
            }
            // A portal session's shortcut pressed in the session: its app hears.
            ApEvent::ShortcutActivated { id, .. } => {
                let pressed = self.apps.get(&client).and_then(|a| a.shortcuts.iter().find(|s| s.ap_id == id));
                if let (Some(s), Some(bus)) = (pressed, &self.bus) {
                    bus.tell(bus::ToBus::Activated { session: s.session.clone(), id: s.id.clone() });
                }
            }
            ApEvent::NotificationClosed { id, activated, reason, .. } => {
                if let Some(bus) = &self.bus {
                    let why = if reason.is_empty() { bus::DISMISSED } else { bus::CLOSED_BY_CALL };
                    bus.tell(bus::ToBus::Closed { id, activated, reason: why });
                }
            }
            ApEvent::Microphone { pts_us, samples, .. } => self.microphone_heard(pts_us, &samples),
            ApEvent::MicrophoneEnded { reason, .. } => microphone_refused(&format!("{client:?}"), &reason),
            // A later draft's events: libap's are non-exhaustive (v1). Look
            // for new ones with each draft, as the arms above do.
            _ => {}
        }
    }

    /// The bridge connection's events: the seat's selections, and the host going away.
    fn handle_bridge_event(&mut self, event: ApEvent) {
        match event {
            ApEvent::ClipboardRequest { request, selection, mime, .. } => self.read_client_selection(request, selection, mime),
            ApEvent::ClipboardOffered { selection, types, .. } => {
                // The session's now, for X11 apps too.
                if let Some(target) = clipboard::target(selection) {
                    self.owners[clipboard::index(target)] = clipboard::Owner::Session;
                    self.x11_selection(target, (!types.is_empty()).then(|| types.clone()));
                }
                let seat = self.seat.clone();
                match (selection, types.is_empty()) {
                    (pw_libap::Selection::Clipboard, false) => set_data_device_selection(&self.display_handle, &seat, types, ()),
                    (pw_libap::Selection::Clipboard, true) => clear_data_device_selection(&self.display_handle, &seat),
                    (pw_libap::Selection::Primary, false) => set_primary_selection(&self.display_handle, &seat, types, ()),
                    (pw_libap::Selection::Primary, true) => clear_primary_selection(&self.display_handle, &seat),
                    // The session never offers a drag as a selection.
                    (pw_libap::Selection::Drag, _) => {}
                }
            }
            ApEvent::ClipboardContents { request, data, .. } => match self.pastes.remove(&request) {
                Some(fd) => clipboard::write_in_background(fd, data),
                None => debug!(request, "a paste's contents for no paste"),
            },
            ApEvent::Disconnected => self.signal.stop(),
            ApEvent::Seats(seats) => self.seats_changed(&seats),
            ApEvent::KeyboardLayout(layout) => self.keyboard_layout(&layout),
            ApEvent::SeatKeyboardLayout { seat, layout, .. } => self.seat_keyboard_layout(seat, &layout),
            // Its apps' settings portal answers from it.
            ApEvent::Theme(theme) => {
                if let Some(bus) = &self.bus {
                    bus.tell(bus::ToBus::Theme(theme));
                }
            }
            _ => {}
        }
    }

    /// The driving viewer's keyboard layout (decision 23): its table as
    /// every seat's keymap, or the bridge's own layout again when it says
    /// nothing usable. The session sends only the driving viewer's, so a
    /// seat of another person's types by it too.
    fn keyboard_layout(&mut self, layout: &pw_libap::KeyboardLayout) {
        let keymap = layout::keymap(layout);
        if keymap == self.layout_keymap {
            return;
        }
        info!(keys = layout.keys.len(), own = keymap.is_none(), "the viewer's keyboard layout");
        self.layout_keymap = keymap;
        let seats: Vec<Seat<Bridge>> = std::iter::once(self.seat.clone()).chain(self.seats.iter().map(|(_, s)| s.clone())).collect();
        for seat in &seats {
            self.set_keymap(seat);
        }
    }

    /// A seat of another person's layout (AP draft 50): its keymap, for its
    /// Wayland seat now and if it's made later; an empty or unusable table
    /// gives it the driving viewer's again.
    fn seat_keyboard_layout(&mut self, id: u32, layout: &pw_libap::KeyboardLayout) {
        let keymap = layout::keymap(layout);
        let at = self.seat_keymaps.iter().position(|(s, _)| *s == id);
        match (keymap, at) {
            (Some(k), Some(i)) if self.seat_keymaps[i].1 == k => return,
            (Some(k), Some(i)) => self.seat_keymaps[i].1 = k,
            (Some(k), None) if self.seat_keymaps.len() < pw_libap::MAX_SEATS => self.seat_keymaps.push((id, k)),
            (Some(_), None) => return debug!(id, "a layout for more seats than the limit: dropped"),
            (None, Some(i)) => {
                self.seat_keymaps.swap_remove(i);
            }
            (None, None) => return,
        }
        info!(id, keys = layout.keys.len(), "a seat's own keyboard layout");
        if let Some(seat) = self.seats.iter().find(|(s, _)| *s == Some(id)).map(|(_, s)| s.clone()) {
            self.set_keymap(&seat);
        }
    }

    /// A seat's keymap: its own layout's (a seat of another person's that
    /// sent one), else the driving viewer's, else the bridge's own.
    fn set_keymap(&mut self, seat: &Seat<Bridge>) {
        let keyboard = seat.get_keyboard().expect("the seat has a keyboard");
        let own = self
            .seats
            .iter()
            .find(|(_, s)| s == seat)
            .and_then(|(id, _)| *id)
            .and_then(|id| self.seat_keymaps.iter().find(|(s, _)| *s == id).map(|(_, k)| k.clone()));
        // The seat's spare keys too, once any types something, over its keymap.
        let slots = &self.spares[self.seat_key(seat)];
        let spares = slots
            .iter()
            .any(Option::is_some)
            .then(|| {
                let (layout, variant, options, ..) = &self.keyboard;
                let base = own.as_deref().or(self.layout_keymap.as_deref());
                layout::with_spares(base, (layout, variant, options.as_deref()), slots)
            })
            .flatten();
        let result = match spares.or(own).or_else(|| self.layout_keymap.clone()) {
            Some(keymap) => keyboard.set_keymap_from_string(self, keymap),
            None => {
                let (layout, variant, options, ..) = self.keyboard.clone();
                keyboard.set_xkb_config(self, XkbConfig { layout: &layout, variant: &variant, options, ..XkbConfig::default() })
            }
        };
        if let Err(e) = result {
            warn!("a seat's keymap failed ({e}): it keeps the one it had");
        }
    }

    /// A Wayland seat's number among the bridge's: 0 its own, then others'
    /// in the order they were made (below SEATS).
    fn seat_key(&self, seat: &Seat<Bridge>) -> usize {
        self.seats.iter().position(|(_, s)| s == seat).map_or(0, |i| i + 1)
    }

    /// The Wayland seat for the host's seat `id` (AP draft 29): the bridge's
    /// own for 0; else the one given it, or a free slot, or a new seat while
    /// there are fewer than MAX_SEATS (past them, the bridge's own).
    fn seat_for(&mut self, id: u32) -> Seat<Bridge> {
        if id == 0 {
            return self.seat.clone();
        }
        if let Some((_, seat)) = self.seats.iter().find(|(s, _)| *s == Some(id)) {
            return seat.clone();
        }
        if let Some(slot) = self.seats.iter_mut().find(|(s, _)| s.is_none()) {
            slot.0 = Some(id);
            let seat = slot.1.clone();
            // Its last person's keymap goes: this one's, or the driver's.
            self.set_keymap(&seat);
            return seat;
        }
        if self.seats.len() >= pw_libap::MAX_SEATS {
            debug!(id, "more seats than the limit: input goes to the bridge's seat");
            return self.seat.clone();
        }
        let name = format!("post-wayland-{}", self.seats.len() + 1);
        let mut seat: Seat<Bridge> = self.seat_state.new_wl_seat(&self.display_handle, name);
        let (layout, variant, options, delay, rate) = self.keyboard.clone();
        let xkb = XkbConfig { layout: &layout, variant: &variant, options: options.clone(), ..XkbConfig::default() };
        if seat.add_keyboard(xkb, delay, rate).is_err() {
            let xkb = XkbConfig { layout: &layout, variant: &variant, ..XkbConfig::default() };
            if let Err(e) = seat.add_keyboard(xkb, delay, rate) {
                warn!("a seat's keymap failed ({e}): its input goes to the bridge's seat");
                return self.seat.clone();
            }
        }
        // The seats are recorded first, so its own layout is found.
        self.seats.push((Some(id), seat.clone()));
        if self.layout_keymap.is_some() || self.seat_keymaps.iter().any(|(s, _)| *s == id) {
            self.set_keymap(&seat);
        }
        viewer_repeats(&seat, rate);
        seat.add_pointer();
        info!(id, "a seat of its own for another person");
        seat
    }

    /// The host's seats changed: those gone let go of their windows, and
    /// their slots are free for the next; new ones get Wayland seats.
    fn seats_changed(&mut self, now: &[pw_libap::Seat]) {
        let gone: Vec<Seat<Bridge>> = self
            .seats
            .iter_mut()
            .filter(|(id, _)| id.is_some_and(|id| !now.iter().any(|s| s.id == id)))
            .map(|(id, seat)| {
                *id = None;
                seat.clone()
            })
            .collect();
        self.seat_keymaps.retain(|(id, _)| now.iter().any(|s| s.id == *id));
        for seat in gone {
            // The next person on the seat starts with none of these.
            let key_of = self.seat_key(&seat);
            (self.spares[key_of], self.next_spare[key_of]) = ([None; layout::SPARES], 0);
            let serial = SERIAL_COUNTER.next_serial();
            let time = self.now();
            if let Some(keyboard) = seat.get_keyboard() {
                keyboard.set_focus(self, None, serial);
            }
            if let Some(pointer) = seat.get_pointer() {
                pointer.motion(self, None, &MotionEvent { location: (0.0, 0.0).into(), serial, time });
                pointer.frame(self);
            }
            self.focused.retain(|(s, _)| *s != seat);
            self.show_active();
        }
        // New ones are made now, so clients have bound them before their input.
        for seat in now {
            self.seat_for(seat.id);
        }
    }

    /// Toplevels with a seat's keyboard in them are shown active, the rest not.
    fn show_active(&mut self) {
        for t in self.windows.iter().filter_map(Window::toplevel) {
            let active = self.focused.iter().any(|(_, root)| root == t.wl_surface());
            t.with_pending_state(|s| {
                if active {
                    s.states.set(xdg_toplevel::State::Activated);
                } else {
                    s.states.unset(xdg_toplevel::State::Activated);
                }
            });
            t.send_pending_configure();
        }
    }

    /// Takes `seat`'s keyboard out of the window `surface` is part of, if
    /// it's there (its toplevel's family has it); else leaves it be (the
    /// desktop's leave for one window can come after another took it).
    fn unfocus(&mut self, surface: &WlSurface, serial: Serial, seat: &Seat<Bridge>) {
        let Some(i) = self.window_index(surface) else { return };
        let root = match &self.windows[i].shell {
            Shell::Toplevel(t) => t.wl_surface().clone(),
            Shell::Popup(p) => smithay::desktop::find_popup_root_surface(&PopupKind::Xdg(p.clone())).unwrap_or_else(|_| surface.clone()),
            Shell::X11(x, _) if x.is_override_redirect() => return,
            Shell::X11(_, s) => s.clone(),
        };
        if !self.focused.iter().any(|(s, r)| s == seat && *r == root) {
            return;
        }
        if seat == &self.seat {
            self.x11_activate(None);
        }
        seat.get_keyboard().expect("the seat has a keyboard").set_focus(self, None, serial);
        self.focused.retain(|(s, _)| s != seat);
        self.show_active();
    }

    /// Where the pointer is when it's over a window's surface: an X11
    /// window's (whose drags speak XDND), or the surface.
    pub(crate) fn pointer_target(&self, surface: &WlSurface) -> Focus {
        match self.window_index(surface).map(|i| &self.windows[i].shell) {
            Some(Shell::X11(x, _)) => Focus::X11(x.clone()),
            _ => Focus::Wayland(surface.clone()),
        }
    }

    /// Gives a window `seat`'s keyboard: a toplevel, or a popup with a grab
    /// (a menu); other popups pass it to their toplevel, which is shown active.
    fn focus(&mut self, surface: &WlSurface, serial: Serial, seat: &Seat<Bridge>) {
        let Some(i) = self.window_index(surface) else { return };
        let (target, root) = match &self.windows[i].shell {
            Shell::Toplevel(t) => (Focus::Wayland(t.wl_surface().clone()), t.wl_surface().clone()),
            Shell::Popup(p) => {
                let root = smithay::desktop::find_popup_root_surface(&PopupKind::Xdg(p.clone())).unwrap_or_else(|_| surface.clone());
                (Focus::Wayland(if self.windows[i].grab { surface.clone() } else { root.clone() }), root)
            }
            // X11 menus take the keyboard with X's own grabs.
            Shell::X11(x, _) if x.is_override_redirect() => return,
            Shell::X11(x, s) => (Focus::X11(x.clone()), s.clone()),
        };
        let keyboard = seat.get_keyboard().expect("the seat has a keyboard");
        if keyboard.current_focus().as_ref() == Some(&target) {
            return;
        }
        // X has one focus: the bridge's seat's.
        if seat == &self.seat {
            let x11 = match &target {
                Focus::X11(x) => Some(x.clone()),
                Focus::Wayland(_) => None,
            };
            self.x11_activate(x11.as_ref());
        }
        keyboard.set_focus(self, Some(target), serial);
        self.focused.retain(|(s, _)| s != seat);
        self.focused.push((seat.clone(), root));
        self.show_active();
    }

    /// Makes the seat's modifiers those a key came with: Wayland apps read
    /// modifiers from the keys held, but a viewer's desktop can say Ctrl is
    /// down with no Ctrl key pressed (a virtual keyboard's modifiers, as
    /// `wtype -M ctrl` sends; Ctrl held before the window took the
    /// keyboard). The left key of each one missing is pressed, and let go
    /// when a later key comes without it; keys really held are left alone.
    fn match_modifiers(&mut self, seat: &Seat<Bridge>, wanted: u32, time: smithay::backend::input::InputTime) {
        use pw_proto::common::Modifiers;
        let keyboard = seat.get_keyboard().expect("the seat has a keyboard");
        let have = keyboard.modifier_state();
        let added = self.added_modifiers.iter().find(|(s, _)| s == seat).map_or(0, |(_, bits)| *bits);
        let mut now = added;
        for (bit, held, code) in [
            (Modifiers::SHIFT, have.shift, "ShiftLeft"),
            (Modifiers::CONTROL, have.ctrl, "ControlLeft"),
            (Modifiers::ALT, have.alt, "AltLeft"),
            (Modifiers::META, have.logo, "MetaLeft"),
        ] {
            let state = match (wanted & bit != 0, held, added & bit != 0) {
                (true, false, _) => KeyState::Pressed,
                (false, true, true) => KeyState::Released,
                _ => continue,
            };
            let Some(evdev) = pw_keymap::evdev_from_code(code) else { continue };
            now = if state == KeyState::Pressed { now | bit } else { now & !bit };
            keyboard
                .input::<(), _>(self, Keycode::from(evdev + 8), state, SERIAL_COUNTER.next_serial(), time, |_, _, _| FilterResult::Forward);
        }
        self.added_modifiers.retain(|(s, _)| s != seat);
        if now != 0 {
            self.added_modifiers.push((seat.clone(), now));
        }
    }

    /// A key's press or release at the keyboard's filter: to the client, or
    /// held back when its text comes as the viewer's commit. A key typing
    /// through the keymap what the viewer says it means goes, and the commit
    /// echoing it is dropped; one typing something else (the viewer's layout
    /// not the keymap's, a composed é) or a dead key (the device composes) is
    /// held back where the client takes text (`texts`: text input on, or an
    /// X11 app, which takes commits by spare keys), and its commit typed
    /// instead.
    /// Shortcuts (Ctrl, Alt or Super held) always go as keys, but for AltGr's
    /// text as browsers on Windows report it (Control and Alt with a symbol),
    /// and a key sent as a key has its commit dropped.
    fn text_or_key(&mut self, key: &pw_proto::common::Key, seat: usize, evdev: u32, texts: bool, typed: Option<char>) -> FilterResult<()> {
        use pw_proto::common::Modifiers;
        if !key.pressed {
            return match self.held_back.iter().position(|&e| e == (seat, evdev)) {
                Some(i) => {
                    self.held_back.swap_remove(i);
                    FilterResult::Intercept(())
                }
                None => FilterResult::Forward,
            };
        }
        self.echo[seat] = None;
        let means = one_char(&key.key);
        let held = key.modifiers.0;
        // Browsers on Windows report AltGr as Control and Alt: with both, a
        // symbol or a letter beyond ASCII (@, €, ą) is AltGr's text; a plain
        // letter or digit (Ctrl+Alt+T) stays a shortcut.
        let altgr = held & (Modifiers::CONTROL | Modifiers::ALT) == Modifiers::CONTROL | Modifiers::ALT
            && held & Modifiers::META == 0
            && means.is_some_and(|c| !c.is_ascii_alphanumeric());
        let shortcut = !altgr && held & (Modifiers::CONTROL | Modifiers::ALT | Modifiers::META) != 0;
        // AltGr's text always comes as the commit: with Ctrl held at the
        // client, even the right keysym would be a Ctrl shortcut there.
        let hold = texts && (altgr || !shortcut && (key.key == "Dead" || means.is_some_and(|m| typed != Some(m))));
        if hold && self.held_back.len() < HELD_BACK {
            self.held_back.push((seat, evdev));
            return FilterResult::Intercept(());
        }
        // Sent as a key, it typed what it typed: its commit isn't typed
        // again, even where they differ (text input not on yet).
        self.echo[seat] = means;
        FilterResult::Forward
    }

    /// A commit for a client without text input (an X11 app, through
    /// Xwayland; a Wayland client that never turned it on): each character
    /// typed by a spare key (`layout::SPARES`) the seat's keymap binds to
    /// it, as `xdotool type` does, the keymap sent again when a character
    /// isn't bound yet. Past the spare keys in one commit, the keys typed so
    /// far go before their slots are bound again (an X client reading its
    /// keymap late may then read a key by the newer one: the same race as
    /// xdotool's).
    fn type_by_spares(&mut self, text: &str, seat: &Seat<Bridge>, time: smithay::backend::input::InputTime) {
        let key_of = self.seat_key(seat);
        let mut pressing: Vec<usize> = Vec::with_capacity(layout::SPARES);
        let mut changed = false;
        for c in text.chars().filter(|c| !c.is_control()) {
            let slot = match self.spares[key_of].iter().position(|s| *s == Some(c)) {
                Some(slot) => slot,
                None => {
                    let slot = self.next_spare[key_of];
                    if pressing.contains(&slot) {
                        self.press_spares(&pressing, changed, seat, time);
                        pressing.clear();
                    }
                    self.next_spare[key_of] = (slot + 1) % layout::SPARES;
                    self.spares[key_of][slot] = Some(c);
                    changed = true;
                    slot
                }
            };
            pressing.push(slot);
            if pressing.len() == layout::SPARES {
                self.press_spares(&pressing, changed, seat, time);
                pressing.clear();
                changed = false;
            }
        }
        self.press_spares(&pressing, changed, seat, time);
    }

    /// A commit's deletions as keys: Backspace `before` times, Delete
    /// `after` (at most DELETE_KEYS each, more than any input method's).
    fn delete_by_keys(&mut self, seat: &Seat<Bridge>, before: u32, after: u32, time: smithay::backend::input::InputTime) {
        let keyboard = seat.get_keyboard().expect("the seat has a keyboard");
        for (evdev, times) in [(14u32, before), (111, after)] {
            for _ in 0..times.min(DELETE_KEYS) {
                for state in [KeyState::Pressed, KeyState::Released] {
                    keyboard.input::<(), _>(self, Keycode::from(evdev + 8), state, SERIAL_COUNTER.next_serial(), time, |_, _, _| {
                        FilterResult::Forward
                    });
                }
            }
        }
    }

    /// Presses and lets go of spare keys, the keymap sent first if their
    /// characters changed.
    fn press_spares(&mut self, slots: &[usize], changed: bool, seat: &Seat<Bridge>, time: smithay::backend::input::InputTime) {
        if slots.is_empty() {
            return;
        }
        if changed {
            self.set_keymap(seat);
        }
        let keyboard = seat.get_keyboard().expect("the seat has a keyboard");
        // Control and Alt held (a browser's AltGr on Windows is Control and
        // Alt) would make the keys shortcuts: let go of them around the
        // keys, and press them again after, as `xdotool type
        // --clearmodifiers` does.
        let held: Vec<Keycode> = keyboard.pressed_keys().into_iter().filter(|k| CONTROL_ALT.contains(&k.raw().saturating_sub(8))).collect();
        let send = |bridge: &mut Bridge, keycode: Keycode, state: KeyState| {
            keyboard.input::<(), _>(bridge, keycode, state, SERIAL_COUNTER.next_serial(), time, |_, _, _| FilterResult::Forward);
        };
        for &k in &held {
            send(self, k, KeyState::Released);
        }
        for &slot in slots {
            let keycode = Keycode::from(layout::spare_key(slot) + 8);
            for state in [KeyState::Pressed, KeyState::Released] {
                send(self, keycode, state);
            }
        }
        for &k in &held {
            send(self, k, KeyState::Pressed);
        }
        debug!(keys = slots.len(), changed, "a commit typed by spare keys");
    }

    fn handle_input(&mut self, client: &AppKey, window: ApWindow, event: InputEvent, seat: &Seat<Bridge>) {
        let Some((surface, origin)) = self.by_ap(client, window).map(|w| (w.surface().clone(), w.origin)) else { return };
        // A client that never bound the seat (GTK 4 binds only the first, as
        // does Xwayland) gets it on the bridge's own: the keys arrive, with
        // the modifiers shared.
        let bound = |seat: &Seat<Bridge>| self.display_handle.get_client(surface.id()).is_ok_and(|c| !seat.client_seats(&c).is_empty());
        let seat = if seat != &self.seat && !bound(seat) { &self.seat.clone() } else { seat };
        let serial = SERIAL_COUNTER.next_serial();
        let time = self.now();
        let pointer = seat.get_pointer().expect("the seat has a pointer");
        let own = seat == &self.seat;
        match event {
            InputEvent::Key(key) => {
                // Keys the viewer's input method used aren't forwarded
                // (docs/design/keyboard-and-ime.md). Repeats come from the
                // viewer (decision 23; apps are told not to repeat): each
                // reaches the app as the key pressed again (viewer_repeats).
                tracing::debug!(code = key.code, pressed = key.pressed, repeat = key.repeat, "key");
                if key.composing || (key.repeat && !key.pressed) {
                    return;
                }
                let Some(evdev) = pw_keymap::evdev_from_code(&key.code) else {
                    return debug!(code = %key.code, "key with no evdev code");
                };
                self.focus(&surface, serial, seat);
                if key.pressed && !pw_keymap::is_modifier_code(&key.code) {
                    self.match_modifiers(seat, key.modifiers.0, time);
                }
                let state = if key.pressed { KeyState::Pressed } else { KeyState::Released };
                let keyboard = seat.get_keyboard().expect("the seat has a keyboard");
                // XKB keycodes are evdev + 8. A repeat is the seat's
                // (compositor-side) repeat of the held key: see viewer_repeats.
                let keycode = Keycode::from(evdev + 8);
                // Text from the device, where the client takes it as text,
                // or never can (X11 apps take commits by spare keys); a
                // Wayland client that hasn't turned text input on gets keys.
                let x11 = self
                    .display_handle
                    .get_client(surface.id())
                    .is_ok_and(|c| c.get_data::<smithay::xwayland::XWaylandClientData>().is_some());
                let key_of = self.seat_key(seat);
                let texts = x11 || self.text_inputs.enabled_on(key_of, &surface);
                if key.repeat {
                    // A repeat comes with its commit too (the SDK paces both):
                    // typed by the key, or by the commit if the key's held back.
                    self.echo[key_of] = None;
                    if !self.held_back.contains(&(key_of, evdev)) {
                        keyboard.input_repeat::<(), _>(self, keycode, serial, time, |_, _, _| FilterResult::Forward);
                        self.echo[key_of] = one_char(&key.key);
                    }
                } else {
                    keyboard.input::<(), _>(self, keycode, state, serial, time, |bridge, _, handle| {
                        bridge.text_or_key(&key, key_of, evdev, texts, handle.modified_sym().key_char())
                    });
                }
            }
            // What the device typed or composed (decision 23), as the input
            // method's, unless its key typed it already.
            // A seat of another person's has its own: its text inputs, its
            // echo, its spare keys.
            InputEvent::Text(edit) => {
                let key_of = self.seat_key(seat);
                match edit {
                    pw_libap::TextEdit::Commit { text, mut delete_before, mut delete_after, .. } => {
                        let deletes = delete_before > 0 || delete_after > 0;
                        let echoed = self.echo[key_of].take().is_some_and(|c| !deletes && text.chars().eq(std::iter::once(c)));
                        if echoed {
                            return;
                        }
                        // Deletions a client can't be told in its bytes (no
                        // surrounding text, or no text input) go as keys.
                        if deletes && !self.text_inputs.knows_surrounding(key_of) {
                            self.delete_by_keys(seat, delete_before, delete_after, time);
                            (delete_before, delete_after) = (0, 0);
                        }
                        if !self.text_inputs.commit(key_of, &text, delete_before, delete_after) {
                            self.type_by_spares(&text, seat, time);
                        }
                    }
                    pw_libap::TextEdit::Preedit { text, cursor, .. } => {
                        self.text_inputs.preedit(key_of, &text, cursor);
                    }
                }
            }
            // The desktop focused the viewer's window, or something else
            // (draft 37): the seat's keyboard goes in or comes out, so the
            // app shows itself active as on any desktop.
            InputEvent::KeyboardFocus { focused: true } => self.focus(&surface, serial, seat),
            InputEvent::KeyboardFocus { focused: false } => self.unfocus(&surface, serial, seat),
            // Unaccelerated motion, while the pointer's locked (a game's look).
            InputEvent::PointerRelative { dx, dy } => {
                // Relative motion goes where the pointer is: into the window
                // first if it isn't there (a lock means it is, at the viewer).
                let target = self.pointer_target(&surface);
                if pointer.current_focus().as_ref() != Some(&target) {
                    let location = (f64::from(origin.0), f64::from(origin.1));
                    pointer.motion(
                        self,
                        Some((target.clone(), (0.0, 0.0).into())),
                        &MotionEvent { location: location.into(), serial, time },
                    );
                }
                let event = smithay::input::pointer::RelativeMotionEvent { delta: (dx, dy).into(), delta_unaccel: (dx, dy).into(), time };
                pointer.relative_motion(self, Some((target, (0.0, 0.0).into())), &event);
                pointer.frame(self);
            }
            InputEvent::PointerMotion { x, y } => {
                // The cursor shown is the bridge's seat's.
                if own {
                    self.pointer_window = Some((client.clone(), window));
                }
                // Each window's surface is its own space: (0, 0) at its surface's origin.
                let location = (x + f64::from(origin.0), y + f64::from(origin.1));
                let target = self.pointer_target(&surface);
                // Where the pointer went, and whether a grab (a drag's) had it.
                if pointer.current_focus().as_ref() != Some(&target) {
                    debug!(?client, window, grabbed = pointer.is_grabbed(), "the pointer moved into a window");
                }
                pointer.motion(self, Some((target, (0.0, 0.0).into())), &MotionEvent { location: location.into(), serial, time });
                pointer.frame(self);
            }
            InputEvent::PointerLeave => {
                pointer.motion(self, None, &MotionEvent { location: (0.0, 0.0).into(), serial, time });
                pointer.frame(self);
            }
            InputEvent::PointerButton { button, pressed } => {
                let Some(button) = pw_keymap::evdev_button(button) else { return };
                // Clicks outside a menu dismiss it at the viewer (its desktop's
                // popup grab), which closes the popup window here.
                if pressed {
                    self.focus(&surface, serial, seat);
                }
                let state = if pressed { ButtonState::Pressed } else { ButtonState::Released };
                debug!(?client, window, button, pressed, grabbed = pointer.is_grabbed(), "pointer button");
                pointer.button(self, &ButtonEvent { button, state, serial, time });
                pointer.frame(self);
            }
            InputEvent::Scroll { dx, dy } => {
                // Browsers scroll by notches (v120), terminals by value.
                let mut frame = AxisFrame::new(time).source(AxisSource::Wheel);
                for (axis, d) in [(Axis::Horizontal, dx), (Axis::Vertical, dy)] {
                    if d != 0.0 {
                        let notches = d / NOTCH_PIXELS;
                        frame = frame.value(axis, notches * WAYLAND_NOTCH).v120(axis, (notches * 120.0).round() as i32);
                    }
                }
                pointer.axis(self, frame);
                pointer.frame(self);
            }
        }
    }

    /// Sends a window's picture: its buffer whole, `changed` the rectangles
    /// damaged (all of it if the host lacks the picture at this size). Makes
    /// the AP window first if there isn't one yet.
    fn send_window(&mut self, index: usize, changed: Vec<Rect>) {
        let window = &self.windows[index];
        let Some(shown) = window.shown.clone() else { return };
        let (width, height) = (shown.crop.width as u32, shown.crop.height as u32);
        let picture = Rect { x: 0, y: 0, width, height };
        let whole = window.sent != Some((width, height));
        let rects: Vec<Rect> = if whole { vec![picture] } else { changed.into_iter().filter_map(|r| r.intersect(picture)).collect() };
        if rects.is_empty() {
            return;
        }
        let damage: Vec<pw_libap::Rect> =
            rects.iter().map(|r| pw_libap::Rect { x: r.x, y: r.y, width: r.width, height: r.height }).collect();
        let source = region(&shown, picture).source;
        let ap = match window.ap {
            Some(ap) => ap,
            None => match self.create(index, width, height) {
                Some(ap) => ap,
                // A popup whose parent isn't shown (yet): nothing to show it beside.
                None => return,
            },
        };
        let (ratio, client) = (self.windows[index].ratio, self.windows[index].client.clone());
        let Some(app) = self.apps.get_mut(&client) else { return };
        if let Err(e) = app.conn.commit_buffer_with_format(ap, width, height, ratio, shown.format, source, &damage, app.input_serial) {
            return self.app_failed(&client, e);
        }
        if let Some(s) = app.shared.get_mut(&shown.id) {
            s.in_flight += 1;
        }
        app.in_flight.push_back((ap, vec![shown.id]));
        self.windows[index].sent = Some((width, height));
    }

    /// Tells the window's app its icon: its app id's, if one's found (else
    /// none). Whether the app's still there.
    fn send_icon(&mut self, client: &AppKey, ap: ApWindow, app_id: &str, surface: &WlSurface) -> bool {
        let images = self.own_icon(surface).or_else(|| self.icons.of(app_id)).unwrap_or_default();
        let Some(app) = self.apps.get_mut(client) else { return false };
        if let Err(e) = app.conn.set_window_icon(ap, &images) {
            self.app_failed(client, e);
            return false;
        }
        true
    }

    /// The icon a window's client set for it: an X11 window's
    /// `_NET_WM_ICON`, a Wayland toplevel's xdg-toplevel-icon-v1 (its
    /// pictures, else the theme's icon it names); None if it set none, or
    /// none that can be shown, so its app's serves.
    fn own_icon(&self, surface: &WlSurface) -> Option<Vec<IconImage>> {
        use smithay::wayland::xdg_toplevel_icon::ToplevelIconCachedState;
        if let Some(Shell::X11(x11, _)) = self.window_index(surface).map(|i| &self.windows[i].shell) {
            return x11_icon(x11);
        }
        let (name, buffers) = with_states(surface, |states| {
            let mut cached = states.cached_state.get::<ToplevelIconCachedState>();
            let icon = cached.current();
            (icon.icon_name().map(str::to_string), icon.buffers().to_vec())
        });
        let pictures: Vec<IconImage> = buffers
            .iter()
            // Bound: a few sizes' worth; viewers are sent four.
            .take(16)
            .filter_map(|(buffer, _)| cursor::read(buffer, 1.0))
            .map(|p| IconImage { width: p.width, height: p.height, pixels: p.pixels.into() })
            .collect();
        if !pictures.is_empty() {
            return Some(crate::icons::pick(pictures));
        }
        // A theme's name; never a path, which would read the bridge's files.
        self.icons.named(name.as_deref().filter(|n| !n.starts_with('/'))?)
    }

    /// An X11 window's `_NET_WM_ICON` changed: sent again if it shows.
    pub(crate) fn x11_icon_changed(&mut self, window: &X11Surface) {
        let Some(i) = self.windows.iter().position(|w| matches!(&w.shell, Shell::X11(x, _) if x == window)) else { return };
        let (Some(ap), Shell::X11(_, surface)) = (self.windows[i].ap, &self.windows[i].shell) else { return };
        let (client, surface, app_id) = (self.windows[i].client.clone(), surface.clone(), window.class());
        self.send_icon(&client, ap, &app_id, &surface);
    }

    /// Makes a window's AP window, `width` x `height` picture pixels: a
    /// toplevel (a dialog if it has a parent) or a popup beside its parent.
    fn create(&mut self, index: usize, width: u32, height: u32) -> Option<ApWindow> {
        let window = &self.windows[index];
        let (lw, lh) = ((f64::from(width) / window.ratio).round() as u32, (f64::from(height) / window.ratio).round() as u32);
        let (lw, lh) = (lw.max(1), lh.max(1));
        let client = window.client.clone();
        let ap_of = |surface: Option<WlSurface>| surface.and_then(|s| self.windows.iter().find(|w| *w.surface() == s)).and_then(|w| w.ap);
        let new = match &window.shell {
            Shell::Toplevel(t) => {
                let parent = ap_of(t.parent());
                NewWindow {
                    title: Self::title(t),
                    width: lw,
                    height: lh,
                    app_id: Self::app_id(t),
                    role: if parent.is_some() { WindowRole::Dialog } else { WindowRole::Toplevel },
                    parent: parent.unwrap_or(0),
                    ..Default::default()
                }
            }
            Shell::Popup(p) => {
                let parent = ap_of(p.get_parent_surface())?;
                let positioner = p.with_pending_state(|s| positioner(&s.positioner));
                // Its toplevel's app id (xdg_popup has none of its own).
                let root = smithay::desktop::find_popup_root_surface(&PopupKind::Xdg(p.clone())).ok();
                let app_id =
                    root.and_then(|r| self.windows.iter().find(|w| *w.surface() == r)).and_then(Window::toplevel).map(Self::app_id);
                NewWindow {
                    width: lw,
                    height: lh,
                    role: WindowRole::Popup,
                    parent,
                    positioner: Some(positioner),
                    grab: window.grab,
                    app_id: app_id.unwrap_or_default(),
                    ..Default::default()
                }
            }
            // A menu or tooltip: a popup of its app's latest window, at its point
            // on the root (where that window's origin is).
            Shell::X11(x, _) if x.is_override_redirect() => {
                let parent = self
                    .windows
                    .iter()
                    .rev()
                    .find(|w| w.client == client && w.ap.is_some() && matches!(&w.shell, Shell::X11(p, _) if !p.is_override_redirect()))
                    .and_then(|w| w.ap)?;
                let at = x.geometry().loc;
                let tooltip = matches!(x.window_type(), Some(WmWindowType::Tooltip));
                NewWindow {
                    width: lw,
                    height: lh,
                    role: if tooltip { WindowRole::Tooltip } else { WindowRole::Popup },
                    parent,
                    positioner: Some(Positioner {
                        anchor: Some(LogicalRect { x: f64::from(at.x), y: f64::from(at.y), width: 1.0, height: 1.0 }),
                        anchor_edge: 1 | 4,
                        gravity: 2 | 8,
                        adjust: 1 | 2,
                        width: f64::from(lw),
                        height: f64::from(lh),
                        ..Default::default()
                    }),
                    app_id: x.class(),
                    ..Default::default()
                }
            }
            Shell::X11(x, _) => {
                let parent = x
                    .is_transient_for()
                    .and_then(|id| self.windows.iter().find(|w| matches!(&w.shell, Shell::X11(p, _) if p.window_id() == id)))
                    .filter(|w| w.client == client)
                    .and_then(|w| w.ap);
                NewWindow {
                    title: x.title(),
                    width: lw,
                    height: lh,
                    app_id: x.class(),
                    role: if parent.is_some() { WindowRole::Dialog } else { WindowRole::Toplevel },
                    parent: parent.unwrap_or(0),
                    ..Default::default()
                }
            }
        };
        let (title, app_id, role, parent) = (new.title.clone(), new.app_id.clone(), new.role, new.parent);
        let created = self.apps.get_mut(&client)?.conn.create(new);
        let ap = match created {
            Ok(ap) => ap,
            Err(e) => {
                self.app_failed(&client, e);
                return None;
            }
        };
        info!(window = ap, %title, %app_id, ?role, parent, width, height, "window opened");
        self.last_handle += 1;
        let handle = self.last_handle;
        self.windows[index].ap = Some(ap);
        self.windows[index].handle = handle;
        self.windows[index].parent = (parent != 0).then_some(parent);
        // Its app's icon, on its own windows (popups have their parent's).
        let surface = self.windows[index].surface().clone();
        self.windows[index].icon_set = false;
        if role != WindowRole::Popup && role != WindowRole::Tooltip && !self.send_icon(&client, ap, &app_id, &surface) {
            return None;
        }
        // Its app asked for the keyboard's shortcuts, or constrained the
        // pointer, before it showed.
        let surface = self.windows[index].surface().clone();
        if self.inhibited.contains(&surface) {
            self.shortcuts_inhibited(&surface, true);
        }
        // Relays that reported before their terminal's window showed.
        if parent == 0 {
            self.resolve_relays();
        }
        if let Some(&(_, kind)) = self.constrained.iter().find(|(s, _)| *s == surface) {
            self.pointer_constrained(&surface, kind);
        }
        // States it asked for before it showed (a video player starting fullscreen).
        let wanted = self.windows[index].wanted;
        for (state, on) in [(WindowState::Fullscreen, wanted.fullscreen), (WindowState::Maximized, wanted.maximized)] {
            if on
                && let Some(app) = self.apps.get_mut(&client)
                && let Err(e) = app.conn.request_window_state(ap, state, on)
            {
                self.app_failed(&client, e);
                return None;
            }
        }
        // A launch token it spent before it showed (GTK spends
        // XDG_ACTIVATION_TOKEN as it presents its first window).
        if let Some(token) = self.windows[index].token.take()
            && let Some(app) = self.apps.get_mut(&client)
            && let Err(e) = app.conn.activate(ap, &token)
        {
            self.app_failed(&client, e);
            return None;
        }
        // Find a toplevel's accessibility tree by its process.
        let pid = match &self.windows[index].shell {
            Shell::Toplevel(t) => self
                .display_handle
                .get_client(t.wl_surface().id())
                .ok()
                .and_then(|c| c.get_credentials(&self.display_handle).ok())
                .and_then(|c| u32::try_from(c.pid).ok()),
            Shell::X11(x, _) if !x.is_override_redirect() => Some(client.1),
            _ => None,
        };
        {
            if let Some(pid) = pid {
                let origin = self.windows[index].origin;
                let _ = self.a11y.send(a11y::Request::Track { window: handle, pid, title, origin, size: (lw, lh) });
            }
        }
        Some(ap)
    }

    /// A window went: its AP window too. The host removes its children with
    /// it, so the ones still open here forget theirs; dialogs are made again
    /// at once, on their own (popups can't outlive their parent in Wayland).
    fn window_gone(&mut self, index: usize) {
        let window = self.windows.remove(index);
        let client = window.client.clone();
        if let Some(s) = &window.shown {
            self.superseded(&client, s.id);
        }
        let Some(ap) = window.ap else { return };
        info!(window = ap, "window closed");
        let _ = self.a11y.send(a11y::Request::Untrack { window: window.handle });
        // A client that left has no app any more: the host removed its windows with it.
        let Some(app) = self.apps.get_mut(&client) else { return };
        if let Err(e) = app.conn.destroy_window(ap) {
            return self.app_failed(&client, e);
        }
        let mut gone = vec![ap];
        let mut orphans = Vec::new();
        while let Some(parent) = gone.pop() {
            for (i, w) in
                self.windows.iter_mut().enumerate().filter(|(_, w)| w.ap.is_some() && w.client == client && w.parent == Some(parent))
            {
                let child = w.ap.take().expect("filtered");
                (w.parent, w.sent) = (None, None);
                let _ = self.a11y.send(a11y::Request::Untrack { window: w.handle });
                gone.push(child);
                orphans.push(i);
            }
        }
        for i in orphans {
            self.send_window(i, Vec::new());
        }
    }

    fn host_failed(&self, e: pw_libap::Error) {
        warn!(error = %e, "lost the host");
        self.signal.stop();
    }

    /// Shares `buffer` with the host if it isn't yet, and marks it the latest
    /// on its surface. Returns where its pixels are, or None for buffers we
    /// can't share.
    fn share(&mut self, client: &AppKey, buffer: &WlBuffer) -> Option<(BufferId, Place, (usize, usize), PixelFormat)> {
        if let Ok(dmabuf) = get_dmabuf(buffer) {
            let desc = self.gpu.describe(dmabuf)?;
            let (size, format) = ((desc.width as usize, desc.height as usize), desc.format);
            let app = self.apps.get_mut(client)?;
            let id = match app.buffer_ids.get(&buffer.id()) {
                Some(&id) => id,
                None => {
                    let planes: Vec<_> = dmabuf.handles().collect();
                    debug!(width = desc.width, height = desc.height, layout = desc.layout, planes = planes.len(), "GPU buffer shared");
                    let id = match app.conn.add_gpu_buffer(desc, &planes) {
                        Ok(id) => id,
                        Err(e) => {
                            self.app_failed(client, e);
                            return None;
                        }
                    };
                    app.register(buffer, id);
                    id
                }
            };
            app.mark_latest(id);
            return Some((id, Place::Gpu, size, format));
        }
        let (fd, data) = match with_buffer_fd(buffer, |fd, data| (fd.try_clone_to_owned(), data)) {
            Ok(r) => r,
            Err(e) => {
                warn!(error = %e, "not an shm buffer");
                return None;
            }
        };
        if !matches!(data.format, wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888) {
            warn!(format = ?data.format, "unsupported shm format");
            return None;
        }
        if data.width <= 0 || data.height <= 0 || data.stride < data.width * 4 {
            return None;
        }
        let app = self.apps.get_mut(client)?;
        let id = match app.buffer_ids.get(&buffer.id()) {
            Some(&id) => id,
            None => {
                let fd = fd.ok()?;
                let id = match app.conn.add_buffer(std::os::fd::AsFd::as_fd(&fd)) {
                    Ok(id) => id,
                    Err(e) => {
                        self.app_failed(client, e);
                        return None;
                    }
                };
                app.register(buffer, id);
                id
            }
        };
        app.mark_latest(id);
        let layout = Layout { offset: data.offset as u64, stride: data.stride as u32 };
        let format = if data.format == wl_shm::Format::Argb8888 { PixelFormat::Bgra8888Premultiplied } else { PixelFormat::Bgrx8888 };
        Some((id, Place::Memory(layout), (data.width as usize, data.height as usize), format))
    }

    /// A buffer stopped being the latest on its surface.
    fn superseded(&mut self, client: &AppKey, id: BufferId) {
        if let Some(s) = self.apps.get_mut(client).and_then(|a| a.shared.get_mut(&id)) {
            s.latest = false;
        }
        self.maybe_release(client, id);
    }

    /// Releases a buffer to its client once nothing here or at the host needs it.
    fn maybe_release(&mut self, client: &AppKey, id: BufferId) {
        let Some(s) = self.apps.get_mut(client).and_then(|a| a.shared.get_mut(&id)) else { return };
        if s.in_flight == 0 && !s.latest && !s.released {
            s.released = true;
            if s.buffer.is_alive() {
                s.buffer.release();
            }
        }
    }
}

/// A region of the picture at `area`, read from `shown`'s buffer.
fn region(shown: &Shown, area: Rect) -> Region {
    let source = match shown.place {
        Place::Memory(layout) => Source::Shared { buffer: shown.id, offset: layout.at(shown.crop, area.x, area.y), stride: layout.stride },
        Place::Gpu => Source::Gpu { buffer: shown.id, x: shown.crop.x as u32 + area.x, y: shown.crop.y as u32 + area.y },
    };
    Region { x: area.x, y: area.y, width: area.width, height: area.height, source }
}

/// xdg-positioner's rules as AP's: the same edges, gravity and adjustment
/// bits (AP's adjustment bits are xdg's), in the parent's window geometry.
fn positioner(p: &PositionerState) -> Positioner {
    use xdg_positioner::{Anchor, Gravity};
    const TOP: u32 = 1;
    const BOTTOM: u32 = 2;
    const LEFT: u32 = 4;
    const RIGHT: u32 = 8;
    let anchor = match p.anchor_edges {
        Anchor::Top => TOP,
        Anchor::Bottom => BOTTOM,
        Anchor::Left => LEFT,
        Anchor::Right => RIGHT,
        Anchor::TopLeft => TOP | LEFT,
        Anchor::BottomLeft => BOTTOM | LEFT,
        Anchor::TopRight => TOP | RIGHT,
        Anchor::BottomRight => BOTTOM | RIGHT,
        _ => 0,
    };
    let gravity = match p.gravity {
        Gravity::Top => TOP,
        Gravity::Bottom => BOTTOM,
        Gravity::Left => LEFT,
        Gravity::Right => RIGHT,
        Gravity::TopLeft => TOP | LEFT,
        Gravity::BottomLeft => BOTTOM | LEFT,
        Gravity::TopRight => TOP | RIGHT,
        Gravity::BottomRight => BOTTOM | RIGHT,
        _ => 0,
    };
    let r = p.anchor_rect;
    Positioner {
        anchor: Some(LogicalRect { x: f64::from(r.loc.x), y: f64::from(r.loc.y), width: f64::from(r.size.w), height: f64::from(r.size.h) }),
        anchor_edge: anchor,
        gravity,
        offset_x: f64::from(p.offset.x),
        offset_y: f64::from(p.offset.y),
        adjust: p.constraint_adjustment.bits() & 0x3f,
        width: f64::from(p.rect_size.w),
        height: f64::from(p.rect_size.h),
    }
}

/// Where a viewer put a popup, as xdg_popup.configure's geometry (whole
/// logical pixels, at least one each way).
fn popup_rect(r: &LogicalRect) -> smithay::utils::Rectangle<i32, smithay::utils::Logical> {
    let (x, y) = (r.x.round() as i32, r.y.round() as i32);
    smithay::utils::Rectangle::new((x, y).into(), ((r.width.round() as i32).max(1), (r.height.round() as i32).max(1)).into())
}

struct ClientState {
    compositor_state: CompositorClientState,
    /// Where the client says it left (its app's connection closes).
    gone: smithay::reexports::calloop::channel::Sender<ClientId>,
}

impl ClientData for ClientState {
    fn disconnected(&self, client: ClientId, reason: DisconnectReason) {
        debug!(?client, ?reason, "a client disconnected");
        let _ = self.gone.send(client);
    }
}

impl CompositorHandler for Bridge {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        if let Some(xwayland) = client.get_data::<smithay::xwayland::XWaylandClientData>() {
            return &xwayland.compositor_state;
        }
        &client.get_data::<ClientState>().expect("every client has our state").compositor_state
    }

    fn commit(&mut self, surface: &WlSurface) {
        self.constraints_dropped(surface);
        // An icon its client set, now committed, on a window that shows.
        if let Some(i) = self.window_index(surface)
            && self.windows[i].icon_set
            && let Some(ap) = self.windows[i].ap
            && let Shell::Toplevel(t) = &self.windows[i].shell
        {
            let (client, app_id) = (self.windows[i].client.clone(), Self::app_id(t));
            self.windows[i].icon_set = false;
            self.send_icon(&client, ap, &app_id, surface);
        }
        if let Some(i) = self.window_index(surface) {
            match &self.windows[i].shell {
                Shell::Toplevel(t) if !t.is_initial_configure_sent() => {
                    t.send_configure();
                }
                Shell::Popup(p) if !p.is_initial_configure_sent() => {
                    let _ = p.send_configure();
                }
                _ => {}
            }
        }

        // The new buffer, the damage since the last one, and the window geometry.
        let (buffer, geometry, damage, dst, buffer_scale, delta) = with_states(surface, |states| {
            let mut attrs = states.cached_state.get::<SurfaceAttributes>();
            let attrs = attrs.current();
            let buffer = attrs.buffer.take();
            let delta = attrs.buffer_delta.take();
            let damage =
                if matches!(buffer, Some(BufferAssignment::NewBuffer(_))) { std::mem::take(&mut attrs.damage) } else { Vec::new() };
            let dst = states.cached_state.get::<ViewportCachedState>().current().dst;
            let geometry = states.cached_state.get::<SurfaceCachedState>().current().geometry;
            (buffer, geometry, damage, dst, attrs.buffer_scale, delta)
        });
        let role = get_role(surface);
        if role == Some(smithay::wayland::selection::data_device::DND_ICON_ROLE)
            && let Some(d) = delta
        {
            self.drag.icon_offset.0 += d.x;
            self.drag.icon_offset.1 += d.y;
        }
        let Some(BufferAssignment::NewBuffer(buffer)) = buffer else {
            // Nothing to send; don't hold the app back for long.
            self.idle_frame(surface);
            return;
        };
        let Some(i) = self.window_index(surface) else {
            // A cursor's or drag icon's picture (or a small surface's that
            // may become one) is copied.
            let pictured = [smithay::wayland::seat::CURSOR_IMAGE_ROLE, smithay::wayland::selection::data_device::DND_ICON_ROLE];
            let x_icon = self.x11_icon_surface(surface);
            if (role.is_none() || x_icon || role.is_some_and(|r| pictured.contains(&r)))
                && let Some(mut picture) = cursor::read(&buffer, f64::from(buffer_scale.max(1)))
            {
                // A viewport's destination is the picture's logical size
                // (clients size cursors so: fractional scales, large cursors).
                if let Some(d) = dst.filter(|d| d.w > 0) {
                    picture.scale = f64::from(picture.width) / f64::from(d.w);
                }
                self.cursor_pictures.retain(|(id, _)| *id != surface.id());
                if self.cursor_pictures.len() >= CURSOR_PICTURES {
                    self.cursor_pictures.pop_front();
                }
                self.cursor_pictures.push_back((surface.id(), picture));
                if self.cursor_surface.as_ref() == Some(surface) {
                    self.send_cursor_picture(&surface.clone());
                }
                self.drag_icon_pictured(surface);
            }
            // Subsurfaces and the like aren't shown yet: hand the buffer straight back.
            buffer.release();
            self.idle_frame(surface);
            return;
        };
        // The client's app, connected to the host with its first window.
        let client = self.windows[i].client.clone();
        let app_id = self.window_app_id(i);
        let shared = if self.ensure_app(&client, &app_id) { self.share(&client, &buffer) } else { None };
        let Some((id, place, (w, h), format)) = shared else {
            buffer.release();
            self.idle_frame(surface);
            return;
        };
        // Buffer pixels per logical pixel: from the viewport (fractional scaling), else the buffer scale.
        let ratio = dst.map_or(f64::from(buffer_scale), |d| w as f64 / f64::from(d.w.max(1)));
        let geometry = geometry.map(|g| (g.loc.x, g.loc.y, g.size.w, g.size.h));
        let crop = Crop::new(geometry, ratio, w, h);
        let shown = Shown { id, place, crop, format };
        let rects: Vec<Rect> = damage
            .iter()
            .filter_map(|d| {
                let r = match d {
                    Damage::Surface(r) => {
                        (f64::from(r.loc.x) * ratio, f64::from(r.loc.y) * ratio, f64::from(r.size.w) * ratio, f64::from(r.size.h) * ratio)
                    }
                    Damage::Buffer(r) => (f64::from(r.loc.x), f64::from(r.loc.y), f64::from(r.size.w), f64::from(r.size.h)),
                };
                capture::damage_in_picture(r, crop)
            })
            .collect();
        let w = &mut self.windows[i];
        w.origin = geometry.map_or((0, 0), |g| (g.0, g.1));
        w.ratio = ratio;
        let old = w.shown.replace(shown).map(|s| s.id).filter(|old| *old != id);
        // Its frame callbacks fire on the host's FrameDone.
        self.send_window(i, rects);
        if self.windows[i].ap.is_none() {
            // Not shown (a popup whose parent isn't): don't hold the app back.
            self.idle_frame(surface);
        }
        if let Some(old) = old {
            self.superseded(&client, old);
        }
    }
}

impl Bridge {
    /// Fires a surface's frame callbacks soon, for commits that send nothing.
    fn idle_frame(&mut self, surface: &WlSurface) {
        if self.idle_frames.is_empty() {
            let timer = self.handle.insert_source(Timer::from_duration(IDLE_FRAME), |_, _, bridge| {
                for surface in std::mem::take(&mut bridge.idle_frames) {
                    if surface.is_alive() {
                        bridge.send_frames(&surface);
                    }
                }
                TimeoutAction::Drop
            });
            if let Err(e) = timer {
                warn!("frame timer: {e}");
            }
        }
        if !self.idle_frames.contains(surface) {
            self.idle_frames.push(surface.clone());
        }
    }
}

impl BufferHandler for Bridge {
    fn buffer_destroyed(&mut self, buffer: &WlBuffer) {
        let Some(owner) = buffer.client().map(|c| c.id()) else { return };
        // X11 apps share Xwayland's connection: the app is whichever shared it.
        let Some(client) = self.apps.iter().find(|(k, a)| k.0 == owner && a.buffer_ids.contains_key(&buffer.id())).map(|(k, _)| k.clone())
        else {
            return;
        };
        let app = self.apps.get_mut(&client).expect("found");
        let Some(id) = app.buffer_ids.remove(&buffer.id()) else { return };
        app.shared.remove(&id);
        // The host forgets it after the commits already sent; its handle keeps the memory alive till then.
        if let Err(e) = app.conn.remove_buffer(id) {
            self.app_failed(&client, e);
        }
    }
}

impl DmabufHandler for Bridge {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.gpu.state
    }

    /// Nothing to import here: the host imports it on its first commit. A
    /// dmabuf it wouldn't read is refused now, so the client knows.
    fn dmabuf_imported(&mut self, _: &DmabufGlobal, dmabuf: Dmabuf, notifier: ImportNotifier) {
        if self.gpu.describe(&dmabuf).is_some() {
            let _ = notifier.successful::<Bridge>();
        } else {
            warn!(format = ?dmabuf.format(), planes = dmabuf.num_planes(), "a dmabuf the host can't read");
            notifier.failed();
        }
    }
}

impl ShmHandler for Bridge {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

impl XdgShellHandler for Bridge {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|s| {
            s.size = Some(INITIAL_SIZE.into());
            s.states.set(xdg_toplevel::State::Activated);
            // Tiled on every edge: the viewer decides the size, so apps fill it
            // exactly (foot would otherwise snap to whole character cells).
            for edge in [
                xdg_toplevel::State::TiledLeft,
                xdg_toplevel::State::TiledRight,
                xdg_toplevel::State::TiledTop,
                xdg_toplevel::State::TiledBottom,
            ] {
                s.states.set(edge);
            }
        });
        let Some(client) = toplevel.wl_surface().client().map(|c| (c.id(), 0)) else { return };
        self.windows.push(Window::new(Shell::Toplevel(toplevel), client, self.scale));
    }

    fn toplevel_destroyed(&mut self, toplevel: ToplevelSurface) {
        if let Some(i) = self.window_index(toplevel.wl_surface()) {
            self.window_gone(i);
        }
    }

    // Window states (draft 34): asked of the host; xdg wants a configure in
    // reply at once, which says nothing has changed until the viewer decides.
    fn fullscreen_request(
        &mut self,
        toplevel: ToplevelSurface,
        _output: Option<smithay::reexports::wayland_server::protocol::wl_output::WlOutput>,
    ) {
        self.state_request(toplevel.wl_surface(), WindowState::Fullscreen, true);
        toplevel.send_configure();
    }

    fn unfullscreen_request(&mut self, toplevel: ToplevelSurface) {
        self.state_request(toplevel.wl_surface(), WindowState::Fullscreen, false);
        toplevel.send_configure();
    }

    fn maximize_request(&mut self, toplevel: ToplevelSurface) {
        self.state_request(toplevel.wl_surface(), WindowState::Maximized, true);
        toplevel.send_configure();
    }

    fn unmaximize_request(&mut self, toplevel: ToplevelSurface) {
        self.state_request(toplevel.wl_surface(), WindowState::Maximized, false);
        toplevel.send_configure();
    }

    fn minimize_request(&mut self, toplevel: ToplevelSurface) {
        self.state_request(toplevel.wl_surface(), WindowState::Minimized, true);
    }

    fn title_changed(&mut self, toplevel: ToplevelSurface) {
        let Some((client, ap)) = self.shown(toplevel.wl_surface()) else { return };
        let Some(app) = self.apps.get_mut(&client) else { return };
        if let Err(e) = app.conn.set_title(ap, &Self::title(&toplevel)) {
            self.app_failed(&client, e);
        }
    }

    fn app_id_changed(&mut self, toplevel: ToplevelSurface) {
        let Some((client, ap)) = self.shown(toplevel.wl_surface()) else { return };
        let Some(app) = self.apps.get_mut(&client) else { return };
        let app_id = Self::app_id(&toplevel);
        if let Err(e) = app.conn.set_app_id(ap, &app_id) {
            self.app_failed(&client, e);
            return;
        }
        self.send_icon(&client, ap, &app_id, toplevel.wl_surface());
    }

    /// Placed by its rules alone until a viewer says where it put it (the
    /// viewer knows the screen; PopupConfigured).
    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        surface.with_pending_state(|s| s.geometry = positioner.get_geometry());
        let Some(client) = surface.wl_surface().client().map(|c| (c.id(), 0)) else { return };
        // Drawn at its parent's scale (draft 35).
        let scale = surface.get_parent_surface().and_then(|p| self.window_index(&p)).map_or(self.scale, |i| self.windows[i].scale);
        if scale != self.scale {
            tell_scale(surface.wl_surface(), scale);
        }
        self.windows.push(Window::new(Shell::Popup(surface), client, scale));
    }

    fn popup_destroyed(&mut self, surface: PopupSurface) {
        if let Some(i) = self.window_index(surface.wl_surface()) {
            self.window_gone(i);
        }
    }

    /// The app's new rules (its window was resized, or the popup's size
    /// changed): answered at once from the rules alone, as a new popup is,
    /// and passed on so viewers place it again (PopupConfigured follows).
    fn reposition_request(&mut self, surface: PopupSurface, positioner: PositionerState, token: u32) {
        let rules = self::positioner(&positioner);
        surface.with_pending_state(|s| {
            s.geometry = positioner.get_geometry();
            s.positioner = positioner;
        });
        surface.send_repositioned(token);
        let Some((client, ap)) = self.shown(surface.wl_surface()) else { return };
        debug!(window = ap, "popup repositioned by the app");
        let Some(app) = self.apps.get_mut(&client) else { return };
        if let Err(e) = app.conn.set_positioner(ap, rules) {
            self.app_failed(&client, e);
        }
    }

    /// Asked before its first commit, so it's known when the AP window is made.
    fn grab(&mut self, surface: PopupSurface, _seat: wl_seat::WlSeat, _serial: Serial) {
        if let Some(i) = self.window_index(surface.wl_surface()) {
            self.windows[i].grab = true;
        }
    }
}

/// Viewers draw window chrome (decision 5), so decorations are server-side.
impl XdgDecorationHandler for Bridge {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        self.request_mode(toplevel, DecorationMode::ServerSide);
    }

    fn request_mode(&mut self, toplevel: ToplevelSurface, _mode: DecorationMode) {
        toplevel.with_pending_state(|s| s.decoration_mode = Some(DecorationMode::ServerSide));
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        self.request_mode(toplevel, DecorationMode::ServerSide);
    }

    fn decoration_destroyed(&mut self, _toplevel: ToplevelSurface) {}
}

impl SeatHandler for Bridge {
    type KeyboardFocus = Focus;
    type PointerFocus = Focus;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Bridge> {
        &mut self.seat_state
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&Focus>) {
        let surface = focused.and_then(Focus::surface);
        let focused = surface.as_ref();
        let client = focused.and_then(|s| self.display_handle.get_client(s.id()).ok());
        set_data_device_focus(&self.display_handle, seat, client.clone());
        set_primary_focus(&self.display_handle, seat, client);
        // Text input follows each seat's keyboard (not its own focus
        // getter: the keyboard is locked while it calls us); the caret is
        // the bridge's seat's.
        let key = self.seat_key(seat);
        if key == 0
            && let Some(old) = self.text_inputs.focus().cloned()
            && Some(&old) != focused
        {
            self.caret_changed(&old, CaretChange::Gone);
        }
        self.text_inputs.set_focus(key, focused);
    }

    fn cursor_image(&mut self, seat: &Seat<Self>, image: CursorImageStatus) {
        if seat != &self.seat {
            return;
        }
        let Some((client, window)) = self.pointer_window.clone() else { return };
        self.cursor_surface = None;
        let Some(conn) = self.apps.get_mut(&client).map(|a| &mut a.conn) else { return };
        let sent = match image {
            CursorImageStatus::Hidden => conn.set_cursor_shape(window, CursorShape::None),
            CursorImageStatus::Named(icon) => conn.set_cursor_shape(window, cursor::shape(icon)),
            CursorImageStatus::Surface(surface) => {
                self.send_cursor_picture(&surface);
                self.cursor_surface = Some(surface);
                Ok(())
            }
        };
        if let Err(e) = sent {
            self.app_failed(&client, e);
        }
    }
}

impl smithay::input::tablet::TabletSeatHandler for Bridge {
    type ToolFocus = WlSurface;
}

/// Clients' selections go to the host's broker (and X11 apps', through the
/// window manager); the session's, set as the bridge's own, are read from
/// the host when a client pastes, and an X11 app's from it.
impl SelectionHandler for Bridge {
    type SelectionUserData = ();

    fn new_selection(&mut self, target: SelectionTarget, source: Option<SelectionSource>, _seat: Seat<Self>) {
        // Cleared (the client went): the session keeps its copy.
        let Some(source) = source else {
            if self.owners[clipboard::index(target)] == clipboard::Owner::Wayland {
                self.owners[clipboard::index(target)] = clipboard::Owner::Session;
            }
            return;
        };
        let all = source.mime_types();
        let sensitive = clipboard::sensitive(&all);
        let types = clipboard::offerable(all);
        if types.is_empty() {
            return;
        }
        debug!(?target, ?types, sensitive, "a client copied");
        self.owners[clipboard::index(target)] = clipboard::Owner::Wayland;
        // X11 apps paste it from the client (the window manager owns the X selection).
        self.x11_selection(target, Some(types.clone()));
        if let Err(e) = self.main.clipboard_offer(clipboard::selection(target), types, sensitive) {
            self.host_failed(e);
        }
    }

    fn send_selection(&mut self, target: SelectionTarget, mime: String, fd: std::os::fd::OwnedFd, _seat: Seat<Self>, _: &()) {
        // An X11 app's copy: read from it.
        if self.owners[clipboard::index(target)] == clipboard::Owner::X11 {
            return self.read_x11_selection(target, mime, fd);
        }
        self.paste_from_host(target, mime, fd);
    }
}

impl Bridge {
    /// An X11 app copied: offered to the host, and the seat's selection, so
    /// Wayland clients paste it (read from the app).
    pub(crate) fn x11_copied(&mut self, target: SelectionTarget, types: Vec<String>) {
        let sensitive = clipboard::sensitive(&types);
        let types = clipboard::offerable(types);
        if types.is_empty() {
            return;
        }
        debug!(?target, ?types, sensitive, "an X11 app copied");
        self.owners[clipboard::index(target)] = clipboard::Owner::X11;
        let seat = self.seat.clone();
        match target {
            SelectionTarget::Clipboard => set_data_device_selection(&self.display_handle, &seat, types.clone(), ()),
            SelectionTarget::Primary => set_primary_selection(&self.display_handle, &seat, types.clone(), ()),
        }
        if let Err(e) = self.main.clipboard_offer(clipboard::selection(target), types, sensitive) {
            self.host_failed(e);
        }
    }

    /// An X11 app pastes: a Wayland client's copy is read from it, the
    /// session's from the host.
    pub(crate) fn x11_pastes(&mut self, target: SelectionTarget, mime: String, fd: std::os::fd::OwnedFd) {
        if self.owners[clipboard::index(target)] == clipboard::Owner::Wayland {
            let seat = self.seat.clone();
            let asked = match target {
                SelectionTarget::Clipboard => request_data_device_client_selection(&seat, mime, fd).is_ok(),
                SelectionTarget::Primary => request_primary_client_selection(&seat, mime, fd).is_ok(),
            };
            if !asked {
                debug!(?target, "an X11 app's paste found no Wayland client's copy");
            }
            return;
        }
        self.paste_from_host(target, mime, fd);
    }

    /// A client (Wayland or X11) pastes the session's selection: asked of
    /// the host, the answer written to `fd` when it comes.
    pub(crate) fn paste_from_host(&mut self, target: SelectionTarget, mime: String, fd: std::os::fd::OwnedFd) {
        if self.pastes.len() >= clipboard::MAX_PASTES {
            return warn!("too many pastes waiting on the host; this one gets nothing");
        }
        self.last_paste = self.last_paste.wrapping_add(1);
        self.pastes.insert(self.last_paste, fd);
        if let Err(e) = self.main.clipboard_read(self.last_paste, clipboard::selection(target), &mime) {
            self.host_failed(e);
        }
    }
}

impl PrimarySelectionHandler for Bridge {
    fn primary_selection_state(&mut self) -> &mut PrimarySelectionState {
        &mut self.primary_selection_state
    }
}

impl Bridge {
    /// The host wants a type a client offered: read it through a pipe on a
    /// thread, and answer when the client closes it.
    fn read_client_selection(&mut self, request: u32, selection: pw_libap::Selection, mime: String) {
        // An X11 app's copy: read through the window manager.
        if let Some(target) = clipboard::target(selection)
            && self.owners[clipboard::index(target)] == clipboard::Owner::X11
        {
            let mut xwm = self.xwm.take();
            self.read_for_host(None, request, &mime.clone(), |fd| xwm.as_mut().is_some_and(|x| x.send_selection(target, mime, fd).is_ok()));
            // read_for_host only gave it the pipe; the window manager is back
            // before anything else runs.
            self.xwm = xwm;
            return;
        }
        let seat = self.seat.clone();
        self.read_for_host(None, request, &mime, |fd| match selection {
            pw_libap::Selection::Clipboard => request_data_device_client_selection(&seat, mime.clone(), fd).is_ok(),
            pw_libap::Selection::Primary => request_primary_client_selection(&seat, mime.clone(), fd).is_ok(),
            // Drags are read from their app's connection (bridge/drag.rs).
            pw_libap::Selection::Drag => false,
        });
    }

    /// Reads what a client writes into a pipe (`ask` gives it the write
    /// end; false: nothing to read) on a thread, and answers the host's
    /// request on `to`'s connection (None: the bridge's own).
    pub(crate) fn read_for_host(&mut self, to: Option<AppKey>, request: u32, mime: &str, ask: impl FnOnce(std::os::fd::OwnedFd) -> bool) {
        let pipe = std::io::pipe();
        let sent = pipe.as_ref().ok().and_then(|(_, writer)| writer.try_clone().ok()).map(|writer| ask(std::os::fd::OwnedFd::from(writer)));
        let Ok((reader, writer)) = pipe else { return self.answer_read(to, request, None) };
        // Only the client keeps the write end: its closing it ends the read.
        drop(writer);
        if sent != Some(true) {
            debug!(request, %mime, "nothing of that type to read");
            return self.answer_read(to, request, None);
        }
        let done = self.clipboard_reads.clone();
        let reply_to = to.clone();
        let spawned = std::thread::Builder::new().name("copy".into()).spawn(move || {
            let _ = done.send((reply_to, request, clipboard::read_all(reader)));
        });
        if spawned.is_err() {
            self.answer_read(to, request, None);
        }
    }

    fn answer_read(&mut self, to: Option<AppKey>, request: u32, data: Option<Vec<u8>>) {
        match to {
            None => {
                if let Err(e) = self.main.clipboard_data(request, data) {
                    self.host_failed(e);
                }
            }
            Some(client) => {
                if let Some(app) = self.apps.get_mut(&client)
                    && let Err(e) = app.conn.clipboard_data(request, data)
                {
                    debug!(?client, error = %e, "answering a read");
                }
            }
        }
    }
}

impl OutputHandler for Bridge {}

/// A client rang the system bell: its app rings it at the host for the
/// window (draft 36). A bell for no surface can't be told apart by client,
/// so the bridge's own connection rings it for no window.
/// An X11 window's `_NET_WM_ICON` as the protocol's pictures (premultiplied
/// BGRA, at most 256 a side; up to four by the sizes viewers show); None if
/// it has none.
fn x11_icon(window: &X11Surface) -> Option<Vec<IconImage>> {
    // Bound: a few sizes' worth (four 256-pixel pictures and some).
    const MAX_PIXELS: usize = 1 << 19;
    let side = pw_proto::records::MAX_ICON_SIDE;
    let premultiply = |c: u32, a: u32| ((c * a + 127) / 255) as u8;
    let pictures: Vec<IconImage> = window
        .icon(MAX_PIXELS)
        .ok()?
        .into_iter()
        .filter(|i| i.width <= side && i.height <= side)
        .map(|i| {
            let pixels: Vec<u8> = i
                .argb
                .iter()
                .flat_map(|&p| {
                    let a = p >> 24;
                    [premultiply(p & 0xff, a), premultiply((p >> 8) & 0xff, a), premultiply((p >> 16) & 0xff, a), a as u8]
                })
                .collect();
            IconImage { width: i.width, height: i.height, pixels: pixels.into() }
        })
        .collect();
    (!pictures.is_empty()).then(|| crate::icons::pick(pictures))
}

/// A window's own icon (xdg-toplevel-icon-v1), sent once committed.
impl smithay::wayland::xdg_toplevel_icon::XdgToplevelIconHandler for Bridge {
    fn set_icon(&mut self, _: smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::XdgToplevel, surface: WlSurface) {
        if let Some(i) = self.window_index(&surface) {
            self.windows[i].icon_set = true;
        }
    }
}

impl smithay::wayland::xdg_system_bell::XdgSystemBellHandler for Bridge {
    fn ring(&mut self, surface: Option<WlSurface>) {
        let shown = surface.as_ref().and_then(|s| self.shown(s));
        debug!(window = shown.as_ref().map(|(_, ap)| *ap), "a client rang the bell");
        match shown {
            Some((client, window)) => {
                if let Some(app) = self.apps.get_mut(&client)
                    && let Err(e) = app.conn.ring_bell(window)
                {
                    self.app_failed(&client, e);
                }
            }
            None => {
                if let Err(e) = self.main.ring_bell(0) {
                    warn!(error = %e, "ringing the bell");
                }
            }
        }
    }
}

/// Tells a client the scale to draw a surface at (draft 35): exactly,
/// through wp_fractional_scale, for clients that use it, and rounded up
/// through wl_surface.preferred_buffer_scale for those that draw at whole
/// scales. Smithay sends each only when it changes.
fn tell_scale(surface: &WlSurface, scale: f64) {
    with_states(surface, |states| {
        with_fractional_scale(states, |fs| fs.set_preferred_scale(scale));
        send_surface_state(surface, states, scale.ceil() as i32, Transform::Normal);
    });
}

impl FractionalScaleHandler for Bridge {
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        let scale = self.window_index(&surface).map_or(self.scale, |i| self.windows[i].scale);
        with_states(&surface, |states| with_fractional_scale(states, |fs| fs.set_preferred_scale(scale)));
    }
}

// Every protocol's dispatch, Smithay's and the bridge's own (TextInput).
delegate_dispatch2!(Bridge);

/// Clients' unspent activation tokens kept at once.
const ACTIVATION_TOKENS: usize = 64;

impl smithay::wayland::xdg_activation::XdgActivationHandler for Bridge {
    fn activation_state(&mut self) -> &mut smithay::wayland::xdg_activation::XdgActivationState {
        &mut self.activation_state
    }

    /// Tokens clients made and haven't spent are kept a minute, at most
    /// ACTIVATION_TOKENS of them (past it a new one is refused: its use
    /// asks for nothing).
    fn token_created(
        &mut self,
        _: smithay::wayland::xdg_activation::XdgActivationToken,
        _: smithay::wayland::xdg_activation::XdgActivationTokenData,
    ) -> bool {
        self.activation_state.retain_tokens(|_, data| data.timestamp.elapsed() < std::time::Duration::from_secs(60));
        self.activation_state.tokens().count() < ACTIVATION_TOKENS
    }

    /// Asks the host for attention to the window, never focus: the host
    /// focuses only for a token from the user's recent input on the driving
    /// viewer, which a Wayland client's token isn't (yet). A terminal's
    /// urgent bell lands here, and the viewer marks the window urgent.
    fn request_activation(
        &mut self,
        token: smithay::wayland::xdg_activation::XdgActivationToken,
        _: smithay::wayland::xdg_activation::XdgActivationTokenData,
        surface: WlSurface,
    ) {
        self.activation_state.remove_token(&token);
        let Some((client, window)) =
            self.window_index(&surface).and_then(|i| self.windows[i].ap.map(|ap| (self.windows[i].client.clone(), ap)))
        else {
            return;
        };
        if let Some(app) = self.apps.get_mut(&client)
            && let Err(e) = app.conn.request_attention(window)
        {
            self.app_failed(&client, e);
        }
    }

    /// A token the bridge didn't make: one the host minted for a launch
    /// (hostrun's `XDG_ACTIVATION_TOKEN`, draft 31), which only the host
    /// can judge. Spent there for the window (held until it shows); a
    /// token the host doesn't know focuses nothing.
    fn request_unknown_activation(&mut self, token: smithay::wayland::xdg_activation::XdgActivationToken, surface: WlSurface) {
        let Some(index) = self.window_index(&surface) else { return };
        let client = self.windows[index].client.clone();
        let Some(window) = self.windows[index].ap else {
            self.windows[index].token = Some(token.as_str().to_owned());
            return;
        };
        if let Some(app) = self.apps.get_mut(&client)
            && let Err(e) = app.conn.activate(window, token.as_str())
        {
            self.app_failed(&client, e);
        }
    }
}

/// A client locking or confining the pointer (a game, a VM client): the host
/// is told, the viewer locks it on its desktop, and when it has, the host
/// says so and the constraint goes active here.
impl smithay::wayland::pointer_constraints::PointerConstraintsHandler for Bridge {
    fn new_constraint(&mut self, surface: &WlSurface, pointer: &smithay::input::pointer::PointerHandle<Self>) {
        use smithay::wayland::pointer_constraints::{PointerConstraint, with_pointer_constraint};
        let kind = with_pointer_constraint(surface, pointer, |c| {
            c.map(|c| match &*c {
                PointerConstraint::Locked(_) => ConstraintKind::Lock,
                PointerConstraint::Confined(_) => ConstraintKind::Confine,
            })
        });
        let Some(kind) = kind else { return };
        info!(?kind, "a client constrains the pointer");
        self.constrained.retain(|(s, _)| s != surface);
        self.constrained.push((surface.clone(), kind));
        self.pointer_constrained(surface, kind);
    }

    fn cursor_position_hint(
        &mut self,
        _: &WlSurface,
        _: &smithay::input::pointer::PointerHandle<Self>,
        _: smithay::utils::Point<f64, smithay::utils::Logical>,
    ) {
    }
}

/// A client (a full-screen viewer, a VM's window) asking for every key: the
/// bridge has no shortcuts of its own, so it always has them.
impl smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitHandler for Bridge {
    fn keyboard_shortcuts_inhibit_state(&mut self) -> &mut smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitState {
        &mut self.keyboard_shortcuts_inhibit_state
    }

    fn new_inhibitor(&mut self, inhibitor: smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitor) {
        info!("a client asked for the keyboard's shortcuts: it has them (the bridge has none of its own)");
        inhibitor.activate();
        // The host is told, so the viewer grabs the keyboard for that window
        // on its desktop (a VM client's, a remote desktop's); a window that
        // hasn't shown yet tells it when it does.
        let surface = inhibitor.wl_surface().clone();
        if !self.inhibited.contains(&surface) {
            self.inhibited.push(surface.clone());
        }
        self.shortcuts_inhibited(&surface, true);
    }

    fn inhibitor_destroyed(&mut self, inhibitor: smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitor) {
        self.inhibited.retain(|s| s != inhibitor.wl_surface());
        self.shortcuts_inhibited(inhibitor.wl_surface(), false);
    }
}

impl Bridge {
    /// A window's app constrains the pointer (or no longer does): the host is told.
    fn pointer_constrained(&mut self, surface: &WlSurface, kind: ConstraintKind) {
        let Some((client, window)) =
            self.window_index(surface).and_then(|i| self.windows[i].ap.map(|ap| (self.windows[i].client.clone(), ap)))
        else {
            return;
        };
        if let Some(app) = self.apps.get_mut(&client)
            && let Err(e) = app.conn.constrain_pointer(window, kind, None)
        {
            self.app_failed(&client, e);
        }
    }

    /// A constraint its client dropped: the host is told there's none.
    fn constraints_dropped(&mut self, surface: &WlSurface) {
        let Some(i) = self.constrained.iter().position(|(s, _)| s == surface) else { return };
        let pointer = self.seat.get_pointer().expect("the seat has a pointer");
        let held = smithay::wayland::pointer_constraints::with_pointer_constraint(surface, &pointer, |c| c.is_some());
        if !held {
            self.constrained.remove(i);
            self.pointer_constrained(surface, ConstraintKind::None);
        }
    }

    /// A window's app wants the keyboard's shortcuts (or no longer does).
    /// A toplevel's app (Wayland or X11) asks to enter (`on`) or leave a
    /// state: kept, and asked of the host if the window shows (else when it
    /// does). The viewer's answer comes with Configure.
    pub(crate) fn state_request(&mut self, surface: &WlSurface, state: WindowState, on: bool) {
        let Some(index) = self.window_index(surface) else { return };
        let w = &mut self.windows[index];
        match state {
            WindowState::Fullscreen => w.wanted.fullscreen = on,
            WindowState::Maximized => w.wanted.maximized = on,
            WindowState::Minimized | WindowState::None => {}
        }
        debug!(?state, on, "window state asked for");
        let Some((client, ap)) = self.shown(surface) else { return };
        let Some(app) = self.apps.get_mut(&client) else { return };
        if let Err(e) = app.conn.request_window_state(ap, state, on) {
            self.app_failed(&client, e);
        }
    }

    fn shortcuts_inhibited(&mut self, surface: &WlSurface, inhibit: bool) {
        let Some((client, window)) =
            self.window_index(surface).and_then(|i| self.windows[i].ap.map(|ap| (self.windows[i].client.clone(), ap)))
        else {
            return;
        };
        if let Some(app) = self.apps.get_mut(&client)
            && let Err(e) = app.conn.inhibit_shortcuts(window, inhibit)
        {
            self.app_failed(&client, e);
        }
    }
}

/// text-input v3's objects' user data (the bridge's own protocol handling,
/// dispatched by Smithay's `Dispatch2`).
/// A key's value if it's one printable character (the character it types).
fn one_char(key: &str) -> Option<char> {
    let mut chars = key.chars();
    chars.next().filter(|c| !c.is_control() && chars.next().is_none())
}

/// The bridge's seats: its own and others' (draft 29).
const SEATS: usize = 1 + pw_libap::MAX_SEATS;

/// Control and Alt's keys, by evdev code: left and right of each.
const CONTROL_ALT: [u32; 4] = [29, 97, 56, 100];

/// The most characters a commit deletes by keys (`Bridge::delete_by_keys`).
const DELETE_KEYS: u32 = 256;

/// Keys held back at once (`Bridge::held_back`): more than fingers.
const HELD_BACK: usize = 16;

pub(crate) struct TextInput;

impl GlobalDispatch2<ZwpTextInputManagerV3, Bridge> for TextInput {
    fn bind(&self, _: &mut Bridge, _: &DisplayHandle, _: &Client, resource: New<ZwpTextInputManagerV3>, init: &mut DataInit<'_, Bridge>) {
        init.init(resource, TextInput);
    }
}

impl Dispatch2<ZwpTextInputManagerV3, Bridge> for TextInput {
    fn request(
        &self,
        bridge: &mut Bridge,
        _: &Client,
        _: &ZwpTextInputManagerV3,
        request: zwp_text_input_manager_v3::Request,
        _: &DisplayHandle,
        init: &mut DataInit<'_, Bridge>,
    ) {
        if let zwp_text_input_manager_v3::Request::GetTextInput { id, seat } = request {
            let object = init.init(id, TextInput);
            let key = Seat::<Bridge>::from_resource(&seat).map_or(0, |seat| bridge.seat_key(&seat));
            bridge.text_inputs.add(object, key);
        }
    }
}

impl Dispatch2<ZwpTextInputV3, Bridge> for TextInput {
    fn request(
        &self,
        bridge: &mut Bridge,
        _: &Client,
        object: &ZwpTextInputV3,
        request: zwp_text_input_v3::Request,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Bridge>,
    ) {
        if let Some((surface, change)) = bridge.text_inputs.request(object, request) {
            bridge.caret_changed(&surface, change);
        }
    }

    fn destroyed(&self, bridge: &mut Bridge, _: smithay::reexports::wayland_server::backend::ClientId, object: &ZwpTextInputV3) {
        bridge.text_inputs.remove(object);
    }
}
