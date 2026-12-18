//! Selection data too big for one message, in parts (draft 46;
//! docs/design/file-transfer.md): the sender cuts it ([`split`]) into
//! `ClipboardPart`s and a last message; the receiver joins them
//! ([`Joiner`]).

use bytes::{Bytes, BytesMut};

use crate::records::{CLIPBOARD_PART, MAX_CLIPBOARD_JOINED, MAX_CLIPBOARD_JOINING};

/// `data` as leading parts of at most [`CLIPBOARD_PART`] bytes and a last
/// piece (empty if the data was), without copying.
pub fn split(data: &Bytes) -> (impl Iterator<Item = Bytes> + '_, Bytes) {
    let leading = data.len().saturating_sub(1) / CLIPBOARD_PART * CLIPBOARD_PART;
    let parts = (0..leading).step_by(CLIPBOARD_PART).map(move |at| data.slice(at..at + CLIPBOARD_PART));
    (parts, data.slice(leading..))
}

/// Answers arriving in parts, joined by request number.
#[derive(Debug, Default)]
pub struct Joiner {
    /// Each answer's parts so far (None: past [`MAX_CLIPBOARD_JOINED`], so
    /// missing). Bound: [`MAX_CLIPBOARD_JOINING`] answers; past it the
    /// oldest is dropped (its answer then has only its last piece, which
    /// the reader can't tell from whole: a peer sending 64 answers at once
    /// is broken).
    joining: Vec<(u32, Option<BytesMut>)>,
}

impl Joiner {
    /// A leading part of `request`'s answer.
    pub fn part(&mut self, request: u32, data: &[u8]) {
        let at = match self.joining.iter().position(|j| j.0 == request) {
            Some(at) => at,
            None => {
                if self.joining.len() == MAX_CLIPBOARD_JOINING {
                    self.joining.remove(0);
                }
                self.joining.push((request, Some(BytesMut::new())));
                self.joining.len() - 1
            }
        };
        let joined = &mut self.joining[at].1;
        if joined.as_ref().is_some_and(|j| j.len() + data.len() > MAX_CLIPBOARD_JOINED) {
            *joined = None;
        }
        if let Some(j) = joined {
            j.extend_from_slice(data);
        }
    }

    /// `request`'s whole answer, given its last message's data: that alone
    /// if no parts came; None if it's missing or the parts were too many.
    pub fn last(&mut self, request: u32, last: Option<Bytes>) -> Option<Bytes> {
        let Some(at) = self.joining.iter().position(|j| j.0 == request) else { return last };
        let (_, joined) = self.joining.remove(at);
        let (mut joined, last) = (joined?, last?);
        if joined.len() + last.len() > MAX_CLIPBOARD_JOINED {
            return None;
        }
        joined.extend_from_slice(&last);
        Some(joined.freeze())
    }

    /// Answers being joined now.
    pub fn len(&self) -> usize {
        self.joining.len()
    }

    pub fn is_empty(&self) -> bool {
        self.joining.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn whole(data: &Bytes) -> Vec<u8> {
        let (parts, last) = split(data);
        let mut joiner = Joiner::default();
        for p in parts {
            assert!(!p.is_empty() && p.len() <= CLIPBOARD_PART);
            joiner.part(7, &p);
        }
        joiner.last(7, Some(last)).unwrap().to_vec()
    }

    #[test]
    fn data_is_cut_only_past_a_part() {
        for len in [0, 1, CLIPBOARD_PART - 1, CLIPBOARD_PART, CLIPBOARD_PART + 1, 3 * CLIPBOARD_PART] {
            let data = Bytes::from(vec![9; len]);
            let (parts, last) = split(&data);
            let parts = parts.count();
            assert_eq!(parts, len.saturating_sub(1) / CLIPBOARD_PART, "{len}");
            assert!(last.len() <= CLIPBOARD_PART && (len == 0 || !last.is_empty()), "{len}");
        }
    }

    #[test]
    fn an_answer_past_the_limit_is_missing_and_others_unharmed() {
        let mut joiner = Joiner::default();
        let part = vec![1; CLIPBOARD_PART];
        for _ in 0..MAX_CLIPBOARD_JOINED / CLIPBOARD_PART {
            joiner.part(1, &part);
        }
        joiner.part(2, b"ok ");
        assert_eq!(joiner.last(1, Some(Bytes::from_static(b"x"))), None, "one byte past");
        assert_eq!(joiner.last(2, Some(Bytes::from_static(b"fine"))).as_deref(), Some(b"ok fine".as_slice()));
        assert!(joiner.is_empty());
        // A missing last message drops its parts.
        joiner.part(3, b"abc");
        assert_eq!(joiner.last(3, None), None);
        assert!(joiner.is_empty());
    }

    #[test]
    fn answers_joining_at_once_are_bounded() {
        let mut joiner = Joiner::default();
        for r in 0..(MAX_CLIPBOARD_JOINING as u32 + 10) {
            joiner.part(r, b"p");
        }
        assert_eq!(joiner.len(), MAX_CLIPBOARD_JOINING);
        assert_eq!(joiner.last(0, Some(Bytes::from_static(b"l"))).as_deref(), Some(b"l".as_slice()), "the oldest dropped");
        let newest = MAX_CLIPBOARD_JOINING as u32 + 9;
        assert_eq!(joiner.last(newest, Some(Bytes::from_static(b"l"))).as_deref(), Some(b"pl".as_slice()));
    }

    proptest! {
        #[test]
        fn cut_then_joined_is_the_data(len in 0usize..(4 * CLIPBOARD_PART + 3), seed: u8) {
            let data = Bytes::from((0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect::<Vec<_>>());
            prop_assert_eq!(whole(&data), data.to_vec());
        }
    }
}
