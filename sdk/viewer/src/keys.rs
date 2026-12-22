//! Key events as the protocol has them (decision 23): the physical key as
//! W3C `KeyboardEvent.code`, the layout's meaning as `KeyboardEvent.key`,
//! and the key a shortcut means whatever the layout (a US layout's). Every
//! viewer's platform layer maps its keys through here.

use pw_proto::common::{InputEvent, Key, Modifiers, TextEdit};

/// The key's character in a US (Latin) layout, unshifted, for shortcuts:
/// "KeyZ" is "z" and "Minus" is "-" whatever the user's layout puts there.
pub fn shortcut_key(code: &str) -> Option<String> {
    if let Some(rest) = code.strip_prefix("Key").or_else(|| code.strip_prefix("Digit")) {
        return (rest.len() == 1).then(|| rest.to_ascii_lowercase());
    }
    let c = match code {
        "Minus" => "-",
        "Equal" => "=",
        "BracketLeft" => "[",
        "BracketRight" => "]",
        "Backslash" | "IntlBackslash" => "\\",
        "Semicolon" => ";",
        "Quote" => "'",
        "Backquote" => "`",
        "Comma" => ",",
        "Period" => ".",
        "Slash" => "/",
        "Space" => " ",
        _ => return None,
    };
    Some(c.to_string())
}

/// The protocol's modifier bits.
pub fn modifiers(shift: bool, control: bool, alt: bool, meta: bool) -> Modifiers {
    let bit = |on: bool, b: u32| if on { b } else { 0 };
    Modifiers(bit(shift, Modifiers::SHIFT) | bit(control, Modifiers::CONTROL) | bit(alt, Modifiers::ALT) | bit(meta, Modifiers::META))
}

/// A key press or release, then (pressed, if the layout makes text of it)
/// the text it types. `code` is W3C's, `key` the layout's name or character.
pub fn events(code: String, key: String, pressed: bool, repeat: bool, modifiers: Modifiers, text: Option<&str>) -> Vec<InputEvent> {
    let mut out = vec![InputEvent::Key(Key {
        shortcut_key: shortcut_key(&code).unwrap_or_else(|| key.clone()),
        code,
        key,
        pressed,
        repeat,
        modifiers,
        composing: false,
    })];
    // A repeat's text is the SDK's to send (the press's, with each repeat it paces).
    if let Some(text) = text.filter(|t| pressed && !repeat && !t.is_empty() && !t.chars().any(char::is_control)) {
        // Revision 0: at the app's current caret (this viewer doesn't mirror the field yet).
        out.push(InputEvent::Text(TextEdit::commit(0, text.to_string())));
    }
    out
}

/// A Mac's Command key as the session's Ctrl, for viewers on macOS (and
/// browsers there), where people's shortcuts are Command's: Cmd+C copies,
/// Cmd+W closes. Control then is the session's Super, so the session's own
/// shortcuts (desktop mode's Super+arrows) stay in reach. The two keys'
/// codes, names and modifier bits swap, in a key event and in the
/// modifiers it carries; other events pass as they are. A viewer's
/// platform layer applies it to the physical keys it reads (not to keys
/// the viewer makes itself, such as the on-screen keyboard's); it's the
/// device's setting, on by default on a Mac (keyboard-and-ime.md).
pub fn command_as_control(event: InputEvent) -> InputEvent {
    let InputEvent::Key(mut k) = event else { return event };
    k.code = match k.code.as_str() {
        "MetaLeft" | "OSLeft" => "ControlLeft".into(),
        "MetaRight" | "OSRight" => "ControlRight".into(),
        "ControlLeft" => "MetaLeft".into(),
        "ControlRight" => "MetaRight".into(),
        _ => k.code,
    };
    let swap = |name: &mut String| match name.as_str() {
        "Meta" | "OS" => *name = "Control".into(),
        "Control" => *name = "Meta".into(),
        _ => {}
    };
    swap(&mut k.key);
    swap(&mut k.shortcut_key);
    let m = k.modifiers.0;
    let (control, meta) = (m & Modifiers::CONTROL != 0, m & Modifiers::META != 0);
    k.modifiers = Modifiers(
        (m & !(Modifiers::CONTROL | Modifiers::META))
            | if meta { Modifiers::CONTROL } else { 0 }
            | if control { Modifiers::META } else { 0 },
    );
    InputEvent::Key(k)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: &str, name: &str, modifiers: u32) -> InputEvent {
        events(code.into(), name.into(), true, false, Modifiers(modifiers), None).remove(0)
    }

    #[test]
    fn command_is_the_sessions_control_and_control_its_super() {
        // Cmd, then Cmd+C: Ctrl, then Ctrl+C.
        assert_eq!(command_as_control(key("MetaLeft", "Meta", Modifiers::META)), key("ControlLeft", "Control", Modifiers::CONTROL));
        assert_eq!(command_as_control(key("MetaRight", "Meta", Modifiers::META)), key("ControlRight", "Control", Modifiers::CONTROL));
        assert_eq!(command_as_control(key("KeyC", "c", Modifiers::META)), key("KeyC", "c", Modifiers::CONTROL));
        // Control+Left: Super+Left.
        assert_eq!(command_as_control(key("ControlLeft", "Control", Modifiers::CONTROL)), key("MetaLeft", "Meta", Modifiers::META));
        assert_eq!(command_as_control(key("ArrowLeft", "ArrowLeft", Modifiers::CONTROL)), key("ArrowLeft", "ArrowLeft", Modifiers::META));
        // Both, with Shift and Option: both still, Shift and Alt as they were.
        let all = Modifiers::SHIFT | Modifiers::CONTROL | Modifiers::ALT | Modifiers::META;
        assert_eq!(command_as_control(key("KeyZ", "z", all)), key("KeyZ", "z", all));
        let cmd_shift = Modifiers::SHIFT | Modifiers::META;
        assert_eq!(command_as_control(key("KeyZ", "Z", cmd_shift)), key("KeyZ", "Z", Modifiers::SHIFT | Modifiers::CONTROL));
        // Older browsers' name for the key.
        assert_eq!(command_as_control(key("OSLeft", "OS", Modifiers::META)), key("ControlLeft", "Control", Modifiers::CONTROL));
        // Not keys: as they are.
        let text = InputEvent::Text(TextEdit::commit(0, "a"));
        assert_eq!(command_as_control(text.clone()), text);
    }

    proptest::proptest! {
        /// Twice is as it was, for every modifier set and the keys it swaps.
        #[test]
        fn command_as_control_twice_is_nothing(bits in 0u32..16, i in 0usize..6) {
            let (code, name) = [("MetaLeft", "Meta"), ("MetaRight", "Meta"), ("ControlLeft", "Control"), ("ControlRight", "Control"), ("KeyA", "a"), ("Enter", "Enter")][i];
            let k = key(code, name, bits);
            proptest::prop_assert_eq!(command_as_control(command_as_control(k.clone())), k);
        }
    }

    #[test]
    fn a_letter_types_text_and_shortcuts_follow_the_us_layout() {
        let events = events("KeyZ".into(), "y".into(), true, false, Modifiers::default(), Some("y"));
        let [InputEvent::Key(k), InputEvent::Text(_)] = &events[..] else { panic!("{events:?}") };
        assert_eq!((k.key.as_str(), k.shortcut_key.as_str()), ("y", "z"), "a German layout's Z key");
        // Released, or a control character (Enter's "\r"): no text.
        assert_eq!(super::events("KeyZ".into(), "y".into(), false, false, Modifiers::default(), Some("y")).len(), 1);
        assert_eq!(super::events("Enter".into(), "Enter".into(), true, false, Modifiers::default(), Some("\r")).len(), 1);
    }

    #[test]
    fn punctuations_shortcut_key_is_unshifted() {
        let shifted = modifiers(true, false, false, false);
        let events = events("Minus".into(), "_".into(), true, false, shifted, Some("_"));
        let InputEvent::Key(k) = &events[0] else { panic!("{events:?}") };
        assert_eq!((k.key.as_str(), k.shortcut_key.as_str()), ("_", "-"));
        assert_eq!(shortcut_key("Slash").as_deref(), Some("/"));
        assert_eq!(shortcut_key("Space").as_deref(), Some(" "));
        assert_eq!(shortcut_key("F1"), None, "named keys keep their name");
    }
}
