//! The `issue_matched` producer edge (THE-2194, filled by b153 lane 3).
//!
//! Called from tracker refresh when an enabled `issue_matched` rule exists
//! (config or DB), or the repo's autopilot policy is enabled. It diffs the
//! cached and fresh issue lists, projects facts, and submits normalized
//! `issue_event`s through `automation_runtime::submit`. A cold baseline and
//! unchanged eligible retries target the synthesized autopilot rule, leaving
//! ordinary issue rules with their existing no-baseline behavior.

use thegn_core::automation::{AutomationEventKind, AutomationRule};
use thegn_core::config::Config;
use thegn_core::issue::{Issue, IssueStatus};

type RetryCursorKey = (String, String, String);

static AUTOPILOT_RETRY_CURSORS: std::sync::OnceLock<
    std::sync::Mutex<
        std::collections::HashMap<
            RetryCursorKey,
            std::sync::Arc<std::sync::atomic::AtomicUsize>,
        >,
    >,
> = std::sync::OnceLock::new();

fn autopilot_retry_cursor(
    repo: &str,
    provider: &str,
    account: &str,
) -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
    let cursors = AUTOPILOT_RETRY_CURSORS
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut cursors = cursors
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    std::sync::Arc::clone(
        cursors
            .entry((repo.to_string(), provider.to_string(), account.to_string()))
            .or_insert_with(|| std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0))),
    )
}

/// One tracker refresh's inputs.
pub(crate) struct IssueRefresh<'a> {
    pub cfg: &'a Config,
    pub repo_key: &'a str,
    pub provider: &'a str,
    pub account: &'a str,
    pub assignee_me: bool,
    pub had_cache: bool,
}

/// True when any enabled `issue_matched` rule exists.
fn wanted(
    config_rules: &[AutomationRule],
    lead_rules: &[AutomationRule],
    autopilot_enabled: bool,
) -> bool {
    autopilot_enabled
        || config_rules
            .iter()
            .chain(lead_rules)
            .any(|r| r.enabled && r.event == AutomationEventKind::IssueMatched)
}

fn autopilot_retry_candidates<'a>(
    issues: &'a [Issue],
    changed: &[&Issue],
    trigger_label: &str,
    pickup_status: IssueStatus,
    assignee_me: bool,
    offset: usize,
    limit: usize,
) -> Vec<&'a Issue> {
    let changed_ids: std::collections::HashSet<&str> =
        changed.iter().map(|issue| issue.id.as_str()).collect();
    let eligible: Vec<&Issue> = issues
        .iter()
        .filter(|issue| {
            thegn_core::autopilot::matches_issue(issue, trigger_label, pickup_status, assignee_me)
        })
        .filter(|issue| !changed_ids.contains(issue.id.as_str()))
        .collect();
    let cap = limit.min(thegn_core::automation_issue::MAX_ISSUE_EVENTS_PER_REFRESH);
    if eligible.len() <= cap {
        return eligible;
    }
    let start = offset % eligible.len();
    eligible
        .iter()
        .cycle()
        .skip(start)
        .take(cap)
        .copied()
        .collect()
}

/// One refresh's autopilot retries: the slots `changed` left under the
/// per-refresh cap, taken from the rotating `cursor`. The cursor advances by
/// the slots this refresh can fill, not by the whole cap: advancing by the
/// cap while fewer slots are free skips the issues between them every time,
/// so some eligible issues would never be retried.
fn autopilot_retry_batch<'a>(
    cursor: &std::sync::atomic::AtomicUsize,
    issues: &'a [Issue],
    changed: &[&Issue],
    trigger_label: &str,
    pickup_status: IssueStatus,
    assignee_me: bool,
) -> Vec<&'a Issue> {
    let limit =
        thegn_core::automation_issue::MAX_ISSUE_EVENTS_PER_REFRESH.saturating_sub(changed.len());
    let offset = cursor.fetch_add(limit, std::sync::atomic::Ordering::Relaxed);
    autopilot_retry_candidates(
        issues,
        changed,
        trigger_label,
        pickup_status,
        assignee_me,
        offset,
        limit,
    )
}

/// Submit `issue_matched` events for matched candidates and an enabled
/// autopilot policy's cold baseline.
pub(crate) fn emit_matched(
    db: &thegn_core::db::Db,
    ctx: &IssueRefresh<'_>,
    old: &[Issue],
    new: &[Issue],
) {
    use thegn_core::automation_issue as core;
    use thegn_core::store::AutomationRuleStore;
    let repo_path = std::path::Path::new(ctx.repo_key);
    let repo_root = thegn_core::repo::main_worktree(repo_path)
        .unwrap_or_else(|| std::path::PathBuf::from(ctx.repo_key));
    let autopilot_policy = ctx.cfg.repo_autopilot(&repo_root);
    let autopilot_enabled = autopilot_policy.enabled;
    if !ctx.had_cache && !autopilot_enabled {
        return;
    }
    let settings = ctx.cfg.effective_automations();
    if !settings.enabled {
        return;
    }
    let config_rules = settings.compiled_rules().unwrap_or_default();
    let lead_rules = match db.lead_rules() {
        Ok(rows) if !rows.is_empty() => {
            let names: Vec<String> = config_rules.iter().map(|r| r.id.clone()).collect();
            // b155 (6c): an armed escalation counts; an unarmed one is inert.
            let armed = crate::automation_arming::armed_set(db, thegn_core::util::now_ms());
            thegn_core::automation_authoring::compile_lead_rows_armed(&rows, &names, &armed).0
        }
        _ => Vec::new(),
    };
    if !wanted(&config_rules, &lead_rules, autopilot_enabled) {
        return;
    }
    let overflow = core::overflow_count(old, new, ctx.had_cache);
    if overflow > 0 {
        tracing::info!(
            target: "thegn::automation",
            overflow,
            provider = ctx.provider,
            "issue_matched candidates past the per-refresh cap are dropped"
        );
    }
    let now = thegn_core::util::now();
    let changed = core::matched_candidates(old, new, ctx.had_cache);
    // Keep the legacy refresh driver's retry behavior: paused or budget-
    // refused issues have no once-per-key transition, so submit them again on
    // the next refresh. Select eligible issues before applying the cap, or an
    // ineligible issue at the front of the baseline can hide eligible work.
    let autopilot_retries = if autopilot_enabled {
        autopilot_retry_batch(
            &autopilot_retry_cursor(ctx.repo_key, ctx.provider, ctx.account),
            new,
            &changed,
            &autopilot_policy.trigger_label,
            autopilot_policy.pickup_status,
            ctx.assignee_me,
        )
    } else {
        Vec::new()
    };
    for issue in changed.iter().copied() {
        let facts = core::facts_from_issue(issue, ctx.account, ctx.assignee_me);
        let event = core::issue_event(facts, ctx.repo_key, now);
        crate::automation_runtime::submit(event);
    }
    for issue in autopilot_retries {
        let facts = core::facts_from_issue(issue, ctx.account, ctx.assignee_me);
        let mut event = core::issue_event(facts, ctx.repo_key, now);
        event.target_rule = Some(crate::autopilot_driver::autopilot_rule_id(&repo_root));
        crate::automation_runtime::submit(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::automation_issue as core;

    fn issue(id: &str, labels: &[&str]) -> Issue {
        Issue {
            id: id.into(),
            number: id.into(),
            provider: "linear".into(),
            title: id.into(),
            body: None,
            status: IssueStatus::Todo,
            priority: Default::default(),
            assignees: Vec::new(),
            labels: labels.iter().map(|label| (*label).into()).collect(),
            url: String::new(),
            integration_urls: Vec::new(),
            branch_hint: None,
            updated_at_ms: 0,
            project_ids: Vec::new(),
            blocked_by: Vec::new(),
            due_at_ms: None,
            account: None,
        }
    }

    #[test]
    fn wanted_requires_an_enabled_issue_matched_rule() {
        use thegn_core::automation::{ActionTemplate, AutomationPredicate};
        let rule = |event, enabled| AutomationRule {
            id: "r".into(),
            enabled,
            event,
            predicate: AutomationPredicate::default(),
            action: ActionTemplate {
                cap: "notify.push".into(),
                params: Default::default(),
            },
            debounce_secs: 0,
            idle_secs: None,
            once_per_key: true,
            max_per_hour: 1,
            max_action_per_hour: 1,
            schedule: None,
            autonomy: Default::default(),
        };
        assert!(!wanted(&[], &[], false));
        assert!(!wanted(
            &[rule(AutomationEventKind::IssueMatched, false)],
            &[],
            false
        ));
        assert!(!wanted(
            &[rule(AutomationEventKind::MergeLanded, true)],
            &[],
            false
        ));
        assert!(wanted(
            &[],
            &[rule(AutomationEventKind::IssueMatched, true)],
            false
        ));
        assert!(wanted(
            &[rule(AutomationEventKind::IssueMatched, true)],
            &[],
            false
        ));
        assert!(wanted(&[], &[], true));
    }

    #[test]
    fn autopilot_retries_unchanged_eligible_issues_and_filters_before_cap() {
        let ineligible: Vec<Issue> = (0..core::MAX_ISSUE_EVENTS_PER_REFRESH)
            .map(|index| issue(&format!("ineligible-{index}"), &[]))
            .collect();
        let mut issues = ineligible;
        issues.push(issue("eligible", &["agent-ready"]));
        let retries = autopilot_retry_candidates(
            &issues,
            &[],
            "agent-ready",
            IssueStatus::Todo,
            true,
            0,
            core::MAX_ISSUE_EVENTS_PER_REFRESH,
        );
        assert_eq!(
            retries
                .iter()
                .map(|issue| issue.id.as_str())
                .collect::<Vec<_>>(),
            ["eligible"]
        );

        let changed = [retries[0]];
        assert!(
            autopilot_retry_candidates(
                &issues,
                &changed,
                "agent-ready",
                IssueStatus::Todo,
                true,
                0,
                core::MAX_ISSUE_EVENTS_PER_REFRESH,
            )
            .is_empty()
        );
    }

    /// With some slots taken by changed issues every refresh, the retry
    /// window must still reach every eligible issue over successive refreshes.
    #[test]
    fn autopilot_retry_batches_cover_every_issue_when_slots_are_short() {
        let max = core::MAX_ISSUE_EVENTS_PER_REFRESH;
        let issues: Vec<Issue> = (0..2 * max)
            .map(|index| issue(&format!("eligible-{index}"), &["agent-ready"]))
            .collect();
        let changed_issues: Vec<Issue> = (0..max - 10)
            .map(|index| issue(&format!("changed-{index}"), &["agent-ready"]))
            .collect();
        let changed: Vec<&Issue> = changed_issues.iter().collect();
        let cursor = std::sync::atomic::AtomicUsize::new(0);
        let mut seen = std::collections::HashSet::new();
        for _ in 0..(2 * max / 10) {
            let batch = autopilot_retry_batch(
                &cursor,
                &issues,
                &changed,
                "agent-ready",
                IssueStatus::Todo,
                true,
            );
            assert_eq!(batch.len(), 10);
            seen.extend(batch.into_iter().map(|issue| issue.id.clone()));
        }
        assert_eq!(seen.len(), issues.len(), "every eligible issue is retried");
    }

    #[test]
    fn autopilot_retry_cursors_are_independent_per_tracker_account() {
        let max = core::MAX_ISSUE_EVENTS_PER_REFRESH;
        let issues_a: Vec<Issue> = (0..30)
            .map(|index| issue(&format!("account-a-{index}"), &["agent-ready"]))
            .collect();
        let issues_b: Vec<Issue> = (0..5)
            .map(|index| issue(&format!("account-b-{index}"), &["agent-ready"]))
            .collect();
        let changed_issues: Vec<Issue> = (0..max - 10)
            .map(|index| issue(&format!("changed-{index}"), &["agent-ready"]))
            .collect();
        let changed: Vec<&Issue> = changed_issues.iter().collect();
        let cursor_a = autopilot_retry_cursor("repo-cursor-test", "tracker", "account-a");
        let cursor_b = autopilot_retry_cursor("repo-cursor-test", "tracker", "account-b");
        let mut seen_a = std::collections::HashSet::new();

        for _ in 0..3 {
            seen_a.extend(
                autopilot_retry_batch(
                    &cursor_a,
                    &issues_a,
                    &changed,
                    "agent-ready",
                    IssueStatus::Todo,
                    true,
                )
                .into_iter()
                .map(|issue| issue.id.clone()),
            );
            let batch_b = autopilot_retry_batch(
                &cursor_b,
                &issues_b,
                &[],
                "agent-ready",
                IssueStatus::Todo,
                true,
            );
            assert_eq!(batch_b.len(), 5);
        }

        assert_eq!(seen_a.len(), 30, "interleaved account refreshes cover A");
    }

    #[test]
    fn autopilot_retry_cap_rotates_through_eligible_issues() {
        let issues: Vec<Issue> = (0..core::MAX_ISSUE_EVENTS_PER_REFRESH + 1)
            .map(|index| issue(&format!("eligible-{index}"), &["agent-ready"]))
            .collect();
        let retry_at_end = autopilot_retry_candidates(
            &issues,
            &[],
            "agent-ready",
            IssueStatus::Todo,
            true,
            core::MAX_ISSUE_EVENTS_PER_REFRESH,
            core::MAX_ISSUE_EVENTS_PER_REFRESH,
        );
        assert!(retry_at_end.iter().any(|issue| issue.id == "eligible-50"));
        assert!(
            autopilot_retry_candidates(&issues, &[], "agent-ready", IssueStatus::Todo, true, 0, 0,)
                .is_empty()
        );
    }
}
