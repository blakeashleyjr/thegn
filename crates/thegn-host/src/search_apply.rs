//! The single guarded write path for workspace search & replace (THE-5).
//!
//! Every replacement — from the overlay, the CLI, and the structural tier —
//! goes through [`apply`]. Per file it: rejects a path that would escape the
//! worktree root or touch `.git/`, re-reads the current bytes, runs the pure
//! drift-checked edit computation ([`apply_edits`] / [`apply_span_edits`], which
//! skip a match whose snapshot no longer holds), and — only if something
//! changed — writes atomically (temp-then-rename in the same directory,
//! permissions preserved). On Unix the read, temp create and rename all go
//! through one descriptor for the checked parent directory (`openat` /
//! `renameat`, no symlink followed), so a directory component swapped for a
//! symlink after the containment check cannot redirect the write. One file's
//! failure (read-only worktree, permission denied) is captured per-file; the
//! batch never aborts. The one exception is
//! a root that cannot be canonicalized: containment cannot be proven at all, so
//! the batch writes nothing and every file reports the error.
//!
//! Blocking by contract — callers run it off the event loop (the overlay via
//! `spawn_blocking`, the CLI directly).

use std::ffi::{OsStr, OsString};
use std::path::{Component, Path};

use crate::platform::open_beneath::open_dir_beneath;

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
        report.push(apply_one(root, &canon_root, &rel, edits, &mut || {}));
    }
    report
}

/// `before_write` runs after the containment check and edit computation and
/// immediately before the write; production passes a no-op, and tests use it to
/// stage a concurrent path swap inside the check-to-write window.
fn apply_one(
    root: &Path,
    canon_root: &Path,
    rel: &str,
    edits: FileEdits,
    before_write: &mut dyn FnMut(),
) -> FileApplyResult {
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

    // 2. Symlink-escape defense: the resolved real path must stay under root.
    //    Fail closed — a path we cannot resolve is a path we cannot vouch for.
    let canon = match abs.canonicalize() {
        Ok(canon) if canon.starts_with(canon_root) => canon,
        Ok(_) => {
            result.error = Some("path resolves outside the worktree root".to_string());
            return result;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            result.error = Some(format!("read failed: {e}"));
            return result;
        }
        Err(e) => {
            result.error = Some(format!("path could not be resolved: {e}"));
            return result;
        }
    };

    // 3. Pin the checked parent directory. The walk from the canonical root
    //    follows no symlink (the canonical path holds none), so a component
    //    swapped for a symlink after the check is refused here, and every read
    //    and write below is relative to this descriptor — a later swap cannot
    //    redirect it.
    let (parent_rel, name) = match canon
        .strip_prefix(canon_root)
        .ok()
        .and_then(|inner| Some((inner.parent()?, inner.file_name()?)))
    {
        Some(split) => split,
        None => {
            result.error = Some("path does not name a file under the worktree root".to_string());
            return result;
        }
    };
    let dir = match open_dir_beneath(canon_root, parent_rel) {
        Ok(dir) => dir,
        Err(e) => {
            result.error = Some(format!("path changed while being checked: {e}"));
            return result;
        }
    };

    // 4. Re-read the current bytes (drift is decided against these).
    let (content, perms) = match dir.read_regular(name).and_then(|(bytes, perms)| {
        String::from_utf8(bytes)
            .map(|text| (text, perms))
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }) {
        Ok(read) => read,
        Err(e) => {
            result.error = Some(format!("read failed: {e}"));
            return result;
        }
    };

    // 5. Pure, drift-checked edit computation.
    let out = match &edits {
        FileEdits::Line(es) => apply_edits(&content, es),
        FileEdits::Span(es) => apply_span_edits(&content, es),
    };
    result.applied = out.applied;
    result.skipped_drift = out.skipped_drift;

    // 6. Write atomically only if something actually changed: temp file and
    //    rename both inside the pinned directory, permissions preserved
    //    (best-effort, see `DirBeneath::replace_atomically`).
    before_write();
    if out.applied > 0
        && out.content != content
        && let Err(e) =
            dir.replace_atomically(name, &temp_name(name), out.content.as_bytes(), Some(&perms))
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

/// A temp-file name in the target's directory, unique per process and moment.
fn temp_name(target: &OsStr) -> OsString {
    let name = target.to_str().unwrap_or("file");
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    OsString::from(format!(
        ".{name}.thegn-sr.{}.{nanos}.tmp",
        std::process::id()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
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

    /// THE-3534: a directory component swapped for a symlink between the
    /// containment check and the write must not redirect the write outside
    /// the worktree. Unix only: other platforms keep the path-based write.
    #[cfg(unix)]
    #[test]
    fn symlink_swapped_in_after_check_cannot_redirect_write() {
        let base = tmpdir();
        let root = base.join("root");
        let outside = base.join("outside");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("sub/a.txt"), "foo\n").unwrap();
        std::fs::write(outside.join("a.txt"), "foo\n").unwrap();
        let canon_root = root.canonicalize().unwrap();
        let h = fnv1a_64(b"foo");
        let edits = FileEdits::Line(vec![Edit {
            line: 1,
            byte_start: 0,
            byte_end: 3,
            content_hash: h,
            replacement: "BAR".into(),
        }]);
        let mut swap = || {
            std::fs::rename(root.join("sub"), root.join("sub.orig")).unwrap();
            crate::platform::symlink_dir_for_test(&outside, &root.join("sub")).unwrap();
        };
        let result = apply_one(&root, &canon_root, "sub/a.txt", edits, &mut swap);
        assert_eq!(
            std::fs::read_to_string(outside.join("a.txt")).unwrap(),
            "foo\n",
            "write escaped the worktree through the swapped symlink: {result:?}"
        );
        // The write stays bound to the directory that passed the check.
        assert_eq!(result.error, None);
        assert_eq!(result.applied, 1);
        assert_eq!(
            std::fs::read_to_string(root.join("sub.orig/a.txt")).unwrap(),
            "BAR\n"
        );
        std::fs::remove_dir_all(&base).ok(); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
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
