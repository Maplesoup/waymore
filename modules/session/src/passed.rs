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

// Passed buffers never wait for a slot: the commits that can be passed at once fit.
const _: () = assert!(HELD_BUFFERS < vp::PASSED_SLOTS as usize);

/// A commit naming buffers that isn't released yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Owe {
    /// The commit's number (`Window::commits`).
    commit: u64,
    /// A whole-buffer commit's buffer, released once the windows core no
    /// longer holds it and no viewer may be showing it; None: copied,
    /// released at once (after those before it). By commit, not buffer: an
    /// app's buffer may be a pool holding several pictures.
    buffer: Option<ap::BufferId>,
    /// Copied commits after it, released with it.
    more: u32,
}

/// Frames a viewer may have unacknowledged when it's sent a passed one:
/// with the window's held picture, the whole-buffer commits owed then fit
/// in HELD_BUFFERS, so an app that waits for FrameDone is never copied.
pub(crate) const PASSED_IN_FLIGHT: u64 = HELD_BUFFERS as u64 - 1;

/// Passed frames whose pictures a viewer may be using at once: at most
/// PASSED_IN_FLIGHT, since one is sent only while fewer are.
///
/// A viewer reads a passed memory buffer while it handles the frame naming
/// it, copying the frame's rows into its own picture, and acknowledges the
/// frame after; so the buffer is the app's again once that frame is
/// acknowledged. A GPU buffer it shows as it is, until it shows a later
/// frame of the window and acknowledges that; frames are numbered without
/// gaps, so until it acknowledges the frame after. (So with GPU buffers one
/// picture is shown and one in flight; with memory, two in flight.)
pub(crate) const SHOWING: usize = PASSED_IN_FLIGHT as usize;

/// A passed frame: its number, the commit it showed, and whether its
/// buffer is shown as it is (GPU) rather than read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Sent {
    seq: u64,
    commit: u64,
    gpu: bool,
}

impl Sent {
    /// The viewer, having acknowledged frame `acked`, may be using its picture.
    fn in_use(&self, acked: u64) -> bool {
        // Empty entries are frame 0 from memory, never in use.
        self.seq > acked || (self.gpu && self.seq == acked)
    }
}

/// The last passed frames sent a viewer for a window, each with the commit
/// it showed. A frame in use makes every later one in use too, so those in
/// use are the latest few, never more than SHOWING (above): a ring of
/// SHOWING holds them all.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Showing {
    /// Bound: SHOWING, fixed; the oldest is overwritten, never one still in use (see above).
    frames: [Sent; SHOWING],
    next: usize,
}

impl Showing {
    /// Frame `seq` showed commit `commit`, from a GPU buffer or memory.
    pub(crate) fn sent(&mut self, seq: u64, commit: u64, gpu: bool) {
        self.frames[self.next] = Sent { seq, commit, gpu };
        self.next = (self.next + 1) % SHOWING;
    }

    /// The viewer, having acknowledged frame `acked`, may be using commit `commit`'s picture.
    pub(crate) fn shows(&self, commit: u64, acked: u64) -> bool {
        self.frames.iter().any(|f| f.commit == commit && f.in_use(acked))
    }

    /// How many passed pictures the viewer may be using.
    pub(crate) fn count(&self, acked: u64) -> u64 {
        self.frames.iter().filter(|f| f.in_use(acked)).count() as u64
    }
}

/// A viewer's passed buffer for a window: the app's buffer it holds, the
/// last frame that named it, and whether it's a GPU buffer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PassedSlot {
    pub(crate) buffer: Option<ap::BufferId>,
    pub(crate) named: u64,
    pub(crate) gpu: bool,
}

impl PassedSlot {
    /// The viewer may still be using its buffer: the last frame naming it
    /// is in use (see [`SHOWING`]; an empty slot's is frame 0). With
    /// HELD_BUFFERS below PASSED_SLOTS, a slot not in use is always there.
    pub(crate) fn in_use(&self, acked: u64) -> bool {
        self.named > acked || (self.gpu && self.named == acked)
    }
}

/// Whether a window's held picture goes to its viewers as it is: every
/// viewer it's being sent to (greeted, not hidden) takes passed memory
/// buffers, for a picture in shared memory, or imports the GPU buffer's
/// format and layout, for one on the GPU.
pub(crate) fn passes_through<E, S: SharedMemory>(viewers: &BTreeMap<ViewerId, Viewer<E>>, memory: &S, window: &pw_windows::Window) -> bool {
    let Some(held) = &window.held else { return false };
    let takes: &dyn Fn(&vp::PassedBuffers) -> bool = match held.whole {
        Source::Shared { .. } => &|p| p.memory,
        Source::Gpu { buffer, .. } => match memory.gpu_layout(window.app, buffer) {
            Some((format, layout)) => &move |p| p.imports(format, layout),
            None => return false,
        },
        Source::Inline(_) => return false,
    };
    viewers
        .values()
        .filter(|v| v.greeted && !v.non_visual && !v.all_hidden && !v.hidden.contains(&window.id) && v.windows.contains_key(&window.id))
        .all(|v| takes(&v.passes))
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
        let shown = |commit| viewers.values().any(|v| v.windows.get(&id).is_some_and(|vw| vw.showing.shows(commit, vw.acked)));
        let mut n = 0;
        while let Some(front) = queue.front() {
            if front.buffer.is_some() && (held == Some(front.commit) || shown(front.commit)) {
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
