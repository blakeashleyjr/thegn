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
            tag_pattern: None,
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
    assert!(
        show(&f.root, branch, "Cargo.lock")
            .unwrap()
            .contains(&format!("version = \"{NEW}\""))
    );
    assert!(
        show(&f.root, branch, "README.md")
            .unwrap()
            .contains(&format!("`{NEW}`"))
    );
    let changelog = show(&f.root, branch, "CHANGELOG.md").unwrap();
    assert!(changelog.contains(&format!(
        "## [{NEW}] — 2026-12-13\n\n### Added\n\n- the release train"
    )));
    assert!(g(&f.root, &["status", "--porcelain"]).is_empty());

    // Every stage is idempotent: a second pass changes nothing.
    let head = g(&f.root, &["rev-parse", branch]);
    stage_bump(&f.root, &plan).unwrap();
    stage_changelog(&f.root, &plan).unwrap();
    assert_eq!(g(&f.root, &["rev-parse", branch]), head);
}

#[test]
fn cut_resume_recovers_a_branch_created_before_any_merge() {
    let f = Fixture::new();
    let plan = f.plan(Vec::new(), None);
    g(
        &f.root,
        &["switch", "-q", "-c", &plan.branch, &plan.base_sha],
    );
    assert!(
        stage_cut(&f.root, &plan).is_err(),
        "new trains refuse pre-existing branches"
    );
    stage_cut_with_resume(&f.root, &plan, true).unwrap();
    assert_eq!(g(&f.root, &["rev-parse", &plan.branch]), plan.base_sha);
}

#[test]
fn cut_resume_finishes_only_the_unrecorded_named_merges() {
    let f = Fixture::new();
    g(&f.root, &["switch", "-q", "-c", "tg/polish-a"]);
    write(&f.root, "polish-a.txt", "a\n");
    g(&f.root, &["add", "polish-a.txt"]);
    g(&f.root, &["commit", "-q", "-m", "polish a"]);
    g(&f.root, &["switch", "-q", "main"]);
    g(&f.root, &["switch", "-q", "-c", "tg/polish-b"]);
    write(&f.root, "polish-b.txt", "b\n");
    g(&f.root, &["add", "polish-b.txt"]);
    g(&f.root, &["commit", "-q", "-m", "polish b"]);
    g(&f.root, &["switch", "-q", "main"]);

    let plan = f.plan(vec!["tg/polish-a".into(), "tg/polish-b".into()], None);
    g(
        &f.root,
        &["switch", "-q", "-c", &plan.branch, &plan.base_sha],
    );
    g(
        &f.root,
        &["merge", "--no-ff", "--no-edit", "--", &plan.merge_shas[0]],
    );
    let first_merge = g(&f.root, &["rev-parse", &plan.branch]);

    stage_cut_with_resume(&f.root, &plan, true).unwrap();
    assert_ne!(g(&f.root, &["rev-parse", &plan.branch]), first_merge);
    assert!(f.root.join("polish-a.txt").exists());
    assert!(f.root.join("polish-b.txt").exists());
    let rows = g(
        &f.root,
        &[
            "rev-list",
            "--first-parent",
            "--merges",
            "--parents",
            &format!("{}..{}", plan.base_sha, plan.branch),
        ],
    );
    let second_parents: Vec<&str> = rows
        .lines()
        .map(|row| row.split_whitespace().nth(2).unwrap())
        .collect();
    assert_eq!(
        second_parents
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>(),
        plan.merge_shas
    );
}

#[test]
fn bump_recovers_its_own_partial_file_update() {
    let f = Fixture::new();
    let plan = f.plan(Vec::new(), None);
    stage_cut(&f.root, &plan).unwrap();
    let original = show(&f.root, &plan.branch, "Cargo.toml").unwrap();
    let bump = BumpPlan {
        old: plan.old.clone(),
        new: plan.new.clone(),
        today: plan.date.clone(),
    };
    let partial = bump_cargo_toml(&original, &bump).unwrap();
    write(&f.root, "Cargo.toml", &partial);

    stage_bump(&f.root, &plan).unwrap();
    assert!(g(&f.root, &["status", "--porcelain"]).is_empty());
    for name in BUMP_FILES {
        assert!(
            show(&f.root, &plan.branch, name)
                .unwrap()
                .contains(&plan.new.to_string())
        );
    }
}

#[test]
fn bump_refuses_unrelated_staged_files() {
    let f = Fixture::new();
    let plan = f.plan(Vec::new(), None);
    stage_cut(&f.root, &plan).unwrap();
    write(&f.root, "unrelated.txt", "keep staged\n");
    g(&f.root, &["add", "unrelated.txt"]);

    let error = stage_bump(&f.root, &plan).unwrap_err();
    assert!(error.to_string().contains("unrelated"), "{error:#}");
    assert_eq!(
        g(&f.root, &["diff", "--cached", "--name-only"]),
        "unrelated.txt"
    );
}

#[cfg(unix)]
#[test]
fn bump_refuses_linked_release_files() {
    use std::os::unix::fs::symlink;

    let f = Fixture::new();
    let plan = f.plan(Vec::new(), None);
    stage_cut(&f.root, &plan).unwrap();
    let target = f.root.parent().unwrap().join("outside-readme.md");
    std::fs::write(&target, "outside\n").unwrap();
    std::fs::remove_file(f.root.join("README.md")).unwrap();
    symlink(&target, f.root.join("README.md")).unwrap();

    assert!(stage_bump(&f.root, &plan).is_err());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "outside\n");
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

#[test]
fn prose_only_notes_leave_changelog_stage_pending() {
    let f = Fixture::new();
    write(
        &f.root,
        "CHANGELOG.md",
        &format!("# Changelog\n\n## [Unreleased]\n\n## [{OLD}] — 2026-12-01\n\n- older\n"),
    );
    g(&f.root, &["add", "CHANGELOG.md"]);
    g(&f.root, &["commit", "-q", "-m", "empty unreleased"]);
    let notes = f.root.parent().unwrap().join("invalid-notes.md");
    std::fs::write(&notes, "Only prose, with no categorized entry.\n").unwrap();
    let error = f
        .train(TrainArgs {
            notes: Some(notes),
            ..f.train_args()
        })
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("supported category"),
        "{error:#}"
    );
    let state = f.state();
    assert_eq!(state.last_stage(), Some(Stage::Bump));
    let changelog = show(&f.root, &state.branch, "CHANGELOG.md").unwrap();
    assert!(!section_has_entries(&changelog, &state.version).unwrap());
}

// ---- the train (slice 2) ----------------------------------------------------------

#[test]
fn train_stops_at_gate_with_candidate_recorded_and_target_untouched() {
    let f = Fixture::new();
    let before_local = g(&f.root, &["rev-parse", "refs/heads/main"]);
    let before_remote = g(&f.remote, &["rev-parse", "refs/heads/main"]);
    let err = f.train(f.train_args()).unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("stopped at stage gate"), "{msg}");
    assert!(
        msg.contains("candidate") && msg.contains("untouched"),
        "{msg}"
    );
    let s = f.state();
    assert_eq!(s.last_stage(), Some(Stage::Changelog));
    assert!(s.tree.is_some());
    assert!(s.branch_sha.is_some());
    assert_ne!(g(&f.root, &["rev-parse", &s.branch]), before_local);
    assert_eq!(g(&f.root, &["rev-parse", "refs/heads/main"]), before_local);
    assert_eq!(
        g(&f.remote, &["rev-parse", "refs/heads/main"]),
        before_remote
    );
    assert!(git_ok(&f.root, &["rev-parse", &format!("refs/tags/{TAG}")]).is_none());
    assert!(!f.state.join(format!("{TAG}.notes.md")).exists());
    let json: serde_json::Value = serde_json::from_str(&render_status(&s, true)).unwrap();
    assert_eq!(json["next"], "gate");
}

#[test]
fn resume_uses_pinned_source_date_and_notes_after_inputs_disappear() {
    let f = Fixture::new();
    write(
        &f.root,
        "CHANGELOG.md",
        &format!("# Changelog\n\n## [Unreleased]\n\n## [{OLD}] — 2026-12-01\n\n- older\n"),
    );
    g(&f.root, &["add", "CHANGELOG.md"]);
    g(&f.root, &["commit", "-q", "-m", "empty unreleased"]);
    let notes = f.root.parent().unwrap().join("saved-notes.md");
    std::fs::write(&notes, "### Added\n\n- saved note\n").unwrap();
    let plan = CutPlan::compute(
        &f.root,
        BumpKind::Alpha,
        "main",
        Vec::new(),
        None,
        Some("2026-12-13".into()),
        Some(&notes),
    )
    .unwrap();
    let tag = format!("v{}", plan.new);
    let mut state = TrainState::new(&tag, &plan.new.to_string(), &plan.branch, &plan.from);
    state.merges = plan.merges.clone();
    state.merge_shas = plan.merge_shas.clone();
    state.base_sha = Some(plan.base_sha.clone());
    state.old_version = Some(plan.old.to_string());
    state.cut_date = Some(plan.date.clone());
    state.notes = plan.notes.clone();
    state.repository = Some(repository_identity(&f.root).unwrap());
    save_state(&f.state, &state).unwrap();

    g(&f.root, &["switch", "-q", "main"]);
    write(&f.root, "after-cut.txt", "source moved\n");
    g(&f.root, &["add", "after-cut.txt"]);
    g(&f.root, &["commit", "-q", "-m", "move source ref"]);
    std::fs::remove_file(&notes).unwrap();

    let error = f
        .train(TrainArgs {
            bump: None,
            resume: Some(Some(tag.clone())),
            ..f.train_args()
        })
        .unwrap_err();
    assert!(format!("{error:#}").contains("stopped at stage gate"));
    let resumed = load_state(&f.state, Some(&tag)).unwrap();
    assert_eq!(resumed.main_at_cut.as_deref(), Some(plan.base_sha.as_str()));
    assert!(
        show(&f.root, &resumed.branch, "CHANGELOG.md")
            .unwrap()
            .contains("- saved note")
    );
}

#[test]
fn resume_refuses_a_different_repository_before_git_mutation() {
    let original = Fixture::new();
    assert!(original.train(original.train_args()).is_err());
    let other = Fixture::new();
    let main_before = g(&other.root, &["rev-parse", "refs/heads/main"]);
    let error = run_train(&other.root, &original.state, original.resume_args()).unwrap_err();
    assert!(format!("{error:#}").contains("different Git repository"));
    assert_eq!(
        g(&other.root, &["rev-parse", "refs/heads/main"]),
        main_before
    );
    assert!(rev(&other.root, &format!("refs/heads/tg/release-{NEW}")).is_none());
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

#[test]
fn state_lookup_rejects_path_components_in_tag() {
    let dir = tempfile::tempdir().unwrap();
    assert!(load_state(dir.path(), Some("../outside")).is_err());
    assert!(load_state(dir.path(), Some("subdir/tag")).is_err());
}

#[test]
fn writer_guard_serializes_same_tag_state() {
    let dir = tempfile::tempdir().unwrap();
    let held = acquire_writer_guard(dir.path(), TAG).unwrap();
    let contender =
        thegn_core::fsperm::open_regular_file_nofollow(&dir.path().join(format!(".{TAG}.lock")))
            .unwrap();
    assert!(matches!(
        contender.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    drop(held);
    assert!(contender.try_lock().is_ok());
}

#[cfg(unix)]
#[test]
fn state_lookup_rejects_symlinked_tag_files() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let victim = dir.path().join("victim.json");
    std::fs::write(&victim, b"{}").unwrap();
    symlink(&victim, dir.path().join(format!("{TAG}.json"))).unwrap();
    assert!(load_state(dir.path(), Some(TAG)).is_err());
    assert!(load_state(dir.path(), None).is_err());
}
