//! Remote windows as native windows (winit), drawn on the CPU (softbuffer):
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

use std::{
    collections::{BTreeMap, HashMap},
    num::NonZeroU32,
    rc::Rc,
    sync::Arc,
};

use pw_proto::{
    common::{InputEvent, Key as KeyEvent, Modifiers},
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

/// A picture to show: packed BGRX at `scale` buffer pixels per logical pixel.
struct Shown {
    width: u32,
    height: u32,
    scale: f64,
    pixels: Arc<Vec<u8>>,
}

enum Command {
    Add { id: WindowId, title: String, width: u32, height: u32 },
    Remove(WindowId),
    Title(WindowId, String),
    Present(WindowId, Shown),
    Quit,
}

/// The presenter: posts to the event loop. Cheap to clone.
#[derive(Clone)]
pub struct WinitPresenter {
    proxy: EventLoopProxy<Command>,
}

impl WinitPresenter {
    /// Ends the event loop (the connection ended).
    pub fn quit(&self) {
        let _ = self.proxy.send_event(Command::Quit);
    }
}

impl Presenter for WinitPresenter {
    fn window_added(&mut self, w: &RemoteWindow) {
        let _ = self.proxy.send_event(Command::Add { id: w.id, title: w.title.clone(), width: w.width, height: w.height });
        self.present(w);
    }

    fn window_removed(&mut self, id: WindowId) {
        let _ = self.proxy.send_event(Command::Remove(id));
    }

    fn title_changed(&mut self, w: &RemoteWindow) {
        let _ = self.proxy.send_event(Command::Title(w.id, w.title.clone()));
    }

    fn present(&mut self, w: &RemoteWindow) {
        if let Some(p) = &w.picture {
            let shown = Shown { width: p.width, height: p.height, scale: p.scale, pixels: p.pixels.clone() };
            let _ = self.proxy.send_event(Command::Present(w.id, shown));
        }
    }
}

/// Runs the event loop on this (the main) thread. `start` gets the presenter
/// and should start the connection on another thread; user input goes to `ui`.
pub fn run(ui: mpsc::UnboundedSender<UiEvent>, start: impl FnOnce(WinitPresenter)) -> Result<(), winit::error::EventLoopError> {
    let event_loop = EventLoop::<Command>::with_user_event().build()?;
    start(WinitPresenter { proxy: event_loop.create_proxy() });
    let mut app = App { ui, context: None, windows: HashMap::new(), by_remote: BTreeMap::new(), modifiers: ModifiersState::empty() };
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
}

struct App {
    ui: mpsc::UnboundedSender<UiEvent>,
    context: Option<softbuffer::Context<Rc<Window>>>,
    windows: HashMap<NativeId, Native>,
    by_remote: BTreeMap<WindowId, NativeId>,
    modifiers: ModifiersState,
}

impl App {
    fn send(&self, event: UiEvent) {
        let _ = self.ui.send(event);
    }

    fn add(&mut self, event_loop: &ActiveEventLoop, id: WindowId, title: String, width: u32, height: u32) {
        let attrs = Window::default_attributes().with_title(title).with_inner_size(LogicalSize::new(width, height));
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Rc::new(w),
            Err(e) => return tracing::error!(error = %e, "creating a window"),
        };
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
        self.windows.insert(window.id(), Native { remote: id, window, surface, shown: None, drawn: false });
    }

    fn redraw(native: &mut Native) {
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
                for y in 0..bh {
                    let row = &mut buffer[y * bw..][..bw];
                    let sy = (y as f64 * ratio) as usize;
                    if sy >= shown.height as usize {
                        row.fill(0x00_30_30_30);
                        continue;
                    }
                    let src = &shown.pixels[sy * stride..][..stride];
                    for (dst, sx) in row.iter_mut().zip(&xs) {
                        *dst = match sx {
                            Some(sx) => u32::from_le_bytes(src[sx * 4..sx * 4 + 4].try_into().expect("4 bytes")) & 0x00ff_ffff,
                            None => 0x00_30_30_30,
                        };
                    }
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
        let event = KeyEvent { code, key: logical, pressed, repeat: key.repeat, modifiers: self.modifiers() };
        self.send(UiEvent::Input { window, event: InputEvent::Key(event) });
        if let Some(text) = key.text.filter(|t| pressed && !t.chars().any(char::is_control)) {
            self.send(UiEvent::Input { window, event: InputEvent::Text(text.to_string()) });
        }
    }
}

impl ApplicationHandler<Command> for App {
    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {}

    fn user_event(&mut self, event_loop: &ActiveEventLoop, command: Command) {
        match command {
            Command::Add { id, title, width, height } => self.add(event_loop, id, title, width, height),
            Command::Remove(id) => {
                if let Some(native) = self.by_remote.remove(&id) {
                    self.windows.remove(&native);
                }
            }
            Command::Title(id, title) => {
                if let Some(native) = self.by_remote.get(&id).and_then(|n| self.windows.get(n)) {
                    native.window.set_title(&title);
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
        let (remote, scale) = (native.remote, native.window.scale_factor());
        let logical = |p: PhysicalPosition<f64>| (p.x / scale, p.y / scale);
        match event {
            WindowEvent::RedrawRequested => Self::redraw(native),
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
