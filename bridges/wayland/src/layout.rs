//! The driving viewer's keyboard layout table (decision 23) as the seats'
//! keymap, so apps read the device's layout from their keycodes: a German
//! viewer's Z (W3C `KeyY`) types "z" here too. The table is compiled by
//! `pw_keymap::xkb_keymap`, on a US layout, each character's keysym
//! xkbcommon's (`EuroSign`, not `U20AC`), as real layouts have them.

use pw_libap::KeyboardLayout;

/// The keymap for a viewer's table, or `None` for the bridge's own layout
/// (the table empty, or nothing in it usable).
pub fn keymap(layout: &KeyboardLayout) -> Option<String> {
    use smithay::input::keyboard::xkb;
    // xkbcommon's keysym for each character, legacy where layouts use one.
    let keysym = |c: char| match xkb::utf32_to_keysym(u32::from(c)) {
        k if k.raw() == 0 => pw_keymap::unicode_keysym(c),
        k => format!("0x{:x}", k.raw()),
    };
    pw_keymap::xkb_keymap(layout.keys.iter().map(|k| (k.code.as_str(), k.levels.as_slice(), k.dead.as_slice())), keysym)
}

#[cfg(test)]
mod tests {
    use smithay::input::keyboard::xkb;

    use super::*;

    /// What xkbcommon types for a key (by evdev code) with these modifier
    /// keys (evdev codes) held.
    fn typed(keymap: &xkb::Keymap, held: &[u32], evdev: u32) -> (String, String) {
        let mut state = xkb::State::new(keymap);
        for &m in held {
            state.update_key(xkb::Keycode::new(m + 8), xkb::KeyDirection::Down);
        }
        let key = xkb::Keycode::new(evdev + 8);
        (state.key_get_utf8(key), xkb::keysym_get_name(state.key_get_one_sym(key)))
    }

    fn compile(text: String) -> xkb::Keymap {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        xkb::Keymap::new_from_string(&context, text, xkb::KEYMAP_FORMAT_TEXT_V1, xkb::KEYMAP_COMPILE_NO_FLAGS).expect("the keymap compiles")
    }

    #[test]
    fn xkbcommon_types_a_german_table() {
        use pw_proto::common::KeyLevels;
        let key = |code: &str, levels: &[&str], dead: &[bool]| KeyLevels {
            code: code.into(),
            levels: levels.iter().map(|s| s.to_string()).collect(),
            dead: dead.to_vec(),
        };
        let de = KeyboardLayout {
            keys: vec![
                key("KeyY", &["z", "Z", "←", "¥"], &[]),
                key("KeyZ", &["y", "Y", "»", "›"], &[]),
                key("KeyQ", &["q", "Q", "@", "Ω"], &[]),
                key("Equal", &["´", "`"], &[true, true]),
                key("Digit7", &["7", "/", "{", "⅞"], &[]),
                key("Minus", &["ß", "?", "\\", "ẞ"], &[]),
                key("IntlBackslash", &["<", ">", "|"], &[]),
            ],
        };
        let keymap = compile(keymap(&de).expect("a keymap"));
        let (shift, altgr, caps) = (42, 100, 58);
        let (y, z, q, equal, seven, minus, lsgt, a) = (21, 44, 16, 13, 8, 12, 86, 30);
        let s = |t: &str, n: &str| (t.to_string(), n.to_string());
        assert_eq!(typed(&keymap, &[], y), s("z", "z"));
        assert_eq!(typed(&keymap, &[shift], y), s("Z", "Z"));
        assert_eq!(typed(&keymap, &[caps], y), s("Z", "Z"), "a letter follows Caps Lock");
        assert_eq!(typed(&keymap, &[altgr], y), s("←", "leftarrow"));
        assert_eq!(typed(&keymap, &[shift, altgr], y), s("¥", "yen"));
        assert_eq!(typed(&keymap, &[], z), s("y", "y"));
        assert_eq!(typed(&keymap, &[altgr], q), s("@", "at"));
        assert_eq!(typed(&keymap, &[], equal).1, "dead_acute");
        assert_eq!(typed(&keymap, &[shift], equal).1, "dead_grave");
        assert_eq!(typed(&keymap, &[shift], seven), s("/", "slash"));
        assert_eq!(typed(&keymap, &[caps], seven), s("7", "7"), "not a letter: Caps Lock leaves it");
        assert_eq!(typed(&keymap, &[altgr], seven), s("{", "braceleft"));
        assert_eq!(typed(&keymap, &[], minus), s("ß", "ssharp"));
        assert_eq!(typed(&keymap, &[shift, altgr], minus).0, "ẞ");
        assert_eq!(typed(&keymap, &[shift, altgr], q), s("Ω", "Greek_OMEGA"));
        assert_eq!(typed(&keymap, &[shift], lsgt), s(">", "greater"));
        // Keys the table doesn't name keep US's.
        assert_eq!(typed(&keymap, &[], a), s("a", "a"));
        assert_eq!(typed(&keymap, &[], 28).1, "Return");
        assert_eq!(typed(&keymap, &[], 100).1, "ISO_Level3_Shift", "Right Alt is AltGr");
    }

    #[test]
    fn without_third_levels_right_alt_stays_alt() {
        let us = KeyboardLayout {
            keys: vec![pw_proto::common::KeyLevels { code: "KeyA".into(), levels: vec!["a".into(), "A".into()], dead: vec![] }],
        };
        let keymap = compile(keymap(&us).expect("a keymap"));
        assert_eq!(typed(&keymap, &[], 100).1, "Alt_R");
        assert_eq!(super::keymap(&KeyboardLayout::default()), None);
    }
}
