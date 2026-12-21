//! Bounded, cancellable Git reads used to enrich the changes panel.

use std::sync::atomic::AtomicBool;

use thegn_core::{
    git_run::{GitOutcome, GitPolicy},
    remote::GitLoc,
    submodule::{
        AncestorFacts, SubmoduleDiff, SubmoduleDirection, SubmoduleState, SubmoduleSummary,
        direction_from_ancestors,
    },
};

use super::{Hunk, parse_unified_hunks, read_argv, submodule};

/// A panel read result that keeps resource and cancellation outcomes explicit.
#[derive(Debug)]
pub enum PanelGitRead<T> {
    Ready(T),
    Unavailable,
    Truncated,
    TimedOut,
    Cancelled,
    InvalidOutput(String),
    Io(String),
    /// The provider transport failed before cleanup could be confirmed.
    SupervisionFailure(String),
    Failed(GitOutcome),
}

/// One cancellable refresh of panel submodule pointers and checkout state.
#[derive(Debug)]
pub struct PanelSubmoduleScan {
    pub diffs: Result<Vec<SubmoduleDiff>, PanelGitRead<()>>,
    pub states: Result<Vec<SubmoduleState>, PanelGitRead<()>>,
}

fn is_supported_authority(loc: &GitLoc) -> bool {
    match loc {
        GitLoc::Local(_) => cfg!(unix),
        GitLoc::Provider { .. } => crate::bridge::for_loc(loc)
            .is_some_and(|bridge| bridge.supports_verified_panel_process_tree_cleanup()),
        GitLoc::Remote { .. } => false,
    }
}

fn cancelled(cancel: &AtomicBool) -> bool {
    cancel.load(std::sync::atomic::Ordering::Acquire)
}

fn completed_after_cancel(
    cancel: &AtomicBool,
    outcome: &crate::bridge::CancellableExecOutcome,
) -> bool {
    cancelled(cancel) && matches!(outcome, crate::bridge::CancellableExecOutcome::Completed(_))
}

fn valid_revision(revision: &str) -> bool {
    !revision.is_empty() && !revision.starts_with('-')
}

fn command_text(
    loc: &GitLoc,
    args: &[&str],
    policy: &GitPolicy,
    cancel: &AtomicBool,
) -> Result<String, PanelGitRead<()>> {
    if !is_supported_authority(loc) {
        return Err(PanelGitRead::Unavailable);
    }
    if cancelled(cancel) {
        return Err(PanelGitRead::Cancelled);
    }
    let outcome = match loc {
        GitLoc::Local(_) => {
            let guarded_args = read_argv(loc, args);
            loc.git_run_env_confirmed(&[("GIT_NO_LAZY_FETCH", "1")], &guarded_args, policy, cancel)
        }
        GitLoc::Provider { .. } => return bridge_command_text(loc, args, policy, cancel),
        GitLoc::Remote { .. } => return Err(PanelGitRead::Unavailable),
    };
    if cancelled(cancel) && outcome.is_success() {
        return Err(PanelGitRead::Cancelled);
    }
    match outcome {
        GitOutcome::Ok(bytes) => String::from_utf8(bytes)
            .map_err(|_| PanelGitRead::InvalidOutput("Git output is not valid UTF-8".into())),
        GitOutcome::EmptyOk => Ok(String::new()),
        GitOutcome::OutputLimit(_) => Err(PanelGitRead::Truncated),
        GitOutcome::Timeout => Err(PanelGitRead::TimedOut),
        GitOutcome::Cancelled => Err(PanelGitRead::Cancelled),
        GitOutcome::Supervise(message) => Err(PanelGitRead::SupervisionFailure(message)),
        other => Err(PanelGitRead::Failed(other)),
    }
}

fn bridge_command_text(
    loc: &GitLoc,
    args: &[&str],
    policy: &GitPolicy,
    cancel: &AtomicBool,
) -> Result<String, PanelGitRead<()>> {
    use crate::bridge::{BridgeCancelHandle, CancellableExecOutcome};
    let Some(bridge) = crate::bridge::for_loc(loc) else {
        return Err(PanelGitRead::Unavailable);
    };
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push("git");
    argv.extend(["-c", "core.fsmonitor=false"]);
    argv.extend_from_slice(args);
    let workdir = loc.path();
    let env = vec![("GIT_NO_LAZY_FETCH".to_owned(), "1".to_owned())];
    let bridge_cancel = BridgeCancelHandle::default();
    let result = bridge
        .exec_read_cancellable_while_with_limits(
            &argv,
            Some(&workdir),
            &env,
            &bridge_cancel,
            policy.deadline,
            policy.stdout_cap,
            || cancelled(cancel),
        )
        .map_err(|error| PanelGitRead::SupervisionFailure(error.to_string()))?;
    if completed_after_cancel(cancel, &result) {
        return Err(PanelGitRead::Cancelled);
    }
    match result {
        CancellableExecOutcome::Unavailable => Err(PanelGitRead::Unavailable),
        CancellableExecOutcome::TimedOut => Err(PanelGitRead::TimedOut),
        CancellableExecOutcome::Truncated => Err(PanelGitRead::Truncated),
        CancellableExecOutcome::Canceled => Err(PanelGitRead::Cancelled),
        CancellableExecOutcome::Completed(result) if result.stdout_truncated => {
            Err(PanelGitRead::Truncated)
        }
        CancellableExecOutcome::Completed(result) if result.exit != 0 => {
            Err(PanelGitRead::Failed(GitOutcome::Exit {
                code: Some(result.exit),
                stderr_tail: result.stderr,
            }))
        }
        CancellableExecOutcome::Completed(result) => String::from_utf8(
            result
                .stdout_bytes()
                .map_err(|error| PanelGitRead::Io(error.to_string()))?,
        )
        .map_err(|_| PanelGitRead::InvalidOutput("Git output is not valid UTF-8".into())),
    }
}

fn promote<T>(error: PanelGitRead<()>) -> PanelGitRead<T> {
    match error {
        PanelGitRead::Unavailable => PanelGitRead::Unavailable,
        PanelGitRead::Truncated => PanelGitRead::Truncated,
        PanelGitRead::TimedOut => PanelGitRead::TimedOut,
        PanelGitRead::Cancelled => PanelGitRead::Cancelled,
        PanelGitRead::InvalidOutput(message) => PanelGitRead::InvalidOutput(message),
        PanelGitRead::Io(message) => PanelGitRead::Io(message),
        PanelGitRead::SupervisionFailure(message) => PanelGitRead::SupervisionFailure(message),
        PanelGitRead::Failed(outcome) => PanelGitRead::Failed(outcome),
        PanelGitRead::Ready(()) => unreachable!("only errors are promoted"),
    }
}

/// Read one changed file's bounded inline hunks using the supplied shared cancel handle.
pub fn panel_hunks(
    loc: &GitLoc,
    base: &str,
    path: &str,
    max_lines: usize,
    policy: &GitPolicy,
    cancel: &AtomicBool,
) -> PanelGitRead<Vec<Hunk>> {
    if !is_supported_authority(loc) {
        return PanelGitRead::Unavailable;
    }
    if !valid_revision(base) {
        return PanelGitRead::InvalidOutput("invalid revision operand".into());
    }
    let args = [
        "--literal-pathspecs",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "-U3",
        base,
        "--",
        path,
    ];
    let diff = command_text(loc, &args, policy, cancel);
    let diff = match diff {
        Err(PanelGitRead::Failed(original)) if base == "HEAD" => {
            match command_text(
                loc,
                &["rev-parse", "--verify", "--quiet", "HEAD"],
                policy,
                cancel,
            ) {
                Ok(_) => Err(PanelGitRead::Failed(original)),
                Err(PanelGitRead::Failed(GitOutcome::Exit { code: Some(1), .. })) => {
                    let format = match command_text(
                        loc,
                        &["rev-parse", "--show-object-format"],
                        policy,
                        cancel,
                    ) {
                        Ok(format) => format,
                        Err(error) => return promote(error),
                    };
                    let empty_tree = super::empty_tree_oid(format.trim());
                    command_text(
                        loc,
                        &[
                            "--literal-pathspecs",
                            "diff",
                            "--no-ext-diff",
                            "--no-textconv",
                            "--no-color",
                            "-U3",
                            empty_tree,
                            "--",
                            path,
                        ],
                        policy,
                        cancel,
                    )
                }
                Err(error) => return promote(error),
            }
        }
        result => result,
    };
    match diff {
        Ok(_) if cancelled(cancel) => PanelGitRead::Cancelled,
        Ok(diff) => PanelGitRead::Ready(parse_unified_hunks(&diff, max_lines)),
        Err(error) => promote(error),
    }
}

/// Read a bounded local-object summary for a submodule pointer transition.
pub fn panel_submodule_preview(
    loc: &GitLoc,
    old: &str,
    new: &str,
    limit: usize,
    policy: &GitPolicy,
    cancel: &AtomicBool,
) -> PanelGitRead<SubmoduleSummary> {
    if !is_supported_authority(loc) {
        return PanelGitRead::Unavailable;
    }
    if !valid_revision(old) || !valid_revision(new) {
        return PanelGitRead::InvalidOutput("invalid revision operand".into());
    }
    if cancelled(cancel) {
        return PanelGitRead::Cancelled;
    }
    if old == new {
        if cancelled(cancel) {
            return PanelGitRead::Cancelled;
        }
        return if cancelled(cancel) {
            PanelGitRead::Cancelled
        } else {
            PanelGitRead::Ready(SubmoduleSummary::bounded(
                SubmoduleDirection::Unknown,
                Vec::new(),
                limit,
                false,
            ))
        };
    }
    for pointer in [old, new] {
        match command_text(
            loc,
            &["cat-file", "-e", &format!("{pointer}^{{commit}}")],
            policy,
            cancel,
        ) {
            Ok(_) => {}
            Err(PanelGitRead::Failed(GitOutcome::Exit { code: Some(1), .. })) => {
                if cancelled(cancel) {
                    return PanelGitRead::Cancelled;
                }
                return PanelGitRead::Ready(SubmoduleSummary::bounded(
                    SubmoduleDirection::Unknown,
                    Vec::new(),
                    limit,
                    true,
                ));
            }
            Err(error) => return promote(error),
        }
    }
    let old_is_ancestor = match command_text(
        loc,
        &["merge-base", "--is-ancestor", old, new],
        policy,
        cancel,
    ) {
        Ok(_) => Some(true),
        Err(PanelGitRead::Failed(GitOutcome::Exit { code: Some(1), .. })) => Some(false),
        Err(error) => return promote(error),
    };
    let new_is_ancestor = match command_text(
        loc,
        &["merge-base", "--is-ancestor", new, old],
        policy,
        cancel,
    ) {
        Ok(_) => Some(true),
        Err(PanelGitRead::Failed(GitOutcome::Exit { code: Some(1), .. })) => Some(false),
        Err(error) => return promote(error),
    };
    let direction = direction_from_ancestors(AncestorFacts {
        old_is_ancestor,
        new_is_ancestor,
    });
    if direction == SubmoduleDirection::Unknown {
        if cancelled(cancel) {
            return PanelGitRead::Cancelled;
        }
        return PanelGitRead::Ready(SubmoduleSummary::bounded(
            direction,
            Vec::new(),
            limit,
            true,
        ));
    }
    let (from, to) = if direction == SubmoduleDirection::Rewind {
        (new, old)
    } else {
        (old, new)
    };
    let cap = limit.min(SubmoduleSummary::DEFAULT_LIMIT).saturating_add(1);
    let cap = cap.to_string();
    let range = format!("{from}..{to}");
    match command_text(
        loc,
        &[
            "--no-pager",
            "log",
            "--no-show-signature",
            "--format=%h",
            "--max-count",
            &cap,
            &range,
        ],
        policy,
        cancel,
    ) {
        Ok(_) if cancelled(cancel) => PanelGitRead::Cancelled,
        Ok(output) => PanelGitRead::Ready(SubmoduleSummary::bounded(
            direction,
            output
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect(),
            limit,
            false,
        )),
        Err(error) => promote(error),
    }
}

/// Scan local superproject gitlink metadata, checking the same cancel handle between commands.
pub fn panel_submodule_scan(
    loc: &GitLoc,
    base: &str,
    policy: &GitPolicy,
    cancel: &AtomicBool,
) -> PanelGitRead<PanelSubmoduleScan> {
    if !is_supported_authority(loc) {
        return PanelGitRead::Unavailable;
    }
    if !valid_revision(base) {
        return PanelGitRead::InvalidOutput("invalid revision operand".into());
    }
    panel_submodule_scan_with(loc, base, policy, cancel, |args| {
        command_text(loc, args, policy, cancel)
    })
}

fn panel_submodule_scan_with(
    loc: &GitLoc,
    base: &str,
    _policy: &GitPolicy,
    cancel: &AtomicBool,
    mut read: impl FnMut(&[&str]) -> Result<String, PanelGitRead<()>>,
) -> PanelGitRead<PanelSubmoduleScan> {
    if !is_supported_authority(loc) {
        return PanelGitRead::Unavailable;
    }
    if !valid_revision(base) {
        return PanelGitRead::InvalidOutput("invalid revision operand".into());
    }
    let mut diff_args = vec!["-c", "core.quotePath=false", "diff"];
    if base == "HEAD" {
        diff_args.push("--cached");
    }
    diff_args.extend(["--raw", "-z", "--no-renames", "--abbrev=64", base]);
    if cancelled(cancel) {
        return PanelGitRead::Cancelled;
    }
    let diff_output = match read(&diff_args) {
        Ok(output) => output,
        Err(error) => return promote(error),
    };
    let diffs = submodule::parse_raw_diffs(&diff_output)
        .map_err(|error| PanelGitRead::InvalidOutput(error.to_string()));
    if cancelled(cancel) {
        return PanelGitRead::Cancelled;
    }
    let gitmodules: Result<Option<String>, PanelGitRead<()>> =
        match read(&["ls-files", "--error-unmatch", "--", ".gitmodules"]) {
            Ok(_) => match loc {
                GitLoc::Local(root) => std::fs::read_to_string(root.join(".gitmodules"))
                    .map(Some)
                    .map_err(|error| PanelGitRead::Io(error.to_string())),
                GitLoc::Provider { .. } => read(&["show", ":.gitmodules"]).map(Some),
                GitLoc::Remote { .. } => Err(PanelGitRead::Unavailable),
            },
            Err(PanelGitRead::Failed(GitOutcome::Exit { code: Some(1), .. })) => Ok(None),
            Err(error) => Err(error),
        };
    let gitmodules = match gitmodules {
        Ok(gitmodules) => gitmodules,
        Err(error) => {
            return PanelGitRead::Ready(PanelSubmoduleScan {
                diffs,
                states: Err(error),
            });
        }
    };
    let Some(gitmodules) = gitmodules else {
        if cancelled(cancel) {
            return PanelGitRead::Cancelled;
        }
        return PanelGitRead::Ready(PanelSubmoduleScan {
            diffs,
            states: Ok(Vec::new()),
        });
    };
    if cancelled(cancel) {
        return PanelGitRead::Cancelled;
    }
    let recorded_output = match read(&["ls-files", "--stage", "-z", "--"]) {
        Ok(output) => output,
        Err(error) => {
            return PanelGitRead::Ready(PanelSubmoduleScan {
                diffs,
                states: Err(error),
            });
        }
    };
    let recorded = match submodule::parse_stage_gitlinks(&recorded_output) {
        Ok(recorded) => recorded,
        Err(error) => {
            return PanelGitRead::Ready(PanelSubmoduleScan {
                diffs,
                states: Err(PanelGitRead::InvalidOutput(error.to_string())),
            });
        }
    };
    let states = match submodule::metadata_states(
        loc,
        &gitmodules,
        &recorded,
        diffs.as_deref().unwrap_or(&[]),
    ) {
        Ok(states) => states,
        Err(error) => {
            return PanelGitRead::Ready(PanelSubmoduleScan {
                diffs,
                states: Err(PanelGitRead::InvalidOutput(error.to_string())),
            });
        }
    };
    if cancelled(cancel) {
        PanelGitRead::Cancelled
    } else {
        PanelGitRead::Ready(PanelSubmoduleScan {
            diffs,
            states: Ok(states),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, sync::atomic::AtomicBool, time::Duration};

    use super::*;

    fn policy() -> GitPolicy {
        GitPolicy::read(Duration::from_secs(2))
    }

    fn init_repo(path: &std::path::Path) {
        crate::git::testutil::git_in(path, &["init", "-q", "-b", "main"]);
    }

    #[test]
    fn panel_reads_return_unavailable_without_spawning_for_remote_authorities() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("provider-was-run");
        let control = vec![
            "/bin/sh".into(),
            "-c".into(),
            format!("touch {}; exec \"$@\"", marker.display()),
            "--".into(),
        ];
        let loc = GitLoc::provider(control, "/workspace");
        let cancel = AtomicBool::new(false);
        assert!(matches!(
            panel_hunks(&loc, "HEAD", "src/a.rs", 16, &policy(), &cancel),
            PanelGitRead::Unavailable
        ));
        assert!(matches!(
            panel_submodule_preview(&loc, "old", "new", 8, &policy(), &cancel),
            PanelGitRead::Unavailable
        ));
        assert!(matches!(
            panel_submodule_scan(&loc, "HEAD", &policy(), &cancel),
            PanelGitRead::Unavailable
        ));
        assert!(
            !marker.exists(),
            "unsupported provider must not be dispatched"
        );
    }

    #[test]
    fn panel_hunks_preserve_timeout_and_cancellation_outcomes() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/a.rs"), "before\n").unwrap();
        assert!(
            thegn_core::util::git_cmd(dir.path())
                .args(["add", "src/a.rs"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            thegn_core::util::git_cmd(dir.path())
                .args([
                    "-c",
                    "user.name=Panel fixture",
                    "-c",
                    "user.email=panel@example.invalid",
                    "commit",
                    "-qm",
                    "fixture",
                ])
                .status()
                .unwrap()
                .success()
        );
        fs::write(dir.path().join("src/a.rs"), "after\n").unwrap();
        let loc = GitLoc::Local(dir.path().to_path_buf());
        let cancel = AtomicBool::new(false);
        let timeout = GitPolicy {
            deadline: Duration::ZERO,
            ..policy()
        };
        assert!(matches!(
            panel_hunks(&loc, "HEAD", "src/a.rs", 16, &timeout, &cancel),
            PanelGitRead::TimedOut
        ));
        let cancel = AtomicBool::new(true);
        assert!(matches!(
            panel_hunks(&loc, "HEAD", "src/a.rs", 16, &policy(), &cancel),
            PanelGitRead::Cancelled
        ));
    }

    #[test]
    fn panel_hunk_output_limit_is_not_an_empty_success() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        fs::write(dir.path().join("sample.rs"), "before\n").unwrap();
        assert!(
            thegn_core::util::git_cmd(dir.path())
                .args(["add", "sample.rs"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            thegn_core::util::git_cmd(dir.path())
                .args([
                    "-c",
                    "user.name=Panel fixture",
                    "-c",
                    "user.email=panel@example.invalid",
                    "commit",
                    "-qm",
                    "fixture",
                ])
                .status()
                .unwrap()
                .success()
        );
        fs::write(dir.path().join("sample.rs"), "after\n").unwrap();
        let loc = GitLoc::Local(dir.path().to_path_buf());
        let cancel = AtomicBool::new(false);
        let tiny = GitPolicy {
            stdout_cap: 1,
            ..policy()
        };
        assert!(matches!(
            panel_hunks(&loc, "HEAD", "sample.rs", 16, &tiny, &cancel),
            PanelGitRead::Truncated
        ));
    }

    #[test]
    fn panel_hunk_git_failure_is_not_an_empty_success() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let loc = GitLoc::Local(dir.path().to_path_buf());
        let cancel = AtomicBool::new(false);
        assert!(matches!(
            panel_hunks(
                &loc,
                "missing-revision",
                "sample.rs",
                16,
                &policy(),
                &cancel
            ),
            PanelGitRead::Failed(GitOutcome::Exit { .. })
        ));
    }

    #[test]
    fn panel_reads_reject_option_like_revisions_before_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let loc = GitLoc::Local(dir.path().to_path_buf());
        let cancel = AtomicBool::new(false);
        let attack = format!("--output={}", dir.path().join("panel-owned").display());
        assert!(matches!(
            panel_hunks(&loc, &attack, "src/a.rs", 16, &policy(), &cancel),
            PanelGitRead::InvalidOutput(_)
        ));
        assert!(matches!(
            panel_submodule_preview(&loc, &attack, "HEAD", 8, &policy(), &cancel),
            PanelGitRead::InvalidOutput(_)
        ));
        assert!(!dir.path().join("panel-owned").exists());
    }

    #[test]
    fn panel_hunk_path_is_a_literal_pathspec() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let path = "file[1].txt";
        fs::write(dir.path().join(path), "before\n").unwrap();
        assert!(
            thegn_core::util::git_cmd(dir.path())
                .args(["add", "--", path])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            thegn_core::util::git_cmd(dir.path())
                .args([
                    "-c",
                    "user.name=Panel fixture",
                    "-c",
                    "user.email=panel@example.invalid",
                    "commit",
                    "-qm",
                    "fixture",
                ])
                .status()
                .unwrap()
                .success()
        );
        fs::write(dir.path().join(path), "after\n").unwrap();
        let result = panel_hunks(
            &GitLoc::Local(dir.path().to_path_buf()),
            "HEAD",
            path,
            16,
            &policy(),
            &AtomicBool::new(false),
        );
        assert!(matches!(result, PanelGitRead::Ready(hunks) if !hunks.is_empty()));
    }

    #[test]
    fn panel_hunks_fall_back_to_object_format_empty_tree_on_unborn_head() {
        let repo = crate::git::testutil::TestRepo::new("panel-hunks-unborn");
        fs::write(repo.dir.join("new.txt"), "one\ntwo\n").unwrap();
        crate::git::testutil::git_in(&repo.dir, &["add", "new.txt"]);
        let result = panel_hunks(
            &GitLoc::Local(repo.dir.clone()),
            "HEAD",
            "new.txt",
            16,
            &policy(),
            &AtomicBool::new(false),
        );
        assert!(
            matches!(result, PanelGitRead::Ready(hunks) if hunks.len() == 1 && hunks[0].lines == vec![('+', "one".into()), ('+', "two".into())])
        );
    }

    #[test]
    fn acknowledged_completed_provider_response_is_discarded_after_owner_cancel() {
        let completed =
            crate::bridge::CancellableExecOutcome::Completed(crate::bridge::ExecResult {
                stdout: String::new(),
                stdout_b64: Some(String::new()),
                stderr: String::new(),
                exit: 0,
                stdout_truncated: false,
                stderr_truncated: false,
            });
        let cancel = AtomicBool::new(false);
        assert!(!completed_after_cancel(&cancel, &completed));
        cancel.store(true, std::sync::atomic::Ordering::Release);
        assert!(completed_after_cancel(&cancel, &completed));
    }

    #[test]
    fn panel_submodule_scan_stops_when_cancelled_between_commands() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        fs::write(dir.path().join(".gitmodules"), "").unwrap();
        let loc = GitLoc::Local(dir.path().to_path_buf());
        let cancel = AtomicBool::new(false);
        let mut calls = 0;
        let result = panel_submodule_scan_with(&loc, "HEAD", &policy(), &cancel, |_| {
            calls += 1;
            if calls == 1 {
                cancel.store(true, std::sync::atomic::Ordering::Release);
                Ok(String::new())
            } else {
                Ok(String::new())
            }
        });
        assert!(matches!(result, PanelGitRead::Cancelled));
        assert_eq!(calls, 1, "the scan must not dispatch its next command");
    }

    #[test]
    fn panel_submodule_scan_cancellation_before_dispatch_runs_no_command() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let loc = GitLoc::Local(dir.path().to_path_buf());
        let cancel = AtomicBool::new(true);
        let calls = std::cell::Cell::new(0);
        let result = panel_submodule_scan_with(&loc, "HEAD", &policy(), &cancel, |_| {
            calls.set(calls.get() + 1);
            Ok(String::new())
        });
        assert!(matches!(result, PanelGitRead::Cancelled));
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn panel_submodule_scan_cancellation_during_last_command_discards_result() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        fs::write(dir.path().join(".gitmodules"), "").unwrap();
        let loc = GitLoc::Local(dir.path().to_path_buf());
        let cancel = AtomicBool::new(false);
        let calls = std::cell::Cell::new(0);
        let result = panel_submodule_scan_with(&loc, "HEAD", &policy(), &cancel, |_| {
            let call = calls.get() + 1;
            calls.set(call);
            if call == 3 {
                cancel.store(true, std::sync::atomic::Ordering::Release);
            }
            Ok(String::new())
        });
        assert!(matches!(result, PanelGitRead::Cancelled));
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn panel_submodule_scan_keeps_pointer_diff_when_state_read_fails() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        fs::write(dir.path().join(".gitmodules"), "").unwrap();
        let loc = GitLoc::Local(dir.path().to_path_buf());
        let cancel = AtomicBool::new(false);
        let calls = std::cell::Cell::new(0);
        let result = panel_submodule_scan_with(&loc, "HEAD", &policy(), &cancel, |_| {
            let call = calls.get() + 1;
            calls.set(call);
            if call <= 2 {
                Ok(String::new())
            } else {
                Err(PanelGitRead::Failed(GitOutcome::Exit {
                    code: Some(2),
                    stderr_tail: "index read failed".into(),
                }))
            }
        });
        assert!(matches!(
            result,
            PanelGitRead::Ready(PanelSubmoduleScan {
                diffs: Ok(diffs),
                states: Err(PanelGitRead::Failed(GitOutcome::Exit { code: Some(2), .. }))
            }) if diffs.is_empty()
        ));
    }

    #[test]
    fn panel_submodule_scan_joins_metadata_on_complete_spaced_submodule_path() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(".gitmodules"),
            "[submodule \"my lib\"]\n\tpath = vendor/my lib\n\turl = ./vendor/my-lib\n",
        )
        .unwrap();
        let loc = GitLoc::Local(dir.path().to_path_buf());
        let old_sha = "a".repeat(40);
        let new_sha = "b".repeat(40);
        let recorded_sha = "c".repeat(40);
        let diff_output = format!(":160000 160000 {old_sha} {new_sha} M\0vendor/my lib\0");
        let stage_output = format!("160000 {recorded_sha} 0\tvendor/my lib\0");
        let cancel = AtomicBool::new(false);
        let result = panel_submodule_scan_with(&loc, "HEAD", &policy(), &cancel, |args| {
            if args.contains(&"diff") {
                Ok(diff_output.clone())
            } else if args.contains(&"--stage") {
                Ok(stage_output.clone())
            } else {
                Ok(String::new())
            }
        });
        let PanelGitRead::Ready(scan) = result else {
            panic!("expected a ready submodule scan, got {result:?}");
        };
        assert_eq!(
            scan.diffs.unwrap(),
            vec![thegn_core::submodule::SubmoduleDiff {
                path: "vendor/my lib".into(),
                old_sha,
                new_sha,
                kind: thegn_core::submodule::SubmoduleDiffKind::Changed,
            }]
        );
        assert_eq!(
            scan.states.unwrap(),
            vec![SubmoduleState {
                path: "vendor/my lib".into(),
                recorded_sha,
                checked_out_sha: String::new(),
                initialized: false,
                dirty: true,
                untracked: false,
                pointer: thegn_core::submodule::SubmodulePointer::Moved,
            }]
        );
    }

    #[test]
    fn panel_submodule_scan_distinguishes_absent_and_unreadable_gitmodules() {
        let absent = tempfile::tempdir().unwrap();
        init_repo(absent.path());
        let loc = GitLoc::Local(absent.path().to_path_buf());
        let calls = std::cell::Cell::new(0);
        let result =
            panel_submodule_scan_with(&loc, "HEAD", &policy(), &AtomicBool::new(false), |_| {
                let call = calls.get() + 1;
                calls.set(call);
                if call == 2 {
                    Err(PanelGitRead::Failed(GitOutcome::Exit {
                        code: Some(1),
                        stderr_tail: String::new(),
                    }))
                } else {
                    Ok(String::new())
                }
            });
        assert!(
            matches!(result, PanelGitRead::Ready(PanelSubmoduleScan { states: Ok(states), .. }) if states.is_empty())
        );

        let unreadable = tempfile::tempdir().unwrap();
        init_repo(unreadable.path());
        fs::create_dir(unreadable.path().join(".gitmodules")).unwrap();
        let loc = GitLoc::Local(unreadable.path().to_path_buf());
        let result =
            panel_submodule_scan_with(&loc, "HEAD", &policy(), &AtomicBool::new(false), |_| {
                Ok(String::new())
            });
        assert!(matches!(
            result,
            PanelGitRead::Ready(PanelSubmoduleScan {
                states: Err(PanelGitRead::Io(_)),
                ..
            })
        ));
    }

    #[test]
    fn panel_submodule_scan_does_not_run_nested_clean_filters() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let sub = dir.path().join("sub");
        fs::create_dir_all(&sub).unwrap();
        crate::git::testutil::git_in(&sub, &["init", "-q", "-b", "main"]);
        fs::write(sub.join("tracked.txt"), "initial\n").unwrap();
        crate::git::testutil::git_in(&sub, &["add", "tracked.txt"]);
        crate::git::testutil::git_in(&sub, &["commit", "-q", "-m", "initial"]);
        fs::write(sub.join(".gitattributes"), "tracked.txt filter=canary\n").unwrap();
        crate::git::testutil::git_in(&sub, &["add", ".gitattributes"]);
        crate::git::testutil::git_in(&sub, &["commit", "-q", "-m", "filter attribute"]);
        let marker = dir.path().join("clean-filter-ran");
        let filter = dir.path().join("clean-filter.sh");
        fs::write(
            &filter,
            format!("#!/bin/sh\ntouch '{}'\ncat\n", marker.display()),
        )
        .unwrap();
        crate::git::testutil::git_in(
            &sub,
            &[
                "config",
                "filter.canary.clean",
                &format!("sh '{}'", filter.display()),
            ],
        );
        fs::write(sub.join("tracked.txt"), "changed\n").unwrap();
        fs::write(
            dir.path().join(".gitmodules"),
            "[submodule \"sub\"]\n\tpath = sub\n\turl = ./sub\n",
        )
        .unwrap();
        crate::git::testutil::git_in(dir.path(), &["add", ".gitmodules", "sub"]);
        crate::git::testutil::git_in(dir.path(), &["commit", "-q", "-m", "add submodule"]);

        let loc = GitLoc::Local(dir.path().to_path_buf());
        let cancel = AtomicBool::new(false);
        let mut commands = Vec::new();
        assert!(matches!(
            panel_submodule_scan_with(&loc, "HEAD", &policy(), &cancel, |args| {
                commands.push(args.iter().map(ToString::to_string).collect::<Vec<_>>());
                command_text(&loc, args, &policy(), &cancel)
            }),
            PanelGitRead::Ready(_)
        ));
        assert!(
            commands
                .iter()
                .all(|args| args.as_slice() != ["submodule", "status"]),
            "panel scan must not invoke nested submodule status"
        );
        assert!(
            !marker.exists(),
            "panel scan must not run a nested clean filter"
        );
    }
}
