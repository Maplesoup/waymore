//! The desktop's keyboard layout as the protocol's table (decision 23):
//! per printable key, its value at up to four levels (none, Shift, AltGr,
//! Shift+AltGr), dead keys marked, read from the desktop's XKB keymap at
//! its active layout, so a bridge types as the device does
//! (`pw_keymap::xkb_keymap` compiles it back).

use pw_proto::common::{KeyLevels, KeyboardLayout};
use xkbcommon::xkb;

/// The table of `keymap` (its text form, as `wl_keyboard` gives it) at
/// layout `group`; None if it doesn't compile.
pub(crate) fn from_keymap(keymap: String, group: u32) -> Option<KeyboardLayout> {
    let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let keymap = xkb::Keymap::new_from_string(&context, keymap, xkb::KEYMAP_FORMAT_TEXT_V1, xkb::KEYMAP_COMPILE_NO_FLAGS)?;
    Some(table(&keymap, group))
}

/// The table of the layout XKB names this way (an X display's
/// `_XKB_RULES_NAMES`) at layout `group`; None if xkbcommon can't compile
/// it.
pub(crate) fn from_names(
    rules: &str,
    model: &str,
    layout: &str,
    variant: &str,
    options: Option<String>,
    group: u32,
) -> Option<KeyboardLayout> {
    let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let keymap = xkb::Keymap::new_from_names(&context, rules, model, layout, variant, options, xkb::KEYMAP_COMPILE_NO_FLAGS)?;
    Some(table(&keymap, group))
}

fn table(keymap: &xkb::Keymap, group: u32) -> KeyboardLayout {
    let mut keys = Vec::new();
    for (code, evdev) in pw_keymap::printable_keys() {
        let key = xkb::Keycode::new(evdev + 8);
        let count = keymap.num_levels_for_key(key, group).min(4);
        let (mut levels, mut dead) = (Vec::new(), Vec::new());
        for level in 0..count {
            let (value, is_dead) = match keymap.key_get_syms_by_level(key, group, level) {
                [sym] => {
                    let name = xkb::keysym_get_name(*sym);
                    match pw_keymap::diacritic(&name) {
                        Some(c) => (c.to_string(), true),
                        None => (
                            char::from_u32(xkb::keysym_to_utf32(*sym)).filter(|c| !c.is_control()).map(String::from).unwrap_or_default(),
                            false,
                        ),
                    }
                }
                _ => (String::new(), false),
            };
            levels.push(value);
            dead.push(is_dead);
        }
        // Trailing empty levels say nothing.
        while levels.last().is_some_and(String::is_empty) {
            levels.pop();
            dead.pop();
        }
        if levels.first().is_some_and(|l| !l.is_empty()) {
            let dead = if dead.contains(&true) { dead } else { Vec::new() };
            keys.push(KeyLevels { code: code.into(), levels, dead });
        }
    }
    KeyboardLayout { keys }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// xkeyboard-config's layout by name, as a desktop would give it.
    fn named(layout: &str, variant: &str) -> Option<String> {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_names(&context, "", "pc105", layout, variant, None, xkb::KEYMAP_COMPILE_NO_FLAGS)?;
        Some(keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1))
    }

    fn levels<'a>(table: &'a KeyboardLayout, code: &str) -> (Vec<&'a str>, &'a [bool]) {
        let k = table.keys.iter().find(|k| k.code == code).unwrap_or_else(|| panic!("no {code}"));
        (k.levels.iter().map(String::as_str).collect(), &k.dead)
    }

    #[test]
    fn a_german_desktops_table() {
        let Some(de) = named("de", "") else { return println!("layout_table: no xkeyboard-config: skipped") };
        let table = from_keymap(de, 0).unwrap();
        assert_eq!(levels(&table, "KeyY").0, ["z", "Z", "←", "¥"]);
        assert_eq!(levels(&table, "KeyQ").0[..3], ["q", "Q", "@"]);
        assert_eq!(levels(&table, "Digit7").0[..3], ["7", "/", "{"]);
        assert_eq!(levels(&table, "Semicolon").0[..2], ["ö", "Ö"]);
        let (equal, dead) = levels(&table, "Equal");
        assert_eq!((&equal[..2], &dead[..2]), (&["´", "`"][..], &[true, true][..]), "dead acute and grave");
        assert_eq!(levels(&table, "Backquote").1.first(), Some(&true), "dead circumflex");
        assert!(table.keys.iter().all(|k| k.levels.len() <= 4));
        // And back: the bridge's keymap from it types the same.
        let keys = table.keys.iter().map(|k| (k.code.as_str(), k.levels.as_slice(), k.dead.as_slice()));
        let again = from_keymap(pw_keymap::xkb_keymap(keys, pw_keymap::unicode_keysym).unwrap(), 0).unwrap();
        assert_eq!(again, table, "a table survives the bridge's keymap");
    }

    #[test]
    fn the_active_layout_of_several() {
        let Some(both) = named("us,fr", "") else { return };
        assert_eq!(levels(&from_keymap(both.clone(), 0).unwrap(), "KeyQ").0[..2], ["q", "Q"]);
        assert_eq!(levels(&from_keymap(both, 1).unwrap(), "KeyQ").0[..2], ["a", "A"], "French's A where US has Q");
        assert_eq!(from_keymap("not a keymap".into(), 0), None);
        let named = from_names("evdev", "pc105", "us,fr", "", None, 1).unwrap();
        assert_eq!(levels(&named, "KeyQ").0[..2], ["a", "A"], "by the X display's names");
    }
}
