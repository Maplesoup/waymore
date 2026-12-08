//! A picture's pixels as bands of rows that consecutive pictures share: an
//! update copies only the bands that changed and reuses the rest, and the
//! encoder skips rows it knows are shared. A band is never written while
//! shared (writes copy it first).

use std::sync::Arc;

use crate::BufferPool;

/// Rows per band: 16 rows of a 4K window is ~240 KB.
pub const BAND_ROWS: usize = 16;

/// What an update does to one band of rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Unchanged,
    /// Some of its pixels change: it starts as the previous band.
    Partly,
    /// Every pixel is written: its old contents don't matter.
    Wholly,
}

/// Tightly packed BGRX (stride = width * 4), in bands of [`BAND_ROWS`] rows
/// (the last may be shorter). Cloning shares everything: the list of bands
/// too (from the pool, like the bands), so a clone allocates nothing.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Pixels {
    width: u32,
    height: u32,
    /// Bound: the picture's rows / BAND_ROWS bands, its size checked against MAX_DIMENSION where pictures are made.
    bands: Arc<Vec<Arc<Vec<u8>>>>,
}

impl std::fmt::Debug for Pixels {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Pixels({}x{})", self.width, self.height)
    }
}

impl Pixels {
    /// Copies a packed BGRX picture.
    pub fn from_packed(width: u32, height: u32, bgrx: &[u8]) -> Self {
        let stride = width as usize * 4;
        assert_eq!(bgrx.len(), stride * height as usize, "not a packed {width}x{height} picture");
        if stride == 0 {
            return Self { width, height, bands: Arc::default() };
        }
        Self { width, height, bands: Arc::new(bgrx.chunks(stride * BAND_ROWS).map(|b| Arc::new(b.to_vec())).collect()) }
    }

    /// A picture of `width`×`height` built from `prev` (same size) with band
    /// buffers from `pool`. `change(first_row, last_row)` says what happens to
    /// each band: unchanged bands are shared with `prev`; a band that changes
    /// partly starts as `prev`'s (zeros without one) and a band that changes
    /// wholly starts unspecified; then `fill(first_row, band)` writes it
    /// (`band` holds its rows packed). Without a `prev` of the same size,
    /// every band is filled. Stops at the first error.
    pub fn update_in<E>(
        prev: Option<&Pixels>,
        width: u32,
        height: u32,
        pool: &mut BufferPool,
        change: impl Fn(usize, usize) -> Change,
        mut fill: impl FnMut(usize, &mut [u8]) -> Result<(), E>,
    ) -> Result<Self, E> {
        let stride = width as usize * 4;
        let prev = prev.filter(|p| (p.width, p.height) == (width, height));
        if stride == 0 {
            return Ok(Self { width, height, bands: Arc::default() });
        }
        let mut list = pool.band_list();
        let bands = Arc::get_mut(&mut list).expect("the pool hands out unshared lists");
        bands.reserve((height as usize).div_ceil(BAND_ROWS));
        for b in 0..(height as usize).div_ceil(BAND_ROWS) {
            let (first, last) = (b * BAND_ROWS, ((b + 1) * BAND_ROWS).min(height as usize) - 1);
            let band = match (prev, change(first, last)) {
                (Some(prev), Change::Unchanged) => prev.bands[b].clone(),
                (prev, change) => pool.fill((last - first + 1) * stride, |band| {
                    match (prev, change) {
                        (_, Change::Wholly) => {}
                        (Some(prev), _) => band.copy_from_slice(&prev.bands[b]),
                        (None, _) => band.fill(0),
                    }
                    fill(first, band)
                })?,
            };
            bands.push(band);
        }
        pool.keep_list(&list);
        Ok(Self { width, height, bands: list })
    }

    /// [`Pixels::update_in`] for one-off pictures (tests, tools): no pool,
    /// rows filled one at a time, `changed` meaning partly.
    pub fn update(
        prev: Option<&Pixels>,
        width: u32,
        height: u32,
        changed: impl Fn(usize, usize) -> bool,
        mut fill: impl FnMut(usize, &mut [u8]),
    ) -> Self {
        let stride = (width as usize * 4).max(1);
        let change = |first, last| if changed(first, last) { Change::Partly } else { Change::Unchanged };
        let result: Result<Self, std::convert::Infallible> =
            Self::update_in(prev, width, height, &mut BufferPool::default(), change, |first, band| {
                for (i, row) in band.chunks_exact_mut(stride).enumerate() {
                    fill(first + i, row);
                }
                Ok(())
            });
        match result {
            Ok(p) => p,
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn stride(&self) -> usize {
        self.width as usize * 4
    }

    pub fn row(&self, y: usize) -> &[u8] {
        let stride = self.stride();
        &self.bands[y / BAND_ROWS][(y % BAND_ROWS) * stride..][..stride]
    }

    /// Row `y` for writing; its band is copied first if another picture shares it.
    pub fn row_mut(&mut self, y: usize) -> &mut [u8] {
        let stride = self.stride();
        &mut Arc::make_mut(&mut Arc::make_mut(&mut self.bands)[y / BAND_ROWS])[(y % BAND_ROWS) * stride..][..stride]
    }

    /// Row `y` is the very same memory as row `y` of `other` (so equal).
    pub fn shares_row(&self, other: &Pixels, y: usize) -> bool {
        (self.width, self.height) == (other.width, other.height) && Arc::ptr_eq(&self.bands[y / BAND_ROWS], &other.bands[y / BAND_ROWS])
    }

    /// Bytes of this picture's bands that none of `others` holds (the
    /// memory it alone keeps alive among them). A picture sharing another's
    /// band list costs one comparison.
    pub fn unshared_bytes(&self, others: &[&Pixels]) -> usize {
        if others.iter().any(|o| Arc::ptr_eq(&self.bands, &o.bands)) {
            return 0;
        }
        self.bands
            .iter()
            .enumerate()
            .filter(|(b, band)| !others.iter().any(|o| (o.width, o.height) == (self.width, self.height) && Arc::ptr_eq(band, &o.bands[*b])))
            .map(|(_, band)| band.len())
            .sum()
    }

    /// Band `b`'s rows, packed: rows `b * BAND_ROWS` on (fewer in the last).
    pub fn band(&self, b: usize) -> &[u8] {
        &self.bands[b]
    }

    /// The rows that may differ from `old` (all of them without one of the
    /// same size), as runs in order: those whose band isn't the very same
    /// memory as `old`'s. Cheap: one comparison a band, no pixels read.
    pub fn changed_since(&self, old: Option<&Pixels>) -> Vec<pw_proto::vp::RowRun> {
        let last_row = self.height.saturating_sub(1);
        let Some(old) = old.filter(|o| (o.width, o.height) == (self.width, self.height)) else {
            return vec![pw_proto::vp::RowRun { first: 0, last: last_row }];
        };
        let mut runs: Vec<pw_proto::vp::RowRun> = Vec::new();
        for b in 0..self.bands.len() {
            if Arc::ptr_eq(&self.bands[b], &old.bands[b]) {
                continue;
            }
            let (first, last) = ((b * BAND_ROWS) as u32, (((b + 1) * BAND_ROWS) as u32 - 1).min(last_row));
            match runs.last_mut() {
                Some(r) if r.last + 1 == first => r.last = last,
                _ => runs.push(pw_proto::vp::RowRun { first, last }),
            }
        }
        runs
    }

    /// Appends the picture, packed, to `out`.
    pub fn pack_into(&self, out: &mut Vec<u8>) {
        out.reserve(self.stride() * self.height as usize);
        for band in self.bands.iter() {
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
    #[test]
    fn changed_rows_are_the_bands_not_shared_with_the_old_picture() {
        use pw_proto::vp::RowRun;
        let rows = 3 * BAND_ROWS + 5;
        let old = Pixels::from_packed(2, rows as u32, &vec![0; 2 * 4 * rows]);
        assert_eq!(old.changed_since(None), vec![RowRun { first: 0, last: rows as u32 - 1 }]);
        assert_eq!(old.changed_since(Some(&old)), vec![]);
        let mut new = old.clone();
        new.row_mut(1)[0] = 1;
        new.row_mut(2 * BAND_ROWS + 1)[0] = 1;
        new.row_mut(3 * BAND_ROWS)[0] = 1;
        let b = BAND_ROWS as u32;
        assert_eq!(new.changed_since(Some(&old)), vec![RowRun { first: 0, last: b - 1 }, RowRun { first: 2 * b, last: rows as u32 - 1 }]);
        // Another size: all of it.
        let small = Pixels::from_packed(1, 1, &[0; 4]);
        assert_eq!(new.changed_since(Some(&small)), vec![RowRun { first: 0, last: rows as u32 - 1 }]);
    }

    use super::*;

    #[test]
    fn unchanged_bands_are_shared_and_writes_copy_them() {
        let (w, h) = (2u32, 40u32);
        let a = Pixels::update(None, w, h, |_, _| true, |y, row| row.fill(y as u8));
        assert_eq!(a.row(17), &[17; 8]);
        // Only rows 20..=21 change: the band holding them is new, the others shared.
        let b = Pixels::update(
            Some(&a),
            w,
            h,
            |first, last| first <= 21 && last >= 20,
            |y, row| {
                if (20..=21).contains(&y) {
                    row.fill(100 + y as u8)
                }
            },
        );
        assert!(b.shares_row(&a, 0) && b.shares_row(&a, 39));
        assert!(!b.shares_row(&a, 20));
        assert_eq!(b.row(20), &[120; 8]);
        assert_eq!(b.row(22), &[22; 8], "rows of a filled band start from the previous picture");
        let mut c = b.clone();
        c.row_mut(0)[0] = 9;
        assert!(!c.shares_row(&b, 0) && b.row(0)[0] == 0);
        assert_eq!(Pixels::from_packed(w, h, &a.to_packed()), a);
    }

    #[test]
    fn unshared_bytes_count_what_only_this_picture_keeps() {
        let (w, h) = (2u32, 40u32);
        let a = Pixels::update(None, w, h, |_, _| true, |y, row| row.fill(y as u8));
        // b changes the band holding rows 16..=31 (16 rows of 8 bytes).
        let b = Pixels::update(Some(&a), w, h, |first, _| first == 16, |y, row| row.fill(200 + y as u8));
        assert_eq!(b.unshared_bytes(&[&a]), 16 * 8);
        assert_eq!(a.unshared_bytes(&[&b]), 16 * 8, "a's old band");
        assert_eq!(a.unshared_bytes(&[&a.clone()]), 0);
        assert_eq!(a.unshared_bytes(&[]), 40 * 8);
        let other_size = Pixels::update(None, w, 8, |_, _| true, |_, _| {});
        assert_eq!(a.unshared_bytes(&[&other_size]), 40 * 8);
    }

    #[test]
    fn band_lists_are_reused_and_hold_no_bands_once_free() {
        let mut pool = BufferPool::default();
        let fill = |_: usize, band: &mut [u8]| -> Result<(), ()> {
            band.fill(1);
            Ok(())
        };
        let a = Pixels::update_in(None, 4, 40, &mut pool, |_, _| Change::Wholly, fill).unwrap();
        let list = Arc::as_ptr(&a.bands);
        drop(a);
        let made = pool.made();
        // The freed picture's list and bands come back: nothing new is made.
        let b = Pixels::update_in(None, 4, 40, &mut pool, |_, _| Change::Wholly, fill).unwrap();
        assert_eq!(Arc::as_ptr(&b.bands), list);
        assert_eq!(pool.made(), made, "the bands were released with the list");
    }
}
