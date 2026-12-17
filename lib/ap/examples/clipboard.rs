//! The session's clipboard, seen from an app (decision 27): a window whose
//! title is the clipboard's text whenever it changes (printed too), and C
//! copies "copied in the session" to it. Paste into another program on the
//! viewer's device to see it arrive there.
//!
//!     cargo run -p pw-libap --example clipboard

use std::time::Duration;

use pw_libap::{Connection, Event, InputEvent, Selection};

const TEXT: &str = "text/plain;charset=utf-8";
const COPIED: &str = "copied in the session";
const W: u32 = 360;
const H: u32 = 120;

fn main() -> Result<(), pw_libap::Error> {
    let mut conn = Connection::connect("org.post-wayland.Clipboard")?;
    let window = conn.create_window("Clipboard", W, H)?;
    conn.commit(window, W, H, 1.0, &[0xe0; (W * H * 4) as usize], &[], 0)?;
    let mut reads = 0u32;
    loop {
        match conn.wait_event(Duration::from_millis(100)) {
            // Another app or a viewer's device copied: read its text.
            Some(Event::ClipboardOffered { selection: Selection::Clipboard, types, .. }) => {
                if let Some(mime) = types.iter().find(|t| t.starts_with("text/plain")) {
                    reads += 1;
                    conn.clipboard_read(reads, Selection::Clipboard, mime)?;
                }
            }
            Some(Event::ClipboardContents { data: Some(data), .. }) => {
                let text = String::from_utf8_lossy(&data).into_owned();
                println!("clipboard: {text}");
                conn.set_title(window, &format!("Clipboard: {text}"))?;
            }
            Some(Event::Input { event: InputEvent::Key(k), .. }) if k.pressed && k.code == "KeyC" => {
                conn.clipboard_offer(Selection::Clipboard, vec![TEXT.to_string()], false)?;
                println!("copied: {COPIED}");
            }
            Some(Event::ClipboardRequest { request, mime, .. }) => {
                conn.clipboard_data(request, mime.starts_with("text/plain").then(|| COPIED.as_bytes().to_vec()))?;
            }
            Some(Event::CloseRequested { .. } | Event::Disconnected) => return Ok(()),
            _ => {}
        }
    }
}
