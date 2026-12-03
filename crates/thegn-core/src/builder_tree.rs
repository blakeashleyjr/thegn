//! A portable snapshot of the changes in a worktree relative to a base commit.
//!
//! The manifest contains file bytes rather than a patch stream, so binary files,
//! untracked files, and deletions have the same deterministic representation.
//! Paths are repository-relative UTF-8 paths and are checked before reading.

use std::{
    fs,
    path::{Component, Path},
    sync::atomic::AtomicBool,
    time::Duration,
};

use sha2::{Digest, Sha256};

/// One changed path in a worktree snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    /// Repository-relative path using `/` separators.
    pub path: String,
    /// Git mode: `100644`, `100755`, `120000`, or `0` for a deletion.
    pub mode: u32,
    /// File bytes, or the symlink target bytes. `None` means the path is deleted.
    pub contents: Option<Vec<u8>>,
}

/// Deterministic changes relative to a commit, suitable for shipping to a builder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeManifest {
    /// Full object id of the base commit.
    pub base_sha: String,
    /// Sorted tracked, untracked, and deleted paths.
    pub entries: Vec<TreeEntry>,
    /// SHA-256 of the canonical entries encoding.
    pub patch_hash: String,
    /// SHA-256 identity of `(base_sha, patch_hash)`.
    pub tree_hash: String,
}

/// Failure while collecting a worktree snapshot.
#[derive(Debug)]
pub enum TreeManifestError {
    /// The requested base is not a commit in this repository.
    Git(crate::git_run::GitOutcome),
    /// Git returned a path that is not valid UTF-8.
    InvalidPath,
    /// A changed path is absolute, traverses upward, or resolves outside the worktree.
    EscapingPath(String),
    /// Reading a changed path failed.
    Io(std::io::Error),
}

impl std::fmt::Display for TreeManifestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Git(error) => write!(f, "could not inspect worktree with Git: {error}"),
            Self::InvalidPath => f.write_str("Git reported a changed path that is not UTF-8"),
            Self::EscapingPath(path) => write!(f, "changed path escapes the worktree: {path:?}"),
            Self::Io(error) => write!(f, "could not read changed worktree path: {error}"),
        }
    }
}

impl std::error::Error for TreeManifestError {}

/// Collect tracked changes, untracked files, and deletions relative to `base`.
///
/// This performs blocking Git and filesystem I/O and must run off the host event
/// loop. The returned hashes are stable for the same base and file contents.
pub fn collect(worktree: &Path, base: &str) -> Result<TreeManifest, TreeManifestError> {
    let root = fs::canonicalize(worktree).map_err(TreeManifestError::Io)?;
    let cancel = AtomicBool::new(false);
    let policy = crate::git_run::GitPolicy::read(Duration::from_secs(30));
    let base = git_text(
        &root,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{base}^{{commit}}"),
        ],
        &policy,
        &cancel,
    )?;
    let tracked = git_bytes(
        &root,
        &["diff", "--name-only", "-z", "--no-renames", &base],
        &policy,
        &cancel,
    )?;
    let untracked = git_bytes(
        &root,
        &["ls-files", "--others", "--exclude-standard", "-z"],
        &policy,
        &cancel,
    )?;

    let mut paths = std::collections::BTreeSet::new();
    for raw in tracked
        .split(|byte| *byte == 0)
        .chain(untracked.split(|byte| *byte == 0))
    {
        if raw.is_empty() {
            continue;
        }
        let path = std::str::from_utf8(raw).map_err(|_| TreeManifestError::InvalidPath)?;
        validate_relative(path)?;
        paths.insert(path.to_owned());
    }

    let mut entries = Vec::with_capacity(paths.len());
    for path in paths {
        let relative = Path::new(&path);
        let full = root.join(relative);
        validate_resolved_path(&root, &full, &path)?;
        let metadata = fs::symlink_metadata(&full);
        let (mode, contents) = match metadata {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                let target = fs::read_link(&full).map_err(TreeManifestError::Io)?;
                let contents = target.to_string_lossy().as_bytes().to_vec();
                (0o120000, Some(contents))
            }
            Ok(metadata) if metadata.is_file() => {
                #[cfg(unix)]
                let mode = {
                    use std::os::unix::fs::PermissionsExt;
                    if metadata.permissions().mode() & 0o111 != 0 {
                        0o100755
                    } else {
                        0o100644
                    }
                };
                #[cfg(not(unix))]
                let mode = 0o100644;
                (mode, Some(fs::read(&full).map_err(TreeManifestError::Io)?))
            }
            Ok(_) => return Err(TreeManifestError::EscapingPath(path)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (0, None),
            Err(error) => return Err(TreeManifestError::Io(error)),
        };
        entries.push(TreeEntry {
            path,
            mode,
            contents,
        });
    }

    let patch_hash = hash_entries(&entries);
    let mut tree = Sha256::new();
    hash_field(&mut tree, base.as_bytes());
    hash_field(&mut tree, patch_hash.as_bytes());
    let tree_hash = hex(&tree.finalize());
    Ok(TreeManifest {
        base_sha: base,
        entries,
        patch_hash,
        tree_hash,
    })
}

fn git_bytes(
    root: &Path,
    args: &[&str],
    policy: &crate::git_run::GitPolicy,
    cancel: &AtomicBool,
) -> Result<Vec<u8>, TreeManifestError> {
    match crate::git_run::git_run(root, args, policy, cancel) {
        crate::git_run::GitOutcome::Ok(bytes) => Ok(bytes),
        crate::git_run::GitOutcome::EmptyOk => Ok(Vec::new()),
        error => Err(TreeManifestError::Git(error)),
    }
}

fn git_text(
    root: &Path,
    args: &[&str],
    policy: &crate::git_run::GitPolicy,
    cancel: &AtomicBool,
) -> Result<String, TreeManifestError> {
    let bytes = git_bytes(root, args, policy, cancel)?;
    String::from_utf8(bytes)
        .map(|value| value.trim().to_owned())
        .map_err(|_| TreeManifestError::InvalidPath)
}

fn validate_relative(path: &str) -> Result<(), TreeManifestError> {
    let parsed = Path::new(path);
    if parsed.is_absolute()
        || parsed.components().any(|part| {
            matches!(
                part,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(TreeManifestError::EscapingPath(path.to_owned()));
    }
    Ok(())
}

fn validate_resolved_path(
    root: &Path,
    full: &Path,
    display: &str,
) -> Result<(), TreeManifestError> {
    let mut existing = full.to_path_buf();
    while !existing.exists() && fs::symlink_metadata(&existing).is_err() {
        if !existing.pop() {
            return Err(TreeManifestError::EscapingPath(display.to_owned()));
        }
    }
    let resolved = fs::canonicalize(&existing).map_err(TreeManifestError::Io)?;
    if !resolved.starts_with(root) {
        return Err(TreeManifestError::EscapingPath(display.to_owned()));
    }
    if fs::symlink_metadata(full).is_ok()
        && fs::symlink_metadata(full)
            .map_err(TreeManifestError::Io)?
            .file_type()
            .is_symlink()
    {
        let target = fs::canonicalize(full).map_err(TreeManifestError::Io)?;
        if !target.starts_with(root) {
            return Err(TreeManifestError::EscapingPath(display.to_owned()));
        }
    }
    Ok(())
}

fn hash_entries(entries: &[TreeEntry]) -> String {
    let mut hash = Sha256::new();
    for entry in entries {
        hash_field(&mut hash, entry.path.as_bytes());
        hash.update(entry.mode.to_be_bytes());
        match &entry.contents {
            Some(contents) => {
                hash.update([1]);
                hash_field(&mut hash, contents);
            }
            None => {
                hash.update([0]);
            }
        }
    }
    hex(&hash.finalize())
}

fn hash_field(hash: &mut Sha256, value: &[u8]) {
    hash.update((value.len() as u64).to_be_bytes());
    hash.update(value);
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path, sync::atomic::AtomicBool, time::Duration};

    use super::{TreeManifestError, collect};

    fn git(root: &Path, args: &[&str]) -> String {
        let cancel = AtomicBool::new(false);
        let policy = crate::git_run::GitPolicy::read(Duration::from_secs(10));
        match crate::git_run::git_run(root, args, &policy, &cancel) {
            crate::git_run::GitOutcome::Ok(bytes) => String::from_utf8(bytes).unwrap(),
            crate::git_run::GitOutcome::EmptyOk => String::new(),
            other => panic!("git command failed: {other}"),
        }
    }

    fn base_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        fs::write(dir.path().join("tracked.txt"), "before\n").unwrap();
        fs::write(dir.path().join("deleted.txt"), "gone\n").unwrap();
        git(dir.path(), &["add", "tracked.txt", "deleted.txt"]);
        git(
            dir.path(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "base",
            ],
        );
        dir
    }

    #[test]
    fn collects_modified_untracked_and_deleted_paths() {
        let dir = base_repo();
        fs::write(dir.path().join("tracked.txt"), "after\n").unwrap();
        fs::remove_file(dir.path().join("deleted.txt")).unwrap();
        fs::write(dir.path().join("new.txt"), "new\0bytes").unwrap();
        let base = git(dir.path(), &["rev-parse", "HEAD"]);
        let manifest = collect(dir.path(), base.trim()).unwrap();
        assert_eq!(manifest.entries.len(), 3);
        assert_eq!(manifest.entries[0].path, "deleted.txt");
        assert_eq!(manifest.entries[0].contents, None);
        assert_eq!(
            manifest.entries[1].contents.as_deref(),
            Some(&b"new\0bytes"[..])
        );
        assert_eq!(
            manifest.entries[2].contents.as_deref(),
            Some(&b"after\n"[..])
        );
        assert_eq!(manifest, collect(dir.path(), base.trim()).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_changed_symlink_that_resolves_outside_the_worktree() {
        use std::os::unix::fs::symlink;

        let dir = base_repo();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), "secret").unwrap();
        symlink(outside.path().join("secret.txt"), dir.path().join("escape")).unwrap();
        let base = git(dir.path(), &["rev-parse", "HEAD"]);
        assert!(matches!(
            collect(dir.path(), base.trim()),
            Err(TreeManifestError::EscapingPath(path)) if path == "escape"
        ));
    }
}
