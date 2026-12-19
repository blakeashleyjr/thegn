//! Automation throttle state and bounded audit-log persistence seam.

use std::collections::BTreeMap;

use anyhow::Result;

use crate::automation::EventKey;
use crate::automation::{AutomationEvent, AutomationRule, PlannedAction, SkipReason};

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct AutomationStateRow {
    pub rule_id: String,
    pub enabled_override: Option<bool>,
    pub last_fired_at: Option<i64>,
    pub recent_fires: Vec<i64>,
    pub action_fires: BTreeMap<String, Vec<i64>>,
    pub once_keys: Vec<EventKey>,
    pub updated_at: i64,
}

/// Metadata written before dispatch. Summaries are bounded by the caller and
/// never contain secrets or full prompts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewAutomationRun {
    pub rule_id: String,
    pub event_id: String,
    pub event_key: String,
    pub trigger_kind: String,
    pub event_summary: String,
    pub action_cap: String,
    pub action_summary: String,
    pub started_at: i64,
    /// Effective autonomy of a planned action (schema v112); `None` for skips.
    pub autonomy: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct AutomationRunRow {
    pub id: i64,
    pub rule_id: String,
    pub event_id: String,
    pub event_key: String,
    pub trigger_kind: String,
    pub event_summary: String,
    pub action_cap: String,
    pub action_summary: String,
    pub outcome: String,
    pub skip_reason: Option<String>,
    pub error: Option<String>,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    /// Effective autonomy recorded at admission (schema v112); NULL on rows
    /// written before v112 and on skips.
    pub autonomy: Option<String>,
    /// Typed headless capability refusal, recovered from the audit detail.
    pub headless_capability_code: Option<crate::agent_task::HeadlessCapabilityCode>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutomationAdmission {
    Planned {
        action: Box<PlannedAction>,
        run_id: i64,
    },
    Skipped {
        run_id: i64,
    },
}

/// Object-safe synchronous store. Callers keep SQLite work off the render loop.
pub trait AutomationStore {
    fn automation_state(&self, rule_id: &str) -> Result<Option<AutomationStateRow>>;
    /// Whether an existing ledger row for a rule can be decoded. A corrupt
    /// row is false; database access failures remain errors.
    fn automation_rule_ledger_readable(&self, rule_id: &str) -> Result<bool>;
    fn put_automation_state(&self, state: &AutomationStateRow) -> Result<()>;

    /// Cross-process admission boundary. Evaluation, every accepted state
    /// transition, and its pre-dispatch audit row commit in one write
    /// transaction before any action is launched.
    fn admit_automation_event(
        &self,
        rules: &[AutomationRule],
        event: &AutomationEvent,
        now: i64,
    ) -> Result<Vec<AutomationAdmission>>;

    /// The paused-runtime twin of [`Self::admit_automation_event`]: evaluate
    /// purely against the persisted ledgers, persist NO state transition, and
    /// audit every decision as a skip. A would-be planned action is recorded
    /// as `paused`; a policy skip keeps its own reason. Returns the number of
    /// audit rows written. Nothing is admitted, so nothing executes.
    fn audit_paused_automation_event(
        &self,
        rules: &[AutomationRule],
        event: &AutomationEvent,
        now: i64,
    ) -> Result<usize> {
        self.audit_skipped_automation_event(rules, event, now, SkipReason::Paused)
    }

    /// The general form of [`Self::audit_paused_automation_event`]: persist
    /// NO state transition and audit every would-be plan as `reason` (a
    /// policy skip keeps its own reason). Used for pre-admission budget
    /// refusals so a refused rule keeps its ledger. Returns the number of
    /// audit rows written.
    fn audit_skipped_automation_event(
        &self,
        rules: &[AutomationRule],
        event: &AutomationEvent,
        now: i64,
        reason: SkipReason,
    ) -> Result<usize>;

    /// Whether a run of `rule_id` started within the last six hours and has
    /// not finished. The six-hour window is the crash guard: a row left
    /// unfinished by a crashed process stops counting as live after it.
    fn automation_run_in_flight(&self, rule_id: &str, now: i64) -> Result<bool>;

    /// Insert the pre-dispatch audit row and return its run id.
    fn start_automation_run(&self, run: &NewAutomationRun) -> Result<i64>;

    /// Complete a started row. `outcome` is the stable fired/skipped/dropped/
    /// succeeded/timed_out/failed vocabulary owned by the runtime.
    fn finish_automation_run(
        &self,
        id: i64,
        outcome: &str,
        skip_reason: Option<&str>,
        error: Option<&str>,
        finished_at: i64,
    ) -> Result<()>;

    /// Newest-first, capped internally even when the caller asks for more.
    fn automation_runs(&self, rule_id: Option<&str>, limit: usize)
    -> Result<Vec<AutomationRunRow>>;

    /// Newest-first Lead runs only: a Lead-authored rule (`lead:` prefix) or
    /// a `lead.wake` action, so the Lead bar is not crowded out by other
    /// rules' runs. Capped internally like [`Self::automation_runs`].
    fn lead_automation_runs(
        &self,
        limit: usize,
        now_secs: i64,
    ) -> Result<Vec<AutomationRunRow>>;

    /// Keep at most `retain_per_rule` newest rows for each stable rule id.
    fn prune_automation_runs(&self, retain_per_rule: usize) -> Result<usize>;

    /// What the automation budgets (6e) count right now. `now_ms` is unix
    /// milliseconds; `automation_runs.started_at` is unix SECONDS, so the
    /// 24 h window is converted for that table.
    fn automation_budget_usage(&self, now_ms: i64)
    -> Result<crate::automation_budget::BudgetUsage>;
}
