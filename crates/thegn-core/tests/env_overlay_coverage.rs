//! Environment overrides for config keys.
//!
//! Every config key is either settable through the generic
//! `THEGN__SECTION__KEY` layer (`thegn_core::env_contract`) or covered by its
//! deny list, which gives the reason. The hand-written
//! `THEGN_<SECTION>_<KEY>` lines in `Config::env_overlay` are frozen
//! compatibility names: the set below may shrink, never grow.

mod common;

use std::collections::BTreeSet;

use thegn_core::env_contract::{EnvClass, REGISTRY, generic_denied, generic_overlay_keys};

fn env_knobs() -> BTreeSet<String> {
    let src = include_str!("../src/config.rs");
    let start = src.find("pub fn env_overlay(").expect("env_overlay fn");
    let end = src[start..]
        .find("\n}\n")
        .map(|i| start + i)
        .unwrap_or(src.len());
    let body = &src[start..end];
    let mut out = BTreeSet::new();
    let mut rest = body;
    while let Some(i) = rest.find("\"THEGN_") {
        let tail = &rest[i + 1..];
        let name: String = tail
            .chars()
            .take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_')
            .collect();
        out.insert(name);
        rest = &rest[i + 1..];
    }
    assert!(out.len() > 40, "env_overlay scan broke: {out:?}");
    out
}

/// How many hand-written names there are. Lower it when one is removed.
const FROZEN: usize = 94;

#[test]
fn compat_overlay_is_frozen() {
    let registered: BTreeSet<String> = REGISTRY
        .iter()
        .filter(|var| var.class == EnvClass::Overlay)
        .map(|var| var.name.to_string())
        .collect();
    let knobs = env_knobs();
    let hint = "env_overlay is frozen compat; every config key is already \
                settable as THEGN__SECTION__KEY";
    assert_eq!(knobs, registered, "{hint}");
    assert_eq!(knobs.len(), FROZEN, "{hint}");
}

#[test]
fn every_schema_key_is_generic_settable_or_denied() {
    let settable: BTreeSet<&str> = generic_overlay_keys()
        .iter()
        .map(|(key, _)| key.as_str())
        .collect();
    // A key inside a list entry (`calendar.accounts.name`) is set through the
    // whole list, so an ancestor that is itself settable covers it.
    let covered = |path: &str| {
        generic_denied(path)
            || settable.contains(path)
            || path
                .match_indices('.')
                .any(|(dot, _)| settable.contains(&path[..dot]))
    };
    let missing: Vec<String> = common::required()
        .keys
        .iter()
        // `*` is a user-named table entry (`[env.<name>]`): no default key.
        .filter(|(section, _)| !section.split('.').any(|part| part == "*"))
        .map(|(section, key)| match section.as_str() {
            "" => key.clone(),
            _ => format!("{section}.{key}"),
        })
        .filter(|path| !covered(path))
        .collect();
    assert!(
        missing.is_empty(),
        "config keys the generic env layer neither sets nor denies: {missing:#?}\n\
         Add a key that is unset by default to UNSET_BY_DEFAULT, or a policy \
         key to GENERIC_DENY with the reason, in env_contract.rs."
    );
}

/// The `env_overlay_covers_every_knob` unit test exercises a fixed map of
/// knobs; this pins that map to the real knob set so a new env line can't be
/// added without being exercised.
#[test]
fn every_env_knob_is_exercised_by_the_coverage_test() {
    let knobs = env_knobs();
    let tests = include_str!("../src/config_tests.rs");
    let start = tests
        .find("fn env_overlay_covers_every_knob(")
        .expect("env_overlay_covers_every_knob test");
    let body = &tests[start..start + 6000];
    let missing: Vec<&String> = knobs
        .iter()
        .filter(|k| *k != "TG_PR_TTL" && !body.contains(&format!("\"{k}\"")))
        .collect();
    assert!(
        missing.is_empty(),
        "env knobs read by env_overlay but not exercised by env_overlay_covers_every_knob: {missing:?}"
    );
}
