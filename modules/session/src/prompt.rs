//! The permission prompt (decision 8, draft 18): system clients (which the
//! host runs itself) hear the capability requests waiting for a decision,
//! and answer with the user's decision, which goes the way a controlling
//! device's `SetPermission` does.

use pw_proto::common::Capability;

use super::*;

impl<C: Compressor, S: SharedMemory, A: AudioCodec, V: VideoCodec> Session<C, S, A, V> {
    /// Grants, covering `scope`, or refuses a capability to an app id:
    /// stored (lasting grants), and apps of that id running now hear of it.
    pub(crate) fn decide(
        &mut self,
        app_id: &str,
        capability: Capability,
        granted: bool,
        scope: &pw_permissions::GrantScope,
        out: &mut Vec<Effect>,
    ) -> Result<(), &'static str> {
        self.permissions.set(app_id, capability, granted, scope, self.now)?;
        out.push(Effect::StoreGrants(self.permissions.lasting()));
        self.grant_changed(app_id, capability, granted, out);
        Ok(())
    }

    /// Grants whose time is up go, as a revocation does.
    pub(crate) fn expire_grants(&mut self, out: &mut Vec<Effect>) {
        for (app_id, capability) in self.permissions.expire(self.now) {
            self.grant_changed(&app_id, capability, false, out);
        }
    }

    /// Apps of `app_id` hear their grant changed; a grant gone ends what it allowed.
    fn grant_changed(&mut self, app_id: &str, capability: Capability, granted: bool, out: &mut Vec<Effect>) {
        // An answer to their request, or a grant gone.
        for (&app, _) in self.apps.iter().filter(|(_, a)| a.greeted && a.app_id == app_id) {
            out.push(Effect::ToApp(app, ap::HostMessage::CapabilityResult { capability, granted }));
        }
        if !granted && capability == Capability::Microphone {
            self.microphone_revoked(app_id, out);
        }
        if !granted && capability == Capability::GlobalShortcut {
            self.shortcuts_revoked(app_id, out);
        }
        if !granted && capability == Capability::ScreenCapture {
            self.captures_revoked(app_id, out);
        }
        if !granted && capability == Capability::Notify {
            self.notices_revoked(app_id, out);
        }
        if !granted && capability == Capability::AssistiveTechnology {
            self.watch_revoked(app_id, out);
        }
    }

    /// A system client's decision; from any other app it's a protocol error.
    pub(crate) fn decided_by_app(
        &mut self,
        app: AppId,
        app_id: &str,
        capability: Capability,
        granted: bool,
        scope: &pw_permissions::GrantScope,
        out: &mut Vec<Effect>,
    ) -> Result<(), String> {
        if !self.apps.get(&app).is_some_and(|a| a.system) {
            return Err("only the host's own clients decide capabilities".into());
        }
        // A request that went meanwhile (decided elsewhere) needs nothing.
        let _ = self.decide(app_id, capability, granted, scope, out);
        Ok(())
    }

    /// Tells system clients the waiting requests whenever they change (and
    /// one that just said hello, `to` it alone).
    pub(crate) fn prompt_update(&mut self, to: Option<AppId>, out: &mut Vec<Effect>) {
        let pending = self.permissions.pending();
        let same = pending.len() == self.prompted.len()
            && pending.iter().zip(&self.prompted).all(|(p, (a, c))| p.app_id == *a && p.capability == *c);
        if same && to.is_none() {
            return;
        }
        if !same {
            self.prompted = pending.iter().map(|p| (p.app_id.clone(), p.capability)).collect();
        }
        let list: Vec<ap::PendingCapability> = pending
            .iter()
            .take(ap::MAX_PENDING)
            .map(|p| ap::PendingCapability {
                app_id: p.app_id.clone(),
                capability: p.capability,
                reason: p.reason.clone(),
                scope: p.scope.clone(),
            })
            .collect();
        let targets: Vec<AppId> = match to {
            Some(app) if same => vec![app],
            _ => self.apps.iter().filter(|(_, a)| a.greeted && a.system).map(|(&id, _)| id).collect(),
        };
        for app in targets {
            out.push(Effect::ToApp(app, ap::HostMessage::CapabilitiesPending(list.clone())));
        }
    }
}
