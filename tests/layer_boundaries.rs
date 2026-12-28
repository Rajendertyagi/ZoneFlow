//! Automated layer-boundary and `unsafe`-isolation guard.
//!
//! Enforces strict downward dependencies across the four ZoneFlow layers:
//!   core (contracts, config, engine_core, ui_core)
//!     <- platform (engine, native_loop, apps, system, host, launcher, autostart)
//!       <- api
//!         <- gui  (also allowed to import core directly, never platform)
//!
//! Pre-existing violations are listed in the temporary allow-lists below so
//! this test passes today while blocking any *new* upward/skipped-layer import
//! or `unsafe` block outside `platform/`. Both allow-lists must be EMPTY by the
//! end of the restructure.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layer {
    Core,
    Platform,
    Api,
    Gui,
    Other,
}

/// Temporary allow-list of known upward / skipped-layer imports.
/// Format: "<relative_path_from_src> -> crate::<top_level_module>"
/// Delete entries as each job (B4–B7, C1) completes; must be empty at Phase 7.
const ALLOWED_IMPORT_VIOLATIONS: &[&str] = &[];

/// Temporary allow-list of files outside `platform/` containing `unsafe`.
/// Delete entries as Jobs B1–B3 complete; must be empty at Phase 7.
const ALLOWED_UNSAFE_OUTSIDE_PLATFORM: &[&str] = &[];

fn layer_of_file(rel: &str) -> Layer {
    if rel.starts_with("core/")
        || rel.starts_with("contracts/")
        || rel.starts_with("ui_core/")
        || rel == "config.rs"
        || rel == "engine_core.rs"
    {
        Layer::Core
    } else if rel.starts_with("platform/")
        || matches!(
            rel,
            "engine.rs"
                | "native_loop.rs"
                | "apps.rs"
                | "system.rs"
                | "host.rs"
                | "launcher.rs"
                | "autostart.rs"
        )
    {
        Layer::Platform
    } else if rel.starts_with("api/") {
        Layer::Api
    } else if rel.starts_with("gui/") {
        Layer::Gui
    } else {
        Layer::Other
    }
}

fn layer_of_module(name: &str) -> Layer {
    match name {
        "core" | "contracts" | "config" | "engine_core" | "ui_core" => Layer::Core,
        "platform" | "engine" | "native_loop" | "apps" | "system" | "host" | "launcher"
        | "autostart" => Layer::Platform,
        "api" => Layer::Api,
        "gui" => Layer::Gui,
        _ => Layer::Other,
    }
}

fn is_forbidden(src: Layer, target: Layer) -> bool {
    matches!(
        (src, target),
        (Layer::Core, Layer::Platform | Layer::Api | Layer::Gui)
            | (Layer::Platform, Layer::Api | Layer::Gui)
            | (Layer::Api, Layer::Gui)
            | (Layer::Gui, Layer::Platform)
    )
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir).expect("read src dir");
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

/// Strips trailing inline `#[cfg(test)] mod ...` / `#[cfg(all(test, ...))] mod ...`
/// sections and full-line comments so only production code is checked.
fn production_code_only(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut end = lines.len();
    for (idx, line) in lines.iter().enumerate() {
        let t = line.trim();
        if (t == "#[cfg(test)]" || (t.starts_with("#[cfg(all(test,") && t.ends_with(")]")))
            && lines[idx + 1..]
                .iter()
                .map(|l| l.trim())
                .find(|l| !l.is_empty())
                .map(|nt| nt.starts_with("mod ") || nt.starts_with("pub mod "))
                .unwrap_or(false)
        {
            end = idx;
            break;
        }
    }
    let mut out = String::new();
    for line in &lines[..end] {
        if line.trim_start().starts_with("//") {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn find_crate_imports(code: &str) -> BTreeSet<String> {
    let mut mods = BTreeSet::new();
    let needle = "crate::";
    let mut rest = code;
    while let Some(pos) = rest.find(needle) {
        let after = &rest[pos + needle.len()..];
        if let Some(group) = after.strip_prefix('{') {
            // Parse top-level comma-separated entries inside `crate::{...}`.
            let mut depth = 0usize;
            let mut start = 0usize;
            for (idx, ch) in group.char_indices() {
                match ch {
                    '{' => depth += 1,
                    '}' if depth > 0 => depth -= 1,
                    '}' => {
                        let entry = group[start..idx].trim();
                        let ident: String = entry
                            .chars()
                            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                            .collect();
                        if !ident.is_empty() {
                            mods.insert(ident);
                        }
                        break;
                    }
                    ',' if depth == 0 => {
                        let entry = group[start..idx].trim();
                        let ident: String = entry
                            .chars()
                            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                            .collect();
                        if !ident.is_empty() {
                            mods.insert(ident);
                        }
                        start = idx + 1;
                    }
                    _ => {}
                }
            }
        } else {
            let ident: String = after
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !ident.is_empty() {
                mods.insert(ident);
            }
        }
        rest = after;
    }
    mods
}

fn contains_unsafe_keyword(code: &str) -> bool {
    let bytes = code.as_bytes();
    let needle = b"unsafe";
    let mut i = 0;
    while i + needle.len() <= bytes.len() {
        if &bytes[i..i + needle.len()] == needle {
            let prev_ok = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            let next_i = i + needle.len();
            let next_ok = next_i == bytes.len()
                || !(bytes[next_i].is_ascii_alphanumeric() || bytes[next_i] == b'_');
            if prev_ok && next_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

#[test]
fn layer_boundaries_and_unsafe_isolation() {
    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    collect_rs_files(&src_root, &mut files);
    files.sort();

    let mut actual_imports = BTreeSet::new();
    let mut actual_unsafe = BTreeSet::new();

    for path in files {
        let rel = path
            .strip_prefix(&src_root)
            .expect("strip src prefix")
            .to_string_lossy()
            .replace('\\', "/");
        if rel.starts_with("bin/")
            || rel == "lib.rs"
            || rel.ends_with("/tests.rs")
            || rel.ends_with("_tests.rs")
            || rel.contains("/tests/")
        {
            continue;
        }
        let src_layer = layer_of_file(&rel);
        let text = fs::read_to_string(&path).expect("read source file");
        let prod = production_code_only(&text);

        for target_mod in find_crate_imports(&prod) {
            let target_layer = layer_of_module(&target_mod);
            if is_forbidden(src_layer, target_layer) {
                actual_imports.insert(format!("{rel} -> crate::{target_mod}"));
            }
        }

        if src_layer != Layer::Platform && contains_unsafe_keyword(&prod) {
            actual_unsafe.insert(rel);
        }
    }

    let allowed_imports: BTreeSet<String> = ALLOWED_IMPORT_VIOLATIONS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let allowed_unsafe: BTreeSet<String> = ALLOWED_UNSAFE_OUTSIDE_PLATFORM
        .iter()
        .map(|s| (*s).to_string())
        .collect();

    let new_imports: Vec<_> = actual_imports.difference(&allowed_imports).collect();
    let stale_imports: Vec<_> = allowed_imports.difference(&actual_imports).collect();
    let new_unsafe: Vec<_> = actual_unsafe.difference(&allowed_unsafe).collect();
    let stale_unsafe: Vec<_> = allowed_unsafe.difference(&actual_unsafe).collect();

    assert!(
        new_imports.is_empty(),
        "New forbidden layer import(s) found (fix them instead of expanding the allow-list): {new_imports:#?}"
    );
    assert!(
        stale_imports.is_empty(),
        "Stale import allow-list entry/entries (already fixed — please remove them!): {stale_imports:#?}"
    );
    assert!(
        new_unsafe.is_empty(),
        "New `unsafe` block outside platform/ found: {new_unsafe:#?}"
    );
    assert!(
        stale_unsafe.is_empty(),
        "Stale `unsafe` allow-list entry/entries (already fixed — please remove them!): {stale_unsafe:#?}"
    );
}
