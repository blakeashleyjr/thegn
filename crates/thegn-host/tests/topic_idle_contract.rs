use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

fn root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[test]
fn every_registered_view_topic_is_pinned_to_the_idle_test() {
    let registry = fs::read_to_string(root().join("crates/thegn-host/src/daemon/views.rs"))
        .expect("read view topic registry");
    let registry = registry
        .split("pub(crate) const REGISTRY")
        .nth(1)
        .and_then(|s| s.split("pub(crate) fn spec_for").next())
        .expect("registry body");
    let kinds: BTreeSet<String> = registry
        .lines()
        .filter_map(|line| {
            line.trim()
                .strip_prefix("kind: \"")
                .and_then(|s| s.split('\"').next())
                .map(str::to_owned)
        })
        .collect();
    let inventory = fs::read_to_string(root().join("test/topic-idle-tests.txt"))
        .expect("read topic idle-test inventory");
    let pinned: BTreeSet<String> = inventory
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect();
    let added: Vec<_> = kinds.difference(&pinned).cloned().collect();
    let stale: Vec<_> = pinned.difference(&kinds).cloned().collect();
    assert!(
        added.is_empty() && stale.is_empty(),
        "every topic in daemon/views.rs needs a zero-subscriber test inventory row; add {added:?} to test/topic-idle-tests.txt and cover it in views/tests.rs, remove stale {stale:?}"
    );
    let tests = fs::read_to_string(root().join("crates/thegn-host/src/daemon/views/tests.rs"))
        .expect("read topic tests");
    assert!(
        tests.contains("async fn with_no_subscriber_nothing_runs_at_all"),
        "view topics need the zero-subscriber idle test in daemon/views/tests.rs"
    );
}

#[test]
fn registry_topics_deliberately_set_policy_and_time_driven_refresh() {
    let source = fs::read_to_string(root().join("crates/thegn-host/src/daemon/views.rs"))
        .expect("read view topic registry");
    let registry = source
        .split("pub(crate) const REGISTRY")
        .nth(1)
        .and_then(|s| s.split("pub(crate) fn spec_for").next())
        .expect("registry body");
    let rows: Vec<_> = registry.split("TopicSpec {").skip(1).collect();
    assert!(
        !rows.is_empty(),
        "the view registry must declare TopicSpec rows"
    );
    for row in rows {
        // The row ends at the closing brace at the registry's own indent; the
        // nested `pacing: Pacing { .. }` closes one level deeper.
        let row = row.split("\n    },").next().unwrap_or(row);
        assert!(
            row.contains("user_level: true,") || row.contains("user_level: false,"),
            "every topic row must deliberately set user_level: {row}"
        );
        assert!(
            row.contains("time_driven: true,") || row.contains("time_driven: false,"),
            "every topic row must deliberately set time_driven: {row}"
        );
        if row.contains("time_driven: true,") {
            assert!(
                source.contains("fn next_refresh("),
                "time-driven view topics require TopicBuilder::next_refresh"
            );
        }
    }
    let refresh = source
        .split("fn next_refresh(")
        // The last definition is the registry's impl; the first is the trait
        // default, which is `None`.
        .last()
        .and_then(|s| s.split("\n    }\n}").next())
        .expect("TopicBuilder::next_refresh implementation");
    for (kind, arm) in [
        ("weather", "TopicId::Weather"),
        ("metrics", "TopicId::Metrics"),
        ("usage", "TopicId::Usage"),
        ("calendar", "TopicId::Calendar"),
        ("panel:pr", "PanelSection::Pr"),
        ("panel:review", "PanelSection::Review"),
        ("panel:ci", "PanelSection::Ci"),
        ("containers", "TopicId::Containers"),
    ] {
        if registry.contains(&format!("kind: \"{kind}\"")) {
            assert!(
                refresh.contains(arm),
                "time-driven topic {kind} needs a next_refresh arm"
            );
        }
    }
}
