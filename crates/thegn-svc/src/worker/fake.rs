//! Scriptable fake worker provider (`provider = "fake-worker"`): scripted event
//! timelines, configurable caps and billing class, a bundle result, injected
//! failures and 429s. Everything downstream tests against it before a real
//! provider exists. [`provider_for`](super::provider_for) only hands it out on
//! the dev channel.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use thegn_core::worker::{BillingClass, ResultArtifact, WorkerCaps, WorkerSpec, WorkerState};

use super::conformance::Subject;
use super::doctor::ProviderCheckRow;
use super::{
    CollectResult, EventKind, Inventory, InventoryEntry, PFuture, ProviderError, ProviderEvent,
    ProviderRef, SpawnRequest, WorkerProvider, WorkerStatus, verb,
};

pub const FAKE_PROVIDER: &str = "fake-worker";

/// What the fake's doctor hook reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FakeHealth {
    /// Credential, reachability and version all pass.
    Good,
    /// No credential, unreachable, unknown version.
    Broken,
    /// The hook never answers (exercises the doctor timeout).
    Hang,
}

/// Every capability the fake can claim.
pub fn all_caps() -> WorkerCaps {
    WorkerCaps::SPAWN
        .union(WorkerCaps::STATUS)
        .union(WorkerCaps::CANCEL)
        .union(WorkerCaps::RESULTS)
        .union(WorkerCaps::SEND_MESSAGE)
        .union(WorkerCaps::EVENTS)
        .union(WorkerCaps::INTERRUPT)
        .union(WorkerCaps::APPROVE)
        .union(WorkerCaps::INVENTORY)
        .union(WorkerCaps::ARCHIVE)
        .union(WorkerCaps::RAISE_BUDGET)
}

struct FakeWorker {
    token: Option<String>,
    state: WorkerState,
    cost: f64,
    budget_usd: Option<f64>,
    log: Vec<ProviderEvent>,
    pending: VecDeque<EventKind>,
    archived: bool,
    cancels: u32,
}

struct Inner {
    caps: WorkerCaps,
    billing: BillingClass,
    timeline: Vec<EventKind>,
    bundle: Option<String>,
    workers: BTreeMap<String, FakeWorker>,
    next_ref: u64,
    next_event: u64,
    failures: VecDeque<(&'static str, ProviderError)>,
    lose_next_spawn: Option<bool>,
    inventory_complete: bool,
    replay_all: bool,
    spawn_calls: u32,
    health: FakeHealth,
}

#[derive(Clone)]
pub struct FakeWorkerProvider {
    inner: Arc<Mutex<Inner>>,
}

impl Default for FakeWorkerProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeWorkerProvider {
    /// All caps, `Included` billing, and a `Running -> output -> Completed`
    /// timeline that advances one step per `status` call. Public so the
    /// daemon's worker-verb tests can script a bundle (THE-2878); production
    /// reaches it only through the dev-channel `provider_for`.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                caps: all_caps(),
                billing: BillingClass::Included,
                timeline: vec![
                    EventKind::State(WorkerState::Running),
                    EventKind::Output("working".into()),
                    EventKind::State(WorkerState::Completed),
                ],
                bundle: Some("bundle://fake/result".into()),
                workers: BTreeMap::new(),
                next_ref: 1,
                next_event: 1,
                failures: VecDeque::new(),
                lose_next_spawn: None,
                inventory_complete: true,
                replay_all: false,
                spawn_calls: 0,
                health: FakeHealth::Good,
            })),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[must_use]
    pub fn with_caps(self, caps: WorkerCaps) -> Self {
        self.lock().caps = caps;
        self
    }

    #[must_use]
    pub fn with_billing(self, billing: BillingClass) -> Self {
        self.lock().billing = billing;
        self
    }

    /// The scripted timeline each spawned worker plays, one step per `status`.
    #[must_use]
    pub fn with_timeline(self, timeline: Vec<EventKind>) -> Self {
        self.lock().timeline = timeline;
        self
    }

    #[must_use]
    pub fn with_bundle(self, bundle: Option<&str>) -> Self {
        self.lock().bundle = bundle.map(str::to_string);
        self
    }

    /// What the doctor hook reports from now on.
    pub fn set_health(&self, health: FakeHealth) {
        self.lock().health = health;
    }

    /// Make the next call of `verb` fail with `error` (queued in call order).
    pub fn fail_next(&self, verb: &'static str, error: ProviderError) {
        self.lock().failures.push_back((verb, error));
    }

    /// Next `n` calls of `verb` answer 429 with `retry_after`.
    pub fn rate_limit_next(&self, verb: &'static str, n: usize, retry_after: std::time::Duration) {
        for _ in 0..n {
            self.fail_next(verb, ProviderError::RateLimited { retry_after });
        }
    }

    pub fn spawn_calls(&self) -> u32 {
        self.lock().spawn_calls
    }

    pub fn state_of(&self, worker: &str) -> Option<WorkerState> {
        self.lock().workers.get(worker).map(|w| w.state)
    }

    pub fn cancel_calls(&self, worker: &str) -> u32 {
        self.lock().workers.get(worker).map_or(0, |w| w.cancels)
    }

    pub fn is_archived(&self, worker: &str) -> bool {
        self.lock().workers.get(worker).is_some_and(|w| w.archived)
    }

    pub fn worker_count(&self) -> usize {
        self.lock().workers.len()
    }

    pub fn budget_of(&self, worker: &str) -> Option<f64> {
        self.lock().workers.get(worker).and_then(|w| w.budget_usd)
    }

    fn take_failure(inner: &mut Inner, which: &'static str) -> Option<ProviderError> {
        let at = inner.failures.iter().position(|(v, _)| *v == which)?;
        inner.failures.remove(at).map(|(_, e)| e)
    }

    fn push_event(inner: &mut Inner, worker: &str, kind: EventKind) {
        let id = format!("ev-{:06}", inner.next_event);
        inner.next_event += 1;
        let at_ms = thegn_core::util::now_ms();
        if let Some(w) = inner.workers.get_mut(worker) {
            w.log.push(ProviderEvent { id, at_ms, kind });
        }
    }

    fn apply_kind(inner: &mut Inner, worker: &str, kind: &EventKind) {
        if let Some(w) = inner.workers.get_mut(worker) {
            match kind {
                EventKind::State(state) => w.state = *state,
                EventKind::Cost(usd) => w.cost = *usd,
                _ => {}
            }
        }
    }

    /// Append an event to a remote worker's log without a driver tick.
    pub fn emit(&self, worker: &str, kind: EventKind) {
        let mut inner = self.lock();
        Self::apply_kind(&mut inner, worker, &kind);
        Self::push_event(&mut inner, worker, kind);
    }

    fn create(inner: &mut Inner, token: Option<String>, budget_usd: Option<f64>) -> String {
        let reference = format!("fake-{:04}", inner.next_ref);
        inner.next_ref += 1;
        let pending = inner.timeline.iter().cloned().collect();
        inner.workers.insert(
            reference.clone(),
            FakeWorker {
                token,
                state: WorkerState::Queued,
                cost: 0.0,
                budget_usd,
                log: Vec::new(),
                pending,
                archived: false,
                cancels: 0,
            },
        );
        reference
    }
}

fn ready<'a, T: Send + 'a>(value: Result<T, ProviderError>) -> PFuture<'a, T> {
    Box::pin(async move { value })
}

impl WorkerProvider for FakeWorkerProvider {
    fn provider(&self) -> &str {
        FAKE_PROVIDER
    }

    fn caps(&self) -> WorkerCaps {
        self.lock().caps
    }

    fn billing_class(&self) -> BillingClass {
        self.lock().billing
    }

    fn preflight<'a>(&'a self, spec: &'a WorkerSpec) -> PFuture<'a, ()> {
        let mut inner = self.lock();
        if let Some(error) = Self::take_failure(&mut inner, "preflight") {
            return ready(Err(error));
        }
        ready(if spec.prompt.trim().is_empty() {
            Err(ProviderError::Refused("empty prompt".into()))
        } else {
            Ok(())
        })
    }

    fn spawn<'a>(&'a self, request: &'a SpawnRequest) -> PFuture<'a, ProviderRef> {
        let mut inner = self.lock();
        inner.spawn_calls += 1;
        if let Some(error) = Self::take_failure(&mut inner, verb::SPAWN) {
            return ready(Err(error));
        }
        if let Some(created) = inner.lose_next_spawn.take() {
            if created {
                Self::create(
                    &mut inner,
                    Some(request.worker_id.clone()),
                    request.spec.budget_usd,
                );
            }
            return ready(Err(ProviderError::Transient("connection reset".into())));
        }
        let reference = Self::create(
            &mut inner,
            Some(request.worker_id.clone()),
            request.spec.budget_usd,
        );
        ready(Ok(ProviderRef(reference)))
    }

    fn status<'a>(&'a self, worker: &'a ProviderRef) -> PFuture<'a, WorkerStatus> {
        let mut inner = self.lock();
        if let Some(error) = Self::take_failure(&mut inner, verb::STATUS) {
            return ready(Err(error));
        }
        let Some(w) = inner.workers.get_mut(&worker.0) else {
            return ready(Err(ProviderError::NotFound));
        };
        let step = if w.state.is_terminal() {
            None
        } else {
            w.pending.pop_front()
        };
        if let Some(kind) = step {
            Self::apply_kind(&mut inner, &worker.0, &kind);
            Self::push_event(&mut inner, &worker.0, kind);
        }
        let w = &inner.workers[&worker.0];
        ready(Ok(WorkerStatus {
            state: w.state,
            cost_usd: Some(w.cost),
            message: None,
        }))
    }

    fn events<'a>(
        &'a self,
        worker: &'a ProviderRef,
        since: Option<&'a str>,
    ) -> PFuture<'a, Vec<ProviderEvent>> {
        let mut inner = self.lock();
        if let Some(error) = Self::take_failure(&mut inner, verb::EVENTS) {
            return ready(Err(error));
        }
        let replay = inner.replay_all;
        let Some(w) = inner.workers.get(&worker.0) else {
            return ready(Err(ProviderError::NotFound));
        };
        let start = match since {
            Some(id) if !replay => w.log.iter().position(|e| e.id == id).map_or(0, |i| i + 1),
            _ => 0,
        };
        ready(Ok(w.log[start..].to_vec()))
    }

    fn send<'a>(&'a self, worker: &'a ProviderRef, message: &'a str) -> PFuture<'a, ()> {
        let mut inner = self.lock();
        if let Some(error) = Self::take_failure(&mut inner, verb::SEND) {
            return ready(Err(error));
        }
        if !inner.workers.contains_key(&worker.0) {
            return ready(Err(ProviderError::NotFound));
        }
        Self::push_event(
            &mut inner,
            &worker.0,
            EventKind::Output(format!("> {message}")),
        );
        ready(Ok(()))
    }

    fn interrupt<'a>(&'a self, worker: &'a ProviderRef) -> PFuture<'a, ()> {
        let mut inner = self.lock();
        if let Some(error) = Self::take_failure(&mut inner, verb::INTERRUPT) {
            return ready(Err(error));
        }
        if !inner.workers.contains_key(&worker.0) {
            return ready(Err(ProviderError::NotFound));
        }
        Self::push_event(
            &mut inner,
            &worker.0,
            EventKind::Output("interrupted".into()),
        );
        ready(Ok(()))
    }

    fn approve<'a>(
        &'a self,
        worker: &'a ProviderRef,
        request_id: &'a str,
        _allow: bool,
    ) -> PFuture<'a, ()> {
        let mut inner = self.lock();
        if let Some(error) = Self::take_failure(&mut inner, verb::APPROVE) {
            return ready(Err(error));
        }
        if !inner.workers.contains_key(&worker.0) {
            return ready(Err(ProviderError::NotFound));
        }
        Self::push_event(
            &mut inner,
            &worker.0,
            EventKind::ApprovalResolved {
                request_id: request_id.to_string(),
            },
        );
        ready(Ok(()))
    }

    fn cancel<'a>(&'a self, worker: &'a ProviderRef) -> PFuture<'a, ()> {
        let mut inner = self.lock();
        if let Some(error) = Self::take_failure(&mut inner, verb::CANCEL) {
            return ready(Err(error));
        }
        let Some(w) = inner.workers.get_mut(&worker.0) else {
            return ready(Err(ProviderError::NotFound));
        };
        w.cancels += 1;
        if !w.state.is_terminal() {
            w.state = WorkerState::Cancelled;
            w.pending.clear();
            Self::push_event(
                &mut inner,
                &worker.0,
                EventKind::State(WorkerState::Cancelled),
            );
        }
        ready(Ok(()))
    }

    fn collect<'a>(&'a self, worker: &'a ProviderRef) -> PFuture<'a, CollectResult> {
        let mut inner = self.lock();
        if let Some(error) = Self::take_failure(&mut inner, verb::COLLECT) {
            return ready(Err(error));
        }
        let bundle = inner.bundle.clone();
        let Some(w) = inner.workers.get(&worker.0) else {
            return ready(Err(ProviderError::NotFound));
        };
        if w.state != WorkerState::Completed {
            return ready(Err(ProviderError::Refused("worker has no result".into())));
        }
        ready(Ok(CollectResult {
            artifacts: bundle
                .iter()
                .map(|uri| ResultArtifact {
                    name: "result.bundle".into(),
                    media_type: "application/x-git-bundle".into(),
                    uri: uri.clone(),
                })
                .collect(),
            bundle,
        }))
    }

    fn raise_budget<'a>(&'a self, worker: &'a ProviderRef, budget_usd: f64) -> PFuture<'a, ()> {
        let mut inner = self.lock();
        if let Some(error) = Self::take_failure(&mut inner, verb::RAISE_BUDGET) {
            return ready(Err(error));
        }
        let Some(w) = inner.workers.get_mut(&worker.0) else {
            return ready(Err(ProviderError::NotFound));
        };
        if w.budget_usd.is_some_and(|current| budget_usd <= current) {
            return ready(Err(ProviderError::Refused(
                "raised budget must exceed the current budget".into(),
            )));
        }
        w.budget_usd = Some(budget_usd);
        ready(Ok(()))
    }

    fn inventory(&self) -> PFuture<'_, Inventory> {
        let mut inner = self.lock();
        if let Some(error) = Self::take_failure(&mut inner, verb::INVENTORY) {
            return ready(Err(error));
        }
        ready(Ok(Inventory {
            entries: inner
                .workers
                .iter()
                .map(|(reference, w)| InventoryEntry {
                    provider_ref: ProviderRef(reference.clone()),
                    token: w.token.clone(),
                    state: w.state,
                })
                .collect(),
            complete: inner.inventory_complete,
        }))
    }

    fn archive<'a>(&'a self, worker: &'a ProviderRef) -> PFuture<'a, ()> {
        let mut inner = self.lock();
        if let Some(error) = Self::take_failure(&mut inner, verb::ARCHIVE) {
            return ready(Err(error));
        }
        match inner.workers.get_mut(&worker.0) {
            Some(w) => {
                w.archived = true;
                ready(Ok(()))
            }
            None => ready(Err(ProviderError::NotFound)),
        }
    }

    fn doctor(&self) -> PFuture<'_, Vec<ProviderCheckRow>> {
        use super::doctor::{DoctorLevel as L, ProviderCheck as C};
        let mut inner = self.lock();
        if let Some(error) = Self::take_failure(&mut inner, verb::DOCTOR) {
            return ready(Err(error));
        }
        let row = |check, level, detail: &str| ProviderCheckRow {
            check,
            level,
            detail: detail.to_string(),
        };
        match inner.health {
            FakeHealth::Good => ready(Ok(vec![
                row(C::Credential, L::Ok, "fake credential present"),
                row(C::Reachability, L::Ok, "fake API reachable"),
                row(C::Version, L::Ok, "fake-worker 1"),
            ])),
            FakeHealth::Broken => ready(Ok(vec![
                row(C::Credential, L::Fail, "no credential configured"),
                row(C::Reachability, L::Fail, "fake API unreachable"),
            ])),
            FakeHealth::Hang => Box::pin(std::future::pending()),
        }
    }
}

impl Subject for FakeWorkerProvider {
    fn handle(&self) -> Arc<dyn WorkerProvider> {
        Arc::new(self.clone())
    }

    fn plant_unrecorded(&self) -> ProviderRef {
        let mut inner = self.lock();
        ProviderRef(Self::create(&mut inner, None, None))
    }

    fn lose_next_spawn_response(&self, created: bool) {
        self.lock().lose_next_spawn = Some(created);
    }

    fn set_inventory_complete(&self, complete: bool) {
        self.lock().inventory_complete = complete;
    }

    fn script_approval(&self, worker: &ProviderRef, request_id: &str) {
        self.emit(
            &worker.0,
            EventKind::ApprovalRequested {
                request_id: request_id.into(),
                command: "run a command".into(),
            },
        );
    }

    fn replay_all_events(&self, replay: bool) {
        self.lock().replay_all = replay;
    }

    fn restrict_caps(&self, caps: WorkerCaps) -> bool {
        self.lock().caps = caps;
        true
    }

    fn finish(&self, worker: &ProviderRef) {
        self.emit(&worker.0, EventKind::State(WorkerState::Completed));
    }

    fn remote_state(&self, worker: &ProviderRef) -> Option<WorkerState> {
        self.state_of(&worker.0)
    }
}
//! Scripted worker provider available to tests and debug builds.

use std::sync::Mutex;
use std::time::Duration;

use thegn_core::worker::WorkerState;

use super::{
    require_capability, BillingClass, ResultArtifact, WorkerCaps, WorkerEventRecord, WorkerFuture,
    WorkerId, WorkerInventory, WorkerInventoryItem, WorkerPreflight, WorkerProvider,
    WorkerProviderError, WorkerSnapshot, WorkerSpec, WorkerVerb,
};

/// Inputs that control a fake provider instance.
#[derive(Debug, Clone)]
pub struct FakeWorkerScript {
    pub caps: WorkerCaps,
    pub billing_class: BillingClass,
    pub events: Vec<WorkerEventRecord>,
    pub artifacts: Vec<ResultArtifact>,
    pub inventory: WorkerInventory,
    pub retry_after: Option<Duration>,
}

impl Default for FakeWorkerScript {
    fn default() -> Self {
        Self {
            caps: WorkerCaps::SPAWN
                .union(WorkerCaps::STATUS)
                .union(WorkerCaps::CANCEL)
                .union(WorkerCaps::RESULTS)
                .union(WorkerCaps::SEND_MESSAGE)
                .union(WorkerCaps::BUNDLE_INPUT)
                .union(WorkerCaps::BRANCH_OUTPUT)
                .union(WorkerCaps::PREFLIGHT)
                .union(WorkerCaps::EVENTS)
                .union(WorkerCaps::INTERRUPT)
                .union(WorkerCaps::APPROVE)
                .union(WorkerCaps::INVENTORY)
                .union(WorkerCaps::ARCHIVE),
            billing_class: BillingClass::Included,
            events: Vec::new(),
            artifacts: Vec::new(),
            inventory: WorkerInventory::Complete(Vec::new()),
            retry_after: None,
        }
    }
}

/// A stateful fake used to exercise worker-provider contracts without I/O.
pub struct FakeWorkerProvider {
    script: FakeWorkerScript,
    snapshots: Mutex<Vec<WorkerSnapshot>>,
    spawned: Mutex<bool>,
}

impl FakeWorkerProvider {
    pub fn new(script: FakeWorkerScript) -> Self {
        Self {
            script,
            snapshots: Mutex::new(Vec::new()),
            spawned: Mutex::new(false),
        }
    }

    fn ensure_supported(
        &self,
        cap: WorkerCaps,
        verb: WorkerVerb,
    ) -> Result<(), WorkerProviderError> {
        require_capability(self.script.caps, cap, verb)
    }

    fn ensure_worker(&self, id: &WorkerId) -> Result<(), WorkerProviderError> {
        let snapshots = self.snapshots.lock().unwrap_or_else(|error| error.into_inner());
        if snapshots.iter().any(|snapshot| snapshot.id == *id) {
            Ok(())
        } else {
            Err(super::WorkerError::NotFound.into())
        }
    }

    fn validate_spec(
        &self,
        spec: &WorkerSpec,
        verb: WorkerVerb,
    ) -> Result<(), WorkerProviderError> {
        if let Some(bundle) = &spec.bundle_ref {
            if bundle.is_empty() {
                return Err(super::WorkerError::InvalidRequest.into());
            }
            self.ensure_supported(WorkerCaps::BUNDLE_INPUT, verb)?;
        }
        if spec.output_branch.is_some() {
            self.ensure_supported(WorkerCaps::BRANCH_OUTPUT, verb)?;
        }
        Ok(())
    }
}

impl WorkerProvider for FakeWorkerProvider {
    fn caps(&self) -> WorkerCaps {
        self.script.caps
    }

    fn billing_class(&self) -> BillingClass {
        self.script.billing_class
    }

    fn preflight<'a>(&'a self, spec: &'a WorkerSpec) -> WorkerFuture<'a, WorkerPreflight> {
        Box::pin(async move {
            self.ensure_supported(WorkerCaps::PREFLIGHT, WorkerVerb::Preflight)?;
            self.validate_spec(spec, WorkerVerb::Preflight)?;
            Ok(WorkerPreflight::default())
        })
    }

    fn spawn<'a>(&'a self, spec: &'a WorkerSpec) -> WorkerFuture<'a, WorkerId> {
        Box::pin(async move {
            self.ensure_supported(WorkerCaps::SPAWN, WorkerVerb::Spawn)?;
            self.validate_spec(spec, WorkerVerb::Spawn)?;
            if let Some(delay) = self.script.retry_after {
                return Err(WorkerProviderError::RetryAfter(delay));
            }
            let mut spawned = self.spawned.lock().unwrap_or_else(|error| error.into_inner());
            if *spawned {
                return Err(super::WorkerError::InvalidRequest.into());
            }
            *spawned = true;
            let id = WorkerId("fake-worker-1".into());
            self.snapshots
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(WorkerSnapshot {
                    id: id.clone(),
                    state: WorkerState::Queued,
                    message: None,
                });
            Ok(id)
        })
    }

    fn status<'a>(&'a self, id: &'a WorkerId) -> WorkerFuture<'a, WorkerSnapshot> {
        Box::pin(async move {
            self.ensure_supported(WorkerCaps::STATUS, WorkerVerb::Status)?;
            let snapshots = self.snapshots.lock().unwrap_or_else(|error| error.into_inner());
            snapshots
                .iter()
                .find(|snapshot| snapshot.id == *id)
                .cloned()
                .ok_or_else(|| super::WorkerError::NotFound.into())
        })
    }

    fn events<'a>(
        &'a self,
        id: &'a WorkerId,
        since: u64,
    ) -> WorkerFuture<'a, Vec<WorkerEventRecord>> {
        Box::pin(async move {
            self.ensure_supported(WorkerCaps::EVENTS, WorkerVerb::Events)?;
            self.ensure_worker(id)?;
            Ok(self
                .script
                .events
                .iter()
                .filter(|record| record.cursor > since)
                .cloned()
                .collect())
        })
    }

    fn send<'a>(&'a self, id: &'a WorkerId, _message: &'a str) -> WorkerFuture<'a, ()> {
        Box::pin(async move {
            self.ensure_supported(WorkerCaps::SEND_MESSAGE, WorkerVerb::Send)?;
            self.ensure_worker(id)
        })
    }

    fn interrupt<'a>(&'a self, id: &'a WorkerId) -> WorkerFuture<'a, ()> {
        Box::pin(async move {
            self.ensure_supported(WorkerCaps::INTERRUPT, WorkerVerb::Interrupt)?;
            self.ensure_worker(id)
        })
    }

    fn approve<'a>(&'a self, id: &'a WorkerId, _request_id: &'a str) -> WorkerFuture<'a, ()> {
        Box::pin(async move {
            self.ensure_supported(WorkerCaps::APPROVE, WorkerVerb::Approve)?;
            self.ensure_worker(id)
        })
    }

    fn cancel<'a>(&'a self, id: &'a WorkerId) -> WorkerFuture<'a, ()> {
        Box::pin(async move {
            self.ensure_supported(WorkerCaps::CANCEL, WorkerVerb::Cancel)?;
            let mut snapshots = self.snapshots.lock().unwrap_or_else(|error| error.into_inner());
            let snapshot = snapshots
                .iter_mut()
                .find(|snapshot| snapshot.id == *id)
                .ok_or_else(|| super::WorkerError::NotFound)?;
            snapshot.state = WorkerState::Cancelled;
            Ok(())
        })
    }

    fn collect<'a>(&'a self, id: &'a WorkerId) -> WorkerFuture<'a, Vec<ResultArtifact>> {
        Box::pin(async move {
            self.ensure_supported(WorkerCaps::RESULTS, WorkerVerb::Collect)?;
            self.ensure_worker(id)?;
            Ok(self.script.artifacts.clone())
        })
    }

    fn inventory(&self) -> WorkerFuture<'_, WorkerInventory> {
        Box::pin(async move {
            self.ensure_supported(WorkerCaps::INVENTORY, WorkerVerb::Inventory)?;
            match &self.script.inventory {
                WorkerInventory::Complete(rows) => {
                    let mut rows = rows.clone();
                    let snapshots = self
                        .snapshots
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    rows.extend(
                        snapshots
                            .iter()
                            .cloned()
                            .map(|snapshot| WorkerInventoryItem { snapshot }),
                    );
                    Ok(WorkerInventory::Complete(rows))
                }
                partial => Ok(partial.clone()),
            }
        })
    }

    fn archive<'a>(&'a self, id: &'a WorkerId) -> WorkerFuture<'a, ()> {
        Box::pin(async move {
            self.ensure_supported(WorkerCaps::ARCHIVE, WorkerVerb::Archive)?;
            self.ensure_worker(id)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::worker::{WorkerEvent, WorkerState};

    fn spec(bundle_ref: Option<&str>) -> WorkerSpec {
        WorkerSpec {
            env: "test".into(),
            prompt: "do the task".into(),
            model: None,
            effort: None,
            budget_usd: None,
            bundle_ref: bundle_ref.map(str::to_owned),
            output_branch: None,
            billing: BillingClass::Included,
        }
    }

    #[tokio::test]
    async fn scripted_events_are_returned_after_the_requested_cursor() {
        let script = FakeWorkerScript {
            events: vec![
                WorkerEventRecord {
                    cursor: 1,
                    event_id: "event-1".into(),
                    event: WorkerEvent::Output { text: "first".into() },
                },
                WorkerEventRecord {
                    cursor: 2,
                    event_id: "event-2".into(),
                    event: WorkerEvent::Output { text: "second".into() },
                },
            ],
            ..FakeWorkerScript::default()
        };
        let provider = FakeWorkerProvider::new(script);
        let id = provider.spawn(&spec(None)).await.unwrap();
        let events = provider.events(&id, 1).await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_id, "event-2");
    }

    #[tokio::test]
    async fn approval_event_exposes_id_accepted_by_approve() {
        let provider = FakeWorkerProvider::new(FakeWorkerScript {
            events: vec![WorkerEventRecord {
                cursor: 1,
                event_id: "approval-event".into(),
                event: WorkerEvent::ApprovalRequested {
                    request_id: "approval-7".into(),
                },
            }],
            ..FakeWorkerScript::default()
        });
        let id = provider.spawn(&spec(None)).await.unwrap();
        let events = provider.events(&id, 0).await.unwrap();
        let WorkerEvent::ApprovalRequested { request_id } = &events[0].event else {
            panic!("expected approval request event");
        };
        provider.approve(&id, request_id).await.unwrap();
    }

    #[tokio::test]
    async fn absent_capability_returns_a_typed_unsupported_verb() {
        let provider = FakeWorkerProvider::new(FakeWorkerScript {
            caps: WorkerCaps::SPAWN,
            ..FakeWorkerScript::default()
        });
        let error = provider.status(&WorkerId("unknown".into())).await.unwrap_err();
        assert_eq!(error, WorkerProviderError::UnsupportedVerb(WorkerVerb::Status));
        assert_eq!(error.code(), "unsupported_capability");
    }

    #[tokio::test]
    async fn bundle_input_requires_its_independent_capability() {
        let provider = FakeWorkerProvider::new(FakeWorkerScript {
            caps: WorkerCaps::PREFLIGHT,
            ..FakeWorkerScript::default()
        });
        let error = provider.preflight(&spec(Some("bundle-a"))).await.unwrap_err();
        assert_eq!(error, WorkerProviderError::UnsupportedVerb(WorkerVerb::Preflight));
    }

    #[tokio::test]
    async fn scripted_bundle_input_passes_preflight_and_spawn() {
        let provider = FakeWorkerProvider::new(FakeWorkerScript::default());
        provider.preflight(&spec(Some("bundle-a"))).await.unwrap();
        let id = provider.spawn(&spec(Some("bundle-a"))).await.unwrap();
        assert_eq!(id.0, "fake-worker-1");
    }

    #[tokio::test]
    async fn collect_returns_scripted_bundle_metadata_with_results_capability() {
        let artifact = ResultArtifact {
            name: "result.tar".into(),
            media_type: "application/x-tar".into(),
            uri: "bundle://result-1".into(),
        };
        let provider = FakeWorkerProvider::new(FakeWorkerScript {
            caps: WorkerCaps::SPAWN.union(WorkerCaps::RESULTS),
            artifacts: vec![artifact.clone()],
            ..FakeWorkerScript::default()
        });
        let id = provider.spawn(&spec(None)).await.unwrap();
        assert_eq!(provider.collect(&id).await.unwrap(), vec![artifact]);
    }

    #[tokio::test]
    async fn direct_spawn_rejects_an_empty_bundle_reference() {
        let provider = FakeWorkerProvider::new(FakeWorkerScript::default());
        let error = provider.spawn(&spec(Some(""))).await.unwrap_err();
        assert_eq!(
            error,
            WorkerProviderError::Worker(super::super::WorkerError::InvalidRequest)
        );
    }

    #[tokio::test]
    async fn missing_bundle_capability_takes_precedence_over_retry_after() {
        let provider = FakeWorkerProvider::new(FakeWorkerScript {
            caps: WorkerCaps::SPAWN,
            retry_after: Some(Duration::from_secs(17)),
            ..FakeWorkerScript::default()
        });
        let error = provider.spawn(&spec(Some("bundle-a"))).await.unwrap_err();
        assert_eq!(error, WorkerProviderError::UnsupportedVerb(WorkerVerb::Spawn));
    }

    #[tokio::test]
    async fn missing_branch_capability_takes_precedence_over_retry_after() {
        let provider = FakeWorkerProvider::new(FakeWorkerScript {
            caps: WorkerCaps::SPAWN,
            retry_after: Some(Duration::from_secs(17)),
            ..FakeWorkerScript::default()
        });
        let mut request = spec(None);
        request.output_branch = Some("result-branch".into());
        let error = provider.spawn(&request).await.unwrap_err();
        assert_eq!(error, WorkerProviderError::UnsupportedVerb(WorkerVerb::Spawn));
    }

    #[tokio::test]
    async fn partial_inventory_preserves_rows_and_reason() {
        let provider = FakeWorkerProvider::new(FakeWorkerScript {
            inventory: WorkerInventory::Partial {
                rows: vec![WorkerInventoryItem {
                    snapshot: WorkerSnapshot {
                        id: WorkerId("found".into()),
                        state: WorkerState::Running,
                        message: None,
                    },
                }],
                reason: "provider listing truncated".into(),
            },
            ..FakeWorkerScript::default()
        });
        let report = provider.inventory().await.unwrap();
        match report {
            WorkerInventory::Partial { rows, reason } => {
                assert_eq!(rows.len(), 1);
                assert_eq!(reason, "provider listing truncated");
            }
            WorkerInventory::Complete(_) => panic!("expected partial inventory"),
        }
    }

    #[tokio::test]
    async fn retry_after_is_preserved_as_a_typed_delay() {
        let provider = FakeWorkerProvider::new(FakeWorkerScript {
            retry_after: Some(Duration::from_secs(17)),
            ..FakeWorkerScript::default()
        });
        let error = provider.spawn(&spec(None)).await.unwrap_err();
        assert_eq!(error, WorkerProviderError::RetryAfter(Duration::from_secs(17)));
    }

    #[tokio::test]
    async fn default_complete_inventory_includes_spawned_workers() {
        let provider = FakeWorkerProvider::new(FakeWorkerScript::default());
        let id = provider.spawn(&spec(None)).await.unwrap();
        let WorkerInventory::Complete(rows) = provider.inventory().await.unwrap() else {
            panic!("expected complete inventory");
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].snapshot.id, id);
    }

    #[tokio::test]
    async fn cancel_updates_the_reported_worker_state() {
        let provider = FakeWorkerProvider::new(FakeWorkerScript::default());
        let id = provider.spawn(&spec(None)).await.unwrap();
        provider.cancel(&id).await.unwrap();
        assert_eq!(
            provider.status(&id).await.unwrap().state,
            WorkerState::Cancelled
        );
    }
}
