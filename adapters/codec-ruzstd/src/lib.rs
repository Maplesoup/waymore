//! zstd frame payloads decompressed in pure Rust (ruzstd): the browser's
//! viewer, compiled to WebAssembly, can't link C zstd. Decompression only:
//! viewers don't compress frames.

use pw_frame::{Decompressor, FrameError};
use pw_proto::vp::Compression;

/// The decoder is kept, so its buffers are reused between frames.
pub struct Ruzstd {
    decoder: ruzstd::decoding::FrameDecoder,
}

impl Default for Ruzstd {
    fn default() -> Self {
        Self { decoder: ruzstd::decoding::FrameDecoder::new() }
    }
}

impl Decompressor for Ruzstd {
    fn decompress_into(&mut self, compression: Compression, data: &[u8], out: &mut [u8]) -> Result<(), FrameError> {
        match compression {
            Compression::None => pw_frame::Uncompressed.decompress_into(compression, data, out),
            Compression::Zstd => {
                let n = self.decoder.decode_all(data, out).map_err(|e| FrameError::Decompress(e.to_string()))?;
                if n == out.len() { Ok(()) } else { Err(FrameError::WrongSize { got: n, expected: out.len() }) }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_what_c_zstd_makes_and_refuses_wrong_sizes() {
        let mut ours = Ruzstd::default();
        for len in [0usize, 1, 4096, 1 << 20, 3 << 20] {
            let data: Vec<u8> = (0..len as u32).map(|i| ((i / 7) ^ (i >> 13)) as u8).collect();
            // As the host's codec-zstd compresses: level 1.
            let packed = zstd::bulk::compress(&data, 1).unwrap();
            let mut out = vec![0; data.len()];
            ours.decompress_into(Compression::Zstd, &packed, &mut out).unwrap();
            assert_eq!(out, data, "{len} bytes");
            if len > 0 {
                assert!(ours.decompress_into(Compression::Zstd, &packed, &mut vec![0; len + 1]).is_err(), "{len} + 1");
                assert!(ours.decompress_into(Compression::Zstd, &packed, &mut vec![0; len - 1]).is_err(), "{len} - 1");
            }
        }
        assert!(ours.decompress_into(Compression::Zstd, b"not zstd", &mut [0; 4]).is_err());
        let mut raw = [0; 4];
        ours.decompress_into(Compression::None, b"abcd", &mut raw).unwrap();
        assert_eq!(&raw, b"abcd");
    }
}
