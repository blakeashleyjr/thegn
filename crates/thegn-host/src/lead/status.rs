//! The Lead indicator's facts, gathered on the hydration thread (batch 180): DB reads and two process-global cells, never on the event loop.

use std::sync::{Mutex, OnceLock};

use thegn_core::lead_bar::{LeadBar, LeadInputs, LeadLocal};
use thegn_core::store::AutomationStore;

const PENDING_FETCH: usize = 99;
/// Lead runs only (THE-3389): other rules' runs must not push an in-flight
/// `lead.wake` or the last Lead action out of the window.
const RUNS_FETCH: usize = 20;

fn failure_cell() -> &'static Mutex<Option<String>> {
    static CELL: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(None))
}

/// Record the outcome of a Lead tab launch: Err sets the refusal text, Ok clears it.
pub(crate) fn note_launch<T>(result: &anyhow::Result<T>) {
    let mut failure = failure_cell().lock().unwrap_or_else(|p| p.into_inner());
    *failure = result.as_ref().err().map(|e| format!("{e:#}"));
}

pub(crate) fn launch_failure() -> Option<String> {
    failure_cell()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

/// None unless `crate::lead::enabled(cfg)` and not `crate::e2e_freeze::active()`.
pub(crate) fn gather_local(
    cfg: &thegn_core::config::Config,
    session: &crate::session::Session,
) -> Option<LeadLocal> {
    if !crate::lead::enabled(cfg) || crate::e2e_freeze::active() {
        return None;
    }

    let (started, tabs) = session
        .worktrees
        .iter()
        .find(|g| {
            crate::lead::group::is_lead_group(&g.name)
                && g.kind == crate::session::GroupKind::Terminal
        })
        .map_or((false, 0), |g| (true, g.tabs.len()));
    let now_ms = thegn_core::util::now_ms();
    Some(LeadLocal {
        started,
        tabs,
        launch_error: launch_failure(),
        output_age_secs: crate::agent_output::snapshot_lead_output()
            .map(|stamp| now_ms as f64 / 1000.0 - stamp),
        quiet_grace_secs: cfg.activity.quiet_grace(),
    })
}

/// Compatibility gather retained for the existing module tests and callers
/// while daemon publication is wired up.
pub(crate) fn gather(
    cfg: &thegn_core::config::Config,
    db: &thegn_core::db::Db,
    session: &crate::session::Session,
    now_ms: i64,
) -> Option<LeadBar> {
    let local = gather_local(cfg, session)?;
    let limits = thegn_core::automation_budget::Budgets::from_config(&cfg.effective_automations());
    let paused = thegn_core::automation_control::paused_strict(db).map_err(|e| format!("{e:#}"));
    let usage = db.automation_budget_usage(now_ms).map_err(|e| format!("{e:#}"));
    let pending = crate::daemon::lead_caps::approvals::pending_with_ttl(
        db, now_ms, cfg.pipeline.supervisor.approval_ttl_secs, PENDING_FETCH, None,
    ).map_err(|e| format!("{e:#}"));
    let runs = db.lead_automation_runs(RUNS_FETCH, now_ms / 1000).map_err(|e| format!("{e:#}"));
    Some(thegn_core::lead_bar::summarize(LeadInputs {
        started: local.started, tabs: local.tabs, launch_error: local.launch_error, paused, limits,
        usage, pending, runs, output_age_secs: local.output_age_secs,
        quiet_grace_secs: local.quiet_grace_secs, now_secs: now_ms / 1000,
        run_bound_secs: thegn_core::lead_bar::HEADLESS_FLIGHT_SECS,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    fn test_guard() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap()
    }

    fn configured() -> thegn_core::config::Config {
        thegn_core::config::Config {
            lead: Some(thegn_core::config_lead::LeadConfig::default()),
            ..Default::default()
        }
    }

    #[test]
    fn gather_is_absent_without_lead_config() {
        let _guard = test_guard();
        assert!(
            gather_local(
                &thegn_core::config::Config::default(),
                &crate::session::Session::default(),
            )
            .is_none()
        );
    }

    #[test]
    fn gather_reports_not_started_and_default_budget() {
        let _guard = test_guard();
        let db = thegn_core::db::Db::open_memory().unwrap();
        let bar = gather(
            &configured(),
            &db,
            &crate::session::Session::default(),
            1_000,
        )
        .unwrap();
        assert_eq!(bar.state, thegn_core::lead_bar::LeadState::NotStarted);
        assert_eq!(bar.approvals, Some(0));
    }

    /// THE-4040: a bulk clear leaves the footer's approval count at 1.
    #[test]
    fn gather_counts_a_pending_approval_after_a_bulk_clear() {
        use thegn_core::store::NotificationStore;
        let _guard = test_guard();
        let db = thegn_core::db::Db::open_memory().unwrap();
        let source =
            thegn_core::approval_request::source_ref("linear:THE-1", "land", &"a".repeat(40));
        db.put_notification("agent_attention", &source, "approve?", "/wt")
            .unwrap();
        db.mark_all_notifications_read().unwrap();
        db.mark_notifications_read_scoped(&[], &["/other".to_string()])
            .unwrap();
        let bar = gather(
            &configured(),
            &db,
            &crate::session::Session::default(),
            1_000,
        )
        .unwrap();
        assert_eq!(bar.approvals, Some(1));
    }

    #[test]
    fn gather_reports_paused() {
        let _guard = test_guard();
        let db = thegn_core::db::Db::open_memory().unwrap();
        thegn_core::automation_control::set_paused(&db, true).unwrap();
        let bar = gather(&configured(), &db, &crate::session::Session::default(), 1_000).unwrap();
        assert_eq!(bar.state, thegn_core::lead_bar::LeadState::Paused);
    }

    /// THE-3389: a headless `lead.wake` still in flight stays "working" (and
    /// keeps the last-action line) after more than `RUNS_FETCH` newer
    /// non-Lead runs.
    #[test]
    fn gather_keeps_in_flight_lead_wake_behind_other_runs() {
        let _guard = test_guard();
        let db = thegn_core::db::Db::open_memory().unwrap();
        let now_secs = 10_000;
        let run = |rule_id: &str, cap: &str, started_at: i64| thegn_core::store::NewAutomationRun {
            rule_id: rule_id.into(),
            event_id: format!("ev-{started_at}"),
            event_key: format!("key-{started_at}"),
            trigger_kind: "event".into(),
            event_summary: String::new(),
            action_cap: cap.into(),
            action_summary: String::new(),
            started_at,
            autonomy: None,
        };
        db.start_automation_run(&run("wake-lead", "lead.wake", now_secs - 3_600))
            .unwrap();
        for i in 0..(RUNS_FETCH as i64 + 5) {
            let id = db
                .start_automation_run(&run("spawner", "agents.run", now_secs - 1_000 + i))
                .unwrap();
            db.finish_automation_run(id, "succeeded", None, None, now_secs - 900 + i)
                .unwrap();
        }
        let bar = gather(
            &configured(),
            &db,
            &crate::session::Session::default(),
            now_secs * 1000,
        )
        .unwrap();
        assert_eq!(bar.state, thegn_core::lead_bar::LeadState::Working);
        let last = bar.last.expect("last action survives");
        assert!(last.contains("lead.wake"), "{last}");
    }

    /// Newer skipped Lead rows do not consume the history window or hide the
    /// last action, and the independent unfinished-wake lookup keeps state
    /// working.
    #[test]
    fn gather_filters_newer_skipped_lead_rows_before_limit() {
        let _guard = test_guard();
        let db = thegn_core::db::Db::open_memory().unwrap();
        let now_secs = 10_000;
        let run = |rule_id: &str, cap: &str, started_at: i64| thegn_core::store::NewAutomationRun {
            rule_id: rule_id.into(),
            event_id: format!("ev-{started_at}"),
            event_key: format!("key-{started_at}"),
            trigger_kind: "event".into(),
            event_summary: String::new(),
            action_cap: cap.into(),
            action_summary: String::new(),
            started_at,
            autonomy: None,
        };
        // The in-flight wake is older than the last finished action.
        db.start_automation_run(&run("wake-lead", "lead.wake", now_secs - 5_000))
            .unwrap();
        let last = db
            .start_automation_run(&run("lead:older", "sessions.open", now_secs - 4_000))
            .unwrap();
        db.finish_automation_run(last, "succeeded", None, None, now_secs - 3_900)
            .unwrap();
        for i in 0..(RUNS_FETCH as i64 + 5) {
            let id = db
                .start_automation_run(&run("lead:skip", "sessions.open", now_secs - 1_000 + i))
                .unwrap();
            db.finish_automation_run(id, "skipped", None, None, now_secs - 900 + i)
                .unwrap();
        }
        let bar = gather(
            &configured(),
            &db,
            &crate::session::Session::default(),
            now_secs * 1000,
        )
        .unwrap();
        assert_eq!(bar.state, thegn_core::lead_bar::LeadState::Working);
        assert_eq!(bar.last.as_deref(), Some("older sessions.open succeeded"));
    }

    #[test]
    fn launch_failure_is_serialized_and_cleared() {
        let _guard = test_guard();

        note_launch(&Err::<(), _>(anyhow::anyhow!("no bwrap")));
        assert_eq!(launch_failure().as_deref(), Some("no bwrap"));
        note_launch(&Ok::<(), anyhow::Error>(()));
        assert_eq!(launch_failure(), None);
    }
}
