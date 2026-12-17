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
//!   Linux guest viewer and its window adapter, and the winit twin (a test
//!   app, the bridge's client).
//! - Bounded state (decision 31): every struct field in a pure crate whose
//!   type holds a collection (`Vec`, `VecDeque`, maps, sets, heaps, boxed
//!   slices) has a doc line starting `Bound:` saying what limits it and what
//!   happens at the limit. The schema crate (`proto/`) is left out: its
//!   messages are bounded by the limits it states and checks on decode.
//!   The lint only asks for the statement; review judges it.

mod abi;
mod schema;
mod semver;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};

use serde_json::Value;

/// External crates pure crates may use (normal dependencies).
const PURE_EXTERNAL: &[&str] = &["bytes", "prost", "sha2", "thiserror", "xxhash-rust"];
/// ... in build scripts (code generation from the schema).
const PURE_BUILD: &[&str] = &["prost", "prost-build", "protox"];
/// ... in tests.
const PURE_DEV: &[&str] = &["bytes", "proptest"];
/// External crates shells may use.
const SHELL_EXTERNAL: &[&str] = &["tokio", "tracing", "thiserror"];
/// Crates allowed to reach Wayland: the bridge, the Linux guest viewer and
/// its window adapter, and the winit twin (a test app on real winit, never
/// shipped, there only to be the bridge's Wayland client; decided 2026-12-11).
const WAYLAND_EXCEPTIONS: &[&str] = &["pw-bridge-wayland", "pw-viewer-linux", "pw-desktop-window", "pw-winit-twin"];
/// Crates built for one platform only, checked against what they link
/// there: the window adapter they share reaches Wayland on Linux alone.
const PLATFORM_CRATES: &[(&str, &str)] = &[("pw-viewer-windows", "x86_64-pc-windows-msvc")];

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
    /// Apps of the project's own (the permission prompt): AP clients, on
    /// libap and pure crates only, like any app.
    App,
    /// Toolkit backends (winit's): libraries apps build on, over libap.
    Backend,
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
        ["xtask"] | ["tools", _] => Layer::Tool,
        ["apps", _] => Layer::App,
        ["backends", _] => Layer::Backend,
        _ => return None,
    })
}

/// May a crate in layer `from` depend on one in layer `to`?
fn allowed(from: Layer, to: Layer, dev: bool) -> bool {
    use Layer::*;
    match (from, to) {
        (_, Root | Tool | Bridge | App) => false,
        (Testkit, _) => true,
        (_, Testkit) => false,
        (Pure, Pure) => true,
        (Pure, _) => false,
        (Shell | Adapter | Library, Pure) => true,
        (Shell | Adapter | Library, _) => dev && to == Pure,
        (Bridge, Pure | Library) => true,
        (Bridge, _) => false,
        (App, Pure | Library | Backend) => true,
        (App, _) => false,
        (Backend, Pure | Library) => true,
        (Backend, _) => false,
        (_, Backend) => false,
        (Root, _) => true,
        (Tool, _) => false,
    }
}

fn main() -> ExitCode {
    match std::env::args().nth(1).as_deref() {
        Some("check-arch") => check_arch(),
        Some("check-abi") => {
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("the workspace root");
            let update = std::env::args().nth(2).as_deref() == Some("--update");
            // Both halves run, so one report shows every break.
            let c = abi::check(root, update);
            let rust = semver::check(root, update);
            if c && rust { ExitCode::SUCCESS } else { ExitCode::FAILURE }
        }
        Some("check-schema") => {
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("the workspace root");
            let update = std::env::args().nth(2).as_deref() == Some("--update");
            if schema::check(root, update) { ExitCode::SUCCESS } else { ExitCode::FAILURE }
        }
        _ => {
            eprintln!("usage: cargo xtask check-arch | check-abi [--update] | check-schema [--update]");
            ExitCode::FAILURE
        }
    }
}

/// `cargo metadata`, for every platform or (`platform`) one.
fn metadata(platform: Option<&str>) -> Option<Value> {
    let mut cmd = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
    cmd.args(["metadata", "--format-version", "1"]);
    if let Some(platform) = platform {
        cmd.args(["--filter-platform", platform]);
    }
    match cmd.output() {
        Ok(o) if o.status.success() => Some(serde_json::from_slice(&o.stdout).expect("cargo metadata is JSON")),
        Ok(o) => {
            eprintln!("cargo metadata failed: {}", String::from_utf8_lossy(&o.stderr));
            None
        }
        Err(e) => {
            eprintln!("running cargo metadata: {e}");
            None
        }
    }
}

/// The first Wayland crate `id` links (normal dependencies, followed
/// through every crate), if any.
fn reaches_wayland<'m>(meta: &'m Value, id: &'m str) -> Option<&'m str> {
    let nodes: BTreeMap<&str, &Value> =
        meta["resolve"]["nodes"].as_array().expect("resolve").iter().map(|n| (n["id"].as_str().unwrap_or_default(), n)).collect();
    let names: BTreeMap<&str, &str> = meta["packages"]
        .as_array()
        .expect("packages")
        .iter()
        .map(|p| (p["id"].as_str().unwrap_or_default(), p["name"].as_str().unwrap_or_default()))
        .collect();
    let mut stack = vec![id];
    let mut seen = BTreeSet::new();
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        let dep_name = names.get(id).copied().unwrap_or_default();
        if dep_name.starts_with("wayland-") || dep_name.starts_with("smithay") {
            return Some(dep_name);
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
    None
}

fn check_arch() -> ExitCode {
    let Some(meta) = metadata(None) else { return ExitCode::FAILURE };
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

    // The Wayland-free gate: walk each crate's resolved normal dependencies
    // (a platform's crate's, as resolved for that platform).
    for p in packages.iter().filter(|p| layers.contains_key(p["name"].as_str().unwrap_or_default())) {
        let name = p["name"].as_str().unwrap_or_default();
        if WAYLAND_EXCEPTIONS.contains(&name) {
            continue;
        }
        let id = p["id"].as_str().unwrap_or_default();
        let found = match PLATFORM_CRATES.iter().find(|c| c.0 == name) {
            Some((_, platform)) => {
                let Some(only) = metadata(Some(platform)) else { return ExitCode::FAILURE };
                reaches_wayland(&only, id).map(str::to_string)
            }
            None => reaches_wayland(&meta, id).map(str::to_string),
        };
        if let Some(dep_name) = found {
            violations.push(format!("{name} reaches {dep_name}: no Wayland outside the bridge and the guest viewer"));
        }
    }

    // Bounded state: pure crates' collection fields state their bound.
    let mut fields = 0;
    for p in packages.iter().filter(|p| layers.get(p["name"].as_str().unwrap_or_default()) == Some(&Layer::Pure)) {
        let manifest = Path::new(p["manifest_path"].as_str().unwrap_or_default());
        let dir = manifest.parent().expect("a manifest's directory");
        if dir.ends_with("proto") {
            continue;
        }
        for file in rust_files(&dir.join("src")) {
            let rel = file.strip_prefix(&root).unwrap_or(&file).display().to_string();
            match unbounded_fields(&file) {
                Ok((checked, missing)) => {
                    fields += checked;
                    violations.extend(missing.into_iter().map(|m| format!("{rel}:{m}")));
                }
                Err(e) => violations.push(format!("{rel}: {e}")),
            }
        }
    }

    if violations.is_empty() {
        println!(
            "check-arch: {} crates follow the layer rules and the Wayland-free gate; {fields} collection fields state their bounds",
            layers.len()
        );
        ExitCode::SUCCESS
    } else {
        for v in &violations {
            eprintln!("check-arch: {v}");
        }
        ExitCode::FAILURE
    }
}

/// The `.rs` files under `dir`, test-only files (`tests.rs`) left out.
fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else { continue };
        for e in entries.flatten() {
            let path = e.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|x| x == "rs") && path.file_name().is_some_and(|n| n != "tests.rs") {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

/// Collections a field's type may hold, which need a stated bound.
const COLLECTIONS: &[&str] = &["Vec", "VecDeque", "BTreeMap", "BTreeSet", "BinaryHeap", "HashMap", "HashSet"];

/// The collection fields in a file's structs (test and proof code left
/// out), and those without a `Bound:` doc line (`line: Struct.field`).
fn unbounded_fields(file: &Path) -> Result<(usize, Vec<String>), String> {
    let src = std::fs::read_to_string(file).map_err(|e| e.to_string())?;
    let ast = syn::parse_file(&src).map_err(|e| format!("doesn't parse: {e}"))?;
    let mut fields = Fields::default();
    syn::visit::Visit::visit_file(&mut fields, &ast);
    Ok((fields.checked, fields.missing))
}

#[derive(Default)]
struct Fields {
    checked: usize,
    missing: Vec<String>,
}

/// `#[cfg(test)]`, `#[cfg(kani)]` and the like: not shipped code.
fn test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| a.path().is_ident("cfg") && a.parse_args::<syn::Ident>().is_ok_and(|i| i == "test" || i == "kani"))
}

fn has_bound(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| match &a.meta {
        syn::Meta::NameValue(nv) if nv.path.is_ident("doc") => {
            matches!(&nv.value, syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(s), .. }) if s.value().trim_start().starts_with("Bound:"))
        }
        _ => false,
    })
}

impl<'a> syn::visit::Visit<'a> for Fields {
    fn visit_item_mod(&mut self, m: &'a syn::ItemMod) {
        if !test_only(&m.attrs) {
            syn::visit::visit_item_mod(self, m);
        }
    }

    fn visit_item_fn(&mut self, f: &'a syn::ItemFn) {
        if !test_only(&f.attrs) {
            syn::visit::visit_item_fn(self, f);
        }
    }

    fn visit_item_struct(&mut self, s: &'a syn::ItemStruct) {
        if test_only(&s.attrs) {
            return;
        }
        for (i, field) in s.fields.iter().enumerate() {
            let mut holds = HoldsCollection(false);
            syn::visit::Visit::visit_type(&mut holds, &field.ty);
            if !holds.0 {
                continue;
            }
            self.checked += 1;
            if !has_bound(&field.attrs) {
                let name = field.ident.as_ref().map_or(i.to_string(), ToString::to_string);
                let line = syn::spanned::Spanned::span(field).start().line;
                self.missing.push(format!("{line}: {}.{name} holds a collection without a `Bound:` line (decision 31)", s.ident));
            }
        }
    }
}

/// Whether a type owns a collection (references, like a view's slices, don't).
struct HoldsCollection(bool);

impl<'a> syn::visit::Visit<'a> for HoldsCollection {
    fn visit_path_segment(&mut self, seg: &'a syn::PathSegment) {
        if COLLECTIONS.iter().any(|c| seg.ident == c) {
            self.0 = true;
        }
        syn::visit::visit_path_segment(self, seg);
    }

    fn visit_type_slice(&mut self, _: &'a syn::TypeSlice) {
        self.0 = true;
    }

    fn visit_type_reference(&mut self, _: &'a syn::TypeReference) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collection_fields_need_a_bound_line() {
        let src = r#"
            struct State {
                /// The windows.
                /// Bound: Limits::windows; past it, CreateWindow fails.
                windows: BTreeMap<u64, Window>,
                /// No bound stated.
                queue: VecDeque<u8>,
                ring: Box<[Option<u8>]>,
                count: usize,
                view: &'static [u8],
                nested: Option<(u8, Vec<u64>)>,
            }
            #[cfg(test)]
            mod tests {
                struct Fake { all: Vec<u8> }
            }
        "#;
        let dir = std::env::temp_dir().join(format!("pw-xtask-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("lib.rs");
        std::fs::write(&file, src).unwrap();
        let (checked, missing) = unbounded_fields(&file).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(checked, 4, "windows, queue, ring, nested (not count, the borrowed view or test code)");
        let names: Vec<&str> = missing.iter().map(|m| m.split_whitespace().nth(1).unwrap()).collect();
        assert_eq!(names, ["State.queue", "State.ring", "State.nested"]);
    }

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
        assert_eq!(layer("tools/hostrun"), Some(Layer::Tool));
        assert_eq!(layer("apps/prompt"), Some(Layer::App));
        assert_eq!(layer("backends/winit"), Some(Layer::Backend));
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
        assert!(allowed(Layer::Backend, Layer::Library, false));
        assert!(!allowed(Layer::Backend, Layer::Adapter, false));
        assert!(allowed(Layer::App, Layer::Backend, false));
        assert!(!allowed(Layer::Library, Layer::Backend, false));
        assert!(!allowed(Layer::Root, Layer::Bridge, false));
    }
}
