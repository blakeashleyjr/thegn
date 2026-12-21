//! Async face of the cloud worker ledger. Every call runs its SQLite work on
//! `spawn_blocking`, so drivers and callers never block the event loop. The SQL
//! itself lives in `thegn_core::db_workers`.

use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow};
use thegn_core::db::Db;
use thegn_core::db_workers::{CloudWorkerRow, NewCloudWorker, NewWorkerEvent, WorkerEventRow};
use thegn_core::worker::{BillingClass, WorkerState};
use thegn_core::worker_budget::{WorkerLimits, WorkerSpend};

/// The spend and limit fields of a worker intent (see [`WorkerLedger::begin_admitted`]).
#[derive(Debug, Clone, PartialEq)]
pub struct IntentBudget {
    pub billing: BillingClass,
    pub budget_usd: Option<f64>,
    pub max_turns: Option<u32>,
    pub timeout_ms: Option<i64>,
}

impl Default for IntentBudget {
    fn default() -> Self {
        Self {
            billing: BillingClass::Included,
            budget_usd: None,
            max_turns: None,
            timeout_ms: None,
        }
    }
}

use super::observe;

#[derive(Clone)]
pub struct WorkerLedger {
    db: Arc<Mutex<Db>>,
}

impl WorkerLedger {
    pub fn new(db: Db) -> Self {
        Self {
            db: Arc::new(Mutex::new(db)),
        }
    }

    /// An in-memory ledger (tests and the fake provider).
    pub fn in_memory() -> Result<Self> {
        Ok(Self::new(Db::open_memory()?))
    }

    async fn with<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Db) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || {
            let guard = db
                .lock()
                .map_err(|_| anyhow!("worker ledger lock poisoned"))?;
            f(&guard)
        })
        .await
        .map_err(|error| anyhow!("worker ledger task failed: {error}"))?
    }

    /// Record an included, unlimited intent (ledger row + roster row + slot)
    /// before the provider create. See [`begin_admitted`](Self::begin_admitted).
    #[allow(clippy::too_many_arguments)] // one column per ledger field, mirrored by the roster row
    pub async fn begin(
        &self,
        id: &str,
        env: &str,
        provider: &str,
        provider_account: &str,
        worktree: &str,
        base_sha: &str,
        issue_id: &str,
    ) -> Result<(CloudWorkerRow, bool)> {
        self.begin_admitted(
            [
                id,
                env,
                provider,
                provider_account,
                worktree,
                base_sha,
                issue_id,
            ],
            IntentBudget::default(),
            WorkerLimits::unlimited(),
        )
        .await
    }

    /// Record the intent after admitting it under `limits` (daily metered
    /// cap, env and global slot leases), all in one transaction. `fields` is
    /// `[id, env, provider, provider_account, worktree, base_sha, issue_id]`.
    /// A refusal downcasts to [`thegn_core::worker_budget::BudgetRefusal`].
    pub async fn begin_admitted(
        &self,
        fields: [&str; 7],
        budget: IntentBudget,
        limits: WorkerLimits,
    ) -> Result<(CloudWorkerRow, bool)> {
        let [
            id,
            env,
            provider,
            provider_account,
            worktree,
            base_sha,
            issue_id,
        ] = fields;
        let (id, env, provider, provider_account, worktree, base_sha, issue_id) = (
            id.to_string(),
            env.to_string(),
            provider.to_string(),
            provider_account.to_string(),
            worktree.to_string(),
            base_sha.to_string(),
            issue_id.to_string(),
        );
        let (row, inserted) = self
            .with(move |db| {
                db.cloud_worker_begin(
                    NewCloudWorker {
                        id: &id,
                        env: &env,
                        provider: &provider,
                        provider_account: &provider_account,
                        worktree: &worktree,
                        base_sha: &base_sha,
                        issue_id: &issue_id,
                        billing: budget.billing,
                        budget_usd: budget.budget_usd,
                        max_turns: budget.max_turns,
                        timeout_ms: budget.timeout_ms,
                    },
                    &limits,
                )
            })
            .await?;
        if inserted {
            observe::state_change(&row.provider, &row.id, None, row.state);
        }
        Ok((row, inserted))
    }

    /// Reclaim slot leases whose worker is terminal or gone.
    pub async fn reap_slots(&self) -> Result<Vec<String>> {
        self.with(|db| db.cloud_worker_reap_slots()).await
    }

    pub async fn slot_holders(&self, env: Option<&str>) -> Result<Vec<String>> {
        let env = env.map(str::to_string);
        self.with(move |db| db.cloud_worker_slot_holders(env.as_deref()))
            .await
    }

    pub async fn raise_budget(&self, id: &str, by_usd: f64) -> Result<f64> {
        let id = id.to_string();
        self.with(move |db| db.cloud_worker_raise_budget(&id, by_usd))
            .await
    }

    pub async fn spend_today(&self) -> Result<WorkerSpend> {
        self.with(|db| db.cloud_worker_spend_today(thegn_core::util::now_ms()))
            .await
    }

    pub async fn get(&self, id: &str) -> Result<Option<CloudWorkerRow>> {
        let id = id.to_string();
        self.with(move |db| db.cloud_worker(&id)).await
    }

    pub async fn list(&self, provider: Option<&str>) -> Result<Vec<CloudWorkerRow>> {
        let provider = provider.map(str::to_string);
        self.with(move |db| db.cloud_workers(provider.as_deref()))
            .await
    }

    /// Non-terminal workers: what a restart reattaches.
    pub async fn live(&self) -> Result<Vec<CloudWorkerRow>> {
        self.with(|db| db.cloud_workers_live()).await
    }

    pub async fn bind_ref(&self, id: &str, provider_ref: &str) -> Result<()> {
        let (id, provider_ref) = (id.to_string(), provider_ref.to_string());
        self.with(move |db| db.cloud_worker_set_ref(&id, &provider_ref))
            .await
    }

    pub async fn set_cancel_pending(&self, id: &str, pending: bool) -> Result<()> {
        let id = id.to_string();
        self.with(move |db| db.cloud_worker_set_cancel_pending(&id, pending))
            .await
    }

    pub async fn clear_note(&self, id: &str) -> Result<()> {
        let id = id.to_string();
        self.with(move |db| db.cloud_worker_clear_note(&id)).await
    }

    pub async fn apply_state(
        &self,
        id: &str,
        state: WorkerState,
        waiting_approval: bool,
        cost_usd: Option<f64>,
        note: Option<&str>,
    ) -> Result<bool> {
        let (id, note) = (id.to_string(), note.map(str::to_string));
        let (applied, steps) = self
            .with(move |db| {
                let before = db.cloud_worker(&id)?;
                let applied = db.cloud_worker_apply_state(
                    &id,
                    state,
                    waiting_approval,
                    cost_usd,
                    note.as_deref(),
                )?;
                let steps = match before {
                    Some(row) if applied && row.state != state => {
                        vec![StateStep::new(&row, row.state, state)]
                    }
                    _ => Vec::new(),
                };
                Ok((applied, steps))
            })
            .await?;
        log_steps(&steps);
        Ok(applied)
    }

    /// Like [`apply_state`](Self::apply_state), but a provider that skipped a
    /// state (`queued` straight to `running`) is walked through `starting`.
    pub async fn apply_state_walk(
        &self,
        id: &str,
        state: WorkerState,
        waiting_approval: bool,
        cost_usd: Option<f64>,
        note: Option<&str>,
    ) -> Result<bool> {
        let (id, note) = (id.to_string(), note.map(str::to_string));
        let (applied, steps) = self
            .with(move |db| walk_state(db, &id, state, waiting_approval, cost_usd, note.as_deref()))
            .await?;
        log_steps(&steps);
        Ok(applied)
    }

    pub async fn mark_collected(&self, id: &str) -> Result<()> {
        let id = id.to_string();
        self.with(move |db| db.cloud_worker_mark_collected(&id))
            .await
    }

    pub async fn mark_archived(&self, id: &str) -> Result<()> {
        let id = id.to_string();
        self.with(move |db| db.cloud_worker_mark_archived(&id))
            .await
    }

    /// Append events (deduped by provider event id). Returns the new rows.
    pub async fn append_events(
        &self,
        id: &str,
        events: Vec<NewWorkerEvent>,
        cursor: Option<String>,
    ) -> Result<Vec<WorkerEventRow>> {
        let id = id.to_string();
        let (fresh, steps) = self
            .with(move |db| {
                let (fresh, transitions) = db.cloud_worker_append_events_with_transitions(
                    &id,
                    &events,
                    cursor.as_deref(),
                )?;
                let row = db
                    .cloud_worker(&id)?
                    .ok_or_else(|| anyhow!("unknown cloud worker {id}"))?;
                let steps = transitions
                    .into_iter()
                    .map(|(from, to)| StateStep::new(&row, from, to))
                    .collect::<Vec<_>>();
                Ok((fresh, steps))
            })
            .await?;
        log_steps(&steps);
        Ok(fresh)
    }

    pub async fn events(
        &self,
        id: &str,
        after_seq: i64,
        limit: usize,
    ) -> Result<Vec<WorkerEventRow>> {
        let id = id.to_string();
        self.with(move |db| db.cloud_worker_events(&id, after_seq, limit))
            .await
    }

    /// Run arbitrary read-only checks against the database (tests, roster views).
    pub async fn read<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Db) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.with(f).await
    }

    pub async fn open_approvals(&self, id: &str) -> Result<Vec<(String, String)>> {
        let id = id.to_string();
        self.with(move |db| db.cloud_worker_open_approvals(&id))
            .await
    }
}

/// One logged state change (provider and worker are copied out of the row so
/// the log line is written on the caller's task, not the blocking pool).
struct StateStep {
    provider: String,
    worker: String,
    from: WorkerState,
    to: WorkerState,
}

impl StateStep {
    fn new(row: &CloudWorkerRow, from: WorkerState, to: WorkerState) -> Self {
        Self {
            provider: row.provider.clone(),
            worker: row.id.clone(),
            from,
            to,
        }
    }
}

fn log_steps(steps: &[StateStep]) {
    for step in steps {
        observe::state_change(&step.provider, &step.worker, Some(step.from), step.to);
    }
}

/// `apply_state_walk`'s SQLite half: apply `state`, stepping through
/// `starting`/`running` when the provider skipped them. Returns whether the
/// final state landed and every state change made on the way.
fn walk_state(
    db: &Db,
    id: &str,
    state: WorkerState,
    waiting_approval: bool,
    cost_usd: Option<f64>,
    note: Option<&str>,
) -> Result<(bool, Vec<StateStep>)> {
    let Some(row) = db.cloud_worker(id)? else {
        return Ok((false, Vec::new()));
    };
    if db.cloud_worker_apply_state(id, state, waiting_approval, cost_usd, note)? {
        let steps = if row.state == state {
            Vec::new()
        } else {
            vec![StateStep::new(&row, row.state, state)]
        };
        return Ok((true, steps));
    }
    let mut steps = Vec::new();
    // Step through the states the provider skipped.
    let mut current = row.state;
    for via in [WorkerState::Starting, WorkerState::Running] {
        if current.can_transition_to(state) || current == via || !current.can_transition_to(via) {
            continue;
        }
        if via == state || !db.cloud_worker_apply_state(id, via, false, None, None)? {
            break;
        }
        steps.push(StateStep::new(&row, current, via));
        current = via;
    }
    if current != row.state
        && current.can_transition_to(state)
        && db.cloud_worker_apply_state(id, state, waiting_approval, cost_usd, note)?
    {
        steps.push(StateStep::new(&row, current, state));
        return Ok((true, steps));
    }
    Ok((false, steps))
}
