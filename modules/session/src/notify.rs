//! Notifications (decision 8, draft 23): apps granted the capability show
//! notifications on the device the user is driving. They follow the driver
//! (withdrawn from the old device, shown on the new) and stay until the user
//! clicks or dismisses one, or its app closes it or goes.

use pw_proto::common::Capability;

use super::*;

/// Notifications an app may have up at once (the protocol's floor: ap.proto);
/// another drops its oldest.
pub const PER_APP: usize = 32;

/// One notification up.
pub(crate) struct Notice {
    /// The host's number for it (what viewers see).
    id: u64,
    app: AppId,
    /// The app's number for it.
    local: u32,
    summary: String,
    body: String,
    urgency: u32,
}

#[derive(Default)]
pub(crate) struct Notices {
    /// Bound: PER_APP per app, Limits::apps apps (an app's next drops its oldest).
    up: Vec<Notice>,
    /// The device they're shown on.
    on: Option<ViewerId>,
    next: u64,
}

impl<C: Compressor, S: SharedMemory, A: AudioCodec, V: VideoCodec> Session<C, S, A, V> {
    pub(crate) fn notify(&mut self, app: AppId, local: u32, summary: String, body: String, urgency: u32, out: &mut Vec<Effect>) {
        let app_id = self.apps.get(&app).map(|a| a.app_id.clone()).unwrap_or_default();
        if !self.permissions.granted(asker(&self.apps, app), Capability::Notify) {
            let reason = "notify isn't granted to this app (RequestCapability first)".into();
            return out.push(Effect::ToApp(app, ap::HostMessage::NotificationClosed { id: local, activated: false, reason }));
        }
        let on = self.notices.on;
        let n = &mut self.notices;
        let id = match n.up.iter_mut().find(|x| x.app == app && x.local == local) {
            // The same number again: replaced in place, under the same host id.
            Some(x) => {
                (x.summary, x.body, x.urgency) = (summary.clone(), body.clone(), urgency);
                x.id
            }
            None => {
                if n.up.iter().filter(|x| x.app == app).count() >= PER_APP {
                    let oldest = n.up.iter().position(|x| x.app == app).expect("the app has some");
                    let gone = n.up.remove(oldest);
                    if let Some(v) = on {
                        out.push(Effect::ToViewer(v, vp::HostMessage::NotificationWithdrawn { notification: gone.id }));
                    }
                    let reason = format!("more than {PER_APP} notifications: the oldest went");
                    out.push(Effect::ToApp(app, ap::HostMessage::NotificationClosed { id: gone.local, activated: false, reason }));
                }
                n.next += 1;
                n.up.push(Notice { id: n.next, app, local, summary: summary.clone(), body: body.clone(), urgency });
                n.next
            }
        };
        if let Some(v) = on {
            out.push(Effect::ToViewer(v, vp::HostMessage::Notification { notification: id, app_id, summary, body, urgency }));
        }
    }

    /// The app closed one (or it's answered, or the app went): it's taken down.
    fn notice_gone(&mut self, index: usize, activated: bool, reason: &str, out: &mut Vec<Effect>) {
        let gone = self.notices.up.remove(index);
        if let Some(v) = self.notices.on {
            out.push(Effect::ToViewer(v, vp::HostMessage::NotificationWithdrawn { notification: gone.id }));
        }
        if self.apps.contains_key(&gone.app) {
            out.push(Effect::ToApp(gone.app, ap::HostMessage::NotificationClosed { id: gone.local, activated, reason: reason.into() }));
        }
    }

    pub(crate) fn close_notification(&mut self, app: AppId, local: u32, out: &mut Vec<Effect>) {
        if let Some(i) = self.notices.up.iter().position(|x| x.app == app && x.local == local) {
            self.notice_gone(i, false, "closed by the app", out);
        }
    }

    /// The user clicked or dismissed one, on a device that controls the session.
    pub(crate) fn notification_answered(&mut self, viewer: ViewerId, id: u64, activated: bool, out: &mut Vec<Effect>) {
        if self.viewers.get(&viewer).is_some_and(|v| v.view_only) {
            return;
        }
        if let Some(i) = self.notices.up.iter().position(|x| x.id == id) {
            self.notice_gone(i, activated, "", out);
        }
    }

    pub(crate) fn notices_app_gone(&mut self, app: AppId, out: &mut Vec<Effect>) {
        while let Some(i) = self.notices.up.iter().position(|x| x.app == app) {
            self.notice_gone(i, false, "", out);
        }
    }

    /// Notify revoked for `app_id`: its notifications go.
    pub(crate) fn notices_revoked(&mut self, app_id: &str, out: &mut Vec<Effect>) {
        while let Some(i) = self.notices.up.iter().position(|x| self.apps.get(&x.app).is_some_and(|a| a.app_id == app_id)) {
            self.notice_gone(i, false, "notify was revoked", out);
        }
    }

    /// They follow the driver: withdrawn from the device before, shown on the new.
    pub(crate) fn notices_route(&mut self, out: &mut Vec<Effect>) {
        let driver = self.driver();
        if driver == self.notices.on {
            return;
        }
        let before = std::mem::replace(&mut self.notices.on, driver);
        for x in &self.notices.up {
            if let Some(v) = before.filter(|v| self.viewers.contains_key(v)) {
                out.push(Effect::ToViewer(v, vp::HostMessage::NotificationWithdrawn { notification: x.id }));
            }
            if let Some(v) = driver {
                let app_id = self.apps.get(&x.app).map(|a| a.app_id.clone()).unwrap_or_default();
                let (summary, body, urgency) = (x.summary.clone(), x.body.clone(), x.urgency);
                out.push(Effect::ToViewer(v, vp::HostMessage::Notification { notification: x.id, app_id, summary, body, urgency }));
            }
        }
    }
}
