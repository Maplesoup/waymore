//! Decoded frames handed to a consumer that may be slower than decoding (the
//! UI thread, or the headless row check). Only the newest frame per window
//! waits: a consumer that falls behind skips frames instead of working through
//! a backlog, as the host's frame slot does for the encoder. Decoding itself
//! can't skip (each delta builds on the previous frame), but drawing can.

use std::{collections::HashMap, sync::Mutex};

use spike_proto::WindowId;

/// The newest decoded frame of a window, not yet taken.
#[derive(Debug, PartialEq)]
pub struct PendingFrame {
    pub width: u32,
    pub height: u32,
    /// Tightly packed BGRX.
    pub bgrx: Vec<u8>,
    /// The last input the host had applied when the frame was committed.
    pub input_seq: u64,
    /// How far the content scrolled up since the frame the consumer last took,
    /// if known: skipped frames' shifts add up.
    pub shift: Option<i32>,
}

impl PendingFrame {
    /// Replaces this (untaken) frame with a newer one, folding in its scroll.
    fn absorb(&mut self, width: u32, height: u32, bgrx: &[u8], input_seq: u64, shift: Option<i32>) {
        self.shift = match (self.shift, shift) {
            (Some(a), Some(b)) if (width, height) == (self.width, self.height) => Some(a + b),
            _ => None,
        };
        self.width = width;
        self.height = height;
        self.bgrx.clear();
        self.bgrx.extend_from_slice(bgrx);
        self.input_seq = input_seq;
    }
}

#[derive(Default)]
pub struct LatestFrames(Mutex<HashMap<WindowId, PendingFrame>>);

impl LatestFrames {
    /// Offers a decoded frame. Returns true when nothing was waiting for this
    /// window, so the consumer needs waking; otherwise the waiting frame is
    /// replaced and the consumer, already woken, will take this one instead.
    pub fn put(&self, id: WindowId, width: u32, height: u32, bgrx: &[u8], input_seq: u64, shift: Option<i32>) -> bool {
        let mut frames = self.0.lock().unwrap();
        match frames.get_mut(&id) {
            Some(waiting) => {
                waiting.absorb(width, height, bgrx, input_seq, shift);
                false
            }
            None => {
                frames.insert(id, PendingFrame { width, height, bgrx: bgrx.to_vec(), input_seq, shift });
                true
            }
        }
    }

    /// Takes the window's newest frame, if one is waiting.
    pub fn take(&self, id: WindowId) -> Option<PendingFrame> {
        self.0.lock().unwrap().remove(&id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slow_consumer_gets_the_newest_frame_with_the_scroll_it_missed() {
        let frames = LatestFrames::default();
        assert!(frames.put(1, 2, 1, &[1; 8], 10, Some(3)));
        assert!(!frames.put(1, 2, 1, &[2; 8], 11, Some(-1)));
        assert!(!frames.put(1, 2, 1, &[3; 8], 12, Some(5)));
        assert_eq!(frames.take(1), Some(PendingFrame { width: 2, height: 1, bgrx: vec![3; 8], input_seq: 12, shift: Some(7) }));
        assert_eq!(frames.take(1), None);
        // Taken, so the next frame wakes the consumer again.
        assert!(frames.put(1, 2, 1, &[4; 8], 13, Some(1)));
    }

    #[test]
    fn an_unknown_shift_or_a_resize_makes_the_total_unknown() {
        let frames = LatestFrames::default();
        frames.put(1, 2, 1, &[0; 8], 1, Some(3));
        frames.put(1, 2, 1, &[0; 8], 2, None);
        frames.put(1, 2, 1, &[0; 8], 3, Some(2));
        assert_eq!(frames.take(1).unwrap().shift, None);
        frames.put(1, 2, 1, &[0; 8], 4, Some(3));
        frames.put(1, 1, 2, &[0; 8], 5, Some(2));
        assert_eq!(frames.take(1).unwrap().shift, None);
    }

    #[test]
    fn windows_wait_independently() {
        let frames = LatestFrames::default();
        assert!(frames.put(1, 1, 1, &[0; 4], 1, Some(0)));
        assert!(frames.put(2, 1, 1, &[0; 4], 1, Some(0)));
        assert!(frames.take(1).is_some());
        assert!(frames.take(2).is_some());
    }
}
