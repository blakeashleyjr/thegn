use std::sync::Arc;
use std::time::Duration;

use thegn_core::db::Db;
use thegn_core::store::NotificationStore as _;
use thegn_core::worker::{BillingClass, WorkerCaps, WorkerSpec, WorkerState};

use super::conformance::{self, Subject};
use super::driver::{DriverConfig, Tick, drive_worker, reattach_all};
use super::events::{EventKind, encode};
use super::fake::{FAKE_PROVIDER, FakeWorkerProvider};
use super::ledger::WorkerLedger;
use super::{
    ProviderError, ProviderEvent, WorkerOpError, WorkerProvider, WorkerRuntime, provider_for,
};

fn spec() -> WorkerSpec {
    WorkerSpec {
        env: "build-host-1".into(),
        prompt: "go".into(),
        model: None,
        effort: None,
        budget_usd: None,
        bundle_ref: None,
        output_branch: None,
        billing: BillingClass::Included,
    }
}

fn runtime(fake: &FakeWorkerProvider) -> WorkerRuntime {
    WorkerRuntime::new(WorkerLedger::in_memory().unwrap(), Arc::new(fake.clone()))
}

fn fast() -> DriverConfig {
    DriverConfig {
        poll: Duration::from_millis(1),
        backoff_base: Duration::from_millis(1),
        backoff_max: Duration::from_millis(4),
    }
}

#[tokio::test]
async fn fake_provider_passes_the_conformance_suite() {
    conformance::run_all(&|| Arc::new(FakeWorkerProvider::new()) as Arc<dyn Subject>).await;
}

#[tokio::test]
async fn fake_caps_and_billing_are_configurable_and_dev_only() {
    let fake = FakeWorkerProvider::new()
        .with_caps(WorkerCaps::SPAWN.union(WorkerCaps::CANCEL))
        .with_billing(BillingClass::Metered);
    assert_eq!(fake.billing_class(), BillingClass::Metered);
    assert!(!fake.caps().contains(WorkerCaps::EVENTS));
    assert!(provider_for(FAKE_PROVIDER, true).is_some());
    assert!(provider_for(FAKE_PROVIDER, false).is_none());
    assert!(provider_for("nope", true).is_none());
}

/// Crash window: the process dies after the intent is written and the create
/// reached the provider, before the ref was recorded. A restarted runtime on
/// the same database resolves it through `inventory` and reattaches.
#[tokio::test]
async fn crash_window_is_resolved_by_inventory_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let fake = FakeWorkerProvider::new();
    let before = WorkerRuntime::new(
        WorkerLedger::new(Db::open_at(&path).unwrap()),
        Arc::new(fake.clone()),
    );
    fake.lose_next_spawn_response(true);
    let err = before
        .spawn("build-host-1", spec(), "wt/a", "abc", "worker:a")
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        WorkerOpError::Provider(ProviderError::Transient(_))
    ));
    drop(before);

    let after = WorkerRuntime::new(
        WorkerLedger::new(Db::open_at(&path).unwrap()),
        Arc::new(fake.clone()),
    );
    let live = after.ledger().live().await.unwrap();
    assert_eq!(live.len(), 1);
    assert!(live[0].provider_ref.is_none());
    let handles = reattach_all(&after, fast()).await.unwrap();
    assert_eq!(handles.len(), 1);
    for (_, handle) in handles {
        tokio::time::timeout(Duration::from_secs(10), handle)
            .await
            .expect("driver finishes")
            .unwrap();
    }
    let row = after.ledger().get(&live[0].id).await.unwrap().unwrap();
    assert!(row.provider_ref.is_some());
    assert_eq!(row.state, WorkerState::Completed);
    assert_eq!(
        fake.worker_count(),
        1,
        "no second remote worker was created"
    );
}

/// A restart reattaches every non-terminal worker and leaves terminal ones alone.
#[tokio::test]
async fn restart_reattaches_every_non_terminal_worker() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let fake = FakeWorkerProvider::new();
    let first = WorkerRuntime::new(
        WorkerLedger::new(Db::open_at(&path).unwrap()),
        Arc::new(fake.clone()),
    );
    let mut ids = Vec::new();
    for n in 0..3 {
        ids.push(
            first
                .spawn(
                    "build-host-1",
                    spec(),
                    &format!("wt/{n}"),
                    "abc",
                    &format!("worker:{n}"),
                )
                .await
                .unwrap(),
        );
    }
    first.cancel(&ids[2]).await.unwrap();
    drop(first);

    let second = WorkerRuntime::new(
        WorkerLedger::new(Db::open_at(&path).unwrap()),
        Arc::new(fake.clone()),
    );
    let handles = reattach_all(&second, fast()).await.unwrap();
    assert_eq!(handles.len(), 2, "the cancelled worker is not reattached");
    for (_, handle) in handles {
        tokio::time::timeout(Duration::from_secs(10), handle)
            .await
            .expect("driver finishes")
            .unwrap();
    }
    for id in &ids[..2] {
        let row = second.ledger().get(id).await.unwrap().unwrap();
        assert_eq!(row.state, WorkerState::Completed);
    }
    let roster = second
        .ledger()
        .get(&ids[0])
        .await
        .unwrap()
        .unwrap()
        .roster_id
        .unwrap();
    let status = second
        .ledger()
        .read(move |db| Ok(db.get_dispatch(roster)?.unwrap().status))
        .await
        .unwrap();
    assert_eq!(status, thegn_core::issue::AgentDispatchStatus::Done);
}

#[tokio::test]
async fn driver_honours_retry_after_and_backs_off_on_transient_errors() {
    let fake = FakeWorkerProvider::new();
    let rt = runtime(&fake);
    let id = rt
        .spawn("build-host-1", spec(), "wt/r", "abc", "worker:r")
        .await
        .unwrap();
    fake.rate_limit_next("events", 1, Duration::from_secs(7));
    assert_eq!(
        rt.poll_once(&id).await.unwrap(),
        Tick::Backoff(Some(Duration::from_secs(7)))
    );
    fake.fail_next("status", ProviderError::Transient("boom".into()));
    assert_eq!(rt.poll_once(&id).await.unwrap(), Tick::Backoff(None));
    // The failed polls changed nothing and the worker still completes.
    tokio::time::timeout(
        Duration::from_secs(10),
        drive_worker(rt.clone(), id.clone(), fast()),
    )
    .await
    .expect("driver finishes");
    assert_eq!(
        rt.ledger().get(&id).await.unwrap().unwrap().state,
        WorkerState::Completed
    );
}

#[tokio::test]
async fn spawn_failure_marks_the_roster_row_failed_and_a_429_is_definite() {
    let fake = FakeWorkerProvider::new();
    let rt = runtime(&fake);
    fake.rate_limit_next("spawn", 1, Duration::from_secs(3));
    let err = rt
        .spawn("build-host-1", spec(), "wt/f", "abc", "worker:f")
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        WorkerOpError::Provider(ProviderError::RateLimited { .. })
    ));
    let rows = rt.ledger().list(None).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, WorkerState::Failed);
}

#[tokio::test]
async fn collect_returns_the_scripted_bundle() {
    let fake = FakeWorkerProvider::new().with_bundle(Some("bundle://x"));
    let rt = runtime(&fake);
    let id = rt
        .spawn("build-host-1", spec(), "wt/c", "abc", "worker:c")
        .await
        .unwrap();
    drive_worker(rt.clone(), id.clone(), fast()).await;
    let result = rt.collect(&id).await.unwrap();
    assert_eq!(result.bundle.as_deref(), Some("bundle://x"));
}

/// Property: however a provider chops, overlaps and replays its event list, the
/// log holds each provider event id exactly once, in first-seen order, and
/// every approval request survives.
#[tokio::test]
async fn dedupe_property_holds_for_random_overlapping_replays() {
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for _case in 0..40 {
        let ledger = WorkerLedger::in_memory().unwrap();
        ledger
            .begin("w", "build-host-1", FAKE_PROVIDER, "wt", "abc", "worker:p")
            .await
            .unwrap();
        let total = 5 + (next() % 40) as usize;
        let all: Vec<ProviderEvent> = (0..total)
            .map(|n| ProviderEvent {
                id: format!("e{n:03}"),
                at_ms: n as i64,
                kind: if n % 7 == 3 {
                    EventKind::ApprovalRequested {
                        request_id: format!("a{n}"),
                        summary: String::new(),
                    }
                } else {
                    EventKind::Output(format!("line {n}"))
                },
            })
            .collect();
        let mut delivered = 0usize;
        while delivered < total {
            // Each delivery re-sends a random overlap of what was already seen.
            let back = (next() % 6) as usize;
            let start = delivered.saturating_sub(back);
            let end = (delivered + 1 + (next() % 5) as usize).min(total);
            let batch: Vec<_> = all[start..end].iter().map(encode).collect();
            ledger.append_events("w", batch, None).await.unwrap();
            delivered = end;
        }
        let log = ledger.events("w", 0, 10_000).await.unwrap();
        let ids: Vec<_> = log.iter().map(|e| e.provider_event_id.clone()).collect();
        let want: Vec<_> = all.iter().map(|e| e.id.clone()).collect();
        assert_eq!(ids, want, "each event exactly once, in order");
        let requests = all
            .iter()
            .filter(|e| matches!(e.kind, EventKind::ApprovalRequested { .. }))
            .count();
        assert_eq!(
            log.iter()
                .filter(|e| e.kind == "approval_requested")
                .count(),
            requests
        );
    }
}
