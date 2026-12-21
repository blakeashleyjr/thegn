use crate::capability::CATALOG;
use crate::control::{Scope, Verb, required_scope};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

const HEADER: &str = "verb\taudited\tpokes\tprecondition\tidempotent\tconfirm\tlong_running";

fn root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[test]
fn mutating_verb_contract_is_complete_and_resolved() {
    let docs = fs::read_to_string(root().join("docs/superpowers/specs/control-api.md"))
        .expect("read generated route method table");
    let mut methods = BTreeMap::<String, BTreeSet<String>>::new();
    for line in docs.lines().filter(|line| line.starts_with("| `")) {
        let cells: Vec<_> = line.split('|').map(str::trim).collect();
        if cells.len() < 4 {
            continue;
        }
        let route = cells[1].trim_matches('`');
        let Some((method, _)) = route.split_once(' ') else {
            continue;
        };
        let capability = cells[2].trim_matches('`');
        if capability != "—" {
            methods
                .entry(capability.to_owned())
                .or_default()
                .insert(method.to_owned());
        }
    }
    let expected: BTreeSet<String> = Verb::ALL
        .iter()
        .filter(|verb| {
            required_scope(**verb) != Scope::Read
                || CATALOG.iter().filter(|row| row.verb == **verb).any(|row| {
                    methods
                        .get(row.id.as_str())
                        .is_some_and(|verbs| verbs.iter().any(|m| m.as_str() != "GET"))
                })
        })
        .map(|verb| format!("{verb:?}"))
        .collect();
    let catalog: BTreeSet<String> = CATALOG
        .iter()
        .map(|row| format!("{:?}", row.verb))
        .collect();
    let missing_catalog: Vec<_> = expected.difference(&catalog).cloned().collect();
    assert!(
        missing_catalog.is_empty(),
        "mutating verbs need catalog rows: {missing_catalog:?}"
    );

    let path = root().join("test/mutating-verbs.tsv");
    let source = fs::read_to_string(&path).expect("read mutating verb contract");
    let mut rows = BTreeMap::new();
    for line in source
        .lines()
        .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
    {
        let columns: Vec<_> = line.split('\t').collect();
        assert_eq!(columns.len(), 7, "expected seven TSV columns: {line}");
        if columns[0] == "verb" {
            assert_eq!(line, HEADER, "mutating verb TSV header changed");
            continue;
        }
        assert!(
            rows.insert(
                columns[0].to_owned(),
                columns[1..]
                    .iter()
                    .map(|v| (*v).to_owned())
                    .collect::<Vec<_>>()
            )
            .is_none(),
            "duplicate mutating verb row {}",
            columns[0]
        );
    }
    if std::env::var("THEGN_UPDATE_RATCHETS").as_deref() == Ok("1") {
        let mut output = source
            .lines()
            .take_while(|line| line.starts_with('#'))
            .collect::<Vec<_>>()
            .join("\n");
        output.push('\n');
        output.push_str(HEADER);
        output.push('\n');
        for verb in &expected {
            output.push_str(&format!(
                "{verb}\tUNKNOWN\tUNKNOWN\tUNKNOWN\tUNKNOWN\tUNKNOWN\tUNKNOWN\n"
            ));
        }
        fs::write(path, output).expect("write mutating verb contract skeleton");
        return;
    }
    let actual: BTreeSet<_> = rows.keys().cloned().collect();
    let missing: Vec<_> = expected.difference(&actual).cloned().collect();
    let stale: Vec<_> = actual.difference(&expected).cloned().collect();
    assert!(
        missing.is_empty() && stale.is_empty(),
        "test/mutating-verbs.tsv must have exactly one row per mutating Verb; add {missing:?}, remove stale {stale:?}"
    );

    let view_source = fs::read_to_string(root().join("crates/thegn-host/src/daemon/views.rs"))
        .expect("read view registry");
    let registry = view_source
        .split("pub(crate) const REGISTRY")
        .nth(1)
        .and_then(|s| s.split("pub(crate) fn spec_for").next())
        .expect("view registry");
    let topics: BTreeSet<String> = registry
        .lines()
        .filter_map(|line| {
            line.trim()
                .strip_prefix("kind: \"")
                .and_then(|s| s.split('\"').next())
                .map(str::to_owned)
        })
        .collect();
    for (verb, fields) in rows {
        // The audit rule of `thegn_core::control_audit::is_audited`: every verb
        // that is not read-scoped, plus `preview.fetch`.
        let verb_value = Verb::ALL
            .iter()
            .find(|v| format!("{v:?}") == verb)
            .expect("a Verb");
        let audited =
            required_scope(*verb_value) != Scope::Read || *verb_value == Verb::PreviewFetch;
        assert_eq!(
            fields[0],
            if audited { "yes" } else { "no" },
            "{verb}: audited must follow the audit rule"
        );
        assert!(
            fields.iter().all(|field| field != "UNKNOWN"),
            "{verb} has UNKNOWN contract data; inspect its handler and resolve every column"
        );
        assert!(
            matches!(
                fields[3].as_str(),
                "naturally" | "by-precondition" | "by-key" | "no"
            ),
            "{verb}: invalid idempotency value"
        );
        assert!(
            matches!(fields[5].as_str(), "yes" | "no"),
            "{verb}: long_running must be yes/no"
        );
        assert!(
            matches!(fields[4].as_str(), "yes" | "no" | "n/a"),
            "{verb}: confirm must be yes/no/n/a"
        );
        if fields[1] == "none" {
            panic!("{verb}: use none:<reason> to explain no invalidation topic");
        } else if let Some(reason) = fields[1].strip_prefix("none:") {
            assert!(
                !reason.trim().is_empty(),
                "{verb}: explain no invalidation topic"
            );
        } else {
            for topic in fields[1].split(';') {
                assert!(
                    topics.contains(topic),
                    "{verb} names unknown view topic {topic:?}; use a registry kind or none:<reason>"
                );
            }
        }
        if fields[2] == "none" {
            panic!("{verb}: use none:<reason> to explain the absence of a precondition");
        }
        if let Some(reason) = fields[2].strip_prefix("none:") {
            assert!(!reason.trim().is_empty(), "{verb}: explain no precondition");
        }
    }
}
