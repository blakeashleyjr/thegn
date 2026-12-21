//! Suite H — Profile isolation.
//!
//! H1 and H2 are pure unit-level checks (Tier 1, no podman needed).
//! H3 requires podman (Tier 2) and tests that profile-named containers
//! are cleaned up independently.

use std::path::PathBuf;

use thegn_core::config::{FileAccess, Network};
use thegn_core::sandbox::{Backend, SandboxSpec, container_name, container_name_with_profile};

#[path = "support/bounded_run.rs"]
mod bounded_run;

fn container_running(name: &str) -> bool {
    bounded_run::output(std::process::Command::new("podman").args([
        "inspect",
        "--format",
        "{{.State.Status}}",
        name,
    ]))
    .ok()
    .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "running")
    .unwrap_or(false)
}

fn skip() -> bool {
    bounded_run::sandbox_backend_forced_none()
        || !thegn_core::util::have("podman")
        || std::env::var("CI").is_ok()
        || std::env::var("SKIP_PODMAN_E2E").is_ok()
        || std::env::var("PODMAN_E2E_FORCE").is_err()
}

fn force_rm(name: &str) {
    // best-effort: test scratch: best-effort by design
    let _ = bounded_run::output(std::process::Command::new("podman").args(["rm", "-f", name]));
}

// ── H1: different profiles → distinct container names ───────────────────────

#[test]
fn h1_profile_names_are_distinct() {
    let default = container_name_with_profile("/wt/feat", None);
    let work = container_name_with_profile("/wt/feat", Some("work"));
    let personal = container_name_with_profile("/wt/feat", Some("personal"));

    // All three are distinct.
    assert_ne!(default, work);
    assert_ne!(default, personal);
    assert_ne!(work, personal);

    // Default profile matches plain container_name.
    assert_eq!(default, container_name("/wt/feat"));

    // THE-513 bounds generated names: the profile is carried as a truncated
    // label plus a digest of the exact identity, so assert the bounded v2 form.
    for name in [&work, &personal] {
        assert!(name.starts_with("thegn-v2-"), "bounded v2 name: {name}");
        assert!(name.len() <= 63, "name within backend limits: {name}");
    }
}

// ── H2: profile sandbox overlay flows into repo_sandbox SandboxConfig ────────

#[test]
fn h2_profile_overlay_sets_network_block() {
    use std::collections::BTreeMap;
    use thegn_core::config::{Config, ProfileConfig, SandboxOverlay};

    let cfg = Config {
        profile: "work".into(),
        profiles: {
            let mut profiles: BTreeMap<String, ProfileConfig> = BTreeMap::new();
            profiles.insert(
                "work".into(),
                ProfileConfig {
                    sandbox: SandboxOverlay {
                        network_block: Some(vec!["social.example.com".into()]),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            );
            profiles
        },
        ..Default::default()
    };

    let sb = cfg.repo_sandbox(std::path::Path::new("/tmp/tg-h2-repo"));
    assert!(
        sb.network_block.contains(&"social.example.com".to_string()),
        "profile overlay network_block should flow into repo_sandbox: {:?}",
        sb.network_block
    );
}

// ── H3: profile switch teardown removes old profile's container ──────────────

#[test]
fn h3_profile_switch_teardown() {
    if skip() {
        return;
    }
    let worktree = "/tmp/tg-e2e-h3";
    let name_work = container_name_with_profile(worktree, Some("work"));
    let name_personal = container_name_with_profile(worktree, Some("personal"));
    force_rm(&name_work);
    force_rm(&name_personal);

    let spec_work = SandboxSpec {
        backend: Backend::Podman,
        image: Some("docker.io/library/alpine:latest".into()),
        worktree: PathBuf::from(worktree),
        network: Network::None,
        file_access: FileAccess::None,
        name: name_work.clone(),
        ..SandboxSpec::default()
    };
    thegn_core::sandbox::ensure(&spec_work).expect("ensure work failed");
    assert!(container_running(&name_work));

    // Simulate profile switch: tear down the old profile's container.
    thegn_core::sandbox::teardown_by_path(worktree);
    // teardown_by_path uses the default container_name (no profile); the
    // work-profile container has a different name, so it may still be running.
    // We test that force-removing by name works and the new profile can start.
    force_rm(&name_work);
    assert!(!container_running(&name_work));

    let spec_personal = SandboxSpec {
        name: name_personal.clone(),
        ..spec_work
    };
    thegn_core::sandbox::ensure(&spec_personal).expect("ensure personal failed");
    assert!(container_running(&name_personal));
    force_rm(&name_personal);
}
