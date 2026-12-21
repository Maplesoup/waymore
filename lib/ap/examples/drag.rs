//! Drag and drop from an app (draft 33): press in the left half (blue) and
//! move to drag "dragged from the session" out, as text and HTML; drop
//! text, HTML or files anywhere on the window to see what came. Each step
//! is printed, and what was dropped goes in the title. The drag's icon is
//! an orange disc, translucent inside a solid ring, the pointer at its top
//! left (`ICON` logical pixels a side). Given files as its
//! arguments, it drags those instead (their `text/uri-list`, as a file
//! manager drags them; dropped on a device, their contents go too, draft
//! 48).
//!
//!     cargo run -p pw-libap --example drag [FILE...]

use std::time::Duration;

use pw_libap::{Connection, CursorImage, Event, InputEvent, Selection};

const TEXT: &str = "text/plain;charset=utf-8";
const HTML: &str = "text/html";
const URIS: &str = "text/uri-list";
const DRAGGED: &str = "dragged from the session";
const DRAGGED_HTML: &str = "<b>dragged</b> from the <i>session</i>";
const W: u32 = 360;
const H: u32 = 160;

/// The drag icon's side, and where the pointer is in it.
const ICON: u32 = 40;
const HOTSPOT: u32 = 4;

/// The drag's icon: premultiplied BGRA, a disc whose ring is opaque and
/// whose inside is at alpha 160.
fn icon() -> CursorImage {
    let mut pixels = Vec::with_capacity((ICON * ICON * 4) as usize);
    let centre = f64::from(ICON) / 2.0;
    for y in 0..ICON {
        for x in 0..ICON {
            let d = (f64::from(x) + 0.5 - centre).hypot(f64::from(y) + 0.5 - centre);
            let alpha: u32 = if d > centre {
                0
            } else if d > centre - 3.0 {
                255
            } else {
                160
            };
            let pre = |c: u32| (c * alpha / 255) as u8;
            pixels.extend_from_slice(&[pre(20), pre(130), pre(240), alpha as u8]);
        }
    }
    CursorImage { width: ICON, height: ICON, scale: 1.0, hotspot_x: HOTSPOT, hotspot_y: HOTSPOT, pixels: pixels.into() }
}

/// How far the pointer moves with the button held before it's a drag.
const SLOP: f64 = 4.0;

fn picture() -> Vec<u8> {
    let mut pixels = Vec::with_capacity((W * H * 4) as usize);
    for _ in 0..H {
        for x in 0..W {
            pixels.extend_from_slice(if x < W / 2 { &[200, 120, 40, 255] } else { &[60, 160, 60, 255] });
        }
    }
    pixels
}

/// The type of a drop's to read: text, else HTML, else files.
fn wanted(types: &[String]) -> Option<String> {
    let text = types.iter().find(|t| *t == TEXT).or_else(|| types.iter().find(|t| t.starts_with("text/plain")));
    text.or_else(|| types.iter().find(|t| t.starts_with(HTML))).or_else(|| types.iter().find(|t| *t == URIS)).cloned()
}

fn main() {
    // The files dragged, as file:// URIs (their paths' bytes outside a
    // URI's unreserved ones escaped).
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
    let dragged: Vec<String> = if files.is_empty() { vec![TEXT.into(), HTML.into()] } else { vec![URIS.into()] };
    let mut conn = Connection::connect("org.waymore.Drag").expect("connect");
    let window = conn.create_window("Drags", W, H).expect("window");
    conn.commit(window, W, H, 1.0, &picture(), &[], 0).expect("commit");
    println!("ready");
    // Where the button went down in the source half; the dragged types once
    // started; the type a drop over the window would be read as.
    let (mut pressed, mut pointer, mut dragging) = (None::<(f64, f64)>, (0.0, 0.0), false);
    let mut over: Option<String> = None;
    let mut next_request = 0;
    loop {
        match conn.wait_event(Duration::from_secs(1)) {
            Some(Event::Input { event: InputEvent::PointerMotion { x, y }, .. }) => {
                pointer = (x, y);
                if let Some((px, py)) = pressed
                    && !dragging
                    && ((x - px).abs() > SLOP || (y - py).abs() > SLOP)
                {
                    dragging = true;
                    conn.start_drag(window, dragged.clone(), 1 | 2, Some(icon())).expect("start_drag");
                    println!("dragging");
                }
            }
            Some(Event::Input { event: InputEvent::PointerButton { button: 0, pressed: down }, .. }) => {
                pressed = (down && pointer.0 < f64::from(W) / 2.0).then_some(pointer);
            }
            Some(Event::ClipboardRequest { request, selection: Selection::Drag, mime, .. }) => {
                let data = if mime.starts_with("text/plain") {
                    Some(DRAGGED.as_bytes().to_vec())
                } else if mime.starts_with(HTML) {
                    Some(DRAGGED_HTML.as_bytes().to_vec())
                } else if mime == URIS && !files.is_empty() {
                    Some(files.as_bytes().to_vec())
                } else {
                    None
                };
                println!("read as {mime}");
                conn.clipboard_data(request, data).expect("clipboard_data");
            }
            Some(Event::DragEnded { action, .. }) => {
                println!("drag ended {action}");
                dragging = false;
            }
            Some(Event::DragEntered { types, actions, .. }) => {
                println!("drag entered: {}", types.join(" "));
                over = wanted(&types);
                let action = if actions & 1 != 0 { 1 } else { actions & 2 };
                conn.drag_feedback(window, over.as_deref(), action).expect("drag_feedback");
            }
            Some(Event::DragMotion { .. }) => {
                conn.drag_feedback(window, over.as_deref(), 1).expect("drag_feedback");
            }
            Some(Event::DragLeft { .. }) => over = None,
            Some(Event::Dropped { action, .. }) => match &over {
                Some(mime) => {
                    next_request += 1;
                    conn.clipboard_read(next_request, Selection::Drag, mime).expect("clipboard_read");
                    println!("dropped ({action}), reading {mime}");
                }
                None => conn.finish_drop(window, 0).expect("finish_drop"),
            },
            Some(Event::ClipboardContents { data, .. }) => {
                let text = data.map(|d| String::from_utf8_lossy(&d).trim_end().to_string()).unwrap_or_default();
                println!("dropped: {text}");
                let _ = conn.set_title(window, &format!("Dropped: {}", text.chars().take(80).collect::<String>()));
                conn.finish_drop(window, if text.is_empty() { 0 } else { 1 }).expect("finish_drop");
                over = None;
            }
            Some(Event::Disconnected) => return,
            _ => {}
        }
    }
}
