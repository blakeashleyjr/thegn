#![cfg(unix)]

use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::Command,
};

use tempfile::tempdir;
use thegn_cas::{CapturePolicy, Digest, capture_worktree};

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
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
    git(worktree.path(), &["add", "."]);
    git(worktree.path(), &["commit", "-qm", "fixture"]);

    fs::write(worktree.path().join("src/tracked"), b"edited").unwrap();
    fs::remove_file(worktree.path().join("deleted")).unwrap();
    fs::write(worktree.path().join("new.txt"), b"untracked").unwrap();
    fs::write(worktree.path().join(".env.local"), b"secret too").unwrap();
    fs::write(worktree.path().join("run"), b"#!/bin/sh\n").unwrap();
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
        without_link.root(),
        captured.root(),
        "symlink changes the root"
    );
    assert_ne!(
        before_mode.root(),
        captured.root(),
        "executable bit changes the root"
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
