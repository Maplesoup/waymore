//! Frames over a lossy path (the spike's fast path, findings 2 and 10–21).
//!
//! The host's [`FrameSender`] sends each frame either on its window's
//! reliable stream or, up to [`MAX_FEC_FRAME`], as datagrams: k source
//! symbols and r Reed-Solomon repair symbols, any k of which rebuild it, with
//! r sized from the path's measured loss so a lost packet costs nothing
//! instead of a resend round trip. Repairs follow their sources by
//! [`REPAIR_DELAY_US`]. A frame the viewer can't rebuild it NACKs, and the
//! sender resends it on the stream; one never acknowledged at all is resent
//! after two round trips. When loss climbs past [`MAX_FEC_LOSS`] the path is
//! congested, not lossy, and frames go back to the stream until it falls
//! below [`RESUME_FEC_LOSS`] (finding 12).
//!
//! The viewer's [`FrameReceiver`] rebuilds frames from symbols, delivers
//! every frame once and in sequence whichever way it came, NACKs frames that
//! are proven lost or stuck, and reports each frame's train so the sender can
//! measure the path's delivery rate ([`TrainRate`]).
//!
//! Sans-IO, like quinn-proto: time comes in as microseconds and the path's
//! state as [`PathStats`]; datagrams and stream pieces leave through
//! [`FrameSender::poll`] at their send times (paced at the measured rate). The erasure code is a port ([`ErasureCoder`]);
//! [`XorParity`] is a test coder that recovers one lost symbol.
//!
//! [`RepeatPolicy`] says when input's and focus moves' datagram copies are
//! worth sending: only while the path has lately lost packets.

mod fec;
mod rate;
mod receiver;
mod repeat;
mod sender;

pub use fec::{Assembler, FRAMES_AHEAD, INITIAL_LOSS, LOSS_FLOOR, LossEstimate, MAX_FEC_LOSS, RESUME_FEC_LOSS, repair_count};
pub use rate::{INFLIGHT_GAIN, PACING_GAIN, TrainRate};
pub use receiver::{FrameReceiver, REORDER_GRACE_US, ReceiverLimits, ReceiverStats, STUCK_AFTER_US, TICK_US};
pub use repeat::{LossTeller, REPEAT_AFTER_LOSS_US, RepeatPolicy, TELL_LOSS_EVERY_US};
pub use sender::{FrameSender, LATE_FRAMES, LATE_US, Outbound, PathStats, STREAM_CHUNK, SenderConfig, SenderStats, StreamWrite};

/// Largest frame sent as datagrams; bigger ones go on the stream, where FEC
/// would cost more than it saves.
pub const MAX_FEC_FRAME: usize = 256 << 10;
/// Room for a symbol's own fields inside a datagram (`HostDatagram` with a
/// `FrameSymbol`, all fields at their widest).
pub const SYMBOL_OVERHEAD: usize = 56;
/// Repair symbols leave this long after their frame's sources.
pub const REPAIR_DELAY_US: u64 = 4_000;

#[derive(Debug, thiserror::Error)]
#[error("erasure code: {0}")]
pub struct FecError(pub String);

/// An erasure code over equal symbols of `size` bytes (even).
pub trait ErasureCoder {
    /// Computes `r` repair symbols (`repairs`, r × size bytes) from `k`
    /// source symbols (`sources`, k × size bytes).
    fn encode(&mut self, k: usize, r: usize, size: usize, sources: &[u8], repairs: &mut [u8]) -> Result<(), FecError>;
    /// Restores the source symbols not marked `present` in `sources` (k ×
    /// size bytes), in place, from the present ones and `repairs` (repair
    /// index, data). Fails if they can't be.
    fn decode(
        &mut self,
        k: usize,
        r: usize,
        size: usize,
        sources: &mut [u8],
        present: &[bool],
        repairs: &[(usize, &[u8])],
    ) -> Result<(), FecError>;
}

/// Every repair symbol is the XOR of all sources: recovers one missing
/// source symbol, whatever r. For tests and simulations.
#[derive(Clone, Copy, Debug, Default)]
pub struct XorParity;

impl ErasureCoder for XorParity {
    fn encode(&mut self, k: usize, r: usize, size: usize, sources: &[u8], repairs: &mut [u8]) -> Result<(), FecError> {
        let mut parity = vec![0u8; size];
        for s in sources.chunks_exact(size).take(k) {
            parity.iter_mut().zip(s).for_each(|(p, b)| *p ^= b);
        }
        for repair in repairs.chunks_exact_mut(size).take(r) {
            repair.copy_from_slice(&parity);
        }
        Ok(())
    }

    fn decode(
        &mut self,
        k: usize,
        _: usize,
        size: usize,
        sources: &mut [u8],
        present: &[bool],
        repairs: &[(usize, &[u8])],
    ) -> Result<(), FecError> {
        let missing: Vec<usize> = (0..k).filter(|&i| !present[i]).collect();
        match (&missing[..], repairs.first()) {
            ([], _) => Ok(()),
            ([m], Some((_, parity))) => {
                let mut restored = parity.to_vec();
                for (_, s) in sources.chunks_exact(size).enumerate().filter(|&(i, _)| i != *m) {
                    restored.iter_mut().zip(s).for_each(|(p, b)| *p ^= b);
                }
                sources[m * size..(m + 1) * size].copy_from_slice(&restored);
                Ok(())
            }
            _ => Err(FecError(format!("XOR parity can't restore {} symbols", missing.len()))),
        }
    }
}

#[cfg(test)]
mod tests;
