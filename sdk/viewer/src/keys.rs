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

#[cfg(test)]
mod tests {
    use super::*;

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
