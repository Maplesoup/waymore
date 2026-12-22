//! The driving viewer's keyboard layout table (decision 23) as the seats'
//! keymap, so apps read the device's layout from their keycodes: a German
//! viewer's Z (W3C `KeyY`) types "z" here too. The table is compiled by
//! `pw_keymap::xkb_keymap`, on a US layout, each character's keysym
//! xkbcommon's (`EuroSign`, not `U20AC`), as real layouts have them.

use pw_libap::KeyboardLayout;

/// The keymap for a viewer's table, or `None` for the bridge's own layout
/// (the table empty, or nothing in it usable).
pub fn keymap(layout: &KeyboardLayout) -> Option<String> {
    pw_keymap::xkb_keymap(layout.keys.iter().map(|k| (k.code.as_str(), k.levels.as_slice(), k.dead.as_slice())), keysym)
}

/// Keys no viewer sends, for characters no key types: evdev codes no W3C
/// code has (`pw_keymap::code_from_evdev`), below 248 since X clients take
/// keycodes up to 255 (evdev + 8). A commit for a client without text input
/// (an X11 app, through Xwayland) types each such character by binding it
/// to one of them, as `xdotool type` and wtype do.
pub const SPARES: usize = 32;

/// The spare keys' evdev codes: 216 to 247.
pub fn spare_key(slot: usize) -> u32 {
    247 - (slot % SPARES) as u32
}

/// xkbcommon's keysym for a character, legacy where layouts use one.
fn keysym(c: char) -> String {
    use smithay::input::keyboard::xkb;
    match xkb::utf32_to_keysym(u32::from(c)) {
        k if k.raw() == 0 => pw_keymap::unicode_keysym(c),
        k => format!("0x{:x}", k.raw()),
    }
}

/// The keymap the seat has (the viewer's table's, `keymap`, or the names
/// given), its spare keys typing these characters (by slot), compiled and
/// written out by xkbcommon; `None` if it doesn't compile.
pub fn with_spares(table: Option<&str>, names: (&str, &str, Option<&str>), spares: &[Option<char>]) -> Option<String> {
    use smithay::input::keyboard::xkb;
    let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let base = match table {
        Some(text) => xkb::Keymap::new_from_string(&context, text.to_string(), xkb::KEYMAP_FORMAT_TEXT_V1, xkb::KEYMAP_COMPILE_NO_FLAGS),
        None => {
            let (layout, variant, options) = names;
            xkb::Keymap::new_from_names(&context, "", "", layout, variant, options.map(str::to_string), xkb::KEYMAP_COMPILE_NO_FLAGS)
        }
    }?;
    let mut text = base.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
    // xkbcommon writes each section closed by "};" on a line of its own.
    let symbols = text.find("xkb_symbols")?;
    let end = symbols + text[symbols..].find("\n};")? + 1;
    let keys: String = spares
        .iter()
        .enumerate()
        .filter_map(|(slot, c)| Some((spare_key(slot), (*c)?)))
        .map(|(evdev, c)| format!("\treplace key <I{}> {{ type= \"ONE_LEVEL\", symbols[Group1]= [ {} ] }};\n", evdev + 8, keysym(c)))
        .collect();
    text.insert_str(end, &keys);
    Some(text)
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

    #[test]
    fn spare_keys_type_what_no_key_does() {
        for slot in 0..SPARES {
            assert_eq!(pw_keymap::code_from_evdev(spare_key(slot)), None, "no viewer sends a spare key");
            assert!(spare_key(slot) + 8 <= 255, "X clients take it");
        }
        let mut spares = [None; SPARES];
        spares[0] = Some('é');
        spares[1] = Some('日');
        spares[SPARES - 1] = Some('€');
        // On the bridge's own layout, given by names.
        let keymap = compile(with_spares(None, ("us", "", None), &spares).expect("a keymap"));
        let s = |a: &str, b: &str| (a.to_string(), b.to_string());
        let shift = 42;
        assert_eq!(typed(&keymap, &[], spare_key(0)), s("é", "eacute"));
        assert_eq!(typed(&keymap, &[shift], spare_key(0)), s("é", "eacute"), "one level: Shift held changes nothing");
        assert_eq!(typed(&keymap, &[], spare_key(1)).0, "日");
        assert_eq!(typed(&keymap, &[], spare_key(SPARES - 1)), s("€", "EuroSign"));
        assert_eq!(typed(&keymap, &[], 30).0, "a", "the layout's own keys as they were");
        // On a viewer's table.
        let de = KeyboardLayout {
            keys: vec![pw_proto::common::KeyLevels { code: "KeyY".into(), levels: vec!["z".into(), "Z".into()], dead: vec![] }],
        };
        let table = keymap_text(&de);
        let keymap = compile(with_spares(Some(&table), ("us", "", None), &spares).expect("a keymap"));
        assert_eq!(typed(&keymap, &[], 21).0, "z");
        assert_eq!(typed(&keymap, &[], spare_key(0)).0, "é");
    }

    fn keymap_text(layout: &KeyboardLayout) -> String {
        keymap(layout).expect("a keymap")
    }
}
