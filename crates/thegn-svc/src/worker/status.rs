//! The one worker status model (THE-2881). `thegn worker status --json` and the
//! `workers.status` control method both serialize [`WorkerStatusReport`], so
//! the two surfaces cannot drift. It is built from ledger rows only: no
//! provider call, no prompt, no event or transcript body.

use serde::{Deserialize, Serialize};
use thegn_core::db_workers::CloudWorkerRow;
use thegn_core::worker::WorkerState;

use super::WorkerLedger;

/// Schema version of [`WorkerStatusReport`]; bump on an incompatible change.
pub const STATUS_SCHEMA: u32 = 1;

/// Every recorded worker, oldest first as the ledger lists them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerStatusReport {
    pub schema: u32,
    pub workers: Vec<WorkerStatusEntry>,
}

/// One worker's status, as both surfaces print it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerStatusEntry {
    pub id: String,
    pub env: String,
    pub provider: String,
    /// The stable state spelling (`queued`, `running`, `completed`, ...).
    pub state: String,
    pub terminal: bool,
    pub waiting_approval: bool,
    /// The create has not returned a provider reference yet (an intent that
    /// `reconcile` still has to resolve).
    pub unresolved_intent: bool,
    pub cancel_pending: bool,
    pub collected: bool,
    pub archived: bool,
    pub cost_usd: f64,
    pub worktree: String,
    pub base_sha: String,
    /// A safe summary (stable code and fixed text), never provider free text.
    pub note: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
}

impl From<&CloudWorkerRow> for WorkerStatusEntry {
    fn from(row: &CloudWorkerRow) -> Self {
        Self {
            id: row.id.clone(),
            env: row.env.clone(),
            provider: row.provider.clone(),
            state: row.state.as_str().to_string(),
            terminal: row.state.is_terminal(),
            waiting_approval: row.waiting_approval,
            unresolved_intent: is_unresolved_intent(row),
            cancel_pending: row.cancel_pending,
            collected: row.collected,
            archived: row.archived,
            cost_usd: row.cost_usd,
            worktree: row.worktree.clone(),
            base_sha: row.base_sha.clone(),
            note: row.note.clone(),
            created_ms: row.created_ms,
            updated_ms: row.updated_ms,
        }
    }
}

/// A recorded intent whose provider create has not been bound or disproven.
pub fn is_unresolved_intent(row: &CloudWorkerRow) -> bool {
    row.provider_ref.is_none() && !row.state.is_terminal()
}

/// Whether a worker occupies a `[workers] max_active` slot.
pub fn holds_slot(row: &CloudWorkerRow) -> bool {
    !row.state.is_terminal() || row.cancel_pending
}

/// A completed worker whose result has not been collected yet.
pub fn holds_uncollected_result(row: &CloudWorkerRow) -> bool {
    row.state == WorkerState::Completed && !row.collected
}

impl WorkerStatusReport {
    pub fn from_rows(rows: &[CloudWorkerRow]) -> Self {
        Self {
            schema: STATUS_SCHEMA,
            workers: rows.iter().map(WorkerStatusEntry::from).collect(),
        }
    }

    /// Read the report from the ledger (on the blocking pool).
    pub async fn load(ledger: &WorkerLedger, provider: Option<&str>) -> anyhow::Result<Self> {
        Ok(Self::from_rows(&ledger.list(provider).await?))
    }
}
