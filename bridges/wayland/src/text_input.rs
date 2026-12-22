//! A minimal text-input-v3 server: where each app's text caret is (its
//! cursor rectangle), so viewers can draw predicted keystrokes there
//! (decision 21), and the text the viewer's device composed (decision 23:
//! a dead key's é, an input method's commits and preedit), sent to the
//! focused client as the input method's. (Ported from the spike.) Each
//! text input is made for a seat, and follows that seat's keyboard: the
//! bridge's own (0) or a seat of another person's (draft 29), numbered by
//! the bridge (`Bridge::seat_key`); carets are told for the bridge's own.
//!
//! Smithay has text-input-v3, but it only forwards the cursor rectangle to an
//! input-method popup and gives the compositor no way to read it (see
//! docs/upstream.md).

use smithay::{
    reexports::{
        wayland_protocols::wp::text_input::zv3::server::zwp_text_input_v3::{self, ZwpTextInputV3},
        wayland_server::{Resource, protocol::wl_surface::WlSurface},
    },
    utils::{Logical, Rectangle},
};

/// What a text-input commit changed for the focused surface.
pub enum CaretChange {
    /// The caret, in surface-local logical pixels.
    Moved(Rectangle<i32, Logical>),
    /// Text input was disabled (or the surface lost focus).
    Gone,
}

#[derive(Default)]
struct Pending {
    enable: Option<bool>,
    rect: Option<Rectangle<i32, Logical>>,
    surrounding: Option<(String, u32)>,
}

struct Instance {
    object: ZwpTextInputV3,
    /// The seat it was made for (`Bridge::seat_key`).
    seat: usize,
    pending: Pending,
    enabled: bool,
    /// Commits received; `done` echoes it, as the protocol asks.
    commits: u32,
    /// The text around the caret the client last said, and the caret's byte
    /// offset in it (Bound: the protocol's 4,000 bytes, as wl_display's
    /// messages; replaced at each commit that sets it).
    surrounding: Option<(String, u32)>,
}

pub struct TextInputs {
    /// Clients' text inputs (Bound: one per object clients make, as any
    /// Wayland object; gone with it).
    instances: Vec<Instance>,
    /// Each seat's keyboard focus, which its text inputs follow (Bound:
    /// the seats, set at construction; a seat past them has none).
    focus: Vec<Option<WlSurface>>,
}

impl TextInputs {
    /// For `seats` seats: the bridge's own (0) and others'.
    pub fn new(seats: usize) -> Self {
        TextInputs { instances: Vec::new(), focus: vec![None; seats] }
    }

    /// The bridge's own seat's focus (its caret's surface).
    pub fn focus(&self) -> Option<&WlSurface> {
        self.focus[0].as_ref()
    }

    pub fn add(&mut self, object: ZwpTextInputV3, seat: usize) {
        let focus = self.focus.get(seat).and_then(Option::as_ref);
        tracing::debug!(seat, focused = focus.is_some(), "text-input created");
        if let Some(focus) = focus
            && object.id().same_client_as(&focus.id())
        {
            object.enter(focus);
        }
        self.instances.push(Instance { object, seat, pending: Pending::default(), enabled: false, commits: 0, surrounding: None });
    }

    pub fn remove(&mut self, object: &ZwpTextInputV3) {
        self.instances.retain(|i| i.object != *object);
    }

    /// Follows a seat's keyboard focus: leave the old surface's client,
    /// enter the new one's.
    pub fn set_focus(&mut self, seat: usize, focus: Option<&WlSurface>) {
        let Some(current) = self.focus.get(seat) else { return };
        if current.as_ref() == focus {
            return;
        }
        let old = current.clone();
        for instance in self.instances.iter_mut().filter(|i| i.seat == seat) {
            if let Some(old) = &old
                && instance.object.id().same_client_as(&old.id())
            {
                instance.object.leave(old);
                instance.enabled = false;
            }
            if let Some(new) = focus
                && instance.object.id().same_client_as(&new.id())
            {
                instance.object.enter(new);
            }
        }
        self.focus[seat] = focus.cloned();
    }

    /// Whether `surface`'s client has a seat's keyboard focus and text
    /// input enabled on it, so it takes text as an input method's.
    pub fn enabled_on(&self, seat: usize, surface: &WlSurface) -> bool {
        let focus = self.focus.get(seat).and_then(Option::as_ref);
        focus.is_some_and(|f| f.id().same_client_as(&surface.id())) && self.enabled(seat).next().is_some()
    }

    /// The text inputs a seat's focused client enabled.
    fn enabled(&self, seat: usize) -> impl Iterator<Item = &Instance> {
        let focus = self.focus.get(seat).and_then(Option::as_ref);
        self.instances.iter().filter(move |i| i.seat == seat && i.enabled && focus.is_some_and(|f| i.object.id().same_client_as(&f.id())))
    }

    /// Whether every client text input a seat's commit would reach knows
    /// its surrounding text, so a commit's deletions (in characters) can be
    /// told it in its bytes.
    pub fn knows_surrounding(&self, seat: usize) -> bool {
        let mut enabled = self.enabled(seat).peekable();
        enabled.peek().is_some() && enabled.all(|i| i.surrounding.is_some())
    }

    /// `text` committed at a seat's caret, replacing any preedit, as the
    /// input method's, `before` and `after` characters around the caret
    /// deleted first (each client's surrounding text gives their bytes; a
    /// client that sent none deletes nothing: see `knows_surrounding`).
    /// Whether a client took it.
    pub fn commit(&self, seat: usize, text: &str, before: u32, after: u32) -> bool {
        let mut sent = false;
        for i in self.enabled(seat) {
            i.object.preedit_string(None, 0, 0);
            if let Some((around, cursor)) = i.surrounding.as_ref().filter(|_| before > 0 || after > 0) {
                let at = (*cursor as usize).min(around.len());
                let at = (0..=at).rev().find(|&b| around.is_char_boundary(b)).unwrap_or(0);
                let bytes =
                    |chars: &mut dyn Iterator<Item = char>, n: u32| chars.take(n as usize).map(char::len_utf8).sum::<usize>() as u32;
                let (b, a) = (bytes(&mut around[..at].chars().rev(), before), bytes(&mut around[at..].chars(), after));
                i.object.delete_surrounding_text(b, a);
            }
            i.object.commit_string(Some(text.to_string()));
            i.object.done(i.commits);
            sent = true;
        }
        sent
    }

    /// Text being composed, shown at the caret with the cursor `cursor`
    /// scalar values into it (empty: none). Whether a client took it.
    pub fn preedit(&self, seat: usize, text: &str, cursor: u32) -> bool {
        // text-input-v3 counts bytes.
        let at = text.char_indices().nth(cursor as usize).map_or(text.len(), |(i, _)| i) as i32;
        let mut sent = false;
        for i in self.enabled(seat) {
            i.object.preedit_string((!text.is_empty()).then(|| text.to_string()), at, at);
            i.object.done(i.commits);
            sent = true;
        }
        sent
    }

    /// The focused surface, if text input on it just changed.
    pub fn request(&mut self, object: &ZwpTextInputV3, request: zwp_text_input_v3::Request) -> Option<(WlSurface, CaretChange)> {
        let instance = self.instances.iter_mut().find(|i| i.object == *object)?;
        tracing::debug!(?request, "text-input request");
        match request {
            zwp_text_input_v3::Request::Enable => instance.pending.enable = Some(true),
            zwp_text_input_v3::Request::Disable => instance.pending.enable = Some(false),
            zwp_text_input_v3::Request::SetSurroundingText { text, cursor, .. } => {
                instance.pending.surrounding = Some((text, cursor.max(0) as u32));
            }
            zwp_text_input_v3::Request::SetCursorRectangle { x, y, width, height } => {
                instance.pending.rect = Some(Rectangle::new((x, y).into(), (width, height).into()));
            }
            zwp_text_input_v3::Request::Commit => {
                // Acknowledge every commit: some clients (Chromium) send their
                // cursor rectangle only once the compositor has.
                instance.commits = instance.commits.wrapping_add(1);
                instance.object.done(instance.commits);
                let pending = std::mem::take(&mut instance.pending);
                let was_enabled = instance.enabled;
                if let Some(enable) = pending.enable {
                    instance.enabled = enable;
                    // Enabling starts afresh: what's around the caret is
                    // what this commit says, if anything.
                    instance.surrounding = None;
                }
                if pending.surrounding.is_some() {
                    instance.surrounding = pending.surrounding;
                }
                // Carets are the bridge's own seat's.
                if instance.seat != 0 {
                    return None;
                }
                let focus = self.focus[0].clone().filter(|f| object.id().same_client_as(&f.id()))?;
                let instance = self.instances.iter().find(|i| i.object == *object)?;
                return match (instance.enabled, pending.rect) {
                    (true, Some(rect)) => Some((focus, CaretChange::Moved(rect))),
                    (false, _) if was_enabled => Some((focus, CaretChange::Gone)),
                    _ => None,
                };
            }
            // Surrounding text, content type, change cause: not needed for a caret.
            _ => {}
        }
        None
    }
}
