//! Wire evolution ratchets. These tests intentionally inspect the committed
//! source/schema contract without running a generator or a subprocess.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

const DTO_FILES: &[&str] = &[
    "crates/thegn-proto/src/control_dto.rs",
    "crates/thegn-proto/src/control.rs",
    "crates/thegn-proto/src/view.rs",
    "crates/thegn-proto/src/control_wire.rs",
    "crates/thegn-proto/src/attach_stream.rs",
];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn lines(path: &str) -> Vec<String> {
    fs::read_to_string(root().join(path))
        .unwrap_or_else(|e| panic!("read {path}: {e}"))
        .lines()
        .map(str::to_owned)
        .collect()
}

fn code_lines(path: &str) -> Vec<String> {
    lines(path)
        .into_iter()
        .take_while(|line| line.trim() != "#[cfg(test)]")
        .map(|line| {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") || trimmed.starts_with('*') {
                String::new()
            } else {
                line
            }
        })
        .collect()
}

fn ratchet(name: &str, current: BTreeSet<String>, rule: &str, fix: &str) {
    let path = root().join("test").join(name);
    let original =
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let header = original
        .lines()
        .take_while(|line| line.starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    if std::env::var("THEGN_UPDATE_RATCHETS").as_deref() == Ok("1") {
        let mut body = header;
        if !body.is_empty() {
            body.push('\n');
        }
        for entry in &current {
            body.push_str(entry);
            body.push('\n');
        }
        fs::write(&path, body).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
        return;
    }
    let pinned: BTreeSet<String> = original
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect();
    let added: Vec<_> = current.difference(&pinned).cloned().collect();
    let stale: Vec<_> = pinned.difference(&current).cloned().collect();
    assert!(
        added.is_empty() && stale.is_empty(),
        "{rule}; {fix}. Add these exact lines: {added:?}; remove these stale lines: {stale:?}"
    );
}

/// The type declared by the first `struct`/`enum` line at or after `from`.
fn declared_type(lines: &[String], from: usize) -> Option<String> {
    lines.iter().skip(from).find_map(|line| {
        let words: Vec<&str> = line.split_whitespace().collect();
        let at = words.iter().position(|w| matches!(*w, "struct" | "enum"))?;
        let name = words.get(at + 1)?;
        Some(name.trim_end_matches(['{', '(', '<', ';']).to_owned())
    })
}

#[test]
fn dto_wire_types_reject_unknown_field_deny_attributes() {
    // Pinned by `file::Type`, not by line number, so an unrelated edit above a
    // request type never reads as a violation.
    let mut hits = BTreeSet::new();
    for file in DTO_FILES {
        let source = code_lines(file);
        for (index, line) in source.iter().enumerate() {
            if line.contains("deny_unknown_fields")
                && let Some(name) = declared_type(&source, index)
            {
                hits.insert(format!("{file}::{name}"));
            }
        }
    }
    ratchet(
        "dto-deny-unknown-ratchet.txt",
        hits,
        "mutating request DTOs reject unknown fields so new preconditions cannot be silently ignored",
        "keep deny_unknown_fields on requests; add a feature gate before sending newly required fields",
    );
}

/// The request body types of every mutating (non-GET) route in the generated
/// route table, as `Type`.
fn mutating_request_types() -> BTreeSet<String> {
    let docs = fs::read_to_string(root().join("docs/superpowers/specs/control-api.md"))
        .expect("read generated route table");
    let mut types = BTreeSet::new();
    for line in docs.lines().filter(|line| line.starts_with("| `")) {
        let cells: Vec<_> = line.split('|').map(str::trim).collect();
        if cells.len() < 8 {
            continue;
        }
        let method = cells[1]
            .trim_matches('`')
            .split(' ')
            .next()
            .unwrap_or_default();
        let request = cells[6].trim_matches('`');
        let named =
            request.chars().next().is_some_and(char::is_uppercase) && !request.contains(['{', ' ']);
        if cells[2].trim_matches('`') != "—" && method != "GET" && named {
            types.insert(request.to_owned());
        }
    }
    types
}

/// Mutating request DTOs that do NOT reject unknown fields, as `Type`. A newer
/// client's precondition field (`expected_head`, an idempotency key) sent to
/// an older daemon is silently dropped by such a type, so the daemon runs the
/// request WITHOUT the guard the client believes it asked for. Shrink-only:
/// each entry is a request that still has to be closed (or deliberately kept
/// open with the reason in the ratchet header).
#[test]
fn open_request_dtos_only_shrink() {
    let sources: Vec<(String, Vec<String>)> =
        // `shared_layout.rs` holds main's layout request DTOs (THE-3199).
        [
            "crates/thegn-proto/src",
            "crates/thegn-svc/src/control",
            "crates/thegn-core/src/shared_layout.rs",
        ]
            .iter()
            .flat_map(|dir| {
                let path = root().join(dir);
                if path.is_file() {
                    return vec![path];
                }
                let mut files: Vec<_> = fs::read_dir(path)
                    .expect("read source dir")
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .filter(|path| path.extension().is_some_and(|ext| ext == "rs"))
                    .collect();
                files.sort();
                files
            })
            .map(|path| {
                let rel = path
                    .strip_prefix(root())
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                let text = fs::read_to_string(&path).expect("read source");
                (rel, text.lines().map(str::to_owned).collect())
            })
            .collect();
    let mut open = BTreeSet::new();
    for name in mutating_request_types() {
        let mut found = false;
        for (_, lines) in &sources {
            let Some(index) = lines.iter().position(|line| {
                let words: Vec<&str> = line.split_whitespace().collect();
                words.windows(2).any(|w| {
                    matches!(w[0], "struct" | "enum")
                        && w[1].trim_end_matches(['{', '<', '(']) == name
                })
            }) else {
                continue;
            };
            found = true;
            let mut attributes = String::new();
            for previous in lines[..index].iter().rev().take(20) {
                let previous = previous.trim();
                if previous.ends_with('}') || previous.ends_with(';') {
                    break;
                }
                attributes.push_str(previous);
            }
            if !attributes.contains("deny_unknown_fields") {
                open.insert(name.clone());
            }
            break;
        }
        assert!(
            found,
            "request type {name} from the route table has no definition in thegn-proto or thegn-svc/control"
        );
    }
    ratchet(
        "dto-open-request-ratchet.txt",
        open,
        "a mutating request DTO that ignores unknown fields drops a newer client's preconditions",
        "add #[serde(deny_unknown_fields)] to the request (a new open request type is refused)",
    );
}

/// Deserializing enums without a tolerant catch-all, as `file::Enum`. The body
/// is found by brace depth, so struct variants cannot cut the scan short.
fn closed_deserializing_enums(file: &str) -> BTreeSet<String> {
    let source = code_lines(file);
    let mut found = BTreeSet::new();
    for (index, line) in source.iter().enumerate() {
        let words: Vec<&str> = line.split_whitespace().collect();
        let Some(at) = words.iter().position(|w| *w == "enum") else {
            continue;
        };
        if words[..at]
            .iter()
            .any(|w| !matches!(*w, "pub" | "pub(crate)" | "pub(super)"))
        {
            continue;
        }
        let Some(name) = words.get(at + 1).map(|w| w.trim_end_matches(['{', '<'])) else {
            continue;
        };
        // Everything above the enum back to the previous item (doc comments
        // were blanked by `code_lines`), which is its attribute block.
        let mut attributes = String::new();
        for previous in source[..index].iter().rev().take(20) {
            let previous = previous.trim();
            if previous.ends_with('}') || previous.ends_with(';') {
                break;
            }
            attributes.push_str(previous);
        }
        if !attributes.contains("Deserialize") {
            continue;
        }
        let mut depth = 0i32;
        let mut body = String::new();
        for line in &source[index..] {
            body.push_str(line);
            body.push('\n');
            depth += line.matches('{').count() as i32 - line.matches('}').count() as i32;
            if depth <= 0 && body.contains('{') {
                break;
            }
        }
        let tolerant = body.contains("#[serde(other)]")
            || attributes.contains("deserialize_with")
            || attributes.contains("serde(from")
            || attributes.contains("try_from");
        if !tolerant {
            found.insert(format!("{file}::{name}"));
        }
    }
    found
}

#[test]
fn deserializing_dto_enums_are_open_or_reasoned() {
    let mut closed = BTreeSet::new();
    for file in DTO_FILES {
        closed.extend(closed_deserializing_enums(file));
    }
    let allow_path = root().join("test/dto-closed-enum-ratchet.txt");
    let original = fs::read_to_string(&allow_path).expect("read DTO enum ratchet");
    let pinned_rows: BTreeMap<_, _> = original
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| {
            line.split_once('|')
                .map(|(key, reason)| (key.trim().to_owned(), reason.trim().to_owned()))
        })
        .collect();
    let pinned: BTreeSet<_> = pinned_rows.keys().cloned().collect();
    if std::env::var("THEGN_UPDATE_RATCHETS").as_deref() == Ok("1") {
        let header = original
            .lines()
            .take_while(|line| line.starts_with('#'))
            .collect::<Vec<_>>()
            .join("\n");
        let mut out = header;
        if !out.is_empty() {
            out.push('\n');
        }
        for entry in &closed {
            out.push_str(entry);
            out.push_str(" | REASON REQUIRED\n");
        }
        fs::write(allow_path, out).expect("write DTO enum ratchet");
        return;
    }
    let added: Vec<_> = closed.difference(&pinned).cloned().collect();
    let stale: Vec<_> = pinned.difference(&closed).cloned().collect();
    assert!(
        added.is_empty() && stale.is_empty(),
        "wire-facing Deserialize enums need a tolerant catch-all or an explained ratchet entry; add {added:?} with a reason to test/dto-closed-enum-ratchet.txt, remove stale {stale:?}"
    );
    for (enum_name, reason) in pinned_rows {
        assert!(
            !reason.is_empty() && reason != "REASON REQUIRED",
            "closed DTO enum {enum_name} needs a concrete compatibility reason in test/dto-closed-enum-ratchet.txt"
        );
    }
}

#[test]
fn schema_required_fields_do_not_grow() {
    let snapshot =
        fs::read_to_string(root().join("docs/api/control-v1.json")).expect("read schema snapshot");
    let json: serde_json::Value = serde_json::from_str(&snapshot).expect("parse schema snapshot");
    let mut required = BTreeSet::new();
    fn visit(value: &serde_json::Value, path: &str, out: &mut BTreeSet<String>) {
        if let Some(fields) = value.get("required").and_then(serde_json::Value::as_array) {
            for field in fields.iter().filter_map(serde_json::Value::as_str) {
                out.insert(format!("{path}.{field}"));
            }
        }
        if let Some(properties) = value
            .get("properties")
            .and_then(serde_json::Value::as_object)
        {
            for (name, child) in properties {
                visit(child, &format!("{path}.{name}"), out);
            }
        }
        for key in ["definitions", "$defs", "oneOf", "anyOf", "allOf"] {
            if let Some(children) = value.get(key) {
                if let Some(map) = children.as_object() {
                    for (name, child) in map {
                        visit(child, &format!("{path}.{name}"), out);
                    }
                } else if let Some(array) = children.as_array() {
                    for (index, child) in array.iter().enumerate() {
                        visit(child, &format!("{path}.{index}"), out);
                    }
                }
            }
        }
    }
    visit(&json, "schema", &mut required);
    ratchet(
        "dto-required-fields.txt",
        required,
        "adding a required field to a committed v1 schema breaks old clients",
        "make the field optional or serde-defaulted; remove stale pins only after a schema compatibility decision",
    );
}
