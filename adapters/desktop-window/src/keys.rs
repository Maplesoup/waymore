//! Key events as the protocol has them (decision 23): the mapping is the
//! viewer SDK's (`pw_viewer_sdk::keys`); here, XKB's names for keys.

pub use pw_viewer_sdk::keys::{events, modifiers};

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
    fn xkb_names_become_w3c_names() {
        assert_eq!(named_key("BackSpace"), Some("Backspace"));
        assert_eq!(named_key("Prior"), Some("PageUp"));
        assert_eq!(named_key("a"), None);
    }
}
