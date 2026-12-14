//! Drawing a picture into a window's buffer (premultiplied ARGB, one u32 a
//! pixel), shared by both backends: nearest neighbour from picture pixels to
//! buffer pixels through logical pixels, a predicted scroll's shifted rows,
//! and predicted text over it. An opaque picture's pixels are opaque (alpha
//! 255, for a surface that reads it; XRGB surfaces ignore it); one with
//! transparent parts keeps its alpha.

use crate::{Shown, echo::Fonts};

/// What shows where there's no picture (yet, or past its edge).
pub const BACKGROUND: u32 = 0xff_30_30_30;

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
    paint_rows(buffer, width, height, scale, shown, fonts, columns, None);
}

/// Where the buffer must be repainted for `damage` (picture pixels), in
/// buffer pixels (x0, y0, x1, y1), rounded outward; None: all of it (no
/// damage known, or something predicted is drawn over the picture).
pub fn damaged(shown: &Shown, damage: Option<[u32; 4]>, width: usize, height: usize, scale: f64) -> Option<[usize; 4]> {
    let [x, y, w, h] = damage?;
    if shown.text.is_some() || shown.scroll.is_some() {
        return None;
    }
    let ratio = scale / shown.scale;
    let lo = |v: u32| ((f64::from(v) * ratio).floor().max(0.0)) as usize;
    let hi = |v: u32, limit: usize| ((f64::from(v) * ratio).ceil() as usize + 1).min(limit);
    Some([lo(x).min(width), lo(y).min(height), hi(x + w, width), hi(y + h, height)])
}

/// As [`paint`], only within `region` (buffer pixels x0, y0, x1, y1) if given.
#[allow(clippy::too_many_arguments)]
pub fn paint_rows(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    scale: f64,
    shown: Option<&Shown>,
    fonts: &Fonts,
    columns: &mut Vec<Option<usize>>,
    region: Option<[usize; 4]>,
) {
    let [rx0, ry0, rx1, ry1] = region.unwrap_or([0, 0, width, height]);
    let Some(shown) = shown else {
        buffer.fill(BACKGROUND);
        return;
    };
    // Buffer pixel -> picture pixel: through logical pixels.
    let ratio = shown.scale / scale;
    columns.clear();
    columns.extend((0..width).map(|x| Some((x as f64 * ratio) as usize).filter(|&sx| sx < shown.width as usize)));
    let stride = shown.width as usize * 4;
    // An opaque picture's fourth byte is unused: made opaque.
    let (keep, opaque) = if shown.alpha { (u32::MAX, 0) } else { (0x00ff_ffff, 0xff00_0000) };
    // A picture row, or (a predicted scroll) the row shifted into its place.
    let source = |sy: usize| -> Option<&[u8]> {
        let picture = |r: usize| shown.pixels.get(r * stride..(r + 1) * stride);
        match &shown.scroll {
            Some(s) => s.row(sy, picture),
            None => picture(sy),
        }
    };
    for y in ry0..ry1 {
        let row = &mut buffer[y * width..][rx0..rx1];
        let sy = (y as f64 * ratio) as usize;
        let Some(src) = source(sy).filter(|_| sy < shown.height as usize) else {
            row.fill(BACKGROUND);
            continue;
        };
        for (dst, sx) in row.iter_mut().zip(columns[rx0..rx1].iter()) {
            *dst = match sx {
                Some(sx) => u32::from_le_bytes(src[sx * 4..sx * 4 + 4].try_into().expect("4 bytes")) & keep | opaque,
                None => BACKGROUND,
            };
        }
    }
    if let Some(text) = &shown.text {
        fonts.draw(buffer, width, height, scale, text);
    }
    // The colour filter over what was painted (text overlays force a whole
    // paint), transparent parts kept so.
    if let Some(filter) = shown.filter {
        for y in ry0..ry1 {
            filter.apply_premultiplied(&mut buffer[y * width..][rx0..rx1]);
        }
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
        let shown = Shown {
            width: 4,
            height: 2,
            scale: 2.0,
            pixels: Arc::new(pixels),
            alpha: false,
            text: None,
            scroll: None,
            damage: None,
            filter: None,
        };
        let mut buffer = vec![0; 6];
        paint(&mut buffer, 3, 2, 1.0, Some(&shown), &Fonts::default(), &mut Vec::new());
        // Columns 0, 2 of row 0 (opaque); the third column and the second row are past the picture.
        assert_eq!(buffer, [0xff00_0000, 0xff00_0002, BACKGROUND, BACKGROUND, BACKGROUND, BACKGROUND]);
        paint(&mut buffer, 3, 2, 1.0, None, &Fonts::default(), &mut Vec::new());
        assert!(buffer.iter().all(|&p| p == BACKGROUND));
    }

    #[test]
    fn painting_only_the_damage_over_the_last_frame_equals_painting_it_all() {
        // A 40 x 30 picture at scale 1, drawn at 1.5 (60 x 45): a band changes.
        let picture = |band: u8| -> Shown {
            let pixels: Vec<u8> = (0..30u32)
                .flat_map(|y| {
                    (0..40u32).flat_map(move |x| {
                        let v = if (10..20).contains(&y) && (5..25).contains(&x) { band } else { (x * 3 + y) as u8 };
                        [v, v, v, 0xff]
                    })
                })
                .collect();
            Shown {
                width: 40,
                height: 30,
                scale: 1.0,
                pixels: Arc::new(pixels),
                alpha: false,
                text: None,
                scroll: None,
                damage: Some([5, 10, 20, 10]),
                filter: None,
            }
        };
        let (fonts, mut columns) = (Fonts::default(), Vec::new());
        let (before, after) = (picture(7), picture(200));
        let mut kept = vec![0; 60 * 45];
        paint(&mut kept, 60, 45, 1.5, Some(&before), &fonts, &mut columns);
        let region = damaged(&after, after.damage, 60, 45, 1.5).expect("a region");
        assert!(region[2] - region[0] < 60 && region[3] - region[1] < 45, "only part: {region:?}");
        paint_rows(&mut kept, 60, 45, 1.5, Some(&after), &fonts, &mut columns, Some(region));
        let mut whole = vec![0; 60 * 45];
        paint(&mut whole, 60, 45, 1.5, Some(&after), &fonts, &mut columns);
        assert!(kept == whole, "the damage painted over the last frame differs from a whole paint");
    }

    #[test]
    fn the_colour_filter_goes_over_what_is_painted_whole_or_in_part() {
        use pw_viewer_sdk::visual::Filter;
        let invert = Filter::new(pw_proto::common::ColorFilter::Invert);
        let pixels: Vec<u8> = (0..20u32 * 10).flat_map(|i| [i as u8, (i * 7) as u8, 0x40, 0xff]).collect();
        let shown = |filter, damage| Shown {
            width: 20,
            height: 10,
            scale: 1.0,
            pixels: Arc::new(pixels.clone()),
            alpha: false,
            text: None,
            scroll: None,
            damage,
            filter,
        };
        let (fonts, mut columns) = (Fonts::default(), Vec::new());
        let (mut plain, mut filtered) = (vec![0; 200], vec![0; 200]);
        paint(&mut plain, 20, 10, 1.0, Some(&shown(None, None)), &fonts, &mut columns);
        paint(&mut filtered, 20, 10, 1.0, Some(&shown(invert, None)), &fonts, &mut columns);
        assert!(plain.iter().zip(&filtered).all(|(p, f)| *f == (!p & 0x00ff_ffff) | 0xff00_0000), "every pixel inverted, opaque");
        // A damaged region repainted through the filter matches a whole paint.
        let mut kept = filtered.clone();
        let part = shown(invert, Some([2, 3, 5, 4]));
        let region = damaged(&part, part.damage, 20, 10, 1.0);
        paint_rows(&mut kept, 20, 10, 1.0, Some(&part), &fonts, &mut columns, region);
        assert_eq!(kept, filtered, "a part repainted isn't filtered twice");
    }

    /// A picture with transparent parts keeps them (premultiplied, as
    /// drawn), through a colour filter too; an opaque one's unused fourth
    /// byte is made opaque.
    #[test]
    fn transparent_parts_are_kept_and_opaque_pictures_made_opaque() {
        use pw_viewer_sdk::visual::Filter;
        // Clear, half-transparent red, opaque blue, and an opaque picture's
        // pixel with junk in its fourth byte.
        let pixels = vec![0, 0, 0, 0, 0, 0, 128, 128, 255, 0, 0, 255, 1, 2, 3, 7];
        let shown = |alpha, filter| Shown {
            width: 4,
            height: 1,
            scale: 1.0,
            pixels: Arc::new(pixels.clone()),
            alpha,
            text: None,
            scroll: None,
            damage: None,
            filter,
        };
        let (fonts, mut columns, mut buffer) = (Fonts::default(), Vec::new(), vec![0; 4]);
        paint(&mut buffer, 4, 1, 1.0, Some(&shown(true, None)), &fonts, &mut columns);
        assert_eq!(buffer, [0, 0x8080_0000, 0xff00_00ff, 0x0703_0201]);
        paint(&mut buffer, 4, 1, 1.0, Some(&shown(false, None)), &fonts, &mut columns);
        assert_eq!(buffer, [0xff00_0000, 0xff80_0000, 0xff00_00ff, 0xff03_0201]);
        // Inverted: the clear pixel stays clear, the half-transparent one
        // half-transparent cyan.
        let invert = Filter::new(pw_proto::common::ColorFilter::Invert);
        paint(&mut buffer, 4, 1, 1.0, Some(&shown(true, invert)), &fonts, &mut columns);
        assert_eq!(buffer[..3], [0, 0x8000_8080, 0xffff_ff00]);
    }
}
