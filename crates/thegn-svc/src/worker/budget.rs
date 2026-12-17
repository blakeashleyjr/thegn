//! Per-worker spend cap, timeout and budget raises (THE-2879).
//!
//! Admission (budget required for metered work, the daily metered cap, slot
//! leases) happens in [`WorkerRuntime::spawn`] and the ledger transaction.
//! This module enforces limits while a worker runs and raises its budget:
//!
//! * A provider with `WorkerCaps::HARD_BUDGET` received the cap at spawn and
//!   reports `budget_reached`, which the ledger maps to `paused_budget`.
//! * Otherwise thegn checks reported spend after every poll and interrupts the
//!   worker at its cap (cancels it when the provider cannot interrupt).
//! * A worker past its `timeout` is cancelled.
//! * `raise_budget_by` adds to the thegn-side cap and resumes a paused worker.
//!   (`WorkerRuntime::raise_budget` is the separate provider-side absolute raise.)

use thegn_core::worker::{WorkerCaps, WorkerState};
use thegn_core::worker_budget::{RaiseOrigin, budget_reached, check_raise};

use super::{ProviderError, ProviderRef, WorkerOpError, WorkerRuntime, verb};

/// Ledger note for a worker thegn stopped at its cap.
pub const NOTE_BUDGET_REACHED: &str = "budget reached";
/// Ledger note for a worker thegn cancelled at its cap because the provider
/// cannot interrupt it.
pub const NOTE_BUDGET_CANCELLED: &str = "budget reached; provider cannot pause, cancelled";
/// Ledger note for a worker cancelled past its timeout.
pub const NOTE_TIMEOUT: &str = "timeout reached";
/// Message sent to a thegn-paused worker when its budget is raised.
pub const RESUME_MESSAGE: &str = "Budget raised; continue.";

impl WorkerRuntime {
    /// Enforce the timeout and the thegn-side spend cap after a poll.
    /// Returns true when an already terminal worker needs no further limit action.
    pub async fn enforce_limits(&self, id: &str) -> Result<bool, WorkerOpError> {
        let (row, _) = match self.recorded(id).await {
            Ok(row) => row,
            Err(WorkerOpError::Unrecorded(_)) => return Ok(true),
            Err(error) => return Err(error),
        };
        if row.state.is_terminal() {
            return Ok(true);
        }
        let caps = self.provider.caps();
        let now = thegn_core::util::now_ms();
        if let Some(limit) = row.timeout_ms
            && now.saturating_sub(row.created_ms) >= limit
        {
            self.cancel_with_note(id, NOTE_TIMEOUT).await?;
            return Ok(false);
        }
        if row.state != WorkerState::Running
            || caps.contains(WorkerCaps::HARD_BUDGET)
            || !budget_reached(row.cost_usd, row.budget_usd)
        {
            return Ok(false);
        }
        let Some(reference) = row.provider_ref.clone().map(ProviderRef) else {
            return Ok(false);
        };
        if caps.contains(WorkerCaps::INTERRUPT) {
            match tokio::time::timeout(
                std::time::Duration::from_secs(30),
                self.provider.interrupt(&reference),
            )
            .await
            .map_err(|_| ProviderError::Transient("interrupt timed out".into()))?
            {
                Ok(()) => {}
                Err(ProviderError::NotFound) => return Ok(false),
                Err(error) => return Err(error.into()),
            }
            self.ledger
                .apply_state(
                    id,
                    WorkerState::PausedBudget,
                    false,
                    None,
                    Some(NOTE_BUDGET_REACHED),
                )
                .await?;
            tracing::info!(target: "thegn::worker", worker = id, "worker paused at its budget");
            return Ok(false);
        }
        self.cancel_with_note(id, NOTE_BUDGET_CANCELLED).await?;
        Ok(false)
    }

    async fn cancel_with_note(&self, id: &str, note: &str) -> Result<(), WorkerOpError> {
        self.cancel(id).await?;
        // Same-state apply only records the note.
        self.ledger
            .apply_state(id, WorkerState::Cancelled, false, None, Some(note))
            .await?;
        Ok(())
    }

    /// `worker budget <id> --raise <usd>`: add `by_usd` to the worker's cap.
    /// A hard-budget provider gets the new cap first; a worker paused at its
    /// cap resumes once the new cap is above its spend. Returns the new cap.
    pub async fn raise_budget_by(
        &self,
        id: &str,
        by_usd: f64,
        origin: RaiseOrigin,
    ) -> Result<f64, WorkerOpError> {
        check_raise(origin, by_usd, &self.limits).map_err(WorkerOpError::Budget)?;
        let _change = self.budget_changes.lock().await;
        let (row, reference) = self.recorded(id).await?;
        if row.state.is_terminal() || row.cancel_pending || reference.is_none() {
            return Err(WorkerOpError::WrongState {
                id: id.to_string(),
                state: row.state,
                verb: verb::BUDGET,
            });
        }
        let caps = self.provider.caps();
        let new_budget = row.budget_usd.unwrap_or(0.0) + by_usd;
        if !new_budget.is_finite() {
            return Err(WorkerOpError::Budget(
                thegn_core::worker_budget::BudgetRefusal::InvalidAmount,
            ));
        }
        // Complete provider-side work before committing the additive ledger
        // update. A failed resume can then be retried without raising twice.
        if caps.contains(WorkerCaps::HARD_BUDGET)
            && let Some(reference) = reference.as_ref()
        {
            tokio::time::timeout(
                std::time::Duration::from_secs(30),
                self.provider.set_budget(reference, new_budget),
            )
            .await
            .map_err(|_| ProviderError::Transient("set budget timed out".into()))??;
        }
        if row.state == WorkerState::PausedBudget && !budget_reached(row.cost_usd, Some(new_budget))
        {
            if !caps.contains(WorkerCaps::HARD_BUDGET) {
                if !caps.contains(WorkerCaps::SEND_MESSAGE) {
                    return Err(WorkerOpError::Unsupported(verb::SEND));
                }
                if let Some(reference) = reference.as_ref() {
                    tokio::time::timeout(
                        std::time::Duration::from_secs(30),
                        self.provider.send(reference, RESUME_MESSAGE),
                    )
                    .await
                    .map_err(|_| ProviderError::Transient("resume timed out".into()))??;
                }
            }
        }
        let committed = self.ledger.raise_budget(id, by_usd).await?;
        if row.state == WorkerState::PausedBudget && !budget_reached(row.cost_usd, Some(committed))
        {
            self.ledger
                .apply_state(id, WorkerState::Running, false, None, None)
                .await?;
        }
        Ok(committed)
    }
}

#[cfg(test)]
#[path = "budget_tests.rs"]
mod tests;
