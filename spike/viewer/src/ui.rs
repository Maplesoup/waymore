//! Windowed viewer: one native window per remote window, drawn with softbuffer.
//! Closing any window ends the viewer; the apps keep running on the host.

use std::{collections::HashMap, num::NonZeroU32, rc::Rc};

use spike_proto::{HostMsg, ViewerMsg, WindowId};
use tracing::{error, warn};
use winit::{
    application::ApplicationHandler,
    dpi::PhysicalSize,
    event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent},
    event_loop::{ActiveEventLoop, OwnedDisplayHandle},
    platform::{scancode::PhysicalKeyExtScancode, wayland::WindowAttributesExtWayland},
    window::{CursorIcon, Window, WindowId as WinitId},
};

use crate::net::{InputSender, UiEvent};

struct RemoteWindow {
    window: Rc<Window>,
    surface: softbuffer::Surface<OwnedDisplayHandle, Rc<Window>>,
    /// Latest decoded frame: (width, height, BGRX).
    frame: Option<(u32, u32, Vec<u8>)>,
}

impl RemoteWindow {
    fn redraw(&mut self) {
        let size = self.window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else { return };
        if let Err(e) = self.surface.resize(w, h) {
            return warn!("surface resize: {e}");
        }
        let Ok(mut buffer) = self.surface.buffer_mut() else { return };
        let (bw, bh) = (size.width as usize, size.height as usize);
        // The host frame may lag a resize by a frame or two: blit top-left,
        // clipped, and clear only the uncovered margins.
        let (fw, fh) = self.frame.as_ref().map_or((0, 0), |(fw, fh, _)| (*fw as usize, *fh as usize));
        let (cw, ch) = (fw.min(bw), fh.min(bh));
        for row in 0..bh {
            let dst = &mut buffer[row * bw..][..bw];
            if let (true, Some((_, _, bgrx))) = (row < ch, &self.frame) {
                let src = &bgrx[row * fw * 4..][..cw * 4];
                for (d, p) in dst[..cw].iter_mut().zip(src.chunks_exact(4)) {
                    *d = u32::from_le_bytes([p[0], p[1], p[2], 0]);
                }
                dst[cw..].fill(0);
            } else {
                dst.fill(0);
            }
        }
        let _ = buffer.present();
    }
}

pub struct Ui {
    input: InputSender,
    context: Option<softbuffer::Context<OwnedDisplayHandle>>,
    windows: HashMap<WindowId, RemoteWindow>,
    /// Blind A/B mode: windows look like local ones (this app id, plain titles,
    /// a text cursor), so only latency can tell them apart.
    blind_app_id: Option<String>,
}

/// Modifier keys draw nothing, so timing them would only measure until the
/// next key that does.
const MODIFIERS: [u32; 9] = [29, 97, 42, 54, 56, 100, 125, 126, 58];

impl Ui {
    pub fn new(input: InputSender, blind_app_id: Option<String>) -> Self {
        Self { input, context: None, windows: HashMap::new(), blind_app_id }
    }

    fn send(&self, msg: ViewerMsg) {
        self.input.send(msg);
    }

    fn title(&self, id: WindowId, title: &str) -> String {
        if self.blind_app_id.is_some() { title.to_owned() } else { display_title(id, title) }
    }

    fn remote_id(&self, winit_id: WinitId) -> Option<WindowId> {
        self.windows.iter().find(|(_, rw)| rw.window.id() == winit_id).map(|(id, _)| *id)
    }

    fn open(&mut self, event_loop: &ActiveEventLoop, id: WindowId, title: &str) {
        let blind = self.blind_app_id.is_some();
        let title = self.title(id, title);
        let app_id = self.blind_app_id.clone();
        let context = self
            .context
            .get_or_insert_with(|| softbuffer::Context::new(event_loop.owned_display_handle()).expect("softbuffer context"));
        let mut attrs = Window::default_attributes()
            .with_title(title)
            .with_inner_size(PhysicalSize::new(1280, 800));
        if let Some(app_id) = app_id {
            attrs = attrs.with_name(app_id, "");
        }
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Rc::new(w),
            Err(e) => return error!("create window: {e}"),
        };
        if blind {
            // The spike doesn't forward cursor shapes; the blind tasks are all terminals.
            window.set_cursor(CursorIcon::Text);
        }
        let surface = softbuffer::Surface::new(context, window.clone()).expect("softbuffer surface");
        self.windows.insert(id, RemoteWindow { window, surface, frame: None });
    }
}

fn display_title(id: WindowId, title: &str) -> String {
    if title.is_empty() { format!("[remote {id}]") } else { format!("{title} [remote]") }
}

impl ApplicationHandler<UiEvent> for Ui {
    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {}

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UiEvent) {
        match event {
            UiEvent::Host(HostMsg::WindowNew { id, title, .. }) => self.open(event_loop, id, &title),
            UiEvent::Host(HostMsg::WindowTitle { id, title }) => {
                if let Some(rw) = self.windows.get(&id) {
                    rw.window.set_title(&self.title(id, &title));
                }
            }
            UiEvent::Host(HostMsg::WindowClosed { id }) => {
                self.windows.remove(&id);
            }
            UiEvent::Frame { id, width, height, bgrx } => {
                if let Some(rw) = self.windows.get_mut(&id) {
                    rw.frame = Some((width, height, bgrx));
                    rw.window.request_redraw();
                }
            }
            UiEvent::Quit => event_loop.exit(),
            UiEvent::Disconnected(reason) => {
                error!("disconnected: {reason}");
                event_loop.exit();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, winit_id: WinitId, event: WindowEvent) {
        let Some(id) = self.remote_id(winit_id) else { return };
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::RedrawRequested => {
                if let Some(rw) = self.windows.get_mut(&id) {
                    rw.redraw();
                }
            }
            // Spike: physical pixels map 1:1 to the host's scale-1 output.
            WindowEvent::Resized(size) if size.width > 0 && size.height > 0 => {
                self.send(ViewerMsg::Resize { window: id, width: size.width, height: size.height });
            }
            WindowEvent::Focused(true) => self.send(ViewerMsg::Focus { window: id }),
            WindowEvent::KeyboardInput { event, .. } if !event.repeat => {
                // The app does its own key repeat, so only real presses are forwarded.
                if let Some(evdev) = event.physical_key.to_scancode() {
                    let msg = ViewerMsg::Key { window: id, evdev, pressed: event.state.is_pressed() };
                    // Time presses that draw something: from here to the frame that shows them.
                    if event.state.is_pressed() && !MODIFIERS.contains(&evdev) {
                        self.input.send_timed(id, msg);
                    } else {
                        self.send(msg);
                    }
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.send(ViewerMsg::PointerMove { window: id, x: position.x, y: position.y });
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let button = match button {
                    MouseButton::Left => 0x110,
                    MouseButton::Right => 0x111,
                    MouseButton::Middle => 0x112,
                    MouseButton::Forward => 0x115,
                    MouseButton::Back => 0x116,
                    MouseButton::Other(_) => return,
                };
                self.send(ViewerMsg::PointerButton { window: id, button, pressed: state == ElementState::Pressed });
            }
            WindowEvent::MouseWheel { delta, .. } => {
                // Wayland axis values are positive downwards, winit's line deltas upwards.
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (-x as f64 * 15.0, -y as f64 * 15.0),
                    MouseScrollDelta::PixelDelta(p) => (-p.x, -p.y),
                };
                self.input.send_timed(id, ViewerMsg::Scroll { window: id, dx, dy });
            }
            _ => {}
        }
    }
}
