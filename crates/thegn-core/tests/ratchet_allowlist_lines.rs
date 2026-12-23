//! Every test/*-ratchet.txt is a set: a repeated entry line is an error
//! (THE-4384: merge=union can double a line both branches touched).

use std::collections::BTreeSet;
use std::path::Path;

fn duplicate_lines(text: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut duplicates = BTreeSet::new();
    for line in text
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty() && !line.trim_start().starts_with('#'))
    {
        let entry = line.to_string();
        if !seen.insert(entry.clone()) {
            duplicates.insert(entry);
        }
    }
    duplicates.into_iter().collect()
}

// test code: inspect the allowlists the bespoke loaders read from the workspace.
#[test]
fn ratchet_allowlists_have_no_duplicate_lines() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test");
    let entries = std::fs::read_dir(&directory)
        .unwrap_or_else(|error| panic!("read {}: {error}", directory.display()));
    let mut files_found = 0;
    for entry in entries {
        let entry = entry.unwrap_or_else(|error| {
            panic!("read entry in {}: {error}", directory.display())
        });
        let name = entry.file_name();
        if !name.to_string_lossy().ends_with("-ratchet.txt") {
            continue;
        }
        files_found += 1;
        let path = entry.path();
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
        let duplicates = duplicate_lines(&text);
        assert!(
            duplicates.is_empty(),
            concat!(
                "test/{}: duplicate allowlist lines {:?} — delete the repeats ",
                "(merge=union can double a line)"
            ),
            name.to_string_lossy(),
            duplicates
        );
    }
    assert!(
        files_found >= 50,
        "expected at least 50 ratchet allowlists, found {files_found}"
    );
}

#[test]
fn duplicate_lines_detects_repeats_and_ignores_comments() {
    assert_eq!(
        duplicate_lines("# h\n# h\na\n\tb\na\n"),
        vec!["a".to_string()]
    );
    assert!(duplicate_lines("\tb\nb\n").is_empty());
}
