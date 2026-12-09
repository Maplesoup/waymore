//! Key events as the protocol has them (decision 23): the physical key as
//! W3C `KeyboardEvent.code`, the layout's meaning as `KeyboardEvent.key`,
//! and the key a shortcut means whatever the layout (a US layout's).

use pw_proto::common::{InputEvent, Key, Modifiers, TextEdit};

/// The key's character in a US (Latin) layout, for shortcuts: "KeyZ" is "z"
/// whatever the user's layout puts there.
pub fn shortcut_key(code: &str) -> Option<String> {
    let rest = code.strip_prefix("Key").or_else(|| code.strip_prefix("Digit"))?;
    (rest.len() == 1).then(|| rest.to_ascii_lowercase())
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

/// W3C's name for a non-character key, from its XKB keysym name (the
/// Wayland backend's keys; winit names them itself). None: a character key,
/// or one W3C doesn't name.
pub fn named_key(keysym: &str) -> Option<&'static str> {
    Some(match keysym {
        "BackSpace" => "Backspace",
        "Tab" | "ISO_Left_Tab" => "Tab",
        "Return" | "KP_Enter" => "Enter",
        "Escape" => "Escape",
        "Delete" | "KP_Delete" => "Delete",
        "Insert" | "KP_Insert" => "Insert",
        "Home" | "KP_Home" => "Home",
        "End" | "KP_End" => "End",
        "Prior" | "KP_Prior" => "PageUp",
        "Next" | "KP_Next" => "PageDown",
        "Left" | "KP_Left" => "ArrowLeft",
        "Right" | "KP_Right" => "ArrowRight",
        "Up" | "KP_Up" => "ArrowUp",
        "Down" | "KP_Down" => "ArrowDown",
        "Shift_L" | "Shift_R" => "Shift",
        "Control_L" | "Control_R" => "Control",
        "Alt_L" | "Alt_R" => "Alt",
        "ISO_Level3_Shift" => "AltGraph",
        "Super_L" | "Super_R" | "Meta_L" | "Meta_R" => "Meta",
        "Caps_Lock" => "CapsLock",
        "Num_Lock" => "NumLock",
        "Scroll_Lock" => "ScrollLock",
        "Menu" => "ContextMenu",
        "Print" => "PrintScreen",
        "Pause" => "Pause",
        "F1" => "F1",
        "F2" => "F2",
        "F3" => "F3",
        "F4" => "F4",
        "F5" => "F5",
        "F6" => "F6",
        "F7" => "F7",
        "F8" => "F8",
        "F9" => "F9",
        "F10" => "F10",
        "F11" => "F11",
        "F12" => "F12",
        "XF86AudioMute" => "AudioVolumeMute",
        "XF86AudioLowerVolume" => "AudioVolumeDown",
        "XF86AudioRaiseVolume" => "AudioVolumeUp",
        "XF86AudioPlay" => "MediaPlayPause",
        "XF86AudioNext" => "MediaTrackNext",
        "XF86AudioPrev" => "MediaTrackPrevious",
        _ => return None,
    })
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
    fn xkb_names_become_w3c_names() {
        assert_eq!(named_key("BackSpace"), Some("Backspace"));
        assert_eq!(named_key("Prior"), Some("PageUp"));
        assert_eq!(named_key("a"), None);
    }
}
