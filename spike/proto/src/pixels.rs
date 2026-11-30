//! A frame's pixels as bands of rows that consecutive frames share: a capture
//! copies only the bands the app damaged and reuses the rest of the previous
//! frame, and the encoder skips rows it knows are shared. Damage-limited
//! capture without buffer-age bookkeeping: a band is never written once shared
//! (writes copy it first).

use std::sync::Arc;

/// Rows per band: 16 rows of a 4K window is ~240 KB.
pub const BAND_ROWS: usize = 16;

/// Tightly packed BGRX (stride = width * 4), in bands of [`BAND_ROWS`] rows
/// (the last may be shorter).
#[derive(Clone, Default)]
pub struct Pixels {
    width: u32,
    height: u32,
    bands: Vec<Arc<Vec<u8>>>,
}

impl Pixels {
    /// Copies a packed BGRX frame.
    pub fn from_packed(width: u32, height: u32, bgrx: &[u8]) -> Self {
        let stride = width as usize * 4;
        assert_eq!(bgrx.len(), stride * height as usize, "not a packed {width}x{height} frame");
        Self { width, height, bands: bgrx.chunks(stride * BAND_ROWS).map(|b| Arc::new(b.to_vec())).collect() }
    }

    /// A frame of `width`×`height` built from `prev` (same size) where
    /// `damaged(first_row, last_row)` says a band is unchanged, so it's shared;
    /// every other band is filled row by row by `fill(y, row)`. Without a
    /// `prev` of the same size, every band is filled.
    pub fn update(
        prev: Option<&Pixels>,
        width: u32,
        height: u32,
        damaged: impl Fn(usize, usize) -> bool,
        mut fill: impl FnMut(usize, &mut [u8]),
    ) -> Self {
        let stride = width as usize * 4;
        let prev = prev.filter(|p| (p.width, p.height) == (width, height));
        let bands = (0..(height as usize).div_ceil(BAND_ROWS))
            .map(|b| {
                let (first, last) = (b * BAND_ROWS, ((b + 1) * BAND_ROWS).min(height as usize) - 1);
                match prev {
                    Some(prev) if !damaged(first, last) => prev.bands[b].clone(),
                    _ => {
                        let mut band = vec![0; (last - first + 1) * stride];
                        for (i, row) in band.chunks_exact_mut(stride).enumerate() {
                            fill(first + i, row);
                        }
                        Arc::new(band)
                    }
                }
            })
            .collect();
        Self { width, height, bands }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn is_empty(&self) -> bool {
        self.bands.is_empty()
    }

    fn stride(&self) -> usize {
        self.width as usize * 4
    }

    pub fn row(&self, y: usize) -> &[u8] {
        let stride = self.stride();
        &self.bands[y / BAND_ROWS][(y % BAND_ROWS) * stride..][..stride]
    }

    /// Row `y` for writing; its band is copied first if another frame shares it.
    pub fn row_mut(&mut self, y: usize) -> &mut [u8] {
        let stride = self.stride();
        &mut Arc::make_mut(&mut self.bands[y / BAND_ROWS])[(y % BAND_ROWS) * stride..][..stride]
    }

    /// Row `y` is the very same memory as row `y` of `other` (so equal).
    pub fn shares_row(&self, other: &Pixels, y: usize) -> bool {
        (self.width, self.height) == (other.width, other.height) && Arc::ptr_eq(&self.bands[y / BAND_ROWS], &other.bands[y / BAND_ROWS])
    }

    /// Bands not shared with `other` (all of them if the sizes differ).
    pub fn bands_not_shared_with(&self, other: &Pixels) -> usize {
        if (self.width, self.height) != (other.width, other.height) {
            return self.bands.len();
        }
        self.bands.iter().zip(&other.bands).filter(|(a, b)| !Arc::ptr_eq(a, b)).count()
    }

    /// Appends the frame, packed, to `out`.
    pub fn pack_into(&self, out: &mut Vec<u8>) {
        out.reserve(self.stride() * self.height as usize);
        for band in &self.bands {
            out.extend_from_slice(band);
        }
    }

    pub fn to_packed(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.pack_into(&mut out);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undamaged_bands_are_shared_and_writes_copy_them() {
        let (w, h) = (2u32, 40u32);
        let a = Pixels::update(None, w, h, |_, _| true, |y, row| row.fill(y as u8));
        assert_eq!(a.row(17), &[17; 8]);
        // Only rows 20..=21 damaged: the band holding them is new, the others shared.
        let b = Pixels::update(Some(&a), w, h, |first, last| first <= 21 && last >= 20, |y, row| row.fill(100 + y as u8));
        assert!(b.shares_row(&a, 0) && b.shares_row(&a, 39));
        assert!(!b.shares_row(&a, 20));
        assert_eq!(b.row(20), &[120; 8]);
        assert_eq!(b.bands_not_shared_with(&a), 1);
        let mut c = b.clone();
        c.row_mut(0)[0] = 9;
        assert!(!c.shares_row(&b, 0) && b.row(0)[0] == 0);
        assert_eq!(Pixels::from_packed(w, h, &a.to_packed()).to_packed(), a.to_packed());
    }
}
