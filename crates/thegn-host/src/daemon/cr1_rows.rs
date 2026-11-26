//! CR1 git rows that expose the TUI's unstage and rollback operations.

use std::path::Path;

use thegn_core::remote::GitLoc;
use thegn_svc::control::{
    ControlError, ControlResult, GitDiscardReply, GitDiscardReq, GitDiscardSkipped,
    GitUnstageReply, GitUnstageReq,
};
use thegn_svc::git::{CliGit, StageOps};

use super::native_rows::{require_absolute, reserve_git_mutation, spawn_git_mutation};
use super::service::DaemonService;

fn check_path(path: &str) -> ControlResult<()> {
    let path_ref = Path::new(path);
    if path.is_empty()
        || path_ref.is_absolute()
        || path_ref.components().any(|component| match component {
            std::path::Component::ParentDir | std::path::Component::Prefix(_) => true,
            // git's own metadata is never a reviewable worktree file.
            std::path::Component::Normal(name) => name.eq_ignore_ascii_case(".git"),
            _ => false,
        })
        || path.chars().any(char::is_control)
    {
        return Err(ControlError::InvalidArgument(
            "git path must be a relative path inside the worktree".into(),
        ));
    }
    Ok(())
}

/// Why `rel` must not be discarded through a symlink, or `None` when every
/// existing component of `worktree/rel` is a real file or directory. `git
/// hash-object` and the restore commands would otherwise act on whatever a
/// link points at, which can be outside the worktree. The walk stops at the
/// first missing component (a deleted file has nothing to follow).
fn symlink_in_path(worktree: &Path, rel: &str) -> Option<String> {
    let mut current = worktree.to_path_buf();
    for component in Path::new(rel).components() {
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Some("path is or passes through a symlink".into());
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Err(error) => return Some(format!("could not inspect path: {error}")),
        }
    }
    None
}

/// The most files whose [`worktree_blob`] one listing (`git.diff` page, git
/// status body) computes; files past it carry an empty blob and are not
/// discardable until re-listed in a smaller window.
pub(crate) const BLOB_LISTING_CAP: usize = 200;

/// THE definition of the `expected_blob` of `git.discard`: the git blob id of
/// the file as it is in the worktree right now (`git hash-object -- <path>`,
/// filters applied). Listings publish it (`GitDiffFile.blob`,
/// `GitFileView.blob`, `GitFileStatus.blob`) and `git.discard` recomputes it
/// with this same function before touching the file, so a value read from a
/// listing is accepted exactly until the file's content changes. `Err` is the
/// reason the file cannot be hashed (a symlink, a missing file).
pub(crate) fn worktree_blob(git: &GitLoc, root: &Path, rel: &str) -> Result<String, String> {
    if let Some(reason) = symlink_in_path(root, rel) {
        return Err(reason);
    }
    git.git_text(&["hash-object", "--", rel])
        .map_err(|error| format!("could not re-hash file: {error}"))
}

/// Check that the path still has the classification the user reviewed.
/// Tracked discard is only safe while the index agrees with HEAD; untracked
/// discard is only safe while neither the index nor HEAD contains the path.
/// This also prevents `git clean` from silently leaving a path that was staged
/// after the user reviewed it.
fn reviewed_discard_classification_matches(
    git: &GitLoc,
    path: &str,
    untracked: bool,
) -> Result<bool, String> {
    // `--literal-pathspecs` (not `:(literal)` magic): the magic is itself
    // disabled by an exported `GIT_LITERAL_PATHSPECS=1`, which would make
    // these queries match nothing and let a staged path pass as untracked.
    let indexed = git
        .git_text(&[
            "--literal-pathspecs",
            "ls-files",
            "--stage",
            "-z",
            "--",
            path,
        ])
        .map_err(|error| format!("could not read index: {error}"))?;
    let in_head = git
        .git_text(&["--literal-pathspecs", "ls-tree", "-z", "HEAD", "--", path])
        .map_err(|error| format!("could not read HEAD tree: {error}"))?;
    if untracked {
        Ok(indexed.is_empty() && in_head.is_empty())
    } else if indexed.is_empty() || in_head.is_empty() {
        Ok(false)
    } else {
        let staged = git
            .git_text(&[
                "--literal-pathspecs",
                "diff",
                "--cached",
                "--name-only",
                "-z",
                "HEAD",
                "--",
                path,
            ])
            .map_err(|error| format!("could not compare index with HEAD: {error}"))?;
        Ok(staged.is_empty())
    }
}

/// [`worktree_blob`] for a listing, in ONE git call: the blob of each of
/// `paths` (same order), `""` for a path that has none (not a regular file,
/// through a symlink, unsafe, past [`BLOB_LISTING_CAP`], or a remote
/// worktree). Fails closed: if the batch cannot be read every blob is `""`.
pub(crate) fn worktree_blobs(git: &GitLoc, root: &Path, paths: &[&str]) -> Vec<String> {
    let mut blobs = vec![String::new(); paths.len()];
    if git.is_remote() {
        return blobs;
    }
    let eligible: Vec<usize> = (0..paths.len().min(BLOB_LISTING_CAP))
        .filter(|&index| {
            let rel = paths[index];
            check_path(rel).is_ok()
                && symlink_in_path(root, rel).is_none()
                && std::fs::symlink_metadata(root.join(rel)).is_ok_and(|meta| meta.is_file())
        })
        .collect();
    if eligible.is_empty() {
        return blobs;
    }
    let mut args = vec!["hash-object", "--"];
    args.extend(eligible.iter().map(|&index| paths[index]));
    let Ok(out) = git.git_text(&args) else {
        return blobs;
    };
    let hashes: Vec<&str> = out.lines().collect();
    if hashes.len() == eligible.len() {
        for (&index, hash) in eligible.iter().zip(hashes) {
            blobs[index] = hash.to_owned();
        }
    }
    blobs
}

fn loc(path: &Path) -> ControlResult<GitLoc> {
    GitLoc::for_worktree_op(path, "git mutation").map_err(ControlError::FailedPrecondition)
}

impl DaemonService {
    pub(crate) async fn native_git_unstage(
        &self,
        req: GitUnstageReq,
    ) -> ControlResult<GitUnstageReply> {
        require_absolute(&req.worktree, "git.unstage")?;
        if req.all != req.paths.is_empty() {
            return Err(ControlError::InvalidArgument(
                "git.unstage requires paths or all:true, but not both".into(),
            ));
        }
        for path in &req.paths {
            check_path(path)?;
        }
        let _reservation = reserve_git_mutation(&req.worktree)?;
        self.confine_worktree(&req.worktree).await?;
        let worktree = req.worktree.clone();
        let paths = req.paths.clone();
        let all = req.all;
        let count = spawn_git_mutation(Some(_reservation), move || -> ControlResult<usize> {
            let git = loc(Path::new(&worktree))?;
            let staged = if all {
                git.git_text(&["diff", "--cached", "--name-only", "-z"])
                    .map_err(|error| {
                        ControlError::FailedPrecondition(format!("could not read index: {error}"))
                    })?
                    .split('\0')
                    .filter(|path| !path.is_empty())
                    .count()
            } else {
                paths.len()
            };
            if all {
                CliGit.unstage_all(&git).map_err(|error| {
                    ControlError::FailedPrecondition(format!("git unstage failed: {error}"))
                })?;
            } else {
                for path in &paths {
                    CliGit.unstage_literal(&git, path).map_err(|error| {
                        ControlError::FailedPrecondition(format!("git unstage failed: {error}"))
                    })?;
                }
            }
            Ok(staged)
        })
        .await
        .map_err(|error| {
            ControlError::Internal(anyhow::anyhow!("git.unstage task join: {error}"))
        })??;
        self.views
            .poke(&thegn_core::view::TopicId::Panel(req.worktree));
        self.views.poke(&thegn_core::view::TopicId::Sidebar);
        Ok(GitUnstageReply { unstaged: count })
    }

    pub(crate) async fn native_git_discard(
        &self,
        req: GitDiscardReq,
    ) -> ControlResult<GitDiscardReply> {
        require_absolute(&req.worktree, "git.discard")?;
        if req.confirm != "discard" {
            return Err(ControlError::InvalidArgument(
                "git.discard requires confirm:\"discard\"".into(),
            ));
        }
        if req.files.is_empty() {
            return Err(ControlError::InvalidArgument(
                "git.discard requires at least one reviewed file".into(),
            ));
        }
        for file in &req.files {
            check_path(&file.path)?;
            if file.expected_blob.is_empty()
                || !file
                    .expected_blob
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit())
            {
                return Err(ControlError::InvalidArgument(format!(
                    "git.discard has an invalid expected_blob for {}",
                    file.path
                )));
            }
        }
        let _reservation = reserve_git_mutation(&req.worktree)?;
        self.confine_worktree(&req.worktree).await?;
        let worktree = req.worktree.clone();
        let files = req.files.clone();
        let reply = spawn_git_mutation(
            Some(_reservation),
            move || -> ControlResult<GitDiscardReply> {
                let git = loc(Path::new(&worktree))?;
                let mut discarded = 0usize;
                let mut skipped = Vec::new();
                for file in files {
                    match reviewed_discard_classification_matches(&git, &file.path, file.untracked)
                    {
                        Ok(true) => {}
                        Ok(false) => {
                            skipped.push(GitDiscardSkipped {
                                path: file.path,
                                reason:
                                    "file classification or staged content changed since review"
                                        .into(),
                            });
                            continue;
                        }
                        Err(reason) => {
                            skipped.push(GitDiscardSkipped {
                                path: file.path,
                                reason,
                            });
                            continue;
                        }
                    }
                    match worktree_blob(&git, Path::new(&worktree), &file.path) {
                        Ok(hash) if hash.eq_ignore_ascii_case(&file.expected_blob) => {
                            // A failed restore is reported per file; the files already
                            // discarded stay counted, so the caller learns what happened.
                            let result = if file.untracked {
                                CliGit.discard_file(&git, &file.path, true)
                            } else {
                                CliGit.discard_worktree_file(&git, &file.path)
                            };
                            match result {
                                Ok(()) => discarded += 1,
                                Err(error) => skipped.push(GitDiscardSkipped {
                                    path: file.path,
                                    reason: format!("git could not discard it: {error}"),
                                }),
                            }
                        }
                        Ok(_) => skipped.push(GitDiscardSkipped {
                            path: file.path,
                            reason: "content changed since review".into(),
                        }),
                        Err(reason) => skipped.push(GitDiscardSkipped {
                            path: file.path,
                            reason,
                        }),
                    }
                }
                Ok(GitDiscardReply { discarded, skipped })
            },
        )
        .await
        .map_err(|error| {
            ControlError::Internal(anyhow::anyhow!("git.discard task join: {error}"))
        })??;
        self.views
            .poke(&thegn_core::view::TopicId::Panel(req.worktree));
        self.views.poke(&thegn_core::view::TopicId::Sidebar);
        Ok(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::{check_path, symlink_in_path};
    use thegn_svc::control::ControlError;

    #[test]
    fn git_paths_are_relative_and_cannot_escape_the_worktree() {
        assert!(check_path("src/main.rs").is_ok());
        assert!(check_path("name with spaces.txt").is_ok());
        for unsafe_path in [
            "",
            "../outside",
            "a/../../outside",
            "/absolute",
            "bad\nname",
            ".git/config",
            "sub/.GIT/hooks/pre-commit",
        ] {
            assert!(matches!(
                check_path(unsafe_path),
                Err(ControlError::InvalidArgument(_))
            ));
        }
    }

    #[test]
    fn discard_refuses_paths_that_pass_through_a_symlink() {
        // `link` is a symlink to the sibling directory `real` (no link exists on
        // a platform without unprivileged symlinks, where the two are one path).
        let fixture = thegn_core::testenv::symlinked_tempdir();
        let root = fixture
            .path()
            .parent()
            .expect("fixture parent")
            .to_path_buf();
        std::fs::write(fixture.real_path().join("file"), "x").unwrap();
        assert!(symlink_in_path(&root, "real/file").is_none());
        assert!(symlink_in_path(&root, "real/missing").is_none());
        if fixture.path() != fixture.real_path() {
            assert!(symlink_in_path(&root, "link").is_some());
            assert!(symlink_in_path(&root, "link/file").is_some());
        }
    }
}
