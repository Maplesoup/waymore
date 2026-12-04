//! The capability broker (decision 8). Capabilities are a fixed list per
//! protocol version (`common.Capability`). Grants are per app (by app id),
//! remembered across restarts and revocable. An app asking for one it isn't
//! granted waits as a pending request until a device that controls the
//! session grants or refuses it (hostctl now; a host-made prompt on the
//! driving viewer later); a grant reaches apps already connected. Every
//! decision goes into an audit log.
//!
//! A grant has a scope (draft 25): the apps whose windows it reaches (empty:
//! any app's) and how long it lasts (until revoked, or until a time, when
//! it expires on its own and isn't kept across restarts). An agent asks for
//! the scope it needs; the user grants that or more.
//!
//! Pure: apps are named by their app id; the session maps its connections
//! to them, keeps the lasting grants through its store port, and brings the
//! time in as values.

use std::collections::{BTreeMap, BTreeSet};

pub use pw_proto::common::{Capability, GrantScope};
pub use pw_proto::records::MAX_SCOPE_APPS;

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
    /// What it asks to cover, as asked.
    pub scope: GrantScope,
    pub at: u64,
}

/// What a grant covers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scope {
    /// Bound: MAX_SCOPE_APPS (checked on decode; more are cut).
    /// The app ids whose windows it reaches, sorted; empty: any app's.
    pub apps: Vec<String>,
    /// When it ends, on the session's clock (µs); none: until revoked.
    pub until: Option<u64>,
}

impl Scope {
    /// Any app, until revoked.
    pub const ANY: Scope = Scope { apps: Vec::new(), until: None };

    /// A scope from the wire, decided at `now`.
    pub fn decided(s: &GrantScope, now: u64) -> Scope {
        let mut apps: Vec<String> = s.apps.iter().take(MAX_SCOPE_APPS).map(|a| truncate(a)).collect();
        apps.sort();
        apps.dedup();
        let until = (s.for_seconds > 0).then(|| now.saturating_add(u64::from(s.for_seconds) * 1_000_000));
        Scope { apps, until }
    }

    /// As the wire has it at `now`: for_seconds is the time left (rounded up).
    pub fn to_wire(&self, now: u64) -> GrantScope {
        let for_seconds = self.until.map_or(0, |u| u.saturating_sub(now).div_ceil(1_000_000).clamp(1, u64::from(u32::MAX)) as u32);
        GrantScope { apps: self.apps.clone(), for_seconds }
    }

    /// Whether it reaches the windows of app `app_id`.
    pub fn reaches(&self, app_id: &str) -> bool {
        self.apps.is_empty() || self.apps.iter().any(|a| a == app_id)
    }

    /// Whether it covers every app `asked` names (a grant for any app covers
    /// all; a request for any app needs a grant for any).
    pub fn covers(&self, asked: &GrantScope) -> bool {
        self.apps.is_empty() || (!asked.apps.is_empty() && asked.apps.iter().all(|a| self.reaches(a)))
    }
}

/// A grant: an app id's capability, and what it covers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    pub app_id: String,
    pub capability: Capability,
    pub scope: Scope,
}

/// An app id's capability for any app, until revoked.
impl From<(String, Capability)> for Grant {
    fn from((app_id, capability): (String, Capability)) -> Grant {
        Grant::lasting(app_id, capability)
    }
}

impl Grant {
    /// For any app, until revoked (grants kept from before draft 25 are these).
    pub fn lasting(app_id: impl Into<String>, capability: Capability) -> Grant {
        Grant { app_id: app_id.into(), capability, scope: Scope::ANY }
    }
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
    grants: BTreeMap<(String, i32), Scope>,
    /// The soonest a grant ends, if any does.
    next_end: Option<u64>,
    /// Bound: MAX_PENDING; another drops the oldest.
    pending: Vec<Pending>,
    /// Bound: MAX_LOG; the oldest go first.
    log: std::collections::VecDeque<String>,
}

impl Permissions {
    /// With the grants kept from before.
    pub fn new<G: Into<Grant>>(grants: impl IntoIterator<Item = G>) -> Permissions {
        let mut p = Permissions::default();
        for g in grants.into_iter().map(Into::into) {
            if p.apps() < MAX_APPS || p.has_app(&g.app_id) {
                p.grants.insert((g.app_id, g.capability as i32), g.scope);
            }
        }
        p.next_end = p.grants.values().filter_map(|s| s.until).min();
        p
    }

    fn apps(&self) -> usize {
        self.grants.keys().map(|(a, _)| a).collect::<BTreeSet<_>>().len()
    }

    fn has_app(&self, app_id: &str) -> bool {
        self.grants.keys().any(|(a, _)| a == app_id)
    }

    /// Whether the app id holds the capability (at all: see [`Permissions::reaches`]).
    /// Grants that ended go at [`Permissions::expire`], which the session
    /// calls as time passes.
    pub fn granted(&self, app_id: &str, capability: Capability) -> bool {
        self.grants.contains_key(&(app_id.to_string(), capability as i32))
    }

    /// Whether the app id holds the capability for the windows of `target`.
    pub fn reaches(&self, app_id: &str, capability: Capability, target: &str) -> bool {
        self.scope(app_id, capability).is_some_and(|s| s.reaches(target))
    }

    /// What the app id's grant of the capability covers.
    pub fn scope(&self, app_id: &str, capability: Capability) -> Option<&Scope> {
        self.grants.get(&(app_id.to_string(), capability as i32))
    }

    /// Every grant, by app id.
    pub fn grants(&self) -> Vec<Grant> {
        self.grants
            .iter()
            .filter_map(|((a, c), scope)| {
                Capability::try_from(*c).ok().map(|capability| Grant { app_id: a.clone(), capability, scope: scope.clone() })
            })
            .collect()
    }

    /// The grants kept across restarts: those until revoked.
    pub fn lasting(&self) -> Vec<Grant> {
        self.grants().into_iter().filter(|g| g.scope.until.is_none()).collect()
    }

    /// When the soonest grant for a while ends (the session wakes for it).
    pub fn next_end(&self) -> Option<u64> {
        self.next_end
    }

    /// Grants whose time is up at `now` go: their app ids and capabilities,
    /// to be told and revoked as a refusal is. Cheap until one is due.
    pub fn expire(&mut self, now: u64) -> Vec<(String, Capability)> {
        if self.next_end.is_none_or(|end| now < end) {
            return Vec::new();
        }
        let mut ended = Vec::new();
        self.grants.retain(|(a, c), scope| {
            let over = scope.until.is_some_and(|u| u <= now);
            if over && let Ok(c) = Capability::try_from(*c) {
                ended.push((a.clone(), c));
            }
            !over
        });
        self.next_end = self.grants.values().filter_map(|s| s.until).min();
        for (app_id, c) in &ended {
            self.note(now, format!("{} for {app_id}: its time is up", name(*c)));
        }
        ended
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

    /// An app asks for a capability, covering `asked` (the apps it names;
    /// how long it asks for is the user's to weigh). A grant covering it
    /// answers at once.
    pub fn ask(&mut self, app_id: &str, capability: Capability, asked: &GrantScope, reason: &str, now: u64) -> Asked {
        if self.scope(app_id, capability).is_some_and(|s| s.covers(asked)) {
            self.note(now, format!("{app_id} uses {}", name(capability)));
            return Asked::Granted;
        }
        if !self.pending.iter().any(|p| p.app_id == app_id && p.capability == capability) {
            if self.pending.len() == MAX_PENDING {
                let dropped = self.pending.remove(0);
                self.note(now, format!("{} asked for too long for {}: dropped", dropped.app_id, name(dropped.capability)));
            }
            let reason: String = reason.chars().take(512).collect();
            let scope =
                GrantScope { apps: asked.apps.iter().take(MAX_SCOPE_APPS).map(|a| truncate(a)).collect(), for_seconds: asked.for_seconds };
            self.note(now, format!("{app_id} asks for {}{} ({reason})", name(capability), describe(&scope)));
            self.pending.push(Pending { app_id: truncate(app_id), capability, reason, scope, at: now });
        }
        Asked::Pending
    }

    /// Grants, covering `scope` (decided at `now`), or with `granted` false
    /// revokes or refuses, a capability to an app. A grant replaces the one
    /// before. Err if granting would pass MAX_APPS.
    pub fn set(
        &mut self,
        app_id: &str,
        capability: Capability,
        granted: bool,
        scope: &GrantScope,
        now: u64,
    ) -> Result<Settled, &'static str> {
        if app_id.is_empty() || capability == Capability::Unspecified {
            return Err("an app id and a capability");
        }
        let app_id = truncate(app_id);
        if granted {
            if !self.has_app(&app_id) && self.apps() >= MAX_APPS {
                return Err("too many apps with grants");
            }
            let decided = Scope::decided(scope, now);
            if let Some(u) = decided.until {
                self.next_end = Some(self.next_end.map_or(u, |n| n.min(u)));
            }
            self.grants.insert((app_id.clone(), capability as i32), decided);
        } else {
            self.grants.remove(&(app_id.clone(), capability as i32));
        }
        let before = self.pending.len();
        self.pending.retain(|p| !(p.app_id == app_id && p.capability == capability));
        let verb = if granted { format!("granted{}", describe(scope)) } else { "refused or revoked".to_string() };
        self.note(now, format!("{} for {app_id}: {verb}", name(capability)));
        let answered = if self.pending.len() < before { vec![(app_id, capability)] } else { Vec::new() };
        Ok(Settled { answered })
    }
}

/// A scope in words, for the audit log and prompts: " for org.mozilla.firefox, for 1 h".
pub fn describe(s: &GrantScope) -> String {
    let mut out = String::new();
    if !s.apps.is_empty() {
        out.push_str(&format!(" for {}", s.apps.join(", ")));
    }
    if s.for_seconds > 0 {
        let t = s.for_seconds;
        let time = if t.is_multiple_of(3600) {
            format!("{} h", t / 3600)
        } else if t.is_multiple_of(60) {
            format!("{} min", t / 60)
        } else {
            format!("{t} s")
        };
        out.push_str(&format!(", for {time}"));
    }
    out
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

    const ANY: GrantScope = GrantScope { apps: Vec::new(), for_seconds: 0 };

    fn only(apps: &[&str], for_seconds: u32) -> GrantScope {
        GrantScope { apps: apps.iter().map(|a| a.to_string()).collect(), for_seconds }
    }

    #[test]
    fn asking_waits_until_granted_and_grants_are_remembered() {
        let mut p = Permissions::default();
        assert_eq!(p.ask("org.example.Recorder", Capability::ScreenCapture, &ANY, "record a tutorial", 1), Asked::Pending);
        assert_eq!(p.ask("org.example.Recorder", Capability::ScreenCapture, &ANY, "again", 2), Asked::Pending);
        assert_eq!(p.pending().len(), 1, "asked twice, one request");
        let settled = p.set("org.example.Recorder", Capability::ScreenCapture, true, &ANY, 3).unwrap();
        assert_eq!(settled.answered, [("org.example.Recorder".to_string(), Capability::ScreenCapture)]);
        assert!(p.pending().is_empty());
        assert_eq!(p.ask("org.example.Recorder", Capability::ScreenCapture, &ANY, "", 4), Asked::Granted);
        let restarted = Permissions::new(p.lasting());
        assert!(restarted.granted("org.example.Recorder", Capability::ScreenCapture), "kept across restarts");
        assert!(!restarted.granted("org.example.Other", Capability::ScreenCapture), "per app");
        assert_eq!(p.log().count(), 3, "asked, granted, used (asking twice logs once)");
    }

    #[test]
    fn revoking_and_refusing() {
        let mut p = Permissions::new([Grant::lasting("a", Capability::Microphone)]);
        p.set("a", Capability::Microphone, false, &ANY, 1).unwrap();
        assert!(!p.granted("a", Capability::Microphone));
        p.ask("b", Capability::InputInjection, &ANY, "", 2);
        let settled = p.set("b", Capability::InputInjection, false, &ANY, 3).unwrap();
        assert_eq!(settled.answered.len(), 1, "a refusal answers the request");
        assert!(!p.granted("b", Capability::InputInjection));
        assert!(p.set("", Capability::Notify, true, &ANY, 4).is_err());
    }

    #[test]
    fn a_scoped_grant_reaches_only_its_apps_and_covers_only_what_it_names() {
        let mut p = Permissions::default();
        let firefox = only(&["org.mozilla.firefox"], 0);
        p.ask("agent", Capability::InputInjection, &firefox, "fill a form", 1);
        assert_eq!(p.pending()[0].scope, firefox, "the request says what it asks to cover");
        p.set("agent", Capability::InputInjection, true, &firefox, 2).unwrap();
        assert!(p.reaches("agent", Capability::InputInjection, "org.mozilla.firefox"));
        assert!(!p.reaches("agent", Capability::InputInjection, "org.keepassxc.KeePassXC"), "not the password manager");
        assert_eq!(p.ask("agent", Capability::InputInjection, &firefox, "", 3), Asked::Granted);
        assert_eq!(p.ask("agent", Capability::InputInjection, &ANY, "", 4), Asked::Pending, "any app needs a grant for any app");
        assert_eq!(p.ask("agent", Capability::InputInjection, &only(&["org.gnome.Nautilus"], 0), "", 5), Asked::Pending);
        // A grant for any app covers every request.
        p.set("agent", Capability::InputInjection, true, &ANY, 6).unwrap();
        assert!(p.reaches("agent", Capability::InputInjection, "anything"));
        assert_eq!(p.ask("agent", Capability::InputInjection, &firefox, "", 7), Asked::Granted);
    }

    #[test]
    fn a_grant_for_a_while_ends_on_time_and_isnt_kept() {
        let mut p = Permissions::default();
        p.set("agent", Capability::AssistiveTechnology, true, &only(&[], 60), 1_000_000).unwrap();
        p.set("other", Capability::Notify, true, &ANY, 1_000_000).unwrap();
        assert!(p.lasting().iter().all(|g| g.app_id == "other"), "only lasting grants are kept");
        assert_eq!(p.scope("agent", Capability::AssistiveTechnology).unwrap().to_wire(31_000_000).for_seconds, 30, "the time left");
        assert!(p.expire(60_999_999).is_empty(), "not yet");
        assert_eq!(p.expire(61_000_000), [("agent".to_string(), Capability::AssistiveTechnology)]);
        assert!(!p.granted("agent", Capability::AssistiveTechnology));
        assert!(p.granted("other", Capability::Notify));
        assert!(p.expire(u64::MAX).is_empty(), "nothing else ends");
        assert!(p.log().any(|l| l.contains("its time is up")));
    }

    #[test]
    fn scopes_read_in_words() {
        assert_eq!(describe(&ANY), "");
        assert_eq!(describe(&only(&["org.mozilla.firefox"], 3600)), " for org.mozilla.firefox, for 1 h");
        assert_eq!(describe(&only(&[], 90)), ", for 90 s");
    }

    #[test]
    fn everything_is_bounded() {
        let mut p = Permissions::default();
        for i in 0..MAX_PENDING + 3 {
            p.ask(&format!("app{i}"), Capability::Notify, &ANY, "", i as u64);
        }
        assert_eq!(p.pending().len(), MAX_PENDING);
        assert_eq!(p.pending()[0].app_id, "app3", "the oldest dropped");
        for i in 0..MAX_APPS {
            p.set(&format!("granted{i}"), Capability::Notify, true, &ANY, 0).unwrap();
        }
        assert!(p.set("one more", Capability::Notify, true, &ANY, 0).is_err());
        assert!(p.set("granted0", Capability::Microphone, true, &ANY, 0).is_ok(), "another capability for a known app");
        assert_eq!(p.log().count(), MAX_LOG);
        let long = "x".repeat(1000);
        p.set("granted0", Capability::Microphone, false, &ANY, 0).unwrap();
        p.ask(&long, Capability::Notify, &ANY, &long, 0);
        assert!(p.pending().iter().all(|r| r.app_id.len() <= MAX_APP_ID && r.reason.len() <= 512));
        let many = GrantScope { apps: (0..40).map(|i| format!("a{i}")).collect(), for_seconds: 0 };
        p.set("granted1", Capability::InputInjection, true, &many, 0).unwrap();
        assert_eq!(p.scope("granted1", Capability::InputInjection).unwrap().apps.len(), MAX_SCOPE_APPS);
    }

    #[test]
    fn names_round_trip() {
        for c in ALL {
            assert_eq!(by_name(name(c)), Some(c));
        }
        assert_eq!(by_name("root"), None);
    }
}
