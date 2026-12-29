use super::*;
use crate::integrate::{candidate_branches, fold_active_repo, hold_unenqueued};
use std::collections::HashSet;
use thegn_core::config::{Config, OnLanded};
use thegn_core::db::Db;
use thegn_core::store::{WorkspaceStore, WorktreeAuxStore};
use thegn_core::util;

struct Fixture {
    _env: crate::testenv::EnvVarGuard,
    _root: tempfile::TempDir,
    repo: PathBuf,
    queued: PathBuf,
    unqueued: PathBuf,
    db: Db,
    config: Config,
}

#[expect(clippy::disallowed_methods)]
fn git(path: &Path, args: &[&str]) -> String {
    let out = util::git_cmd(path).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

impl Fixture {
    // Positive strict-snapshot steps are Unix-only. Windows runs an actual
    // unsupported-admission/no-mutation assertion instead of ignoring the test.
    // Snapshot-disabled automatic folds require the same canonical history proof.
    fn supported_or_refused(&self) -> bool {
        if thegn_core::sandbox_backend::host_os() != thegn_core::sandbox_backend::HostOs::Windows {
            return true;
        }
        let queued = Self::snapshot(&self.queued);
        let unqueued = Self::snapshot(&self.unqueued);
        let error = candidate_branches(&self.config.merge_queue, &self.repo, "main")
            .err()
            .expect("Windows strict snapshot must refuse");
        assert!(format!("{error:#}").contains("unsupported"));
        assert_eq!(Self::snapshot(&self.queued), queued);
        assert_eq!(Self::snapshot(&self.unqueued), unqueued);
        false
    }

    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("thegn-candidate-")
            .tempdir_in(std::fs::canonicalize(std::env::temp_dir()).unwrap())
            .unwrap();
        let state = root.path().join("state");
        let config_home = root.path().join("config");
        let template = root.path().join("template");
        std::fs::create_dir(&template).unwrap();
        let global = root.path().join("gitconfig");
        std::fs::write(&global, "").unwrap();
        let env = crate::testenv::EnvVarGuard::set(&[
            ("XDG_STATE_HOME", state.to_str().unwrap()),
            ("XDG_CONFIG_HOME", config_home.to_str().unwrap()),
            ("LOCALAPPDATA", state.to_str().unwrap()),
            ("THEGN_DIR", root.path().to_str().unwrap()),
            ("THEGN_PROFILE", ""),
            ("GIT_CONFIG_GLOBAL", global.to_str().unwrap()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_COUNT", "0"),
            ("GIT_CONFIG_PARAMETERS", ""),
            ("GIT_TEMPLATE_DIR", template.to_str().unwrap()),
        ]);
        let repo = root.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "Private Test"]);
        git(&repo, &["config", "user.email", "private@example.invalid"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        let hooks = root.path().join("hooks");
        std::fs::create_dir(&hooks).unwrap();
        git(
            &repo,
            &["config", "core.hooksPath", hooks.to_str().unwrap()],
        );
        std::fs::write(repo.join("tracked"), "base\n").unwrap();
        git(&repo, &["add", "tracked"]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        let queued = root.path().join("queued");
        let unqueued = root.path().join("unqueued");
        for (path, name) in [(&queued, "queued"), (&unqueued, "unqueued")] {
            git(
                &repo,
                &["worktree", "add", "-q", "-b", name, path.to_str().unwrap()],
            );
            std::fs::write(path.join("tracked"), format!("{name} staged\n")).unwrap();
            git(path, &["add", "tracked"]);
            std::fs::write(path.join("tracked"), format!("{name} unstaged\n")).unwrap();
            std::fs::write(path.join("untracked"), "private data\n").unwrap();
        }
        std::fs::create_dir_all(state.join("thegn")).unwrap();
        let db = Db::open_at(&state.join("thegn/thegn.db")).unwrap();
        let config = Config {
            merge_queue: MergeQueueConfig {
                target_branch: "main".into(),
                snapshot_dirty: true,
                gate_on: true,
                gate_command: match thegn_core::shellinv::flavor_of(&thegn_core::util::shell()) {
                    thegn_core::shellinv::ShellFlavor::Cmd => "exit /b 0".into(),
                    _ => "exit 0".into(),
                },
                gate_sandbox: thegn_core::config::GateSandbox::Off,
                require_enqueue: true,
                organize_folders: false,
                on_landed: OnLanded::Off,
                ..Default::default()
            },
            ..Default::default()
        };
        db.enqueue_merge(queued.to_str().unwrap(), "queued", "main")
            .unwrap();
        Self {
            _env: env,
            _root: root,
            repo,
            queued,
            unqueued,
            db,
            config,
        }
    }

    fn discovered(&self) -> Candidates {
        candidate_branches(&self.config.merge_queue, &self.repo, "main").unwrap()
    }

    fn selected(&self) -> Candidates {
        let mut found = self.discovered();
        hold_unenqueued(
            &mut found,
            &HashSet::from([self.queued.to_string_lossy().into_owned()]),
        );
        found
    }

    fn snapshot(path: &Path) -> (String, Vec<u8>, Vec<u8>, Vec<u8>) {
        let index = git_path(path, "--absolute-git-dir").unwrap().join("index");
        (
            git(path, &["rev-parse", "HEAD"]),
            std::fs::read(index).unwrap(),
            std::fs::read(path.join("tracked")).unwrap(),
            std::fs::read(path.join("untracked")).unwrap(),
        )
    }

    fn snapshot_selected(&self, candidates: &Candidates) -> Result<Vec<Branch>> {
        let observations = crate::integrate::persistence::observe_outcomes(&self.db, candidates)?;
        selected_snapshot_tips(
            &self.config.merge_queue,
            &self.repo,
            candidates,
            Some(&observations),
            true,
            &crate::canonical_history::CanonicalHistory::capture(&self.repo)?,
        )
    }
}

#[test]
fn discovery_never_snapshots_even_when_dirty_snapshots_are_enabled() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let queued = Fixture::snapshot(&f.queued);
    let unqueued = Fixture::snapshot(&f.unqueued);
    let rows = f.db.list_merge_queue().unwrap();
    let found = f.discovered();
    assert_eq!(found.pending_snapshots.len(), 2);
    assert_eq!(found.branches.len(), 2);
    assert_eq!(Fixture::snapshot(&f.queued), queued);
    assert_eq!(Fixture::snapshot(&f.unqueued), unqueued);
    assert_eq!(f.db.list_merge_queue().unwrap(), rows);
}

#[test]
fn ordered_into_target_resumes_after_an_already_folded_prefix() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    git(&f.repo, &["branch", "into"]);
    let mut config = f.config.merge_queue.clone();
    config.target_branch = "into".into();
    let mut candidates = candidate_branches(&config, &f.repo, "into").unwrap();
    let candidate_names: Vec<String> = candidates
        .branches
        .iter()
        .map(|branch| branch.name.clone())
        .collect();
    let order = vec!["queued".into(), "unqueued".into()];
    let queued_tip = candidates
        .branches
        .iter()
        .find(|branch| branch.name == "queued")
        .unwrap()
        .tip
        .clone();
    let from = crate::cmd::integrate_order::from_index(&order, "unqueued").unwrap();
    let indexes =
        crate::cmd::integrate_order::ordered_indices(&candidate_names, &order[from..]).unwrap();
    candidates.branches = indexes
        .into_iter()
        .map(|index| candidates.branches[index].clone())
        .collect();

    git(&f.repo, &["update-ref", "refs/heads/into", &queued_tip]);
    let local_into = thegn_core::worktree::branch_exists_checked(&f.repo, "into").unwrap();
    assert!(crate::cmd::integrate_order::validate_into("into", local_into, false).is_ok());
    assert_eq!(crate::integrate::resolve_target(&config, &f.repo), "into");

    let target_tip = git(&f.repo, &["rev-parse", "refs/heads/into"]);
    assert!(crate::integrate::candidate_is_ancestor(
        &f.repo,
        &queued_tip,
        &target_tip
    ));
    assert_eq!(
        candidates
            .branches
            .iter()
            .map(|branch| branch.name.as_str())
            .collect::<Vec<_>>(),
        ["unqueued"]
    );
}

#[test]
fn ordered_from_allows_a_gone_folded_prefix() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    git(&f.repo, &["branch", "gone"]);
    let target_tip = git(&f.repo, &["rev-parse", "refs/heads/main"]);
    git(&f.repo, &["branch", "-D", "gone"]);
    let order = vec!["gone".into(), "unqueued".into()];
    let from = crate::cmd::integrate_order::from_index(&order, "unqueued").unwrap();
    assert!(
        thegn_core::util::git_out(
            &f.repo,
            &["rev-parse", "--verify", "--quiet", "refs/heads/gone"]
        )
        .is_none()
    );
    assert_eq!(target_tip, git(&f.repo, &["rev-parse", "refs/heads/main"]));
    let candidates = f.discovered();
    let candidate_names = candidates
        .branches
        .iter()
        .map(|branch| branch.name.clone())
        .collect::<Vec<_>>();
    let indexes =
        crate::cmd::integrate_order::ordered_indices(&candidate_names, &order[from..]).unwrap();
    assert_eq!(
        indexes
            .into_iter()
            .map(|index| candidates.branches[index].name.as_str())
            .collect::<Vec<_>>(),
        ["unqueued"]
    );
}

#[test]
fn ui_fold_snapshots_only_the_selected_queued_worktree() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let unqueued = Fixture::snapshot(&f.unqueued);
    let queued_head = git(&f.queued, &["rev-parse", "HEAD"]);
    let report = fold_active_repo(&f.config, &f.repo).unwrap();
    assert!(report.advanced);
    assert!(report.request_result().is_ok());
    assert_ne!(git(&f.queued, &["rev-parse", "HEAD"]), queued_head);
    assert_eq!(Fixture::snapshot(&f.unqueued), unqueued);
    assert_eq!(
        std::fs::read(f.repo.join("tracked")).unwrap(),
        b"queued unstaged\n"
    );
    assert_eq!(f.db.list_merge_queue().unwrap()[0].status, "landed");
}

#[test]
fn dirty_lookup_failure_is_not_clean_or_snapshot_permission() {
    let f = Fixture::new();
    let index = git_path(&f.queued, "--absolute-git-dir")
        .unwrap()
        .join("index");
    std::fs::write(&index, "invalid private index").unwrap();
    let before = Fixture::snapshot(&f.queued);
    assert!(candidate_branches(&f.config.merge_queue, &f.repo, "main").is_err());
    assert_eq!(Fixture::snapshot(&f.queued), before);
}

#[test]
fn changed_head_or_branch_refuses_before_any_selected_snapshot() {
    for rename in [false, true] {
        let f = Fixture::new();
        if !f.supported_or_refused() {
            return;
        }
        let selected = f.selected();
        if rename {
            git(&f.queued, &["branch", "-m", "renamed"]);
        } else {
            git(&f.queued, &["commit", "-q", "-m", "external staged commit"]);
        }
        let before = Fixture::snapshot(&f.queued);
        assert!(f.snapshot_selected(&selected).is_err());
        assert_eq!(Fixture::snapshot(&f.queued), before);
    }
}

#[test]
fn remote_or_reassigned_registry_never_retargets_snapshot() {
    for remote in [false, true] {
        let f = Fixture::new();
        if !f.supported_or_refused() {
            return;
        }
        let selected = f.selected();
        f.db.put_worktree(
            "repo/queued",
            f.repo.to_str().unwrap(),
            f.queued.to_str().unwrap(),
            if remote { "queued" } else { "different-branch" },
            None,
            None,
        )
        .unwrap();
        if remote {
            f.db.set_worktree_location(
                f.queued.to_str().unwrap(),
                r#"{"host":"invalid.example","port":22,"path":"/private"}"#,
            )
            .unwrap();
        }
        let before = Fixture::snapshot(&f.queued);
        assert!(f.snapshot_selected(&selected).is_err());
        assert_eq!(Fixture::snapshot(&f.queued), before);
    }
}

#[test]
fn missing_observation_prevents_snapshots() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let before = Fixture::snapshot(&f.queued);
    assert!(
        selected_snapshot_tips(
            &f.config.merge_queue,
            &f.repo,
            &f.selected(),
            None,
            true,
            &crate::canonical_history::CanonicalHistory::capture(&f.repo).unwrap()
        )
        .is_err()
    );
    assert_eq!(Fixture::snapshot(&f.queued), before);
}

#[test]
fn snapshot_disabled_keeps_pinned_tips_without_mutating_dirty_work() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let selected = Candidates {
        branches: vec![Branch {
            name: "queued".into(),
            tip: git(&f.queued, &["rev-parse", "HEAD"]),
        }],
        worktrees: std::collections::HashMap::from([(
            "queued".into(),
            f.queued.to_string_lossy().into_owned(),
        )]),
        identities: std::collections::HashMap::new(),
        pending_snapshots: HashSet::new(),
        skipped_dirty: Vec::new(),
    };
    let before = Fixture::snapshot(&f.queued);
    let mut config = f.config.merge_queue.clone();
    config.snapshot_dirty = false;
    let tips = selected_snapshot_tips(
        &config,
        &f.repo,
        &selected,
        None,
        true,
        &crate::canonical_history::CanonicalHistory::capture(&f.repo).unwrap(),
    )
    .unwrap();
    assert_eq!(tips[0].tip, selected.branches[0].tip);
    assert_eq!(Fixture::snapshot(&f.queued), before);
    let found = candidate_branches(&config, &f.repo, "main").unwrap();
    assert!(found.identities.is_empty());
    assert!(found.branches.is_empty());
    assert_eq!(found.skipped_dirty.len(), 2);
}

#[test]
fn noncanonical_candidate_paths_are_refused_before_mutation() {
    let f = Fixture::new();
    let alias = f.queued.join("..").join("queued");
    let before = Fixture::snapshot(&f.queued);
    assert!(LocalIdentity::read(&f.repo, &alias, "queued").is_err());
    assert_eq!(Fixture::snapshot(&f.queued), before);
}

#[test]
fn relative_worktree_backlink_resolves_against_its_admin_directory() {
    // `worktree.useRelativePaths` (Git 2.48+) writes the admin `gitdir` file
    // relative to the admin directory, never to thegn's working directory.
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let admin = git_path(&f.queued, "--absolute-git-dir").unwrap();
    let mut relative = PathBuf::new();
    for _ in admin
        .strip_prefix(f.queued.parent().unwrap())
        .unwrap()
        .components()
    {
        relative.push("..");
    }
    relative.push(f.queued.file_name().unwrap());
    relative.push(".git");
    std::fs::write(admin.join("gitdir"), format!("{}\n", relative.display())).unwrap();
    let identity = LocalIdentity::read(&f.repo, &f.queued, "queued").unwrap();
    assert_eq!(identity.worktree, f.queued);
    // A relative registration that names another checkout is still refused.
    std::fs::write(admin.join("gitdir"), "../../../../unqueued/.git\n").unwrap();
    assert!(LocalIdentity::read(&f.repo, &f.queued, "queued").is_err());
}

#[test]
fn backlink_reader_requires_bounded_regular_registration() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("gitdir");
    std::fs::write(&file, vec![b'a'; 64 * 1024 + 1]).unwrap();
    assert!(read_backlink(&file).is_err());
    assert!(read_backlink(root.path()).is_err());
    std::fs::write(&file, b"/private/worktree/.git\n").unwrap();
    assert_eq!(read_backlink(&file).unwrap(), "/private/worktree/.git\n");
}

#[test]
fn all_selected_candidates_are_preflighted_before_the_first_snapshot() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let selected = f.discovered();
    git(&f.unqueued, &["branch", "-m", "changed"]);
    let queued = Fixture::snapshot(&f.queued);
    assert!(f.snapshot_selected(&selected).is_err());
    assert_eq!(Fixture::snapshot(&f.queued), queued);
}

#[test]
fn changed_common_directory_never_snapshots_the_replacement_repository() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let selected = f.selected();
    let foreign = f._root.path().join("foreign");
    std::fs::create_dir(&foreign).unwrap();
    git(&foreign, &["init", "-q", "-b", "main"]);
    git(&foreign, &["config", "user.name", "private"]);
    git(
        &foreign,
        &["config", "user.email", "private@example.invalid"],
    );
    git(
        &foreign,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "base",
        ],
    );
    let replacement = f._root.path().join("replacement");
    git(
        &foreign,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "queued",
            replacement.to_str().unwrap(),
        ],
    );
    std::fs::write(
        f.queued.join(".git"),
        std::fs::read(replacement.join(".git")).unwrap(),
    )
    .unwrap();
    let foreign_head = git(&replacement, &["rev-parse", "HEAD"]);
    assert!(f.snapshot_selected(&selected).is_err());
    assert_eq!(git(&replacement, &["rev-parse", "HEAD"]), foreign_head);
    assert!(!replacement.join("tracked").exists());
}

#[test]
fn later_snapshot_failure_reports_partial_authorized_snapshots_without_rollback() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let mut selected = f.discovered();
    selected.branches.sort_by(|a, b| a.name.cmp(&b.name));
    let queued_head = git(&f.queued, &["rev-parse", "HEAD"]);
    let unqueued_head = git(&f.unqueued, &["rev-parse", "HEAD"]);
    // An owned lock in the second selected worktree permits read-only status
    // (GIT_OPTIONAL_LOCKS=0), but rejects its required index write. No hook runs.
    let lock = git_path(&f.unqueued, "--absolute-git-dir")
        .unwrap()
        .join("index.lock");
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)
        .unwrap();
    let error = f.snapshot_selected(&selected).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("1 earlier authorized snapshots may remain")
    );
    assert!(error.to_string().contains("no rollback was attempted"));
    assert_ne!(git(&f.queued, &["rev-parse", "HEAD"]), queued_head);
    assert_eq!(git(&f.unqueued, &["rev-parse", "HEAD"]), unqueued_head);
    assert!(lock.exists());
}

#[test]
fn first_snapshot_hook_is_fenced_and_cannot_replace_later_git_identity() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let mut selected = f.discovered();
    selected.branches.sort_by(|a, b| a.name.cmp(&b.name));
    assert_eq!(
        selected
            .branches
            .iter()
            .map(|branch| branch.name.as_str())
            .collect::<Vec<_>>(),
        ["queued", "unqueued"]
    );
    let first_before = git(&f.queued, &["rev-parse", "HEAD"]);
    let later_before = Fixture::snapshot(&f.unqueued);
    let gitfile_before = std::fs::read(f.unqueued.join(".git")).unwrap();
    let hooks = f._root.path().join("private-hooks");
    std::fs::create_dir(&hooks).unwrap();
    let marker = f._root.path().join("hook-ran");
    let original = f.unqueued.join(".git");
    let replacement = f.unqueued.join(".git.the606-replacement");
    let script = format!(
        "#!/bin/sh\nset -eu\ntest \"$PWD\" = {} || exit 0\ncp {} {}\nmv {} {}\nprintf ran > {}\n",
        util::sh_quote(f.queued.to_str().unwrap()),
        util::sh_quote(original.to_str().unwrap()),
        util::sh_quote(replacement.to_str().unwrap()),
        util::sh_quote(replacement.to_str().unwrap()),
        util::sh_quote(original.to_str().unwrap()),
        util::sh_quote(marker.to_str().unwrap())
    );
    crate::platform::publish_private_executable(
        &hooks.join("post-commit.new"),
        &hooks.join("post-commit"),
        script.as_bytes(),
    )
    .unwrap();
    git(
        &f.repo,
        &["config", "core.hooksPath", hooks.to_str().unwrap()],
    );
    // THE-225: automatic snapshot commits run with hooks disabled, so the
    // planted post-commit hook never runs and cannot swap the later worktree's
    // gitfile; both selected snapshots go through on their own identity.
    f.snapshot_selected(&selected).unwrap();
    assert!(
        !marker.exists(),
        "a repository hook ran during an automatic snapshot"
    );
    assert_ne!(git(&f.queued, &["rev-parse", "HEAD"]), first_before);
    assert_ne!(Fixture::snapshot(&f.unqueued), later_before);
    assert_eq!(std::fs::read(original).unwrap(), gitfile_before);
    assert!(!replacement.exists());
}

#[test]
fn ui_fold_refuses_an_ambiguous_trusted_overlay_without_landing() {
    // THE-515: the in-app Integrate action is armed on the GLOBAL flag and
    // this shared entry lands even with auto_land off, so the refusal must be
    // enforced here — not only in the CLI wrapper.
    let mut f = Fixture::new();
    f.config.workspace.insert(
        "repo".into(),
        thegn_core::config::WorkspaceConfig::default(),
    );
    f.config.workspace.insert(
        "Repo".into(),
        thegn_core::config::WorkspaceConfig::default(),
    );
    let queued_head = git(&f.queued, &["rev-parse", "HEAD"]);
    let main_before = git(&f.repo, &["rev-parse", "main"]);
    let rows = f.db.list_merge_queue().unwrap();
    let error = fold_active_repo(&f.config, &f.repo)
        .expect_err("an ambiguous trusted overlay must refuse the fold");
    assert!(format!("{error:#}").contains("refused"), "{error:#}");
    assert_eq!(git(&f.queued, &["rev-parse", "HEAD"]), queued_head);
    assert_eq!(git(&f.repo, &["rev-parse", "main"]), main_before);
    assert_eq!(f.db.list_merge_queue().unwrap(), rows);
}

#[test]
fn merge_queue_read_failure_is_reported_as_a_preparation_hold() {
    let f = Fixture::new();
    f.db.conn_for_test()
        .execute_batch("UPDATE merge_queue SET queued_at = 'not-an-integer'")
        .unwrap();

    let helper_error = crate::integrate::enqueued_worktrees(&f.db, "main")
        .expect_err("a malformed queued_at value must be a read error");
    assert!(format!("{helper_error:#}").contains("Invalid column type"));

    let target_before = git(&f.repo, &["rev-parse", "main"]);
    let queued_before = git(&f.queued, &["rev-parse", "HEAD"]);
    let unqueued_before = git(&f.unqueued, &["rev-parse", "HEAD"]);
    let fold_error = fold_active_repo(&f.config, &f.repo)
        .expect_err("the fold must be held when queue membership cannot be read");
    let message = format!("{fold_error:#}");
    assert!(
        message.contains("merge queue read failed during preparation"),
        "{message}"
    );
    assert!(message.contains("integration held"), "{message}");
    assert_eq!(git(&f.repo, &["rev-parse", "main"]), target_before);
    assert_eq!(git(&f.queued, &["rev-parse", "HEAD"]), queued_before);
    assert_eq!(git(&f.unqueued, &["rev-parse", "HEAD"]), unqueued_before);
}

#[test]
fn manual_land_refuses_an_ambiguous_trusted_overlay() {
    let mut f = Fixture::new();
    f.config.workspace.insert(
        "repo".into(),
        thegn_core::config::WorkspaceConfig::default(),
    );
    f.config.workspace.insert(
        "REPO".into(),
        thegn_core::config::WorkspaceConfig::default(),
    );
    let main_before = git(&f.repo, &["rev-parse", "main"]);
    let error = crate::cmd::land::land_branch(&f.config, &f.queued)
        .expect_err("an ambiguous trusted overlay must refuse the manual land");
    assert!(format!("{error:#}").contains("refused"), "{error:#}");
    assert_eq!(git(&f.repo, &["rev-parse", "main"]), main_before);
}

fn disable_repo_queue(f: &mut Fixture) {
    let mut ws = thegn_core::config::WorkspaceConfig {
        repo_path: Some(f.repo.to_string_lossy().into_owned()),
        ..Default::default()
    };
    ws.merge_queue.enabled = Some(false);
    f.config.workspace.insert("repo".into(), ws);
    assert!(!f.config.repo_merge_queue(&f.repo).enabled);
}

#[test]
fn fold_active_repo_refuses_a_repo_disabled_queue() {
    let mut f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    disable_repo_queue(&mut f);
    let target_before = git(&f.repo, &["rev-parse", "main"]);
    let error = fold_active_repo(&f.config, &f.repo)
        .expect_err("a repo-disabled queue must not fold through the shared entry");
    assert!(format!("{error:#}").contains("disabled"), "{error:#}");
    assert_eq!(git(&f.repo, &["rev-parse", "main"]), target_before);
}

#[test]
fn queue_aware_land_refuses_a_repo_disabled_queue_before_gating() {
    let mut f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    git(&f.queued, &["add", "-A"]);
    git(&f.queued, &["commit", "-q", "-m", "queued change"]);
    disable_repo_queue(&mut f);
    let target_before = git(&f.repo, &["rev-parse", "main"]);
    let error = match crate::cmd::land::land_branch_pinned_pulled(&f.config, &f.queued, None) {
        Ok(_) => panic!("a repo-disabled queue must refuse queue-aware land"),
        Err(error) => error,
    };
    assert!(format!("{error:#}").contains("disabled"), "{error:#}");
    assert_eq!(git(&f.repo, &["rev-parse", "main"]), target_before);
}

#[test]
fn manual_land_still_lands_when_the_repo_queue_is_disabled() {
    let mut f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    git(&f.queued, &["add", "-A"]);
    git(&f.queued, &["commit", "-q", "-m", "queued change"]);
    disable_repo_queue(&mut f);
    let target_before = git(&f.repo, &["rev-parse", "main"]);
    let (branch, _, outcome) = crate::cmd::land::land_branch(&f.config, &f.queued)
        .expect("manual land stays available with the queue disabled");
    assert_eq!(branch, "queued");
    assert!(matches!(
        outcome,
        crate::integrate::AttemptOutcome::Landed { .. }
    ));
    assert_ne!(git(&f.repo, &["rev-parse", "main"]), target_before);
}

#[test]
fn cli_land_lands_an_unregistered_linked_worktree_without_a_row() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    git(&f.unqueued, &["add", "-A"]);
    git(&f.unqueued, &["commit", "-q", "-m", "unregistered change"]);
    assert!(f.db.worktrees().unwrap().is_empty());
    let target_before = git(&f.repo, &["rev-parse", "main"]);
    crate::cmd::land::run(
        &f.config,
        Some(f.unqueued.to_string_lossy().into_owned()),
        false,
        false,
    )
    .expect("an unregistered linked worktree lands");
    assert_ne!(git(&f.repo, &["rev-parse", "main"]), target_before);
    let unregistered_head = git(&f.unqueued, &["rev-parse", "HEAD"]);
    assert!(
        git(
            &f.repo,
            &["merge-base", "--is-ancestor", &unregistered_head, "main"]
        )
        .is_empty(),
        "landed worktree HEAD must be an ancestor of main"
    );
    let unq = f.unqueued.to_string_lossy();
    assert!(
        f.db.list_merge_queue()
            .unwrap()
            .iter()
            .all(|row| row.worktree != unq),
        "no landed row is recorded for an unregistered worktree"
    );
    assert!(
        f.db.worktrees().unwrap().is_empty(),
        "land must not register the worktree"
    );
}
