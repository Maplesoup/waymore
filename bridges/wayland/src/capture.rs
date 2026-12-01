//! Turning a committed buffer into a window picture: the crop to the window
//! geometry (apps draw shadows outside it), damage in picture coordinates,
//! and the copy of only the bands that changed.

use pw_frame::Pixels;

/// A rectangle in picture pixels: x, y, width, height.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub fn bottom(self) -> u32 {
        self.y + self.height
    }
}

/// Where the picture comes from in the buffer: x, y, width, height (buffer pixels).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Crop {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

impl Crop {
    /// The window geometry (logical, relative to the surface) in a buffer of
    /// `width`×`height` at `ratio` buffer pixels per logical pixel, kept inside
    /// the buffer. Without a geometry, the whole buffer.
    pub fn new(geometry: Option<(i32, i32, i32, i32)>, ratio: f64, width: usize, height: usize) -> Self {
        let Some((gx, gy, gw, gh)) = geometry else { return Crop { x: 0, y: 0, width, height } };
        let px = |v: i32| (f64::from(v.max(0)) * ratio).round() as usize;
        let (x, y) = (px(gx).min(width.saturating_sub(1)), px(gy).min(height.saturating_sub(1)));
        Crop { x, y, width: px(gw).clamp(1, width - x), height: px(gh).clamp(1, height - y) }
    }
}

/// A damage rectangle in buffer pixels (x, y, w, h, possibly fractional after
/// scaling) as picture pixels: moved by the crop, grown a pixel each way for
/// rounding, and clipped. None if it misses the picture.
pub fn damage_in_picture(d: (f64, f64, f64, f64), crop: Crop) -> Option<Rect> {
    let (x0, y0) = ((d.0.floor() - 1.0 - crop.x as f64).max(0.0), (d.1.floor() - 1.0 - crop.y as f64).max(0.0));
    let x1 = ((d.0 + d.2).ceil() + 1.0 - crop.x as f64).min(crop.width as f64);
    let y1 = ((d.1 + d.3).ceil() + 1.0 - crop.y as f64).min(crop.height as f64);
    (x1 > x0 && y1 > y0).then_some(Rect { x: x0 as u32, y: y0 as u32, width: (x1 - x0) as u32, height: (y1 - y0) as u32 })
}

/// The picture in `pool` (an shm buffer: packed 4-byte pixels at `stride`
/// from `offset`) cropped to `crop`. With `prev` (the last picture, same
/// size), only bands touching `damage` are copied; the rest are shared.
pub fn capture(pool: &[u8], offset: usize, stride: usize, crop: Crop, prev: Option<&Pixels>, damage: &[Rect]) -> Pixels {
    let changed = |first: usize, last: usize| damage.iter().any(|r| (r.y as usize) <= last && r.bottom() as usize > first);
    Pixels::update(prev, crop.width as u32, crop.height as u32, changed, |y, row| {
        let start = offset + (crop.y + y) * stride + crop.x * 4;
        row.copy_from_slice(&pool[start..start + crop.width * 4]);
    })
}

/// Packs a rectangle of `picture` (rows of 4-byte pixels).
pub fn pack_rect(picture: &Pixels, r: Rect) -> Vec<u8> {
    let mut out = Vec::with_capacity(r.width as usize * r.height as usize * 4);
    for y in r.y..r.bottom() {
        out.extend_from_slice(&picture.row(y as usize)[r.x as usize * 4..(r.x + r.width) as usize * 4]);
    }
    out
}

/// Draws `layer` over `picture` with its top-left at `pos` (picture pixels,
/// possibly outside it); returns the rectangle it covered.
pub fn draw_over(picture: &mut Pixels, layer: &Pixels, pos: (i32, i32)) -> Option<Rect> {
    let (fw, fh) = (picture.width() as i32, picture.height() as i32);
    let (x0, x1) = (pos.0.max(0), (pos.0 + layer.width() as i32).min(fw));
    let (y0, y1) = (pos.1.max(0), (pos.1 + layer.height() as i32).min(fh));
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    for y in y0..y1 {
        let src = &layer.row((y - pos.1) as usize)[((x0 - pos.0) * 4) as usize..((x1 - pos.0) * 4) as usize];
        picture.row_mut(y as usize)[(x0 * 4) as usize..][..src.len()].copy_from_slice(src);
    }
    Some(Rect { x: x0 as u32, y: y0 as u32, width: (x1 - x0) as u32, height: (y1 - y0) as u32 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crops_stay_inside_the_buffer() {
        assert_eq!(Crop::new(None, 1.0, 100, 50), Crop { x: 0, y: 0, width: 100, height: 50 });
        // Shadows of 10 logical pixels at scale 1.5.
        assert_eq!(Crop::new(Some((10, 10, 60, 20)), 1.5, 120, 60), Crop { x: 15, y: 15, width: 90, height: 30 });
        assert_eq!(Crop::new(Some((10, 10, 600, 200)), 1.0, 100, 50), Crop { x: 10, y: 10, width: 90, height: 40 });
    }

    #[test]
    fn damage_moves_with_the_crop_and_is_clipped() {
        let crop = Crop { x: 10, y: 10, width: 50, height: 50 };
        assert_eq!(damage_in_picture((20.0, 20.0, 5.0, 5.0), crop), Some(Rect { x: 9, y: 9, width: 7, height: 7 }));
        assert_eq!(damage_in_picture((0.0, 0.0, 5.0, 5.0), crop), None);
        assert_eq!(damage_in_picture((55.5, 0.0, 100.0, 100.0), crop), Some(Rect { x: 44, y: 0, width: 6, height: 50 }));
    }

    #[test]
    fn capture_copies_only_damaged_bands() {
        let (w, h, stride) = (4usize, 40usize, 20usize);
        let mut pool: Vec<u8> = (0..stride * h).map(|i| (i / stride) as u8).collect();
        let crop = Crop { x: 1, y: 0, width: w - 1, height: h };
        let first = capture(&pool, 0, stride, crop, None, &[]);
        assert_eq!(first.row(5), &[5; 12]);
        pool[stride * 30 + 4] = 99;
        let damage = [Rect { x: 0, y: 30, width: 1, height: 1 }];
        let second = capture(&pool, 0, stride, crop, Some(&first), &damage);
        assert!(second.shares_row(&first, 0));
        assert_eq!(second.row(30)[0], 99);
    }

    #[test]
    fn layers_draw_clipped() {
        let mut base = Pixels::update(None, 4, 4, |_, _| true, |_, row| row.fill(1));
        let layer = Pixels::update(None, 2, 2, |_, _| true, |_, row| row.fill(7));
        assert_eq!(draw_over(&mut base, &layer, (3, -1)), Some(Rect { x: 3, y: 0, width: 1, height: 1 }));
        assert_eq!(base.row(0)[12..16], [7; 4]);
        assert_eq!(pack_rect(&base, Rect { x: 2, y: 0, width: 2, height: 1 }), [1, 1, 1, 1, 7, 7, 7, 7]);
        assert_eq!(draw_over(&mut base, &layer, (9, 9)), None);
    }
}
