//! The event-backed worker pane source.
//!
//! A worker pane has no PTY, so it does not go through `pane_source`'s
//! `ExecSource` or the PTY relay. This relay reads the worker's retained event
//! log after a durable sequence cursor and forwards new rows to the pane over
//! a channel. Ledger reads run on `spawn_blocking` inside `WorkerLedger`, and
//! the relay itself is a tokio task, so nothing here blocks the event loop.
//!
//! Reconnect is a restart from the pane's own cursor
//! (`WorkerTranscript::cursor`): rows at or below it are never re-sent, and the
//! transcript also dedupes by provider event id, so an overlapping re-read
//! cannot duplicate a line.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use futures::future::BoxFuture;
use thegn_core::db_workers::WorkerEventRow;
use thegn_svc::worker::WorkerLedger;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

/// Rows fetched per read; a full batch is followed by another read at once.
pub(crate) const BATCH: usize = 200;

/// Where a worker pane's events come from.
pub(crate) trait WorkerEventSource: Send + Sync {
    /// Retained events of `worker` with a sequence above `after_seq`, oldest
    /// first, at most `limit`.
    fn events_after<'a>(
        &'a self,
        worker: &'a str,
        after_seq: i64,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<WorkerEventRow>>>;
}

impl WorkerEventSource for WorkerLedger {
    fn events_after<'a>(
        &'a self,
        worker: &'a str,
        after_seq: i64,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<WorkerEventRow>>> {
        Box::pin(self.events(worker, after_seq, limit))
    }
}

/// What the relay sends the pane.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum WorkerPaneEvent {
    Events(Vec<WorkerEventRow>),
    /// A read failed; the relay keeps its cursor and retries on the next wake.
    ReadFailed,
}

/// Relay wake-ups: the driver (or a test) notifies after appending events;
/// `fallback` bounds how stale the pane can get if a notify is missed.
#[derive(Debug, Clone)]
pub(crate) struct RelayConfig {
    pub wake: Arc<Notify>,
    pub fallback: Duration,
}

/// Start relaying `worker`'s events after `after_seq` to `tx` until `cancel`
/// fires or the pane drops its receiver.
pub(crate) fn spawn_relay(
    source: Arc<dyn WorkerEventSource>,
    worker: String,
    after_seq: i64,
    config: RelayConfig,
    tx: mpsc::UnboundedSender<WorkerPaneEvent>,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut cursor = after_seq;
        loop {
            let full = match source.events_after(&worker, cursor, BATCH).await {
                Ok(rows) => {
                    let full = rows.len() >= BATCH;
                    if let Some(last) = rows.last() {
                        cursor = cursor.max(last.seq);
                        if tx.send(WorkerPaneEvent::Events(rows)).is_err() {
                            return;
                        }
                    }
                    full
                }
                Err(error) => {
                    tracing::debug!(worker = %worker, %error, "worker event read failed");
                    if tx.send(WorkerPaneEvent::ReadFailed).is_err() {
                        return;
                    }
                    false
                }
            };
            if full {
                continue;
            }
            tokio::select! {
                () = cancel.cancelled() => return,
                () = config.wake.notified() => {}
                () = tokio::time::sleep(config.fallback) => {}
            }
        }
    })
}
