//! Lossy pictures, as both ends handle them: the video codec ports, and the
//! ring layout that turns a scroll into rows replaced in place.
//!
//! Hardware encoders search a short way for motion (the spike's VCN about 32
//! rows), so a long scroll costs a P-frame nearly the size of a keyframe. A
//! [`Ring`] keeps a scrolling region's rows where they are in the picture
//! while they stay on screen: a scroll only replaces the rows it brings in,
//! at zero motion (spike finding 64).

use pw_proto::vp::{Ring, Zone};

use crate::Pixels;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("video codec: {0}")]
pub struct VideoError(pub String);

/// Encodes one window's pictures at one size (make a new one on resize).
pub trait VideoEncoder: Send {
    /// Encodes `picture` (packed BGRX at the encoder's size) into `out`
    /// (cleared first), as an IDR picture if `key`, with the quantiser raised
    /// by `qp_offset` over the configured one (coarser, smaller). Returns
    /// whether it came out as an IDR picture. Every picture comes straight
    /// out: an encoder that holds one back is an error (a frame of latency).
    fn encode(&mut self, picture: &[u8], key: bool, qp_offset: i32, out: &mut Vec<u8>) -> Result<bool, VideoError>;
}

/// What a decoder did with an access unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decoded {
    /// The picture is in `out`.
    Now,
    /// It's decoding: the picture comes later, handed to the viewer
    /// (`Viewer::video_decoded`) by whoever runs the decoder, for decoders
    /// that can't answer at once (the browser's WebCodecs). The window's
    /// frames wait behind it meanwhile.
    Later,
}

/// Decodes one window's pictures at one size.
pub trait VideoDecoder: Send {
    /// Decodes an access unit into `out` (packed BGRX at the decoder's
    /// size), now or later.
    fn decode(&mut self, access_unit: &[u8], out: &mut Vec<u8>) -> Result<Decoded, VideoError>;
}

/// Makes encoders and decoders.
pub trait VideoCodec {
    type Encoder: VideoEncoder;
    type Decoder: VideoDecoder;
    fn encoder(&self, width: u32, height: u32) -> Result<Self::Encoder, VideoError>;
    fn decoder(&self, width: u32, height: u32) -> Result<Self::Decoder, VideoError>;
    /// A decoder for `window`'s pictures, for one that answers later and
    /// says for which window (by default, [`VideoCodec::decoder`]).
    fn decoder_for(&self, window: u64, width: u32, height: u32) -> Result<Self::Decoder, VideoError> {
        let _ = window;
        self.decoder(width, height)
    }
    /// Whether it decodes at all: a viewer tells the host (draft 40), which
    /// sends one that doesn't lossless frames only.
    fn decodes(&self) -> bool {
        true
    }
}

/// No video codec: lossy mode is never available.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoVideo;

pub enum NoVideoCoder {}

impl VideoEncoder for NoVideoCoder {
    fn encode(&mut self, _: &[u8], _: bool, _: i32, _: &mut Vec<u8>) -> Result<bool, VideoError> {
        match *self {}
    }
}

impl VideoDecoder for NoVideoCoder {
    fn decode(&mut self, _: &[u8], _: &mut Vec<u8>) -> Result<Decoded, VideoError> {
        match *self {}
    }
}

impl VideoCodec for NoVideo {
    type Encoder = NoVideoCoder;
    type Decoder = NoVideoCoder;
    fn encoder(&self, _: u32, _: u32) -> Result<NoVideoCoder, VideoError> {
        Err(VideoError("no video codec".into()))
    }
    fn decoder(&self, _: u32, _: u32) -> Result<NoVideoCoder, VideoError> {
        Err(VideoError("no video codec".into()))
    }
    fn decodes(&self) -> bool {
        false
    }
}

/// A stand-in lossy codec for tests: every picture whole, with the low
/// `2 + qp_offset / 10` bits of each byte dropped (so coarser is smaller in
/// spirit, and the result visibly isn't lossless). Size checked both ways.
#[derive(Clone, Copy, Debug, Default)]
pub struct FakeVideo;

pub struct FakeVideoCoder {
    len: usize,
}

impl VideoEncoder for FakeVideoCoder {
    fn encode(&mut self, picture: &[u8], key: bool, qp_offset: i32, out: &mut Vec<u8>) -> Result<bool, VideoError> {
        if picture.len() != self.len {
            return Err(VideoError(format!("a picture of {} bytes, not {}", picture.len(), self.len)));
        }
        let mask = !((1u8 << (2 + (qp_offset / 10).clamp(0, 4))) - 1);
        out.clear();
        out.push(u8::from(key));
        out.extend(picture.iter().map(|b| b & mask));
        Ok(key)
    }
}

impl VideoDecoder for FakeVideoCoder {
    fn decode(&mut self, au: &[u8], out: &mut Vec<u8>) -> Result<Decoded, VideoError> {
        if au.len() != self.len + 1 {
            return Err(VideoError(format!("an access unit of {} bytes", au.len())));
        }
        out.clear();
        out.extend_from_slice(&au[1..]);
        Ok(Decoded::Now)
    }
}

impl VideoCodec for FakeVideo {
    type Encoder = FakeVideoCoder;
    type Decoder = FakeVideoCoder;
    fn encoder(&self, width: u32, height: u32) -> Result<FakeVideoCoder, VideoError> {
        Ok(FakeVideoCoder { len: width as usize * height as usize * 4 })
    }
    fn decoder(&self, width: u32, height: u32) -> Result<FakeVideoCoder, VideoError> {
        Ok(FakeVideoCoder { len: width as usize * height as usize * 4 })
    }
}

/// The picture row that holds display row `y`.
pub fn picture_row(ring: &Ring, y: usize) -> usize {
    let (first, len) = (ring.first as usize, ring.len as usize);
    if (first..first + len).contains(&y) { first + (y - first + ring.offset as usize) % len } else { y }
}

/// Follows a zone whose content moved by `zone.shift` rows: display row `y`
/// now shows what row `y + shift` showed, so it takes that row's place in the
/// picture. A keyframe predicts from nothing, so it can take the zone as a
/// new ring; between keyframes a new region would move every row of the
/// picture, so the ring keeps its region and turns only if the zone overlaps it.
pub fn follow(ring: &mut Ring, zone: &Zone, height: u32, key: bool) {
    let len = zone.last - zone.first + 1;
    if key || ring.len == 0 || ring.first + ring.len > height {
        // Without a ring every row was in place, so rows that stay on screen
        // keep their place if the new ring starts turned by the shift.
        let offset = if key { 0 } else { zone.shift.rem_euclid(len as i32) as u32 };
        *ring = Ring { first: zone.first, len, offset };
        return;
    }
    if ring.first <= zone.last && zone.first < ring.first + ring.len {
        ring.offset = (i64::from(ring.offset) + i64::from(zone.shift)).rem_euclid(i64::from(ring.len)) as u32;
    }
}

/// From the first zone that moved to the last (they share one shift):
/// blank rows and a moving scrollbar thumb can fall in static zones inside a
/// scrolled page, and the ring has to span them.
pub fn moving_span(zones: &[Zone]) -> Option<Zone> {
    let mut moving = zones.iter().filter(|z| z.shift != 0);
    let first = *moving.next()?;
    Some(moving.fold(first, |span, z| Zone { last: z.last, ..span }))
}

/// Lays `frame` out as the encoder's picture (packed BGRX) in `out`.
pub fn pack(ring: &Ring, frame: &Pixels, out: &mut Vec<u8>) {
    let stride = frame.stride();
    out.resize(stride * frame.height() as usize, 0);
    for y in 0..frame.height() as usize {
        let p = picture_row(ring, y);
        out[p * stride..][..stride].copy_from_slice(frame.row(y));
    }
}

/// Rotates a decoded picture back into display order in `out` (same size).
pub fn unpack(ring: &Ring, picture: &[u8], stride: usize, out: &mut [u8]) {
    for (y, row) in out.chunks_exact_mut(stride).enumerate() {
        row.copy_from_slice(&picture[picture_row(ring, y) * stride..][..stride]);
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
        follow(&mut ring, &Zone { first: 2, last: 9, shift: 3 }, 10, false);
        assert_eq!(ring, Ring { first: 2, len: 8, offset: 3 });
        assert_eq!(picture_row(&ring, 2), 5, "display row 2 now shows what row 5 showed, which sat at picture row 5");
        assert_eq!(picture_row(&ring, 9), 4);
        assert_eq!(picture_row(&ring, 1), 1);
        follow(&mut ring, &Zone { first: 3, last: 9, shift: -5 }, 10, false);
        assert_eq!(ring, Ring { first: 2, len: 8, offset: 6 });
        follow(&mut ring, &Zone { first: 0, last: 1, shift: 1 }, 10, false);
        assert_eq!(ring.offset, 6, "a zone beside the ring doesn't turn it");
        follow(&mut ring, &Zone { first: 0, last: 9, shift: 2 }, 10, true);
        assert_eq!(ring, Ring { first: 0, len: 10, offset: 0 }, "a keyframe takes a new region");
    }

    #[test]
    fn a_scroll_keeps_unchanged_rows_at_their_picture_rows() {
        let before = frame(&[0, 1, 2, 3, 4, 5, 6, 7]);
        let after = frame(&[0, 3, 4, 5, 6, 7, 8, 9]); // rows 1..8 scrolled up by 2
        let mut ring = Ring::default();
        let (mut p0, mut p1) = (Vec::new(), Vec::new());
        pack(&ring, &before, &mut p0);
        follow(&mut ring, &Zone { first: 1, last: 7, shift: 2 }, 8, false);
        pack(&ring, &after, &mut p1);
        let changed = p0.chunks(8).zip(p1.chunks(8)).filter(|(a, b)| a != b).count();
        assert_eq!(changed, 2, "only the two rows the scroll brought in differ in the picture");
        let mut back = vec![0; p1.len()];
        unpack(&ring, &p1, 8, &mut back);
        assert_eq!(back, after.to_packed());
    }

    #[test]
    fn the_fake_codec_is_lossy_and_checks_sizes() {
        let mut e = FakeVideo.encoder(1, 1).unwrap();
        let mut d = FakeVideo.decoder(1, 1).unwrap();
        let (mut au, mut out) = (Vec::new(), Vec::new());
        assert!(e.encode(&[0xff, 7, 8, 9], true, 0, &mut au).unwrap());
        d.decode(&au, &mut out).unwrap();
        assert_eq!(out, [0xfc, 4, 8, 8]);
        assert!(e.encode(&[0; 8], false, 0, &mut au).is_err());
    }
}
