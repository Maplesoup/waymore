//! Window pictures and the lossless frame update both ends compute.
//!
//! The host hashes each row, finds a vertical scroll by matching hashes
//! between two pictures, splits the picture into zones (rows that moved,
//! rows that stayed), and sends only rows that differ from their reference,
//! XORed with it (VP `Delta`). The viewer rebuilds the picture from the same
//! description. Compression is a port ([`Compressor`], [`Decompressor`]):
//! zstd is an adapter. Lossy pictures (H.264, while a path is too slow for
//! lossless frames) go through the video ports in [`video`], with scrolling
//! regions laid out as a ring.
//!
//! Pure: no I/O, clocks or randomness, and deterministic (no hash-ordered
//! collections), so the same pictures always give the same bytes.

mod pixels;
mod pool;
pub mod tiles;
pub mod video;

use std::collections::BTreeMap;

pub use pixels::{BAND_ROWS, Change, Pixels};
pub use pool::BufferPool;
use pw_proto::vp::{Compression, RowRun, Zone};
pub use video::{FakeVideo, NoVideo, VideoCodec, VideoDecoder, VideoEncoder, VideoError};

/// Why a frame update couldn't be applied.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FrameError {
    #[error("zones don't tile the picture")]
    BadZones,
    #[error("row runs out of order or outside the picture")]
    BadRows,
    #[error("payload is {got} bytes, expected {expected}")]
    WrongSize { got: usize, expected: usize },
    #[error("a delta needs a previous picture of the same size")]
    NoReference,
    #[error("{0:?} isn't supported here")]
    Unsupported(Compression),
    #[error("decompression failed: {0}")]
    Decompress(String),
}

/// Compresses frame payloads (outbound port on the frame path).
pub trait Compressor {
    /// What the output is, for the frame header.
    fn compression(&self) -> Compression;
    /// Replaces `out`'s contents with `data` compressed, reusing its capacity.
    fn compress_into(&mut self, data: &[u8], out: &mut Vec<u8>);
}

/// Decompresses frame payloads (outbound port).
pub trait Decompressor {
    /// Fills `out` exactly with `data` decompressed; any other size is an error.
    fn decompress_into(&mut self, compression: Compression, data: &[u8], out: &mut [u8]) -> Result<(), FrameError>;
}

/// No compression: VP's `COMPRESSION_NONE`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Uncompressed;

impl Compressor for Uncompressed {
    fn compression(&self) -> Compression {
        Compression::None
    }

    fn compress_into(&mut self, data: &[u8], out: &mut Vec<u8>) {
        out.clear();
        out.extend_from_slice(data);
    }
}

impl Decompressor for Uncompressed {
    fn decompress_into(&mut self, compression: Compression, data: &[u8], out: &mut [u8]) -> Result<(), FrameError> {
        match compression {
            Compression::None if data.len() == out.len() => {
                out.copy_from_slice(data);
                Ok(())
            }
            Compression::None => Err(FrameError::WrongSize { got: data.len(), expected: out.len() }),
            other => Err(FrameError::Unsupported(other)),
        }
    }
}

/// A fast fingerprint of one row (XXH3, SIMD). Rows with equal hashes are
/// treated as equal; a 64-bit collision is vanishingly unlikely, and Stage 1
/// exit decides between 128 bits and verifying.
pub fn row_hash(row: &[u8]) -> u64 {
    xxhash_rust::xxh3::xxh3_64(row)
}

/// Fills `out` with `frame`'s row hashes, reusing `prev`'s hash for every row
/// the two pictures share.
pub fn row_hashes(frame: &Pixels, prev: Option<(&Pixels, &[u64])>, out: &mut Vec<u64>) {
    let height = frame.height() as usize;
    let prev = prev.filter(|(p, h)| (p.width(), p.height()) == (frame.width(), frame.height()) && h.len() == height);
    out.clear();
    out.extend((0..height).map(|y| match prev {
        Some((p, hashes)) if frame.shares_row(p, y) => hashes[y],
        _ => row_hash(frame.row(y)),
    }));
}

/// Row `y`'s reference row for a zone shifted by `shift`; None where the
/// shift uncovers it.
pub fn zone_source(y: usize, shift: i32, height: usize) -> Option<usize> {
    let src = y as i64 + i64::from(shift);
    (0..height as i64).contains(&src).then_some(src as usize)
}

/// How a picture differs from the previous one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeltaPlan {
    /// Zones tiling the picture top to bottom.
    pub zones: Vec<Zone>,
    /// Runs of rows that differ from their reference.
    pub rows: Vec<RowRun>,
    /// Rows in `rows`.
    pub changed_rows: usize,
}

impl DeltaPlan {
    /// The largest zone's shift (0 if nothing moved).
    pub fn scroll(&self) -> i32 {
        self.zones.iter().filter(|z| z.shift != 0).max_by_key(|z| z.last - z.first).map_or(0, |z| z.shift)
    }
}

/// Plans a delta from the current and previous pictures' row hashes (same height).
pub fn plan_delta(cur: &[u64], prev: &[u64]) -> DeltaPlan {
    assert_eq!(cur.len(), prev.len(), "a delta needs pictures of one height");
    let height = cur.len();
    let zones = plan_zones(cur, prev, detect_scroll(cur, prev));
    let mut rows: Vec<RowRun> = Vec::new();
    let mut changed_rows = 0;
    for z in &zones {
        for (y, &hash) in cur.iter().enumerate().take(z.last as usize + 1).skip(z.first as usize) {
            if zone_source(y, z.shift, height).is_none_or(|r| hash != prev[r]) {
                changed_rows += 1;
                match rows.last_mut() {
                    Some(run) if run.last + 1 == y as u32 => run.last = y as u32,
                    _ => rows.push(RowRun { first: y as u32, last: y as u32 }),
                }
            }
        }
    }
    DeltaPlan { zones, rows, changed_rows }
}

/// Appends the plan's changed rows to `out`, each XORed with its reference
/// (zeros where uncovered), packed in order.
pub fn write_delta(frame: &Pixels, prev: &Pixels, plan: &DeltaPlan, out: &mut Vec<u8>) {
    let height = frame.height() as usize;
    out.reserve(plan.changed_rows * frame.stride());
    let mut zones = plan.zones.iter().peekable();
    for run in &plan.rows {
        for y in run.first as usize..=run.last as usize {
            while zones.peek().is_some_and(|z| (z.last as usize) < y) {
                zones.next();
            }
            let shift = zones.peek().map_or(0, |z| z.shift);
            let cur = frame.row(y);
            match zone_source(y, shift, height) {
                Some(r) => out.extend(cur.iter().zip(prev.row(r)).map(|(a, b)| a ^ b)),
                None => out.extend_from_slice(cur),
            }
        }
    }
}

/// Checks a delta's layout against a `width`×`height` picture: zones tile it,
/// row runs are in order inside it, and `xor` holds exactly their rows.
fn check_delta(width: u32, height: u32, zones: &[Zone], rows: &[RowRun], xor: &[u8]) -> Result<(), FrameError> {
    let stride = width as usize * 4;
    let mut next_row = 0u32;
    for z in zones {
        if z.first != next_row || z.last < z.first {
            return Err(FrameError::BadZones);
        }
        next_row = z.last + 1;
    }
    if next_row != height {
        return Err(FrameError::BadZones);
    }
    let mut after = 0u32;
    let mut changed = 0usize;
    for r in rows {
        if r.first < after || r.last < r.first || r.last >= height {
            return Err(FrameError::BadRows);
        }
        after = r.last + 1;
        changed += (r.last - r.first + 1) as usize;
    }
    if xor.len() != changed * stride {
        return Err(FrameError::WrongSize { got: xor.len(), expected: changed * stride });
    }
    Ok(())
}

/// XORs the delta's changed rows into `picture`.
fn xor_rows(picture: &mut [u8], stride: usize, rows: &[RowRun], xor: &[u8]) {
    let ys = rows.iter().flat_map(|r| r.first as usize..=r.last as usize);
    for (y, d) in ys.zip(xor.chunks_exact(stride.max(1))) {
        for (c, d) in picture[y * stride..][..stride].iter_mut().zip(d) {
            *c ^= d;
        }
    }
}

/// Applies a delta in place to the packed picture `current` (`width`×`height`),
/// using `scratch` when rows move (the two swap; both are reused). Checks the
/// layout first: a bad one changes nothing.
pub fn apply_delta(
    current: &mut Vec<u8>,
    scratch: &mut Vec<u8>,
    width: u32,
    height: u32,
    zones: &[Zone],
    rows: &[RowRun],
    xor: &[u8],
) -> Result<(), FrameError> {
    let stride = width as usize * 4;
    if current.len() != stride * height as usize {
        return Err(FrameError::NoReference);
    }
    check_delta(width, height, zones, rows, xor)?;
    if zones.iter().any(|z| z.shift != 0) {
        scratch.resize(current.len(), 0);
        move_zones(current, scratch, stride, height as usize, zones);
        std::mem::swap(current, scratch);
    }
    xor_rows(current, stride, rows, xor);
    Ok(())
}

/// Builds the next picture in `next` from `prev` and a delta, in one pass
/// (for when `prev` is still being shown and can't change in place).
#[allow(clippy::too_many_arguments)]
pub fn apply_delta_into(
    prev: &[u8],
    next: &mut [u8],
    width: u32,
    height: u32,
    zones: &[Zone],
    rows: &[RowRun],
    xor: &[u8],
) -> Result<(), FrameError> {
    let stride = width as usize * 4;
    if prev.len() != stride * height as usize || next.len() != prev.len() {
        return Err(FrameError::NoReference);
    }
    check_delta(width, height, zones, rows, xor)?;
    move_zones(prev, next, stride, height as usize, zones);
    xor_rows(next, stride, rows, xor);
    Ok(())
}

/// Each row of `to` takes its zone's source row of `from` (zeros where uncovered).
fn move_zones(from: &[u8], to: &mut [u8], stride: usize, height: usize, zones: &[Zone]) {
    for z in zones {
        for y in z.first as usize..=z.last as usize {
            let dst = &mut to[y * stride..][..stride];
            match zone_source(y, z.shift, height) {
                Some(src) => dst.copy_from_slice(&from[src * stride..][..stride]),
                None => dst.fill(0),
            }
        }
    }
}

/// Splits the picture into a static part and a part that moved by `scroll`:
/// a row whose hash matches its shifted source moves, one that matches the
/// same row stays, and rows that match both or neither (blank rows, new
/// content, a moved scrollbar thumb) join the row above (below, at the top).
fn plan_zones(cur: &[u64], prev: &[u64], scroll: i32) -> Vec<Zone> {
    let h = cur.len();
    let shifted = |y: usize| zone_source(y, scroll, h).is_some_and(|src| cur[y] == prev[src]);
    let mut choice: Vec<Option<bool>> = (0..h)
        .map(|y| match (shifted(y), cur[y] == prev[y]) {
            (true, false) => Some(true),
            (false, true) => Some(false),
            _ => None,
        })
        .collect();
    let mut last = choice.iter().flatten().next().copied().unwrap_or(scroll != 0);
    for c in &mut choice {
        last = *c.get_or_insert(last);
    }
    let mut zones: Vec<Zone> = Vec::new();
    for (y, c) in choice.into_iter().enumerate() {
        let shift = if c == Some(true) { scroll } else { 0 };
        match zones.last_mut() {
            Some(z) if z.shift == shift => z.last = y as u32,
            _ => zones.push(Zone { first: y as u32, last: y as u32, shift }),
        }
    }
    zones
}

/// How many rows the content moved up between two pictures (negative: down).
/// Rows whose hash is unique in the previous picture vote for a shift; the
/// winner must match more rows than leaving the picture in place does,
/// counting every row both ways (blank rows match either way, and
/// line-spaced text has hundreds of them). Ties go to the smallest shift.
fn detect_scroll(cur: &[u64], prev: &[u64]) -> i32 {
    let mut seen: BTreeMap<u64, Option<usize>> = BTreeMap::new();
    for (y, &h) in prev.iter().enumerate() {
        seen.entry(h).and_modify(|e| *e = None).or_insert(Some(y));
    }
    let mut votes: BTreeMap<i32, usize> = BTreeMap::new();
    for (y, h) in cur.iter().enumerate() {
        if let Some(Some(py)) = seen.get(h) {
            *votes.entry(*py as i32 - y as i32).or_default() += 1;
        }
    }
    let Some((scroll, count)) = votes.into_iter().filter(|(dy, _)| *dy != 0).fold(None, |best: Option<(i32, usize)>, (dy, n)| match best {
        Some((_, bn)) if bn >= n => best,
        _ => Some((dy, n)),
    }) else {
        return 0;
    };
    let h = cur.len();
    let unchanged = cur.iter().zip(prev).filter(|(a, b)| a == b).count();
    let shifted = (0..h).filter(|&y| prev[zone_source(y, scroll, h).unwrap_or(y)] == cur[y]).count();
    if count >= 8 && shifted > unchanged { scroll } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn hashes(p: &Pixels) -> Vec<u64> {
        let mut out = Vec::new();
        row_hashes(p, None, &mut out);
        out
    }

    fn round_trip(prev: &Pixels, cur: &Pixels) -> DeltaPlan {
        let plan = plan_delta(&hashes(cur), &hashes(prev));
        let mut xor = Vec::new();
        write_delta(cur, prev, &plan, &mut xor);
        let (mut shown, mut scratch) = (prev.to_packed(), Vec::new());
        apply_delta(&mut shown, &mut scratch, cur.width(), cur.height(), &plan.zones, &plan.rows, &xor).unwrap();
        assert_eq!(shown, cur.to_packed());
        let mut next = vec![7; shown.len()];
        apply_delta_into(&prev.to_packed(), &mut next, cur.width(), cur.height(), &plan.zones, &plan.rows, &xor).unwrap();
        assert_eq!(next, shown, "both ways of applying a delta agree");
        plan
    }

    /// A picture whose row `y` holds content `rows[y]` (all bytes that value).
    fn picture(rows: &[u16]) -> Pixels {
        Pixels::update(
            None,
            3,
            rows.len() as u32,
            |_, _| true,
            |y, row| {
                for (i, b) in row.iter_mut().enumerate() {
                    *b = (rows[y] >> (8 * (i % 2))) as u8;
                }
            },
        )
    }

    #[test]
    fn a_scroll_under_a_toolbar_costs_only_its_new_rows() {
        let before: Vec<u16> = (1..=60).collect();
        let mut after = vec![before[0], before[1]];
        after.extend(&before[12..]);
        after.extend(1000..1010);
        let plan = round_trip(&picture(&before), &picture(&after));
        assert_eq!(plan.zones, [Zone { first: 0, last: 1, shift: 0 }, Zone { first: 2, last: 59, shift: 10 }]);
        assert_eq!(plan.rows, [RowRun { first: 50, last: 59 }]);
        assert_eq!(plan.scroll(), 10);
    }

    #[test]
    fn bad_layouts_change_nothing() {
        let mut shown = vec![1u8; 2 * 4 * 3];
        let before = shown.clone();
        let zones = [Zone { first: 0, last: 1, shift: 0 }];
        assert_eq!(apply_delta(&mut shown, &mut Vec::new(), 2, 3, &zones, &[], &[]), Err(FrameError::BadZones));
        let zones = [Zone { first: 0, last: 2, shift: 0 }];
        let rows = [RowRun { first: 1, last: 1 }, RowRun { first: 0, last: 0 }];
        assert_eq!(apply_delta(&mut shown, &mut Vec::new(), 2, 3, &zones, &rows, &[0; 16]), Err(FrameError::BadRows));
        assert!(matches!(apply_delta(&mut shown, &mut Vec::new(), 2, 3, &zones, &rows[..1], &[0; 3]), Err(FrameError::WrongSize { .. })));
        assert_eq!(shown, before);
    }

    #[test]
    fn plans_are_deterministic() {
        // Many equal votes: the same pictures must always give the same plan.
        let before: Vec<u16> = (0..40).map(|i| i % 20).collect();
        let after: Vec<u16> = (0..40).map(|i| (i + 3) % 20).collect();
        let (a, b) = (picture(&before), picture(&after));
        let first = plan_delta(&hashes(&b), &hashes(&a));
        for _ in 0..10 {
            assert_eq!(plan_delta(&hashes(&b), &hashes(&a)), first);
        }
    }

    proptest! {
        #[test]
        fn any_edit_and_scroll_round_trips(
            height in 1usize..80,
            seed in prop::collection::vec(0u16..50, 80),
            scroll in -40i32..40,
            edits in prop::collection::vec((0usize..80, 0u16..500), 0..10),
        ) {
            let before: Vec<u16> = seed[..height].to_vec();
            let mut after: Vec<u16> = (0..height).map(|y| zone_source(y, scroll, height).map_or(999, |s| before[s])).collect();
            for (y, v) in edits {
                if y < height {
                    after[y] = v;
                }
            }
            round_trip(&picture(&before), &picture(&after));
        }
    }
}
