use super::*;
use crate::cmd::release::Bump;

const OLD: &str = "0.1.0-alpha.156";
const NEW: &str = "0.1.0-alpha.157";
const TAG: &str = "v0.1.0-alpha.157";

/// A temp repo shaped like the workspace (version files the bump rewrites)
/// with a bare `origin`.
struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    remote: PathBuf,
    state: PathBuf,
}

fn g(root: &Path, args: &[&str]) -> String {
    git(root, args).unwrap_or_else(|e| panic!("{e:#}"))
}

fn write(root: &Path, name: &str, text: &str) {
    std::fs::write(root.join(name), text).unwrap();
}

impl Fixture {
    fn new() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work");
        let remote = dir.path().join("origin.git");
        let state = dir.path().join("state");
        std::fs::create_dir_all(&root).unwrap();
        g(
            dir.path(),
            &[
                "init",
                "-q",
                "--bare",
                "-b",
                "main",
                remote.to_str().unwrap(),
            ],
        );
        g(&root, &["init", "-q", "-b", "main"]);
        for (k, v) in [
            ("user.name", "Release Test"),
            ("user.email", "release@example.invalid"),
            ("commit.gpgsign", "false"),
            ("tag.gpgsign", "false"),
        ] {
            g(&root, &["config", k, v]);
        }
        g(
            &root,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        write(
            &root,
            "Cargo.toml",
            &format!("[workspace]\nmembers = []\n\n[workspace.package]\nversion = \"{OLD}\"\n"),
        );
        let mut lock = String::from("version = 4\n\n");
        for i in 0..5 {
            lock.push_str(&format!(
                "[[package]]\nname = \"crate{i}\"\nversion = \"{OLD}\"\n\n"
            ));
        }
        write(&root, "Cargo.lock", &lock);
        write(
            &root,
            "README.md",
            &format!("# thegn\n\nStatus: alpha (`{OLD}`).\n"),
        );
        write(
            &root,
            "CHANGELOG.md",
            &format!(
                "# Changelog\n\n## [Unreleased]\n\n### Added\n\n- the release train\n\n## [{OLD}] — 2026-12-01\n\n### Fixed\n\n- older\n\n[Unreleased]: https://github.com/blakeashleyjr/thegn/compare/v{OLD}...HEAD\n"
            ),
        );
        g(&root, &["add", "-A"]);
        g(&root, &["commit", "-q", "-m", "init"]);
        g(&root, &["tag", "-a", &format!("v{OLD}"), "-m", "old"]);
        g(&root, &["push", "-q", "origin", "main"]);
        Fixture {
            _dir: dir,
            root,
            remote,
            state,
        }
    }

    fn plan(&self, merges: Vec<String>, notes: Option<&Path>) -> CutPlan {
        CutPlan::compute(
            &self.root,
            BumpKind::Alpha,
            "main",
            merges,
            None,
            Some("2026-12-13".into()),
            notes,
        )
        .unwrap()
    }

    fn train_args(&self) -> TrainArgs {
        TrainArgs {
            bump: Some(Bump::Alpha),
            resume: None,
            from: "main".into(),
            merges: Vec::new(),
            notes: None,
            date: Some("2026-12-13".into()),
            gate: Some("build-host-1".into()),
            gate_passed: None,
            tag_pattern: None,
            push_hooks_path: None,
            publish: false,
            tap: false,
            dry_run: false,
        }
    }

    fn resume_args(&self) -> TrainArgs {
        TrainArgs {
            bump: None,
            resume: Some(Some(TAG.into())),
            ..self.train_args()
        }
    }

    fn train(&self, args: TrainArgs) -> Result<()> {
        run_train(&self.root, &self.state, args)
    }

    fn state(&self) -> TrainState {
        load_state(&self.state, Some(TAG)).unwrap()
    }
}

// ---- cut (slice 1) ------------------------------------------------------------

#[test]
fn cut_builds_the_integration_branch_merges_lines_bumps_and_commits() {
    let f = Fixture::new();
    g(&f.root, &["switch", "-q", "-c", "tg/polish"]);
    write(&f.root, "polish.txt", "polish\n");
    g(&f.root, &["add", "polish.txt"]);
    g(&f.root, &["commit", "-q", "-m", "polish"]);
    g(&f.root, &["switch", "-q", "main"]);

    let plan = f.plan(vec!["tg/polish".into()], None);
    assert_eq!(plan.branch, format!("tg/release-{NEW}"));
    stage_cut(&f.root, &plan).unwrap();
    stage_bump(&f.root, &plan).unwrap();
    stage_changelog(&f.root, &plan).unwrap();

    let branch = &plan.branch;
    assert_eq!(
        g(&f.root, &["log", "-1", "--format=%s", branch]),
        format!("chore(release): {NEW}")
    );
    assert!(
        f.root.join("polish.txt").exists(),
        "merge line is in the cut"
    );
    let toml = show(&f.root, branch, "Cargo.toml").unwrap();
    assert!(toml.contains(&format!("version = \"{NEW}\"")));
    let changelog = show(&f.root, branch, "CHANGELOG.md").unwrap();
    assert!(changelog.contains(&format!(
        "## [{NEW}] — 2026-12-13\n\n### Added\n\n- the release train"
    )));
    assert!(g(&f.root, &["status", "--porcelain"]).is_empty());

    // Every stage is idempotent: a second pass changes nothing.
    let head = g(&f.root, &["rev-parse", branch]);
    stage_cut(&f.root, &plan).unwrap();
    stage_bump(&f.root, &plan).unwrap();
    stage_changelog(&f.root, &plan).unwrap();
    assert_eq!(g(&f.root, &["rev-parse", branch]), head);
}

#[test]
fn cut_with_a_conflicting_merge_line_leaves_no_branch() {
    let f = Fixture::new();
    g(&f.root, &["switch", "-q", "-c", "tg/a"]);
    write(&f.root, "README.md", "conflict a\n");
    g(&f.root, &["commit", "-qam", "a"]);
    g(&f.root, &["switch", "-q", "main"]);
    g(&f.root, &["switch", "-q", "-c", "tg/b"]);
    write(&f.root, "README.md", "conflict b\n");
    g(&f.root, &["commit", "-qam", "b"]);
    g(&f.root, &["switch", "-q", "main"]);

    let plan = f.plan(vec!["tg/a".into(), "tg/b".into()], None);
    let err = stage_cut(&f.root, &plan).unwrap_err();
    assert!(format!("{err:#}").contains("merging tg/b"), "{err:#}");
    assert!(rev(&f.root, &format!("refs/heads/{}", plan.branch)).is_none());
    assert!(g(&f.root, &["status", "--porcelain"]).is_empty());
}

#[test]
fn dry_run_does_not_create_the_branch_or_state_file() {
    let f = Fixture::new();
    let mut args = f.train_args();
    args.dry_run = true;

    f.train(args).unwrap();

    assert!(rev(&f.root, &format!("refs/heads/tg/release-{NEW}")).is_none());
    assert!(!f.state.exists());
}

#[test]
fn changelog_stage_splices_notes_into_an_empty_section() {
    let f = Fixture::new();
    // Empty the Unreleased section so the cut section has no entries.
    write(
        &f.root,
        "CHANGELOG.md",
        &format!(
            "# Changelog\n\n## [Unreleased]\n\n## [{OLD}] — 2026-12-01\n\n- older\n\n[Unreleased]: https://github.com/blakeashleyjr/thegn/compare/v{OLD}...HEAD\n"
        ),
    );
    g(&f.root, &["commit", "-qam", "empty unreleased"]);
    let notes = f.root.parent().unwrap().join("notes.md");
    std::fs::write(&notes, "### Fixed\n\n- spliced\n").unwrap();

    let without = f.plan(Vec::new(), None);
    stage_cut(&f.root, &without).unwrap();
    stage_bump(&f.root, &without).unwrap();
    let err = stage_changelog(&f.root, &without).unwrap_err();
    assert!(err.to_string().contains("pass --notes"), "{err}");

    let with = f.plan(Vec::new(), Some(&notes));
    stage_changelog(&f.root, &with).unwrap();
    let changelog = show(&f.root, &with.branch, "CHANGELOG.md").unwrap();
    assert!(changelog.contains(&format!(
        "## [{NEW}] — 2026-12-13\n\n### Fixed\n\n- spliced\n\n## [{OLD}]"
    )));
    assert_eq!(
        g(&f.root, &["log", "-1", "--format=%s", &with.branch]),
        format!("docs(changelog): notes for {NEW}")
    );
}

// ---- the train (slice 2) ----------------------------------------------------------

#[test]
fn train_stops_at_the_gate_then_lands_pushes_and_tags_on_resume() {
    let f = Fixture::new();
    let err = f.train(f.train_args()).unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("stopped at stage gate"), "{msg}");
    assert!(msg.contains("build-host-1"), "{msg}");
    let s = f.state();
    assert_eq!(s.last_stage(), Some(Stage::Changelog));
    let tree = s.tree.clone().unwrap();

    // The status view names the stage and the next action.
    let text = render_status(&s, false);
    assert!(
        text.contains("stage: changelog") && text.contains("--gate-passed"),
        "{text}"
    );
    let json: serde_json::Value = serde_json::from_str(&render_status(&s, true)).unwrap();
    assert_eq!(json["next"], "gate");

    // A main that has not moved and a gate on the exact tree lands.
    f.train(TrainArgs {
        gate_passed: Some(tree.clone()),
        ..f.resume_args()
    })
    .unwrap();
    let s = f.state();
    assert_eq!(s.next_stage(), None);
    let branch_sha = s.branch_sha.clone().unwrap();
    assert_eq!(g(&f.root, &["rev-parse", "refs/heads/main"]), branch_sha);
    assert_eq!(
        g(&f.remote, &["rev-parse", "refs/heads/main"]),
        branch_sha,
        "push stage"
    );
    assert_eq!(
        g(
            &f.remote,
            &["rev-parse", &format!("refs/tags/{TAG}^{{commit}}")]
        ),
        branch_sha,
        "tag stage"
    );
    for skipped in [
        Stage::BuildAdmission,
        Stage::Publish,
        Stage::Verify,
        Stage::Tap,
    ] {
        let rec = s.completed.iter().find(|r| r.stage == skipped).unwrap();
        assert_eq!(rec.outcome, StageOutcome::Skipped, "{skipped}");
    }
    let notes = std::fs::read_to_string(f.state.join(format!("{TAG}.notes.md"))).unwrap();
    assert_eq!(notes, "### Added\n\n- the release train\n");

    // Resuming a finished train is a no-op.
    f.train(f.resume_args()).unwrap();
}

#[test]
fn gate_result_for_another_tree_refuses() {
    let f = Fixture::new();
    assert!(f.train(f.train_args()).is_err());
    let err = f
        .train(TrainArgs {
            gate_passed: Some("0".repeat(40)),
            ..f.resume_args()
        })
        .unwrap_err();
    assert!(format!("{err:#}").contains("stamp mismatch"), "{err:#}");
    assert!(f.state().gate.is_none());
}

/// Regression: land never gates locally and refuses on a stamp mismatch.
#[test]
fn land_refuses_when_main_moved_or_the_branch_changed_after_the_gate() {
    let f = Fixture::new();
    assert!(f.train(f.train_args()).is_err());
    let tree = f.state().tree.unwrap();
    // Record the gate, but fail the land by moving main first.
    let mut s = f.state();
    let branch = s.branch.clone();
    let main = g(&f.root, &["rev-parse", "main"]);
    s.gate = Some(GateResult {
        tree: tree.clone(),
        main,
        branch: g(&f.root, &["rev-parse", &branch]),
        passed: true,
        source: "operator".into(),
    });
    s.record(Stage::Gate, StageOutcome::Done, "t");
    save_state(&f.state, &s).unwrap();

    g(&f.root, &["switch", "-q", "main"]);
    write(&f.root, "late.txt", "late\n");
    g(&f.root, &["add", "late.txt"]);
    g(&f.root, &["commit", "-qm", "late landing"]);
    let moved = g(&f.root, &["rev-parse", "main"]);
    let err = f.train(f.resume_args()).unwrap_err();
    assert!(
        format!("{err:#}").contains("target branch moved"),
        "{err:#}"
    );
    assert_eq!(g(&f.root, &["rev-parse", "main"]), moved, "main untouched");

    // Changing the branch after the gate is a tree mismatch.
    g(&f.root, &["reset", "-q", "--hard", "HEAD~1"]);
    g(&f.root, &["switch", "-q", &branch]);
    write(&f.root, "extra.txt", "extra\n");
    g(&f.root, &["add", "extra.txt"]);
    g(&f.root, &["commit", "-qm", "after the gate"]);
    let err = f.train(f.resume_args()).unwrap_err();
    assert!(format!("{err:#}").contains("stamp mismatch"), "{err:#}");
}

#[test]
fn tag_stage_refuses_an_existing_tag_at_another_sha() {
    let f = Fixture::new();
    // Someone already pushed the tag at the old commit.
    g(&f.root, &["tag", "-a", TAG, "-m", "squatter", "main"]);
    g(
        &f.root,
        &["push", "-q", "origin", &format!("refs/tags/{TAG}")],
    );
    let squatter = g(&f.remote, &["rev-parse", &format!("refs/tags/{TAG}")]);

    assert!(f.train(f.train_args()).is_err());
    let tree = f.state().tree.unwrap();
    let err = f
        .train(TrainArgs {
            gate_passed: Some(tree),
            ..f.resume_args()
        })
        .unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("never moves or deletes a tag"), "{msg}");
    assert!(msg.contains("stopped at stage tag"), "{msg}");
    assert_eq!(
        g(&f.remote, &["rev-parse", &format!("refs/tags/{TAG}")]),
        squatter
    );
}

#[test]
fn non_alpha_trains_are_refused_unless_the_pattern_allows_them() {
    let f = Fixture::new();
    let mut args = f.train_args();
    args.bump = Some(Bump::Beta);
    let err = f.train(args.clone()).unwrap_err();
    assert!(
        err.to_string()
            .contains("does not match the release tag pattern"),
        "{err}"
    );
    assert!(!f.state.join("v0.1.0-beta.1.json").exists());

    args.tag_pattern = Some(r"^v\d+\.\d+\.\d+-beta\.\d+$".into());
    args.dry_run = true;
    f.train(args).unwrap();
}

#[test]
fn publish_stages_stop_until_automated() {
    let f = Fixture::new();
    assert!(
        f.train(TrainArgs {
            publish: true,
            ..f.train_args()
        })
        .is_err()
    );
    let tree = f.state().tree.unwrap();
    let err = f
        .train(TrainArgs {
            gate_passed: Some(tree),
            ..f.resume_args()
        })
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("build-admission is not automated"),
        "{err:#}"
    );
    assert_eq!(f.state().next_stage(), Some(Stage::BuildAdmission));
}

// ---- push environment and argv ----------------------------------------------------

/// Regression for the `push-clean.sh` incident: a dev `THEGN_CONFIG_DIR`
/// leaked into the relayed pre-push hook.
#[test]
fn push_removes_dev_thegn_variables_and_sets_the_keepalive() {
    let call = push_call(
        "origin",
        &["refs/heads/main:refs/heads/main"],
        Some(Path::new("/srv/publish/hooks")),
        ["THEGN_CONFIG_DIR", "THEGN_STATE_DIR", "PATH", "HOME"].map(String::from),
    )
    .unwrap();
    let cmd = call.command(Path::new("/repo"));
    let envs: Vec<(String, Option<String>)> = cmd
        .get_envs()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.map(|v| v.to_string_lossy().into_owned()),
            )
        })
        .collect();
    for name in ["THEGN_CONFIG_DIR", "THEGN_STATE_DIR"] {
        assert!(
            envs.iter().any(|(k, v)| k == name && v.is_none()),
            "{name} must be removed: {envs:?}"
        );
    }
    assert!(!envs.iter().any(|(k, _)| k == "PATH" || k == "HOME"));
    assert!(envs.contains(&("GIT_SSH_COMMAND".into(), Some(SSH_KEEPALIVE_COMMAND.into()))));
}

#[expect(
    clippy::disallowed_methods,
    reason = "test runs one prepared git push against a temp bare remote"
)]
fn run_status(mut cmd: Command) -> bool {
    cmd.status().unwrap().success()
}

/// The pre-push hook really runs without the dev variables.
#[test]
fn pre_push_hook_sees_no_thegn_variable() {
    let f = Fixture::new();
    let hooks = f.root.parent().unwrap().join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let dump = f.root.parent().unwrap().join("hook-env.txt");
    let hook = hooks.join("pre-push");
    std::fs::write(&hook, format!("#!/bin/sh\nenv > '{}'\n", dump.display())).unwrap();
    thegn_core::fsperm::make_owner_executable(&hook).unwrap();
    write(&f.root, "x.txt", "x\n");
    g(&f.root, &["add", "x.txt"]);
    g(&f.root, &["commit", "-qm", "x"]);
    let call = push_call(
        "origin",
        &["refs/heads/main:refs/heads/main"],
        Some(&hooks),
        ["THEGN_CONFIG_DIR".to_string()],
    )
    .unwrap();
    // An inherited dev override is in the environment before the scrub.
    let mut cmd = thegn_core::util::git_cmd(&f.root);
    cmd.env("THEGN_CONFIG_DIR", "/leak");
    call.apply(&mut cmd);
    let status = run_status(cmd);
    assert!(status, "push failed");
    let env = std::fs::read_to_string(&dump).unwrap();
    assert!(
        !env.lines().any(|l| l.starts_with("THEGN_")),
        "hook saw a THEGN_ variable:\n{env}"
    );
    assert!(env.contains("ServerAliveInterval=30"), "{env}");
}

/// Argv snapshot: credentials never travel on the command line.
#[test]
fn push_argv_carries_no_token() {
    let call = push_call(
        "origin",
        &["refs/tags/v0.1.0-alpha.157:refs/tags/v0.1.0-alpha.157"],
        None,
        ["GH_TOKEN".to_string()],
    )
    .unwrap();
    let cmd = call.command(Path::new("/repo"));
    let argv: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        argv,
        [
            "-C",
            "/repo",
            "-c",
            "core.fsmonitor=false",
            "push",
            "--porcelain",
            "origin",
            "refs/tags/v0.1.0-alpha.157:refs/tags/v0.1.0-alpha.157"
        ]
    );
    assert!(!argv.iter().any(|a| {
        let l = a.to_ascii_lowercase();
        l.contains("token") || l.contains("force") || l.starts_with("http")
    }));
}

#[test]
fn state_file_is_written_atomically_and_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = TrainState::new(TAG, NEW, "tg/release", "main");
    s.record(Stage::Cut, StageOutcome::Done, "t");
    save_state(dir.path(), &s).unwrap();
    assert_eq!(load_state(dir.path(), Some(TAG)).unwrap(), s);
    assert_eq!(load_state(dir.path(), None).unwrap(), s);
    let leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
        .collect();
    assert!(leftovers.is_empty());
}
