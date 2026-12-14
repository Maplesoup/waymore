//! Windows' cursors for viewers that draw an app's picture themselves
//! (winit's custom cursors, a browser's CSS `cursor`): the picture as
//! straight RGBA at one pixel per logical pixel, and shapes by their CSS
//! names, which the protocol's are.
//!
//! Large cursors (decision 18): [`sized`] shows a cursor at the settings'
//! size, an app's picture enlarged and a shape drawn: by the desktop's
//! theme where a viewer has one, else from the SDK's own set (high
//! contrast: black with a white outline), each shape's outlines defined
//! once on a grid and given as SVG ([`svg`], for a browser, which can't
//! enlarge its named cursors and draws SVG sharp at any size) or as pixels
//! ([`drawn`], for desktops without a theme).

use pw_proto::common::{Cursor, CursorImage, CursorKind, CursorShape};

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
    picture_at(i, 1.0, max)
}

/// As [`picture`], at `density` pixels a logical pixel (a screen's scale:
/// an app's picture at scale 2 is its own pixels on a 2x screen), no side
/// over `max` logical pixels; the hotspot in the picture's pixels.
pub fn picture_at(i: &CursorImage, density: f64, max: u32) -> Picture {
    let density = if density.is_finite() && density > 0.0 { density } else { 1.0 };
    let (logical_w, logical_h) = (f64::from(i.width) / i.scale, f64::from(i.height) / i.scale);
    let fit = (f64::from(max) / logical_w.max(logical_h)).min(1.0) * density;
    let largest = (f64::from(max.max(1)) * density).round() as u32;
    let scaled = |n: f64| ((n * fit).round() as u32).clamp(1, largest.max(1));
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

/// Large cursors: `cursor` shown at `size` logical pixels (None: as the
/// desktop likes, so `cursor` itself) on a screen at `scale` buffer pixels
/// a logical one, where the desktop's own cursors are `desktop` pixels: an
/// app's picture enlarged by `size` over `desktop` (its scale lowered), a
/// shape [`drawn`]. Hidden stays hidden.
pub fn sized(cursor: &Cursor, size: Option<f64>, desktop: f64, scale: f64) -> Cursor {
    let Some(size) = size else { return cursor.clone() };
    let shape = match &cursor.cursor {
        Some(CursorKind::Image(image)) => {
            let factor = size / desktop;
            return Cursor { cursor: Some(CursorKind::Image(CursorImage { scale: image.scale / factor, ..image.clone() })) };
        }
        Some(CursorKind::Shape(s)) => CursorShape::try_from(*s).unwrap_or_default(),
        None => CursorShape::Default,
    };
    match drawn(shape, size, scale) {
        Some(image) => Cursor { cursor: Some(CursorKind::Image(image)) },
        None => cursor.clone(),
    }
}

/// The design grid shapes are drawn on: 32 units a side, y down.
const GRID: f64 = 32.0;
/// How far the white outline reaches past the black, grid units.
const OUTLINE: f64 = 2.0;

/// A point on the grid.
type P = (f64, f64);

/// A shape's drawing: filled outlines (non-zero winding: holes go the
/// other way round) and the point it points from.
struct Drawing {
    /// Bound: a drawing's parts, a dozen at most.
    parts: Vec<Vec<P>>,
    hotspot: P,
}

impl Drawing {
    fn new(hotspot: P) -> Drawing {
        Drawing { parts: Vec::new(), hotspot }
    }

    /// A filled outline (any way round).
    fn fill(mut self, mut points: Vec<P>) -> Drawing {
        if area(&points) < 0.0 {
            points.reverse();
        }
        self.parts.push(points);
        self
    }

    /// A hole in what's filled before it.
    fn hole(mut self, mut points: Vec<P>) -> Drawing {
        if area(&points) > 0.0 {
            points.reverse();
        }
        self.parts.push(points);
        self
    }

    fn rect(self, x0: f64, y0: f64, x1: f64, y1: f64) -> Drawing {
        self.fill(vec![(x0, y0), (x1, y0), (x1, y1), (x0, y1)])
    }

    /// A bar `width` wide from `a` to `b`.
    fn bar(self, a: P, b: P, width: f64) -> Drawing {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let len = dx.hypot(dy).max(1e-9);
        let (nx, ny) = (-dy / len * width / 2.0, dx / len * width / 2.0);
        self.fill(vec![(a.0 + nx, a.1 + ny), (b.0 + nx, b.1 + ny), (b.0 - nx, b.1 - ny), (a.0 - nx, a.1 - ny)])
    }

    fn ring(self, c: P, outer: f64, inner: f64) -> Drawing {
        self.fill(circle(c, outer)).hole(circle(c, inner))
    }

    /// Everything turned `degrees` (clockwise on screen) about the grid's
    /// centre, the hotspot with it.
    fn turned(mut self, degrees: f64) -> Drawing {
        let (sin, cos) = degrees.to_radians().sin_cos();
        let c = GRID / 2.0;
        let turn = |(x, y): P| (c + (x - c) * cos - (y - c) * sin, c + (x - c) * sin + (y - c) * cos);
        for part in &mut self.parts {
            for p in part.iter_mut() {
                *p = turn(*p);
            }
        }
        self.hotspot = turn(self.hotspot);
        self
    }
}

/// Twice the signed area (positive: clockwise on screen, y down).
fn area(points: &[P]) -> f64 {
    let n = points.len();
    (0..n).map(|i| points[i].0 * points[(i + 1) % n].1 - points[(i + 1) % n].0 * points[i].1).sum()
}

fn circle(c: P, r: f64) -> Vec<P> {
    (0..32).map(|i| f64::from(i) * std::f64::consts::TAU / 32.0).map(|a| (c.0 + r * a.cos(), c.1 + r * a.sin())).collect()
}

/// The arrow, its tip at (4, 3), room at its foot for a badge.
fn arrow() -> Drawing {
    Drawing::new((4.0, 3.0)).fill(vec![(4.0, 3.0), (4.0, 25.0), (9.5, 20.0), (13.5, 28.5), (17.0, 27.0), (13.0, 19.0), (20.5, 19.0)])
}

/// A double arrow across the grid's middle, left to right.
fn double_arrow() -> Drawing {
    Drawing::new((16.0, 16.0)).rect(8.0, 14.75, 24.0, 17.25).fill(vec![(2.5, 16.0), (9.0, 10.0), (9.0, 22.0)]).fill(vec![
        (29.5, 16.0),
        (23.0, 10.0),
        (23.0, 22.0),
    ])
}

/// Two bars a gap apart, arrows out from them left and right.
fn split_arrow() -> Drawing {
    Drawing::new((16.0, 16.0))
        .rect(13.0, 4.0, 14.75, 28.0)
        .rect(17.25, 4.0, 19.0, 28.0)
        .rect(7.0, 14.75, 13.0, 17.25)
        .rect(19.0, 14.75, 25.0, 17.25)
        .fill(vec![(2.5, 16.0), (8.0, 10.5), (8.0, 21.5)])
        .fill(vec![(29.5, 16.0), (24.0, 10.5), (24.0, 21.5)])
}

/// Arrows out four ways.
fn four_ways() -> Drawing {
    Drawing::new((16.0, 16.0))
        .rect(14.0, 7.0, 18.0, 25.0)
        .rect(7.0, 14.0, 25.0, 18.0)
        .fill(vec![(16.0, 2.5), (10.5, 8.0), (21.5, 8.0)])
        .fill(vec![(16.0, 29.5), (10.5, 24.0), (21.5, 24.0)])
        .fill(vec![(2.5, 16.0), (8.0, 10.5), (8.0, 21.5)])
        .fill(vec![(29.5, 16.0), (24.0, 10.5), (24.0, 21.5)])
}

/// The text cursor, an I-beam.
fn beam() -> Drawing {
    Drawing::new((16.0, 16.0)).rect(14.75, 5.0, 17.25, 27.0).rect(11.0, 4.0, 21.0, 6.5).rect(11.0, 25.5, 21.0, 28.0)
}

/// A hand: `fingers` up (their tops' heights), the index longest when pointing.
fn hand(hotspot: P, fingers: [f64; 4], palm_top: f64) -> Drawing {
    let mut d = Drawing::new(hotspot).rect(8.0, palm_top, 25.0, 27.0).rect(10.0, 26.5, 23.0, 29.5);
    for (i, top) in fingers.into_iter().enumerate() {
        let x = 8.5 + 4.1 * i as f64;
        d = d.rect(x, top, x + 3.6, palm_top + 1.0).fill(circle((x + 1.8, top), 1.8));
    }
    d.fill(vec![(8.5, palm_top + 1.0), (4.5, palm_top - 2.5), (3.0, palm_top), (8.0, palm_top + 8.0)])
}

/// A magnifying glass, `plus` or minus in its lens.
fn magnifier(plus: bool) -> Drawing {
    let d = Drawing::new((13.0, 13.0)).ring((13.0, 13.0), 10.0, 7.0).bar((19.5, 19.5), (27.0, 27.0), 4.5).rect(8.5, 11.75, 17.5, 14.25);
    if plus { d.rect(11.75, 8.5, 14.25, 17.5) } else { d }
}

/// The SDK's drawing of `shape` (None for `none`, which hides).
fn drawing(shape: CursorShape) -> Option<Drawing> {
    use CursorShape as S;
    Some(match shape {
        S::None => return None,
        S::Default => arrow(),
        S::ContextMenu => arrow().rect(19.5, 18.5, 29.5, 20.5).rect(19.5, 22.5, 29.5, 24.5).rect(19.5, 26.5, 29.5, 28.5),
        S::Help => arrow()
            .rect(21.0, 15.0, 28.5, 17.5)
            .rect(26.0, 15.0, 28.5, 22.5)
            .rect(22.5, 20.0, 28.5, 22.5)
            .rect(22.5, 20.0, 25.0, 25.5)
            .rect(22.5, 27.0, 25.0, 29.5),
        S::Progress => arrow().ring((23.5, 23.5), 5.5, 3.25),
        S::Copy => arrow().rect(19.5, 23.25, 29.5, 25.75).rect(23.25, 19.5, 25.75, 29.5),
        S::Alias => arrow().rect(19.5, 19.5, 22.0, 27.0).rect(19.5, 24.5, 25.0, 27.0).fill(vec![(29.5, 25.75), (25.0, 21.5), (25.0, 29.5)]),
        S::NoDrop => arrow().ring((23.5, 23.5), 5.5, 3.25).bar((20.0, 27.0), (27.0, 20.0), 2.0),
        S::Wait => Drawing::new((16.0, 16.0))
            .rect(8.0, 3.0, 24.0, 6.0)
            .rect(8.0, 26.0, 24.0, 29.0)
            .fill(vec![(9.5, 6.0), (22.5, 6.0), (16.0, 16.0)])
            .fill(vec![(16.0, 16.0), (22.5, 26.0), (9.5, 26.0)]),
        S::Pointer => hand((10.3, 2.7), [4.5, 10.0, 11.0, 13.0], 15.5),
        S::Grab => hand((16.0, 16.0), [7.0, 5.5, 6.0, 8.0], 15.0),
        S::Grabbing => hand((16.0, 16.0), [11.0, 10.5, 11.0, 12.0], 13.5),
        S::Cell => Drawing::new((16.0, 16.0)).rect(13.0, 5.0, 19.0, 27.0).rect(5.0, 13.0, 27.0, 19.0),
        S::Crosshair => Drawing::new((16.0, 16.0))
            .rect(15.0, 3.0, 17.0, 13.0)
            .rect(15.0, 19.0, 17.0, 29.0)
            .rect(3.0, 15.0, 13.0, 17.0)
            .rect(19.0, 15.0, 29.0, 17.0),
        S::Text => beam(),
        S::VerticalText => beam().turned(90.0),
        S::Move => four_ways(),
        S::AllScroll => four_ways().fill(circle((16.0, 16.0), 3.5)),
        S::NotAllowed => Drawing::new((16.0, 16.0)).ring((16.0, 16.0), 12.0, 8.5).bar((8.5, 23.5), (23.5, 8.5), 3.5),
        S::EResize | S::WResize | S::EwResize => double_arrow(),
        S::NResize | S::SResize | S::NsResize => double_arrow().turned(90.0),
        S::NwResize | S::SeResize | S::NwseResize => double_arrow().turned(45.0),
        S::NeResize | S::SwResize | S::NeswResize => double_arrow().turned(-45.0),
        S::ColResize => split_arrow(),
        S::RowResize => split_arrow().turned(90.0),
        S::ZoomIn => magnifier(true),
        S::ZoomOut => magnifier(false),
    })
}

/// `shape` drawn by the SDK at `size` logical pixels for a screen at
/// `scale` (at most 256 pixels a side, the protocol's largest): black with
/// a white outline, anti-aliased, as premultiplied BGRA. None for `none`.
pub fn drawn(shape: CursorShape, size: f64, scale: f64) -> Option<CursorImage> {
    let drawing = drawing(shape)?;
    let px = ((size * scale).round() as usize).clamp(8, 256);
    // Coverage of the fill: scanlines, four a pixel row, spans by non-zero winding.
    const SUB: usize = 4;
    let mut fill = vec![0f32; px * px];
    let unit = GRID / px as f64;
    let mut crossings: Vec<(f64, i32)> = Vec::new();
    for row in 0..px {
        for sub in 0..SUB {
            let y = (row as f64 + (sub as f64 + 0.5) / SUB as f64) * unit;
            crossings.clear();
            for part in &drawing.parts {
                for i in 0..part.len() {
                    let (a, b) = (part[i], part[(i + 1) % part.len()]);
                    if (a.1 <= y) != (b.1 <= y) {
                        let x = a.0 + (y - a.1) * (b.0 - a.0) / (b.1 - a.1);
                        crossings.push((x / unit, if b.1 > a.1 { 1 } else { -1 }));
                    }
                }
            }
            crossings.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut winding = 0;
            for pair in crossings.windows(2) {
                winding += pair[0].1;
                if winding == 0 {
                    continue;
                }
                let (from, to) = (pair[0].0.clamp(0.0, px as f64), pair[1].0.clamp(0.0, px as f64));
                let mut x = from.floor() as usize;
                while (x as f64) < to && x < px {
                    let covered = (to.min(x as f64 + 1.0) - from.max(x as f64)).max(0.0);
                    fill[row * px + x] += (covered / SUB as f64) as f32;
                    x += 1;
                }
            }
        }
    }
    // The outline: the fill grown by OUTLINE (a square's reach, row then
    // column), drawn white under it.
    let reach = ((OUTLINE / unit).round() as usize).max(1);
    let grow = |from: &[f32], across: bool| -> Vec<f32> {
        let mut out = vec![0f32; px * px];
        for a in 0..px {
            for b in 0..px {
                let at = |c: usize| if across { a * px + c } else { c * px + a };
                let lo = b.saturating_sub(reach);
                let hi = (b + reach).min(px - 1);
                out[at(b)] = (lo..=hi).map(|c| from[at(c)]).fold(0.0, f32::max);
            }
        }
        out
    };
    let outline = grow(&grow(&fill, true), false);
    let mut pixels = Vec::with_capacity(px * px * 4);
    for (f, o) in fill.iter().zip(&outline) {
        let f = f.clamp(0.0, 1.0);
        let white = o.clamp(0.0, 1.0) * (1.0 - f);
        let (w, a) = ((white * 255.0).round() as u8, ((f + white) * 255.0).round() as u8);
        pixels.extend_from_slice(&[w, w, w, a]);
    }
    let spot = |v: f64| ((v / unit) as u32).min(px as u32 - 1);
    Some(CursorImage {
        width: px as u32,
        height: px as u32,
        scale: px as f64 / size,
        hotspot_x: spot(drawing.hotspot.0),
        hotspot_y: spot(drawing.hotspot.1),
        pixels: pixels.into(),
    })
}

/// `shape` from the SDK's set as an SVG document `size` CSS pixels a side
/// (as [`drawn`] draws it: black, a white outline drawn round under it),
/// and its hotspot in those pixels. None for `none`.
pub fn svg(shape: CursorShape, size: f64) -> Option<(String, (f64, f64))> {
    use std::fmt::Write;
    let drawing = drawing(shape)?;
    let mut path = String::new();
    for part in &drawing.parts {
        for (i, (x, y)) in part.iter().enumerate() {
            let _ = write!(path, "{}{:.2} {:.2}", if i == 0 { "M" } else { "L" }, x, y);
        }
        path.push('Z');
    }
    let document = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='{size}' height='{size}' viewBox='0 0 {GRID} {GRID}'>\
         <path d='{path}' fill='white' stroke='white' stroke-width='{}' stroke-linejoin='round'/>\
         <path d='{path}' fill='black'/></svg>",
        2.0 * OUTLINE
    );
    let at = |v: f64| v * size / GRID;
    Some((document, (at(drawing.hotspot.0), at(drawing.hotspot.1))))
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
    fn pictures_at_a_screens_density_keep_their_own_pixels() {
        // 8 x 4 at scale 2 on a 2x screen: its own pixels, the hotspot as
        // the app put it; at 1x, half the size.
        let px: Vec<u8> = (0..32u8).flat_map(|i| [i, i, i, 255]).collect();
        let sharp = picture_at(&image(8, 4, 2.0, px.clone()), 2.0, 128);
        assert_eq!((sharp.width, sharp.height, sharp.hotspot), (8, 4, (3, 1)));
        let straight: Vec<u8> = px.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0], p[3]]).collect();
        assert_eq!(sharp.rgba, straight, "the app's own pixels, straight RGBA");
        assert_eq!(picture_at(&image(8, 4, 2.0, px.clone()), 1.0, 128), picture(&image(8, 4, 2.0, px), 128));
        // The largest side is logical: 128 of them, 256 pixels at 2x.
        let big = picture_at(&image(256, 64, 1.0, vec![255; 256 * 64 * 4]), 2.0, 128);
        assert_eq!((big.width, big.height), (256, 64));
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

    fn shapes() -> impl Iterator<Item = CursorShape> {
        (0..=34).filter_map(|n| CursorShape::try_from(n).ok())
    }

    #[test]
    fn every_shape_but_none_is_drawn_black_outlined_white_at_its_size() {
        for shape in shapes() {
            let Some(i) = drawn(shape, 48.0, 2.0) else {
                assert_eq!(shape, CursorShape::None, "only none hides");
                continue;
            };
            assert_eq!((i.width, i.height, i.scale), (96, 96, 2.0), "{shape:?}");
            assert!(i.hotspot_x < 96 && i.hotspot_y < 96, "{shape:?}");
            let px = i.pixels.as_chunks::<4>().0;
            assert_eq!(px.len(), 96 * 96);
            // Premultiplied: no channel over its alpha.
            assert!(px.iter().all(|p| p[..3].iter().all(|&c| c <= p[3])), "{shape:?}");
            let black = px.iter().filter(|p| p[3] == 255 && p[0] == 0).count();
            let white = px.iter().filter(|p| p[3] == 255 && p[0] == 255).count();
            assert!(black > 96 && white > 96, "{shape:?}: {black} black, {white} white");
            // Within the picture, with room for the outline at its edges.
            let edge = (0..96).flat_map(|k| [k, 95 * 96 + k, k * 96, k * 96 + 95]).filter(|&at| px[at][3] > 0).count();
            assert_eq!(edge, 0, "{shape:?} reaches the picture's edge");
        }
        // The protocol's largest picture, and the same shape at any size.
        let big = drawn(CursorShape::Default, 256.0, 2.0).unwrap();
        assert_eq!((big.width, big.scale), (256, 1.0));
        let (small, large) = (drawn(CursorShape::Text, 24.0, 1.0).unwrap(), drawn(CursorShape::Text, 96.0, 1.0).unwrap());
        assert_eq!((large.hotspot_x, large.hotspot_y), (small.hotspot_x * 4, small.hotspot_y * 4));
    }

    #[test]
    fn shapes_are_told_apart_but_a_resize_both_ways_is_one() {
        let picture = |s| drawn(s, 32.0, 1.0).map(|i| i.pixels);
        let distinct: std::collections::BTreeSet<_> = shapes().filter_map(picture).collect();
        // 35 shapes, none hidden; the eight one-way resizes drawn as their two-way ones.
        assert_eq!(distinct.len(), 34 - 8);
        assert_eq!(picture(CursorShape::EResize), picture(CursorShape::EwResize));
        assert_ne!(picture(CursorShape::EwResize), picture(CursorShape::NsResize));
    }

    #[test]
    fn shapes_as_svg_are_sized_and_point_where_their_pixels_do() {
        for shape in shapes() {
            let Some((doc, (hx, hy))) = svg(shape, 64.0) else {
                assert_eq!(shape, CursorShape::None);
                continue;
            };
            assert!(doc.starts_with("<svg ") && doc.contains("width='64' height='64'") && doc.ends_with("</svg>"), "{doc}");
            assert!(!doc.contains('"') && !doc.contains('#'), "quotes and hashes would need escaping in CSS: {doc}");
            let i = drawn(shape, 64.0, 1.0).unwrap();
            assert!((hx - f64::from(i.hotspot_x)).abs() <= 1.0 && (hy - f64::from(i.hotspot_y)).abs() <= 1.0, "{shape:?}");
        }
    }

    #[test]
    fn large_cursors_enlarge_pictures_and_draw_shapes() {
        let picture = Cursor { cursor: Some(CursorKind::Image(image(24, 24, 1.0, vec![255; 24 * 24 * 4]))) };
        // As the desktop likes: unchanged.
        assert_eq!(sized(&picture, None, 24.0, 1.0), picture);
        // Twice the desktop's: the picture's scale halves (shown twice the size).
        let Some(CursorKind::Image(big)) = sized(&picture, Some(48.0), 24.0, 1.0).cursor else { panic!() };
        assert_eq!((big.width, big.scale), (24, 0.5));
        // A shape (and no cursor said, the default) drawn at the size.
        for cursor in [Cursor { cursor: Some(CursorKind::Shape(CursorShape::Text as i32)) }, Cursor::default()] {
            let Some(CursorKind::Image(i)) = sized(&cursor, Some(48.0), 24.0, 2.0).cursor else { panic!() };
            assert_eq!((i.width, i.scale), (96, 2.0));
        }
        // Hidden stays hidden.
        let hidden = Cursor { cursor: Some(CursorKind::Shape(CursorShape::None as i32)) };
        assert_eq!(sized(&hidden, Some(48.0), 24.0, 1.0), hidden);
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
