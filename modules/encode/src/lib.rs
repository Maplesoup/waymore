//! Frame encoding for one window and one viewer: a keyframe first (and after
//! a size change), then deltas against the last frame sent (scroll zones and
//! changed rows, `pw_frame`). A delta that changes more than half the rows
//! goes out as a keyframe if that's smaller.
//!
//! Pure. Compression is a port ([`pw_frame::Compressor`]), passed in so the
//! frame path compiles to direct calls.

use bytes::Bytes;
use pw_frame::{Compressor, Pixels, plan_delta, row_hashes, write_delta};
use pw_proto::vp::{Delta, Update};

#[derive(Debug, Default)]
pub struct WindowEncoder {
    /// The last picture sent, and its row hashes.
    prev: Option<(Pixels, Vec<u64>)>,
    hashes: Vec<u64>,
    scratch: Vec<u8>,
}

impl WindowEncoder {
    /// Encodes `picture` against the last one sent, which it then becomes.
    pub fn encode<C: Compressor>(&mut self, picture: &Pixels, compressor: &mut C) -> Update {
        row_hashes(picture, self.prev.as_ref().map(|(p, h)| (p, h.as_slice())), &mut self.hashes);
        let height = picture.height() as usize;
        let reference = self.prev.as_ref().filter(|(p, _)| (p.width(), p.height()) == (picture.width(), picture.height()));
        let update = match reference {
            Some((prev, prev_hashes)) => {
                let plan = plan_delta(&self.hashes, prev_hashes);
                self.scratch.clear();
                write_delta(picture, prev, &plan, &mut self.scratch);
                let data = compressor.compress(&self.scratch);
                let key = (plan.changed_rows > height / 2).then(|| self.keyframe(picture, compressor));
                match key {
                    Some(key @ Update::Keyframe { .. }) if update_len(&key) < data.len() => key,
                    _ => Update::Delta(Delta {
                        zones: plan.zones,
                        rows: plan.rows,
                        compression: compressor.compression(),
                        data: Bytes::from(data),
                    }),
                }
            }
            None => self.keyframe(picture, compressor),
        };
        // The old hashes' allocation is reused for the next frame.
        if let Some((_, old)) = self.prev.replace((picture.clone(), std::mem::take(&mut self.hashes))) {
            self.hashes = old;
        }
        update
    }

    /// The next frame will be a keyframe.
    pub fn reset(&mut self) {
        self.prev = None;
    }

    fn keyframe<C: Compressor>(&mut self, picture: &Pixels, compressor: &mut C) -> Update {
        self.scratch.clear();
        picture.pack_into(&mut self.scratch);
        Update::Keyframe { compression: compressor.compression(), pixels: Bytes::from(compressor.compress(&self.scratch)) }
    }
}

fn update_len(update: &Update) -> usize {
    match update {
        Update::Keyframe { pixels, .. } => pixels.len(),
        Update::Delta(d) => d.data.len(),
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

    #[test]
    fn a_mostly_new_picture_goes_as_a_keyframe_when_smaller() {
        struct Rle;
        impl Compressor for Rle {
            fn compression(&self) -> pw_proto::vp::Compression {
                pw_proto::vp::Compression::None
            }
            // Stands in for real compression: a uniform buffer shrinks to one byte.
            fn compress(&mut self, data: &[u8]) -> Vec<u8> {
                if data.windows(2).all(|w| w[0] == w[1]) { vec![data.first().copied().unwrap_or(0)] } else { data.to_vec() }
            }
        }
        let mut enc = WindowEncoder::default();
        let rows: Vec<u8> = (0..40).collect();
        enc.encode(&picture(4, &rows), &mut Rle);
        assert!(matches!(enc.encode(&picture(4, &[9; 40]), &mut Rle), Update::Keyframe { .. }));
    }
}
