//! Prints every key press it gets, and the text typed, as a line each:
//!
//!     key <code> <key> <modifiers> <shortcut key>
//!     text <text>
//!     layout <n> keys: <code>=<levels, comma-separated> ...
//!
//! (modifiers as letters: S shift, C control, A alt, M meta; "-" for none;
//! a layout line for each keyboard layout table the driving viewer sends,
//! decision 23, a few of its keys, dead ones marked †), for checking a
//! viewer's keyboard against what apps should get (`scripts/windows-vm.sh
//! keys`). Spaces in a key are written as `␠`. It
//! asks for the desktop's shortcuts, as a VM client would, so the keys a
//! desktop keeps for itself (the Windows key, Alt+Tab) reach it too.
//!
//!     cargo run -p pw-libap --example keys

use std::time::Duration;

use pw_libap::{Connection, Event, InputEvent, Modifiers, TextEdit};

const W: u32 = 360;
const H: u32 = 120;

fn word(s: &str) -> String {
    if s.is_empty() { "∅".into() } else { s.replace(' ', "␠") }
}

fn main() -> Result<(), pw_libap::Error> {
    let mut conn = Connection::connect("org.post-wayland.Keys")?;
    let window = conn.create_window("Keys", W, H)?;
    conn.commit(window, W, H, 1.0, &[0xc0; (W * H * 4) as usize], &[], 0)?;
    conn.inhibit_shortcuts(window, true)?;
    loop {
        match conn.wait_event(Duration::from_millis(100)) {
            Some(Event::Input { event: InputEvent::Key(k), .. }) if k.pressed => {
                let m = k.modifiers;
                let mods: String = [(Modifiers::SHIFT, 'S'), (Modifiers::CONTROL, 'C'), (Modifiers::ALT, 'A'), (Modifiers::META, 'M')]
                    .into_iter()
                    .filter(|(bit, _)| m.contains(*bit))
                    .map(|(_, c)| c)
                    .collect();
                let mods = if mods.is_empty() { "-".to_string() } else { mods };
                println!("key {} {} {} {}", k.code, word(&k.key), mods, word(&k.shortcut_key));
            }
            Some(Event::Input { event: InputEvent::Text(TextEdit::Commit { text, .. }), .. }) => println!("text {}", word(&text)),
            Some(Event::KeyboardLayout(layout)) => {
                let shown: Vec<String> = ["KeyY", "KeyQ", "Semicolon", "Equal", "Digit2"]
                    .iter()
                    .filter_map(|code| layout.keys.iter().find(|k| k.code == *code))
                    .map(|k| {
                        let levels: Vec<String> = k
                            .levels
                            .iter()
                            .zip(k.dead.iter().chain(std::iter::repeat(&false)))
                            .map(|(l, &d)| format!("{}{}", word(l), if d { "†" } else { "" }))
                            .collect();
                        format!("{}={}", k.code, levels.join(","))
                    })
                    .collect();
                println!("layout {} keys: {}", layout.keys.len(), shown.join(" "));
            }
            Some(Event::Disconnected) => return Ok(()),
            _ => {}
        }
    }
}
