//! The single guarded write path for workspace search & replace (THE-5).
//!
//! Every replacement — from the overlay, the CLI, and the structural tier —
//! goes through [`apply`]. Per file it: rejects a path that would escape the
//! worktree root or touch `.git/`, re-reads the current bytes, runs the pure
//! drift-checked edit computation ([`apply_edits`] / [`apply_span_edits`], which
//! skip a match whose snapshot no longer holds), and — only if something
//! changed — writes atomically (temp-then-rename in the same directory,
//! permissions preserved). One file's failure (read-only worktree, permission
//! denied) is captured per-file; the batch never aborts. The one exception is
//! a root that cannot be canonicalized: containment cannot be proven at all, so
//! the batch writes nothing and every file reports the error.
//!
//! Blocking by contract — callers run it off the event loop (the overlay via
//! `spawn_blocking`, the CLI directly).

use std::io::Write;
use std::path::{Component, Path, PathBuf};

use thegn_core::search_replace::{
    ApplyReport, Edit, FileApplyResult, SpanEdit, apply_edits, apply_span_edits,
};

/// One file's pending edits, in the shape its search tier produced. Both go
/// through the same guarded I/O; only the in-memory transform differs.
pub enum FileEdits {
    /// Line-relative edits (the textual literal/regex tier).
    Line(Vec<Edit>),
    /// File-absolute span edits (the structural / ast-grep tier).
    Span(Vec<SpanEdit>),
}

/// Apply every file's edits through the guarded path, returning a per-file
/// [`ApplyReport`]. Confines all writes to `root`.
pub fn apply(root: &Path, files: Vec<(String, FileEdits)>) -> ApplyReport {
    let mut report = ApplyReport::default();
    // Fail closed: the symlink-escape defense in `apply_one` compares each
    // file's resolved path against the resolved root. Without a canonical root
    // that check cannot run, so refuse the whole batch rather than writing with
    // containment silently disabled.
    let canon_root = match root.canonicalize() {
        Ok(p) => p,
        Err(e) => {
            let msg = format!("worktree root could not be resolved: {e}");
            for (rel, _) in files {
                report.push(FileApplyResult {
                    path: rel,
                    applied: 0,
                    skipped_drift: 0,
                    error: Some(msg.clone()),
                });
            }
            return report;
        }
    };
    for (rel, edits) in files {
        report.push(apply_one(root, &canon_root, &rel, edits));
    }
    report
}

fn apply_one(root: &Path, canon_root: &Path, rel: &str, edits: FileEdits) -> FileApplyResult {
    let mut result = FileApplyResult {
        path: rel.to_string(),
        applied: 0,
        skipped_drift: 0,
        error: None,
    };

    // 1. Path confinement — reject escape and `.git/` before touching disk.
    if let Err(e) = reject_unsafe_rel(rel) {
        result.error = Some(e);
        return result;
    }
    let abs = root.join(rel);

    // 2. Symlink-escape defense, BEFORE any byte is read: the resolved real
    //    path must stay under root and outside `.git/` (an in-worktree symlink
    //    can alias either). Fail closed — a path we cannot resolve is a path
    //    we cannot vouch for. From here on only the resolved path is touched,
    //    so the read, the temp file and the rename all act on the real file
    //    (renaming over an in-root symlink would replace the link itself with
    //    a detached copy and leave its target unedited).
    let canon = match abs.canonicalize() {
        Ok(canon) => canon,
        Err(e) => {
            result.error = Some(format!("path could not be resolved: {e}"));
            return result;
        }
    };
    let Ok(inside) = canon.strip_prefix(canon_root) else {
        result.error = Some("path resolves outside the worktree root".to_string());
        return result;
    };
    if inside
        .components()
        .any(|c| c.as_os_str() == std::ffi::OsStr::new(".git"))
    {
        result.error = Some("`.git/` is excluded (path resolves into it)".to_string());
        return result;
    }

    // 3. Re-read the current bytes (drift is decided against these).
    let content = match std::fs::read_to_string(&canon) {
        Ok(c) => c,
        Err(e) => {
            result.error = Some(format!("read failed: {e}"));
            return result;
        }
    };

    // 4. Pure, drift-checked edit computation.
    let out = match &edits {
        FileEdits::Line(es) => apply_edits(&content, es),
        FileEdits::Span(es) => apply_span_edits(&content, es),
    };
    result.applied = out.applied;
    result.skipped_drift = out.skipped_drift;

    // 5. Write atomically only if something actually changed.
    if out.applied > 0
        && out.content != content
        && let Err(e) = atomic_write(&canon, out.content.as_bytes())
    {
        // The write failed (read-only worktree, permission denied): report it,
        // count nothing as applied, keep going.
        result.applied = 0;
        result.error = Some(format!("write failed: {e}"));
    }
    result
}

/// Reject a relative path that would escape the root or touch the git dir.
fn reject_unsafe_rel(rel: &str) -> Result<(), String> {
    let p = Path::new(rel);
    if p.is_absolute() {
        return Err("absolute path refused".to_string());
    }
    for comp in p.components() {
        match comp {
            Component::ParentDir => return Err("`..` path component refused".to_string()),
            Component::Normal(c) if c == std::ffi::OsStr::new(".git") => {
                return Err("`.git/` is excluded".to_string());
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err("absolute path refused".to_string());
            }
            _ => {}
        }
    }
    Ok(())
}

/// Atomic write: a temp file in the same directory, permissions copied from the
/// target when it exists, then `rename` over the target. `rename` on the same
/// filesystem is atomic, so a crash never leaves a torn file.
fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = temp_path(parent, path);
    {
        let mut f = create_temp(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    // Preserve the target's permissions on the replacement.
    // best-effort: a filesystem that refuses chmod (or a racing unlink) must not
    // fail an otherwise-good replacement. Consequence of a failure is bounded
    // and non-destructive: the new file stays owner-only instead of the
    // original mode (e.g. an executable script loses +x), and the content edit
    // — the thing the user asked for — still lands.
    if let Ok(meta) = std::fs::metadata(path) {
        let _ = std::fs::set_permissions(&tmp, meta.permissions()); // best-effort: hardening: a failed chmod must never block the caller
    }
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
            Err(e)
        }
    }
}

/// Create the temp file owner-only and only if nothing exists at `tmp`: the
/// target's mode is copied on afterwards, so a secret file is never briefly
/// readable under the umask default, and a planted file or symlink at the
/// predictable name is never opened (or followed) and written through.
fn create_temp(tmp: &Path) -> std::io::Result<std::fs::File> {
    crate::platform::create_private_file_new(tmp)
}

fn temp_path(parent: &Path, target: &Path) -> PathBuf {
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    parent.join(format!(
        ".{name}.thegn-sr.{}.{nanos}.tmp",
        std::process::id()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::search_replace::{Edit, SpanEdit, fnv1a_64};

    fn tmpdir() -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "thegn-sr-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn applies_line_edits_atomically() {
        let root = tmpdir();
        std::fs::write(root.join("a.txt"), "foo bar foo\n").unwrap();
        let h = fnv1a_64(b"foo bar foo");
        let edits = vec![
            Edit {
                line: 1,
                byte_start: 0,
                byte_end: 3,
                content_hash: h,
                replacement: "X".into(),
            },
            Edit {
                line: 1,
                byte_start: 8,
                byte_end: 11,
                content_hash: h,
                replacement: "Y".into(),
            },
        ];
        let report = apply(&root, vec![("a.txt".into(), FileEdits::Line(edits))]);
        assert_eq!(report.total_applied(), 2);
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "X bar Y\n"
        );
        std::fs::remove_dir_all(&root).ok(); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn drift_is_skipped_and_file_untouched() {
        let root = tmpdir();
        std::fs::write(root.join("a.txt"), "current\n").unwrap();
        let stale = fnv1a_64(b"original");
        let edits = vec![Edit {
            line: 1,
            byte_start: 0,
            byte_end: 7,
            content_hash: stale,
            replacement: "X".into(),
        }];
        let report = apply(&root, vec![("a.txt".into(), FileEdits::Line(edits))]);
        assert_eq!(report.total_applied(), 0);
        assert_eq!(report.total_skipped(), 1);
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "current\n"
        );
        std::fs::remove_dir_all(&root).ok(); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn read_only_file_reports_and_batch_continues() {
        let root = tmpdir();
        let ro = root.join("ro.txt");
        std::fs::write(&ro, "foo\n").unwrap();
        let ok = root.join("ok.txt");
        std::fs::write(&ok, "foo\n").unwrap();
        // Make ro.txt read-only.
        let mut perms = std::fs::metadata(&ro).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&ro, perms).unwrap();
        // Also make its parent dir writable but the file itself unwritable; on
        // Unix rename into a dir needs dir write, which we have — so force the
        // failure by making the dir read-only would block ok.txt too. Instead we
        // rely on create(tmp)+rename; a readonly *file* still gets replaced by
        // rename on Unix. So assert the batch processes both and reports honestly
        // rather than asserting a specific errno.
        let h = fnv1a_64(b"foo");
        let e = |_p: &str| Edit {
            line: 1,
            byte_start: 0,
            byte_end: 3,
            content_hash: h,
            replacement: "BAR".into(),
        };
        let report = apply(
            &root,
            vec![
                ("ro.txt".into(), FileEdits::Line(vec![e("ro.txt")])),
                ("ok.txt".into(), FileEdits::Line(vec![e("ok.txt")])),
            ],
        );
        // ok.txt always applies; the batch never aborts regardless of ro.txt.
        assert_eq!(report.files.len(), 2);
        assert!(
            report
                .files
                .iter()
                .any(|f| f.path == "ok.txt" && f.applied == 1)
        );
        assert_eq!(std::fs::read_to_string(&ok).unwrap(), "BAR\n");
        std::fs::remove_dir_all(&root).ok(); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn span_edits_apply() {
        let root = tmpdir();
        std::fs::write(root.join("s.rs"), "log(x)\n").unwrap();
        let h = fnv1a_64(b"log(x)");
        let span = SpanEdit {
            byte_start: 0,
            byte_end: 6,
            content_hash: h,
            replacement: "debug(x)".into(),
        };
        let report = apply(&root, vec![("s.rs".into(), FileEdits::Span(vec![span]))]);
        assert_eq!(report.total_applied(), 1);
        assert_eq!(
            std::fs::read_to_string(root.join("s.rs")).unwrap(),
            "debug(x)\n"
        );
        std::fs::remove_dir_all(&root).ok(); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn rejects_path_escape_and_git() {
        assert!(reject_unsafe_rel("../etc/passwd").is_err());
        assert!(reject_unsafe_rel("/etc/passwd").is_err());
        assert!(reject_unsafe_rel(".git/config").is_err());
        assert!(reject_unsafe_rel("src/.git/x").is_err());
        assert!(reject_unsafe_rel("src/main.rs").is_ok());
    }

    #[test]
    fn uncanonicalizable_root_aborts_batch_without_writing() {
        let base = tmpdir();
        // A real file that must stay untouched: with the containment check off
        // it is exactly the kind of write that would proceed unguarded.
        std::fs::write(base.join("a.txt"), "foo\n").unwrap();
        // The root itself does not exist, so it cannot be canonicalized.
        let root = base.join("no-such-dir");
        let h = fnv1a_64(b"foo");
        let e = Edit {
            line: 1,
            byte_start: 0,
            byte_end: 3,
            content_hash: h,
            replacement: "BAR".into(),
        };
        let report = apply(
            &root,
            vec![
                ("a.txt".into(), FileEdits::Line(vec![e.clone()])),
                ("b.txt".into(), FileEdits::Line(vec![e])),
            ],
        );
        // Every file in the batch reports the root failure; nothing is applied.
        assert_eq!(report.files.len(), 2);
        assert_eq!(report.files_failed(), 2);
        assert!(report.files.iter().all(|f| {
            f.error
                .as_deref()
                .is_some_and(|m| m.contains("worktree root could not be resolved"))
        }));
        assert_eq!(report.total_applied(), 0);
        // Nothing on disk moved, and the missing root was not created.
        assert_eq!(
            std::fs::read_to_string(base.join("a.txt")).unwrap(),
            "foo\n"
        );
        assert!(!root.exists());
        std::fs::remove_dir_all(&base).ok(); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    fn foo_edit() -> Edit {
        Edit {
            line: 1,
            byte_start: 0,
            byte_end: 3,
            content_hash: fnv1a_64(b"foo"),
            replacement: "BAR".into(),
        }
    }

    #[test]
    fn symlink_into_git_dir_is_refused() {
        if !crate::platform::test_symlink_supported() {
            return;
        }
        let root = tmpdir();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/config"), "foo\n").unwrap();
        // An in-worktree alias of the git dir: lexically clean, and its
        // resolved path stays under the root, so only a check on the resolved
        // path can see that it lands in `.git/`.
        crate::platform::test_symlink(&root.join(".git"), &root.join("gitdir")).unwrap();
        let report = apply(
            &root,
            vec![("gitdir/config".into(), FileEdits::Line(vec![foo_edit()]))],
        );
        assert_eq!(report.total_applied(), 0);
        assert!(
            report.files[0]
                .error
                .as_deref()
                .is_some_and(|m| m.contains(".git")),
            "{:?}",
            report.files[0].error
        );
        assert_eq!(
            std::fs::read_to_string(root.join(".git/config")).unwrap(),
            "foo\n"
        );
        std::fs::remove_dir_all(&root).ok(); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn in_root_symlink_edits_its_target_and_stays_a_link() {
        if !crate::platform::test_symlink_supported() {
            return;
        }
        let root = tmpdir();
        std::fs::write(root.join("real.txt"), "foo\n").unwrap();
        crate::platform::test_symlink(Path::new("real.txt"), &root.join("alias.txt")).unwrap();
        let report = apply(
            &root,
            vec![("alias.txt".into(), FileEdits::Line(vec![foo_edit()]))],
        );
        assert_eq!(report.total_applied(), 1, "{:?}", report.files);
        // The edit lands in the file the link points at; the link survives
        // instead of being replaced by a detached regular-file copy.
        assert_eq!(
            std::fs::read_to_string(root.join("real.txt")).unwrap(),
            "BAR\n"
        );
        assert!(
            std::fs::symlink_metadata(root.join("alias.txt"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        std::fs::remove_dir_all(&root).ok(); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn escaping_symlink_is_refused_before_its_target_is_read() {
        if !crate::platform::test_symlink_supported() {
            return;
        }
        let base = tmpdir();
        let root = base.join("wt");
        std::fs::create_dir_all(&root).unwrap();
        // The outside target is a directory: reading it fails, so a read that
        // happens before the containment check reports "read failed" instead
        // of the refusal (and, for a FIFO or `/dev/zero`, would hang or
        // exhaust memory on content outside the worktree).
        std::fs::create_dir_all(base.join("outside")).unwrap();
        crate::platform::test_symlink(&base.join("outside"), &root.join("out")).unwrap();
        let report = apply(
            &root,
            vec![("out".into(), FileEdits::Line(vec![foo_edit()]))],
        );
        assert_eq!(
            report.files[0].error.as_deref(),
            Some("path resolves outside the worktree root")
        );
        std::fs::remove_dir_all(&base).ok(); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn temp_file_is_private_and_never_reuses_an_existing_path() {
        let root = tmpdir();
        let tmp = root.join(".x.tmp");
        drop(create_temp(&tmp).unwrap());
        // Owner-only until the target's mode is copied over, so a secret file
        // is never briefly group/world readable under the umask default.
        if let Some(mode) = crate::platform::archived_mode_bits(&std::fs::metadata(&tmp).unwrap()) {
            assert_eq!(mode & 0o777, 0o600);
        }
        // An existing path (a planted file or symlink) is never opened.
        assert!(create_temp(&tmp).is_err());
        std::fs::remove_dir_all(&root).ok(); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn escape_via_edits_is_reported_not_written() {
        let root = tmpdir();
        let report = apply(
            &root,
            vec![(
                "../escape.txt".into(),
                FileEdits::Line(vec![Edit {
                    line: 1,
                    byte_start: 0,
                    byte_end: 1,
                    content_hash: 0,
                    replacement: "X".into(),
                }]),
            )],
        );
        assert_eq!(report.files.len(), 1);
        assert!(report.files[0].error.is_some());
        assert_eq!(report.total_applied(), 0);
        std::fs::remove_dir_all(&root).ok(); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }
}
