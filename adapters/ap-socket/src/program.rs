//! Who a connection is (draft 26), from the kernel rather than the app: the
//! process at the other end of the socket, named as the user would know it.
//! A sandboxed (Flatpak) app by its app id, which its sandbox vouches for;
//! anything else by its executable's path. Capability grants are for the
//! program that asked, so another program claiming the same app id is
//! asked again.
//!
//! Processes of the same user can't be told apart for sure (one can run
//! another's executable, or trace it): this stops a program passing itself
//! off as another by app id alone, not a determined one running as you.
//! Sandboxed apps are known for sure.

/// The program `pid` is, or none if it can't be read (it went, or /proc
/// isn't there).
pub fn of(pid: u32) -> Option<String> {
    let flatpak = std::fs::read_to_string(format!("/proc/{pid}/root/.flatpak-info")).ok();
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    Some(name(&exe.to_string_lossy(), flatpak.as_deref()))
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
    fn this_process_is_named_by_its_executable() {
        let me = of(std::process::id()).expect("this process");
        assert_eq!(me, std::env::current_exe().unwrap().to_string_lossy());
    }
}
