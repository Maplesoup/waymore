//! Apps' actions (draft 49): what an app offers to do beyond its windows
//! ("New window"), which viewers offer where their platform offers a
//! program's (Windows' jump lists) and the person invokes from there.
//!
//! Viewers know apps by their app id, and several connections may share
//! one (a program run twice, each of the bridge's clients): viewers are
//! told the actions of the connection that set them last, and an invoke
//! goes to it. Each app's are kept on its record (at most
//! `records::MAX_ACTIONS`, as decoded), so no state of their own.

use pw_proto::common::AppAction;

use super::*;

impl<C: Compressor, S: SharedMemory, A: AudioCodec, V: VideoCodec> Session<C, S, A, V> {
    /// The connection whose actions viewers see for `app_id`: the one that
    /// set some last.
    fn actions_holder(&self, app_id: &str) -> Option<(AppId, &App)> {
        self.apps.iter().filter(|(_, a)| a.app_id == app_id && a.actions_set > 0).max_by_key(|(_, a)| a.actions_set).map(|(&id, a)| (id, a))
    }

    fn tell_actions(&self, app_id: &str, out: &mut Vec<Effect>) {
        let actions: Vec<AppAction> = self.actions_holder(app_id).map(|(_, a)| a.actions.clone()).unwrap_or_default();
        self.to_greeted_viewers(out, |_| vp::HostMessage::AppActions { app_id: app_id.to_string(), actions: actions.clone() });
    }

    /// The app set its actions (none: it has none now).
    pub(crate) fn set_actions(&mut self, app: AppId, actions: Vec<AppAction>, out: &mut Vec<Effect>) {
        self.actions_changes += 1;
        let changes = self.actions_changes;
        let Some(state) = self.apps.get_mut(&app) else { return };
        // None set is as never having set any: another connection's show.
        state.actions_set = if actions.is_empty() { 0 } else { changes };
        state.actions = actions;
        let app_id = state.app_id.clone();
        self.tell_actions(&app_id, out);
    }

    /// An app with actions went (it's gone from `apps`): viewers see
    /// another's of its app id, or none.
    pub(crate) fn actions_app_gone(&mut self, gone: &App, out: &mut Vec<Effect>) {
        if gone.actions_set > 0 {
            self.tell_actions(&gone.app_id, out);
        }
    }

    /// Every app id's actions, to a viewer attaching.
    pub(crate) fn actions_to(&self, viewer: ViewerId, out: &mut Vec<Effect>) {
        let mut told: Vec<&str> = Vec::new();
        for a in self.apps.values().filter(|a| a.actions_set > 0) {
            if told.contains(&a.app_id.as_str()) {
                continue;
            }
            told.push(&a.app_id);
            if let Some((_, holder)) = self.actions_holder(&a.app_id) {
                let msg = vp::HostMessage::AppActions { app_id: a.app_id.clone(), actions: holder.actions.clone() };
                out.push(Effect::ToViewer(viewer, msg));
            }
        }
    }

    /// The person invoked an action at `viewer` (one that may control):
    /// the person's act, as input is, so the viewer drives from then on,
    /// and the app is given a token for the window it opens.
    pub(crate) fn invoke_action(&mut self, viewer: ViewerId, app_id: &str, action: &str, out: &mut Vec<Effect>) {
        let Some((app, _)) = self.actions_holder(app_id).filter(|(_, a)| a.actions.iter().any(|x| x.id == action)) else {
            return;
        };
        if self.viewers.get(&viewer).is_some_and(|v| v.seat == 0) && self.driver() != Some(viewer) {
            self.take_over(viewer, out);
        }
        let token = match self.driver() {
            Some(driver) if driver == viewer => self.issue_token(app, driver),
            _ => String::new(),
        };
        out.push(Effect::ToApp(app, ap::HostMessage::ActionInvoked { action: action.to_string(), token }));
    }
}
