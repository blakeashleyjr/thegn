#![cfg(unix)]

use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use tempfile::tempdir;
use thegn_cas::{CapturePolicy, CapturedRoot, Digest};

fn capture_worktree(root: &Path, policy: &CapturePolicy) -> anyhow::Result<CapturedRoot> {
    thegn_cas::capture_worktree(root, policy, &thegn_core::util::git_cmd)
}

fn git(root: &Path, args: &[&str]) {
    let output = thegn_core::util::git_cmd(root).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn captures_current_edits_deletions_modes_untracked_and_safe_symlinks() {
    let worktree = tempdir().unwrap();
    git(worktree.path(), &["init", "-q"]);
    git(
        worktree.path(),
        &["config", "user.email", "test@example.test"],
    );
    git(worktree.path(), &["config", "user.name", "Test"]);
    fs::create_dir_all(worktree.path().join("src")).unwrap();
    fs::write(worktree.path().join("src/tracked"), b"base").unwrap();
    fs::write(worktree.path().join("deleted"), b"remove").unwrap();
    fs::write(worktree.path().join(".env"), b"secret").unwrap();
    fs::write(worktree.path().join(".git-credentials"), b"token").unwrap();
    fs::create_dir_all(worktree.path().join(".cargo")).unwrap();
    fs::write(
        worktree.path().join(".cargo/credentials.toml"),
        b"cargo-token",
    )
    .unwrap();
    git(worktree.path(), &["add", "."]);
    git(worktree.path(), &["commit", "-qm", "fixture"]);

    fs::write(worktree.path().join("src/tracked"), b"edited").unwrap();
    fs::remove_file(worktree.path().join("deleted")).unwrap();
    fs::write(worktree.path().join("new.txt"), b"untracked").unwrap();
    fs::write(worktree.path().join(".env.local"), b"secret too").unwrap();
    fs::write(worktree.path().join("run"), b"#!/bin/sh\n").unwrap();
    git(worktree.path(), &["add", "run"]);
    let before_mode = capture_worktree(worktree.path(), &CapturePolicy::default()).unwrap();
    fs::set_permissions(
        worktree.path().join("run"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let without_link = capture_worktree(worktree.path(), &CapturePolicy::default()).unwrap();
    symlink("src/tracked", worktree.path().join("link")).unwrap();

    let captured = capture_worktree(worktree.path(), &CapturePolicy::default()).unwrap();
    assert_ne!(
        before_mode.root(),
        without_link.root(),
        "executable bit changes the root"
    );
    assert_ne!(
        without_link.root(),
        captured.root(),
        "symlink changes the root"
    );
    captured.verify().unwrap();
    assert!(
        captured
            .objects()
            .contains_key(Digest::of(b"edited").hash())
    );
    assert!(
        !captured
            .objects()
            .contains_key(Digest::of(b"remove").hash())
    );
    assert!(
        captured
            .objects()
            .contains_key(Digest::of(b"untracked").hash())
    );
    assert!(
        captured
            .objects()
            .contains_key(Digest::of(b"#!/bin/sh\n").hash())
    );
    assert!(
        !captured
            .objects()
            .contains_key(Digest::of(b"secret").hash())
    );
    assert!(
        !captured
            .objects()
            .contains_key(Digest::of(b"secret too").hash())
    );
    assert!(!captured.objects().contains_key(Digest::of(b"token").hash()));
    assert!(
        !captured
            .objects()
            .contains_key(Digest::of(b"cargo-token").hash())
    );

    let changed = capture_worktree(
        worktree.path(),
        &CapturePolicy {
            excluded: vec!["new.txt".into()],
        },
    )
    .unwrap();
    assert!(
        !changed
            .objects()
            .contains_key(Digest::of(b"untracked").hash())
    );
    assert_ne!(captured.root(), changed.root());

    for invalid in ["../outside", "/absolute/path"] {
        let policy = CapturePolicy {
            excluded: vec![invalid.into()],
        };
        assert!(capture_worktree(worktree.path(), &policy).is_err());
    }
}

#[test]
fn captures_file_replacing_tracked_directory_as_a_deletion_and_addition() {
    let worktree = tempdir().unwrap();
    git(worktree.path(), &["init", "-q"]);
    fs::create_dir_all(worktree.path().join("tracked/child")).unwrap();
    fs::write(
        worktree.path().join("tracked/child/input"),
        b"old descendant",
    )
    .unwrap();
    git(worktree.path(), &["add", "."]);
    git(
        worktree.path(),
        &[
            "-c",
            "user.email=test@example.test",
            "-c",
            "user.name=Test",
            "commit",
            "-qm",
            "fixture",
        ],
    );

    fs::remove_dir_all(worktree.path().join("tracked")).unwrap();
    fs::write(worktree.path().join("tracked"), b"replacement file").unwrap();

    let captured = capture_worktree(worktree.path(), &CapturePolicy::default()).unwrap();
    assert!(
        captured
            .objects()
            .contains_key(Digest::of(b"replacement file").hash())
    );
    assert!(
        !captured
            .objects()
            .contains_key(Digest::of(b"old descendant").hash())
    );
}

#[test]
fn captures_directory_replacing_a_tracked_file_as_a_deletion() {
    let worktree = tempdir().unwrap();
    git(worktree.path(), &["init", "-q"]);
    fs::write(worktree.path().join("node"), b"old file").unwrap();
    git(worktree.path(), &["add", "node"]);

    fs::remove_file(worktree.path().join("node")).unwrap();
    fs::create_dir(worktree.path().join("node")).unwrap();
    fs::write(worktree.path().join("node/child"), b"new descendant").unwrap();

    let captured = capture_worktree(worktree.path(), &CapturePolicy::default()).unwrap();
    assert!(
        captured
            .objects()
            .contains_key(Digest::of(b"new descendant").hash())
    );
    assert!(
        !captured
            .objects()
            .contains_key(Digest::of(b"old file").hash())
    );
}

#[test]
fn rejects_a_checked_out_gitlink_instead_of_classifying_it_as_a_deletion() {
    let worktree = tempdir().unwrap();
    git(worktree.path(), &["init", "-q"]);
    fs::create_dir(worktree.path().join("module")).unwrap();
    fs::write(
        worktree.path().join("module/placeholder"),
        b"submodule checkout",
    )
    .unwrap();
    git(
        worktree.path(),
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "160000",
            // Git refuses a null gitlink OID; the commit need not exist.
            "1111111111111111111111111111111111111111",
            "module",
        ],
    );

    assert!(
        capture_worktree(worktree.path(), &CapturePolicy::default()).is_err(),
        "gitlinks remain unsupported inputs even when checked out as directories"
    );
}

#[cfg(unix)]
#[test]
fn link_target_trailing_separator_requires_a_directory() {
    let worktree = tempdir().unwrap();
    git(worktree.path(), &["init", "-q"]);
    fs::create_dir(worktree.path().join("directory")).unwrap();
    fs::write(worktree.path().join("directory/input"), b"inside directory").unwrap();
    fs::write(worktree.path().join("plain-file"), b"not a directory").unwrap();
    symlink(
        "directory/",
        worktree.path().join("directory-trailing-slash"),
    )
    .unwrap();
    symlink("directory/.", worktree.path().join("directory-dot")).unwrap();
    symlink(
        "directory-trailing-slash/.",
        worktree.path().join("directory-chain-dot"),
    )
    .unwrap();
    symlink(
        "directory-trailing-slash/",
        worktree.path().join("directory-chain-slash"),
    )
    .unwrap();
    assert!(fs::metadata(worktree.path().join("directory-trailing-slash")).is_ok());
    assert!(fs::metadata(worktree.path().join("directory-dot")).is_ok());

    symlink("plain-file/", worktree.path().join("file-trailing-slash")).unwrap();
    assert!(fs::metadata(worktree.path().join("file-trailing-slash")).is_err());
    assert!(capture_worktree(worktree.path(), &CapturePolicy::default()).is_err());
    fs::remove_file(worktree.path().join("file-trailing-slash")).unwrap();

    symlink("plain-file/.", worktree.path().join("file-dot")).unwrap();
    assert!(fs::metadata(worktree.path().join("file-dot")).is_err());
    assert!(capture_worktree(worktree.path(), &CapturePolicy::default()).is_err());
    fs::remove_file(worktree.path().join("file-dot")).unwrap();

    assert!(capture_worktree(worktree.path(), &CapturePolicy::default()).is_ok());
}

#[test]
fn refuses_symlinks_that_escape_or_target_protected_inputs() {
    let worktree = tempdir().unwrap();
    git(worktree.path(), &["init", "-q"]);
    symlink("../outside", worktree.path().join("escape")).unwrap();
    assert!(capture_worktree(worktree.path(), &CapturePolicy::default()).is_err());
    fs::remove_file(worktree.path().join("escape")).unwrap();
    fs::write(worktree.path().join(".env"), b"secret").unwrap();
    symlink(".env", worktree.path().join("secret-link")).unwrap();
    assert!(capture_worktree(worktree.path(), &CapturePolicy::default()).is_err());
}

#[test]
fn refuses_replaced_ancestor_symlink_before_reading_tracked_payload() {
    let worktree = tempdir().unwrap();
    let outside = tempdir().unwrap();
    git(worktree.path(), &["init", "-q"]);
    fs::create_dir(worktree.path().join("inputs")).unwrap();
    fs::write(worktree.path().join("inputs/payload"), b"workspace input").unwrap();
    fs::write(outside.path().join("payload"), b"outside secret").unwrap();
    git(worktree.path(), &["add", "inputs/payload"]);

    fs::remove_file(worktree.path().join("inputs/payload")).unwrap();
    fs::remove_dir(worktree.path().join("inputs")).unwrap();
    symlink(outside.path(), worktree.path().join("inputs")).unwrap();

    let result = capture_worktree(worktree.path(), &CapturePolicy::default());
    assert!(result.is_err(), "capture must reject unknown path ancestry");
}

#[test]
fn refuses_dangling_links_and_file_components_but_keeps_directory_chains() {
    let worktree = tempdir().unwrap();
    git(worktree.path(), &["init", "-q"]);
    fs::create_dir(worktree.path().join("dir")).unwrap();
    fs::write(worktree.path().join("dir/file"), b"input").unwrap();
    fs::write(worktree.path().join("plain-file"), b"not a directory").unwrap();
    symlink("dir", worktree.path().join("directory-link")).unwrap();
    symlink("directory-link/file", worktree.path().join("valid-chain")).unwrap();

    assert!(capture_worktree(worktree.path(), &CapturePolicy::default()).is_ok());

    symlink(
        "plain-file/child",
        worktree.path().join("file-as-directory"),
    )
    .unwrap();
    assert!(capture_worktree(worktree.path(), &CapturePolicy::default()).is_err());
    fs::remove_file(worktree.path().join("file-as-directory")).unwrap();

    symlink("missing-target", worktree.path().join("dangling")).unwrap();
    assert!(capture_worktree(worktree.path(), &CapturePolicy::default()).is_err());
    fs::remove_file(worktree.path().join("dangling")).unwrap();

    fs::write(worktree.path().join(".gitignore"), "ignored-target\n").unwrap();
    fs::write(worktree.path().join("ignored-target"), b"outside capture").unwrap();
    symlink("ignored-target", worktree.path().join("ignored-link")).unwrap();
    assert!(capture_worktree(worktree.path(), &CapturePolicy::default()).is_err());
}

#[test]
fn refuses_symlinks_that_resolve_through_an_in_tree_link_into_excluded_paths() {
    let worktree = tempdir().unwrap();
    git(worktree.path(), &["init", "-q"]);
    fs::create_dir(worktree.path().join("nested")).unwrap();
    fs::write(worktree.path().join("nested/.env"), b"secret").unwrap();
    symlink("nested", worktree.path().join("portal")).unwrap();
    symlink("portal/.env", worktree.path().join("indirect-secret-link")).unwrap();

    assert!(capture_worktree(worktree.path(), &CapturePolicy::default()).is_err());
}

#[cfg(unix)]
#[test]
fn refuses_link_targets_through_uncaptured_directories() {
    let worktree = tempdir().unwrap();
    git(worktree.path(), &["init", "-q"]);
    fs::create_dir(worktree.path().join("omitted")).unwrap();
    fs::write(worktree.path().join("captured-file"), b"captured").unwrap();
    symlink(
        "omitted/../captured-file",
        worktree.path().join("through-omitted"),
    )
    .unwrap();

    assert!(capture_worktree(worktree.path(), &CapturePolicy::default()).is_err());

    fs::write(worktree.path().join("omitted/descendant"), b"captured").unwrap();
    assert!(capture_worktree(worktree.path(), &CapturePolicy::default()).is_ok());
}

#[test]
fn refuses_symlinked_ancestor_before_reading_tracked_payload() {
    let worktree = tempdir().unwrap();
    let outside = tempdir().unwrap();
    git(worktree.path(), &["init", "-q"]);
    fs::create_dir(worktree.path().join("inputs")).unwrap();
    fs::write(worktree.path().join("inputs/payload"), b"workspace input").unwrap();
    fs::write(outside.path().join("payload"), b"outside secret").unwrap();
    git(worktree.path(), &["add", "inputs/payload"]);
    fs::write(worktree.path().join(".gitignore"), b"inputs\n").unwrap();

    fs::remove_file(worktree.path().join("inputs/payload")).unwrap();
    fs::remove_dir(worktree.path().join("inputs")).unwrap();
    symlink(outside.path(), worktree.path().join("inputs")).unwrap();

    assert!(capture_worktree(worktree.path(), &CapturePolicy::default()).is_err());
}

#[test]
fn racing_atomic_editor_replacements_yield_a_complete_version_or_retry() {
    let worktree = tempdir().unwrap();
    git(worktree.path(), &["init", "-q"]);
    let input = worktree.path().join("editor-buffer");
    let scratch = tempdir().unwrap();
    let replacement = scratch.path().join("replacement");
    let companion = worktree.path().join("companion-input");
    const SIZE: usize = 256 * 1024;
    let old = vec![b'a'; SIZE];
    let new = vec![b'b'; SIZE];
    fs::write(&input, &old).unwrap();
    fs::write(&companion, b"stable companion").unwrap();

    let running = Arc::new(AtomicBool::new(true));
    let writes = Arc::new(AtomicUsize::new(0));
    // The editor replaces rapidly for 100 writes, then keeps replacing with
    // gaps wide enough for a whole capture (Git spawn included) until one
    // capture has succeeded during its run (bounded), so overlap does not
    // depend on scheduler timing.
    let captured = Arc::new(AtomicBool::new(false));
    let editor_running = Arc::clone(&running);
    let editor_writes = Arc::clone(&writes);
    let editor_captured = Arc::clone(&captured);
    let editor_old = old.clone();
    let editor_new = new.clone();
    let editor = thread::spawn(move || {
        for index in 0..1_000 {
            if index >= 100 && editor_captured.load(Ordering::Acquire) {
                break;
            }
            let bytes = if index % 2 == 0 {
                &editor_new
            } else {
                &editor_old
            };
            fs::write(&replacement, bytes).unwrap();
            fs::rename(&replacement, &input).unwrap();
            editor_writes.fetch_add(1, Ordering::Relaxed);
            thread::sleep(Duration::from_millis(if index < 100 { 1 } else { 50 }));
        }
        editor_running.store(false, Ordering::Release);
    });

    let mut successful_captures = 0;
    while running.load(Ordering::Acquire) {
        if let Ok(root) = capture_worktree(worktree.path(), &CapturePolicy::default()) {
            successful_captures += 1;
            captured.store(true, Ordering::Release);
            assert!(
                root.objects()
                    .values()
                    .any(|bytes| bytes.as_slice() == old.as_slice()
                        || bytes.as_slice() == new.as_slice()),
                "successful capture contains a partial editor write"
            );
            assert!(
                root.objects()
                    .contains_key(Digest::of(b"stable companion").hash())
            );
        }
    }
    editor.join().unwrap();
    assert!(writes.load(Ordering::Relaxed) >= 100);
    assert!(successful_captures > 0, "capture and writer must overlap");
    let settled = capture_worktree(worktree.path(), &CapturePolicy::default()).unwrap();
    assert!(
        settled
            .objects()
            .contains_key(Digest::of(b"stable companion").hash())
    );
    assert!(
        settled.objects().contains_key(Digest::of(&old).hash())
            || settled.objects().contains_key(Digest::of(&new).hash())
    );
}

#[test]
fn tracked_path_under_directory_replaced_by_file_is_a_deletion() {
    let worktree = tempdir().unwrap();
    git(worktree.path(), &["init", "-q"]);
    fs::create_dir(worktree.path().join("a")).unwrap();
    fs::write(worktree.path().join("a/b"), b"tracked").unwrap();
    git(worktree.path(), &["add", "a/b"]);
    fs::remove_dir_all(worktree.path().join("a")).unwrap();
    fs::write(worktree.path().join("a"), b"now a file").unwrap();

    // `a/b` stays in the index, so its stat fails with NotADirectory.
    let captured = capture_worktree(worktree.path(), &CapturePolicy::default()).unwrap();

    let expected = thegn_cas::encode_directory(vec![(
        "a".to_owned(),
        thegn_cas::Entry::File {
            digest: Digest::of(b"now a file"),
            executable: false,
        },
    )])
    .unwrap();
    assert_eq!(captured.root(), &Digest::of(&expected));
}
