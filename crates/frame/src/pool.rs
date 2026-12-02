//! Byte buffers reused instead of allocated. A buffer is handed out shared
//! (`Arc`); once every other holder has let it go, the pool hands it out
//! again. Large buffers come straight from the kernel (glibc maps anything
//! over 128 KB), so a fresh one costs a system call and a page fault per 4 KB
//! touched; a 4K window's frame is 131 bands of 240 KB.
//!
//! Bounded: the pool keeps at most as many spare buffers as are in use (and a
//! few more), and drops the rest, so it never holds much more than the
//! pictures alive at once.

use std::sync::Arc;

/// Spare buffers always worth keeping, whatever is in use.
const MIN_SPARE: usize = 8;
/// Band lists ([`crate::Pixels`]) the pool keeps for reuse; pictures past
/// this many alive at once get lists of their own.
const MAX_LISTS: usize = 32;

/// A picture's bands, in order.
pub(crate) type BandList = Arc<Vec<Arc<Vec<u8>>>>;

#[derive(Debug, Default)]
pub struct BufferPool {
    /// Bound: buffers in use plus spares, spares at most max(in use, MIN_SPARE, the floor `keep_spares` sets); the rest are dropped when it sweeps.
    /// Every buffer the pool owns, shared or not.
    all: Vec<Arc<Vec<u8>>>,
    /// Bound: indices into `all`.
    /// Indices into `all` believed unshared and big enough for recent requests.
    free: Vec<usize>,
    /// Buffers made (for tests and statistics).
    made: usize,
    /// Bound: MAX_LISTS band lists; pictures past it get lists of their own.
    /// Band lists handed out; one only the pool holds is free.
    lists: Vec<BandList>,
    /// Spares to keep whatever is in use ([`Self::keep_spares`]).
    floor: usize,
}

impl BufferPool {
    /// A buffer of exactly `len` bytes, filled by `fill`, returned shared. On
    /// entry its contents are unspecified (whatever it last held, or zeros):
    /// `fill` must write every byte it needs. If `fill` fails, the buffer
    /// stays in the pool.
    pub fn fill<E>(&mut self, len: usize, fill: impl FnOnce(&mut [u8]) -> Result<(), E>) -> Result<Arc<Vec<u8>>, E> {
        let i = self.take(len);
        let buf = Arc::get_mut(&mut self.all[i]).expect("taken buffers are unshared");
        buf.resize(len, 0);
        fill(buf)?;
        Ok(self.all[i].clone())
    }

    /// An empty, unshared band list. Free lists let go of their bands first,
    /// so the bands of pictures no longer alive can be reused.
    pub(crate) fn band_list(&mut self) -> BandList {
        let mut found = None;
        for (i, list) in self.lists.iter_mut().enumerate() {
            if let Some(bands) = Arc::get_mut(list) {
                bands.clear();
                found.get_or_insert(i);
            }
        }
        match found {
            Some(i) => self.lists.swap_remove(i),
            None => Arc::new(Vec::new()),
        }
    }

    /// Keeps `list` to reuse once its picture is gone (if there's room).
    pub(crate) fn keep_list(&mut self, list: &BandList) {
        if self.lists.len() < MAX_LISTS {
            self.lists.push(list.clone());
        }
    }

    /// Keeps at least `n` spare buffers from now on, for a working set that
    /// comes and goes (a lossless refresh's band pictures, alive only while
    /// it runs): kept, the next one reuses them. Lowering it drops spares
    /// beyond the new bound at once.
    pub fn keep_spares(&mut self, n: usize) {
        let lower = n < self.floor;
        self.floor = n;
        if lower {
            self.sweep(0);
        }
    }

    /// Buffers made since the pool was created.
    pub fn made(&self) -> usize {
        self.made
    }

    /// Buffers the pool holds, shared or not.
    pub fn len(&self) -> usize {
        self.all.len()
    }

    pub fn is_empty(&self) -> bool {
        self.all.is_empty()
    }

    fn take(&mut self, len: usize) -> usize {
        for sweep in [false, true] {
            if sweep {
                self.sweep(len);
            }
            while let Some(i) = self.free.pop() {
                if i < self.all.len() && Arc::strong_count(&self.all[i]) == 1 && self.all[i].capacity() >= len {
                    return i;
                }
            }
        }
        self.made += 1;
        self.all.push(Arc::new(Vec::with_capacity(len)));
        self.all.len() - 1
    }

    /// Finds the unshared buffers, drops spares beyond the bound, and lists
    /// those big enough for `len`.
    fn sweep(&mut self, len: usize) {
        let in_use = self.all.iter().filter(|b| Arc::strong_count(b) > 1).count();
        let mut spares = in_use.max(MIN_SPARE).max(self.floor);
        // Keep the largest spares: they fit any smaller request.
        self.all.sort_by_key(|b| std::cmp::Reverse(b.capacity()));
        self.all.retain(|b| {
            if Arc::strong_count(b) > 1 {
                return true;
            }
            let keep = spares > 0;
            spares = spares.saturating_sub(1);
            keep
        });
        self.free.clear();
        self.free.extend((0..self.all.len()).rev().filter(|&i| Arc::strong_count(&self.all[i]) == 1 && self.all[i].capacity() >= len));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffers_come_back_once_released() {
        let mut pool = BufferPool::default();
        let a = pool
            .fill::<()>(100, |b| {
                b.fill(1);
                Ok(())
            })
            .unwrap();
        let b = pool
            .fill::<()>(100, |b| {
                b.fill(2);
                Ok(())
            })
            .unwrap();
        assert_eq!(pool.made(), 2);
        drop(a);
        let c = pool
            .fill::<()>(80, |b| {
                b.fill(3);
                Ok(())
            })
            .unwrap();
        assert_eq!(pool.made(), 2, "the released buffer was reused");
        assert_eq!((c.len(), b[0], c[0]), (80, 2, 3));
    }

    #[test]
    fn the_pool_stays_bounded() {
        let mut pool = BufferPool::default();
        let held: Vec<_> = (0..100).map(|_| pool.fill::<()>(10, |_| Ok(())).unwrap()).collect();
        drop(held);
        // One request sweeps: 100 spares with nothing in use shrink to the minimum.
        let _one = pool.fill::<()>(10, |_| Ok(())).unwrap();
        assert!(pool.len() <= MIN_SPARE + 1, "{} buffers kept", pool.len());
    }

    #[test]
    fn a_floor_keeps_spares_for_a_working_set_that_comes_and_goes() {
        let mut pool = BufferPool::default();
        pool.keep_spares(20);
        for round in 0..3 {
            let held: Vec<_> = (0..20).map(|_| pool.fill::<()>(10, |_| Ok(())).unwrap()).collect();
            drop(held);
            assert_eq!(pool.made(), 20, "round {round} reused the last one's buffers");
        }
        pool.keep_spares(0);
        assert!(pool.len() <= MIN_SPARE, "lowering the floor drops the spares: {} kept", pool.len());
    }

    #[test]
    fn a_failed_fill_keeps_the_buffer() {
        let mut pool = BufferPool::default();
        assert!(pool.fill(10, |_| Err("no")).is_err());
        pool.fill::<()>(10, |_| Ok(())).unwrap();
        assert_eq!(pool.made(), 1);
    }
}
