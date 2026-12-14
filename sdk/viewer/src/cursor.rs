//! Windows' cursors for viewers that draw an app's picture themselves
//! (winit's custom cursors, a browser's CSS `cursor`): the picture as
//! straight RGBA at one pixel per logical pixel, and shapes by their CSS
//! names, which the protocol's are.

use pw_proto::common::{CursorImage, CursorShape};

/// An app's cursor picture, ready to show.
#[derive(Clone, Debug, PartialEq)]
pub struct Picture {
    /// Bound: `width` × `height` × 4 bytes, each at most the `max` asked for.
    /// Straight (not premultiplied) RGBA.
    pub rgba: Vec<u8>,
    pub width: u16,
    pub height: u16,
    /// The point it points from, in its pixels.
    pub hotspot: (u16, u16),
}

/// The picture at one pixel per logical pixel (nearest neighbour when its
/// scale isn't 1; a scale below 1, large cursors, enlarges it), no side
/// over `max` (shrunk to fit, its shape kept: a browser ignores a cursor
/// over 128 pixels), un-premultiplied and in RGBA order. The decoder
/// checked its size, hotspot and scale.
pub fn picture(i: &CursorImage, max: u32) -> Picture {
    let (logical_w, logical_h) = (f64::from(i.width) / i.scale, f64::from(i.height) / i.scale);
    let fit = (f64::from(max) / logical_w.max(logical_h)).min(1.0);
    let scaled = |n: f64| ((n * fit).round() as u32).clamp(1, max.max(1));
    let (width, height) = (scaled(logical_w), scaled(logical_h));
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height {
        let sy = ((f64::from(y) + 0.5) * f64::from(i.height) / f64::from(height)) as usize;
        for x in 0..width {
            let sx = ((f64::from(x) + 0.5) * f64::from(i.width) / f64::from(width)) as usize;
            let at = (sy.min(i.height as usize - 1) * i.width as usize + sx.min(i.width as usize - 1)) * 4;
            let [b, g, r, a] = [i.pixels[at], i.pixels[at + 1], i.pixels[at + 2], i.pixels[at + 3]];
            let straight = |c: u8| if a == 0 { 0 } else { ((u32::from(c) * 255 + u32::from(a) / 2) / u32::from(a)).min(255) as u8 };
            rgba.extend_from_slice(&[straight(r), straight(g), straight(b), a]);
        }
    }
    let hotspot = |h: u32, from: u32, to: u32| ((u64::from(h) * u64::from(to) / u64::from(from)) as u32).min(to - 1) as u16;
    Picture {
        rgba,
        width: width as u16,
        height: height as u16,
        hotspot: (hotspot(i.hotspot_x, i.width, width), hotspot(i.hotspot_y, i.height, height)),
    }
}

/// A shape's CSS `cursor` keyword (`none` hides it).
pub fn css(shape: CursorShape) -> String {
    shape.as_str_name().trim_start_matches("CURSOR_SHAPE_").to_ascii_lowercase().replace('_', "-")
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;

    fn image(width: u32, height: u32, scale: f64, pixels: Vec<u8>) -> CursorImage {
        CursorImage { width, height, scale, hotspot_x: 3, hotspot_y: 1, pixels: Bytes::from(pixels) }
    }

    #[test]
    fn pictures_are_unpremultiplied_and_brought_to_logical_size() {
        // 4 x 2 at scale 1: half-transparent red (premultiplied BGRA 0,0,128,128), opaque blue.
        let px = [[0, 0, 128, 128], [255, 0, 0, 255]].repeat(4).concat();
        let p = picture(&image(4, 2, 1.0, px), 256);
        assert_eq!((p.width, p.height, p.hotspot), (4, 2, (3, 1)));
        assert_eq!(p.rgba[..8], [255, 0, 0, 128, 0, 0, 255, 255]);
        // 8 x 4 at scale 2 shows as 4 x 2, hotspot halved.
        let p = picture(&image(8, 4, 2.0, vec![255; 128]), 256);
        assert_eq!((p.width, p.height, p.hotspot, p.rgba.len()), (4, 2, (1, 0), 32));
        // 4 x 2 at a half shows as 8 x 4 (large cursors).
        let p = picture(&image(4, 2, 0.5, vec![255; 32]), 256);
        assert_eq!((p.width, p.height, p.hotspot), (8, 4, (6, 2)));
        // Fully transparent pixels stay black and clear.
        assert!(picture(&image(4, 2, 1.0, vec![0; 32]), 256).rgba.iter().all(|&c| c == 0));
    }

    #[test]
    fn pictures_over_the_largest_are_shrunk_to_fit_their_shape_kept() {
        // 256 x 64 at scale 1, to at most 128: 128 x 32, the hotspot with it.
        let p = picture(&CursorImage { hotspot_x: 200, hotspot_y: 40, ..image(256, 64, 1.0, vec![255; 256 * 64 * 4]) }, 128);
        assert_eq!((p.width, p.height, p.hotspot, p.rgba.len()), (128, 32, (100, 20), 128 * 32 * 4));
        // Enlarged by large cursors past it: the same.
        let p = picture(&image(100, 25, 0.5, vec![255; 100 * 25 * 4]), 128);
        assert_eq!((p.width, p.height), (128, 32));
    }

    #[test]
    fn shapes_are_css_keywords() {
        assert_eq!(css(CursorShape::Default), "default");
        assert_eq!(css(CursorShape::None), "none");
        assert_eq!(css(CursorShape::NoDrop), "no-drop");
        assert_eq!(css(CursorShape::NwseResize), "nwse-resize");
        assert_eq!(css(CursorShape::ZoomOut), "zoom-out");
        // Every shape a keyword of its own.
        let all: std::collections::BTreeSet<String> = (0..=34).filter_map(|n| CursorShape::try_from(n).ok()).map(css).collect();
        assert_eq!(all.len(), 35);
    }
}
