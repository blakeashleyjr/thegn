//! Every `THEGN_*` name in the tree is in `env_contract::REGISTRY`, and every
//! name there is still used.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use thegn_core::env_contract::{REGISTRY, lookup};

/// The registry itself, which would make every name look used.
const REGISTRY_SOURCE: &str = "crates/thegn-core/src/env_contract.rs";

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn sources(dir: &Path, extension: &str, out: &mut Vec<PathBuf>) {
    let entries = std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
    for entry in entries {
        let entry = entry.expect("directory entry");
        let path = entry.path();
        let kind = entry.file_type().expect("file type");
        if kind.is_dir() {
            if !matches!(
                entry.file_name().to_str(),
                Some("target" | "node_modules" | ".git")
            ) {
                sources(&path, extension, out);
            }
        } else if kind.is_file() && path.extension().is_some_and(|ext| ext == extension) {
            out.push(path);
        }
    }
}

/// The names that follow `prefix` in `text`. `closing` is the character that
/// must come right after a name, so a prefix or a sentence is not a match.
fn names_after<'a>(text: &'a str, prefix: &str, closing: Option<char>) -> Vec<&'a str> {
    text.match_indices(prefix)
        .filter_map(|(at, _)| {
            let rest = &text[at + prefix.len()..];
            let end = rest
                .find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
                .unwrap_or(rest.len());
            let (name, after) = rest.split_at(end);
            let closed = closing.is_none_or(|c| after.starts_with(c));
            // `THEGN__SECTION__KEY` names are derived from the config, not
            // registered one by one.
            let listed = name.len() > "THEGN_".len()
                && name.starts_with("THEGN_")
                && !name.starts_with("THEGN__")
                && !name.ends_with('_');
            (closed && listed).then_some(name)
        })
        .collect()
}

/// Every name used in the tree, with one file that uses it.
fn used_names() -> BTreeMap<String, String> {
    let root = repo_root();
    let mut out = BTreeMap::new();
    for (dir, extension, prefix, closing) in [
        ("crates", "rs", "\"", Some('"')),
        ("extensions", "rs", "\"", Some('"')),
        ("extensions", "ts", "process.env.", None),
    ] {
        let mut files = Vec::new();
        sources(&root.join(dir), extension, &mut files);
        for file in files {
            let shown = file
                .strip_prefix(&root)
                .expect("under the root")
                .to_string_lossy()
                .replace('\\', "/");
            if shown == REGISTRY_SOURCE {
                continue;
            }
            let text = std::fs::read_to_string(&file).unwrap_or_else(|e| panic!("{shown}: {e}"));
            for name in names_after(&text, prefix, closing) {
                out.entry(name.to_string()).or_insert_with(|| shown.clone());
            }
        }
    }
    assert!(out.len() > 100, "the scan broke: {out:?}");
    out
}

#[test]
fn every_thegn_literal_is_registered() {
    let missing: Vec<String> = used_names()
        .into_iter()
        .filter(|(name, _)| lookup(name).is_none())
        .map(|(name, file)| format!("{name} ({file})"))
        .collect();
    assert!(
        missing.is_empty(),
        "THEGN_* names that are not in REGISTRY in {REGISTRY_SOURCE}: {missing:#?}\n\
         Add each with its class and a one-line doc."
    );
}

#[test]
fn registry_has_no_stale_names() {
    let used = used_names();
    let stale: Vec<&str> = REGISTRY
        .iter()
        .map(|var| var.name)
        .filter(|name| !used.contains_key(*name))
        .collect();
    assert!(
        stale.is_empty(),
        "names in {REGISTRY_SOURCE} that nothing uses; delete them: {stale:#?}"
    );
}

#[test]
fn registry_is_sorted_unique_and_documented() {
    for pair in REGISTRY.windows(2) {
        assert!(
            pair[0].name < pair[1].name,
            "{} is out of order or repeated",
            pair[1].name
        );
    }
    let names: BTreeSet<&str> = REGISTRY.iter().map(|var| var.name).collect();
    for name in names {
        let var = lookup(name).expect("lookup finds every entry");
        let quoted = format!("\"{name}\"");
        assert_eq!(names_after(&quoted, "\"", Some('"')), [name]);
        assert!(!var.doc.trim().is_empty(), "{name} has no doc");
        assert!(!var.doc.contains('\n'), "{name}: the doc is one line");
    }
}

#[test]
fn the_scan_skips_prefixes_prose_and_generic_names() {
    let text = r#"get("THEGN_BIN"); starts_with("THEGN_"); "THEGN_LOG=debug"; "THEGN__LOG__LEVEL""#;
    assert_eq!(names_after(text, "\"", Some('"')), ["THEGN_BIN"]);
    assert_eq!(
        names_after("a = process.env.THEGN_BIN || b", "process.env.", None),
        ["THEGN_BIN"]
    );
}
