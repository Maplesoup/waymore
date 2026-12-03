//! Drawing a picture into a window's buffer (XRGB, one u32 a pixel), shared
//! by both backends: nearest neighbour from picture pixels to buffer pixels
//! through logical pixels, a predicted scroll's shifted rows, and predicted
//! text over it.

use crate::{Shown, echo::Fonts};

/// What shows where there's no picture (yet, or past its edge).
pub const BACKGROUND: u32 = 0x00_30_30_30;

/// Draws `shown` (or the background) into `buffer`, `width` x `height`
/// pixels at `scale` buffer pixels per logical pixel. `columns` is scratch
/// kept between calls.
pub fn paint(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    scale: f64,
    shown: Option<&Shown>,
    fonts: &Fonts,
    columns: &mut Vec<Option<usize>>,
) {
    let Some(shown) = shown else {
        buffer.fill(BACKGROUND);
        return;
    };
    // Buffer pixel -> picture pixel: through logical pixels.
    let ratio = shown.scale / scale;
    columns.clear();
    columns.extend((0..width).map(|x| Some((x as f64 * ratio) as usize).filter(|&sx| sx < shown.width as usize)));
    let stride = shown.width as usize * 4;
    // A picture row, or (a predicted scroll) the row shifted into its place.
    let source = |sy: usize| -> Option<&[u8]> {
        let picture = |r: usize| shown.pixels.get(r * stride..(r + 1) * stride);
        match &shown.scroll {
            Some(s) if (s.region.0 as usize..s.region.1 as usize).contains(&sy) => {
                let (r0, r1) = (i64::from(s.region.0), i64::from(s.region.1));
                let from = sy as i64 + s.offset;
                if (r0..r1).contains(&from) { picture(from as usize) } else { s.rows.get(&(from - r0)).map(Vec::as_slice) }
            }
            _ => picture(sy),
        }
    };
    for y in 0..height {
        let row = &mut buffer[y * width..][..width];
        let sy = (y as f64 * ratio) as usize;
        let Some(src) = source(sy).filter(|_| sy < shown.height as usize) else {
            row.fill(BACKGROUND);
            continue;
        };
        for (dst, sx) in row.iter_mut().zip(columns.iter()) {
            *dst = match sx {
                Some(sx) => u32::from_le_bytes(src[sx * 4..sx * 4 + 4].try_into().expect("4 bytes")) & 0x00ff_ffff,
                None => BACKGROUND,
            };
        }
    }
    if let Some(text) = &shown.text {
        fonts.draw(buffer, width, height, scale, text);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn a_picture_at_twice_the_windows_scale_is_halved_and_the_rest_is_background() {
        // 4 x 2 picture at scale 2 (2 x 1 logical), drawn into 3 x 2 at scale 1.
        let pixels: Vec<u8> = (0..8u8).flat_map(|i| [i, 0, 0, 0xff]).collect();
        let shown = Shown { width: 4, height: 2, scale: 2.0, pixels: Arc::new(pixels), text: None, scroll: None };
        let mut buffer = vec![0; 6];
        paint(&mut buffer, 3, 2, 1.0, Some(&shown), &Fonts::default(), &mut Vec::new());
        // Columns 0, 2 of row 0; the third column and the second row are past the picture.
        assert_eq!(buffer, [0, 2, BACKGROUND, BACKGROUND, BACKGROUND, BACKGROUND]);
        paint(&mut buffer, 3, 2, 1.0, None, &Fonts::default(), &mut Vec::new());
        assert!(buffer.iter().all(|&p| p == BACKGROUND));
    }
}
