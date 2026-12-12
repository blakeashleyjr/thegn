//! Bounded, cancellable local Git reads used to enrich the changes panel.

use std::sync::atomic::AtomicBool;

use thegn_core::{
    git_run::{GitOutcome, GitPolicy},
    remote::GitLoc,
    submodule::{
        AncestorFacts, SubmoduleDiff, SubmoduleDirection, SubmoduleState, SubmoduleSummary,
        direction_from_ancestors, parse_submodule_status,
    },
};

use super::{Hunk, parse_unified_hunks, submodule};

/// A panel read result that keeps resource and cancellation outcomes explicit.
#[derive(Debug)]
pub enum PanelGitRead<T> {
    Ready(T),
    Unavailable,
    Truncated,
    TimedOut,
    Cancelled,
    InvalidOutput(String),
    Failed(GitOutcome),
}

/// One cancellable refresh of panel submodule pointers and checkout state.
#[derive(Debug)]
pub struct PanelSubmoduleScan {
    pub diffs: Vec<SubmoduleDiff>,
    pub states: Vec<SubmoduleState>,
}

fn is_local(loc: &GitLoc) -> bool {
    matches!(loc, GitLoc::Local(_))
}

fn command_text(
    loc: &GitLoc,
    args: &[&str],
    policy: &GitPolicy,
    cancel: &AtomicBool,
) -> Result<String, PanelGitRead<()>> {
    if !is_local(loc) {
        return Err(PanelGitRead::Unavailable);
    }
    let outcome = loc.git_run(args, policy, cancel);
    match outcome {
        GitOutcome::Ok(bytes) => String::from_utf8(bytes)
            .map_err(|_| PanelGitRead::InvalidOutput("Git output is not valid UTF-8".into())),
        GitOutcome::EmptyOk => Ok(String::new()),
        GitOutcome::OutputLimit(_) => Err(PanelGitRead::Truncated),
        GitOutcome::Timeout => Err(PanelGitRead::TimedOut),
        GitOutcome::Cancelled => Err(PanelGitRead::Cancelled),
        other => Err(PanelGitRead::Failed(other)),
    }
}

fn promote<T>(error: PanelGitRead<()>) -> PanelGitRead<T> {
    match error {
        PanelGitRead::Unavailable => PanelGitRead::Unavailable,
        PanelGitRead::Truncated => PanelGitRead::Truncated,
        PanelGitRead::TimedOut => PanelGitRead::TimedOut,
        PanelGitRead::Cancelled => PanelGitRead::Cancelled,
        PanelGitRead::InvalidOutput(message) => PanelGitRead::InvalidOutput(message),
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
    let args = [
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "-U3",
        base,
        "--",
        path,
    ];
    match command_text(loc, &args, policy, cancel) {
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
    if !is_local(loc) {
        return PanelGitRead::Unavailable;
    }
    if old == new {
        return PanelGitRead::Ready(SubmoduleSummary::bounded(
            SubmoduleDirection::Unknown,
            Vec::new(),
            limit,
            false,
        ));
    }
    let old_is_ancestor = match command_text(
        loc,
        &["merge-base", "--is-ancestor", old, new],
        policy,
        cancel,
    ) {
        Ok(_) => Some(true),
        Err(PanelGitRead::Failed(GitOutcome::Exit { code: Some(1), .. })) => Some(false),
        Err(PanelGitRead::Failed(GitOutcome::Exit { .. })) => None,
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
        Err(PanelGitRead::Failed(GitOutcome::Exit { .. })) => None,
        Err(error) => return promote(error),
    };
    let direction = direction_from_ancestors(AncestorFacts {
        old_is_ancestor,
        new_is_ancestor,
    });
    if direction == SubmoduleDirection::Unknown {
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
        &["log", "--format=%h", "--max-count", &cap, &range],
        policy,
        cancel,
    ) {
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

/// Scan local submodule diffs and status, checking the same cancel handle between commands.
pub fn panel_submodule_scan(
    loc: &GitLoc,
    base: &str,
    policy: &GitPolicy,
    cancel: &AtomicBool,
) -> PanelGitRead<PanelSubmoduleScan> {
    panel_submodule_scan_with(loc, base, |args| command_text(loc, args, policy, cancel))
}

fn panel_submodule_scan_with(
    loc: &GitLoc,
    base: &str,
    mut read: impl FnMut(&[&str]) -> Result<String, PanelGitRead<()>>,
) -> PanelGitRead<PanelSubmoduleScan> {
    if !is_local(loc) {
        return PanelGitRead::Unavailable;
    }
    let diff_args = [
        "-c",
        "core.quotePath=false",
        "diff",
        "--raw",
        "-z",
        "--no-renames",
        "--abbrev=64",
        base,
    ];
    let diff_output = match read(&diff_args) {
        Ok(output) => output,
        Err(error) => return promote(error),
    };
    let diffs = match submodule::parse_raw_diffs(&diff_output) {
        Ok(diffs) => diffs,
        Err(error) => return PanelGitRead::InvalidOutput(error.to_string()),
    };
    let GitLoc::Local(root) = loc else {
        return PanelGitRead::Unavailable;
    };
    if !root.join(".gitmodules").is_file() {
        return PanelGitRead::Ready(PanelSubmoduleScan {
            diffs,
            states: Vec::new(),
        });
    }
    let status_output = match read(&["submodule", "status", "--recursive"]) {
        Ok(output) => output,
        Err(error) => return promote(error),
    };
    let ordinary_output = match read(&["status", "--porcelain=v1", "-z", "--no-renames"]) {
        Ok(output) => output,
        Err(error) => return promote(error),
    };
    let ordinary_status = match super::parse_status_porcelain(&ordinary_output) {
        Ok(status) => status,
        Err(error) => return PanelGitRead::InvalidOutput(error.to_string()),
    };
    let recorded_output = match read(&["ls-files", "--stage", "-z", "--"]) {
        Ok(output) => output,
        Err(error) => return promote(error),
    };
    let recorded = match submodule::parse_stage_gitlinks(&recorded_output) {
        Ok(recorded) => recorded,
        Err(error) => return PanelGitRead::InvalidOutput(error.to_string()),
    };
    let mut states = match parse_submodule_status(&status_output) {
        Ok(states) => states,
        Err(error) => return PanelGitRead::InvalidOutput(error),
    };
    for state in &mut states {
        if let Some(sha) = recorded.get(&state.path) {
            state.recorded_sha.clone_from(sha);
        }
        let (dirty, untracked) = submodule::status_marks_submodule(&ordinary_status, &state.path);
        state.dirty = dirty;
        state.untracked = untracked;
        if state.initialized && !state.checked_out_sha.is_empty() {
            state.pointer = thegn_core::submodule::classify_pointer(
                &state.recorded_sha,
                &state.checked_out_sha,
                true,
                state.pointer == thegn_core::submodule::SubmodulePointer::Conflict,
                AncestorFacts::default(),
            );
        }
    }
    PanelGitRead::Ready(PanelSubmoduleScan { diffs, states })
}

#[cfg(test)]
mod tests {
    use std::{fs, sync::atomic::AtomicBool, time::Duration};

    use super::*;

    fn policy() -> GitPolicy {
        GitPolicy::read(Duration::from_secs(2))
    }

    fn init_repo(path: &std::path::Path) {
        fs::create_dir_all(path).unwrap();
        assert!(
            thegn_core::util::git_cmd(path)
                .args(["-c", "commit.gpgsign=false", "init", "-q"])
                .status()
                .unwrap()
                .success()
        );
    }

    #[test]
    fn panel_reads_return_unavailable_without_spawning_for_remote_authorities() {
        let loc = GitLoc::provider(vec!["false".into()], "/workspace");
        let cancel = AtomicBool::new(false);
        let before = thegn_core::util::core_git_spawn_count();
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
        assert_eq!(thegn_core::util::core_git_spawn_count(), before);
    }

    #[test]
    fn panel_hunks_preserve_timeout_and_cancellation_outcomes() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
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
    fn panel_submodule_scan_stops_when_cancelled_between_commands() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        fs::write(dir.path().join(".gitmodules"), "").unwrap();
        let loc = GitLoc::Local(dir.path().to_path_buf());
        let cancel = AtomicBool::new(false);
        let mut calls = 0;
        let result = panel_submodule_scan_with(&loc, "HEAD", |_| {
            calls += 1;
            if calls == 1 {
                cancel.store(true, std::sync::atomic::Ordering::Release);
                Ok(String::new())
            } else {
                Err(PanelGitRead::Cancelled)
            }
        });
        assert!(matches!(result, PanelGitRead::Cancelled));
        assert_eq!(calls, 2, "the scan must stop before its third read");
    }
}
