//! Payload memory reused instead of allocated. Encoded payloads (frame data,
//! datagrams, audio packets) are carved from a few chunks as shared
//! [`Bytes`]; a chunk is written again once every payload carved from it has
//! been dropped (`BytesMut::try_reclaim`). Until then other chunks are used,
//! and a new one is made only when every chunk still holds live payloads.
//!
//! A plain `BytesMut` used as an arena reclaims only when *every* payload
//! carved from it is gone. With frames in flight that is never, so each
//! payload got memory of its own, sized exactly, since a `BytesMut::new()`
//! remembers no larger capacity.
//!
//! Bounded (decision 31): the chunks kept hold at most `max_bytes`. Past that
//! (more payloads alive than the chunks hold) a payload gets memory of its
//! own, freed with it, and a free chunk too small for a payload is dropped to
//! make room for one that fits. A chunk is at least `chunk` bytes, and as big
//! as the payload that made it.

use bytes::{Bytes, BytesMut};

/// Default chunk size.
pub const CHUNK: usize = 64 << 10;
/// Default bound on the chunks kept, bytes.
pub const MAX_BYTES: usize = 1 << 20;

#[derive(Debug)]
pub struct Arena {
    /// Bound: chunks holding at most `max_bytes` in all; past it, a payload gets memory of its own, freed with it.
    /// Each chunk and the capacity it was made with.
    chunks: Vec<(BytesMut, usize)>,
    /// The chunk written last.
    current: usize,
    chunk: usize,
    max_bytes: usize,
    /// Capacity of the chunks kept.
    kept: usize,
    /// Allocations made: chunks and payloads given their own memory.
    made: usize,
}

impl Default for Arena {
    fn default() -> Self {
        Self::new(CHUNK, MAX_BYTES)
    }
}

impl Arena {
    /// Chunks of at least `chunk` bytes, keeping at most `max_bytes` of them.
    pub fn new(chunk: usize, max_bytes: usize) -> Self {
        Self { chunks: Vec::new(), current: 0, chunk: chunk.max(1), max_bytes, kept: 0, made: 0 }
    }

    /// A copy of `data`.
    pub fn carve(&mut self, data: &[u8]) -> Bytes {
        self.write(data.len(), |b| b.extend_from_slice(data))
    }

    /// The bytes `write` appends, which should be at most `len` (more still
    /// works, but may allocate).
    pub fn write(&mut self, len: usize, write: impl FnOnce(&mut BytesMut)) -> Bytes {
        match self.room(len) {
            Some(i) => {
                let chunk = &mut self.chunks[i].0;
                write(chunk);
                chunk.split().freeze()
            }
            None => {
                self.made += 1;
                let mut own = BytesMut::with_capacity(len);
                write(&mut own);
                own.freeze()
            }
        }
    }

    /// `len` zero bytes to fill in any order, then freeze (a frame rebuilt
    /// from symbols as they arrive).
    pub fn take_zeroed(&mut self, len: usize) -> BytesMut {
        match self.room(len) {
            Some(i) => {
                let chunk = &mut self.chunks[i].0;
                chunk.resize(len, 0);
                chunk.split()
            }
            None => {
                self.made += 1;
                BytesMut::zeroed(len)
            }
        }
    }

    /// Allocations made so far (chunks, and payloads given their own memory).
    pub fn made(&self) -> usize {
        self.made
    }

    /// Bytes of chunks kept.
    pub fn kept(&self) -> usize {
        self.kept
    }

    /// A chunk with room for `len` more bytes, if one is free or can be made.
    fn room(&mut self, len: usize) -> Option<usize> {
        if let Some((c, _)) = self.chunks.get(self.current)
            && c.capacity() - c.len() >= len
        {
            return Some(self.current);
        }
        let n = self.chunks.len();
        for i in (1..=n).map(|k| (self.current + k) % n) {
            if self.chunks[i].0.try_reclaim(len) {
                self.current = i;
                return Some(i);
            }
        }
        let size = len.max(self.chunk);
        if size > self.max_bytes {
            return None;
        }
        if self.kept + size > self.max_bytes {
            // Free chunks too small for this make way for one that fits.
            self.chunks.retain_mut(|(c, cap)| {
                let free = *cap < size && c.try_reclaim(*cap);
                if free {
                    self.kept -= *cap;
                }
                !free
            });
        }
        if self.kept + size > self.max_bytes {
            return None;
        }
        self.made += 1;
        self.kept += size;
        self.chunks.push((BytesMut::with_capacity(size), size));
        self.current = self.chunks.len() - 1;
        Some(self.current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chunk_is_reused_once_its_payloads_are_dropped() {
        let mut arena = Arena::new(100, 1000);
        let a = arena.carve(&[1; 60]);
        let b = arena.carve(&[2; 60]);
        assert_eq!(arena.made(), 2, "the second didn't fit in the first chunk");
        drop(a);
        let c = arena.carve(&[3; 60]);
        assert_eq!(arena.made(), 2, "the first chunk came back");
        assert_eq!((&b[..], &c[..]), (&[2; 60][..], &[3; 60][..]));
    }

    #[test]
    fn payloads_in_flight_share_chunks() {
        // Many small payloads alive at once: one chunk per 64 KB, not one allocation each.
        let mut arena = Arena::default();
        let held: Vec<Bytes> = (0..1000).map(|i| arena.carve(&[i as u8; 600])).collect();
        assert!(arena.made() <= 10, "{} allocations", arena.made());
        assert!(held.iter().enumerate().all(|(i, b)| b[..] == [i as u8; 600]));
        // In steady state (a window of payloads alive, the oldest dropped),
        // nothing new is made once a chunk more than the window spans is.
        let mut window: std::collections::VecDeque<Bytes> = held.into_iter().collect();
        let mut slide = |arena: &mut Arena| {
            for i in 0..10_000 {
                window.pop_front();
                window.push_back(arena.carve(&[i as u8; 600]));
            }
        };
        slide(&mut arena);
        let made = arena.made();
        slide(&mut arena);
        assert_eq!(arena.made(), made);
    }

    #[test]
    fn the_chunks_kept_are_bounded() {
        let mut arena = Arena::new(100, 300);
        let held: Vec<Bytes> = (0..10).map(|_| arena.carve(&[0; 100])).collect();
        assert_eq!(arena.kept(), 300);
        assert_eq!(arena.made(), 10, "past the bound, payloads get their own memory");
        drop(held);
        // A big payload: free small chunks make way for one that fits, kept for next time.
        let big = arena.carve(&[9; 250]);
        assert_eq!((arena.kept(), big.len()), (250, 250));
        drop(big);
        let made = arena.made();
        let _again = arena.carve(&[8; 250]);
        assert_eq!(arena.made(), made);
        // One bigger than the whole bound gets its own memory, and costs the kept chunk nothing.
        let _huge = arena.carve(&[7; 400]);
        assert_eq!(arena.kept(), 250);
    }

    #[test]
    fn taken_memory_is_zeroed_and_comes_back() {
        let mut arena = Arena::new(100, 100);
        let a = arena.carve(&[5; 80]);
        drop(a);
        let mut b = arena.take_zeroed(80);
        assert_eq!(b[..], [0; 80], "zeroed, though the chunk held 5s");
        b[3] = 1;
        let b = b.freeze();
        assert_eq!((b[3], arena.made()), (1, 1));
    }

    #[test]
    fn a_write_longer_than_promised_still_works() {
        let mut arena = Arena::new(16, 64);
        let b = arena.write(4, |b| b.extend_from_slice(&[7; 40]));
        assert_eq!(b[..], [7; 40]);
    }
}
