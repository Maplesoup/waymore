//! Remote windows as native windows (winit), drawn on the CPU (softbuffer),
//! with their accessibility trees served to the platform's screen reader
//! through AccessKit, from a mirror here, so no query crosses the network:
//! per-window mode, one native window per remote window. The presenter half
//! ([`WinitPresenter`]) runs on the viewer shell's thread and posts to the
//! event loop, which owns the main thread; the loop keeps only the newest
//! picture per window and draws it on the next redraw, so a slow display
//! skips pictures instead of queueing them.
//!
//! Pictures are scaled to the window by nearest neighbour when the monitor's
//! scale isn't the picture's (GPU presentation comes with the viewer SDK's
//! wgpu path). A picture is dropped as soon as it's drawn (the compositor
//! keeps showing the last buffer), so the SDK can change the next one in
//! place instead of copying it.

mod a11y;
mod cursor;
pub mod echo;

use std::{
    collections::{BTreeMap, HashMap},
    num::NonZeroU32,
    rc::Rc,
    sync::Arc,
};

use pw_proto::{
    common::{A11yUpdate, InputEvent, Key as KeyEvent, Modifiers},
    vp::WindowId,
};
use pw_viewer_sdk::{Presenter, RemoteWindow, UiEvent};
use tokio::sync::mpsc;
use winit::{
    application::ApplicationHandler,
    dpi::{LogicalSize, PhysicalPosition},
    event::{ElementState, KeyEvent as WinitKey, MouseButton, MouseScrollDelta, WindowEvent},
    event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy},
    keyboard::{Key, ModifiersState, PhysicalKey},
    window::{Window, WindowId as NativeId},
};

/// Logical pixels per wheel line.
const LINE_PIXELS: f64 = 40.0;

/// A picture to show: packed BGRX at `scale` buffer pixels per logical
/// pixel, with what's predicted over it.
struct Shown {
    width: u32,
    height: u32,
    scale: f64,
    pixels: Arc<Vec<u8>>,
    text: Option<pw_viewer_sdk::predict::TextOverlay>,
    scroll: Option<Scroll>,
}

/// A predicted scroll: the region's rows shifted up `offset` picture rows
/// (negative: down), the rows it uncovers from those remembered (by row
/// relative to the region's top).
struct Scroll {
    offset: i64,
    region: (u32, u32),
    rows: HashMap<i64, Vec<u8>>,
}

enum Command {
    Add { id: WindowId, title: String, app_id: String, width: u32, height: u32 },
    Cursor(WindowId, pw_proto::common::Cursor),
    Remove(WindowId),
    Title(WindowId, String),
    Present(WindowId, Shown),
    A11y(WindowId, A11yUpdate),
    Announce(WindowId, String, bool),
    AccessKit(accesskit_winit::Event),
    Quit,
}

impl From<accesskit_winit::Event> for Command {
    fn from(event: accesskit_winit::Event) -> Self {
        Command::AccessKit(event)
    }
}

/// The presenter: posts to the event loop. Cheap to clone.
#[derive(Clone)]
pub struct WinitPresenter {
    proxy: EventLoopProxy<Command>,
    fonts: echo::Fonts,
}

impl WinitPresenter {
    /// The fonts predictive echo measures and draws with: give them to the
    /// viewer core (`Viewer::set_text_measure`).
    pub fn fonts(&self) -> echo::Fonts {
        self.fonts.clone()
    }

    /// Ends the event loop (the connection ended).
    pub fn quit(&self) {
        let _ = self.proxy.send_event(Command::Quit);
    }
}

impl Presenter for WinitPresenter {
    fn window_added(&mut self, w: &RemoteWindow) {
        let (id, title, app_id) = (w.id, shown_title(w), w.app_id.clone());
        let _ = self.proxy.send_event(Command::Add { id, title, app_id, width: w.width, height: w.height });
        self.present(w);
    }

    fn window_removed(&mut self, id: WindowId) {
        let _ = self.proxy.send_event(Command::Remove(id));
    }

    fn title_changed(&mut self, w: &RemoteWindow) {
        let _ = self.proxy.send_event(Command::Title(w.id, shown_title(w)));
    }

    fn present(&mut self, w: &RemoteWindow) {
        if let Some(p) = &w.picture {
            // A predicted scroll takes the rows it uncovers along (a few).
            let scroll = w.scroll_prediction.zip(w.scroll_region()).map(|(offset, region)| {
                let len = i64::from(region.1 - region.0);
                let uncovered = if offset > 0 { len..len + offset } else { offset..0 };
                let rows = uncovered.filter_map(|r| w.remembered_row(r).map(|row| (r, row.to_vec()))).collect();
                Scroll { offset, region, rows }
            });
            let shown = Shown {
                width: p.width,
                height: p.height,
                scale: p.scale,
                pixels: p.pixels.clone(),
                text: w.text_prediction.clone(),
                scroll,
            };
            let _ = self.proxy.send_event(Command::Present(w.id, shown));
        }
    }

    fn accessibility_changed(&mut self, w: &RemoteWindow, update: &A11yUpdate) {
        let _ = self.proxy.send_event(Command::A11y(w.id, update.clone()));
    }

    fn announce(&mut self, w: &RemoteWindow, text: &str, assertive: bool) {
        let _ = self.proxy.send_event(Command::Announce(w.id, text.to_string(), assertive));
    }

    fn app_id_changed(&mut self, w: &RemoteWindow) {
        // winit sets a window's app id only as it's made.
        tracing::debug!(window = w.id, app_id = %w.app_id, "app id changed; the native window keeps its first");
    }

    fn cursor(&mut self, w: &RemoteWindow, cursor: &pw_proto::common::Cursor) {
        let _ = self.proxy.send_event(Command::Cursor(w.id, cursor.clone()));
    }
}

/// A host-made window's title says so, in the title bar and to screen readers
/// (decision 18: apps can't pass for a system prompt).
fn shown_title(w: &RemoteWindow) -> String {
    if w.system { format!("System: {}", w.title) } else { w.title.clone() }
}

/// Runs the event loop on this (the main) thread. `start` gets the presenter
/// and should start the connection on another thread; user input goes to `ui`.
pub fn run(ui: mpsc::UnboundedSender<UiEvent>, start: impl FnOnce(WinitPresenter)) -> Result<(), winit::error::EventLoopError> {
    let event_loop = EventLoop::<Command>::with_user_event().build()?;
    let proxy = event_loop.create_proxy();
    let fonts = echo::Fonts::default();
    start(WinitPresenter { proxy: proxy.clone(), fonts: fonts.clone() });
    let mut app = App {
        fonts,
        ui,
        proxy,
        screen_reader: false,
        context: None,
        windows: HashMap::new(),
        by_remote: BTreeMap::new(),
        modifiers: ModifiersState::empty(),
    };
    event_loop.run_app(&mut app)
}

struct Native {
    remote: WindowId,
    window: Rc<Window>,
    surface: softbuffer::Surface<Rc<Window>, Rc<Window>>,
    /// The picture waiting to be drawn.
    shown: Option<Shown>,
    /// Something has been drawn (else a redraw paints the background).
    drawn: bool,
    title: String,
    /// AccessKit's view of the window, and the tree it serves.
    accesskit: accesskit_winit::Adapter,
    tree: pw_a11y::Tree,
    announcer: a11y::Announcer,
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
    modifiers: ModifiersState,
}

impl App {
    fn send(&self, event: UiEvent) {
        let _ = self.ui.send(event);
    }

    fn add(&mut self, event_loop: &ActiveEventLoop, id: WindowId, title: String, app_id: String, width: u32, height: u32) {
        // Announced again after a reconnect: the window it was stays.
        if let Some(native) = self.by_remote.get(&id).and_then(|n| self.windows.get_mut(n)) {
            native.window.set_title(&title);
            native.title = title;
            native.tree = pw_a11y::Tree::default();
            let _ = native.window.request_inner_size(LogicalSize::new(width, height));
            return;
        }
        // Invisible until AccessKit's adapter is attached (it must come first).
        let attrs =
            Window::default_attributes().with_title(title.clone()).with_inner_size(LogicalSize::new(width, height)).with_visible(false);
        // The app's id, so the local window manager's rules match it as if it ran here.
        #[cfg(all(unix, not(target_vendor = "apple")))]
        let attrs = match app_id.is_empty() {
            true => attrs,
            false => {
                use winit::platform::x11::WindowAttributesExtX11;
                let attrs = WindowAttributesExtX11::with_name(attrs, app_id.clone(), app_id.clone());
                winit::platform::wayland::WindowAttributesExtWayland::with_name(attrs, app_id.clone(), app_id)
            }
        };
        #[cfg(not(all(unix, not(target_vendor = "apple"))))]
        let _ = app_id;
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Rc::new(w),
            Err(e) => return tracing::error!(error = %e, "creating a window"),
        };
        let accesskit = accesskit_winit::Adapter::with_event_loop_proxy(event_loop, &window, self.proxy.clone());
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
        self.by_remote.insert(id, window.id());
        self.windows.insert(
            window.id(),
            Native {
                remote: id,
                window,
                surface,
                shown: None,
                drawn: false,
                title,
                accesskit,
                tree: pw_a11y::Tree::default(),
                announcer: Default::default(),
            },
        );
    }

    fn redraw(native: &mut Native, fonts: &echo::Fonts) {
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
        match &native.shown {
            None => buffer.fill(0x00_30_30_30),
            Some(shown) => {
                // Buffer pixel -> picture pixel: through logical pixels.
                let ratio = shown.scale / native.window.scale_factor();
                let xs: Vec<Option<usize>> =
                    (0..bw).map(|x| Some((x as f64 * ratio) as usize).filter(|&sx| sx < shown.width as usize)).collect();
                let stride = shown.width as usize * 4;
                // A picture row, or (a predicted scroll) the row shifted into its place.
                let source = |sy: usize| -> Option<&[u8]> {
                    let picture = |r: usize| shown.pixels.get(r * stride..(r + 1) * stride);
                    match &shown.scroll {
                        Some(s) if (s.region.0 as usize..s.region.1 as usize).contains(&sy) => {
                            let (r0, r1) = (i64::from(s.region.0), i64::from(s.region.1));
                            let from = sy as i64 + s.offset;
                            if (r0..r1).contains(&from) { picture(from as usize) } else { s.rows.get(&(from - r0)).map(Vec::as_slice) }
                        }
                        _ => picture(sy),
                    }
                };
                for y in 0..bh {
                    let row = &mut buffer[y * bw..][..bw];
                    let sy = (y as f64 * ratio) as usize;
                    let Some(src) = source(sy).filter(|_| sy < shown.height as usize) else {
                        row.fill(0x00_30_30_30);
                        continue;
                    };
                    for (dst, sx) in row.iter_mut().zip(&xs) {
                        *dst = match sx {
                            Some(sx) => u32::from_le_bytes(src[sx * 4..sx * 4 + 4].try_into().expect("4 bytes")) & 0x00ff_ffff,
                            None => 0x00_30_30_30,
                        };
                    }
                }
                if let Some(text) = &shown.text {
                    fonts.draw(&mut buffer, bw, bh, native.window.scale_factor(), text);
                }
            }
        }
        match buffer.present() {
            Ok(()) => {
                native.drawn = true;
                // Let the SDK have the picture back.
                native.shown = None;
            }
            Err(e) => tracing::warn!(error = %e, "presenting"),
        }
    }

    fn modifiers(&self) -> Modifiers {
        let m = self.modifiers;
        let bit = |on: bool, b: u32| if on { b } else { 0 };
        Modifiers(
            bit(m.shift_key(), Modifiers::SHIFT)
                | bit(m.control_key(), Modifiers::CONTROL)
                | bit(m.alt_key(), Modifiers::ALT)
                | bit(m.super_key(), Modifiers::META),
        )
    }

    fn key(&self, window: WindowId, key: WinitKey) {
        let PhysicalKey::Code(code) = key.physical_key else { return };
        let logical = match &key.logical_key {
            Key::Character(s) => s.to_string(),
            Key::Named(n) => format!("{n:?}"),
            _ => "Unidentified".to_string(),
        };
        let pressed = key.state == ElementState::Pressed;
        // winit names its key codes after W3C KeyboardEvent.code, except Super for Meta.
        let code = match format!("{code:?}").as_str() {
            "SuperLeft" => "MetaLeft".to_string(),
            "SuperRight" => "MetaRight".to_string(),
            other => other.to_string(),
        };
        let event = KeyEvent {
            shortcut_key: shortcut_key(&code).unwrap_or_else(|| logical.clone()),
            code,
            key: logical,
            pressed,
            repeat: key.repeat,
            modifiers: self.modifiers(),
            composing: false,
        };
        self.send(UiEvent::Input { window, event: InputEvent::Key(event) });
        if let Some(text) = key.text.filter(|t| pressed && !t.chars().any(char::is_control)) {
            // Revision 0: at the app's current caret (this viewer doesn't mirror the field yet).
            self.send(UiEvent::Input { window, event: InputEvent::Text(pw_proto::common::TextEdit::commit(0, text.to_string())) });
        }
    }
}

/// The key's character in a US (Latin) layout, for shortcuts: "KeyZ" is "z"
/// whatever the user's layout puts there.
fn shortcut_key(code: &str) -> Option<String> {
    let rest = code.strip_prefix("Key").or_else(|| code.strip_prefix("Digit"))?;
    (rest.len() == 1).then(|| rest.to_ascii_lowercase())
}

impl ApplicationHandler<Command> for App {
    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {}

    fn user_event(&mut self, event_loop: &ActiveEventLoop, command: Command) {
        match command {
            Command::Add { id, title, app_id, width, height } => self.add(event_loop, id, title, app_id, width, height),
            Command::Cursor(id, cursor) => {
                let Some(native) = self.by_remote.get(&id).and_then(|n| self.windows.get(n)) else { return };
                let look = cursor::look(&cursor);
                match &look {
                    cursor::Look::Picture { width, height, .. } => tracing::debug!(window = id, width, height, "cursor picture"),
                    other => tracing::debug!(window = id, look = ?other, "cursor"),
                }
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
            Command::Remove(id) => {
                if let Some(native) = self.by_remote.remove(&id) {
                    self.windows.remove(&native);
                }
            }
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
            Command::Announce(id, text, assertive) => {
                if let Some(native) = self.by_remote.get(&id).and_then(|n| self.windows.get_mut(n)) {
                    native.announcer.say(&text, assertive);
                    let (tree, announcer) = (&native.tree, &native.announcer);
                    native.accesskit.update_if_active(|| a11y::announcement(tree, announcer));
                }
            }
            Command::AccessKit(event) => {
                let Some(native) = self.windows.get_mut(&event.window_id) else { return };
                match event.window_event {
                    accesskit_winit::WindowEvent::InitialTreeRequested => {
                        let scale = native.window.scale_factor();
                        let (tree, title, announcer) = (&native.tree, &native.title, &native.announcer);
                        native.accesskit.update_if_active(|| a11y::full(tree, title, announcer, scale));
                        if !self.screen_reader {
                            self.screen_reader = true;
                            self.send(UiEvent::ScreenReader { active: true });
                        }
                    }
                    accesskit_winit::WindowEvent::ActionRequested(request) => {
                        if let Some(action) = a11y::action(&request) {
                            let window = native.remote;
                            self.send(UiEvent::A11yAction { window, action });
                        }
                    }
                    accesskit_winit::WindowEvent::AccessibilityDeactivated => {
                        if self.screen_reader {
                            self.screen_reader = false;
                            self.send(UiEvent::ScreenReader { active: false });
                        }
                    }
                }
            }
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
        let (remote, scale) = (native.remote, native.window.scale_factor());
        let logical = |p: PhysicalPosition<f64>| (p.x / scale, p.y / scale);
        match event {
            WindowEvent::RedrawRequested => Self::redraw(native, &self.fonts),
            WindowEvent::CloseRequested => self.send(UiEvent::Close { window: remote }),
            WindowEvent::Resized(size) => {
                let (w, h) = ((f64::from(size.width) / scale).round() as u32, (f64::from(size.height) / scale).round() as u32);
                if w > 0 && h > 0 {
                    self.send(UiEvent::Resize { window: remote, width: w, height: h });
                }
            }
            WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
            WindowEvent::KeyboardInput { event, .. } => self.key(remote, event),
            WindowEvent::CursorMoved { position, .. } => {
                let (x, y) = logical(position);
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
            _ => {}
        }
    }
}
