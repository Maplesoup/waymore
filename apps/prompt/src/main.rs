//! The permission prompt (decision 8, AP draft 18): a system client the host
//! runs itself. The host tells it the capability requests waiting for a
//! decision; it shows the oldest in a window of its own, marked system so
//! viewers can tell no app drew it, and sends the user's decision back.
//!
//! Keyboard: Tab or the arrows move between the buttons ("Don't allow" has
//! focus first), Enter or Space presses one, Escape doesn't allow. The
//! window's accessibility tree is a dialog with its text and two buttons a
//! screen reader can press, and each new request is announced.
//!
//! The host starts it (`pw-host`); it connects to `$POST_WAYLAND_SOCKET`.

use std::time::Duration;

use pw_libap::{
    A11yAction, A11yNode, A11yNodeChange, A11yProperty, A11yUpdate, Capability, Connection, Event, InputEvent, PendingCapability, Window,
};

const W: u32 = 480;
const H: u32 = 170;
const MARGIN: i32 = 20;
const BUTTON_W: i32 = 140;
const BUTTON_H: i32 = 36;
const BACKGROUND: [u8; 3] = [0x2b, 0x2b, 0x2b];
const TEXT: [u8; 3] = [0xf2, 0xf2, 0xf2];
const MUTED: [u8; 3] = [0xb8, 0xb8, 0xb8];
const BUTTON: [u8; 3] = [0x44, 0x44, 0x44];
const ALLOW: [u8; 3] = [0x2f, 0x6f, 0xd0];
const FOCUS: [u8; 3] = [0xff, 0xd0, 0x50];
/// Accessibility node ids: the dialog, its text, and the buttons.
const DIALOG: u64 = 1;
const TEXT_NODE: u64 = 2;
const DENY: u64 = 3;
const GRANT: u64 = 4;

/// What a capability lets an app do, as the question puts it.
fn wants(c: Capability) -> &'static str {
    match c {
        Capability::ScreenCapture => "capture your screen",
        Capability::GlobalShortcut => "listen for keyboard shortcuts everywhere",
        Capability::Notify => "show notifications",
        Capability::FilePick => "open files you pick",
        Capability::InputInjection => "type and click for you",
        Capability::WindowControl => "move and close other windows",
        Capability::AssistiveTechnology => "read and control other apps (assistive technology)",
        Capability::Microphone => "use your microphone",
        Capability::ClipboardHistory => "read your clipboard history",
        Capability::Unspecified => "do something unnamed",
    }
}

/// A font fontconfig picks for `pattern`.
fn font(pattern: &str) -> Option<fontdue::Font> {
    let out = std::process::Command::new("fc-match").args(["-f", "%{file}", pattern]).output().ok()?;
    let bytes = std::fs::read(String::from_utf8(out.stdout).ok()?).ok()?;
    fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default()).ok()
}

/// A BGRX picture being drawn.
struct Canvas {
    pixels: Vec<u8>,
}

impl Canvas {
    fn new() -> Self {
        let mut c = Canvas { pixels: vec![0; (W * H * 4) as usize] };
        c.fill(0, 0, W as i32, H as i32, BACKGROUND);
        c
    }

    fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, [r, g, b]: [u8; 3]) {
        for row in y.max(0)..(y + h).min(H as i32) {
            for col in x.max(0)..(x + w).min(W as i32) {
                let i = ((row as u32 * W + col as u32) * 4) as usize;
                self.pixels[i..i + 4].copy_from_slice(&[b, g, r, 0xff]);
            }
        }
    }

    fn outline(&mut self, x: i32, y: i32, w: i32, h: i32, color: [u8; 3]) {
        for t in 0..2 {
            self.fill(x - t - 1, y - t - 1, w + 2 * t + 2, 1, color);
            self.fill(x - t - 1, y + h + t, w + 2 * t + 2, 1, color);
            self.fill(x - t - 1, y - t - 1, 1, h + 2 * t + 2, color);
            self.fill(x + w + t, y - t - 1, 1, h + 2 * t + 2, color);
        }
    }

    /// Text from (x, baseline), blended over what's there; returns its width.
    fn text(&mut self, font: Option<&fontdue::Font>, size: f32, x: i32, baseline: i32, text: &str, [r, g, b]: [u8; 3]) -> i32 {
        let Some(font) = font else { return 0 };
        let mut pen = x as f32;
        for ch in text.chars() {
            let (m, coverage) = font.rasterize(ch, size);
            let (left, top) = (pen as i32 + m.xmin, baseline - m.height as i32 - m.ymin);
            for gy in 0..m.height {
                for gx in 0..m.width {
                    let a = u32::from(coverage[gy * m.width + gx]);
                    let (px, py) = (left + gx as i32, top + gy as i32);
                    if a == 0 || px < 0 || py < 0 || px >= W as i32 || py >= H as i32 {
                        continue;
                    }
                    let i = ((py as u32 * W + px as u32) * 4) as usize;
                    for (k, c) in [b, g, r].into_iter().enumerate() {
                        self.pixels[i + k] = ((u32::from(c) * a + u32::from(self.pixels[i + k]) * (255 - a)) / 255) as u8;
                    }
                }
            }
            pen += m.advance_width;
        }
        (pen - x as f32) as i32
    }
}

/// Words that fit `width` pixels per line, at most `lines` lines.
fn wrap(font: Option<&fontdue::Font>, size: f32, text: &str, width: f32, lines: usize) -> Vec<String> {
    let Some(font) = font else { return vec![text.to_string()] };
    let measure = |s: &str| s.chars().map(|c| font.metrics(c, size).advance_width).sum::<f32>();
    let mut out: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        match out.last_mut() {
            Some(line) if measure(&format!("{line} {word}")) <= width => {
                line.push(' ');
                line.push_str(word);
            }
            _ => out.push(word.to_string()),
        }
    }
    if out.len() > lines {
        out.truncate(lines);
        if let Some(last) = out.last_mut() {
            last.push('…');
        }
    }
    out
}

struct Prompt {
    conn: Connection,
    window: Option<Window>,
    pending: Vec<PendingCapability>,
    /// The button with focus: false "Don't allow", true "Allow".
    allow_focused: bool,
    pointer: (f64, f64),
    serial: u64,
    regular: Option<fontdue::Font>,
    bold: Option<fontdue::Font>,
}

/// The buttons' rectangles: "Don't allow", then "Allow".
fn buttons() -> [(i32, i32, i32, i32); 2] {
    let y = H as i32 - MARGIN - BUTTON_H;
    let allow_x = W as i32 - MARGIN - BUTTON_W;
    [(allow_x - 12 - BUTTON_W, y, BUTTON_W, BUTTON_H), (allow_x, y, BUTTON_W, BUTTON_H)]
}

impl Prompt {
    fn question(p: &PendingCapability) -> String {
        format!("{} wants to {}", p.app_id, wants(p.capability))
    }

    /// Shows the oldest request (opening the window), or closes the window.
    fn show(&mut self, announce: bool) -> Result<(), pw_libap::Error> {
        let Some(p) = self.pending.first().cloned() else {
            if let Some(w) = self.window.take() {
                self.conn.destroy_window(w)?;
            }
            return Ok(());
        };
        let window = match self.window {
            Some(w) => w,
            None => {
                let w = self.conn.create_window("Allow?", W, H)?;
                self.window = Some(w);
                self.allow_focused = false;
                w
            }
        };
        let question = Self::question(&p);
        self.conn.set_title(window, &format!("Allow? {question}"))?;
        let mut c = Canvas::new();
        let mut y = MARGIN + 18;
        for line in wrap(self.bold.as_ref().or(self.regular.as_ref()), 18.0, &question, (W as i32 - 2 * MARGIN) as f32, 2) {
            c.text(self.bold.as_ref().or(self.regular.as_ref()), 18.0, MARGIN, y, &line, TEXT);
            y += 24;
        }
        let reason = if p.reason.is_empty() { "It gave no reason.".to_string() } else { format!("Its reason: {}", p.reason) };
        for line in wrap(self.regular.as_ref(), 14.0, &reason, (W as i32 - 2 * MARGIN) as f32, 2) {
            c.text(self.regular.as_ref(), 14.0, MARGIN, y, &line, MUTED);
            y += 19;
        }
        if self.pending.len() > 1 {
            c.text(self.regular.as_ref(), 12.0, MARGIN, H as i32 - MARGIN - 12, &format!("{} more waiting", self.pending.len() - 1), MUTED);
        }
        for (i, (label, color)) in [("Don't allow", BUTTON), ("Allow", ALLOW)].into_iter().enumerate() {
            let (x, by, w, h) = buttons()[i];
            c.fill(x, by, w, h, color);
            let width = self.regular.as_ref().map_or(0.0, |f| label.chars().map(|ch| f.metrics(ch, 15.0).advance_width).sum());
            c.text(self.regular.as_ref(), 15.0, x + (w - width as i32) / 2, by + 24, label, TEXT);
            if (i == 1) == self.allow_focused {
                c.outline(x, by, w, h, FOCUS);
            }
        }
        self.conn.commit(window, W, H, 1.0, &c.pixels, &[], self.serial)?;
        self.conn.a11y_update(window, self.tree(&question, &reason), self.serial)?;
        if announce {
            self.conn.announce(window, &format!("Permission request: {question}"), true)?;
        }
        Ok(())
    }

    /// The dialog for screen readers: its question, reason and buttons.
    fn tree(&self, question: &str, reason: &str) -> A11yUpdate {
        let node = |id, role: &str, label: &str, bounds: [f64; 4], states, actions, children: Vec<u64>| A11yNodeChange {
            id,
            set: vec![
                A11yProperty::Role(role.into()),
                A11yProperty::Label(label.into()),
                A11yProperty::Bounds(bounds),
                A11yProperty::States(states),
                A11yProperty::Actions(actions),
                A11yProperty::Children(children),
            ],
            cleared: Vec::new(),
        };
        let rect = |(x, y, w, h): (i32, i32, i32, i32)| [f64::from(x), f64::from(y), f64::from(w), f64::from(h)];
        let [deny, allow] = buttons();
        let button = A11yNode::CAN_FOCUS | A11yNode::CAN_CLICK;
        A11yUpdate {
            nodes: vec![
                node(
                    DIALOG,
                    "AlertDialog",
                    &format!("Allow? {question}"),
                    [0.0, 0.0, f64::from(W), f64::from(H)],
                    0,
                    0,
                    vec![TEXT_NODE, DENY, GRANT],
                ),
                node(TEXT_NODE, "Label", &format!("{question}. {reason}"), [20.0, 20.0, f64::from(W) - 40.0, 80.0], 0, 0, vec![]),
                node(DENY, "Button", "Don't allow", rect(deny), A11yNode::FOCUSABLE, button, vec![]),
                node(GRANT, "Button", "Allow", rect(allow), A11yNode::FOCUSABLE, button, vec![]),
            ],
            root: DIALOG,
            focus: if self.allow_focused { GRANT } else { DENY },
            reset: true,
            ..Default::default()
        }
    }

    fn decide(&mut self, granted: bool) -> Result<(), pw_libap::Error> {
        let Some(p) = self.pending.first() else { return Ok(()) };
        tracing::info!(app = %p.app_id, capability = ?p.capability, granted, "decided");
        self.conn.decide_capability(&p.app_id, p.capability, granted)
    }

    fn handle(&mut self, event: Event) -> Result<bool, pw_libap::Error> {
        match event {
            Event::Disconnected => return Ok(false),
            Event::CapabilitiesPending(pending) => {
                let new = pending.first() != self.pending.first();
                self.pending = pending;
                self.show(new)?;
            }
            Event::Input { serial, event, .. } => {
                self.serial = serial;
                match event {
                    InputEvent::PointerMotion { x, y } => self.pointer = (x, y),
                    InputEvent::PointerButton { button: 0, pressed: true } => {
                        let (px, py) = (self.pointer.0 as i32, self.pointer.1 as i32);
                        for (i, (x, y, w, h)) in buttons().into_iter().enumerate() {
                            if px >= x && px < x + w && py >= y && py < y + h {
                                self.decide(i == 1)?;
                            }
                        }
                    }
                    InputEvent::Key(k) if k.pressed => match k.code.as_str() {
                        "Tab" | "ArrowLeft" | "ArrowRight" => {
                            self.allow_focused = !self.allow_focused;
                            self.show(false)?;
                        }
                        "Enter" | "NumpadEnter" | "Space" => self.decide(self.allow_focused)?,
                        "Escape" => self.decide(false)?,
                        _ => {}
                    },
                    _ => {}
                }
            }
            Event::A11yAction { action, .. } => match action {
                A11yAction::Click { node: DENY } => self.decide(false)?,
                A11yAction::Click { node: GRANT } => self.decide(true)?,
                A11yAction::Focus { node } if node == DENY || node == GRANT => {
                    self.allow_focused = node == GRANT;
                    self.show(false)?;
                }
                _ => {}
            },
            // Closing the prompt doesn't allow.
            Event::CloseRequested { .. } => self.decide(false)?,
            _ => {}
        }
        Ok(true)
    }
}

fn main() -> Result<(), pw_libap::Error> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    // Run by the host: wait until it has registered this process as its own.
    if std::env::var_os("PW_SYSTEM_CLIENT").is_some() {
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
    }
    let conn = Connection::connect("host.prompt")?;
    let mut prompt = Prompt {
        conn,
        window: None,
        pending: Vec::new(),
        allow_focused: false,
        pointer: (0.0, 0.0),
        serial: 0,
        regular: font("sans"),
        bold: font("sans:bold"),
    };
    if prompt.regular.is_none() {
        tracing::warn!("no font from fontconfig: the prompt shows its buttons without words (its accessibility tree has them)");
    }
    loop {
        let Some(event) = prompt.conn.wait_event(Duration::from_secs(60)) else { continue };
        if !prompt.handle(event)? {
            tracing::info!("the host went away");
            return Ok(());
        }
    }
}
