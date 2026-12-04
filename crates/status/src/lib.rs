//! Program status records (AP/VP draft 24): OSC 7501's, the Program Status
//! Protocol (revision 0.4). What a window's programs say they're doing, kept
//! as a tree of records by id, as the host keeps them for viewers attaching
//! later and viewers keep them to show; the most pressing of them; the words
//! every viewer uses and when to tell the user; and, in [`osc`], the parser
//! a relay uses to read reports from a program's terminal output.
//!
//! Pure: no I/O, clocks or globals. "Recent" is the order records were set.

pub mod osc;

use pw_proto::common::{BlockedKind, StatusRecord, WorkState};
pub use pw_proto::records::MAX_STATUS_RECORDS;

/// What [`Records::apply`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Applied {
    /// Nothing: the same record again, or a clear of nothing.
    Unchanged,
    /// Set or cleared. `evicted`: records that went to make room (the least
    /// recently set with none beneath them), which viewers must be told of
    /// as clears before this record.
    Changed { before: Option<StatusRecord>, evicted: Vec<String> },
}

/// A window's records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Records {
    /// Bound: `limit` (MAX_STATUS_RECORDS in production); past it, the least recently set record with none beneath it goes (`Applied::Changed::evicted`).
    /// Each with the order it was set in.
    list: Vec<(StatusRecord, u64)>,
    limit: usize,
    next: u64,
}

impl Default for Records {
    fn default() -> Self {
        Records::new(MAX_STATUS_RECORDS)
    }
}

/// Whether `id` is `ancestor` or beneath it (every id is beneath the root, "").
pub fn under(id: &str, ancestor: &str) -> bool {
    ancestor.is_empty()
        || id == ancestor
        || (id.len() > ancestor.len() && id.starts_with(ancestor) && id.as_bytes()[ancestor.len()] == b'/')
}

/// A record's state (none for a clear, or a value no state has).
pub fn state(r: &StatusRecord) -> WorkState {
    WorkState::try_from(r.state).unwrap_or(WorkState::None)
}

/// How pressing a state is: waiting on the user first, then failures, work
/// under way, finished work, and rest.
fn rank(s: WorkState) -> u8 {
    match s {
        WorkState::Blocked => 5,
        WorkState::Error => 4,
        WorkState::Working => 3,
        WorkState::Done => 2,
        WorkState::Idle => 1,
        WorkState::None => 0,
    }
}

impl Records {
    /// At most `limit` records (at least 1).
    pub fn new(limit: usize) -> Records {
        Records { list: Vec::new(), limit: limit.max(1), next: 0 }
    }

    pub fn iter(&self) -> impl Iterator<Item = &StatusRecord> {
        self.list.iter().map(|(r, _)| r)
    }

    pub fn len(&self) -> usize {
        self.list.len()
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    pub fn get(&self, id: &str) -> Option<&StatusRecord> {
        self.list.iter().find(|(r, _)| r.id == id).map(|(r, _)| r)
    }

    /// Applies a report (checked on decode): a clear removes the record
    /// and everything beneath it; anything else replaces its record whole.
    pub fn apply(&mut self, record: StatusRecord) -> Applied {
        if state(&record) == WorkState::None {
            let before = self.get(&record.id).cloned();
            let had = self.list.len();
            self.list.retain(|(r, _)| !under(&r.id, &record.id));
            return if self.list.len() == had { Applied::Unchanged } else { Applied::Changed { before, evicted: Vec::new() } };
        }
        let order = self.next;
        self.next += 1;
        if let Some(slot) = self.list.iter_mut().find(|(r, _)| r.id == record.id) {
            if slot.0 == record {
                return Applied::Unchanged;
            }
            let before = std::mem::replace(slot, (record, order)).0;
            return Applied::Changed { before: Some(before), evicted: Vec::new() };
        }
        let mut evicted = Vec::new();
        while self.list.len() >= self.limit {
            // A leaf always exists in a finite tree; the new record isn't in it yet.
            let leaf = (0..self.list.len())
                .filter(|&i| !self.list.iter().any(|(r, _)| r.id != self.list[i].0.id && under(&r.id, &self.list[i].0.id)))
                .min_by_key(|&i| self.list[i].1)
                .expect("a record with none beneath it");
            evicted.push(self.list.remove(leaf).0.id);
        }
        self.list.push((record, order));
        Applied::Changed { before: None, evicted }
    }

    /// Forgets the record with this id alone (not those beneath it).
    pub fn remove(&mut self, id: &str) -> Option<StatusRecord> {
        let i = self.list.iter().position(|(r, _)| r.id == id)?;
        Some(self.list.remove(i).0)
    }

    /// The program a record speaks for: its own app, else its nearest
    /// ancestor's (empty: none says).
    pub fn app_of<'a>(&'a self, record: &'a StatusRecord) -> &'a str {
        if !record.app.is_empty() {
            return &record.app;
        }
        let mut id = record.id.as_str();
        while !id.is_empty() {
            id = id.rfind('/').map_or("", |i| &id[..i]);
            if let Some(r) = self.get(id).filter(|r| !r.app.is_empty()) {
                return &r.app;
            }
        }
        ""
    }

    /// The most pressing record: waiting on the user, then failed, working,
    /// done, idle; of equals, the most recently set.
    pub fn pressing(&self) -> Option<&StatusRecord> {
        self.list.iter().max_by_key(|(r, order)| (rank(state(r)), *order)).map(|(r, _)| r)
    }

    /// At a shell prompt or when the program goes (OSC 7501's lifetimes):
    /// working and blocked records end. Their ids, removed.
    pub fn end_work(&mut self) -> Vec<String> {
        let mut ended = Vec::new();
        self.list.retain(|(r, _)| {
            let ends = matches!(state(r), WorkState::Working | WorkState::Blocked);
            if ends {
                ended.push(r.id.clone());
            }
            !ends
        });
        ended
    }
}

/// A short mark for the window's title or list entry from its most pressing
/// record, or none when there's nothing to show (no records, or at rest):
/// "Working 40%", "Waiting for you", "Done", "Failed".
pub fn mark(records: &Records) -> Option<String> {
    let r = records.pressing()?;
    let word = match state(r) {
        WorkState::None | WorkState::Idle => return None,
        WorkState::Working => "Working",
        WorkState::Blocked => "Waiting for you",
        WorkState::Done => "Done",
        WorkState::Error => "Failed",
    };
    Some(match r.progress {
        Some(p) if state(r) == WorkState::Working => format!("{word} {p}%"),
        _ => word.to_string(),
    })
}

/// Something to tell the user: as a notification while they're in another
/// window, or said by the screen reader while they're in this one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alert {
    /// "claude needs your permission", "cargo is done", "Agent failed".
    pub summary: String,
    /// The record's title and message (either may be absent).
    pub body: String,
    /// 0 low, 1 normal, 2 critical (as notifications'): waiting on the user
    /// is critical, so do-not-disturb's quieter rules don't hold it back.
    pub urgency: u32,
}

impl Alert {
    /// One line for the screen reader.
    pub fn spoken(&self) -> String {
        if self.body.is_empty() { self.summary.clone() } else { format!("{}: {}", self.summary, self.body) }
    }
}

/// What to tell the user as a record goes from `before` to `now`, if
/// anything: only on starting to wait on them, finishing or failing (OSC
/// 7501's blocked, done and error), never for work, progress or rest, and
/// not again for the same state with a new message. `name`: who's speaking,
/// the record's app ([`Records::app_of`]) or else the window's title.
pub fn alert(name: &str, before: Option<&StatusRecord>, now: &StatusRecord) -> Option<Alert> {
    let state = state(now);
    if before.is_some_and(|b| self::state(b) == state) {
        return None;
    }
    let kind = BlockedKind::try_from(now.kind).unwrap_or(BlockedKind::Unspecified);
    let (what, urgency) = match (state, kind) {
        (WorkState::Blocked, BlockedKind::Permission) => ("needs your permission", 2),
        (WorkState::Blocked, BlockedKind::Question) => ("has a question", 2),
        (WorkState::Blocked, BlockedKind::Auth) => ("needs you to sign in", 2),
        (WorkState::Blocked, BlockedKind::Unspecified) => ("is waiting for you", 2),
        (WorkState::Done, _) => ("is done", 1),
        (WorkState::Error, _) => ("failed", 1),
        (WorkState::None | WorkState::Idle | WorkState::Working, _) => return None,
    };
    let name = if name.trim().is_empty() { "A window" } else { name };
    let body = match (now.title.is_empty(), now.message.is_empty()) {
        (false, false) => format!("{}: {}", now.title, now.message),
        (false, true) => now.title.clone(),
        _ => now.message.clone(),
    };
    Some(Alert { summary: format!("{name} {what}"), body, urgency })
}

/// Whether a record needs the user (an alert of it stays up while it does).
pub fn needs_user(r: &StatusRecord) -> bool {
    matches!(state(r), WorkState::Blocked | WorkState::Done | WorkState::Error)
}

#[cfg(test)]
mod tests;
