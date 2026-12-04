//! Assistive technology as an app (decisions 18 and 19, draft 22): an app
//! granted the capability watches every window's accessibility tree (whole
//! first, then each change) and acts on their nodes, as an in-session
//! screen reader or switch-access tool would.

use pw_proto::common::{A11yAction, A11yUpdate, Capability};

use super::*;

/// Apps watching at once (Bound: one more is refused).
pub const WATCHERS: usize = 16;

impl<C: Compressor, S: SharedMemory, A: AudioCodec, V: VideoCodec> Session<C, S, A, V> {
    pub(crate) fn a11y_watch(&mut self, app: AppId, on: bool, out: &mut Vec<Effect>) {
        self.watchers.retain(|&w| w != app);
        if !on {
            return;
        }
        let app_id = self.apps.get(&app).map(|a| a.app_id.as_str()).unwrap_or_default();
        let ended = |reason: &str| Effect::ToApp(app, ap::HostMessage::A11yWatchEnded { reason: reason.into() });
        if !self.permissions.granted(app_id, Capability::AssistiveTechnology) {
            return out.push(ended("assistive technology isn't granted to this app (RequestCapability first)"));
        }
        if self.watchers.len() >= WATCHERS {
            return out.push(ended("as many apps watch as the session allows"));
        }
        self.watchers.push(app);
        let watcher = app_id.to_string();
        // Every window's tree its grant reaches, whole.
        for w in self.windows.iter() {
            let Some(tree) = self.trees.get(&w.id) else { continue };
            let app_id = self.apps.get(&w.app).map(|a| a.app_id.clone()).unwrap_or_default();
            if self.permissions.reaches(&watcher, Capability::AssistiveTechnology, &app_id) {
                out.push(Effect::ToApp(app, ap::HostMessage::A11yTreeOf { window: w.id, app_id, update: tree.snapshot() }));
            }
        }
    }

    /// A window's tree changed (or went: an empty update): watchers hear.
    pub(crate) fn a11y_watched(&self, window: WindowId, update: &A11yUpdate, out: &mut Vec<Effect>) {
        if self.watchers.is_empty() {
            return;
        }
        // A window that just went is known by its tree's budget entry.
        let owner = self.windows.get(window).map(|w| w.app).or_else(|| self.a11y.windows.get(&window).map(|(app, _)| *app));
        let app_id = owner.and_then(|a| self.apps.get(&a)).map(|a| a.app_id.clone()).unwrap_or_default();
        for &watcher in self.watchers.iter().filter(|&&w| Some(w) != owner) {
            let reaches =
                self.apps.get(&watcher).is_some_and(|a| self.permissions.reaches(&a.app_id, Capability::AssistiveTechnology, &app_id));
            if reaches {
                out.push(Effect::ToApp(watcher, ap::HostMessage::A11yTreeOf { window, app_id: app_id.clone(), update: update.clone() }));
            }
        }
    }

    /// An action on a node of another app's window: passed to its app.
    pub(crate) fn a11y_act_on(&mut self, app: AppId, window: WindowId, action: A11yAction, out: &mut Vec<Effect>) {
        if !self.watchers.contains(&app) {
            return out.push(Effect::ToApp(app, ap::HostMessage::A11yWatchEnded { reason: "act on trees while watching them".into() }));
        }
        // The host's own windows (the permission prompt) are read but never
        // acted on by apps: one that could press Allow could grant itself
        // anything. The user acts on them through their device's screen reader.
        if self.system_window(window) {
            return;
        }
        // A grant scoped to some apps acts only on their windows.
        let target = self.window_app_id(window).to_string();
        if !self.apps.get(&app).is_some_and(|a| self.permissions.reaches(&a.app_id, Capability::AssistiveTechnology, &target)) {
            return;
        }
        if let Some(w) = self.windows.get(window) {
            out.push(Effect::ToApp(w.app, ap::HostMessage::A11yAction { window: w.local, action }));
            self.acted(app, out);
        }
    }

    /// The capability revoked for `app_id`: its apps stop watching.
    pub(crate) fn watch_revoked(&mut self, app_id: &str, out: &mut Vec<Effect>) {
        let Self { watchers, apps, .. } = self;
        watchers.retain(|w| {
            let theirs = apps.get(w).is_some_and(|a| a.app_id == app_id);
            if theirs {
                out.push(Effect::ToApp(*w, ap::HostMessage::A11yWatchEnded { reason: "assistive technology was revoked".into() }));
            }
            !theirs
        });
    }
}
