//! One driver task per live worker. It polls status and events, appends the
//! new events to the log, applies legal state transitions (which move the
//! roster row), and backs off on transient errors, honouring `retry-after`.
//! Drivers run on the tokio runtime and do ledger I/O on `spawn_blocking`, so
//! none of this touches the render loop. [`reattach_all`] restarts a driver for
//! every non-terminal worker after a restart.

use std::time::Duration;

use thegn_core::worker::{WorkerCaps, WorkerState};
use tokio::task::JoinHandle;

use super::events::{encode, open_approvals};
use super::{ProviderError, ProviderRef, WorkerRuntime};

#[derive(Debug, Clone, Copy)]
pub struct DriverConfig {
    pub poll: Duration,
    pub backoff_base: Duration,
    pub backoff_max: Duration,
}

impl Default for DriverConfig {
    fn default() -> Self {
        Self {
            poll: Duration::from_secs(5),
            backoff_base: Duration::from_secs(2),
            backoff_max: Duration::from_secs(120),
        }
    }
}

/// What one poll found.
#[derive(Debug, Clone, PartialEq)]
pub enum Tick {
    /// Worker is terminal (or gone); the driver stops.
    Done,
    /// Polled fine.
    Polled,
    /// Wait at least this long before the next call.
    Backoff(Option<Duration>),
}

impl WorkerRuntime {
    /// Poll one worker once: status, events, state, roster.
    pub async fn poll_once(&self, id: &str) -> Result<Tick, anyhow::Error> {
        let Some(row) = self.ledger.get(id).await? else {
            return Ok(Tick::Done);
        };
        if row.state.is_terminal() {
            return Ok(Tick::Done);
        }
        let Some(reference) = row.provider_ref.clone().map(ProviderRef) else {
            // Intent only: try to resolve the crash window.
            if self.provider.caps().contains(WorkerCaps::INVENTORY)
                && let Err(error) = self.reconcile().await
            {
                tracing::debug!(worker = id, %error, "worker reconcile failed");
                return Ok(Tick::Backoff(None));
            }
            return Ok(Tick::Polled);
        };
        let caps = self.provider.caps();
        match self.poll_remote(id, &row, &reference, caps).await {
            Ok(()) => Ok(Tick::Polled),
            Err(ProviderError::RateLimited { retry_after }) => Ok(Tick::Backoff(Some(retry_after))),
            Err(ProviderError::NotFound) => {
                self.ledger
                    .apply_state(
                        id,
                        WorkerState::Failed,
                        false,
                        None,
                        Some("provider lost the worker"),
                    )
                    .await?;
                Ok(Tick::Done)
            }
            Err(error) => {
                tracing::debug!(worker = id, %error, "worker poll failed");
                Ok(Tick::Backoff(None))
            }
        }
    }

    async fn poll_remote(
        &self,
        id: &str,
        row: &thegn_core::db_workers::CloudWorkerRow,
        reference: &ProviderRef,
        caps: WorkerCaps,
    ) -> Result<(), ProviderError> {
        let ledger_err = |e: anyhow::Error| ProviderError::Failed(format!("ledger: {e:#}"));
        let mut new_state = None;
        let mut cost = None;
        // Status first, then events: whatever the provider logged before it
        // reported a terminal state is fetched after it, so none is missed.
        let mut status = None;
        if caps.contains(WorkerCaps::STATUS) {
            status = Some(self.provider.status(reference).await?);
        }
        if caps.contains(WorkerCaps::EVENTS) {
            let events = self
                .provider
                .events(reference, row.events_cursor.as_deref())
                .await?;
            let cursor = events.last().map(|e| e.id.clone());
            let encoded: Vec<_> = events.iter().map(encode).collect();
            let fresh = self
                .ledger
                .append_events(id, encoded, cursor)
                .await
                .map_err(ledger_err)?;
            for event in &events {
                if !fresh.iter().any(|f| f.provider_event_id == event.id) {
                    continue;
                }
                match &event.kind {
                    super::EventKind::State(state) => new_state = Some(*state),
                    super::EventKind::Cost(usd) => cost = Some(*usd),
                    _ => {}
                }
            }
        }
        if let Some(status) = status {
            new_state = Some(status.state);
            cost = status.cost_usd.or(cost);
        }
        let log = self
            .ledger
            .events(id, 0, 100_000)
            .await
            .map_err(ledger_err)?;
        let waiting = !open_approvals(&log).is_empty();
        let state = new_state.unwrap_or(row.state);
        self.ledger
            .apply_state_walk(id, state, waiting, cost, None)
            .await
            .map_err(ledger_err)?;
        Ok(())
    }
}

/// Drive one worker until it is terminal.
pub async fn drive_worker(runtime: WorkerRuntime, id: String, config: DriverConfig) {
    let mut failures: u32 = 0;
    loop {
        let wait = match runtime.poll_once(&id).await {
            Ok(Tick::Done) => return,
            Ok(Tick::Polled) => {
                failures = 0;
                config.poll
            }
            Ok(Tick::Backoff(retry_after)) => {
                failures = failures.saturating_add(1);
                let exp = config
                    .backoff_base
                    .saturating_mul(1u32 << failures.min(10).saturating_sub(1))
                    .min(config.backoff_max);
                retry_after.map_or(exp, |r| r.max(config.backoff_base))
            }
            Err(error) => {
                tracing::warn!(worker = %id, %error, "worker ledger error; backing off");
                failures = failures.saturating_add(1);
                config.backoff_max
            }
        };
        tokio::time::sleep(wait).await;
    }
}

/// Start a driver for `id` on the tokio runtime.
pub fn spawn_driver(runtime: &WorkerRuntime, id: String, config: DriverConfig) -> JoinHandle<()> {
    tokio::spawn(drive_worker(runtime.clone(), id, config))
}

/// After a restart: resolve crash-window intents, then drive every
/// non-terminal worker of this provider.
pub async fn reattach_all(
    runtime: &WorkerRuntime,
    config: DriverConfig,
) -> anyhow::Result<Vec<(String, JoinHandle<()>)>> {
    if runtime.provider.caps().contains(WorkerCaps::INVENTORY)
        && let Err(error) = runtime.reconcile().await
    {
        tracing::warn!(%error, "worker reconcile at reattach failed");
    }
    let provider = runtime.provider.provider().to_string();
    Ok(runtime
        .ledger
        .live()
        .await?
        .into_iter()
        .filter(|row| row.provider == provider)
        .map(|row| {
            let handle = spawn_driver(runtime, row.id.clone(), config);
            (row.id, handle)
        })
        .collect())
}
