//! Plausible review data used by demo scenes and surface tests.

use crate::net::review::ReviewSnapshot;
use crate::surfaces::{
    checks::Check,
    pr::{Comment, PullRequest, Reviewer},
    queues::{Issue, QueueRow},
};

pub fn snapshot() -> ReviewSnapshot {
    let check = |workflow: &str, name: &str, state: &str, secs: Option<u64>, log: &str| {
        let mut check = Check {
            id: format!("{workflow}-{name}"),
            run_id: Some("run-2171".into()),
            job_id: Some(name.into()),
            workflow: workflow.into(),
            name: name.into(),
            state: state.into(),
            duration_seconds: secs,
            log: Some(log.into()),
            run_state: state.into(),
            ..Check::default()
        };
        // The demo provider can rerun, rerun only failures and cancel.
        let caps = thegn_proto::control_dto::CiControlCaps {
            trigger: false,
            rerun_all: true,
            rerun_failed: true,
            rerun_failed_or_canceled: false,
            cancel: true,
        };
        check.controls =
            crate::surfaces::checks::run_controls(crate::surfaces::checks::Phase::of(state), &caps);
        check.can_rerun = check.controls.rerun_all || check.controls.rerun_failed.is_some();
        check.can_cancel = check.controls.cancel;
        crate::surfaces::checks::ChecksState::set_log(&mut check, log.into());
        check
    };
    let queue = |id: &str, title: &str, state: &str, detail: Option<&str>| QueueRow {
        id: id.into(),
        title: title.into(),
        state: state.into(),
        detail: detail.map(str::to_owned),
        ..QueueRow::default()
    };
    let issue = |id: &str, title: &str, status: &str, who: Option<&str>| Issue {
        id: id.into(),
        title: title.into(),
        status: status.into(),
        assignee: who.map(str::to_owned),
    };
    ReviewSnapshot {
        pull_request: Some(PullRequest {
            number: 2171,
            title: "feat(gui): native client shell".into(),
            state: "OPEN".into(),
            head: "tg/merry-stream".into(),
            base: "main".into(),
            url: "https://github.com/thegn/thegn/pull/2171".into(),
            draft: false,
            mergeability: Some("mergeable".into()),
            labels: vec![
                "gui".into(),
                "ready for review".into(),
                "native-client".into(),
            ],
            description: "Adds a native client shell and the read-only review surfaces.\n\n\
                 - the diff viewer, unified and side by side\n\
                 - pull request detail, checks and a bounded log viewer\n\
                 - merge queue, PR queue and issues\n\n\
                 Every surface works in demo mode and against a live daemon."
                .into(),
            reviewers: vec![
                Reviewer {
                    name: "reviewer-one".into(),
                    state: "APPROVED".into(),
                },
                Reviewer {
                    name: "reviewer-two".into(),
                    state: "CHANGES_REQUESTED".into(),
                },
                Reviewer {
                    name: "reviewer-three".into(),
                    state: "PENDING".into(),
                },
            ],
            comments: vec![
                Comment {
                    author: "reviewer-one".into(),
                    body: "Looks good; please keep logs bounded.".into(),
                    created_at: "2026-11-19 10:30".into(),
                },
                Comment {
                    author: "reviewer-two".into(),
                    body: "The unified view marks every line as removed when the hunk has no \
                           context. Can we cover that with a test before merging?"
                        .into(),
                    created_at: "2026-11-19 11:02".into(),
                },
            ],
            threads: vec![crate::net::review::ReviewThread {
                id: "thread-1".into(),
                path: "gui/thegn-gui/src/live/views.rs".into(),
                line: Some(74),
                resolved: false,
                comments: vec![crate::net::review::ReviewComment {
                    id: "comment-1".into(),
                    author: "reviewer-two".into(),
                    body: "Please keep the review topic typed and feature-gated.".into(),
                    created_at: "2026-11-19 11:15".into(),
                }],
            }],
        }),
        checks: vec![
            check(
                "CI",
                "lint",
                "success",
                Some(42),
                "formatting passed\nclippy passed",
            ),
            check(
                "CI",
                "test",
                "failure",
                Some(318),
                "running 692 tests\ntest view::diff::unified_rows ... ok\ntest live::conformance ... FAILED\n\u{1b}[31merror\u{1b}[0m: 1 test failed",
            ),
            check(
                "CI",
                "build",
                "success",
                Some(205),
                "Finished `dev` profile in 3m 25s",
            ),
            check(
                "Release",
                "package",
                "in_progress",
                None,
                "building the tarball\nstripping binaries",
            ),
            check("Release", "publish", "queued", None, ""),
        ],
        merge_queue: vec![
            queue("mq-1", "tg/quiet-river", "ready", Some("gate passed")),
            queue(
                "mq-2",
                "tg/merry-stream",
                "gating",
                Some("cargo test running"),
            ),
            queue("mq-3", "tg/amber-field", "waiting", None),
        ],
        pr_queue: vec![
            queue("prq-1", "PR #2171", "review", Some("2 reviewers")),
            queue("prq-2", "PR #2168", "blocked", Some("checks failing")),
        ],
        issues: vec![
            issue(
                "THE-2171",
                "Native review surfaces",
                "In Progress",
                Some("blake"),
            ),
            issue(
                "THE-2164",
                "Diff viewer: word-level highlights",
                "In Review",
                Some("blake"),
            ),
            issue(
                "THE-2150",
                "git.unstage and git.discard routes",
                "Todo",
                None,
            ),
            issue("THE-2139", "ci.rerun and ci.cancel verbs", "Backlog", None),
        ],
        ..ReviewSnapshot::default()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn sample_covers_every_review_section() {
        let data = super::snapshot();
        assert!(data.pull_request.is_some());
        assert!(
            !data.checks.is_empty()
                && !data.merge_queue.is_empty()
                && !data.pr_queue.is_empty()
                && !data.issues.is_empty()
        );
    }
}
