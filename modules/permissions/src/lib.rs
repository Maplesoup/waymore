//! The capability broker (decision 8). Capabilities are a fixed list per
//! protocol version (`common.Capability`). Grants are per app (by app id),
//! remembered across restarts and revocable. An app asking for one it isn't
//! granted waits as a pending request until a device that controls the
//! session grants or refuses it (hostctl now; a host-made prompt on the
//! driving viewer later); a grant reaches apps already connected. Every
//! decision goes into an audit log.
//!
//! Pure: apps are named by their app id; the session maps its connections
//! to them, and keeps the grants through its store port.

use std::collections::BTreeSet;

pub use pw_proto::common::Capability;

/// The most apps with grants; granting a capability to another app is refused.
pub const MAX_APPS: usize = 1024;
/// The most pending requests; another drops (refuses) the oldest.
pub const MAX_PENDING: usize = 64;
/// Audit log entries kept; the oldest go first.
pub const MAX_LOG: usize = 256;
/// The longest app id kept (the protocol's names).
pub const MAX_APP_ID: usize = pw_proto::records::MAX_NAME;

/// A request waiting for a decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pending {
    pub app_id: String,
    pub capability: Capability,
    pub reason: String,
    pub at: u64,
}

/// What a request came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Asked {
    /// Granted before: use it.
    Granted,
    /// Waiting for a decision.
    Pending,
}

/// What a grant or refusal settled: requests that were pending.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settled {
    /// Bound: at most one entry (the one request a decision settles); not kept across events.
    /// (app id, capability) whose pending requests are answered.
    pub answered: Vec<(String, Capability)>,
}

#[derive(Debug, Default)]
pub struct Permissions {
    /// Bound: MAX_APPS apps × the protocol's capabilities; granting to another app is refused.
    grants: BTreeSet<(String, i32)>,
    /// Bound: MAX_PENDING; another drops the oldest.
    pending: Vec<Pending>,
    /// Bound: MAX_LOG; the oldest go first.
    log: std::collections::VecDeque<String>,
}

impl Permissions {
    /// With the grants kept from before.
    pub fn new(grants: impl IntoIterator<Item = (String, Capability)>) -> Permissions {
        let mut p = Permissions::default();
        for (app_id, capability) in grants {
            if p.apps() < MAX_APPS || p.has_app(&app_id) {
                p.grants.insert((app_id, capability as i32));
            }
        }
        p
    }

    fn apps(&self) -> usize {
        self.grants.iter().map(|(a, _)| a).collect::<BTreeSet<_>>().len()
    }

    fn has_app(&self, app_id: &str) -> bool {
        self.grants.iter().any(|(a, _)| a == app_id)
    }

    pub fn granted(&self, app_id: &str, capability: Capability) -> bool {
        self.grants.contains(&(app_id.to_string(), capability as i32))
    }

    /// Every grant, by app id.
    pub fn grants(&self) -> Vec<(String, Capability)> {
        self.grants.iter().filter_map(|(a, c)| Capability::try_from(*c).ok().map(|c| (a.clone(), c))).collect()
    }

    pub fn pending(&self) -> &[Pending] {
        &self.pending
    }

    /// The audit log, oldest first.
    pub fn log(&self) -> impl Iterator<Item = &String> {
        self.log.iter()
    }

    fn note(&mut self, now: u64, entry: String) {
        if self.log.len() == MAX_LOG {
            self.log.pop_front();
        }
        self.log.push_back(format!("{:>10.3} s  {entry}", now as f64 / 1e6));
    }

    /// An app asks for a capability.
    pub fn ask(&mut self, app_id: &str, capability: Capability, reason: &str, now: u64) -> Asked {
        if self.granted(app_id, capability) {
            self.note(now, format!("{app_id} uses {}", name(capability)));
            return Asked::Granted;
        }
        if !self.pending.iter().any(|p| p.app_id == app_id && p.capability == capability) {
            if self.pending.len() == MAX_PENDING {
                let dropped = self.pending.remove(0);
                self.note(now, format!("{} asked for too long for {}: dropped", dropped.app_id, name(dropped.capability)));
            }
            let reason: String = reason.chars().take(512).collect();
            self.pending.push(Pending { app_id: truncate(app_id), capability, reason: reason.clone(), at: now });
            self.note(now, format!("{app_id} asks for {} ({reason})", name(capability)));
        }
        Asked::Pending
    }

    /// Grants (or, with `granted` false, revokes or refuses) a capability to
    /// an app. Err if granting would pass MAX_APPS.
    pub fn set(&mut self, app_id: &str, capability: Capability, granted: bool, now: u64) -> Result<Settled, &'static str> {
        if app_id.is_empty() || capability == Capability::Unspecified {
            return Err("an app id and a capability");
        }
        let app_id = truncate(app_id);
        if granted {
            if !self.has_app(&app_id) && self.apps() >= MAX_APPS {
                return Err("too many apps with grants");
            }
            self.grants.insert((app_id.clone(), capability as i32));
        } else {
            self.grants.remove(&(app_id.clone(), capability as i32));
        }
        let before = self.pending.len();
        self.pending.retain(|p| !(p.app_id == app_id && p.capability == capability));
        let verb = if granted { "granted" } else { "refused or revoked" };
        self.note(now, format!("{} for {app_id}: {verb}", name(capability)));
        let answered = if self.pending.len() < before { vec![(app_id, capability)] } else { Vec::new() };
        Ok(Settled { answered })
    }
}

fn truncate(s: &str) -> String {
    let mut end = s.len().min(MAX_APP_ID);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// A capability's name as people type it (`hostctl grant APP screen-capture`).
pub fn name(c: Capability) -> &'static str {
    match c {
        Capability::Unspecified => "none",
        Capability::ScreenCapture => "screen-capture",
        Capability::GlobalShortcut => "global-shortcut",
        Capability::Notify => "notify",
        Capability::FilePick => "file-pick",
        Capability::InputInjection => "input-injection",
        Capability::WindowControl => "window-control",
        Capability::AssistiveTechnology => "assistive-technology",
        Capability::Microphone => "microphone",
        Capability::ClipboardHistory => "clipboard-history",
    }
}

/// The capability named so.
pub fn by_name(name: &str) -> Option<Capability> {
    ALL.iter().copied().find(|&c| self::name(c) == name)
}

/// Every capability there is.
pub const ALL: [Capability; 9] = [
    Capability::ScreenCapture,
    Capability::GlobalShortcut,
    Capability::Notify,
    Capability::FilePick,
    Capability::InputInjection,
    Capability::WindowControl,
    Capability::AssistiveTechnology,
    Capability::Microphone,
    Capability::ClipboardHistory,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asking_waits_until_granted_and_grants_are_remembered() {
        let mut p = Permissions::default();
        assert_eq!(p.ask("org.example.Recorder", Capability::ScreenCapture, "record a tutorial", 1), Asked::Pending);
        assert_eq!(p.ask("org.example.Recorder", Capability::ScreenCapture, "again", 2), Asked::Pending);
        assert_eq!(p.pending().len(), 1, "asked twice, one request");
        let settled = p.set("org.example.Recorder", Capability::ScreenCapture, true, 3).unwrap();
        assert_eq!(settled.answered, [("org.example.Recorder".to_string(), Capability::ScreenCapture)]);
        assert!(p.pending().is_empty());
        assert_eq!(p.ask("org.example.Recorder", Capability::ScreenCapture, "", 4), Asked::Granted);
        let restarted = Permissions::new(p.grants());
        assert!(restarted.granted("org.example.Recorder", Capability::ScreenCapture), "kept across restarts");
        assert!(!restarted.granted("org.example.Other", Capability::ScreenCapture), "per app");
        assert_eq!(p.log().count(), 3, "asked, granted, used (asking twice logs once)");
    }

    #[test]
    fn revoking_and_refusing() {
        let mut p = Permissions::new([("a".to_string(), Capability::Microphone)]);
        p.set("a", Capability::Microphone, false, 1).unwrap();
        assert!(!p.granted("a", Capability::Microphone));
        p.ask("b", Capability::InputInjection, "", 2);
        let settled = p.set("b", Capability::InputInjection, false, 3).unwrap();
        assert_eq!(settled.answered.len(), 1, "a refusal answers the request");
        assert!(!p.granted("b", Capability::InputInjection));
        assert!(p.set("", Capability::Notify, true, 4).is_err());
    }

    #[test]
    fn everything_is_bounded() {
        let mut p = Permissions::default();
        for i in 0..MAX_PENDING + 3 {
            p.ask(&format!("app{i}"), Capability::Notify, "", i as u64);
        }
        assert_eq!(p.pending().len(), MAX_PENDING);
        assert_eq!(p.pending()[0].app_id, "app3", "the oldest dropped");
        for i in 0..MAX_APPS {
            p.set(&format!("granted{i}"), Capability::Notify, true, 0).unwrap();
        }
        assert!(p.set("one more", Capability::Notify, true, 0).is_err());
        assert!(p.set("granted0", Capability::Microphone, true, 0).is_ok(), "another capability for a known app");
        assert_eq!(p.log().count(), MAX_LOG);
        let long = "x".repeat(1000);
        p.set("granted0", Capability::Microphone, false, 0).unwrap();
        p.ask(&long, Capability::Notify, &long, 0);
        assert!(p.pending().iter().all(|r| r.app_id.len() <= MAX_APP_ID && r.reason.len() <= 512));
    }

    #[test]
    fn names_round_trip() {
        for c in ALL {
            assert_eq!(by_name(name(c)), Some(c));
        }
        assert_eq!(by_name("root"), None);
    }
}
