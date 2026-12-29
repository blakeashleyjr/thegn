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
        max_turns: None,
        timeout_secs: None,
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
        reconcile_timeout: Duration::from_secs(5),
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

#[tokio::test]
async fn fake_provider_raises_budget_for_a_worker_paused_at_its_limit() {
    let fake = FakeWorkerProvider::new();
    let rt = runtime(&fake);
    let mut request = spec();
    request.budget_usd = Some(5.0);
    let id = rt
        .spawn("build-host-1", request, "wt/budget", "abc", "worker:budget")
        .await
        .unwrap();
    let row = rt.ledger().get(&id).await.unwrap().unwrap();
    let reference = row.provider_ref.unwrap();
    rt.ledger()
        .apply_state(
            &id,
            WorkerState::Running,
            false,
            None,
            Some("budget_exceeded: The worker request exceeds its configured budget."),
        )
        .await
        .unwrap();
    rt.raise_budget(&id, 10.0).await.unwrap();
    assert_eq!(fake.budget_of(&reference), Some(10.0));
    assert_eq!(rt.ledger().get(&id).await.unwrap().unwrap().note, None);
}

#[tokio::test]
async fn provider_failure_diagnostics_and_ledger_note_are_redacted() {
    let fake = FakeWorkerProvider::new();
    fake.fail_next("spawn", ProviderError::Failed("sentinel-secret".into()));
    let rt = runtime(&fake);
    let error = rt
        .spawn("build-host-1", spec(), "wt/secret", "abc", "worker:secret")
        .await
        .unwrap_err();
    assert!(!error.to_string().contains("sentinel-secret"));
    assert!(!format!("{error:?}").contains("sentinel-secret"));
    let row = rt.ledger().list(None).await.unwrap().pop().unwrap();
    assert_eq!(
        row.note.as_deref(),
        Some("failed: The worker operation failed.")
    );
    assert!(!row.note.unwrap_or_default().contains("sentinel-secret"));
}

#[tokio::test]
async fn environment_scoped_runtime_refuses_foreign_worker_rows() {
    let fake = FakeWorkerProvider::new();
    let ledger = WorkerLedger::in_memory().unwrap();
    let created = WorkerRuntime::new(ledger.clone(), Arc::new(fake.clone()));
    let id = created
        .spawn("build-host-1", spec(), "wt/scope", "abc", "worker:scope")
        .await
        .unwrap();
    let foreign = WorkerRuntime::new_for_env(ledger, Arc::new(fake.clone()), "other-env");
    let before = fake.worker_count();
    assert!(foreign.poll_once(&id).await.is_err());
    assert_eq!(fake.worker_count(), before);
    assert_eq!(
        foreign.ledger().get(&id).await.unwrap().unwrap().state,
        WorkerState::Starting
    );
    let foreign_account = WorkerRuntime::new_scoped(
        foreign.ledger().clone(),
        Arc::new(fake.clone()),
        "build-host-1",
        "other-account",
    );
    assert!(foreign_account.poll_once(&id).await.is_err());
    assert_eq!(fake.worker_count(), before);
}

#[tokio::test]
async fn environment_scoped_spawn_owns_and_drives_worker_lifecycle() {
    let fake = FakeWorkerProvider::new();
    let rt = WorkerRuntime::new_for_env(
        WorkerLedger::in_memory().unwrap(),
        Arc::new(fake.clone()),
        "build-host-1",
    );
    let id = rt
        .spawn(
            "build-host-1",
            spec(),
            "wt/lifecycle",
            "abc",
            "worker:lifecycle",
        )
        .await
        .unwrap();
    assert!(rt.drivers.lock().unwrap().contains_key(&id));
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if rt
                .ledger()
                .get(&id)
                .await
                .unwrap()
                .unwrap()
                .state
                .is_terminal()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("owned worker driver advances the spawned worker");
}

#[tokio::test]
async fn cancelled_unresolved_create_is_found_and_stopped_by_inventory() {
    let fake = FakeWorkerProvider::new();
    let rt = runtime(&fake);
    fake.lose_next_spawn_response(true);
    assert!(
        rt.spawn(
            "build-host-1",
            spec(),
            "wt/cancel-race",
            "abc",
            "worker:cancel-race"
        )
        .await
        .is_err()
    );
    let row = rt.ledger().list(None).await.unwrap().pop().unwrap();
    rt.cancel(&row.id).await.unwrap();
    assert!(
        rt.ledger()
            .get(&row.id)
            .await
            .unwrap()
            .unwrap()
            .cancel_pending
    );
    rt.reconcile().await.unwrap();
    let bound = rt.ledger().get(&row.id).await.unwrap().unwrap();
    assert_eq!(bound.state, WorkerState::Cancelled);
    assert!(!bound.cancel_pending);
    let reference = bound.provider_ref.unwrap();
    assert_eq!(fake.state_of(&reference), Some(WorkerState::Cancelled));
}

#[tokio::test]
async fn pending_cancel_retries_after_transient_provider_failure() {
    let fake = FakeWorkerProvider::new();
    let first = runtime(&fake);
    let id = first
        .spawn(
            "build-host-1",
            spec(),
            "wt/cancel-retry",
            "abc",
            "worker:cancel-retry",
        )
        .await
        .unwrap();
    let reference = first
        .ledger()
        .get(&id)
        .await
        .unwrap()
        .unwrap()
        .provider_ref
        .unwrap();
    fake.fail_next("cancel", ProviderError::Transient("sentinel-secret".into()));
    assert!(first.cancel(&id).await.is_err());
    assert!(
        first
            .ledger()
            .get(&id)
            .await
            .unwrap()
            .unwrap()
            .cancel_pending
    );

    let restarted = WorkerRuntime::new(first.ledger().clone(), Arc::new(fake.clone()));
    let handles = reattach_all(&restarted, fast()).await.unwrap();
    assert!(!handles.is_empty());
    for (_, handle) in handles {
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("recovery driver finishes")
            .unwrap();
    }
    let row = restarted.ledger().get(&id).await.unwrap().unwrap();
    assert_eq!(row.state, WorkerState::Cancelled);
    assert!(!row.cancel_pending);
    assert_eq!(fake.state_of(&reference), Some(WorkerState::Cancelled));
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

/// THE-4112: a provider whose inventory hangs neither stalls the recovery pass
/// nor costs the recorded workers their drivers.
#[tokio::test]
async fn reattach_all_bounds_a_slow_inventory_and_still_drives_workers() {
    let fake = FakeWorkerProvider::new();
    let first = runtime(&fake);
    let id = first
        .spawn("build-host-1", spec(), "wt/slow", "abc", "worker:slow")
        .await
        .unwrap();
    fake.set_inventory_delay(Duration::from_secs(10));
    let restarted = WorkerRuntime::new(first.ledger().clone(), Arc::new(fake.clone()));
    let config = DriverConfig {
        reconcile_timeout: Duration::from_millis(200),
        ..fast()
    };
    let handles = tokio::time::timeout(Duration::from_secs(2), reattach_all(&restarted, config))
        .await
        .expect("recovery does not wait for the slow inventory")
        .unwrap();
    assert_eq!(
        handles.iter().map(|(id, _)| id).collect::<Vec<_>>(),
        [&id],
        "the recorded worker is still driven"
    );
    for (_, handle) in handles {
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("driver finishes")
            .unwrap();
    }
    let row = restarted.ledger().get(&id).await.unwrap().unwrap();
    assert_eq!(row.state, WorkerState::Completed);
}

/// THE-4112: a recovery deadline that drops reconcile while it acknowledges a
/// pending cancel never leaves a live row without its cancel intent, and a
/// reconcile that finishes leaves the row cancelled and its slot released.
#[tokio::test]
async fn reconcile_deadline_never_drops_a_pending_cancel_intent() {
    for micros in (0..4000).step_by(100) {
        let fake = FakeWorkerProvider::new();
        let first = runtime(&fake);
        let id = first
            .spawn(
                "build-host-1",
                spec(),
                "wt/deadline",
                "abc",
                "worker:deadline",
            )
            .await
            .unwrap();
        fake.fail_next("cancel", ProviderError::Transient("down".into()));
        assert!(first.cancel(&id).await.is_err());
        let restarted = WorkerRuntime::new(first.ledger().clone(), Arc::new(fake.clone()));
        let finished = tokio::time::timeout(Duration::from_micros(micros), restarted.reconcile())
            .await
            .is_ok();
        let row = restarted.ledger().get(&id).await.unwrap().unwrap();
        assert!(
            row.state.is_terminal() || row.cancel_pending,
            "a live row kept no cancel intent after a {micros}us deadline"
        );
        if finished {
            assert_eq!(row.state, WorkerState::Cancelled);
            assert!(!row.cancel_pending);
            assert!(
                restarted
                    .ledger()
                    .slot_holders(None)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
        // Whatever the deadline dropped, the recovery drivers finish it.
        for (_, handle) in reattach_all(&restarted, fast()).await.unwrap() {
            tokio::time::timeout(Duration::from_secs(5), handle)
                .await
                .expect("driver finishes")
                .unwrap();
        }
        let row = restarted.ledger().get(&id).await.unwrap().unwrap();
        assert_eq!(row.state, WorkerState::Cancelled);
        assert!(!row.cancel_pending);
        assert!(
            restarted
                .ledger()
                .slot_holders(None)
                .await
                .unwrap()
                .is_empty()
        );
    }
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
    // Two live workers, plus the cancelled one reattached only to drain its
    // final events (the fake provider has EVENTS and the row has a reference).
    assert_eq!(
        handles.len(),
        3,
        "every live worker and the event drain are reattached"
    );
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
            .begin(
                "w",
                "build-host-1",
                FAKE_PROVIDER,
                "default",
                "wt",
                "abc",
                "worker:p",
            )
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
                        command: String::new(),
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
