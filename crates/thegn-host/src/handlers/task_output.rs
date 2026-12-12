//! Jobs-section task-output scratch files (audit run.rs:14904).
//!
//! The Jobs `o` key dumps a task's captured output to a file and opens it in
//! `bat`. Task names come from repo files (package.json scripts, justfile
//! recipes) and are therefore attacker-controllable: a name with `/`, `..`,
//! spaces, or shell metacharacters could escape a predictable `/tmp` path,
//! follow a pre-planted symlink, or inject into the `bat` command line. This
//! module owns the two defenses — filename sanitization and a private per-user
//! scratch dir — extracted from the pinned `run.rs`.

/// Longest sanitized segment, in bytes. Callers append an extension (`.txt`),
/// and the result must stay under the common 255-byte `NAME_MAX`, or the dump
/// fails with "File name too long" for a long package.json script name.
const MAX_TASK_FILENAME_BYTES: usize = 200;

/// Sanitize a repo-controlled task name into a single safe filename segment:
/// keep only `[A-Za-z0-9._-]`, collapse everything else to `_`, cap the length,
/// and never let the result be empty or a `.`/`..` traversal.
pub(crate) fn safe_task_filename(name: &str) -> String {
    let mut out: String = name
        .chars()
        .take(MAX_TASK_FILENAME_BYTES)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() || out == "." || out == ".." {
        out = "task".to_string();
    }
    out
}

/// Per-user private scratch dir for task-output dumps, under XDG state (not the
/// world-writable `/tmp` symlink/clobber vector).
pub(crate) fn task_output_dir() -> std::path::PathBuf {
    task_output_dir_at(&thegn_core::util::xdg_state_home())
}

fn task_output_dir_at(state_home: &std::path::Path) -> std::path::PathBuf {
    state_home.join("thegn/task-output")
}

/// Create the private scratch dir. Call from the blocking file writer, never
/// from the key handler that only needs its path.
pub(crate) fn ensure_task_output_dir(dir: &std::path::Path) -> std::io::Result<()> {
    #[cfg(test)]
    crate::testenv::refuse_real_state_write(dir, "task output dir");
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_output_path_lookup_does_not_touch_the_filesystem() {
        let temp = tempfile::tempdir().unwrap();
        let dir = task_output_dir_at(temp.path());
        assert_eq!(dir, temp.path().join("thegn/task-output"));
        assert!(!temp.path().join("thegn").exists());
    }

    #[test]
    fn safe_task_filename_neutralizes_traversal_and_metachars() {
        // Path separators must NOT escape the scratch dir: a repo script named
        // "build/../../etc/passwd" collapses to a single flat filename segment,
        // so `Path::join` can never climb out of the private dir. (Embedded dots
        // are harmless without a surrounding separator; a *standalone* `..` is
        // rewritten to "task" — covered below.)
        let evil = safe_task_filename("build/../..//home/user/x");
        assert!(!evil.contains('/'), "no path separators survive: {evil}");
        assert!(
            !evil.contains(std::path::MAIN_SEPARATOR),
            "no OS path separators survive: {evil}"
        );
        // Shell metacharacters and spaces collapse to `_`.
        let meta = safe_task_filename("test; rm -rf ~ `boom`");
        assert!(
            meta.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')),
            "only safe chars remain: {meta}"
        );
        // A benign name is preserved verbatim.
        assert_eq!(safe_task_filename("build-app.v2"), "build-app.v2");
        // Degenerate names never yield an empty or dot-traversal filename.
        assert_eq!(safe_task_filename(""), "task");
        assert_eq!(safe_task_filename("."), "task");
        assert_eq!(safe_task_filename(".."), "task");
    }

    /// A very long (repo-controlled) task name must still produce a writable
    /// filename once the caller appends `.txt`.
    #[test]
    fn safe_task_filename_stays_under_name_max() {
        let long = "x".repeat(400);
        let name = format!("{}.txt", safe_task_filename(&format!("tests-{long}")));
        assert!(name.len() <= 255, "filename is {} bytes", name.len());
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join(&name), b"out").expect("long task name writes");
        // Multi-byte input is mapped to `_` per char, so the cap holds in bytes.
        assert!(safe_task_filename(&"é".repeat(400)).len() <= MAX_TASK_FILENAME_BYTES);
    }
}
