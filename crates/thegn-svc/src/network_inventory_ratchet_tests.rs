//! Source and dependency ratchets for the call-home inventory.

const LOCKFILE: &str = include_str!("../../../Cargo.lock");
const DEPENDENCY_BASELINE: &str = include_str!("../../../test/network-dependency-ratchet.txt");
const PRIVACY_DOC: &str = include_str!("../../../docs/help/privacy.md");
const USAGE_SOURCE: &str = include_str!("usage.rs");
const UPDATE_SOURCE: &str = include_str!("../../thegn-host/src/update_notice.rs");
const CONFIG_SOURCE: &str = include_str!("../../thegn-core/src/config.rs");
const TODOIST_SOURCE: &str = include_str!("inbox/todoist.rs");
const VOICE_MODELS_SOURCE: &str = include_str!("voice_models.rs");

#[test]
fn background_destinations_and_opt_outs_stay_documented_ratchet() {
    for destination in [
        "api.github.com",
        "api.anthropic.com",
        "cloudcode-pa.googleapis.com",
    ] {
        assert!(
            PRIVACY_DOC.contains(destination),
            "undocumented destination: {destination}"
        );
    }
    assert!(UPDATE_SOURCE.contains("RELEASE_URL: &str = \"https://api.github.com/"));
    assert!(USAGE_SOURCE.contains("https://api.anthropic.com/api/oauth/usage"));
    assert!(
        USAGE_SOURCE.contains("cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary")
    );
    assert!(CONFIG_SOURCE.contains("allow_network: false"));
    assert!(CONFIG_SOURCE.contains("self.check.unwrap_or(!dev_channel)"));
    assert!(PRIVACY_DOC.contains("[update] check = false"));
    assert!(PRIVACY_DOC.contains("[usage] allow_network = true"));
    assert!(PRIVACY_DOC.contains("`[usage] enabled` (on by default)"));
    assert!(TODOIST_SOURCE.contains("https://api.todoist.com"));
    assert!(PRIVACY_DOC.contains("api.todoist.com"));
    assert!(VOICE_MODELS_SOURCE.contains("https://huggingface.co/"));
    assert!(PRIVACY_DOC.contains("huggingface.co"));
}

#[test]
fn resolved_dependencies_match_reviewed_name_baseline_ratchet() {
    let unexpected = unreviewed_dependencies(LOCKFILE, DEPENDENCY_BASELINE);
    assert!(
        unexpected.is_empty(),
        "new dependency names require review and an explicit baseline update: {unexpected:?}"
    );
}

#[test]
fn dependency_baseline_rejects_new_names_ratchet() {
    let lock = "[[package]]\nname = \"known\"\nversion = \"1.0.0\"\n\n[[package]]\nname = \"new-analytics-sdk\"\nversion = \"1.0.0\"\n";
    assert_eq!(
        unreviewed_dependencies(lock, "known\n"),
        vec!["new-analytics-sdk".to_owned()]
    );
}

fn unreviewed_dependencies(lockfile: &str, baseline: &str) -> Vec<String> {
    use std::collections::BTreeSet;

    let reviewed: BTreeSet<String> = baseline
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect();
    lockfile
        .lines()
        .filter_map(|line| {
            line.strip_prefix("name = \"")
                .and_then(|line| line.strip_suffix('\"'))
        })
        .filter(|name| !reviewed.contains(*name))
        .map(str::to_owned)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}
