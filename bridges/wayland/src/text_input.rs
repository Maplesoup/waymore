//! A minimal text-input-v3 server: where each app's text caret is (its
//! cursor rectangle), so viewers can draw predicted keystrokes there
//! (decision 21), and the text the viewer's device composed (decision 23:
//! a dead key's é, an input method's commits and preedit), sent to the
//! focused client as the input method's. (Ported from the spike.)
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
}

struct Instance {
    object: ZwpTextInputV3,
    pending: Pending,
    enabled: bool,
    /// Commits received; `done` echoes it, as the protocol asks.
    commits: u32,
}

#[derive(Default)]
pub struct TextInputs {
    instances: Vec<Instance>,
    /// The keyboard focus, which text input follows.
    focus: Option<WlSurface>,
}

impl TextInputs {
    pub fn focus(&self) -> Option<&WlSurface> {
        self.focus.as_ref()
    }

    pub fn add(&mut self, object: ZwpTextInputV3) {
        tracing::debug!(focused = self.focus.is_some(), "text-input created");
        if let Some(focus) = &self.focus
            && object.id().same_client_as(&focus.id())
        {
            object.enter(focus);
        }
        self.instances.push(Instance { object, pending: Pending::default(), enabled: false, commits: 0 });
    }

    pub fn remove(&mut self, object: &ZwpTextInputV3) {
        self.instances.retain(|i| i.object != *object);
    }

    /// Follows the keyboard focus: leave the old surface's client, enter the new one's.
    pub fn set_focus(&mut self, focus: Option<&WlSurface>) {
        if self.focus.as_ref() == focus {
            return;
        }
        for instance in &mut self.instances {
            if let Some(old) = &self.focus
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
        self.focus = focus.cloned();
    }

    /// Whether `surface`'s client has the keyboard focus and text input
    /// enabled, so it takes text as an input method's.
    pub fn enabled_on(&self, surface: &WlSurface) -> bool {
        self.focus.as_ref().is_some_and(|f| f.id().same_client_as(&surface.id())) && self.enabled().next().is_some()
    }

    /// The focused client's enabled text inputs.
    fn enabled(&self) -> impl Iterator<Item = &Instance> {
        let focus = self.focus.as_ref();
        self.instances.iter().filter(move |i| i.enabled && focus.is_some_and(|f| i.object.id().same_client_as(&f.id())))
    }

    /// `text` committed at the caret, replacing any preedit, as the input
    /// method's. Whether a client took it.
    pub fn commit(&self, text: &str) -> bool {
        let mut sent = false;
        for i in self.enabled() {
            i.object.preedit_string(None, 0, 0);
            i.object.commit_string(Some(text.to_string()));
            i.object.done(i.commits);
            sent = true;
        }
        sent
    }

    /// Text being composed, shown at the caret with the cursor `cursor`
    /// scalar values into it (empty: none). Whether a client took it.
    pub fn preedit(&self, text: &str, cursor: u32) -> bool {
        // text-input-v3 counts bytes.
        let at = text.char_indices().nth(cursor as usize).map_or(text.len(), |(i, _)| i) as i32;
        let mut sent = false;
        for i in self.enabled() {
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
                }
                let focus = self.focus.clone().filter(|f| object.id().same_client_as(&f.id()))?;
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
