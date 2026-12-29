use std::collections::{BTreeMap, BTreeSet};

use super::*;
use crate::config::{Config, MapEnv};

fn map_env(pairs: &[(&str, &str)]) -> MapEnv {
    MapEnv(
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect::<BTreeMap<_, _>>(),
    )
}

/// Load with no config file.
fn load(env: &[(&str, &str)], overrides: &[&str]) -> Config {
    let dir = tempfile::tempdir().unwrap();
    let overrides: Vec<String> = overrides.iter().map(|value| value.to_string()).collect();
    Config::load_layered(
        &map_env(env),
        &overrides,
        Some(dir.path().join("absent.toml")),
    )
}

#[test]
fn generic_env_name_maps_dots_to_double_underscores() {
    assert_eq!(generic_env_name("theme.accent"), "THEGN__THEME__ACCENT");
    assert_eq!(generic_env_name("repo_roots"), "THEGN__REPO_ROOTS");
}

#[test]
fn generic_names_are_unique_and_well_formed() {
    let mut names = BTreeSet::new();
    for (key, name) in generic_overlay_keys() {
        assert!(names.insert(name), "{key}: {name} names two keys");
        assert!(
            name.strip_prefix("THEGN__").is_some_and(|rest| {
                !rest.is_empty()
                    && rest
                        .chars()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
            }),
            "{name}"
        );
    }
    assert!(names.len() > 300, "the key walk broke: {names:?}");
}

#[test]
fn generic_overlay_sets_a_nested_key_after_the_compat_name() {
    assert_eq!(
        load(&[("THEGN__THEME__ACCENT", "cyan")], &[]).theme.accent,
        "cyan"
    );
    let both = [
        ("THEGN_THEME_ACCENT", "red"),
        ("THEGN__THEME__ACCENT", "cyan"),
    ];
    assert_eq!(load(&both, &[]).theme.accent, "cyan");
}

#[test]
fn generic_overlay_wins_over_the_file_and_survives_a_broken_one() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    for body in ["[theme]\naccent = \"red\"\n", "not toml ["] {
        std::fs::write(&path, body).unwrap();
        let env = map_env(&[("THEGN__THEME__ACCENT", "cyan")]);
        let cfg = Config::load_layered(&env, &[], Some(path.clone()));
        assert_eq!(cfg.theme.accent, "cyan", "{body}");
    }
}

#[test]
fn cli_set_wins_over_generic_env() {
    let cfg = load(&[("THEGN__THEME__ACCENT", "cyan")], &["theme.accent=red"]);
    assert_eq!(cfg.theme.accent, "red");
}

#[test]
fn an_invalid_generic_value_is_skipped_and_reported_by_name_only() {
    let env = [("THEGN__UI__CONFIRM_QUIT", "s3cret")];
    let (cfg, warnings, supplied) = crate::config_diagnostics::capture_quiet(|| load(&env, &[]));
    assert_eq!(cfg.ui.confirm_quit, Config::default().ui.confirm_quit);
    assert_eq!(supplied, ["THEGN__UI__CONFIRM_QUIT:override"]);
    assert!(!warnings.join("\n").contains("s3cret"), "{warnings:?}");
}

#[test]
fn log_settings_reach_the_logger_that_starts_before_the_config() {
    let env = map_env(&[("THEGN__LOG__MAX_FILES", "7")]);
    assert_eq!(crate::config::log_config_from_env(&env).max_files, 7);
}

#[test]
fn generic_overlay_never_sets_a_denied_key() {
    let tree = serde_json::to_value(Config::default()).unwrap();
    for prefix in GENERIC_DENY {
        // Setting the parent table would replace the denied key with it.
        for (key, _) in generic_overlay_keys() {
            let related = |a: &str, b: &str| a == b || a.starts_with(&format!("{b}."));
            assert!(
                !related(key, prefix) && !related(prefix, key),
                "{key} reaches the denied {prefix}"
            );
        }
    }
    assert!(generic_denied("autopilot.enabled"));
    assert!(!generic_denied("profile_order"), "a prefix is a whole part");

    assert_eq!(tree["autopilot"]["enabled"], false);
    let cfg = load(
        &[
            ("THEGN__AUTOPILOT__ENABLED", "true"),
            ("THEGN__SERVE__REQUIRE_APPROVAL", "false"),
        ],
        &[],
    );
    let after = serde_json::to_value(cfg).unwrap();
    assert_eq!(after["autopilot"], tree["autopilot"]);
    assert_eq!(after["serve"], tree["serve"]);
}

/// Every listed key really is settable: the path resolves and the value
/// passes the field's type.
#[test]
fn every_generic_key_can_be_set() {
    let tree = serde_json::to_value(Config::default()).unwrap();
    let mut refused = Vec::new();
    for (key, name) in generic_overlay_keys() {
        let current = key
            .split('.')
            .try_fold(&tree, |node, part| node.get(part))
            .filter(|value| !value.is_null());
        let candidates = match current {
            Some(serde_json::Value::String(text)) => vec![format!("{text:?}")],
            Some(value) => vec![value.to_string()],
            // Unset by default: one of these fits every such field. They are
            // not defaults, which these fields omit when serialized and
            // `--set` therefore refuses.
            None => [
                "true",
                "false",
                "44",
                "0.5",
                "#112233",
                "vim",
                "yazi",
                "[\"work\"]",
                "[{ name = \"work\" }]",
            ]
            .map(str::to_string)
            .to_vec(),
        };
        let settable = candidates.iter().any(|value| {
            let pairs = generic_env_pairs(&map_env(&[(name, value)]));
            let [pair] = pairs.as_slice() else {
                panic!("{name} gave {pairs:?}");
            };
            let (pair_key, pair_value) = pair.split_once('=').unwrap();
            assert_eq!((pair_key, pair_value), (key.as_str(), value.as_str()));
            Config::apply_override_str(&mut Config::default(), pair_key, pair_value).is_ok()
        });
        if !settable {
            refused.push(key);
        }
    }
    assert!(refused.is_empty(), "{refused:?}");
}
