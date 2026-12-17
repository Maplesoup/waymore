//! A winit backend on libap (Stage 3, toolkit backends): winit apps' windows
//! go straight to the waymore host, with no Wayland or X11.
//!
//! It implements winit-core's traits (`ActiveEventLoop`, `Window`), so an app
//! written against winit 0.31's `ApplicationHandler` runs unchanged except for
//! where its event loop comes from:
//!
//! ```no_run
//! # struct App;
//! # impl winit_core::application::ApplicationHandler for App {
//! #     fn can_create_surfaces(&mut self, _: &dyn winit_core::event_loop::ActiveEventLoop) {}
//! #     fn window_event(&mut self, _: &dyn winit_core::event_loop::ActiveEventLoop, _: winit_core::window::WindowId, _: winit_core::event::WindowEvent) {}
//! # }
//! let event_loop = pw_winit::EventLoop::new("org.example.App").unwrap();
//! event_loop.run_app(App).unwrap();
//! ```
//!
//! Pictures: raw window handles don't describe a waymore window, so
//! softbuffer and wgpu can't draw to one yet. Apps draw into a BGRX buffer and
//! hand it to [`Window::present`] (reach it with `window.cast_ref::<pw_winit::Window>()`).
//!
//! What's mapped: windows and their titles; logical sizes and the scale
//! (sizes given to the app are physical, as winit's are); pointer motion,
//! leaving, buttons, the wheel (in pixels); keys by W3C code (winit's
//! `KeyCode` *is* the W3C code), with the logical key, text and modifiers;
//! the input method's commits; a viewer's close; the host going away ends
//! the loop. The first window takes focus with the launch's activation token.
//! winit's data transfer is the session's (see `transfer`): the clipboard,
//! drops onto the app's windows and its own drags, by MIME type ([`Mime`];
//! winit's type hints map to the usual MIME types).
//! The primary selection too, through winit's `PrimarySelectionExt`.
//! Not yet: popups and child windows, cursors, pointer grabs, drag icons,
//! monitors (there are none: viewers have the screens),
//! the theme, accessibility (AccessKit through libap), GPU surfaces.

use std::{
    collections::HashMap,
    fmt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::Instant,
};

mod transfer;

pub use transfer::Mime;

pub mod a11y;

use dpi::{PhysicalInsets, PhysicalPosition, PhysicalSize, Position, Size};
use pw_libap::{Connection, Event as ApEvent, InputEvent, Rect, Selection};
use raw_window_handle as rwh;
use smol_str::SmolStr;
use winit_core::{
    application::ApplicationHandler,
    cursor::{Cursor, CustomCursor, CustomCursorSource},
    data_transfer::{DataTransfer, DataTransferId, DataTransferSend, TransferType},
    error::{CreateWindowError, CustomCursorError, EventLoopError, NotSupportedError, OsError, RequestError, TransferError},
    event::{
        ButtonSource, ElementState, Ime, KeyEvent, Modifiers, MouseButton, MouseScrollDelta, PointerKind, PointerSource, ScrollSource,
        StartCause, SurfaceSizeWriter, TouchPhase, WindowEvent,
    },
    event_loop::{
        ActiveEventLoop, AsyncRequestSerial, ControlFlow, DeviceEvents, DndAction, DragIcon, EventLoopProxy, EventLoopProxyProvider,
        OwnedDisplayHandle, primary_selection::PrimarySelectionExt,
    },
    icon::Icon,
    keyboard::{Key, KeyCode, KeyLocation, ModifiersKeys, ModifiersState, NamedKey, NativeKey, NativeKeyCode, PhysicalKey},
    monitor::{Fullscreen, MonitorHandle},
    window::{
        CursorGrabMode, ImeCapabilities, ImeRequest, ImeRequestError, ResizeDirection, Theme, UserAttentionType, Window as CoreWindow,
        WindowAttributes, WindowButtons, WindowId, WindowLevel, WindowType,
    },
};

/// A window's size when the app doesn't ask for one (logical pixels).
const DEFAULT_SIZE: (u32, u32) = (800, 600);

/// What wakes the loop.
enum Item {
    Host(ApEvent),
    /// An [`EventLoopProxy`]'s wake-up.
    Proxy,
    /// A window asked to be redrawn.
    Redraw,
}

/// What windows and the loop share.
struct Shared {
    conn: Mutex<Connection>,
    wake: mpsc::Sender<Item>,
    /// The last input serial delivered: presents say they reflect it.
    input_serial: AtomicU64,
    /// The clipboard and drags (locked before `conn`).
    transfers: Mutex<transfer::Transfers>,
    /// The session's colour scheme (its theme record), None for no preference.
    theme: Mutex<Option<Theme>>,
    /// Windows' AccessKit adapters. Bound: one per window.
    a11y: Mutex<std::collections::BTreeMap<u32, Arc<a11y::A11yWindow>>>,
}

impl fmt::Debug for Shared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Shared").finish_non_exhaustive()
    }
}

/// The event loop: connects to the host on this machine.
pub struct EventLoop {
    shared: Arc<Shared>,
    events: mpsc::Receiver<Item>,
}

impl EventLoop {
    /// Connects to the host's socket (`POST_WAYLAND_SOCKET`, else the
    /// default) as `app_id` (reverse-DNS).
    pub fn new(app_id: &str) -> Result<EventLoop, EventLoopError> {
        let os = |e: &dyn fmt::Display| EventLoopError::Os(OsError::new(line!(), file!(), e.to_string()));
        let path = pw_libap::default_socket_path().ok_or_else(|| os(&"no host socket (XDG_RUNTIME_DIR unset)"))?;
        let (wake, events) = mpsc::channel();
        let to_loop = wake.clone();
        let conn = Connection::connect_with(&path, app_id, move |e| {
            let _ = to_loop.send(Item::Host(e));
        })
        .map_err(|e| os(&e))?;
        Ok(EventLoop {
            shared: Arc::new(Shared {
                conn: Mutex::new(conn),
                wake,
                input_serial: AtomicU64::new(0),
                transfers: Mutex::default(),
                theme: Mutex::default(),
                a11y: Mutex::default(),
            }),
            events,
        })
    }

    /// Runs `app` until it calls `exit` or the host goes away.
    pub fn run_app<A: ApplicationHandler>(self, mut app: A) -> Result<(), EventLoopError> {
        let active = Active { shared: self.shared.clone(), state: Arc::default() };
        app.new_events(&active, StartCause::Init);
        // What the host sent with its Welcome (the theme record) is known
        // before the app makes its windows, if it has come.
        let early: Vec<Item> = self.events.try_iter().collect();
        for item in early {
            match item {
                Item::Host(e) => self.dispatch(&mut app, &active, e),
                Item::Proxy => app.proxy_wake_up(&active),
                Item::Redraw => {}
            }
        }
        app.can_create_surfaces(&active);
        self.redraw(&mut app, &active);
        app.about_to_wait(&active);
        while !active.exiting() {
            let start = Instant::now();
            let flow = active.control_flow();
            let (first, cause) = match flow {
                ControlFlow::Poll => (self.events.try_recv().ok(), StartCause::Poll),
                ControlFlow::Wait => (self.events.recv().ok(), StartCause::WaitCancelled { start, requested_resume: None }),
                ControlFlow::WaitUntil(until) => match self.events.recv_timeout(until.saturating_duration_since(start)) {
                    Ok(item) => (Some(item), StartCause::WaitCancelled { start, requested_resume: Some(until) }),
                    Err(mpsc::RecvTimeoutError::Timeout) => (None, StartCause::ResumeTimeReached { start, requested_resume: until }),
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                },
            };
            if first.is_none() && flow == ControlFlow::Wait {
                break; // every sender gone: nothing more can come
            }
            app.new_events(&active, cause);
            let mut next = first;
            while let Some(item) = next {
                match item {
                    Item::Host(e) => self.dispatch(&mut app, &active, e),
                    Item::Proxy => app.proxy_wake_up(&active),
                    Item::Redraw => {}
                }
                if active.exiting() {
                    break;
                }
                next = self.events.try_recv().ok();
            }
            self.redraw(&mut app, &active);
            app.about_to_wait(&active);
        }
        // The windows the app still holds close with the connection.
        app.destroy_surfaces(&active);
        Ok(())
    }

    /// RedrawRequested for each window that asked since the last time.
    fn redraw<A: ApplicationHandler>(&self, app: &mut A, active: &Active) {
        let asked: Vec<WindowId> = {
            let state = active.state.lock().unwrap();
            state.windows.iter().filter(|(_, w)| w.redraw.swap(false, Ordering::AcqRel)).map(|(_, w)| w.id).collect()
        };
        for id in asked {
            app.window_event(active, id, WindowEvent::RedrawRequested);
        }
    }

    fn dispatch<A: ApplicationHandler>(&self, app: &mut A, active: &Active, event: ApEvent) {
        let find = |window: u32| active.state.lock().unwrap().windows.get(&window).cloned();
        match event {
            ApEvent::Configure { window, width, height, scale, states, .. } => {
                let Some(w) = find(window) else { return };
                *w.states.lock().unwrap() = states;
                let scale = if scale > 0.0 { scale } else { 1.0 };
                let old_scale = f64::from_bits(w.scale.swap(scale.to_bits(), Ordering::AcqRel));
                if width == 0 || height == 0 {
                    return; // the app's choice: keep its size
                }
                let size = PhysicalSize::new((f64::from(width) * scale).round() as u32, (f64::from(height) * scale).round() as u32);
                if old_scale != scale {
                    let writer = Arc::new(Mutex::new(size));
                    let surface_size_writer = SurfaceSizeWriter::new(Arc::downgrade(&writer));
                    app.window_event(active, w.id, WindowEvent::ScaleFactorChanged { scale_factor: scale, surface_size_writer });
                }
                *w.size.lock().unwrap() = size;
                app.window_event(active, w.id, WindowEvent::SurfaceResized(size));
                w.redraw.store(true, Ordering::Release);
            }
            ApEvent::CloseRequested { window, .. } => {
                if let Some(w) = find(window) {
                    app.window_event(active, w.id, WindowEvent::CloseRequested);
                }
            }
            ApEvent::Input { window, serial, event, .. } => {
                let Some(w) = find(window) else { return };
                self.shared.input_serial.fetch_max(serial, Ordering::AcqRel);
                w.input(event, |e| app.window_event(active, w.id, e));
            }
            ApEvent::Disconnected => active.exit(),
            ApEvent::Theme(theme) => {
                let new = match theme.color_scheme() {
                    pw_libap::ColorScheme::Dark => Some(Theme::Dark),
                    pw_libap::ColorScheme::Light => Some(Theme::Light),
                    pw_libap::ColorScheme::NoPreference => None,
                };
                let old = std::mem::replace(&mut *self.shared.theme.lock().unwrap(), new);
                let Some(new) = new.filter(|n| Some(*n) != old) else { return };
                let windows: Vec<Arc<WindowState>> = active.state.lock().unwrap().windows.values().cloned().collect();
                for w in windows.iter().filter(|w| w.theme.lock().unwrap().is_none()) {
                    app.window_event(active, w.id, WindowEvent::ThemeChanged(new));
                }
            }
            ApEvent::A11yAction { window, action, .. } => {
                let a11y = self.shared.a11y.lock().unwrap().get(&window).cloned();
                if let Some(a11y) = a11y {
                    a11y.act(&action);
                }
            }
            ApEvent::A11yResync { window, .. } => {
                let a11y = self.shared.a11y.lock().unwrap().get(&window).cloned();
                if let Some(a11y) = a11y {
                    a11y.resync(&self.shared, window);
                }
            }
            ApEvent::A11yGeometryRequest { window, nodes, .. } => {
                let a11y = self.shared.a11y.lock().unwrap().get(&window).cloned();
                if let Some(a11y) = a11y {
                    a11y.want_geometry(&self.shared, window, &nodes);
                }
            }
            ApEvent::ClipboardOffered { selection, types, .. } => self.shared.transfers.lock().unwrap().offered(selection, types),
            ApEvent::ClipboardRequest { request, selection, mime, .. } => {
                let transfers = self.shared.transfers.lock().unwrap();
                transfers.answer(&mut self.shared.conn.lock().unwrap(), request, selection, &mime);
            }
            ApEvent::ClipboardContents { request, data, .. } => {
                let got = {
                    let mut transfers = self.shared.transfers.lock().unwrap();
                    transfers.contents(&mut self.shared.conn.lock().unwrap(), request, data)
                };
                if let Some((window, event)) = got {
                    app.window_event(active, window, event);
                }
            }
            ApEvent::DragEntered { window, x, y, types, actions, .. } => {
                let Some(w) = find(window) else { return };
                let (id, proposed_action) = self.shared.transfers.lock().unwrap().entered(window, w.id, types, actions);
                let position = w.physical(x, y);
                app.window_event(active, w.id, WindowEvent::DragEntered { id, position: Some(position) });
                app.window_event(active, w.id, WindowEvent::DragPosition { id, position, proposed_action });
            }
            ApEvent::DragMotion { window, x, y, .. } => {
                let Some(w) = find(window) else { return };
                let moved = {
                    let mut transfers = self.shared.transfers.lock().unwrap();
                    transfers.moved(&mut self.shared.conn.lock().unwrap(), window)
                };
                if let Some((id, proposed_action)) = moved {
                    app.window_event(active, w.id, WindowEvent::DragPosition { id, position: w.physical(x, y), proposed_action });
                }
            }
            ApEvent::DragLeft { window, .. } => {
                let Some(w) = find(window) else { return };
                if let Some(id) = self.shared.transfers.lock().unwrap().left(window) {
                    app.window_event(active, w.id, WindowEvent::DragLeft { id });
                }
            }
            ApEvent::Dropped { window, action, .. } => {
                let Some(w) = find(window) else { return };
                let event = {
                    let mut transfers = self.shared.transfers.lock().unwrap();
                    transfers.dropped(&mut self.shared.conn.lock().unwrap(), window, action)
                };
                if let Some(event) = event {
                    app.window_event(active, w.id, event);
                }
                // Fetches made while handling it finish it when they're in;
                // with none, it's finished now.
                let mut transfers = self.shared.transfers.lock().unwrap();
                transfers.finish_if_done(&mut self.shared.conn.lock().unwrap());
            }
            ApEvent::DragEnded { action, .. } => {
                let ended = self.shared.transfers.lock().unwrap().ended(action);
                if let Some((window, event)) = ended {
                    app.window_event(active, window, event);
                }
            }
            _ => {}
        }
    }
}

/// The loop's state, shared with windows (which are Send + Sync).
#[derive(Default)]
struct LoopState {
    /// Bound: one per window the app holds open; libap numbers them.
    windows: HashMap<u32, Arc<WindowState>>,
    control_flow: ControlFlow,
    exiting: bool,
    activated: bool,
}

struct Active {
    shared: Arc<Shared>,
    state: Arc<Mutex<LoopState>>,
}

impl fmt::Debug for Active {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("pw_winit::ActiveEventLoop").finish_non_exhaustive()
    }
}

#[derive(Debug)]
struct Proxy(mpsc::Sender<Item>);

impl EventLoopProxyProvider for Proxy {
    fn wake_up(&self) {
        let _ = self.0.send(Item::Proxy);
    }
}

/// No display handle: raw window handles can't describe the host.
#[derive(Debug)]
struct NoDisplay;

impl rwh::HasDisplayHandle for NoDisplay {
    fn display_handle(&self) -> Result<rwh::DisplayHandle<'_>, rwh::HandleError> {
        Err(rwh::HandleError::NotSupported)
    }
}

impl rwh::HasWindowHandle for NoDisplay {
    fn window_handle(&self) -> Result<rwh::WindowHandle<'_>, rwh::HandleError> {
        Err(rwh::HandleError::NotSupported)
    }
}

impl ActiveEventLoop for Active {
    fn create_proxy(&self) -> EventLoopProxy {
        EventLoopProxy::new(Arc::new(Proxy(self.shared.wake.clone())))
    }

    fn create_window(&self, attributes: WindowAttributes) -> Result<Box<dyn CoreWindow>, CreateWindowError> {
        let os = |e: &dyn fmt::Display| CreateWindowError::Os(OsError::new(line!(), file!(), e.to_string()));
        let (width, height) = match attributes.surface_size {
            Some(size) => {
                let s = size.to_logical::<f64>(1.0);
                (s.width.round().max(1.0) as u32, s.height.round().max(1.0) as u32)
            }
            None => DEFAULT_SIZE,
        };
        let ap = self.shared.conn.lock().unwrap().create_window(&attributes.title, width, height).map_err(|e| os(&e))?;
        if attributes.window_icon.is_some() {
            send_icon(&mut self.shared.conn.lock().unwrap(), ap, attributes.window_icon.as_ref());
        }
        let state = Arc::new(WindowState {
            id: WindowId::from_raw(ap as usize),
            ap,
            title: Mutex::new(attributes.title.clone()),
            size: Mutex::new(PhysicalSize::new(width, height)),
            scale: AtomicU64::new(1.0f64.to_bits()),
            redraw: AtomicBool::new(true),
            pointer: Mutex::new(None),
            modifiers: Mutex::new(ModifiersState::empty()),
            theme: Mutex::default(),
            cursor: Mutex::new((Cursor::default(), true)),
            text_field: Mutex::default(),
            states: Mutex::default(),
            focused: AtomicBool::new(false),
        });
        let first = {
            let mut s = self.state.lock().unwrap();
            s.windows.insert(ap, state.clone());
            !std::mem::replace(&mut s.activated, true)
        };
        if first {
            // The first window a launched app opens takes focus with its token.
            let _ = self.shared.conn.lock().unwrap().activate_with_startup_token(ap);
        }
        let _ = self.shared.wake.send(Item::Redraw);
        Ok(Box::new(Window { shared: self.shared.clone(), state, loop_state: Arc::downgrade(&self.state) }))
    }

    fn create_custom_cursor(&self, source: CustomCursorSource) -> Result<CustomCursor, CustomCursorError> {
        if let CustomCursorSource::Image(image) = source {
            let picture = CursorPicture {
                width: u32::from(image.width()),
                height: u32::from(image.height()),
                hotspot: (u32::from(image.hotspot_x()), u32::from(image.hotspot_y())),
                pixels: premultiplied_bgra(image.buffer()),
            };
            return Ok(CustomCursor(Arc::new(picture)));
        }
        Err(CustomCursorError::NotSupported)
    }

    fn available_monitors(&self) -> Box<dyn Iterator<Item = MonitorHandle>> {
        Box::new(std::iter::empty())
    }

    fn primary_monitor(&self) -> Option<MonitorHandle> {
        None
    }

    fn listen_device_events(&self, _: DeviceEvents) {}

    fn system_theme(&self) -> Option<Theme> {
        *self.shared.theme.lock().unwrap()
    }

    fn set_control_flow(&self, control_flow: ControlFlow) {
        self.state.lock().unwrap().control_flow = control_flow;
    }

    fn control_flow(&self) -> ControlFlow {
        self.state.lock().unwrap().control_flow
    }

    fn exit(&self) {
        self.state.lock().unwrap().exiting = true;
    }

    fn exiting(&self) -> bool {
        self.state.lock().unwrap().exiting
    }

    fn owned_display_handle(&self) -> OwnedDisplayHandle {
        OwnedDisplayHandle::new(Arc::new(NoDisplay))
    }

    fn fetch_data_transfer(&self, id: DataTransferId, type_: &dyn TransferType) -> Result<AsyncRequestSerial, TransferError> {
        // The clipboard's data comes to the app's first window.
        let window = self.state.lock().unwrap().windows.values().min_by_key(|w| w.ap).map(|w| w.id);
        let mut transfers = self.shared.transfers.lock().unwrap();
        transfers.fetch(&mut self.shared.conn.lock().unwrap(), id, type_, window)
    }

    fn data_transfer(&self, id: DataTransferId) -> Result<Box<dyn DataTransfer>, TransferError> {
        self.shared.transfers.lock().unwrap().data_transfer(id)
    }

    fn set_valid_dnd_actions(&self, id: DataTransferId, actions: &[DndAction]) -> Result<(), TransferError> {
        let mut transfers = self.shared.transfers.lock().unwrap();
        transfers.set_valid_dnd_actions(&mut self.shared.conn.lock().unwrap(), id, actions)
    }

    fn start_drag(
        &self,
        source: WindowId,
        send_data: Box<dyn DataTransferSend>,
        actions: &[DndAction],
        _icon: Option<DragIcon>,
    ) -> Result<DataTransferId, TransferError> {
        let ap = self.state.lock().unwrap().windows.values().find(|w| w.id == source).map(|w| w.ap);
        let ap = ap.ok_or(TransferError::Failed)?;
        let mut transfers = self.shared.transfers.lock().unwrap();
        transfers.start_drag(&mut self.shared.conn.lock().unwrap(), ap, source, send_data, actions)
    }

    fn clipboard(&self) -> Result<Option<DataTransferId>, TransferError> {
        Ok(self.shared.transfers.lock().unwrap().selection(Selection::Clipboard))
    }

    fn set_clipboard(&self, send_data: Box<dyn DataTransferSend>) -> Result<(), TransferError> {
        let mut transfers = self.shared.transfers.lock().unwrap();
        transfers.set_selection(&mut self.shared.conn.lock().unwrap(), Selection::Clipboard, send_data)
    }

    fn primary_selection_ext(&self) -> Option<&dyn PrimarySelectionExt> {
        Some(self)
    }

    fn rwh_06_handle(&self) -> &dyn rwh::HasDisplayHandle {
        &NoDisplay
    }
}

impl PrimarySelectionExt for Active {
    fn primary_selection(&self) -> Result<Option<DataTransferId>, TransferError> {
        Ok(self.shared.transfers.lock().unwrap().selection(Selection::Primary))
    }

    fn set_primary_selection(&self, send_data: Box<dyn DataTransferSend>) -> Result<(), TransferError> {
        let mut transfers = self.shared.transfers.lock().unwrap();
        transfers.set_selection(&mut self.shared.conn.lock().unwrap(), Selection::Primary, send_data)
    }
}

fn not_supported(what: &'static str) -> RequestError {
    RequestError::NotSupported(NotSupportedError::new(what))
}

/// A window's state, shared by the loop and the app's handle.
struct WindowState {
    id: WindowId,
    ap: u32,
    title: Mutex<String>,
    /// Physical size, as winit gives it.
    size: Mutex<PhysicalSize<u32>>,
    /// f64 bits.
    scale: AtomicU64,
    redraw: AtomicBool,
    pointer: Mutex<Option<PhysicalPosition<f64>>>,
    modifiers: Mutex<ModifiersState>,
    /// The app's own theme for it (`set_theme`), over the session's.
    theme: Mutex<Option<Theme>>,
    /// The pointer's look over it, and whether it's shown.
    cursor: Mutex<(Cursor, bool)>,
    /// The input method's text field, as last sent.
    text_field: Mutex<pw_libap::TextField>,
    /// The states the viewer has it in (draft 34).
    states: Mutex<pw_libap::WindowStates>,
    /// Whether it has the keyboard (draft 37).
    focused: AtomicBool,
}

impl WindowState {
    fn scale(&self) -> f64 {
        f64::from_bits(self.scale.load(Ordering::Acquire))
    }

    fn physical(&self, x: f64, y: f64) -> PhysicalPosition<f64> {
        let s = self.scale();
        PhysicalPosition::new(x * s, y * s)
    }

    /// The winit events for one of the host's input events, to `emit`.
    fn input(&self, event: InputEvent, mut emit: impl FnMut(WindowEvent)) {
        match event {
            InputEvent::PointerMotion { x, y } => {
                let position = self.physical(x, y);
                let entered = self.pointer.lock().unwrap().replace(position).is_none();
                if entered {
                    emit(WindowEvent::PointerEntered { device_id: None, position, primary: true, kind: PointerKind::Mouse });
                }
                emit(WindowEvent::PointerMoved { device_id: None, position, primary: true, source: PointerSource::Mouse });
            }
            InputEvent::PointerLeave => {
                let position = self.pointer.lock().unwrap().take();
                emit(WindowEvent::PointerLeft { device_id: None, position, primary: true, kind: PointerKind::Mouse });
            }
            InputEvent::PointerButton { button, pressed } => {
                let position = self.pointer.lock().unwrap().unwrap_or_default();
                // W3C numbering: 0 primary, 1 middle, 2 secondary, 3 back, 4 forward.
                let button = match button {
                    0 => ButtonSource::Mouse(MouseButton::Left),
                    1 => ButtonSource::Mouse(MouseButton::Middle),
                    2 => ButtonSource::Mouse(MouseButton::Right),
                    3 => ButtonSource::Mouse(MouseButton::Back),
                    4 => ButtonSource::Mouse(MouseButton::Forward),
                    other => ButtonSource::Unknown(other.min(u32::from(u16::MAX)) as u16),
                };
                emit(WindowEvent::PointerButton {
                    device_id: None,
                    state: if pressed { ElementState::Pressed } else { ElementState::Released },
                    position,
                    primary: true,
                    button,
                    is_macos_activation_click: false,
                });
            }
            InputEvent::Scroll { dx, dy } => {
                // winit: positive y scrolls up (content moves down); waymore's dy is the reverse.
                let delta = self.physical(-dx, -dy);
                emit(WindowEvent::MouseWheel {
                    device_id: None,
                    delta: MouseScrollDelta::PixelDelta(delta),
                    phase: TouchPhase::Moved,
                    source: ScrollSource::Unknown,
                });
            }
            InputEvent::Key(k) => {
                let modifiers = ModifiersState::from_bits_truncate(0)
                    | if k.modifiers.contains(pw_libap::Modifiers::SHIFT) { ModifiersState::SHIFT } else { ModifiersState::empty() }
                    | if k.modifiers.contains(pw_libap::Modifiers::CONTROL) { ModifiersState::CONTROL } else { ModifiersState::empty() }
                    | if k.modifiers.contains(pw_libap::Modifiers::ALT) { ModifiersState::ALT } else { ModifiersState::empty() }
                    | if k.modifiers.contains(pw_libap::Modifiers::META) { ModifiersState::META } else { ModifiersState::empty() };
                let changed = std::mem::replace(&mut *self.modifiers.lock().unwrap(), modifiers) != modifiers;
                if changed {
                    emit(WindowEvent::ModifiersChanged(Modifiers::new(modifiers, ModifiersKeys::empty())));
                }
                let code = k.code.parse::<KeyCode>().ok();
                let physical_key = code.map_or(PhysicalKey::Unidentified(NativeKeyCode::Unidentified), PhysicalKey::Code);
                let logical_key = logical(&k.key);
                // Text comes from the input method (an Ime commit), unless it
                // used the key; a plain printable key carries its text too, as
                // winit's other backends do.
                let text = match &logical_key {
                    Key::Character(c) if k.pressed && !k.composing && !modifiers.control_key() && !modifiers.meta_key() => Some(c.clone()),
                    _ => None,
                };
                let shortcut = if k.shortcut_key.is_empty() { logical_key.clone() } else { logical(&k.shortcut_key) };
                emit(WindowEvent::KeyboardInput {
                    device_id: None,
                    event: KeyEvent {
                        physical_key,
                        logical_key,
                        text: text.clone(),
                        location: location(code),
                        state: if k.pressed { ElementState::Pressed } else { ElementState::Released },
                        repeat: k.repeat,
                        text_with_all_modifiers: text,
                        key_without_modifiers: shortcut,
                    },
                    is_synthetic: false,
                });
            }
            InputEvent::Text(edit) => match edit {
                pw_libap::TextEdit::Commit { text, .. } => emit(WindowEvent::Ime(Ime::Commit(text))),
                pw_libap::TextEdit::Preedit { text, cursor, .. } => {
                    let at = text.char_indices().nth(cursor as usize).map_or(text.len(), |(i, _)| i);
                    emit(WindowEvent::Ime(Ime::Preedit(text, Some((at, at)))));
                }
            },
            InputEvent::PointerRelative { .. } => {} // device events: not yet
            InputEvent::KeyboardFocus { focused } => {
                if self.focused.swap(focused, Ordering::AcqRel) != focused {
                    emit(WindowEvent::Focused(focused));
                }
            }
        }
    }
}

/// A W3C `KeyboardEvent.key` as winit's logical key.
fn logical(key: &str) -> Key {
    match key.parse::<keyboard_types::Key>() {
        Ok(keyboard_types::Key::Named(n)) if n != NamedKey::Unidentified => Key::Named(n),
        Ok(keyboard_types::Key::Character(c)) if !c.is_empty() => Key::Character(SmolStr::new(c)),
        _ if !key.is_empty() && key.chars().count() == 1 => Key::Character(SmolStr::new(key)),
        _ => Key::Unidentified(NativeKey::Unidentified),
    }
}

fn location(code: Option<KeyCode>) -> KeyLocation {
    use KeyCode as C;
    match code {
        Some(C::ShiftLeft | C::ControlLeft | C::AltLeft | C::MetaLeft) => KeyLocation::Left,
        Some(C::ShiftRight | C::ControlRight | C::AltRight | C::MetaRight) => KeyLocation::Right,
        Some(
            C::Numpad0
            | C::Numpad1
            | C::Numpad2
            | C::Numpad3
            | C::Numpad4
            | C::Numpad5
            | C::Numpad6
            | C::Numpad7
            | C::Numpad8
            | C::Numpad9
            | C::NumpadAdd
            | C::NumpadSubtract
            | C::NumpadMultiply
            | C::NumpadDivide
            | C::NumpadDecimal
            | C::NumpadEnter
            | C::NumpadEqual
            | C::NumpadComma,
        ) => KeyLocation::Numpad,
        _ => KeyLocation::Standard,
    }
}

/// A window on the host: winit's `Window`, plus [`Window::present`].
pub struct Window {
    shared: Arc<Shared>,
    state: Arc<WindowState>,
    loop_state: std::sync::Weak<Mutex<LoopState>>,
}

impl fmt::Debug for Window {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("pw_winit::Window").field("id", &self.state.ap).finish_non_exhaustive()
    }
}

impl Window {
    /// Shows a picture: `pixels` packed BGRX, `width` x `height` physical
    /// pixels (the size [`CoreWindow::surface_size`] says), only `damage`
    /// changed (all of it if empty).
    pub fn present(&self, width: u32, height: u32, pixels: &[u8], damage: &[Rect]) -> Result<(), pw_libap::Error> {
        let scale = self.state.scale();
        let serial = self.shared.input_serial.load(Ordering::Acquire);
        self.shared.conn.lock().unwrap().commit(self.state.ap, width, height, scale, pixels, damage, serial)
    }

    /// The host's number for this window.
    pub fn ap_window(&self) -> u32 {
        self.state.ap
    }

    /// Tells the host the pointer's look: hidden, a shape from the viewer's
    /// theme, or the app's picture.
    fn send_cursor(&self, (cursor, visible): &(Cursor, bool)) {
        let mut conn = self.shared.conn.lock().unwrap();
        let ap = self.state.ap;
        let _ = match cursor {
            _ if !visible => conn.set_cursor_shape(ap, pw_libap::CursorShape::None),
            Cursor::Icon(icon) => conn.set_cursor_shape(ap, cursor_shape(*icon)),
            Cursor::Custom(custom) => match custom.cast_ref::<CursorPicture>() {
                Some(p) => conn.set_cursor_image(ap, p.width, p.height, self.state.scale(), p.hotspot, &p.pixels),
                None => conn.set_cursor_shape(ap, pw_libap::CursorShape::Default),
            },
        };
    }
}

/// A custom cursor's picture, premultiplied BGRA (`create_custom_cursor`).
#[derive(Debug)]
struct CursorPicture {
    width: u32,
    height: u32,
    hotspot: (u32, u32),
    pixels: Vec<u8>,
}

impl winit_core::cursor::CustomCursorProvider for CursorPicture {
    fn is_animated(&self) -> bool {
        false
    }
}

/// winit's straight RGBA as the protocol's premultiplied BGRA.
fn premultiplied_bgra(rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgba.len());
    for p in rgba.as_chunks::<4>().0 {
        let a = u16::from(p[3]);
        let m = |c: u8| ((u16::from(c) * a + 127) / 255) as u8;
        out.extend_from_slice(&[m(p[2]), m(p[1]), m(p[0]), p[3]]);
    }
    out
}

/// A CSS cursor name as the protocol's shape (the same list).
/// A window's icon (draft 45): winit's RGBA picture, made to fit the
/// protocol's 256 pixels a side if bigger; other kinds of icon (a
/// platform's own) can't be sent, and take it away.
fn send_icon(conn: &mut pw_libap::Connection, ap: pw_libap::Window, icon: Option<&Icon>) {
    let picture = icon.and_then(|i| i.cast_ref::<winit_core::icon::RgbaIcon>());
    let images: Vec<pw_libap::IconImage> = picture.map(icon_image).into_iter().collect();
    let _ = conn.set_window_icon(ap, &images);
}

/// winit's straight RGBA icon as the protocol's premultiplied BGRA,
/// sampled down to at most 256 pixels a side (nearest pixel) if bigger.
fn icon_image(icon: &winit_core::icon::RgbaIcon) -> pw_libap::IconImage {
    let (w, h, rgba) = (icon.width().max(1), icon.height().max(1), icon.buffer());
    // The protocol's largest picture (`pw_proto::records::MAX_ICON_SIDE`).
    let max = 256;
    let shrink = f64::from(max) / f64::from(w.max(h));
    if shrink >= 1.0 {
        return pw_libap::IconImage { width: w, height: h, pixels: premultiplied_bgra(rgba).into() };
    }
    let (tw, th) = (((f64::from(w) * shrink) as u32).max(1), ((f64::from(h) * shrink) as u32).max(1));
    let mut sampled = Vec::with_capacity((tw * th * 4) as usize);
    for y in 0..th {
        for x in 0..tw {
            let (sx, sy) = (u64::from(x) * u64::from(w) / u64::from(tw), u64::from(y) * u64::from(h) / u64::from(th));
            let i = ((sy * u64::from(w) + sx) * 4) as usize;
            sampled.extend_from_slice(rgba.get(i..i + 4).unwrap_or(&[0; 4]));
        }
    }
    pw_libap::IconImage { width: tw, height: th, pixels: premultiplied_bgra(&sampled).into() }
}

fn cursor_shape(icon: winit_core::cursor::CursorIcon) -> pw_libap::CursorShape {
    use pw_libap::CursorShape as S;
    use winit_core::cursor::CursorIcon as I;
    match icon {
        I::ContextMenu => S::ContextMenu,
        I::Help => S::Help,
        I::Pointer => S::Pointer,
        I::Progress => S::Progress,
        I::Wait => S::Wait,
        I::Cell => S::Cell,
        I::Crosshair => S::Crosshair,
        I::Text => S::Text,
        I::VerticalText => S::VerticalText,
        I::Alias => S::Alias,
        I::Copy => S::Copy,
        I::Move => S::Move,
        I::NoDrop => S::NoDrop,
        I::NotAllowed => S::NotAllowed,
        I::Grab => S::Grab,
        I::Grabbing => S::Grabbing,
        I::EResize => S::EResize,
        I::NResize => S::NResize,
        I::NeResize => S::NeResize,
        I::NwResize => S::NwResize,
        I::SResize => S::SResize,
        I::SeResize => S::SeResize,
        I::SwResize => S::SwResize,
        I::WResize => S::WResize,
        I::EwResize => S::EwResize,
        I::NsResize => S::NsResize,
        I::NeswResize => S::NeswResize,
        I::NwseResize => S::NwseResize,
        I::ColResize => S::ColResize,
        I::RowResize => S::RowResize,
        I::AllScroll => S::AllScroll,
        I::ZoomIn => S::ZoomIn,
        I::ZoomOut => S::ZoomOut,
        _ => S::Default,
    }
}

/// Up to this many characters each side of the caret (the protocol's limit).
const SURROUNDING: usize = 1024;

/// winit's IME data into the text field: the caret's area in logical
/// pixels, purpose and hints, and the text around the caret (byte offsets
/// in winit; characters in the protocol).
fn text_field(field: &mut pw_libap::TextField, data: winit_core::window::ImeRequestData, scale: f64) {
    use winit_core::window::{ImeHint, ImePurpose};
    if let Some((position, size)) = data.cursor_area {
        let (p, s) = (position.to_logical::<f64>(scale), size.to_logical::<f64>(scale));
        let rect = pw_libap::LogicalRect { x: p.x, y: p.y, width: s.width, height: s.height };
        field.caret.get_or_insert_with(Default::default).rect = Some(rect);
    }
    if let Some((hint, purpose)) = data.hint_and_purpose {
        let (purpose, sensitive) = match purpose {
            ImePurpose::Password | ImePurpose::Pin => (pw_libap::TextPurpose::Password, true),
            ImePurpose::Terminal => (pw_libap::TextPurpose::Terminal, false),
            ImePurpose::Number | ImePurpose::Phone => (pw_libap::TextPurpose::Number, false),
            ImePurpose::Url => (pw_libap::TextPurpose::Url, false),
            ImePurpose::Email => (pw_libap::TextPurpose::Email, false),
            _ => (pw_libap::TextPurpose::Normal, false),
        };
        field.purpose = purpose as i32;
        let sensitive = sensitive || hint.intersects(ImeHint::SENSITIVE_DATA | ImeHint::HIDDEN_TEXT);
        let no_suggestions = !hint.intersects(ImeHint::COMPLETION | ImeHint::SPELLCHECK);
        field.hints = u32::from(sensitive) | (u32::from(no_suggestions) << 1);
    }
    if let Some(text) = data.surrounding_text {
        let all = text.text();
        let at = |i: usize| all.get(..i).map_or(0, |t| t.chars().count());
        let (cursor, anchor) = (at(text.cursor()), at(text.anchor()));
        let chars: Vec<char> = all.chars().collect();
        field.before = chars[cursor.saturating_sub(SURROUNDING)..cursor].iter().collect();
        field.after = chars[cursor..(cursor + SURROUNDING).min(chars.len())].iter().collect();
        field.selection_anchor = (anchor as i64 - cursor as i64).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    }
    if field.hints & 1 != 0 {
        // Sensitive: nothing around the caret leaves the app.
        (field.before, field.after, field.selection_anchor) = (String::new(), String::new(), 0);
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        if let Some(state) = self.loop_state.upgrade() {
            state.lock().unwrap().windows.remove(&self.state.ap);
        }
        let _ = self.shared.conn.lock().unwrap().destroy_window(self.state.ap);
    }
}

impl rwh::HasDisplayHandle for Window {
    fn display_handle(&self) -> Result<rwh::DisplayHandle<'_>, rwh::HandleError> {
        Err(rwh::HandleError::NotSupported)
    }
}

impl rwh::HasWindowHandle for Window {
    fn window_handle(&self) -> Result<rwh::WindowHandle<'_>, rwh::HandleError> {
        Err(rwh::HandleError::NotSupported)
    }
}

impl CoreWindow for Window {
    fn window_type(&self) -> WindowType {
        WindowType::Window
    }
    fn id(&self) -> WindowId {
        self.state.id
    }
    fn scale_factor(&self) -> f64 {
        self.state.scale()
    }
    fn request_redraw(&self) {
        self.state.redraw.store(true, Ordering::Release);
        let _ = self.shared.wake.send(Item::Redraw);
    }
    fn pre_present_notify(&self) {}
    fn reset_dead_keys(&self) {}
    fn surface_position(&self) -> PhysicalPosition<i32> {
        PhysicalPosition::new(0, 0)
    }
    fn outer_position(&self) -> Result<PhysicalPosition<i32>, RequestError> {
        Err(not_supported("viewers place windows"))
    }
    fn set_outer_position(&self, _: Position) {}
    fn surface_size(&self) -> PhysicalSize<u32> {
        *self.state.size.lock().unwrap()
    }
    fn request_surface_size(&self, size: Size) -> Option<PhysicalSize<u32>> {
        // A window is the size the app draws it; viewers follow.
        let size = size.to_physical::<u32>(self.state.scale());
        *self.state.size.lock().unwrap() = size;
        Some(size)
    }
    fn outer_size(&self) -> PhysicalSize<u32> {
        self.surface_size()
    }
    fn safe_area(&self) -> PhysicalInsets<u32> {
        PhysicalInsets::new(0, 0, 0, 0)
    }
    fn set_min_surface_size(&self, _: Option<Size>) {}
    fn set_max_surface_size(&self, _: Option<Size>) {}
    fn surface_resize_increments(&self) -> Option<PhysicalSize<u32>> {
        None
    }
    fn set_surface_resize_increments(&self, _: Option<Size>) {}
    fn set_title(&self, title: &str) {
        title.clone_into(&mut self.state.title.lock().unwrap());
        let _ = self.shared.conn.lock().unwrap().set_title(self.state.ap, title);
    }
    fn set_transparent(&self, _: bool) {}
    fn set_blur(&self, _: bool) {}
    fn set_visible(&self, _: bool) {}
    fn is_visible(&self) -> Option<bool> {
        None
    }
    fn set_resizable(&self, _: bool) {}
    fn is_resizable(&self) -> bool {
        true
    }
    fn set_enabled_buttons(&self, _: WindowButtons) {}
    fn enabled_buttons(&self) -> WindowButtons {
        WindowButtons::all()
    }
    // Window states (draft 34): asked of the viewer, which decides; what it
    // gives comes with a configure (a SurfaceResized).
    fn set_minimized(&self, minimized: bool) {
        if minimized {
            let _ = self.shared.conn.lock().unwrap().request_window_state(self.state.ap, pw_libap::WindowState::Minimized, true);
        }
    }
    fn is_minimized(&self) -> Option<bool> {
        None
    }
    fn set_maximized(&self, maximized: bool) {
        let _ = self.shared.conn.lock().unwrap().request_window_state(self.state.ap, pw_libap::WindowState::Maximized, maximized);
    }
    fn is_maximized(&self) -> bool {
        self.state.states.lock().unwrap().maximized
    }
    /// Any fullscreen is the viewer's borderless one: a viewer never
    /// changes its display's mode for an app.
    fn set_fullscreen(&self, fullscreen: Option<Fullscreen>) {
        let on = fullscreen.is_some();
        let _ = self.shared.conn.lock().unwrap().request_window_state(self.state.ap, pw_libap::WindowState::Fullscreen, on);
    }
    fn fullscreen(&self) -> Option<Fullscreen> {
        self.state.states.lock().unwrap().fullscreen.then_some(Fullscreen::Borderless(None))
    }
    fn set_decorations(&self, _: bool) {}
    fn is_decorated(&self) -> bool {
        true // viewers draw window chrome
    }
    fn set_window_level(&self, _: WindowLevel) {}
    fn set_window_icon(&self, icon: Option<Icon>) {
        send_icon(&mut self.shared.conn.lock().unwrap(), self.state.ap, icon.as_ref());
    }
    /// The input method's text field: where the caret is (for the viewer's
    /// candidate window and predictive echo), its purpose and hints, and the
    /// text around it.
    fn request_ime_update(&self, request: ImeRequest) -> Result<(), ImeRequestError> {
        let mut field = self.state.text_field.lock().unwrap();
        let revision = field.revision + 1;
        match request {
            ImeRequest::Enable(enable) => {
                if field.enabled {
                    return Err(ImeRequestError::AlreadyEnabled);
                }
                let (_, data) = enable.into_raw();
                *field = pw_libap::TextField { enabled: true, ..Default::default() };
                text_field(&mut field, data, self.state.scale());
            }
            ImeRequest::Update(data) => {
                if !field.enabled {
                    return Err(ImeRequestError::NotEnabled);
                }
                text_field(&mut field, data, self.state.scale());
            }
            ImeRequest::Disable => *field = pw_libap::TextField::default(),
            _ => return Err(ImeRequestError::NotSupported),
        }
        field.revision = revision;
        let serial = self.shared.input_serial.load(Ordering::Acquire);
        let _ = self.shared.conn.lock().unwrap().set_text_field(self.state.ap, field.clone(), serial);
        Ok(())
    }
    fn ime_capabilities(&self) -> Option<ImeCapabilities> {
        let field = self.state.text_field.lock().unwrap();
        field.enabled.then(|| ImeCapabilities::new().with_hint_and_purpose().with_cursor_area().with_surrounding_text())
    }
    fn focus_window(&self) {}
    fn has_focus(&self) -> bool {
        self.state.focused.load(Ordering::Acquire)
    }
    fn request_user_attention(&self, request: Option<UserAttentionType>) {
        if request.is_some() {
            let _ = self.shared.conn.lock().unwrap().request_attention(self.state.ap);
        }
    }
    /// The app's own choice for this window (viewers draw its chrome).
    fn set_theme(&self, theme: Option<Theme>) {
        *self.state.theme.lock().unwrap() = theme;
    }
    fn theme(&self) -> Option<Theme> {
        self.state.theme.lock().unwrap().or(*self.shared.theme.lock().unwrap())
    }
    fn set_content_protected(&self, _: bool) {}
    fn title(&self) -> String {
        self.state.title.lock().unwrap().clone()
    }
    fn set_cursor(&self, cursor: Cursor) {
        let mut held = self.state.cursor.lock().unwrap();
        held.0 = cursor;
        self.send_cursor(&held);
    }
    fn set_cursor_position(&self, _: Position) -> Result<(), RequestError> {
        Err(not_supported("warping the pointer"))
    }
    fn set_cursor_grab(&self, _: CursorGrabMode) -> Result<(), RequestError> {
        Err(not_supported("pointer grabs"))
    }
    fn set_cursor_visible(&self, visible: bool) {
        let mut held = self.state.cursor.lock().unwrap();
        held.1 = visible;
        self.send_cursor(&held);
    }
    fn drag_window(&self) -> Result<(), RequestError> {
        Err(not_supported("viewers move windows"))
    }
    fn drag_resize_window(&self, _: ResizeDirection) -> Result<(), RequestError> {
        Err(not_supported("viewers resize windows"))
    }
    fn show_window_menu(&self, _: Position) {}
    fn set_cursor_hittest(&self, _: bool) -> Result<(), RequestError> {
        Err(not_supported("hit testing"))
    }
    fn current_monitor(&self) -> Option<MonitorHandle> {
        None
    }
    fn available_monitors(&self) -> Box<dyn Iterator<Item = MonitorHandle>> {
        Box::new(std::iter::empty())
    }
    fn primary_monitor(&self) -> Option<MonitorHandle> {
        None
    }
    fn rwh_06_display_handle(&self) -> &dyn rwh::HasDisplayHandle {
        self
    }
    fn rwh_06_window_handle(&self) -> &dyn rwh::HasWindowHandle {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn winits_icons_are_sent_premultiplied_and_no_bigger_than_the_protocol_takes() {
        let small = winit_core::icon::RgbaIcon::new(vec![0xff, 0x80, 0, 0x80, 1, 2, 3, 0], 2, 1).unwrap();
        let image = icon_image(&small);
        assert_eq!((image.width, image.height), (2, 1));
        assert_eq!(&image.pixels[..], [0, 0x40, 0x80, 0x80, 0, 0, 0, 0]);
        let big = winit_core::icon::RgbaIcon::new([9, 9, 9, 0xff].repeat(512 * 256), 512, 256).unwrap();
        let image = icon_image(&big);
        assert_eq!((image.width, image.height, image.pixels.len()), (256, 128, 256 * 128 * 4));
    }

    #[test]
    fn ime_data_becomes_the_text_field_in_logical_pixels_and_characters() {
        use winit_core::window::{ImeHint, ImePurpose, ImeRequestData, ImeSurroundingText};
        let mut field = pw_libap::TextField { enabled: true, ..Default::default() };
        let text = ImeSurroundingText::new("héllo wörld".into(), 7, 3).unwrap();
        let data = ImeRequestData::default()
            .with_cursor_area(PhysicalPosition::new(40.0, 60.0).into(), PhysicalSize::new(4.0, 32.0).into())
            .with_hint_and_purpose(ImeHint::COMPLETION, ImePurpose::Email)
            .with_surrounding_text(text);
        text_field(&mut field, data, 2.0);
        let rect = field.caret.as_ref().and_then(|c| c.rect).unwrap();
        assert_eq!((rect.x, rect.y, rect.width, rect.height), (20.0, 30.0, 2.0, 16.0));
        assert_eq!((field.purpose, field.hints), (pw_libap::TextPurpose::Email as i32, 0));
        // Byte 7 is after "héllo " (é is two bytes): character 6; byte 3 is character 2.
        assert_eq!((field.before.as_str(), field.after.as_str(), field.selection_anchor), ("héllo ", "wörld", -4));
        let password = ImeRequestData::default().with_hint_and_purpose(ImeHint::NONE, ImePurpose::Password);
        text_field(&mut field, password, 2.0);
        assert_eq!(field.hints, 3, "sensitive, no suggestions");
        assert!(field.before.is_empty() && field.after.is_empty(), "nothing around a password's caret leaves the app");
    }

    #[test]
    fn cursors_map_by_css_name_and_pictures_premultiply() {
        use winit_core::cursor::CursorIcon;
        assert_eq!(cursor_shape(CursorIcon::Text), pw_libap::CursorShape::Text);
        assert_eq!(cursor_shape(CursorIcon::NwseResize), pw_libap::CursorShape::NwseResize);
        assert_eq!(cursor_shape(CursorIcon::Default), pw_libap::CursorShape::Default);
        // Half-transparent red, then opaque blue: BGRA, colour times alpha.
        assert_eq!(premultiplied_bgra(&[255, 0, 0, 128, 0, 0, 255, 255]), [0, 0, 128, 128, 255, 0, 0, 255]);
    }

    fn state(scale: f64) -> WindowState {
        WindowState {
            id: WindowId::from_raw(1),
            ap: 1,
            title: Mutex::new(String::new()),
            size: Mutex::new(PhysicalSize::new(10, 10)),
            scale: AtomicU64::new(scale.to_bits()),
            redraw: AtomicBool::new(false),
            pointer: Mutex::new(None),
            modifiers: Mutex::new(ModifiersState::empty()),
            theme: Mutex::default(),
            cursor: Mutex::new((Cursor::default(), true)),
            text_field: Mutex::default(),
            states: Mutex::default(),
            focused: AtomicBool::new(false),
        }
    }

    fn events(w: &WindowState, event: InputEvent) -> Vec<WindowEvent> {
        let mut out = Vec::new();
        w.input(event, |e| out.push(e));
        out
    }

    #[test]
    fn keys_map_by_w3c_code_with_their_logical_key_and_location() {
        assert_eq!(logical("a"), Key::Character("a".into()));
        assert_eq!(logical("Enter"), Key::Named(NamedKey::Enter));
        assert_eq!(logical("é"), Key::Character("é".into()));
        assert_eq!(logical(""), Key::Unidentified(NativeKey::Unidentified));
        assert_eq!(location(Some(KeyCode::ShiftRight)), KeyLocation::Right);
        assert_eq!(location(Some(KeyCode::Numpad7)), KeyLocation::Numpad);
        assert_eq!(location(Some(KeyCode::KeyA)), KeyLocation::Standard);
        let w = state(1.0);
        let key = pw_libap::Key {
            code: "KeyA".into(),
            key: "A".into(),
            pressed: true,
            modifiers: pw_libap::Modifiers(pw_libap::Modifiers::SHIFT),
            ..Default::default()
        };
        let out = events(&w, InputEvent::Key(key));
        assert!(matches!(&out[0], WindowEvent::ModifiersChanged(m) if m.state() == ModifiersState::SHIFT), "{out:?}");
        let WindowEvent::KeyboardInput { event, .. } = &out[1] else { panic!("{out:?}") };
        assert_eq!(event.physical_key, PhysicalKey::Code(KeyCode::KeyA));
        assert_eq!(event.text.as_deref(), Some("A"));
    }

    #[test]
    fn the_pointer_enters_once_and_positions_scale_to_physical_pixels() {
        let w = state(2.0);
        let out = events(&w, InputEvent::PointerMotion { x: 3.0, y: 4.0 });
        assert!(
            matches!(out[..], [WindowEvent::PointerEntered { .. }, WindowEvent::PointerMoved { position, .. }] if position == PhysicalPosition::new(6.0, 8.0))
        );
        let out = events(&w, InputEvent::PointerMotion { x: 5.0, y: 4.0 });
        assert!(matches!(out[..], [WindowEvent::PointerMoved { .. }]));
        // Scrolling down in waymore is a negative y in winit.
        let out = events(&w, InputEvent::Scroll { dx: 0.0, dy: 40.0 });
        assert!(matches!(out[..], [WindowEvent::MouseWheel { delta: MouseScrollDelta::PixelDelta(d), .. }] if d.y == -80.0));
        let out = events(&w, InputEvent::PointerLeave);
        // Keyboard focus is winit's Focused, once per change.
        assert!(matches!(events(&w, InputEvent::KeyboardFocus { focused: true })[..], [WindowEvent::Focused(true)]));
        assert!(events(&w, InputEvent::KeyboardFocus { focused: true }).is_empty(), "no change, no event");
        assert!(w.focused.load(Ordering::Acquire));
        assert!(matches!(events(&w, InputEvent::KeyboardFocus { focused: false })[..], [WindowEvent::Focused(false)]));
        assert!(matches!(out[..], [WindowEvent::PointerLeft { position: Some(_), .. }]));
    }
}
