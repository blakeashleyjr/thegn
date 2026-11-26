//! CR2 Git line staging, guarded by the diff fingerprint returned to the UI.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use thegn_core::patch::{Selection, parse_patch};
use thegn_core::remote::GitLoc;
use thegn_svc::control::{
    ControlError, ControlResult, GitStageLinesReply, GitStageLinesReq, GitStageTarget,
};
use thegn_svc::git::{CliGit, StageOps};

use super::native_rows::{require_absolute, reserve_git_mutation, spawn_git_mutation};
use super::service::DaemonService;

fn diff_id(
    worktree: &str,
    target: GitStageTarget,
    target_tree: &str,
    path: &str,
    tree_state: &str,
    raw: &str,
) -> String {
    format!(
        "{:x}",
        Sha256::digest(
            format!("{target:?}\0{worktree}\0{target_tree}\0{path}\0{tree_state}\0{raw}")
                .as_bytes()
        )
    )
}

fn diff_args(req: &GitStageLinesReq, raw: bool) -> Vec<&str> {
    let range = if raw { "--raw" } else { "-U3" };
    match req.target {
        GitStageTarget::Unstaged => vec![
            "--literal-pathspecs",
            "-c",
            "diff.noprefix=false",
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--find-renames",
            range,
            "--",
            &req.path,
        ],
        GitStageTarget::Staged => vec![
            "--literal-pathspecs",
            "-c",
            "diff.noprefix=false",
            "diff",
            "--cached",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--find-renames",
            range,
            "HEAD",
            "--",
            &req.path,
        ],
    }
}

fn checked_diff(loc: &GitLoc, req: &GitStageLinesReq) -> ControlResult<String> {
    let args = diff_args(req, false);
    loc.git_text(&args).map_err(|error| {
        ControlError::FailedPrecondition(format!("could not read current diff: {error}"))
    })
}

fn checked_tree_state(loc: &GitLoc, req: &GitStageLinesReq) -> ControlResult<String> {
    let args = diff_args(req, true);
    loc.git_text(&args).map_err(|error| {
        ControlError::FailedPrecondition(format!("could not read current diff tree ids: {error}"))
    })
}

fn selection(raw: &str, req: &GitStageLinesReq) -> ControlResult<(Selection, usize)> {
    if raw.contains("Binary files ")
        || raw.contains("GIT binary patch")
        || raw.contains("\nrename from ")
    {
        return Err(ControlError::FailedPrecondition(
            "binary and renamed files cannot be line-staged".into(),
        ));
    }
    let files = parse_patch(raw);
    let file = files.first().ok_or_else(|| {
        ControlError::FailedPrecondition("the selected file has no applicable text diff".into())
    })?;
    if file.old_path != req.path || file.new_path != req.path {
        return Err(ControlError::FailedPrecondition(
            "renamed files cannot be line-staged".into(),
        ));
    }
    if req.hunks.is_empty() {
        return Err(ControlError::InvalidArgument(
            "at least one hunk is required".into(),
        ));
    }
    let mut selected = Selection::default();
    let mut applied = 0usize;
    for hunk in &req.hunks {
        let parsed = file.hunks.get(hunk.index).ok_or_else(|| {
            ControlError::InvalidArgument(format!("hunk index {} is out of range", hunk.index))
        })?;
        applied += 1;
        match &hunk.lines {
            None => {
                for line in 0..parsed.lines.len() {
                    selected.insert(hunk.index, line);
                }
            }
            Some(ranges) => {
                if ranges.is_empty() {
                    return Err(ControlError::InvalidArgument(
                        "line ranges cannot be empty".into(),
                    ));
                }
                for [start, end] in ranges {
                    if *start == 0 || start > end || *end > parsed.lines.len() {
                        return Err(ControlError::InvalidArgument(format!(
                            "line range {start}..={end} is outside hunk {}",
                            hunk.index
                        )));
                    }
                    for line in *start - 1..*end {
                        selected.insert(hunk.index, line);
                    }
                }
            }
        }
    }
    if selected.is_empty() {
        return Err(ControlError::InvalidArgument(
            "no diff lines were selected".into(),
        ));
    }
    Ok((selected, applied))
}

fn check_path(path: &str) -> ControlResult<()> {
    let path = Path::new(path);
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
        || path.to_string_lossy().chars().any(char::is_control)
    {
        return Err(ControlError::InvalidArgument(
            "git.stage_lines path must be relative and confined".into(),
        ));
    }
    Ok(())
}

fn stage_blocking(worktree: PathBuf, req: GitStageLinesReq) -> ControlResult<GitStageLinesReply> {
    let loc = GitLoc::for_worktree_op(&worktree, "git.stage_lines")
        .map_err(ControlError::FailedPrecondition)?;
    let raw = checked_diff(&loc, &req)?;
    let tree_state = checked_tree_state(&loc, &req)?;
    let target_tree = match req.target {
        GitStageTarget::Unstaged => "INDEX",
        GitStageTarget::Staged => "HEAD",
    };
    let current = diff_id(
        &req.worktree,
        req.target,
        target_tree,
        &req.path,
        &tree_state,
        &raw,
    );
    if current != req.diff_id {
        return Err(ControlError::FailedPrecondition(
            "diff_id no longer matches the current file diff".into(),
        ));
    }
    let (selection, applied) = selection(&raw, &req)?;
    let result = match req.target {
        GitStageTarget::Unstaged => CliGit.stage_lines(&loc, &raw, &selection),
        GitStageTarget::Staged => CliGit.unstage_lines(&loc, &raw, &selection),
    };
    result.map_err(|error| {
        ControlError::FailedPrecondition(format!("git apply --cached failed: {error}"))
    })?;
    Ok(GitStageLinesReply {
        applied,
        diff_id: current,
    })
}

impl DaemonService {
    pub(crate) async fn native_git_stage_lines(
        &self,
        req: GitStageLinesReq,
    ) -> ControlResult<GitStageLinesReply> {
        require_absolute(&req.worktree, "git.stage_lines")?;
        check_path(&req.path)?;
        if req.diff_id.len() != 64 || !req.diff_id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(ControlError::InvalidArgument(
                "diff_id must be a SHA-256 hex digest".into(),
            ));
        }
        let _reservation = reserve_git_mutation(&req.worktree)?;
        self.confine_worktree(&req.worktree).await?;
        let worktree = PathBuf::from(&req.worktree);
        let worktree_name = req.worktree.clone();
        let task = spawn_git_mutation(Some(_reservation), move || stage_blocking(worktree, req));
        let result = task.await.map_err(|error| {
            ControlError::Internal(anyhow::anyhow!("git.stage_lines task join: {error}"))
        })??;
        self.views
            .poke(&thegn_core::view::TopicId::Panel(worktree_name));
        self.views.poke(&thegn_core::view::TopicId::Sidebar);
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        thegn_core::remote::GitLoc::Local(dir.to_path_buf())
            .git_text(args)
            .unwrap_or_else(|error| panic!("git {args:?}: {error}"))
    }

    fn repo(initial: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        git(&root, &["init", "-q", "--initial-branch=main"]);
        git(&root, &["config", "user.name", "Test"]);
        git(&root, &["config", "user.email", "test@example.com"]);
        git(&root, &["config", "commit.gpgsign", "false"]);
        std::fs::write(root.join("file.txt"), initial).unwrap();
        git(&root, &["add", "file.txt"]);
        git(&root, &["commit", "-q", "-m", "initial"]);
        (dir, root)
    }

    fn req(
        root: &Path,
        target: GitStageTarget,
        path: &str,
        raw: &str,
        hunks: Vec<thegn_svc::control::GitStageHunk>,
    ) -> GitStageLinesReq {
        let mut req = GitStageLinesReq {
            worktree: root.display().to_string(),
            path: path.into(),
            target,
            diff_id: String::new(),
            hunks,
        };
        let loc = GitLoc::for_worktree_op(root, "test").unwrap();
        let tree_state = checked_tree_state(&loc, &req).unwrap();
        req.diff_id = diff_id(
            &req.worktree,
            target,
            if target == GitStageTarget::Unstaged {
                "INDEX"
            } else {
                "HEAD"
            },
            path,
            &tree_state,
            raw,
        );
        req
    }

    #[test]
    fn stages_one_of_two_hunks_and_a_line_range_then_unstages() {
        let (_dir, root) = repo(
            (1..=30)
                .map(|n| format!("line {n}\n"))
                .collect::<String>()
                .as_bytes(),
        );
        let mut changed: Vec<String> = (1..=30).map(|n| format!("line {n}\n")).collect();
        changed[1] = "changed two\n".into();
        changed[25] = "changed twenty six\n".into();
        std::fs::write(root.join("file.txt"), changed.concat()).unwrap();
        let loc = GitLoc::for_worktree_op(&root, "test").unwrap();
        let raw = checked_diff(
            &loc,
            &GitStageLinesReq {
                worktree: root.display().to_string(),
                path: "file.txt".into(),
                target: GitStageTarget::Unstaged,
                diff_id: String::new(),
                hunks: vec![],
            },
        )
        .unwrap();
        assert_eq!(parse_patch(&raw)[0].hunks.len(), 2);
        let served = super::super::native_rows::diff_blocking(thegn_svc::control::GitDiffQuery {
            worktree: root.display().to_string(),
            against: Some(thegn_svc::control::GitDiffAgainst::Index),
            path: Some("file.txt".into()),
            ..Default::default()
        })
        .unwrap();
        let stage_req = req(
            &root,
            GitStageTarget::Unstaged,
            "file.txt",
            &raw,
            vec![thegn_svc::control::GitStageHunk {
                index: 0,
                lines: None,
            }],
        );
        assert_eq!(stage_req.diff_id, served.diff_id);
        stage_blocking(root.clone(), stage_req).unwrap();
        let staged = git(&root, &["diff", "--cached", "--", "file.txt"]);
        assert!(staged.contains("changed two"));
        assert!(!staged.contains("changed twenty six"));

        git(&root, &["reset", "-q", "HEAD"]);
        std::fs::write(root.join("file.txt"), "one\nchanged two\nthree\n").unwrap();
        let raw = checked_diff(
            &loc,
            &GitStageLinesReq {
                worktree: root.display().to_string(),
                path: "file.txt".into(),
                target: GitStageTarget::Unstaged,
                diff_id: String::new(),
                hunks: vec![],
            },
        )
        .unwrap();
        let file = &parse_patch(&raw)[0];
        let selected_line = file.hunks[0]
            .lines
            .iter()
            .position(|line| line.text.contains("changed two"))
            .unwrap()
            + 1;
        stage_blocking(
            root.clone(),
            req(
                &root,
                GitStageTarget::Unstaged,
                "file.txt",
                &raw,
                vec![thegn_svc::control::GitStageHunk {
                    index: 0,
                    lines: Some(vec![[selected_line, selected_line]]),
                }],
            ),
        )
        .unwrap();
        assert!(git(&root, &["diff", "--cached", "--", "file.txt"]).contains("changed two"));

        let unstage_req = GitStageLinesReq {
            worktree: root.display().to_string(),
            path: "file.txt".into(),
            target: GitStageTarget::Staged,
            diff_id: String::new(),
            hunks: vec![thegn_svc::control::GitStageHunk {
                index: 0,
                lines: None,
            }],
        };
        // The stale guard is independent of the selected hunk; a current staged
        // fingerprint removes the selected patch from the index.
        let actual = checked_diff(&loc, &unstage_req).unwrap();
        let unstage_req = req(
            &root,
            GitStageTarget::Staged,
            "file.txt",
            &actual,
            unstage_req.hunks,
        );
        let served = super::super::native_rows::diff_blocking(thegn_svc::control::GitDiffQuery {
            worktree: root.display().to_string(),
            against: Some(thegn_svc::control::GitDiffAgainst::Head),
            path: Some("file.txt".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(unstage_req.diff_id, served.diff_id);
        stage_blocking(root.clone(), unstage_req).unwrap();
        assert!(git(&root, &["diff", "--cached", "--", "file.txt"]).is_empty());
    }

    #[test]
    fn stale_diff_binary_and_renamed_files_are_refused() {
        let (_dir, root) = repo(b"text\n");
        std::fs::write(root.join("file.txt"), b"updated\n").unwrap();
        let loc = GitLoc::for_worktree_op(&root, "test").unwrap();
        let reviewed = checked_diff(
            &loc,
            &GitStageLinesReq {
                worktree: root.display().to_string(),
                path: "file.txt".into(),
                target: GitStageTarget::Unstaged,
                diff_id: String::new(),
                hunks: vec![],
            },
        )
        .unwrap();
        let mut stale = req(
            &root,
            GitStageTarget::Unstaged,
            "file.txt",
            &reviewed,
            vec![thegn_svc::control::GitStageHunk {
                index: 0,
                lines: None,
            }],
        );
        std::fs::write(root.join("file.txt"), b"changed after review\n").unwrap();
        assert!(matches!(
            stage_blocking(root.clone(), stale.clone()),
            Err(ControlError::FailedPrecondition(_))
        ));
        std::fs::write(root.join("file.txt"), b"updated\n").unwrap();
        let tree_state = checked_tree_state(&loc, &stale).unwrap();
        stale.diff_id = diff_id(
            &stale.worktree,
            GitStageTarget::Unstaged,
            "INDEX",
            "file.txt",
            &tree_state,
            &checked_diff(&loc, &stale).unwrap(),
        );
        std::fs::write(root.join("file.txt"), [0, 1, 2, 0]).unwrap();
        let binary = checked_diff(&loc, &stale).unwrap();
        assert!(matches!(
            selection(&binary, &stale),
            Err(ControlError::FailedPrecondition(_))
        ));

        git(&root, &["checkout", "--", "file.txt"]);
        std::fs::rename(root.join("file.txt"), root.join("renamed.txt")).unwrap();
        let renamed = GitStageLinesReq {
            worktree: root.display().to_string(),
            path: "renamed.txt".into(),
            target: GitStageTarget::Unstaged,
            diff_id: "0".repeat(64),
            hunks: vec![thegn_svc::control::GitStageHunk {
                index: 0,
                lines: None,
            }],
        };
        let raw = checked_diff(&loc, &renamed).unwrap();
        assert!(matches!(
            selection(&raw, &renamed),
            Err(ControlError::FailedPrecondition(_))
        ));
    }

    #[test]
    fn rejects_invalid_ranges_and_binary_and_renamed_diffs() {
        let req = GitStageLinesReq {
            worktree: "/tmp/w".into(),
            path: "a.txt".into(),
            target: GitStageTarget::Unstaged,
            diff_id: "0".repeat(64),
            hunks: vec![],
        };
        assert!(matches!(
            selection("Binary files a and b differ\n", &req),
            Err(ControlError::FailedPrecondition(_))
        ));
        assert!(matches!(
            selection(
                "diff --git a/a.txt b/b.txt\nsimilarity index 90%\nrename from a.txt\nrename to b.txt\n",
                &req
            ),
            Err(ControlError::FailedPrecondition(_))
        ));
        assert!(check_path("../outside").is_err());
        assert!(check_path("src/a.rs").is_ok());
        let text_diff = "diff --git a/a.txt b/a.txt\nindex 123..456 100644\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-old\n+new\n";
        let mut invalid_range = req.clone();
        invalid_range.hunks = vec![thegn_svc::control::GitStageHunk {
            index: 0,
            lines: Some(vec![[0, 1]]),
        }];
        assert!(matches!(
            selection(text_diff, &invalid_range),
            Err(ControlError::InvalidArgument(_))
        ));
        invalid_range.hunks[0].index = 1;
        assert!(matches!(
            selection(text_diff, &invalid_range),
            Err(ControlError::InvalidArgument(_))
        ));
    }
}
