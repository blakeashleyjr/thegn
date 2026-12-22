//! Every control `Verb` is reachable through `ControlHandle` on both transports
//! and is exercised by the transport parity script, or it is listed with a
//! reason in `test/verb-handle-exemptions.tsv`.
//!
//! Source scan, no compile of the host: a verb is *covered* when a handle
//! method mentions `Verb::X` (its `authorize_verb` call), the method has a
//! socket arm and an in-process arm, and the parity script calls the method.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

fn root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(path: &str) -> String {
    fs::read_to_string(root().join(path)).unwrap_or_else(|e| panic!("read {path}: {e}"))
}

/// `(byte offset, name)` of every `fn` in `source`.
fn functions(source: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut offset = 0;
    for line in source.split_inclusive('\n') {
        let words: Vec<&str> = line.split_whitespace().collect();
        if let Some(at) = words.iter().position(|w| *w == "fn")
            && let Some(name) = words.get(at + 1)
        {
            let name: String = name
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            out.push((offset, name));
        }
        offset += line.len();
    }
    out
}

/// The text of function `name` up to the next function.
fn body<'a>(source: &'a str, fns: &[(usize, String)], name: &str) -> &'a str {
    let index = fns
        .iter()
        .position(|(_, n)| n == name)
        .unwrap_or_else(|| panic!("no fn {name}"));
    let end = fns
        .get(index + 1)
        .map_or(source.len(), |(offset, _)| *offset);
    &source[fns[index].0..end]
}

fn all_verbs() -> Vec<String> {
    let source = read("crates/thegn-proto/src/control.rs");
    let start = source
        .find("pub const ALL: &'static [Verb]")
        .expect("Verb::ALL");
    let list = &source[start..start + source[start..].find("];").expect("end of Verb::ALL")];
    list.split("Verb::")
        .skip(1)
        .map(|rest| rest.chars().take_while(|c| c.is_alphanumeric()).collect())
        .collect()
}

#[test]
fn every_verb_is_on_the_handle_on_both_transports_or_exempt_with_a_reason() {
    let handle = read("crates/thegn-host/src/control_handle.rs");
    let handle = handle
        .split("#[cfg(test)]\nmod tests")
        .next()
        .expect("handle source");
    let parity = read("crates/thegn-host/src/control_handle/parity_tests.rs");
    let fns = functions(handle);

    // verb -> the handle methods that mention it.
    let mut covered: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (offset, verb) in handle.match_indices("Verb::").map(|(offset, _)| {
        let verb: String = handle[offset + 6..]
            .chars()
            .take_while(|c| c.is_alphanumeric())
            .collect();
        (offset, verb)
    }) {
        let enclosing = fns
            .iter()
            .take_while(|(start, _)| *start < offset)
            .last()
            .expect("enclosing fn");
        covered.entry(verb).or_default().insert(enclosing.1.clone());
    }

    let mut exemptions = BTreeMap::new();
    for line in read("test/verb-handle-exemptions.tsv").lines() {
        if line.starts_with('#') || line.trim().is_empty() || line.starts_with("verb\t") {
            continue;
        }
        let (verb, reason) = line
            .split_once('\t')
            .unwrap_or_else(|| panic!("two columns: {line}"));
        assert!(
            reason.trim().len() > 12,
            "{verb}: the exemption needs a real reason"
        );
        assert!(
            exemptions
                .insert(verb.to_owned(), reason.to_owned())
                .is_none(),
            "duplicate row {verb}"
        );
    }

    let verbs = all_verbs();
    assert!(
        verbs.len() > 100,
        "Verb::ALL parsed to {} verbs",
        verbs.len()
    );
    let mut problems = Vec::new();
    for verb in &verbs {
        match (covered.get(verb), exemptions.contains_key(verb)) {
            (None, false) => problems.push(format!(
                "{verb}: no ControlHandle method mentions it and it is not exempt; add a handle method with a socket and an in-process arm and a parity-script call, or add a reasoned row to test/verb-handle-exemptions.tsv"
            )),
            (Some(_), true) => problems.push(format!(
                "{verb}: it has a handle method now; remove its stale row from test/verb-handle-exemptions.tsv"
            )),
            (Some(methods), false) => {
                for method in methods {
                    // `pairing_approve` and `pairing_revoke` delegate to
                    // `pairing_change`, which holds both arms.
                    let text = body(handle, &fns, method);
                    let delegated = text.contains("self.pairing_change(");
                    let checked = if delegated { body(handle, &fns, "pairing_change") } else { text };
                    if !(checked.contains("Transport::Socket") && checked.contains("Transport::InProcess")) {
                        problems.push(format!("{verb}: handle method {method} lacks a socket arm or an in-process arm"));
                    }
                    // The parity script lives in `fn script`; a delegating
                    // wrapper is called by its own name.
                    if method != "pairing_change" && !parity.contains(&format!(".{method}(")) {
                        problems.push(format!("{verb}: handle method {method} is not called by the parity script (control_handle/parity_tests.rs)"));
                    }
                }
            }
            (None, true) => {}
        }
    }
    let known: BTreeSet<&String> = verbs.iter().collect();
    for verb in exemptions.keys() {
        if !known.contains(verb) {
            problems.push(format!("{verb}: exemption names no Verb"));
        }
    }
    assert!(
        problems.is_empty(),
        "verb/handle contract:\n{}",
        problems.join("\n")
    );
}
