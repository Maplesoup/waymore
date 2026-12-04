//! Global shortcuts (decision 8, draft 19): an app granted the capability
//! registers key combinations; when the driving viewer presses one in any
//! session window, the owner hears ShortcutActivated and the key goes no
//! further (nor does its release).

use pw_proto::common::{Capability, InputEvent};

use super::*;

/// Shortcuts an app may hold (the protocol's floor: ap.proto).
pub const SHORTCUTS_PER_APP: usize = 32;
/// The modifier bits a shortcut matches on: shift, control, alt, meta.
const MODIFIERS: u32 = 0xf;

#[derive(Debug)]
struct Registered {
    app: AppId,
    id: u32,
    code: String,
    modifiers: u32,
}

/// The session's shortcuts.
#[derive(Debug, Default)]
pub(crate) struct Shortcuts {
    /// Bound: Limits::shortcuts in all, SHORTCUTS_PER_APP per app (one more
    /// of an app's is refused, as is one past the session's).
    registered: Vec<Registered>,
    /// Bound: SHORTCUTS_PER_APP (keys pressed as shortcuts and not yet
    /// released; the oldest goes past it).
    /// Codes taken as shortcuts, whose releases are taken too.
    swallowed: Vec<String>,
}

impl Shortcuts {
    /// A key from the driving viewer: the shortcut's owner and id if it's
    /// one (pressed), or None for the session to deliver it. A swallowed
    /// key's release comes back as Some with no owner.
    pub(crate) fn take(&mut self, event: &InputEvent) -> Option<Option<(AppId, u32)>> {
        let InputEvent::Key(k) = event else { return None };
        if !k.pressed {
            let i = self.swallowed.iter().position(|c| *c == k.code)?;
            self.swallowed.remove(i);
            return Some(None);
        }
        if k.repeat && self.swallowed.contains(&k.code) {
            return Some(None);
        }
        let r = self.registered.iter().find(|r| r.code == k.code && r.modifiers == k.modifiers.0 & MODIFIERS)?;
        if self.swallowed.len() == SHORTCUTS_PER_APP {
            self.swallowed.remove(0);
        }
        self.swallowed.push(k.code.clone());
        Some(Some((r.app, r.id)))
    }
}

impl<C: Compressor, S: SharedMemory, A: AudioCodec, V: VideoCodec> Session<C, S, A, V> {
    pub(crate) fn register_shortcut(&mut self, app: AppId, id: u32, code: String, modifiers: u32, out: &mut Vec<Effect>) {
        let refuse = |reason: &str| Effect::ToApp(app, ap::HostMessage::ShortcutRefused { id, reason: reason.into() });
        let app_id = self.apps.get(&app).map(|a| a.app_id.as_str()).unwrap_or_default();
        let s = &mut self.shortcuts;
        let modifiers = modifiers & MODIFIERS;
        s.registered.retain(|r| !(r.app == app && r.id == id));
        if !self.permissions.granted(app_id, Capability::GlobalShortcut) {
            out.push(refuse("global shortcuts aren't granted to this app (RequestCapability first)"));
        } else if code.is_empty() {
            out.push(refuse("no key"));
        } else if s.registered.iter().any(|r| r.code == code && r.modifiers == modifiers) {
            out.push(refuse("another app holds that combination"));
        } else if s.registered.iter().filter(|r| r.app == app).count() >= SHORTCUTS_PER_APP {
            out.push(refuse("this app holds as many shortcuts as it may"));
        } else if s.registered.len() >= self.limits.shortcuts {
            out.push(refuse("the session holds as many shortcuts as it allows"));
        } else {
            s.registered.push(Registered { app, id, code, modifiers });
        }
    }

    pub(crate) fn unregister_shortcut(&mut self, app: AppId, id: u32) {
        self.shortcuts.registered.retain(|r| !(r.app == app && r.id == id));
    }

    pub(crate) fn shortcuts_app_gone(&mut self, app: AppId) {
        self.shortcuts.registered.retain(|r| r.app != app);
    }

    /// The capability revoked for `app_id`: its apps' shortcuts go.
    pub(crate) fn shortcuts_revoked(&mut self, app_id: &str, out: &mut Vec<Effect>) {
        let Self { shortcuts, apps, .. } = self;
        shortcuts.registered.retain(|r| {
            let theirs = apps.get(&r.app).is_some_and(|a| a.app_id == app_id);
            if theirs {
                out.push(Effect::ToApp(
                    r.app,
                    ap::HostMessage::ShortcutRefused { id: r.id, reason: "global shortcuts were revoked".into() },
                ));
            }
            !theirs
        });
    }
}
