//! Cloud worker ledger rows and the bounded, deduplicated provider event log
//! (schema v126, THE-2877).
//!
//! The ledger row is written **before** the provider create call (intent: no
//! `provider_ref`), together with the worker's `agent_dispatches` roster row
//! (`agent_name` = provider, `task_kind` = [`ROSTER_TASK_KIND`]). Worker state
//! maps onto roster status through [`roster_status`].

use crate::db::Db;
use crate::issue::AgentDispatchStatus;
use crate::worker::{BillingClass, WorkerState};
use crate::worker_budget::{
    COST_STALE_MS, WorkerLimits, WorkerSpend, check_daily_cap, check_slots, utc_day,
};
use anyhow::{Result, bail};
use rusqlite::{OptionalExtension, params};

/// `agent_dispatches.task_kind` of a cloud worker's roster row.
pub const ROSTER_TASK_KIND: &str = "cloud_worker";

/// Retained events per worker; older rows are pruned on append.
pub const EVENT_RETENTION: usize = 1000;

/// Roster status for a worker state. A running worker with an open approval
/// request reads as `waiting_human`.
pub fn roster_status(state: WorkerState, waiting_approval: bool) -> AgentDispatchStatus {
    match state {
        WorkerState::Queued => AgentDispatchStatus::Queued,
        WorkerState::Starting => AgentDispatchStatus::Spawning,
        WorkerState::Running if waiting_approval => AgentDispatchStatus::WaitingHuman,
        WorkerState::Running => AgentDispatchStatus::Running,
        // Paused at its spend cap: it waits for a person to raise the budget.
        WorkerState::PausedBudget => AgentDispatchStatus::WaitingHuman,
        WorkerState::Completed => AgentDispatchStatus::Done,
        WorkerState::Failed => AgentDispatchStatus::Failed,
        WorkerState::Cancelled => AgentDispatchStatus::Abandoned,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CloudWorkerRow {
    pub id: String,
    pub env: String,
    pub provider: String,
    pub provider_account: String,
    /// `None` while only the intent is recorded (the create has not returned).
    pub provider_ref: Option<String>,
    pub worktree: String,
    pub base_sha: String,
    pub state: WorkerState,
    pub waiting_approval: bool,
    pub roster_id: Option<i64>,
    pub cost_usd: f64,
    pub events_cursor: Option<String>,
    pub collected: bool,
    pub archived: bool,
    pub cancel_pending: bool,
    pub note: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub billing: BillingClass,
    /// Per-worker spend cap in USD (`None` only for included work).
    pub budget_usd: Option<f64>,
    pub max_turns: Option<u32>,
    /// Wall-clock limit from `created_ms`; thegn cancels past it.
    pub timeout_ms: Option<i64>,
    /// When the provider last reported a cost (`None` = never).
    pub cost_reported_ms: Option<i64>,
    /// The branch the session publishes its work on, when known.
    pub branch: Option<String>,
}

/// A live row not updated for this long is stale. Every successful poll
/// updates the row (seconds apart, two minutes at most when backing off).
pub const FOLLOW_STALE_MS: i64 = 15 * 60 * 1000;

/// Why a recorded worker needs a person.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerAttention {
    /// Live, but nothing can follow it: its env, account or provider state
    /// reads are gone or never existed.
    Orphaned,
    /// Live and followable, but no poll has updated it for [`FOLLOW_STALE_MS`].
    Stale,
    /// Completed, but its result was never collected.
    Uncollected,
}

impl WorkerAttention {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Orphaned => "orphaned",
            Self::Stale => "stale",
            Self::Uncollected => "uncollected",
        }
    }
}

impl CloudWorkerRow {
    /// Not yet settled: running, or terminal with an unconfirmed cancel.
    pub fn is_live(&self) -> bool {
        !self.state.is_terminal() || self.cancel_pending
    }

    /// What this row needs from a person at `now_ms`. `followed` is whether a
    /// provider this build has can report the row's state.
    pub fn attention(&self, followed: bool, now_ms: i64) -> Option<WorkerAttention> {
        if self.archived {
            None
        } else if self.is_live() {
            if !followed {
                Some(WorkerAttention::Orphaned)
            } else if now_ms.saturating_sub(self.updated_ms) > FOLLOW_STALE_MS {
                Some(WorkerAttention::Stale)
            } else {
                None
            }
        } else {
            (self.state == WorkerState::Completed && !self.collected)
                .then_some(WorkerAttention::Uncollected)
        }
    }
}

/// A session that already runs at a provider and has no ledger row yet.
#[derive(Debug, Clone)]
pub struct AdoptCloudWorker<'a> {
    pub id: &'a str,
    pub env: &'a str,
    pub provider: &'a str,
    pub provider_account: &'a str,
    pub provider_ref: &'a str,
    /// Empty when the session is bound to no local worktree.
    pub worktree: &'a str,
    pub branch: Option<&'a str>,
    pub issue_id: Option<&'a str>,
    pub billing: BillingClass,
    pub dispatched_ms: i64,
}

#[derive(Debug, Clone)]
pub struct NewCloudWorker<'a> {
    pub id: &'a str,
    pub env: &'a str,
    pub provider: &'a str,
    pub provider_account: &'a str,
    pub worktree: &'a str,
    pub base_sha: &'a str,
    /// Roster issue identity.
    pub issue_id: &'a str,
    pub billing: BillingClass,
    pub budget_usd: Option<f64>,
    pub max_turns: Option<u32>,
    pub timeout_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewWorkerEvent {
    pub provider_event_id: String,
    pub at_ms: i64,
    pub kind: String,
    pub detail: String,
    pub approval_id: Option<String>,
    pub approval_summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerEventRow {
    pub seq: i64,
    pub provider_event_id: String,
    pub at_ms: i64,
    pub kind: String,
    pub detail: String,
    pub approval_id: Option<String>,
    pub approval_summary: Option<String>,
}

const COLS: &str = "id, env, provider, provider_account, provider_ref, worktree, base_sha, state, \
    waiting_approval, roster_id, cost_usd, events_cursor, collected, archived, note, \
    created_ms, updated_ms, cancel_pending, billing, budget_usd, max_turns, timeout_ms, \
    cost_reported_ms, branch";

fn read_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CloudWorkerRow> {
    let state: String = row.get(7)?;
    Ok(CloudWorkerRow {
        id: row.get(0)?,
        env: row.get(1)?,
        provider: row.get(2)?,
        provider_account: row.get(3)?,
        provider_ref: row.get(4)?,
        worktree: row.get(5)?,
        base_sha: row.get(6)?,
        state: WorkerState::parse(&state).unwrap_or(WorkerState::Failed),
        waiting_approval: row.get::<_, i64>(8)? != 0,
        roster_id: row.get(9)?,
        cost_usd: row.get(10)?,
        events_cursor: row.get(11)?,
        collected: row.get::<_, i64>(12)? != 0,
        archived: row.get::<_, i64>(13)? != 0,
        note: row.get(14)?,
        created_ms: row.get(15)?,
        updated_ms: row.get(16)?,
        cancel_pending: row.get::<_, i64>(17)? != 0,
        billing: BillingClass::parse(&row.get::<_, String>(18)?).unwrap_or(BillingClass::Metered),
        budget_usd: row.get(19)?,
        max_turns: row.get(20)?,
        timeout_ms: row.get(21)?,
        cost_reported_ms: row.get(22)?,
        branch: row.get(23)?,
    })
}

/// A legal `(from, to)` worker state transition.
pub type WorkerTransition = (WorkerState, WorkerState);

impl Db {
    /// Record the intent for a worker (ledger row + roster row + slot lease,
    /// one transaction) after admitting it under `limits`: the daily metered
    /// cap and the env and global slot pools are checked inside the same
    /// transaction, so two concurrent spawns cannot both take the last slot.
    /// A refusal is a [`crate::worker_budget::BudgetRefusal`] (downcast the
    /// error). Idempotent on `id`; the boolean is true when this call created
    /// the row.
    pub fn cloud_worker_begin(
        &self,
        new: NewCloudWorker<'_>,
        limits: &WorkerLimits,
    ) -> Result<(CloudWorkerRow, bool)> {
        if new.id.trim().is_empty() || new.provider.trim().is_empty() {
            bail!("cloud worker id and provider are required");
        }
        self.transaction_immediate(|db| {
            if let Some(existing) = db.cloud_worker(new.id)? {
                return Ok((existing, false));
            }
            let now = crate::util::now_ms();
            db.cloud_worker_reap_slots()?;
            let metered_today =
                db.cloud_worker_spend_on(utc_day(now), Some(BillingClass::Metered))?;
            check_daily_cap(new.billing, metered_today, limits)?;
            let all_holders = db.cloud_worker_slot_holders(None)?;
            let env_holders = db.cloud_worker_slot_holders(Some(new.env))?;
            check_slots(new.env, &env_holders, &all_holders, limits)?;
            db.conn().execute(
                "INSERT INTO agent_dispatches
                   (issue_id, worktree_path, agent_name, dispatched_at_ms, status,
                    task_kind, source_key)
                 VALUES (?1, ?2, ?3, ?4, 'queued', ?5, ?6)",
                params![
                    new.issue_id,
                    new.worktree,
                    new.provider,
                    now,
                    ROSTER_TASK_KIND,
                    new.id
                ],
            )?;
            let roster_id = db.conn().last_insert_rowid();
            db.conn().execute(
                "INSERT INTO cloud_workers
                   (id, env, provider, provider_account, worktree, base_sha, state, roster_id,
                    created_ms, updated_ms, billing, budget_usd, max_turns, timeout_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'queued', ?7, ?8, ?8, ?9, ?10, ?11, ?12)",
                params![
                    new.id,
                    new.env,
                    new.provider,
                    new.provider_account,
                    new.worktree,
                    new.base_sha,
                    roster_id,
                    now,
                    new.billing.as_str(),
                    new.budget_usd,
                    new.max_turns,
                    new.timeout_ms
                ],
            )?;
            db.conn().execute(
                "INSERT INTO cloud_worker_slots(worker_id, env, acquired_ms) VALUES (?1, ?2, ?3)",
                params![new.id, new.env, now],
            )?;
            let row = db.cloud_worker(new.id)?.expect("row just inserted");
            Ok((row, true))
        })
    }

    /// Record a session that already runs at its provider: a `running` ledger
    /// row, its roster row and a slot lease, in one transaction. The slot is
    /// taken without an admission check because the session exists either way.
    /// Idempotent on the provider reference within its env and account: a
    /// second call returns the existing row (`false`) after applying the
    /// branch and issue it names, unless that row is archived.
    pub fn cloud_worker_adopt(
        &self,
        adopt: &AdoptCloudWorker<'_>,
    ) -> Result<(CloudWorkerRow, bool)> {
        if adopt.id.trim().is_empty()
            || adopt.provider.trim().is_empty()
            || adopt.provider_ref.trim().is_empty()
        {
            bail!("cloud worker id, provider and provider reference are required");
        }
        self.transaction_immediate(|db| {
            let now = crate::util::now_ms();
            if let Some(existing) = db.cloud_worker_by_ref(
                adopt.env,
                adopt.provider_account,
                adopt.provider,
                adopt.provider_ref,
            )? {
                if existing.archived {
                    return Ok((existing, false));
                }
                if let Some(branch) = adopt.branch {
                    // `updated_ms` stays: it says when the provider was last heard.
                    db.conn().execute(
                        "UPDATE cloud_workers SET branch=?2 WHERE id=?1",
                        params![existing.id, branch],
                    )?;
                }
                if let (Some(issue), Some(roster)) = (adopt.issue_id, existing.roster_id) {
                    db.conn().execute(
                        "UPDATE agent_dispatches SET issue_id=?2 WHERE id=?1",
                        params![roster, issue],
                    )?;
                }
                let Some(row) = db.cloud_worker(&existing.id)? else {
                    bail!("cloud worker {} disappeared during adoption", existing.id);
                };
                return Ok((row, false));
            }
            db.conn().execute(
                "INSERT INTO agent_dispatches
                   (issue_id, worktree_path, agent_name, dispatched_at_ms, status,
                    task_kind, source_key)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    adopt.issue_id.unwrap_or_default(),
                    adopt.worktree,
                    adopt.provider,
                    adopt.dispatched_ms,
                    roster_status(WorkerState::Running, false).as_str(),
                    ROSTER_TASK_KIND,
                    adopt.id
                ],
            )?;
            let roster_id = db.conn().last_insert_rowid();
            db.conn().execute(
                "INSERT INTO cloud_workers
                   (id, env, provider, provider_account, provider_ref, worktree, state, roster_id,
                    created_ms, updated_ms, billing, branch)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'running', ?7, ?8, ?9, ?10, ?11)",
                params![
                    adopt.id,
                    adopt.env,
                    adopt.provider,
                    adopt.provider_account,
                    adopt.provider_ref,
                    adopt.worktree,
                    roster_id,
                    adopt.dispatched_ms,
                    now,
                    adopt.billing.as_str(),
                    adopt.branch
                ],
            )?;
            db.conn().execute(
                "INSERT INTO cloud_worker_slots(worker_id, env, acquired_ms) VALUES (?1, ?2, ?3)",
                params![adopt.id, adopt.env, now],
            )?;
            let Some(row) = db.cloud_worker(adopt.id)? else {
                bail!("cloud worker {} was not recorded", adopt.id);
            };
            Ok((row, true))
        })
    }

    /// Close a worker's local record on a person's word: archive it, settle a
    /// live row at `outcome`, and free its slot, in one transaction. Never a
    /// provider call. A live row needs a terminal `outcome`; a settled row
    /// keeps its recorded state. `check` runs on the current row inside the
    /// transaction and may refuse. Idempotent on an archived row.
    pub fn cloud_worker_close_local(
        &self,
        id: &str,
        outcome: Option<WorkerState>,
        note: &str,
        check: impl FnOnce(&CloudWorkerRow) -> Result<()>,
    ) -> Result<CloudWorkerRow> {
        self.transaction_immediate(|db| {
            let Some(row) = db.cloud_worker(id)? else {
                bail!("unknown cloud worker {id}");
            };
            if row.archived {
                return Ok(row);
            }
            check(&row)?;
            let state = if row.state.is_terminal() {
                row.state
            } else {
                match outcome {
                    Some(state) if state.is_terminal() => state,
                    _ => bail!(
                        "cloud worker {id} is still {}; say how it ended with --outcome \
                         completed, failed or cancelled",
                        row.state.as_str()
                    ),
                }
            };
            db.conn().execute(
                "UPDATE cloud_workers SET state=?2, waiting_approval=0, cancel_pending=0,
                   archived=1, note=COALESCE(note, ?3), updated_ms=?4 WHERE id=?1",
                params![id, state.as_str(), note, crate::util::now_ms()],
            )?;
            if let Some(roster) = row.roster_id {
                db.conn().execute(
                    "UPDATE agent_dispatches SET status=?2 WHERE id=?1",
                    params![roster, roster_status(state, false).as_str()],
                )?;
            }
            db.cloud_worker_release_slot(id)?;
            let Some(row) = db.cloud_worker(id)? else {
                bail!("cloud worker {id} disappeared during archive");
            };
            Ok(row)
        })
    }

    /// Unarchived workers with their roster issue (empty when none), oldest
    /// first.
    pub fn cloud_workers_with_issue(&self) -> Result<Vec<(CloudWorkerRow, String)>> {
        let mut statement = self
            .conn()
            .prepare("SELECT issue_id FROM agent_dispatches WHERE id=?1")?;
        self.cloud_workers(None)?
            .into_iter()
            .filter(|row| !row.archived)
            .map(|row| {
                let issue: Option<String> = match row.roster_id {
                    Some(roster) => statement.query_row([roster], |r| r.get(0)).optional()?,
                    None => None,
                };
                Ok((row, issue.unwrap_or_default()))
            })
            .collect()
    }

    pub fn cloud_worker(&self, id: &str) -> Result<Option<CloudWorkerRow>> {
        let sql = format!("SELECT {COLS} FROM cloud_workers WHERE id=?1");
        Ok(self.conn().query_row(&sql, [id], read_row).optional()?)
    }

    /// Look a worker up by the provider's reference.
    pub fn cloud_worker_by_ref(
        &self,
        env: &str,
        provider_account: &str,
        provider: &str,
        provider_ref: &str,
    ) -> Result<Option<CloudWorkerRow>> {
        let sql = format!(
            "SELECT {COLS} FROM cloud_workers WHERE env=?1 AND provider_account=?2 AND provider=?3 AND provider_ref=?4"
        );
        Ok(self
            .conn()
            .query_row(
                &sql,
                params![env, provider_account, provider, provider_ref],
                read_row,
            )
            .optional()?)
    }

    /// All workers (optionally one provider's), oldest first.
    pub fn cloud_workers(&self, provider: Option<&str>) -> Result<Vec<CloudWorkerRow>> {
        let sql = format!(
            "SELECT {COLS} FROM cloud_workers WHERE (?1 IS NULL OR provider=?1) \
             ORDER BY created_ms, id"
        );
        let mut statement = self.conn().prepare(&sql)?;
        let rows = statement.query_map([provider], read_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Workers whose state is not terminal: what a restart reattaches.
    pub fn cloud_workers_live(&self) -> Result<Vec<CloudWorkerRow>> {
        Ok(self
            .cloud_workers(None)?
            .into_iter()
            .filter(|row| !row.state.is_terminal() || row.cancel_pending)
            .collect())
    }

    /// Record the provider's reference once the create returned (or inventory
    /// matched it). Refuses to overwrite a different reference.
    pub fn cloud_worker_set_ref(&self, id: &str, provider_ref: &str) -> Result<()> {
        let changed = self.conn().execute(
            "UPDATE cloud_workers SET provider_ref=?2, updated_ms=?3
             WHERE id=?1 AND (provider_ref IS NULL OR provider_ref=?2)
               AND (state IN ('queued','starting','running') OR cancel_pending=1)",
            params![id, provider_ref, crate::util::now_ms()],
        )?;
        if changed == 0 {
            bail!("cloud worker {id} is unknown or already bound to another provider reference");
        }
        Ok(())
    }

    pub fn cloud_worker_set_cancel_pending(&self, id: &str, pending: bool) -> Result<()> {
        self.transaction_immediate(|db| {
            db.conn().execute(
                "UPDATE cloud_workers SET cancel_pending=?2, updated_ms=?3 WHERE id=?1",
                params![id, pending as i64, crate::util::now_ms()],
            )?;
            if !pending
                && db
                    .cloud_worker(id)?
                    .is_some_and(|row| row.state.is_terminal())
            {
                db.cloud_worker_release_slot(id)?;
            }
            Ok(())
        })
    }

    pub fn cloud_worker_clear_note(&self, id: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE cloud_workers SET note=NULL, updated_ms=?2 WHERE id=?1",
            params![id, crate::util::now_ms()],
        )?;
        Ok(())
    }

    /// Apply an observed state. Same-state is a no-op success; an illegal
    /// transition is refused (`Ok(false)`) and nothing changes. The roster row
    /// follows in the same transaction.
    pub fn cloud_worker_apply_state(
        &self,
        id: &str,
        state: WorkerState,
        waiting_approval: bool,
        cost_usd: Option<f64>,
        note: Option<&str>,
    ) -> Result<bool> {
        self.transaction_immediate(|db| {
            let Some(row) = db.cloud_worker(id)? else {
                bail!("unknown cloud worker {id}");
            };
            if row.state != state && !row.state.can_transition_to(state) {
                return Ok(false);
            }
            let waiting = waiting_approval && state == WorkerState::Running;
            let now = crate::util::now_ms();
            let cost_usd = cost_usd.filter(|cost| cost.is_finite());
            if let Some(cost) = cost_usd {
                let previous = if row.cost_usd.is_finite() {
                    row.cost_usd
                } else {
                    0.0
                };
                db.cloud_worker_record_cost(&row, previous, cost.max(previous), now)?;
            }
            db.conn().execute(
                "UPDATE cloud_workers SET state=?2, waiting_approval=?3,
                   cost_usd=CASE WHEN ?4 IS NULL THEN cost_usd ELSE MAX(COALESCE(cost_usd, 0), ?4) END,
                   note=COALESCE(?5, note), updated_ms=?6
                 WHERE id=?1",
                params![id, state.as_str(), waiting as i64, cost_usd, note, now],
            )?;
            if let Some(roster) = row.roster_id {
                db.conn().execute(
                    "UPDATE agent_dispatches SET status=?2 WHERE id=?1",
                    params![roster, roster_status(state, waiting).as_str()],
                )?;
            }
            if state.is_terminal() && !row.cancel_pending {
                db.cloud_worker_release_slot(id)?;
            }
            Ok(true)
        })
    }

    pub fn cloud_worker_mark_collected(&self, id: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE cloud_workers SET collected=1, updated_ms=?2 WHERE id=?1",
            params![id, crate::util::now_ms()],
        )?;
        Ok(())
    }

    pub fn cloud_worker_mark_archived(&self, id: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE cloud_workers SET archived=1, updated_ms=?2 WHERE id=?1",
            params![id, crate::util::now_ms()],
        )?;
        Ok(())
    }

    /// Append events, skipping any whose provider event id is already logged,
    /// advance the cursor and prune beyond [`EVENT_RETENTION`]. Returns the
    /// rows that were actually new, in order.
    pub fn cloud_worker_append_events(
        &self,
        id: &str,
        events: &[NewWorkerEvent],
        cursor: Option<&str>,
    ) -> Result<Vec<WorkerEventRow>> {
        self.cloud_worker_append_events_with_transitions(id, events, cursor)
            .map(|(rows, _)| rows)
    }

    /// Append events and return every legal state transition applied by this
    /// transaction, in order.
    pub fn cloud_worker_append_events_with_transitions(
        &self,
        id: &str,
        events: &[NewWorkerEvent],
        cursor: Option<&str>,
    ) -> Result<(Vec<WorkerEventRow>, Vec<WorkerTransition>)> {
        self.transaction_immediate(|db| {
            let Some(initial) = db.cloud_worker(id)? else {
                bail!("unknown cloud worker {id}");
            };
            let mut projected_state = initial.state;
            let mut projected_cost = initial.cost_usd.is_finite().then_some(initial.cost_usd);
            let mut accounting_cost = projected_cost.unwrap_or(0.0);
            let mut fresh = Vec::new();
            let mut transitions = Vec::new();
            for event in events {
                let inserted = db.conn().execute(
                    "INSERT INTO cloud_worker_events
                       (worker_id, provider_event_id, at_ms, kind, detail, approval_id, approval_summary)
                     SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7
                     WHERE NOT EXISTS (SELECT 1 FROM cloud_worker_event_ids WHERE worker_id=?1 AND provider_event_id=?2)",
                    params![
                        id,
                        event.provider_event_id,
                        event.at_ms,
                        event.kind,
                        event.detail,
                        event.approval_id,
                        event.approval_summary
                    ],
                )?;
                if inserted == 1 {
                    db.conn().execute(
                        "INSERT INTO cloud_worker_event_ids(worker_id, provider_event_id) VALUES (?1, ?2)",
                        params![id, event.provider_event_id],
                    )?;
                    if let Some(request_id) = event.approval_id.as_deref() {
                        match event.kind.as_str() {
                            "approval_requested" => { db.conn().execute(
                                "INSERT INTO cloud_worker_approvals(worker_id, request_id, summary, resolved) VALUES (?1, ?2, ?3, 0) ON CONFLICT(worker_id, request_id) DO NOTHING",
                                params![id, request_id, event.approval_summary.as_deref().unwrap_or_default()],
                            )?; }
                            "approval_resolved" => { db.conn().execute(
                                "UPDATE cloud_worker_approvals SET resolved=1 WHERE worker_id=?1 AND request_id=?2",
                                params![id, request_id],
                            )?; }
                            _ => {}
                        }
                    }
                    match event.kind.as_str() {
                        "state" => {
                            if let Some(next) = WorkerState::parse(&event.detail) {
                                let mut current = projected_state;
                                for candidate in [WorkerState::Starting, WorkerState::Running, next] {
                                    // Only a budget raise resumes a paused worker.
                                    if current == candidate
                                        || (current == WorkerState::PausedBudget
                                            && candidate == WorkerState::Running)
                                    {
                                        continue;
                                    }
                                    if current.can_transition_to(candidate) {
                                        transitions.push((current, candidate));
                                        current = candidate;
                                    }
                                }
                                projected_state = current;
                            }
                        }
                        "cost" => {
                            if let Ok(cost) = event.detail.parse::<f64>()
                                && cost.is_finite()
                            {
                                let reported = cost.max(accounting_cost);
                                db.cloud_worker_record_cost(
                                    &initial,
                                    accounting_cost,
                                    reported,
                                    event.at_ms,
                                )?;
                                accounting_cost = reported;
                                projected_cost = Some(reported);
                            }
                        }
                        "budget_reached"
                            if projected_state.can_transition_to(WorkerState::PausedBudget) =>
                        {
                            projected_state = WorkerState::PausedBudget;
                        }
                        _ => {}
                    }
                    fresh.push(WorkerEventRow {
                        seq: db.conn().last_insert_rowid(),
                        provider_event_id: event.provider_event_id.clone(),
                        at_ms: event.at_ms,
                        kind: event.kind.clone(),
                        detail: event.detail.clone(),
                        approval_id: event.approval_id.clone(),
                        approval_summary: event.approval_summary.clone(),
                    });
                }
            }
            let pending: i64 = db.conn().query_row(
                "SELECT COUNT(*) FROM cloud_worker_approvals WHERE worker_id=?1 AND resolved=0",
                [id],
                |row| row.get(0),
            )?;
            let waiting = pending > 0 && projected_state == WorkerState::Running;
            if projected_state.is_terminal() && !initial.cancel_pending {
                db.cloud_worker_release_slot(id)?;
            }
            db.conn().execute(
                "UPDATE cloud_workers SET state=?2, waiting_approval=?3, \
                   cost_usd=CASE WHEN ?4 IS NULL THEN cost_usd ELSE MAX(COALESCE(cost_usd, 0), ?4) END, updated_ms=?5 WHERE id=?1",
                params![id, projected_state.as_str(), waiting as i64, projected_cost, crate::util::now_ms()],
            )?;
            if let Some(roster) = initial.roster_id {
                db.conn().execute(
                    "UPDATE agent_dispatches SET status=?2 WHERE id=?1",
                    params![roster, roster_status(projected_state, waiting).as_str()],
                )?;
            }
            if let Some(cursor) = cursor {
                db.conn().execute(
                    "UPDATE cloud_workers SET events_cursor=?2 WHERE id=?1",
                    params![id, cursor],
                )?;
            }
            db.conn().execute(
                "DELETE FROM cloud_worker_events WHERE worker_id=?1 AND seq <= (
                   SELECT seq FROM cloud_worker_events WHERE worker_id=?1
                   ORDER BY seq DESC LIMIT 1 OFFSET ?2)",
                params![id, EVENT_RETENTION as i64],
            )?;
            Ok((fresh, transitions))
        })
    }

    /// Fold a cumulative cost report into today's spend: the increase over
    /// the row's last reported cost is added to the (UTC day, worker) bucket.
    /// A report that went down (provider correction) adds nothing.
    fn cloud_worker_record_cost(
        &self,
        row: &CloudWorkerRow,
        previous: f64,
        cost: f64,
        at_ms: i64,
    ) -> Result<()> {
        if !cost.is_finite() || !previous.is_finite() {
            return Ok(());
        }
        let delta = cost - previous;
        if delta > 0.0 {
            self.conn().execute(
                "INSERT INTO cloud_worker_spend(day, worker_id, billing, usd) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(day, worker_id) DO UPDATE SET usd = usd + excluded.usd",
                params![utc_day(at_ms), row.id, row.billing.as_str(), delta],
            )?;
        }
        self.conn().execute(
            "UPDATE cloud_workers SET cost_reported_ms=MAX(COALESCE(cost_reported_ms, ?2), ?2) WHERE id=?1",
            params![row.id, at_ms],
        )?;
        Ok(())
    }

    fn cloud_worker_release_slot(&self, id: &str) -> Result<()> {
        self.conn()
            .execute("DELETE FROM cloud_worker_slots WHERE worker_id=?1", [id])?;
        Ok(())
    }

    /// Worker ids holding a slot (in `env`, or anywhere), oldest first.
    pub fn cloud_worker_slot_holders(&self, env: Option<&str>) -> Result<Vec<String>> {
        let mut statement = self.conn().prepare(
            "SELECT worker_id FROM cloud_worker_slots WHERE (?1 IS NULL OR env=?1)
             ORDER BY acquired_ms, worker_id",
        )?;
        let rows = statement.query_map([env], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The slot reaper: reclaim leases whose worker is gone or terminal (a
    /// release lost to a crash or written by an older build). Returns the
    /// reclaimed worker ids. Runs at every admission and at reattach.
    pub fn cloud_worker_reap_slots(&self) -> Result<Vec<String>> {
        let mut statement = self.conn().prepare(
            "SELECT s.worker_id FROM cloud_worker_slots s
               LEFT JOIN cloud_workers w ON w.id = s.worker_id
              WHERE (w.id IS NULL OR (w.state IN ('completed','failed','cancelled') AND w.cancel_pending=0))
              ORDER BY s.worker_id",
        )?;
        let reaped: Vec<String> = statement
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for id in &reaped {
            self.cloud_worker_release_slot(id)?;
        }
        Ok(reaped)
    }

    /// Spend recorded on UTC `day` (optionally one billing class).
    pub fn cloud_worker_spend_on(&self, day: i64, billing: Option<BillingClass>) -> Result<f64> {
        Ok(self.conn().query_row(
            "SELECT COALESCE(SUM(usd), 0) FROM cloud_worker_spend
              WHERE day=?1 AND (?2 IS NULL OR billing=?2)",
            params![day, billing.map(BillingClass::as_str)],
            |row| row.get(0),
        )?)
    }

    /// Today's worker spend for the top bar and alerts. `stale` when a live
    /// worker has not reported a cost within [`COST_STALE_MS`].
    pub fn cloud_worker_spend_today(&self, now_ms: i64) -> Result<WorkerSpend> {
        let day = utc_day(now_ms);
        let stale: bool = self.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM cloud_workers
              WHERE state IN ('starting','running','paused_budget')
                AND COALESCE(cost_reported_ms, created_ms) < ?1)",
            [now_ms - COST_STALE_MS],
            |row| row.get(0),
        )?;
        Ok(WorkerSpend {
            today_usd: self.cloud_worker_spend_on(day, None)?,
            metered_today_usd: self.cloud_worker_spend_on(day, Some(BillingClass::Metered))?,
            stale,
        })
    }

    /// Raise a worker's budget by `by_usd` (a missing budget counts as zero).
    /// Returns the new budget.
    pub fn cloud_worker_raise_budget(&self, id: &str, by_usd: f64) -> Result<f64> {
        if !crate::worker_budget::valid_amount(by_usd) {
            return Err(crate::worker_budget::BudgetRefusal::InvalidAmount.into());
        }
        self.transaction_immediate(|db| {
            let changed = db.conn().execute(
                "UPDATE cloud_workers SET budget_usd = COALESCE(budget_usd, 0) + ?2, updated_ms=?3
                  WHERE id=?1 AND state NOT IN ('completed','failed','cancelled') AND cancel_pending=0
                    AND provider_ref IS NOT NULL",
                params![id, by_usd, crate::util::now_ms()],
            )?;
            if changed == 0 {
                bail!("unknown cloud worker {id}");
            }
            let raised = db
                .cloud_worker(id)?
                .and_then(|row| row.budget_usd)
                .unwrap_or(by_usd);
            if !raised.is_finite() {
                bail!("worker budget must remain finite");
            }
            Ok(raised)
        })
    }

    /// Workers paused at their spend cap (budget alerts).
    pub fn cloud_workers_paused_budget(&self) -> Result<Vec<CloudWorkerRow>> {
        Ok(self
            .cloud_workers(None)?
            .into_iter()
            .filter(|row| row.state == WorkerState::PausedBudget)
            .collect())
    }

    pub fn cloud_worker_open_approvals(&self, id: &str) -> Result<Vec<(String, String)>> {
        let mut statement = self.conn().prepare(
            "SELECT request_id, summary FROM cloud_worker_approvals WHERE worker_id=?1 AND resolved=0 ORDER BY rowid",
        )?;
        let rows = statement.query_map([id], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Logged events after `after_seq`, oldest first.
    pub fn cloud_worker_events(
        &self,
        id: &str,
        after_seq: i64,
        limit: usize,
    ) -> Result<Vec<WorkerEventRow>> {
        let mut statement = self.conn().prepare(
            "SELECT seq, provider_event_id, at_ms, kind, detail, approval_id, approval_summary FROM cloud_worker_events
             WHERE worker_id=?1 AND seq>?2 ORDER BY seq LIMIT ?3",
        )?;
        let rows = statement.query_map(params![id, after_seq, limit as i64], |row| {
            Ok(WorkerEventRow {
                seq: row.get(0)?,
                provider_event_id: row.get(1)?,
                at_ms: row.get(2)?,
                kind: row.get(3)?,
                detail: row.get(4)?,
                approval_id: row.get(5)?,
                approval_summary: row.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new<'a>(id: &'a str) -> NewCloudWorker<'a> {
        NewCloudWorker {
            id,
            env: "build-host-1",
            provider: "fake-worker",
            provider_account: "default",
            worktree: "wt/one",
            base_sha: "abc",
            issue_id: "worker:one",
            billing: BillingClass::Included,
            budget_usd: None,
            max_turns: None,
            timeout_ms: None,
        }
    }

    fn begin(db: &Db, id: &str) -> (CloudWorkerRow, bool) {
        db.cloud_worker_begin(new(id), &WorkerLimits::unlimited())
            .unwrap()
    }

    #[test]
    fn begin_writes_ledger_and_roster_rows_idempotently() {
        let db = Db::open_memory().unwrap();
        let (row, created) = begin(&db, "w1");
        assert!(created);
        assert_eq!(row.provider_ref, None);
        let roster = row.roster_id.unwrap();
        let (again, created) = begin(&db, "w1");
        assert!(!created);
        assert_eq!(again.roster_id, Some(roster));
        let (agent, status): (String, String) = db
            .conn()
            .query_row(
                "SELECT agent_name, status FROM agent_dispatches WHERE id=?1",
                [roster],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((agent.as_str(), status.as_str()), ("fake-worker", "queued"));
    }

    fn session<'a>(id: &'a str, provider_ref: &'a str) -> AdoptCloudWorker<'a> {
        AdoptCloudWorker {
            id,
            env: "cloud",
            provider: "claude-cloud",
            provider_account: "default",
            provider_ref,
            worktree: "",
            branch: None,
            issue_id: None,
            billing: BillingClass::Included,
            dispatched_ms: 1_000,
        }
    }

    fn roster(db: &Db, row: &CloudWorkerRow) -> (String, String, i64) {
        db.conn()
            .query_row(
                "SELECT issue_id, status, dispatched_at_ms FROM agent_dispatches WHERE id=?1",
                [row.roster_id.unwrap()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
    }

    #[test]
    fn adopt_records_a_running_session_once_and_survives_reopen() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("thegn.db");
        {
            let db = Db::open_at(&path).unwrap();
            let (row, created) = db
                .cloud_worker_adopt(&AdoptCloudWorker {
                    branch: Some("thegn/worker/one"),
                    issue_id: Some("linear:THE-1"),
                    ..session("w1", "session_1")
                })
                .unwrap();
            assert!(created);
            assert_eq!(row.state, WorkerState::Running);
            assert_eq!(row.created_ms, 1_000);
            assert_eq!(
                roster(&db, &row),
                ("linear:THE-1".into(), "running".into(), 1_000)
            );
            assert_eq!(db.cloud_worker_slot_holders(None).unwrap(), ["w1"]);
        }
        let db = Db::open_at(&path).unwrap();
        // The same session under a new local id is the same row; only what the
        // second call names changes.
        let (again, created) = db
            .cloud_worker_adopt(&AdoptCloudWorker {
                issue_id: Some("linear:THE-2"),
                ..session("w2", "session_1")
            })
            .unwrap();
        assert!(!created);
        assert_eq!(again.id, "w1");
        assert_eq!(again.branch.as_deref(), Some("thegn/worker/one"));
        assert_eq!(roster(&db, &again).0, "linear:THE-2");
        assert_eq!(db.cloud_workers(None).unwrap().len(), 1);
        let listed = db.cloud_workers_with_issue().unwrap();
        assert_eq!(listed[0].1, "linear:THE-2");
    }

    #[test]
    fn close_local_needs_an_outcome_for_a_live_row_and_frees_its_slot() {
        let db = Db::open_memory().unwrap();
        db.cloud_worker_adopt(&session("w1", "session_1")).unwrap();
        let ok = |_: &CloudWorkerRow| Ok(());
        for outcome in [None, Some(WorkerState::Running)] {
            assert!(db.cloud_worker_close_local("w1", outcome, "n", ok).is_err());
        }
        let refused = |_: &CloudWorkerRow| -> Result<()> { bail!("followed") };
        assert!(
            db.cloud_worker_close_local("w1", Some(WorkerState::Failed), "n", refused)
                .is_err()
        );
        let row = db.cloud_worker("w1").unwrap().unwrap();
        assert!(row.is_live() && !row.archived, "a refusal changes nothing");

        let row = db
            .cloud_worker_close_local("w1", Some(WorkerState::Failed), "closed by hand", ok)
            .unwrap();
        assert!(row.archived);
        assert_eq!(row.state, WorkerState::Failed);
        assert_eq!(row.note.as_deref(), Some("closed by hand"));
        assert_eq!(roster(&db, &row).1, "failed");
        assert!(db.cloud_worker_slot_holders(None).unwrap().is_empty());
        assert!(db.cloud_workers_with_issue().unwrap().is_empty());

        // Repeating it keeps the first outcome, and adopting it again does not
        // bring it back.
        let again = db
            .cloud_worker_close_local("w1", Some(WorkerState::Completed), "n", ok)
            .unwrap();
        assert_eq!(again.state, WorkerState::Failed);
        let (adopted, created) = db.cloud_worker_adopt(&session("w9", "session_1")).unwrap();
        assert!(!created && adopted.archived);
        assert!(db.cloud_worker_close_local("nope", None, "n", ok).is_err());
    }

    #[test]
    fn attention_separates_orphaned_stale_and_uncollected() {
        let db = Db::open_memory().unwrap();
        let (mut row, _) = db.cloud_worker_adopt(&session("w1", "session_1")).unwrap();
        row.updated_ms = 0;
        let late = FOLLOW_STALE_MS + 1;
        assert_eq!(row.attention(false, 0), Some(WorkerAttention::Orphaned));
        assert_eq!(row.attention(true, FOLLOW_STALE_MS), None);
        assert_eq!(row.attention(true, late), Some(WorkerAttention::Stale));

        row.state = WorkerState::Completed;
        assert_eq!(
            row.attention(false, late),
            Some(WorkerAttention::Uncollected)
        );
        row.collected = true;
        assert_eq!(row.attention(false, late), None);

        // A cancel the provider never confirmed may still be running.
        row.state = WorkerState::Cancelled;
        row.cancel_pending = true;
        assert_eq!(row.attention(false, late), Some(WorkerAttention::Orphaned));
        row.archived = true;
        assert_eq!(row.attention(false, late), None);
    }

    #[test]
    fn state_maps_onto_roster_and_refuses_illegal_transitions() {
        let db = Db::open_memory().unwrap();
        let (row, _) = begin(&db, "w1");
        let roster = row.roster_id.unwrap();
        let status = |db: &Db| -> String {
            db.conn()
                .query_row(
                    "SELECT status FROM agent_dispatches WHERE id=?1",
                    [roster],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert!(
            db.cloud_worker_apply_state("w1", WorkerState::Starting, false, None, None)
                .unwrap()
        );
        assert_eq!(status(&db), "spawning");
        assert!(
            db.cloud_worker_apply_state("w1", WorkerState::Running, true, Some(0.5), None)
                .unwrap()
        );
        assert_eq!(status(&db), "waiting_human");
        assert!(
            db.cloud_worker_apply_state("w1", WorkerState::Completed, false, None, None)
                .unwrap()
        );
        assert_eq!(status(&db), "done");
        assert!(
            !db.cloud_worker_apply_state("w1", WorkerState::Running, false, None, None)
                .unwrap()
        );
        assert_eq!(
            db.cloud_worker("w1").unwrap().unwrap().state,
            WorkerState::Completed
        );
        assert!(db.cloud_workers_live().unwrap().is_empty());
    }

    #[test]
    fn events_dedupe_by_provider_id_and_prune_to_retention() {
        let db = Db::open_memory().unwrap();
        begin(&db, "w1");
        let ev = |n: usize| NewWorkerEvent {
            provider_event_id: format!("e{n}"),
            at_ms: n as i64,
            kind: "output".into(),
            detail: String::new(),
            approval_id: None,
            approval_summary: None,
        };
        let first = db
            .cloud_worker_append_events("w1", &[ev(1), ev(2)], Some("e2"))
            .unwrap();
        assert_eq!(first.len(), 2);
        let second = db
            .cloud_worker_append_events("w1", &[ev(2), ev(3)], Some("e3"))
            .unwrap();
        assert_eq!(
            second
                .iter()
                .map(|e| e.provider_event_id.as_str())
                .collect::<Vec<_>>(),
            ["e3"]
        );
        assert_eq!(
            db.cloud_worker("w1")
                .unwrap()
                .unwrap()
                .events_cursor
                .as_deref(),
            Some("e3")
        );
        let many: Vec<_> = (10..10 + EVENT_RETENTION + 50).map(ev).collect();
        db.cloud_worker_append_events("w1", &many, None).unwrap();
        let kept = db.cloud_worker_events("w1", 0, usize::MAX >> 1).unwrap();
        assert_eq!(kept.len(), EVENT_RETENTION);
        assert_eq!(
            kept.last().unwrap().provider_event_id,
            format!("e{}", 10 + EVENT_RETENTION + 49)
        );
    }

    #[test]
    fn approval_identity_and_pending_state_survive_pruning_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workers.db");
        let db = Db::open_at(&path).unwrap();
        begin(&db, "w1");
        let request = NewWorkerEvent {
            provider_event_id: "approval-open".into(),
            at_ms: 1,
            kind: "approval_requested".into(),
            detail: String::new(),
            approval_id: Some("opaque\nrequest".into()),
            approval_summary: Some("review".into()),
        };
        db.cloud_worker_append_events("w1", std::slice::from_ref(&request), Some("approval-open"))
            .unwrap();
        let padding: Vec<_> = (0..EVENT_RETENTION + 2)
            .map(|n| NewWorkerEvent {
                provider_event_id: format!("padding-{n}"),
                at_ms: n as i64 + 2,
                kind: "output".into(),
                detail: String::new(),
                approval_id: None,
                approval_summary: None,
            })
            .collect();
        db.cloud_worker_append_events("w1", &padding, None).unwrap();
        drop(db);

        let reopened = Db::open_at(&path).unwrap();
        assert_eq!(
            reopened.cloud_worker_open_approvals("w1").unwrap(),
            vec![("opaque\nrequest".into(), "review".into())]
        );
        assert!(
            reopened
                .cloud_worker_append_events("w1", &[request], Some("approval-open"))
                .unwrap()
                .is_empty()
        );
        let resolved = NewWorkerEvent {
            provider_event_id: "approval-close".into(),
            at_ms: 2000,
            kind: "approval_resolved".into(),
            detail: String::new(),
            approval_id: Some("opaque\nrequest".into()),
            approval_summary: None,
        };
        reopened
            .cloud_worker_append_events(
                "w1",
                std::slice::from_ref(&resolved),
                Some("approval-close"),
            )
            .unwrap();
        let more: Vec<_> = (0..EVENT_RETENTION + 2)
            .map(|n| NewWorkerEvent {
                provider_event_id: format!("later-{n}"),
                at_ms: n as i64 + 3000,
                kind: "output".into(),
                detail: String::new(),
                approval_id: None,
                approval_summary: None,
            })
            .collect();
        reopened
            .cloud_worker_append_events("w1", &more, None)
            .unwrap();
        assert!(
            reopened
                .cloud_worker_append_events("w1", &[resolved], Some("approval-close"))
                .unwrap()
                .is_empty()
        );
        assert!(
            reopened
                .cloud_worker_open_approvals("w1")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn event_cursor_state_and_cost_projection_commit_together() {
        let db = Db::open_memory().unwrap();
        begin(&db, "w1");
        let events = [
            NewWorkerEvent {
                provider_event_id: "running".into(),
                at_ms: 1,
                kind: "state".into(),
                detail: "running".into(),
                approval_id: None,
                approval_summary: None,
            },
            NewWorkerEvent {
                provider_event_id: "cost".into(),
                at_ms: 2,
                kind: "cost".into(),
                detail: "1.25".into(),
                approval_id: None,
                approval_summary: None,
            },
        ];
        db.cloud_worker_append_events("w1", &events, Some("cost"))
            .unwrap();
        let row = db.cloud_worker("w1").unwrap().unwrap();
        assert_eq!(row.state, WorkerState::Running);
        assert_eq!(row.cost_usd, 1.25);
        assert_eq!(row.events_cursor.as_deref(), Some("cost"));
    }

    #[test]
    fn set_ref_refuses_a_different_reference() {
        let db = Db::open_memory().unwrap();
        begin(&db, "w1");
        db.cloud_worker_set_ref("w1", "r1").unwrap();
        db.cloud_worker_set_ref("w1", "r1").unwrap();
        assert!(db.cloud_worker_set_ref("w1", "r2").is_err());
    }

    fn limits(global: usize, env: Option<usize>, daily: f64) -> WorkerLimits {
        WorkerLimits {
            global_max_active: global,
            env_max_active: env,
            allow_metered: true,
            metered_daily_usd: daily,
            default_budget_usd: None,
            agents_may_raise_budget: false,
        }
    }

    fn refusal(error: anyhow::Error) -> crate::worker_budget::BudgetRefusal {
        error
            .downcast::<crate::worker_budget::BudgetRefusal>()
            .expect("typed budget refusal")
    }

    #[test]
    fn slot_exhaustion_refusal_names_holders_and_terminal_state_releases() {
        let db = Db::open_memory().unwrap();
        let caps = limits(2, Some(1), 100.0);
        db.cloud_worker_begin(new("w1"), &caps).unwrap();
        let env_full = refusal(db.cloud_worker_begin(new("w2"), &caps).unwrap_err());
        assert!(env_full.to_string().contains("w1"), "{env_full}");
        assert!(
            db.cloud_worker("w2").unwrap().is_none(),
            "refusal writes nothing"
        );
        let other = NewCloudWorker {
            env: "build-host-2",
            ..new("w3")
        };
        db.cloud_worker_begin(other.clone(), &caps).unwrap();
        let global_full = refusal(
            db.cloud_worker_begin(
                NewCloudWorker {
                    env: "build-host-3",
                    ..new("w4")
                },
                &caps,
            )
            .unwrap_err(),
        );
        assert_eq!(
            global_full.to_string(),
            "[workers] max_active = 2 reached; slots held by w1, w3"
        );
        db.cloud_worker_apply_state("w1", WorkerState::Failed, false, None, None)
            .unwrap();
        assert_eq!(db.cloud_worker_slot_holders(None).unwrap(), ["w3"]);
        db.cloud_worker_begin(new("w2"), &caps).unwrap();
    }

    #[test]
    fn reaper_reclaims_a_lease_whose_worker_is_terminal_or_gone() {
        let db = Db::open_memory().unwrap();
        begin(&db, "w1");
        begin(&db, "w2");
        // A crash (or an older build) left terminal state without a release.
        db.conn()
            .execute(
                "UPDATE cloud_workers SET state='completed' WHERE id='w1'",
                [],
            )
            .unwrap();
        // A lease whose worker row is gone (a database written with foreign
        // keys off; with them on the delete cascades).
        db.conn()
            .execute_batch(
                "PRAGMA foreign_keys=OFF;
                 INSERT INTO cloud_worker_slots(worker_id, env, acquired_ms) VALUES ('ghost', 'x', 0);
                 PRAGMA foreign_keys=ON;",
            )
            .unwrap();
        assert_eq!(db.cloud_worker_reap_slots().unwrap(), ["ghost", "w1"]);
        assert_eq!(db.cloud_worker_slot_holders(None).unwrap(), ["w2"]);
    }

    #[test]
    fn daily_metered_cap_sums_spend_across_workers_and_refuses_at_the_cap() {
        let db = Db::open_memory().unwrap();
        let now = crate::util::now_ms();
        let caps = limits(10, None, 5.0);
        let metered = |id| NewCloudWorker {
            billing: BillingClass::Metered,
            budget_usd: Some(10.0),
            ..new(id)
        };
        db.cloud_worker_begin(metered("w1"), &caps).unwrap();
        db.cloud_worker_begin(metered("w2"), &caps).unwrap();
        db.cloud_worker_begin(new("inc"), &caps).unwrap();
        db.cloud_worker_apply_state("w1", WorkerState::Starting, false, Some(2.0), None)
            .unwrap();
        // Cumulative reports: only the increase counts.
        db.cloud_worker_apply_state("w1", WorkerState::Running, false, Some(3.0), None)
            .unwrap();
        db.cloud_worker_apply_state("inc", WorkerState::Starting, false, Some(9.0), None)
            .unwrap();
        let spend = db.cloud_worker_spend_today(crate::util::now_ms()).unwrap();
        assert_eq!(spend.metered_today_usd, 3.0);
        assert_eq!(spend.today_usd, 12.0);
        assert!(db.cloud_worker_begin(metered("w3"), &caps).is_ok());
        let cost = NewWorkerEvent {
            provider_event_id: "c".into(),
            at_ms: now,
            kind: "cost".into(),
            detail: "2".into(),
            approval_id: None,
            approval_summary: None,
        };
        db.cloud_worker_append_events("w2", &[cost], None).unwrap();
        let refused = refusal(db.cloud_worker_begin(metered("w4"), &caps).unwrap_err());
        assert!(matches!(
            refused,
            crate::worker_budget::BudgetRefusal::DailyCapReached { spent_usd, cap_usd }
                if spent_usd == 5.0 && cap_usd == 5.0
        ));
        // Included work is not metered spend.
        db.cloud_worker_begin(new("inc2"), &caps).unwrap();
    }

    #[test]
    fn cumulative_cost_is_monotone_deduped_finite_and_allocated_by_event_time() {
        let db = Db::open_memory().unwrap();
        let now = crate::util::now_ms();
        db.cloud_worker_begin(new("cost-worker"), &WorkerLimits::unlimited())
            .unwrap();
        db.cloud_worker_apply_state("cost-worker", WorkerState::Starting, false, Some(2.0), None)
            .unwrap();
        let next_day = crate::worker_budget::utc_day(now + crate::worker_budget::DAY_MS);
        let event = NewWorkerEvent {
            provider_event_id: "cost-5".into(),
            at_ms: (next_day * crate::worker_budget::DAY_MS) + 1,
            kind: "cost".into(),
            detail: "5".into(),
            approval_id: None,
            approval_summary: None,
        };
        db.cloud_worker_append_events("cost-worker", std::slice::from_ref(&event), None)
            .unwrap();
        db.cloud_worker_append_events("cost-worker", &[event], None)
            .unwrap();
        db.cloud_worker_apply_state("cost-worker", WorkerState::Running, false, Some(2.0), None)
            .unwrap();
        db.cloud_worker_apply_state(
            "cost-worker",
            WorkerState::Running,
            false,
            Some(f64::INFINITY),
            None,
        )
        .unwrap();
        let row = db.cloud_worker("cost-worker").unwrap().unwrap();
        assert_eq!(row.cost_usd, 5.0);
        assert_eq!(
            db.cloud_worker_spend_on(crate::worker_budget::utc_day(now), None)
                .unwrap(),
            2.0
        );
        assert_eq!(db.cloud_worker_spend_on(next_day, None).unwrap(), 3.0);
    }

    #[test]
    fn budget_reached_event_pauses_and_raise_adds_to_the_budget() {
        let db = Db::open_memory().unwrap();
        let (row, _) = db
            .cloud_worker_begin(
                NewCloudWorker {
                    budget_usd: Some(1.0),
                    ..new("w1")
                },
                &WorkerLimits::unlimited(),
            )
            .unwrap();
        db.cloud_worker_set_ref("w1", "provider-w1").unwrap();
        let event = |id: &str, kind: &str, detail: &str| NewWorkerEvent {
            provider_event_id: id.into(),
            at_ms: 1,
            kind: kind.into(),
            detail: detail.into(),
            approval_id: None,
            approval_summary: None,
        };
        db.cloud_worker_append_events(
            "w1",
            &[
                event("a", "state", "running"),
                event("b", "budget_reached", ""),
            ],
            None,
        )
        .unwrap();
        let paused = db.cloud_worker("w1").unwrap().unwrap();
        assert_eq!(paused.state, WorkerState::PausedBudget);
        let status: String = db
            .conn()
            .query_row(
                "SELECT status FROM agent_dispatches WHERE id=?1",
                [row.roster_id.unwrap()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "waiting_human");
        assert_eq!(db.cloud_workers_paused_budget().unwrap().len(), 1);
        assert_eq!(db.cloud_worker_slot_holders(None).unwrap(), ["w1"]);
        assert_eq!(db.cloud_worker_raise_budget("w1", 2.5).unwrap(), 3.5);
        assert!(db.cloud_worker_raise_budget("w1", -1.0).is_err());
    }
}
