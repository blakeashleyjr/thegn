//! The tracker refresh against a tracker holding more rows than `max_issues`
//! (THE-4809).

use super::{
    ListMemo, ListOutcome, ProviderListResult, RefreshSite, list_memo_key, refresh_repo_memo,
};
use thegn_core::automation::AutomationEventKind;
use thegn_core::config::{IssueAccount, IssueProviderKind};
use thegn_core::issue::{Issue, IssueCacheEntry, IssueFilter, IssueStatus};
use thegn_core::store::{CacheStore, NotificationStore, WorktreeAuxStore};
use thegn_svc::issue::{IssueError, LIST_LIMIT_REASON};

fn issue(number: &str, status: IssueStatus) -> Issue {
    Issue {
        id: format!("linear:{number}"),
        number: number.into(),
        provider: "linear".into(),
        url: format!("https://linear.example/{number}"),
        status,
        ..Default::default()
    }
}

/// A full `max_issues` window refreshes the cache and fires automations, while
/// a provider cap keeps the last good rows.
#[test]
fn a_full_max_issues_window_is_cached_diffed_and_counted_ok() {
    // The automation sender is process-wide.
    if !crate::daemon::producers::in_own_process(
        "hydrate_tracker::window_tests::a_full_max_issues_window_is_cached_diffed_and_counted_ok",
    ) {
        return;
    }
    let state = crate::testenv::IsolatedState::new();
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path().to_str().unwrap();
    let mut cfg = thegn_core::config::Config::default();
    // Autopilot makes the producer run without a rule; no row carries its
    // trigger label, so it adds no retries.
    cfg.automations.enabled = true;
    cfg.autopilot.enabled = true;
    cfg.issues.ttl_secs = 0;
    cfg.issues.max_issues = 2;
    cfg.issues.issue_accounts = vec![IssueAccount {
        name: "work".into(),
        provider: IssueProviderKind::Linear,
        token: "fixture".into(),
        ..Default::default()
    }];
    // The memo stands in for the backend: it answers the refresh's own key.
    let refresh = |rows: &[Issue], reason: &'static str| {
        let issues_cfg = cfg.repo_issues(Some(repo.path()));
        let filter = IssueFilter {
            assignee_me: issues_cfg.filter_assignee_me,
            limit: issues_cfg.max_issues,
            ..Default::default()
        };
        let account = issues_cfg.active_accounts().remove(0);
        let memo = ListMemo::default();
        memo.put(
            list_memo_key(&account, &filter, repo.path()),
            ProviderListResult {
                provider: "linear".into(),
                outcome: ListOutcome::from_result(Err(IssueError::PartialList {
                    issues: rows.to_vec(),
                    reason,
                })),
            },
        );
        let summary = refresh_repo_memo(repo.path(), &cfg, RefreshSite::Daemon, &memo);
        assert!(!summary.dispatched, "the memo answered");
        (summary.accounts_ok, summary.accounts_failed, summary.events)
    };
    let db = thegn_core::db::Db::open_at(&state.state_home().join("thegn/thegn.db")).unwrap();
    let cached = || {
        let (json, _) = db
            .get_issue_cache(root, "linear", "work")
            .unwrap()
            .unwrap();
        IssueCacheEntry::parse(&json).unwrap()
    };
    let mut submitted = crate::automation_runtime::capture_submissions();
    let mut matched = || {
        let mut ids = Vec::new();
        while let Ok(event) = submitted.try_recv() {
            if event.kind == AutomationEventKind::IssueMatched {
                ids.extend(event.source_ref);
            }
        }
        ids
    };
    // The issue that will drop out is linked, so a closed or status event for
    // it would be recorded.
    db.link_issue(root, "linear:ABC-2").unwrap();

    // Three matching rows; ABC-3 is outside the window of two.
    let first = [
        issue("ABC-1", IssueStatus::Todo),
        issue("ABC-2", IssueStatus::Todo),
    ];
    assert_eq!(refresh(&first, LIST_LIMIT_REASON), (1, 0, 0));
    assert_eq!(cached().issues, first);
    assert!(matched().is_empty(), "a cold baseline matches nothing");

    // ABC-3 changes, enters the window and pushes ABC-2 out.
    let second = [
        issue("ABC-3", IssueStatus::InProgress),
        issue("ABC-1", IssueStatus::Todo),
    ];
    assert_eq!(refresh(&second, LIST_LIMIT_REASON), (1, 0, 0));
    let entry = cached();
    assert_eq!(entry.issues, second);
    assert!(entry.partial.is_none());
    assert_eq!(matched(), ["linear:ABC-3"]);
    let (notifications, _) = db.list_notifications(None, false, None, None, 10).unwrap();
    assert!(notifications.is_empty(), "{notifications:?}");

    // A provider cap is still a failed account that keeps the last rows.
    let capped = [issue("ABC-1", IssueStatus::InProgress)];
    assert_eq!(
        refresh(&capped, "Linear listing page cap reached"),
        (0, 1, 0)
    );
    let entry = cached();
    assert_eq!(entry.issues, second);
    assert!(entry.partial.is_some());
    assert!(matched().is_empty());
}
