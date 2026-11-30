//! Windowed viewer: one native window per remote window, drawn with softbuffer.
//! Closing any window ends the viewer; the apps keep running on the host.

use std::{
    collections::{HashMap, VecDeque},
    num::NonZeroU32,
    rc::Rc,
    sync::Arc,
};

use spike_proto::{HostMsg, ViewerMsg, WindowId};
use tracing::{error, warn};
use winit::{
    application::ApplicationHandler,
    dpi::PhysicalSize,
    event::{ElementState, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent},
    keyboard::ModifiersState,
    event_loop::{ActiveEventLoop, OwnedDisplayHandle},
    platform::{scancode::PhysicalKeyExtScancode, wayland::WindowAttributesExtWayland},
    window::{Window, WindowId as WinitId},
};

pub use winit::window::CursorIcon;

use crate::{
    echo::{Glyphs, Style, refine},
    latest::{LatestFrames, PendingFrame},
    net::{InputSender, UiEvent},
    predict::{Edit, Predictor, RowCache, ScrollMode, ScrollPredictor},
};

struct RemoteWindow {
    window: Rc<Window>,
    surface: softbuffer::Surface<OwnedDisplayHandle, Rc<Window>>,
    /// Latest decoded frame: (width, height, BGRX).
    frame: Option<(u32, u32, Vec<u8>)>,
    /// Predictive echo: carets waiting for the frame that shows them, the
    /// predictor, and the colours of the latest refined caret.
    carets: VecDeque<(u64, Option<(i32, i32, i32, i32)>)>,
    predictor: Predictor,
    style: Option<Style>,
    scroll: ScrollPredictor,
    /// How this window's scrolling is predicted, and rows remembered for it.
    mode: ScrollMode,
    rows: RowCache,
    /// Nothing is presented until a frame fits the window (or a second has
    /// passed): on Wayland a window appears with its first buffer, so it then
    /// appears once, filled, like a local app does, instead of showing the
    /// app's start-up size with black around it until the resize round trip.
    presented: bool,
    opened: std::time::Instant,
}

impl RemoteWindow {
    /// Applies the carets this frame (input `seq`) reflects, snapped to the
    /// cursor block the frame shows.
    fn frame_shown(&mut self, seq: u64) {
        while let Some(&(caret_seq, rect)) = self.carets.front()
            && caret_seq <= seq
        {
            self.carets.pop_front();
            let refined = match (rect, &self.frame) {
                (Some(rect), Some((w, h, bgrx))) => refine((*w, *h, bgrx), rect, caret_seq),
                _ => None,
            };
            self.style = refined.map(|(_, style)| style);
            self.predictor.caret(refined.map(|(caret, _)| caret));
        }
    }

    fn redraw(&mut self, glyphs: Option<&mut Glyphs>) {
        // Predictive scrolling: show the frame shifted by the scroll still in flight.
        let predicting = glyphs.is_some() && self.mode != ScrollMode::None;
        let shift = if predicting { self.rows.clamp(self.scroll.offset().unwrap_or(0) as i64) } else { 0 } as isize;
        let size = self.window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else { return };
        if let Err(e) = self.surface.resize(w, h) {
            return warn!("surface resize: {e}");
        }
        let (bw, bh) = (size.width as usize, size.height as usize);
        if !self.presented {
            // Within a few pixels: sizes round through logical pixels at fractional scales.
            let fits = self.frame.as_ref().is_some_and(|(fw, fh, _)| (*fw as i64 - bw as i64).abs() <= 2 && (*fh as i64 - bh as i64).abs() <= 2);
            if !fits && self.opened.elapsed() < std::time::Duration::from_secs(1) {
                return;
            }
            self.presented = true;
            // Measured by the blind A/B harness, to time local windows the same.
            let ms = crate::STARTED.get().map_or(0, |t| t.elapsed().as_millis() as u64);
            tracing::info!("window presented {ms} ms after start");
        }
        let Ok(mut buffer) = self.surface.buffer_mut() else { return };
        // The host frame may lag a resize by a frame or two: blit top-left,
        // clipped, and clear only the uncovered margins.
        let (fw, fh) = self.frame.as_ref().map_or((0, 0), |(fw, fh, _)| (*fw as usize, *fh as usize));
        let (cw, ch) = (fw.min(bw), fh.min(bh));
        // Rows a predicted scroll uncovers get the background (sampled at the
        // right edge, mid-height) until the real frame fills them in.
        let fill = match (&self.frame, shift) {
            (Some((_, _, bgrx)), s) if s != 0 && fw > 0 => {
                let i = ((fh / 2) * fw + fw - 1) * 4;
                u32::from_le_bytes([bgrx[i], bgrx[i + 1], bgrx[i + 2], 0])
            }
            _ => 0,
        };
        // Only the scrolling region moves; fixed rows (a prompt, a status bar) stay put.
        let (r0, r1) = self.rows.region().map_or((0, 0), |(a, b)| (a as isize, b as isize));
        for row in 0..bh {
            let dst = &mut buffer[row * bw..][..bw];
            let in_region = (r0..r1).contains(&(row as isize));
            let src_row = if in_region { row as isize + shift } else { row as isize };
            if in_region && shift != 0 && row < ch && !(r0..r1).contains(&src_row) {
                // Clamping means this row was seen before; background only as a fallback.
                match self.rows.row((src_row - r0) as i64) {
                    Some(remembered) if remembered.len() >= cw => dst[..cw].copy_from_slice(&remembered[..cw]),
                    _ => dst[..cw].fill(fill),
                }
                dst[cw..].fill(0);
                continue;
            }
            let src_row = src_row as usize;
            if let (true, Some((_, _, bgrx))) = (row < ch, &self.frame) {
                let src = &bgrx[src_row * fw * 4..][..cw * 4];
                for (d, p) in dst[..cw].iter_mut().zip(src.chunks_exact(4)) {
                    *d = u32::from_le_bytes([p[0], p[1], p[2], 0]);
                }
                dst[cw..].fill(0);
            } else {
                dst.fill(0);
            }
        }
        if let (Some(glyphs), Some(style), 0) = (glyphs, self.style, shift)
            && let Some(overlay) = self.predictor.overlay(cw as i32)
        {
            glyphs.draw(&mut buffer, bw, &overlay, style);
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
    /// Scroll prediction per app id, and for apps not listed.
    scroll_modes: HashMap<String, ScrollMode>,
    scroll_default: ScrollMode,
    /// The pointer shown over windows in blind mode (the spike doesn't forward
    /// apps' cursor shapes): a text cursor for terminals, the arrow otherwise.
    blind_cursor: CursorIcon,
    /// Predictive echo, when enabled: the app's font.
    glyphs: Option<Glyphs>,
    modifiers: ModifiersState,
    /// Decoded frames waiting to be shown, newest per window.
    frames: Arc<LatestFrames>,
}

/// Modifier keys draw nothing, so timing them would only measure until the
/// next key that does.
const MODIFIERS: [u32; 9] = [29, 97, 42, 54, 56, 100, 125, 126, 58];

impl Ui {
    pub fn new(
        input: InputSender,
        blind_app_id: Option<String>,
        blind_cursor: CursorIcon,
        glyphs: Option<Glyphs>,
        scroll_modes: HashMap<String, ScrollMode>,
        scroll_default: ScrollMode,
        frames: Arc<LatestFrames>,
    ) -> Self {
        Self {
            input,
            context: None,
            windows: HashMap::new(),
            scroll_modes,
            scroll_default,
            blind_app_id,
            blind_cursor,
            glyphs,
            modifiers: ModifiersState::empty(),
            frames,
        }
    }

    /// Predictions confirmed and missed, over all windows.
    pub fn prediction_summary(&self) -> Option<String> {
        self.glyphs.as_ref()?;
        let sum = |f: fn(&RemoteWindow) -> u64| self.windows.values().map(f).sum::<u64>();
        Some(format!(
            "{} keystrokes confirmed, {} keystrokes mispredicted; {} scrolls confirmed, {} scrolls mispredicted; {} remembered rows matched, {} differed",
            sum(|w| w.predictor.confirmed),
            sum(|w| w.predictor.mispredicted),
            sum(|w| w.scroll.confirmed),
            sum(|w| w.scroll.mispredicted),
            sum(|w| w.rows.matched),
            sum(|w| w.rows.mismatched),
        ))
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

    fn open(&mut self, event_loop: &ActiveEventLoop, id: WindowId, title: &str, app_id: &str) {
        let mode = self.scroll_modes.get(app_id).copied().unwrap_or(self.scroll_default);
        tracing::info!(id, app_id, ?mode, "scroll prediction");
        let blind = self.blind_app_id.is_some().then_some(self.blind_cursor);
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
        if let Some(cursor) = blind {
            window.set_cursor(cursor);
        }
        let surface = softbuffer::Surface::new(context, window.clone()).expect("softbuffer surface");
        let rw = RemoteWindow {
            window,
            surface,
            frame: None,
            carets: VecDeque::new(),
            predictor: Predictor::default(),
            style: None,
            scroll: ScrollPredictor::default(),
            mode,
            rows: RowCache::default(),
            presented: false,
            opened: std::time::Instant::now(),
        };
        self.windows.insert(id, rw);
    }
}

/// What a key press will do to the text at the caret, if it can be predicted:
/// a printable character, or Backspace. Anything else (Enter, arrows, Tab,
/// shortcuts) is None and suspends prediction until its effect is seen.
fn predictable(event: &KeyEvent, evdev: u32, modifiers: ModifiersState) -> Option<Edit> {
    const KEY_BACKSPACE: u32 = 14;
    if modifiers.control_key() || modifiers.alt_key() || modifiers.super_key() {
        return None;
    }
    if evdev == KEY_BACKSPACE {
        return Some(Edit::Backspace);
    }
    let mut chars = event.text.as_deref()?.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if !c.is_control() => Some(Edit::Insert(c)),
        _ => None,
    }
}

fn display_title(id: WindowId, title: &str) -> String {
    if title.is_empty() { format!("[remote {id}]") } else { format!("{title} [remote]") }
}

impl ApplicationHandler<UiEvent> for Ui {
    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {}

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UiEvent) {
        match event {
            UiEvent::Host(HostMsg::WindowNew { id, title, app_id }) => self.open(event_loop, id, &title, &app_id),
            UiEvent::Host(HostMsg::WindowTitle { id, title }) => {
                if let Some(rw) = self.windows.get(&id) {
                    rw.window.set_title(&self.title(id, &title));
                }
            }
            UiEvent::Host(HostMsg::WindowClosed { id }) => {
                self.windows.remove(&id);
            }
            UiEvent::Frame { id } => {
                let Some(PendingFrame { width, height, bgrx, input_seq, shift }) = self.frames.take(id) else { return };
                if let Some(rw) = self.windows.get_mut(&id) {
                    // Remembered rows only matter when predicting scrolls.
                    if self.glyphs.is_some() && rw.mode != ScrollMode::None {
                        let previous = rw.frame.as_ref().map(|(_, _, p)| p.as_slice());
                        rw.rows.frame(previous, &bgrx, width as usize, height as usize, shift);
                    }
                    rw.frame = Some((width, height, bgrx));
                    rw.frame_shown(input_seq);
                    rw.scroll.frame(input_seq, shift);
                    rw.window.request_redraw();
                }
            }
            UiEvent::Host(HostMsg::Caret { window, rect, input_seq }) => {
                if let Some(rw) = self.windows.get_mut(&window) {
                    rw.carets.push_back((input_seq, rect));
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
                    rw.redraw(self.glyphs.as_mut());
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
                        let seq = self.input.send_timed(id, msg);
                        if self.glyphs.is_some()
                            && let Some(rw) = self.windows.get_mut(&id)
                        {
                            rw.predictor.key(seq, predictable(&event, evdev, self.modifiers));
                            rw.window.request_redraw();
                        }
                    } else {
                        self.send(msg);
                    }
                }
            }
            WindowEvent::ModifiersChanged(modifiers) => self.modifiers = modifiers.state(),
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
                let seq = self.input.send_timed(id, ViewerMsg::Scroll { window: id, dx, dy });
                if self.glyphs.is_some()
                    && let Some(rw) = self.windows.get_mut(&id)
                    && rw.mode != ScrollMode::None
                {
                    rw.scroll.wheel(seq, dy);
                    rw.window.request_redraw();
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    /// The windowed viewer's per-frame CPU conversion (BGRX to the softbuffer's
    /// XRGB words), at 1920x1200 and 3840x2160:
    /// cargo test --release -p spike-viewer blit_cost -- --ignored --nocapture
    #[test]
    #[ignore]
    fn blit_cost() {
        for (w, h) in [(1920usize, 1200usize), (3840, 2160)] {
            let frame = vec![0x40u8; w * h * 4];
            let mut buffer = vec![0u32; w * h];
            let runs = 30;
            let started = std::time::Instant::now();
            for _ in 0..runs {
                for row in 0..h {
                    let dst = &mut buffer[row * w..][..w];
                    let src = &frame[row * w * 4..][..w * 4];
                    for (d, p) in dst.iter_mut().zip(src.chunks_exact(4)) {
                        *d = u32::from_le_bytes([p[0], p[1], p[2], 0]);
                    }
                }
                std::hint::black_box(&buffer);
            }
            println!("{w}x{h}: {:.2} ms per frame", started.elapsed().as_secs_f64() * 1000.0 / runs as f64);
        }
    }
}
