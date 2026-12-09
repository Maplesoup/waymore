//! Key code tables. AP and VP carry W3C `KeyboardEvent.code` values
//! (decision 7); Linux bridges and viewers speak evdev codes (XKB keycodes are
//! evdev + 8). Windows virtual keys and macOS key codes join in Stage 4.
//!
//! Pure: two lookups over one table.

/// (W3C code, evdev code), US-layout positions as in the UI Events spec.
const TABLE: &[(&str, u32)] = &[
    ("Escape", 1),
    ("Digit1", 2),
    ("Digit2", 3),
    ("Digit3", 4),
    ("Digit4", 5),
    ("Digit5", 6),
    ("Digit6", 7),
    ("Digit7", 8),
    ("Digit8", 9),
    ("Digit9", 10),
    ("Digit0", 11),
    ("Minus", 12),
    ("Equal", 13),
    ("Backspace", 14),
    ("Tab", 15),
    ("KeyQ", 16),
    ("KeyW", 17),
    ("KeyE", 18),
    ("KeyR", 19),
    ("KeyT", 20),
    ("KeyY", 21),
    ("KeyU", 22),
    ("KeyI", 23),
    ("KeyO", 24),
    ("KeyP", 25),
    ("BracketLeft", 26),
    ("BracketRight", 27),
    ("Enter", 28),
    ("ControlLeft", 29),
    ("KeyA", 30),
    ("KeyS", 31),
    ("KeyD", 32),
    ("KeyF", 33),
    ("KeyG", 34),
    ("KeyH", 35),
    ("KeyJ", 36),
    ("KeyK", 37),
    ("KeyL", 38),
    ("Semicolon", 39),
    ("Quote", 40),
    ("Backquote", 41),
    ("ShiftLeft", 42),
    ("Backslash", 43),
    ("KeyZ", 44),
    ("KeyX", 45),
    ("KeyC", 46),
    ("KeyV", 47),
    ("KeyB", 48),
    ("KeyN", 49),
    ("KeyM", 50),
    ("Comma", 51),
    ("Period", 52),
    ("Slash", 53),
    ("ShiftRight", 54),
    ("NumpadMultiply", 55),
    ("AltLeft", 56),
    ("Space", 57),
    ("CapsLock", 58),
    ("F1", 59),
    ("F2", 60),
    ("F3", 61),
    ("F4", 62),
    ("F5", 63),
    ("F6", 64),
    ("F7", 65),
    ("F8", 66),
    ("F9", 67),
    ("F10", 68),
    ("NumLock", 69),
    ("ScrollLock", 70),
    ("Numpad7", 71),
    ("Numpad8", 72),
    ("Numpad9", 73),
    ("NumpadSubtract", 74),
    ("Numpad4", 75),
    ("Numpad5", 76),
    ("Numpad6", 77),
    ("NumpadAdd", 78),
    ("Numpad1", 79),
    ("Numpad2", 80),
    ("Numpad3", 81),
    ("Numpad0", 82),
    ("NumpadDecimal", 83),
    ("IntlBackslash", 86),
    ("F11", 87),
    ("F12", 88),
    ("IntlRo", 89),
    ("NumpadEnter", 96),
    ("ControlRight", 97),
    ("NumpadDivide", 98),
    ("PrintScreen", 99),
    ("AltRight", 100),
    ("Home", 102),
    ("ArrowUp", 103),
    ("PageUp", 104),
    ("ArrowLeft", 105),
    ("ArrowRight", 106),
    ("End", 107),
    ("ArrowDown", 108),
    ("PageDown", 109),
    ("Insert", 110),
    ("Delete", 111),
    ("AudioVolumeMute", 113),
    ("AudioVolumeDown", 114),
    ("AudioVolumeUp", 115),
    ("NumpadEqual", 117),
    ("Pause", 119),
    ("NumpadComma", 121),
    ("IntlYen", 124),
    ("MetaLeft", 125),
    ("MetaRight", 126),
    ("ContextMenu", 127),
    ("F13", 183),
    ("F14", 184),
    ("F15", 185),
    ("F16", 186),
    ("F17", 187),
    ("F18", 188),
    ("F19", 189),
    ("F20", 190),
    ("F21", 191),
    ("F22", 192),
    ("F23", 193),
    ("F24", 194),
];

/// Whether a W3C `KeyboardEvent.code` is a modifier the protocol's
/// `Modifiers` carries (Shift, Control, Alt or Meta, either side).
pub fn is_modifier_code(code: &str) -> bool {
    matches!(code, "ShiftLeft" | "ShiftRight" | "ControlLeft" | "ControlRight" | "AltLeft" | "AltRight" | "MetaLeft" | "MetaRight")
}

/// The evdev code of a W3C `KeyboardEvent.code`.
pub fn evdev_from_code(code: &str) -> Option<u32> {
    TABLE.iter().find(|(c, _)| *c == code).map(|&(_, e)| e)
}

/// The W3C `KeyboardEvent.code` of an evdev code.
pub fn code_from_evdev(evdev: u32) -> Option<&'static str> {
    TABLE.iter().find(|(_, e)| *e == evdev).map(|&(c, _)| c)
}

/// evdev button codes for W3C `MouseEvent.button` values.
pub fn evdev_button(button: u32) -> Option<u32> {
    match button {
        0 => Some(0x110), // BTN_LEFT
        1 => Some(0x112), // BTN_MIDDLE
        2 => Some(0x111), // BTN_RIGHT
        3 => Some(0x113), // BTN_SIDE: what mice send for back
        4 => Some(0x114), // BTN_EXTRA: forward
        _ => None,
    }
}

/// Modifier bits as AP has them (`common.Modifiers`).
pub const SHIFT: u32 = 1;
pub const CONTROL: u32 = 2;
pub const ALT: u32 = 4;
pub const META: u32 = 8;

/// A trigger as the shortcuts spec writes one (the GlobalShortcuts portal's
/// `preferred_trigger`): modifiers (CTRL, ALT, SHIFT, LOGO; NUM ignored),
/// then an xkb keysym name, joined by "+", e.g. "CTRL+ALT+Return" or
/// "LOGO+k". Its W3C code and AP's modifier bits, or none if it isn't one.
pub fn trigger(text: &str) -> Option<(&'static str, u32)> {
    let mut parts: Vec<&str> = text.split('+').map(str::trim).collect();
    let key = parts.pop().filter(|k| !k.is_empty())?;
    let mut modifiers = 0;
    for m in parts {
        modifiers |= match m.to_ascii_uppercase().as_str() {
            "CTRL" | "CONTROL" | "PRIMARY" => CONTROL,
            "ALT" | "MOD1" => ALT,
            "SHIFT" => SHIFT,
            "LOGO" | "SUPER" | "META" | "MOD4" => META,
            "NUM" | "MOD2" => 0,
            _ => return None,
        };
    }
    Some((code_from_keysym(key)?, modifiers))
}

/// The W3C code of the key an xkb keysym name names on a US layout (its
/// unshifted symbol), for shortcuts: letters, digits, F-keys, the editing
/// and arrow keys, punctuation.
pub fn code_from_keysym(name: &str) -> Option<&'static str> {
    const NAMED: [(&str, &str); 36] = [
        ("Return", "Enter"),
        ("KP_Enter", "NumpadEnter"),
        ("space", "Space"),
        ("Escape", "Escape"),
        ("Tab", "Tab"),
        ("BackSpace", "Backspace"),
        ("Delete", "Delete"),
        ("Insert", "Insert"),
        ("Home", "Home"),
        ("End", "End"),
        ("Prior", "PageUp"),
        ("Page_Up", "PageUp"),
        ("Next", "PageDown"),
        ("Page_Down", "PageDown"),
        ("Left", "ArrowLeft"),
        ("Right", "ArrowRight"),
        ("Up", "ArrowUp"),
        ("Down", "ArrowDown"),
        ("Print", "PrintScreen"),
        ("Pause", "Pause"),
        ("Menu", "ContextMenu"),
        ("minus", "Minus"),
        ("equal", "Equal"),
        ("bracketleft", "BracketLeft"),
        ("bracketright", "BracketRight"),
        ("backslash", "Backslash"),
        ("semicolon", "Semicolon"),
        ("apostrophe", "Quote"),
        ("grave", "Backquote"),
        ("comma", "Comma"),
        ("period", "Period"),
        ("slash", "Slash"),
        ("XF86AudioPlay", "MediaPlayPause"),
        ("XF86AudioMute", "AudioVolumeMute"),
        ("XF86AudioLowerVolume", "AudioVolumeDown"),
        ("XF86AudioRaiseVolume", "AudioVolumeUp"),
    ];
    if let Some((_, code)) = NAMED.iter().find(|(n, _)| *n == name) {
        return Some(code);
    }
    let mut chars = name.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_alphanumeric() => us_key(c.to_ascii_lowercase()).map(|(code, _)| code),
        (Some('F'), Some(_)) => {
            const F: [&str; 24] = [
                "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12", "F13", "F14", "F15", "F16", "F17", "F18", "F19",
                "F20", "F21", "F22", "F23", "F24",
            ];
            name[1..].parse::<usize>().ok().and_then(|n| F.get(n.checked_sub(1)?)).copied()
        }
        _ => None,
    }
}

/// A shortcut in words, as people write one: "Ctrl+Alt+K".
pub fn describe(code: &str, modifiers: u32) -> String {
    let mut out = String::new();
    for (bit, name) in [(CONTROL, "Ctrl+"), (ALT, "Alt+"), (SHIFT, "Shift+"), (META, "Super+")] {
        if modifiers & bit != 0 {
            out.push_str(name);
        }
    }
    let key = code.strip_prefix("Key").or_else(|| code.strip_prefix("Digit")).unwrap_or(code);
    out.push_str(key);
    out
}

/// Whether an XKB keymap (its text form) numbers keys as evdev does
/// (keycode = evdev + 8, as every real keyboard's keymap does), so a key's
/// code can be read from its keycode. Virtual keyboards (wtype, on-screen
/// keyboards) upload keymaps of their own, numbering keys as they please:
/// their keys' codes come from the symbols instead ([`code_for_symbol`]).
/// Read by the standard name of A's position, `<AC01>`, which evdev numbers
/// 38.
pub fn evdev_keycodes(keymap: &str) -> bool {
    let Some(at) = keymap.find("<AC01>") else { return false };
    let rest = keymap[at + "<AC01>".len()..].trim_start();
    let Some(rest) = rest.strip_prefix('=') else { return false };
    rest.trim_start().split(|c: char| !c.is_ascii_digit()).next().and_then(|n| n.parse::<u32>().ok()) == Some(38)
}

/// The key a virtual keyboard's symbol stands for, on a US layout: its W3C
/// code, and whether Shift goes with it. By the character the keysym is
/// (presses and releases alike have it), else by its name (named keys).
pub fn code_for_symbol(keysym: &str, ch: Option<char>) -> Option<(&'static str, bool)> {
    if let Some(found) = ch.filter(|c| !c.is_control()).and_then(us_key) {
        return Some(found);
    }
    code_from_keysym(keysym).map(|code| (code, false))
}

/// The W3C code of the key typing `ch` on a US keyboard, and whether Shift
/// is held for it.
pub fn us_key(ch: char) -> Option<(&'static str, bool)> {
    const LETTERS: [&str; 26] = [
        "KeyA", "KeyB", "KeyC", "KeyD", "KeyE", "KeyF", "KeyG", "KeyH", "KeyI", "KeyJ", "KeyK", "KeyL", "KeyM", "KeyN", "KeyO", "KeyP",
        "KeyQ", "KeyR", "KeyS", "KeyT", "KeyU", "KeyV", "KeyW", "KeyX", "KeyY", "KeyZ",
    ];
    const DIGITS: [&str; 10] = ["Digit0", "Digit1", "Digit2", "Digit3", "Digit4", "Digit5", "Digit6", "Digit7", "Digit8", "Digit9"];
    const SYMBOLS: [(char, &str, bool); 33] = [
        (' ', "Space", false),
        ('\n', "Enter", false),
        ('\t', "Tab", false),
        ('-', "Minus", false),
        ('=', "Equal", false),
        ('[', "BracketLeft", false),
        (']', "BracketRight", false),
        ('\\', "Backslash", false),
        (';', "Semicolon", false),
        ('\'', "Quote", false),
        (',', "Comma", false),
        ('.', "Period", false),
        ('/', "Slash", false),
        ('`', "Backquote", false),
        ('_', "Minus", true),
        ('+', "Equal", true),
        ('{', "BracketLeft", true),
        ('}', "BracketRight", true),
        ('|', "Backslash", true),
        (':', "Semicolon", true),
        ('"', "Quote", true),
        ('<', "Comma", true),
        ('>', "Period", true),
        ('?', "Slash", true),
        ('~', "Backquote", true),
        ('!', "Digit1", true),
        ('@', "Digit2", true),
        ('#', "Digit3", true),
        ('$', "Digit4", true),
        ('%', "Digit5", true),
        ('^', "Digit6", true),
        ('&', "Digit7", true),
        ('*', "Digit8", true),
    ];
    match ch {
        'a'..='z' => Some((LETTERS[(ch as u8 - b'a') as usize], false)),
        'A'..='Z' => Some((LETTERS[(ch as u8 - b'A') as usize], true)),
        '0'..='9' => Some((DIGITS[(ch as u8 - b'0') as usize], false)),
        '(' => Some(("Digit9", true)),
        ')' => Some(("Digit0", true)),
        _ => SYMBOLS.iter().find(|(c, ..)| *c == ch).map(|(_, code, shift)| (*code, *shift)),
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_virtual_keyboards_keymap_is_told_from_a_real_one_and_its_symbols_read() {
        let real = "xkb_keycodes \"evdev+aliases(qwerty)\" {\n  minimum = 8;\n  <ESC> = 9;\n  <AC01> = 38;\n};";
        assert!(evdev_keycodes(real));
        // wtype's: keys numbered from 9 in the order it needed them.
        let wtype = "xkb_keycodes \"(unnamed)\" {\n  minimum = 8;\n  <K1> = 9;\n  <K2> = 10;\n};";
        assert!(!evdev_keycodes(wtype));
        assert!(!evdev_keycodes("xkb_keycodes { <AC01> = 9; };"), "a name, but not evdev's number");
        assert_eq!(code_for_symbol("h", Some('h')), Some(("KeyH", false)));
        assert_eq!(code_for_symbol("H", Some('H')), Some(("KeyH", true)));
        assert_eq!(code_for_symbol("exclam", Some('!')), Some(("Digit1", true)));
        assert_eq!(code_for_symbol("Return", Some('\r')), Some(("Enter", false)));
        assert_eq!(code_for_symbol("BackSpace", None), Some(("Backspace", false)));
        assert_eq!(code_for_symbol("eacute", Some('é')), None, "not on a US keyboard");
    }

    use super::*;

    #[test]
    fn characters_map_to_us_keys_with_shift_where_it_takes_one() {
        assert_eq!(us_key('a'), Some(("KeyA", false)));
        assert_eq!(us_key('Z'), Some(("KeyZ", true)));
        assert_eq!(us_key('7'), Some(("Digit7", false)));
        assert_eq!((us_key('!'), us_key('('), us_key(')')), (Some(("Digit1", true)), Some(("Digit9", true)), Some(("Digit0", true))));
        assert_eq!((us_key(' '), us_key('\n'), us_key('"')), (Some(("Space", false)), Some(("Enter", false)), Some(("Quote", true))));
        assert_eq!(us_key('é'), None);
    }

    #[test]
    fn shortcut_triggers_read_as_the_spec_writes_them() {
        assert_eq!(trigger("CTRL+ALT+k"), Some(("KeyK", CONTROL | ALT)));
        assert_eq!(trigger("CTRL+SHIFT+a"), Some(("KeyA", CONTROL | SHIFT)));
        assert_eq!(trigger("CTRL+ALT+Return"), Some(("Enter", CONTROL | ALT)));
        assert_eq!(trigger("LOGO+F5"), Some(("F5", META)));
        assert_eq!(trigger("a"), Some(("KeyA", 0)));
        assert_eq!(trigger("ctrl+K"), Some(("KeyK", CONTROL)), "case of modifiers and letters");
        assert_eq!(trigger("HYPER+k"), None);
        assert_eq!(trigger("CTRL+"), None);
        assert_eq!(trigger("CTRL+udiaeresis"), None, "not on a US layout");
        assert_eq!(describe("KeyK", CONTROL | ALT), "Ctrl+Alt+K");
    }

    #[test]
    fn the_table_is_a_bijection() {
        for &(code, evdev) in TABLE {
            assert_eq!(evdev_from_code(code), Some(evdev), "{code}");
            assert_eq!(code_from_evdev(evdev), Some(code), "{evdev}");
        }
        assert_eq!(evdev_from_code("KeyA"), Some(30));
        assert_eq!(evdev_from_code("NotAKey"), None);
    }
}
