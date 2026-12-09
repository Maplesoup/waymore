//! The Rust half of `cargo xtask check-abi`: libap's Rust crate against the
//! last released one, with `cargo-semver-checks` (Stage 3's ABI check).
//!
//! `lib/ap/semver.baseline` records the release: the commit and the crate's
//! version. The check builds both and fails on any change that would need a
//! major release, unless the crate's major version went up (a planned
//! break). `--update` records the current commit and version when releasing.
//! Without `cargo-semver-checks` installed, the check is skipped with a note.

use std::{path::Path, process::Command};

/// The crate checked, and its baseline from the workspace root.
pub const CRATE: &str = "pw-libap";
pub const BASELINE: &str = "lib/ap/semver.baseline";

/// A release: the commit and the crate's version then.
#[derive(Debug, PartialEq, Eq)]
pub struct Release {
    pub rev: String,
    pub version: String,
}

/// Reads a baseline file's "rev <commit>" and "version <x.y.z>" lines.
pub fn read(text: &str) -> Result<Release, String> {
    let (mut rev, mut version) = (None, None);
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        match line.split_once(' ') {
            Some(("rev", r)) => rev = Some(r.trim().to_string()),
            Some(("version", v)) => version = Some(v.trim().to_string()),
            _ => return Err(format!("baseline: {line}")),
        }
    }
    Ok(Release { rev: rev.ok_or("baseline: no rev")?, version: version.ok_or("baseline: no version")? })
}

pub fn write(release: &Release) -> String {
    format!(
        "# libap's Rust crate as last released (cargo xtask check-abi --update rewrites it).\nrev {}\nversion {}\n",
        release.rev, release.version
    )
}

/// The release type to check as: a minor release, unless the major
/// version went up (a planned break, checked as a major release).
pub fn release_type(baseline: &str, now: &str) -> &'static str {
    let major = |v: &str| v.split('.').next().and_then(|m| m.parse::<u64>().ok()).unwrap_or(0);
    if major(now) > major(baseline) { "major" } else { "minor" }
}

fn crate_version(root: &Path) -> Result<String, String> {
    let out = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .current_dir(root)
        .output()
        .map_err(|e| e.to_string())?;
    let meta: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
    meta["packages"]
        .as_array()
        .and_then(|ps| ps.iter().find(|p| p["name"] == CRATE))
        .and_then(|p| p["version"].as_str())
        .map(str::to_string)
        .ok_or_else(|| format!("{CRATE} isn't in the workspace"))
}

/// Checks (or with `update`, records) the crate. Returns whether it passes.
pub fn check(root: &Path, update: bool) -> bool {
    let baseline = root.join(BASELINE);
    let version = match crate_version(root) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("check-abi: {CRATE}: {e}");
            return false;
        }
    };
    if update {
        let rev = Command::new("git").args(["rev-parse", "HEAD"]).current_dir(root).output();
        let rev = match rev {
            Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
            _ => {
                eprintln!("check-abi: {CRATE}: no git commit to record");
                return false;
            }
        };
        if let Err(e) = std::fs::write(&baseline, write(&Release { rev, version })) {
            eprintln!("check-abi: writing {}: {e}", baseline.display());
            return false;
        }
        return true;
    }
    let release = match std::fs::read_to_string(&baseline).map_err(|e| e.to_string()).and_then(|t| read(&t)) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("check-abi: {}: {e} (record one with --update)", baseline.display());
            return false;
        }
    };
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let installed = Command::new(&cargo).args(["semver-checks", "--version"]).output().is_ok_and(|o| o.status.success());
    if !installed {
        eprintln!(
            "check-abi: cargo-semver-checks isn't installed, skipping {CRATE}'s Rust API (cargo install --locked cargo-semver-checks)"
        );
        return true;
    }
    let kind = release_type(&release.version, &version);
    if kind == "major" {
        println!("check-abi: {CRATE}: a planned break ({} -> {version}); record with --update when released", release.version);
    }
    let status = Command::new(&cargo)
        .args(["semver-checks", "-p", CRATE, "--baseline-rev", &release.rev, "--release-type", kind])
        .current_dir(root)
        .status();
    match status {
        Ok(s) if s.success() => true,
        Ok(_) => {
            eprintln!("check-abi: {CRATE}: an unplanned break of the Rust API (raise its major version for a deliberate one)");
            false
        }
        Err(e) => {
            eprintln!("check-abi: {CRATE}: cargo semver-checks: {e}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn baselines_round_trip_and_breaks_are_planned_by_the_major_version() {
        let r = Release { rev: "1cf4efb".into(), version: "1.2.0".into() };
        assert_eq!(read(&write(&r)), Ok(r));
        assert!(read("rev abc\n").is_err());
        assert!(read("rev abc\nversion 1.0.0\nother\n").is_err());
        assert_eq!(release_type("1.2.0", "1.3.0"), "minor");
        assert_eq!(release_type("1.2.0", "1.2.0"), "minor");
        assert_eq!(release_type("1.2.0", "2.0.0"), "major");
        assert_eq!(release_type("0.0.0", "0.0.0"), "minor");
    }
}
