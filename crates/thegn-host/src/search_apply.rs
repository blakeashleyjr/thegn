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

    // 1. Path confinement — reject escape and `.git/` before touching disk.
    if let Err(e) = reject_unsafe_rel(rel) {
        result.error = Some(e);
        return result;
    }
    let abs = root.join(rel);

    // 2. Symlink-escape defense: the resolved real path must stay under root.
    //    Fail closed — a path we cannot resolve is a path we cannot vouch for.
    match abs.canonicalize() {
        Ok(canon) if canon.starts_with(canon_root) => {}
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
    }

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

/// Why a whole replacement plan was refused. Nothing was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanRefused {
    pub path: String,
    pub reason: String,
}

/// Largest file a plan may rewrite to.
const MAX_REWRITTEN_BYTES: usize = 16 * 1024 * 1024;

/// One file whose replacement is fully computed and written beside its target
/// under a temporary name, waiting for the commit rename.
struct Staged {
    rel: String,
    abs: PathBuf,
    tmp: PathBuf,
    /// SHA-256 of the bytes the replacement was computed from.
    original: [u8; 32],
    applied: usize,
}

/// A path whose every component, the final one included, is a symlink-free
/// entry. A planted link inside a checkout can point anywhere; a write through
/// it would leave the worktree.
pub fn reject_symlinked(root: &Path, rel: &str) -> Result<(), String> {
    let mut current = root.to_path_buf();
    for component in Path::new(rel).components() {
        let Component::Normal(name) = component else {
            return Err("unsafe path".to_string());
        };
        current.push(name);
        let meta = std::fs::symlink_metadata(&current)
            .map_err(|e| format!("path changed since the plan was made: {e}"))?;
        if meta.file_type().is_symlink() {
            return Err("path is or passes through a symlink".to_string());
        }
    }
    Ok(())
}

/// Read the current bytes of `rel` beneath `root` without following a symlink
/// at any component.
fn read_beneath(root: &Path, rel: &str) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut file = crate::platform::open_beneath::open_regular_beneath(root, Path::new(rel))
        .map_err(|e| format!("read failed: {e}"))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| format!("read failed: {e}"))?;
    Ok(bytes)
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).into()
}

fn stage_one(root: &Path, canon_root: &Path, rel: &str, edits: &[Edit]) -> Result<Staged, String> {
    reject_unsafe_rel(rel)?;
    reject_symlinked(root, rel)?;
    let abs = root.join(rel);
    match abs.canonicalize() {
        Ok(canon) if canon.starts_with(canon_root) => {}
        Ok(_) => return Err("path resolves outside the worktree root".to_string()),
        Err(e) => return Err(format!("path could not be resolved: {e}")),
    }
    let bytes = read_beneath(root, rel)?;
    let content = String::from_utf8(bytes.clone()).map_err(|_| "file is not UTF-8".to_string())?;
    let out = apply_edits(&content, edits);
    // Strict: a plan is applied whole or not at all. One drifted line anywhere
    // means the preview the client confirmed is no longer what would happen.
    if out.skipped_drift > 0 || out.skipped_invalid > 0 || out.applied != edits.len() {
        return Err("file changed since the plan was made".to_string());
    }
    if out.content.len() > MAX_REWRITTEN_BYTES {
        return Err("rewritten file would exceed the size cap".to_string());
    }
    let parent = abs.parent().unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(temp_name(abs.file_name().unwrap_or_default()));
    let write = || -> std::io::Result<()> {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(out.content.as_bytes())?;
        f.sync_all()?;
        let meta = std::fs::metadata(&abs)?;
        std::fs::set_permissions(&tmp, meta.permissions())
    };
    if let Err(e) = write() {
        let _ = std::fs::remove_file(&tmp); // best-effort: cleanup: the temp may not exist; the write error is what is reported
        return Err(format!("could not stage the replacement: {e}"));
    }
    Ok(Staged {
        rel: rel.to_string(),
        abs,
        tmp,
        original: sha256(&bytes),
        applied: out.applied,
    })
}

fn discard(staged: &[Staged]) {
    for s in staged {
        let _ = std::fs::remove_file(&s.tmp); // best-effort: cleanup: the temp may already be renamed or gone
    }
}

/// Apply a replacement plan all-or-nothing as far as the filesystem allows.
///
/// Everything below the canonical form of `root` (the registered path may
/// itself be a symlink; links INSIDE the tree are what is refused).
///
/// Phase 1 verifies and stages EVERY file: path confinement, no symlink in the
/// path, canonical containment, the current bytes read without following a
/// link, every edit's drift snapshot still holding, and the replacement written
/// beside its target. If any file fails phase 1, every staged temp is removed
/// and nothing has changed (`Err`). Phase 2 renames each staged file over its
/// target (atomic per file) after re-checking that the target still holds the
/// bytes the replacement was computed from; a rename that cannot happen (a
/// concurrent edit, a permission change in the instant since staging) is
/// reported per file and the files after it are left untouched. Phase 2 is the
/// only place a partial result is possible, and the report says exactly which
/// files landed.
pub fn apply_plan(
    root: &Path,
    files: Vec<(String, Vec<Edit>)>,
) -> Result<ApplyReport, PlanRefused> {
    let canon_root = root.canonicalize().map_err(|e| PlanRefused {
        path: String::new(),
        reason: format!("worktree root could not be resolved: {e}"),
    })?;
    let mut staged: Vec<Staged> = Vec::with_capacity(files.len());
    for (rel, edits) in &files {
        match stage_one(&canon_root, &canon_root, rel, edits) {
            Ok(s) => staged.push(s),
            Err(reason) => {
                discard(&staged);
                return Err(PlanRefused {
                    path: rel.clone(),
                    reason,
                });
            }
        }
    }
    let mut report = ApplyReport::default();
    let mut failure: Option<String> = None;
    for (i, s) in staged.iter().enumerate() {
        let mut result = FileApplyResult {
            path: s.rel.clone(),
            applied: 0,
            skipped_drift: 0,
            skipped_invalid: 0,
            error: None,
        };
        if let Some(reason) = &failure {
            result.error = Some(format!("not applied: {reason}"));
            report.push(result);
            continue;
        }
        let unchanged = read_beneath(&canon_root, &s.rel).map(|b| sha256(&b) == s.original);
        let outcome = match unchanged {
            Ok(true) => std::fs::rename(&s.tmp, &s.abs).map_err(|e| format!("write failed: {e}")),
            Ok(false) => Err("file changed while the plan was being applied".to_string()),
            Err(e) => Err(e),
        };
        match outcome {
            Ok(()) => result.applied = s.applied,
            Err(e) => {
                failure = Some(format!("{} could not be written ({e})", s.rel));
                result.error = Some(e);
                discard(&staged[i..]);
            }
        }
        report.push(result);
    }
    Ok(report)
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

    fn plan_edit(content: &str, from: usize, to: usize, line: usize, r: &str) -> Edit {
        let text = content.split('\n').nth(line - 1).unwrap();
        Edit {
            line,
            byte_start: from,
            byte_end: to,
            content_hash: fnv1a_64(text.as_bytes()),
            replacement: r.into(),
        }
    }

    #[test]
    fn a_plan_with_one_drifted_file_writes_nothing_at_all() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "old\n").unwrap();
        std::fs::write(dir.path().join("b.txt"), "old\n").unwrap();
        let good = plan_edit("old\n", 0, 3, 1, "new");
        let mut stale = plan_edit("old\n", 0, 3, 1, "new");
        stale.content_hash ^= 1;
        let refused = apply_plan(
            dir.path(),
            vec![("a.txt".into(), vec![good]), ("b.txt".into(), vec![stale])],
        )
        .unwrap_err();
        assert_eq!(refused.path, "b.txt");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "old\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("b.txt")).unwrap(),
            "old\n"
        );
        // The staged temp of the file that WAS fine is gone too.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains("thegn-sr"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn a_clean_plan_applies_every_file_and_keeps_the_mode() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "old one\n").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/b.txt"), "x old\n").unwrap();
        let mut perms = std::fs::metadata(dir.path().join("a.txt"))
            .unwrap()
            .permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(dir.path().join("a.txt"), perms.clone()).unwrap();
        let report = apply_plan(
            dir.path(),
            vec![
                ("a.txt".into(), vec![plan_edit("old one\n", 0, 3, 1, "new")]),
                (
                    "sub/b.txt".into(),
                    vec![plan_edit("x old\n", 2, 5, 1, "new")],
                ),
            ],
        )
        .unwrap();
        assert_eq!(report.total_applied(), 2);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "new one\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("sub/b.txt")).unwrap(),
            "x new\n"
        );
        assert_eq!(
            std::fs::metadata(dir.path().join("a.txt"))
                .unwrap()
                .permissions(),
            perms
        );
    }

    #[test]
    fn a_plan_refuses_symlinks_escapes_and_git_paths_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("o.txt"), "old\n").unwrap();
        std::fs::write(dir.path().join("ok.txt"), "old\n").unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".git/config"), "old\n").unwrap();
        let e = || vec![plan_edit("old\n", 0, 3, 1, "new")];
        for bad in ["../x.txt", "/etc/passwd", ".git/config", "sub/../ok.txt"] {
            let refused = apply_plan(dir.path(), vec![("ok.txt".into(), e()), (bad.into(), e())])
                .unwrap_err();
            assert_eq!(refused.path, bad);
            assert_eq!(
                std::fs::read_to_string(dir.path().join("ok.txt")).unwrap(),
                "old\n",
                "{bad}"
            );
        }
        if crate::platform::test_symlink_supported() {
            crate::platform::test_symlink(
                &outside.path().join("o.txt"),
                &dir.path().join("link.txt"),
            )
            .unwrap();
            crate::platform::test_symlink(outside.path(), &dir.path().join("dirlink")).unwrap();
            for bad in ["link.txt", "dirlink/o.txt"] {
                let refused =
                    apply_plan(dir.path(), vec![("ok.txt".into(), e()), (bad.into(), e())])
                        .unwrap_err();
                assert!(refused.reason.contains("symlink"), "{bad}: {refused:?}");
            }
            assert_eq!(
                std::fs::read_to_string(outside.path().join("o.txt")).unwrap(),
                "old\n"
            );
            assert_eq!(
                std::fs::read_to_string(dir.path().join("ok.txt")).unwrap(),
                "old\n"
            );
        }
    }

    #[test]
    fn a_plan_refuses_a_non_utf8_target_and_an_unresolvable_root() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bin.txt"), [0xff, 0xfe, b'o']).unwrap();
        let refused = apply_plan(
            dir.path(),
            vec![("bin.txt".into(), vec![plan_edit("o", 0, 1, 1, "x")])],
        )
        .unwrap_err();
        assert!(refused.reason.contains("UTF-8"), "{refused:?}");
        let refused = apply_plan(&dir.path().join("missing"), vec![]).unwrap_err();
        assert!(refused.reason.contains("worktree root"), "{refused:?}");
    }
}
