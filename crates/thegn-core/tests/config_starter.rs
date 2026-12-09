//! The starter config must stay valid against the real loader.

fn starter_path() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/starter.toml")
}

fn starter_body() -> String {
    std::fs::read_to_string(starter_path()).expect("read config/starter.toml")
}

#[test]
fn starter_config_has_no_validation_diagnostics() {
    let diagnostics = thegn_core::config_validate::validate_diagnostics(&starter_body());
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
}

#[test]
fn starter_config_parses_into_the_typed_config() {
    let body = starter_body();
    let normalized = thegn_core::config_compat::normalize(&body).expect("normalize starter config");
    let parsed = toml::from_str::<thegn_core::config::Config>(&normalized.body);
    assert!(parsed.is_ok(), "typed Config parse failed: {parsed:?}");
}

#[test]
fn starter_config_enables_no_experimental_keys() {
    let body = starter_body();
    let parsed = toml::from_str::<toml::Table>(&body).expect("parse starter config as TOML table");
    for key in ["host", "placement", "voice"] {
        assert!(
            !parsed.contains_key(key),
            "unexpected experimental key {key}"
        );
    }
    if let Some(sandbox) = parsed.get("sandbox").and_then(toml::Value::as_table) {
        assert!(
            !sandbox.contains_key("remote"),
            "unexpected experimental key sandbox.remote"
        );
    }
}

#[test]
fn starter_config_documents_the_standard_sandbox_default() {
    let body = starter_body();
    let parsed = toml::from_str::<toml::Table>(&body).expect("parse starter config as TOML table");
    let sandbox = parsed
        .get("sandbox")
        .and_then(toml::Value::as_table)
        .expect("starter config has a sandbox section");
    assert!(
        !sandbox.contains_key("profile"),
        "starter config must inherit the shipped sandbox profile"
    );
    assert!(body.contains(
        "# Default: standard (read-only $HOME, network on). Set profile = \"sealed\" to hide $HOME and cut the network."
    ));
}

#[test]
fn starter_config_header_points_at_the_reference() {
    let body = starter_body();
    assert!(
        body.lines()
            .next()
            .is_some_and(|line| line.starts_with("# thegn starter config"))
    );
    assert!(body.contains("config/config.toml.example"));
    assert!(body.contains("thegn config validate"));
}

/// Positive control: this must reject an unknown key even though the starter itself is valid.
#[test]
fn unknown_key_in_the_starter_is_rejected() {
    let bad = "[theme]\nno_such_starter_key = 1\n";
    let diagnostics = thegn_core::config_validate::validate_diagnostics(bad);
    assert!(diagnostics.iter().any(|diagnostic| {
        diagnostic.severity == thegn_core::config_validate::ValidationSeverity::Error
            && diagnostic.message.contains("unknown key")
    }));
}

#[test]
fn validation_errors_locate_syntax_unknown_keys_and_wrong_types() {
    let cases = [
        (
            "sandbox.enabled = @\n",
            "TOML syntax error at line 1",
            "line 1",
        ),
        (
            "first = 1\n[sandbox]\nenabled = true\nenabled = false\n",
            "TOML syntax error at line 4",
            "line 4",
        ),
        (
            "[sandbox]\nunknown_policy = true\n",
            "unknown key",
            "line 2",
        ),
        (
            "# leading comment\nsandbox.enabled = \"false\"\n",
            "config would be rejected on load",
            "line 2",
        ),
    ];
    for (body, category, location) in cases {
        let errors = thegn_core::config_validate::validate_str(body);
        assert!(
            errors
                .iter()
                .any(|error| error.contains(category) && error.contains(location)),
            "expected {category} at {location} for {body:?}: {errors:?}"
        );
    }
    let comment_header = "[sandbox] # retain the header's source line\nno_such_key = true\n";
    let errors = thegn_core::config_validate::validate_str(comment_header);
    assert!(
        errors
            .iter()
            .any(|error| error.contains("unknown key") && error.contains("line 2")),
        "{errors:?}"
    );

    let inline = "sandbox = { enabled = true, no_such_key = true }\n";
    let errors = thegn_core::config_validate::validate_str(inline);
    assert!(
        errors
            .iter()
            .any(|error| error.contains("unknown key") && error.contains("line 1")),
        "{errors:?}"
    );

    for spelling in ["projects_dir", "workspaces_dir"] {
        let legacy = format!("# the legacy spelling stays locatable\n{spelling} = 17\n");
        let errors = thegn_core::config_validate::validate_str(&legacy);
        assert!(
            errors.iter().any(|error| {
                error.contains("config would be rejected on load") && error.contains("line 2")
            }),
            "{spelling}: {errors:?}"
        );
    }

    let repeated = "[sandbox.git]\ndeny_refs = [\n  \"refs/heads/ok\",\n  \"heads/main\",\n]\n";
    let errors = thegn_core::config_validate::validate_str(repeated);
    assert!(
        errors.iter().any(|error| {
            error.contains("sandbox.git.deny_refs[1]") && error.contains("line 4")
        }),
        "{errors:?}"
    );
}

#[test]
fn ignorable_unknown_key_does_not_hide_deserialization_rejection() {
    let body = "future_top_level_key = true\n[stats]\nbattery_warn = 256\n";
    let diagnostics = thegn_core::config_validate::validate_diagnostics_with_policy(
        body,
        thegn_core::config_validate::UnknownKeys::RejectSecurityRelevant,
    );
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic.severity == thegn_core::config_validate::ValidationSeverity::Warning
                && diagnostic.message.contains("unknown key")
        }),
        "{diagnostics:?}"
    );
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic.severity == thegn_core::config_validate::ValidationSeverity::Error
                && diagnostic
                    .message
                    .contains("config would be rejected on load")
        }),
        "{diagnostics:?}"
    );
}

#[test]
fn validation_refuses_oversized_source_before_toml_parse() {
    let body = " ".repeat(thegn_core::config_budget::MAX_SOURCE_BYTES + 1);
    let diagnostics = thegn_core::config_validate::validate_diagnostics(&body);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(
        diagnostics[0].severity,
        thegn_core::config_validate::ValidationSeverity::Error
    );
    assert!(
        diagnostics[0]
            .message
            .contains("source exceeds the byte limit")
    );
    assert!(diagnostics[0].message.lines().count() == 1);
}
