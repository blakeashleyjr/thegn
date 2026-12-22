//! The GUI workspace keeps its own `Cargo.lock`, so it can drift from the
//! root one. This test pins the rule (task 2.4): a crate locked in both
//! workspaces at **semver-compatible** versions must be locked at the **same**
//! version, so one audit and one set of patch fixes covers both. Different
//! majors (e.g. `bit-set 0.8` in the root, `0.10` here via naga) are allowed —
//! they are genuinely different dependencies.
//!
//! Fix a failure with `cargo update -p <name>@<gui-version> --precise <root-version>`
//! from `gui/` (or bump the root lock).

use std::collections::{BTreeMap, BTreeSet};

/// Shrink-only exceptions, each with its reason.
///
/// The wasm-bindgen family pins itself with `=` requirements across six
/// crates, so `cargo update --precise` cannot move one without the others
/// (and `--precise` refuses `--recursive`). They are compiled only for the
/// web target. Align them by bumping the root lock, or together here once
/// the web shell lands.
const EXCEPTIONS: &[&str] = &[
    "js-sys",
    "wasm-bindgen",
    "wasm-bindgen-futures",
    "wasm-bindgen-macro",
    "wasm-bindgen-macro-support",
    "wasm-bindgen-shared",
    "web-sys",
];

fn parse(path: &str) -> BTreeMap<String, BTreeSet<String>> {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut name = None;
    for line in text.lines() {
        if let Some(n) = line.strip_prefix("name = \"") {
            name = Some(n.trim_end_matches('"').to_string());
        } else if let Some(v) = line.strip_prefix("version = \"")
            && let Some(n) = name.take()
        {
            out.entry(n)
                .or_default()
                .insert(v.trim_end_matches('"').to_string());
        }
    }
    out
}

/// The semver compatibility key: major, or `0.minor`, or `0.0.patch`.
fn compat(v: &str) -> String {
    let core = v.split(['+', '-']).next().unwrap_or(v);
    let parts: Vec<&str> = core.split('.').collect();
    match parts.as_slice() {
        ["0", "0", p, ..] => format!("0.0.{p}"),
        ["0", m, ..] => format!("0.{m}"),
        [major, ..] => (*major).to_string(),
        [] => String::new(),
    }
}

#[test]
fn shared_dependencies_match_the_root_lock() {
    // Read at run time: cargo hashes workspace path packages by their
    // workspace-relative path, so a shared target dir can hand this binary to
    // another checkout, whose compiled-in path would point there. The compiled
    // path is only the fallback for a binary run by hand.
    let dir = &std::env::var("CARGO_MANIFEST_DIR")
        .unwrap_or_else(|_| env!("CARGO_MANIFEST_DIR").to_string());
    let root = parse(&format!("{dir}/../../Cargo.lock"));
    let gui = parse(&format!("{dir}/../Cargo.lock"));
    let mut drift = Vec::new();
    for (name, versions) in &gui {
        let Some(root_versions) = root.get(name) else {
            continue;
        };
        if EXCEPTIONS.contains(&name.as_str()) {
            continue;
        }
        for v in versions {
            if root_versions.contains(v) {
                continue;
            }
            if let Some(r) = root_versions.iter().find(|r| compat(r) == compat(v)) {
                drift.push(format!("{name}: gui {v}, root {r}"));
            }
        }
    }
    assert!(
        drift.is_empty(),
        "semver-compatible versions drifted from the root lock:\n  {}",
        drift.join("\n  ")
    );
}

#[test]
fn compat_keys() {
    assert_eq!(compat("1.2.3"), "1");
    assert_eq!(compat("0.8.1"), "0.8");
    assert_eq!(compat("0.0.4"), "0.0.4");
    assert_eq!(compat("1.1.3+spec-1.1.0"), "1");
}
