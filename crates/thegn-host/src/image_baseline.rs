//! Bounded read of the image version committed at a worktree's current HEAD.
//!
//! This is the repository boundary for image comparison. Call it from a
//! preview worker, never from the event loop. It resolves the worktree's HEAD
//! once, accepts only a regular blob at the exact literal relative path in that
//! commit, then captures only that blob with a strict byte and time budget.
//! No checkout or index operation is performed.

use std::path::{Component, Path};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

/// Maximum compressed image data retained from a committed baseline.
pub(crate) const MAX_BASELINE_BYTES: usize = 32 * 1024 * 1024;
const GIT_DEADLINE: Duration = Duration::from_secs(3);
const MIN_GIT_NO_LAZY_FETCH_VERSION: (u64, u64) = (2, 45);
/// Room for an `ls-tree -z` record's mode, type, SHA-256 object id and
/// separators around the path, with margin.
const LS_TREE_RECORD_OVERHEAD: usize = 256;

/// A committed image version, pinned to both its commit and blob identities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImageBaseline {
    pub(crate) commit: String,
    pub(crate) blob: String,
    pub(crate) bytes: Vec<u8>,
}

/// Read the exact committed file from this worktree's current HEAD.
///
/// The caller supplies the already-authorized worktree root and a UI-originated
/// relative path. The function is synchronous because it is intended to run
/// inside the bounded preview worker. An absent path returns `Ok(None)`, which
/// lets the UI explicitly identify an added image.
pub(crate) fn read_head_image(
    worktree: &Path,
    relative_path: &str,
    cancel: &AtomicBool,
) -> Result<Option<ImageBaseline>, String> {
    validate_relative_path(relative_path)?;
    if thegn_core::preview::route_for(Path::new(relative_path), &[])
        != thegn_core::preview::PreviewRoute::Image
    {
        return Err("comparison is available only for image paths".into());
    }
    let authorized_root = worktree
        .canonicalize()
        .map_err(|_| "authorized worktree is unavailable")?;
    let discovered_root = git_capture(worktree, &["rev-parse", "--show-toplevel"], 4096, cancel)?;
    let discovered_root = crate::platform::path_from_git_bytes(trim_line_bytes(&discovered_root)?)
        .map_err(|_| "Git returned invalid metadata")?
        .canonicalize()
        .map_err(|_| "Git returned an invalid worktree root")?;
    if discovered_root != authorized_root {
        return Err("Git resolved a repository outside the authorized worktree".into());
    }
    // `GIT_NO_LAZY_FETCH` was introduced in Git 2.45. Older Git versions ignore
    // it, so refuse object resolution there rather than risk fetching a missing
    // promisor object while reading the committed baseline.
    if !supports_no_lazy_fetch(worktree, cancel)? {
        return Err("committed image lookup requires Git 2.45 or newer".into());
    }
    let commit = git_capture(
        worktree,
        &["rev-parse", "--verify", "HEAD^{commit}"],
        256,
        cancel,
    )?;
    let commit = trim_line(&commit)?;
    validate_oid(commit)?;

    // One `-z` record: `<mode> <type> <oid>\t<path>\0`. Size the cap from
    // the path so any legal path fits (a fixed cap refused long paths).
    let tree = git_capture(
        worktree,
        &["ls-tree", "-z", "--full-tree", commit, "--", relative_path],
        relative_path.len().saturating_add(LS_TREE_RECORD_OVERHEAD),
        cancel,
    )?;
    let Some(blob) = exact_regular_blob(&tree, relative_path)? else {
        return Ok(None);
    };

    let bytes = git_capture(
        worktree,
        &["cat-file", "blob", blob],
        MAX_BASELINE_BYTES + 1,
        cancel,
    )?;
    if bytes.len() > MAX_BASELINE_BYTES {
        return Err("committed image exceeds the 32 MiB comparison limit".into());
    }
    Ok(Some(ImageBaseline {
        commit: commit.to_owned(),
        blob: blob.to_owned(),
        bytes,
    }))
}

fn supports_no_lazy_fetch(worktree: &Path, cancel: &AtomicBool) -> Result<bool, String> {
    let version = git_capture(worktree, &["--version"], 128, cancel)?;
    let version = trim_line(&version)?;
    let Some(version) = version.split_ascii_whitespace().nth(2) else {
        return Err("Git returned an invalid version".into());
    };
    let mut components = version.split('.');
    let Some(major) = components.next().and_then(|part| part.parse::<u64>().ok()) else {
        return Err("Git returned an invalid version".into());
    };
    let Some(minor) = components.next().and_then(|part| part.parse::<u64>().ok()) else {
        return Err("Git returned an invalid version".into());
    };
    Ok((major, minor) >= MIN_GIT_NO_LAZY_FETCH_VERSION)
}

fn validate_relative_path(path: &str) -> Result<(), String> {
    let parsed = Path::new(path);
    // `Path::components` silently folds `a/./b` and `a//b` into `a/b`, so
    // check the literal segments too: Git records only the folded spelling,
    // and an unfolded one would be misreported as an added image. An empty
    // segment also catches a trailing separator.
    if path.is_empty()
        || path
            .split(std::path::is_separator)
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
        || parsed.is_absolute()
        || parsed
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err("image comparison requires a normalized relative path".into());
    }
    Ok(())
}

fn git_capture(
    worktree: &Path,
    args: &[&str],
    cap: usize,
    cancel: &AtomicBool,
) -> Result<Vec<u8>, String> {
    let mut command = thegn_core::util::git_cmd(worktree);
    // Git 2.45 and newer honor this guard on object lookups.
    command
        .env("GIT_NO_LAZY_FETCH", "1")
        .args(["--no-pager", "--no-replace-objects", "--literal-pathspecs"])
        .args(args);
    crate::preview_jobs::bounded_capture(&mut command, cancel, GIT_DEADLINE, cap)
        .map_err(|error| capture_error_message(args.first().copied().unwrap_or_default(), error))
}

fn capture_error_message(subcommand: &str, error: crate::preview_jobs::CaptureError) -> String {
    match error {
        crate::preview_jobs::CaptureError::Capped(_) if subcommand == "cat-file" => {
            "committed image exceeds the 32 MiB comparison limit".to_string()
        }
        // Never `{error:?}`: `Capped` carries the captured stdout.
        crate::preview_jobs::CaptureError::Capped(_) => {
            format!("committed image lookup failed: git {subcommand} output exceeded its limit")
        }
        crate::preview_jobs::CaptureError::Spawn(error) => {
            format!("committed image lookup failed: could not run git: {error}")
        }
        crate::preview_jobs::CaptureError::Cancelled => {
            "committed image lookup failed: cancelled".to_string()
        }
        crate::preview_jobs::CaptureError::Timeout => {
            "committed image lookup failed: git timed out".to_string()
        }
        crate::preview_jobs::CaptureError::Failed => {
            format!("committed image lookup failed: git {subcommand} failed")
        }
    }
}

fn trim_line_bytes(bytes: &[u8]) -> Result<&[u8], String> {
    bytes
        .strip_suffix(b"\n")
        .ok_or_else(|| "Git returned invalid metadata".into())
}

fn trim_line(bytes: &[u8]) -> Result<&str, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "Git returned invalid metadata")?;
    Ok(text.trim_end_matches(['\r', '\n']))
}

fn validate_oid(oid: &str) -> Result<(), String> {
    if (oid.len() != 40 && oid.len() != 64) || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Git returned an invalid object id".into());
    }
    Ok(())
}

fn exact_regular_blob<'a>(tree: &'a [u8], path: &str) -> Result<Option<&'a str>, String> {
    let Some(record) = tree.strip_suffix(&[0]) else {
        if tree.is_empty() {
            return Ok(None);
        }
        return Err("Git returned malformed path metadata".into());
    };
    let Some(tab) = record.iter().position(|b| *b == b'\t') else {
        return Err("Git returned malformed path metadata".into());
    };
    let (metadata, recorded_path) = (&record[..tab], &record[tab + 1..]);
    if recorded_path != path.as_bytes() {
        return Ok(None);
    }
    let metadata = std::str::from_utf8(metadata).map_err(|_| "Git returned invalid metadata")?;
    let mut fields = metadata.split_ascii_whitespace();
    let mode = fields.next().unwrap_or_default();
    let kind = fields.next().unwrap_or_default();
    let oid = fields.next().unwrap_or_default();
    if fields.next().is_some() || kind != "blob" || !matches!(mode, "100644" | "100755") {
        return Ok(None);
    }
    validate_oid(oid)?;
    Ok(Some(oid))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::Stdio;

    struct Repo(tempfile::TempDir);

    impl Repo {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            git(root.path(), &["init", "-q"]);
            git(
                root.path(),
                &["config", "user.email", "test@example.invalid"],
            );
            git(root.path(), &["config", "user.name", "Test"]);
            Self(root)
        }

        fn put(&self, path: &str, bytes: &[u8]) {
            let target = self.0.path().join(path);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(target, bytes).unwrap();
        }

        fn commit(&self) {
            git(self.0.path(), &["add", "."]);
            git(self.0.path(), &["commit", "-qm", "image"]);
        }

        fn root(&self) -> &Path {
            self.0.path()
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture runs git in a private temp repository"
    )]
    fn git(repo: &Path, args: &[&str]) {
        let status = thegn_core::util::git_cmd(repo).args(args).status().unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture runs git in a private temp repository"
    )]
    fn git_output(repo: &Path, args: &[&str]) -> Vec<u8> {
        let output = thegn_core::util::git_cmd(repo).args(args).output().unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture runs git in a private temp repository"
    )]
    fn git_with_input(repo: &Path, args: &[&str], input: &[u8]) -> Vec<u8> {
        let mut child = thegn_core::util::git_cmd(repo)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    #[test]
    fn resolves_and_reads_only_the_committed_blob() {
        let repo = Repo::new();
        repo.put("img.png", b"committed image");
        repo.commit();
        repo.put("img.png", b"worktree image");

        let baseline = read_head_image(repo.root(), "img.png", &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        assert_eq!(baseline.bytes, b"committed image");
        assert_eq!(baseline.blob.len(), 40);
        assert_eq!(baseline.commit.len(), 40);
    }

    #[test]
    fn added_or_non_repository_paths_have_no_baseline() {
        let repo = Repo::new();
        repo.put("other.png", b"committed");
        repo.commit();
        assert_eq!(
            read_head_image(repo.root(), "new.png", &AtomicBool::new(false)).unwrap(),
            None
        );
        assert!(
            read_head_image(
                repo.root().parent().unwrap(),
                "new.png",
                &AtomicBool::new(false)
            )
            .is_err()
        );
    }

    #[test]
    fn nested_directory_cannot_fall_back_to_an_enclosing_checkout() {
        let repo = Repo::new();
        repo.put("nested/img.png", b"image");
        repo.commit();
        let nested = repo.root().join("nested");
        assert!(read_head_image(&nested, "img.png", &AtomicBool::new(false)).is_err());
    }

    #[test]
    fn repository_without_history_reports_unavailable_baseline() {
        let repo = Repo::new();
        assert!(
            read_head_image(repo.root(), "img.png", &AtomicBool::new(false))
                .unwrap_err()
                .contains("committed image lookup failed")
        );
    }

    #[test]
    fn renamed_path_is_absent_at_old_name_and_present_at_new_name() {
        let repo = Repo::new();
        repo.put("before.png", b"image");
        repo.commit();
        std::fs::rename(
            repo.root().join("before.png"),
            repo.root().join("after.png"),
        )
        .unwrap();
        git(repo.0.path(), &["add", "-A"]);
        git(repo.0.path(), &["commit", "-qm", "rename"]);

        assert_eq!(
            read_head_image(repo.root(), "before.png", &AtomicBool::new(false)).unwrap(),
            None
        );
        assert!(
            read_head_image(repo.root(), "after.png", &AtomicBool::new(false))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn another_call_after_head_changes_refreshes_the_pinned_baseline() {
        let repo = Repo::new();
        repo.put("img.png", b"first");
        repo.commit();
        let first = read_head_image(repo.root(), "img.png", &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        repo.put("img.png", b"second");
        repo.commit();
        let refreshed = read_head_image(repo.root(), "img.png", &AtomicBool::new(false))
            .unwrap()
            .unwrap();

        assert_ne!(first.commit, refreshed.commit);
        assert_eq!(first.bytes, b"first");
        assert_eq!(refreshed.bytes, b"second");
    }

    #[test]
    fn identical_filenames_resolve_against_each_worktrees_head() {
        let left = Repo::new();
        left.put("img.png", b"left");
        left.commit();
        let right = Repo::new();
        right.put("img.png", b"right");
        right.commit();

        let left = read_head_image(left.root(), "img.png", &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        let right = read_head_image(right.root(), "img.png", &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        assert_ne!(left.commit, right.commit);
        assert_ne!(left.blob, right.blob);
        assert_eq!(left.bytes, b"left");
        assert_eq!(right.bytes, b"right");
    }

    #[test]
    fn identical_paths_in_linked_worktrees_use_each_worktree_head() {
        let repo = Repo::new();
        repo.put("img.png", b"main image");
        repo.commit();
        let linked = tempfile::tempdir().unwrap();
        git(
            repo.0.path(),
            &[
                "worktree",
                "add",
                "-b",
                "linked-image-test",
                linked.path().to_str().unwrap(),
                "HEAD",
            ],
        );
        let main = read_head_image(repo.root(), "img.png", &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        std::fs::write(linked.path().join("img.png"), b"linked image").unwrap();
        git(linked.path(), &["add", "img.png"]);
        git(linked.path(), &["commit", "-qm", "linked image"]);
        let linked_head = read_head_image(linked.path(), "img.png", &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        assert_ne!(main.commit, linked_head.commit);
        assert_ne!(main.blob, linked_head.blob);
        assert_eq!(main.bytes, b"main image");
        assert_eq!(linked_head.bytes, b"linked image");
    }

    #[test]
    fn path_and_tree_parser_reject_unsafe_or_non_regular_entries() {
        assert!(validate_relative_path("../outside.png").is_err());
        assert!(validate_relative_path("/outside.png").is_err());
        assert!(validate_relative_path("image.png/").is_err());
        if cfg!(windows) {
            assert!(validate_relative_path("image.png\\").is_err());
        }
        assert!(read_head_image(Path::new("."), "notes.txt", &AtomicBool::new(false)).is_err());
        assert_eq!(
            exact_regular_blob(
                b"120000 blob 0123456789012345678901234567890123456789\ta\0",
                "a"
            )
            .unwrap(),
            None
        );
        assert_eq!(
            exact_regular_blob(
                b"100644 blob 0123456789012345678901234567890123456789\tab\0",
                "a"
            )
            .unwrap(),
            None
        );
    }

    /// `Path::components` folds `.` and empty segments, so these spellings
    /// passed validation and then missed Git's recorded path, reporting a
    /// committed image as newly added instead of refusing the request.
    #[test]
    fn unnormalized_relative_paths_are_refused_not_reported_as_added() {
        for path in ["a/./img.png", "a//img.png", "a/.", "a/b/./img.png"] {
            assert!(validate_relative_path(path).is_err(), "{path}");
        }
        assert!(validate_relative_path("a/img.png").is_ok());
        assert!(validate_relative_path("a.b/.img.png").is_ok());

        let repo = Repo::new();
        repo.put("a/img.png", b"committed image");
        repo.commit();
        assert!(
            read_head_image(repo.root(), "a/./img.png", &AtomicBool::new(false))
                .unwrap_err()
                .contains("normalized relative path")
        );
        assert!(
            read_head_image(repo.root(), "a/img.png", &AtomicBool::new(false))
                .unwrap()
                .is_some()
        );
    }

    /// A legal repository path longer than the old fixed 1 KiB `ls-tree`
    /// cap (six 200-byte components) must still resolve its baseline, and a
    /// capped metadata read must not dump the captured bytes into the error.
    #[test]
    fn long_relative_paths_resolve_their_committed_blob() {
        let repo = Repo::new();
        let dir = "d".repeat(200);
        let path = format!("{dir}/{dir}/{dir}/{dir}/{dir}/{dir}/img.png");
        assert!(path.len() > 1024);
        let blob = String::from_utf8(git_with_input(
            repo.root(),
            &["hash-object", "-w", "--stdin"],
            b"deep image",
        ))
        .unwrap();
        let blob = blob.trim();
        let mut tree = String::from_utf8(git_with_input(
            repo.root(),
            &["mktree"],
            format!("100644 blob {blob}\timg.png\n").as_bytes(),
        ))
        .unwrap();
        let mut tree_oid = tree.trim().to_owned();
        for _ in 0..6 {
            tree = String::from_utf8(git_with_input(
                repo.root(),
                &["mktree"],
                format!("040000 tree {tree_oid}\t{dir}\n").as_bytes(),
            ))
            .unwrap();
            tree_oid = tree.trim().to_owned();
        }
        let commit = String::from_utf8(git_output(
            repo.root(),
            &["commit-tree", &tree_oid, "-m", "long image path"],
        ))
        .unwrap();
        git_output(repo.root(), &["update-ref", "HEAD", commit.trim()]);
        let baseline = read_head_image(repo.root(), &path, &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        assert_eq!(baseline.bytes, b"deep image");
    }

    #[cfg(unix)]
    #[test]
    fn missing_promisor_blob_is_not_fetched_for_a_baseline() {
        let source = Repo::new();
        source.put("img.png", b"promised image");
        source.commit();
        git(source.root(), &["config", "uploadpack.allowFilter", "true"]);

        let clone_root = tempfile::tempdir().unwrap();
        let clone_path = clone_root.path().join("partial");
        let source_path = source.root().to_str().unwrap();
        let source_url = format!("file://{source_path}");
        let clone_path_str = clone_path.to_str().unwrap();
        git(
            source.root(),
            &[
                "clone",
                "--filter=blob:none",
                "--no-checkout",
                &source_url,
                clone_path_str,
            ],
        );
        let blob =
            String::from_utf8(git_output(&clone_path, &["rev-parse", "HEAD:img.png"])).unwrap();
        let blob = blob.trim();
        let pack_dir = clone_path.join(".git/objects/pack");
        assert!(
            std::fs::read_dir(&pack_dir).unwrap().any(|entry| {
                entry
                    .unwrap()
                    .path()
                    .extension()
                    .and_then(|ext| ext.to_str())
                    == Some("promisor")
            }),
            "clone must retain promisor-pack metadata"
        );
        let local_objects = String::from_utf8(git_output(
            &clone_path,
            &[
                "cat-file",
                "--batch-all-objects",
                "--batch-check=%(objectname)",
            ],
        ))
        .unwrap();
        assert!(
            !local_objects.lines().any(|oid| oid == blob),
            "the partial clone must start without the promised image blob"
        );
        let fetch_marker = clone_root.path().join("fetch-attempted");
        let fetch_helper = clone_root.path().join("fetch-helper.sh");
        std::fs::write(
            &fetch_helper,
            format!(
                "#!/bin/sh\nprintf attempted > '{}'\nexit 1\n",
                fetch_marker.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&fetch_helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        git_output(&clone_path, &["config", "protocol.ext.allow", "always"]);
        let fetch_helper_url = format!("ext::{}", fetch_helper.display());
        git_output(
            &clone_path,
            &["remote", "set-url", "origin", &fetch_helper_url],
        );

        let result = read_head_image(&clone_path, "img.png", &AtomicBool::new(false));
        assert!(result.is_err(), "missing promisor blob must not be fetched");
        assert!(!fetch_marker.exists(), "Git attempted the promisor remote");
        let local_objects = String::from_utf8(git_output(
            &clone_path,
            &[
                "cat-file",
                "--batch-all-objects",
                "--batch-check=%(objectname)",
            ],
        ))
        .unwrap();
        assert!(
            !local_objects.lines().any(|oid| oid == blob),
            "the missing promisor blob appeared in the local object database"
        );
    }

    #[test]
    fn capped_metadata_errors_do_not_echo_captured_bytes() {
        let message = capture_error_message(
            "ls-tree",
            crate::preview_jobs::CaptureError::Capped(vec![b'x'; 4096]),
        );
        assert!(message.contains("committed image lookup failed"));
        assert!(message.len() < 128, "{message}");
    }

    #[test]
    fn repository_root_may_contain_non_utf8_bytes() {
        let parent = tempfile::tempdir().unwrap();
        let Some(root) = crate::platform::non_utf8_root_for_test(parent.path()) else {
            return;
        };
        git(&root, &["init", "-q"]);
        git(&root, &["config", "user.email", "test@example.invalid"]);
        git(&root, &["config", "user.name", "Test"]);
        std::fs::write(root.join("image.png"), b"image").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "image"]);

        let baseline = read_head_image(&root, "image.png", &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        assert_eq!(baseline.bytes, b"image");
    }

    #[test]
    fn baseline_bytes_are_capped() {
        let repo = Repo::new();
        repo.put("boundary.png", &vec![1; MAX_BASELINE_BYTES]);
        repo.commit();
        assert_eq!(
            read_head_image(repo.root(), "boundary.png", &AtomicBool::new(false))
                .unwrap()
                .unwrap()
                .bytes
                .len(),
            MAX_BASELINE_BYTES
        );
        repo.put("large.png", &vec![1; MAX_BASELINE_BYTES + 1]);
        git(repo.0.path(), &["add", "large.png"]);
        git(repo.0.path(), &["commit", "-qm", "oversized image"]);
        assert!(
            read_head_image(repo.root(), "large.png", &AtomicBool::new(false))
                .unwrap_err()
                .contains("32 MiB")
        );
    }
}
