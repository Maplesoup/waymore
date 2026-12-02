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
/// kept for the next refresh until no window has refreshed for this long,
/// then let go. A window lossless this long lets go of its video encoder too.
pub const REFRESH_SPARES_US: u64 = 10_000_000;

/// Payload arena chunks: a typical frame's data fits many times over.
pub const ARENA_CHUNK: usize = 256 << 10;
/// The most payload memory an [`EncodeScratch`] keeps: frames in flight,
/// over every window and viewer it serves. Past it, a frame's payload gets
/// memory of its own, freed with it.
pub const ARENA_BYTES: usize = 16 << 20;

/// Working memory for encoding, shared by all of a session's window
/// encoders (it encodes one frame at a time): the buffers a frame needs
/// while it's encoded (its raw and compressed rows, a keyframe candidate,
/// the lossy picture, the refresh's plan and band buffers) and the payload
/// arena. Held once and sized by the largest frame, rather than per window
/// and viewer, where each kept a picture's worth after its first keyframe.
#[derive(Debug)]
pub struct EncodeScratch {
    /// Bound: one picture's packed rows, the largest encoded (MAX_DIMENSION a side); one per session, not per window.
    /// Raw rows (packed keyframe or XORed delta rows), then their compression.
    raw: Vec<u8>,
    /// Bound: the compression of `raw`: about its size at most.
    packed: Vec<u8>,
    /// Bound: the compression of a keyframe: about one picture at most.
    /// A keyframe candidate's compression, when a delta changes most rows.
    key_packed: Vec<u8>,
    /// Bound: at most one per tile of the largest picture (MAX_DIMENSION / TILE squared).
    /// The tile cache plan of the lossless candidate: tiles the viewer has
    /// (column, row, slot), new ones worth keeping (column, row, hash), and
    /// where each changed row sits in `raw`.
    tile_refs: Vec<(u32, u32, u32)>,
    /// Bound: MAX_STORES; changed tiles past it aren't offered for keeping this frame.
    tile_new: Vec<(u32, u32, u64)>,
    /// Bound: one per row of the largest picture (MAX_DIMENSION).
    row_at: Vec<u32>,
    /// Delta planning's working memory; the refresh's plan and band hashes.
    delta: DeltaScratch,
    refresh_plan: RefreshPlan,
    /// Bound: one per row of the largest picture refreshed (MAX_DIMENSION).
    band_hashes: Vec<u64>,
    /// Bound: one picture, the largest coded lossily (MAX_DIMENSION a side).
    /// The lossy picture laid out for the codec, and its access unit.
    lossy_picture: Vec<u8>,
    /// Bound: one access unit: what the codec makes of one picture.
    au: Vec<u8>,
    arena: Arena,
    /// Refresh band buffers: the spares kept, and when a band last went.
    pool: BufferPool,
    spares: usize,
    last_band: Option<u64>,
    /// Whether an encoder that has no video encoder may make one now (the
    /// session's limit on them: [`EncodeScratch::set_video_room`]).
    video_room: bool,
}

impl Default for EncodeScratch {
    fn default() -> Self {
        Self::with_arena(ARENA_CHUNK, ARENA_BYTES)
    }
}

impl EncodeScratch {
    /// With a payload arena of `chunk`-byte chunks keeping at most `bytes`.
    pub fn with_arena(chunk: usize, bytes: usize) -> Self {
        Self {
            raw: Vec::new(),
            packed: Vec::new(),
            key_packed: Vec::new(),
            tile_refs: Vec::new(),
            tile_new: Vec::new(),
            row_at: Vec::new(),
            delta: DeltaScratch::default(),
            refresh_plan: RefreshPlan::default(),
            band_hashes: Vec::new(),
            lossy_picture: Vec::new(),
            au: Vec::new(),
            arena: Arena::new(chunk, bytes),
            pool: BufferPool::default(),
            spares: 0,
            last_band: None,
            video_room: true,
        }
    }

    /// Whether encoders may make video encoders from now on. A window that
    /// would go lossy without one stays lossless meanwhile.
    pub fn set_video_room(&mut self, room: bool) {
        self.video_room = room;
    }

    /// Bytes its buffers hold (for tests and statistics; arena and pool
    /// aside).
    pub fn buffer_bytes(&self) -> usize {
        self.raw.capacity() + self.packed.capacity() + self.key_packed.capacity() + self.lossy_picture.capacity() + self.au.capacity()
    }

    /// Lets go of the refresh spares once no band has gone for [`REFRESH_SPARES_US`].
    fn expire_spares(&mut self, now: u64) {
        if self.last_band.is_some_and(|at| now.saturating_sub(at) >= REFRESH_SPARES_US) {
            self.last_band = None;
            self.spares = 0;
            self.pool.keep_spares(0);
        }
    }
}

/// Encodes one window for one viewer. What it keeps between frames is what
/// the window's encoding depends on: the pictures the viewer has (sharing
/// their bands with the window model's), their row hashes, the lossy codec's
/// state. Working memory comes from an [`EncodeScratch`] the session shares
/// (the `_in` methods); the others use one of the encoder's own.
#[derive(Debug)]
pub struct WindowEncoder<V = NoVideoCoder> {
    /// Bound: one picture and its hashes; the bands only it keeps count against the session's `lagging_bytes`, past which it lets go (reset).
    /// The lossless picture the viewer has, and its row hashes: deltas and
    /// refresh bands are against it.
    reference: Option<(Pixels, Vec<u64>)>,
    /// Bound: one picture and its hashes, like `reference`.
    /// The last picture sent in any form, and its hashes (the lossy codec's
    /// motion, and the refresh's target).
    seen: Option<(Pixels, Vec<u64>)>,
    /// Bound: one per row of the window's picture (MAX_DIMENSION).
    hashes: Vec<u64>,
    lossy: Lossy<V>,
    policy: CodecPolicy,
    bands: RefreshBands,
    /// Scratch for the methods that aren't given one.
    own: Option<Box<EncodeScratch>>,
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
    /// When the window last sent something lossy or part of its refresh.
    last: u64,
}

impl<V> Default for WindowEncoder<V> {
    fn default() -> Self {
        Self {
            reference: None,
            seen: None,
            hashes: Vec::new(),
            lossy: Lossy {
                encoder: None,
                unavailable: false,
                force_key: true,
                ring: Ring::default(),
                rate: RateControl::default(),
                last: 0,
            },
            policy: CodecPolicy::default(),
            bands: RefreshBands::default(),
            own: None,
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
    /// Runs `f` with the encoder's own scratch.
    fn with_own<T>(&mut self, f: impl FnOnce(&mut Self, &mut EncodeScratch) -> T) -> T {
        let mut scratch = self.own.take().unwrap_or_default();
        let out = f(self, &mut scratch);
        self.own = Some(scratch);
        out
    }

    /// [`Self::encode_for_in`] with the encoder's own scratch.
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
        self.with_own(|enc, s| enc.encode_for_in(s, picture, compressor, video, mode, path, now, tiles))
    }

    /// Encodes `picture` for the path as it is (at `now`, microseconds),
    /// using and filling the viewer's tile cache if it has one, with working
    /// memory from `s`.
    #[allow(clippy::too_many_arguments)]
    pub fn encode_for_in<C: Compressor, F: VideoCodec<Encoder = V>>(
        &mut self,
        s: &mut EncodeScratch,
        picture: &Pixels,
        compressor: &mut C,
        video: &F,
        mode: CodecMode,
        path: &PathNow,
        now: u64,
        tiles: Option<&mut TileIndex>,
    ) -> Update {
        s.expire_spares(now);
        self.release_idle(now);
        row_hashes(picture, self.seen.as_ref().map(|(p, h)| (p, h.as_slice())), &mut self.hashes);
        let can_lossy = mode != CodecMode::Lossless && !self.lossy.unavailable;
        let lossy_now = self.policy.lossy();
        // A lossy window tries lossless again once frames are on time.
        let try_lossless = mode == CodecMode::Lossless || !can_lossy || (mode == CodecMode::Auto && (!lossy_now || !path.late));
        if try_lossless {
            let candidate = self.lossless(s, picture, compressor, tiles.as_deref());
            let bytes = match candidate {
                Lossless::Key if self.reference.is_some() => s.key_packed.len(),
                Lossless::Key => s.packed.len(),
                Lossless::Delta(_) => s.packed.len(),
                Lossless::Blank => s.key_packed.len(),
            };
            let fits = if lossy_now { CodecPolicy::lossless_returns(bytes, path) } else { CodecPolicy::lossless_fits(bytes, path) };
            if !can_lossy || mode == CodecMode::Lossless || fits {
                return self.commit_lossless(s, picture, candidate, compressor, tiles);
            }
            if !lossy_now {
                // Too big for the path: the viewer's lossy picture (if any) is stale.
                self.lossy.force_key = true;
            }
        }
        match self.encode_lossy(s, picture, video, path) {
            Some(update) => {
                self.lossy.last = now;
                if mode == CodecMode::Auto {
                    self.policy.sent_lossy(now);
                }
                update
            }
            None => {
                let candidate = self.lossless(s, picture, compressor, tiles.as_deref());
                self.commit_lossless(s, picture, candidate, compressor, tiles)
            }
        }
    }

    /// Whether it holds a video encoder (the session counts them).
    pub fn has_video_encoder(&self) -> bool {
        self.lossy.encoder.is_some()
    }

    /// Lets go of the video encoder if the window has been lossless for
    /// [`REFRESH_SPARES_US`]; true if it did.
    pub fn release_idle(&mut self, now: u64) -> bool {
        let idle = self.lossy.encoder.is_some() && !self.policy.lossy() && now.saturating_sub(self.lossy.last) >= REFRESH_SPARES_US;
        if idle {
            self.lossy.encoder = None;
            self.lossy.force_key = true;
        }
        idle
    }

    /// Computes the lossless encoding of `picture` into the buffers.
    fn lossless<C: Compressor>(
        &mut self,
        s: &mut EncodeScratch,
        picture: &Pixels,
        compressor: &mut C,
        tiles: Option<&TileIndex>,
    ) -> Lossless {
        let height = picture.height() as usize;
        s.tile_refs.clear();
        s.tile_new.clear();
        let reference = self.reference.as_ref().filter(|(p, _)| (p.width(), p.height()) == (picture.width(), picture.height()));
        match reference {
            Some((prev, prev_hashes)) => {
                let plan = plan_delta_in(&self.hashes, prev_hashes, &mut s.delta);
                s.raw.clear();
                write_delta(picture, prev, &plan, &mut s.raw);
                if let Some(index) = tiles {
                    plan_tiles(picture, &plan.rows, index, &mut s.raw, &mut s.row_at, &mut s.tile_refs, &mut s.tile_new);
                }
                compressor.compress_into(&s.raw, &mut s.packed);
                let key_smaller = plan.changed_rows > height / 2 && {
                    s.raw.clear();
                    picture.pack_into(&mut s.raw);
                    compressor.compress_into(&s.raw, &mut s.key_packed);
                    s.key_packed.len() < s.packed.len()
                };
                if key_smaller { Lossless::Key } else { Lossless::Delta(plan) }
            }
            None => {
                s.raw.clear();
                picture.pack_into(&mut s.raw);
                compressor.compress_into(&s.raw, &mut s.packed);
                // A viewer with a tile cache gets a blank delta instead: the
                // same data with cached tiles left out, and tiles to keep.
                let Some(index) = tiles.filter(|i| i.capacity() > 0) else { return Lossless::Key };
                let all = [RowRun { first: 0, last: height.saturating_sub(1) as u32 }];
                plan_tiles(picture, &all[..usize::from(height > 0)], index, &mut s.raw, &mut s.row_at, &mut s.tile_refs, &mut s.tile_new);
                compressor.compress_into(&s.raw, &mut s.key_packed);
                Lossless::Blank
            }
        }
    }

    fn commit_lossless<C: Compressor>(
        &mut self,
        s: &mut EncodeScratch,
        picture: &Pixels,
        candidate: Lossless,
        compressor: &mut C,
        tiles: Option<&mut TileIndex>,
    ) -> Update {
        // The tile plan takes effect: slots used, new tiles given slots.
        // The message owns these lists: sized once, not grown.
        let (mut refs, mut store) = (Vec::new(), Vec::new());
        if let (Some(index), Lossless::Delta(_) | Lossless::Blank) = (tiles, &candidate) {
            refs.reserve_exact(s.tile_refs.len());
            store.reserve_exact(s.tile_new.len());
            for &(x, y, slot) in &s.tile_refs {
                index.touch(slot);
                refs.push(TileRef { x, y, slot });
            }
            for &(x, y, hash) in &s.tile_new {
                if let Some(slot) = index.insert(hash) {
                    store.push(TileRef { x, y, slot });
                }
            }
        }
        let had_reference = self.reference.as_ref().is_some_and(|(p, _)| (p.width(), p.height()) == (picture.width(), picture.height()));
        let update = match candidate {
            Lossless::Key => {
                let data = if had_reference { &s.key_packed } else { &s.packed };
                Update::Keyframe { compression: compressor.compression(), pixels: s.arena.carve(data) }
            }
            Lossless::Delta(plan) => Update::Delta(Delta {
                zones: plan.zones,
                rows: plan.rows,
                compression: compressor.compression(),
                data: s.arena.carve(&s.packed),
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
                    data: s.arena.carve(&s.key_packed),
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

    /// Encodes `picture` lossily; None if no encoder can be had (or made now).
    fn encode_lossy<F: VideoCodec<Encoder = V>>(
        &mut self,
        s: &mut EncodeScratch,
        picture: &Pixels,
        video: &F,
        path: &PathNow,
    ) -> Option<Update> {
        let (width, height) = (picture.width(), picture.height());
        let l = &mut self.lossy;
        let fresh = !matches!(&l.encoder, Some((_, w, h)) if (*w, *h) == (width, height));
        if fresh {
            // A new size replaces the encoder; a first one needs room for it.
            if l.encoder.is_none() && !s.video_room {
                return None;
            }
            match video.encoder(width, height) {
                Ok(e) => l.encoder = Some((e, width, height)),
                Err(_) => {
                    l.encoder = None;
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
        let plan = seen.map(|(_, h)| plan_delta_view(&self.hashes, h, &mut s.delta));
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
        video::pack(&l.ring, picture, &mut s.lossy_picture);
        let (encoder, _, _) = l.encoder.as_mut().expect("made above");
        let Ok(key) = encoder.encode(&s.lossy_picture, key, offset, &mut s.au) else {
            l.encoder = None;
            l.force_key = true;
            return None;
        };
        l.rate.update(key, pixels, offset, s.au.len());
        let update = Update::Lossy { key, ring: l.ring, data: s.arena.carve(&s.au) };
        if let Some((_, old)) = self.seen.replace((picture.clone(), std::mem::take(&mut self.hashes))) {
            self.hashes = old;
        }
        Some(update)
    }

    /// When the next band of a lossy window's lossless refresh is due.
    pub fn refresh_at(&self) -> Option<u64> {
        self.policy.refresh_at()
    }

    /// [`Self::refresh_in`] with the encoder's own scratch.
    pub fn refresh<C: Compressor>(&mut self, compressor: &mut C, path: &PathNow, now: u64) -> Option<Update> {
        self.with_own(|enc, s| enc.refresh_in(s, compressor, path, now))
    }

    /// The next band of the last lossy picture's lossless refresh, sized for
    /// the path: a delta against the lossless picture the viewer kept, of
    /// which the viewer shows the band's rows. None if nothing is due.
    pub fn refresh_in<C: Compressor>(&mut self, s: &mut EncodeScratch, compressor: &mut C, path: &PathNow, now: u64) -> Option<Update> {
        if self.policy.refresh_at().is_none_or(|at| at > now) {
            return None;
        }
        let Some(target) = self.seen.as_ref().map(|(p, _)| p.clone()) else {
            self.policy.sent_lossless();
            return None;
        };
        self.lossy.last = now;
        let (width, height) = (target.width(), target.height() as usize);
        if !self.reference.as_ref().is_some_and(|(p, _)| (p.width(), p.height()) == (width, target.height())) {
            // The viewer has no lossless picture of this size: send it whole.
            if let Some((_, target_hashes)) = &self.seen {
                self.hashes.clone_from(target_hashes);
            }
            self.reference = None;
            let candidate = self.lossless(s, &target, compressor, None);
            return Some(self.commit_lossless(s, &target, candidate, compressor, None));
        }
        // Band pictures share the reference's unchanged bands; the changed
        // ones, a picture's worth by the end (and a few: bands two refresh
        // bands share are made twice), come from the pool, which keeps that
        // many for the largest window refreshing lately.
        s.spares = s.spares.max(height.div_ceil(pw_frame::BAND_ROWS) + 8);
        s.pool.keep_spares(s.spares);
        s.last_band = Some(now);
        let EncodeScratch { refresh_plan: plan, delta: scratch, pool, band_hashes, raw, packed, arena, .. } = s;
        let Self { seen, reference, bands, policy, .. } = self;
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

    /// Bytes of picture it keeps alive that the window's `current` picture
    /// doesn't share: what the viewer has while it's behind, and a lossy
    /// window's last lossless picture. None for an encoder that has sent
    /// `current` losslessly (it shares the very bands: one comparison).
    pub fn pinned_bytes(&self, current: &Pixels) -> usize {
        let reference = self.reference.as_ref().map(|(p, _)| p);
        let seen = self.seen.as_ref().map(|(p, _)| p);
        reference.map_or(0, |r| r.unshared_bytes(&[current]))
            + seen.map_or(0, |s| match reference {
                Some(r) => s.unshared_bytes(&[current, r]),
                None => s.unshared_bytes(&[current]),
            })
    }

    /// Bytes it keeps between frames beyond the pictures (whose bands it
    /// shares): its row hashes, and its own scratch if it was used.
    pub fn kept_bytes(&self) -> usize {
        let hashes = |h: &Option<(Pixels, Vec<u64>)>| h.as_ref().map_or(0, |(_, h)| h.capacity() * 8);
        self.hashes.capacity() * 8 + hashes(&self.reference) + hashes(&self.seen) + self.own.as_ref().map_or(0, |s| s.buffer_bytes())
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
    fn encoders_sharing_scratch_keep_only_their_row_hashes() {
        // Eight windows' encoders (a session's), one scratch.
        let (w, h) = (256u32, 256usize);
        let rows: Vec<u8> = (0..h).map(|y| (y * 7 % 251) as u8).collect();
        let p = picture(w, &rows);
        let picture_bytes = p.stride() * h;
        let mut scratch = EncodeScratch::default();
        let mut encoders: Vec<WindowEncoder> = (0..8).map(|_| WindowEncoder::default()).collect();
        let (mode, path) = (CodecMode::Lossless, PathNow::default());
        for e in &mut encoders {
            e.encode_for_in(&mut scratch, &p, &mut Uncompressed, &pw_frame::NoVideo, mode, &path, 0, None);
        }
        for e in &encoders {
            assert!(e.kept_bytes() <= 3 * 2 * h * 8, "hashes only: {} bytes", e.kept_bytes());
        }
        // The keyframe's buffers are held once (raw rows and their copy), not per encoder.
        assert!((picture_bytes..=3 * picture_bytes).contains(&scratch.buffer_bytes()), "{}", scratch.buffer_bytes());
        // An encoder with scratch of its own keeps a picture's worth.
        let mut alone = WindowEncoder::default();
        alone.encode(&p, &mut Uncompressed);
        assert!(alone.kept_bytes() >= picture_bytes);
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
