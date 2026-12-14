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
//!
//! On a screen denser than one pixel a CSS pixel, the picture is offered
//! twice through `image-set()`, where the browser takes it in cursors: at
//! one pixel a CSS pixel and at the screen's density (an app's picture at
//! its own scale's pixels, the SDK's SVG declared at that many times its
//! size), so the browser shows the sharp one; else the plain one alone.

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
/// browser likes), sharp at the screen's pixel density.
pub fn css(document: &Document, cursor: &Cursor, size: Option<f64>) -> String {
    let shape = match &cursor.cursor {
        None => CursorShape::Default,
        Some(CursorKind::Shape(s)) => CursorShape::try_from(*s).unwrap_or_default(),
        Some(CursorKind::Image(_)) => CursorShape::Default,
    };
    let keyword = pw_viewer_sdk::cursor::css(shape);
    let density = web_sys::window().map_or(1.0, |w| w.device_pixel_ratio());
    let dense = density > 1.0;
    if let (Some(size), false) = (size, matches!(cursor.cursor, Some(CursorKind::Image(_)))) {
        // The SDK's drawing, as SVG: at the size, and declared at the
        // screen's density at that many times it.
        let size = size.min(f64::from(LARGEST));
        let url = |size| pw_viewer_sdk::cursor::svg(shape, size).map(|(svg, at)| (format!("data:image/svg+xml,{}", escape(&svg)), at));
        let Some((plain, (x, y))) = url(size) else { return keyword };
        let sharp = dense.then(|| url(size * density)).flatten().map(|(url, _)| url);
        return value(&plain, sharp.as_deref(), density, (x.round(), y.round()), &keyword);
    }
    match &pw_viewer_sdk::cursor::sized(cursor, size, BROWSER_SIZE, density).cursor {
        Some(CursorKind::Image(image)) => {
            let p = pw_viewer_sdk::cursor::picture(image, LARGEST);
            let Some(plain) = png(document, &p) else { return "default".into() };
            let sharp = dense.then(|| png(document, &pw_viewer_sdk::cursor::picture_at(image, density, LARGEST))).flatten();
            value(&plain, sharp.as_deref(), density, (f64::from(p.hotspot.0), f64::from(p.hotspot.1)), "default")
        }
        _ => keyword,
    }
}

/// The CSS for a cursor picture at `plain` (one pixel a CSS pixel) and,
/// on a denser screen, `sharp` (`density` pixels a CSS pixel) for the
/// browser to choose (`image-set()`, where it takes it in cursors); its
/// hotspot in CSS pixels, then `fallback`.
fn value(plain: &str, sharp: Option<&str>, density: f64, (x, y): (f64, f64), fallback: &str) -> String {
    if let Some(sharp) = sharp {
        let set = format!("image-set(url(\"{plain}\") 1x, url(\"{sharp}\") {density}x) {x} {y}, {fallback}");
        if web_sys::css::supports_with_value("cursor", &set).unwrap_or(false) {
            return set;
        }
    }
    format!("url(\"{plain}\") {x} {y}, {fallback}")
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
