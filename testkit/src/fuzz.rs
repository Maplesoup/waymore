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
pub const TARGETS: &[(&str, Target)] =
    &[("messages", messages), ("deframer", deframer), ("a11y", a11y), ("frames", frames), ("handshake", handshake)];

/// The auth handshake (draft 14): a device (its key from the first bytes,
/// or none) sends whatever the rest decodes to, first, to a session that
/// admits only paired devices. Never a panic, and nothing is let in that
/// didn't bring the local proof or the one pending pairing code.
pub fn handshake(data: &[u8]) {
    use pw_session::{Effect, Event, Identity, Role, Session, ViewerId};
    const PROOF: [u8; 32] = [0x42; 32];
    let mut identity = Identity::new(Vec::new(), [9; 32], PROOF);
    let code = identity.new_code(Role::View, "", 0);
    let mut session = Session::new(pw_frame::Uncompressed).with_identity(identity);
    let viewer = ViewerId(1);
    let (key, rest) = match data.split_first() {
        Some((&flag, rest)) if flag % 2 == 1 && rest.len() >= 32 => {
            let mut key = [0u8; 32];
            key.copy_from_slice(&rest[..32]);
            (Some(key), &rest[32..])
        }
        Some((_, rest)) => (None, rest),
        None => (None, data),
    };
    session.handle(Event::ViewerConnected(viewer));
    session.handle(Event::ViewerDevice { viewer, key });
    let Ok(msg) = vp::ViewerMessage::decode(Bytes::copy_from_slice(rest)) else { return };
    let credentials = match &msg {
        vp::ViewerMessage::Hello { proof, code, .. } => Some((proof.clone(), code.clone())),
        _ => None,
    };
    let out = session.handle(Event::FromViewer(viewer, msg));
    let welcomed = out.iter().any(|e| matches!(e, Effect::ToViewer(v, vp::HostMessage::Welcome { .. }) if *v == viewer));
    if welcomed {
        let (proof, typed) = credentials.expect("only a Hello is welcomed");
        let normal = |c: &str| c.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_uppercase()).collect::<String>();
        assert!(key.is_some(), "a device with no certificate was let in");
        assert!(proof == PROOF || normal(&typed) == normal(&code), "let in without the proof or the code");
    }
}
