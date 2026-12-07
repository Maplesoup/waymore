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
//! A grant is for the program that asked (draft 26), as the host knows it
//! from the kernel (an executable's path, a sandboxed app's id), since app
//! ids are self-declared: another program claiming the same app id is asked
//! again, and the prompt says who it is. A grant for no program in
//! particular (one given by app id with hostctl, or kept from before) holds
//! for any.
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
/// The longest program kept (as the host names it).
pub const MAX_PROGRAM: usize = 512;

/// Who asks or uses a capability: the app id it claims, and the program the
/// host knows it to be (empty: not known).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Asker<'a> {
    pub app_id: &'a str,
    pub program: &'a str,
}

impl<'a> Asker<'a> {
    pub fn new(app_id: &'a str, program: &'a str) -> Asker<'a> {
        Asker { app_id, program }
    }
}

/// A request waiting for a decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pending {
    pub app_id: String,
    pub capability: Capability,
    pub reason: String,
    /// What it asks to cover, as asked.
    pub scope: GrantScope,
    /// The program asking, and the one a grant of it is for already if
    /// that's another (the prompt says so).
    pub program: String,
    pub allowed_for: String,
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
    /// The program it's for (empty: any program claiming the app id).
    pub program: String,
}

impl Scope {
    /// Any app, until revoked.
    pub const ANY: Scope = Scope { apps: Vec::new(), until: None, program: String::new() };

    /// A scope from the wire, decided at `now`.
    pub fn decided(s: &GrantScope, now: u64) -> Scope {
        let mut apps: Vec<String> = s.apps.iter().take(MAX_SCOPE_APPS).map(|a| truncate(a)).collect();
        apps.sort();
        apps.dedup();
        let until = (s.for_seconds > 0).then(|| now.saturating_add(u64::from(s.for_seconds) * 1_000_000));
        Scope { apps, until, program: String::new() }
    }

    /// Whether it holds for `program`.
    pub fn for_program(&self, program: &str) -> bool {
        self.program.is_empty() || self.program == program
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

    /// Whether the asker holds the capability (at all: see
    /// [`Permissions::reaches`]): its app id's grant, if that's for its
    /// program or any. Grants that ended go at [`Permissions::expire`],
    /// which the session calls as time passes.
    pub fn granted(&self, who: Asker, capability: Capability) -> bool {
        self.held(who, capability).is_some()
    }

    /// Whether the asker holds the capability for the windows of `target`.
    pub fn reaches(&self, who: Asker, capability: Capability, target: &str) -> bool {
        self.held(who, capability).is_some_and(|s| s.reaches(target))
    }

    /// The asker's grant of the capability, if it holds it.
    pub fn held(&self, who: Asker, capability: Capability) -> Option<&Scope> {
        self.scope(who.app_id, capability).filter(|s| s.for_program(who.program))
    }

    /// What the app id's grant of the capability covers (whichever program it's for).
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
    pub fn ask(&mut self, who: Asker, capability: Capability, asked: &GrantScope, reason: &str, now: u64) -> Asked {
        let app_id = who.app_id;
        if self.held(who, capability).is_some_and(|s| s.covers(asked)) {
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
            let program = truncate_to(who.program, MAX_PROGRAM);
            let allowed_for =
                self.scope(app_id, capability).map(|s| s.program.clone()).filter(|p| !p.is_empty() && *p != program).unwrap_or_default();
            let by = if program.is_empty() { String::new() } else { format!(" ({program})") };
            self.note(now, format!("{app_id}{by} asks for {}{} ({reason})", name(capability), describe(&scope)));
            self.pending.push(Pending { app_id: truncate(app_id), capability, reason, scope, program, allowed_for, at: now });
        }
        Asked::Pending
    }

    /// Grants, covering `scope` (decided at `now`) and for `program` (empty:
    /// any), or with `granted` false revokes or refuses, a capability to an
    /// app id. A grant replaces the one before. Err if granting would pass
    /// MAX_APPS.
    pub fn set(
        &mut self,
        app_id: &str,
        capability: Capability,
        granted: bool,
        scope: &GrantScope,
        program: &str,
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
            let decided = Scope { program: truncate_to(program, MAX_PROGRAM), ..Scope::decided(scope, now) };
            if let Some(u) = decided.until {
                self.next_end = Some(self.next_end.map_or(u, |n| n.min(u)));
            }
            self.grants.insert((app_id.clone(), capability as i32), decided);
        } else {
            self.grants.remove(&(app_id.clone(), capability as i32));
        }
        let before = self.pending.len();
        self.pending.retain(|p| !(p.app_id == app_id && p.capability == capability));
        let to = if granted && !program.is_empty() { format!(" to {program}") } else { String::new() };
        let verb = if granted { format!("granted{}{to}", describe(scope)) } else { "refused or revoked".to_string() };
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
    truncate_to(s, MAX_APP_ID)
}

fn truncate_to(s: &str, max: usize) -> String {
    let mut end = s.len().min(max);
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
        Capability::Theme => "theme",
    }
}

/// The capability named so.
pub fn by_name(name: &str) -> Option<Capability> {
    ALL.iter().copied().find(|&c| self::name(c) == name)
}

/// Every capability there is.
pub const ALL: [Capability; 10] = [
    Capability::ScreenCapture,
    Capability::GlobalShortcut,
    Capability::Notify,
    Capability::FilePick,
    Capability::InputInjection,
    Capability::WindowControl,
    Capability::AssistiveTechnology,
    Capability::Microphone,
    Capability::ClipboardHistory,
    Capability::Theme,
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
        assert_eq!(p.ask(Asker::new("org.example.Recorder", ""), Capability::ScreenCapture, &ANY, "record a tutorial", 1), Asked::Pending);
        assert_eq!(p.ask(Asker::new("org.example.Recorder", ""), Capability::ScreenCapture, &ANY, "again", 2), Asked::Pending);
        assert_eq!(p.pending().len(), 1, "asked twice, one request");
        let settled = p.set("org.example.Recorder", Capability::ScreenCapture, true, &ANY, "", 3).unwrap();
        assert_eq!(settled.answered, [("org.example.Recorder".to_string(), Capability::ScreenCapture)]);
        assert!(p.pending().is_empty());
        assert_eq!(p.ask(Asker::new("org.example.Recorder", ""), Capability::ScreenCapture, &ANY, "", 4), Asked::Granted);
        let restarted = Permissions::new(p.lasting());
        assert!(restarted.granted(Asker::new("org.example.Recorder", ""), Capability::ScreenCapture), "kept across restarts");
        assert!(!restarted.granted(Asker::new("org.example.Other", ""), Capability::ScreenCapture), "per app");
        assert_eq!(p.log().count(), 3, "asked, granted, used (asking twice logs once)");
    }

    #[test]
    fn revoking_and_refusing() {
        let mut p = Permissions::new([Grant::lasting("a", Capability::Microphone)]);
        p.set("a", Capability::Microphone, false, &ANY, "", 1).unwrap();
        assert!(!p.granted(Asker::new("a", ""), Capability::Microphone));
        p.ask(Asker::new("b", ""), Capability::InputInjection, &ANY, "", 2);
        let settled = p.set("b", Capability::InputInjection, false, &ANY, "", 3).unwrap();
        assert_eq!(settled.answered.len(), 1, "a refusal answers the request");
        assert!(!p.granted(Asker::new("b", ""), Capability::InputInjection));
        assert!(p.set("", Capability::Notify, true, &ANY, "", 4).is_err());
    }

    #[test]
    fn a_scoped_grant_reaches_only_its_apps_and_covers_only_what_it_names() {
        let mut p = Permissions::default();
        let firefox = only(&["org.mozilla.firefox"], 0);
        p.ask(Asker::new("agent", ""), Capability::InputInjection, &firefox, "fill a form", 1);
        assert_eq!(p.pending()[0].scope, firefox, "the request says what it asks to cover");
        p.set("agent", Capability::InputInjection, true, &firefox, "", 2).unwrap();
        assert!(p.reaches(Asker::new("agent", ""), Capability::InputInjection, "org.mozilla.firefox"));
        assert!(!p.reaches(Asker::new("agent", ""), Capability::InputInjection, "org.keepassxc.KeePassXC"), "not the password manager");
        assert_eq!(p.ask(Asker::new("agent", ""), Capability::InputInjection, &firefox, "", 3), Asked::Granted);
        assert_eq!(
            p.ask(Asker::new("agent", ""), Capability::InputInjection, &ANY, "", 4),
            Asked::Pending,
            "any app needs a grant for any app"
        );
        assert_eq!(p.ask(Asker::new("agent", ""), Capability::InputInjection, &only(&["org.gnome.Nautilus"], 0), "", 5), Asked::Pending);
        // A grant for any app covers every request.
        p.set("agent", Capability::InputInjection, true, &ANY, "", 6).unwrap();
        assert!(p.reaches(Asker::new("agent", ""), Capability::InputInjection, "anything"));
        assert_eq!(p.ask(Asker::new("agent", ""), Capability::InputInjection, &firefox, "", 7), Asked::Granted);
    }

    #[test]
    fn a_grant_for_a_while_ends_on_time_and_isnt_kept() {
        let mut p = Permissions::default();
        p.set("agent", Capability::AssistiveTechnology, true, &only(&[], 60), "", 1_000_000).unwrap();
        p.set("other", Capability::Notify, true, &ANY, "", 1_000_000).unwrap();
        assert!(p.lasting().iter().all(|g| g.app_id == "other"), "only lasting grants are kept");
        assert_eq!(p.scope("agent", Capability::AssistiveTechnology).unwrap().to_wire(31_000_000).for_seconds, 30, "the time left");
        assert!(p.expire(60_999_999).is_empty(), "not yet");
        assert_eq!(p.expire(61_000_000), [("agent".to_string(), Capability::AssistiveTechnology)]);
        assert!(!p.granted(Asker::new("agent", ""), Capability::AssistiveTechnology));
        assert!(p.granted(Asker::new("other", ""), Capability::Notify));
        assert!(p.expire(u64::MAX).is_empty(), "nothing else ends");
        assert!(p.log().any(|l| l.contains("its time is up")));
    }

    #[test]
    fn a_grant_is_for_the_program_that_asked_and_another_is_asked_again() {
        let mut p = Permissions::default();
        let real = Asker::new("org.waymore.claude", "/usr/bin/pw-mcp for claude");
        let other = Asker::new("org.waymore.claude", "/tmp/not-claude.sh");
        p.ask(real, Capability::InputInjection, &ANY, "", 1);
        assert_eq!(p.pending()[0].program, "/usr/bin/pw-mcp for claude");
        p.set("org.waymore.claude", Capability::InputInjection, true, &ANY, real.program, 2).unwrap();
        assert!(p.granted(real, Capability::InputInjection));
        assert!(!p.granted(other, Capability::InputInjection), "another program claiming the app id");
        assert_eq!(p.ask(other, Capability::InputInjection, &ANY, "", 3), Asked::Pending, "asked again");
        assert_eq!(p.pending()[0].allowed_for, "/usr/bin/pw-mcp for claude", "the prompt says who it was allowed for");
        // A grant by app id (hostctl), or kept from before: any program.
        p.set("org.example.Tool", Capability::Notify, true, &ANY, "", 4).unwrap();
        assert!(p.granted(Asker::new("org.example.Tool", "/anything"), Capability::Notify));
        let kept = Permissions::new(p.lasting());
        assert!(!kept.granted(other, Capability::InputInjection), "kept with its program");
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
            p.ask(Asker::new(&format!("app{i}"), ""), Capability::Notify, &ANY, "", i as u64);
        }
        assert_eq!(p.pending().len(), MAX_PENDING);
        assert_eq!(p.pending()[0].app_id, "app3", "the oldest dropped");
        for i in 0..MAX_APPS {
            p.set(&format!("granted{i}"), Capability::Notify, true, &ANY, "", 0).unwrap();
        }
        assert!(p.set("one more", Capability::Notify, true, &ANY, "", 0).is_err());
        assert!(p.set("granted0", Capability::Microphone, true, &ANY, "", 0).is_ok(), "another capability for a known app");
        assert_eq!(p.log().count(), MAX_LOG);
        let long = "x".repeat(1000);
        p.set("granted0", Capability::Microphone, false, &ANY, "", 0).unwrap();
        p.ask(Asker::new(&long, ""), Capability::Notify, &ANY, &long, 0);
        assert!(p.pending().iter().all(|r| r.app_id.len() <= MAX_APP_ID && r.reason.len() <= 512));
        let many = GrantScope { apps: (0..40).map(|i| format!("a{i}")).collect(), for_seconds: 0 };
        p.set("granted1", Capability::InputInjection, true, &many, "", 0).unwrap();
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
