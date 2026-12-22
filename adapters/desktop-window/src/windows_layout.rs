//! Windows' keyboard layout as the protocol's table (decision 23): what each
//! printable key types at the four levels (none, Shift, AltGr as Windows
//! has it, Ctrl+Alt, and Shift+AltGr), dead keys marked, by `ToUnicodeEx`
//! on the thread's layout, read again when the layout changes (the language
//! bar, Win+Space), so a bridge types as the device does.

#![allow(unsafe_code)]

use pw_proto::common::{KeyLevels, KeyboardLayout};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyboardLayout, HKL, MAPVK_VSC_TO_VK_EX, MapVirtualKeyExW, ToUnicodeEx, VK_CONTROL, VK_LCONTROL, VK_LSHIFT, VK_MENU, VK_RMENU,
    VK_SHIFT,
};

/// The layout told last (by its handle), to tell it again only on a change.
#[derive(Default)]
pub(crate) struct Layouts {
    told: Option<isize>,
}

impl Layouts {
    /// The thread's layout as a table, if it's another than last told.
    pub(crate) fn changed(&mut self) -> Option<KeyboardLayout> {
        // SAFETY: no pointers; 0 is this thread.
        let hkl = unsafe { GetKeyboardLayout(0) };
        let id = hkl.0 as isize;
        if self.told == Some(id) {
            return None;
        }
        self.told = Some(id);
        Some(table(hkl))
    }
}

/// The PC (set 1) scan code of a printable key: evdev's number, but for
/// the Japanese keys Linux numbers apart (Yen, and Ro, Brazil's slash too).
fn scan_code(code: &str, evdev: u32) -> u32 {
    match code {
        "IntlYen" => 0x7d,
        "IntlRo" => 0x73,
        _ => evdev,
    }
}

fn table(hkl: HKL) -> KeyboardLayout {
    let mut keys = Vec::new();
    let held = |keys: &[u16]| {
        let mut state = [0u8; 256];
        for &k in keys {
            state[usize::from(k)] = 0x80;
        }
        state
    };
    let (shift, altgr) = (&[VK_SHIFT.0, VK_LSHIFT.0][..], &[VK_CONTROL.0, VK_LCONTROL.0, VK_MENU.0, VK_RMENU.0][..]);
    let states = [held(&[]), held(shift), held(altgr), held(&[shift, altgr].concat())];
    for (code, evdev) in pw_keymap::printable_keys() {
        let scan = scan_code(code, evdev);
        // SAFETY: no pointers.
        let vk = unsafe { MapVirtualKeyExW(scan, MAPVK_VSC_TO_VK_EX, Some(hkl)) };
        if vk == 0 {
            continue;
        }
        let (mut levels, mut dead) = (Vec::new(), Vec::new());
        for state in &states {
            let mut buffer = [0u16; 8];
            // SAFETY: the state and buffer are ours, of the sizes the call
            // is given; flag 4 leaves the keyboard's dead-key state as it is.
            let n = unsafe { ToUnicodeEx(vk, scan, state, &mut buffer, 4, Some(hkl)) };
            let typed = String::from_utf16_lossy(&buffer[..n.unsigned_abs().min(8) as usize]);
            let mut chars = typed.chars();
            let one = chars.next().filter(|c| !c.is_control() && chars.next().is_none());
            levels.push(one.map(String::from).unwrap_or_default());
            dead.push(n < 0 && one.is_some());
        }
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
