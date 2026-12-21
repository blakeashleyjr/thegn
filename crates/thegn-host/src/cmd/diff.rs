//! `thegn diff` — syntax-highlighted (syntect) diff of a worktree against its
//! branch point. Range = everything since the merge-base with the resolved base
//! branch, so it shows "what this branch changes," including uncommitted work.

use anyhow::{Context, Result, bail};
use std::io::Write;
use thegn_core::config::{Config, StructuralDiff};
use thegn_core::diff_highlight;
use thegn_core::git_run::{GitOutcome, GitTextError};
use thegn_core::remote::GitLoc;

use crate::cmd::resolve_worktree;

pub fn run(
    cfg: &Config,
    worktree: Option<String>,
    base: Option<String>,
    stat: bool,
    file_path: Option<String>,
    structural: bool,
) -> Result<()> {
    let wt = resolve_worktree(worktree);
    // Route git through the worktree's location — local, or over ssh for a
    // remote worktree.
    let loc = GitLoc::for_worktree(&wt);

    let base = match base {
        Some(base) => base,
        None => default_branch_checked(&loc).map_err(anyhow::Error::msg)?,
    };
    // Validate an explicitly-resolvable base ref up front. A typo'd `--base`
    // must NOT silently diff against HEAD: exit non-zero so scripts/CI notice
    // the mistake instead of trusting an empty/HEAD-only diff.
    let target = resolve_target(&loc, &base)?;

    // Structural (difftastic) read-only view. The `--structural` flag forces it;
    // otherwise `[git] structural_diff` may select it. Never for `--stat` (a
    // summary), and never fed to `git apply` — this surface is read-only.
    if !stat {
        let mode = if structural {
            StructuralDiff::Difft
        } else {
            // The repository's overlay, not one keyed by the worktree
            // directory's basename (THE-515). CLI: git is fine here.
            let root = thegn_core::repo::main_worktree(&wt).unwrap_or_else(|| wt.clone());
            cfg.repo_git(&root).structural_diff
        };
        if mode != StructuralDiff::Off {
            if let Some(difft) = crate::structural_diff::choose(cfg, mode) {
                return crate::structural_diff::run_cli(
                    &loc,
                    &target,
                    file_path.as_deref(),
                    &difft,
                );
            }
            // Explicit intent (flag or `= "difft"`) but nothing resolved: say so,
            // then fall through to the internal highlighter. `auto` is silent.
            if structural || mode == StructuralDiff::Difft {
                thegn_core::msg::warn(
                    "difft unavailable — falling back to the internal diff. \
                     Install difftastic or set [managed_tools.difft] path.",
                );
            }
        }
    }

    let emit_highlighted = |git_args: &[&str], file_path: Option<&str>| -> Result<()> {
        // CLI path: `thegn diff` runs synchronously, no event loop.
        #[expect(clippy::disallowed_methods)]
        let output = loc
            .git_command(git_args)
            .output()
            .context("failed to run git diff")?;
        // Surface git failures instead of swallowing them; the exit code must be
        // non-zero so scripts/CI don't mistake a git error for an empty diff.
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            bail!("git diff failed: {}", err.trim());
        }
        let raw = String::from_utf8_lossy(&output.stdout);
        let highlighted = diff_highlight::highlight_diff(&raw, file_path.unwrap_or(""));
        let _ = std::io::stdout().write_all(highlighted.as_bytes()); // best-effort: stdout write: EPIPE on a closed |head pipe is normal
        Ok(())
    };

    let git_args = diff_git_args(&target, stat, file_path.as_deref());
    let git_args: Vec<&str> = git_args.iter().map(String::as_str).collect();
    if !stat {
        return emit_highlighted(&git_args, file_path.as_deref());
    }

    // --stat: stream straight through (colors / large diffs).
    // CLI path: `thegn diff` runs synchronously, no event loop.
    #[expect(clippy::disallowed_methods)]
    let status = loc
        .git_command(&git_args)
        .status()
        .context("failed to run git diff --stat")?;
    // Propagate git's failure: exit non-zero so scripts/CI notice.
    if !status.success() {
        bail!("git diff --stat failed");
    }
    Ok(())
}

/// The `git` argv for the diff: a colored `--stat` summary or the plain diff the
/// highlighter reads, limited to `file` when one is given. `--stat` stays a
/// summary even with `--file`, so the pair asks for that file's stat line.
fn diff_git_args(target: &str, stat: bool, file: Option<&str>) -> Vec<String> {
    let head: &[&str] = if stat {
        &["-c", "color.ui=always", "diff", "--stat"]
    } else {
        &["diff", "--no-color"]
    };
    let mut args: Vec<String> = head.iter().map(|arg| (*arg).to_string()).collect();
    args.push(target.to_string());
    if let Some(file) = file {
        args.extend(["--".to_string(), file.to_string()]);
    }
    args
}

pub(crate) fn resolve_target(loc: &GitLoc, base: &str) -> Result<String> {
    match loc.git_text(&[
        "rev-parse",
        "--verify",
        "--quiet",
        &format!("{base}^{{commit}}"),
    ]) {
        Ok(_) => {}
        Err(error) if git_exit_is_one(&error) => bail!("unknown base ref '{base}'"),
        Err(error) => bail!("could not check base ref '{base}': {error}"),
    }

    // No common ancestor (exit 1) means the base is valid but unrelated.
    match loc.git_text(&["merge-base", base, "HEAD"]) {
        Ok(oid) if !oid.is_empty() => Ok(oid),
        Ok(_) => bail!("git merge-base returned an empty object id"),
        Err(error) if git_exit_is_one(&error) => Ok("HEAD".to_string()),
        Err(error) => bail!("git merge-base failed: {error}"),
    }
}

/// Resolve an exact selected ref to a commit without changing repository state.
#[cfg(test)]
pub(crate) fn resolve_comparison_ref(loc: &GitLoc, refname: &str) -> Result<String, String> {
    let expression = format!("{refname}^{{commit}}");
    loc.git_text(&["rev-parse", "--verify", "--quiet", &expression])
        .map_err(|error| {
            if git_exit_is_one(&error) {
                format!("unknown comparison ref '{refname}'")
            } else {
                format!("could not resolve comparison ref '{refname}': {error}")
            }
        })
}

/// Fetch the tracked worktree comparison used by the internal diff viewer.
pub(crate) fn fetch_worktree_comparison(loc: &GitLoc, target: &str) -> Result<String, String> {
    loc.git_text_untrimmed(&[
        "-c",
        "diff.autoRefreshIndex=false",
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        target,
    ])
    .map_err(|error| format!("git diff failed: {error}"))
}

fn git_exit_is_one(error: &GitTextError) -> bool {
    matches!(
        error,
        GitTextError::Failed(GitOutcome::Exit {
            code: Some(1),
            stderr_tail,
        }) if stderr_tail.is_empty()
    )
}

/// The repo's default branch (origin/HEAD, else main/master, else HEAD),
/// preserving failures from Git probes. Shared with the in-app diff viewer.
pub(crate) fn default_branch_checked(loc: &GitLoc) -> Result<String, String> {
    match loc.git_text(&["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"]) {
        Ok(ref_name) if !ref_name.is_empty() => {
            return match ref_name.strip_prefix("refs/remotes/origin/") {
                Some(branch) => remote_default_base(loc, branch, &ref_name),
                None => Ok(ref_name),
            };
        }
        Ok(_) => {}
        Err(error) if git_exit_is_one(&error) => {}
        Err(error) => return Err(format!("could not read origin HEAD: {error}")),
    }
    for branch in ["main", "master"] {
        match loc.git_text(&[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ]) {
            Ok(_) => return Ok(format!("refs/heads/{branch}")),
            Err(error) if git_exit_is_one(&error) => {}
            Err(error) => {
                return Err(format!(
                    "could not check default branch '{branch}': {error}"
                ));
            }
        }
    }
    Ok("HEAD".to_string())
}

/// Pick the base for an `origin/HEAD` that names `origin/<branch>`: the local
/// branch when it is current, else the remote-tracking ref. A clone with no
/// local `<branch>` diffs against `origin/<branch>` instead of failing, and a
/// local `<branch>` that is strictly behind its remote-tracking ref (a stale
/// branch point) yields to it. A local branch that is level, ahead, or diverged
/// is the user's own and stays the base.
fn remote_default_base(loc: &GitLoc, branch: &str, remote_ref: &str) -> Result<String, String> {
    let local = format!("refs/heads/{branch}");
    // One listing answers "does each ref exist" and "are they level", so the
    // common level case costs a single git process (an ssh round trip for a
    // remote worktree) instead of one probe per question.
    let listed = loc
        .git_text(&[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            &local,
            remote_ref,
        ])
        .map_err(|error| format!("could not check default branch '{branch}': {error}"))?;
    // The patterns also match refs nested beneath them; keep exact names only.
    let oid_of = |name: &str| {
        listed.lines().find_map(|line| {
            let (refname, oid) = line.split_once(' ')?;
            (refname == name).then_some(oid)
        })
    };
    let Some(local_oid) = oid_of(&local) else {
        return Ok(remote_ref.to_string());
    };
    // A dangling origin/HEAD (its remote-tracking ref pruned) is no reason to
    // fail the diff: the local branch is still a valid base.
    let Some(remote_oid) = oid_of(remote_ref) else {
        return Ok(local);
    };
    if local_oid == remote_oid {
        return Ok(local);
    }
    match loc.git_text(&["merge-base", "--is-ancestor", &local, remote_ref]) {
        // Strictly behind its remote-tracking ref: a stale branch point.
        Ok(_) => Ok(remote_ref.to_string()),
        // Diverged or ahead: keep the local branch.
        Err(error) if git_exit_is_one(&error) => Ok(local),
        Err(error) => Err(format!(
            "could not compare '{branch}' with '{remote_ref}': {error}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        default_branch_checked, diff_git_args, fetch_worktree_comparison, git_exit_is_one,
        resolve_comparison_ref, resolve_target,
    };
    use std::path::Path;
    use thegn_core::git_run::{GitOutcome, GitTextError};
    use thegn_core::remote::GitLoc;

    #[expect(clippy::disallowed_methods, reason = "test fixture git command")]
    fn git(dir: &Path, args: &[&str]) {
        let output = thegn_core::util::git_cmd(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
            ])
            .args(args)
            .output()
            .expect("git fixture command starts");
        assert!(
            output.status.success(),
            "git fixture command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn committed_repo(dir: &Path) {
        git(dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("staged"), "staged original\n").expect("write staged");
        std::fs::write(dir.join("unstaged"), "unstaged original\n").expect("write unstaged");
        std::fs::write(dir.join("unchanged"), "unchanged\n").expect("write unchanged");
        std::fs::write(dir.join(".gitattributes"), "* diff=hostile\n").expect("write attributes");
        git(dir, &["add", "."]);
        git(dir, &["commit", "-q", "-m", "initial"]);
    }

    fn failing_provider(wrapper_dir: &Path, path: &Path, needle: &str, exit_code: u8) -> GitLoc {
        let wrapper = wrapper_dir.join("git-wrapper.sh");
        std::fs::write(
            &wrapper,
            format!(
                "case \"$3\" in *'{needle}'*) echo 'ssh: connect to host fixture: Connection refused' >&2; exit {exit_code};; esac\nexec \"$@\"\n"
            ),
        )
        .expect("write provider wrapper");
        GitLoc::Provider {
            control_prefix: vec!["sh".into(), wrapper.to_string_lossy().into_owned()],
            path: path.to_string_lossy().into_owned(),
        }
    }

    #[test]
    fn transport_failure_is_not_an_unknown_base() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let repo = tempfile::tempdir().expect("provider repo");
        committed_repo(repo.path());
        let wrapper_dir = tempfile::tempdir().expect("wrapper dir");
        let location = failing_provider(
            wrapper_dir.path(),
            repo.path(),
            "rev-parse --verify --quiet",
            255,
        );

        let result = resolve_target(&location, "main");
        assert!(matches!(result, Err(error)
            if !error.to_string().starts_with("unknown base ref")
                && error.to_string().contains("Connection refused")));
    }

    #[test]
    fn merge_base_failure_is_not_head() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let repo = tempfile::tempdir().expect("provider repo");
        committed_repo(repo.path());
        let wrapper_dir = tempfile::tempdir().expect("wrapper dir");
        let location = failing_provider(wrapper_dir.path(), repo.path(), "merge-base", 255);

        let result = resolve_target(&location, "main");
        assert!(matches!(result, Err(error)
            if error.to_string().contains("merge-base")
                && error.to_string().contains("Connection refused")));
    }

    #[test]
    fn unrelated_history_falls_back_to_head() {
        let repo = tempfile::tempdir().expect("local repo");
        committed_repo(repo.path());
        git(repo.path(), &["checkout", "--orphan", "other"]);
        std::fs::write(repo.path().join("other"), "second\n").expect("write orphan file");
        git(repo.path(), &["add", "other"]);
        git(repo.path(), &["commit", "-q", "-m", "orphan"]);

        let result = resolve_target(&GitLoc::Local(repo.path().to_path_buf()), "main")
            .expect("unrelated valid base uses HEAD");
        assert_eq!(result, "HEAD");
    }

    #[test]
    fn base_probe_exit_one_with_stderr_is_not_unknown_base() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let repo = tempfile::tempdir().expect("provider repo");
        committed_repo(repo.path());
        let wrapper_dir = tempfile::tempdir().expect("wrapper dir");
        let location = failing_provider(
            wrapper_dir.path(),
            repo.path(),
            "rev-parse --verify --quiet",
            1,
        );

        let result = resolve_target(&location, "main");
        assert!(matches!(result, Err(error)
            if !error.to_string().starts_with("unknown base ref")
                && error.to_string().contains("Connection refused")));
    }

    #[test]
    fn merge_base_exit_one_with_stderr_is_not_head() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let repo = tempfile::tempdir().expect("provider repo");
        committed_repo(repo.path());
        let wrapper_dir = tempfile::tempdir().expect("wrapper dir");
        let location = failing_provider(wrapper_dir.path(), repo.path(), "merge-base", 1);

        let result = resolve_target(&location, "main");
        assert!(matches!(result, Err(error)
            if error.to_string().contains("merge-base")
                && error.to_string().contains("Connection refused")));
    }

    #[test]
    fn stat_with_a_file_stays_a_summary_of_that_file() {
        assert_eq!(
            diff_git_args("abc123", true, Some("src/lib.rs")),
            [
                "-c",
                "color.ui=always",
                "diff",
                "--stat",
                "abc123",
                "--",
                "src/lib.rs"
            ]
        );
        assert_eq!(
            diff_git_args("abc123", true, None),
            ["-c", "color.ui=always", "diff", "--stat", "abc123"]
        );
        assert_eq!(
            diff_git_args("abc123", false, Some("-odd name")),
            ["diff", "--no-color", "abc123", "--", "-odd name"]
        );
        assert_eq!(
            diff_git_args("HEAD", false, None),
            ["diff", "--no-color", "HEAD"]
        );
    }

    #[test]
    fn unknown_base_is_reported() {
        let repo = tempfile::tempdir().expect("local repo");
        committed_repo(repo.path());

        let result = resolve_target(&GitLoc::Local(repo.path().to_path_buf()), "nope");
        assert!(matches!(result, Err(error)
            if error.to_string() == "unknown base ref 'nope'"));
    }

    #[test]
    fn selected_branch_comparison_uses_observed_tip_sanitizes_helpers_and_preserves_index() {
        let repo = tempfile::tempdir().expect("local repo");
        committed_repo(repo.path());
        git(repo.path(), &["checkout", "-q", "-b", "selected"]);
        std::fs::write(repo.path().join("target-only"), "selected branch bytes\n")
            .expect("write selected branch file");
        git(repo.path(), &["add", "target-only"]);
        git(repo.path(), &["commit", "-q", "-m", "selected branch"]);
        let selected_tip = resolve_comparison_ref(
            &GitLoc::Local(repo.path().to_path_buf()),
            "refs/heads/selected",
        )
        .expect("selected branch resolves");
        git(
            repo.path(),
            &["update-ref", "refs/remotes/origin/selected", &selected_tip],
        );
        let remote_location = GitLoc::Local(repo.path().to_path_buf());
        let remote_tip = resolve_comparison_ref(&remote_location, "refs/remotes/origin/selected")
            .expect("remote-tracking tip resolves");
        assert_eq!(
            remote_tip, selected_tip,
            "remote row carries its observed tip"
        );
        git(repo.path(), &["checkout", "-q", "main"]);
        git(repo.path(), &["checkout", "-q", "-b", "working"]);
        std::fs::write(repo.path().join("head-only"), "working head bytes\n")
            .expect("write working branch file");
        git(repo.path(), &["add", "head-only"]);
        git(repo.path(), &["commit", "-q", "-m", "working branch"]);

        std::fs::write(repo.path().join("staged"), "staged bytes\n").expect("write staged file");
        git(repo.path(), &["add", "staged"]);
        std::fs::write(repo.path().join("unstaged"), "unstaged bytes\n")
            .expect("write unstaged file");
        git(repo.path(), &["config", "diff.autoRefreshIndex", "true"]);
        git(repo.path(), &["config", "diff.external", "false"]);
        git(repo.path(), &["config", "diff.hostile.textconv", "false"]);
        std::fs::write(repo.path().join("unchanged"), "unchanged\n").expect("stale unchanged stat");
        let unchanged = repo.path().join("unchanged");
        let stale_mtime = std::time::SystemTime::now() + std::time::Duration::from_secs(2);
        std::fs::File::open(&unchanged)
            .expect("open unchanged file")
            .set_times(std::fs::FileTimes::new().set_modified(stale_mtime))
            .expect("set stale stat data");
        let location = GitLoc::Local(repo.path().to_path_buf());
        let main_tip =
            resolve_comparison_ref(&location, "refs/heads/main").expect("main branch resolves");
        git(
            repo.path(),
            &["update-ref", "refs/tags/selected", &main_tip],
        );
        let short_name_target =
            resolve_comparison_ref(&location, "selected").expect("competing short ref resolves");
        assert_ne!(
            short_name_target, selected_tip,
            "tag wins short-name lookup in fixture"
        );
        let index = repo.path().join(".git/index");
        let before_index = std::fs::read(&index).expect("read index before comparison");
        let raw = fetch_worktree_comparison(&location, &selected_tip)
            .expect("working-tree comparison succeeds");
        assert!(raw.contains("staged bytes"), "diff: {raw}");
        assert!(raw.contains("unstaged bytes"), "diff: {raw}");
        assert!(
            raw.contains("selected branch bytes"),
            "diff used the selected branch tip: {raw}"
        );
        assert!(
            raw.contains("working head bytes"),
            "diff compares against selected tip, not merge-base: {raw}"
        );
        let after_index = std::fs::read(&index).expect("read index after comparison");
        assert_eq!(
            after_index, before_index,
            "comparison leaves the actual index bytes untouched"
        );
    }

    #[test]
    fn fetch_worktree_comparison_preserves_trailing_diff_whitespace() {
        let repo = tempfile::tempdir().expect("local repo");
        committed_repo(repo.path());
        std::fs::write(repo.path().join("blank-context"), "old\n\n")
            .expect("write blank-context fixture");
        std::fs::write(repo.path().join("trailing-space"), "old\n")
            .expect("write trailing-space fixture");
        git(repo.path(), &["add", "blank-context", "trailing-space"]);
        git(repo.path(), &["commit", "-q", "-m", "whitespace fixtures"]);
        let loc = GitLoc::Local(repo.path().to_path_buf());
        let target = resolve_comparison_ref(&loc, "refs/heads/main").expect("main resolves");

        // A hunk ending in a blank context line (a single space before the
        // newline) must not have that line trimmed away.
        std::fs::write(repo.path().join("blank-context"), "new\n\n")
            .expect("rewrite blank-context fixture");
        let raw =
            fetch_worktree_comparison(&loc, &target).expect("working-tree comparison succeeds");
        assert!(
            raw.ends_with("+new\n \n"),
            "blank context line at the end of a hunk is preserved: {raw:?}"
        );

        // A final added line with trailing whitespace must keep that whitespace.
        std::fs::write(repo.path().join("blank-context"), "old\n\n")
            .expect("restore blank-context fixture");
        std::fs::write(repo.path().join("trailing-space"), "new \n")
            .expect("rewrite trailing-space fixture");
        let raw =
            fetch_worktree_comparison(&loc, &target).expect("working-tree comparison succeeds");
        assert!(
            raw.ends_with("+new \n"),
            "trailing whitespace on a final added line is preserved: {raw:?}"
        );
    }

    #[test]
    fn default_branch_checked_uses_main_or_master_without_a_remote() {
        for branch in ["main", "master"] {
            let repo = tempfile::tempdir().expect("local repo");
            git(repo.path(), &["init", "-q", "-b", branch]);
            std::fs::write(repo.path().join("fixture"), "first\n").expect("write fixture");
            git(repo.path(), &["add", "fixture"]);
            git(repo.path(), &["commit", "-q", "-m", "initial"]);
            assert_eq!(
                default_branch_checked(&GitLoc::Local(repo.path().to_path_buf())).unwrap(),
                format!("refs/heads/{branch}")
            );
        }
    }

    #[test]
    fn missing_ref_classifier_table_keeps_real_failures_typed() {
        let cases = [
            (
                GitTextError::Failed(GitOutcome::Exit {
                    code: Some(1),
                    stderr_tail: String::new(),
                }),
                true,
            ),
            (
                GitTextError::Failed(GitOutcome::Exit {
                    code: Some(1),
                    stderr_tail: "permission denied".into(),
                }),
                false,
            ),
            (
                GitTextError::Failed(GitOutcome::Exit {
                    code: Some(255),
                    stderr_tail: String::new(),
                }),
                false,
            ),
        ];
        for (error, expected_missing) in cases {
            assert_eq!(git_exit_is_one(&error), expected_missing);
        }
    }

    #[test]
    fn default_branch_checked_keeps_detached_head_on_the_local_default() {
        let repo = tempfile::tempdir().expect("local repo");
        committed_repo(repo.path());
        git(repo.path(), &["checkout", "-q", "--detach"]);
        assert_eq!(
            default_branch_checked(&GitLoc::Local(repo.path().to_path_buf())).unwrap(),
            "refs/heads/main"
        );
    }

    #[test]
    fn default_branch_checked_reports_provider_failures_in_both_exit_arms() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        for exit_code in [1, 255] {
            let repo = tempfile::tempdir().expect("provider repo");
            committed_repo(repo.path());
            let wrapper_dir = tempfile::tempdir().expect("wrapper dir");
            let location = failing_provider(
                wrapper_dir.path(),
                repo.path(),
                "symbolic-ref --quiet refs/remotes/origin/HEAD",
                exit_code,
            );
            let result = default_branch_checked(&location);
            assert!(matches!(result, Err(error)
                if error.contains("could not read origin HEAD")
                    && error.contains("Connection refused")
                    && error != "HEAD"));
        }
    }

    /// An upstream repo on `main` and a clone of it, so the clone has
    /// `origin/HEAD -> origin/main`.
    fn cloned_repo(scratch: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let upstream = scratch.join("upstream");
        let clone = scratch.join("clone");
        std::fs::create_dir(&upstream).expect("upstream dir");
        committed_repo(&upstream);
        git(
            scratch,
            &[
                "clone",
                "-q",
                upstream.to_str().expect("utf-8 path"),
                clone.to_str().expect("utf-8 path"),
            ],
        );
        (upstream, clone)
    }

    #[test]
    fn default_branch_checked_falls_back_to_origin_when_local_branch_is_missing() {
        let scratch = tempfile::tempdir().expect("scratch");
        let (_upstream, clone) = cloned_repo(scratch.path());
        git(&clone, &["checkout", "-q", "-b", "feature"]);
        git(&clone, &["branch", "-q", "-D", "main"]);
        let loc = GitLoc::Local(clone.clone());
        let base = default_branch_checked(&loc).unwrap();
        assert_eq!(base, "refs/remotes/origin/main");
        // The base must resolve: before the fix this was "unknown base ref 'main'".
        resolve_target(&loc, &base).expect("origin/main resolves as a base");
    }

    #[test]
    fn resolved_default_branch_is_not_shadowed_by_a_same_named_tag() {
        let scratch = tempfile::tempdir().expect("scratch");
        let upstream = scratch.path().join("upstream");
        let clone = scratch.path().join("clone");
        std::fs::create_dir(&upstream).expect("upstream dir");
        committed_repo(&upstream);
        git(&upstream, &["tag", "main"]);
        std::fs::write(upstream.join("fixture"), "current default\n")
            .expect("advance default branch");
        git(&upstream, &["add", "fixture"]);
        git(&upstream, &["commit", "-q", "-m", "current default"]);
        git(
            scratch.path(),
            &[
                "clone",
                "-q",
                upstream.to_str().expect("utf-8 path"),
                clone.to_str().expect("utf-8 path"),
            ],
        );

        let loc = GitLoc::Local(clone);
        let base = default_branch_checked(&loc).expect("default branch resolves");
        assert_eq!(base, "refs/heads/main");
        let target = resolve_target(&loc, &base).expect("qualified branch resolves");
        let branch_oid = loc
            .git_text(&["rev-parse", "refs/heads/main"])
            .expect("read current branch oid");

        assert_eq!(target, branch_oid);
    }

    #[test]
    fn default_branch_checked_prefers_origin_when_local_branch_is_stale() {
        let scratch = tempfile::tempdir().expect("scratch");
        let (upstream, clone) = cloned_repo(scratch.path());
        let loc = GitLoc::Local(clone.clone());
        // Level with origin: the local branch stays the base.
        assert_eq!(default_branch_checked(&loc).unwrap(), "refs/heads/main");

        std::fs::write(upstream.join("fixture"), "second\n").expect("advance upstream");
        git(&upstream, &["add", "fixture"]);
        git(&upstream, &["commit", "-q", "-m", "second"]);
        git(&clone, &["fetch", "-q", "origin"]);
        // Local main is now strictly behind origin/main: a stale branch point.
        assert_eq!(
            default_branch_checked(&loc).unwrap(),
            "refs/remotes/origin/main"
        );

        // Local main ahead of (diverged from) origin/main is the user's own.
        git(&clone, &["checkout", "-q", "main"]);
        std::fs::write(clone.join("local"), "mine\n").expect("local change");
        git(&clone, &["add", "local"]);
        git(&clone, &["commit", "-q", "-m", "local"]);
        assert_eq!(default_branch_checked(&loc).unwrap(), "refs/heads/main");
    }

    /// A provider location whose wrapper appends one line to `log` per git
    /// process it runs, so a test can count spawns.
    fn counting_provider(wrapper_dir: &Path, path: &Path, log: &Path) -> GitLoc {
        let wrapper = wrapper_dir.join("git-count.sh");
        std::fs::write(
            &wrapper,
            format!("echo spawn >> '{}'\nexec \"$@\"\n", log.display()),
        )
        .expect("write counting wrapper");
        GitLoc::Provider {
            control_prefix: vec!["sh".into(), wrapper.to_string_lossy().into_owned()],
            path: path.to_string_lossy().into_owned(),
        }
    }

    fn spawns(log: &Path) -> usize {
        let count = std::fs::read_to_string(log).map_or(0, |text| text.lines().count());
        let _ = std::fs::remove_file(log);
        count
    }

    #[test]
    fn default_branch_checked_bounds_git_spawns_per_resolution() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let scratch = tempfile::tempdir().expect("scratch");
        let (upstream, clone) = cloned_repo(scratch.path());
        let wrapper_dir = tempfile::tempdir().expect("wrapper dir");
        let log = wrapper_dir.path().join("spawns.log");
        let loc = counting_provider(wrapper_dir.path(), &clone, &log);

        // Level with origin (the common case): origin/HEAD plus one listing.
        // This was five processes, each an ssh round trip for a remote worktree.
        assert_eq!(default_branch_checked(&loc).unwrap(), "refs/heads/main");
        assert_eq!(spawns(&log), 2, "level default branch");

        // Stale local branch: the ancestry check is the only extra process.
        std::fs::write(upstream.join("fixture"), "second\n").expect("advance upstream");
        git(&upstream, &["add", "fixture"]);
        git(&upstream, &["commit", "-q", "-m", "second"]);
        git(&clone, &["fetch", "-q", "origin"]);
        assert_eq!(
            default_branch_checked(&loc).unwrap(),
            "refs/remotes/origin/main"
        );
        assert_eq!(spawns(&log), 3, "stale default branch");

        // A dangling origin/HEAD keeps the local branch without an ancestry probe.
        git(&clone, &["update-ref", "-d", "refs/remotes/origin/main"]);
        assert_eq!(default_branch_checked(&loc).unwrap(), "refs/heads/main");
        assert_eq!(spawns(&log), 2, "dangling origin/HEAD");
    }

    #[test]
    fn default_branch_checked_reports_a_bogus_directory_instead_of_head() {
        let scratch = tempfile::tempdir().expect("scratch");
        let bogus = scratch.path().join("bogus");
        std::fs::create_dir(&bogus).expect("bogus directory");
        let result = default_branch_checked(&GitLoc::Local(bogus));
        assert!(matches!(result, Err(error)
            if error.contains("could not read origin HEAD") && error != "HEAD"));
    }
}
