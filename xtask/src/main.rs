//! Repository checks.
//!
//!     cargo xtask check-arch
//!
//! Enforces the code structure from `docs/plan.md` ("Code structure: ports and
//! adapters") and the Wayland-free gate from `CLAUDE.md`, from `cargo metadata`:
//!
//! - Every workspace crate has a layer, from its path: pure (`proto/`,
//!   `crates/`, module cores in `modules/*`, the viewer SDK core in
//!   `sdk/viewer`), shell (`*/shell`), adapter (`adapters/`), library
//!   (`lib/`), bridge (`bridges/`), composition root (`host/`, `viewers/`),
//!   testkit (`testkit/`, with its tools), tool.
//! - Workspace dependencies point inward: pure crates use only pure crates;
//!   shells, adapters and libraries use pure crates; bridges (separate
//!   processes, AP clients) use pure crates and libap; composition roots use
//!   anything but other roots; nothing uses a root, bridge, testkit or tool.
//! - Pure crates depend only on allow-listed external crates (no tokio,
//!   quinn, zstd, rand, ...); shells only on the async runtime and logging.
//! - No crate reaches `wayland-*` or Smithay, except the Wayland bridge, the
//!   Linux guest viewer and its window adapter.

use std::{
    collections::{BTreeMap, BTreeSet},
    process::{Command, ExitCode},
};

use serde_json::Value;

/// External crates pure crates may use (normal dependencies).
const PURE_EXTERNAL: &[&str] = &["bytes", "prost", "thiserror", "xxhash-rust"];
/// ... in build scripts (code generation from the schema).
const PURE_BUILD: &[&str] = &["prost", "prost-build", "protox"];
/// ... in tests.
const PURE_DEV: &[&str] = &["bytes", "proptest"];
/// External crates shells may use.
const SHELL_EXTERNAL: &[&str] = &["tokio", "tracing", "thiserror"];
/// Crates allowed to reach Wayland: the Linux guest viewer and its window adapter.
const WAYLAND_EXCEPTIONS: &[&str] = &["pw-bridge-wayland", "pw-viewer-linux", "pw-winit-window"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Layer {
    Pure,
    Shell,
    Adapter,
    Library,
    Bridge,
    Root,
    Testkit,
    Tool,
}

fn layer(rel: &str) -> Option<Layer> {
    let parts: Vec<&str> = rel.split('/').collect();
    Some(match parts.as_slice() {
        [.., "shell"] => Layer::Shell,
        // The viewer SDK's C ABI composes the SDK with its adapters, as a
        // viewer's root would.
        ["sdk", "viewer", "capi"] => Layer::Root,
        ["proto"] | ["crates", _] | ["modules", _] | ["sdk", "viewer"] => Layer::Pure,
        ["adapters", _] => Layer::Adapter,
        ["lib", _] => Layer::Library,
        ["bridges", _] => Layer::Bridge,
        ["host"] | ["viewers", _] => Layer::Root,
        ["testkit", ..] => Layer::Testkit,
        ["xtask"] => Layer::Tool,
        _ => return None,
    })
}

/// May a crate in layer `from` depend on one in layer `to`?
fn allowed(from: Layer, to: Layer, dev: bool) -> bool {
    use Layer::*;
    match (from, to) {
        (_, Root | Tool | Bridge) => false,
        (Testkit, _) => true,
        (_, Testkit) => false,
        (Pure, Pure) => true,
        (Pure, _) => false,
        (Shell | Adapter | Library, Pure) => true,
        (Shell | Adapter | Library, _) => dev && to == Pure,
        (Bridge, Pure | Library) => true,
        (Bridge, _) => false,
        (Root, _) => true,
        (Tool, _) => false,
    }
}

fn main() -> ExitCode {
    match std::env::args().nth(1).as_deref() {
        Some("check-arch") => check_arch(),
        _ => {
            eprintln!("usage: cargo xtask check-arch");
            ExitCode::FAILURE
        }
    }
}

fn check_arch() -> ExitCode {
    let output = match Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
        .args(["metadata", "--format-version", "1"])
        .output()
    {
        Ok(o) if o.status.success() => o.stdout,
        Ok(o) => {
            eprintln!("cargo metadata failed: {}", String::from_utf8_lossy(&o.stderr));
            return ExitCode::FAILURE;
        }
        Err(e) => {
            eprintln!("running cargo metadata: {e}");
            return ExitCode::FAILURE;
        }
    };
    let meta: Value = serde_json::from_slice(&output).expect("cargo metadata is JSON");
    let root = meta["workspace_root"].as_str().expect("workspace_root").to_string();
    let members: BTreeSet<&str> = meta["workspace_members"].as_array().expect("members").iter().filter_map(Value::as_str).collect();
    let packages = meta["packages"].as_array().expect("packages");
    let mut violations = Vec::new();

    let mut layers: BTreeMap<String, Layer> = BTreeMap::new();
    for p in packages.iter().filter(|p| members.contains(p["id"].as_str().unwrap_or_default())) {
        let name = p["name"].as_str().unwrap_or_default().to_string();
        let manifest = p["manifest_path"].as_str().unwrap_or_default();
        let rel = manifest.strip_prefix(&root).unwrap_or(manifest).trim_start_matches('/').trim_end_matches("/Cargo.toml");
        match layer(rel) {
            Some(l) => {
                layers.insert(name, l);
            }
            None => violations.push(format!("{name} ({rel}) isn't in a known layer: add it to xtask's layer map or move it")),
        }
    }

    for p in packages.iter().filter(|p| layers.contains_key(p["name"].as_str().unwrap_or_default())) {
        let name = p["name"].as_str().unwrap_or_default();
        let from = layers[name];
        for d in p["dependencies"].as_array().into_iter().flatten() {
            let dep = d["name"].as_str().unwrap_or_default();
            let kind = d["kind"].as_str().unwrap_or("normal");
            let dev = kind == "dev";
            if let Some(&to) = layers.get(dep) {
                if !allowed(from, to, dev) {
                    violations.push(format!("{name} ({from:?}) depends on {dep} ({to:?}) [{kind}]: dependencies point inward"));
                }
                continue;
            }
            let ok = match (from, kind) {
                (Layer::Pure, "build") => PURE_BUILD.contains(&dep),
                (Layer::Pure, "dev") => PURE_EXTERNAL.contains(&dep) || PURE_DEV.contains(&dep),
                (Layer::Pure, _) => PURE_EXTERNAL.contains(&dep),
                (Layer::Shell, "dev") => true,
                (Layer::Shell, _) => SHELL_EXTERNAL.contains(&dep),
                _ => true,
            };
            if !ok {
                violations.push(format!("{name} ({from:?}) may not depend on external crate {dep} [{kind}]"));
            }
        }
    }

    // The Wayland-free gate: walk each crate's resolved normal dependencies.
    let nodes: BTreeMap<&str, &Value> =
        meta["resolve"]["nodes"].as_array().expect("resolve").iter().map(|n| (n["id"].as_str().unwrap_or_default(), n)).collect();
    let names: BTreeMap<&str, &str> =
        packages.iter().map(|p| (p["id"].as_str().unwrap_or_default(), p["name"].as_str().unwrap_or_default())).collect();
    for p in packages.iter().filter(|p| layers.contains_key(p["name"].as_str().unwrap_or_default())) {
        let name = p["name"].as_str().unwrap_or_default();
        if WAYLAND_EXCEPTIONS.contains(&name) {
            continue;
        }
        let mut stack = vec![p["id"].as_str().unwrap_or_default()];
        let mut seen = BTreeSet::new();
        while let Some(id) = stack.pop() {
            if !seen.insert(id) {
                continue;
            }
            let dep_name = names.get(id).copied().unwrap_or_default();
            if dep_name.starts_with("wayland-") || dep_name.starts_with("smithay") {
                violations.push(format!("{name} reaches {dep_name}: no Wayland outside the bridge and the guest viewer"));
                break;
            }
            // Only workspace crates' dev and build dependencies are skipped;
            // everything a crate links is followed.
            let Some(node) = nodes.get(id) else { continue };
            for dep in node["deps"].as_array().into_iter().flatten() {
                let linked = dep["dep_kinds"].as_array().into_iter().flatten().any(|k| k["kind"].is_null());
                if linked && let Some(pkg) = dep["pkg"].as_str() {
                    stack.push(pkg);
                }
            }
        }
    }

    if violations.is_empty() {
        println!("check-arch: {} crates follow the layer rules and the Wayland-free gate", layers.len());
        ExitCode::SUCCESS
    } else {
        for v in &violations {
            eprintln!("check-arch: {v}");
        }
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_map_to_layers() {
        assert_eq!(layer("proto"), Some(Layer::Pure));
        assert_eq!(layer("modules/session"), Some(Layer::Pure));
        assert_eq!(layer("modules/session/shell"), Some(Layer::Shell));
        assert_eq!(layer("sdk/viewer"), Some(Layer::Pure));
        assert_eq!(layer("sdk/viewer/shell"), Some(Layer::Shell));
        assert_eq!(layer("sdk/viewer/capi"), Some(Layer::Root));
        assert_eq!(layer("adapters/quic"), Some(Layer::Adapter));
        assert_eq!(layer("viewers/reference-linux"), Some(Layer::Root));
        assert_eq!(layer("bridges/wayland"), Some(Layer::Bridge));
        assert_eq!(layer("testkit/probe"), Some(Layer::Testkit));
        assert_eq!(layer("somewhere/else"), None);
    }

    #[test]
    fn dependencies_point_inward() {
        assert!(allowed(Layer::Adapter, Layer::Pure, false));
        assert!(!allowed(Layer::Pure, Layer::Adapter, false));
        assert!(!allowed(Layer::Pure, Layer::Shell, true));
        assert!(!allowed(Layer::Adapter, Layer::Adapter, false));
        assert!(!allowed(Layer::Root, Layer::Root, false));
        assert!(!allowed(Layer::Shell, Layer::Testkit, true));
        assert!(allowed(Layer::Testkit, Layer::Adapter, true));
        assert!(allowed(Layer::Bridge, Layer::Library, false));
        assert!(!allowed(Layer::Bridge, Layer::Adapter, false));
        assert!(!allowed(Layer::Root, Layer::Bridge, false));
    }
}
