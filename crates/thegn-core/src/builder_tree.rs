//! A portable snapshot of the changes in a worktree relative to a base commit.
//!
//! The manifest contains file bytes rather than a patch stream, so binary files,
//! untracked files, and deletions have the same deterministic representation.
//! Paths are repository-relative UTF-8 paths and are checked before reading.

use std::{
    fs,
    path::{Component, Path, PathBuf},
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
    /// Git failed while resolving the base or inspecting the worktree.
    Git(crate::git_run::GitOutcome),
    /// Git returned a path that is not valid UTF-8.
    InvalidPath,
    /// A changed path is absolute, traverses upward, or resolves outside the worktree.
    EscapingPath(String),
    /// Reading a changed path failed.
    Io(std::io::Error),
    /// A symlink target cannot be represented as a relocatable UTF-8 path.
    UnsupportedSymlinkTarget,
    /// A file or aggregate snapshot exceeded its capture budget.
    TooLarge,
    /// The supplied commit id is not a full object id.
    InvalidCommit,
    /// Git resolved the requested id to a different object.
    CommitMismatch { requested: String, resolved: String },
    /// A committed tree contains an entry the remote snapshot cannot represent.
    UnsupportedCommittedEntry,
    /// The Git inventory or an opened input changed during capture.
    ChangedDuringCapture,
}

impl std::fmt::Display for TreeManifestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Git(error) => write!(f, "could not inspect worktree with Git: {error}"),
            Self::InvalidPath => f.write_str("Git reported a changed path that is not UTF-8"),
            Self::EscapingPath(path) => write!(f, "changed path escapes the worktree: {path:?}"),
            Self::Io(error) => write!(f, "could not read changed worktree path: {error}"),
            Self::UnsupportedSymlinkTarget => {
                f.write_str("changed symlink target is not a relocatable UTF-8 path")
            }
            Self::TooLarge => f.write_str("worktree snapshot exceeds its capture budget"),
            Self::InvalidCommit => f.write_str("claimed commit must be a full object id"),
            Self::CommitMismatch {
                requested,
                resolved,
            } => write!(
                f,
                "claimed commit {requested} resolved to a different object {resolved}"
            ),
            Self::UnsupportedCommittedEntry => {
                f.write_str("committed tree contains an unsupported entry")
            }
            Self::ChangedDuringCapture => {
                f.write_str("worktree changed while its snapshot was captured")
            }
        }
    }
}

impl std::error::Error for TreeManifestError {}

/// Collect tracked changes, untracked files, and deletions relative to `base`.
///
/// This performs blocking Git and filesystem I/O and must run off the host event
/// loop. The returned hashes are stable for the same base and file contents.
pub fn collect(worktree: &Path, base: &str) -> Result<TreeManifest, TreeManifestError> {
    collect_with_limits(worktree, base, 128 * 1024 * 1024, 512 * 1024 * 1024)
}

/// Capture the committed files at one exact full commit id, ignoring the
/// current branch, index, and worktree contents.
///
/// Unlike [`collect`], this returns the whole committed tree and never applies
/// uncommitted changes. The requested id must resolve to itself; abbreviations
/// and revision expressions are refused.
pub fn collect_commit(worktree: &Path, commit: &str) -> Result<TreeManifest, TreeManifestError> {
    if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(TreeManifestError::InvalidCommit);
    }
    let root_path = fs::canonicalize(worktree).map_err(TreeManifestError::Io)?;
    let cancel = AtomicBool::new(false);
    let mut policy = crate::git_run::GitPolicy::read(Duration::from_secs(30));
    policy.stdout_cap = 128 * 1024 * 1024;
    let resolved = git_text(
        &root_path,
        &[
            "--no-replace-objects",
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{commit}^{{commit}}"),
        ],
        &policy,
        &cancel,
    )?;
    if !resolved.eq_ignore_ascii_case(commit) {
        return Err(TreeManifestError::CommitMismatch {
            requested: commit.to_owned(),
            resolved,
        });
    }
    let tree = git_bytes(
        &root_path,
        &[
            "--no-replace-objects",
            "ls-tree",
            "-r",
            "-z",
            "--full-tree",
            commit,
        ],
        &policy,
        &cancel,
    )?;
    let records: Vec<_> = tree
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
        .collect();
    if records.len() > 20_000 {
        return Err(TreeManifestError::TooLarge);
    }
    let mut objects = Vec::with_capacity(records.len());
    for record in records {
        let separator = record
            .iter()
            .position(|byte| *byte == b'\t')
            .ok_or(TreeManifestError::InvalidPath)?;
        let metadata = std::str::from_utf8(&record[..separator])
            .map_err(|_| TreeManifestError::InvalidPath)?;
        let mut fields = metadata.split_ascii_whitespace();
        let mode = fields
            .next()
            .and_then(|value| u32::from_str_radix(value, 8).ok())
            .ok_or(TreeManifestError::InvalidPath)?;
        let kind = fields.next().ok_or(TreeManifestError::InvalidPath)?;
        let object = fields.next().ok_or(TreeManifestError::InvalidPath)?;
        if fields.next().is_some() || kind != "blob" || !matches!(mode, 0o100644 | 0o100755) {
            return Err(TreeManifestError::UnsupportedCommittedEntry);
        }
        let path = std::str::from_utf8(&record[separator + 1..])
            .map_err(|_| TreeManifestError::InvalidPath)?;
        validate_relative(path)?;
        if is_protected_path(path) && !is_exact_project_file(path) {
            return Err(TreeManifestError::EscapingPath(path.to_owned()));
        }
        objects.push((path.to_owned(), mode, object.to_owned()));
    }
    let mut entries = Vec::with_capacity(objects.len());
    let mut total_bytes = 0u64;
    let capture_started = std::time::Instant::now();
    for (path, mode, object) in objects {
        if capture_started.elapsed() >= Duration::from_secs(120) {
            return Err(TreeManifestError::TooLarge);
        }
        let contents = git_bytes(
            &root_path,
            &["--no-replace-objects", "cat-file", "blob", &object],
            &policy,
            &cancel,
        )?;
        if contents.len() as u64 > 128 * 1024 * 1024 {
            return Err(TreeManifestError::TooLarge);
        }
        total_bytes = total_bytes.saturating_add(contents.len() as u64);
        if total_bytes > 512 * 1024 * 1024 {
            return Err(TreeManifestError::TooLarge);
        }
        entries.push(TreeEntry {
            path,
            mode,
            contents: Some(contents),
        });
    }
    entries.sort_by(|left, right| left.path.cmp(&right.path));
    let patch_hash = hash_entries(&entries);
    let mut tree_hash = Sha256::new();
    hash_field(&mut tree_hash, resolved.as_bytes());
    hash_field(&mut tree_hash, patch_hash.as_bytes());
    Ok(TreeManifest {
        base_sha: resolved,
        entries,
        patch_hash,
        tree_hash: hex(&tree_hash.finalize()),
    })
}

/// Reviewed project workflow files carried by the project's lane base.
/// Credential paths remain excluded by the protected-path policy.
pub fn is_exact_project_file(path: &str) -> bool {
    matches!(path, ".claude/settings.json" | ".envrc")
}

fn collect_with_limits(
    worktree: &Path,
    base: &str,
    max_file_bytes: u64,
    max_total_bytes: u64,
) -> Result<TreeManifest, TreeManifestError> {
    let root_path = fs::canonicalize(worktree).map_err(TreeManifestError::Io)?;
    let root = crate::fsperm::open_rooted_dir(&root_path).map_err(TreeManifestError::Io)?;
    let cancel = AtomicBool::new(false);
    let policy = crate::git_run::GitPolicy::read(Duration::from_secs(30));
    let base = git_text(
        &root_path,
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
        &root_path,
        &["diff", "--name-only", "-z", "--no-renames", &base],
        &policy,
        &cancel,
    )?;
    let untracked = git_bytes(
        &root_path,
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
        if is_protected_path(path) {
            return Err(TreeManifestError::EscapingPath(path.to_owned()));
        }
        paths.insert(path.to_owned());
    }

    let mut entries = Vec::with_capacity(paths.len());
    let mut total_bytes = 0u64;
    for path in &paths {
        // A missing ancestor directory means the whole subtree was removed, so
        // the path is a deletion like any other absent leaf.
        let Some((parent, leaf)) = rooted_parent(&root, path)? else {
            entries.push(TreeEntry {
                path: path.clone(),
                mode: 0,
                contents: None,
            });
            continue;
        };
        let metadata = parent
            .metadata_nofollow(&leaf)
            .map_err(TreeManifestError::Io)?;
        let (mode, contents) = match metadata {
            Some(metadata) if metadata.file_type().is_symlink() => {
                let target = parent
                    .read_symlink(&leaf)
                    .map_err(|error| {
                        if error.kind() == std::io::ErrorKind::InvalidData {
                            TreeManifestError::UnsupportedSymlinkTarget
                        } else {
                            TreeManifestError::Io(error)
                        }
                    })?
                    .ok_or_else(|| TreeManifestError::EscapingPath(path.clone()))?;
                let target_text = std::str::from_utf8(&target)
                    .map_err(|_| TreeManifestError::UnsupportedSymlinkTarget)?;
                validate_symlink_target(&root_path, path, target_text)?;
                let contents = target;
                (0o120000, Some(contents))
            }
            Some(metadata) if metadata.is_file() => {
                let (bytes, opened_metadata) = parent
                    .read_regular_entry(&leaf, max_file_bytes)
                    .map_err(|error| {
                        if error.kind() == std::io::ErrorKind::InvalidData {
                            TreeManifestError::TooLarge
                        } else if error.kind() == std::io::ErrorKind::Interrupted {
                            TreeManifestError::ChangedDuringCapture
                        } else {
                            TreeManifestError::Io(error)
                        }
                    })?
                    .ok_or_else(|| TreeManifestError::EscapingPath(path.clone()))?;
                let mode = if crate::fsperm::mode_bits_from_metadata(&opened_metadata)
                    .is_some_and(|mode| mode & 0o111 != 0)
                {
                    0o100755
                } else {
                    0o100644
                };
                total_bytes = total_bytes.saturating_add(bytes.len() as u64);
                if total_bytes > max_total_bytes {
                    return Err(TreeManifestError::TooLarge);
                }
                (mode, Some(bytes))
            }
            Some(_) => return Err(TreeManifestError::EscapingPath(path.clone())),
            None => (0, None),
        };
        entries.push(TreeEntry {
            path: path.clone(),
            mode,
            contents,
        });
    }

    let tracked_after = git_bytes(
        &root_path,
        &["diff", "--name-only", "-z", "--no-renames", &base],
        &policy,
        &cancel,
    )?;
    let untracked_after = git_bytes(
        &root_path,
        &["ls-files", "--others", "--exclude-standard", "-z"],
        &policy,
        &cancel,
    )?;
    let mut final_paths = std::collections::BTreeSet::new();
    for raw in tracked_after
        .split(|byte| *byte == 0)
        .chain(untracked_after.split(|byte| *byte == 0))
    {
        if raw.is_empty() {
            continue;
        }
        let path = std::str::from_utf8(raw).map_err(|_| TreeManifestError::InvalidPath)?;
        validate_relative(path)?;
        final_paths.insert(path.to_owned());
    }
    if final_paths != paths {
        return Err(TreeManifestError::ChangedDuringCapture);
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

/// Open the directory holding `path`'s leaf without following symlinks.
/// `Ok(None)` when an ancestor directory no longer exists.
fn rooted_parent(
    root: &crate::fsperm::RootedDir,
    path: &str,
) -> Result<Option<(crate::fsperm::RootedDir, String)>, TreeManifestError> {
    let mut parts = path.split('/').peekable();
    let mut current = root.try_clone().map_err(TreeManifestError::Io)?;
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            return Ok(Some((current, part.to_owned())));
        }
        match current
            .open_child_dir(part)
            .map_err(TreeManifestError::Io)?
        {
            Some(child) => current = child,
            None => return Ok(None),
        }
    }
    Err(TreeManifestError::EscapingPath(path.to_owned()))
}

fn validate_symlink_target(root: &Path, link: &str, target: &str) -> Result<(), TreeManifestError> {
    let target_path = Path::new(target);
    if target_path.is_absolute()
        || target.contains('\\')
        || target.split('/').any(|part| part.contains(':'))
        || target_path
            .components()
            .any(|c| matches!(c, Component::Prefix(_)))
    {
        return Err(TreeManifestError::EscapingPath(link.to_owned()));
    }
    let parent = Path::new(link).parent().unwrap_or_else(|| Path::new(""));
    let joined = parent.join(target_path);
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return Err(TreeManifestError::EscapingPath(link.to_owned()));
                }
            }
            Component::Normal(part) => normalized.push(part),
            Component::RootDir | Component::Prefix(_) => {
                return Err(TreeManifestError::EscapingPath(link.to_owned()));
            }
        }
    }
    if is_protected_relative_path(&normalized) {
        return Err(TreeManifestError::EscapingPath(link.to_owned()));
    }
    // Resolve the original joined path: on Unix a `..` after a symlink acts on
    // the resolved directory, not on the lexical form checked above.
    let resolved = fs::canonicalize(root.join(&joined)).map_err(TreeManifestError::Io)?;
    if !resolved.starts_with(root) {
        return Err(TreeManifestError::EscapingPath(link.to_owned()));
    }
    if let Ok(relative) = resolved.strip_prefix(root)
        && is_protected_relative_path(relative)
    {
        return Err(TreeManifestError::EscapingPath(link.to_owned()));
    }
    Ok(())
}

fn is_protected_relative_path(path: &Path) -> bool {
    let text = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/");
    is_protected_path(&text)
}

const PROTECTED_COMPONENTS: &[&str] = &[
    ".git",
    ".thegn",
    ".ssh",
    ".aws",
    ".gnupg",
    ".claude",
    ".codex",
    ".kube",
    ".docker",
    ".direnv",
    ".env",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".pgpass",
    ".dockercfg",
    ".git-credentials",
    "credentials.json",
];

const PROTECTED_SUFFIXES: &[&str] = &[".pem", ".key", ".p12", ".pfx", ".tfvars"];

fn starts_with_ignore_ascii_case(value: &str, prefix: &str) -> bool {
    value
        .as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
}

fn ends_with_ignore_ascii_case(value: &str, suffix: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= suffix.len()
        && bytes[bytes.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
}

fn contains_ignore_ascii_case(value: &str, needle: &str) -> bool {
    let haystack = value.as_bytes();
    let needle = needle.as_bytes();
    !needle.is_empty()
        && needle.len() <= haystack.len()
        && haystack
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
}

/// Shared secret and credential exclusion policy for worktree snapshots.
pub fn is_protected_path(path: &str) -> bool {
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        let next = parts.peek().copied();
        if PROTECTED_COMPONENTS
            .iter()
            .any(|name| part.eq_ignore_ascii_case(name))
            || (starts_with_ignore_ascii_case(part, "id_")
                && !ends_with_ignore_ascii_case(part, ".pub"))
            || PROTECTED_SUFFIXES
                .iter()
                .any(|suffix| ends_with_ignore_ascii_case(part, suffix))
            || starts_with_ignore_ascii_case(part, ".env.")
            || starts_with_ignore_ascii_case(part, ".envrc")
            || contains_ignore_ascii_case(part, ".tfstate")
            || (starts_with_ignore_ascii_case(part, "service-account")
                && ends_with_ignore_ascii_case(part, ".json"))
            || (part.eq_ignore_ascii_case(".cargo")
                && next.is_some_and(|name| starts_with_ignore_ascii_case(name, "credentials")))
            || (part.eq_ignore_ascii_case(".config")
                && next.is_some_and(|name| name.eq_ignore_ascii_case("gh")))
        {
            return true;
        }
    }
    false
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
        || path.contains('\\')
        || path.split('/').any(|part| part.contains(':'))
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

    use super::{
        TreeManifestError, collect, collect_with_limits, validate_relative, validate_symlink_target,
    };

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
        git(dir.path(), &["config", "core.hooksPath", "/dev/null"]);
        git(dir.path(), &["config", "commit.gpgsign", "false"]);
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
    fn exact_commit_ignores_replacement_refs_when_reading_blobs() {
        let dir = base_repo();
        let commit = git(dir.path(), &["rev-parse", "HEAD"]).trim().to_owned();
        let original = git(dir.path(), &["rev-parse", "HEAD:tracked.txt"])
            .trim()
            .to_owned();
        fs::write(dir.path().join("replacement.txt"), "replacement bytes\n").unwrap();
        let replacement = git(dir.path(), &["hash-object", "-w", "replacement.txt"])
            .trim()
            .to_owned();
        git(dir.path(), &["replace", &original, &replacement]);

        let manifest = super::collect_commit(dir.path(), &commit).unwrap();
        assert_eq!(manifest.base_sha, commit);
        assert_eq!(
            manifest.entries[1].contents.as_deref(),
            Some(&b"before\n"[..])
        );
    }

    #[test]
    fn exact_commit_allows_reviewed_project_files_but_refuses_credentials() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["config", "core.hooksPath", "/dev/null"]);
        git(dir.path(), &["config", "commit.gpgsign", "false"]);
        fs::create_dir_all(dir.path().join(".claude")).unwrap();
        fs::write(
            dir.path().join(".claude/settings.json"),
            "{\"project\":true}\n",
        )
        .unwrap();
        fs::write(dir.path().join(".envrc"), "use flake\n").unwrap();
        git(dir.path(), &["add", ".claude/settings.json", ".envrc"]);
        git(
            dir.path(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "project files",
            ],
        );
        let commit = git(dir.path(), &["rev-parse", "HEAD"]).trim().to_owned();
        let manifest = super::collect_commit(dir.path(), &commit).unwrap();
        assert_eq!(manifest.entries.len(), 2);
        assert!(manifest.entries.iter().any(|entry| entry.path == ".envrc"));
        assert!(
            manifest
                .entries
                .iter()
                .any(|entry| entry.path == ".claude/settings.json")
        );

        fs::create_dir(dir.path().join(".ssh")).unwrap();
        fs::write(dir.path().join(".ssh/id_ed25519"), "private key\n").unwrap();
        git(dir.path(), &["add", ".ssh/id_ed25519"]);
        git(
            dir.path(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "credential",
            ],
        );
        let credential_commit = git(dir.path(), &["rev-parse", "HEAD"]).trim().to_owned();
        assert!(matches!(
            super::collect_commit(dir.path(), &credential_commit),
            Err(TreeManifestError::EscapingPath(path)) if path == ".ssh/id_ed25519"
        ));
    }

    #[test]
    fn exact_commit_rejects_over_limit_inventory_before_blob_capture() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["config", "core.hooksPath", "/dev/null"]);
        git(dir.path(), &["config", "commit.gpgsign", "false"]);
        for index in 0..=20_000 {
            let path = dir.path().join(format!("f{index:05}"));
            fs::write(path, []).unwrap();
        }
        git(dir.path(), &["add", "."]);
        git(
            dir.path(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "too many files",
            ],
        );
        let commit = git(dir.path(), &["rev-parse", "HEAD"]).trim().to_owned();
        assert!(matches!(
            super::collect_commit(dir.path(), &commit),
            Err(TreeManifestError::TooLarge)
        ));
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

    #[test]
    fn a_deleted_directory_records_each_tracked_file_as_deleted() {
        // Regression: a path under a removed directory failed the whole
        // snapshot as "escapes the worktree" instead of being a deletion.
        let dir = base_repo();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/a.txt"), "a\n").unwrap();
        git(dir.path(), &["add", "sub/a.txt"]);
        git(
            dir.path(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "sub",
            ],
        );
        fs::remove_dir_all(dir.path().join("sub")).unwrap();
        let base = git(dir.path(), &["rev-parse", "HEAD"]);
        let manifest = collect(dir.path(), base.trim()).unwrap();
        assert_eq!(manifest.entries.len(), 1);
        assert_eq!(manifest.entries[0].path, "sub/a.txt");
        assert_eq!(manifest.entries[0].mode, 0);
        assert_eq!(manifest.entries[0].contents, None);
    }

    #[test]
    fn captures_git_executable_mode_from_the_opened_file() {
        let dir = base_repo();
        if !crate::testenv::set_executable(&dir.path().join("tracked.txt")).unwrap() {
            return;
        }
        let base = git(dir.path(), &["rev-parse", "HEAD"]);
        let manifest = collect(dir.path(), base.trim()).unwrap();
        assert_eq!(manifest.entries.len(), 1);
        assert_eq!(manifest.entries[0].path, "tracked.txt");
        assert_eq!(manifest.entries[0].mode, 0o100755);
    }

    #[test]
    fn refuses_a_changed_symlink_that_resolves_outside_the_worktree() {
        let dir = base_repo();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), "secret").unwrap();
        if !crate::testenv::symlink_file(
            &outside.path().join("secret.txt"),
            &dir.path().join("escape"),
        )
        .unwrap()
        {
            return;
        }
        let base = git(dir.path(), &["rev-parse", "HEAD"]);
        assert!(matches!(
            collect(dir.path(), base.trim()),
            Err(TreeManifestError::EscapingPath(path)) if path == "escape"
        ));
    }

    #[test]
    fn refuses_symlink_chains_that_escape_or_resolve_to_protected_files() {
        let dir = base_repo();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret"), "dummy").unwrap();
        if !crate::testenv::symlink_file(
            &outside.path().join("secret"),
            &dir.path().join("first-hop"),
        )
        .unwrap()
        {
            return;
        }
        crate::testenv::symlink_file(Path::new("first-hop"), &dir.path().join("chain")).unwrap();
        let base = git(dir.path(), &["rev-parse", "HEAD"]);
        assert!(matches!(
            collect(dir.path(), base.trim()),
            Err(TreeManifestError::EscapingPath(path)) if path == "chain" || path == "first-hop"
        ));

        fs::remove_file(dir.path().join("chain")).unwrap();
        fs::remove_file(dir.path().join("first-hop")).unwrap();
        fs::create_dir(dir.path().join(".ssh")).unwrap();
        fs::write(dir.path().join(".ssh/id_ed25519"), "dummy key").unwrap();
        // Keep the target secret out of the changed-path listing so the
        // failure proves the tracked symlink itself is rejected.
        use std::io::Write as _;
        fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join(".git/info/exclude"))
            .unwrap()
            .write_all(b"\n.ssh/\n")
            .unwrap();
        crate::testenv::symlink_file(Path::new(".ssh/id_ed25519"), &dir.path().join("key-link"))
            .unwrap();
        git(dir.path(), &["add", "-f", "key-link"]);
        assert!(matches!(
            collect(dir.path(), base.trim()),
            Err(TreeManifestError::EscapingPath(path)) if path == "key-link"
        ));
    }

    #[test]
    fn refuses_non_utf8_symlink_targets_without_lossy_rewriting() {
        let dir = base_repo();
        if !crate::testenv::symlink_file_target_bytes(b"bad-\xff-target", &dir.path().join("link"))
            .unwrap()
        {
            return;
        }
        let base = git(dir.path(), &["rev-parse", "HEAD"]);
        assert!(matches!(
            collect(dir.path(), base.trim()),
            Err(TreeManifestError::UnsupportedSymlinkTarget)
        ));
    }

    #[test]
    fn protected_directory_children_match_case_insensitively() {
        // Regression: every other rule lowercases, but the `.cargo/credentials*`
        // and `.config/gh` children compared case-sensitively, so on a
        // case-insensitive filesystem `.config/GH/hosts.yml` shipped.
        for path in [
            ".cargo/credentials.toml",
            ".cargo/Credentials.toml",
            ".CARGO/CREDENTIALS",
            ".config/gh/hosts.yml",
            ".config/GH/hosts.yml",
            ".Config/Gh/hosts.yml",
        ] {
            assert!(super::is_protected_path(path), "{path}");
        }
        assert!(!super::is_protected_path(".cargo/config.toml"));
        assert!(!super::is_protected_path(".config/ghostty/config"));
    }

    #[test]
    fn entry_validator_refuses_absolute_and_parent_paths() {
        assert!(matches!(
            validate_relative("/tmp/escape"),
            Err(TreeManifestError::EscapingPath(_))
        ));
        assert!(matches!(
            validate_relative("../escape"),
            Err(TreeManifestError::EscapingPath(_))
        ));
        assert!(matches!(
            validate_relative("C:/escape"),
            Err(TreeManifestError::EscapingPath(_))
        ));
    }

    #[test]
    fn refuses_absolute_symlink_target_even_when_it_is_inside_checkout() {
        let dir = base_repo();
        let inside = dir.path().join("tracked.txt");
        assert!(matches!(
            validate_symlink_target(dir.path(), "link", inside.to_str().unwrap()),
            Err(TreeManifestError::EscapingPath(path)) if path == "link"
        ));
    }

    #[test]
    fn refuses_symlink_chains_that_resolve_inside_to_protected_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join(".ssh")).unwrap();
        fs::write(dir.path().join(".ssh/id_ed25519"), "dummy").unwrap();
        if !crate::testenv::symlink_file(Path::new(".ssh/id_ed25519"), &dir.path().join("hop"))
            .unwrap()
        {
            return;
        }
        let root = fs::canonicalize(dir.path()).unwrap();
        assert!(matches!(
            validate_symlink_target(&root, "link", "hop"),
            Err(TreeManifestError::EscapingPath(path)) if path == "link"
        ));
    }

    #[test]
    fn refuses_windows_separator_symlink_targets() {
        if !cfg!(unix) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        // On Unix a backslash is an ordinary filename byte, so this target can
        // exist inside the checkout while a Windows rebuild would traverse out.
        fs::write(dir.path().join("..\\..\\escape"), "fixture").unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        assert!(matches!(
            validate_symlink_target(&root, "link", "..\\..\\escape"),
            Err(TreeManifestError::EscapingPath(path)) if path == "link"
        ));
    }

    #[test]
    fn refuses_symlink_target_through_a_symlink_before_parent_dir() {
        let dir = base_repo();
        use std::io::Write as _;
        fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join(".git/info/exclude"))
            .unwrap()
            .write_all(b"\n.ssh/\n")
            .unwrap();
        fs::create_dir_all(dir.path().join(".ssh/subdir")).unwrap();
        fs::write(dir.path().join(".ssh/note"), "secret").unwrap();
        fs::write(dir.path().join("note"), "decoy").unwrap();
        if !crate::testenv::symlink_file(Path::new(".ssh/subdir"), &dir.path().join("hop")).unwrap()
        {
            return;
        }
        git(dir.path(), &["add", "hop", "note"]);
        git(
            dir.path(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "hop fixture",
            ],
        );
        let base = git(dir.path(), &["rev-parse", "HEAD"]);
        if !crate::testenv::symlink_file(Path::new("hop/../note"), &dir.path().join("link"))
            .unwrap()
        {
            return;
        }
        assert!(matches!(
            collect(dir.path(), base.trim()),
            Err(TreeManifestError::EscapingPath(path)) if path == "link"
        ));
    }

    #[test]
    fn rejects_protected_inputs_and_enforces_file_and_total_budgets() {
        let dir = base_repo();
        let base = git(dir.path(), &["rev-parse", "HEAD"]);
        fs::write(dir.path().join(".env"), "dummy secret").unwrap();
        assert!(matches!(
            collect(dir.path(), base.trim()),
            Err(TreeManifestError::EscapingPath(path)) if path == ".env"
        ));
        fs::remove_file(dir.path().join(".env")).unwrap();
        fs::write(dir.path().join("one"), "1234").unwrap();
        fs::write(dir.path().join("two"), "5678").unwrap();
        assert!(matches!(
            collect_with_limits(dir.path(), base.trim(), 3, 100),
            Err(TreeManifestError::TooLarge)
        ));
        assert!(matches!(
            collect_with_limits(dir.path(), base.trim(), 10, 7),
            Err(TreeManifestError::TooLarge)
        ));
    }
}
