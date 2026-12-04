//! Window status (draft 24): the words every viewer uses for a window's
//! work, and when to tell the user of a change. Pure: presenters decide only
//! how (a title mark, a taskbar's progress, a notification, the screen
//! reader), so the wording and the rule live once.

use pw_proto::common::{WindowStatus, WorkState};

/// The state, or none for a value no known state has (the decoder refuses
/// those, so only a status built by hand gets here).
pub fn state(status: &WindowStatus) -> WorkState {
    WorkState::try_from(status.state).unwrap_or(WorkState::None)
}

/// A short mark for the window's title or list entry, or none when there's
/// nothing to show (no status, or idle): "Working 40%", "Waiting for you",
/// "Done", "Failed".
pub fn mark(status: &WindowStatus) -> Option<String> {
    let word = match state(status) {
        WorkState::None | WorkState::Idle => return None,
        WorkState::Working => "Working",
        WorkState::Blocked => "Waiting for you",
        WorkState::Done => "Done",
        WorkState::Error => "Failed",
    };
    Some(match status.progress {
        Some(p) if state(status) == WorkState::Working => format!("{word} {p}%"),
        _ => word.to_string(),
    })
}

/// Something to tell the user: as a notification while they're in another
/// window, or said by the screen reader while they're in this one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alert {
    /// "foot is waiting for you", "Build is done", "Render failed".
    pub summary: String,
    /// The app's message (may be empty).
    pub body: String,
    /// 0 low, 1 normal, 2 critical (as notifications'): waiting on the user
    /// is critical, so it isn't held back by do-not-disturb's quieter rules.
    pub urgency: u32,
}

impl Alert {
    /// One line for the screen reader.
    pub fn spoken(&self) -> String {
        if self.body.is_empty() { self.summary.clone() } else { format!("{}: {}", self.summary, self.body) }
    }
}

/// What to tell the user as a window's work goes from `previous` to `now`,
/// if anything: only on starting to wait on them, finishing or failing.
/// Working, idle and progress are shown, never told, and the same state
/// again (a new message while still waiting) isn't told twice. `name` is
/// the window's title (or its app's name when it has none).
pub fn alert(name: &str, previous: WorkState, now: &WindowStatus) -> Option<Alert> {
    let state = state(now);
    if state == previous {
        return None;
    }
    let (what, urgency) = match state {
        WorkState::Blocked => ("is waiting for you", 2),
        WorkState::Done => ("is done", 1),
        WorkState::Error => ("failed", 1),
        WorkState::None | WorkState::Idle | WorkState::Working => return None,
    };
    let name = if name.trim().is_empty() { "A window" } else { name };
    Some(Alert { summary: format!("{name} {what}"), body: now.message.clone(), urgency })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(state: WorkState, progress: Option<u32>, message: &str) -> WindowStatus {
        WindowStatus { state: state as i32, progress, message: message.into() }
    }

    const ALL: [WorkState; 6] =
        [WorkState::None, WorkState::Idle, WorkState::Working, WorkState::Blocked, WorkState::Done, WorkState::Error];

    #[test]
    fn marks_show_work_and_its_progress_and_nothing_when_idle() {
        assert_eq!(mark(&status(WorkState::Working, Some(40), "")).as_deref(), Some("Working 40%"));
        assert_eq!(mark(&status(WorkState::Working, None, "")).as_deref(), Some("Working"));
        assert_eq!(mark(&status(WorkState::Blocked, Some(40), "")).as_deref(), Some("Waiting for you"), "progress only while working");
        assert_eq!(mark(&status(WorkState::Done, None, "")).as_deref(), Some("Done"));
        assert_eq!(mark(&status(WorkState::Error, None, "")).as_deref(), Some("Failed"));
        assert_eq!(mark(&status(WorkState::Idle, Some(3), "")), None);
        assert_eq!(mark(&WindowStatus::default()), None);
        assert_eq!(mark(&WindowStatus { state: 99, ..Default::default() }), None, "an unknown state shows nothing");
    }

    /// Every pair of states (listable, so all of them): told exactly when
    /// the state changes into waiting, done or failed.
    #[test]
    fn the_user_is_told_only_on_starting_to_wait_finishing_or_failing() {
        for previous in ALL {
            for now in ALL {
                let told = alert("claude", previous, &status(now, None, "Allow Bash(cargo test)?"));
                let expected = previous != now && matches!(now, WorkState::Blocked | WorkState::Done | WorkState::Error);
                assert_eq!(told.is_some(), expected, "{previous:?} -> {now:?}");
            }
        }
        let waiting = alert("claude", WorkState::Working, &status(WorkState::Blocked, None, "Allow Bash(cargo test)?")).unwrap();
        assert_eq!(waiting.summary, "claude is waiting for you");
        assert_eq!(waiting.urgency, 2);
        assert_eq!(waiting.spoken(), "claude is waiting for you: Allow Bash(cargo test)?");
        let done = alert("", WorkState::Working, &status(WorkState::Done, None, "")).unwrap();
        assert_eq!(done.spoken(), "A window is done", "an untitled window is still named");
    }
}
