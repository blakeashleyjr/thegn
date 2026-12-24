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
    interrupts: u32,
    /// Server-side cap (spawn `budget_usd`, then `set_budget`).
    budget: Option<f64>,
    max_turns: Option<u32>,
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
    inventory_delay: Option<std::time::Duration>,
    replay_all: bool,
    spawn_calls: u32,
    status_calls: u32,
    health: FakeHealth,
    preflight_calls: u32,
    stale_status_once: Option<WorkerState>,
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
                inventory_delay: None,
                replay_all: false,
                spawn_calls: 0,
                status_calls: 0,
                health: FakeHealth::Good,
                preflight_calls: 0,
                stale_status_once: None,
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

    /// Make every later `inventory` call answer only after `delay`.
    pub fn set_inventory_delay(&self, delay: std::time::Duration) {
        self.lock().inventory_delay = Some(delay);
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

    /// How many `status` calls the provider has answered: a driver is polling.
    pub fn status_calls(&self) -> u32 {
        self.lock().status_calls
    }

    pub fn preflight_calls(&self) -> u32 {
        self.lock().preflight_calls
    }

    pub fn report_stale_status_once(&self, state: WorkerState) {
        self.lock().stale_status_once = Some(state);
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
        Self::push_event_at(inner, worker, kind, thegn_core::util::now_ms());
    }

    fn push_event_at(inner: &mut Inner, worker: &str, kind: EventKind, at_ms: i64) {
        let id = format!("ev-{:06}", inner.next_event);
        inner.next_event += 1;
        if let Some(w) = inner.workers.get_mut(worker) {
            w.log.push(ProviderEvent { id, at_ms, kind });
        }
    }

    fn apply_kind(inner: &mut Inner, worker: &str, kind: &EventKind) {
        if let Some(w) = inner.workers.get_mut(worker) {
            match kind {
                EventKind::State(state) => w.state = *state,
                EventKind::Cost(usd) => w.cost = *usd,
                EventKind::BudgetReached if !w.state.is_terminal() => {
                    w.state = WorkerState::PausedBudget;
                }
                _ => {}
            }
        }
    }

    /// Append an event to a remote worker's log without a driver tick.
    pub fn emit(&self, worker: &str, kind: EventKind) {
        self.emit_at(worker, kind, thegn_core::util::now_ms());
    }

    pub fn emit_at(&self, worker: &str, kind: EventKind, at_ms: i64) {
        let mut inner = self.lock();
        Self::apply_kind(&mut inner, worker, &kind);
        Self::push_event_at(&mut inner, worker, kind, at_ms);
    }

    pub fn interrupt_calls(&self, worker: &str) -> u32 {
        self.lock().workers.get(worker).map_or(0, |w| w.interrupts)
    }

    /// The server-side cap the fake holds for `worker`.
    pub fn hard_budget_of(&self, worker: &str) -> Option<f64> {
        self.lock().workers.get(worker).and_then(|w| w.budget)
    }

    pub fn max_turns_of(&self, worker: &str) -> Option<u32> {
        self.lock().workers.get(worker).and_then(|w| w.max_turns)
    }

    /// Every remote worker's reference, in creation order.
    pub fn refs(&self) -> Vec<String> {
        self.lock().workers.keys().cloned().collect()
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
                interrupts: 0,
                budget: None,
                max_turns: None,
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
        inner.preflight_calls += 1;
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
        let hard_budget = inner.caps.contains(WorkerCaps::HARD_BUDGET);
        if let Some(w) = inner.workers.get_mut(&reference) {
            w.budget = request.spec.budget_usd.filter(|_| hard_budget);
            w.max_turns = request.spec.max_turns;
        }
        ready(Ok(ProviderRef(reference)))
    }

    fn status<'a>(&'a self, worker: &'a ProviderRef) -> PFuture<'a, WorkerStatus> {
        let mut inner = self.lock();
        inner.status_calls += 1;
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
        let observed_state = inner.stale_status_once.take();
        let w = &inner.workers[&worker.0];
        ready(Ok(WorkerStatus {
            state: observed_state.unwrap_or(w.state),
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
        let Some(w) = inner.workers.get_mut(&worker.0) else {
            return ready(Err(ProviderError::NotFound));
        };
        w.interrupts += 1;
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
        let inventory = Inventory {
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
        };
        match inner.inventory_delay {
            Some(delay) => Box::pin(async move {
                tokio::time::sleep(delay).await;
                Ok(inventory)
            }),
            None => ready(Ok(inventory)),
        }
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

    fn set_budget<'a>(&'a self, worker: &'a ProviderRef, budget_usd: f64) -> PFuture<'a, ()> {
        ready(self.set_budget_now(worker, budget_usd))
    }
}

impl FakeWorkerProvider {
    fn set_budget_now(&self, worker: &ProviderRef, budget_usd: f64) -> Result<(), ProviderError> {
        let mut inner = self.lock();
        if let Some(error) = Self::take_failure(&mut inner, verb::SET_BUDGET) {
            return Err(error);
        }
        if !inner.caps.contains(WorkerCaps::HARD_BUDGET) {
            return Err(ProviderError::Unsupported(verb::SET_BUDGET));
        }
        let Some(w) = inner.workers.get_mut(&worker.0) else {
            return Err(ProviderError::NotFound);
        };
        w.budget = Some(budget_usd);
        if w.state == WorkerState::PausedBudget && w.cost < budget_usd {
            w.state = WorkerState::Running;
            Self::push_event(
                &mut inner,
                &worker.0,
                EventKind::State(WorkerState::Running),
            );
        }
        Ok(())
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
