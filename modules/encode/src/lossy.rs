//! Lossy mode's policy (spike findings 64 and 65), as values: when a window
//! goes lossy and comes back, how big each lossy frame may be, and how the
//! lossless refresh is cut into bands.

use std::ops::Range;

use pw_frame::{BufferPool, Change, DeltaScratch, Pixels, plan_delta_view, zone_source};

/// A frame that would take longer than this to cross the path goes lossy.
/// Lossy costs more per frame (encode, decode) and caps the viewer's frame
/// rate, so it only pays when lossless takes much longer: at 33 ms a 50 Mbit/s
/// path went lossy and got slower.
pub const MAX_LOSSLESS_DRAIN_US: u64 = 100_000;
/// How long a lossy window must be still before its lossless refresh.
pub const REFRESH_DELAY_US: u64 = 250_000;
/// A lossy frame should cross the path in about this; a keyframe may take longer.
pub const LOSSY_DRAIN_US: u64 = 16_000;
pub const KEY_DRAIN_US: u64 = 50_000;
/// Each band of a refresh should cross the path in about this, so a frame
/// that comes during the refresh waits for one band at most.
pub const REFRESH_DRAIN_US: u64 = 16_000;
/// The most the quantiser is raised over the configured one.
pub const MAX_QP_OFFSET: i32 = 20;
/// Raising the quantiser this much halves a frame of text (VCN, 4K browser).
const QP_PER_HALVING: f64 = 10.0;
/// Starting guesses at the configured QP, bytes per pixel: a keyframe, and
/// rows a scroll brought in. Learned per window after.
const KEY_BYTES_PER_PIXEL: f64 = 0.04;
const ROW_BYTES_PER_PIXEL: f64 = 0.04;
/// Starting guess at the lossless codec's bytes per coded pixel.
const LOSSLESS_BYTES_PER_PIXEL: f64 = 0.1;

/// What the host knows about a viewer's path as it encodes (from the transport).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PathNow {
    /// Measured delivery rate, bytes per second (None: no measured limit).
    pub rate: Option<u64>,
    /// Bytes waiting at the bottleneck (in flight beyond rate x min RTT).
    pub queued: u64,
    /// Each of the last few frames was acknowledged more than
    /// [`MAX_LOSSLESS_DRAIN_US`] after a round trip. The rate estimate alone
    /// isn't trusted: a train read slowly can make a fast path look slow.
    pub late: bool,
}

/// How a window's frames are coded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CodecMode {
    /// Lossless, going lossy only while the path can't carry lossless frames.
    #[default]
    Auto,
    Lossless,
    /// Always lossy (for comparisons and video-heavy sessions).
    Lossy,
}

/// Sizes lossy frames to the path: each frame's QP offset is picked from a
/// prediction of its size (bytes per changed pixel, learned) so it crosses
/// the path in about [`LOSSY_DRAIN_US`]. The offset rises at once but falls
/// by at most one a frame: a frame finer than the picture it predicts from
/// re-codes every block (offset 20 to 0 with nothing changed made 231 KB).
#[derive(Clone, Debug)]
pub struct RateControl {
    key_bpp: f64,
    row_bpp: f64,
    last: i32,
}

impl Default for RateControl {
    fn default() -> Self {
        Self { key_bpp: KEY_BYTES_PER_PIXEL, row_bpp: ROW_BYTES_PER_PIXEL, last: 0 }
    }
}

impl RateControl {
    /// The offset for a frame changing `pixels` pixels (all for a keyframe)
    /// on a path delivering `rate` bytes per second (None: no limit).
    pub fn offset(&self, key: bool, pixels: u64, rate: Option<u64>) -> i32 {
        let floor = if key { 0 } else { self.last - 1 };
        let Some(rate) = rate else { return floor.max(0) };
        let (bpp, drain) = if key { (self.key_bpp, KEY_DRAIN_US) } else { (self.row_bpp, LOSSY_DRAIN_US) };
        let predicted = bpp * pixels as f64;
        let target = rate as f64 * drain as f64 / 1e6;
        let wanted = if predicted <= target { 0 } else { (QP_PER_HALVING * (predicted / target).log2()).ceil() as i32 };
        wanted.max(floor).clamp(0, MAX_QP_OFFSET)
    }

    /// A frame of `bytes` came out at `offset`. Small frames say more about
    /// the codec's overhead than about the content, so they don't teach.
    pub fn update(&mut self, key: bool, pixels: u64, offset: i32, bytes: usize) {
        self.last = offset;
        if pixels < 16 * 1024 {
            return;
        }
        let at_base = bytes as f64 * 2f64.powf(f64::from(offset) / QP_PER_HALVING) / pixels as f64;
        let bpp = if key { &mut self.key_bpp } else { &mut self.row_bpp };
        *bpp = 0.5 * *bpp + 0.5 * at_base;
    }
}

/// How the lossless picture the viewer holds becomes the refresh's target:
/// where each target row's content is in it once its scroll zone has moved,
/// and which rows it doesn't hold at all (the only rows that cost bytes).
/// The first band's frame moves every zone, so later bands see no motion.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RefreshPlan {
    /// Bound: one per row of the picture refreshed (MAX_DIMENSION).
    /// Per row: the lossless picture's row its content comes from (None
    /// where a scroll uncovered it).
    pub sources: Vec<Option<usize>>,
    /// Bound: one per row of the picture refreshed (MAX_DIMENSION).
    /// Per row: a band must code it.
    pub coded: Vec<bool>,
}

impl RefreshPlan {
    /// From the target's and the lossless picture's row hashes (one height).
    pub fn new(target: &[u64], lossless: &[u64]) -> Self {
        let mut plan = Self::default();
        plan.update(target, lossless, &mut DeltaScratch::default());
        plan
    }

    /// Plans afresh, reusing the plan's and `scratch`'s memory.
    pub fn update(&mut self, target: &[u64], lossless: &[u64], scratch: &mut DeltaScratch) {
        let height = target.len();
        let zones = plan_delta_view(target, lossless, scratch).zones;
        self.sources.clear();
        for z in zones {
            self.sources.extend((z.first as usize..=z.last as usize).map(|y| zone_source(y, z.shift, height)));
        }
        self.coded.clear();
        self.coded.extend(self.sources.iter().enumerate().map(|(y, s)| s.is_none_or(|s| target[y] != lossless[s])));
    }

    /// A band's frame: the target's rows in `band`, elsewhere the lossless
    /// picture's rows where the plan moves them (uncovered rows blank).
    pub fn compose(&self, lossless: &Pixels, target: &Pixels, band: Range<usize>) -> Pixels {
        self.compose_in(lossless, target, band, &mut BufferPool::default())
    }

    /// [`Self::compose`] with band buffers from `pool`.
    pub fn compose_in(&self, lossless: &Pixels, target: &Pixels, band: Range<usize>, pool: &mut BufferPool) -> Pixels {
        let moved = |y: usize| band.contains(&y) || self.sources[y] != Some(y);
        let stride = target.stride();
        // A changed band's rows are all written below: none need copying first.
        let change = |first, last| if (first..=last).any(moved) { Change::Wholly } else { Change::Unchanged };
        let result: Result<Pixels, std::convert::Infallible> =
            Pixels::update_in(Some(lossless), target.width(), target.height(), pool, change, |first, rows| {
                for (i, row) in rows.chunks_exact_mut(stride).enumerate() {
                    let y = first + i;
                    if band.contains(&y) {
                        row.copy_from_slice(target.row(y));
                    } else {
                        match self.sources[y] {
                            Some(s) => row.copy_from_slice(lossless.row(s)),
                            None => row.fill(0),
                        }
                    }
                }
                Ok(())
            });
        match result {
            Ok(p) => p,
        }
    }
}

/// Sizes refresh bands to cross the path in about [`REFRESH_DRAIN_US`].
#[derive(Clone, Debug)]
pub struct RefreshBands {
    bpp: f64,
}

impl Default for RefreshBands {
    fn default() -> Self {
        Self { bpp: LOSSLESS_BYTES_PER_PIXEL }
    }
}

impl RefreshBands {
    /// Where the band from row `start` ends (exclusive): before the first
    /// coded row that would take it past the budget, with at least one coded
    /// row. Without a measured rate, every row left.
    pub fn end(&self, start: usize, coded: &[bool], width: u32, rate: Option<u64>) -> usize {
        let Some(rate) = rate else { return coded.len() };
        let budget = rate as f64 * REFRESH_DRAIN_US as f64 / 1e6;
        let row_bytes = self.bpp * f64::from(width);
        let mut bytes = 0.0;
        for (y, _) in coded.iter().enumerate().skip(start).filter(|(_, c)| **c) {
            if bytes > 0.0 && bytes + row_bytes > budget {
                return y;
            }
            bytes += row_bytes;
        }
        coded.len()
    }

    pub fn update(&mut self, coded_rows: usize, width: u32, bytes: usize) {
        let pixels = coded_rows as u64 * u64::from(width);
        if pixels < 16 * 1024 {
            return;
        }
        self.bpp = 0.5 * self.bpp + 0.5 * bytes as f64 / pixels as f64;
    }
}

/// Whether a window is lossy, and how its refresh is going.
#[derive(Clone, Debug, Default)]
pub struct CodecPolicy {
    refresh_at: Option<u64>,
    /// Rows above this have been refreshed.
    refreshed: usize,
}

impl CodecPolicy {
    pub fn lossy(&self) -> bool {
        self.refresh_at.is_some()
    }

    /// Whether a lossless frame of `bytes` should go: unless frames arrive
    /// late and the measured rate can't carry it, behind what's queued,
    /// within [`MAX_LOSSLESS_DRAIN_US`]. A path with no measured limit never
    /// goes lossy.
    pub fn lossless_fits(bytes: usize, path: &PathNow) -> bool {
        !path.late || path.rate.is_none_or(|r| (bytes as u64 + path.queued) as f64 <= r as f64 * MAX_LOSSLESS_DRAIN_US as f64 / 1e6)
    }

    /// Whether a lossy window should go back to lossless with a frame of
    /// `bytes`: frames are on time again and the measured rate carries it,
    /// behind what's queued, within [`MAX_LOSSLESS_DRAIN_US`]. Without this a
    /// window that went lossy on a transient (a session's first burst) stays
    /// lossy as long as it keeps changing, since its refresh waits for it to
    /// be still. Judged on the rate, not lateness alone, so a path that only
    /// lossy frames fit doesn't flap.
    pub fn lossless_returns(bytes: usize, path: &PathNow) -> bool {
        !path.late && path.rate.is_some_and(|r| (bytes as u64 + path.queued) as f64 <= r as f64 * MAX_LOSSLESS_DRAIN_US as f64 / 1e6)
    }

    pub fn sent_lossless(&mut self) {
        self.refresh_at = None;
        self.refreshed = 0;
    }

    /// A lossy frame went: the refresh starts over once the window has been
    /// still for [`REFRESH_DELAY_US`].
    pub fn sent_lossy(&mut self, now: u64) {
        self.refresh_at = Some(now + REFRESH_DELAY_US);
        self.refreshed = 0;
    }

    /// A band ending at row `end` of `height` went: the next is due when this
    /// one has crossed the path ([`REFRESH_DRAIN_US`]), or the window is
    /// lossless again.
    pub fn sent_band(&mut self, end: usize, height: usize, now: u64) {
        if end >= height {
            self.sent_lossless();
        } else {
            self.refreshed = end;
            self.refresh_at = Some(now + REFRESH_DRAIN_US);
        }
    }

    pub fn refresh_at(&self) -> Option<u64> {
        self.refresh_at
    }

    pub fn refreshed(&self) -> usize {
        self.refreshed
    }
}
