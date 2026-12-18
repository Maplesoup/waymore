//! Apps' actions (draft 49) for bridged apps: the `[Desktop Action]`
//! groups of the app's `.desktop` file (found as its icon is,
//! `icons.rs`), named by its `Actions` key. Each becomes an AP action whose
//! label is the group's `Name`; invoking one runs the group's `Exec` on the
//! bridge's display, as a launcher would. See docs/design/app-actions.md.

use pw_libap::AppAction;
use pw_proto::records::{MAX_ACTION_ID, MAX_ACTIONS, MAX_NAME};

/// One action: what the app is told, and the command it runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopAction {
    pub action: AppAction,
    pub command: Vec<String>,
}

/// The actions a `.desktop` file declares (at most [`MAX_ACTIONS`]; ones
/// without a name or a command, or with ids or names too long, left out).
pub fn of_desktop_file(text: &str) -> Vec<DesktopAction> {
    let Some(listed) = value(text, "Desktop Entry", "Actions") else { return Vec::new() };
    let mut found: Vec<DesktopAction> = Vec::new();
    for id in listed.split(';').map(str::trim).filter(|i| !i.is_empty()) {
        if found.len() == MAX_ACTIONS || id.len() > MAX_ACTION_ID || found.iter().any(|f| f.action.id == id) {
            continue;
        }
        let group = format!("Desktop Action {id}");
        let (Some(label), Some(exec)) = (value(text, &group, "Name"), value(text, &group, "Exec")) else { continue };
        let command = exec_command(&exec);
        if label.len() > MAX_NAME || command.is_empty() {
            continue;
        }
        found.push(DesktopAction { action: AppAction { id: id.to_string(), label }, command });
    }
    found
}

/// A key's value in a group of a desktop file (its unlocalized one),
/// with the spec's string escapes undone.
fn value(text: &str, group: &str, key: &str) -> Option<String> {
    let mut in_group = false;
    for line in text.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            in_group = name == group;
        } else if in_group
            && let Some((k, v)) = line.split_once('=')
            && k.trim() == key
            && !v.trim().is_empty()
        {
            return Some(unescape(v.trim()));
        }
    }
    None
}

/// The desktop entry spec's escapes in string values: `\s`, `\n`, `\t`,
/// `\r`, `\\`.
fn unescape(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(other) => out.extend(['\\', other]),
            None => out.push('\\'),
        }
    }
    out
}

/// An `Exec` value as a program and its arguments: split at spaces outside
/// double quotes (in which `\"`, `` \` ``, `\$` and `\\` stand for
/// themselves), field codes for files and URLs (`%f`, `%U`, ...) and the
/// icon, name and file (`%i`, `%c`, `%k`) dropped (an action is run with
/// none), `%%` a percent sign.
pub fn exec_command(exec: &str) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    let mut arg: Option<String> = None;
    let mut chars = exec.chars();
    let mut quoted = false;
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                quoted = !quoted;
                arg.get_or_insert_with(String::new);
            }
            '\\' if quoted => {
                if let Some(next) = chars.next() {
                    arg.get_or_insert_with(String::new).push(next);
                }
            }
            ' ' | '\t' if !quoted => args.extend(arg.take()),
            c => arg.get_or_insert_with(String::new).push(c),
        }
    }
    args.extend(arg);
    args.into_iter()
        .filter_map(|a| {
            if a.len() == 2 && a.starts_with('%') && "fFuUdDnNickvm".contains(&a[1..]) {
                return None;
            }
            Some(field_codes(&a))
        })
        .collect()
}

/// Field codes inside an argument: `%%` a percent sign, others dropped.
fn field_codes(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len());
    let mut chars = arg.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        if let Some('%') = chars.next() {
            out.push('%');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_desktop_files_actions_are_its_listed_groups() {
        let file = "[Desktop Entry]\nName=Editor\nExec=editor %F\nActions=new-window;private;broken;new-window;\n\n\
                    [Desktop Action new-window]\nName=New Window\nName[de]=Neues Fenster\nExec=editor --new-window %U\n\n\
                    [Desktop Action private]\nName=New\\sPrivate Window\nExec=\"/opt/my editor/editor\" --private \"a \\\"b\\\"\" 100%%\n\n\
                    [Desktop Action broken]\nName=No command\n\n[Desktop Action unlisted]\nName=Hidden\nExec=hidden\n";
        let found = of_desktop_file(file);
        let ids: Vec<&str> = found.iter().map(|a| a.action.id.as_str()).collect();
        assert_eq!(ids, ["new-window", "private"], "listed, with a command, once each");
        assert_eq!(found[0].action.label, "New Window", "the unlocalized name");
        assert_eq!(found[0].command, ["editor", "--new-window"], "no files or URLs");
        assert_eq!(found[1].action.label, "New Private Window");
        assert_eq!(found[1].command, ["/opt/my editor/editor", "--private", "a \"b\"", "100%"]);
        assert!(of_desktop_file("[Desktop Entry]\nName=Plain\n").is_empty());
    }

    #[test]
    fn at_most_the_protocols_number_of_actions_are_kept() {
        let mut file = String::from("[Desktop Entry]\nActions=");
        for i in 0..MAX_ACTIONS + 4 {
            file.push_str(&format!("a{i};"));
        }
        for i in 0..MAX_ACTIONS + 4 {
            file.push_str(&format!("\n[Desktop Action a{i}]\nName=A {i}\nExec=app {i}\n"));
        }
        assert_eq!(of_desktop_file(&file).len(), MAX_ACTIONS);
    }
}
