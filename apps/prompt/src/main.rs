//! The permission prompt (decision 8, AP drafts 18 and 20): a system client
//! the host runs itself. It also picks windows for screen capture: when an
//! app asks to capture, it lists the session's windows and the user picks
//! one to share, or none (Up and Down choose, Enter shares, Escape doesn't). The host tells it the capability requests waiting for a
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
    A11yAction, A11yNode, A11yNodeChange, A11yProperty, A11yUpdate, Capability, CaptureCandidate, Connection, Event, InputEvent,
    PendingCapability, Window,
};

const W: u32 = 480;
const H: u32 = 230;
/// The picker's height, its rows, and how many show at once.
const PICK_H: u32 = 320;
const ROW_H: i32 = 30;
const ROWS: usize = 6;
/// Capture picks waiting at most (the oldest goes past it).
const PICKS: usize = 16;
/// The picker's list and its rows' first accessibility id.
const LIST: u64 = 5;
const ROW_NODE: u64 = 100;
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
        Capability::Theme => "change your desktop's theme",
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
    height: u32,
}

impl Canvas {
    fn new() -> Self {
        Self::new_sized(H)
    }

    fn new_sized(height: u32) -> Self {
        let mut c = Canvas { pixels: vec![0; (W * height * 4) as usize], height };
        c.fill(0, 0, W as i32, height as i32, BACKGROUND);
        c
    }

    fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, [r, g, b]: [u8; 3]) {
        for row in y.max(0)..(y + h).min(self.height as i32) {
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
                    if a == 0 || px < 0 || py < 0 || px >= W as i32 || py >= self.height as i32 {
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

/// A capture asking which window to share.
#[derive(Clone)]
struct Pick {
    request: u32,
    app_id: String,
    windows: Vec<CaptureCandidate>,
    /// A last row, "Something on the desktop", for an app that can capture
    /// there (a portal backend serving apps outside the host; draft 39).
    desktop: bool,
}

/// The desktop's row: the desktop's own picker follows.
const DESKTOP_ROW: &str = "Something on the desktop (the desktop's own picker)";

impl Pick {
    /// The rows offered: each window, then the desktop's if it's offered.
    fn rows(&self) -> impl Iterator<Item = String> + '_ {
        let windows = self.windows.iter().map(|w| format!("{} ({})", w.title, w.app_id));
        windows.chain(self.desktop.then(|| DESKTOP_ROW.to_string()))
    }

    fn count(&self) -> usize {
        self.windows.len() + usize::from(self.desktop)
    }
}

struct Prompt {
    conn: Connection,
    window: Option<Window>,
    pending: Vec<PendingCapability>,
    /// Bound: PICKS. Captures waiting for the user's pick, and the row chosen.
    picks: Vec<Pick>,
    selected: usize,
    /// The button with focus: false "Don't allow", true "Allow".
    allow_focused: bool,
    pointer: (f64, f64),
    serial: u64,
    regular: Option<fontdue::Font>,
    bold: Option<fontdue::Font>,
}

/// The buttons' rectangles in a window `height` tall: "Don't allow" (or
/// "Don't share"), then "Allow" (or "Share").
fn buttons_at(height: u32) -> [(i32, i32, i32, i32); 2] {
    let y = height as i32 - MARGIN - BUTTON_H;
    let allow_x = W as i32 - MARGIN - BUTTON_W;
    [(allow_x - 12 - BUTTON_W, y, BUTTON_W, BUTTON_H), (allow_x, y, BUTTON_W, BUTTON_H)]
}

fn buttons() -> [(i32, i32, i32, i32); 2] {
    buttons_at(H)
}

/// The picker's row `i` of those shown (x, y, width, height).
fn row(i: usize) -> (i32, i32, i32, i32) {
    (MARGIN, 64 + i as i32 * ROW_H, W as i32 - 2 * MARGIN, ROW_H - 4)
}

impl Prompt {
    /// Its reason, who is asking (draft 26), and a warning when the app id
    /// was allowed for another program: it may be one passing itself off.
    fn details(p: &PendingCapability) -> String {
        let mut d = if p.reason.is_empty() { "It gave no reason.".to_string() } else { format!("Its reason: {}", p.reason) };
        if !p.program.is_empty() {
            d.push_str(&format!(" Program: {}.", p.program));
        }
        if !p.allowed_for.is_empty() {
            d = format!("Careful: {} was allowed for another program ({}). {d}", p.app_id, p.allowed_for);
        }
        d
    }

    /// The question, with what the request covers (draft 25): "claude wants
    /// to type and click for you in org.mozilla.firefox, for 1 h". Allow
    /// grants just that.
    fn question(p: &PendingCapability) -> String {
        let mut q = format!("{} wants to {}", p.app_id, wants(p.capability));
        if !p.scope.apps.is_empty() {
            q.push_str(&format!(" in {}", p.scope.apps.join(", ")));
        }
        let t = p.scope.for_seconds;
        if t > 0 {
            let time = if t.is_multiple_of(3600) {
                format!("{} h", t / 3600)
            } else if t.is_multiple_of(60) {
                format!("{} min", t / 60)
            } else {
                format!("{t} s")
            };
            q.push_str(&format!(", for {time}"));
        }
        q
    }

    /// Shows what waits: a capability request first, else a capture pick;
    /// with nothing waiting, the window closes.
    fn show(&mut self, announce: bool) -> Result<(), pw_libap::Error> {
        if self.pending.is_empty() && !self.picks.is_empty() {
            return self.show_pick(announce);
        }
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
        let reason = Self::details(&p);
        for line in wrap(self.regular.as_ref(), 14.0, &reason, (W as i32 - 2 * MARGIN) as f32, 5) {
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

    /// The oldest capture pick: the windows to share, one chosen.
    fn show_pick(&mut self, announce: bool) -> Result<(), pw_libap::Error> {
        let Some(p) = self.picks.first().cloned() else { return Ok(()) };
        let window = match self.window {
            Some(w) => w,
            None => {
                let w = self.conn.create_window("Share a window?", W, PICK_H)?;
                self.window = Some(w);
                w
            }
        };
        self.selected = self.selected.min(p.count().saturating_sub(1));
        let question = format!("{} wants to capture a window", p.app_id);
        self.conn.set_title(window, &format!("Share a window? {question}"))?;
        let mut c = Canvas::new_sized(PICK_H);
        let font = self.bold.as_ref().or(self.regular.as_ref());
        c.text(font, 18.0, MARGIN, MARGIN + 18, &question, TEXT);
        let hint = if p.count() == 0 { "There's no window to share." } else { "Pick one to share:" };
        c.text(self.regular.as_ref(), 14.0, MARGIN, MARGIN + 38, hint, MUTED);
        let first = self.selected.saturating_sub(ROWS - 1);
        for (i, label) in p.rows().enumerate().skip(first).take(ROWS) {
            let (x, y, rw, rh) = row(i - first);
            c.fill(x, y, rw, rh, if i == self.selected { ALLOW } else { BUTTON });
            c.text(self.regular.as_ref(), 14.0, x + 8, y + 18, &label, TEXT);
        }
        for (i, (label, color)) in [("Don't share", BUTTON), ("Share", ALLOW)].into_iter().enumerate() {
            let (x, by, w, h) = buttons_at(PICK_H)[i];
            c.fill(x, by, w, h, color);
            let width = self.regular.as_ref().map_or(0.0, |f| label.chars().map(|ch| f.metrics(ch, 15.0).advance_width).sum());
            c.text(self.regular.as_ref(), 15.0, x + (w - width as i32) / 2, by + 24, label, TEXT);
        }
        self.conn.commit(window, W, PICK_H, 1.0, &c.pixels, &[], self.serial)?;
        self.conn.a11y_update(window, self.pick_tree(&p, &question, first), self.serial)?;
        if announce {
            self.conn.announce(window, &format!("Screen capture request: {question}"), true)?;
        }
        Ok(())
    }

    /// The picker for screen readers: a dialog with a list of the windows
    /// (each pressable to share it), the desktop's row if offered, and the
    /// two buttons.
    fn pick_tree(&self, p: &Pick, question: &str, first: usize) -> A11yUpdate {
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
        let press = A11yNode::CAN_FOCUS | A11yNode::CAN_CLICK;
        let rows: Vec<u64> = (0..p.count() as u64).map(|i| ROW_NODE + i).collect();
        let mut nodes = vec![
            node(
                DIALOG,
                "AlertDialog",
                &format!("Share a window? {question}"),
                [0.0, 0.0, f64::from(W), f64::from(PICK_H)],
                0,
                0,
                vec![LIST, DENY, GRANT],
            ),
            node(LIST, "List", "Windows", [20.0, 64.0, f64::from(W) - 40.0, f64::from(ROW_H) * ROWS as f64], 0, 0, rows),
        ];
        for (i, label) in p.rows().enumerate() {
            let shown = i >= first && i < first + ROWS;
            let bounds = if shown { rect(row(i - first)) } else { [0.0; 4] };
            let mut states = A11yNode::FOCUSABLE;
            if i == self.selected {
                states |= A11yNode::SELECTED;
            }
            if !shown {
                states |= A11yNode::OFFSCREEN;
            }
            nodes.push(node(ROW_NODE + i as u64, "ListItem", &label, bounds, states, press, vec![]));
        }
        let [deny, share] = buttons_at(PICK_H);
        nodes.push(node(DENY, "Button", "Don't share", rect(deny), A11yNode::FOCUSABLE, press, vec![]));
        nodes.push(node(GRANT, "Button", "Share", rect(share), A11yNode::FOCUSABLE, press, vec![]));
        let focus = if p.count() == 0 { DENY } else { ROW_NODE + self.selected as u64 };
        A11yUpdate { nodes, root: DIALOG, focus, reset: true, ..Default::default() }
    }

    /// Answers the oldest pick: the row chosen (a window, or the desktop's
    /// last), or none.
    fn pick(&mut self, share: Option<usize>) -> Result<(), pw_libap::Error> {
        if self.picks.is_empty() {
            return Ok(());
        }
        let p = self.picks.remove(0);
        if p.desktop && share == Some(p.windows.len()) {
            tracing::info!(app = %p.app_id, "capture picked: the desktop");
            self.conn.capture_picked_desktop(p.request)?;
        } else {
            let window = share.and_then(|i| p.windows.get(i)).map_or(0, |w| w.window);
            tracing::info!(app = %p.app_id, window, "capture picked");
            self.conn.capture_picked(p.request, window)?;
        }
        self.selected = 0;
        self.show(!self.picks.is_empty())
    }

    /// Whether the window shows a pick now (no capability request first).
    fn picking(&self) -> bool {
        self.pending.is_empty() && !self.picks.is_empty()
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
        self.conn.decide_capability_for(&p.app_id, p.capability, granted, &p.scope)
    }

    fn handle(&mut self, event: Event) -> Result<bool, pw_libap::Error> {
        match event {
            Event::Disconnected => return Ok(false),
            Event::CapabilitiesPending(pending) => {
                let new = pending.first() != self.pending.first();
                self.pending = pending;
                self.show(new)?;
            }
            Event::CapturePick { request, app_id, windows, desktop, .. } => {
                if self.picks.len() == PICKS {
                    self.picks.remove(0);
                }
                self.picks.push(Pick { request, app_id, windows, desktop });
                let first = self.picks.len() == 1;
                self.show(first && self.pending.is_empty())?;
            }
            Event::Input { serial, event, .. } if self.picking() => {
                self.serial = serial;
                let count = self.picks[0].count();
                match event {
                    InputEvent::PointerMotion { x, y } => self.pointer = (x, y),
                    InputEvent::PointerButton { button: 0, pressed: true } => {
                        let (px, py) = (self.pointer.0 as i32, self.pointer.1 as i32);
                        let inside = |(x, y, w, h): (i32, i32, i32, i32)| px >= x && px < x + w && py >= y && py < y + h;
                        let [deny, share] = buttons_at(PICK_H);
                        let first = self.selected.saturating_sub(ROWS - 1);
                        if inside(deny) {
                            self.pick(None)?;
                        } else if inside(share) {
                            self.pick(Some(self.selected))?;
                        } else if let Some(i) = (0..ROWS).find(|&i| inside(row(i))).map(|i| first + i).filter(|&i| i < count) {
                            self.selected = i;
                            self.show(false)?;
                        }
                    }
                    InputEvent::Key(k) if k.pressed => match k.code.as_str() {
                        "ArrowDown" if self.selected + 1 < count => {
                            self.selected += 1;
                            self.show(false)?;
                        }
                        "ArrowUp" if self.selected > 0 => {
                            self.selected -= 1;
                            self.show(false)?;
                        }
                        "Enter" | "NumpadEnter" if count > 0 => self.pick(Some(self.selected))?,
                        "Escape" => self.pick(None)?,
                        _ => {}
                    },
                    _ => {}
                }
            }
            Event::A11yAction { action, .. } if self.picking() => match action {
                A11yAction::Click { node: DENY } => self.pick(None)?,
                A11yAction::Click { node: GRANT } => self.pick(Some(self.selected))?,
                A11yAction::Click { node } if node >= ROW_NODE => self.pick(Some((node - ROW_NODE) as usize))?,
                A11yAction::Focus { node } if node >= ROW_NODE => {
                    self.selected = (node - ROW_NODE) as usize;
                    self.show(false)?;
                }
                _ => {}
            },
            Event::CloseRequested { .. } if self.picking() => self.pick(None)?,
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
        picks: Vec::new(),
        selected: 0,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_question_says_what_the_request_covers() {
        let mut p = PendingCapability {
            app_id: "org.waymore.claude".into(),
            capability: Capability::InputInjection,
            reason: String::new(),
            scope: Default::default(),
            program: "/usr/bin/pw-mcp".into(),
            allowed_for: String::new(),
        };
        assert_eq!(Prompt::question(&p), "org.waymore.claude wants to type and click for you");
        p.scope = pw_libap::GrantScope { apps: vec!["org.mozilla.firefox".into()], for_seconds: 3600 };
        assert_eq!(Prompt::question(&p), "org.waymore.claude wants to type and click for you in org.mozilla.firefox, for 1 h");
        assert_eq!(Prompt::details(&p), "It gave no reason. Program: /usr/bin/pw-mcp.");
        p.allowed_for = "/usr/bin/pw-mcp for claude".into();
        assert!(
            Prompt::details(&p).starts_with("Careful: org.waymore.claude was allowed for another program (/usr/bin/pw-mcp for claude).")
        );
    }
}
