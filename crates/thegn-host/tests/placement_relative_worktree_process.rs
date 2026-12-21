#![expect(
    clippy::disallowed_methods,
    reason = "this process regression invokes the isolated CLI binary"
)]

use std::process::Command;
use thegn_core::store::{
    ComputeLedgerStore, PlacementEventRow, PlacementStore, WorkspaceStore,
};

#[test]
fn placement_plan_and_explain_resolve_relative_worktree_from_a_subdirectory() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    let init = thegn_core::util::git_cmd(&repo)
        .args(["-c", "commit.gpgsign=false", "init", "-q"])
        .output()
        .unwrap();
    assert!(init.status.success());
    let root = repo.canonicalize().unwrap().to_string_lossy().into_owned();
    let state_home = temp.path().join("state");
    let db_path = state_home.join("thegn/thegn.db");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let db = thegn_core::db::Db::open_at(&db_path).unwrap();
    db.set_worktree_env(&root, "machine0").unwrap();
    db.placement_event_put(&PlacementEventRow {
        ts: 1,
        worktree: root.clone(),
        decision: "pinned".into(),
        chosen: "host:build-host-1".into(),
        trace_json: "[]".into(),
    })
    .unwrap();
    drop(db);
    let config = temp.path().join("config.toml");
    std::fs::write(
        &config,
        "[host.build-host-1]\nreach = \"local\"\n\n[env.machine0]\nhost = \"build-host-1\"\n",
    )
    .unwrap();

    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_thegn"))
            .current_dir(repo.join("src"))
            .env("XDG_STATE_HOME", &state_home)
            .env_remove("THEGN_WORKTREE")
            .args(["--config", config.to_str().unwrap()])
            .args(args)
            .output()
            .unwrap()
    };
    let plan = run(&["placement", "plan", "--worktree", "."]);
    assert!(
        plan.status.success(),
        "placement plan failed: {}",
        String::from_utf8_lossy(&plan.stderr)
    );
    assert!(String::from_utf8_lossy(&plan.stdout).contains("decision: pinned"));

    let explain = run(&["placement", "explain", "--worktree", "."]);
    assert!(
        explain.status.success(),
        "placement explain failed: {}",
        String::from_utf8_lossy(&explain.stderr)
    );
    let stdout = String::from_utf8_lossy(&explain.stdout);
    assert!(stdout.contains(&root), "expected root path in {stdout:?}");
    assert!(!stdout.contains("no placement decisions recorded"));
}

#[test]
fn unknown_budget_scope_refusal_is_public_and_precedes_all_writes() {
    let temp = tempfile::tempdir().unwrap();
    let state_home = temp.path().join("state");
    let db_path = state_home.join("thegn/thegn.db");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let db = thegn_core::db::Db::open_at(&db_path).unwrap();
    db.set_compute_budget_limits("zone:typo", "monthly", Some(4.0), 0)
        .unwrap();
    drop(db);
    let config = temp.path().join("config.toml");
    std::fs::write(
        &config,
        "[placement]\nmax_monthly_spend = 20.0\n",
    )
    .unwrap();
    let invoke = |scope: &str, force: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_thegn"));
        command
            .env("XDG_STATE_HOME", &state_home)
            .env_remove("THEGN_WORKTREE")
            .args(["--config", config.to_str().unwrap()])
            .args(["placement", "budget", "--scope", scope, "--set-limit", "10"]);
        if force {
            command.arg("--force");
        }
        command.output().unwrap()
    };

    for scope in ["zone:new-typo", "zone:typo"] {
        let output = invoke(scope, false);
        assert!(!output.status.success(), "unknown scope mutation succeeded");
        let diagnostic = String::from_utf8_lossy(&output.stderr);
        assert!(diagnostic.contains("unknown budget scope"), "{diagnostic:?}");
        assert!(diagnostic.contains("--force"), "{diagnostic:?}");
        assert!(!diagnostic.contains("daemon state"), "{diagnostic:?}");

        let db = thegn_core::db::Db::open_at(&db_path).unwrap();
        assert_eq!(db.compute_budget("global").unwrap(), None);
        if scope == "zone:new-typo" {
            assert_eq!(db.compute_budget(scope).unwrap(), None);
        } else {
            assert_eq!(
                db.compute_budget(scope).unwrap().unwrap().limit_cost,
                Some(4.0)
            );
        }
    }

    let forced = invoke("zone:typo", true);
    assert!(
        forced.status.success(),
        "forced write failed: {}",
        String::from_utf8_lossy(&forced.stderr)
    );
    let db = thegn_core::db::Db::open_at(&db_path).unwrap();
    assert_eq!(
        db.compute_budget("zone:typo").unwrap().unwrap().limit_cost,
        Some(10.0)
    );
}
