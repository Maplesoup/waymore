//! Apps' buffers passed through to local viewers (draft 38;
//! `docs/design/zero-copy.md`): which commits are still owed a
//! `CommitCopied`, when they're released, and which windows pass their
//! held pictures to viewers as they are.

use std::collections::VecDeque;

use pw_proto::ap::Source;

use super::*;

/// Whole-buffer commits a window may have unreleased at once (bounded
/// state): the one shown, one in flight to viewers, one waiting. One more is
/// taken in at once, so it's released with the commits before it.
pub const HELD_BUFFERS: usize = 3;

/// A commit naming buffers that isn't released yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Owe {
    /// The commit's number (`Window::commits`).
    commit: u64,
    /// A whole-buffer commit's buffer, released once the windows core no
    /// longer holds it and no viewer uses it; None: copied, released at once
    /// (after those before it).
    buffer: Option<ap::BufferId>,
    /// Copied commits after it, released with it.
    more: u32,
}

/// A viewer's passed buffer for a window: the app's buffer it holds, and
/// the last frame that named it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PassedSlot {
    pub(crate) buffer: Option<ap::BufferId>,
    pub(crate) named: u64,
}

impl PassedSlot {
    /// The viewer may still be using its buffer: the frame naming it is at
    /// or after the viewer's latest acknowledgement.
    pub(crate) fn in_use(&self, acked: u64) -> bool {
        self.buffer.is_some() && self.named > 0 && self.named >= acked
    }
}

/// Whether a window's held picture goes to its viewers as it is: it's
/// shared memory, and every viewer it's being sent to (greeted, not hidden)
/// takes passed memory buffers.
pub(crate) fn passes_through<E>(viewers: &BTreeMap<ViewerId, Viewer<E>>, window: &pw_windows::Window) -> bool {
    let Some(held) = &window.held else { return false };
    matches!(held.whole, Source::Shared { .. })
        && viewers
            .values()
            .filter(|v| v.greeted && !v.all_hidden && !v.hidden.contains(&window.id) && v.windows.contains_key(&window.id))
            .all(|v| v.passes)
}

impl<C: Compressor, S: SharedMemory, A: AudioCodec, V: VideoCodec> Session<C, S, A, V> {
    /// Records a commit naming buffers: `buffer` for a whole-buffer one
    /// still held, None for one copied.
    pub(crate) fn owe(&mut self, id: WindowId, commit: u64, buffer: Option<ap::BufferId>) {
        let owed = self.owed.entry(id).or_default();
        match (buffer, owed.back_mut()) {
            (None, Some(back)) => back.more += 1,
            _ => owed.push_back(Owe { commit, buffer, more: 0 }),
        }
    }

    /// Whole-buffer commits the window hasn't released.
    pub(crate) fn whole_owed(&self, id: WindowId) -> usize {
        self.owed.get(&id).map_or(0, |o| o.iter().filter(|o| o.buffer.is_some()).count())
    }

    /// Releases what the window can, oldest first: a `CommitCopied` each.
    pub(crate) fn release(&mut self, id: WindowId, out: &mut Vec<Effect>) {
        let Self { owed, viewers, windows, .. } = self;
        let Some(queue) = owed.get_mut(&id) else { return };
        let Some(window) = windows.get(id) else {
            owed.remove(&id);
            return;
        };
        let held = window.held.as_ref().map(|h| h.commit);
        let in_use = |buffer| {
            viewers
                .values()
                .any(|v| v.windows.get(&id).is_some_and(|vw| vw.passed.iter().any(|s| s.buffer == Some(buffer) && s.in_use(vw.acked))))
        };
        let mut n = 0;
        while let Some(front) = queue.front() {
            if front.buffer.is_some_and(|b| held == Some(front.commit) || in_use(b)) {
                break;
            }
            n += 1 + front.more;
            queue.pop_front();
        }
        if queue.is_empty() {
            owed.remove(&id);
        }
        for _ in 0..n {
            out.push(Effect::ToApp(window.app, ap::HostMessage::CommitCopied { window: window.local }));
        }
    }

    /// Releases every window that can (a viewer went, or let go of buffers).
    pub(crate) fn release_all(&mut self, out: &mut Vec<Effect>) {
        let ids: Vec<WindowId> = self.owed.keys().copied().collect();
        for id in ids {
            self.release(id, out);
        }
    }

    /// The window is going: how many commits it owed (released uncopied).
    pub(crate) fn forgive(&mut self, id: WindowId) -> u32 {
        self.owed.remove(&id).map_or(0, |o: VecDeque<Owe>| o.iter().map(|o| 1 + o.more).sum())
    }

    /// The app removed `buffer`: viewers holding it as a passed buffer are
    /// told it's gone.
    pub(crate) fn unpass(&mut self, app: AppId, buffer: ap::BufferId, out: &mut Vec<Effect>) {
        let Self { viewers, windows, .. } = self;
        for (&viewer, state) in viewers.iter_mut() {
            for (&id, vw) in state.windows.iter_mut() {
                if windows.get(id).is_none_or(|w| w.app != app) {
                    continue;
                }
                for (slot, s) in vw.passed.iter_mut().enumerate() {
                    if s.buffer == Some(buffer) {
                        *s = PassedSlot::default();
                        out.push(Effect::ToViewer(viewer, vp::HostMessage::PassedBufferGone { window: id, slot: slot as u32 }));
                    }
                }
            }
        }
    }
}
