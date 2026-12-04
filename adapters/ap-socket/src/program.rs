//! Who a connection is (draft 26), from the kernel rather than the app: the
//! process at the other end of the socket, named as the user would know it.
//! A sandboxed (Flatpak) app by its app id, which its sandbox vouches for;
//! anything else by its executable's path. Capability grants are for the
//! program that asked, so another program claiming the same app id is
//! asked again.
//!
//! A broker, a program that acts for whoever runs it (pw-mcp, which any
//! coding agent starts), is named for the program behind it too: "/usr/bin/
//! pw-mcp for /usr/lib/node_modules/@anthropic-ai/claude-code/cli.js". So
//! one agent can't use another's grants by running pw-mcp with its app id.
//! Behind means the nearest ancestor that isn't a wrapper (env, nohup,
//! timeout, `sh -c`); an interpreter (node, python...) is named by its
//! script; a path's version folders (2.1.295) read as `*`, so an agent's
//! update keeps its grants.
//!
//! Processes of the same user can't be told apart for sure (one can run
//! another's executable, or trace it): this stops a program passing itself
//! off as another by app id alone, not a determined one running as you.
//! Sandboxed apps are known for sure.

/// The program `pid` is, or none if it can't be read (it went, or /proc
/// isn't there).
pub fn of(pid: u32) -> Option<String> {
    let process = Process::read(pid)?;
    let own = name(&process.exe, process.flatpak.as_deref());
    if process.flatpak.is_some() || !BROKERS.contains(&basename(&process.exe)) {
        return Some(own);
    }
    // A broker: and whom it acts for.
    let mut parent = parent_of(pid);
    for _ in 0..8 {
        let Some(p) = parent.and_then(Process::read) else { break };
        if wrapper(&p.exe, &p.args) {
            parent = parent_of(p.pid);
            continue;
        }
        return Some(format!("{own} for {}", launcher(&p.exe, &p.args, &p.cwd, p.flatpak.as_deref())));
    }
    Some(format!("{own} for an unknown program"))
}

/// Programs that act for whoever runs them.
const BROKERS: [&str; 1] = ["pw-mcp"];
/// Programs that run another and stand between it and its parent.
const WRAPPERS: [&str; 6] = ["env", "nohup", "timeout", "setsid", "stdbuf", "nice"];
const SHELLS: [&str; 5] = ["sh", "bash", "zsh", "dash", "fish"];
/// Programs named by the script they run.
const INTERPRETERS: [&str; 8] = ["node", "nodejs", "bun", "deno", "python", "python3", "ruby", "perl"];

/// What /proc says of a process.
struct Process {
    pid: u32,
    exe: String,
    /// Its arguments, the program's own name first.
    args: Vec<String>,
    cwd: String,
    flatpak: Option<String>,
}

impl Process {
    fn read(pid: u32) -> Option<Process> {
        let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?.to_string_lossy().into_owned();
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let args = cmdline.split(|&b| b == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
        let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).map(|c| c.to_string_lossy().into_owned()).unwrap_or_default();
        let flatpak = std::fs::read_to_string(format!("/proc/{pid}/root/.flatpak-info")).ok();
        Some(Process { pid, exe, args, cwd, flatpak })
    }
}

/// A process's parent, from /proc.
fn parent_of(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // After the command name, which is in parentheses and may hold anything.
    stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok().filter(|&p| p > 1)
}

fn basename(path: &str) -> &str {
    let path = path.strip_suffix(" (deleted)").unwrap_or(path);
    path.rsplit('/').next().unwrap_or(path)
}

/// Whether the process only runs another for its parent: a wrapper, or a
/// shell running a command (`sh -c ...`) rather than one you type into.
pub fn wrapper(exe: &str, args: &[String]) -> bool {
    let base = basename(exe);
    WRAPPERS.contains(&base) || (SHELLS.contains(&base) && args.iter().skip(1).any(|a| a == "-c"))
}

/// The program behind a broker, named: an interpreter by its script (made
/// absolute against `cwd`), anything else as [`name`] does; version
/// folders read as `*`.
pub fn launcher(exe: &str, args: &[String], cwd: &str, flatpak_info: Option<&str>) -> String {
    if flatpak_info.is_some() {
        return name(exe, flatpak_info);
    }
    let base = basename(exe);
    let interpreted = INTERPRETERS.contains(&base) || base.strip_prefix("python3.").is_some_and(|v| v.bytes().all(|b| b.is_ascii_digit()));
    let script = interpreted.then(|| args.iter().skip(1).find(|a| !a.starts_with('-'))).flatten();
    let path = match script {
        Some(s) if s.starts_with('/') => s.clone(),
        Some(s) => format!("{}/{s}", cwd.trim_end_matches('/')),
        None => name(exe, None),
    };
    unversioned(&path)
}

/// A path with its version folders (`2.1.295`, `v1.2`, `1.2.3-beta`) as `*`.
pub fn unversioned(path: &str) -> String {
    let version = |part: &str| {
        let p = part.strip_prefix('v').unwrap_or(part);
        let numbers: Vec<&str> = p.split(['-', '+']).next().unwrap_or("").split('.').collect();
        numbers.len() >= 2 && numbers.iter().all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    };
    path.split('/').map(|part| if version(part) { "*" } else { part }).collect::<Vec<_>>().join("/")
}

/// A program's name from its executable's path and its sandbox's info file
/// (`.flatpak-info`), if it has one.
pub fn name(exe: &str, flatpak_info: Option<&str>) -> String {
    if let Some(id) = flatpak_info.and_then(flatpak_id) {
        return format!("flatpak {id}");
    }
    // An executable replaced while running still names its old path.
    exe.strip_suffix(" (deleted)").unwrap_or(exe).to_string()
}

/// The app id in a `.flatpak-info` file: `name=` under `[Application]`.
fn flatpak_id(info: &str) -> Option<&str> {
    let mut in_application = false;
    for line in info.lines().map(str::trim) {
        if line.starts_with('[') {
            in_application = line == "[Application]";
        } else if in_application && let Some(id) = line.strip_prefix("name=") {
            return Some(id.trim()).filter(|id| !id.is_empty());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_are_named_by_sandbox_else_by_path() {
        assert_eq!(name("/usr/bin/pw-mcp", None), "/usr/bin/pw-mcp");
        assert_eq!(name("/usr/bin/pw-mcp (deleted)", None), "/usr/bin/pw-mcp", "replaced while running");
        let info = "[Application]\nname=org.mozilla.firefox\nruntime=runtime/org.freedesktop.Platform\n\n[Instance]\nname=other\n";
        assert_eq!(name("/app/lib/firefox/firefox", Some(info)), "flatpak org.mozilla.firefox");
        assert_eq!(name("/usr/bin/x", Some("[Instance]\nname=x\n")), "/usr/bin/x", "no app id: by path");
    }

    #[test]
    fn the_program_behind_a_broker_is_named_by_its_script_and_without_versions() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            launcher(
                "/usr/bin/node",
                &args(&["node", "--no-warnings", "/usr/lib/node_modules/@anthropic-ai/claude-code/cli.js"]),
                "/",
                None
            ),
            "/usr/lib/node_modules/@anthropic-ai/claude-code/cli.js"
        );
        assert_eq!(launcher("/usr/bin/python3.12", &args(&["python3", "agent.py"]), "/home/me/bots", None), "/home/me/bots/agent.py");
        assert_eq!(
            launcher("/home/me/.local/share/claude/versions/2.1.295", &args(&["claude"]), "/", None),
            "/home/me/.local/share/claude/versions/*"
        );
        assert_eq!(launcher("/opt/codex/v0.163.0-beta/codex", &args(&["codex"]), "/", None), "/opt/codex/*/codex");
        assert_eq!(unversioned("/usr/lib/python3.12/site.py"), "/usr/lib/python3.12/site.py", "not a version folder");
        assert!(wrapper("/usr/bin/env", &args(&["env", "pw-mcp"])));
        assert!(wrapper("/bin/bash", &args(&["bash", "-c", "pw-mcp"])), "a shell running a command");
        assert!(!wrapper("/bin/bash", &args(&["bash"])), "a shell you type into is who ran it");
    }

    #[test]
    fn this_process_is_named_by_its_executable() {
        let me = of(std::process::id()).expect("this process");
        assert_eq!(me, std::env::current_exe().unwrap().to_string_lossy());
    }
}
