//! THE-2881: worker log lines, the doctor framework, the reaper table and the
//! shared status model.

use std::collections::HashSet;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use thegn_core::config_workers::{WorkerRoute, WorkersConfig};
use thegn_core::db_workers::CloudWorkerRow;
use thegn_core::worker::{BillingClass, WorkerCaps, WorkerSpec, WorkerState};

use super::conformance::Subject as _;
use super::doctor::{
    DoctorLevel, DoctorRow, ProviderCheck, ProviderCheckRow, SharedInputs, provider_rows,
    shared_rows,
};
use super::fake::{FakeHealth, FakeWorkerProvider};
use super::ledger::WorkerLedger;
use super::reap::{KeepReason, ReapDecision, ReapPolicy, decide};
use super::status::WorkerStatusReport;
use super::{EventKind, ProviderError, WorkerRuntime, verb};

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
    type Writer = Self;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl Capture {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }

    /// Route this thread's `tracing` output (debug and up) into the buffer.
    ///
    /// tracing-core treats a lone live dispatcher as the only one and lets a
    /// callsite first hit on another test thread cache that thread's "never"
    /// interest. A second live dispatcher keeps interest computed across both,
    /// so this capture sees every event regardless of test scheduling.
    fn install(&self) -> (tracing::Dispatch, tracing::subscriber::DefaultGuard) {
        let keep_multi = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .without_time()
            .with_ansi(false)
            .with_writer(self.clone())
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();
        (keep_multi, guard)
    }
}

fn spec(prompt: &str) -> WorkerSpec {
    WorkerSpec {
        env: "build-host-1".into(),
        prompt: prompt.into(),
        model: None,
        effort: None,
        budget_usd: None,
        bundle_ref: None,
        output_branch: None,
        billing: BillingClass::Included,
        max_turns: None,
        timeout_secs: None,
    }
}

fn runtime(fake: &FakeWorkerProvider) -> WorkerRuntime {
    WorkerRuntime::new(WorkerLedger::in_memory().unwrap(), Arc::new(fake.clone()))
}

/// Poll until the worker is terminal (the fake advances one step per status).
async fn finish(rt: &WorkerRuntime, id: &str) {
    for _ in 0..16 {
        rt.poll_once(id).await.unwrap();
        if rt
            .ledger()
            .get(id)
            .await
            .unwrap()
            .unwrap()
            .state
            .is_terminal()
        {
            return;
        }
    }
    panic!("worker {id} never finished");
}

#[tokio::test]
async fn worker_logs_carry_call_fields_and_never_secrets_prompts_or_transcripts() {
    let capture = Capture::default();
    let _guard = capture.install();
    let fake = FakeWorkerProvider::new().with_timeline(vec![
        EventKind::State(WorkerState::Running),
        EventKind::Output("transcript-sentinel".into()),
        EventKind::ApprovalRequested {
            request_id: "req-1".into(),
            command: "approval-sentinel".into(),
        },
        EventKind::State(WorkerState::Completed),
    ]);
    let rt = runtime(&fake);
    let id = rt
        .spawn(
            "build-host-1",
            spec("prompt-sentinel"),
            "wt/a",
            "abc",
            "i-1",
        )
        .await
        .unwrap();
    rt.send(&id, "message-sentinel").await.unwrap();
    fake.fail_next(
        verb::STATUS,
        ProviderError::Failed("token=error-sentinel".into()),
    );
    rt.poll_once(&id).await.unwrap();
    fake.rate_limit_next(verb::STATUS, 1, Duration::from_secs(7));
    rt.poll_once_after(&id, 3).await.unwrap();
    finish(&rt, &id).await;

    let logs = capture.text();
    for sentinel in [
        "prompt-sentinel",
        "message-sentinel",
        "transcript-sentinel",
        "approval-sentinel",
        "error-sentinel",
    ] {
        assert!(!logs.contains(sentinel), "{sentinel} leaked:\n{logs}");
    }
    let calls: Vec<&str> = logs
        .lines()
        .filter(|line| line.contains("worker provider call"))
        .collect();
    for verb_name in ["spawn", "send", "status", "events"] {
        assert!(
            calls
                .iter()
                .any(|line| line.contains(&format!("verb=\"{verb_name}\""))
                    || line.contains(&format!("verb={verb_name}"))),
            "no {verb_name} call line:\n{logs}"
        );
    }
    for line in &calls {
        for field in [
            "provider=",
            "worker=",
            "latency_ms=",
            "http_status=",
            "retries=",
        ] {
            assert!(line.contains(field), "{field} missing from {line}");
        }
    }
    assert!(
        calls
            .iter()
            .any(|line| line.contains("http_status=429") && line.contains("retries=3")),
        "rate-limited poll must log 429 and its retry count:\n{logs}"
    );
    assert!(
        calls.iter().any(|line| line.contains(&id)),
        "call lines name the worker:\n{logs}"
    );
    let changes: Vec<&str> = logs
        .lines()
        .filter(|line| line.contains("worker state change") && line.contains(&id))
        .collect();
    for to in ["queued", "starting", "running", "completed"] {
        assert!(
            changes
                .iter()
                .any(|line| line.contains(&format!("to=\"{to}\""))
                    || line.contains(&format!("to={to}"))),
            "no state change to {to}:\n{logs}"
        );
    }
}

#[tokio::test]
async fn doctor_rows_against_a_healthy_fake() {
    let fake = FakeWorkerProvider::new();
    let rt = runtime(&fake);
    let id = rt
        .spawn("build-host-1", spec("go"), "wt/a", "abc", "i-1")
        .await
        .unwrap();
    finish(&rt, &id).await;
    let rows = rt
        .doctor_rows(&WorkersConfig::default(), Duration::from_secs(5))
        .await;
    let names: Vec<&str> = rows.iter().map(|row| row.check.as_str()).collect();
    assert_eq!(
        names,
        [
            "ledger.intents",
            "ledger.orphans",
            "slots",
            "routing",
            "allow_metered",
            "provider.credential",
            "provider.reachability",
            "provider.version",
        ]
    );
    for row in &rows {
        assert_eq!(row.level, DoctorLevel::Ok, "{row:?}");
        assert!(!row.detail.contains("experimental"), "{row:?}");
        assert!(!row.detail.contains("unverified"), "{row:?}");
    }
    assert_eq!(rows[2].detail, "0 of 4 in use");
}

#[tokio::test]
async fn doctor_rows_against_a_broken_fake() {
    let fake = FakeWorkerProvider::new();
    let rt = runtime(&fake);
    fake.plant_unrecorded();
    fake.lose_next_spawn_response(false);
    assert!(
        rt.spawn("build-host-1", spec("go"), "wt/a", "abc", "i-1")
            .await
            .is_err()
    );
    fake.set_health(FakeHealth::Broken);
    let rows = rt
        .doctor_rows(&WorkersConfig::default(), Duration::from_secs(5))
        .await;
    let level = |name: &str| {
        rows.iter()
            .find(|row| row.check == name)
            .unwrap_or_else(|| panic!("{name} missing: {rows:?}"))
            .clone()
    };
    let intents = level("ledger.intents");
    assert_eq!(intents.level, DoctorLevel::Warn);
    assert!(intents.detail.starts_with("1 create awaiting reconcile"));
    let orphans = level("ledger.orphans");
    assert_eq!(orphans.level, DoctorLevel::Warn);
    assert!(orphans.detail.starts_with("1 provider worker without"));
    assert_eq!(level("slots").detail, "1 of 4 in use");
    assert_eq!(level("provider.credential").level, DoctorLevel::Fail);
    assert_eq!(level("provider.reachability").level, DoctorLevel::Fail);
    let version = level("provider.version");
    assert_eq!(version.level, DoctorLevel::Info);
    assert_eq!(version.detail, "not checked by this provider");
    // Doctor is read-only: the intent is still unresolved afterwards.
    let rows = rt.ledger().list(None).await.unwrap();
    assert!(rows[0].provider_ref.is_none());
    assert_eq!(rows[0].state, WorkerState::Queued);
}

#[tokio::test]
async fn doctor_network_calls_are_bounded_and_offline_safe() {
    let fake = FakeWorkerProvider::new();
    fake.set_health(FakeHealth::Hang);
    fake.fail_next(
        verb::INVENTORY,
        ProviderError::Transient("dns-sentinel".into()),
    );
    let rt = runtime(&fake);
    let rows = tokio::time::timeout(
        Duration::from_secs(10),
        rt.doctor_rows(&WorkersConfig::default(), Duration::from_millis(50)),
    )
    .await
    .expect("doctor must not hang on a provider");
    let orphans = rows
        .iter()
        .find(|row| row.check == "ledger.orphans")
        .unwrap();
    assert_eq!(orphans.level, DoctorLevel::Warn);
    assert!(orphans.detail.starts_with("inventory unavailable"));
    assert!(!orphans.detail.contains("dns-sentinel"));
    for check in ProviderCheck::ALL {
        let row = rows
            .iter()
            .find(|row| row.check == check.row_name())
            .unwrap();
        assert_eq!(row.level, DoctorLevel::Warn);
        assert!(row.detail.contains("timed out"), "{row:?}");
    }

    // A provider that cannot list gets every shared row offline.
    let blind = FakeWorkerProvider::new().with_caps(WorkerCaps::SPAWN.union(WorkerCaps::CANCEL));
    let rows = runtime(&blind)
        .doctor_rows(&WorkersConfig::default(), Duration::from_millis(50))
        .await;
    let orphans = rows
        .iter()
        .find(|row| row.check == "ledger.orphans")
        .unwrap();
    assert_eq!(orphans.level, DoctorLevel::Info);
}

#[test]
fn shared_doctor_rows_table() {
    let none: Vec<CloudWorkerRow> = Vec::new();
    let busy: Vec<CloudWorkerRow> = (0..2)
        .map(|n| row(&format!("wk-{n}"), WorkerState::Running))
        .collect();
    let row_of = |rows: &[DoctorRow], name: &str| {
        rows.iter()
            .find(|row| row.check == name)
            .map(|row| (row.level, row.detail.clone()))
            .unwrap()
    };
    struct Case {
        workers: WorkersConfig,
        billing: BillingClass,
        all: bool,
        slots: (DoctorLevel, &'static str),
        routing: DoctorLevel,
        metered: DoctorLevel,
    }
    let cases = [
        Case {
            workers: WorkersConfig::default(),
            billing: BillingClass::Included,
            all: false,
            slots: (DoctorLevel::Ok, "0 of 4 in use"),
            routing: DoctorLevel::Ok,
            metered: DoctorLevel::Ok,
        },
        Case {
            workers: WorkersConfig {
                max_active: 2,
                ..WorkersConfig::default()
            },
            billing: BillingClass::Metered,
            all: true,
            slots: (
                DoctorLevel::Warn,
                "2 of 2 in use; new dispatches wait for a free slot",
            ),
            routing: DoctorLevel::Warn,
            metered: DoctorLevel::Ok,
        },
        Case {
            workers: WorkersConfig {
                max_active: 0,
                allow_metered: true,
                ..WorkersConfig::default()
            },
            billing: BillingClass::Metered,
            all: false,
            slots: (
                DoctorLevel::Warn,
                "0 in use; max_active = 0 refuses every dispatch",
            ),
            routing: DoctorLevel::Ok,
            metered: DoctorLevel::Warn,
        },
        Case {
            workers: WorkersConfig {
                allow_metered: true,
                metered_daily_usd: 5.0,
                route: WorkerRoute::Included,
                ..WorkersConfig::default()
            },
            billing: BillingClass::Metered,
            all: false,
            slots: (DoctorLevel::Ok, "0 of 4 in use"),
            routing: DoctorLevel::Warn,
            metered: DoctorLevel::Ok,
        },
    ];
    for case in cases {
        let all = if case.all { &busy } else { &none };
        let rows = shared_rows(&SharedInputs {
            rows: &none,
            all_rows: all,
            unrecorded: Some(Ok(0)),
            inventory_complete: Some(true),
            workers: &case.workers,
            billing: case.billing,
        });
        let (level, detail) = row_of(&rows, "slots");
        assert_eq!((level, detail.as_str()), case.slots);
        assert_eq!(row_of(&rows, "routing").0, case.routing, "{rows:?}");
        assert_eq!(row_of(&rows, "allow_metered").0, case.metered, "{rows:?}");
        assert_eq!(row_of(&rows, "ledger.intents").0, DoctorLevel::Ok);
    }
}

#[test]
fn incomplete_empty_inventory_does_not_claim_no_orphans() {
    let rows = shared_rows(&SharedInputs {
        rows: &[],
        all_rows: &[],
        unrecorded: Some(Ok(0)),
        inventory_complete: Some(false),
        workers: &WorkersConfig::default(),
        billing: BillingClass::Included,
    });
    let (level, detail) = rows
        .iter()
        .find(|row| row.check == "ledger.orphans")
        .map(|row| (row.level, row.detail.clone()))
        .unwrap();
    assert_eq!(level, DoctorLevel::Warn);
    assert!(detail.contains("inventory incomplete"));
    assert!(detail.contains("0 known"));
}

#[test]
fn provider_rows_keep_one_row_per_check_and_clean_detail() {
    let rows = provider_rows(Ok(vec![ProviderCheckRow {
        check: ProviderCheck::Version,
        level: DoctorLevel::Ok,
        detail: format!("v1\n{}", "x".repeat(400)),
    }]));
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].level, DoctorLevel::Info);
    assert!(!rows[2].detail.contains('\n'));
    assert!(rows[2].detail.chars().count() <= 201);
    let rows = provider_rows(Err("timed out after 5s".into()));
    assert!(rows.iter().all(|row| row.level == DoctorLevel::Warn));
}

fn row(id: &str, state: WorkerState) -> CloudWorkerRow {
    CloudWorkerRow {
        id: id.into(),
        env: "build-host-1".into(),
        provider: "fake-worker".into(),
        provider_account: "default".into(),
        provider_ref: Some(format!("ref-{id}")),
        worktree: format!("/wt/{id}"),
        base_sha: "abc".into(),
        state,
        waiting_approval: false,
        roster_id: None,
        cost_usd: 0.0,
        events_cursor: None,
        collected: false,
        archived: false,
        cancel_pending: false,
        note: None,
        created_ms: 0,
        updated_ms: 1_000,
        billing: BillingClass::Included,
        budget_usd: None,
        max_turns: None,
        timeout_ms: None,
        cost_reported_ms: None,
        branch: None,
    }
}

#[test]
fn reaper_decision_table() {
    use KeepReason as K;
    use ReapDecision::{Archive, Keep};
    let idle = ReapPolicy {
        idle_archive_after_secs: 60,
        now_ms: 1_000 + 61_000,
        can_archive: true,
    };
    let registered: HashSet<String> = ["/wt/bound".to_string()].into_iter().collect();
    let with = |f: &dyn Fn(&mut CloudWorkerRow)| {
        let mut r = row("w", WorkerState::Failed);
        f(&mut r);
        r
    };
    let cases: Vec<(&str, CloudWorkerRow, ReapPolicy, ReapDecision)> = vec![
        ("idle failed unbound", with(&|_| {}), idle, Archive),
        (
            "idle cancelled",
            with(&|r| r.state = WorkerState::Cancelled),
            idle,
            Archive,
        ),
        (
            "collected completed",
            with(&|r| {
                r.state = WorkerState::Completed;
                r.collected = true;
            }),
            idle,
            Archive,
        ),
        (
            "unbound with no worktree",
            with(&|r| r.worktree.clear()),
            idle,
            Archive,
        ),
        (
            "uncollected result",
            with(&|r| r.state = WorkerState::Completed),
            idle,
            Keep(K::UncollectedResult),
        ),
        (
            "bound to a registered worktree",
            with(&|r| r.worktree = "/wt/bound".into()),
            idle,
            Keep(K::BoundToWorktree),
        ),
        (
            "bound and uncollected",
            with(&|r| {
                r.worktree = "/wt/bound".into();
                r.state = WorkerState::Completed;
            }),
            idle,
            Keep(K::BoundToWorktree),
        ),
        (
            "running",
            with(&|r| r.state = WorkerState::Running),
            idle,
            Keep(K::Active),
        ),
        (
            "queued intent",
            with(&|r| {
                r.state = WorkerState::Queued;
                r.provider_ref = None;
            }),
            idle,
            Keep(K::Active),
        ),
        (
            "failed intent",
            with(&|r| r.provider_ref = None),
            idle,
            Keep(K::NoRemote),
        ),
        (
            "cancel pending",
            with(&|r| r.cancel_pending = true),
            idle,
            Keep(K::CancelPending),
        ),
        (
            "already archived",
            with(&|r| r.archived = true),
            idle,
            Keep(K::AlreadyArchived),
        ),
        (
            "not idle",
            with(&|_| {}),
            ReapPolicy {
                now_ms: 1_000 + 59_000,
                ..idle
            },
            Keep(K::NotIdle),
        ),
        (
            "disabled",
            with(&|_| {}),
            ReapPolicy {
                idle_archive_after_secs: 0,
                ..idle
            },
            Keep(K::Disabled),
        ),
        (
            "no archive capability",
            with(&|_| {}),
            ReapPolicy {
                can_archive: false,
                ..idle
            },
            Keep(K::Unsupported),
        ),
    ];
    for (name, r, policy, want) in cases {
        assert_eq!(decide(&r, &registered, policy), want, "{name}");
    }
}

#[tokio::test]
async fn reap_archives_only_idle_unbound_collected_workers() {
    let fake = FakeWorkerProvider::new();
    let rt = runtime(&fake);
    let mut ids = Vec::new();
    for worktree in ["/wt/gone", "/wt/bound", "/wt/uncollected"] {
        let id = rt
            .spawn("build-host-1", spec("go"), worktree, "abc", "i")
            .await
            .unwrap();
        finish(&rt, &id).await;
        ids.push(id);
    }
    rt.collect(&ids[0]).await.unwrap();
    rt.collect(&ids[1]).await.unwrap();
    let registered: HashSet<String> = ["/wt/bound".to_string()].into_iter().collect();
    let later = thegn_core::util::now_ms() + 120_000;
    let plan = rt.reap_plan(&registered, 60, later).await.unwrap();
    let decisions: std::collections::HashMap<_, _> = plan
        .iter()
        .map(|row| (row.id.as_str(), row.decision))
        .collect();
    assert_eq!(decisions[ids[0].as_str()], ReapDecision::Archive);
    assert_eq!(
        decisions[ids[1].as_str()],
        ReapDecision::Keep(KeepReason::BoundToWorktree)
    );
    assert_eq!(
        decisions[ids[2].as_str()],
        ReapDecision::Keep(KeepReason::UncollectedResult)
    );
    let outcomes = rt.reap_apply(&plan, &registered, 60, later).await;
    assert_eq!(outcomes.len(), 1);
    let outcome = outcomes
        .iter()
        .find(|outcome| outcome.id == ids[0])
        .unwrap();
    assert!(outcome.archived, "{outcomes:?}");
    let rows = rt.ledger().list(None).await.unwrap();
    let rows: std::collections::HashMap<_, _> =
        rows.iter().map(|row| (row.id.as_str(), row)).collect();
    assert!(rows[ids[0].as_str()].archived);
    assert!(!rows[ids[1].as_str()].archived && !rows[ids[2].as_str()].archived);
    assert!(fake.is_archived(rows[ids[0].as_str()].provider_ref.as_deref().unwrap()));
    assert!(!fake.is_archived(rows[ids[2].as_str()].provider_ref.as_deref().unwrap()));

    // A worktree registered between plan and apply is re-checked and kept.
    let id = rt
        .spawn("build-host-1", spec("go"), "/wt/late", "abc", "i")
        .await
        .unwrap();
    finish(&rt, &id).await;
    rt.collect(&id).await.unwrap();
    let later = thegn_core::util::now_ms() + 120_000;
    let plan = rt.reap_plan(&registered, 60, later).await.unwrap();
    let mut now_bound = registered.clone();
    now_bound.insert("/wt/late".into());
    assert!(rt.reap_apply(&plan, &now_bound, 60, later).await.is_empty());
    assert!(!rt.ledger().get(&id).await.unwrap().unwrap().archived);
}

#[test]
fn status_report_is_built_from_ledger_rows() {
    let mut intent = row("wk-intent", WorkerState::Queued);
    intent.provider_ref = None;
    let done = row("wk-done", WorkerState::Completed);
    let report = WorkerStatusReport::from_rows(&[intent, done]);
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["schema"], 1);
    let first = &json["workers"][0];
    assert_eq!(first["id"], "wk-intent");
    assert_eq!(first["state"], "queued");
    assert_eq!(first["unresolved_intent"], true);
    assert_eq!(json["workers"][1]["terminal"], true);
    assert_eq!(json["workers"][1]["unresolved_intent"], false);
    let keys: Vec<&String> = first.as_object().unwrap().keys().collect();
    assert!(!keys.iter().any(|key| key.contains("ref")), "{keys:?}");
    let back: WorkerStatusReport = serde_json::from_value(json).unwrap();
    assert_eq!(back, report);
}

#[tokio::test]
async fn status_report_loads_unresolved_intents_from_the_ledger_only() {
    let ledger = WorkerLedger::in_memory().unwrap();
    ledger
        .begin(
            "status-intent",
            "w",
            "fake-worker",
            "default",
            "/wt/status",
            "abc",
            "i",
        )
        .await
        .unwrap();
    let report = WorkerStatusReport::load(&ledger, None).await.unwrap();
    let json = serde_json::to_value(report).unwrap();
    assert_eq!(json["workers"][0]["id"], "status-intent");
    assert_eq!(json["workers"][0]["unresolved_intent"], true);
    assert!(json["workers"][0].get("provider_ref").is_none());
}
