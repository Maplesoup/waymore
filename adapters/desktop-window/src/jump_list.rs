//! Apps' actions (draft 49) where Windows offers a program's: each remote
//! app's jump list (right-click its taskbar button) lists its actions as
//! tasks. Its windows are grouped as `Waymore.<app id>`
//! (`windows_taskbar.rs`), so its jump list is that id's.
//!
//! A task runs this viewer again, with the arguments it was started with
//! and `--action APP ACTION`. That process hands the action to the viewer
//! already running with those arguments, over a named pipe whose name
//! comes from them ([`pass_on`]), and ends; with none running, it runs as
//! the viewer itself and invokes the action once the host has told it that
//! app's actions ([`JumpLists::new`]'s `pending`). Elsewhere, nothing yet
//! (macOS's dock menus would be the place).

use std::sync::Mutex;

use pw_proto::common::AppAction;
use pw_viewer_sdk::UiEvent;
use tokio::sync::mpsc::UnboundedSender;

/// The arguments a viewer's tasks start it with: its own, without
/// `--action`'s (each task adds its own) or `--pair`'s (a code is good once).
pub fn relaunch_args(args: &[String]) -> Vec<String> {
    let mut kept = Vec::with_capacity(args.len());
    let mut skip = 0;
    for a in args {
        if skip > 0 {
            skip -= 1;
            continue;
        }
        match a.as_str() {
            "--action" => skip = 2,
            "--pair" => skip = 1,
            _ if a.starts_with("--pair=") => {}
            _ => kept.push(a.clone()),
        }
    }
    kept
}

/// The pipe a viewer started with `args` (as [`relaunch_args`] gives them)
/// hears actions on: one per user's session and arguments, so a task
/// reaches the viewer attached to the host whose app it is.
pub fn pipe_name(args: &[String]) -> String {
    // FNV-1a over the arguments, each ended by a NUL.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in args.iter().flat_map(|a| a.bytes().chain([0])) {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    format!(r"\\.\pipe\waymore-viewer-{hash:016x}")
}

/// What a task's process says over the pipe: the app id and the action,
/// each on a line.
pub fn message(app_id: &str, action: &str) -> String {
    format!("{app_id}\n{action}\n")
}

/// The app id and action a message names, if it's one.
pub fn parse(message: &str) -> Option<(String, String)> {
    let mut lines = message.lines();
    let (app_id, action) = (lines.next()?, lines.next()?);
    let fits = |s: &str, most: usize| !s.is_empty() && s.len() <= most && !s.contains('\n');
    (fits(app_id, pw_proto::records::MAX_NAME) && fits(action, pw_proto::records::MAX_ACTION_ID))
        .then(|| (app_id.to_string(), action.to_string()))
}

/// Arguments as one Windows command line (CommandLineToArgvW's rules):
/// quoted where they hold spaces, tabs or quotes, backslashes before a
/// quote doubled.
pub fn command_line(args: &[String]) -> String {
    let mut line = String::new();
    for a in args {
        if !line.is_empty() {
            line.push(' ');
        }
        if !a.is_empty() && !a.contains([' ', '\t', '"', '\n']) {
            line.push_str(a);
            continue;
        }
        line.push('"');
        let mut backslashes = 0;
        for c in a.chars() {
            match c {
                '\\' => backslashes += 1,
                '"' => {
                    line.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                    line.push('"');
                    backslashes = 0;
                }
                c => {
                    line.extend(std::iter::repeat_n('\\', backslashes));
                    line.push(c);
                    backslashes = 0;
                }
            }
        }
        line.extend(std::iter::repeat_n('\\', backslashes * 2));
        line.push('"');
    }
    line
}

/// Hands an action to the viewer running with `args` (as
/// [`relaunch_args`] gives them): whether one took it.
pub fn pass_on(args: &[String], app_id: &str, action: &str) -> bool {
    #[cfg(windows)]
    {
        crate::windows_jump::send(&pipe_name(args), &message(app_id, action))
    }
    #[cfg(not(windows))]
    {
        let _ = (args, app_id, action);
        false
    }
}

/// The viewer's jump lists, and the pipe it hears its tasks on.
pub struct JumpLists {
    ui: UnboundedSender<UiEvent>,
    /// The action this process was started to invoke, until the host has
    /// told it that app's actions.
    pending: Mutex<Option<(String, String)>>,
    #[cfg(windows)]
    lists: crate::windows_jump::Lists,
}

impl JumpLists {
    /// Tasks that start this viewer with `args` (as [`relaunch_args`]
    /// gives them) and an action; their actions heard on the pipe go to
    /// `ui`, as does `pending` once its app's actions are known.
    pub fn new(ui: UnboundedSender<UiEvent>, args: Vec<String>, pending: Option<(String, String)>) -> JumpLists {
        #[cfg(windows)]
        let lists = crate::windows_jump::Lists::start(ui.clone(), args);
        #[cfg(not(windows))]
        let _ = args;
        JumpLists {
            ui,
            pending: Mutex::new(pending),
            #[cfg(windows)]
            lists,
        }
    }

    /// The apps named `app_id` have these actions (none: none).
    pub(crate) fn set(&self, app_id: &str, actions: &[AppAction]) {
        #[cfg(windows)]
        self.lists.set(app_id, actions);
        let mut pending = self.pending.lock().unwrap();
        if pending.as_ref().is_some_and(|(app, action)| app == app_id && actions.iter().any(|a| a.id == *action))
            && let Some((app_id, action)) = pending.take()
        {
            let _ = self.ui.send(UiEvent::InvokeAction { app_id, action });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(s: &[&str]) -> Vec<String> {
        s.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn tasks_start_the_viewer_as_it_was_started_but_for_its_action_and_pairing() {
        let args = strings(&["--connect", "10.0.0.2:4434", "--pair", "ABCD", "--action", "foot", "new", "--desktop", "--pair=XY"]);
        assert_eq!(relaunch_args(&args), strings(&["--connect", "10.0.0.2:4434", "--desktop"]));
        let a = pipe_name(&relaunch_args(&args));
        assert_eq!(a, pipe_name(&strings(&["--connect", "10.0.0.2:4434", "--desktop"])), "the same pipe");
        assert_ne!(a, pipe_name(&strings(&["--connect", "10.0.0.3:4434", "--desktop"])), "another host's");
        assert_ne!(pipe_name(&strings(&["ab", "c"])), pipe_name(&strings(&["a", "bc"])));
        assert!(a.starts_with(r"\\.\pipe\waymore-viewer-"));
    }

    #[test]
    fn messages_name_an_app_and_an_action() {
        assert_eq!(parse(&message("org.example.Edit", "new")), Some(("org.example.Edit".into(), "new".into())));
        assert_eq!(parse("only one line\n"), None);
        assert_eq!(parse(&message("", "new")), None);
        assert_eq!(parse(&message("a", &"x".repeat(pw_proto::records::MAX_ACTION_ID + 1))), None);
    }

    #[test]
    fn arguments_are_quoted_as_windows_reads_them() {
        assert_eq!(command_line(&strings(&["--connect", "1.2.3.4:5"])), "--connect 1.2.3.4:5");
        assert_eq!(command_line(&strings(&["a b", ""])), r#""a b" """#);
        assert_eq!(command_line(&strings(&[r#"say "hi""#])), r#""say \"hi\"""#);
        assert_eq!(command_line(&strings(&[r"C:\a dir\"])), r#""C:\a dir\\""#);
        assert_eq!(command_line(&strings(&[r#"a\"b c"#])), r#""a\\\"b c""#);
        assert_eq!(command_line(&strings(&[r"C:\plain\path"])), r"C:\plain\path", "backslashes alone stay");
    }

    #[test]
    fn a_pending_action_is_invoked_once_its_apps_actions_are_known() {
        let (ui, mut heard) = tokio::sync::mpsc::unbounded_channel();
        let lists = JumpLists::new(ui, Vec::new(), Some(("foot".into(), "new".into())));
        let action = |id: &str| AppAction { id: id.into(), label: id.into() };
        lists.set("other", &[action("new")]);
        lists.set("foot", &[action("old")]);
        assert!(heard.try_recv().is_err(), "not yet");
        lists.set("foot", &[action("old"), action("new")]);
        assert!(matches!(heard.try_recv(), Ok(UiEvent::InvokeAction { app_id, action }) if app_id == "foot" && action == "new"));
        lists.set("foot", &[action("new")]);
        assert!(heard.try_recv().is_err(), "once");
    }
}
