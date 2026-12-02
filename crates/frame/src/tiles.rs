//! A content-addressed tile cache (VP draft 8): content a viewer has shown
//! before (scrolling back, a tab switched back to, a blinking caret's two
//! states, a window coming back after a reattach) comes back as references
//! to tiles it kept, not pixels.
//!
//! Tiles are [`TILE`]-pixel squares on the picture's grid (full ones only),
//! named by their content's hash, which host and viewer compute alike. The
//! host assigns the viewer's slots, so its [`TileIndex`] knows exactly what
//! the viewer's [`TileStore`] holds; a viewer offers what it holds when it
//! (re)attaches.

use std::collections::BTreeMap;

/// A tile's side, in pixels.
pub const TILE: usize = 64;
/// A tile's bytes (BGRX).
pub const TILE_BYTES: usize = TILE * TILE * 4;
/// The most slots a host uses.
pub const MAX_SLOTS: u32 = 8192;

/// A tile's content hash: XXH3 over its rows, in order. `row(y)` is the
/// picture's row `y`, packed.
pub fn tile_hash<'a>(row: impl Fn(usize) -> &'a [u8], tx: usize, ty: usize) -> u64 {
    let mut h = xxhash_rust::xxh3::Xxh3::new();
    for y in ty * TILE..(ty + 1) * TILE {
        h.update(&row(y)[tx * TILE * 4..(tx + 1) * TILE * 4]);
    }
    h.digest()
}

/// Whether a tile is one colour (not worth a slot: it compresses to nothing).
pub fn tile_uniform<'a>(row: impl Fn(usize) -> &'a [u8], tx: usize, ty: usize) -> bool {
    let first = &row(ty * TILE)[tx * TILE * 4..tx * TILE * 4 + 4];
    (ty * TILE..(ty + 1) * TILE).all(|y| row(y)[tx * TILE * 4..(tx + 1) * TILE * 4].as_chunks::<4>().0.iter().all(|p| p[..] == *first))
}

/// The host's model of one viewer's cache: which tile is in which slot,
/// least recently used first out.
#[derive(Clone, Debug, Default)]
pub struct TileIndex {
    /// Bound: the viewer's slot count, at most MAX_SLOTS, made up front; a new tile takes the least recently used slot.
    /// Per slot: the tile's hash and when it was last used.
    slots: Vec<Option<(u64, u64)>>,
    /// Bound: one entry per occupied slot: within `slots`.
    by_hash: BTreeMap<u64, u32>,
    tick: u64,
}

impl TileIndex {
    pub fn new(slots: u32) -> Self {
        Self { slots: vec![None; slots.min(MAX_SLOTS) as usize], by_hash: BTreeMap::new(), tick: 0 }
    }

    pub fn capacity(&self) -> u32 {
        self.slots.len() as u32
    }

    pub fn is_empty(&self) -> bool {
        self.by_hash.is_empty()
    }

    /// The slot holding this content, without marking it used.
    pub fn find(&self, hash: u64) -> Option<u32> {
        self.by_hash.get(&hash).copied()
    }

    /// Marks a slot used (a frame refers to it).
    pub fn touch(&mut self, slot: u32) {
        self.tick += 1;
        if let Some(Some((_, used))) = self.slots.get_mut(slot as usize) {
            *used = self.tick;
        }
    }

    /// A slot for new content: a free one, else the least recently used.
    /// None if the cache has no slots, or already holds it.
    pub fn insert(&mut self, hash: u64) -> Option<u32> {
        if self.slots.is_empty() || self.by_hash.contains_key(&hash) {
            return None;
        }
        let slot = match self.slots.iter().position(Option::is_none) {
            Some(free) => free,
            None => self.slots.iter().enumerate().min_by_key(|(_, s)| s.map_or(0, |(_, used)| used)).map(|(i, _)| i)?,
        };
        if let Some((old, _)) = self.slots[slot] {
            self.by_hash.remove(&old);
        }
        self.tick += 1;
        self.slots[slot] = Some((hash, self.tick));
        self.by_hash.insert(hash, slot as u32);
        Some(slot as u32)
    }

    /// What a (re)attaching viewer says it holds.
    pub fn offer(&mut self, slot: u32, hash: u64) {
        let Some(entry) = self.slots.get_mut(slot as usize) else { return };
        if let Some((old, _)) = entry.take() {
            self.by_hash.remove(&old);
        }
        if let Some(other) = self.by_hash.insert(hash, slot) {
            self.slots[other as usize] = None;
        }
        self.slots[slot as usize] = Some((hash, 0));
    }
}

/// A viewer's cache: tiles by slot, with their hashes (to offer on reattach).
#[derive(Clone, Debug, Default)]
pub struct TileStore {
    /// Bound: the slot count, at most MAX_SLOTS, made up front; the host says which slot each tile replaces.
    slots: Vec<Option<(u64, Box<[u8]>)>>,
}

impl TileStore {
    pub fn new(slots: u32) -> Self {
        Self { slots: vec![None; slots.min(MAX_SLOTS) as usize] }
    }

    pub fn capacity(&self) -> u32 {
        self.slots.len() as u32
    }

    /// Keeps tile (`tx`, `ty`) of a packed picture (`stride` bytes a row) in
    /// `slot`; false if the slot or tile is out of range.
    pub fn keep(&mut self, slot: u32, picture: &[u8], stride: usize, tx: usize, ty: usize) -> bool {
        let rows = |y: usize| picture.get(y * stride..(y + 1) * stride).unwrap_or(&[]);
        let fits = (tx + 1) * TILE * 4 <= stride && ((ty + 1) * TILE) * stride <= picture.len();
        let Some(entry) = self.slots.get_mut(slot as usize).filter(|_| fits) else { return false };
        let mut buf = match entry.take() {
            Some((_, buf)) => buf,
            None => vec![0; TILE_BYTES].into_boxed_slice(),
        };
        for (i, y) in (ty * TILE..(ty + 1) * TILE).enumerate() {
            buf[i * TILE * 4..(i + 1) * TILE * 4].copy_from_slice(&rows(y)[tx * TILE * 4..(tx + 1) * TILE * 4]);
        }
        // Hashed as the only tile of a picture one tile wide: the same rows.
        let hash = tile_hash(|y| &buf[y * TILE * 4..(y + 1) * TILE * 4], 0, 0);
        *entry = Some((hash, buf));
        true
    }

    /// Writes the tile in `slot` at (`tx`, `ty`); false if there's none.
    pub fn paste(&self, slot: u32, picture: &mut [u8], stride: usize, tx: usize, ty: usize) -> bool {
        let Some(Some((_, buf))) = self.slots.get(slot as usize) else { return false };
        if (tx + 1) * TILE * 4 > stride || (ty + 1) * TILE * stride > picture.len() {
            return false;
        }
        for (i, y) in (ty * TILE..(ty + 1) * TILE).enumerate() {
            picture[y * stride + tx * TILE * 4..y * stride + (tx + 1) * TILE * 4].copy_from_slice(&buf[i * TILE * 4..(i + 1) * TILE * 4]);
        }
        true
    }

    /// What it holds: (slot, hash), to offer on reattach.
    pub fn held(&self) -> Vec<(u32, u64)> {
        self.slots.iter().enumerate().filter_map(|(i, s)| s.as_ref().map(|(h, _)| (i as u32, *h))).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(width: usize, height: usize, seed: u8) -> Vec<u8> {
        (0..width * height * 4).map(|i| (i as u8).wrapping_mul(seed).wrapping_add(i as u8 / 7)).collect()
    }

    #[test]
    fn host_and_viewer_name_tiles_alike_and_least_used_goes_first() {
        let (w, h) = (2 * TILE, TILE);
        let pic = picture(w, h, 3);
        let stride = w * 4;
        let row = |y: usize| &pic[y * stride..(y + 1) * stride];
        let mut store = TileStore::new(2);
        assert!(store.keep(1, &pic, stride, 1, 0));
        assert_eq!(store.held(), [(1, tile_hash(row, 1, 0))], "the viewer's hash is the host's");
        let mut out = vec![0; pic.len()];
        assert!(store.paste(1, &mut out, stride, 0, 0));
        assert_eq!(&out[..TILE * 4], &pic[TILE * 4..2 * TILE * 4]);
        let mut index = TileIndex::new(2);
        let (a, b, c) = (11, 22, 33);
        assert_eq!((index.insert(a), index.insert(b), index.insert(a)), (Some(0), Some(1), None));
        index.touch(0);
        assert_eq!(index.insert(c), Some(1), "b was used least recently");
        assert_eq!((index.find(a), index.find(b), index.find(c)), (Some(0), None, Some(1)));
        index.offer(0, b);
        assert_eq!((index.find(a), index.find(b)), (None, Some(0)));
        assert!(!tile_uniform(row, 0, 0));
        let flat = vec![7u8; stride * h];
        assert!(tile_uniform(|y| &flat[y * stride..(y + 1) * stride], 1, 0));
    }
}
