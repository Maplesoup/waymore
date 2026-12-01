//! Predictive echo on this platform (decision 21): measuring text in the
//! app's font for the SDK's predictor (its `TextMeasure` port), and drawing
//! predicted characters over the picture. Fonts come from fontconfig by the
//! name the app's caret gives; a terminal names none, so its cells are drawn
//! in the monospace font, sized to the caret.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use pw_viewer_sdk::predict::{TextMeasure, TextOverlay};

/// Fonts by name, and their glyphs. Cheap to clone; shared by the viewer
/// core (measuring) and the window thread (drawing).
#[derive(Clone, Default)]
pub struct Fonts {
    inner: Arc<Mutex<Cache>>,
}

#[derive(Default)]
struct Cache {
    /// None: fontconfig found nothing usable for the name.
    fonts: HashMap<String, Option<fontdue::Font>>,
    glyphs: HashMap<(String, char, u32), (fontdue::Metrics, Vec<u8>)>,
}

impl Cache {
    fn font(&mut self, name: &str) -> Option<&fontdue::Font> {
        self.fonts.entry(name.to_string()).or_insert_with(|| load(name)).as_ref()
    }
}

/// The font fontconfig picks for `name`.
fn load(name: &str) -> Option<fontdue::Font> {
    let out = std::process::Command::new("fc-match").args(["-f", "%{file}", name]).output().ok()?;
    let path = String::from_utf8(out.stdout).ok().filter(|p| !p.is_empty())?;
    let bytes = std::fs::read(&path).ok()?;
    let font = fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default()).ok()?;
    tracing::info!(name, %path, "predictive echo font");
    Some(font)
}

impl TextMeasure for Fonts {
    fn advance(&self, font: &str, size: f64, ch: char) -> Option<f64> {
        if font.is_empty() || size <= 0.0 {
            return None;
        }
        let mut cache = self.inner.lock().ok()?;
        Some(f64::from(cache.font(font)?.metrics(ch, size as f32).advance_width))
    }
}

/// Text and background colours at the caret, read from the drawn picture:
/// a block caret (a terminal's) is drawn in the text colour, with the
/// background just after it; a thin one shows the background beside it.
fn colours(buffer: &[u32], width: usize, (x, y, w, h): (usize, usize, usize, usize), stated: u32) -> (u32, u32) {
    let at = |x: usize, y: usize| buffer.get(y * width + x.min(width.saturating_sub(1))).copied().unwrap_or(0);
    let bg = at(x + w + 1, y + h / 2);
    let fg = if stated != 0 {
        let [r, g, b, _] = stated.to_be_bytes();
        u32::from_be_bytes([0, r, g, b])
    } else if w >= 4 {
        at(x + w / 2, y + h / 2)
    } else {
        // A thin caret's colour, or failing that, whatever stands out.
        let c = at(x, y + h / 2);
        if c != bg {
            c
        } else if bg & 0x80_80_80 == 0 {
            0x00ff_ffff
        } else {
            0
        }
    };
    (fg, bg)
}

impl Fonts {
    /// Draws the overlay into a window buffer (XRGB, `width` × `height`
    /// physical pixels, `scale` per logical pixel), over the picture already
    /// in it.
    pub fn draw(&self, buffer: &mut [u32], width: usize, height: usize, scale: f64, overlay: &TextOverlay) {
        let Ok(mut cache) = self.inner.lock() else { return };
        let px = |v: f64| (v * scale).round() as i64;
        let (y, h) = (px(overlay.y), px(overlay.h).max(1));
        let caret_w = px(overlay.cursor_w).max(1);
        let clip = |v: i64, max: usize| v.clamp(0, max as i64) as usize;
        let (fg, bg) =
            colours(buffer, width, (clip(px(overlay.from_x), width), clip(y, height), caret_w as usize, h as usize), overlay.color);
        let fill = |buffer: &mut [u32], x: i64, w: i64, colour: u32| {
            for row in clip(y, height)..clip(y + h, height) {
                let line = &mut buffer[row * width..(row + 1) * width];
                line[clip(x, width)..clip(x + w, width)].fill(colour);
            }
        };
        // The picture shows the caret where it was: clear it unless a cell covers it.
        if !overlay.cells.iter().any(|c| px(c.x) == px(overlay.from_x)) && px(overlay.cursor_x) != px(overlay.from_x) {
            fill(buffer, px(overlay.from_x), caret_w, bg);
        }
        let name = if overlay.font.is_empty() { "monospace" } else { overlay.font.as_str() };
        // The app's size, or (a terminal) the font sized so a line fills the caret.
        let size = match cache.font(name) {
            None => return,
            Some(_) if overlay.size > 0.0 => (overlay.size * scale) as f32,
            Some(font) => {
                let line = font.horizontal_line_metrics(1.0).map_or(1.2, |m| m.ascent - m.descent);
                h as f32 / line
            }
        };
        let ascent = cache.font(name).and_then(|f| f.horizontal_line_metrics(size)).map_or(size * 0.8, |m| m.ascent);
        let baseline = y + i64::from(ascent.round() as i32);
        for cell in &overlay.cells {
            fill(buffer, px(cell.x), px(cell.w).max(1), bg);
            let Some(ch) = cell.ch else { continue };
            let key = (name.to_string(), ch, size.to_bits());
            if !cache.glyphs.contains_key(&key) {
                let Some(glyph) = cache.font(name).map(|f| f.rasterize(ch, size)) else { continue };
                cache.glyphs.insert(key.clone(), glyph);
            }
            let (metrics, coverage) = &cache.glyphs[&key];
            let top = baseline - metrics.height as i64 - i64::from(metrics.ymin);
            let left = px(cell.x) + i64::from(metrics.xmin);
            for gy in 0..metrics.height {
                let row = top + gy as i64;
                if row < 0 || row as usize >= height {
                    continue;
                }
                for gx in 0..metrics.width {
                    let col = left + gx as i64;
                    if col < 0 || col as usize >= width {
                        continue;
                    }
                    let a = u32::from(coverage[gy * metrics.width + gx]);
                    let mix = |s: u32| ((((fg >> s) & 0xff) * a + ((bg >> s) & 0xff) * (255 - a)) / 255) << s;
                    buffer[row as usize * width + col as usize] = mix(16) | mix(8) | mix(0);
                }
            }
        }
        // The caret where the prediction puts it: a block, or a bar.
        let bar = if caret_w >= 4 { caret_w } else { (scale.round() as i64).max(1) };
        fill(buffer, px(overlay.cursor_x), bar, fg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pw_viewer_sdk::predict::Cell;

    /// Draws "hey" after a terminal's block caret, as predicted; set
    /// `ECHO_PPM` to a path to look at the result.
    #[test]
    fn predicted_cells_are_drawn_in_the_frames_colours() {
        let (w, h) = (120usize, 40usize);
        let (bg, fg) = (0x00_20_20_20u32, 0x00_e0_e0_e0u32);
        let mut buffer = vec![bg; w * h];
        // The frame's block caret at x 10 (cells 8 x 16 logical, scale 1.5).
        for y in 15..39 {
            buffer[y * w + 15..y * w + 27].fill(fg);
        }
        let cells = "hey".chars().enumerate().map(|(i, ch)| Cell { x: 10.0 + 8.0 * i as f64, w: 8.0, ch: Some(ch) }).collect();
        let overlay =
            TextOverlay { y: 10.0, h: 16.0, cells, cursor_x: 34.0, cursor_w: 8.0, from_x: 10.0, font: String::new(), size: 0.0, color: 0 };
        let fonts = Fonts::default();
        fonts.draw(&mut buffer, w, h, 1.5, &overlay);
        if fonts.inner.lock().unwrap().font("monospace").is_none() {
            return; // no fontconfig here
        }
        // Glyph pixels in the text colour inside the first cell; the caret moved to x 34.
        let inked = (15..39).flat_map(|y| (15..27).map(move |x| (x, y))).filter(|&(x, y)| buffer[y * w + x] == fg).count();
        assert!(inked > 10 && inked < 12 * 24, "an h, not a block: {inked}");
        assert_eq!(buffer[25 * w + 52], fg, "the caret at its predicted place");
        if let Ok(path) = std::env::var("ECHO_PPM") {
            let mut ppm = format!("P6 {w} {h} 255\n").into_bytes();
            for p in &buffer {
                ppm.extend([(p >> 16) as u8, (p >> 8) as u8, *p as u8]);
            }
            std::fs::write(path, ppm).unwrap();
        }
    }
}
