//! Windows' cursors as CSS's `cursor`: shapes by their CSS names (the
//! protocol's are CSS's), an app's picture as a PNG data URL at one pixel
//! per CSS pixel with its hotspot (`pw_viewer_sdk::cursor`), falling back
//! to the default where the browser won't show it.

use pw_proto::common::{Cursor, CursorKind, CursorShape};
use wasm_bindgen::{Clamped, JsCast};
use web_sys::{CanvasRenderingContext2d, Document, HtmlCanvasElement, ImageData};

/// The largest cursor picture browsers show, CSS pixels a side.
const LARGEST: u32 = 128;

/// `cursor`'s CSS `cursor` value.
pub fn css(document: &Document, cursor: &Cursor) -> String {
    match &cursor.cursor {
        None => "default".into(),
        Some(CursorKind::Shape(s)) => pw_viewer_sdk::cursor::css(CursorShape::try_from(*s).unwrap_or_default()),
        Some(CursorKind::Image(image)) => {
            let p = pw_viewer_sdk::cursor::picture(image, LARGEST);
            match png(document, &p) {
                Some(url) => format!("url(\"{url}\") {} {}, default", p.hotspot.0, p.hotspot.1),
                None => "default".into(),
            }
        }
    }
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
