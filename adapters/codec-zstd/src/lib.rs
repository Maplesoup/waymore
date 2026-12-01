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

    fn compress(&mut self, data: &[u8]) -> Vec<u8> {
        self.compressor.compress(data).expect("zstd compression of an in-memory buffer can't fail")
    }
}

impl Decompressor for Zstd {
    fn decompress(&mut self, compression: Compression, data: &[u8], len: usize) -> Result<Vec<u8>, FrameError> {
        match compression {
            Compression::None => pw_frame::Uncompressed.decompress(compression, data, len),
            Compression::Zstd => {
                let out = self.decompressor.decompress(data, len).map_err(|e| FrameError::Decompress(e.to_string()))?;
                if out.len() == len { Ok(out) } else { Err(FrameError::WrongSize { got: out.len(), expected: len }) }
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
        let packed = z.compress(&data);
        assert!(packed.len() < data.len());
        assert_eq!(z.decompress(Compression::Zstd, &packed, data.len()).unwrap(), data);
        assert!(z.decompress(Compression::Zstd, &packed, data.len() + 1).is_err());
        assert!(z.decompress(Compression::Zstd, b"not zstd", 4).is_err());
        assert_eq!(z.decompress(Compression::None, b"abcd", 4).unwrap(), b"abcd");
    }
}
