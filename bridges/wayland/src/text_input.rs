//! A minimal text-input-v3 server, only to learn where each app's text caret
//! is (its cursor rectangle), so viewers can draw predicted keystrokes there
//! (decision 21). No input method yet: nothing is ever sent back except
//! enter/leave and done. (Ported from the spike.)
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
