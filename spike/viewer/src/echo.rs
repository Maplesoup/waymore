//! Drawing predicted keystrokes (see predict.rs) over a window's frame:
//! finding the exact cursor cell and colours in the frame, and rendering
//! glyphs in the app's font.

use std::collections::HashMap;

use anyhow::{Context, Result, ensure};

use crate::predict::{Caret, Overlay};

/// Colours taken from the frame around the cursor: a block cursor is drawn in
/// the text colour, and the cell after it shows the background.
#[derive(Clone, Copy, Debug)]
pub struct Style {
    pub fg: [u8; 3],
    pub bg: [u8; 3],
}

/// The cursor cell the app reported, snapped to the cursor block actually
/// drawn in the frame, which also gives the colours. The reported rectangle
/// is rounded through logical pixels (at 1.5× a 10 px cell reads as 9), so
/// predicting from it would drift by a pixel per character.
pub fn refine(frame: (u32, u32, &[u8]), (x, y, w, h): (i32, i32, i32, i32), input_seq: u64) -> Option<(Caret, Style)> {
    let (fw, fh, bgrx) = (frame.0 as i32, frame.1 as i32, frame.2);
    let px = |x: i32, y: i32| -> Option<[u8; 3]> {
        (x >= 0 && y >= 0 && x < fw && y < fh).then(|| {
            let i = ((y * fw + x) * 4) as usize;
            [bgrx[i], bgrx[i + 1], bgrx[i + 2]]
        })
    };
    let (cx, cy) = (x + w / 2, y + h / 2);
    let cursor = px(cx, cy)?;
    let edge = |mut x: i32, mut y: i32, dx: i32, dy: i32| {
        while px(x + dx, y + dy) == Some(cursor) {
            x += dx;
            y += dy;
        }
        (x, y)
    };
    let (left, right) = (edge(cx, cy, -1, 0).0, edge(cx, cy, 1, 0).0);
    let (top, bottom) = (edge(cx, cy, 0, -1).1, edge(cx, cy, 0, 1).1);
    let (bw, bh) = (right - left + 1, bottom - top + 1);
    // A solid block about the reported size: anything else (an underline or
    // bar cursor, a glyph under the cursor, a cursor that already moved) isn't
    // safe to predict from.
    if (bw - w).abs() > 3 || (bh - h).abs() > 3 {
        return None;
    }
    let bg = px(right + 1 + bw / 2, cy).or_else(|| px(left - 1 - bw / 2, cy))?;
    if bg == cursor {
        return None;
    }
    Some((Caret { x: left, y: top, w: bw, h: bh, input_seq }, Style { fg: cursor, bg }))
}

/// Glyphs rasterised from the app's font, cached by character and pixel size.
pub struct Glyphs {
    font: fontdue::Font,
    cache: HashMap<(char, u32), (fontdue::Metrics, Vec<u8>)>,
}

impl Glyphs {
    /// The font fontconfig picks for `pattern` (foot's default is "monospace").
    pub fn load(pattern: &str) -> Result<Self> {
        let out = std::process::Command::new("fc-match").args(["-f", "%{file}", pattern]).output().context("running fc-match")?;
        let path = String::from_utf8(out.stdout)?;
        ensure!(!path.is_empty(), "fc-match found no font for {pattern}");
        let bytes = std::fs::read(&path).with_context(|| format!("reading {path}"))?;
        let font = fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default()).map_err(anyhow::Error::msg)?;
        tracing::info!(%path, "predictive echo font");
        Ok(Self { font, cache: HashMap::new() })
    }

    /// Draws the overlay into a window-sized XRGB buffer.
    pub fn draw(&mut self, buffer: &mut [u32], width: usize, overlay: &Overlay, style: Style) {
        let pack = |c: [u8; 3]| u32::from_le_bytes([c[0], c[1], c[2], 0]);
        let fill = |buffer: &mut [u32], x: i32, w: i32, color: u32| {
            for row in overlay.y.max(0)..overlay.y + overlay.h {
                let start = row as usize * width;
                for col in x.max(0)..(x + w).min(width as i32) {
                    if let Some(p) = buffer.get_mut(start + col as usize) {
                        *p = color;
                    }
                }
            }
        };
        // The cell height is the font's ascent plus descent at the app's size.
        let unit = self.font.horizontal_line_metrics(1.0).expect("horizontal font");
        let size = overlay.h as f32 / (unit.ascent - unit.descent);
        let baseline = overlay.y + (unit.ascent * size).round() as i32;
        // The frame shows the cursor at the old position; clear it if no cell covers it.
        if !overlay.cells.iter().any(|c| c.x == overlay.from_x) && overlay.cursor_x != overlay.from_x {
            fill(buffer, overlay.from_x, overlay.w, pack(style.bg));
        }
        for cell in &overlay.cells {
            fill(buffer, cell.x, overlay.w, pack(style.bg));
            let Some(ch) = cell.ch else { continue };
            let (metrics, coverage) =
                self.cache.entry((ch, size.to_bits())).or_insert_with(|| self.font.rasterize(ch, size));
            let top = baseline - metrics.height as i32 - metrics.ymin;
            for (i, &a) in coverage.iter().enumerate() {
                if a == 0 {
                    continue;
                }
                let (gx, gy) = (cell.x + metrics.xmin + (i % metrics.width) as i32, top + (i / metrics.width) as i32);
                if gx < 0 || gy < 0 || gx as usize >= width {
                    continue;
                }
                let blend = |f: u8, b: u8| ((f as u32 * a as u32 + b as u32 * (255 - a as u32)) / 255) as u8;
                let c = [blend(style.fg[0], style.bg[0]), blend(style.fg[1], style.bg[1]), blend(style.fg[2], style.bg[2])];
                if let Some(p) = buffer.get_mut(gy as usize * width + gx as usize) {
                    *p = pack(c);
                }
            }
        }
        fill(buffer, overlay.cursor_x, overlay.w, pack(style.fg));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::predict::{Edit, Predictor};

    #[test]
    fn refine_snaps_to_the_drawn_block() {
        let (w, h) = (100u32, 60u32);
        let mut frame = vec![36u8; (w * h * 4) as usize];
        for y in 10..32 {
            for x in 30..40 {
                let i = ((y * w + x) * 4) as usize;
                frame[i..i + 3].copy_from_slice(&[255, 255, 255]);
            }
        }
        // Reported through logical pixels: one short on width and height.
        let (caret, style) = refine((w, h, &frame), (30, 10, 9, 21), 7).unwrap();
        assert_eq!(caret, Caret { x: 30, y: 10, w: 10, h: 22, input_seq: 7 });
        assert_eq!((style.fg, style.bg), ([255, 255, 255], [36, 36, 36]));
        // No block there (cursor already moved, or unfocused): don't predict.
        assert!(refine((w, h, &frame), (60, 10, 9, 21), 7).is_none());
    }

    /// Renders "bc" predicted after the caret in a dumped frame, for looking at:
    /// ECHO_PPM=window-1.ppm ECHO_RECT=30,110,9,21 cargo test -p spike-viewer echo_preview -- --ignored
    #[test]
    #[ignore]
    fn echo_preview() {
        let path = std::env::var("ECHO_PPM").unwrap();
        let rect: Vec<i32> = std::env::var("ECHO_RECT").unwrap().split(',').map(|v| v.parse().unwrap()).collect();
        let data = std::fs::read(&path).unwrap();
        let mut parts = data.splitn(4, |&b| b == b'\n');
        parts.next();
        let dims: Vec<u32> = std::str::from_utf8(parts.next().unwrap()).unwrap().split(' ').map(|v| v.parse().unwrap()).collect();
        parts.next();
        let rgb = parts.next().unwrap();
        let bgrx: Vec<u8> = rgb.chunks_exact(3).flat_map(|p| [p[2], p[1], p[0], 0]).collect();
        let (caret, style) = refine((dims[0], dims[1], &bgrx), (rect[0], rect[1], rect[2], rect[3]), 1).expect("cursor block");
        // The frame shows 'a' just typed: confirm it from one cell back.
        let mut p = Predictor::default();
        p.caret(Some(Caret { x: caret.x - caret.w, input_seq: 1, ..caret }));
        p.key(2, Some(Edit::Insert('a')));
        p.caret(Some(Caret { input_seq: 2, ..caret }));
        p.key(3, Some(Edit::Insert('b')));
        p.key(4, Some(Edit::Insert('c')));
        let overlay = p.overlay(dims[0] as i32).expect("overlay");
        let mut buffer: Vec<u32> = bgrx.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], 0])).collect();
        Glyphs::load("monospace").unwrap().draw(&mut buffer, dims[0] as usize, &overlay, style);
        let mut out = format!("P6\n{} {}\n255\n", dims[0], dims[1]).into_bytes();
        out.extend(buffer.iter().flat_map(|c| { let b = c.to_le_bytes(); [b[2], b[1], b[0]] }));
        std::fs::write(format!("{path}.echo.ppm"), out).unwrap();
    }
}
