//! Input aids (decision 18: they live once, in the viewer SDK): the
//! accessibility settings record's sticky, slow and bounce keys, mouse keys
//! and dwell click, applied to a viewer's input before it goes to the host.
//! Every viewer gets them without platform support, and they work the same
//! everywhere.
//!
//! Pure: events come in with the time (milliseconds, any origin) and the
//! events to send go out; [`InputAids::deadline`] says when
//! [`InputAids::tick`] is next due (slow keys accepted, mouse keys moving,
//! a dwell click).
//!
//! In order, each a stage the next sees the output of:
//! - **Bounce keys:** a key pressed again within `bounce_keys_ms` of its
//!   release is ignored, press and release.
//! - **Slow keys:** a press counts once the key has been held
//!   `slow_keys_ms`; released sooner, it's dropped.
//! - **Mouse keys:** the numeric keypad moves the pointer (1 to 9 but 5, by
//!   direction, faster the longer it's held), 5 clicks, + double-clicks,
//!   0 presses and . releases; / * and - pick the primary, middle and
//!   secondary button. Those keys don't reach the app.
//! - **Sticky keys:** a modifier pressed and released alone is latched for
//!   the next key (or click), and released after it; pressed alone again
//!   while latched it locks, and a third time unlocks. A modifier held
//!   while another key is pressed works as usual.
//! - **Dwell click:** once the pointer has moved and then rests for
//!   `dwell_click_ms`, it clicks the primary button there.
//! - **Key repeat** (decision 23: only the viewer repeats keys, since a host
//!   repeating them runs on when a release arrives late): a key other than
//!   a modifier, held past the delay, is sent again every interval, marked
//!   `repeat`, with the text its press committed, until it's released,
//!   another key is pressed or the window loses the keyboard. After a stall
//!   it sends one repeat, not the ones it missed. The delay and interval are
//!   the settings record's if it sets them, else the platform's
//!   ([`InputAids::platform_repeat`]), else [`DEFAULT_REPEAT_DELAY_MS`] and
//!   [`DEFAULT_REPEAT_INTERVAL_MS`]. Where the platform sends repeats of its
//!   own (a Wayland toolkit's, an OS's), they pace these: a repeat goes only
//!   on one, when it's due, since the platform's repeat proves the key is
//!   still held. A clock of our own can't know that a release is waiting
//!   unread in a stalled thread, and would repeat on. The platform's
//!   repeats are never passed on themselves; with the platform's repeat off,
//!   or none seen yet, these aids keep time themselves.

use pw_proto::{
    common::{AccessibilitySettings, InputEvent, Key, Modifiers, TextEdit},
    vp::WindowId,
};

/// Keys held back (slow keys) or whose release is to be swallowed at once;
/// past it, new presses pass straight through.
pub const MAX_HELD: usize = 32;
/// Keys whose last release bounce keys remembers; past it, the oldest is
/// forgotten.
pub const MAX_BOUNCE: usize = 32;

/// Mouse keys: the first step on a press, then after `MOUSE_DELAY_MS` a step
/// every `MOUSE_TICK_MS`, growing from `MOUSE_MIN` to `MOUSE_MAX` logical
/// pixels over `MOUSE_ACCEL_MS` (GNOME's defaults, near enough).
const MOUSE_FIRST: f64 = 1.0;
const MOUSE_DELAY_MS: u64 = 160;
const MOUSE_TICK_MS: u64 = 16;
const MOUSE_MIN: f64 = 1.0;
const MOUSE_MAX: f64 = 10.0;
const MOUSE_ACCEL_MS: u64 = 1000;
/// Key repeat when neither the settings nor the platform say (GNOME's).
pub const DEFAULT_REPEAT_DELAY_MS: u64 = 500;
pub const DEFAULT_REPEAT_INTERVAL_MS: u64 = 33;

/// Dwell click: how far the pointer may wander and still rest (logical px).
const DWELL_SLOP: f64 = 3.0;

/// An event for a window.
pub type Aided = (WindowId, InputEvent);

/// The modifier a key code is, as a bit index (Modifiers' order).
fn modifier(code: &str) -> Option<usize> {
    Some(match code {
        "ShiftLeft" | "ShiftRight" => 0,
        "ControlLeft" | "ControlRight" => 1,
        "AltLeft" | "AltRight" => 2,
        "MetaLeft" | "MetaRight" => 3,
        _ => return None,
    })
}

const MODIFIER_BITS: [u32; 4] = [Modifiers::SHIFT, Modifiers::CONTROL, Modifiers::ALT, Modifiers::META];

/// A sticky modifier's state.
#[derive(Clone, Debug, Default, PartialEq)]
enum Sticky {
    #[default]
    Off,
    /// Pressed and released alone: held for the next key; its release, kept.
    Latched(WindowId, Key),
    Locked(WindowId, Key),
}

#[derive(Clone, Debug, Default)]
struct StickyMod {
    state: Sticky,
    /// Physically held now.
    down: bool,
    /// Another key went down while it was held: its release passes.
    chord: bool,
    /// This press's release is swallowed (it latched-to-locked or unlocks).
    swallow_up: bool,
    /// This press's release unlocks it.
    unlock: bool,
}

/// The key being repeated.
#[derive(Clone, Debug)]
struct Repeating {
    window: WindowId,
    key: Key,
    /// The text its press committed, sent again with each repeat.
    text: Option<TextEdit>,
    /// When the next repeat is due.
    next: u64,
    /// Whether one was sent yet (the press's text comes just after it).
    sent: bool,
}

/// What a pressed mouse key does.
#[derive(Clone, Copy, Debug, PartialEq)]
enum MouseKey {
    Move(i8, i8),
    Click,
    Double,
    Press,
    Release,
    Button(u32),
}

fn mouse_key(code: &str) -> Option<MouseKey> {
    use MouseKey::*;
    Some(match code {
        "Numpad1" => Move(-1, 1),
        "Numpad2" => Move(0, 1),
        "Numpad3" => Move(1, 1),
        "Numpad4" => Move(-1, 0),
        "Numpad6" => Move(1, 0),
        "Numpad7" => Move(-1, -1),
        "Numpad8" => Move(0, -1),
        "Numpad9" => Move(1, -1),
        "Numpad5" => Click,
        "NumpadAdd" => Double,
        "Numpad0" => Press,
        "NumpadDecimal" => Release,
        "NumpadDivide" => Button(0),
        "NumpadMultiply" => Button(1),
        "NumpadSubtract" => Button(2),
        _ => return None,
    })
}

/// What the aids hold for the person, for presenters to show plainly and
/// screen readers to say, as platforms' own aids do (Windows' tray icons and
/// sounds, GNOME's sticky keys indicator): sticky keys' modifiers, and
/// mouse keys' button.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Held {
    /// Sticky keys' latched modifiers ([`Modifiers`] bits): held for the
    /// next key or click.
    pub latched: u32,
    /// Sticky keys' locked modifiers: held until tapped again.
    pub locked: u32,
    /// While mouse keys is on: the button keypad 5 clicks (0 primary,
    /// 1 middle, 2 secondary), and whether keypad 0 holds it down.
    pub mouse: Option<(u32, bool)>,
}

/// The modifiers' names, in [`MODIFIER_BITS`]' order.
const MODIFIER_NAMES: [&str; 4] = ["Shift", "Ctrl", "Alt", "Super"];

/// The names of the modifiers in `bits`, joined: "Shift", "Shift and Ctrl",
/// "Shift, Ctrl and Alt".
fn names(bits: u32) -> Option<String> {
    let named: Vec<&str> = MODIFIER_BITS.iter().zip(MODIFIER_NAMES).filter(|(b, _)| bits & **b != 0).map(|(_, n)| n).collect();
    match named.as_slice() {
        [] => None,
        [one] => Some((*one).to_string()),
        [rest @ .., last] => Some(format!("{} and {last}", rest.join(", "))),
    }
}

fn button_name(button: u32) -> &'static str {
    match button {
        0 => "primary",
        1 => "middle",
        2 => "secondary",
        _ => "other",
    }
}

impl Held {
    /// What a presenter shows while something is held or mouse keys is on
    /// ("Shift latched", "Ctrl locked", "Mouse keys: secondary button
    /// held"), parts joined by " · "; None while nothing is.
    pub fn shown(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(n) = names(self.latched) {
            parts.push(format!("{n} latched"));
        }
        if let Some(n) = names(self.locked) {
            parts.push(format!("{n} locked"));
        }
        if let Some((button, down)) = self.mouse {
            parts.push(format!("Mouse keys: {} button{}", button_name(button), if down { " held" } else { "" }));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    /// What a screen reader says when the aids go from `before` to this:
    /// only what the person did, so a latched modifier let go by the key it
    /// went with says nothing, as the key itself is the news. "Shift
    /// latched", "Shift locked", "Shift off" (unlocked), "Mouse keys:
    /// middle button", "Mouse keys: primary button held" and "… let go";
    /// None when there is nothing to say. Mouse keys turned on or off is
    /// the settings', not said here.
    pub fn told(&self, before: &Held) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(n) = names(self.latched & !before.latched) {
            parts.push(format!("{n} latched"));
        }
        if let Some(n) = names(self.locked & !before.locked) {
            parts.push(format!("{n} locked"));
        }
        if let Some(n) = names(before.locked & !self.locked & !self.latched) {
            parts.push(format!("{n} off"));
        }
        if let (Some((button, down)), Some((was, was_down))) = (self.mouse, before.mouse) {
            if button != was && down == was_down {
                parts.push(format!("Mouse keys: {} button", button_name(button)));
            }
            if down != was_down {
                parts.push(format!("Mouse keys: {} button {}", button_name(button), if down { "held" } else { "let go" }));
            }
        }
        (!parts.is_empty()).then(|| parts.join(", "))
    }
}

/// The aids' state for one viewer.
#[derive(Debug, Default)]
pub struct InputAids {
    sticky: bool,
    slow_ms: u64,
    bounce_ms: u64,
    mouse: bool,
    dwell_ms: u64,
    /// Bounce keys: each key's last release.
    /// Bound: [`MAX_BOUNCE`] (the oldest forgotten).
    released: Vec<(String, u64)>,
    /// Keys whose release is swallowed (their press was).
    /// Bound: [`MAX_HELD`] (past it, the press passes instead).
    swallowed: Vec<String>,
    /// Slow keys: presses held back until due.
    /// Bound: [`MAX_HELD`] (past it, presses pass at once).
    pending: Vec<(u64, WindowId, Key)>,
    mods: [StickyMod; 4],
    /// Where the pointer is, and in which window (for mouse keys and dwell).
    pointer: Option<(WindowId, f64, f64)>,
    /// Mouse keys: directions held, since when, and when the next step is due.
    /// Bound: the eight direction keys (each once).
    moving: Vec<(i8, i8)>,
    moving_since: u64,
    next_step: u64,
    button: u32,
    /// Mouse keys' button held down (0 key).
    holding: Option<u32>,
    /// Dwell: the point it rests near, since when, and whether it moved
    /// since the last click.
    rest: (f64, f64),
    rested_at: u64,
    armed: bool,
    /// Key repeat: the settings' delay and interval (0: unset), the
    /// platform's (None: unknown; an interval of 0: repeat off), and the key
    /// held.
    settings_repeat: (u64, u64),
    platform_repeat: Option<(u64, u64)>,
    repeating: Option<Repeating>,
    /// The platform sends repeats of its own (one was seen, and its repeat
    /// isn't off): they pace repeats, and no clock of ours does.
    paced: bool,
}

impl InputAids {
    /// Takes the aids the settings turn on. Turning one off lets go of what
    /// it held (latched modifiers released, held-back presses dropped, the
    /// mouse keys' button released): onto `out`.
    pub fn configure(&mut self, settings: &AccessibilitySettings, out: &mut Vec<Aided>) {
        if self.sticky && !settings.sticky_keys {
            self.release_latched(true, out);
            for m in &mut self.mods {
                (m.swallow_up, m.unlock, m.chord) = (false, false, false);
            }
        }
        if settings.slow_keys_ms == 0 {
            self.pending.clear();
        }
        if self.mouse && !settings.mouse_keys {
            self.moving.clear();
            if let (Some(button), Some((w, ..))) = (self.holding.take(), self.pointer) {
                out.push((w, InputEvent::PointerButton { button, pressed: false }));
            }
        }
        self.sticky = settings.sticky_keys;
        self.slow_ms = u64::from(settings.slow_keys_ms);
        self.bounce_ms = u64::from(settings.bounce_keys_ms);
        self.mouse = settings.mouse_keys;
        self.dwell_ms = u64::from(settings.dwell_click_ms);
        if self.dwell_ms == 0 {
            self.armed = false;
        }
        self.settings_repeat = (u64::from(settings.repeat_delay_ms), u64::from(settings.repeat_interval_ms));
        if self.repeat().is_none() {
            self.repeating = None;
        }
    }

    /// The platform's key repeat (a Wayland desktop's `repeat_info`): the
    /// delay in milliseconds and the rate per second, 0 for none.
    pub fn platform_repeat(&mut self, delay_ms: u32, rate: u32) {
        let interval = if rate == 0 { 0 } else { (1000 / u64::from(rate)).max(1) };
        self.platform_repeat = Some((u64::from(delay_ms), interval));
        if interval == 0 {
            self.paced = false;
        }
        if self.repeat().is_none() {
            self.repeating = None;
        }
    }

    /// The delay and interval keys repeat at, or None when repeat is off.
    fn repeat(&self) -> Option<(u64, u64)> {
        let (delay, interval) = match (self.settings_repeat, self.platform_repeat) {
            ((d, i), _) if i > 0 => (if d > 0 { d } else { DEFAULT_REPEAT_DELAY_MS }, i),
            (_, Some(platform)) => platform,
            _ => (DEFAULT_REPEAT_DELAY_MS, DEFAULT_REPEAT_INTERVAL_MS),
        };
        (interval > 0).then_some((delay, interval))
    }

    /// What sticky keys and mouse keys hold now, for presenters to show.
    pub fn held(&self) -> Held {
        let (mut latched, mut locked) = (0, 0);
        for (m, bit) in self.mods.iter().zip(MODIFIER_BITS) {
            match m.state {
                Sticky::Latched(..) => latched |= bit,
                Sticky::Locked(..) => locked |= bit,
                Sticky::Off => {}
            }
        }
        let mouse = self.mouse.then(|| (self.holding.unwrap_or(self.button), self.holding.is_some()));
        Held { latched, locked, mouse }
    }

    /// Whether any aid is on (else events pass unchanged): key repeat is,
    /// unless the platform turned it off.
    pub fn active(&self) -> bool {
        self.sticky || self.slow_ms > 0 || self.bounce_ms > 0 || self.mouse || self.dwell_ms > 0 || self.repeat().is_some()
    }

    /// One of the user's events at `now`: the events to send, onto `out`.
    pub fn input(&mut self, now: u64, window: WindowId, event: InputEvent, out: &mut Vec<Aided>) {
        let start = out.len();
        self.stages(now, window, event, out);
        self.watch_repeat(now, start, out);
    }

    fn stages(&mut self, now: u64, window: WindowId, event: InputEvent, out: &mut Vec<Aided>) {
        match event {
            // The platform's repeats only pace these aids' own.
            InputEvent::Key(key) if key.repeat => self.platform_repeated(now, window, &key, out),
            InputEvent::Key(key) => self.bounce(now, window, key, out),
            InputEvent::PointerMotion { x, y } => {
                self.pointer = Some((window, x, y));
                self.dwell_moved(now, x, y);
                out.push((window, InputEvent::PointerMotion { x, y }));
            }
            InputEvent::PointerButton { button, pressed } => {
                self.armed = false;
                out.push((window, InputEvent::PointerButton { button, pressed }));
                if !pressed {
                    self.release_latched(false, out);
                }
            }
            other => out.push((window, other)),
        }
    }

    /// Time passed: what's due by `now`, onto `out`.
    pub fn tick(&mut self, now: u64, out: &mut Vec<Aided>) {
        let start = out.len();
        self.tick_stages(now, out);
        self.watch_repeat(now, start, out);
        if !self.paced {
            self.repeat_if_due(now, out);
        }
    }

    /// Key repeat: one each interval while held; one only after a stall.
    fn repeat_if_due(&mut self, now: u64, out: &mut Vec<Aided>) {
        let repeat = self.repeat();
        if let (Some(r), Some((_, interval))) = (&mut self.repeating, repeat)
            && r.next <= now
        {
            out.push((r.window, InputEvent::Key(Key { repeat: true, ..r.key.clone() })));
            if let Some(text) = &r.text {
                out.push((r.window, InputEvent::Text(text.clone())));
            }
            r.sent = true;
            r.next = if r.next + interval > now { r.next + interval } else { now + interval };
        }
    }

    /// The platform repeated a key: from now on its repeats pace ours, and
    /// this one sends ours if the key repeating is this one and due.
    fn platform_repeated(&mut self, now: u64, window: WindowId, key: &Key, out: &mut Vec<Aided>) {
        if self.platform_repeat.is_some_and(|(_, interval)| interval == 0) {
            return;
        }
        self.paced = true;
        if self.repeating.as_ref().is_some_and(|r| r.window == window && r.key.code == key.code) {
            self.repeat_if_due(now, out);
        }
    }

    /// What the stages gave (`out[start..]`) starts, feeds or stops key repeat.
    fn watch_repeat(&mut self, now: u64, start: usize, out: &[Aided]) {
        let Some((delay, _)) = self.repeat() else { return };
        for (window, event) in &out[start..] {
            match event {
                InputEvent::Key(key) if key.pressed && !key.repeat && !key.composing && modifier(&key.code).is_none() => {
                    self.repeating = Some(Repeating { window: *window, key: key.clone(), text: None, next: now + delay, sent: false });
                }
                InputEvent::Key(key) if !key.pressed && self.repeating.as_ref().is_some_and(|r| r.key.code == key.code) => {
                    self.repeating = None;
                }
                InputEvent::Text(text) => {
                    if let Some(r) = self.repeating.as_mut().filter(|r| r.window == *window && !r.sent && r.text.is_none()) {
                        r.text = Some(text.clone());
                    }
                }
                InputEvent::KeyboardFocus { focused: false } if self.repeating.as_ref().is_some_and(|r| r.window == *window) => {
                    self.repeating = None;
                }
                _ => {}
            }
        }
    }

    fn tick_stages(&mut self, now: u64, out: &mut Vec<Aided>) {
        // Slow keys: held long enough.
        let mut i = 0;
        while i < self.pending.len() {
            if self.pending[i].0 <= now {
                let (_, window, key) = self.pending.remove(i);
                self.mouse_stage(now, window, key, out);
            } else {
                i += 1;
            }
        }
        // Mouse keys: a step each tick while a direction is held.
        while !self.moving.is_empty() && self.next_step <= now {
            let t = self.next_step.saturating_sub(self.moving_since + MOUSE_DELAY_MS);
            let speed = MOUSE_MIN + (MOUSE_MAX - MOUSE_MIN) * (t.min(MOUSE_ACCEL_MS) as f64 / MOUSE_ACCEL_MS as f64);
            self.step(speed, out);
            self.next_step += MOUSE_TICK_MS;
        }
        // Dwell: at rest long enough.
        if self.armed && self.dwell_ms > 0 && self.rested_at + self.dwell_ms <= now {
            self.armed = false;
            if let Some((w, ..)) = self.pointer {
                out.push((w, InputEvent::PointerButton { button: 0, pressed: true }));
                out.push((w, InputEvent::PointerButton { button: 0, pressed: false }));
                self.release_latched(false, out);
            }
        }
    }

    /// When [`InputAids::tick`] is next due, if anything waits.
    pub fn deadline(&self) -> Option<u64> {
        let slow = self.pending.iter().map(|p| p.0).min();
        let mouse = (!self.moving.is_empty()).then_some(self.next_step);
        let dwell = (self.armed && self.dwell_ms > 0).then_some(self.rested_at + self.dwell_ms);
        let repeat = self.repeating.as_ref().filter(|_| self.repeat().is_some() && !self.paced).map(|r| r.next);
        [slow, mouse, dwell, repeat].into_iter().flatten().min()
    }

    fn dwell_moved(&mut self, now: u64, x: f64, y: f64) {
        if self.dwell_ms == 0 {
            return;
        }
        let (rx, ry) = self.rest;
        if !self.armed || (x - rx).hypot(y - ry) > DWELL_SLOP {
            // Moved: it rests from here, now.
            (self.rest, self.rested_at) = ((x, y), now);
            self.armed = self.armed || (x - rx).hypot(y - ry) > DWELL_SLOP;
        }
    }

    /// Swallows `code`'s release later (its press was swallowed).
    fn swallow(&mut self, code: &str) -> bool {
        if self.swallowed.len() >= MAX_HELD {
            return false;
        }
        self.swallowed.push(code.to_string());
        true
    }

    /// Takes `code` off the swallowed list: true if it was on it.
    fn swallowed(&mut self, code: &str) -> bool {
        match self.swallowed.iter().position(|c| c == code) {
            Some(i) => {
                self.swallowed.swap_remove(i);
                true
            }
            None => false,
        }
    }

    fn bounce(&mut self, now: u64, window: WindowId, key: Key, out: &mut Vec<Aided>) {
        if self.bounce_ms > 0 {
            if key.pressed && !key.repeat {
                let bounced = self.released.iter().any(|(c, t)| *c == key.code && now.saturating_sub(*t) < self.bounce_ms);
                if bounced && self.swallow(&key.code) {
                    return;
                }
            } else if !key.pressed {
                if self.swallowed(&key.code) {
                    return;
                }
                match self.released.iter_mut().find(|(c, _)| *c == key.code) {
                    Some(r) => r.1 = now,
                    None => {
                        if self.released.len() >= MAX_BOUNCE {
                            self.released.remove(0);
                        }
                        self.released.push((key.code.clone(), now));
                    }
                }
            } else if self.swallowed.contains(&key.code) {
                return; // a bounced key's repeats
            }
        }
        self.slow(now, window, key, out);
    }

    fn slow(&mut self, now: u64, window: WindowId, key: Key, out: &mut Vec<Aided>) {
        if self.slow_ms > 0 {
            let waiting = self.pending.iter().position(|p| p.2.code == key.code);
            match (key.pressed, waiting) {
                // Released before it counted: dropped, press and release.
                (false, Some(i)) => {
                    self.pending.remove(i);
                    return;
                }
                // Repeats while it waits: dropped.
                (true, Some(_)) => return,
                (true, None) if !key.repeat && self.pending.len() < MAX_HELD => {
                    self.pending.push((now + self.slow_ms, window, key));
                    return;
                }
                _ => {}
            }
        }
        self.mouse_stage(now, window, key, out);
    }

    fn mouse_stage(&mut self, now: u64, window: WindowId, key: Key, out: &mut Vec<Aided>) {
        let action = if self.mouse { mouse_key(&key.code) } else { None };
        let Some(action) = action else { return self.sticky_stage(window, key, out) };
        let at = match self.pointer {
            Some((w, x, y)) if w == window => (x, y),
            _ => (0.0, 0.0),
        };
        self.pointer = Some((window, at.0, at.1));
        // A click while the 0 key holds a button lets go of it first.
        if matches!(action, MouseKey::Click | MouseKey::Double)
            && key.pressed
            && !key.repeat
            && let Some(button) = self.holding.take()
        {
            out.push((window, InputEvent::PointerButton { button, pressed: false }));
        }
        let click = |out: &mut Vec<Aided>, button| {
            out.push((window, InputEvent::PointerButton { button, pressed: true }));
            out.push((window, InputEvent::PointerButton { button, pressed: false }));
        };
        match (action, key.pressed) {
            (MouseKey::Move(dx, dy), true) if !key.repeat => {
                if !self.moving.contains(&(dx, dy)) {
                    if self.moving.is_empty() {
                        (self.moving_since, self.next_step) = (now, now + MOUSE_DELAY_MS);
                    }
                    self.moving.push((dx, dy));
                }
                self.step(MOUSE_FIRST, out);
            }
            (MouseKey::Move(dx, dy), false) => self.moving.retain(|m| *m != (dx, dy)),
            (MouseKey::Click, true) if !key.repeat => {
                click(out, self.button);
                self.release_latched(false, out);
            }
            (MouseKey::Double, true) if !key.repeat => {
                click(out, self.button);
                click(out, self.button);
                self.release_latched(false, out);
            }
            (MouseKey::Press, true) if self.holding.is_none() => {
                self.holding = Some(self.button);
                out.push((window, InputEvent::PointerButton { button: self.button, pressed: true }));
            }
            (MouseKey::Release, true) => {
                if let Some(button) = self.holding.take() {
                    out.push((window, InputEvent::PointerButton { button, pressed: false }));
                    self.release_latched(false, out);
                }
            }
            (MouseKey::Button(b), true) => self.button = b,
            _ => {}
        }
    }

    /// Moves the pointer `speed` logical pixels along the held directions.
    fn step(&mut self, speed: f64, out: &mut Vec<Aided>) {
        let Some((window, x, y)) = self.pointer else { return };
        let (dx, dy) = self.moving.iter().fold((0i8, 0i8), |(ax, ay), (x, y)| (ax + x, ay + y));
        let (dx, dy) = (f64::from(dx.signum()), f64::from(dy.signum()));
        let (x, y) = ((x + dx * speed).max(0.0), (y + dy * speed).max(0.0));
        self.pointer = Some((window, x, y));
        out.push((window, InputEvent::PointerMotion { x, y }));
    }

    fn sticky_stage(&mut self, window: WindowId, mut key: Key, out: &mut Vec<Aided>) {
        if !self.sticky {
            return out.push((window, InputEvent::Key(key)));
        }
        if let Some(m) = modifier(&key.code) {
            let s = &mut self.mods[m];
            if key.pressed {
                if key.repeat {
                    if s.swallow_up || s.state != Sticky::Off {
                        return; // held for the app already
                    }
                    return out.push((window, InputEvent::Key(key)));
                }
                s.down = true;
                s.chord = false;
                match std::mem::take(&mut s.state) {
                    Sticky::Off => out.push((window, InputEvent::Key(key))),
                    Sticky::Latched(w, up) => {
                        s.state = Sticky::Locked(w, up);
                        s.swallow_up = true;
                    }
                    Sticky::Locked(w, up) => {
                        s.state = Sticky::Locked(w, up);
                        s.swallow_up = true;
                        s.unlock = true;
                    }
                }
            } else {
                s.down = false;
                if s.unlock {
                    if let Sticky::Locked(w, up) = std::mem::take(&mut s.state) {
                        out.push((w, InputEvent::Key(up)));
                    }
                    (s.swallow_up, s.unlock) = (false, false);
                } else if s.swallow_up {
                    s.swallow_up = false;
                } else if s.chord {
                    out.push((window, InputEvent::Key(key)));
                } else {
                    // Alone: latched for the next key.
                    s.state = Sticky::Latched(window, key);
                }
            }
            return;
        }
        let held: u32 = self.mods.iter().zip(MODIFIER_BITS).filter(|(m, _)| m.state != Sticky::Off).map(|(_, b)| b).sum();
        key.modifiers = Modifiers(key.modifiers.0 | held);
        let released = !key.pressed;
        if key.pressed {
            for m in self.mods.iter_mut().filter(|m| m.down) {
                m.chord = true;
            }
        }
        out.push((window, InputEvent::Key(key)));
        if released {
            self.release_latched(false, out);
        }
    }

    /// Releases latched modifiers (and locked ones too with `all`).
    fn release_latched(&mut self, all: bool, out: &mut Vec<Aided>) {
        for m in &mut self.mods {
            let release = match &m.state {
                Sticky::Latched(..) => true,
                Sticky::Locked(..) => all,
                Sticky::Off => false,
            };
            if release && let Sticky::Latched(w, up) | Sticky::Locked(w, up) = std::mem::take(&mut m.state) {
                out.push((w, InputEvent::Key(up)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn key(code: &str, pressed: bool) -> InputEvent {
        InputEvent::Key(Key { code: code.into(), key: code.into(), pressed, ..Default::default() })
    }

    fn aids(f: impl FnOnce(&mut AccessibilitySettings)) -> InputAids {
        let mut s = AccessibilitySettings::default();
        f(&mut s);
        let mut a = InputAids::default();
        a.configure(&s, &mut Vec::new());
        a
    }

    /// Key codes, pressed or not, and their modifier bits, as sent.
    fn keys(out: &[Aided]) -> Vec<(String, bool, u32)> {
        out.iter()
            .filter_map(|(_, e)| match e {
                InputEvent::Key(k) => Some((k.code.clone(), k.pressed, k.modifiers.0)),
                _ => None,
            })
            .collect()
    }

    fn feed(a: &mut InputAids, events: &[(u64, InputEvent)]) -> Vec<Aided> {
        let mut out = Vec::new();
        for (t, e) in events {
            a.tick(*t, &mut out);
            a.input(*t, 1, e.clone(), &mut out);
        }
        out
    }

    #[test]
    fn nothing_on_passes_everything() {
        let mut a = aids(|_| {});
        // Key repeat is on unless the platform turns it off.
        assert!(a.active());
        a.platform_repeat(600, 0);
        assert!(!a.active());
        let out = feed(&mut a, &[(0, key("KeyA", true)), (1, key("KeyA", false))]);
        assert_eq!(keys(&out), [("KeyA".into(), true, 0), ("KeyA".into(), false, 0)]);
    }

    #[test]
    fn bounce_keys_ignore_a_quick_second_press() {
        let mut a = aids(|s| s.bounce_keys_ms = 100);
        let out = feed(
            &mut a,
            &[
                (0, key("KeyA", true)),
                (10, key("KeyA", false)),
                (50, key("KeyA", true)),
                (60, key("KeyA", false)),
                (200, key("KeyA", true)),
            ],
        );
        assert_eq!(keys(&out), [("KeyA".into(), true, 0), ("KeyA".into(), false, 0), ("KeyA".into(), true, 0)]);
    }

    #[test]
    fn slow_keys_count_a_press_once_held_long_enough() {
        let mut a = aids(|s| s.slow_keys_ms = 300);
        let out = feed(&mut a, &[(0, key("KeyA", true)), (100, key("KeyA", false))]);
        assert!(keys(&out).is_empty(), "a tap is dropped");
        let mut out = feed(&mut a, &[(1000, key("KeyB", true))]);
        assert_eq!(a.deadline(), Some(1300));
        a.tick(1299, &mut out);
        assert!(keys(&out).is_empty());
        a.tick(1300, &mut out);
        a.input(1500, 1, key("KeyB", false), &mut out);
        assert_eq!(keys(&out), [("KeyB".into(), true, 0), ("KeyB".into(), false, 0)]);
        assert_eq!(a.deadline(), None);
    }

    #[test]
    fn sticky_shift_latches_for_one_key_locks_on_a_second_tap_and_unlocks_on_a_third() {
        let mut a = aids(|s| s.sticky_keys = true);
        // Shift tapped alone: its press goes, its release waits for the next key.
        let out =
            feed(&mut a, &[(0, key("ShiftLeft", true)), (1, key("ShiftLeft", false)), (2, key("KeyA", true)), (3, key("KeyA", false))]);
        let s = Modifiers::SHIFT;
        assert_eq!(
            keys(&out),
            [("ShiftLeft".into(), true, 0), ("KeyA".into(), true, s), ("KeyA".into(), false, s), ("ShiftLeft".into(), false, 0)]
        );
        // Tapped twice: locked across keys, until a third tap.
        let out = feed(
            &mut a,
            &[
                (10, key("ShiftLeft", true)),
                (11, key("ShiftLeft", false)),
                (12, key("ShiftLeft", true)),
                (13, key("ShiftLeft", false)),
                (14, key("KeyA", true)),
                (15, key("KeyA", false)),
                (16, key("KeyB", true)),
                (17, key("KeyB", false)),
                (18, key("ShiftLeft", true)),
                (19, key("ShiftLeft", false)),
            ],
        );
        assert_eq!(
            keys(&out),
            [
                ("ShiftLeft".into(), true, 0),
                ("KeyA".into(), true, s),
                ("KeyA".into(), false, s),
                ("KeyB".into(), true, s),
                ("KeyB".into(), false, s),
                ("ShiftLeft".into(), false, 0),
            ]
        );
    }

    #[test]
    fn a_held_modifier_chords_as_usual_and_turning_sticky_off_releases() {
        let mut a = aids(|s| s.sticky_keys = true);
        let out =
            feed(&mut a, &[(0, key("ControlLeft", true)), (1, key("KeyC", true)), (2, key("KeyC", false)), (3, key("ControlLeft", false))]);
        assert_eq!(keys(&out).last(), Some(&("ControlLeft".into(), false, 0)), "released at once: {out:?}");
        let mut out = feed(&mut a, &[(10, key("AltLeft", true)), (11, key("AltLeft", false))]);
        a.configure(&AccessibilitySettings::default(), &mut out);
        assert_eq!(keys(&out), [("AltLeft".into(), true, 0), ("AltLeft".into(), false, 0)]);
    }

    #[test]
    fn mouse_keys_move_click_and_drag_and_dont_reach_the_app() {
        let mut a = aids(|s| s.mouse_keys = true);
        let mut out = Vec::new();
        a.input(0, 1, InputEvent::PointerMotion { x: 100.0, y: 100.0 }, &mut out);
        a.input(0, 1, key("Numpad6", true), &mut out);
        assert_eq!(a.deadline(), Some(MOUSE_DELAY_MS));
        a.tick(MOUSE_DELAY_MS + 5 * MOUSE_TICK_MS, &mut out);
        a.input(400, 1, key("Numpad6", false), &mut out);
        assert_eq!(a.deadline(), None);
        let last = out.iter().rev().find_map(|(_, e)| match e {
            InputEvent::PointerMotion { x, y } => Some((*x, *y)),
            _ => None,
        });
        let (x, y) = last.unwrap();
        assert!(x > 106.0 && y == 100.0, "moved right, accelerating: {x}");
        out.clear();
        for (code, pressed) in [("NumpadSubtract", true), ("Numpad5", true), ("Numpad5", false), ("Numpad0", true), ("NumpadDecimal", true)]
        {
            a.input(500, 1, key(code, pressed), &mut out);
        }
        let buttons: Vec<_> = out
            .iter()
            .filter_map(|(_, e)| match e {
                InputEvent::PointerButton { button, pressed } => Some((*button, *pressed)),
                _ => None,
            })
            .collect();
        assert_eq!(buttons, [(2, true), (2, false), (2, true), (2, false)], "secondary click, then press and release");
        assert!(keys(&out).is_empty(), "keypad keys don't reach the app");
    }

    #[test]
    fn dwell_clicks_once_where_the_pointer_rests_after_moving() {
        let mut a = aids(|s| s.dwell_click_ms = 500);
        let mut out = Vec::new();
        a.input(0, 1, InputEvent::PointerMotion { x: 10.0, y: 10.0 }, &mut out);
        a.input(100, 1, InputEvent::PointerMotion { x: 50.0, y: 50.0 }, &mut out);
        a.input(200, 1, InputEvent::PointerMotion { x: 51.0, y: 50.0 }, &mut out);
        assert_eq!(a.deadline(), Some(600), "rests from where it stopped moving far");
        a.tick(600, &mut out);
        a.tick(5000, &mut out);
        let clicks = out.iter().filter(|(_, e)| matches!(e, InputEvent::PointerButton { pressed: true, .. })).count();
        assert_eq!(clicks, 1, "once, until it moves again");
    }

    fn arb_event() -> impl Strategy<Value = (u64, InputEvent)> {
        let codes = ["KeyA", "KeyB", "ShiftLeft", "ControlRight", "Numpad4", "Numpad5", "Numpad0", "NumpadDecimal"];
        (0u64..400, 0usize..codes.len(), any::<bool>(), any::<bool>()).prop_map(move |(dt, c, pressed, repeat)| {
            (dt, InputEvent::Key(Key { code: codes[c].into(), pressed, repeat: repeat && pressed, ..Default::default() }))
        })
    }

    proptest! {
        /// Whatever the aids and the keys: once every key is released and
        /// time has passed, no key the app saw pressed is still down, none is
        /// released that wasn't pressed, and every button press is released.
        #[test]
        fn presses_and_releases_stay_balanced(
            sticky in any::<bool>(), slow in prop_oneof![Just(0u32), 1u32..300], bounce in prop_oneof![Just(0u32), 1u32..300],
            mouse in any::<bool>(), events in proptest::collection::vec(arb_event(), 0..60),
        ) {
            let mut a = aids(|s| {
                (s.sticky_keys, s.slow_keys_ms, s.bounce_keys_ms, s.mouse_keys) = (sticky, slow, bounce, mouse);
            });
            let mut out = Vec::new();
            let mut now = 0;
            let mut physically: Vec<String> = Vec::new();
            for (dt, e) in events {
                now += dt;
                a.tick(now, &mut out);
                // Only well-formed streams: a release follows a press.
                if let InputEvent::Key(k) = &e {
                    let held = physically.contains(&k.code);
                    if k.pressed == held && !k.repeat || k.repeat && !held { continue; }
                    if k.repeat {} else if k.pressed { physically.push(k.code.clone()) } else { physically.retain(|c| *c != k.code) }
                }
                a.input(now, 1, e, &mut out);
                // What's shown held is what the app has held: a latched or
                // locked modifier's press went, and its release hasn't.
                let held = a.held();
                prop_assert_eq!(held.latched & held.locked, 0);
                let down = down_at_app(&out);
                for (bit, codes) in MODIFIER_BITS.iter().zip([["ShiftLeft", "ShiftRight"], ["ControlLeft", "ControlRight"], ["AltLeft", "AltRight"], ["MetaLeft", "MetaRight"]]) {
                    if (held.latched | held.locked) & bit != 0 {
                        prop_assert!(codes.iter().any(|c| down.iter().any(|d| d == c)), "shown held, not down at the app: {bit}");
                    }
                }
                prop_assert_eq!(held.mouse.is_some(), mouse);
            }
            for code in physically {
                now += 1;
                a.input(now, 1, InputEvent::Key(Key { code, pressed: false, ..Default::default() }), &mut out);
            }
            now += 10_000;
            a.tick(now, &mut out);
            a.input(now, 1, InputEvent::Key(Key { code: "NumpadDecimal".into(), pressed: true, ..Default::default() }), &mut out);
            a.input(now, 1, InputEvent::Key(Key { code: "NumpadDecimal".into(), pressed: false, ..Default::default() }), &mut out);
            a.input(now, 1, InputEvent::Key(Key { code: "KeyZ".into(), pressed: true, ..Default::default() }), &mut out);
            a.input(now, 1, InputEvent::Key(Key { code: "KeyZ".into(), pressed: false, ..Default::default() }), &mut out);
            a.configure(&AccessibilitySettings::default(), &mut out);
            let mut down: Vec<String> = Vec::new();
            let mut buttons = 0i32;
            for (_, e) in &out {
                match e {
                    InputEvent::Key(k) if k.repeat => prop_assert!(down.contains(&k.code), "a repeat of a key not down: {}", k.code),
                    InputEvent::Key(k) if k.pressed => { prop_assert!(!down.contains(&k.code), "pressed twice: {}", k.code); down.push(k.code.clone()) }
                    InputEvent::Key(k) => { prop_assert!(down.contains(&k.code), "released, not pressed: {}", k.code); down.retain(|c| *c != k.code) }
                    InputEvent::PointerButton { pressed, .. } => { buttons += if *pressed { 1 } else { -1 }; prop_assert!((0..=1).contains(&buttons)) }
                    _ => {}
                }
            }
            prop_assert!(down.is_empty(), "still down: {down:?}");
            prop_assert_eq!(buttons, 0);
            prop_assert_eq!(a.held(), Held::default(), "the aids off hold nothing");
        }
    }

    /// The keys down at the app after `out`.
    fn down_at_app(out: &[Aided]) -> Vec<String> {
        let mut down: Vec<String> = Vec::new();
        for (_, e) in out {
            match e {
                InputEvent::Key(k) if k.repeat => {}
                InputEvent::Key(k) if k.pressed => down.push(k.code.clone()),
                InputEvent::Key(k) => down.retain(|c| *c != k.code),
                _ => {}
            }
        }
        down
    }

    #[test]
    fn held_shows_and_tells_what_sticky_keys_holds() {
        let mut a = aids(|s| s.sticky_keys = true);
        let none = Held::default();
        assert_eq!(a.held(), none);
        assert_eq!(none.shown(), None);
        // Tapped once: latched.
        feed(&mut a, &[(0, key("ShiftLeft", true)), (1, key("ShiftLeft", false))]);
        let latched = a.held();
        assert_eq!(latched, Held { latched: Modifiers::SHIFT, ..none });
        assert_eq!(latched.shown().as_deref(), Some("Shift latched"));
        assert_eq!(latched.told(&none).as_deref(), Some("Shift latched"));
        // Again: locked.
        feed(&mut a, &[(2, key("ShiftLeft", true)), (3, key("ShiftLeft", false))]);
        let locked = a.held();
        assert_eq!(locked, Held { locked: Modifiers::SHIFT, ..none });
        assert_eq!(locked.told(&latched).as_deref(), Some("Shift locked"));
        // A key doesn't let a lock go; Ctrl latches beside it.
        feed(&mut a, &[(4, key("KeyA", true)), (5, key("KeyA", false)), (6, key("ControlLeft", true)), (7, key("ControlLeft", false))]);
        let both = a.held();
        assert_eq!(both, Held { latched: Modifiers::CONTROL, locked: Modifiers::SHIFT, mouse: None });
        assert_eq!(both.shown().as_deref(), Some("Ctrl latched · Shift locked"));
        assert_eq!(both.told(&locked).as_deref(), Some("Ctrl latched"));
        // The key Ctrl latched for lets it go, unsaid: the shortcut is the news.
        feed(&mut a, &[(8, key("KeyC", true)), (9, key("KeyC", false))]);
        assert_eq!(a.held(), locked);
        assert_eq!(locked.told(&both), None);
        // A third tap: off, said.
        feed(&mut a, &[(10, key("ShiftLeft", true)), (11, key("ShiftLeft", false))]);
        assert_eq!(a.held(), none);
        assert_eq!(none.told(&locked).as_deref(), Some("Shift off"));
        // Sticky keys turned off lets everything go.
        feed(&mut a, &[(12, key("AltLeft", true)), (13, key("AltLeft", false)), (14, key("AltLeft", true)), (15, key("AltLeft", false))]);
        assert_eq!(a.held().locked, Modifiers::ALT);
        a.configure(&AccessibilitySettings::default(), &mut Vec::new());
        assert_eq!(a.held(), none);
    }

    #[test]
    fn held_shows_and_tells_mouse_keys_button() {
        let mut a = aids(|s| s.mouse_keys = true);
        let primary = a.held();
        assert_eq!(primary.mouse, Some((0, false)));
        assert_eq!(primary.shown().as_deref(), Some("Mouse keys: primary button"));
        feed(&mut a, &[(0, key("NumpadSubtract", true)), (1, key("NumpadSubtract", false))]);
        let secondary = a.held();
        assert_eq!(secondary.mouse, Some((2, false)));
        assert_eq!(secondary.told(&primary).as_deref(), Some("Mouse keys: secondary button"));
        feed(&mut a, &[(2, key("Numpad0", true)), (3, key("Numpad0", false))]);
        let down = a.held();
        assert_eq!(down.mouse, Some((2, true)));
        assert_eq!(down.shown().as_deref(), Some("Mouse keys: secondary button held"));
        assert_eq!(down.told(&secondary).as_deref(), Some("Mouse keys: secondary button held"));
        feed(&mut a, &[(4, key("NumpadDecimal", true)), (5, key("NumpadDecimal", false))]);
        assert_eq!(a.held().told(&down).as_deref(), Some("Mouse keys: secondary button let go"));
        // Turned on or off is the settings' to say.
        assert_eq!(Held::default().told(&a.held()), None);
    }

    #[test]
    fn several_modifiers_are_named_together() {
        let h = Held { latched: Modifiers::SHIFT | Modifiers::CONTROL | Modifiers::ALT, locked: Modifiers::META, mouse: None };
        assert_eq!(h.shown().as_deref(), Some("Shift, Ctrl and Alt latched · Super locked"));
        assert_eq!(h.told(&Held::default()).as_deref(), Some("Shift, Ctrl and Alt latched, Super locked"));
        assert_eq!(Held::default().told(&Held { locked: Modifiers::SHIFT | Modifiers::META, ..h }).as_deref(), Some("Shift and Super off"));
    }

    /// Repeats as sent: (time due, code, repeat flag), with any text after.
    fn sent(out: &[Aided]) -> Vec<String> {
        out.iter()
            .map(|(_, e)| match e {
                InputEvent::Key(k) => {
                    format!("{} {}{}", k.code, if k.pressed { "down" } else { "up" }, if k.repeat { " repeat" } else { "" })
                }
                InputEvent::Text(TextEdit::Commit { text, .. }) => format!("text {text}"),
                other => format!("{other:?}"),
            })
            .collect()
    }

    /// Ticks `a` whenever it is due, up to `to` ms.
    fn run(a: &mut InputAids, to: u64, out: &mut Vec<Aided>) {
        while let Some(due) = a.deadline().filter(|&d| d <= to) {
            a.tick(due, out);
        }
    }

    /// Decision 23: the viewer repeats held keys (with the text their press
    /// committed), at the platform's delay and rate unless the settings say
    /// otherwise, and stops on release; modifiers don't repeat.
    #[test]
    fn held_keys_repeat_with_their_text_until_released() {
        let mut a = aids(|_| {});
        a.platform_repeat(300, 25);
        let mut out = Vec::new();
        a.input(0, 1, key("ShiftLeft", true), &mut out);
        a.input(0, 1, key("KeyA", true), &mut out);
        a.input(0, 1, InputEvent::Text(TextEdit::commit(0, "A")), &mut out);
        assert_eq!(a.deadline(), Some(300), "the first repeat after the delay");
        run(&mut a, 390, &mut out);
        a.input(390, 1, key("KeyA", false), &mut out);
        run(&mut a, 2000, &mut out);
        assert_eq!(
            sent(&out),
            [
                "ShiftLeft down",
                "KeyA down",
                "text A",
                "KeyA down repeat",
                "text A",
                "KeyA down repeat",
                "text A",
                "KeyA down repeat",
                "text A",
                "KeyA up"
            ],
            "at 300, 340 and 380 ms, then nothing"
        );
        assert_eq!(a.deadline(), None);
        // A modifier held alone never repeats.
        let mut out = Vec::new();
        a.input(3000, 1, key("ControlLeft", true), &mut out);
        assert_eq!(a.deadline(), None);
    }

    /// With no repeats from the platform, these aids keep time: the
    /// settings' delay and interval win over the platform's; another key
    /// takes over; losing the keyboard stops it; a stall gives one repeat,
    /// not a burst; with repeat off nothing repeats.
    #[test]
    fn repeat_follows_settings_platform_and_focus() {
        let mut a = aids(|s| (s.repeat_delay_ms, s.repeat_interval_ms) = (100, 50));
        a.platform_repeat(600, 10);
        let mut out = Vec::new();
        a.input(0, 1, key("KeyA", true), &mut out);
        assert_eq!(a.deadline(), Some(100), "the settings' delay");
        a.input(20, 1, key("KeyB", true), &mut out);
        assert_eq!(a.deadline(), Some(120), "the newest key repeats");
        // A stall: ticked only at 1000 ms, one repeat.
        a.tick(1000, &mut out);
        assert_eq!(sent(&out), ["KeyA down", "KeyB down", "KeyB down repeat"]);
        assert_eq!(a.deadline(), Some(1050));
        a.input(1010, 1, InputEvent::KeyboardFocus { focused: false }, &mut out);
        assert_eq!(a.deadline(), None, "the window lost the keyboard");
        // Defaults when nothing says.
        let mut d = aids(|_| {});
        d.input(0, 1, key("KeyA", true), &mut Vec::new());
        assert_eq!(d.deadline(), Some(DEFAULT_REPEAT_DELAY_MS));
        // The platform turning repeat off stops a held key.
        d.platform_repeat(500, 0);
        assert_eq!(d.deadline(), None);
    }

    fn platform_repeat_of(code: &str) -> InputEvent {
        match key(code, true) {
            InputEvent::Key(k) => InputEvent::Key(Key { repeat: true, ..k }),
            _ => unreachable!(),
        }
    }

    /// Where the platform repeats keys itself, its repeats pace ours (each
    /// proves the key still held, which no clock of ours can know when a
    /// release waits unread in a stalled thread): no timer runs; a repeat
    /// goes on a platform repeat of the held key once due, with the press's
    /// text, never the platform's own; slower settings thin them; a stall
    /// with the key released sends nothing; repeat turned off on the
    /// platform hands timing back to the aids.
    #[test]
    fn the_platforms_repeats_pace_ours() {
        let mut a = aids(|_| {});
        a.platform_repeat(300, 25);
        let mut out = Vec::new();
        a.input(0, 1, key("KeyA", true), &mut out);
        a.input(0, 1, InputEvent::Text(TextEdit::commit(0, "a")), &mut out);
        // Not due yet: the platform's repeat is taken as pacing, nothing sent.
        a.input(200, 1, platform_repeat_of("KeyA"), &mut out);
        assert_eq!(sent(&out), ["KeyA down", "text a"]);
        assert_eq!(a.deadline(), None, "no timer once the platform paces");
        // Due: sent on the platform's repeat, with the press's text.
        a.input(300, 1, platform_repeat_of("KeyA"), &mut out);
        a.input(340, 1, platform_repeat_of("KeyA"), &mut out);
        assert_eq!(sent(&out[2..]), ["KeyA down repeat", "text a", "KeyA down repeat", "text a"]);
        // Another key's or window's repeat sends nothing for this one.
        let before = out.len();
        a.input(380, 1, platform_repeat_of("KeyB"), &mut out);
        a.input(380, 2, platform_repeat_of("KeyA"), &mut out);
        assert_eq!(out.len(), before);
        // A stall: time passes, the release comes; ticks send nothing.
        a.tick(2000, &mut out);
        a.input(2000, 1, key("KeyA", false), &mut out);
        assert_eq!(sent(&out[before..]), ["KeyA up"], "no repeat on our own clock after a stall");
        // Slower settings: one platform repeat in two goes.
        let mut slow = aids(|s| (s.repeat_delay_ms, s.repeat_interval_ms) = (300, 80));
        slow.platform_repeat(300, 25);
        let mut out = Vec::new();
        slow.input(0, 1, key("KeyA", true), &mut out);
        for t in [300, 340, 380, 420, 460, 500] {
            slow.input(t, 1, platform_repeat_of("KeyA"), &mut out);
        }
        assert_eq!(sent(&out).iter().filter(|s| s.ends_with("repeat")).count(), 3, "at 300, 380 and 460: {:?}", sent(&out));
        // The platform's repeat turned off: our clock again.
        slow.platform_repeat(0, 0);
        assert_eq!(slow.deadline(), Some(540), "settings' interval, on our own clock");
    }
}
