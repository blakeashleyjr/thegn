//! One driver task per live worker. It polls status and events, appends the
//! new events to the log, applies legal state transitions (which move the
//! roster row), and backs off on transient errors, honouring `retry-after`.
//! Drivers run on the tokio runtime and do ledger I/O on `spawn_blocking`, so
//! none of this touches the render loop. [`reattach_all`] restores live
//! workers and drains retained final events after a restart.

use std::time::Duration;

use thegn_core::worker::{WorkerCaps, WorkerState};
use tokio::task::JoinHandle;

use super::events::encode;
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
        self.poll_once_after(id, 0).await
    }

    /// [`poll_once`](Self::poll_once) after `retries` consecutive backoffs; the
    /// count is logged on every provider call this poll makes.
    pub async fn poll_once_after(&self, id: &str, retries: u32) -> Result<Tick, anyhow::Error> {
        let Some(row) = self.ledger.get(id).await? else {
            return Ok(Tick::Done);
        };
        if row.provider != self.provider.provider()
            || self
                .environment
                .as_deref()
                .is_some_and(|env| row.env != env)
            || self
                .provider_account
                .as_deref()
                .is_some_and(|account| row.provider_account != account)
        {
            anyhow::bail!("worker runtime scope does not match ledger row");
        }
        if row.cancel_pending
            && let Some(reference) = row.provider_ref.as_deref()
        {
            let reference = ProviderRef(reference.to_string());
            match self
                .call(
                    id,
                    super::verb::CANCEL,
                    retries,
                    self.provider.cancel(&reference),
                )
                .await
            {
                Ok(()) | Err(ProviderError::NotFound) => {
                    self.ledger.set_cancel_pending(id, false).await?;
                    self.ledger
                        .apply_state(id, WorkerState::Cancelled, false, None, None)
                        .await?;
                    return Ok(Tick::Done);
                }
                Err(ProviderError::RateLimited { retry_after }) => {
                    return Ok(Tick::Backoff(Some(retry_after)));
                }
                Err(error) => {
                    tracing::debug!(
                        worker = id,
                        code = error.stable_code(),
                        "worker cancellation retry failed: {}",
                        error.safe_summary()
                    );
                    return Ok(Tick::Backoff(None));
                }
            }
        }
        let Some(reference) = row.provider_ref.clone().map(ProviderRef) else {
            // Intent only: try to resolve the crash window.
            if self.provider.caps().contains(WorkerCaps::INVENTORY) {
                match self.reconcile_after(retries).await {
                    Ok(_) => return Ok(Tick::Polled),
                    Err(super::WorkerOpError::Provider(ProviderError::RateLimited {
                        retry_after,
                    })) => return Ok(Tick::Backoff(Some(retry_after))),
                    Err(error) => {
                        tracing::debug!(
                            worker = id,
                            code = error.stable_code(),
                            "worker reconcile failed: {}",
                            error.safe_summary()
                        );
                        return Ok(Tick::Backoff(None));
                    }
                }
            }
            return Ok(Tick::Polled);
        };
        let caps = self.provider.caps();
        match self.poll_remote(id, &row, &reference, caps, retries).await {
            Ok(()) if row.state.is_terminal() => Ok(Tick::Done),
            Ok(()) => {
                let updated = self
                    .ledger
                    .get(id)
                    .await?
                    .is_some_and(|row| row.state.is_terminal());
                Ok(if updated { Tick::Done } else { Tick::Polled })
            }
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
                tracing::debug!(
                    worker = id,
                    code = error.stable_code(),
                    "worker poll failed: {}",
                    error.safe_summary()
                );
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
        retries: u32,
    ) -> Result<(), ProviderError> {
        let ledger_err = |e: anyhow::Error| ProviderError::Failed(format!("ledger: {e:#}"));
        let mut new_state = None;
        let mut cost = None;
        // Status first, then events: whatever the provider logged before it
        // reported a terminal state is fetched after it, so none is missed.
        let mut status = None;
        if caps.contains(WorkerCaps::STATUS) {
            status = Some(
                self.call(
                    id,
                    super::verb::STATUS,
                    retries,
                    self.provider.status(reference),
                )
                .await?,
            );
        }
        if caps.contains(WorkerCaps::EVENTS) {
            let events = self
                .call(
                    id,
                    super::verb::EVENTS,
                    retries,
                    self.provider
                        .events(reference, row.events_cursor.as_deref()),
                )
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
        let open = self.ledger.open_approvals(id).await.map_err(ledger_err)?;
        let waiting = !open.is_empty();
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
        let wait = match runtime.poll_once_after(&id, failures).await {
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
                retry_after.map_or(exp, |r| r.max(exp))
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
/// live worker of this provider and any terminal worker with events to drain.
pub async fn reattach_all(
    runtime: &WorkerRuntime,
    config: DriverConfig,
) -> anyhow::Result<Vec<(String, JoinHandle<()>)>> {
    if runtime.provider.caps().contains(WorkerCaps::INVENTORY)
        && let Err(error) = runtime.reconcile().await
    {
        tracing::warn!(
            code = error.stable_code(),
            "worker reconcile at reattach failed: {}",
            error.safe_summary()
        );
    }
    let provider = runtime.provider.provider().to_string();
    Ok(runtime
        .ledger
        .list(Some(&provider))
        .await?
        .into_iter()
        .filter(|row| {
            row.provider == provider
                && runtime
                    .environment
                    .as_deref()
                    .is_none_or(|env| row.env == env)
                && runtime
                    .provider_account
                    .as_deref()
                    .is_none_or(|account| row.provider_account == account)
                && (row.cancel_pending
                    || !row.state.is_terminal()
                    || (runtime.provider.caps().contains(WorkerCaps::EVENTS)
                        && row.provider_ref.is_some()))
        })
        .map(|row| {
            let handle = runtime.start_driver(row.id.clone(), config);
            (row.id, handle)
        })
        .filter_map(|(id, handle)| handle.map(|handle| (id, handle)))
        .collect())
}
