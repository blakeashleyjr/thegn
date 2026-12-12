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

static AUTOPILOT_RETRY_CURSOR: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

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
        autopilot_retry_candidates(
            new,
            &changed,
            &autopilot_policy.trigger_label,
            autopilot_policy.pickup_status,
            ctx.assignee_me,
            AUTOPILOT_RETRY_CURSOR.fetch_add(
                core::MAX_ISSUE_EVENTS_PER_REFRESH,
                std::sync::atomic::Ordering::Relaxed,
            ),
            core::MAX_ISSUE_EVENTS_PER_REFRESH.saturating_sub(changed.len()),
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
