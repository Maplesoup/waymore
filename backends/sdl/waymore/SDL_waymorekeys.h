/*
  waymore's SDL video driver. Copyright the waymore authors.

  Under the zlib license, as SDL is: this software is provided 'as-is',
  without any express or implied warranty. Permission is granted to anyone
  to use it for any purpose, including commercial applications, and to
  alter and redistribute it freely, subject to: 1. the origin of this
  software must not be misrepresented; 2. altered versions must be plainly
  marked as such; 3. this notice may not be removed or altered from any
  source distribution.

  Not part of SDL, and not offered to it: SDL doesn't take generated code.
*/

// W3C KeyboardEvent.code names, as waymore sends keys, to SDL scancodes
// (USB HID usages). Codes not listed are SDL_SCANCODE_UNKNOWN.

#ifndef SDL_waymorekeys_h_
#define SDL_waymorekeys_h_

static const struct
{
    const char *code;
    SDL_Scancode scancode;
} WAYMORE_keys[] = {
    { "KeyA", SDL_SCANCODE_A }, { "KeyB", SDL_SCANCODE_B }, { "KeyC", SDL_SCANCODE_C },
    { "KeyD", SDL_SCANCODE_D }, { "KeyE", SDL_SCANCODE_E }, { "KeyF", SDL_SCANCODE_F },
    { "KeyG", SDL_SCANCODE_G }, { "KeyH", SDL_SCANCODE_H }, { "KeyI", SDL_SCANCODE_I },
    { "KeyJ", SDL_SCANCODE_J }, { "KeyK", SDL_SCANCODE_K }, { "KeyL", SDL_SCANCODE_L },
    { "KeyM", SDL_SCANCODE_M }, { "KeyN", SDL_SCANCODE_N }, { "KeyO", SDL_SCANCODE_O },
    { "KeyP", SDL_SCANCODE_P }, { "KeyQ", SDL_SCANCODE_Q }, { "KeyR", SDL_SCANCODE_R },
    { "KeyS", SDL_SCANCODE_S }, { "KeyT", SDL_SCANCODE_T }, { "KeyU", SDL_SCANCODE_U },
    { "KeyV", SDL_SCANCODE_V }, { "KeyW", SDL_SCANCODE_W }, { "KeyX", SDL_SCANCODE_X },
    { "KeyY", SDL_SCANCODE_Y }, { "KeyZ", SDL_SCANCODE_Z },
    { "Digit1", SDL_SCANCODE_1 }, { "Digit2", SDL_SCANCODE_2 }, { "Digit3", SDL_SCANCODE_3 },
    { "Digit4", SDL_SCANCODE_4 }, { "Digit5", SDL_SCANCODE_5 }, { "Digit6", SDL_SCANCODE_6 },
    { "Digit7", SDL_SCANCODE_7 }, { "Digit8", SDL_SCANCODE_8 }, { "Digit9", SDL_SCANCODE_9 },
    { "Digit0", SDL_SCANCODE_0 },
    { "Enter", SDL_SCANCODE_RETURN }, { "Escape", SDL_SCANCODE_ESCAPE },
    { "Backspace", SDL_SCANCODE_BACKSPACE }, { "Tab", SDL_SCANCODE_TAB },
    { "Space", SDL_SCANCODE_SPACE }, { "Minus", SDL_SCANCODE_MINUS },
    { "Equal", SDL_SCANCODE_EQUALS }, { "BracketLeft", SDL_SCANCODE_LEFTBRACKET },
    { "BracketRight", SDL_SCANCODE_RIGHTBRACKET }, { "Backslash", SDL_SCANCODE_BACKSLASH },
    { "IntlHash", SDL_SCANCODE_NONUSHASH }, { "Semicolon", SDL_SCANCODE_SEMICOLON },
    { "Quote", SDL_SCANCODE_APOSTROPHE }, { "Backquote", SDL_SCANCODE_GRAVE },
    { "Comma", SDL_SCANCODE_COMMA }, { "Period", SDL_SCANCODE_PERIOD },
    { "Slash", SDL_SCANCODE_SLASH }, { "CapsLock", SDL_SCANCODE_CAPSLOCK },
    { "F1", SDL_SCANCODE_F1 }, { "F2", SDL_SCANCODE_F2 }, { "F3", SDL_SCANCODE_F3 },
    { "F4", SDL_SCANCODE_F4 }, { "F5", SDL_SCANCODE_F5 }, { "F6", SDL_SCANCODE_F6 },
    { "F7", SDL_SCANCODE_F7 }, { "F8", SDL_SCANCODE_F8 }, { "F9", SDL_SCANCODE_F9 },
    { "F10", SDL_SCANCODE_F10 }, { "F11", SDL_SCANCODE_F11 }, { "F12", SDL_SCANCODE_F12 },
    { "F13", SDL_SCANCODE_F13 }, { "F14", SDL_SCANCODE_F14 }, { "F15", SDL_SCANCODE_F15 },
    { "F16", SDL_SCANCODE_F16 }, { "F17", SDL_SCANCODE_F17 }, { "F18", SDL_SCANCODE_F18 },
    { "F19", SDL_SCANCODE_F19 }, { "F20", SDL_SCANCODE_F20 }, { "F21", SDL_SCANCODE_F21 },
    { "F22", SDL_SCANCODE_F22 }, { "F23", SDL_SCANCODE_F23 }, { "F24", SDL_SCANCODE_F24 },
    { "PrintScreen", SDL_SCANCODE_PRINTSCREEN }, { "ScrollLock", SDL_SCANCODE_SCROLLLOCK },
    { "Pause", SDL_SCANCODE_PAUSE }, { "Insert", SDL_SCANCODE_INSERT },
    { "Home", SDL_SCANCODE_HOME }, { "PageUp", SDL_SCANCODE_PAGEUP },
    { "Delete", SDL_SCANCODE_DELETE }, { "End", SDL_SCANCODE_END },
    { "PageDown", SDL_SCANCODE_PAGEDOWN }, { "ArrowRight", SDL_SCANCODE_RIGHT },
    { "ArrowLeft", SDL_SCANCODE_LEFT }, { "ArrowDown", SDL_SCANCODE_DOWN },
    { "ArrowUp", SDL_SCANCODE_UP }, { "NumLock", SDL_SCANCODE_NUMLOCKCLEAR },
    { "NumpadDivide", SDL_SCANCODE_KP_DIVIDE }, { "NumpadMultiply", SDL_SCANCODE_KP_MULTIPLY },
    { "NumpadSubtract", SDL_SCANCODE_KP_MINUS }, { "NumpadAdd", SDL_SCANCODE_KP_PLUS },
    { "NumpadEnter", SDL_SCANCODE_KP_ENTER }, { "Numpad1", SDL_SCANCODE_KP_1 },
    { "Numpad2", SDL_SCANCODE_KP_2 }, { "Numpad3", SDL_SCANCODE_KP_3 },
    { "Numpad4", SDL_SCANCODE_KP_4 }, { "Numpad5", SDL_SCANCODE_KP_5 },
    { "Numpad6", SDL_SCANCODE_KP_6 }, { "Numpad7", SDL_SCANCODE_KP_7 },
    { "Numpad8", SDL_SCANCODE_KP_8 }, { "Numpad9", SDL_SCANCODE_KP_9 },
    { "Numpad0", SDL_SCANCODE_KP_0 }, { "NumpadDecimal", SDL_SCANCODE_KP_PERIOD },
    { "NumpadEqual", SDL_SCANCODE_KP_EQUALS }, { "NumpadComma", SDL_SCANCODE_KP_COMMA },
    { "IntlBackslash", SDL_SCANCODE_NONUSBACKSLASH }, { "ContextMenu", SDL_SCANCODE_APPLICATION },
    { "Power", SDL_SCANCODE_POWER }, { "Help", SDL_SCANCODE_HELP },
    { "Again", SDL_SCANCODE_AGAIN }, { "Undo", SDL_SCANCODE_UNDO }, { "Cut", SDL_SCANCODE_CUT },
    { "Copy", SDL_SCANCODE_COPY }, { "Paste", SDL_SCANCODE_PASTE }, { "Find", SDL_SCANCODE_FIND },
    { "AudioVolumeMute", SDL_SCANCODE_MUTE }, { "AudioVolumeUp", SDL_SCANCODE_VOLUMEUP },
    { "AudioVolumeDown", SDL_SCANCODE_VOLUMEDOWN }, { "IntlRo", SDL_SCANCODE_INTERNATIONAL1 },
    { "KanaMode", SDL_SCANCODE_INTERNATIONAL2 }, { "IntlYen", SDL_SCANCODE_INTERNATIONAL3 },
    { "Convert", SDL_SCANCODE_INTERNATIONAL4 }, { "NonConvert", SDL_SCANCODE_INTERNATIONAL5 },
    { "Lang1", SDL_SCANCODE_LANG1 }, { "Lang2", SDL_SCANCODE_LANG2 },
    { "ControlLeft", SDL_SCANCODE_LCTRL }, { "ShiftLeft", SDL_SCANCODE_LSHIFT },
    { "AltLeft", SDL_SCANCODE_LALT }, { "MetaLeft", SDL_SCANCODE_LGUI },
    { "ControlRight", SDL_SCANCODE_RCTRL }, { "ShiftRight", SDL_SCANCODE_RSHIFT },
    { "AltRight", SDL_SCANCODE_RALT }, { "MetaRight", SDL_SCANCODE_RGUI },
    { "MediaTrackNext", SDL_SCANCODE_MEDIA_NEXT_TRACK },
    { "MediaTrackPrevious", SDL_SCANCODE_MEDIA_PREVIOUS_TRACK },
    { "MediaStop", SDL_SCANCODE_MEDIA_STOP }, { "MediaPlayPause", SDL_SCANCODE_MEDIA_PLAY_PAUSE },
    { "BrowserBack", SDL_SCANCODE_AC_BACK }, { "BrowserForward", SDL_SCANCODE_AC_FORWARD },
    { "BrowserRefresh", SDL_SCANCODE_AC_REFRESH }, { "BrowserSearch", SDL_SCANCODE_AC_SEARCH },
    { "BrowserHome", SDL_SCANCODE_AC_HOME }, { "Sleep", SDL_SCANCODE_SLEEP },
};

#endif // SDL_waymorekeys_h_
