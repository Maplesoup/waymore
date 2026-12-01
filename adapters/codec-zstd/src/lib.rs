//! zstd for frame payloads. Level 1: on 4K browser frames in the spike it
//! compressed changed rows in ~1 ms; higher levels cost more than they save.

use pw_frame::{Compressor, Decompressor, FrameError};
use pw_proto::vp::Compression;

pub struct Zstd {
    compressor: zstd::bulk::Compressor<'static>,
    decompressor: zstd::bulk::Decompressor<'static>,
}

impl Zstd {
    pub fn new(level: i32) -> std::io::Result<Self> {
        Ok(Self { compressor: zstd::bulk::Compressor::new(level)?, decompressor: zstd::bulk::Decompressor::new()? })
    }
}

impl Compressor for Zstd {
    fn compression(&self) -> Compression {
        Compression::Zstd
    }

    fn compress_into(&mut self, data: &[u8], out: &mut Vec<u8>) {
        out.clear();
        out.reserve(zstd::zstd_safe::compress_bound(data.len()));
        self.compressor.compress_to_buffer(data, out).expect("the output has room for the worst case");
    }
}

impl Decompressor for Zstd {
    fn decompress_into(&mut self, compression: Compression, data: &[u8], out: &mut [u8]) -> Result<(), FrameError> {
        match compression {
            Compression::None => pw_frame::Uncompressed.decompress_into(compression, data, out),
            Compression::Zstd => {
                let n = self.decompressor.decompress_to_buffer(data, out).map_err(|e| FrameError::Decompress(e.to_string()))?;
                if n == out.len() { Ok(()) } else { Err(FrameError::WrongSize { got: n, expected: out.len() }) }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_refuses_wrong_sizes() {
        let mut z = Zstd::new(1).unwrap();
        let data: Vec<u8> = (0..10_000u32).map(|i| (i / 7) as u8).collect();
        let mut packed = Vec::new();
        z.compress_into(&data, &mut packed);
        assert!(packed.len() < data.len());
        let mut out = vec![0; data.len()];
        z.decompress_into(Compression::Zstd, &packed, &mut out).unwrap();
        assert_eq!(out, data);
        assert!(z.decompress_into(Compression::Zstd, &packed, &mut vec![0; data.len() + 1]).is_err());
        assert!(z.decompress_into(Compression::Zstd, &packed, &mut vec![0; data.len() - 1]).is_err());
        assert!(z.decompress_into(Compression::Zstd, b"not zstd", &mut [0; 4]).is_err());
        let mut raw = [0; 4];
        z.decompress_into(Compression::None, b"abcd", &mut raw).unwrap();
        assert_eq!(&raw, b"abcd");
        // The output buffer is reused, not reallocated, for a smaller input.
        let capacity = packed.capacity();
        z.compress_into(&data[..100], &mut packed);
        assert_eq!(packed.capacity(), capacity);
    }
}
