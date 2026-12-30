//! Safely collect a worker's committed result into its worktree.
//!
//! The result is first fetched into a private ref. The checked-out branch is
//! moved only when the checkout is clean and the result is a descendant of
//! its recorded base. Git hooks are disabled for these operations.

use std::path::{Path, PathBuf};
use std::process::Output;
use std::{error::Error as StdError, fmt};

/// Maximum accepted inbound or outbound bundle size (512 MiB).
pub const MAX_BUNDLE_BYTES: u64 = 512 * 1024 * 1024;

/// Artifact media type for a locally staged git bundle.
pub const BUNDLE_MEDIA_TYPE: &str = "application/vnd.thegn.git-bundle";
/// Artifact media type for a result branch available from a git remote.
pub const BRANCH_MEDIA_TYPE: &str = "application/vnd.thegn.git-branch";

/// Where a worker's result can be fetched from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResultSource {
    /// A bundle file already present on this host.
    Bundle(PathBuf),
    /// A branch on a configured git remote. Only this branch is fetched.
    RemoteBranch { remote: String, branch: String },
}

/// Result metadata required to validate and collect a worker result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerResult {
    /// Stable provider worker identifier; used as a single ref component.
    pub worker_id: String,
    /// Commit from which the worker started.
    pub base_sha: String,
    /// Bundle or remote branch containing the result.
    pub source: ResultSource,
}

/// Why the fetched result was retained without changing the current branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitingReason {
    /// The worktree contains tracked, untracked, or staged changes.
    DirtyWorktree,
    /// The fetched result does not descend from the recorded base/current head.
    Diverged,
    /// The checked-out branch or HEAD changed while the result was fetched.
    HeadChanged,
}

/// Result of collecting a worker result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LandingOutcome {
    /// The current branch was fast-forwarded.
    FastForwarded { from: String, to: String },
    /// The result remains available in `ref_name` for a later collection.
    ResultWaiting {
        ref_name: String,
        reason: WaitingReason,
    },
}

/// A failed validation. If an object was fetched, it is retained under
/// `rejected_ref` so the result can be inspected without advancing a branch.
#[derive(Debug)]
pub struct LandingRejected {
    /// Stable validation category.
    pub reason: RejectionReason,
    /// Ref holding fetched rejected objects, when one could be created.
    pub rejected_ref: Option<String>,
}

impl fmt::Display for LandingRejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "worker result rejected ({})", self.reason)?;
        if let Some(ref_name) = &self.rejected_ref {
            write!(f, "; retained as {ref_name}")?;
        }
        Ok(())
    }
}

impl StdError for LandingRejected {}

/// Typed validation failure categories.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectionReason {
    /// Worker ID or source ref is invalid.
    InvalidRef,
    /// The bundle could not be verified or fetched.
    InvalidArtifact,
    /// The bundle does not declare the exact recorded base as its prerequisite.
    WrongBase,
    /// Artifact is larger than the configured hard ceiling.
    TooLarge,
    /// The recorded base is unavailable in the local object database.
    BaseMoved,
    /// The result failed to descend from the recorded base.
    NotDescendant,
    /// The checked-out repository is not on a branch.
    NoBranch,
}

impl fmt::Display for RejectionReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidRef => "invalid worker or source ref",
            Self::InvalidArtifact => "invalid bundle or fetch failed",
            Self::WrongBase => "bundle prerequisite does not match recorded base",
            Self::TooLarge => "artifact exceeds size ceiling",
            Self::BaseMoved => "recorded base is not available locally",
            Self::NotDescendant => "result does not descend from recorded base",
            Self::NoBranch => "worktree HEAD is detached or unborn",
        })
    }
}

/// Collect a provider-neutral result artifact after its URI has been staged
/// locally or resolved to a remote branch. Bundle artifact URIs are local
/// paths; branch artifact URIs use `<remote>#<branch>`.
pub fn land_artifact(
    worktree: &Path,
    worker_id: &str,
    base_sha: &str,
    artifact: &thegn_core::worker::ResultArtifact,
) -> Result<LandingOutcome, LandingRejected> {
    let source = match artifact.media_type.as_str() {
        BUNDLE_MEDIA_TYPE => ResultSource::Bundle(PathBuf::from(&artifact.uri)),
        BRANCH_MEDIA_TYPE => {
            let Some((remote, branch)) = artifact.uri.split_once('#') else {
                return Err(rejected(RejectionReason::InvalidRef, None));
            };
            ResultSource::RemoteBranch {
                remote: remote.to_owned(),
                branch: branch.to_owned(),
            }
        }
        _ => return Err(rejected(RejectionReason::InvalidArtifact, None)),
    };
    land_result(
        worktree,
        &WorkerResult {
            worker_id: worker_id.to_owned(),
            base_sha: base_sha.to_owned(),
            source,
        },
    )
}

/// Refuse to archive a worker that still has an uncollected result. With
/// `discard = true`, delete the worker result ref explicitly.
pub fn prepare_archive(worktree: &Path, worker_id: &str, discard: bool) -> anyhow::Result<()> {
    let result_ref =
        worker_ref(worker_id).ok_or_else(|| anyhow::anyhow!("invalid worker identifier"))?;
    let probe = git_output(worktree, &["show-ref", "--verify", "--quiet", &result_ref])?;
    if !probe.status.success() {
        anyhow::ensure!(
            probe.status.code() == Some(1),
            "could not inspect worker result ref"
        );
        return Ok(());
    }
    anyhow::ensure!(
        discard,
        "worker has an uncollected result in {result_ref}; collect it or pass --discard"
    );
    git_checked(worktree, &["update-ref", "-d", &result_ref])?;
    Ok(())
}

/// Build an outbound bundle containing `HEAD` and at most `depth` commits
/// reachable from it. Dirty worktrees are refused unless `committed_only` is
/// true; in that mode only committed state is included.
pub fn build_bundle(
    worktree: &Path,
    output: &Path,
    depth: usize,
    committed_only: bool,
) -> anyhow::Result<String> {
    anyhow::ensure!(depth > 0, "bundle depth must be greater than zero");
    if !committed_only {
        let status = git_output(
            worktree,
            &["status", "--porcelain", "--untracked-files=all"],
        )?;
        anyhow::ensure!(status.status.success(), "could not inspect worktree status");
        anyhow::ensure!(
            status.stdout.is_empty(),
            "refusing to bundle a dirty worktree"
        );
    }
    let base = git_text(worktree, &["rev-parse", "--verify", "HEAD"])?;
    let range = format!("--max-count={depth}");
    git_checked(
        worktree,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "bundle",
            "create",
            output.to_string_lossy().as_ref(),
            "HEAD",
            &range,
        ],
    )?;
    let size = std::fs::metadata(output)?.len();
    anyhow::ensure!(size <= MAX_BUNDLE_BYTES, "bundle exceeds size ceiling");
    Ok(base)
}

/// Fetch and collect a worker result. Validation failures never change the
/// checked-out branch; fetched objects are retained in a rejected ref.
pub fn land_result(
    worktree: &Path,
    result: &WorkerResult,
) -> Result<LandingOutcome, LandingRejected> {
    let worker_ref =
        worker_ref(&result.worker_id).ok_or_else(|| rejected(RejectionReason::InvalidRef, None))?;
    if !valid_oid(&result.base_sha) {
        return Err(rejected(RejectionReason::InvalidRef, None));
    }
    match git_output(worktree, &["show-ref", "--verify", "--quiet", &worker_ref]) {
        Ok(output) if output.status.success() => {
            return Err(rejected(RejectionReason::InvalidRef, Some(worker_ref)));
        }
        Ok(output) if output.status.code() == Some(1) => {}
        _ => return Err(rejected(RejectionReason::InvalidArtifact, None)),
    }
    let branch = git_text(worktree, &["symbolic-ref", "--short", "-q", "HEAD"])
        .map_err(|_| rejected(RejectionReason::NoBranch, None))?;
    let initial_head = git_text(worktree, &["rev-parse", "--verify", "HEAD"])
        .map_err(|_| rejected(RejectionReason::NoBranch, None))?;
    git_checked(
        worktree,
        &["cat-file", "-e", &format!("{}^{{commit}}", result.base_sha)],
    )
    .map_err(|_| rejected(RejectionReason::BaseMoved, None))?;

    let bundle = match &result.source {
        ResultSource::Bundle(path) => {
            let size = std::fs::metadata(path)
                .map_err(|_| rejected(RejectionReason::InvalidArtifact, None))?
                .len();
            if size > MAX_BUNDLE_BYTES {
                return Err(rejected(RejectionReason::TooLarge, None));
            }
            Some(path.clone())
        }
        ResultSource::RemoteBranch { remote, branch } => {
            if !valid_remote(remote) || !valid_branch(worktree, branch) {
                return Err(rejected(RejectionReason::InvalidRef, None));
            }
            None
        }
    };

    if let Some(path) = &bundle {
        let verify = git_output(
            worktree,
            &["bundle", "verify", path.to_string_lossy().as_ref()],
        )
        .map_err(|_| rejected(RejectionReason::InvalidArtifact, None))?;
        if !verify.status.success() {
            return Err(rejected(RejectionReason::InvalidArtifact, None));
        }
        let verify_output = format!(
            "{}{}",
            String::from_utf8_lossy(&verify.stdout),
            String::from_utf8_lossy(&verify.stderr)
        );
        if !bundle_prerequisites_match(&verify_output, &result.base_sha) {
            return Err(rejected(RejectionReason::WrongBase, None));
        }
    }

    let fetched_ref = worker_ref.clone();
    let fetch = match (&result.source, bundle.as_ref()) {
        (ResultSource::Bundle(_), Some(path)) => git_output(
            worktree,
            &[
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "fetch.fsckObjects=true",
                "fetch",
                "--no-tags",
                "--no-write-fetch-head",
                path.to_string_lossy().as_ref(),
                &format!("+HEAD:{fetched_ref}"),
            ],
        ),
        (ResultSource::RemoteBranch { remote, branch }, None) => git_output(
            worktree,
            &[
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "fetch.fsckObjects=true",
                "fetch",
                "--no-tags",
                "--no-write-fetch-head",
                remote,
                &format!("+refs/heads/{branch}:{fetched_ref}"),
            ],
        ),
        _ => return Err(rejected(RejectionReason::InvalidArtifact, None)),
    }
    .map_err(|_| rejected(RejectionReason::InvalidArtifact, None))?;
    if !fetch.status.success() {
        return Err(rejected(RejectionReason::InvalidArtifact, None));
    }

    let fetched = git_text(worktree, &["rev-parse", "--verify", "-q", &fetched_ref])
        .map_err(|_| rejected(RejectionReason::InvalidArtifact, None))?;
    if thegn_core::util::git_is_ancestor(worktree, &result.base_sha, &fetched) != Some(true) {
        return Err(reject_with_ref(
            worktree,
            &fetched_ref,
            RejectionReason::NotDescendant,
        ));
    }

    let status = git_output(
        worktree,
        &["status", "--porcelain", "--untracked-files=all"],
    )
    .map_err(|_| reject_with_ref(worktree, &fetched_ref, RejectionReason::InvalidArtifact))?;
    if !status.status.success() {
        return Err(reject_with_ref(
            worktree,
            &fetched_ref,
            RejectionReason::InvalidArtifact,
        ));
    }
    if !status.stdout.is_empty() {
        return Ok(LandingOutcome::ResultWaiting {
            ref_name: fetched_ref,
            reason: WaitingReason::DirtyWorktree,
        });
    }
    let current_branch = git_text(worktree, &["symbolic-ref", "--short", "-q", "HEAD"])
        .map_err(|_| reject_with_ref(worktree, &fetched_ref, RejectionReason::NoBranch))?;
    let current_head = git_text(worktree, &["rev-parse", "--verify", "HEAD"])
        .map_err(|_| reject_with_ref(worktree, &fetched_ref, RejectionReason::NoBranch))?;
    if current_branch != branch || !current_head.eq_ignore_ascii_case(&initial_head) {
        return Ok(LandingOutcome::ResultWaiting {
            ref_name: fetched_ref,
            reason: WaitingReason::HeadChanged,
        });
    }
    if thegn_core::util::git_is_ancestor(worktree, &current_head, &fetched) != Some(true) {
        return Ok(LandingOutcome::ResultWaiting {
            ref_name: fetched_ref,
            reason: WaitingReason::Diverged,
        });
    }
    if git_checked(
        worktree,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "merge",
            "--ff-only",
            "-q",
            &fetched_ref,
        ],
    )
    .is_err()
    {
        return Ok(LandingOutcome::ResultWaiting {
            ref_name: fetched_ref,
            reason: WaitingReason::DirtyWorktree,
        });
    }
    if let Err(error) = git_checked(worktree, &["update-ref", "-d", &fetched_ref]) {
        tracing::warn!(target: "thegn::worker", %error, ref_name = %fetched_ref, "could not remove collected worker ref");
    }
    Ok(LandingOutcome::FastForwarded {
        from: current_head,
        to: fetched,
    })
}

pub(crate) fn worker_ref(id: &str) -> Option<String> {
    (!id.is_empty()
        && id.len() <= 100
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'))
    .then(|| format!("refs/thegn/workers/{id}"))
}

fn valid_oid(oid: &str) -> bool {
    (oid.len() == 40 || oid.len() == 64) && oid.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn valid_remote(remote: &str) -> bool {
    !remote.is_empty()
        && !remote.starts_with('-')
        && !remote.bytes().any(|b| b.is_ascii_whitespace())
}

fn valid_branch(worktree: &Path, branch: &str) -> bool {
    !branch.starts_with('-')
        && git_checked(worktree, &["check-ref-format", "--branch", branch]).is_ok()
}

fn bundle_prerequisites_match(output: &str, expected: &str) -> bool {
    // Git words this section as "prerequisite commits:" or, in current
    // releases, "The bundle requires this ref:" / "requires these N refs:".
    let Some(after) = output.lines().position(|line| {
        line.contains("prerequisite commits:")
            || line.starts_with("The bundle requires this ref")
            || line.starts_with("The bundle requires these")
    }) else {
        return false;
    };
    let prerequisites: Vec<&str> = output
        .lines()
        .skip(after + 1)
        .take_while(|line| !line.trim().starts_with("The bundle"))
        .filter_map(|line| line.split_whitespace().next())
        .filter(|oid| valid_oid(oid))
        .collect();
    prerequisites.len() == 1 && prerequisites[0].eq_ignore_ascii_case(expected)
}

fn rejected(reason: RejectionReason, rejected_ref: Option<String>) -> LandingRejected {
    LandingRejected {
        reason,
        rejected_ref,
    }
}

fn reject_with_ref(worktree: &Path, fetched_ref: &str, reason: RejectionReason) -> LandingRejected {
    let id = fetched_ref.rsplit('/').next().unwrap_or_default();
    let rejected_ref = format!("refs/thegn/workers-rejected/{id}");
    let moved = git_checked(worktree, &["update-ref", &rejected_ref, fetched_ref]).is_ok();
    if moved && let Err(error) = git_checked(worktree, &["update-ref", "-d", fetched_ref]) {
        tracing::warn!(target: "thegn::worker", %error, ref_name = %fetched_ref, "could not remove rejected worker ref");
    }
    rejected(reason, moved.then_some(rejected_ref))
}

fn git_output(dir: &Path, args: &[&str]) -> anyhow::Result<Output> {
    Ok(thegn_core::util::git_cmd(dir).args(args).output()?)
}

fn git_checked(dir: &Path, args: &[&str]) -> anyhow::Result<Output> {
    let out = git_output(dir, args)?;
    anyhow::ensure!(
        out.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(out)
}

fn git_text(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let out = git_checked(dir, args)?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn command(dir: &Path, args: &[&str]) -> String {
        let output = thegn_core::util::git_cmd(dir).args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn commit(dir: &Path, name: &str, contents: &str) -> String {
        fs::write(dir.join(name), contents).unwrap();
        command(dir, &["add", name]);
        command(
            dir,
            &[
                "-c",
                "user.name=Worker Test",
                "-c",
                "user.email=worker@example.test",
                "commit",
                "-m",
                name,
            ],
        );
        command(dir, &["rev-parse", "HEAD"])
    }

    fn repos() -> (tempfile::TempDir, PathBuf, PathBuf, String) {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        fs::create_dir(&source).unwrap();
        command(&source, &["init", "-b", "main"]);
        let base = commit(&source, "base.txt", "base\n");
        let target = root.path().join("target");
        let cloned = thegn_core::util::git_cmd(&source)
            .args(["clone", "--quiet"])
            .arg(&source)
            .arg(&target)
            .output()
            .unwrap();
        assert!(
            cloned.status.success(),
            "{}",
            String::from_utf8_lossy(&cloned.stderr)
        );
        (root, source, target, base)
    }

    fn bundle(source: &Path, path: &Path, base: &str) {
        let output = thegn_core::util::git_cmd(source)
            .args(["bundle", "create"])
            .arg(path)
            .args(["HEAD"])
            .arg(format!("^{base}"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn verified_bundle_fast_forwards_worktree_branch() {
        let (root, source, target, base) = repos();
        commit(&source, "result.txt", "result\n");
        let bundle_path = root.path().join("result.bundle");
        bundle(&source, &bundle_path, &base);

        let outcome = land_artifact(
            &target,
            "worker-1",
            &base,
            &thegn_core::worker::ResultArtifact {
                name: "result.bundle".into(),
                media_type: BUNDLE_MEDIA_TYPE.into(),
                uri: bundle_path.to_string_lossy().into_owned(),
            },
        )
        .unwrap();
        assert!(matches!(outcome, LandingOutcome::FastForwarded { .. }));
        assert!(target.join("result.txt").exists());
    }

    #[test]
    fn dirty_worktree_keeps_fetched_result_waiting() {
        let (root, source, target, base) = repos();
        commit(&source, "result.txt", "result\n");
        let bundle_path = root.path().join("result.bundle");
        bundle(&source, &bundle_path, &base);
        fs::write(target.join("untracked.txt"), "keep me\n").unwrap();

        let outcome = land_result(
            &target,
            &WorkerResult {
                worker_id: "worker-2".into(),
                base_sha: base.clone(),
                source: ResultSource::Bundle(bundle_path),
            },
        )
        .unwrap();
        let LandingOutcome::ResultWaiting { ref_name, reason } = outcome else {
            panic!("expected waiting result");
        };
        assert_eq!(reason, WaitingReason::DirtyWorktree);
        assert_eq!(command(&target, &["rev-parse", "HEAD"]), base);
        assert!(git_checked(&target, &["show-ref", "--verify", &ref_name]).is_ok());
        assert!(prepare_archive(&target, "worker-2", false).is_err());
        prepare_archive(&target, "worker-2", true).unwrap();
        assert!(
            git_output(&target, &["show-ref", "--verify", "--quiet", &ref_name])
                .unwrap()
                .status
                .code()
                == Some(1)
        );
    }

    #[test]
    fn bundle_with_wrong_recorded_prerequisite_is_rejected() {
        let (root, source, target, base) = repos();
        let other = commit(&source, "other.txt", "other\n");
        commit(&source, "result.txt", "result\n");
        let bundle_path = root.path().join("result.bundle");
        bundle(&source, &bundle_path, &other);
        let fetched = thegn_core::util::git_cmd(&target)
            .args(["fetch", "--quiet", "origin", "main"])
            .status()
            .unwrap();
        assert!(fetched.success());

        let error = land_result(
            &target,
            &WorkerResult {
                worker_id: "worker-3".into(),
                base_sha: base,
                source: ResultSource::Bundle(bundle_path),
            },
        )
        .unwrap_err();
        assert_eq!(error.reason, RejectionReason::WrongBase);
    }
}
