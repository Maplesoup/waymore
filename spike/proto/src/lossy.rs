//! Lossy mode, for paths too slow for the lossless codec: when a window
//! leaves and rejoins lossless, how a scrolling window is laid out for a
//! hardware video encoder, and how big each lossy frame may be. Pure: frames,
//! sizes, rates and times come in as values.
//!
//! A window starts lossless. Once frames are arriving late (each of the last
//! few acknowledged more than [`MAX_LOSSLESS_DRAIN`] after a round trip), a
//! frame whose lossless encoding would take more than that to cross the path
//! behind what's already queued (at the delivery rate measured from frame
//! trains, [`crate::rate`]) goes out as H.264 instead, and so does
//! every frame after it until the window has been still for [`REFRESH_DELAY`].
//! Then the last frame is sent again losslessly, in bands of rows sized to
//! cross the path in [`REFRESH_DRAIN`] each ([`RefreshPlan`]), and once the
//! last band is out the window is lossless again. A new frame during the
//! refresh waits for one band, not the whole refresh, and goes lossy (the
//! refresh starts over once the window is still again). A path with no
//! measured limit never goes lossy.
//!
//! Hardware encoders search a short way for motion (this machine's VCN about
//! 32 rows), so a 300-row scroll costs a P-frame nearly the size of a keyframe.
//! [`Ring`] lays the scrolling region out as a ring buffer instead: a content
//! row keeps its place in the picture while it stays on screen, so a scroll
//! only replaces the rows it brought in, at zero motion.

use std::{
    collections::VecDeque,
    ops::Range,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::{Pixels, Zone, detect_scroll, plan_zones, row_hash, zone_source};

/// A frame that would take longer than this to cross the path goes lossy.
/// Lossy costs ~30 ms more per 4K frame on the spike's machine (encode 19 ms
/// against 5, software decode 20 ms against 4) and caps the viewer at ~50
/// frames a second, so it only pays when lossless takes much longer: at 33 ms
/// a 50 Mbit/s path went lossy and took 436 ms a scroll against 342-350.
pub const MAX_LOSSLESS_DRAIN: Duration = Duration::from_millis(100);
/// How long a lossy window must be still before its lossless refresh.
pub const REFRESH_DELAY: Duration = Duration::from_millis(250);
/// A lossy frame should cross the path in about this.
pub const LOSSY_DRAIN: Duration = Duration::from_millis(16);
/// Each band of a lossless refresh should cross the path in about this: a
/// frame that comes during the refresh waits for at most one band (sent
/// whole, a 4K refresh held a scroll back up to ~150 ms at 20 Mbit/s).
pub const REFRESH_DRAIN: Duration = Duration::from_millis(16);
/// A keyframe may take longer.
pub const KEY_DRAIN: Duration = Duration::from_millis(50);
/// The most the QP is raised over the configured QP.
pub const MAX_QP_OFFSET: i32 = 20;
/// Raising the QP this much halves a frame of text (measured on 4K browser
/// frames with the VCN encoder: keyframes and new rows alike).
const QP_PER_HALVING: f64 = 10.0;
/// Starting guesses at the configured QP (22), bytes per pixel: a keyframe of
/// a 4K browser page, and rows brought in by a scroll. Learned per window after.
const KEY_BYTES_PER_PIXEL: f64 = 0.04;
const ROW_BYTES_PER_PIXEL: f64 = 0.04;
/// Starting guess at the lossless codec's bytes per coded pixel (300 new rows
/// of a 3804-wide browser page took 126 KB). Learned per window after.
const LOSSLESS_BYTES_PER_PIXEL: f64 = 0.1;

/// Where a window's rows sit in its lossy picture: rows `first..first+len`
/// form a ring rotated by `offset`; all others are in place. Any ring decodes
/// correctly (the viewer rotates rows back); one that follows the scroll
/// keeps the encoder's prediction at zero motion.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Ring {
    pub first: u32,
    pub len: u32,
    pub offset: u32,
}

impl Ring {
    /// The picture row that holds display row `y`.
    pub fn picture_row(&self, y: usize) -> usize {
        let (first, len) = (self.first as usize, self.len as usize);
        if (first..first + len).contains(&y) { first + (y - first + self.offset as usize) % len } else { y }
    }

    /// Follows a zone whose content moved up by `zone.shift` rows: row `y`
    /// now shows what row `y + shift` showed, so it takes that row's place in
    /// the picture. A keyframe predicts from nothing, so it can take the zone
    /// as a new ring for free; between keyframes a new region would move every
    /// row of the picture, so the ring keeps its region (rows of the zone
    /// outside it are simply new to the encoder), and turns only if the zone
    /// overlaps it.
    pub fn follow(&mut self, zone: &Zone, height: u32, key: bool) {
        let len = zone.last - zone.first + 1;
        if key || self.len == 0 || self.first + self.len > height {
            // Without a ring every row was in place, so rows that stay on
            // screen keep their place if the new ring starts turned by the shift.
            let offset = if key { 0 } else { zone.shift.rem_euclid(len as i32) as u32 };
            *self = Ring { first: zone.first, len, offset };
            return;
        }
        let overlaps = self.first <= zone.last && zone.first < self.first + self.len;
        if overlaps {
            self.offset = (self.offset as i64 + zone.shift as i64).rem_euclid(self.len as i64) as u32;
        }
    }

    /// Lays `frame` out as the encoder's picture (packed BGRX) in `out`.
    pub fn pack(&self, frame: &Pixels, out: &mut Vec<u8>) {
        let stride = frame.width() as usize * 4;
        out.resize(stride * frame.height() as usize, 0);
        for y in 0..frame.height() as usize {
            let p = self.picture_row(y);
            out[p * stride..][..stride].copy_from_slice(frame.row(y));
        }
    }

    /// Rotates a decoded picture back into display order in `out`.
    pub fn unpack(&self, picture: &[u8], stride: usize, out: &mut Vec<u8>) {
        out.resize(picture.len(), 0);
        for (y, row) in out.chunks_exact_mut(stride).enumerate() {
            row.copy_from_slice(&picture[self.picture_row(y) * stride..][..stride]);
        }
    }
}

/// How a frame moved from the previous one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Moved {
    /// The span from the first to the last row that scrolled, if any did.
    /// Blank rows and rows whose scrollbar thumb moved can fall in static
    /// zones inside a scrolled page; the span takes them along.
    pub span: Option<Zone>,
    /// The largest zone that scrolled (what the lossless codec reports).
    pub largest: Option<Zone>,
    /// Rows that aren't the row they came from (shifted within `span`): what
    /// a scroll brought in plus whatever else changed. Every row without a
    /// previous frame.
    pub changed_rows: usize,
}

impl Moved {
    pub fn scroll(&self) -> i32 {
        self.largest.map_or(0, |z| z.shift)
    }
}

/// Tracks a window's motion frame to frame (row hashes and scroll zones, as
/// the lossless codec finds them) while lossless deltas aren't being made.
#[derive(Default)]
pub struct Motion {
    prev: Option<Pixels>,
    hashes: Vec<u64>,
    scratch: Vec<u64>,
}

impl Motion {
    /// How `frame` moved from the frame before it. Rows it shares with that
    /// frame aren't hashed again.
    pub fn track(&mut self, frame: &Pixels) -> Moved {
        let height = frame.height() as usize;
        let prev = self.prev.as_ref().filter(|p| (p.width(), p.height()) == (frame.width(), frame.height()) && self.hashes.len() == height);
        self.scratch.clear();
        self.scratch.extend((0..height).map(|y| match prev {
            Some(p) if frame.shares_row(p, y) => self.hashes[y],
            _ => row_hash(frame.row(y)),
        }));
        let moved = match prev {
            Some(_) => {
                let (cur, old) = (&self.scratch, &self.hashes);
                let zones = plan_zones(cur, old, detect_scroll(cur, old));
                let span = moving_span(&zones);
                let shift_at = |y: usize| span.filter(|z| (z.first as usize..=z.last as usize).contains(&y)).map_or(0, |z| z.shift);
                let changed_rows = (0..height).filter(|&y| zone_source(y, shift_at(y), height).is_none_or(|r| cur[y] != old[r])).count();
                Moved { span, largest: largest_moving(&zones), changed_rows }
            }
            None => Moved { span: None, largest: None, changed_rows: height },
        };
        std::mem::swap(&mut self.hashes, &mut self.scratch);
        self.prev = Some(frame.clone());
        moved
    }

    /// `frame` was encoded elsewhere, with these row hashes.
    pub fn remember(&mut self, frame: &Pixels, hashes: &[u64]) {
        self.prev = Some(frame.clone());
        self.hashes.clear();
        self.hashes.extend_from_slice(hashes);
    }

    pub fn reset(&mut self) {
        self.prev = None;
    }

    /// Row hashes of the last frame tracked or remembered.
    pub fn hashes(&self) -> &[u64] {
        &self.hashes
    }
}

/// The largest zone that moved.
pub(crate) fn largest_moving(zones: &[Zone]) -> Option<Zone> {
    zones.iter().filter(|z| z.shift != 0).max_by_key(|z| z.last - z.first).copied()
}

/// From the first zone that moved to the last (all move by the same shift).
fn moving_span(zones: &[Zone]) -> Option<Zone> {
    let mut moving = zones.iter().filter(|z| z.shift != 0);
    let first = *moving.next()?;
    Some(moving.fold(first, |span, z| Zone { last: z.last, ..span }))
}

/// Sizes lossy frames to the path: picks each frame's QP offset (over the
/// configured QP) from a prediction of its size at that QP, so it crosses
/// the path in about [`LOSSY_DRAIN`] ([`KEY_DRAIN`] for keyframes). The
/// prediction is bytes per pixel of the rows that changed, learned from the
/// frames before. Hardware rate control can't do this: it changes rate only
/// at keyframes, and averages over many frames.
///
/// The offset rises at once but falls by at most one per frame: a frame
/// finer than the picture it predicts from re-codes every block (one going
/// from offset 20 to 0 with no rows changed came out at 231 KB).
#[derive(Debug, Clone)]
pub struct RateControl {
    key_bpp: f64,
    row_bpp: f64,
    /// The last frame's offset.
    last: i32,
}

impl Default for RateControl {
    fn default() -> Self {
        Self { key_bpp: KEY_BYTES_PER_PIXEL, row_bpp: ROW_BYTES_PER_PIXEL, last: 0 }
    }
}

impl RateControl {
    /// The QP offset for a frame changing `pixels` pixels (all of them for a
    /// keyframe), on a path delivering `rate` bytes per second. None: no
    /// measured limit, so the configured QP.
    pub fn offset(&self, key: bool, pixels: u64, rate: Option<u64>) -> i32 {
        let floor = if key { 0 } else { self.last - 1 };
        let Some(rate) = rate else { return floor.max(0) };
        let (bpp, drain) = if key { (self.key_bpp, KEY_DRAIN) } else { (self.row_bpp, LOSSY_DRAIN) };
        let predicted = bpp * pixels as f64;
        let target = rate as f64 * drain.as_secs_f64();
        let wanted = if predicted <= target { 0 } else { (QP_PER_HALVING * (predicted / target).log2()).ceil() as i32 };
        wanted.max(floor).clamp(0, MAX_QP_OFFSET)
    }

    /// A frame of `bytes` came out at `offset`. Frames changing few pixels
    /// say more about the codec's overhead than about the content.
    pub fn update(&mut self, key: bool, pixels: u64, offset: i32, bytes: usize) {
        self.last = offset;
        if pixels < 16 * 1024 {
            return;
        }
        let at_base = bytes as f64 * 2f64.powf(offset as f64 / QP_PER_HALVING) / pixels as f64;
        let bpp = if key { &mut self.key_bpp } else { &mut self.row_bpp };
        *bpp = 0.5 * *bpp + 0.5 * at_base;
    }
}

/// How the lossless frame the viewer holds becomes the refresh's target:
/// where each target row's content is in that frame once its scroll zone has
/// moved, and which rows have content it doesn't hold at all (the only rows
/// that cost bytes).
///
/// A refresh goes out as bands of rows, each a delta against the previous
/// band's frame ([`RefreshPlan::compose`]). The first band's frame also moves
/// every zone by its scroll, so the bands after it see no motion and can go in
/// any order; the viewer shows each band's rows and keeps the lossy picture
/// for the rest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshPlan {
    /// Per row: the lossless frame's row its content comes from, None where a
    /// scroll uncovered it.
    pub sources: Vec<Option<usize>>,
    /// Per row: its content isn't its source's, so a band must code it.
    pub coded: Vec<bool>,
}

impl RefreshPlan {
    /// From the row hashes of the target and of the lossless frame (same height).
    pub fn new(target: &[u64], lossless: &[u64]) -> Self {
        let height = target.len();
        assert_eq!(height, lossless.len(), "a refresh plan needs frames of one size");
        let zones = plan_zones(target, lossless, detect_scroll(target, lossless));
        let mut sources = Vec::with_capacity(height);
        for z in &zones {
            sources.extend((z.first as usize..=z.last as usize).map(|y| zone_source(y, z.shift, height)));
        }
        let coded = sources.iter().enumerate().map(|(y, s)| s.is_none_or(|s| target[y] != lossless[s])).collect();
        Self { sources, coded }
    }

    /// The frame a band sends: the target's rows in `band`, and elsewhere the
    /// lossless frame's rows where the plan moves them (uncovered rows blank,
    /// so the delta codes them as nothing). Unmoved bands of rows are shared
    /// with `lossless`.
    pub fn compose(&self, lossless: &Pixels, target: &Pixels, band: Range<usize>) -> Pixels {
        let moved = |y: usize| band.contains(&y) || self.sources[y] != Some(y);
        Pixels::update(Some(lossless), target.width(), target.height(), |first, last| (first..=last).any(moved), |y, row| {
            if band.contains(&y) {
                row.copy_from_slice(target.row(y));
            } else {
                match self.sources[y] {
                    Some(s) => row.copy_from_slice(lossless.row(s)),
                    None => row.fill(0),
                }
            }
        })
    }
}

/// Sizes the bands of a lossless refresh to cross the path in about
/// [`REFRESH_DRAIN`], from a prediction of bytes per coded pixel learned from
/// the bands before.
#[derive(Debug, Clone)]
pub struct RefreshBands {
    bpp: f64,
}

impl Default for RefreshBands {
    fn default() -> Self {
        Self { bpp: LOSSLESS_BYTES_PER_PIXEL }
    }
}

impl RefreshBands {
    /// Where the band starting at row `start` ends (exclusive): before the
    /// first coded row that would take it past the budget, but with at least
    /// one coded row (rows with nothing to code ride along free). Without a
    /// measured rate, every row left.
    pub fn end(&self, start: usize, coded: &[bool], width: u32, rate: Option<u64>) -> usize {
        let Some(rate) = rate else { return coded.len() };
        let budget = rate as f64 * REFRESH_DRAIN.as_secs_f64();
        let row_bytes = self.bpp * width as f64;
        let mut bytes = 0.0;
        for (y, _) in coded.iter().enumerate().skip(start).filter(|(_, c)| **c) {
            if bytes > 0.0 && bytes + row_bytes > budget {
                return y;
            }
            bytes += row_bytes;
        }
        coded.len()
    }

    /// A band coding `coded_rows` rows `width` wide came out at `bytes`.
    pub fn update(&mut self, coded_rows: usize, width: u32, bytes: usize) {
        let pixels = coded_rows as u64 * u64::from(width);
        if pixels < 16 * 1024 {
            return;
        }
        self.bpp = 0.5 * self.bpp + 0.5 * bytes as f64 / pixels as f64;
    }
}

/// What the host knows about the path as it encodes a frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PathNow {
    /// Measured delivery rate, bytes per second (None: no measured limit).
    pub rate: Option<u64>,
    /// Bytes waiting at the bottleneck.
    pub queued: u64,
    /// Frames are arriving late ([`Lateness`]).
    pub late: bool,
}

/// How late recent frames were: acknowledged how long after the path's
/// minimum RTT (the bottleneck's queue and transmission, and the viewer's
/// decode). The codec choice trusts the rate estimate only while every one of
/// the last few frames was late: a train the receiver read slowly can make a
/// fast path look slow (a 4K browser on a path with no limit was estimated at
/// 5 MB/s once, then 18, then 59), and one resent frame is late on its own.
#[derive(Debug, Clone, Default)]
pub struct Lateness {
    recent: VecDeque<Duration>,
}

const LATE_FRAMES: usize = 3;

impl Lateness {
    pub fn on_ack(&mut self, late: Duration) {
        if self.recent.len() == LATE_FRAMES {
            self.recent.pop_front();
        }
        self.recent.push_back(late);
    }

    pub fn late(&self) -> bool {
        self.recent.len() == LATE_FRAMES && self.recent.iter().all(|&d| d > MAX_LOSSLESS_DRAIN)
    }
}

/// Whether a window is lossless or lossy, when its refresh's next band is
/// due, and how far the refresh has got.
#[derive(Debug, Clone, Default)]
pub struct CodecPolicy {
    refresh_at: Option<Instant>,
    /// Rows above this have been refreshed.
    refreshed: usize,
}

impl CodecPolicy {
    pub fn lossy(&self) -> bool {
        self.refresh_at.is_some()
    }

    /// Whether a lossless frame of `bytes` should go out: unless frames are
    /// arriving late and the path's measured rate can't carry it, behind
    /// what's queued, within [`MAX_LOSSLESS_DRAIN`]. Frames that each fit can
    /// still outrun the path together; the queue says when they do.
    pub fn lossless_fits(bytes: usize, path: &PathNow) -> bool {
        !path.late || path.rate.is_none_or(|r| (bytes as u64 + path.queued) as f64 <= r as f64 * MAX_LOSSLESS_DRAIN.as_secs_f64())
    }

    pub fn sent_lossless(&mut self) {
        self.refresh_at = None;
        self.refreshed = 0;
    }

    /// A lossy frame went out: the refresh (re)starts from the top once the
    /// window has been still for [`REFRESH_DELAY`].
    pub fn sent_lossy(&mut self, now: Instant) {
        self.refresh_at = Some(now + REFRESH_DELAY);
        self.refreshed = 0;
    }

    /// A refresh band ending at row `end` of `height` went out: the next band
    /// is due at once (the caller paces it), or the window is lossless again.
    pub fn sent_band(&mut self, end: usize, height: usize, now: Instant) {
        if end >= height {
            self.sent_lossless();
        } else {
            self.refreshed = end;
            self.refresh_at = Some(now);
        }
    }

    /// When the next band of the window's lossless refresh is due, while it's lossy.
    pub fn refresh_at(&self) -> Option<Instant> {
        self.refresh_at
    }

    /// The row the next refresh band starts at.
    pub fn refreshed(&self) -> usize {
        self.refreshed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(rows: &[u8]) -> Pixels {
        let packed: Vec<u8> = rows.iter().flat_map(|&v| [v; 8]).collect();
        Pixels::from_packed(2, rows.len() as u32, &packed)
    }

    #[test]
    fn a_ring_that_follows_a_scroll_keeps_rows_in_place() {
        let mut ring = Ring::default();
        // Rows 2..10 scroll up by 3 under a 2-row toolbar.
        let zone = Zone { first: 2, last: 9, shift: 3 };
        ring.follow(&zone, 10, false);
        assert_eq!(ring, Ring { first: 2, len: 8, offset: 3 });
        // Display row 2 now shows what row 5 showed, which sat at picture row 5.
        assert_eq!(ring.picture_row(2), 5);
        assert_eq!(ring.picture_row(9), 4);
        assert_eq!(ring.picture_row(1), 1);
        ring.follow(&Zone { first: 3, last: 9, shift: -5 }, 10, false);
        assert_eq!(ring, Ring { first: 2, len: 8, offset: 6 });
        // Between keyframes the region stays; a zone beside it doesn't turn it.
        ring.follow(&Zone { first: 0, last: 1, shift: 1 }, 10, false);
        assert_eq!(ring, Ring { first: 2, len: 8, offset: 6 });
        // A keyframe takes the zone as it is.
        ring.follow(&Zone { first: 0, last: 3, shift: 1 }, 10, true);
        assert_eq!(ring, Ring { first: 0, len: 4, offset: 0 });
    }

    #[test]
    fn pack_and_unpack_round_trip() {
        let f = frame(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
        let ring = Ring { first: 2, len: 7, offset: 4 };
        let (mut picture, mut back) = (Vec::new(), Vec::new());
        ring.pack(&f, &mut picture);
        assert_ne!(picture, f.to_packed());
        ring.unpack(&picture, 8, &mut back);
        assert_eq!(back, f.to_packed());
    }

    #[test]
    fn scrolled_rows_land_where_they_were() {
        // Rows 1..=20 show a page and scroll by 3 under a toolbar (99).
        let page: Vec<u8> = (10..60).collect();
        let view = |top: usize| -> Vec<u8> { std::iter::once(99).chain(page[top..top + 20].iter().copied()).collect() };
        let (a, b) = (frame(&view(0)), frame(&view(3)));
        let mut motion = Motion::default();
        assert_eq!(motion.track(&a).changed_rows, 21);
        let moved = motion.track(&b);
        assert_eq!(moved.span, Some(Zone { first: 1, last: 20, shift: 3 }));
        assert_eq!(moved.changed_rows, 3);
        let mut ring = Ring::default();
        let (mut pa, mut pb) = (Vec::new(), Vec::new());
        ring.pack(&a, &mut pa);
        ring.follow(&moved.span.unwrap(), 21, false);
        ring.pack(&b, &mut pb);
        let differing = pa.chunks(8).zip(pb.chunks(8)).filter(|(x, y)| x != y).count();
        assert_eq!(differing, 3, "only the rows the scroll brought in change in the picture");
    }

    #[test]
    fn the_span_takes_static_rows_inside_a_scrolled_page_along() {
        let zones = [
            Zone { first: 0, last: 9, shift: 0 },
            Zone { first: 10, last: 50, shift: 7 },
            Zone { first: 51, last: 60, shift: 0 },
            Zone { first: 61, last: 90, shift: 7 },
            Zone { first: 91, last: 99, shift: 0 },
        ];
        assert_eq!(moving_span(&zones), Some(Zone { first: 10, last: 90, shift: 7 }));
        assert_eq!(largest_moving(&zones), Some(Zone { first: 10, last: 50, shift: 7 }));
        assert_eq!(moving_span(&zones[..1]), None);
    }

    #[test]
    fn rate_control_raises_qp_for_slow_paths_and_learns() {
        let mut rc = RateControl::default();
        let pixels_300_rows = 300 * 3804;
        // No measured limit, or a fast path: the configured QP.
        assert_eq!(rc.offset(false, pixels_300_rows, None), 0);
        assert_eq!(rc.offset(false, pixels_300_rows, Some(100_000_000)), 0);
        // 20 Mbit/s: 300 new rows (~46 KB predicted) against 40 KB.
        let at_20m = rc.offset(false, pixels_300_rows, Some(2_500_000));
        assert!((1..=3).contains(&at_20m), "{at_20m}");
        // It came out twice as big as predicted: the next one aims higher.
        rc.update(false, pixels_300_rows, at_20m, 2 * 46_000);
        assert!(rc.offset(false, pixels_300_rows, Some(2_500_000)) >= at_20m + 6);
        // A 4K keyframe at 5 Mbit/s needs more than the cap.
        assert_eq!(rc.offset(true, 3804 * 2085, Some(625_000)), MAX_QP_OFFSET);
    }

    #[test]
    fn rate_control_comes_down_one_step_a_frame() {
        let mut rc = RateControl::default();
        rc.update(true, 3804 * 2085, 14, 130_000);
        // Nothing changed, plenty of room: still only one step finer.
        assert_eq!(rc.offset(false, 0, Some(2_500_000)), 13);
        rc.update(false, 0, 13, 2_000);
        assert_eq!(rc.offset(false, 0, None), 12);
        // A keyframe predicts from nothing, so it may be as fine as it likes.
        assert_eq!(rc.offset(true, 1000, Some(2_500_000)), 0);
    }

    #[test]
    fn frames_are_late_only_when_several_in_a_row_are() {
        let mut lateness = Lateness::default();
        let ms = Duration::from_millis;
        lateness.on_ack(ms(180));
        lateness.on_ack(ms(190));
        assert!(!lateness.late(), "two frames aren't enough");
        lateness.on_ack(ms(140));
        assert!(lateness.late());
        lateness.on_ack(ms(5));
        assert!(!lateness.late(), "one frame on time clears it");
    }

    #[test]
    fn the_policy_goes_lossy_on_big_frames_and_back_after_a_still_spell() {
        let slow = |queued| PathNow { rate: Some(2_500_000), queued, late: true };
        assert!(CodecPolicy::lossless_fits(10_000_000, &PathNow { rate: None, queued: 0, late: true }));
        assert!(CodecPolicy::lossless_fits(240_000, &slow(0)));
        assert!(!CodecPolicy::lossless_fits(300_000, &slow(0)));
        // Fits alone, not behind what's queued.
        assert!(!CodecPolicy::lossless_fits(200_000, &slow(100_000)));
        // Frames aren't late: the estimate isn't trusted.
        assert!(CodecPolicy::lossless_fits(300_000, &PathNow { late: false, ..slow(0) }));
        let mut policy = CodecPolicy::default();
        let now = Instant::now();
        policy.sent_lossy(now);
        assert!(policy.lossy());
        assert_eq!(policy.refresh_at(), Some(now + REFRESH_DELAY));
        policy.sent_lossless();
        assert!(!policy.lossy());
    }

    #[test]
    fn a_refresh_goes_band_by_band_and_a_lossy_frame_restarts_it() {
        let mut policy = CodecPolicy::default();
        let now = Instant::now();
        policy.sent_lossy(now);
        policy.sent_band(36, 40, now);
        assert_eq!((policy.refreshed(), policy.refresh_at()), (36, Some(now)));
        policy.sent_lossy(now);
        assert_eq!((policy.refreshed(), policy.refresh_at()), (0, Some(now + REFRESH_DELAY)));
        policy.sent_band(36, 40, now);
        policy.sent_band(40, 40, now);
        assert!(!policy.lossy());
        assert_eq!(policy.refreshed(), 0);
    }

    /// A 40-row page under a toolbar row, scrolled up 5 rows (5 new rows at
    /// the bottom), with one row changed.
    fn scrolled_page() -> (Vec<u8>, Vec<u8>) {
        let before: Vec<u8> = (1..=40).collect();
        let mut after = vec![before[0]];
        after.extend(&before[6..]);
        after.extend(100..105);
        after[10] = 200;
        (before, after)
    }

    #[test]
    fn a_refresh_plan_codes_only_rows_the_lossless_frame_lacks() {
        let (before, after) = scrolled_page();
        let hashes = |rows: &[u8]| -> Vec<u64> {
            let f = frame(rows);
            (0..rows.len()).map(|y| row_hash(f.row(y))).collect()
        };
        let plan = RefreshPlan::new(&hashes(&after), &hashes(&before));
        assert_eq!(plan.sources[0], Some(0));
        assert_eq!(plan.sources[1], Some(6));
        assert_eq!(plan.sources[34], Some(39));
        assert_eq!(plan.sources[35], None);
        let coded: Vec<usize> = (0..40).filter(|&y| plan.coded[y]).collect();
        assert_eq!(coded, [10, 35, 36, 37, 38, 39]);
        // 0.2 bytes a coded row at 2 pixels wide: two rows fit a band at 30 B/s.
        let bands = RefreshBands::default();
        assert_eq!(bands.end(0, &plan.coded, 2, Some(30)), 36);
        assert_eq!(bands.end(36, &plan.coded, 2, Some(30)), 38);
        assert_eq!(bands.end(38, &plan.coded, 2, Some(30)), 40);
        assert_eq!(bands.end(0, &plan.coded, 2, None), 40);
    }

    #[test]
    fn a_refresh_in_bands_rebuilds_the_target_losslessly() {
        let (before, after) = scrolled_page();
        let (lossless, target) = (frame(&before), frame(&after));
        let (mut encoder, mut decoder) = (crate::Encoder::new(1).unwrap(), crate::Decoder::default());
        let header = |seq, codec, len: usize| crate::FrameHeader {
            window: 1,
            seq,
            width: 2,
            height: 40,
            codec,
            encode_us: 0,
            input_seq: 0,
            payload_len: len as u32,
        };
        let (codec, key) = encoder.encode(&lossless, None).unwrap();
        decoder.decode(&header(0, codec, key.len()), &key).unwrap();
        let target_hashes: Vec<u64> = (0..40).map(|y| row_hash(target.row(y))).collect();
        // What the viewer shows: a lossy picture (here all wrong) until bands replace it.
        let mut shown = vec![7u8; 40 * 8];
        let (mut prev, mut start, mut seq) = (lossless, 0, 1);
        while start < 40 {
            let plan = RefreshPlan::new(&target_hashes, encoder.row_hashes());
            let end = RefreshBands::default().end(start, &plan.coded, 2, Some(30));
            let band = plan.compose(&prev, &target, start..end);
            let payload = encoder.encode_delta(&band, &prev).unwrap();
            let codec = crate::Codec::ZstdRefresh { first: start as u32, last: end as u32 - 1 };
            let decoded = decoder.decode(&header(seq, codec, payload.len()), &payload).unwrap();
            assert_eq!(decoded, band.to_packed(), "the viewer's lossless frame follows the host's");
            shown[start * 8..end * 8].copy_from_slice(&decoded[start * 8..end * 8]);
            (prev, start, seq) = (band, end, seq + 1);
        }
        assert_eq!(seq, 4, "three bands");
        assert_eq!(shown, target.to_packed());
    }
}
