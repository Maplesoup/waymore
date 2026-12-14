//! Windows' cursors as CSS's `cursor`: shapes by their CSS names (the
//! protocol's are CSS's), an app's picture as a PNG data URL at one pixel
//! per CSS pixel with its hotspot (`pw_viewer_sdk::cursor`), falling back
//! to the default where the browser won't show it.
//!
//! Large cursors (decision 18): browsers can't enlarge a named cursor, so
//! at a size of the settings' a shape is the SDK's own drawing as SVG
//! (sharp at any size), falling back to its keyword, and an app's picture
//! is enlarged; browsers show at most 128 pixels a side, so larger sizes
//! show at 128.

use pw_proto::common::{Cursor, CursorKind, CursorShape};
use wasm_bindgen::{Clamped, JsCast};
use web_sys::{CanvasRenderingContext2d, Document, HtmlCanvasElement, ImageData};

/// The largest cursor picture browsers show, CSS pixels a side.
const LARGEST: u32 = 128;

/// The size browsers' own cursors are, CSS pixels (as desktops' usually are).
pub const BROWSER_SIZE: f64 = 24.0;

/// The size to show cursors at (`pw_viewer_sdk::visual::cursor_size`) for
/// the settings' `setting` and a magnifier's `zoom`.
pub fn size(setting: f64, zoom: f64) -> Option<f64> {
    pw_viewer_sdk::visual::cursor_size(setting, zoom, BROWSER_SIZE)
}

/// `cursor`'s CSS `cursor` value, at `size` CSS pixels (None: as the
/// browser likes).
pub fn css(document: &Document, cursor: &Cursor, size: Option<f64>) -> String {
    let shape = match &cursor.cursor {
        None => CursorShape::Default,
        Some(CursorKind::Shape(s)) => CursorShape::try_from(*s).unwrap_or_default(),
        Some(CursorKind::Image(_)) => CursorShape::Default,
    };
    let keyword = pw_viewer_sdk::cursor::css(shape);
    if let (Some(size), false) = (size, matches!(cursor.cursor, Some(CursorKind::Image(_)))) {
        let Some((svg, (x, y))) = pw_viewer_sdk::cursor::svg(shape, size.min(f64::from(LARGEST))) else { return keyword };
        return format!("url(\"data:image/svg+xml,{}\") {} {}, {keyword}", escape(&svg), x.round(), y.round());
    }
    let scale = web_sys::window().map_or(1.0, |w| w.device_pixel_ratio());
    match &pw_viewer_sdk::cursor::sized(cursor, size, BROWSER_SIZE, scale).cursor {
        Some(CursorKind::Image(image)) => {
            let p = pw_viewer_sdk::cursor::picture(image, LARGEST);
            match png(document, &p) {
                Some(url) => format!("url(\"{url}\") {} {}, default", p.hotspot.0, p.hotspot.1),
                None => "default".into(),
            }
        }
        _ => keyword,
    }
}

/// `text` as a URL's data: anything but letters, digits and a few safe
/// marks percent-encoded.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 2);
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b" .-_=:/,".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The picture as a PNG data URL, drawn by a canvas.
fn png(document: &Document, p: &pw_viewer_sdk::cursor::Picture) -> Option<String> {
    let canvas: HtmlCanvasElement = document.create_element("canvas").ok()?.unchecked_into();
    canvas.set_width(u32::from(p.width));
    canvas.set_height(u32::from(p.height));
    let context: CanvasRenderingContext2d = canvas.get_context("2d").ok().flatten()?.unchecked_into();
    let data = ImageData::new_with_u8_clamped_array_and_sh(Clamped(&p.rgba), u32::from(p.width), u32::from(p.height)).ok()?;
    context.put_image_data(&data, 0.0, 0.0).ok()?;
    canvas.to_data_url().ok()
}
