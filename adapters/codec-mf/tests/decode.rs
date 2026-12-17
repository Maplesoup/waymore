//! Decodes two pictures the host's encoder (VA-API H.264, through
//! pw-codec-ffmpeg) made of a 320 by 200 window: red, green, blue and white
//! quarters, a black square that moves right between them.
#![cfg(windows)]

use pw_codec_mf::MediaFoundation;
use pw_frame::{Decoded, VideoCodec, VideoDecoder};

const W: usize = 320;
const H: usize = 200;

fn access_units() -> Vec<&'static [u8]> {
    let mut file: &'static [u8] = include_bytes!("quadrants.h264");
    let mut units = Vec::new();
    while !file.is_empty() {
        let len = u32::from_le_bytes(file[..4].try_into().unwrap()) as usize;
        units.push(&file[4..4 + len]);
        file = &file[4 + len..];
    }
    units
}

fn pixel(picture: &[u8], x: usize, y: usize) -> [u8; 3] {
    let p = &picture[(y * W + x) * 4..];
    [p[2], p[1], p[0]]
}

fn near(got: [u8; 3], want: [u8; 3]) -> bool {
    got.iter().zip(want).all(|(g, w)| (i32::from(*g) - i32::from(w)).abs() <= 24)
}

#[test]
fn the_hosts_pictures_decode_at_once_with_their_colours() {
    let codec = MediaFoundation::new();
    assert!(codec.decodes(), "Media Foundation's H.264 decoder is there");
    let mut decoder = codec.decoder(W as u32, H as u32).unwrap();
    let units = access_units();
    assert_eq!(units.len(), 2);
    let mut out = Vec::new();
    for (i, unit) in units.iter().enumerate() {
        assert_eq!(decoder.decode(unit, &mut out).unwrap(), Decoded::Now, "picture {i} comes straight out");
        assert_eq!(out.len(), W * H * 4);
        for (x, y, colour) in [(120, 20, [255, 0, 0]), (240, 20, [0, 255, 0]), (40, 160, [0, 0, 255]), (240, 160, [255, 255, 255])] {
            assert!(near(pixel(&out, x, y), colour), "picture {i} at {x},{y}: {:?}", pixel(&out, x, y));
        }
        // The square: at x 8 to 24, then 24 to 40.
        let square = if i == 0 { 14 } else { 32 };
        assert!(near(pixel(&out, square, 48), [0, 0, 0]), "picture {i}'s square: {:?}", pixel(&out, square, 48));
    }
    assert!(near(pixel(&out, 12, 48), [255, 0, 0]), "the square moved: {:?}", pixel(&out, 12, 48));
}
