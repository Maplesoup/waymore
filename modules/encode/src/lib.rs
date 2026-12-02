//! Frame encoding for one window and one viewer.
//!
//! Lossless by default: a keyframe first (and after a size change), then
//! deltas against the last picture the viewer has (scroll zones and changed
//! rows, `pw_frame`); a delta that changes more than half the rows goes as a
//! keyframe if that's smaller.
//!
//! Lossy mode ([`CodecMode::Auto`], spike findings 64 and 65): while frames
//! arrive late on a path whose delivery rate is measured, a frame whose
//! lossless encoding can't cross the path within 100 ms goes out as a video
//! keyframe instead, and every frame after it is lossy until the window has
//! been still for 250 ms. Lossy pictures lay a scrolling region out as a ring
//! ([`pw_frame::video`]) and pick their quantiser per frame to cross the path
//! in ~16 ms. Then the last picture goes again losslessly, as bands of rows
//! sized to cross the path in ~16 ms each, deltas against the lossless
//! picture the viewer kept; a new frame meanwhile waits for one band at most,
//! goes lossy, and the refresh starts over once the window is still again.
//!
//! Pure. Compression and the video codec are ports, passed in so the frame
//! path compiles to direct calls; time comes in as microseconds.

mod lossy;

pub use lossy::{
    CodecMode, CodecPolicy, MAX_LOSSLESS_DRAIN_US, PathNow, REFRESH_DELAY_US, REFRESH_DRAIN_US, RateControl, RefreshBands, RefreshPlan,
};
use pw_arena::Arena;
use pw_frame::tiles::{TILE, TileIndex, tile_hash, tile_uniform};
use pw_frame::{
    BufferPool, Compressor, DeltaScratch, Pixels, VideoCodec, VideoEncoder, plan_delta_in, plan_delta_view, row_hashes,
    video::{self, NoVideoCoder},
    write_delta,
};
use pw_proto::vp::{Delta, Ring, RowRun, TileRef, Update, Zone};

/// The most new tiles one frame asks the viewer to keep.
pub const MAX_STORES: usize = 256;
/// A refresh's band pictures need a picture's worth of buffers. They are
/// kept for the next refresh until the window has gone this long without
/// one, then let go.
pub const REFRESH_SPARES_US: u64 = 10_000_000;

/// Payload arena chunks: a typical frame's data fits many times over.
pub const ARENA_CHUNK: usize = 256 << 10;
/// The most payload memory one window's encoder keeps: frames in flight
/// (up to the session's unacknowledged limit) carved from it. Past it, a
/// frame's payload gets memory of its own.
pub const ARENA_BYTES: usize = 4 << 20;

/// Encodes one window for one viewer. Every buffer is reused from frame to
/// frame; payloads are carved from an arena ([`pw_arena`]) whose chunks come
/// back once the frames carved from them are dropped, so steady state
/// allocates nothing large.
#[derive(Debug)]
pub struct WindowEncoder<V = NoVideoCoder> {
    /// The lossless picture the viewer has, and its row hashes: deltas and
    /// refresh bands are against it.
    reference: Option<(Pixels, Vec<u64>)>,
    /// The last picture sent in any form, and its hashes (the lossy codec's
    /// motion, and the refresh's target).
    seen: Option<(Pixels, Vec<u64>)>,
    hashes: Vec<u64>,
    /// Raw rows (packed keyframe or XORed delta rows), then their compression.
    raw: Vec<u8>,
    packed: Vec<u8>,
    /// A keyframe candidate's compression, when a delta changes most rows.
    key_packed: Vec<u8>,
    arena: Arena,
    lossy: Lossy<V>,
    policy: CodecPolicy,
    bands: RefreshBands,
    /// The tile cache plan of the lossless candidate: tiles the viewer has
    /// (column, row, slot), new ones worth keeping (column, row, hash), and
    /// where each changed row sits in `raw`.
    tile_refs: Vec<(u32, u32, u32)>,
    tile_new: Vec<(u32, u32, u64)>,
    row_at: Vec<u32>,
    /// Delta planning's working memory, and the refresh's: its plan, its
    /// band pictures' buffers and their row hashes.
    delta: DeltaScratch,
    refresh_plan: RefreshPlan,
    pool: BufferPool,
    band_hashes: Vec<u64>,
    /// When the last refresh band went, while its spares are kept.
    last_band: Option<u64>,
}

/// The lossy codec's state for the window.
#[derive(Debug)]
struct Lossy<V> {
    encoder: Option<(V, u32, u32)>,
    /// The encoder couldn't be made: stay lossless.
    unavailable: bool,
    force_key: bool,
    ring: Ring,
    rate: RateControl,
    picture: Vec<u8>,
    au: Vec<u8>,
}

impl<V> Default for WindowEncoder<V> {
    fn default() -> Self {
        Self {
            reference: None,
            seen: None,
            hashes: Vec::new(),
            raw: Vec::new(),
            packed: Vec::new(),
            key_packed: Vec::new(),
            arena: Arena::new(ARENA_CHUNK, ARENA_BYTES),
            lossy: Lossy {
                encoder: None,
                unavailable: false,
                force_key: true,
                ring: Ring::default(),
                rate: RateControl::default(),
                picture: Vec::new(),
                au: Vec::new(),
            },
            policy: CodecPolicy::default(),
            bands: RefreshBands::default(),
            tile_refs: Vec::new(),
            tile_new: Vec::new(),
            row_at: Vec::new(),
            delta: DeltaScratch::default(),
            refresh_plan: RefreshPlan::default(),
            pool: BufferPool::default(),
            band_hashes: Vec::new(),
            last_band: None,
        }
    }
}

/// A lossless encoding, computed but not yet committed.
enum Lossless {
    Key,
    Delta(pw_frame::DeltaPlan),
    /// Against an all-zero picture, with cached tiles (in `key_packed`).
    Blank,
}

impl WindowEncoder<NoVideoCoder> {
    /// Encodes `picture` losslessly against the last one sent.
    pub fn encode<C: Compressor>(&mut self, picture: &Pixels, compressor: &mut C) -> Update {
        self.encode_for(picture, compressor, &pw_frame::NoVideo, CodecMode::Lossless, &PathNow::default(), 0, None)
    }
}

impl<V: VideoEncoder> WindowEncoder<V> {
    /// Encodes `picture` for the path as it is (at `now`, microseconds),
    /// using and filling the viewer's tile cache if it has one.
    #[allow(clippy::too_many_arguments)]
    pub fn encode_for<C: Compressor, F: VideoCodec<Encoder = V>>(
        &mut self,
        picture: &Pixels,
        compressor: &mut C,
        video: &F,
        mode: CodecMode,
        path: &PathNow,
        now: u64,
        tiles: Option<&mut TileIndex>,
    ) -> Update {
        if self.last_band.is_some_and(|at| now.saturating_sub(at) >= REFRESH_SPARES_US) {
            self.last_band = None;
            self.pool.keep_spares(0);
        }
        row_hashes(picture, self.seen.as_ref().map(|(p, h)| (p, h.as_slice())), &mut self.hashes);
        let can_lossy = mode != CodecMode::Lossless && !self.lossy.unavailable;
        let lossy_now = self.policy.lossy();
        // A lossy window tries lossless again once frames are on time.
        let try_lossless = mode == CodecMode::Lossless || !can_lossy || (mode == CodecMode::Auto && (!lossy_now || !path.late));
        if try_lossless {
            let candidate = self.lossless(picture, compressor, tiles.as_deref());
            let bytes = match candidate {
                Lossless::Key if self.reference.is_some() => self.key_packed.len(),
                Lossless::Key => self.packed.len(),
                Lossless::Delta(_) => self.packed.len(),
                Lossless::Blank => self.key_packed.len(),
            };
            let fits = if lossy_now { CodecPolicy::lossless_returns(bytes, path) } else { CodecPolicy::lossless_fits(bytes, path) };
            if !can_lossy || mode == CodecMode::Lossless || fits {
                return self.commit_lossless(picture, candidate, compressor, tiles);
            }
            if !lossy_now {
                // Too big for the path: the viewer's lossy picture (if any) is stale.
                self.lossy.force_key = true;
            }
        }
        match self.encode_lossy(picture, video, path) {
            Some(update) => {
                if mode == CodecMode::Auto {
                    self.policy.sent_lossy(now);
                }
                update
            }
            None => {
                let candidate = self.lossless(picture, compressor, tiles.as_deref());
                self.commit_lossless(picture, candidate, compressor, tiles)
            }
        }
    }

    /// Computes the lossless encoding of `picture` into the buffers.
    fn lossless<C: Compressor>(&mut self, picture: &Pixels, compressor: &mut C, tiles: Option<&TileIndex>) -> Lossless {
        let height = picture.height() as usize;
        self.tile_refs.clear();
        self.tile_new.clear();
        let reference = self.reference.as_ref().filter(|(p, _)| (p.width(), p.height()) == (picture.width(), picture.height()));
        match reference {
            Some((prev, prev_hashes)) => {
                let plan = plan_delta_in(&self.hashes, prev_hashes, &mut self.delta);
                self.raw.clear();
                write_delta(picture, prev, &plan, &mut self.raw);
                if let Some(index) = tiles {
                    plan_tiles(picture, &plan.rows, index, &mut self.raw, &mut self.row_at, &mut self.tile_refs, &mut self.tile_new);
                }
                compressor.compress_into(&self.raw, &mut self.packed);
                let key_smaller = plan.changed_rows > height / 2 && {
                    self.raw.clear();
                    picture.pack_into(&mut self.raw);
                    compressor.compress_into(&self.raw, &mut self.key_packed);
                    self.key_packed.len() < self.packed.len()
                };
                if key_smaller { Lossless::Key } else { Lossless::Delta(plan) }
            }
            None => {
                self.raw.clear();
                picture.pack_into(&mut self.raw);
                compressor.compress_into(&self.raw, &mut self.packed);
                // A viewer with a tile cache gets a blank delta instead: the
                // same data with cached tiles left out, and tiles to keep.
                let Some(index) = tiles.filter(|i| i.capacity() > 0) else { return Lossless::Key };
                let all = [RowRun { first: 0, last: height.saturating_sub(1) as u32 }];
                plan_tiles(
                    picture,
                    &all[..usize::from(height > 0)],
                    index,
                    &mut self.raw,
                    &mut self.row_at,
                    &mut self.tile_refs,
                    &mut self.tile_new,
                );
                compressor.compress_into(&self.raw, &mut self.key_packed);
                Lossless::Blank
            }
        }
    }

    fn commit_lossless<C: Compressor>(
        &mut self,
        picture: &Pixels,
        candidate: Lossless,
        compressor: &mut C,
        tiles: Option<&mut TileIndex>,
    ) -> Update {
        // The tile plan takes effect: slots used, new tiles given slots.
        // The message owns these lists: sized once, not grown.
        let (mut refs, mut store) = (Vec::new(), Vec::new());
        if let (Some(index), Lossless::Delta(_) | Lossless::Blank) = (tiles, &candidate) {
            refs.reserve_exact(self.tile_refs.len());
            store.reserve_exact(self.tile_new.len());
            for &(x, y, slot) in &self.tile_refs {
                index.touch(slot);
                refs.push(TileRef { x, y, slot });
            }
            for &(x, y, hash) in &self.tile_new {
                if let Some(slot) = index.insert(hash) {
                    store.push(TileRef { x, y, slot });
                }
            }
        }
        let had_reference = self.reference.as_ref().is_some_and(|(p, _)| (p.width(), p.height()) == (picture.width(), picture.height()));
        let update = match candidate {
            Lossless::Key => {
                let data = if had_reference { &self.key_packed } else { &self.packed };
                Update::Keyframe { compression: compressor.compression(), pixels: self.arena.carve(data) }
            }
            Lossless::Delta(plan) => Update::Delta(Delta {
                zones: plan.zones,
                rows: plan.rows,
                compression: compressor.compression(),
                data: self.arena.carve(&self.packed),
                tiles: refs,
                store,
                blank: false,
            }),
            Lossless::Blank => {
                let last = picture.height().saturating_sub(1);
                Update::Delta(Delta {
                    zones: vec![Zone { first: 0, last, shift: 0 }],
                    rows: if picture.height() > 0 { vec![RowRun { first: 0, last }] } else { Vec::new() },
                    compression: compressor.compression(),
                    data: self.arena.carve(&self.key_packed),
                    tiles: refs,
                    store,
                    blank: true,
                })
            }
        };
        self.policy.sent_lossless();
        // Both copies of the hashes reuse their allocations.
        let mut ref_hashes = self.reference.take().map(|(_, h)| h).unwrap_or_default();
        ref_hashes.clone_from(&self.hashes);
        self.reference = Some((picture.clone(), ref_hashes));
        // The old hashes' allocation is reused for the next frame.
        if let Some((_, old)) = self.seen.replace((picture.clone(), std::mem::take(&mut self.hashes))) {
            self.hashes = old;
        }
        update
    }

    /// Encodes `picture` lossily; None if no encoder can be had.
    fn encode_lossy<F: VideoCodec<Encoder = V>>(&mut self, picture: &Pixels, video: &F, path: &PathNow) -> Option<Update> {
        let (width, height) = (picture.width(), picture.height());
        let l = &mut self.lossy;
        let fresh = !matches!(&l.encoder, Some((_, w, h)) if (*w, *h) == (width, height));
        if fresh {
            match video.encoder(width, height) {
                Ok(e) => l.encoder = Some((e, width, height)),
                Err(_) => {
                    l.unavailable = true;
                    return None;
                }
            }
            l.ring = Ring::default();
        }
        let forced = std::mem::take(&mut l.force_key);
        let key = fresh || forced;
        // How it moved since the last picture sent (in either form).
        let seen = self.seen.as_ref().filter(|(p, _)| (p.width(), p.height()) == (width, height));
        let plan = seen.map(|(_, h)| plan_delta_view(&self.hashes, h, &mut self.delta));
        if let Some(zone) = plan.as_ref().and_then(|p| video::moving_span(p.zones)) {
            video::follow(&mut l.ring, &zone, height, key);
        } else if key {
            l.ring = Ring::default();
        }
        let pixels = match &plan {
            Some(p) if !key => p.changed_rows as u64 * u64::from(width),
            _ => u64::from(width) * u64::from(height),
        };
        let offset = l.rate.offset(key, pixels, path.rate);
        video::pack(&l.ring, picture, &mut l.picture);
        let (encoder, _, _) = l.encoder.as_mut().expect("made above");
        let Ok(key) = encoder.encode(&l.picture, key, offset, &mut l.au) else {
            l.encoder = None;
            l.force_key = true;
            return None;
        };
        l.rate.update(key, pixels, offset, l.au.len());
        let update = Update::Lossy { key, ring: l.ring, data: self.arena.carve(&self.lossy.au) };
        if let Some((_, old)) = self.seen.replace((picture.clone(), std::mem::take(&mut self.hashes))) {
            self.hashes = old;
        }
        Some(update)
    }

    /// When the next band of a lossy window's lossless refresh is due.
    pub fn refresh_at(&self) -> Option<u64> {
        self.policy.refresh_at()
    }

    /// The next band of the last lossy picture's lossless refresh, sized for
    /// the path: a delta against the lossless picture the viewer kept, of
    /// which the viewer shows the band's rows. None if nothing is due.
    pub fn refresh<C: Compressor>(&mut self, compressor: &mut C, path: &PathNow, now: u64) -> Option<Update> {
        if self.policy.refresh_at().is_none_or(|at| at > now) {
            return None;
        }
        let Some(target) = self.seen.as_ref().map(|(p, _)| p.clone()) else {
            self.policy.sent_lossless();
            return None;
        };
        let (width, height) = (target.width(), target.height() as usize);
        if !self.reference.as_ref().is_some_and(|(p, _)| (p.width(), p.height()) == (width, target.height())) {
            // The viewer has no lossless picture of this size: send it whole.
            if let Some((_, target_hashes)) = &self.seen {
                self.hashes.clone_from(target_hashes);
            }
            self.reference = None;
            let candidate = self.lossless(&target, compressor, None);
            return Some(self.commit_lossless(&target, candidate, compressor, None));
        }
        // Band pictures share the reference's unchanged bands; the changed
        // ones, a picture's worth by the end (and a few: bands two
        // refresh bands share are made twice), come from the pool.
        self.pool.keep_spares(height.div_ceil(pw_frame::BAND_ROWS) + 8);
        self.last_band = Some(now);
        let Self { seen, reference, refresh_plan: plan, delta: scratch, pool, band_hashes, raw, packed, arena, bands, policy, .. } = self;
        let (Some((_, target_hashes)), Some((reference, ref_hashes))) = (seen.as_ref(), reference.as_mut()) else {
            unreachable!("both checked above")
        };
        plan.update(target_hashes, ref_hashes, scratch);
        let start = policy.refreshed();
        let end = bands.end(start, &plan.coded, width, path.rate);
        let coded = plan.coded[start..end].iter().filter(|&&c| c).count();
        let band = plan.compose_in(reference, &target, start..end, pool);
        row_hashes(&band, Some((reference, ref_hashes)), band_hashes);
        let delta_plan = plan_delta_in(band_hashes, ref_hashes, scratch);
        raw.clear();
        write_delta(&band, reference, &delta_plan, raw);
        compressor.compress_into(raw, packed);
        bands.update(coded, width, packed.len());
        let delta = Delta {
            zones: delta_plan.zones,
            rows: delta_plan.rows,
            compression: compressor.compression(),
            data: arena.carve(packed),
            ..Default::default()
        };
        policy.sent_band(end, height, now);
        // The last band's frame is the target: keep the target itself, whose
        // bands the next pictures share. The hashes swap allocations.
        if end >= height {
            *reference = target;
            ref_hashes.clone_from(target_hashes);
        } else {
            *reference = band;
            std::mem::swap(ref_hashes, band_hashes);
        }
        Some(Update::Refresh { first: start as u32, last: end as u32 - 1, delta })
    }

    /// The next picture starts afresh (a keyframe, lossless unless the path says otherwise).
    pub fn reset(&mut self) {
        self.reference = None;
        self.seen = None;
        self.lossy.force_key = true;
        self.policy.sent_lossless();
    }

    /// Whether the window is lossy now.
    pub fn is_lossy(&self) -> bool {
        self.policy.lossy()
    }
}

/// Plans the tile cache for a lossless frame whose changed rows are `rows`,
/// XORed into `raw` in order: changed tiles the viewer holds become
/// references (their XOR bytes zeroed: the viewer puts the tile there), and
/// changed tiles it doesn't, unless one colour, are candidates to keep.
#[allow(clippy::too_many_arguments)]
fn plan_tiles(
    picture: &Pixels,
    rows: &[RowRun],
    index: &TileIndex,
    raw: &mut [u8],
    row_at: &mut Vec<u32>,
    refs: &mut Vec<(u32, u32, u32)>,
    new: &mut Vec<(u32, u32, u64)>,
) {
    let (width, height, stride) = (picture.width() as usize, picture.height() as usize, picture.stride());
    let (across, down) = (width / TILE, height / TILE);
    if across == 0 || down == 0 || rows.is_empty() {
        return;
    }
    // Where each changed row's XOR sits in `raw` (u32::MAX: unchanged).
    row_at.clear();
    row_at.resize(height, u32::MAX);
    let mut at = 0u32;
    for run in rows {
        for y in run.first..=run.last {
            row_at[y as usize] = at;
            at += 1;
        }
    }
    let row = |y: usize| picture.row(y);
    let (first_ty, last_ty) = (rows[0].first as usize / TILE, (rows[rows.len() - 1].last as usize / TILE).min(down - 1));
    for ty in first_ty..=last_ty {
        let band = ty * TILE..(ty + 1) * TILE;
        if band.clone().all(|y| row_at[y] == u32::MAX) {
            continue;
        }
        for tx in 0..across {
            let cols = tx * TILE * 4..(tx + 1) * TILE * 4;
            // Unchanged where every changed row's XOR is zero here.
            let unchanged =
                band.clone().all(|y| row_at[y] == u32::MAX || raw[row_at[y] as usize * stride..][cols.clone()].iter().all(|&b| b == 0));
            if unchanged {
                continue;
            }
            let hash = tile_hash(row, tx, ty);
            match index.find(hash) {
                Some(slot) => {
                    refs.push((tx as u32, ty as u32, slot));
                    for y in band.clone().filter(|&y| row_at[y] != u32::MAX) {
                        raw[row_at[y] as usize * stride..][cols.clone()].fill(0);
                    }
                }
                None if new.len() < MAX_STORES && !tile_uniform(row, tx, ty) && !new.iter().any(|n| n.2 == hash) => {
                    new.push((tx as u32, ty as u32, hash));
                }
                None => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pw_frame::Uncompressed;

    fn picture(width: u32, rows: &[u8]) -> Pixels {
        Pixels::update(None, width, rows.len() as u32, |_, _| true, |y, row| row.fill(rows[y]))
    }

    #[test]
    fn one_frame_stores_at_most_max_stores_tiles() {
        // 2048x1024: 512 tiles of 64 px, each made unique by its position.
        let (w, h) = (2048u32, 1024u32);
        let tiled = |salt: u8| {
            Pixels::update(
                None,
                w,
                h,
                |_, _| true,
                |y, row| {
                    for (x, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        let tile = (y / 64) * 32 + x / 64;
                        px.copy_from_slice(&[tile as u8, (tile >> 8) as u8, salt, (x + y) as u8 & 1]);
                    }
                },
            )
        };
        let mut enc = WindowEncoder::default();
        let mut index = TileIndex::new(2048);
        let path = PathNow::default();
        enc.encode_for(&tiled(0), &mut Uncompressed, &pw_frame::NoVideo, CodecMode::Lossless, &path, 0, Some(&mut index));
        let Update::Delta(d) =
            enc.encode_for(&tiled(1), &mut Uncompressed, &pw_frame::NoVideo, CodecMode::Lossless, &path, 1, Some(&mut index))
        else {
            panic!("not a delta")
        };
        assert_eq!(d.store.len(), MAX_STORES, "every tile is new and worth keeping; only MAX_STORES are asked for");
    }

    #[test]
    fn keyframe_first_then_deltas_then_keyframe_on_resize() {
        let mut enc = WindowEncoder::default();
        let rows: Vec<u8> = (0..40).collect();
        assert!(matches!(enc.encode(&picture(4, &rows), &mut Uncompressed), Update::Keyframe { .. }));
        let mut edited = rows.clone();
        edited[3] = 200;
        let Update::Delta(d) = enc.encode(&picture(4, &edited), &mut Uncompressed) else { panic!("expected a delta") };
        assert_eq!(d.data.len(), 16, "one changed row of 4 pixels");
        assert!(matches!(enc.encode(&picture(5, &edited), &mut Uncompressed), Update::Keyframe { .. }));
        enc.reset();
        assert!(matches!(enc.encode(&picture(5, &edited), &mut Uncompressed), Update::Keyframe { .. }));
    }

    use pw_frame::FakeVideo;

    const SLOW: PathNow = PathNow { rate: Some(1_000), queued: 0, late: true };

    fn auto(enc: &mut WindowEncoder<<FakeVideo as VideoCodec>::Encoder>, p: &Pixels, path: &PathNow, now: u64) -> Update {
        enc.encode_for(p, &mut Uncompressed, &FakeVideo, CodecMode::Auto, path, now, None)
    }

    #[test]
    fn auto_stays_lossless_unless_frames_are_late_on_a_measured_slow_path() {
        let mut enc = WindowEncoder::default();
        let rows: Vec<u8> = (0..40).collect();
        assert!(matches!(auto(&mut enc, &picture(4, &rows), &PathNow::default(), 0), Update::Keyframe { .. }));
        // Slow but not late, or late with no measured rate: lossless.
        let slow_not_late = PathNow { late: false, ..SLOW };
        assert!(matches!(auto(&mut enc, &picture(4, &[1; 40]), &slow_not_late, 1), Update::Keyframe { .. } | Update::Delta(_)));
        let late_unmeasured = PathNow { rate: None, ..SLOW };
        assert!(matches!(auto(&mut enc, &picture(4, &[2; 40]), &late_unmeasured, 2), Update::Keyframe { .. } | Update::Delta(_)));
        assert!(!enc.is_lossy());
        // Without a video codec, never lossy.
        let mut plain = WindowEncoder::default();
        plain.encode(&picture(4, &rows), &mut Uncompressed);
        let update = plain.encode_for(&picture(4, &[3; 40]), &mut Uncompressed, &pw_frame::NoVideo, CodecMode::Auto, &SLOW, 3, None);
        assert!(matches!(update, Update::Keyframe { .. } | Update::Delta(_)));
    }

    #[test]
    fn a_window_goes_lossy_then_refreshes_in_bands_once_still() {
        let mut enc = WindowEncoder::default();
        let rows: Vec<u8> = (0..40).collect();
        auto(&mut enc, &picture(4, &rows), &PathNow::default(), 0);
        // 640 bytes of new rows can't cross a 1 KB/s path in 100 ms: lossy, from a keyframe.
        let new: Vec<u8> = (100..140).collect();
        let Update::Lossy { key, .. } = auto(&mut enc, &picture(4, &new), &SLOW, 1_000) else { panic!("expected lossy") };
        assert!(key && enc.is_lossy());
        // Lossy stays lossy, even on a fast path, until the window is still.
        let newer: Vec<u8> = (150..190).collect();
        let Update::Lossy { key, .. } = auto(&mut enc, &picture(4, &newer), &PathNow::default(), 2_000) else { panic!("expected lossy") };
        assert!(!key);
        assert_eq!(enc.refresh_at(), Some(2_000 + REFRESH_DELAY_US));
        assert!(enc.refresh(&mut Uncompressed, &SLOW, 2_000 + REFRESH_DELAY_US - 1).is_none());
        // Still: the refresh goes out in bands (a slow path makes them short), deltas against the lossless picture.
        let mut now = 2_000 + REFRESH_DELAY_US;
        let mut covered = 0;
        while let Some(update) = enc.refresh(&mut Uncompressed, &PathNow { rate: Some(100), ..SLOW }, now) {
            let Update::Refresh { first, last, .. } = update else { panic!("expected a band") };
            assert_eq!(first, covered);
            covered = last + 1;
            now += lossy::REFRESH_DRAIN_US;
        }
        assert_eq!(covered, 40, "the bands cover the window");
        assert!(!enc.is_lossy());
        // Lossless again: an unchanged picture is an empty delta against the refreshed one.
        let Update::Delta(d) = auto(&mut enc, &picture(4, &newer), &PathNow::default(), now) else { panic!("expected a delta") };
        assert!(d.rows.is_empty(), "the refresh left the viewer with the lossy window's last picture, losslessly");
    }

    #[test]
    fn a_lossy_window_returns_to_lossless_when_a_lossless_frame_fits_again() {
        let mut enc = WindowEncoder::default();
        auto(&mut enc, &picture(4, &(0..40).collect::<Vec<u8>>()), &PathNow::default(), 0);
        auto(&mut enc, &picture(4, &(100..140).collect::<Vec<u8>>()), &SLOW, 1);
        assert!(enc.is_lossy());
        // On time again but the rate still too low for lossless: stays lossy.
        let on_time_slow = PathNow { late: false, ..SLOW };
        assert!(matches!(auto(&mut enc, &picture(4, &(150..190).collect::<Vec<u8>>()), &on_time_slow, 2), Update::Lossy { .. }));
        // On time on a fast path: lossless at once, without waiting to be still.
        let fast = PathNow { rate: Some(10_000_000), queued: 0, late: false };
        let update = auto(&mut enc, &picture(4, &(200..240).collect::<Vec<u8>>()), &fast, 3);
        assert!(matches!(update, Update::Keyframe { .. } | Update::Delta(_)), "{update:?}");
        assert!(!enc.is_lossy() && enc.refresh_at().is_none());
    }

    #[test]
    fn a_new_frame_during_the_refresh_goes_lossy_and_restarts_it() {
        let mut enc = WindowEncoder::default();
        auto(&mut enc, &picture(4, &(0..40).collect::<Vec<u8>>()), &PathNow::default(), 0);
        auto(&mut enc, &picture(4, &(100..140).collect::<Vec<u8>>()), &SLOW, 1);
        let t = 1 + REFRESH_DELAY_US;
        let Some(Update::Refresh { first: 0, .. }) = enc.refresh(&mut Uncompressed, &PathNow { rate: Some(100), ..SLOW }, t) else {
            panic!()
        };
        assert!(enc.is_lossy(), "one band isn't the whole refresh");
        let Update::Lossy { .. } = auto(&mut enc, &picture(4, &[7; 40]), &PathNow::default(), t + 1) else { panic!("expected lossy") };
        assert_eq!(enc.refresh_at(), Some(t + 1 + REFRESH_DELAY_US), "the refresh starts over");
    }

    #[test]
    fn lossy_mode_never_refreshes_and_rate_control_coarsens_big_frames() {
        let mut enc = WindowEncoder::default();
        let p = picture(4, &[5; 40]);
        assert!(matches!(
            enc.encode_for(&p, &mut Uncompressed, &FakeVideo, CodecMode::Lossy, &PathNow::default(), 0, None),
            Update::Lossy { key: true, .. }
        ));
        assert!(enc.refresh_at().is_none());
        let rc = RateControl::default();
        assert_eq!(rc.offset(false, 1_000, Some(1_000_000)), 0, "fits: the configured QP");
        assert!(rc.offset(true, 8_000_000, Some(1_000_000)) > 0, "a 4K keyframe on 1 MB/s is coarsened");
    }

    #[test]
    fn a_mostly_new_picture_goes_as_a_keyframe_when_smaller() {
        struct Rle;
        impl Compressor for Rle {
            fn compression(&self) -> pw_proto::vp::Compression {
                pw_proto::vp::Compression::None
            }
            // Stands in for real compression: a uniform buffer shrinks to one byte.
            fn compress_into(&mut self, data: &[u8], out: &mut Vec<u8>) {
                out.clear();
                if data.windows(2).all(|w| w[0] == w[1]) {
                    out.push(data.first().copied().unwrap_or(0));
                } else {
                    out.extend_from_slice(data);
                }
            }
        }
        let mut enc = WindowEncoder::default();
        let rows: Vec<u8> = (0..40).collect();
        enc.encode(&picture(4, &rows), &mut Rle);
        assert!(matches!(enc.encode(&picture(4, &[9; 40]), &mut Rle), Update::Keyframe { .. }));
    }
}
