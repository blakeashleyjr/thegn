//! Hermetic budget and slot tests against the fake provider (THE-2879).

use std::sync::Arc;

use thegn_core::worker::{BillingClass, WorkerCaps, WorkerSpec, WorkerState};
use thegn_core::worker_budget::{BudgetRefusal, RaiseOrigin, SlotScope, WorkerLimits};

use super::super::conformance::Subject as _;
use super::super::events::EventKind;
use super::super::fake::{FakeWorkerProvider, all_caps};
use super::super::ledger::WorkerLedger;
use super::super::{ProviderError, WorkerOpError, WorkerRuntime, verb};
use super::{NOTE_BUDGET_REACHED, NOTE_TIMEOUT, RESUME_MESSAGE};

const ENV: &str = "build-host-1";

fn spec(billing: BillingClass, budget_usd: Option<f64>) -> WorkerSpec {
    WorkerSpec {
        env: ENV.into(),
        prompt: "go".into(),
        model: None,
        effort: None,
        budget_usd,
        max_turns: Some(7),
        timeout_secs: None,
        bundle_ref: None,
        output_branch: None,
        billing,
    }
}

fn limits() -> WorkerLimits {
    WorkerLimits {
        global_max_active: 8,
        env_max_active: None,
        allow_metered: true,
        metered_daily_usd: 100.0,
        default_budget_usd: None,
        agents_may_raise_budget: false,
    }
}

/// A fake that goes `running` on the first status poll and then idles.
fn fake(caps: WorkerCaps) -> FakeWorkerProvider {
    FakeWorkerProvider::new()
        .with_caps(caps)
        .with_timeline(vec![EventKind::State(WorkerState::Running)])
}

fn runtime(fake: &FakeWorkerProvider, limits: WorkerLimits) -> WorkerRuntime {
    WorkerRuntime::new(WorkerLedger::in_memory().unwrap(), Arc::new(fake.clone()))
        .with_limits(limits)
}

async fn spawn(rt: &WorkerRuntime, spec: WorkerSpec) -> Result<String, WorkerOpError> {
    rt.spawn(ENV, spec, "wt/budget", "abc", "worker:budget")
        .await
}

async fn row(rt: &WorkerRuntime, id: &str) -> thegn_core::db_workers::CloudWorkerRow {
    rt.ledger().get(id).await.unwrap().unwrap()
}

async fn reference(rt: &WorkerRuntime, id: &str) -> String {
    row(rt, id).await.provider_ref.unwrap()
}

#[tokio::test]
async fn metered_spawn_without_budget_is_refused_before_any_row_or_provider_call() {
    let fake = fake(all_caps()).with_billing(BillingClass::Metered);
    let rt = runtime(&fake, limits());
    // The provider is metered even though the request says included.
    let error = spawn(&rt, spec(BillingClass::Included, None))
        .await
        .unwrap_err();
    assert!(
        matches!(error, WorkerOpError::Budget(BudgetRefusal::MissingBudget)),
        "{error:?}"
    );
    assert_eq!(fake.spawn_calls(), 0);
    assert_eq!(fake.preflight_calls(), 0);
    assert!(rt.ledger().list(None).await.unwrap().is_empty());
    let id = spawn(&rt, spec(BillingClass::Included, Some(2.0)))
        .await
        .unwrap();
    let spawned = row(&rt, &id).await;
    assert_eq!(spawned.billing, BillingClass::Metered);
    assert_eq!(spawned.budget_usd, Some(2.0));
    assert_eq!(spawned.max_turns, Some(7));
    assert_eq!(fake.max_turns_of(&spawned.provider_ref.unwrap()), Some(7));
}

#[tokio::test]
async fn configured_default_budget_is_applied_before_metered_admission() {
    let fake = fake(all_caps()).with_billing(BillingClass::Metered);
    let rt = runtime(
        &fake,
        WorkerLimits {
            default_budget_usd: Some(3.5),
            ..limits()
        },
    );
    let id = spawn(&rt, spec(BillingClass::Metered, None)).await.unwrap();
    assert_eq!(row(&rt, &id).await.budget_usd, Some(3.5));
    assert_eq!(fake.hard_budget_of(&reference(&rt, &id).await), None);
}

#[tokio::test]
async fn thegn_interrupts_at_the_cap_and_a_raise_resumes() {
    let fake = fake(all_caps());
    let rt = runtime(&fake, limits());
    let id = spawn(&rt, spec(BillingClass::Included, Some(1.0)))
        .await
        .unwrap();
    rt.poll_once(&id).await.unwrap();
    assert_eq!(row(&rt, &id).await.state, WorkerState::Running);
    let remote = reference(&rt, &id).await;
    assert_eq!(
        fake.hard_budget_of(&remote),
        None,
        "no hard cap without the capability"
    );
    fake.emit(&remote, EventKind::Cost(1.0));
    rt.poll_once(&id).await.unwrap();
    let paused = row(&rt, &id).await;
    assert_eq!(paused.state, WorkerState::PausedBudget);
    assert_eq!(paused.note.as_deref(), Some(NOTE_BUDGET_REACHED));
    assert_eq!(fake.interrupt_calls(&remote), 1);
    // The provider still says `running`; the pause holds and is not re-sent.
    rt.poll_once(&id).await.unwrap();
    assert_eq!(row(&rt, &id).await.state, WorkerState::PausedBudget);
    assert_eq!(fake.interrupt_calls(&remote), 1);

    assert_eq!(
        rt.raise_budget_by(&id, 4.0, RaiseOrigin::Cli)
            .await
            .unwrap(),
        5.0
    );
    let resumed = row(&rt, &id).await;
    assert_eq!(resumed.state, WorkerState::Running);
    assert_eq!(resumed.budget_usd, Some(5.0));
    let log = rt.ledger().events(&id, 0, 1000).await.unwrap();
    rt.poll_once(&id).await.unwrap();
    let log_after = rt.ledger().events(&id, 0, 1000).await.unwrap();
    assert!(
        log_after
            .iter()
            .chain(&log)
            .any(|event| event.detail == format!("> {RESUME_MESSAGE}")),
        "a thegn-paused worker is told to continue"
    );
    assert_eq!(row(&rt, &id).await.state, WorkerState::Running);
}

#[tokio::test]
async fn hard_budget_goes_to_the_provider_and_budget_reached_pauses() {
    let fake = fake(all_caps().union(WorkerCaps::HARD_BUDGET));
    let rt = runtime(&fake, limits());
    let id = spawn(&rt, spec(BillingClass::Included, Some(1.0)))
        .await
        .unwrap();
    let remote = reference(&rt, &id).await;
    assert_eq!(fake.hard_budget_of(&remote), Some(1.0));
    rt.poll_once(&id).await.unwrap();
    // Spend at the cap alone does not make thegn interrupt a hard-budget worker.
    fake.emit(&remote, EventKind::Cost(1.5));
    rt.poll_once(&id).await.unwrap();
    assert_eq!(row(&rt, &id).await.state, WorkerState::Running);
    assert_eq!(fake.interrupt_calls(&remote), 0);
    fake.emit(&remote, EventKind::BudgetReached);
    rt.poll_once(&id).await.unwrap();
    assert_eq!(row(&rt, &id).await.state, WorkerState::PausedBudget);

    rt.raise_budget_by(&id, 2.0, RaiseOrigin::Http)
        .await
        .unwrap();
    assert_eq!(fake.hard_budget_of(&remote), Some(3.0));
    assert_eq!(
        fake.remote_state(&super::super::ProviderRef(remote)),
        Some(WorkerState::Running)
    );
    assert_eq!(row(&rt, &id).await.state, WorkerState::Running);
    rt.poll_once(&id).await.unwrap();
    assert_eq!(row(&rt, &id).await.state, WorkerState::Running);
}

#[tokio::test]
async fn stale_running_status_cannot_undo_budget_pause_event() {
    let fake = fake(all_caps().union(WorkerCaps::HARD_BUDGET));
    let rt = runtime(&fake, limits());
    let id = spawn(&rt, spec(BillingClass::Included, Some(1.0)))
        .await
        .unwrap();
    rt.poll_once(&id).await.unwrap();
    let remote = reference(&rt, &id).await;
    fake.report_stale_status_once(WorkerState::Running);
    fake.emit(&remote, EventKind::BudgetReached);
    rt.poll_once(&id).await.unwrap();
    assert_eq!(row(&rt, &id).await.state, WorkerState::PausedBudget);
}

#[tokio::test]
async fn provider_that_cannot_interrupt_is_cancelled_at_the_cap() {
    let caps = WorkerCaps::SPAWN
        .union(WorkerCaps::STATUS)
        .union(WorkerCaps::CANCEL)
        .union(WorkerCaps::INVENTORY);
    let fake = fake(caps);
    let rt = runtime(&fake, limits());
    let id = spawn(&rt, spec(BillingClass::Included, Some(1.0)))
        .await
        .unwrap();
    rt.poll_once(&id).await.unwrap();
    fake.emit(&reference(&rt, &id).await, EventKind::Cost(2.0));
    rt.poll_once(&id).await.unwrap();
    let stopped = row(&rt, &id).await;
    assert_eq!(stopped.state, WorkerState::Cancelled);
    assert!(rt.ledger().slot_holders(None).await.unwrap().is_empty());
}

#[tokio::test]
async fn mcp_raise_needs_the_opt_in_and_terminal_workers_cannot_be_raised() {
    let fake = fake(all_caps());
    let rt = runtime(&fake, limits());
    let id = spawn(&rt, spec(BillingClass::Included, Some(1.0)))
        .await
        .unwrap();
    let refused = rt
        .raise_budget_by(&id, 1.0, RaiseOrigin::Mcp)
        .await
        .unwrap_err();
    assert_eq!(refused.stable_code(), "not_authorized");
    assert_eq!(row(&rt, &id).await.budget_usd, Some(1.0));
    let opted = rt.clone().with_limits(WorkerLimits {
        agents_may_raise_budget: true,
        ..limits()
    });
    assert_eq!(
        opted
            .raise_budget_by(&id, 1.0, RaiseOrigin::Mcp)
            .await
            .unwrap(),
        2.0
    );
    rt.cancel(&id).await.unwrap();
    assert!(matches!(
        rt.raise_budget_by(&id, 1.0, RaiseOrigin::Cli).await,
        Err(WorkerOpError::WrongState { .. })
    ));
}

#[tokio::test]
async fn concurrent_raises_and_failed_resume_do_not_double_apply() {
    let fake = fake(all_caps());
    let rt = runtime(&fake, limits());
    let id = spawn(&rt, spec(BillingClass::Included, Some(1.0)))
        .await
        .unwrap();
    let remote = reference(&rt, &id).await;
    rt.poll_once(&id).await.unwrap();
    fake.emit(&remote, EventKind::Cost(1.0));
    rt.poll_once(&id).await.unwrap();
    fake.fail_next(verb::SEND, ProviderError::Transient("resume failed".into()));
    assert!(
        rt.raise_budget_by(&id, 1.0, RaiseOrigin::Cli)
            .await
            .is_err()
    );
    assert_eq!(row(&rt, &id).await.budget_usd, Some(1.0));
    assert_eq!(
        rt.raise_budget_by(&id, 1.0, RaiseOrigin::Cli)
            .await
            .unwrap(),
        2.0
    );
    let (left, right) = tokio::join!(
        rt.raise_budget_by(&id, 1.0, RaiseOrigin::Cli),
        rt.raise_budget_by(&id, 1.0, RaiseOrigin::Cli),
    );
    assert_eq!(left.unwrap(), 3.0);
    assert_eq!(right.unwrap(), 4.0);
    assert_eq!(row(&rt, &id).await.budget_usd, Some(4.0));
    assert_eq!(fake.hard_budget_of(&remote), None);
}

#[tokio::test]
async fn paused_budget_refuses_send_and_approval_provider_calls() {
    let fake = fake(all_caps());
    let rt = runtime(&fake, limits());
    let id = spawn(&rt, spec(BillingClass::Included, Some(1.0)))
        .await
        .unwrap();
    let remote = reference(&rt, &id).await;
    rt.poll_once(&id).await.unwrap();
    fake.emit(&remote, EventKind::BudgetReached);
    rt.poll_once(&id).await.unwrap();
    assert!(matches!(
        rt.send(&id, "continue").await,
        Err(WorkerOpError::WrongState { .. })
    ));
    assert!(matches!(
        rt.approve(&id, "approval", true).await,
        Err(WorkerOpError::WrongState { .. })
    ));
}

#[tokio::test]
async fn slot_exhaustion_refusal_names_the_workers_holding_slots() {
    let fake = fake(all_caps());
    let rt = runtime(
        &fake,
        WorkerLimits {
            global_max_active: 3,
            env_max_active: Some(2),
            ..limits()
        },
    );
    let first = spawn(&rt, spec(BillingClass::Included, None))
        .await
        .unwrap();
    let second = spawn(&rt, spec(BillingClass::Included, None))
        .await
        .unwrap();
    let error = spawn(&rt, spec(BillingClass::Included, None))
        .await
        .unwrap_err();
    assert_eq!(error.stable_code(), "capacity_exhausted");
    let WorkerOpError::Budget(BudgetRefusal::SlotsFull {
        scope,
        max,
        holders,
    }) = &error
    else {
        panic!("{error:?}");
    };
    assert_eq!(scope, &SlotScope::Env(ENV.into()));
    assert_eq!(*max, 2);
    assert_eq!(holders.len(), 2);
    assert!(holders.contains(&first) && holders.contains(&second));
    let text = error.to_string();
    assert!(text.contains(&first) && text.contains(&second), "{text}");
    assert_eq!(
        fake.spawn_calls(),
        2,
        "a refused spawn never reaches the provider"
    );
    assert_eq!(
        fake.preflight_calls(),
        2,
        "admission refusal precedes preflight"
    );
    // A terminal worker releases its slot.
    rt.cancel(&first).await.unwrap();
    spawn(&rt, spec(BillingClass::Included, None))
        .await
        .unwrap();
}

#[tokio::test]
async fn slot_lease_of_a_crashed_create_is_reclaimed_after_restart() {
    let fake = fake(all_caps());
    let caps = WorkerLimits {
        global_max_active: 1,
        ..limits()
    };
    let before = runtime(&fake, caps.clone());
    // The create never reached the provider and its response was lost; the
    // process then dies with the intent (and its slot) recorded.
    fake.lose_next_spawn_response(false);
    assert!(
        spawn(&before, spec(BillingClass::Included, None))
            .await
            .is_err()
    );
    let orphan = before.ledger().list(None).await.unwrap().pop().unwrap().id;
    let refused = spawn(&before, spec(BillingClass::Included, None))
        .await
        .unwrap_err();
    assert!(refused.to_string().contains(&orphan), "{refused}");

    let after =
        WorkerRuntime::new(before.ledger().clone(), Arc::new(fake.clone())).with_limits(caps);
    super::super::driver::reattach_all(&after, super::super::driver::DriverConfig::default())
        .await
        .unwrap();
    assert_eq!(row(&after, &orphan).await.state, WorkerState::Failed);
    assert!(after.ledger().slot_holders(None).await.unwrap().is_empty());
    spawn(&after, spec(BillingClass::Included, None))
        .await
        .unwrap();
}

#[tokio::test]
async fn daily_metered_cap_counts_spend_across_two_workers() {
    let fake = fake(all_caps()).with_billing(BillingClass::Metered);
    let rt = runtime(
        &fake,
        WorkerLimits {
            metered_daily_usd: 2.5,
            ..limits()
        },
    );
    let one = spawn(&rt, spec(BillingClass::Metered, Some(10.0)))
        .await
        .unwrap();
    let two = spawn(&rt, spec(BillingClass::Metered, Some(10.0)))
        .await
        .unwrap();
    let fixed_day = thegn_core::worker_budget::utc_day(thegn_core::util::now_ms());
    let fixed_event_time = fixed_day * thegn_core::worker_budget::DAY_MS + 43_200_000;
    for id in [&one, &two] {
        rt.poll_once(id).await.unwrap();
        fake.emit_at(
            &reference(&rt, id).await,
            EventKind::Cost(1.25),
            fixed_event_time,
        );
        rt.poll_once(id).await.unwrap();
    }
    let spend = rt.ledger().spend_today().await.unwrap();
    assert_eq!(spend.metered_today_usd, 2.5);
    // The two workers together reach the cap, so a third is refused.
    let error = spawn(&rt, spec(BillingClass::Metered, Some(10.0)))
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            WorkerOpError::Budget(BudgetRefusal::DailyCapReached { spent_usd, cap_usd })
                if spent_usd == 2.5 && cap_usd == 2.5
        ),
        "{error:?}"
    );
    assert_eq!(error.stable_code(), "budget_exceeded");
    assert_eq!(fake.spawn_calls(), 2);
    assert_eq!(fake.preflight_calls(), 2);
}

#[tokio::test]
async fn worker_past_its_timeout_is_cancelled() {
    let fake = fake(all_caps());
    let rt = runtime(&fake, limits());
    let id = spawn(
        &rt,
        WorkerSpec {
            timeout_secs: Some(0),
            ..spec(BillingClass::Included, None)
        },
    )
    .await
    .unwrap();
    rt.poll_once(&id).await.unwrap();
    let stopped = row(&rt, &id).await;
    assert_eq!(stopped.state, WorkerState::Cancelled);
    assert_eq!(stopped.note.as_deref(), Some(NOTE_TIMEOUT));
    let remote = super::super::ProviderRef(stopped.provider_ref.unwrap());
    assert_eq!(fake.remote_state(&remote), Some(WorkerState::Cancelled));
}

#[tokio::test]
async fn timeout_is_enforced_during_read_failures_and_final_cost_is_drained() {
    let fake = fake(all_caps());
    let rt = runtime(&fake, limits());
    let id = spawn(
        &rt,
        WorkerSpec {
            timeout_secs: Some(0),
            ..spec(BillingClass::Included, None)
        },
    )
    .await
    .unwrap();
    let remote = reference(&rt, &id).await;
    fake.fail_next(verb::STATUS, ProviderError::Transient("read failed".into()));
    assert!(matches!(
        rt.poll_once(&id).await.unwrap(),
        super::super::driver::Tick::Backoff(_)
    ));
    assert_eq!(row(&rt, &id).await.state, WorkerState::Cancelled);
    fake.emit(&remote, EventKind::Cost(2.0));
    assert_eq!(
        rt.poll_once(&id).await.unwrap(),
        super::super::driver::Tick::Done
    );
    assert_eq!(row(&rt, &id).await.cost_usd, 2.0);
}
