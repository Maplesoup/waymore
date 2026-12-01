//! Fuzz targets for everything that parses what a peer sends (Stage 1
//! gate). cargo-fuzz runs them from `fuzz/` (nightly); `tests/fuzz_smoke.rs`
//! runs the same bodies on stable over seeded random and mutated inputs, so
//! CI exercises them either way. None may panic, whatever the bytes.

use bytes::Bytes;
use pw_proto::{Deframer, Message, ap, vp};

/// Every top-level message a peer can send, decoded (and re-encoded, which
/// must decode to the same message).
pub fn messages(data: &[u8]) {
    fn round<M: Message + PartialEq + std::fmt::Debug>(data: &[u8]) {
        if let Ok(m) = M::decode(Bytes::copy_from_slice(data)) {
            let again = M::decode(Bytes::from(m.encode())).expect("what we encode decodes");
            assert_eq!(again, m, "a message changed through encoding");
        }
    }
    round::<ap::AppMessage>(data);
    round::<ap::HostMessage>(data);
    round::<vp::ViewerMessage>(data);
    round::<vp::HostMessage>(data);
    round::<vp::ViewerDatagram>(data);
    let _ = vp::HostDatagram::decode(Bytes::copy_from_slice(data));
    let _ = vp::TransportFeedback::decode(Bytes::copy_from_slice(data));
}

/// A byte stream cut anywhere, through the deframer.
pub fn deframer(data: &[u8]) {
    let mut d = Deframer::new(1 << 16);
    for chunk in data.chunks(data.first().map_or(1, |&b| usize::from(b % 17) + 1)) {
        d.push(chunk);
        while let Ok(Some(m)) = d.next_message() {
            messages(&m);
        }
    }
}

/// An app's accessibility tree changes, applied to a mirror: refused or
/// applied, never a panic, and a mirror that took a change still holds up.
pub fn a11y(data: &[u8]) {
    let mut tree = pw_a11y::Tree::default();
    for part in data.split(|&b| b == 0xff) {
        if let Ok(ap::AppMessage::A11yUpdate { update, .. }) = ap::AppMessage::decode(Bytes::copy_from_slice(part)) {
            let _ = tree.apply(&update);
            let mut copy = pw_a11y::Tree::default();
            copy.apply(&tree.snapshot()).expect("a mirror's own snapshot applies");
        }
    }
}

/// Frames as a host would send them, applied by the viewer core: errors,
/// never panics.
pub fn frames(data: &[u8]) {
    let mut v = pw_viewer_sdk::Viewer::new(pw_frame::Uncompressed);
    let _ = v.handle(vp::HostMessage::Welcome { version: pw_proto::VERSION });
    let _ = v.handle(vp::HostMessage::WindowAdded(vp::AddedWindow { window: 1, width: 64, height: 64, ..Default::default() }));
    for part in data.split(|&b| b == 0xff) {
        if let Ok(msg) = vp::HostMessage::decode(Bytes::copy_from_slice(part)) {
            let _ = v.handle(msg);
        }
    }
}

/// A fuzz target's body.
pub type Target = fn(&[u8]);

/// Every target, by name.
pub const TARGETS: &[(&str, Target)] = &[("messages", messages), ("deframer", deframer), ("a11y", a11y), ("frames", frames)];
