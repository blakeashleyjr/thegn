//! Crate dependency boundaries (the platform-portability spec).
//!
//! `thegn-core` is substrate-agnostic: no async runtime, no terminal, no PTY,
//! no HTTP client, no forge SDK — so its logic stays pure, portable and
//! 95%-covered. The substrates are owned by specific crates and nothing else
//! may take a *direct* dependency on them. This test reads every workspace
//! member's `Cargo.toml` (normal, build and target-specific dependencies —
//! dev-dependencies are exempt, tests may use anything) and pins the rule.
//!
//! cargo-deny's `[[bans.deny]] wrappers` can't express this (it demands every
//! third-party parent be listed too); `deny.toml` keeps only the outright
//! bans (`vt100`, `russh`).

use std::collections::BTreeMap;
use std::path::Path;

/// substrate crate → workspace crates allowed to depend on it directly.
///
/// `thegn-proxy` is a DELIBERATE addition to the async/HTTP substrates (tokio,
/// reqwest, axum): it is a standalone network daemon binary (`tgproxy`) that
/// terminates HTTP from agent CLIs and streams to upstream providers — exactly
/// the role `thegn-host` and `thegn-svc` already play for their substrates, and
/// impossible to fill without a runtime and a client. The substrate-free rule
/// protects `thegn-core` (see `core_is_substrate_free` below), not every crate;
/// what matters is that the *shared logic* stays in core and the substrates stay
/// pinned to the crates that own an I/O edge. It owns no terminal/PTY substrate,
/// so it appears in no other list here.
const OWNERS: &[(&str, &[&str])] = &[
    (
        "tokio",
        &[
            "thegn-host",
            "thegn-svc",
            "thegn-proxy",
            "thegn-media",
            // The native GUI transport; its manifest target-gates tokio off wasm.
            "thegn-gui",
            // The graphical client's native transport (target-gated: not on wasm32).
            "thegn-client",
        ],
    ),
    ("termwiz", &["thegn-host"]),
    ("portable-pty", &["thegn-host"]),
    ("reqwest", &["thegn-host", "thegn-svc", "thegn-proxy"]),
    ("axum", &["thegn-host", "thegn-svc", "thegn-proxy"]),
    ("alacritty_terminal", &["thegn-term"]),
    ("gix", &["thegn-svc"]),
    ("cpal", &["thegn-voice"]),
    ("whisper-rs", &["thegn-voice"]),
    ("wgpu", &["thegn-gfx", "thegn-gui"]),
    ("winit", &["thegn-gui"]),
    ("cosmic-text", &["thegn-gfx"]),
    // Browser targets only: the client's transport and the GUI's web shell.
    ("web-sys", &["thegn-client", "thegn-gui"]),
];

/// Crates that must stay substrate-free entirely (beyond `OWNERS`): the
/// forbidden-for-everyone-but-owners set is the keys of `OWNERS`; these names
/// additionally may not appear as direct deps of `thegn-core` at all.
const CORE_FORBIDDEN: &[&str] = &[
    "tokio",
    "termwiz",
    "portable-pty",
    "reqwest",
    "axum",
    "alacritty_terminal",
    "hyper",
    "russh",
    "vt100",
    "gix",
    "cpal",
    "whisper-rs",
];

/// Crates shared with the graphical client (`openspec/changes/add-native-client`).
/// They are linked by a browser (`wasm32-unknown-unknown`) and by phones, so
/// they may not take a database, a native parser grammar, process supervision,
/// an OS-call crate or an async runtime as a direct dependency. A new shared
/// crate is added here in the change that creates it. Keep in step with the
/// `check-wasm` recipe's crate list in the justfile.
const PORTABLE_CRATES: &[&str] = &["thegn-proto", "thegn-ui-core", "thegn-term"];

/// Direct dependencies no portable crate may take. Workspace crates that carry
/// these (core, svc, host and the native leaves) are listed too, because
/// depending on one of them pulls the same substrate in transitively.
const PORTABLE_FORBIDDEN: &[&str] = &[
    "rusqlite",
    "tree-sitter",
    "syntect",
    "tokio",
    "nix",
    "libc",
    "portable-pty",
    "termwiz",
    "reqwest",
    "thegn-core",
    "thegn-svc",
    "thegn-host",
    "thegn-proc",
    "thegn-media",
    "thegn-metrics",
];

fn portable_violations(krate: &str, deps: &[String]) -> Vec<String> {
    deps.iter()
        .filter(|dep| PORTABLE_FORBIDDEN.contains(&dep.as_str()) || dep.starts_with("tree-sitter-"))
        .map(|dep| {
            format!(
                "{krate} depends directly on `{dep}`; shared client crates must compile \
                 for wasm32-unknown-unknown (see PORTABLE_FORBIDDEN in \
                 crates/thegn-core/tests/crate_boundaries.rs)"
            )
        })
        .collect()
}

fn workspace_root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// `(crate name, direct non-dev dependency names)` for root and GUI members.
fn members() -> BTreeMap<String, Vec<String>> {
    let root = workspace_root();
    let mut out = BTreeMap::new();
    for workspace in [root.clone(), root.join("gui")] {
        let ws: toml::Value =
            toml::from_str(&std::fs::read_to_string(workspace.join("Cargo.toml")).unwrap())
                .unwrap();
        for member in ws["workspace"]["members"].as_array().unwrap() {
            let dir = workspace.join(member.as_str().unwrap());
            let manifest: toml::Value =
                toml::from_str(&std::fs::read_to_string(dir.join("Cargo.toml")).unwrap()).unwrap();
            let name = manifest["package"]["name"].as_str().unwrap().to_string();
            let mut deps = Vec::new();
            let mut take = |tbl: Option<&toml::Value>| {
                if let Some(t) = tbl.and_then(|t| t.as_table()) {
                    for (k, v) in t {
                        // `foo = { package = "bar" }` renames; use the real crate.
                        let real = v
                            .get("package")
                            .and_then(|p| p.as_str())
                            .unwrap_or(k)
                            .to_string();
                        deps.push(real);
                    }
                }
            };
            take(manifest.get("dependencies"));
            take(manifest.get("build-dependencies"));
            if let Some(targets) = manifest.get("target").and_then(|t| t.as_table()) {
                for (_, t) in targets {
                    take(t.get("dependencies"));
                    take(t.get("build-dependencies"));
                }
            }
            out.insert(name, deps);
        }
    }
    out
}

fn shared_lock_version_mismatches(root_lock: &toml::Value, gui_lock: &toml::Value) -> Vec<String> {
    let mut mismatches = Vec::new();
    for name in ["serde", "serde_json", "tokio"] {
        let versions = |lock: &toml::Value| {
            lock["package"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|package| package["name"].as_str() == Some(name))
                .filter_map(|package| package["version"].as_str())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let root_versions = versions(root_lock);
        let gui_versions = versions(gui_lock);
        if root_versions != gui_versions {
            mismatches.push(format!(
                "{name}: root lock {root_versions:?}, GUI lock {gui_versions:?}"
            ));
        }
    }
    mismatches
}

#[test]
fn gui_lock_shared_dependencies_match_root_lock() {
    let root = workspace_root();
    let root_lock: toml::Value =
        toml::from_str(&std::fs::read_to_string(root.join("Cargo.lock")).unwrap()).unwrap();
    let gui_lock: toml::Value =
        toml::from_str(&std::fs::read_to_string(root.join("gui/Cargo.lock")).unwrap()).unwrap();
    let mismatches = shared_lock_version_mismatches(&root_lock, &gui_lock);
    assert!(
        mismatches.is_empty(),
        "shared dependency versions must match across workspace locks: {}",
        mismatches.join("; ")
    );
}

#[test]
fn shared_lock_version_mismatch_is_reported() {
    let root_lock: toml::Value = toml::from_str(
        "[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\n\
         [[package]]\nname = \"serde_json\"\nversion = \"1.0.0\"\n\
         [[package]]\nname = \"tokio\"\nversion = \"1.0.0\"",
    )
    .unwrap();
    let gui_lock: toml::Value = toml::from_str(
        "[[package]]\nname = \"serde\"\nversion = \"1.0.1\"\n\
         [[package]]\nname = \"serde_json\"\nversion = \"1.0.0\"\n\
         [[package]]\nname = \"tokio\"\nversion = \"1.0.0\"",
    )
    .unwrap();
    assert_eq!(
        shared_lock_version_mismatches(&root_lock, &gui_lock),
        vec![String::from(
            "serde: root lock [\"1.0.0\"], GUI lock [\"1.0.1\"]"
        )]
    );
}

/// The GUI workspace is deliberately excluded from the root workspace, so
/// check its manifests separately. Only the client-facing protocol, UI core,
/// terminal model and control client may cross this crate boundary; the GUI's
/// own renderer crate is the one intra-GUI edge.
#[test]
fn gui_crates_depend_only_on_frontend_crates() {
    let root = workspace_root();
    let allowed: &[&str] = &["thegn-proto", "thegn-ui-core", "thegn-term", "thegn-client"];
    let mut problems = Vec::new();
    for (manifest_path, crate_name) in [
        ("gui/thegn-gfx/Cargo.toml", "thegn-gfx"),
        ("gui/thegn-gui/Cargo.toml", "thegn-gui"),
    ] {
        let manifest: toml::Value =
            toml::from_str(&std::fs::read_to_string(root.join(manifest_path)).unwrap()).unwrap();
        let mut inspect = |section: &str, table: Option<&toml::Value>| {
            if let Some(table) = table.and_then(toml::Value::as_table) {
                for (alias, value) in table {
                    let package = value
                        .get("package")
                        .and_then(toml::Value::as_str)
                        .unwrap_or(alias);
                    let local = value.get("path").is_some();
                    let allowed_local = allowed.contains(&package)
                        || (crate_name == "thegn-gui" && package == "thegn-gfx")
                        || (crate_name == "thegn-gui"
                            && package == "thegn-media"
                            && section == "target cfg(not(target_arch = \"wasm32\"))");
                    if local && !allowed_local {
                        problems.push(format!(
                            "{manifest_path} {section} depends on repo crate `{package}`; use only {allowed:?} (plus thegn-gfx inside the GUI workspace and thegn-media for native thegn-gui only)"
                        ));
                    }
                    if [
                        "thegn-core",
                        "thegn-host",
                        "thegn-svc",
                        "rusqlite",
                        "git2",
                        "gix",
                    ]
                    .contains(&package)
                    {
                        problems.push(format!(
                            "{manifest_path} {section} depends on forbidden `{package}`; route state and git through thegn-client"
                        ));
                    }
                    if package == "tokio"
                        && !(crate_name == "thegn-gui" && section.contains("cfg(not(target_arch"))
                    {
                        problems.push(format!(
                            "{manifest_path} {section} depends on tokio outside the native frontend transport"
                        ));
                    }
                }
            }
        };
        inspect("dependencies", manifest.get("dependencies"));
        inspect("build-dependencies", manifest.get("build-dependencies"));
        if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
            for (target, value) in targets {
                inspect(&format!("target {target}"), value.get("dependencies"));
                inspect(
                    &format!("target {target} build-dependencies"),
                    value.get("build-dependencies"),
                );
            }
        }
    }
    assert!(
        problems.is_empty(),
        "GUI crate boundary violations:\n{}",
        problems.join("\n")
    );
}

#[test]
fn gui_workspace_version_matches_root() {
    let root = workspace_root();
    let root_manifest: toml::Value =
        toml::from_str(&std::fs::read_to_string(root.join("Cargo.toml")).unwrap()).unwrap();
    let gui_manifest: toml::Value =
        toml::from_str(&std::fs::read_to_string(root.join("gui/Cargo.toml")).unwrap()).unwrap();
    assert_eq!(
        gui_manifest["workspace"]["package"]["version"],
        root_manifest["workspace"]["package"]["version"],
        "owner decision 9: bump the GUI and root workspace versions together"
    );
}

#[test]
fn root_lock_has_no_gpu_or_windowing_crates() {
    let lock = std::fs::read_to_string(workspace_root().join("Cargo.lock")).unwrap();
    for forbidden in [
        "name = \"wgpu\"",
        "name = \"winit\"",
        "name = \"cosmic-text\"",
    ] {
        assert!(
            !lock.lines().any(|line| line == forbidden),
            "{forbidden} belongs in gui/Cargo.lock only"
        );
    }
    assert!(
        !lock.lines().any(|line| line.starts_with("name = \"wgpu-")),
        "wgpu helper crates belong in gui/Cargo.lock only"
    );
}

#[test]
fn gui_patch_mirrors_root_alacritty_patch() {
    let root = workspace_root();
    let root_manifest: toml::Value =
        toml::from_str(&std::fs::read_to_string(root.join("Cargo.toml")).unwrap()).unwrap();
    let gui_manifest: toml::Value =
        toml::from_str(&std::fs::read_to_string(root.join("gui/Cargo.toml")).unwrap()).unwrap();
    assert_eq!(
        root_manifest["patch"]["crates-io"]["alacritty_terminal"]["path"].as_str(),
        Some("vendor/alacritty_terminal")
    );
    assert_eq!(
        gui_manifest["patch"]["crates-io"]["alacritty_terminal"]["path"].as_str(),
        Some("../vendor/alacritty_terminal"),
        "a root [patch] does not reach gui/"
    );
}

#[test]
fn substrates_are_only_used_by_their_owners() {
    let members = members();
    let mut problems = Vec::new();
    for (substrate, owners) in OWNERS {
        for (krate, deps) in &members {
            if deps.iter().any(|d| d == substrate) && !owners.contains(&krate.as_str()) {
                problems.push(format!(
                    "{krate} depends directly on `{substrate}`; only {owners:?} may \
                     (see crates/thegn-core/tests/crate_boundaries.rs)"
                ));
            }
        }
        // Owners are a statement of fact, not aspiration: a listed owner that
        // no longer uses the substrate should be removed.
        for owner in *owners {
            let uses = members
                .get(*owner)
                .unwrap_or_else(|| panic!("owner {owner} is not a workspace member"))
                .iter()
                .any(|d| d == substrate);
            assert!(
                uses,
                "{owner} is listed as an owner of `{substrate}` but no longer depends on it"
            );
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn core_is_substrate_free() {
    let members = members();
    let core = &members["thegn-core"];
    let bad: Vec<&String> = core
        .iter()
        .filter(|d| CORE_FORBIDDEN.contains(&d.as_str()))
        .collect();
    assert!(
        bad.is_empty(),
        "thegn-core must stay substrate-agnostic (CLAUDE.md); remove {bad:?} or put the \
         code in thegn-svc / thegn-host"
    );
    // The sanctioned leaf edges, so a change here is deliberate.
    assert!(core.iter().any(|d| d == "thegn-media"));
    // Owner-approved for THE-368 (2026-10-20); the process leaf stays core-free.
    assert!(core.iter().any(|d| d == "thegn-proc"));
    // The serde-only Windows sandbox wire crate (THE-2138): a leaf with no
    // runtime and no OS calls, so core may lower Windows sandbox policies into
    // it (WS06-P1-01) while staying substrate-free.
    assert!(core.iter().any(|d| d == "thegn-sandbox-proto"));
}

#[test]
fn shared_crates_are_wasm_clean() {
    let members = members();
    let mut problems = Vec::new();
    for krate in PORTABLE_CRATES {
        let deps = members
            .get(*krate)
            .unwrap_or_else(|| panic!("portable crate {krate} is not a workspace member"));
        problems.extend(portable_violations(krate, deps));
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    // The edge points one way: core consumes the protocol crate, never the reverse.
    assert!(members["thegn-core"].iter().any(|d| d == "thegn-proto"));

    // thegn-client is portable too, but its tokio dependency is deliberately
    // target-gated to native transport. Check base and wasm dependencies while
    // allowing the native module's tokio substrate.
    let client: toml::Value = toml::from_str(
        &std::fs::read_to_string(workspace_root().join("crates/thegn-client/Cargo.toml")).unwrap(),
    )
    .unwrap();
    let forbidden = [
        "thegn-core",
        "thegn-host",
        "thegn-svc",
        "rusqlite",
        "git2",
        "gix",
    ];
    let mut bad = Vec::new();
    let mut inspect = |section: &str, table: Option<&toml::Value>| {
        if let Some(table) = table.and_then(toml::Value::as_table) {
            for (alias, value) in table {
                let package = value
                    .get("package")
                    .and_then(toml::Value::as_str)
                    .unwrap_or(alias);
                if forbidden.contains(&package) {
                    bad.push(format!("{section} depends on forbidden `{package}`"));
                }
                if package == "tokio" {
                    bad.push(format!(
                        "{section} depends on tokio; only the native target may use the transport runtime"
                    ));
                }
            }
        }
    };
    inspect("dependencies", client.get("dependencies"));
    if let Some(targets) = client.get("target").and_then(toml::Value::as_table) {
        for (target, value) in targets {
            // `cfg(not(target_arch = "wasm32"))` is the NATIVE table, where
            // tokio is allowed; only a table that applies to wasm is checked.
            if target.contains("wasm32") && !target.contains("not(") {
                inspect(&format!("target {target}"), value.get("dependencies"));
            }
        }
    }
    assert!(
        bad.is_empty(),
        "thegn-client portability violations: {}",
        bad.join("\n")
    );
}

#[test]
fn proto_depends_only_on_wire_leaf_deps() {
    let members = members();
    let deps = &members["thegn-proto"];
    assert!(
        deps.iter().all(|dep| matches!(
            dep.as_str(),
            // unicode-width: `theme::agent_glyph` measures glyph cell width
            // (a pure leaf crate with no dependencies of its own).
            // base64, url: `control_invite` QR decoding and relay-URL
            // validation (pure Rust, wasm-clean).
            "base64" | "schemars" | "serde" | "serde_json" | "unicode-width" | "url"
        )),
        "thegn-proto normal dependencies must stay within the wire leaf set: {deps:?}"
    );
}

/// The Android client links `thegn-proto`, `thegn-term` and `thegn-client`
/// (`just check-android`). `members()` reads every target table, so this walk
/// is a superset of the `aarch64-linux-android` normal-dependency graph: no
/// path from those crates, through any target table, may reach core, svc or host.
#[test]
fn android_crates_never_reach_core_svc_host() {
    let members = members();
    let mut seen = std::collections::BTreeSet::new();
    let mut stack: Vec<&str> = vec!["thegn-proto", "thegn-term", "thegn-client"];
    while let Some(krate) = stack.pop() {
        if !seen.insert(krate) {
            continue;
        }
        // External crates are not workspace members; nothing to walk.
        let Some(deps) = members.get(krate) else {
            continue;
        };
        for dep in deps {
            assert!(
                !matches!(dep.as_str(), "thegn-core" | "thegn-svc" | "thegn-host"),
                "{krate} depends on `{dep}`; the Android client crates must not reach core, svc or host"
            );
            stack.push(dep);
        }
    }
}

#[test]
fn portable_forbidden_rule_flags_substrates() {
    let deps = [
        "serde",
        "tokio",
        "tree-sitter-rust",
        "thegn-core",
        "thiserror",
    ]
    .map(String::from);
    let problems = portable_violations("thegn-x", &deps);

    assert_eq!(problems.len(), 3, "{problems:?}");
    for dependency in ["tokio", "tree-sitter-rust", "thegn-core"] {
        assert!(
            problems.iter().any(|problem| {
                problem.contains(format!("depends directly on `{dependency}`").as_str())
            }),
            "{dependency} was not flagged: {problems:?}"
        );
    }
    assert!(problems.iter().all(|problem| problem.contains("thegn-x")));
    assert!(!problems.iter().any(|problem| problem.contains("serde")));
    assert!(!problems.iter().any(|problem| problem.contains("thiserror")));
}

/// `[workspace.lints]` (notably `let_underscore_future = "deny"`, the gate
/// ARCHITECTURE.md §9 names) applies ONLY to members that opt in with
/// `[lints] workspace = true`. A member that forgets silently loses every
/// workspace lint — which is exactly what happened to `thegn-proxy` (THE-77 F3).
#[test]
fn every_member_inherits_workspace_lints() {
    let root = workspace_root();
    let ws: toml::Value =
        toml::from_str(&std::fs::read_to_string(root.join("Cargo.toml")).unwrap()).unwrap();
    let mut missing = Vec::new();
    for m in ws["workspace"]["members"].as_array().unwrap() {
        let rel = m.as_str().unwrap();
        let manifest_path = root.join(rel).join("Cargo.toml");
        let manifest: toml::Value =
            toml::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
        let opted_in = manifest
            .get("lints")
            .and_then(|l| l.get("workspace"))
            .and_then(toml::Value::as_bool)
            == Some(true);
        if !opted_in {
            missing.push(format!("{rel}/Cargo.toml"));
        }
    }
    assert!(
        missing.is_empty(),
        "these members do not inherit [workspace.lints] — add\n\n    [lints]\n    workspace = \
         true\n\nto each of: {missing:?}"
    );
}

#[test]
fn every_member_is_covered() {
    // A new crate must be placed: either it owns nothing (fine) or it is added
    // to OWNERS. This just pins the member list so renames surface here.
    let names: Vec<String> = members().keys().cloned().collect();
    for owner in OWNERS.iter().flat_map(|(_, o)| o.iter()) {
        assert!(names.iter().any(|n| n == owner), "unknown owner {owner}");
    }
    assert!(names.len() >= 11, "{names:?}");
}

#[test]
fn plugin_sdk_is_not_a_dependency_of_any_other_member() {
    const SDK_DEPENDENTS: &[&str] = &[]; // The Todoist example adds itself here deliberately.
    let members = members();
    assert!(members.contains_key("thegn-plugin-sdk"));
    let mut problems = Vec::new();
    for (krate, deps) in &members {
        if deps
            .iter()
            .any(|dependency| dependency == "thegn-plugin-sdk")
            && !SDK_DEPENDENTS.contains(&krate.as_str())
        {
            problems.push(krate);
        }
    }
    assert!(
        problems.is_empty(),
        "the plugin SDK is plugin-side only and must stay off the host link graph: {problems:?}"
    );
}

#[test]
fn plugin_sdk_keyring_features_match_the_host_so_the_lockfile_does_not_fork() {
    let root = workspace_root();
    let sdk: toml::Value = toml::from_str(
        &std::fs::read_to_string(root.join("crates/thegn-plugin-sdk/Cargo.toml")).unwrap(),
    )
    .unwrap();
    let host: toml::Value = toml::from_str(
        &std::fs::read_to_string(root.join("crates/thegn-host/Cargo.toml")).unwrap(),
    )
    .unwrap();
    let sdk_keyring = &sdk["dependencies"]["keyring"];
    let host_keyring = &host["dependencies"]["keyring"];
    assert_eq!(
        sdk_keyring["version"].as_str(),
        host_keyring["version"].as_str()
    );
    assert_eq!(
        sdk_keyring["default-features"].as_bool(),
        host_keyring["default-features"].as_bool()
    );
    let mut sdk_features: Vec<&str> = sdk_keyring["features"]
        .as_array()
        .unwrap()
        .iter()
        .map(|feature| feature.as_str().unwrap())
        .collect();
    let mut host_features: Vec<&str> = host_keyring["features"]
        .as_array()
        .unwrap()
        .iter()
        .map(|feature| feature.as_str().unwrap())
        .collect();
    sdk_features.sort_unstable();
    host_features.sort_unstable();
    assert_eq!(sdk_features, host_features);
}

#[test]
fn plugin_sdk_state_directory_env_matches_the_host_contract() {
    let root = workspace_root();
    let host_env =
        std::fs::read_to_string(root.join("crates/thegn-svc/src/plugin/env.rs")).unwrap();
    let sdk_local =
        std::fs::read_to_string(root.join("crates/thegn-plugin-sdk/src/local.rs")).unwrap();
    let host_value = host_env
        .lines()
        .find_map(|line| {
            line.strip_prefix("pub const PLUGIN_STATE_DIR_ENV: &str = \"")?
                .strip_suffix("\";")
        })
        .expect("host plugin state environment constant");
    assert!(
        sdk_local.contains(&format!("var_os(\"{host_value}\")")),
        "SDK from_host must read the host's PLUGIN_STATE_DIR_ENV ({host_value})"
    );
}
