//! `cargo xtask check-abi`: the C ABIs against the last released ones
//! (Stage 3's ABI check). Each header has a baseline beside it (`*.abi`):
//! its ABI version, functions (types only), enum values and structs.
//!
//! - **Additions pass:** new functions, enum variants and types.
//! - **Breaks fail:** a function removed or its signature changed, an enum
//!   value changed or removed, a struct's fields changed (the caller
//!   allocates them), or a type removed.
//! - **Structs that grow:** a struct whose first field is `uint32_t size`
//!   (the caller sets it to the struct's size, and the library fills only
//!   that much) may gain fields at its end. Any other change is a break.
//! - **Unless planned:** a break passes if the header's `PW_*_ABI` is above
//!   the baseline's. Record the new baseline when releasing:
//!   `cargo xtask check-abi --update`.
//!
//! The Rust crate's API is checked too, with cargo-semver-checks (`semver.rs`).

use std::{collections::BTreeMap, path::Path};

/// The headers checked: path from the workspace root, and the ABI macro.
pub const HEADERS: [(&str, &str); 2] = [("lib/ap/include/pw_ap.h", "PW_AP_ABI"), ("sdk/viewer/capi/include/pw_viewer.h", "PW_VIEWER_ABI")];

/// What a C header promises.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Abi {
    pub version: u32,
    /// Name → return and parameter types.
    pub functions: BTreeMap<String, String>,
    /// Enum → variant → value.
    pub enums: BTreeMap<String, BTreeMap<String, i64>>,
    /// Struct → fields as declared (None: opaque).
    pub structs: BTreeMap<String, Option<Vec<String>>>,
}

/// Comments, and the `__cplusplus` guards with what's inside them, removed;
/// the ABI macro's value kept.
fn clean(header: &str, macro_name: &str) -> (String, u32) {
    let mut version = 0;
    let mut out = String::new();
    let mut in_block = false;
    let mut skipping = 0usize;
    for line in header.lines() {
        // Block comments (cbindgen writes them only on whole lines).
        let mut line = line.to_string();
        if in_block {
            match line.find("*/") {
                Some(end) => {
                    line = line[end + 2..].to_string();
                    in_block = false;
                }
                None => continue,
            }
        }
        if let Some(start) = line.find("/*") {
            match line[start..].find("*/") {
                Some(end) => line.replace_range(start..start + end + 2, ""),
                None => {
                    line.truncate(start);
                    in_block = true;
                }
            }
        }
        if let Some(c) = line.find("//") {
            line.truncate(c);
        }
        let t = line.trim();
        if t.starts_with("#ifdef __cplusplus") {
            skipping += 1;
            continue;
        }
        if skipping > 0 {
            if t.starts_with("#endif") {
                skipping -= 1;
            }
            continue;
        }
        if let Some(rest) = t.strip_prefix("#define ") {
            let mut parts = rest.split_whitespace();
            if parts.next() == Some(macro_name) {
                version = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
            }
            continue;
        }
        if t.starts_with('#') {
            continue;
        }
        out.push_str(t);
        out.push(' ');
    }
    (out, version)
}

fn squash(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").replace(" *", "*").replace("* ", "*")
}

/// The type of a parameter or field declaration, its name dropped (arrays kept).
fn type_of(decl: &str) -> String {
    let decl = squash(decl);
    let (decl, array) = match decl.find('[') {
        Some(i) => (decl[..i].trim().to_string(), decl[i..].to_string()),
        None => (decl, String::new()),
    };
    match decl.rfind([' ', '*']) {
        Some(i) => format!("{}{array}", decl[..=i].trim()),
        None => format!("{decl}{array}"),
    }
}

/// Parses a cbindgen header.
pub fn parse(header: &str, macro_name: &str) -> Result<Abi, String> {
    let (text, version) = clean(header, macro_name);
    let mut abi = Abi { version, ..Default::default() };
    let mut rest = text.as_str();
    while let Some(end) = statement_end(rest) {
        let stmt = rest[..end].trim();
        rest = &rest[end + 1..];
        if stmt.is_empty() {
            continue;
        }
        if let Some(body) = stmt.strip_prefix("typedef enum ") {
            let (name, inner) = braces(body).ok_or_else(|| format!("enum: {stmt}"))?;
            let mut variants = BTreeMap::new();
            let mut next = 0i64;
            for v in inner.split(',').map(str::trim).filter(|v| !v.is_empty()) {
                let (v, value) = match v.split_once('=') {
                    Some((v, value)) => (v.trim(), value.trim().parse().map_err(|_| format!("enum value: {v}"))?),
                    None => (v, next),
                };
                variants.insert(v.to_string(), value);
                next = value + 1;
            }
            abi.enums.insert(name, variants);
        } else if let Some(body) = stmt.strip_prefix("typedef struct ") {
            match braces(body) {
                Some((name, inner)) => {
                    let fields = inner.split(';').map(squash).filter(|f| !f.is_empty()).collect();
                    abi.structs.insert(name, Some(fields));
                }
                None => {
                    let name = body.split_whitespace().next().unwrap_or_default().to_string();
                    abi.structs.insert(name, None);
                }
            }
        } else if let Some(open) = stmt.find('(') {
            let head = squash(&stmt[..open]);
            let name_at = head.rfind([' ', '*']).map_or(0, |i| i + 1);
            let (ret, name) = (head[..name_at].trim().to_string(), head[name_at..].to_string());
            let params = stmt[open + 1..stmt.rfind(')').ok_or_else(|| format!("function: {stmt}"))?].to_string();
            let params: Vec<String> = params.split(',').map(type_of).collect();
            abi.functions.insert(name, format!("{ret} ({})", params.join(", ")));
        } else {
            return Err(format!("not understood: {stmt}"));
        }
    }
    if !rest.trim().is_empty() {
        return Err(format!("left over: {}", rest.trim()));
    }
    Ok(abi)
}

/// Where the next top-level `;` is (outside braces).
fn statement_end(s: &str) -> Option<usize> {
    let mut depth = 0i32;
    for (i, c) in s.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            ';' if depth == 0 => return Some(i),
            _ => {}
        }
    }
    None
}

/// `Name { inner } Name` → (Name, inner).
fn braces(body: &str) -> Option<(String, &str)> {
    let (open, close) = (body.find('{')?, body.rfind('}')?);
    Some((body[close + 1..].trim().to_string(), &body[open + 1..close]))
}

/// What changed from `old` to `new`: (breaks, additions).
pub fn compare(old: &Abi, new: &Abi) -> (Vec<String>, Vec<String>) {
    let (mut breaks, mut adds) = (Vec::new(), Vec::new());
    for (name, sig) in &old.functions {
        match new.functions.get(name) {
            None => breaks.push(format!("function {name} removed")),
            Some(s) if s != sig => breaks.push(format!("function {name} changed: {sig} -> {s}")),
            _ => {}
        }
    }
    adds.extend(new.functions.keys().filter(|n| !old.functions.contains_key(*n)).map(|n| format!("function {n}")));
    for (name, variants) in &old.enums {
        let Some(now) = new.enums.get(name) else {
            breaks.push(format!("enum {name} removed"));
            continue;
        };
        for (v, value) in variants {
            match now.get(v) {
                None => breaks.push(format!("{name}::{v} removed")),
                Some(n) if n != value => breaks.push(format!("{name}::{v} changed: {value} -> {n}")),
                _ => {}
            }
        }
        adds.extend(now.keys().filter(|v| !variants.contains_key(*v)).map(|v| format!("{name}::{v}")));
    }
    adds.extend(new.enums.keys().filter(|n| !old.enums.contains_key(*n)).map(|n| format!("enum {n}")));
    for (name, fields) in &old.structs {
        match (new.structs.get(name), fields) {
            (None, _) => breaks.push(format!("struct {name} removed")),
            (Some(f), _) if f == fields => {}
            (Some(Some(f)), Some(old_fields)) if grows(old_fields) && f.starts_with(old_fields) => {
                adds.extend(f[old_fields.len()..].iter().map(|field| format!("{name}.{field}")));
            }
            (Some(_), _) => breaks.push(format!("struct {name}'s fields changed (callers allocate it)")),
        }
    }
    adds.extend(new.structs.keys().filter(|n| !old.structs.contains_key(*n)).map(|n| format!("struct {n}")));
    (breaks, adds)
}

/// Whether a struct may grow at its end: its first field is the size the
/// caller sets.
fn grows(fields: &[String]) -> bool {
    fields.first().is_some_and(|f| f == "uint32_t size")
}

/// The baseline's text: one line per promise, sorted.
pub fn write(abi: &Abi) -> String {
    let mut out = format!("# The C ABI as last released (cargo xtask check-abi --update rewrites it).\nabi {}\n", abi.version);
    for (name, sig) in &abi.functions {
        out.push_str(&format!("fn {name} {sig}\n"));
    }
    for (name, variants) in &abi.enums {
        for (v, value) in variants {
            out.push_str(&format!("enum {name} {v} = {value}\n"));
        }
    }
    for (name, fields) in &abi.structs {
        match fields {
            None => out.push_str(&format!("opaque {name}\n")),
            Some(fields) => out.push_str(&format!("struct {name} {}\n", fields.join("; "))),
        }
    }
    out
}

/// Reads a baseline written by [`write`].
pub fn read(text: &str) -> Result<Abi, String> {
    let mut abi = Abi::default();
    for line in text.lines().filter(|l| !l.starts_with('#') && !l.trim().is_empty()) {
        let (kind, rest) = line.split_once(' ').ok_or_else(|| format!("baseline: {line}"))?;
        let (name, rest) = rest.split_once(' ').unwrap_or((rest, ""));
        match kind {
            "abi" => abi.version = name.parse().map_err(|_| format!("baseline: {line}"))?,
            "fn" => {
                abi.functions.insert(name.into(), rest.into());
            }
            "enum" => {
                let (v, value) = rest.split_once(" = ").ok_or_else(|| format!("baseline: {line}"))?;
                abi.enums.entry(name.into()).or_default().insert(v.into(), value.parse().map_err(|_| format!("baseline: {line}"))?);
            }
            "opaque" => {
                abi.structs.insert(name.into(), None);
            }
            "struct" => {
                abi.structs.insert(name.into(), Some(rest.split("; ").map(String::from).collect()));
            }
            _ => return Err(format!("baseline: {line}")),
        }
    }
    Ok(abi)
}

/// Checks (or with `update`, records) every header. Returns whether all pass.
pub fn check(root: &Path, update: bool) -> bool {
    let mut ok = true;
    for (path, macro_name) in HEADERS {
        let header = root.join(path);
        let baseline = header.with_extension("abi");
        let now = match std::fs::read_to_string(&header).map_err(|e| e.to_string()).and_then(|h| parse(&h, macro_name)) {
            Ok(abi) => abi,
            Err(e) => {
                eprintln!("check-abi: {path}: {e}");
                ok = false;
                continue;
            }
        };
        if update {
            if let Err(e) = std::fs::write(&baseline, write(&now)) {
                eprintln!("check-abi: writing {}: {e}", baseline.display());
                ok = false;
            }
            continue;
        }
        let old = match std::fs::read_to_string(&baseline).map_err(|e| e.to_string()).and_then(|t| read(&t)) {
            Ok(abi) => abi,
            Err(e) => {
                eprintln!("check-abi: {}: {e} (record one with --update)", baseline.display());
                ok = false;
                continue;
            }
        };
        let (breaks, adds) = compare(&old, &now);
        for a in &adds {
            println!("check-abi: {path}: added {a}");
        }
        if now.version < old.version {
            eprintln!("check-abi: {path}: {macro_name} went down ({} -> {})", old.version, now.version);
            ok = false;
        } else if !breaks.is_empty() && now.version == old.version {
            for b in &breaks {
                eprintln!("check-abi: {path}: unplanned break: {b}");
            }
            eprintln!("check-abi: {path}: raise {macro_name} for a deliberate break");
            ok = false;
        } else if !breaks.is_empty() {
            println!(
                "check-abi: {path}: {} planned break(s) ({macro_name} {} -> {}); record with --update when released",
                breaks.len(),
                old.version,
                now.version
            );
        }
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str = "/* top */\n#ifndef X_H\n#define X_H\n#define PW_X_ABI 1\n#include <stdint.h>\n\
        // An enum.\ntypedef enum K {\n  // none\n  KNone = 0,\n  KOne = 1,\n} K;\n\
        typedef struct Opaque Opaque;\n\
        typedef struct E {\n  enum K kind;\n  char code[32];\n  const uint8_t *data;\n} E;\n\
        #ifdef __cplusplus\nextern \"C\" {\n#endif // __cplusplus\n\
        uint32_t x_version(void);\n\
        int x_commit(struct Opaque *conn,\n             const uint8_t *pixels,\n             uintptr_t n);\n\
        #ifdef __cplusplus\n}  // extern \"C\"\n#endif  // __cplusplus\n#endif  /* X_H */\n";

    fn abi(header: &str) -> Abi {
        parse(header, "PW_X_ABI").unwrap()
    }

    #[test]
    fn a_header_parses_and_its_baseline_reads_back() {
        let a = abi(HEADER);
        assert_eq!(a.version, 1);
        assert_eq!(a.functions["x_commit"], "int (struct Opaque*, const uint8_t*, uintptr_t)");
        assert_eq!(a.functions["x_version"], "uint32_t (void)");
        assert_eq!(a.enums["K"]["KOne"], 1);
        assert_eq!(a.structs["Opaque"], None);
        assert_eq!(a.structs["E"].as_ref().unwrap()[1], "char code[32]");
        assert_eq!(read(&write(&a)).unwrap(), a);
    }

    #[test]
    fn additions_pass_and_breaks_are_found() {
        let old = abi(HEADER);
        let added = HEADER
            .replace("  KOne = 1,\n", "  KOne = 1,\n  KTwo = 2,\n")
            .replace("uint32_t x_version(void);\n", "uint32_t x_version(void);\nint x_more(uint32_t a);\n");
        let (breaks, adds) = compare(&old, &abi(&added));
        assert!(breaks.is_empty(), "{breaks:?}");
        assert_eq!(adds.len(), 2, "{adds:?}");
        // A parameter renamed isn't a break; its type changed is.
        assert!(compare(&old, &abi(&HEADER.replace("uintptr_t n)", "uintptr_t count)"))).0.is_empty());
        for broken in [
            HEADER.replace("uintptr_t n)", "uint32_t n)"),
            HEADER.replace("KOne = 1", "KOne = 2"),
            HEADER.replace("  char code[32];\n", "  char code[32];\n  uint32_t seat;\n"),
            HEADER.replace("uint32_t x_version(void);\n", ""),
        ] {
            assert_eq!(compare(&old, &abi(&broken)).0.len(), 1, "{broken}");
        }
    }

    /// A struct starting with the caller's size may gain fields at its end,
    /// and only there; one without it may not change at all.
    #[test]
    fn structs_with_a_size_grow_at_their_end() {
        let sized = HEADER.replace("  enum K kind;\n", "  uint32_t size;\n  enum K kind;\n");
        let old = abi(&sized);
        let appended = sized.replace("  const uint8_t *data;\n", "  const uint8_t *data;\n  uint32_t seat;\n");
        let (breaks, adds) = compare(&old, &abi(&appended));
        assert!(breaks.is_empty(), "{breaks:?}");
        assert_eq!(adds, ["E.uint32_t seat"]);
        for broken in [
            sized.replace("  char code[32];\n", "  uint32_t seat;\n  char code[32];\n"),
            sized.replace("  const uint8_t *data;\n", ""),
            sized.replace("char code[32]", "char code[64]"),
            sized.replace("  uint32_t size;\n", "  uint64_t size;\n"),
        ] {
            assert_eq!(compare(&old, &abi(&broken)).0.len(), 1, "{broken}");
        }
        // The size has to be the first field.
        let late = HEADER.replace("  const uint8_t *data;\n", "  const uint8_t *data;\n  uint32_t size;\n");
        let more = late.replace("  uint32_t size;\n", "  uint32_t size;\n  uint32_t seat;\n");
        assert_eq!(compare(&abi(&late), &abi(&more)).0.len(), 1);
    }

    #[test]
    fn the_real_headers_parse() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        for (path, macro_name) in HEADERS {
            let a = parse(&std::fs::read_to_string(root.join(path)).unwrap(), macro_name).unwrap();
            assert!(a.version >= 1 && a.functions.len() > 10 && !a.structs.is_empty(), "{path}: {a:?}");
        }
    }
}
