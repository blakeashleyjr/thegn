//! Conformance suite every worker provider must pass. A provider's test
//! double implements [`Subject`] (the hooks that stage a crash window, a
//! partial inventory, an approval request, ...) and calls [`run_all`]. The fake
//! provider is the reference subject.
//!
//! Checked: ledger-before-create, idempotent cancel and archive, unrecorded
//! workers refused, complete-vs-partial inventory, reconnect dedupe (no
//! duplicate and no lost approval request), a typed refusal for an unsupported
//! verb, and collect-before-archive.

use std::sync::{Arc, Mutex};

use thegn_core::store::NotificationStore as _;
use thegn_core::worker::{BillingClass, WorkerCaps, WorkerSpec, WorkerState};

use super::events::{open_approvals, requested_approvals};
use super::ledger::WorkerLedger;
use super::{
    CollectResult, Inventory, PFuture, ProviderRef, SpawnRequest, WorkerOpError, WorkerProvider,
    WorkerRuntime, WorkerStatus, verb,
};

/// A provider under test plus the hooks that stage remote-side situations.
pub trait Subject: Send + Sync {
    /// The provider handle the runtime drives.
    fn handle(&self) -> Arc<dyn WorkerProvider>;
    /// A remote worker the ledger knows nothing about.
    fn plant_unrecorded(&self) -> ProviderRef;
    /// The next create reaches the provider (`created`) or not, and either way
    /// the response is lost.
    fn lose_next_spawn_response(&self, created: bool);
    fn set_inventory_complete(&self, complete: bool);
    /// The remote worker raises an approval request.
    fn script_approval(&self, worker: &ProviderRef, request_id: &str);
    /// `events(since)` ignores `since` and replays everything (a reconnect).
    fn replay_all_events(&self, replay: bool);
    /// Narrow the provider's capabilities; false if it cannot.
    fn restrict_caps(&self, caps: WorkerCaps) -> bool;
    /// The remote worker completes successfully.
    fn finish(&self, worker: &ProviderRef);
    fn remote_state(&self, worker: &ProviderRef) -> Option<WorkerState>;
}

fn spec(billing: BillingClass) -> WorkerSpec {
    WorkerSpec {
        env: "build-host-1".into(),
        prompt: "conformance".into(),
        model: None,
        effort: None,
        // Metered work must carry a budget (THE-2879).
        budget_usd: (billing == BillingClass::Metered).then_some(5.0),
        max_turns: None,
        timeout_secs: None,
        bundle_ref: None,
        output_branch: None,
        billing,
    }
}

async fn spawn(rt: &WorkerRuntime) -> Result<String, WorkerOpError> {
    let billing = rt.provider().billing_class();
    rt.spawn(
        "build-host-1",
        spec(billing),
        "wt/conf",
        "0123abc",
        "worker:conf",
    )
    .await
}

fn runtime(subject: &dyn Subject) -> WorkerRuntime {
    WorkerRuntime::new(
        WorkerLedger::in_memory().expect("in-memory ledger"),
        subject.handle(),
    )
}

async fn row(rt: &WorkerRuntime, id: &str) -> thegn_core::db_workers::CloudWorkerRow {
    rt.ledger().get(id).await.unwrap().expect("ledger row")
}

async fn roster_status(rt: &WorkerRuntime, id: &str) -> (String, String) {
    let roster = row(rt, id).await.roster_id.expect("roster row");
    rt.ledger()
        .read(move |db| {
            let d = db.get_dispatch(roster)?.expect("dispatch row");
            Ok((d.agent_name, d.status.as_str().to_string()))
        })
        .await
        .unwrap()
}

/// Records whether the intent was already in the ledger when `spawn` ran.
struct Witness {
    inner: Arc<dyn WorkerProvider>,
    ledger: WorkerLedger,
    saw: Mutex<Vec<(bool, bool)>>,
}

impl WorkerProvider for Witness {
    fn provider(&self) -> &str {
        self.inner.provider()
    }
    fn caps(&self) -> WorkerCaps {
        self.inner.caps()
    }
    fn billing_class(&self) -> BillingClass {
        self.inner.billing_class()
    }
    fn preflight<'a>(&'a self, s: &'a WorkerSpec) -> PFuture<'a, ()> {
        self.inner.preflight(s)
    }
    fn spawn<'a>(&'a self, request: &'a SpawnRequest) -> PFuture<'a, ProviderRef> {
        Box::pin(async move {
            let found = self.ledger.get(&request.worker_id).await.ok().flatten();
            let seen = found
                .as_ref()
                .map(|r| (r.provider_ref.is_none(), r.roster_id.is_some()));
            self.saw
                .lock()
                .unwrap()
                .push(seen.unwrap_or((false, false)));
            self.inner.spawn(request).await
        })
    }
    fn status<'a>(&'a self, w: &'a ProviderRef) -> PFuture<'a, WorkerStatus> {
        self.inner.status(w)
    }
    fn events<'a>(
        &'a self,
        w: &'a ProviderRef,
        since: Option<&'a str>,
    ) -> PFuture<'a, Vec<super::ProviderEvent>> {
        self.inner.events(w, since)
    }
    fn send<'a>(&'a self, w: &'a ProviderRef, m: &'a str) -> PFuture<'a, ()> {
        self.inner.send(w, m)
    }
    fn interrupt<'a>(&'a self, w: &'a ProviderRef) -> PFuture<'a, ()> {
        self.inner.interrupt(w)
    }
    fn approve<'a>(&'a self, w: &'a ProviderRef, r: &'a str, a: bool) -> PFuture<'a, ()> {
        self.inner.approve(w, r, a)
    }
    fn cancel<'a>(&'a self, w: &'a ProviderRef) -> PFuture<'a, ()> {
        self.inner.cancel(w)
    }
    fn collect<'a>(&'a self, w: &'a ProviderRef) -> PFuture<'a, CollectResult> {
        self.inner.collect(w)
    }
    fn inventory(&self) -> PFuture<'_, Inventory> {
        self.inner.inventory()
    }
    fn archive<'a>(&'a self, w: &'a ProviderRef) -> PFuture<'a, ()> {
        self.inner.archive(w)
    }
}

/// The ledger intent and its roster row exist before the provider create runs.
pub async fn ledger_before_create(subject: &dyn Subject) {
    let ledger = WorkerLedger::in_memory().unwrap();
    let witness = Arc::new(Witness {
        inner: subject.handle(),
        ledger: ledger.clone(),
        saw: Mutex::new(Vec::new()),
    });
    let provider_name = witness.provider().to_string();
    let rt = WorkerRuntime::new(ledger, witness.clone());
    let id = spawn(&rt).await.expect("spawn");
    assert_eq!(
        *witness.saw.lock().unwrap(),
        vec![(true, true)],
        "intent (no provider ref) and roster row must exist before the create"
    );
    let row = row(&rt, &id).await;
    assert!(row.provider_ref.is_some(), "ref bound after create");
    assert_eq!(
        roster_status(&rt, &id).await,
        (provider_name, "spawning".into())
    );
}

/// Cancel and archive can be repeated.
pub async fn idempotent_cancel_and_archive(subject: &dyn Subject) {
    let rt = runtime(subject);
    let id = spawn(&rt).await.expect("spawn");
    rt.cancel(&id).await.expect("first cancel");
    rt.cancel(&id).await.expect("second cancel");
    assert_eq!(row(&rt, &id).await.state, WorkerState::Cancelled);
    assert_eq!(roster_status(&rt, &id).await.1, "abandoned");
    if rt.provider().caps().contains(WorkerCaps::ARCHIVE) {
        rt.archive(&id).await.expect("first archive");
        rt.archive(&id).await.expect("second archive");
        assert!(row(&rt, &id).await.archived);
    }
}

/// A worker with no ledger row is never acted on.
pub async fn unrecorded_refused(subject: &dyn Subject) {
    let rt = runtime(subject);
    for result in [
        rt.cancel("nope").await,
        rt.archive("nope").await,
        rt.send("nope", "hi").await,
    ] {
        if let Err(WorkerOpError::Unsupported(_)) = result {
            continue;
        }
        assert!(
            matches!(result, Err(WorkerOpError::Unrecorded(_))),
            "{result:?}"
        );
    }
    if !rt.provider().caps().contains(WorkerCaps::INVENTORY) {
        return;
    }
    let planted = subject.plant_unrecorded();
    assert!(matches!(
        rt.cancel(&planted.0).await,
        Err(WorkerOpError::Unrecorded(_))
    ));
    let report = rt.reconcile().await.expect("reconcile");
    assert!(report.unrecorded.contains(&planted), "{report:?}");
    assert!(
        !subject
            .remote_state(&planted)
            .is_some_and(WorkerState::is_terminal),
        "reconcile must not touch an unrecorded worker"
    );
    assert!(rt.ledger().list(None).await.unwrap().is_empty());
}

/// The crash window: a lost create response is resolved by inventory, and an
/// incomplete listing never proves a worker absent.
pub async fn complete_vs_partial_inventory(
    subject: &dyn Subject,
    fresh: &dyn Fn() -> Arc<dyn Subject>,
) {
    if !subject.handle().caps().contains(WorkerCaps::INVENTORY) {
        return;
    }
    // The create reached the provider but the response was lost.
    let s = fresh();
    let rt = runtime(&*s);
    let err = spawn(&rt).await.err();
    assert!(err.is_none(), "baseline spawn works");
    s.lose_next_spawn_response(true);
    assert!(matches!(spawn(&rt).await, Err(WorkerOpError::Provider(_))));
    let intents: Vec<_> = rt
        .ledger()
        .list(None)
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.provider_ref.is_none())
        .collect();
    assert_eq!(intents.len(), 1, "the intent survives the lost response");
    let report = rt.reconcile().await.unwrap();
    assert_eq!(report.adopted, vec![intents[0].id.clone()]);
    assert!(row(&rt, &intents[0].id).await.provider_ref.is_some());

    // The create never landed: a partial listing proves nothing, a complete one does.
    let s = fresh();
    let rt = runtime(&*s);
    s.lose_next_spawn_response(false);
    assert!(spawn(&rt).await.is_err());
    s.set_inventory_complete(false);
    let report = rt.reconcile().await.unwrap();
    assert_eq!(report.unresolved.len(), 1, "{report:?}");
    let id = report.unresolved[0].clone();
    assert!(!row(&rt, &id).await.state.is_terminal());
    s.set_inventory_complete(true);
    let report = rt.reconcile().await.unwrap();
    assert_eq!(report.failed, vec![id.clone()]);
    assert_eq!(row(&rt, &id).await.state, WorkerState::Failed);
    assert_eq!(roster_status(&rt, &id).await.1, "failed");
}

/// Stream + list overlap never duplicates or loses an approval request.
pub async fn reconnect_dedupe(subject: &dyn Subject) {
    let caps = subject.handle().caps();
    if !caps.contains(WorkerCaps::EVENTS) || !caps.contains(WorkerCaps::APPROVE) {
        return;
    }
    let rt = runtime(subject);
    let id = spawn(&rt).await.expect("spawn");
    let reference = ProviderRef(row(&rt, &id).await.provider_ref.unwrap());
    subject.script_approval(&reference, "a1");
    subject.replay_all_events(true);
    rt.poll_once(&id).await.unwrap();
    rt.poll_once(&id).await.unwrap();
    subject.script_approval(&reference, "a2");
    rt.approve(&id, "a1", true).await.unwrap();
    // Every poll replays the whole list; the log still holds each id once.
    rt.poll_once(&id).await.unwrap();
    let log = rt.ledger().events(&id, 0, 10_000).await.unwrap();
    assert_eq!(
        log.iter()
            .filter(|e| e.kind == "approval_requested")
            .count(),
        2,
        "each approval request logged exactly once"
    );
    assert_eq!(open_approvals(&log), vec!["a2".to_string()]);
    assert_eq!(requested_approvals(&log).len(), 2);
}

/// A verb without its capability is a typed refusal and reaches no provider code.
pub async fn unsupported_verb_is_typed_refusal(subject: &dyn Subject) {
    let narrowed = subject.restrict_caps(
        WorkerCaps::SPAWN
            .union(WorkerCaps::STATUS)
            .union(WorkerCaps::CANCEL)
            .union(WorkerCaps::INVENTORY),
    );
    let rt = runtime(subject);
    let id = spawn(&rt).await.expect("spawn");
    let caps = rt.provider().caps();
    let cases = [
        (
            WorkerCaps::SEND_MESSAGE,
            verb::SEND,
            rt.send(&id, "x").await.err(),
        ),
        (
            WorkerCaps::INTERRUPT,
            verb::INTERRUPT,
            rt.interrupt(&id).await.err(),
        ),
        (
            WorkerCaps::APPROVE,
            verb::APPROVE,
            rt.approve(&id, "r", true).await.err(),
        ),
        (
            WorkerCaps::RESULTS,
            verb::COLLECT,
            rt.collect(&id).await.err(),
        ),
        (
            WorkerCaps::ARCHIVE,
            verb::ARCHIVE,
            rt.archive(&id).await.err(),
        ),
    ];
    for (cap, name, err) in cases {
        if caps.contains(cap) {
            assert!(!narrowed, "narrowed provider still claims {name}");
            continue;
        }
        assert!(
            matches!(err, Some(WorkerOpError::Unsupported(v)) if v == name),
            "{name}: {err:?}"
        );
    }
}

/// A completed worker is collected before it is archived.
pub async fn collect_before_archive(subject: &dyn Subject) {
    let caps = subject.handle().caps();
    if !caps.contains(WorkerCaps::RESULTS) || !caps.contains(WorkerCaps::ARCHIVE) {
        return;
    }
    let rt = runtime(subject);
    let id = spawn(&rt).await.expect("spawn");
    let reference = ProviderRef(row(&rt, &id).await.provider_ref.unwrap());
    subject.finish(&reference);
    for _ in 0..16 {
        if row(&rt, &id).await.state == WorkerState::Completed {
            break;
        }
        rt.poll_once(&id).await.unwrap();
    }
    assert_eq!(row(&rt, &id).await.state, WorkerState::Completed);
    assert!(matches!(
        rt.archive(&id).await,
        Err(WorkerOpError::CollectFirst(_))
    ));
    assert!(!row(&rt, &id).await.archived);
    rt.collect(&id).await.expect("collect");
    rt.archive(&id).await.expect("archive after collect");
    let row = row(&rt, &id).await;
    assert!(row.collected && row.archived);
}

/// Run every scenario. `fresh` builds an independent subject (a new fake, a
/// new test double) for each.
pub async fn run_all(fresh: &dyn Fn() -> Arc<dyn Subject>) {
    ledger_before_create(&*fresh()).await;
    idempotent_cancel_and_archive(&*fresh()).await;
    unrecorded_refused(&*fresh()).await;
    complete_vs_partial_inventory(&*fresh(), fresh).await;
    reconnect_dedupe(&*fresh()).await;
    unsupported_verb_is_typed_refusal(&*fresh()).await;
    collect_before_archive(&*fresh()).await;
    metered_spawn_without_budget_refused(&*fresh()).await;
}

/// A metered request without a budget is refused before any ledger row or
/// provider call, whatever the provider's own billing class.
async fn metered_spawn_without_budget_refused(subject: &dyn Subject) {
    let rt = runtime(subject);
    let request = WorkerSpec {
        budget_usd: None,
        ..spec(BillingClass::Metered)
    };
    let error = rt
        .spawn("build-host-1", request, "wt/conf", "0123abc", "worker:conf")
        .await
        .expect_err("metered spawn without a budget must be refused");
    assert!(
        matches!(
            error,
            WorkerOpError::Budget(thegn_core::worker_budget::BudgetRefusal::MissingBudget)
        ),
        "{error:?}"
    );
    assert_eq!(error.stable_code(), "budget_exceeded");
    assert!(rt.ledger().list(None).await.unwrap().is_empty());
}
