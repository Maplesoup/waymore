//! The session's clipboard, seen from an app (decision 27): a window whose
//! title is the clipboard's text whenever it changes, and each type it has
//! printed (text as itself, HTML as itself, a PNG by its size, files by
//! their URIs: copied on a viewer's device, their copies in the session). C copies
//! "copied in the session" to it, H that as HTML too, I a 4 by 2 PNG, F
//! the files given as its arguments (as a file manager copies them: their
//! `text/uri-list`; pasted on a device, their contents go too, draft 48),
//! which it also copies as it starts.
//! Paste into another program on the viewer's device to see it arrive there.
//!
//!     cargo run -p pw-libap --example clipboard [FILE...]

use std::time::Duration;

use pw_libap::{Connection, Event, InputEvent, Selection};

const TEXT: &str = "text/plain;charset=utf-8";
const HTML: &str = "text/html";
const PNG: &str = "image/png";
const URIS: &str = "text/uri-list";
const COPIED: &str = "copied in the session";
const COPIED_HTML: &str = "<b>copied</b> in the <i>session</i>";
const W: u32 = 360;
const H: u32 = 120;

/// The image I copies: red, green, blue, white over black, grey,
/// half-transparent red and clear.
fn image() -> Vec<u8> {
    let rgba = [
        255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255, //
        0, 0, 0, 255, 128, 128, 128, 255, 255, 0, 0, 128, 0, 0, 0, 0,
    ];
    let mut out = Vec::new();
    let mut e = png::Encoder::new(&mut out, 4, 2);
    e.set_color(png::ColorType::Rgba);
    e.set_depth(png::BitDepth::Eight);
    e.write_header().and_then(|mut w| w.write_image_data(&rgba)).expect("a PNG");
    out
}

/// What a type's data is, in a line.
fn describe(mime: &str, data: &[u8]) -> String {
    if mime == PNG {
        let mut reader = match png::Decoder::new(std::io::Cursor::new(data)).read_info() {
            Ok(r) => r,
            Err(e) => return format!("not a PNG ({e})"),
        };
        let mut buf = vec![0; reader.output_buffer_size()];
        return match reader.next_frame(&mut buf) {
            Ok(f) => format!("{}x{} {:?} {:02x?}", f.width, f.height, f.color_type, &buf[..f.buffer_size().min(32)]),
            Err(e) => format!("not a PNG ({e})"),
        };
    }
    // A file list, a line: its URIs.
    if mime == URIS {
        return String::from_utf8_lossy(data).split_whitespace().collect::<Vec<_>>().join(" ");
    }
    String::from_utf8_lossy(data).into_owned()
}

fn main() -> Result<(), pw_libap::Error> {
    // F's files, as file:// URIs (their paths' bytes outside a URI's
    // unreserved ones escaped).
    let files: String = std::env::args()
        .skip(1)
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .map(|p| {
            let mut uri = String::from("file://");
            for &b in p.as_os_str().as_encoded_bytes() {
                if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
                    uri.push(b as char);
                } else {
                    uri.push_str(&format!("%{b:02X}"));
                }
            }
            uri + "\r\n"
        })
        .collect();
    let mut conn = Connection::connect("org.post-wayland.Clipboard")?;
    let window = conn.create_window("Clipboard", W, H)?;
    conn.commit(window, W, H, 1.0, &[0xe0; (W * H * 4) as usize], &[], 0)?;
    let mut reads: Vec<String> = Vec::new();
    let mut offered: Vec<&str> = vec![TEXT];
    if !files.is_empty() {
        offered = vec![URIS];
        conn.clipboard_offer(Selection::Clipboard, vec![URIS.to_string()], false)?;
        println!("copied: {URIS}");
    }
    loop {
        match conn.wait_event(Duration::from_millis(100)) {
            // Another app or a viewer's device copied: read what it has.
            Some(Event::ClipboardOffered { selection: Selection::Clipboard, types, .. }) => {
                println!("offered: {}", types.join(" "));
                reads.clear();
                for mime in types.iter().filter(|t| t.starts_with("text/plain") || *t == HTML || *t == PNG || *t == URIS) {
                    reads.push(mime.clone());
                    conn.clipboard_read(reads.len() as u32, Selection::Clipboard, mime)?;
                }
            }
            Some(Event::ClipboardContents { request, data: Some(data), .. }) => {
                let Some(mime) = reads.get(request as usize - 1) else { continue };
                println!("clipboard {mime} {} bytes: {}", data.len(), describe(mime, &data));
                if mime.starts_with("text/plain") {
                    conn.set_title(window, &format!("Clipboard: {}", String::from_utf8_lossy(&data)))?;
                }
            }
            Some(Event::Input { event: InputEvent::Key(k), .. }) if k.pressed => {
                offered = match k.code.as_str() {
                    "KeyC" => vec![TEXT],
                    "KeyH" => vec![HTML, TEXT],
                    "KeyI" => vec![PNG],
                    "KeyF" if !files.is_empty() => vec![URIS],
                    _ => continue,
                };
                conn.clipboard_offer(Selection::Clipboard, offered.iter().map(|t| t.to_string()).collect(), false)?;
                println!("copied: {}", offered.join(" "));
            }
            Some(Event::ClipboardRequest { request, mime, .. }) => {
                let data = match mime.as_str() {
                    _ if !offered.contains(&mime.as_str()) => None,
                    HTML => Some(COPIED_HTML.as_bytes().to_vec()),
                    PNG => Some(image()),
                    URIS => Some(files.clone().into_bytes()),
                    _ => Some(COPIED.as_bytes().to_vec()),
                };
                conn.clipboard_data(request, data)?;
            }
            Some(Event::CloseRequested { .. } | Event::Disconnected) => return Ok(()),
            _ => {}
        }
    }
}
