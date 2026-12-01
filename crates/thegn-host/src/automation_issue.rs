//! The `issue_matched` producer edge (THE-2194, filled by b153 lane 3).
//!
//! Called from tracker refresh when an enabled `issue_matched` rule exists
//! (config or DB), or the repo's autopilot policy is enabled. It diffs the
//! cached and fresh issue lists, projects facts, and submits normalized
//! `issue_event`s through `automation_runtime::submit`. A cold baseline is
//! targeted to the synthesized autopilot rule, leaving ordinary issue rules
//! with their existing no-baseline behavior.

use thegn_core::automation::{AutomationEventKind, AutomationRule};
use thegn_core::config::Config;
use thegn_core::issue::Issue;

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
    let autopilot_enabled = ctx.cfg.repo_autopilot(&repo_root).enabled;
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
    let initial_autopilot = autopilot_enabled && !ctx.had_cache;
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
    let candidates: Vec<&Issue> = if initial_autopilot {
        new.iter()
            .take(core::MAX_ISSUE_EVENTS_PER_REFRESH)
            .collect()
    } else {
        core::matched_candidates(old, new, ctx.had_cache)
    };
    for issue in candidates {
        let facts = core::facts_from_issue(issue, ctx.account, ctx.assignee_me);
        let mut event = core::issue_event(facts, ctx.repo_key, now);
        if initial_autopilot {
            event.target_rule = Some(crate::autopilot_driver::autopilot_rule_id(&repo_root));
        }
        crate::automation_runtime::submit(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
