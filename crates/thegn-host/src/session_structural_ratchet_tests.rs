//! Structural session mutation (splits, closes, tab and pane moves, focus
//! changes through `SessionOp`) goes through
//! `crate::session_handle::SessionHandle`, so a daemon-backed handle can take
//! over layout without hunting for direct writes (THE-3246, epic THE-3198).
//!
//! This is a per-file **count** ratchet: each listed file is pinned at its true
//! number of direct-mutation lines, and the pin may only shrink. Call handle
//! methods in the fully qualified form (`SessionHandle::add_tab(&mut session)`)
//! so the scan can tell them apart from a direct `.add_tab()`.
//!
//! Known blind spots: the pattern is textual, so same-named methods on other
//! types are counted too, and mutation through a local binding that does not
//! use one of the listed method names is not seen. Every `#[cfg(test)]` item is
//! ignored, wherever it sits in the file; a multi-byte char literal is not
//! recognised by the brace matcher (none sit inside a gated item today).

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;
use thegn_core::test_support::ratchet::{code_only, sources};

const MANIFEST: &str = env!("CARGO_MANIFEST_DIR");
const LIST: &str = "session-structural-ratchet.txt";
const OWNERS: [&str; 2] = ["session.rs", "session_handle.rs"];

static STRUCTURAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\.center\s*=[^=]",
        r"|\.center\.(split|remove|swap|anchor|remap)\(",
        r"|\.(apply_op|split_focused|remove_pane_and_refocus|after_pane_closed|focus_pane",
        r"|add_tab|close_active_tab|close_active_group|move_active_tab|move_tab_to",
        r"|move_pane_to_adjacent_tab|break_pane_to_tab)\(",
        r"|\.tabs\.(push|insert|remove)\(",
    ))
    .expect("structural pattern compiles")
});

/// Count direct structural-mutation lines in a raw source body, ignoring
/// every `#[cfg(test)]` item (test modules sit mid-file in `run.rs`, so the
/// scan cannot simply stop at the first one).
fn structural_count(body: &str) -> usize {
    without_test_items(&code_only(body))
        .lines()
        .filter(|line| STRUCTURAL.is_match(line))
        .count()
}

/// Drop each `#[cfg(test)]` attribute and the item it gates: up to the first
/// `;` when that comes before any `{`, else through the matching `}`. Line
/// breaks inside a dropped item are kept so the rest still splits by line.
fn without_test_items(code: &str) -> String {
    const ATTR: &str = "#[cfg(test)]";
    let bytes = code.as_bytes();
    let mut out = String::with_capacity(code.len());
    let mut index = 0;
    while let Some(found) = code[index..].find(ATTR) {
        let start = index + found;
        out.push_str(&code[index..start]);
        let end = test_item_end(bytes, start + ATTR.len());
        out.extend(code[start..end].chars().filter(|c| *c == '\n'));
        index = end;
    }
    out.push_str(&code[index..]);
    out
}

/// Byte offset just past the item that starts at `from`.
fn test_item_end(bytes: &[u8], from: usize) -> usize {
    let mut depth = 0usize;
    let mut index = from;
    while index < bytes.len() {
        match bytes[index] {
            b'"' => index = string_end(bytes, index + 1),
            b'r' if matches!(bytes.get(index + 1), Some(b'"' | b'#'))
                && !bytes
                    .get(index.wrapping_sub(1))
                    .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_') =>
            {
                index = raw_string_end(bytes, index + 1);
            }
            b'\'' => index = char_end(bytes, index),
            b';' if depth == 0 => return index + 1,
            b'{' => {
                depth += 1;
                index += 1;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                index += 1;
                if depth == 0 {
                    return index;
                }
            }
            _ => index += 1,
        }
    }
    bytes.len()
}

fn string_end(bytes: &[u8], mut index: usize) -> usize {
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => return index + 1,
            _ => index += 1,
        }
    }
    bytes.len()
}

/// `index` points just past the `r` of a raw string.
fn raw_string_end(bytes: &[u8], mut index: usize) -> usize {
    let hashes = bytes[index..].iter().take_while(|b| **b == b'#').count();
    index += hashes;
    if bytes.get(index) != Some(&b'"') {
        return index;
    }
    index += 1;
    while index < bytes.len() {
        if bytes[index] == b'"'
            && bytes[index + 1..]
                .iter()
                .take(hashes)
                .filter(|b| **b == b'#')
                .count()
                == hashes
        {
            return index + 1 + hashes;
        }
        index += 1;
    }
    bytes.len()
}

/// A char literal (`'{'`, `'\''`) is skipped whole; a lifetime is one byte.
fn char_end(bytes: &[u8], index: usize) -> usize {
    match bytes.get(index + 1) {
        Some(b'\\') => bytes[index + 2..]
            .iter()
            .skip(1)
            .position(|b| *b == b'\'')
            .map_or(bytes.len(), |offset| index + 4 + offset),
        Some(_) if bytes.get(index + 2) == Some(&b'\'') => index + 3,
        _ => index + 1,
    }
}

fn scanned(key: &str) -> bool {
    !OWNERS.contains(&key) && !key.ends_with("tests.rs") && !key.starts_with("tests/")
}

fn list_path() -> std::path::PathBuf {
    std::path::Path::new(MANIFEST).join("../../test").join(LIST)
}

fn read_list() -> (Vec<String>, BTreeMap<String, usize>) {
    let text = std::fs::read_to_string(list_path())
        .unwrap_or_else(|error| panic!("read test/{LIST}: {error}"));
    let mut header = Vec::new();
    let mut pins = BTreeMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            if pins.is_empty() {
                header.push(line.to_string());
            }
            continue;
        }
        let (path, count) = trimmed
            .rsplit_once(' ')
            .unwrap_or_else(|| panic!("test/{LIST}: malformed line {trimmed:?}"));
        let count = count
            .parse()
            .unwrap_or_else(|_| panic!("test/{LIST}: bad count in {trimmed:?}"));
        pins.insert(path.trim().to_string(), count);
    }
    while header.last().is_some_and(|line| line.trim().is_empty()) {
        header.pop();
    }
    (header, pins)
}

#[test]
fn session_structural_ratchet() {
    let actual: BTreeMap<String, usize> = sources(MANIFEST, &[])
        .into_iter()
        .filter(|(key, _)| scanned(key))
        .map(|(key, body)| (key, structural_count(&body)))
        .filter(|(_, count)| *count > 0)
        .collect();
    let (header, pins) = read_list();

    if std::env::var_os("THEGN_RATCHET_UPDATE").is_some() {
        let mut out = header.join("\n");
        out.push('\n');
        for (path, count) in &actual {
            out.push_str(&format!("{path} {count}\n"));
        }
        std::fs::write(list_path(), out)
            .unwrap_or_else(|error| panic!("write test/{LIST}: {error}"));
        return;
    }

    let mut errors = Vec::new();
    for (path, count) in &actual {
        match pins.get(path) {
            None => errors.push(format!("{path}: {count} new direct mutation line(s)")),
            Some(pin) if count > pin => {
                errors.push(format!(
                    "{path}: {count} direct mutation lines, pinned at {pin}"
                ));
            }
            Some(pin) if count < pin => errors.push(format!(
                "{path}: {count} direct mutation lines, below its pin of {pin}: lower the pin"
            )),
            Some(_) => {}
        }
    }
    for path in pins.keys().filter(|path| !actual.contains_key(*path)) {
        errors.push(format!("{path}: now clean, remove it from the list"));
    }
    assert!(
        errors.is_empty(),
        "Structural session mutation must go through crate::session_handle::SessionHandle \
         (call it as `SessionHandle::method(&mut session, ..)`). test/{LIST} only shrinks; \
         run with THEGN_RATCHET_UPDATE=1 to rewrite it after removing hits.\n{}",
        errors.join("\n")
    );
}

#[test]
fn structural_pattern_counts_direct_mutation_not_handle_calls() {
    assert_eq!(structural_count("tab.center = t;"), 1);
    assert_eq!(
        structural_count("crate::session_handle::SessionHandle::add_tab(&mut session);"),
        0
    );
    assert_eq!(structural_count("g.add_tab();"), 1);
    assert_eq!(structural_count("if a.center == b.center {}"), 0);
    assert_eq!(structural_count("// tab.apply_op(&op)"), 0);
    assert_eq!(
        structural_count("g.add_tab();\n#[cfg(test)]\nmod tests { fn t() { g.add_tab(); } }"),
        1
    );
    let mid_file = concat!(
        "g.add_tab();\n",
        "#[cfg(test)]\nmod a { fn t() { let s = \"}\"; let c = '{'; g.add_tab(); } }\n",
        "#[cfg(test)]\nmod b;\n",
        "fn live<'a>(g: &'a mut G) { g.add_tab(); }\n",
        "#[cfg(test)]\nfn helper() { let r = r#\"}\"#; g.add_tab(); }\n",
        "tab.center = t;\n",
    );
    assert_eq!(
        structural_count(mid_file),
        3,
        "only test-gated items are skipped, not the rest of the file"
    );
}
