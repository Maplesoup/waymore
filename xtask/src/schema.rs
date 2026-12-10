//! `cargo xtask check-schema`: the schema against the last released one,
//! with `buf breaking` (docs/design/schema-format.md: within a protocol
//! version, only additions).
//!
//! The baseline is buf's image of the schema as last released
//! (`proto/schema/baseline.json`: descriptors, without comments), kept in
//! the repository, so the check needs no git history. The rules are buf's
//! strictest set, FILE (`proto/schema/buf.yaml`): no field, message, enum
//! value or service removed, renamed, renumbered or retyped, and no type
//! moved between files or packages, since that renames generated code.
//!
//! - **Additions pass.**
//! - **Breaks fail.** A deliberate one (a new draft that breaks, or a new
//!   protocol version) records the new baseline in the same commit:
//!   `cargo xtask check-schema --update`, so the break shows in its diff.
//!
//! Without `buf` installed the check is skipped with a note, as cargo-deny
//! and Kani are.

use std::{
    path::{Path, PathBuf},
    process::Command,
};

/// The schema's directory (a buf module) and its baseline, from the
/// workspace root.
pub const SCHEMA: &str = "proto/schema";
pub const BASELINE: &str = "proto/schema/baseline.json";

/// Whether `buf` runs here.
pub fn installed() -> bool {
    Command::new("buf").arg("--version").output().is_ok_and(|o| o.status.success())
}

/// The schema at `dir` as buf's image, pretty JSON (so diffs show what
/// changed), without comments.
pub fn image(dir: &Path) -> Result<String, String> {
    let out = Command::new("buf")
        .arg("build")
        .arg(dir)
        .args(["--exclude-source-info", "-o", "-#format=json"])
        .output()
        .map_err(|e| format!("buf build: {e}"))?;
    if !out.status.success() {
        return Err(format!("buf build: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("buf build's image: {e}"))?;
    let mut text = serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?;
    text.push('\n');
    Ok(text)
}

/// buf's complaints about the schema at `dir` against the image at
/// `against`: empty if it only adds.
pub fn breaks(dir: &Path, against: &Path) -> Result<Vec<String>, String> {
    let out =
        Command::new("buf").arg("breaking").arg(dir).arg("--against").arg(against).output().map_err(|e| format!("buf breaking: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let found: Vec<String> = text.lines().filter(|l| !l.trim().is_empty()).map(str::to_string).collect();
    match (out.status.success(), found.is_empty()) {
        (true, _) => Ok(Vec::new()),
        // buf failed without saying what broke: it couldn't run.
        (false, true) => Err(format!("buf breaking: {}", String::from_utf8_lossy(&out.stderr).trim())),
        (false, false) => Ok(found),
    }
}

/// Checks (or with `update`, records) the schema. Returns whether it passes.
pub fn check(root: &Path, update: bool) -> bool {
    if !installed() {
        eprintln!("check-schema: buf isn't installed, skipping the schema's compatibility (https://buf.build/docs/installation)");
        return true;
    }
    let (dir, baseline): (PathBuf, PathBuf) = (root.join(SCHEMA), root.join(BASELINE));
    if update {
        return match image(&dir).and_then(|i| std::fs::write(&baseline, i).map_err(|e| e.to_string())) {
            Ok(()) => {
                println!("check-schema: recorded {BASELINE}");
                true
            }
            Err(e) => {
                eprintln!("check-schema: {e}");
                false
            }
        };
    }
    if !baseline.exists() {
        eprintln!("check-schema: no {BASELINE} (record one with --update)");
        return false;
    }
    match breaks(&dir, &baseline) {
        Ok(found) if found.is_empty() => true,
        Ok(found) => {
            for line in &found {
                eprintln!("check-schema: {line}");
            }
            eprintln!(
                "check-schema: the schema breaks compatibility with {BASELINE}; for a deliberate break (a new draft or version), record it with --update"
            );
            false
        }
        Err(e) => {
            eprintln!("check-schema: {e}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A copy of the schema, changed by `edit`, in a directory of its own.
    fn changed(name: &str, edit: impl Fn(&str) -> String) -> PathBuf {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let dir = std::env::temp_dir().join(format!("pw-schema-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for file in ["buf.yaml", "ap.proto", "common.proto", "vp.proto"] {
            let text = std::fs::read_to_string(root.join(SCHEMA).join(file)).unwrap();
            let text = if file == "common.proto" { edit(&text) } else { text };
            std::fs::write(dir.join(file), text).unwrap();
        }
        dir
    }

    /// A change to common.proto: its name, the edit, whether it passes.
    type Case = (&'static str, fn(&str) -> String, bool);

    /// The schema as it is passes against its baseline; a field added
    /// passes; a field removed, renumbered or retyped, or a message renamed,
    /// fails. Run with buf installed.
    #[test]
    fn additions_pass_and_breaks_are_found() {
        if !installed() {
            return println!("buf isn't installed: skipped");
        }
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let baseline = root.join(BASELINE);
        assert_eq!(breaks(&root.join(SCHEMA), &baseline), Ok(Vec::new()), "the schema against its baseline");
        let common = std::fs::read_to_string(root.join(SCHEMA).join("common.proto")).unwrap();
        assert!(
            common.contains("message GpuBuffer {\n  uint32 width = 1;\n") && common.contains("repeated GpuPlane planes"),
            "the edits below apply"
        );
        let cases: [Case; 5] = [
            ("added", |t| t.replacen("message GpuBuffer {\n", "message GpuBuffer {\n  uint32 depth = 99;\n", 1), true),
            ("removed", |t| t.replacen("message GpuBuffer {\n  uint32 width = 1;\n", "message GpuBuffer {\n", 1), false),
            (
                "renumbered",
                |t| t.replacen("message GpuBuffer {\n  uint32 width = 1;\n", "message GpuBuffer {\n  uint32 width = 98;\n", 1),
                false,
            ),
            (
                "retyped",
                |t| t.replacen("message GpuBuffer {\n  uint32 width = 1;\n", "message GpuBuffer {\n  uint64 width = 1;\n", 1),
                false,
            ),
            (
                "renamed",
                |t| {
                    t.replacen("message GpuPlane {", "message GpuPlaneOf {", 1)
                        .replace("repeated GpuPlane planes", "repeated GpuPlaneOf planes")
                },
                false,
            ),
        ];
        for (name, edit, passes) in cases {
            let dir = changed(name, edit);
            let found = breaks(&dir, &baseline).unwrap();
            assert_eq!(found.is_empty(), passes, "{name}: {found:?}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
