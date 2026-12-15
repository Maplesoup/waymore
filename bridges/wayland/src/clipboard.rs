//! The clipboard and the primary selection, between Wayland's data devices
//! and the host's broker (decision 27).
//!
//! - A client copies: its types are offered to the host (at most the
//!   protocol's 64, names it allows), sensitive if it says so the way
//!   password managers do (KDE's hint). The broker asks for types at once
//!   or when someone pastes; each is read from the client through a pipe on
//!   a thread of its own, up to the broker's limit, and answered.
//! - The session's selection changes (another app copied, or the driving
//!   viewer's device): it becomes the bridge's own selection on the seat. A
//!   client pasting asks the host; the answer is written to the client's
//!   pipe on a thread.
//! - X11 apps (through Smithay's X11 window manager) are the same party at
//!   the host as the Wayland clients: the broker never offers a selection
//!   back to the app that copied it, so the bridge joins the two itself.
//!   Whoever copied last owns each selection ([`Owner`]). An X11 app's copy
//!   is offered to the host and becomes the seat's selection; a Wayland
//!   client's, and the session's, the X selection (the window manager owns
//!   it). A paste of the other side's copy is read from it directly; of the
//!   session's, from the host.

use std::{
    io::{Read, Write},
    os::fd::OwnedFd,
};

use pw_libap::Selection;
use smithay::wayland::selection::SelectionTarget;

/// What KDE's clipboard (and password managers following it) marks a
/// secret with.
const SENSITIVE_HINT: &str = "x-kde-passwordManagerHint";
/// Pastes waiting on the host at once; more are answered empty.
pub const MAX_PASTES: usize = 64;
/// The most bytes read from a client for one type (the broker keeps no more).
pub const MAX_BYTES: usize = 16 << 20;

/// Who has a selection's copy: the session's (from another app or the
/// device), a Wayland client's, or an X11 app's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Owner {
    #[default]
    Session,
    Wayland,
    X11,
}

/// A selection's index into the bridge's owners.
pub fn index(target: SelectionTarget) -> usize {
    match target {
        SelectionTarget::Clipboard => 0,
        SelectionTarget::Primary => 1,
    }
}

/// The seat's selection for one of the session's (drags have none).
pub fn target(selection: Selection) -> Option<SelectionTarget> {
    match selection {
        Selection::Clipboard => Some(SelectionTarget::Clipboard),
        Selection::Primary => Some(SelectionTarget::Primary),
        Selection::Drag => None,
    }
}

pub fn selection(target: SelectionTarget) -> Selection {
    match target {
        SelectionTarget::Clipboard => Selection::Clipboard,
        SelectionTarget::Primary => Selection::Primary,
    }
}

/// The types of a client's offer the protocol can carry: named, at most
/// 256 bytes, each once, the first 64 (clients list their best first).
pub fn offerable(types: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in types {
        if !t.is_empty() && t.len() <= pw_proto::records::MAX_NAME && !out.contains(&t) && t != SENSITIVE_HINT {
            out.push(t);
        }
    }
    out.truncate(pw_proto::records::MAX_CLIPBOARD_TYPES);
    out
}

pub fn sensitive(types: &[String]) -> bool {
    types.iter().any(|t| t == SENSITIVE_HINT)
}

/// Reads what a client writes into `pipe` until it closes it (at most
/// `MAX_BYTES`; past that, nothing: a cut copy would paste wrong).
pub fn read_all(pipe: impl Read) -> Option<Vec<u8>> {
    let mut data = Vec::new();
    pipe.take(MAX_BYTES as u64 + 1).read_to_end(&mut data).ok()?;
    (data.len() <= MAX_BYTES).then_some(data)
}

/// Writes a paste to a client's pipe on a thread (the client may read
/// slowly), then closes it.
pub fn write_in_background(fd: OwnedFd, data: Option<Vec<u8>>) {
    let Some(data) = data else { return };
    let spawned = std::thread::Builder::new().name("paste".into()).spawn(move || {
        let mut pipe = std::fs::File::from(fd);
        if let Err(e) = pipe.write_all(&data) {
            tracing::debug!(error = %e, "a client stopped reading a paste");
        }
    });
    if let Err(e) = spawned {
        tracing::warn!(error = %e, "no thread for a paste");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offers_keep_within_the_protocol_and_secrets_say_so() {
        let mut types: Vec<String> = (0..100).map(|i| format!("type/{i}")).collect();
        types.insert(1, "type/0".into());
        types.insert(2, "x".repeat(300));
        types.insert(3, String::new());
        let out = offerable(types);
        assert_eq!(out.len(), 64);
        assert_eq!(&out[..2], ["type/0", "type/1"], "duplicates, long and empty names go");
        let secret = vec!["text/plain".to_string(), SENSITIVE_HINT.to_string()];
        assert!(sensitive(&secret));
        assert_eq!(offerable(secret), ["text/plain"], "the hint itself isn't offered");
    }

    #[test]
    fn reads_stop_at_the_limit() {
        assert_eq!(read_all(&b"hello"[..]), Some(b"hello".to_vec()));
        assert_eq!(read_all(&vec![0; MAX_BYTES + 1][..]), None);
    }
}
