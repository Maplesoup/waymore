//! Predictive echo in the page (decision 21): the SDK's predictor measures
//! text through the browser's fonts (a canvas's `measureText`), and the
//! predicted characters are drawn over a window's picture with the canvas's
//! own text. The rules (where cells go, which colours, which rows a predicted
//! scroll shows) are the SDK's; only fonts and drawing are the browser's.

use std::cell::RefCell;

use pw_viewer_sdk::predict::{TextMeasure, TextOverlay, overlay_colours};
use wasm_bindgen::JsCast;
use web_sys::CanvasRenderingContext2d;

thread_local! {
    /// A canvas of its own to measure text with (never shown).
    static MEASURE: RefCell<Option<CanvasRenderingContext2d>> = const { RefCell::new(None) };
}

/// The CSS font for an overlay's font name at `size` pixels: the app's
/// family, or (a terminal names none) the browser's monospace.
pub fn css_font(name: &str, size: f64) -> String {
    if name.is_empty() {
        return format!("{size}px monospace");
    }
    // Quoted, as a family name (quotes and backslashes in it escaped).
    let family: String = name.chars().flat_map(|c| if matches!(c, '"' | '\\') { vec!['\\', c] } else { vec![c] }).collect();
    format!("{size}px \"{family}\", sans-serif")
}

/// Measures with the browser's fonts.
#[derive(Clone, Copy, Debug, Default)]
pub struct WebMeasure;

impl TextMeasure for WebMeasure {
    fn advance(&self, font: &str, size: f64, ch: char) -> Option<f64> {
        if font.is_empty() || size <= 0.0 {
            return None;
        }
        MEASURE.with_borrow_mut(|context| {
            if context.is_none() {
                let canvas = web_sys::window()?.document()?.create_element("canvas").ok()?;
                *context = canvas.unchecked_into::<web_sys::HtmlCanvasElement>().get_context("2d").ok()??.dyn_into().ok();
            }
            let context = context.as_ref()?;
            context.set_font(&css_font(font, size));
            let mut buf = [0; 4];
            context.measure_text(ch.encode_utf8(&mut buf)).ok().map(|m| m.width())
        })
    }
}

/// `0RGB` as a CSS colour.
fn css(colour: u32) -> String {
    format!("#{:06x}", colour & 0xff_ffff)
}

/// Draws `overlay` over the picture on `context` (`width` × `height` canvas
/// pixels, `scale` per logical pixel), its colours read from `rgba` (the
/// picture as drawn).
pub fn draw(context: &CanvasRenderingContext2d, rgba: &[u8], width: usize, height: usize, scale: f64, overlay: &TextOverlay) {
    let px = |v: f64| (v * scale).round();
    let (y, h) = (px(overlay.y), px(overlay.h).max(1.0));
    let caret_w = px(overlay.cursor_w).max(1.0);
    let clip = |v: f64, max: usize| (v.max(0.0) as usize).min(max);
    let at = |x: usize, y: usize| {
        let i = (y.min(height.saturating_sub(1)) * width + x.min(width.saturating_sub(1))) * 4;
        rgba.get(i..i + 3).map_or(0, |p| u32::from_be_bytes([0, p[0], p[1], p[2]]))
    };
    let caret = (clip(px(overlay.from_x), width), clip(y, height), caret_w as usize, h as usize);
    let (fg, bg) = overlay_colours(at, caret, overlay.color);
    let (fg, bg) = (css(fg), css(bg));
    let fill = |x: f64, w: f64, colour: &str| {
        context.set_fill_style_str(colour);
        context.fill_rect(x, y, w, h);
    };
    // The picture shows the caret where it was: cleared unless a cell covers it.
    if !overlay.cells.iter().any(|c| px(c.x) == px(overlay.from_x)) && px(overlay.cursor_x) != px(overlay.from_x) {
        fill(px(overlay.from_x), caret_w, &bg);
    }
    // The app's size, or (a terminal) the font sized so a line fills the caret.
    let size = if overlay.size > 0.0 {
        overlay.size * scale
    } else {
        context.set_font(&css_font(&overlay.font, 100.0));
        let line = context
            .measure_text("M")
            .ok()
            .map(|m| (m.font_bounding_box_ascent() + m.font_bounding_box_descent()) / 100.0)
            .filter(|l| *l > 0.0)
            .unwrap_or(1.2);
        h / line
    };
    context.set_font(&css_font(&overlay.font, size));
    context.set_text_baseline("alphabetic");
    let ascent = context.measure_text("M").ok().map_or(size * 0.8, |m| m.font_bounding_box_ascent());
    for cell in &overlay.cells {
        fill(px(cell.x), px(cell.w).max(1.0), &bg);
        let Some(ch) = cell.ch else { continue };
        context.set_fill_style_str(&fg);
        let mut buf = [0; 4];
        let _ = context.fill_text(ch.encode_utf8(&mut buf), px(cell.x), y + ascent.round());
    }
    // The caret where the prediction puts it: a block, or a bar.
    let bar = if caret_w >= 4.0 { caret_w } else { scale.round().max(1.0) };
    fill(px(overlay.cursor_x), bar, &fg);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fonts_are_quoted_families_or_monospace() {
        assert_eq!(css_font("", 16.0), "16px monospace");
        assert_eq!(css_font("Inter", 13.5), "13.5px \"Inter\", sans-serif");
        assert_eq!(css_font("a\"b\\c", 10.0), "10px \"a\\\"b\\\\c\", sans-serif");
    }
}
