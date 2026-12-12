//! Agent-only cloud worker runtime (THE-2877): the service-layer
//! [`WorkerProvider`] trait, the durable ledger, the per-worker driver and the
//! event log.
//!
//! `thegn_core::worker` owns the shared values (`WorkerSpec`, `WorkerState`,
//! `WorkerCaps`, `BillingClass`) and its small adapter trait; this module is the
//! richer service-side contract every real provider implements and must pass
//! [`conformance`] for. Providers may add private methods; the trait stays small.
//!
//! Safety rules the runtime enforces for every provider:
//! * The ledger intent (and roster row) is written **before** `spawn`; a lost
//!   create response is resolved by [`WorkerRuntime::reconcile`] through
//!   `inventory`, never by guessing.
//! * Only a worker with a ledger row is ever acted on. An inventory entry with
//!   no row is reported as unrecorded and left alone.
//! * A verb the provider has no capability for is refused with a typed
//!   [`WorkerOpError::Unsupported`] before any provider call.
//! * A completed worker must be `collect`ed before it is `archive`d.

pub mod conformance;
pub mod driver;
pub mod events;
pub mod fake;
pub mod ledger;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use thegn_core::worker::{BillingClass, ResultArtifact, WorkerCaps, WorkerSpec, WorkerState};

pub use events::EventKind;
use ledger::WorkerLedger;

/// Boxed provider future (keeps the trait object-safe without extra deps).
pub type PFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, ProviderError>> + Send + 'a>>;

/// Opaque provider handle of one remote worker.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProviderRef(pub String);

/// The verbs, as named in refusals.
pub mod verb {
    pub const SPAWN: &str = "spawn";
    pub const STATUS: &str = "status";
    pub const EVENTS: &str = "events";
    pub const SEND: &str = "send";
    pub const INTERRUPT: &str = "interrupt";
    pub const APPROVE: &str = "approve";
    pub const CANCEL: &str = "cancel";
    pub const COLLECT: &str = "collect";
    pub const INVENTORY: &str = "inventory";
    pub const ARCHIVE: &str = "archive";
}

/// What a provider call can fail with. Only [`Transient`](Self::Transient) and
/// [`RateLimited`](Self::RateLimited) are retried by the driver.
#[derive(Debug, Clone, PartialEq)]
pub enum ProviderError {
    /// The provider does not implement this verb.
    Unsupported(&'static str),
    /// HTTP 429-style: retry no sooner than `retry_after`.
    RateLimited {
        retry_after: Duration,
    },
    /// Outcome unknown (timeout, 5xx, dropped connection).
    Transient(String),
    NotFound,
    /// A definite refusal (auth, quota, invalid request).
    Refused(String),
    Failed(String),
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(v) => write!(f, "provider does not support `{v}`"),
            Self::RateLimited { retry_after } => {
                write!(f, "rate limited; retry after {}s", retry_after.as_secs())
            }
            Self::Transient(m) => write!(f, "transient provider error: {m}"),
            Self::NotFound => f.write_str("provider has no such worker"),
            Self::Refused(m) => write!(f, "provider refused: {m}"),
            Self::Failed(m) => write!(f, "provider failed: {m}"),
        }
    }
}

impl std::error::Error for ProviderError {}

/// A spawn request. `worker_id` is the ledger id and doubles as the
/// idempotency token: the provider must tag the remote worker with it so
/// `inventory` can match a create whose response was lost.
#[derive(Debug, Clone, PartialEq)]
pub struct SpawnRequest {
    pub worker_id: String,
    pub spec: WorkerSpec,
    pub worktree: String,
    pub base_sha: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WorkerStatus {
    pub state: WorkerState,
    pub cost_usd: Option<f64>,
    pub message: Option<String>,
}

/// One provider event. `id` is the provider's own event id and the dedupe key.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderEvent {
    pub id: String,
    pub at_ms: i64,
    pub kind: EventKind,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct CollectResult {
    pub artifacts: Vec<ResultArtifact>,
    /// Bundle reference for a worker that produced a git bundle.
    pub bundle: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InventoryEntry {
    pub provider_ref: ProviderRef,
    /// The `SpawnRequest::worker_id` the remote worker was tagged with, if any.
    pub token: Option<String>,
    pub state: WorkerState,
}

/// A provider listing. `complete == false` means the listing may be missing
/// workers (paginated, truncated or errored part-way): absence proves nothing.
#[derive(Debug, Clone, PartialEq)]
pub struct Inventory {
    pub entries: Vec<InventoryEntry>,
    pub complete: bool,
}

/// The provider contract. Optional verbs default to
/// [`ProviderError::Unsupported`]; the runtime also checks [`caps`](Self::caps)
/// first, so a provider that omits a capability is never called for it.
pub trait WorkerProvider: Send + Sync {
    /// Provider id, written to the ledger and used as the roster `agent_name`.
    fn provider(&self) -> &str;
    fn caps(&self) -> WorkerCaps;
    fn billing_class(&self) -> BillingClass;

    fn preflight<'a>(&'a self, _spec: &'a WorkerSpec) -> PFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    fn spawn<'a>(&'a self, request: &'a SpawnRequest) -> PFuture<'a, ProviderRef>;
    fn status<'a>(&'a self, worker: &'a ProviderRef) -> PFuture<'a, WorkerStatus>;
    /// Events after the provider event id `since` (all when `None`). A provider
    /// may return more than asked (reconnect overlap); the log dedupes.
    fn events<'a>(
        &'a self,
        _worker: &'a ProviderRef,
        _since: Option<&'a str>,
    ) -> PFuture<'a, Vec<ProviderEvent>> {
        Box::pin(async { Err(ProviderError::Unsupported(verb::EVENTS)) })
    }
    fn send<'a>(&'a self, _worker: &'a ProviderRef, _message: &'a str) -> PFuture<'a, ()> {
        Box::pin(async { Err(ProviderError::Unsupported(verb::SEND)) })
    }
    fn interrupt<'a>(&'a self, _worker: &'a ProviderRef) -> PFuture<'a, ()> {
        Box::pin(async { Err(ProviderError::Unsupported(verb::INTERRUPT)) })
    }
    fn approve<'a>(
        &'a self,
        _worker: &'a ProviderRef,
        _request_id: &'a str,
        _allow: bool,
    ) -> PFuture<'a, ()> {
        Box::pin(async { Err(ProviderError::Unsupported(verb::APPROVE)) })
    }
    /// Must be idempotent: cancelling a cancelled or gone worker succeeds or
    /// returns `NotFound`.
    fn cancel<'a>(&'a self, worker: &'a ProviderRef) -> PFuture<'a, ()>;
    fn collect<'a>(&'a self, _worker: &'a ProviderRef) -> PFuture<'a, CollectResult> {
        Box::pin(async { Err(ProviderError::Unsupported(verb::COLLECT)) })
    }
    fn inventory(&self) -> PFuture<'_, Inventory> {
        Box::pin(async { Err(ProviderError::Unsupported(verb::INVENTORY)) })
    }
    fn archive<'a>(&'a self, _worker: &'a ProviderRef) -> PFuture<'a, ()> {
        Box::pin(async { Err(ProviderError::Unsupported(verb::ARCHIVE)) })
    }
}

/// Why a runtime operation did not happen.
#[derive(Debug)]
pub enum WorkerOpError {
    /// The provider lacks the capability for this verb (nothing was called).
    Unsupported(&'static str),
    /// No ledger row: the runtime never acts on an unrecorded worker.
    Unrecorded(String),
    /// A completed worker must be collected before it is archived.
    CollectFirst(String),
    /// The worker is not in a state this verb accepts.
    WrongState {
        id: String,
        state: WorkerState,
        verb: &'static str,
    },
    /// The create has not returned a provider reference yet (intent only).
    NoProviderRef(String),
    Provider(ProviderError),
    Ledger(anyhow::Error),
}

impl std::fmt::Display for WorkerOpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(v) => write!(f, "worker provider does not support `{v}`"),
            Self::Unrecorded(id) => write!(f, "{id} is not in the worker ledger; refusing"),
            Self::CollectFirst(id) => write!(f, "worker {id} must be collected before archive"),
            Self::WrongState { id, state, verb } => {
                write!(f, "worker {id} is {}; cannot {verb}", state.as_str())
            }
            Self::NoProviderRef(id) => write!(f, "worker {id} has no provider reference yet"),
            Self::Provider(e) => e.fmt(f),
            Self::Ledger(e) => write!(f, "worker ledger: {e:#}"),
        }
    }
}

impl std::error::Error for WorkerOpError {}

impl From<ProviderError> for WorkerOpError {
    fn from(error: ProviderError) -> Self {
        match error {
            ProviderError::Unsupported(v) => Self::Unsupported(v),
            other => Self::Provider(other),
        }
    }
}

impl From<anyhow::Error> for WorkerOpError {
    fn from(error: anyhow::Error) -> Self {
        Self::Ledger(error)
    }
}

/// The result of [`WorkerRuntime::reconcile`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReconcileReport {
    /// Intent rows whose remote worker was found and bound.
    pub adopted: Vec<String>,
    /// Intent rows proven to have no remote worker (complete listing).
    pub failed: Vec<String>,
    /// Intent rows still unresolved (partial listing).
    pub unresolved: Vec<String>,
    /// Remote workers with no ledger row. Never acted on.
    pub unrecorded: Vec<ProviderRef>,
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn new_worker_id() -> String {
    let n = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    format!("wk-{:x}-{n:x}", thegn_core::util::now_ms())
}

/// A provider bound to the ledger. Cheap to clone.
#[derive(Clone)]
pub struct WorkerRuntime {
    pub(crate) ledger: WorkerLedger,
    pub(crate) provider: Arc<dyn WorkerProvider>,
}

impl WorkerRuntime {
    pub fn new(ledger: WorkerLedger, provider: Arc<dyn WorkerProvider>) -> Self {
        Self { ledger, provider }
    }

    pub fn ledger(&self) -> &WorkerLedger {
        &self.ledger
    }

    pub fn provider(&self) -> &Arc<dyn WorkerProvider> {
        &self.provider
    }

    fn require(&self, cap: WorkerCaps, verb: &'static str) -> Result<(), WorkerOpError> {
        if self.provider.caps().contains(cap) {
            Ok(())
        } else {
            Err(WorkerOpError::Unsupported(verb))
        }
    }

    /// The row and its provider ref; refuses an unrecorded id.
    async fn recorded(
        &self,
        id: &str,
    ) -> Result<(thegn_core::db_workers::CloudWorkerRow, Option<ProviderRef>), WorkerOpError> {
        let row = self
            .ledger
            .get(id)
            .await?
            .filter(|row| row.provider == self.provider.provider())
            .ok_or_else(|| WorkerOpError::Unrecorded(id.to_string()))?;
        let reference = row.provider_ref.clone().map(ProviderRef);
        Ok((row, reference))
    }

    async fn recorded_ref(
        &self,
        id: &str,
    ) -> Result<(thegn_core::db_workers::CloudWorkerRow, ProviderRef), WorkerOpError> {
        let (row, reference) = self.recorded(id).await?;
        let reference = reference.ok_or_else(|| WorkerOpError::NoProviderRef(id.to_string()))?;
        Ok((row, reference))
    }

    /// Spawn a worker: preflight, ledger intent + roster row, provider create,
    /// then bind the reference. Returns the ledger id.
    pub async fn spawn(
        &self,
        env: &str,
        spec: WorkerSpec,
        worktree: &str,
        base_sha: &str,
        issue_id: &str,
    ) -> Result<String, WorkerOpError> {
        self.require(WorkerCaps::SPAWN, verb::SPAWN)?;
        self.provider.preflight(&spec).await?;
        let id = new_worker_id();
        // Intent first: if the process dies between here and the bind below,
        // `reconcile` finds the remote worker by this id.
        self.ledger
            .begin(
                &id,
                env,
                self.provider.provider(),
                worktree,
                base_sha,
                issue_id,
            )
            .await?;
        let request = SpawnRequest {
            worker_id: id.clone(),
            spec,
            worktree: worktree.to_string(),
            base_sha: base_sha.to_string(),
        };
        match self.provider.spawn(&request).await {
            Ok(reference) => {
                self.ledger.bind_ref(&id, &reference.0).await?;
                self.ledger
                    .apply_state(&id, WorkerState::Starting, false, None, None)
                    .await?;
                Ok(id)
            }
            // Outcome unknown: keep the intent for `reconcile`.
            Err(error @ ProviderError::Transient(_)) => Err(error.into()),
            Err(error) => {
                self.ledger
                    .apply_state(
                        &id,
                        WorkerState::Failed,
                        false,
                        None,
                        Some(&error.to_string()),
                    )
                    .await?;
                Err(error.into())
            }
        }
    }

    /// Cancel. Idempotent: a terminal worker and a vanished remote both succeed.
    pub async fn cancel(&self, id: &str) -> Result<(), WorkerOpError> {
        let (row, reference) = self.recorded(id).await?;
        if row.state == WorkerState::Cancelled && reference.is_none() {
            return Ok(());
        }
        if row.state.is_terminal() && row.state != WorkerState::Cancelled {
            return Ok(());
        }
        if let Some(reference) = reference {
            match self.provider.cancel(&reference).await {
                Ok(()) | Err(ProviderError::NotFound) => {}
                Err(error) => return Err(error.into()),
            }
        }
        self.ledger
            .apply_state(id, WorkerState::Cancelled, false, None, None)
            .await?;
        Ok(())
    }

    pub async fn send(&self, id: &str, message: &str) -> Result<(), WorkerOpError> {
        self.require(WorkerCaps::SEND_MESSAGE, verb::SEND)?;
        let (_, reference) = self.recorded_ref(id).await?;
        Ok(self.provider.send(&reference, message).await?)
    }

    pub async fn interrupt(&self, id: &str) -> Result<(), WorkerOpError> {
        self.require(WorkerCaps::INTERRUPT, verb::INTERRUPT)?;
        let (_, reference) = self.recorded_ref(id).await?;
        Ok(self.provider.interrupt(&reference).await?)
    }

    pub async fn approve(
        &self,
        id: &str,
        request_id: &str,
        allow: bool,
    ) -> Result<(), WorkerOpError> {
        self.require(WorkerCaps::APPROVE, verb::APPROVE)?;
        let (_, reference) = self.recorded_ref(id).await?;
        Ok(self.provider.approve(&reference, request_id, allow).await?)
    }

    /// Collect a finished worker's result and record that it was collected.
    pub async fn collect(&self, id: &str) -> Result<CollectResult, WorkerOpError> {
        self.require(WorkerCaps::RESULTS, verb::COLLECT)?;
        let (row, reference) = self.recorded_ref(id).await?;
        if !row.state.is_terminal() {
            return Err(WorkerOpError::WrongState {
                id: id.to_string(),
                state: row.state,
                verb: verb::COLLECT,
            });
        }
        let result = self.provider.collect(&reference).await?;
        self.ledger.mark_collected(id).await?;
        Ok(result)
    }

    /// Archive a finished worker. Idempotent. A `Completed` worker on a
    /// provider that can collect must be collected first.
    pub async fn archive(&self, id: &str) -> Result<(), WorkerOpError> {
        self.require(WorkerCaps::ARCHIVE, verb::ARCHIVE)?;
        let (row, reference) = self.recorded(id).await?;
        if row.archived {
            return Ok(());
        }
        if !row.state.is_terminal() {
            return Err(WorkerOpError::WrongState {
                id: id.to_string(),
                state: row.state,
                verb: verb::ARCHIVE,
            });
        }
        if row.state == WorkerState::Completed
            && !row.collected
            && self.provider.caps().contains(WorkerCaps::RESULTS)
        {
            return Err(WorkerOpError::CollectFirst(id.to_string()));
        }
        if let Some(reference) = reference {
            match self.provider.archive(&reference).await {
                Ok(()) | Err(ProviderError::NotFound) => {}
                Err(error) => return Err(error.into()),
            }
        }
        self.ledger.mark_archived(id).await?;
        Ok(())
    }

    /// Resolve the crash window: bind intent rows to the remote workers the
    /// provider lists under their id, fail intents a **complete** listing does
    /// not contain, and report (never touch) remote workers with no row.
    pub async fn reconcile(&self) -> Result<ReconcileReport, WorkerOpError> {
        self.require(WorkerCaps::INVENTORY, verb::INVENTORY)?;
        let inventory = self.provider.inventory().await?;
        let rows = self.ledger.list(Some(self.provider.provider())).await?;
        let mut report = ReconcileReport::default();
        for row in rows.iter().filter(|r| r.provider_ref.is_none()) {
            let found = inventory
                .entries
                .iter()
                .find(|entry| entry.token.as_deref() == Some(row.id.as_str()));
            match found {
                Some(entry) => {
                    self.ledger.bind_ref(&row.id, &entry.provider_ref.0).await?;
                    if row.state == WorkerState::Cancelled {
                        // Cancelled while the create was in doubt: finish it.
                        match self.provider.cancel(&entry.provider_ref).await {
                            Ok(()) | Err(ProviderError::NotFound) => {}
                            Err(error) => return Err(error.into()),
                        }
                    } else {
                        self.ledger
                            .apply_state_walk(&row.id, entry.state, false, None, None)
                            .await?;
                    }
                    report.adopted.push(row.id.clone());
                }
                None if inventory.complete => {
                    if !row.state.is_terminal() {
                        self.ledger
                            .apply_state(
                                &row.id,
                                WorkerState::Failed,
                                false,
                                None,
                                Some("provider create never landed"),
                            )
                            .await?;
                    }
                    report.failed.push(row.id.clone());
                }
                None => report.unresolved.push(row.id.clone()),
            }
        }
        for entry in &inventory.entries {
            let known = rows.iter().any(|row| {
                row.provider_ref.as_deref() == Some(entry.provider_ref.0.as_str())
                    || entry.token.as_deref() == Some(row.id.as_str())
            });
            if !known {
                report.unrecorded.push(entry.provider_ref.clone());
            }
        }
        Ok(report)
    }
}

/// Resolve a worker provider by name. `fake-worker` is dev-channel only.
pub fn provider_for(name: &str, dev_channel: bool) -> Option<Arc<dyn WorkerProvider>> {
    match name {
        fake::FAKE_PROVIDER if dev_channel => {
            Some(Arc::new(fake::FakeWorkerProvider::new()) as Arc<dyn WorkerProvider>)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests;
