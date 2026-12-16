//! Worktree directories with a newline or trailing space in their name must
//! pair with their branch exactly through `git worktree list --porcelain -z`
//! (THE-376). Invalid-UTF-8 directory names are unsupported (needs THE-368).

use std::path::Path;

use thegn_core::config::Config;
use thegn_core::git_run::fenced_git_cmd;
use thegn_core::testenv::require_or_skip;
use thegn_core::util::git_cmd;
use thegn_core::util::worktree_branches;
use thegn_core::worktree::{self, BranchSet};
use thegn_core::wt_prune::{KeepReason, PruneDecision, PruneFacts};

fn git_available() -> bool {
    git_cmd(Path::new("."))
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

fn git(dir: &Path, args: &[&str]) {
    let out = fenced_git_cmd(dir)
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=tester",
            "-c",
            "user.email=tester@example.invalid",
            "-c",
            "core.quotepath=true",
        ])
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_repo(repo: &Path) {
    std::fs::create_dir_all(repo).expect("mkdir repo");
    git(repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("seed.txt"), "seed\n").expect("seed");
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "seed"]);
}

fn scratch_config(base: &Path) -> Config {
    Config {
        worktrees_dir: base.join("checkouts").to_string_lossy().into_owned(),
        ..Config::default()
    }
}

#[test]
fn wt_create_existing_branch() {
    if !require_or_skip("git on PATH", git_available()) {
        return;
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    git(&repo, &["branch", "already-here"]);
    let path = tmp.path().join("checkout with spaces/雪");

    let error = worktree::add_checked_with_state(
        &repo,
        "already-here",
        "main",
        &path,
        &scratch_config(tmp.path()),
    )
    .expect_err("an existing branch must not be reused");
    assert!(!error.branch_created);
    assert!(
        error.message.contains("already exists"),
        "{}",
        error.message
    );
    assert!(!error.lock_unavailable);
    assert!(!error.branch_probe_failed);
    assert!(!error.destination_preexisted);
    assert!(worktree::branch_exists(&repo, "already-here"));
    assert!(!path.exists());
}

#[test]
fn wt_rename_collision_errors() {
    if !require_or_skip("git on PATH", git_available()) {
        return;
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    let cfg = scratch_config(tmp.path());
    let old_path = worktree::allocate_worktree_path(&repo, "old", &cfg).expect("old path");
    worktree::add_checked(&repo, "old", "main", &old_path, &cfg).expect("create old worktree");
    let collision = worktree::allocate_worktree_path(&repo, "new", &cfg).expect("new path");
    std::fs::create_dir_all(&collision).expect("pre-create destination");

    let error = worktree::rename(&repo, &old_path, "old", "new", &cfg)
        .expect_err("rename must refuse an occupied destination");
    assert!(error.contains("destination"), "{error}");
    assert!(worktree::branch_exists(&repo, "old"));
    assert!(!worktree::branch_exists(&repo, "new"));
    assert!(old_path.is_dir());
    assert!(collision.is_dir());
}

#[test]
fn wt_remove_dirty_requires_force() {
    if !require_or_skip("git on PATH", git_available()) {
        return;
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    let cfg = scratch_config(tmp.path());
    let path = tmp.path().join("dirty checkout 雪");
    worktree::add_checked(&repo, "dirty", "main", &path, &cfg).expect("create worktree");
    std::fs::write(path.join("user-change.txt"), "keep unless forced\n").expect("dirty file");

    let plain_remove = fenced_git_cmd(&repo)
        .args(["worktree", "remove"])
        .arg(&path)
        .output()
        .expect("git remove");
    assert!(
        !plain_remove.status.success(),
        "Git must refuse dirty removal without force"
    );
    assert!(path.exists());
    worktree::remove_detailed(&repo, &path, "dirty", false, true)
        .expect("the lifecycle remover retries with --force");
    assert!(!path.exists());
}

#[test]
fn wt_prune_merged_only() {
    if !require_or_skip("git on PATH", git_available()) {
        return;
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    git(&repo, &["switch", "-q", "-c", "merged"]);
    std::fs::write(repo.join("merged.txt"), "merged\n").expect("merged file");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "merged change"]);
    git(&repo, &["switch", "-q", "main"]);
    git(&repo, &["merge", "-q", "--ff-only", "merged"]);
    std::fs::write(repo.join("main-advance.txt"), "advance main\n").expect("advance main");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "advance main"]);
    let merged_path = tmp.path().join("merged checkout");
    let merged_path_str = merged_path.to_string_lossy().into_owned();
    git(
        &repo,
        &["worktree", "add", "-q", merged_path_str.as_str(), "merged"],
    );
    git(&repo, &["switch", "-q", "-c", "unmerged"]);
    std::fs::write(repo.join("unmerged.txt"), "unmerged\n").expect("unmerged file");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "unmerged change"]);
    git(&repo, &["switch", "-q", "main"]);
    let unmerged_path = tmp.path().join("unmerged checkout");
    let unmerged_path_str = unmerged_path.to_string_lossy().into_owned();
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            unmerged_path_str.as_str(),
            "unmerged",
        ],
    );
    let detached_path = tmp.path().join("detached checkout");
    let detached_path_str = detached_path.to_string_lossy().into_owned();
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            detached_path_str.as_str(),
            "HEAD",
        ],
    );

    let merged_identity =
        worktree::inspect_registered(&repo, &merged_path).expect("inspect merged checkout");
    let merged_branch = merged_identity
        .branch()
        .map(|branch| String::from_utf8_lossy(branch.raw()).into_owned());
    assert_eq!(merged_branch.as_deref(), Some("merged"));
    let merged_head = git_cmd(&merged_path)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("read merged checkout head");
    let target_head = git_cmd(&repo)
        .args(["rev-parse", "main"])
        .output()
        .expect("read target head");
    let facts = PruneFacts {
        path: merged_path.to_string_lossy().into_owned(),
        branch: merged_branch.clone(),
        is_primary: false,
        is_target_branch: false,
        ancestor_of_target: git_cmd(&repo)
            .args([
                "merge-base",
                "--is-ancestor",
                merged_branch
                    .as_deref()
                    .expect("merged checkout is attached"),
                "main",
            ])
            .status()
            .expect("git merge-base")
            .success(),
        patch_equivalent: false,
        empty: false,
        cherry_enabled: false,
        tip_equals_target: merged_head.stdout == target_head.stdout,
        tree_clean: true,
        dirty_path: None,
        live_cwd_pids: vec![],
        held_by_session: false,
        provider_sandbox: false,
        locked: false,
        merged_into_any: false,
        only_thegn_dirty: false,
        queued_or_running_lane: false,
        merge_queue_row: false,
    };
    assert_eq!(
        thegn_core::wt_prune::decide(&facts),
        PruneDecision::Remove {
            delete_branch: false
        }
    );
    assert!(!facts.tip_equals_target);
    assert!(merged_path.is_dir());
    let unmerged_identity =
        worktree::inspect_registered(&repo, &unmerged_path).expect("inspect unmerged checkout");
    let unmerged_branch = unmerged_identity
        .branch()
        .map(|branch| String::from_utf8_lossy(branch.raw()).into_owned());
    assert_eq!(unmerged_branch.as_deref(), Some("unmerged"));
    let unmerged = PruneFacts {
        path: unmerged_path.to_string_lossy().into_owned(),
        branch: unmerged_branch,
        ancestor_of_target: false,
        ..facts.clone()
    };
    assert_eq!(
        thegn_core::wt_prune::decide(&unmerged),
        PruneDecision::Keep(KeepReason::NotMerged)
    );
    assert!(unmerged_path.is_dir());
    let detached = PruneFacts {
        path: detached_path.to_string_lossy().into_owned(),
        branch: None,
        ..facts
    };
    assert_eq!(
        thegn_core::wt_prune::decide(&detached),
        PruneDecision::Keep(KeepReason::DetachedHead)
    );
    assert!(detached_path.is_dir());
}

#[test]
fn worktree_lifecycle_accepts_a_submodule_repository() {
    if !require_or_skip("git on PATH", git_available()) {
        return;
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let source = tmp.path().join("source");
    init_repo(&source);
    let superproject = tmp.path().join("superproject");
    init_repo(&superproject);
    let source_str = source.to_string_lossy().into_owned();
    git(
        &superproject,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            source_str.as_str(),
            "module",
        ],
    );
    git(&superproject, &["add", "-A"]);
    git(&superproject, &["commit", "-q", "-m", "add submodule"]);
    let module = superproject.join("module");
    assert!(
        module.join(".git").is_file(),
        "submodule uses a gitdir file"
    );
    let module_common = thegn_core::util::git_common_dir(&module)
        .canonicalize()
        .expect("canonicalize submodule common directory");
    assert_eq!(
        module_common,
        superproject.join(".git/modules/module"),
        "submodule checkout resolves its own common Git directory"
    );
    let cfg = scratch_config(tmp.path());
    let path = tmp.path().join("module worktree 雪");

    worktree::add_checked(&module, "module-lane", "HEAD", &path, &cfg)
        .expect("create from submodule checkout");
    assert_eq!(
        thegn_core::util::git_common_dir(&path)
            .canonicalize()
            .expect("canonicalize linked worktree common directory"),
        module_common
    );
    assert!(module_common.join("thegn-git.lock").is_file());
    assert!(!superproject.join(".git/thegn-git.lock").exists());
    assert_eq!(
        worktree::inspect_registered(&module, &path)
            .expect("inspect submodule worktree")
            .branch()
            .expect("branch attached")
            .raw(),
        b"module-lane"
    );
    let renamed = worktree::rename(&module, &path, "module-lane", "module-renamed", &cfg)
        .expect("rename from submodule checkout");
    assert_eq!(
        thegn_core::util::git_common_dir(&renamed)
            .canonicalize()
            .expect("canonicalize renamed worktree common directory"),
        module_common
    );
    assert!(!module_common.join("thegn-rename-intent.json").exists());
    assert!(!superproject.join(".git/thegn-rename-intent.json").exists());
}

#[test]
fn worktree_paths_with_newline_and_trailing_space_pair_with_their_branch() {
    if !require_or_skip("git on PATH", git_available()) {
        return;
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let base = tmp.path().canonicalize().expect("canonicalize");
    let repo = base.join("repo");
    std::fs::create_dir(&repo).expect("mkdir repo");
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("seed.txt"), "seed\n").expect("seed");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "seed"]);

    let cases = [
        ("wt\nnewline", "feat-newline"),
        ("wt trailing ", "feat-trailing"),
    ];
    let mut expected: Vec<(String, Option<String>)> = vec![(
        repo.to_string_lossy().into_owned(),
        Some("main".to_string()),
    )];
    for (dir, branch) in cases {
        let path = base.join(dir);
        // Probe the filesystem first: a refused name skips instead of failing.
        let accepted = std::fs::create_dir(&path).is_ok();
        if !require_or_skip(&format!("filesystem accepts directory {dir:?}"), accepted) {
            continue;
        }
        std::fs::remove_dir(&path).expect("rmdir probe");
        let path_str = path.to_string_lossy().into_owned();
        git(&repo, &["worktree", "add", "-q", "-b", branch, &path_str]);
        expected.push((path_str, Some(branch.to_string())));
    }
    expected.sort();

    let mut listed = worktree_branches(&repo).expect("worktree listing parses");
    listed.sort();
    assert_eq!(
        listed, expected,
        "no split at the newline, no trimmed space"
    );

    let set = BranchSet::load_checked(&repo).expect("load_checked");
    for (_, branch) in &expected {
        let branch = branch.as_deref().expect("every worktree has a branch");
        assert!(set.taken(branch), "{branch} is taken");
    }
    assert!(!set.taken("unrelated"), "unrelated branch is free");
}

#[test]
fn load_checked_errs_outside_a_git_dir() {
    if !require_or_skip("git on PATH", git_available()) {
        return;
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    match BranchSet::load_checked(tmp.path()) {
        Ok(_) => panic!("load_checked must refuse outside a git dir"),
        Err(error) => assert!(error.contains("could not list branches"), "{error}"),
    }
}
