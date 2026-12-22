use crate::control_error::ControlErrorCode;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

#[test]
fn control_error_codes_are_pinned_append_only() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let table =
        fs::read_to_string(root.join("test/error-codes.tsv")).expect("read error code contract");
    let pinned: BTreeMap<_, _> = table
        .lines()
        .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
        .map(|line| {
            let mut cols = line.split('\t');
            let variant = cols.next().expect("variant").to_owned();
            let wire = cols.next().expect("wire name").to_owned();
            let status = cols.next().expect("HTTP status").to_owned();
            assert!(
                cols.next().is_none(),
                "extra column in test/error-codes.tsv: {line}"
            );
            (variant, (wire, status))
        })
        .collect();
    let source = fs::read_to_string(root.join("crates/thegn-svc/src/control/client.rs"))
        .expect("read status mapper");
    let mapper = source
        .split("fn status_for_code")
        .nth(1)
        .and_then(|s| s.split("\n}").next())
        .expect("status_for_code function");
    let arms: Vec<_> = mapper.split(',').collect();
    let actual: BTreeMap<_, _> = ControlErrorCode::ALL.iter().map(|code| {
        let variant = format!("{code:?}");
        let wire = code.as_str().to_owned();
        assert!(mapper.contains(&format!("ControlErrorCode::{variant}")),
            "every ControlErrorCode needs status_for_code mapping; add {variant} to the exhaustive match");
        let row = pinned.get(&variant).unwrap_or_else(|| panic!(
            "ControlErrorCode::{variant} is absent from test/error-codes.tsv; append its wire id and status"));
        assert_eq!(row.0, wire, "wire id changed for ControlErrorCode::{variant}");
        assert!(arms.iter().any(|arm| arm.contains(&format!("ControlErrorCode::{variant}"))
            && arm.contains(&format!("=> {}", row.1))),
            "status_for_code mapping for {variant} must return pinned HTTP status {}; fix the match and test/error-codes.tsv", row.1);
        (variant, row.clone())
    }).collect();
    assert_eq!(
        actual.len(),
        pinned.len(),
        "test/error-codes.tsv has stale rows; remove deleted/renamed codes only after an accepted API compatibility decision"
    );
    let docs = fs::read_to_string(root.join("docs/superpowers/specs/control-api.md"))
        .expect("read control API docs");
    for (_, (wire, _)) in actual {
        assert!(
            docs.contains(&wire),
            "control-api.md must document error code `{wire}`"
        );
    }
}
