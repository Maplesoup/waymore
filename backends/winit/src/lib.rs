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
                a11y: Mutex::default(),
            }),
            events,
        })
    }

    /// Runs `app` until it calls `exit` or the host goes away.
    pub fn run_app<A: ApplicationHandler>(self, mut app: A) -> Result<(), EventLoopError> {
        let active = Active { shared: self.shared.clone(), state: Arc::default() };
        app.new_events(&active, StartCause::Init);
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
            ApEvent::Configure { window, width, height, scale } => {
                let Some(w) = find(window) else { return };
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
            ApEvent::CloseRequested { window } => {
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
            ApEvent::A11yAction { window, action } => {
                let a11y = self.shared.a11y.lock().unwrap().get(&window).cloned();
                if let Some(a11y) = a11y {
                    a11y.act(&action);
                }
            }
            ApEvent::A11yResync { window } => {
                let a11y = self.shared.a11y.lock().unwrap().get(&window).cloned();
                if let Some(a11y) = a11y {
                    a11y.resync(&self.shared, window);
                }
            }
            ApEvent::A11yGeometryRequest { window, nodes } => {
                let a11y = self.shared.a11y.lock().unwrap().get(&window).cloned();
                if let Some(a11y) = a11y {
                    a11y.want_geometry(&self.shared, window, &nodes);
                }
            }
            ApEvent::ClipboardOffered { selection, types } => self.shared.transfers.lock().unwrap().offered(selection, types),
            ApEvent::ClipboardRequest { request, selection, mime } => {
                let transfers = self.shared.transfers.lock().unwrap();
                transfers.answer(&mut self.shared.conn.lock().unwrap(), request, selection, &mime);
            }
            ApEvent::ClipboardContents { request, data } => {
                let got = {
                    let mut transfers = self.shared.transfers.lock().unwrap();
                    transfers.contents(&mut self.shared.conn.lock().unwrap(), request, data)
                };
                if let Some((window, event)) = got {
                    app.window_event(active, window, event);
                }
            }
            ApEvent::DragEntered { window, x, y, types, actions } => {
                let Some(w) = find(window) else { return };
                let (id, proposed_action) = self.shared.transfers.lock().unwrap().entered(window, w.id, types, actions);
                let position = w.physical(x, y);
                app.window_event(active, w.id, WindowEvent::DragEntered { id, position: Some(position) });
                app.window_event(active, w.id, WindowEvent::DragPosition { id, position, proposed_action });
            }
            ApEvent::DragMotion { window, x, y } => {
                let Some(w) = find(window) else { return };
                let moved = {
                    let mut transfers = self.shared.transfers.lock().unwrap();
                    transfers.moved(&mut self.shared.conn.lock().unwrap(), window)
                };
                if let Some((id, proposed_action)) = moved {
                    app.window_event(active, w.id, WindowEvent::DragPosition { id, position: w.physical(x, y), proposed_action });
                }
            }
            ApEvent::DragLeft { window } => {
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
            ApEvent::DragEnded { action } => {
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
        let state = Arc::new(WindowState {
            id: WindowId::from_raw(ap as usize),
            ap,
            title: Mutex::new(attributes.title.clone()),
            size: Mutex::new(PhysicalSize::new(width, height)),
            scale: AtomicU64::new(1.0f64.to_bits()),
            redraw: AtomicBool::new(true),
            pointer: Mutex::new(None),
            modifiers: Mutex::new(ModifiersState::empty()),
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

    fn create_custom_cursor(&self, _: CustomCursorSource) -> Result<CustomCursor, CustomCursorError> {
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
        None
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
    fn set_minimized(&self, _: bool) {}
    fn is_minimized(&self) -> Option<bool> {
        None
    }
    fn set_maximized(&self, _: bool) {}
    fn is_maximized(&self) -> bool {
        false
    }
    fn set_fullscreen(&self, _: Option<Fullscreen>) {}
    fn fullscreen(&self) -> Option<Fullscreen> {
        None
    }
    fn set_decorations(&self, _: bool) {}
    fn is_decorated(&self) -> bool {
        true // viewers draw window chrome
    }
    fn set_window_level(&self, _: WindowLevel) {}
    fn set_window_icon(&self, _: Option<Icon>) {}
    fn request_ime_update(&self, _: ImeRequest) -> Result<(), ImeRequestError> {
        Err(ImeRequestError::NotSupported)
    }
    fn ime_capabilities(&self) -> Option<ImeCapabilities> {
        None
    }
    fn focus_window(&self) {}
    fn has_focus(&self) -> bool {
        false
    }
    fn request_user_attention(&self, request: Option<UserAttentionType>) {
        if request.is_some() {
            let _ = self.shared.conn.lock().unwrap().request_attention(self.state.ap);
        }
    }
    fn set_theme(&self, _: Option<Theme>) {}
    fn theme(&self) -> Option<Theme> {
        None
    }
    fn set_content_protected(&self, _: bool) {}
    fn title(&self) -> String {
        self.state.title.lock().unwrap().clone()
    }
    fn set_cursor(&self, _: Cursor) {}
    fn set_cursor_position(&self, _: Position) -> Result<(), RequestError> {
        Err(not_supported("warping the pointer"))
    }
    fn set_cursor_grab(&self, _: CursorGrabMode) -> Result<(), RequestError> {
        Err(not_supported("pointer grabs"))
    }
    fn set_cursor_visible(&self, _: bool) {}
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
        assert!(matches!(out[..], [WindowEvent::PointerLeft { position: Some(_), .. }]));
    }
}
