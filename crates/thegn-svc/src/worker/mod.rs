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
//! * Spend and slots are admitted before the intent is written (see
//!   [`budget`]): a metered spawn needs a budget, the daily metered cap and the
//!   env/global slot leases are checked in the intent's transaction.

pub mod budget;
pub mod conformance;
pub mod doctor;
pub mod driver;
pub mod events;
pub mod fake;
pub mod landing;
pub mod ledger;
pub mod observe;
pub mod reap;
pub mod status;

use std::collections::HashMap;
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use thegn_core::worker::{BillingClass, ResultArtifact, WorkerCaps, WorkerSpec, WorkerState};
use thegn_core::worker_budget::{BudgetRefusal, WorkerLimits};

pub use events::EventKind;
pub use ledger::WorkerLedger;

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
    pub const PREFLIGHT: &str = "preflight";
    pub const DOCTOR: &str = "doctor";
    pub const RAISE_BUDGET: &str = "raise_budget";
    pub const SET_BUDGET: &str = "set_budget";
    pub const BUDGET: &str = "budget";
}

/// What a provider call can fail with. Only [`Transient`](Self::Transient) and
/// [`RateLimited`](Self::RateLimited) are retried by the driver.
#[derive(Clone, PartialEq)]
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

impl std::fmt::Debug for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderError")
            .field("code", &self.stable_code())
            .field("summary", &self.safe_summary())
            .finish()
    }
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(v) => write!(f, "provider does not support `{v}`"),
            Self::RateLimited { retry_after } => {
                write!(f, "rate limited; retry after {}s", retry_after.as_secs())
            }
            Self::Transient(_) => f.write_str("provider is temporarily unavailable"),
            Self::NotFound => f.write_str("provider has no such worker"),
            Self::Refused(_) => f.write_str("provider refused the worker operation"),
            Self::Failed(_) => f.write_str("provider failed the worker operation"),
        }
    }
}

impl ProviderError {
    pub fn stable_code(&self) -> &'static str {
        use thegn_core::worker::WorkerError as E;
        match self {
            Self::Unsupported(_) => E::UnsupportedCapability.code(),
            Self::RateLimited { .. } | Self::Transient(_) => E::ProviderUnavailable.code(),
            Self::NotFound => E::NotFound.code(),
            Self::Refused(_) => E::InvalidRequest.code(),
            Self::Failed(_) => E::Failed.code(),
        }
    }

    pub fn safe_summary(&self) -> &'static str {
        use thegn_core::worker::WorkerError as E;
        match self {
            Self::Unsupported(_) => E::UnsupportedCapability.message(),
            Self::RateLimited { .. } | Self::Transient(_) => E::ProviderUnavailable.message(),
            Self::NotFound => E::NotFound.message(),
            Self::Refused(_) => E::InvalidRequest.message(),
            Self::Failed(_) => E::Failed.message(),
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

    /// Validate provider-enforceable request limits before create. Adapters
    /// must honor a supplied `max_turns` in `spawn`, or refuse preflight; the
    /// runtime cannot infer provider turns that are absent from normalized
    /// events.
    fn preflight<'a>(&'a self, _spec: &'a WorkerSpec) -> PFuture<'a, ()> {
        Box::pin(async move {
            if _spec.max_turns.is_some() {
                Err(ProviderError::Unsupported("max_turns"))
            } else {
                Ok(())
            }
        })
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
    fn raise_budget<'a>(&'a self, _worker: &'a ProviderRef, _budget_usd: f64) -> PFuture<'a, ()> {
        Box::pin(async { Err(ProviderError::Unsupported(verb::RAISE_BUDGET)) })
    }
    fn inventory(&self) -> PFuture<'_, Inventory> {
        Box::pin(async { Err(ProviderError::Unsupported(verb::INVENTORY)) })
    }
    fn archive<'a>(&'a self, _worker: &'a ProviderRef) -> PFuture<'a, ()> {
        Box::pin(async { Err(ProviderError::Unsupported(verb::ARCHIVE)) })
    }
    /// The provider-owned doctor rows (credential, reachability, version).
    /// Must be cheap and must not create anything; the doctor framework bounds
    /// it with a timeout. A check left out reads "not checked".
    fn doctor(&self) -> PFuture<'_, Vec<doctor::ProviderCheckRow>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// Replace the server-side spend cap (`WorkerCaps::HARD_BUDGET`). A
    /// worker paused at its cap resumes when the new cap is above its spend.
    fn set_budget<'a>(&'a self, _worker: &'a ProviderRef, _budget_usd: f64) -> PFuture<'a, ()> {
        Box::pin(async { Err(ProviderError::Unsupported(verb::SET_BUDGET)) })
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
    /// The selected approval request is no longer open for this worker.
    ApprovalNotPending {
        worker: String,
        request_id: String,
    },
    /// The worker is not in a state this verb accepts.
    WrongState {
        id: String,
        state: WorkerState,
        verb: &'static str,
    },
    /// The create has not returned a provider reference yet (intent only).
    NoProviderRef(String),
    /// Refused by spend or slot policy (nothing was created or changed).
    Budget(BudgetRefusal),
    Provider(ProviderError),
    Ledger(anyhow::Error),
}

impl std::fmt::Display for WorkerOpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(v) => write!(f, "worker provider does not support `{v}`"),
            Self::Unrecorded(id) => write!(f, "{id} is not in the worker ledger; refusing"),
            Self::CollectFirst(id) => write!(f, "worker {id} must be collected before archive"),
            Self::ApprovalNotPending { worker, request_id } => {
                write!(
                    f,
                    "approval {request_id} is not pending for worker {worker}"
                )
            }
            Self::WrongState { id, state, verb } => {
                write!(f, "worker {id} is {}; cannot {verb}", state.as_str())
            }
            Self::NoProviderRef(id) => write!(f, "worker {id} has no provider reference yet"),
            Self::Budget(refusal) => refusal.fmt(f),
            Self::Provider(e) => e.fmt(f),
            Self::Ledger(_) => f.write_str("worker ledger operation failed"),
        }
    }
}

impl std::error::Error for WorkerOpError {}

impl WorkerOpError {
    pub fn stable_code(&self) -> &'static str {
        use thegn_core::worker::WorkerError as E;
        match self {
            Self::Unsupported(_) => E::UnsupportedCapability.code(),
            Self::Unrecorded(_) | Self::NoProviderRef(_) => E::InvalidRequest.code(),
            Self::CollectFirst(_) | Self::ApprovalNotPending { .. } | Self::WrongState { .. } => {
                E::InvalidTransition.code()
            }
            Self::Budget(refusal) => refusal.error().code(),
            Self::Provider(error) => error.stable_code(),
            Self::Ledger(_) => E::Failed.code(),
        }
    }

    pub fn safe_summary(&self) -> &'static str {
        use thegn_core::worker::WorkerError as E;
        match self {
            Self::Unsupported(_) => E::UnsupportedCapability.message(),
            Self::Unrecorded(_) | Self::NoProviderRef(_) => E::InvalidRequest.message(),
            Self::CollectFirst(_) | Self::ApprovalNotPending { .. } | Self::WrongState { .. } => {
                E::InvalidTransition.message()
            }
            Self::Budget(refusal) => refusal.error().message(),
            Self::Provider(error) => error.safe_summary(),
            Self::Ledger(_) => E::Failed.message(),
        }
    }
}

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
        match error.downcast::<BudgetRefusal>() {
            Ok(refusal) => Self::Budget(refusal),
            Err(error) => Self::Ledger(error),
        }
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

/// A fresh ledger worker id: `wk-` and 32 random hex digits.
pub fn new_worker_id() -> Result<String, WorkerOpError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| WorkerOpError::Ledger(anyhow::anyhow!(error)))?;
    let mut id = String::from("wk-");
    for byte in bytes {
        use std::fmt::Write as _;
        write!(&mut id, "{byte:02x}")
            .map_err(|error| WorkerOpError::Ledger(anyhow::anyhow!(error)))?;
    }
    Ok(id)
}

/// A provider bound to the ledger. Cheap to clone.
#[derive(Clone)]
pub struct WorkerRuntime {
    pub(crate) ledger: WorkerLedger,
    pub(crate) provider: Arc<dyn WorkerProvider>,
    environment: Option<String>,
    provider_account: Option<String>,
    limits: WorkerLimits,
    drivers: Arc<Mutex<HashMap<String, tokio::task::AbortHandle>>>,
    creating: Arc<Mutex<HashSet<String>>>,
    inventory_retry_until: Arc<Mutex<Option<std::time::Instant>>>,
    budget_changes: Arc<tokio::sync::Mutex<()>>,
}

impl WorkerRuntime {
    pub(crate) fn new(ledger: WorkerLedger, provider: Arc<dyn WorkerProvider>) -> Self {
        Self {
            ledger,
            provider,
            environment: None,
            provider_account: None,
            limits: WorkerLimits::unlimited(),
            drivers: Arc::new(Mutex::new(HashMap::new())),
            creating: Arc::new(Mutex::new(HashSet::new())),
            inventory_retry_until: Arc::new(Mutex::new(None)),
            budget_changes: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    pub fn new_for_env(
        ledger: WorkerLedger,
        provider: Arc<dyn WorkerProvider>,
        environment: impl Into<String>,
    ) -> Self {
        Self::new_scoped(ledger, provider, environment, "default")
    }

    pub fn new_scoped(
        ledger: WorkerLedger,
        provider: Arc<dyn WorkerProvider>,
        environment: impl Into<String>,
        provider_account: impl Into<String>,
    ) -> Self {
        Self {
            ledger,
            provider,
            environment: Some(environment.into()),
            provider_account: Some(provider_account.into()),
            limits: WorkerLimits::unlimited(),
            drivers: Arc::new(Mutex::new(HashMap::new())),
            creating: Arc::new(Mutex::new(HashSet::new())),
            inventory_retry_until: Arc::new(Mutex::new(None)),
            budget_changes: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Admit and enforce under `limits` (default: no slot or daily cap; a
    /// metered spawn still needs a budget).
    #[must_use]
    pub fn with_limits(mut self, limits: WorkerLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn limits(&self) -> &WorkerLimits {
        &self.limits
    }

    pub fn ledger(&self) -> &WorkerLedger {
        &self.ledger
    }

    pub fn provider(&self) -> &Arc<dyn WorkerProvider> {
        &self.provider
    }

    pub(crate) fn attach_driver(&self, id: String, config: driver::DriverConfig) {
        drop(self.start_driver(id, config));
    }

    pub(crate) fn start_driver(
        &self,
        id: String,
        config: driver::DriverConfig,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let Ok(mut drivers) = self.drivers.lock() else {
            return None;
        };
        if drivers.contains_key(&id) {
            return None;
        }
        let registry = Arc::clone(&self.drivers);
        let worker_id = id.clone();
        let runtime = self.clone();
        let handle = tokio::spawn(async move {
            driver::drive_worker(runtime, worker_id.clone(), config).await;
            if let Ok(mut drivers) = registry.lock() {
                drivers.remove(&worker_id);
            }
        });
        drivers.insert(id, handle.abort_handle());
        Some(handle)
    }

    /// Run one provider call, timing and logging it ([`observe`]).
    pub(crate) async fn call<T>(
        &self,
        worker: &str,
        verb: &'static str,
        retries: u32,
        call: impl Future<Output = Result<T, ProviderError>>,
    ) -> Result<T, ProviderError> {
        observe::timed(self.provider.provider(), worker, verb, retries, call).await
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
            .filter(|row| {
                row.provider == self.provider.provider()
                    && self.environment.as_deref().is_none_or(|env| row.env == env)
                    && self
                        .provider_account
                        .as_deref()
                        .is_none_or(|account| row.provider_account == account)
            })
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

    /// Spawn a worker: admit and record the intent, preflight, provider create,
    /// then bind the reference. Returns the ledger id.
    pub async fn spawn(
        &self,
        env: &str,
        mut spec: WorkerSpec,
        worktree: &str,
        base_sha: &str,
        issue_id: &str,
    ) -> Result<String, WorkerOpError> {
        self.require(WorkerCaps::SPAWN, verb::SPAWN)?;
        self.require(WorkerCaps::INVENTORY, verb::INVENTORY)?;
        if spec.env != env {
            return Err(WorkerOpError::Unrecorded(
                "worker request environment does not match the selected environment".into(),
            ));
        }
        if self
            .environment
            .as_deref()
            .is_some_and(|configured| configured != env)
        {
            return Err(WorkerOpError::Unrecorded(format!(
                "environment {env} is not configured for this runtime"
            )));
        }
        if spec.budget_usd.is_none() {
            spec.budget_usd = self.limits.default_budget_usd;
        }
        let billing = spec.billing.strictest(self.provider.billing_class());
        thegn_core::worker_budget::check_spawn_budget(billing, spec.budget_usd, &self.limits)
            .map_err(WorkerOpError::Budget)?;
        let id = new_worker_id()?;
        let intent = ledger::IntentBudget {
            billing,
            budget_usd: spec.budget_usd,
            max_turns: spec.max_turns,
            timeout_ms: spec
                .timeout_secs
                .map(|secs| i64::try_from(secs.saturating_mul(1000)).unwrap_or(i64::MAX)),
        };
        // Intent first: if the process dies between here and the bind below,
        // `reconcile` finds the remote worker by this id. Admission (daily
        // cap, slot leases) commits in the same transaction.
        let (_, inserted) = self
            .ledger
            .begin_admitted(
                [
                    &id,
                    env,
                    self.provider.provider(),
                    self.provider_account.as_deref().unwrap_or("default"),
                    worktree,
                    base_sha,
                    issue_id,
                ],
                intent,
                self.limits.clone(),
            )
            .await?;
        if !inserted {
            return Err(WorkerOpError::Ledger(anyhow::anyhow!(
                "generated duplicate worker id"
            )));
        }
        if let Err(error) = self
            .call(&id, verb::PREFLIGHT, 0, self.provider.preflight(&spec))
            .await
        {
            self.ledger
                .apply_state(
                    &id,
                    WorkerState::Failed,
                    false,
                    None,
                    Some("provider preflight failed"),
                )
                .await?;
            return Err(error.into());
        }
        let request = SpawnRequest {
            worker_id: id.clone(),
            spec,
            worktree: worktree.to_string(),
            base_sha: base_sha.to_string(),
        };
        if let Ok(mut creating) = self.creating.lock() {
            creating.insert(id.clone());
        }
        let create_result = self
            .call(&id, verb::SPAWN, 0, self.provider.spawn(&request))
            .await;
        if let Ok(mut creating) = self.creating.lock() {
            creating.remove(&id);
        }
        match create_result {
            Ok(reference) => {
                if let Err(error) = self.ledger.bind_ref(&id, &reference.0).await {
                    self.ledger.set_cancel_pending(&id, true).await?;
                    match self
                        .call(&id, verb::CANCEL, 0, self.provider.cancel(&reference))
                        .await
                    {
                        Ok(()) | Err(ProviderError::NotFound) => {
                            self.ledger.set_cancel_pending(&id, false).await?;
                        }
                        Err(_) => {}
                    }
                    return Err(WorkerOpError::Ledger(error));
                }
                let bound = self
                    .ledger
                    .apply_state(&id, WorkerState::Starting, false, None, None)
                    .await?;
                if !bound {
                    self.ledger.set_cancel_pending(&id, true).await?;
                    match self
                        .call(&id, verb::CANCEL, 0, self.provider.cancel(&reference))
                        .await
                    {
                        Ok(()) | Err(ProviderError::NotFound) => {
                            self.ledger.set_cancel_pending(&id, false).await?
                        }
                        Err(error) => return Err(error.into()),
                    }
                    return Err(WorkerOpError::WrongState {
                        id,
                        state: WorkerState::Cancelled,
                        verb: verb::SPAWN,
                    });
                }
                if self.environment.is_some() {
                    self.attach_driver(id.clone(), driver::DriverConfig::default());
                }
                Ok(id)
            }
            // Outcome unknown: keep the intent for `reconcile`.
            Err(error @ ProviderError::Transient(_)) => {
                if self.environment.is_some() {
                    self.attach_driver(id, driver::DriverConfig::default());
                }
                Err(error.into())
            }
            Err(error) => {
                let note = format!("{}: {}", error.stable_code(), error.safe_summary());
                self.ledger
                    .apply_state(&id, WorkerState::Failed, false, None, Some(&note))
                    .await?;
                Err(error.into())
            }
        }
    }

    /// Cancel. Idempotent: a terminal worker and a vanished remote both succeed.
    pub async fn cancel(&self, id: &str) -> Result<(), WorkerOpError> {
        let _budget_change = self.budget_changes.lock().await;
        let (row, reference) = self.recorded(id).await?;
        self.require(WorkerCaps::CANCEL, verb::CANCEL)?;
        if row.state == WorkerState::Cancelled && reference.is_none() {
            return Ok(());
        }
        if row.state.is_terminal() && row.state != WorkerState::Cancelled {
            return Ok(());
        }
        self.ledger.set_cancel_pending(id, true).await?;
        let cancellation_acknowledged = if let Some(reference) = reference {
            match tokio::time::timeout(
                Duration::from_secs(30),
                self.call(id, verb::CANCEL, 0, self.provider.cancel(&reference)),
            )
            .await
            .map_err(|_| ProviderError::Transient("cancel timed out".into()))?
            {
                Ok(()) | Err(ProviderError::NotFound) => {}
                Err(error) => return Err(error.into()),
            }
            true
        } else {
            false
        };
        self.ledger
            .apply_state(id, WorkerState::Cancelled, false, None, None)
            .await?;
        if cancellation_acknowledged {
            self.ledger.set_cancel_pending(id, false).await?;
        }
        Ok(())
    }

    pub async fn send(&self, id: &str, message: &str) -> Result<(), WorkerOpError> {
        self.require(WorkerCaps::SEND_MESSAGE, verb::SEND)?;
        let (row, reference) = self.recorded_ref(id).await?;
        if row.state == WorkerState::PausedBudget {
            return Err(WorkerOpError::WrongState {
                id: id.to_string(),
                state: row.state,
                verb: verb::SEND,
            });
        }
        Ok(self
            .call(id, verb::SEND, 0, self.provider.send(&reference, message))
            .await?)
    }

    pub async fn interrupt(&self, id: &str) -> Result<(), WorkerOpError> {
        self.require(WorkerCaps::INTERRUPT, verb::INTERRUPT)?;
        let (_, reference) = self.recorded_ref(id).await?;
        Ok(self
            .call(id, verb::INTERRUPT, 0, self.provider.interrupt(&reference))
            .await?)
    }

    /// Raise a live worker's provider-side spend limit.
    pub async fn raise_budget(&self, id: &str, budget_usd: f64) -> Result<(), WorkerOpError> {
        self.require(WorkerCaps::RAISE_BUDGET, verb::RAISE_BUDGET)?;
        if !budget_usd.is_finite() || budget_usd <= 0.0 {
            return Err(WorkerOpError::Provider(ProviderError::Refused(
                "worker budget must be finite and positive".into(),
            )));
        }
        let (row, reference) = self.recorded_ref(id).await?;
        let paused_at_budget = row
            .note
            .as_deref()
            .and_then(|note| note.split_once(':'))
            .is_some_and(|(code, _)| {
                code.trim() == thegn_core::worker::WorkerError::BudgetExceeded.code()
            });
        if row.state.is_terminal() {
            return Err(WorkerOpError::WrongState {
                id: id.to_string(),
                state: row.state,
                verb: verb::RAISE_BUDGET,
            });
        }
        self.provider.raise_budget(&reference, budget_usd).await?;
        if paused_at_budget {
            self.ledger.clear_note(id).await?;
        }
        Ok(())
    }

    pub async fn approve(
        &self,
        id: &str,
        request_id: &str,
        allow: bool,
    ) -> Result<(), WorkerOpError> {
        self.require(WorkerCaps::APPROVE, verb::APPROVE)?;
        let (row, reference) = self.recorded_ref(id).await?;
        if row.state == WorkerState::PausedBudget {
            return Err(WorkerOpError::WrongState {
                id: id.to_string(),
                state: row.state,
                verb: verb::APPROVE,
            });
        }
        if !self
            .ledger
            .open_approvals(id)
            .await?
            .iter()
            .any(|(pending_id, _)| pending_id == request_id)
        {
            return Err(WorkerOpError::ApprovalNotPending {
                worker: id.to_string(),
                request_id: request_id.to_string(),
            });
        }
        Ok(self
            .call(
                id,
                verb::APPROVE,
                0,
                self.provider.approve(&reference, request_id, allow),
            )
            .await?)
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
        let result = self
            .call(id, verb::COLLECT, 0, self.provider.collect(&reference))
            .await?;
        self.ledger.mark_collected(id).await?;
        Ok(result)
    }

    /// Archive a finished worker. Idempotent. A `Completed` worker on a
    /// provider that can collect must be collected first.
    pub async fn archive(&self, id: &str) -> Result<(), WorkerOpError> {
        self.require(WorkerCaps::ARCHIVE, verb::ARCHIVE)?;
        let (row, reference) = self.recorded_ref(id).await?;
        if !row.state.is_terminal() {
            return Err(WorkerOpError::WrongState {
                id: id.to_string(),
                state: row.state,
                verb: verb::ARCHIVE,
            });
        }
        if row.state == WorkerState::Completed && !row.collected {
            return Err(WorkerOpError::CollectFirst(id.to_string()));
        }
        match self
            .call(id, verb::ARCHIVE, 0, self.provider.archive(&reference))
            .await
        {
            Ok(()) | Err(ProviderError::NotFound) => {}
            Err(error) => return Err(error.into()),
        }
        self.ledger.mark_archived(id).await?;
        Ok(())
    }

    /// Resolve the crash window: bind intent rows to the remote workers the
    /// provider lists under their id, fail intents a **complete** listing does
    /// not contain, and report (never touch) remote workers with no row.
    pub async fn reconcile(&self) -> Result<ReconcileReport, WorkerOpError> {
        self.reconcile_after(0).await
    }

    pub(crate) async fn reconcile_after(
        &self,
        retries: u32,
    ) -> Result<ReconcileReport, WorkerOpError> {
        self.require(WorkerCaps::INVENTORY, verb::INVENTORY)?;
        // Snapshot eligible intents before inventory starts. Rows created while
        // the provider call is in flight cannot be disproven by its result.
        let rows = self.ledger.list(Some(self.provider.provider())).await?;
        if let Ok(retry) = self.inventory_retry_until.lock()
            && let Some(until) = *retry
            && until > std::time::Instant::now()
        {
            return Err(WorkerOpError::Provider(ProviderError::RateLimited {
                retry_after: until.duration_since(std::time::Instant::now()),
            }));
        }
        let inventory = match self
            .call(
                observe::NO_WORKER,
                verb::INVENTORY,
                retries,
                self.provider.inventory(),
            )
            .await
        {
            Ok(inventory) => {
                if let Ok(mut retry) = self.inventory_retry_until.lock() {
                    *retry = None;
                }
                inventory
            }
            Err(error @ ProviderError::RateLimited { retry_after }) => {
                if let Ok(mut retry) = self.inventory_retry_until.lock() {
                    *retry = Some(std::time::Instant::now() + retry_after);
                }
                return Err(error.into());
            }
            Err(error) => return Err(error.into()),
        };
        let mut report = ReconcileReport::default();
        for row in rows.iter().filter(|r| {
            r.cancel_pending
                && r.provider_ref.is_some()
                && self.environment.as_deref().is_none_or(|env| r.env == env)
                && self
                    .provider_account
                    .as_deref()
                    .is_none_or(|account| r.provider_account == account)
        }) {
            let reference = ProviderRef(row.provider_ref.clone().unwrap_or_default());
            match self
                .call(&row.id, verb::CANCEL, 0, self.provider.cancel(&reference))
                .await
            {
                Ok(()) | Err(ProviderError::NotFound) => {
                    // Terminal state first: a deadline that drops this future
                    // between the writes leaves the intent set, which the
                    // driver retries, never a live row without it.
                    self.ledger
                        .apply_state(&row.id, WorkerState::Cancelled, false, None, None)
                        .await?;
                    self.ledger.set_cancel_pending(&row.id, false).await?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        for row in rows.iter().filter(|r| {
            r.provider_ref.is_none()
                && self.environment.as_deref().is_none_or(|env| r.env == env)
                && self
                    .provider_account
                    .as_deref()
                    .is_none_or(|account| r.provider_account == account)
        }) {
            if self
                .creating
                .lock()
                .is_ok_and(|creating| creating.contains(&row.id))
            {
                report.unresolved.push(row.id.clone());
                continue;
            }
            let matches: Vec<_> = inventory
                .entries
                .iter()
                .filter(|entry| entry.token.as_deref() == Some(row.id.as_str()))
                .collect();
            match matches.as_slice() {
                [entry] => {
                    self.ledger.bind_ref(&row.id, &entry.provider_ref.0).await?;
                    if row.cancel_pending || row.state == WorkerState::Cancelled {
                        // Cancelled while the create was in doubt: finish it.
                        match self
                            .call(
                                &row.id,
                                verb::CANCEL,
                                0,
                                self.provider.cancel(&entry.provider_ref),
                            )
                            .await
                        {
                            Ok(()) | Err(ProviderError::NotFound) => {}
                            Err(error) => return Err(error.into()),
                        }
                        self.ledger
                            .apply_state(&row.id, WorkerState::Cancelled, false, None, None)
                            .await?;
                        self.ledger.set_cancel_pending(&row.id, false).await?;
                    } else {
                        self.ledger
                            .apply_state_walk(&row.id, entry.state, false, None, None)
                            .await?;
                    }
                    report.adopted.push(row.id.clone());
                }
                [] if inventory.complete => {
                    if row.cancel_pending {
                        self.ledger.set_cancel_pending(&row.id, false).await?;
                        report.failed.push(row.id.clone());
                        continue;
                    }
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
                [] => report.unresolved.push(row.id.clone()),
                _ => {
                    return Err(WorkerOpError::Ledger(anyhow::anyhow!(
                        "ambiguous inventory token for worker {}",
                        row.id
                    )));
                }
            }
        }
        report.unrecorded = self.unrecorded_in(&rows, &inventory);
        Ok(report)
    }

    /// Whether `row` belongs to this runtime's environment and account.
    pub(crate) fn in_scope(&self, row: &thegn_core::db_workers::CloudWorkerRow) -> bool {
        self.environment.as_deref().is_none_or(|env| row.env == env)
            && self
                .provider_account
                .as_deref()
                .is_none_or(|account| row.provider_account == account)
    }

    /// Inventory entries no in-scope ledger row records (by reference or token).
    fn unrecorded_in(
        &self,
        rows: &[thegn_core::db_workers::CloudWorkerRow],
        inventory: &Inventory,
    ) -> Vec<ProviderRef> {
        inventory
            .entries
            .iter()
            .filter(|entry| {
                !rows.iter().any(|row| {
                    self.in_scope(row)
                        && (row.provider_ref.as_deref() == Some(entry.provider_ref.0.as_str())
                            || entry.token.as_deref() == Some(row.id.as_str()))
                })
            })
            .map(|entry| entry.provider_ref.clone())
            .collect()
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
#[cfg(test)]
mod tests_observability;
