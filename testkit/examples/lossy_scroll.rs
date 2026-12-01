//! What lossy frames of a scrolling text window cost through the real
//! encoder (VA-API H.264 via pw-codec-ffmpeg): a keyframe, then frames each
//! scrolled by `--rows` rows with new text below, coded by the window encoder
//! (ring layout) and, for comparison, plainly (no ring).
//!
//!     cargo run --release -p pw-testkit --example lossy_scroll -- 96

use pw_encode::{CodecMode, PathNow, WindowEncoder};
use pw_frame::{Pixels, Uncompressed, VideoCodec, VideoEncoder};
use pw_proto::vp::Update;

const W: u32 = 1280;
const H: u32 = 800;

/// Row `y` of an endless text log, 16 rows a line.
fn row(y: u32, out: &mut [u8]) {
    let line = y / 16;
    for x in 0..W {
        let glyph = ((x / 2).wrapping_mul(2654435761) ^ line.wrapping_mul(40503) ^ (y % 16).wrapping_mul(97)) % 7 < 3 && y % 16 < 12;
        let v: u8 = if glyph { 220 } else { 20 };
        let c = (line % 5) as u8 * 30;
        out[(x * 4) as usize..][..4].copy_from_slice(&[v, v.saturating_sub(c), v, 0]);
    }
}

/// The window scrolled `scrolled` rows down the log.
fn picture(scrolled: u32) -> Pixels {
    Pixels::update(None, W, H, |_, _| true, |y, out| row(y as u32 + scrolled, out))
}

fn main() {
    let rows: u32 = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(96);
    let codec = pw_codec_ffmpeg::FfmpegH264::default();
    let path = PathNow::default();
    let mut enc = WindowEncoder::default();
    let mut plain = codec.encoder(W, H).expect("a VA-API encoder");
    let mut au = Vec::new();
    for i in 0..8u32 {
        let p = picture(i * rows);
        let update = enc.encode_for(&p, &mut Uncompressed, &codec, CodecMode::Lossy, &path, u64::from(i), None);
        let (ring_bytes, ring) = match update {
            Update::Lossy { data, ring, key } => (format!("{}{}", data.len(), if key { " (key)" } else { "" }), ring),
            other => panic!("{other:?}"),
        };
        plain.encode(&p.to_packed(), i == 0, 0, &mut au).unwrap();
        println!("frame {i}: scrolled {} rows | ring {ring_bytes} bytes {ring:?} | plain {} bytes", i * rows, au.len());
    }
}
