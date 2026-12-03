//! Source and dependency ratchets for the call-home inventory.

const LOCKFILE: &str = include_str!("../../../Cargo.lock");
const PRIVACY_DOC: &str = include_str!("../../../docs/help/privacy.md");
const USAGE_SOURCE: &str = include_str!("usage.rs");
const UPDATE_SOURCE: &str = include_str!("../../thegn-host/src/update_notice.rs");
const CONFIG_SOURCE: &str = include_str!("../../thegn-core/src/config.rs");

#[test]
fn background_destinations_and_opt_outs_stay_documented() {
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
    assert!(USAGE_SOURCE.contains(
        "cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary"
    ));
    assert!(CONFIG_SOURCE.contains("allow_network: false"));
    assert!(CONFIG_SOURCE.contains("self.check.unwrap_or(!dev_channel)"));
    assert!(PRIVACY_DOC.contains("[update] check = false"));
    assert!(PRIVACY_DOC.contains("[usage] allow_network = true"));
    assert!(PRIVACY_DOC.contains("[usage] enabled = false"));
}

#[test]
fn resolved_dependencies_contain_no_analytics_or_crash_upload_sdk() {
    let forbidden = [
        "amplitude",
        "datadog",
        "heap",
        "mixpanel",
        "posthog",
        "rudderstack",
        "segment",
        "sentry",
    ];
    for line in LOCKFILE.lines().filter(|line| line.starts_with("name = \"")) {
        let Some(name) = line
            .strip_prefix("name = \"")
            .and_then(|line| line.strip_suffix('\"'))
        else {
            continue;
        };
        assert!(
            !forbidden
                .iter()
                .any(|prefix| name == *prefix || name.starts_with(&format!("{prefix}-"))),
            "unexpected analytics or crash-upload dependency: {name}"
        );
    }
}
