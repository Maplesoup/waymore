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

pub use pixels::{BAND_ROWS, Change, Pixels};
pub use pool::BufferPool;
use pw_proto::vp::{Compression, RowRun, Zone};
pub use video::{Decoded, FakeVideo, NoVideo, VideoCodec, VideoDecoder, VideoEncoder, VideoError};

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
    /// Bound: at most one per row of the picture (MAX_DIMENSION); made per frame, owned by its message.
    /// Zones tiling the picture top to bottom.
    pub zones: Vec<Zone>,
    /// Bound: at most one run per two rows of the picture (MAX_DIMENSION); made per frame, owned by its message.
    /// Runs of rows that differ from their reference.
    pub rows: Vec<RowRun>,
    /// Rows in `rows`.
    pub changed_rows: usize,
}

impl DeltaPlan {
    /// The largest zone's shift (0 if nothing moved).
    pub fn scroll(&self) -> i32 {
        self.view().scroll()
    }

    pub fn view(&self) -> DeltaView<'_> {
        DeltaView { zones: &self.zones, rows: &self.rows, changed_rows: self.changed_rows }
    }
}

/// Working memory for planning deltas ([`plan_delta_in`]), kept from frame
/// to frame so planning allocates only the plan it returns.
#[derive(Clone, Debug, Default)]
pub struct DeltaScratch {
    /// Bound: one entry per row of the largest picture planned (MAX_DIMENSION).
    /// The rows that changed: (hash, row).
    changed: Vec<(u64, u32)>,
    /// Bound: twice the changed rows, rounded up to a power of two: within 2 × MAX_DIMENSION.
    /// Their distinct hashes, by open addressing (deterministic: keyed by
    /// the row hash itself), with how often each occurs in the previous picture.
    table: Vec<Seen>,
    /// Bound: at most one per row of the largest picture planned (MAX_DIMENSION).
    /// One shift per uniquely matched row, then sorted.
    votes: Vec<i32>,
    /// Bound: one per row of the largest picture planned (MAX_DIMENSION).
    /// Per row: moved (Some(true)), stayed (Some(false)), or undecided.
    choice: Vec<Option<bool>>,
    /// Bound: at most one per row of the largest picture planned (MAX_DIMENSION).
    zones: Vec<Zone>,
    /// Bound: at most one per row of the largest picture planned (MAX_DIMENSION).
    rows: Vec<RowRun>,
}

/// Plans a delta from the current and previous pictures' row hashes (same height).
pub fn plan_delta(cur: &[u64], prev: &[u64]) -> DeltaPlan {
    plan_delta_in(cur, prev, &mut DeltaScratch::default())
}

/// A delta plan in a [`DeltaScratch`]'s memory ([`plan_delta_view`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeltaView<'a> {
    pub zones: &'a [Zone],
    pub rows: &'a [RowRun],
    pub changed_rows: usize,
}

impl DeltaView<'_> {
    pub fn to_plan(&self) -> DeltaPlan {
        DeltaPlan { zones: self.zones.to_vec(), rows: self.rows.to_vec(), changed_rows: self.changed_rows }
    }

    /// The largest zone's shift (0 if nothing moved).
    pub fn scroll(&self) -> i32 {
        self.zones.iter().filter(|z| z.shift != 0).max_by_key(|z| z.last - z.first).map_or(0, |z| z.shift)
    }
}

/// [`plan_delta`] with reused working memory: the plan's two lists are the
/// only allocations.
pub fn plan_delta_in(cur: &[u64], prev: &[u64], scratch: &mut DeltaScratch) -> DeltaPlan {
    plan_delta_view(cur, prev, scratch).to_plan()
}

/// [`plan_delta`] into `scratch`, allocating nothing (once `scratch` has
/// grown to the picture's height).
pub fn plan_delta_view<'a>(cur: &[u64], prev: &[u64], scratch: &'a mut DeltaScratch) -> DeltaView<'a> {
    assert_eq!(cur.len(), prev.len(), "a delta needs pictures of one height");
    let height = cur.len();
    let scroll = detect_scroll(cur, prev, scratch);
    plan_zones(cur, prev, scroll, scratch);
    let DeltaScratch { zones, rows, .. } = scratch;
    rows.clear();
    let mut changed_rows = 0;
    for z in zones.iter() {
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
    DeltaView { zones, rows, changed_rows }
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

/// Splits the picture into a static part and a part that moved by `scroll`
/// (into `scratch.zones`): a row whose hash matches its shifted source
/// moves, one that matches the same row stays, and rows that match both or
/// neither (blank rows, new content, a moved scrollbar thumb) join the row
/// above (below, at the top).
fn plan_zones(cur: &[u64], prev: &[u64], scroll: i32, scratch: &mut DeltaScratch) {
    let h = cur.len();
    let shifted = |y: usize| zone_source(y, scroll, h).is_some_and(|src| cur[y] == prev[src]);
    let DeltaScratch { choice, zones, .. } = scratch;
    choice.clear();
    choice.extend((0..h).map(|y| match (shifted(y), cur[y] == prev[y]) {
        (true, false) => Some(true),
        (false, true) => Some(false),
        _ => None,
    }));
    let mut last = choice.iter().flatten().next().copied().unwrap_or(scroll != 0);
    for c in choice.iter_mut() {
        last = *c.get_or_insert(last);
    }
    zones.clear();
    for (y, &c) in choice.iter().enumerate() {
        let shift = if c == Some(true) { scroll } else { 0 };
        match zones.last_mut() {
            Some(z) if z.shift == shift => z.last = y as u32,
            _ => zones.push(Zone { first: y as u32, last: y as u32, shift }),
        }
    }
}

/// A distinct hash among the changed rows ([`DeltaScratch::table`]): how
/// many rows of the previous picture have it, and the last of them.
#[derive(Clone, Copy, Debug)]
struct Seen {
    hash: u64,
    count: u32,
    at: u32,
}

/// An unused [`Seen`] slot.
const FREE: Seen = Seen { hash: 0, count: u32::MAX, at: 0 };

/// The slot holding `hash`, or the free one where it would go.
fn slot_of(table: &[Seen], hash: u64) -> usize {
    let mask = table.len() - 1;
    let mut i = hash as usize & mask;
    while table[i].count != u32::MAX && table[i].hash != hash {
        i = (i + 1) & mask;
    }
    i
}

/// How many rows the content moved up between two pictures (negative: down).
/// Rows whose hash is unique in the previous picture vote for a shift; the
/// winner must match more rows than leaving the picture in place does,
/// counting every row both ways (blank rows match either way, and
/// line-spaced text has hundreds of them). Ties go to the smallest shift.
///
/// Only a changed row can vote for a shift (an unchanged one's unique hash
/// votes 0), and a winner needs 8 votes; so only changed rows' hashes are
/// looked up, in a table sized for them, with one pass over the previous
/// picture: a keystroke's few changed rows cost a pass, not a sort.
fn detect_scroll(cur: &[u64], prev: &[u64], scratch: &mut DeltaScratch) -> i32 {
    let DeltaScratch { changed, table, votes, .. } = scratch;
    changed.clear();
    changed.extend(cur.iter().zip(prev).enumerate().filter(|(_, (c, p))| c != p).map(|(y, (&c, _))| (c, y as u32)));
    if changed.len() < 8 {
        return 0;
    }
    table.clear();
    table.resize((changed.len() * 2).next_power_of_two(), FREE);
    for &(hash, _) in changed.iter() {
        let i = slot_of(table, hash);
        if table[i].count == u32::MAX {
            table[i] = Seen { hash, count: 0, at: 0 };
        }
    }
    for (y, &hash) in prev.iter().enumerate() {
        let i = slot_of(table, hash);
        if table[i].count != u32::MAX {
            table[i].count += 1;
            table[i].at = y as u32;
        }
    }
    votes.clear();
    for &(hash, y) in changed.iter() {
        let seen = table[slot_of(table, hash)];
        if seen.count == 1 {
            votes.push(seen.at as i32 - y as i32);
        }
    }
    votes.sort_unstable();
    let mut best: Option<(i32, usize)> = None;
    for run in votes.chunk_by(|a, b| a == b).filter(|run| run[0] != 0) {
        if best.is_none_or(|(_, n)| run.len() > n) {
            best = Some((run[0], run.len()));
        }
    }
    let Some((scroll, count)) = best else { return 0 };
    let h = cur.len();
    let unchanged = h - changed.len();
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

        /// The scroll found with reused sorted vectors is the one the
        /// original map-based vote found, and reusing scratch changes nothing.
        #[test]
        fn scroll_detection_matches_the_map_based_vote(
            height in 1usize..120,
            seed in prop::collection::vec(0u64..40, 120),
            spread in prop::bool::ANY,
            scroll in -60i32..60,
            edits in prop::collection::vec((0usize..120, 0u64..1000), 0..20),
        ) {
            let edits_were_few = edits.len() <= 3;
            // Repetitive rows (few unique) or mostly unique ones (scrolls found).
            let before: Vec<u64> = seed[..height].iter().enumerate().map(|(y, &v)| if spread { v * 1000 + y as u64 } else { v }).collect();
            let mut after: Vec<u64> = (0..height).map(|y| zone_source(y, scroll, height).map_or(5000 + y as u64, |s| before[s])).collect();
            for (y, v) in edits {
                if y < height {
                    after[y] = v;
                }
            }
            let mut scratch = DeltaScratch::default();
            plan_delta_in(&before, &after, &mut scratch);
            let found = detect_scroll(&after, &before, &mut scratch);
            prop_assert_eq!(found, detect_scroll_by_map(&after, &before));
            if spread && edits_were_few && height >= 40 && (10..=height as i32 / 3).contains(&scroll.abs()) {
                prop_assert_eq!(found, scroll, "a clear scroll of unique rows is found");
            }
            prop_assert_eq!(plan_delta_in(&after, &before, &mut scratch), plan_delta(&after, &before));
        }
    }

    /// The vote as first written, with maps: the reference for the above.
    fn detect_scroll_by_map(cur: &[u64], prev: &[u64]) -> i32 {
        use std::collections::BTreeMap;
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
        let Some((scroll, count)) =
            votes.into_iter().filter(|(dy, _)| *dy != 0).fold(None, |best: Option<(i32, usize)>, (dy, n)| match best {
                Some((_, bn)) if bn >= n => best,
                _ => Some((dy, n)),
            })
        else {
            return 0;
        };
        let h = cur.len();
        let unchanged = cur.iter().zip(prev).filter(|(a, b)| a == b).count();
        let shifted = (0..h).filter(|&y| prev[zone_source(y, scroll, h).unwrap_or(y)] == cur[y]).count();
        if count >= 8 && shifted > unchanged { scroll } else { 0 }
    }
}
