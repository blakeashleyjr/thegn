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
const TASK_FILENAME_PREFIX_BYTES: usize = MAX_TASK_FILENAME_BYTES - 17;

/// Whether `s` ends in the reserved `-<16 hex digits>` syntax produced for
/// lossy/truncated names. Matched case-insensitively because on a
/// case-insensitive filesystem an uppercase literal suffix would collide with
/// the lowercase generated one.
fn has_generated_suffix(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < 17 || bytes[bytes.len() - 17] != b'-' {
        return false;
    }
    bytes[bytes.len() - 16..]
        .iter()
        .all(|b| b.is_ascii_hexdigit())
}

/// Sanitize a repo-controlled task name into a single safe filename segment:
/// keep only `[A-Za-z0-9._-]`, collapse everything else to `_`, cap the length,
/// and never let the result be empty or a `.`/`..` traversal.
///
/// An already-safe, short name is kept verbatim unless it ends in the reserved
/// `-<16 hex digits>` suffix syntax (matched case-insensitively). Any lossy,
/// truncated, or reserved-syntax name gets a 64-bit hash of the original name
/// appended, so `test:unit` and `test/unit` do not overwrite each other's dump
/// and a literal name cannot alias a generated one. Because the hash is finite
/// (and the sanitized prefix is truncated), two different names can still
/// collide, albeit rarely. The empty string, `.`, `..`, and the literal
/// `task` all map to `task`.
pub(crate) fn safe_task_filename(name: &str) -> String {
    let sanitized: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let needs_hash = sanitized != name
        || sanitized.len() > MAX_TASK_FILENAME_BYTES
        || has_generated_suffix(&sanitized);
    let mut out = if needs_hash {
        use std::hash::{Hash, Hasher};

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        name.hash(&mut hasher);
        let suffix = format!("-{:016x}", hasher.finish());
        // `sanitized` is pure ASCII, so any byte offset is a char boundary.
        let keep = sanitized.len().min(TASK_FILENAME_PREFIX_BYTES);
        format!("{}{}", &sanitized[..keep], suffix)
    } else {
        sanitized
    };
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

    /// Short names that differ only in characters the sanitizer replaces must
    /// still get distinct dump files: before the fix `test:unit`, `test/unit`
    /// and `test unit` all became `test_unit`, so dumping one task's output
    /// overwrote the other's (and a quick second `o` opened the wrong output).
    #[test]
    fn safe_task_filename_keeps_lossy_short_names_distinct() {
        let names = ["test:unit", "test/unit", "test unit", "test_unit"];
        let files: std::collections::HashSet<String> =
            names.iter().map(|n| safe_task_filename(n)).collect();
        assert_eq!(files.len(), names.len(), "collision among {files:?}");
        for file in &files {
            assert!(
                file.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')),
                "only safe chars remain: {file}"
            );
            assert!(file.len() <= MAX_TASK_FILENAME_BYTES);
        }
        // Stable for one name, so re-dumping a task reuses its file.
        assert_eq!(
            safe_task_filename("test:unit"),
            safe_task_filename("test:unit")
        );
        // A lossy name that is also long keeps the cap.
        assert!(
            safe_task_filename(&format!("{}:", "x".repeat(400))).len() <= MAX_TASK_FILENAME_BYTES
        );
    }

    /// A literal task name that happens to match the generated `-<16 hex>`
    /// syntax must be hashed too, or it would share a dump file with the
    /// generated name (in any letter case, for case-insensitive filesystems).
    #[test]
    fn safe_task_filename_reserves_generated_hash_suffix() {
        let generated = safe_task_filename("test:unit");
        assert!(has_generated_suffix(&generated));

        let alias = safe_task_filename(&generated);
        assert_ne!(generated, alias);
        assert!(alias.len() <= MAX_TASK_FILENAME_BYTES);
        assert!(has_generated_suffix(&alias));

        // Case variants of the suffix would collide on a case-insensitive fs.
        let upper = generated.to_ascii_uppercase();
        assert_ne!(generated, safe_task_filename(&upper));

        // A literal matching the syntax is not kept verbatim and keeps the
        // safe-character and length guarantees.
        let literal = format!("test_unit-{}", "a".repeat(16));
        let file = safe_task_filename(&literal);
        assert_ne!(literal, file);
        assert!(file.len() <= MAX_TASK_FILENAME_BYTES);
        assert!(
            file.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')),
            "only safe chars remain: {file}"
        );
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

    #[test]
    fn safe_task_filename_keeps_long_names_distinct_and_writable() {
        let shared = "x".repeat(MAX_TASK_FILENAME_BYTES);
        let first = format!("{shared}-a");
        let second = format!("{shared}-b");
        let first_name = format!("{}.txt", safe_task_filename(&first));
        let second_name = format!("{}.txt", safe_task_filename(&second));

        assert_ne!(first_name, second_name);
        assert!(first_name.len() <= 255);
        assert!(second_name.len() <= 255);

        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join(&first_name), b"first").expect("first name writes");
        std::fs::write(temp.path().join(&second_name), b"second").expect("second name writes");
        assert_eq!(
            std::fs::read(temp.path().join(first_name)).unwrap(),
            b"first"
        );
        assert_eq!(
            std::fs::read(temp.path().join(second_name)).unwrap(),
            b"second"
        );
    }
}
