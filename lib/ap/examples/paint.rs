//! A native AP app: drag to paint, keys 1-5 pick a colour, C clears, and
//! typed text goes in the title. It draws only after the host says the last
//! frame was taken (FrameDone), sending just the damaged rectangle.
//!
//!     cargo run -p pw-libap --example paint

use pw_libap::{Connection, Event, InputEvent, Rect};

const COLOURS: [[u8; 4]; 5] = [[40, 40, 40, 0], [40, 40, 220, 0], [40, 170, 40, 0], [220, 90, 30, 0], [180, 40, 160, 0]];
const BRUSH: i32 = 5;

struct Canvas {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

impl Canvas {
    fn new(width: u32, height: u32) -> Self {
        let mut c = Self { width, height, pixels: vec![0; (width * height * 4) as usize] };
        c.clear();
        c
    }

    fn clear(&mut self) {
        for y in 0..self.height {
            for x in 0..self.width {
                let i = ((y * self.width + x) * 4) as usize;
                let grid = if x % 40 == 0 || y % 40 == 0 { 225 } else { 245 };
                self.pixels[i..i + 4].copy_from_slice(&[grid, grid, grid, 0]);
            }
        }
    }

    /// Keeps the top-left of the old canvas.
    fn resize(&mut self, width: u32, height: u32) {
        let mut next = Canvas::new(width, height);
        for y in 0..height.min(self.height) {
            let n = (width.min(self.width) * 4) as usize;
            let (src, dst) = (((y * self.width) * 4) as usize, ((y * width) * 4) as usize);
            next.pixels[dst..dst + n].copy_from_slice(&self.pixels[src..src + n]);
        }
        *self = next;
    }

    /// Paints a dot; returns the rectangle it touched.
    fn dot(&mut self, cx: i32, cy: i32, colour: [u8; 4]) -> Option<Rect> {
        let (w, h) = (self.width as i32, self.height as i32);
        let (x0, y0, x1, y1) = ((cx - BRUSH).max(0), (cy - BRUSH).max(0), (cx + BRUSH).min(w - 1), (cy + BRUSH).min(h - 1));
        if x0 > x1 || y0 > y1 {
            return None;
        }
        for y in y0..=y1 {
            for x in x0..=x1 {
                if (x - cx).pow(2) + (y - cy).pow(2) <= BRUSH * BRUSH {
                    let i = ((y * w + x) * 4) as usize;
                    self.pixels[i..i + 4].copy_from_slice(&colour);
                }
            }
        }
        Some(Rect { x: x0 as u32, y: y0 as u32, width: (x1 - x0 + 1) as u32, height: (y1 - y0 + 1) as u32 })
    }

    /// Paints dots along a line.
    fn line(&mut self, from: (f64, f64), to: (f64, f64), colour: [u8; 4]) -> Option<Rect> {
        let steps = ((to.0 - from.0).hypot(to.1 - from.1) / 2.0).ceil().max(1.0) as i32;
        let mut damage: Option<Rect> = None;
        for i in 0..=steps {
            let t = f64::from(i) / f64::from(steps);
            let (x, y) = (from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t);
            if let Some(r) = self.dot(x as i32, y as i32, colour) {
                damage = Some(damage.map_or(r, |d| d.union(r)));
            }
        }
        damage
    }
}

fn main() -> Result<(), pw_libap::Error> {
    let mut conn = Connection::connect("org.post-wayland.Paint")?;
    let window = conn.create_window("Paint", 800, 600)?;
    // Launched by hostrun (or with `hostctl token`): take focus.
    conn.activate_with_startup_token(window)?;
    let mut canvas = Canvas::new(800, 600);
    let (mut colour, mut drawing, mut pointer, mut typed) = (COLOURS[0], false, (0.0, 0.0), String::new());
    let (mut damage, mut waiting, mut serial): (Option<Rect>, bool, u64) = (None, true, 0);
    conn.commit(window, canvas.width, canvas.height, 1.0, &canvas.pixels, &[], 0)?;
    loop {
        match conn.next_event() {
            Event::Disconnected | Event::CloseRequested { .. } => return Ok(()),
            Event::FrameDone { .. } => waiting = false,
            // Paint sends its pixels inline, so the host never holds its memory.
            // Paint uses none of the session's records, menus or clipboard.
            Event::CommitCopied { .. } | Event::A11yAction { .. } | Event::A11yResync { .. } => {}
            Event::Theme(_)
            | Event::AccessibilitySettings(_)
            | Event::KeyboardLayout(_)
            | Event::PopupConfigured { .. }
            | Event::MenuChosen { .. }
            | Event::MenuClosed { .. }
            | Event::PointerConstraintChanged { .. }
            | Event::ClipboardOffered { .. }
            | Event::ClipboardContents { .. }
            | Event::ActivationToken { .. }
            | Event::CapabilityResult { .. }
            | Event::A11yGeometryRequest { .. }
            | Event::Microphone { .. }
            | Event::MicrophoneEnded { .. }
            | Event::CapabilitiesPending(_)
            | Event::ShortcutActivated { .. }
            | Event::ShortcutRefused { .. }
            | Event::CapturePick { .. }
            | Event::CaptureStarted { .. }
            | Event::CaptureFrame { .. }
            | Event::CaptureEnded { .. }
            | Event::DragEntered { .. }
            | Event::DragMotion { .. }
            | Event::DragLeft { .. }
            | Event::Dropped { .. }
            | Event::DragEnded { .. }
            | Event::HostControlReply(_)
            | Event::A11yTreeOf { .. }
            | Event::A11yWatchEnded { .. }
            | Event::NotificationClosed { .. }
            | Event::Seats(_) => {}
            // It offers nothing, so a request is answered empty.
            Event::ClipboardRequest { request, .. } => conn.clipboard_data(request, None)?,
            Event::Configure { width, height, .. } => {
                canvas.resize(width, height);
                damage = Some(Rect { x: 0, y: 0, width, height });
            }
            Event::Input { serial: s, event, .. } => {
                serial = s;
                let touched = match event {
                    InputEvent::PointerButton { button: 0, pressed } => {
                        drawing = pressed;
                        if pressed { canvas.dot(pointer.0 as i32, pointer.1 as i32, colour) } else { None }
                    }
                    InputEvent::PointerMotion { x, y } => {
                        let from = std::mem::replace(&mut pointer, (x, y));
                        if drawing { canvas.line(from, pointer, colour) } else { None }
                    }
                    InputEvent::Key(key) if key.pressed => match key.code.as_str() {
                        "KeyC" if !key.modifiers.contains(pw_libap::Modifiers::CONTROL) => {
                            canvas.clear();
                            Some(Rect { x: 0, y: 0, width: canvas.width, height: canvas.height })
                        }
                        code => {
                            if let Some(n) =
                                code.strip_prefix("Digit").and_then(|d| d.parse::<usize>().ok()).filter(|n| (1..=5).contains(n))
                            {
                                colour = COLOURS[n - 1];
                            }
                            None
                        }
                    },
                    InputEvent::Text(pw_libap::TextEdit::Commit { text, .. }) => {
                        typed.push_str(&text);
                        conn.set_title(window, &format!("Paint: {typed}"))?;
                        None
                    }
                    _ => None,
                };
                if let Some(r) = touched {
                    damage = Some(damage.map_or(r, |d| d.union(r)));
                }
            }
            // Events of drafts after this was written: ignored too.
            _ => {}
        }
        if !waiting && let Some(r) = damage.take() {
            conn.commit(window, canvas.width, canvas.height, 1.0, &canvas.pixels, &[r], serial)?;
            waiting = true;
        }
    }
}
