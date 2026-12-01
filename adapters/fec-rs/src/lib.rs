//! The transport's [`ErasureCoder`] on reed-solomon-simd: Leopard-RS over
//! GF(2^16), the encoding the VP schema names for frame symbols. The encoder
//! and decoder are kept and reset per frame, so their work buffers are reused.

use pw_transport::{ErasureCoder, FecError};
use reed_solomon_simd::{ReedSolomonDecoder, ReedSolomonEncoder};

#[derive(Default)]
pub struct ReedSolomon {
    encoder: Option<ReedSolomonEncoder>,
    decoder: Option<ReedSolomonDecoder>,
}

fn err(e: reed_solomon_simd::Error) -> FecError {
    FecError(e.to_string())
}

impl ErasureCoder for ReedSolomon {
    fn encode(&mut self, k: usize, r: usize, size: usize, sources: &[u8], repairs: &mut [u8]) -> Result<(), FecError> {
        let encoder = match &mut self.encoder {
            Some(e) => {
                e.reset(k, r, size).map_err(err)?;
                e
            }
            None => self.encoder.insert(ReedSolomonEncoder::new(k, r, size).map_err(err)?),
        };
        for shard in sources.chunks_exact(size).take(k) {
            encoder.add_original_shard(shard).map_err(err)?;
        }
        let result = encoder.encode().map_err(err)?;
        for (out, shard) in repairs.chunks_exact_mut(size).zip(result.recovery_iter()) {
            out.copy_from_slice(shard);
        }
        Ok(())
    }

    fn decode(
        &mut self,
        k: usize,
        r: usize,
        size: usize,
        sources: &mut [u8],
        present: &[bool],
        repairs: &[(usize, &[u8])],
    ) -> Result<(), FecError> {
        let decoder = match &mut self.decoder {
            Some(d) => {
                d.reset(k, r, size).map_err(err)?;
                d
            }
            None => self.decoder.insert(ReedSolomonDecoder::new(k, r, size).map_err(err)?),
        };
        for (i, shard) in sources.chunks_exact(size).enumerate().filter(|(i, _)| present[*i]) {
            decoder.add_original_shard(i, shard).map_err(err)?;
        }
        for &(i, shard) in repairs {
            decoder.add_recovery_shard(i, shard).map_err(err)?;
        }
        let result = decoder.decode().map_err(err)?;
        for (i, shard) in result.restored_original_iter() {
            sources[i * size..(i + 1) * size].copy_from_slice(shard);
        }
        Ok(())
    }
}
