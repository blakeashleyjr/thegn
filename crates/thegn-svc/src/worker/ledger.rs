//! Async face of the cloud worker ledger. Every call runs its SQLite work on
//! `spawn_blocking`, so drivers and callers never block the event loop. The SQL
//! itself lives in `thegn_core::db_workers`.

use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow};
use thegn_core::db::Db;
use thegn_core::db_workers::{CloudWorkerRow, NewCloudWorker, NewWorkerEvent, WorkerEventRow};
use thegn_core::worker::WorkerState;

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

    /// Record the intent (ledger row + roster row) before the provider create.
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
        let (id, env, provider, provider_account, worktree, base_sha, issue_id) = (
            id.to_string(),
            env.to_string(),
            provider.to_string(),
            provider_account.to_string(),
            worktree.to_string(),
            base_sha.to_string(),
            issue_id.to_string(),
        );
        self.with(move |db| {
            db.cloud_worker_begin(NewCloudWorker {
                id: &id,
                env: &env,
                provider: &provider,
                provider_account: &provider_account,
                worktree: &worktree,
                base_sha: &base_sha,
                issue_id: &issue_id,
            })
        })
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
        self.with(move |db| {
            db.cloud_worker_apply_state(&id, state, waiting_approval, cost_usd, note.as_deref())
        })
        .await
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
        self.with(move |db| {
            if db.cloud_worker_apply_state(
                &id,
                state,
                waiting_approval,
                cost_usd,
                note.as_deref(),
            )? {
                return Ok(true);
            }
            let Some(row) = db.cloud_worker(&id)? else {
                return Ok(false);
            };
            // Step through the states the provider skipped.
            let mut current = row.state;
            for via in [WorkerState::Starting, WorkerState::Running] {
                if current.can_transition_to(state)
                    || current == via
                    || !current.can_transition_to(via)
                {
                    continue;
                }
                if via == state || !db.cloud_worker_apply_state(&id, via, false, None, None)? {
                    break;
                }
                current = via;
            }
            if current != row.state && current.can_transition_to(state) {
                return db.cloud_worker_apply_state(
                    &id,
                    state,
                    waiting_approval,
                    cost_usd,
                    note.as_deref(),
                );
            }
            Ok(false)
        })
        .await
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
        self.with(move |db| db.cloud_worker_append_events(&id, &events, cursor.as_deref()))
            .await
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
