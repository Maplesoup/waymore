//! The app protocol (AP) and viewer protocol (VP).
//!
//! The schema in `schema/*.proto` is the source of truth (decision 10,
//! `docs/design/schema-format.md`). The generated wire types stay private to
//! this crate: module cores and adapters use the idiomatic types in [`common`],
//! [`ap`] and [`vp`], which are validated on decode. Byte streams carry
//! messages length-delimited ([`Message::encode_delimited`], [`Deframer`]).
//!
//! Pure: no I/O. Bytes come in and go out as values.

pub mod ap;
pub mod common;
pub mod parts;
pub mod records;
#[cfg(test)]
mod tests_v0;
pub mod vp;
mod wire;

use bytes::{Buf, Bytes, BytesMut};

/// The protocol draft this crate speaks, carried in both Hellos. AP, VP and
/// `common` are versioned together; drafts of v0 count from 1 (0 means unset).
/// Draft 2 added shared buffers to AP, draft 3 a first cut of accessibility
/// trees, and draft 4 property-level tree changes, text runs, resync and
/// screen-reader subscription, draft 5 audio streams, and draft 6 the rest
/// of v0: child windows and popups, menus as data, the text field and caret,
/// scroll areas, pointer constraints, keys with shortcut keys and input-method
/// text, the theme and accessibility settings, the clipboard, activation
/// tokens, capabilities, the layout record, the control channel, alpha;
/// draft 7 the remaining accessibility tiers: per-character geometry on
/// request (with widths splices), focus moves as datagrams, announcements and
/// the system flag on host-made windows; draft 8 the tile cache (deltas that
/// refer to and keep content-addressed tiles, blank deltas, the viewer's
/// cache offered in its Hello); draft 9 windows' own app ids and cursors;
/// draft 10 popups that move (new placement rules for an open popup); draft
/// 11 GPU buffers (apps share GPU memory, read by the host on the GPU);
/// draft 12 control-only viewers (hostctl); draft 13 windows a viewer
/// can't show (throttled attachments); draft 14 device identity (pairing
/// codes, the local proof, device control requests); draft 15 the
/// capability broker on the control channel (grants, pending requests);
/// draft 16 a theme that follows the driving viewer's device (light or dark);
/// draft 17 the microphone (apps' microphone streams behind the capability,
/// the driving viewer asked to capture, its packets as datagrams); draft 18
/// the permission prompt (pending requests to system clients, their
/// decisions); draft 19 global shortcuts (session-wide, behind the
/// capability); draft 20 screen capture (a window the user picks in the
/// host's prompt, its pictures to the app); draft 21 the control channel for
/// apps (each command behind its capability); draft 22 assistive technology
/// as an app (watching every window's tree, acting on its nodes); draft 23
/// notifications (on the driving viewer's device, behind the capability);
/// draft 24 window status (what a window's work is doing: working, waiting
/// on the user, done, failed, with progress and a message); draft 25 grants
/// with a scope (the apps they reach, and for how long) and apps in control;
/// draft 26 grants for the program that asked (as the host knows it); draft
/// 27 the theme set by the desktop (apps behind the capability), a colour
/// scheme by freedesktop's names, and the desktop's own settings carried in it;
/// draft 28 the theme on the control channel (read, and set whole); draft 29
/// seats (a viewer that's another person has a seat of its own, its input
/// told apart from the others'); draft 30 the layout's screen (mirrors scale
/// the authority's) and a fullscreen window per workspace; draft 31
/// activation tokens minted on the control channel (for launches); draft 32
/// shared pictures for viewers on the host's machine (local VP); draft 33
/// drag and drop, run by the driving viewer's device; draft 34 window
/// states (fullscreen, maximized, minimized: asked by apps, decided by the
/// driving viewer, told with the size); draft 35 the driving viewer's scale,
/// told to apps with the size; draft 36 the system bell (rung by apps, rung
/// and flashed by viewers); draft 37 keyboard focus (the desktop's focus on
/// a viewer's window reaches its app, as input); draft 38 zero copy (apps'
/// whole-buffer commits, the host's copy counters, and apps' memory and GPU
/// buffers passed to local viewers that take them); draft 39 captures that
/// may end on the desktop instead (the prompt offers "something on the
/// desktop" to a portal backend serving apps outside the host); draft 40
/// viewers saying whether they decode lossy frames (the host keeps those that
/// don't lossless); draft 41 popups' rules numbered, so a placement by rules
/// since replaced is dropped instead of reaching the app; draft 42 non-visual
/// viewers (trees, input and audio, no pictures; apps' commits taken for them
/// at a display's pace); draft 43 the host's lost packets told to viewers,
/// whose browsers don't say what they lose (input copied to datagrams while
/// the path loses either way); draft 44 menu bars' choices (a viewer draws a
/// window's menu bar natively, and its choices reach the app); draft 45
/// windows' icons (pictures at up to 4 sizes, shown as each platform shows
/// a window's); draft 46 selection data too big for one message sent in
/// parts (viewers' answers, and the host's to apps on draft 46 or later);
/// draft 47 files' contents (a device offers a list of files, the host
/// pulls them in parts into the session when an app pastes them); draft 48
/// the other way (an app's copied files offered to viewers as a list, which
/// a device pulls from the host when one of its programs pastes them);
/// draft 49 apps' actions (offered by viewers where their platform offers a
/// program's, such as Windows' jump lists, and invoked from there); draft
/// 50 each seat's keyboard layout (another person's seat types by its own
/// device's layout).
pub const VERSION: u32 = 50;

/// The oldest draft an app may speak (libap 1.0.0's, frozen 2026-12-10).
/// Drafts since are additions an app opts into, so the host takes an app
/// speaking any draft from this to [`VERSION`] and welcomes it with the
/// draft it spoke. Viewers still speak [`VERSION`] exactly.
pub const OLDEST_APP_VERSION: u32 = 38;

/// The largest width or height of any window buffer or frame, in pixels: a
/// limit of the protocol, enforced where frames are decoded and where apps'
/// buffers and viewers' sizes come in.
pub const MAX_DIMENSION: u32 = 16384;

/// The schema's descriptor set (`google.protobuf.FileDescriptorSet`), for
/// tools that enumerate every message, such as the conformance suite.
pub const DESCRIPTORS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/descriptors.bin"));

/// Why bytes didn't decode to a valid message.
#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("malformed message: {0}")]
    Wire(#[from] prost::DecodeError),
    #[error("required field missing: {0}")]
    Missing(&'static str),
    #[error("invalid value: {0}")]
    Invalid(&'static str),
    #[error("message of {len} bytes exceeds the limit of {max}")]
    TooLarge { len: usize, max: usize },
}

/// A top-level message of one direction of a protocol.
pub trait Message: Sized {
    /// The largest encoding a peer may send (larger is a protocol error).
    const MAX_LEN: usize;

    /// Decodes one message (without its length prefix). `bytes` fields of the
    /// result are slices of `buf`.
    fn decode(buf: Bytes) -> Result<Self, DecodeError>;

    /// Encodes the message without a length prefix.
    fn encode(&self) -> Vec<u8>;

    /// Encodes the message (without a length prefix) into memory of the
    /// caller's: `f` gets the exact length and a writer that appends the
    /// encoding to a `BytesMut` (an arena's chunk, say). The wire form is
    /// built once.
    fn encode_sized<T>(&self, f: impl FnOnce(usize, &mut dyn FnMut(&mut BytesMut)) -> T) -> T;

    /// Encodes the message with its varint length prefix, for byte streams
    /// (in one pass: pixel payloads are copied once).
    fn encode_delimited(&self) -> Vec<u8>;

    /// Appends the length-delimited encoding to `out`, reusing its capacity:
    /// writers keep one buffer and allocate nothing per message.
    fn encode_delimited_into(&self, out: &mut Vec<u8>);
}

#[cfg(test)]
fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// Splits a byte stream into length-delimited messages. Feed it bytes as they
/// arrive; it hands out each complete message's bytes without copying them.
#[derive(Debug)]
pub struct Deframer {
    buf: BytesMut,
    max: usize,
}

impl Deframer {
    /// A deframer refusing messages longer than `max` bytes (a peer sending
    /// one is broken or hostile).
    pub fn new(max: usize) -> Self {
        Self { buf: BytesMut::new(), max }
    }

    /// For messages of type `M`.
    pub fn for_message<M: Message>() -> Self {
        Self::new(M::MAX_LEN)
    }

    /// Room to read into: `reserve` bytes at the end of the buffer.
    pub fn buffer(&mut self, reserve: usize) -> &mut BytesMut {
        self.buf.reserve(reserve);
        &mut self.buf
    }

    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    /// The next complete message's bytes, if one has arrived.
    pub fn next_message(&mut self) -> Result<Option<Bytes>, DecodeError> {
        let mut len: u64 = 0;
        let mut header = None;
        for (i, &b) in self.buf.iter().enumerate().take(10) {
            len |= u64::from(b & 0x7f) << (7 * i);
            if b & 0x80 == 0 {
                header = Some(i + 1);
                break;
            }
        }
        let Some(header) = header else {
            return if self.buf.len() >= 10 { Err(DecodeError::Invalid("length prefix")) } else { Ok(None) };
        };
        let len = usize::try_from(len).map_err(|_| DecodeError::Invalid("length prefix"))?;
        if len > self.max {
            return Err(DecodeError::TooLarge { len, max: self.max });
        }
        if self.buf.len() < header + len {
            return Ok(None);
        }
        self.buf.advance(header);
        Ok(Some(self.buf.split_to(len).freeze()))
    }

    /// Bytes buffered that don't yet form a message.
    pub fn pending(&self) -> usize {
        self.buf.len()
    }
}

/// A required sub-message, or the error naming it.
fn required<T>(v: Option<T>, field: &'static str) -> Result<T, DecodeError> {
    v.ok_or(DecodeError::Missing(field))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn deframer_splits_any_chunking(lens in prop::collection::vec(0usize..300, 1..20), cuts in prop::collection::vec(1usize..50, 1..40)) {
            let msgs: Vec<Vec<u8>> = lens.iter().enumerate().map(|(i, &n)| vec![i as u8; n]).collect();
            let mut stream = Vec::new();
            for m in &msgs {
                put_varint(&mut stream, m.len() as u64);
                stream.extend_from_slice(m);
            }
            let mut d = Deframer::new(1000);
            let (mut out, mut at, mut cut) = (Vec::new(), 0, cuts.iter().cycle());
            while at < stream.len() {
                let n = (*cut.next().unwrap()).min(stream.len() - at);
                d.push(&stream[at..at + n]);
                at += n;
                while let Some(m) = d.next_message().unwrap() {
                    out.push(m.to_vec());
                }
            }
            prop_assert_eq!(out, msgs);
            prop_assert_eq!(d.pending(), 0);
        }
    }

    #[test]
    fn deframer_refuses_oversized_messages() {
        let mut d = Deframer::new(4);
        d.push(&[5, 0, 0, 0, 0, 0]);
        assert!(matches!(d.next_message(), Err(DecodeError::TooLarge { len: 5, max: 4 })));
    }
}
