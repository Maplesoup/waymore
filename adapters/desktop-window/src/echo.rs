//! Predictive echo on this platform (decision 21): measuring text in the
//! app's font for the SDK's predictor (its `TextMeasure` port), and drawing
//! predicted characters over the picture. Fonts come from fontconfig by the
//! name the app's caret gives; a terminal names none, so its cells are drawn
//! in the monospace font, sized to the caret.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use pw_viewer_sdk::predict::{TextMeasure, TextOverlay, overlay_colours};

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
#[cfg(not(windows))]
fn path(name: &str) -> Option<String> {
    let out = std::process::Command::new("fc-match").args(["-f", "%{file}", name]).output().ok()?;
    String::from_utf8(out.stdout).ok().filter(|p| !p.is_empty())
}

/// Windows' nearest font to `name`: by its generic family, the app's
/// fonts being the session machine's, not this one's.
#[cfg(windows)]
fn path(name: &str) -> Option<String> {
    let dir = std::path::PathBuf::from(std::env::var_os("WINDIR")?).join("Fonts");
    let name = name.to_ascii_lowercase();
    let file = if ["mono", "code", "console", "courier", "terminal"].iter().any(|m| name.contains(m)) {
        "consola.ttf"
    } else if name.contains("serif") && !name.contains("sans") {
        "times.ttf"
    } else {
        "segoeui.ttf"
    };
    Some(dir.join(file).to_string_lossy().into_owned())
}

/// The platform's font for `name`.
fn load(name: &str) -> Option<fontdue::Font> {
    let path = path(name)?;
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

/// Text and background colours at the caret, read from the drawn picture
/// (the SDK's rule, `overlay_colours`).
fn colours(buffer: &[u32], width: usize, caret: (usize, usize, usize, usize), stated: u32) -> (u32, u32) {
    let at = |x: usize, y: usize| buffer.get(y * width + x.min(width.saturating_sub(1))).copied().unwrap_or(0);
    overlay_colours(at, caret, stated)
}

impl Fonts {
    /// How wide `text` is, `size` pixels tall in the sans font [`Fonts::label`]
    /// draws in (None: no font).
    pub fn label_width(&self, text: &str, size: f32) -> Option<f32> {
        let mut cache = self.inner.lock().ok()?;
        let font = cache.font("sans")?;
        Some(text.chars().map(|c| font.metrics(c, size).advance_width).sum())
    }

    /// Draws `text` centred in `rect` (x, y, width, height: pixels of a
    /// BGRA canvas `width` pixels wide), `size` pixels tall in the sans
    /// font, in `colour` (red, green, blue) over what's there, within
    /// `clip` (x0, y0, x1, y1). The on-screen keyboard's labels.
    #[allow(clippy::too_many_arguments)]
    pub fn label(
        &self,
        pixels: &mut [u8],
        width: usize,
        rect: (i64, i64, i64, i64),
        clip: (i64, i64, i64, i64),
        text: &str,
        size: f32,
        colour: [u8; 3],
    ) {
        const NAME: &str = "sans";
        let Ok(mut cache) = self.inner.lock() else { return };
        let Some(font) = cache.font(NAME) else { return };
        let advance: f32 = text.chars().map(|c| font.metrics(c, size).advance_width).sum();
        let (ascent, descent) = font.horizontal_line_metrics(size).map_or((size * 0.8, -size * 0.2), |m| (m.ascent, m.descent));
        let (x, y, w, h) = rect;
        let mut pen = x as f32 + (w as f32 - advance) / 2.0;
        let baseline = y + ((h as f32 + ascent + descent) / 2.0).round() as i64;
        let rows = pixels.len() / 4 / width.max(1);
        for ch in text.chars() {
            let key = (NAME.to_string(), ch, size.to_bits());
            if !cache.glyphs.contains_key(&key) {
                let Some(glyph) = cache.font(NAME).map(|f| f.rasterize(ch, size)) else { return };
                cache.glyphs.insert(key.clone(), glyph);
            }
            let (metrics, coverage) = &cache.glyphs[&key];
            let top = baseline - metrics.height as i64 - i64::from(metrics.ymin);
            let left = pen.round() as i64 + i64::from(metrics.xmin);
            for gy in 0..metrics.height {
                let row = top + gy as i64;
                if row < clip.1.max(0) || row >= clip.3.min(rows as i64) {
                    continue;
                }
                for gx in 0..metrics.width {
                    let col = left + gx as i64;
                    if col < clip.0.max(0) || col >= clip.2.min(width as i64) {
                        continue;
                    }
                    let a = u32::from(coverage[gy * metrics.width + gx]);
                    let at = (row as usize * width + col as usize) * 4;
                    for (i, c) in [colour[2], colour[1], colour[0]].into_iter().enumerate() {
                        let under = u32::from(pixels[at + i]);
                        pixels[at + i] = ((u32::from(c) * a + under * (255 - a)) / 255) as u8;
                    }
                }
            }
            pen += metrics.advance_width;
        }
    }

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
        // Drawn opaque, over a picture with transparent parts too.
        let (fg, bg) = (fg | 0xff00_0000, bg | 0xff00_0000);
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
                    buffer[row as usize * width + col as usize] = 0xff00_0000 | mix(16) | mix(8) | mix(0);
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
        // As painted: opaque.
        let (bg, fg) = (0xff_20_20_20u32, 0xff_e0_e0_e0u32);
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
