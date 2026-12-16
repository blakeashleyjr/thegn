//! The single guarded write path for workspace search & replace (THE-5).
//!
//! Every replacement — from the overlay, the CLI, and the structural tier —
//! goes through `apply`. Per file it: rejects a path that would escape the
//! worktree root or touch `.git/`, re-reads the current bytes, runs the pure
//! drift-checked edit computation (`apply_edits` / `apply_span_edits`, which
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
use std::path::{Component, Path, PathBuf};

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
                    skipped_invalid: 0,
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
        skipped_invalid: 0,
        error: None,
    };

    // 1. Validate before touching bytes. Search scanners select regular files;
    //    refuse a symlink introduced after scanning rather than applying the
    //    selected edit to an unselected referent.
    let canon = match validate_target(canon_root, root, rel) {
        Ok(canon) => canon,
        Err(e) => {
            result.error = Some(e);
            return result;
        }
    };

    // 2. `validate_target` already confined the canonical path to the root.

    // 3. Pin the selected parent directory and keep the selected filename.
    //    The canonical path is only a containment check: using its parent or
    //    filename would follow a selected final symlink and could replace a
    //    different entry (including one under `.git`).
    let selected = Path::new(rel);
    let (parent_rel, name) = match selected.parent().zip(selected.file_name()) {
        Some(split) => split,
        None => {
            result.error = Some("path does not name a selected file".to_string());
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
    result.skipped_invalid = out.skipped_invalid;

    // 6. Write atomically only if something actually changed: temp file and
    //    rename both inside the pinned directory, permissions preserved
    //    (best-effort, see `DirBeneath::replace_atomically`).
    if out.applied > 0
        && out.content != content
        && let Err(e) =
            dir.replace_atomically(name, &temp_name(name), out.content.as_bytes(), Some(&perms))
    {
        // The write failed (read-only file or worktree, permission denied):
        // report it, count nothing as applied, keep going.
        result.applied = 0;
        result.error = Some(match std::fs::metadata(&canon) {
            Ok(meta) if meta.permissions().readonly() => {
                "write failed: file is read-only".to_string()
            }
            _ => format!("write failed: {e}"),
        });
    }
    result
}

/// Validate a provider/scanner pathname before snapshot reads or writes.
pub(crate) fn validate_target(root: &Path, worktree: &Path, rel: &str) -> Result<PathBuf, String> {
    reject_unsafe_rel(rel)?;
    let mut abs = worktree.to_path_buf();
    let mut components = Path::new(rel).components().peekable();
    while let Some(component) = components.next() {
        if let Component::Normal(part) = component {
            abs.push(part);
            match std::fs::symlink_metadata(&abs) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err("symlinked search paths are refused".to_string());
                }
                Ok(meta) if components.peek().is_none() && !meta.file_type().is_file() => {
                    return Err("search path is not a regular file".to_string());
                }
                Ok(_) => {}
                Err(e) => return Err(format!("path could not be resolved: {e}")),
            }
        }
    }
    let canon = abs
        .canonicalize()
        .map_err(|e| format!("path could not be resolved: {e}"))?;
    let inside = canon
        .strip_prefix(root)
        .map_err(|_| "path resolves outside the worktree root".to_string())?;
    if inside
        .components()
        .any(|c| c.as_os_str() == std::ffi::OsStr::new(".git"))
    {
        return Err("`.git/` is excluded (path resolves into it)".to_string());
    }
    Ok(canon)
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
        // A read-only file must fail even on Unix, where directory permissions
        // alone would otherwise allow rename-over replacement.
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
        assert!(report.files.iter().any(|f| {
            f.path == "ro.txt" && f.error.as_deref() == Some("write failed: file is read-only")
        }));
        assert_eq!(std::fs::read_to_string(&ro).unwrap(), "foo\n");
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
            snapshot_len: "log(x)\n".len(),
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

    /// A selected final symlink is refused instead of replacing its resolved
    /// target, including when that target is under the excluded `.git` tree.
    #[test]
    fn final_symlink_to_git_is_refused_without_changing_target() {
        let base = tmpdir();
        let root = base.join("root");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let protected = root.join(".git/config");
        std::fs::write(&protected, "foo\n").unwrap();
        if crate::platform::symlink_file_for_test(&protected, &root.join("selected.txt")).is_err() {
            std::fs::remove_dir_all(&base).ok();
            return;
        }
        let h = fnv1a_64(b"foo");
        let report = apply(
            &root,
            vec![(
                "selected.txt".into(),
                FileEdits::Line(vec![Edit {
                    line: 1,
                    byte_start: 0,
                    byte_end: 3,
                    content_hash: h,
                    replacement: "BAR".into(),
                }]),
            )],
        );
        assert_eq!(report.total_applied(), 0);
        assert_eq!(report.files_failed(), 1);
        assert!(report.files[0].error.is_some());
        assert_eq!(std::fs::read(&protected).unwrap(), b"foo\n");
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
                .is_some_and(|m| m.contains(".git") || m.contains("symlink")),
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
    fn in_root_symlink_is_refused() {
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
        assert_eq!(report.total_applied(), 0, "{:?}", report.files);
        assert!(
            report.files[0]
                .error
                .as_deref()
                .is_some_and(|e| e.contains("symlink"))
        );
        assert_eq!(
            std::fs::read_to_string(root.join("real.txt")).unwrap(),
            "foo\n"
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
    fn scanned_regular_file_replaced_by_in_root_link_does_not_edit_referent() {
        if !crate::platform::test_symlink_supported() {
            return;
        }
        let root = tmpdir();
        std::fs::write(root.join("selected.txt"), "foo\n").unwrap();
        std::fs::write(root.join("deselected.txt"), "foo\n").unwrap();
        std::fs::remove_file(root.join("selected.txt")).unwrap();
        crate::platform::test_symlink(Path::new("deselected.txt"), &root.join("selected.txt"))
            .unwrap();
        let report = apply(
            &root,
            vec![("selected.txt".into(), FileEdits::Line(vec![foo_edit()]))],
        );
        assert_eq!(report.total_applied(), 0);
        assert!(
            report.files[0]
                .error
                .as_deref()
                .is_some_and(|e| e.contains("symlink"))
        );
        assert_eq!(
            std::fs::read_to_string(root.join("deselected.txt")).unwrap(),
            "foo\n"
        );
        std::fs::remove_dir_all(&root).ok(); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn target_validation_refuses_links_before_structural_snapshot_reads() {
        if !crate::platform::test_symlink_supported() {
            return;
        }
        let root = tmpdir();
        std::fs::write(root.join("target.txt"), "secret\n").unwrap();
        crate::platform::test_symlink(Path::new("target.txt"), &root.join("match.txt")).unwrap();
        let canon_root = root.canonicalize().unwrap();
        let error = validate_target(&canon_root, &root, "match.txt").unwrap_err();
        assert!(error.contains("symlink"), "{error}");
        assert_eq!(
            std::fs::read_to_string(root.join("target.txt")).unwrap(),
            "secret\n"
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
        assert!(
            report.files[0]
                .error
                .as_deref()
                .is_some_and(|e| e.contains("symlink"))
        );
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
