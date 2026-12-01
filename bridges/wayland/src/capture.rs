//! Where a window's picture is in a committed buffer: the crop to the window
//! geometry (apps draw shadows outside it), damage in picture coordinates,
//! and the byte offset of a picture rectangle in the client's buffer (the
//! host reads it from there; nothing is copied here).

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

    pub fn right(self) -> u32 {
        self.x + self.width
    }

    pub fn intersect(self, other: Rect) -> Option<Rect> {
        let (x0, y0) = (self.x.max(other.x), self.y.max(other.y));
        let (x1, y1) = (self.right().min(other.right()), self.bottom().min(other.bottom()));
        (x1 > x0 && y1 > y0).then_some(Rect { x: x0, y: y0, width: x1 - x0, height: y1 - y0 })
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

/// A buffer's layout: where its first pixel is in the pool, and its stride.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub offset: u64,
    pub stride: u32,
}

impl Layout {
    /// The byte offset in the pool of picture pixel (x, y), for a picture
    /// cropped from this buffer at `crop`.
    pub fn at(self, crop: Crop, x: u32, y: u32) -> u64 {
        self.offset + (crop.y as u64 + u64::from(y)) * u64::from(self.stride) + (crop.x as u64 + u64::from(x)) * 4
    }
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
    fn rectangles_map_into_the_buffer() {
        let layout = Layout { offset: 4096, stride: 400 };
        let crop = Crop { x: 10, y: 5, width: 50, height: 50 };
        assert_eq!(layout.at(crop, 0, 0), 4096 + 5 * 400 + 40);
        assert_eq!(layout.at(crop, 2, 1), 4096 + 6 * 400 + 48);
        let a = Rect { x: 0, y: 0, width: 10, height: 10 };
        assert_eq!(a.intersect(Rect { x: 5, y: 8, width: 10, height: 10 }), Some(Rect { x: 5, y: 8, width: 5, height: 2 }));
        assert_eq!(a.intersect(Rect { x: 10, y: 0, width: 1, height: 1 }), None);
    }
}
