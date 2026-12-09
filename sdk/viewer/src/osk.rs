//! The on-screen keyboard (decision 18): for people who can point (a
//! mouse, a head pointer, dwell click, a switch scanning a screen reader's
//! buttons) but can't type on a keyboard. Pure: a presenter that is the
//! screen (desktop mode, a bare-metal shell) shows [`Keyboard`]'s keys in
//! a panel, passes it pointer presses and releases on them, and sends the
//! events it gives to the focused window. Its [`Keyboard::tree`] makes each
//! key a button for assistive technology, whose clicks press and release it.
//!
//! - Keys behave as a physical keyboard's: a press when the pointer goes
//!   down on one and a release when it comes up, so the input aids (slow
//!   and bounce keys) apply as they do to real keys. Characters come as the
//!   key and its text, as from a desktop's keyboard (decision 23).
//! - Modifiers latch, since one pointer can't hold two keys: Shift, Ctrl,
//!   Alt or Super tapped once applies to the next key and lets go after
//!   it; tapped again while latched it locks; a third time unlocks. A key
//!   is sent inside its modifiers' presses and releases.
//! - The layout is US QWERTY in 15 units a row, five rows ([`US`]).
//!
//! State is a few words: what's latched, locked and held.

use pw_proto::common::{A11yNode, A11yUpdate, InputEvent, Key, Modifiers, Rect, TextEdit};

/// A key: its W3C code, its `key` unshifted and shifted, what it's labelled
/// (empty: a character key, labelled by its character), and its width in
/// units.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cap {
    pub code: &'static str,
    pub key: &'static str,
    pub shifted: &'static str,
    pub label: &'static str,
    pub width: f64,
}

const fn ch(code: &'static str, key: &'static str, shifted: &'static str) -> Cap {
    Cap { code, key, shifted, label: "", width: 1.0 }
}

const fn named(code: &'static str, key: &'static str, label: &'static str, width: f64) -> Cap {
    Cap { code, key, shifted: key, label, width }
}

/// Units a row is wide.
pub const UNITS: f64 = 15.0;
/// Rows of keys.
pub const ROWS: usize = 5;

/// US QWERTY.
pub static US: [&[Cap]; ROWS] = [
    &[
        ch("Backquote", "`", "~"),
        ch("Digit1", "1", "!"),
        ch("Digit2", "2", "@"),
        ch("Digit3", "3", "#"),
        ch("Digit4", "4", "$"),
        ch("Digit5", "5", "%"),
        ch("Digit6", "6", "^"),
        ch("Digit7", "7", "&"),
        ch("Digit8", "8", "*"),
        ch("Digit9", "9", "("),
        ch("Digit0", "0", ")"),
        ch("Minus", "-", "_"),
        ch("Equal", "=", "+"),
        named("Backspace", "Backspace", "Back", 2.0),
    ],
    &[
        named("Tab", "Tab", "Tab", 1.5),
        ch("KeyQ", "q", "Q"),
        ch("KeyW", "w", "W"),
        ch("KeyE", "e", "E"),
        ch("KeyR", "r", "R"),
        ch("KeyT", "t", "T"),
        ch("KeyY", "y", "Y"),
        ch("KeyU", "u", "U"),
        ch("KeyI", "i", "I"),
        ch("KeyO", "o", "O"),
        ch("KeyP", "p", "P"),
        ch("BracketLeft", "[", "{"),
        ch("BracketRight", "]", "}"),
        Cap { width: 1.5, ..ch("Backslash", "\\", "|") },
    ],
    &[
        named("Escape", "Escape", "Esc", 1.75),
        ch("KeyA", "a", "A"),
        ch("KeyS", "s", "S"),
        ch("KeyD", "d", "D"),
        ch("KeyF", "f", "F"),
        ch("KeyG", "g", "G"),
        ch("KeyH", "h", "H"),
        ch("KeyJ", "j", "J"),
        ch("KeyK", "k", "K"),
        ch("KeyL", "l", "L"),
        ch("Semicolon", ";", ":"),
        ch("Quote", "'", "\""),
        named("Enter", "Enter", "Enter", 2.25),
    ],
    &[
        named("ShiftLeft", "Shift", "Shift", 2.25),
        ch("KeyZ", "z", "Z"),
        ch("KeyX", "x", "X"),
        ch("KeyC", "c", "C"),
        ch("KeyV", "v", "V"),
        ch("KeyB", "b", "B"),
        ch("KeyN", "n", "N"),
        ch("KeyM", "m", "M"),
        ch("Comma", ",", "<"),
        ch("Period", ".", ">"),
        ch("Slash", "/", "?"),
        named("ShiftRight", "Shift", "Shift", 2.75),
    ],
    &[
        named("ControlLeft", "Control", "Ctrl", 1.5),
        named("MetaLeft", "Meta", "Super", 1.25),
        named("AltLeft", "Alt", "Alt", 1.25),
        Cap { width: 6.0, ..ch("Space", " ", " ") },
        named("ArrowLeft", "ArrowLeft", "←", 1.0),
        named("ArrowUp", "ArrowUp", "↑", 1.0),
        named("ArrowDown", "ArrowDown", "↓", 1.0),
        named("ArrowRight", "ArrowRight", "→", 1.0),
        named("Delete", "Delete", "Del", 1.0),
    ],
];

/// The modifiers, in the order they're pressed around a key: bit, the code
/// sent for it, its `key`.
const MODIFIERS: [(u32, &str, &str); 4] = [
    (Modifiers::SHIFT, "ShiftLeft", "Shift"),
    (Modifiers::CONTROL, "ControlLeft", "Control"),
    (Modifiers::ALT, "AltLeft", "Alt"),
    (Modifiers::META, "MetaLeft", "Meta"),
];

/// The modifier a key is, as Modifiers' bit.
fn modifier(code: &str) -> Option<u32> {
    Some(match code {
        "ShiftLeft" | "ShiftRight" => Modifiers::SHIFT,
        "ControlLeft" | "ControlRight" => Modifiers::CONTROL,
        "AltLeft" | "AltRight" => Modifiers::ALT,
        "MetaLeft" | "MetaRight" => Modifiers::META,
        _ => return None,
    })
}

/// How tall the keyboard's panel is on a screen `width` x `height`: keys
/// four-fifths of a unit tall, at most two-fifths of the screen.
pub fn panel_height(width: f64, height: f64) -> f64 {
    (width / UNITS * 0.8 * ROWS as f64).min(height * 0.4).max(0.0)
}

/// The accessibility tree's root, and the first key's node (keys are
/// numbered by row and column from it).
const ROOT: u64 = 1;
const FIRST_KEY: u64 = 2;
const PER_ROW: u64 = 32;

/// The on-screen keyboard's state.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Keyboard {
    latched: u32,
    locked: u32,
    /// The key down, and the modifiers it went with.
    held: Option<((usize, usize), u32)>,
}

impl Keyboard {
    pub fn cap(row: usize, col: usize) -> Option<&'static Cap> {
        US.get(row)?.get(col)
    }

    /// The modifiers the next key goes with.
    pub fn modifiers(&self) -> u32 {
        self.latched | self.locked
    }

    /// Whether a key shows as down: held, or a modifier latched or locked.
    pub fn lit(&self, row: usize, col: usize) -> bool {
        let Some(cap) = Self::cap(row, col) else { return false };
        self.held.is_some_and(|(k, _)| k == (row, col)) || modifier(cap.code).is_some_and(|m| self.modifiers() & m != 0)
    }

    /// Whether a key is down (its release is due, wherever the pointer
    /// comes up).
    pub fn holding(&self) -> bool {
        self.held.is_some()
    }

    /// Whether a modifier key is locked (shown so, beyond lit).
    pub fn locked(&self, row: usize, col: usize) -> bool {
        Self::cap(row, col).and_then(|c| modifier(c.code)).is_some_and(|m| self.locked & m != 0)
    }

    /// What a key shows: its label, or its character as Shift has it.
    pub fn label(&self, row: usize, col: usize) -> &'static str {
        let Some(cap) = Self::cap(row, col) else { return "" };
        match cap {
            Cap { code: "Space", .. } => "Space",
            Cap { label: "", .. } if self.modifiers() & Modifiers::SHIFT != 0 => cap.shifted,
            Cap { label: "", .. } => cap.key,
            _ => cap.label,
        }
    }

    /// Every key's place on a panel `width` x `height`, row by row.
    pub fn keys(width: f64, height: f64) -> impl Iterator<Item = ((usize, usize), Rect)> {
        let (unit, row_height) = (width / UNITS, height / ROWS as f64);
        US.iter().enumerate().flat_map(move |(row, caps)| {
            let mut x = 0.0;
            caps.iter().enumerate().map(move |(col, cap)| {
                let rect = Rect { x: x * unit, y: row as f64 * row_height, width: cap.width * unit, height: row_height };
                x += cap.width;
                ((row, col), rect)
            })
        })
    }

    /// The key at `(x, y)` on a panel `width` x `height`.
    pub fn hit(width: f64, height: f64, x: f64, y: f64) -> Option<(usize, usize)> {
        Self::keys(width, height).find(|(_, r)| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height).map(|(k, _)| k)
    }

    /// The pointer went down on a key: the events to send (none for a
    /// modifier, which latches, locks or unlocks instead). A key still held
    /// is let go first.
    pub fn press(&mut self, row: usize, col: usize) -> Vec<InputEvent> {
        let mut out = self.release();
        let Some(cap) = Self::cap(row, col) else { return out };
        if let Some(m) = modifier(cap.code) {
            if self.locked & m != 0 {
                self.locked &= !m;
            } else if self.latched & m != 0 {
                self.latched &= !m;
                self.locked |= m;
            } else {
                self.latched |= m;
            }
            return out;
        }
        let mods = self.modifiers();
        let mut so_far = 0;
        for (bit, code, key) in MODIFIERS.into_iter().filter(|(bit, ..)| mods & bit != 0) {
            so_far |= bit;
            out.push(key_event(code, key, key, true, so_far));
        }
        let key = if mods & Modifiers::SHIFT != 0 { cap.shifted } else { cap.key };
        out.push(key_event(cap.code, key, cap.key, true, mods));
        let character = cap.label.is_empty();
        if character && mods & (Modifiers::CONTROL | Modifiers::ALT | Modifiers::META) == 0 {
            out.push(InputEvent::Text(TextEdit::commit(0, key)));
        }
        self.held = Some(((row, col), mods));
        out
    }

    /// The pointer came up: the held key's release, then its modifiers'
    /// (latched ones are let go; locked ones stay for the next key).
    pub fn release(&mut self) -> Vec<InputEvent> {
        let Some(((row, col), mods)) = self.held.take() else { return Vec::new() };
        let Some(cap) = Self::cap(row, col) else { return Vec::new() };
        let key = if mods & Modifiers::SHIFT != 0 { cap.shifted } else { cap.key };
        let mut out = vec![key_event(cap.code, key, cap.key, false, mods)];
        let mut left = mods;
        for (bit, code, key) in MODIFIERS.into_iter().rev().filter(|(bit, ..)| mods & bit != 0) {
            left &= !bit;
            out.push(key_event(code, key, key, false, left));
        }
        self.latched = 0;
        out
    }

    /// The keyboard for assistive technology, on a panel `width` x
    /// `height` (its own logical pixels): a group of buttons, latched and
    /// locked modifiers checked. A whole tree each time (it's small).
    pub fn tree(&self, width: f64, height: f64) -> A11yUpdate {
        let mut nodes = vec![pw_a11y::whole(&A11yNode {
            id: ROOT,
            role: "Group".into(),
            label: "On-screen keyboard".into(),
            bounds: [0.0, 0.0, width, height],
            children: Self::keys(width, height).map(|((r, c), _)| node(r, c)).collect(),
            ..Default::default()
        })];
        for ((row, col), rect) in Self::keys(width, height) {
            let label = match self.label(row, col) {
                " " => "Space",
                l => l,
            };
            nodes.push(pw_a11y::whole(&A11yNode {
                id: node(row, col),
                role: "Button".into(),
                label: label.into(),
                bounds: [rect.x, rect.y, rect.width, rect.height],
                states: if self.lit(row, col) && Self::cap(row, col).is_some_and(|c| modifier(c.code).is_some()) {
                    A11yNode::CHECKED
                } else {
                    0
                },
                actions: A11yNode::CAN_CLICK,
                ..Default::default()
            }));
        }
        A11yUpdate { nodes, removed: Vec::new(), root: ROOT, focus: 0, reset: true }
    }

    /// The key a node of [`Keyboard::tree`] is.
    pub fn key_of(node: u64) -> Option<(usize, usize)> {
        let i = node.checked_sub(FIRST_KEY)?;
        let (row, col) = ((i / PER_ROW) as usize, (i % PER_ROW) as usize);
        Self::cap(row, col).map(|_| (row, col))
    }
}

fn node(row: usize, col: usize) -> u64 {
    FIRST_KEY + row as u64 * PER_ROW + col as u64
}

fn key_event(code: &str, key: &str, shortcut_key: &str, pressed: bool, modifiers: u32) -> InputEvent {
    InputEvent::Key(Key {
        code: code.into(),
        key: key.into(),
        shortcut_key: shortcut_key.into(),
        pressed,
        repeat: false,
        modifiers: Modifiers(modifiers),
        composing: false,
    })
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    /// A key event: code, key, pressed, modifiers.
    type Sent = (String, String, bool, u32);

    /// Each key event, and the texts.
    fn summary(events: &[InputEvent]) -> (Vec<Sent>, Vec<String>) {
        let mut keys = Vec::new();
        let mut texts = Vec::new();
        for e in events {
            match e {
                InputEvent::Key(k) => keys.push((k.code.clone(), k.key.clone(), k.pressed, k.modifiers.0)),
                InputEvent::Text(TextEdit::Commit { text, .. }) => texts.push(text.clone()),
                other => panic!("{other:?}"),
            }
        }
        (keys, texts)
    }

    fn find(code: &str) -> (usize, usize) {
        Keyboard::keys(1.0, 1.0).find(|(k, _)| Keyboard::cap(k.0, k.1).unwrap().code == code).unwrap().0
    }

    fn k(code: &str, key: &str, pressed: bool, m: u32) -> Sent {
        (code.into(), key.into(), pressed, m)
    }

    #[test]
    fn rows_fill_the_width_and_every_key_is_hit_at_its_centre() {
        for row in US {
            assert_eq!(row.iter().map(|c| c.width).sum::<f64>(), UNITS);
        }
        for ((row, col), r) in Keyboard::keys(900.0, 300.0) {
            assert_eq!(Keyboard::hit(900.0, 300.0, r.x + r.width / 2.0, r.y + r.height / 2.0), Some((row, col)));
        }
        assert_eq!(Keyboard::hit(900.0, 300.0, 900.0, 10.0), None, "past the edge");
        assert_eq!(panel_height(1500.0, 1000.0), 400.0, "four units of 100");
        assert_eq!(panel_height(1500.0, 500.0), 200.0, "at most two-fifths");
    }

    #[test]
    fn a_character_is_its_key_and_its_text() {
        let mut kb = Keyboard::default();
        let (keys, texts) = summary(&kb.press(find("KeyA").0, find("KeyA").1));
        assert_eq!((keys, texts), (vec![k("KeyA", "a", true, 0)], vec!["a".into()]));
        assert!(kb.lit(find("KeyA").0, find("KeyA").1), "shown down while held");
        assert_eq!(summary(&kb.release()).0, [k("KeyA", "a", false, 0)]);
        assert_eq!(kb.release(), [], "nothing held");
        // Named keys have no text.
        let (r, c) = find("Enter");
        assert_eq!(summary(&kb.press(r, c)), (vec![k("Enter", "Enter", true, 0)], vec![]));
    }

    #[test]
    fn modifiers_latch_for_one_key_lock_on_a_second_tap_and_unlock_on_a_third() {
        let mut kb = Keyboard::default();
        let shift = find("ShiftLeft");
        let (a, b) = (find("KeyA"), find("KeyB"));
        assert_eq!(kb.press(shift.0, shift.1), [], "a modifier sends nothing yet");
        kb.release();
        assert!(kb.lit(shift.0, shift.1) && kb.label(a.0, a.1) == "A");
        let (keys, texts) = summary(&kb.press(a.0, a.1));
        assert_eq!(keys, [k("ShiftLeft", "Shift", true, 1), k("KeyA", "A", true, 1)]);
        assert_eq!(texts, ["A"]);
        assert_eq!(summary(&kb.release()).0, [k("KeyA", "A", false, 1), k("ShiftLeft", "Shift", false, 0)]);
        // Let go after one key.
        assert_eq!(summary(&kb.press(b.0, b.1)).1, ["b"]);
        kb.release();
        // Twice: locked for every key, until a third tap.
        kb.press(shift.0, shift.1);
        kb.press(shift.0, shift.1);
        assert!(kb.locked(shift.0, shift.1));
        for _ in 0..2 {
            assert_eq!(summary(&kb.press(b.0, b.1)).1, ["B"]);
            kb.release();
        }
        kb.press(shift.0, shift.1);
        assert_eq!(kb.modifiers(), 0);
        // Ctrl with a letter: the shortcut, no text.
        let ctrl = find("ControlLeft");
        kb.press(ctrl.0, ctrl.1);
        let c = find("KeyC");
        assert_eq!(summary(&kb.press(c.0, c.1)), (vec![k("ControlLeft", "Control", true, 2), k("KeyC", "c", true, 2)], vec![]));
    }

    #[test]
    fn the_tree_has_a_button_for_every_key_and_clicks_find_them() {
        let mut kb = Keyboard::default();
        let shift = find("ShiftLeft");
        kb.press(shift.0, shift.1);
        let tree = kb.tree(900.0, 300.0);
        let mut mirror = pw_a11y::Tree::default();
        mirror.apply(&tree).unwrap();
        let buttons: Vec<_> = mirror.nodes().filter(|n| n.role == "Button").collect();
        assert_eq!(buttons.len(), US.iter().map(|r| r.len()).sum::<usize>());
        assert!(buttons.iter().all(|b| b.actions & A11yNode::CAN_CLICK != 0 && !b.label.is_empty()));
        let a = buttons.iter().find(|b| b.label == "A").expect("shifted labels");
        assert_eq!(Keyboard::key_of(a.id), Some(find("KeyA")));
        let latched = buttons.iter().filter(|b| b.states & A11yNode::CHECKED != 0).count();
        assert_eq!(latched, 2, "both Shift keys show latched");
        assert!(buttons.iter().any(|b| b.label == "Space"));
        assert_eq!(Keyboard::key_of(0), None);
        assert_eq!(Keyboard::key_of(FIRST_KEY + 31), None, "past the first row");
    }

    proptest! {
        /// Whatever is pressed and released, in any order: every press is
        /// released once, nothing is released that wasn't pressed, and
        /// after a release nothing stays down but locked modifiers' keys.
        #[test]
        fn presses_and_releases_balance(ops in proptest::collection::vec(proptest::option::of((0usize..ROWS, 0usize..14)), 0..60)) {
            let mut kb = Keyboard::default();
            let mut down: Vec<String> = Vec::new();
            let mut events = Vec::new();
            for op in ops {
                events.extend(match op { Some((r, c)) => kb.press(r, c), None => kb.release() });
            }
            events.extend(kb.release());
            for e in &events {
                if let InputEvent::Key(key) = e {
                    if key.pressed {
                        prop_assert!(!down.contains(&key.code), "{} pressed twice", key.code);
                        down.push(key.code.clone());
                    } else {
                        prop_assert!(down.contains(&key.code), "{} released unpressed", key.code);
                        down.retain(|c| *c != key.code);
                    }
                }
            }
            prop_assert!(down.is_empty(), "left down: {down:?}");
        }
    }
}
