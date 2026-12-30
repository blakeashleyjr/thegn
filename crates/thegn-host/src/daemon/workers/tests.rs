//! Hermetic tests for the `workers.*` verbs against the fake provider.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use thegn_core::config::{EnvConfig, EnvProviderConfig, PlacementMode};
use thegn_core::control::Verb;
use thegn_core::db::Db;
use thegn_core::graveyard::Graveyard;
use thegn_svc::control::{ControlError, LeadCaller};
use thegn_svc::worker::EventKind;
use thegn_svc::worker::driver::DriverConfig;
use thegn_svc::worker::fake::FakeWorkerProvider;
use thegn_svc::worker::{WorkerLedger, WorkerProvider, WorkerRuntime};
use tokio::sync::{broadcast, mpsc};

use crate::daemon::service::DaemonService;
use crate::daemon::session::IdleTransition;
use crate::daemon::tombstone::{MAX_TOMBSTONES, TOMBSTONE_TTL_MS};
use crate::daemon::workers::recover_env;

const ENV: &str = "cloud";

fn config(allow_metered: bool) -> thegn_core::config::Config {
    let mut cfg = thegn_core::config::Config {
        env: BTreeMap::from([
            (
                ENV.to_string(),
                EnvConfig {
                    placement: PlacementMode::AgentOnly,
                    provider: EnvProviderConfig {
                        api_version: None,
                        provider: "fake-worker".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ),
            ("local".to_string(), EnvConfig::default()),
        ]),
        ..Default::default()
    };
    cfg.workers.allow_metered = allow_metered;
    if allow_metered {
        cfg.workers.metered_daily_usd = 100.0;
    }
    cfg
}

struct Rig {
    svc: Arc<DaemonService>,
    runtime: WorkerRuntime,
    _profile: tempfile::TempDir,
}

fn rig_with(provider: FakeWorkerProvider, allow_metered: bool) -> Rig {
    rig_with_config(provider, config(allow_metered))
}

fn rig_with_config(provider: FakeWorkerProvider, config: thegn_core::config::Config) -> Rig {
    let profile = tempfile::Builder::new()
        .prefix("daemon-workers-")
        .tempdir()
        .expect("private profile tempdir");
    let (events, _rx) = broadcast::channel(16);
    let (idle_tx, _idle_rx) = mpsc::unbounded_channel::<IdleTransition>();
    let svc = Arc::new(DaemonService {
        daemon_id: "test".into(),
        sessions: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        shared_layouts: Arc::new(Mutex::new(HashMap::new())),
        layout_owners: Arc::new(Mutex::new(HashMap::new())),
        layout_admissions: Arc::new(Mutex::new(HashMap::new())),
        actor_tasks: Arc::new(tokio::sync::Mutex::new(Vec::new())),
        shutdown_serial: tokio::sync::Mutex::new(()),
        launch_admission: tokio::sync::Mutex::new(()),
        launch_preparations: crate::daemon::service::LaunchPreparationLocks::new(),
        accepting: AtomicBool::new(true),
        session_opens: std::sync::atomic::AtomicU64::new(0),
        tombs: Arc::new(tokio::sync::Mutex::new(Graveyard::new(
            MAX_TOMBSTONES,
            TOMBSTONE_TTL_MS,
        ))),
        native_ids: Mutex::new(HashMap::new()),
        spawning_relaunches: Arc::new(Mutex::new(HashMap::new())),
        launches: Mutex::new(crate::daemon::stage_launch::LaunchRegistry::default()),
        views: crate::daemon::views::ViewHub::new(events.clone()),
        events,
        db: Arc::new(Mutex::new(Db::open_memory().expect("db"))),
        grace_ms: 0,
        idle_tx,
        shutdown: tokio_util::sync::CancellationToken::new(),
        seatbelt_log: crate::daemon::seatbelt_log::SeatbeltLogSupervisor::inactive(),
        config: Arc::new(config),
        profile_root: profile.path().to_path_buf(),
        endpoint: std::sync::RwLock::new("/tmp/test.sock".into()),
        workers: Default::default(),
        shares: Default::default(),
        lifecycle: Default::default(),
    });
    let provider: Arc<dyn WorkerProvider> = Arc::new(provider);
    let runtime =
        WorkerRuntime::new_for_env(WorkerLedger::in_memory().expect("ledger"), provider, ENV);
    svc.workers.insert(ENV, runtime.clone());
    Rig {
        svc,
        runtime,
        _profile: profile,
    }
}

fn rig() -> Rig {
    rig_with(FakeWorkerProvider::new(), false)
}

#[expect(clippy::disallowed_methods)] // deterministic real-Git fixture, test only
fn git(dir: &Path, args: &[&str]) {
    let status = thegn_core::util::git_cmd(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

/// A worktree with one commit.
fn worktree() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q", "-b", "main"]);
    git(dir.path(), &["commit", "-q", "--allow-empty", "-m", "base"]);
    dir
}

#[expect(clippy::disallowed_methods)] // deterministic real-Git fixture, test only
fn head(dir: &Path) -> String {
    let out = thegn_core::util::git_cmd(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A bundle whose HEAD is one commit ahead of `base`; returns its tip.
fn bundle_ahead_of(base: &Path, out: &Path) -> String {
    let clone = tempfile::tempdir().unwrap();
    git(
        clone.path(),
        &["clone", "-q", &base.display().to_string(), "."],
    );
    git(
        clone.path(),
        &["commit", "-q", "--allow-empty", "-m", "worker"],
    );
    git(
        clone.path(),
        &["bundle", "create", &out.display().to_string(), "HEAD"],
    );
    head(clone.path())
}

async fn call(rig: &Rig, verb: Verb, body: Value) -> Result<Value, ControlError> {
    rig.svc.workers_dispatch(verb, body, None).await
}

async fn lead_call(rig: &Rig, verb: Verb, body: Value, label: &str) -> Result<Value, ControlError> {
    let caller = LeadCaller {
        pairing_id: "p1".into(),
        label: label.into(),
    };
    rig.svc.workers_dispatch(verb, body, Some(caller)).await
}

fn spawn_body(worktree: &Path) -> Value {
    json!({ "env": ENV, "worktree": worktree.display().to_string(), "prompt": "fix the bug" })
}

async fn spawn(rig: &Rig, worktree: &Path) -> String {
    let reply = call(rig, Verb::WorkersSpawn, spawn_body(worktree))
        .await
        .expect("spawn");
    reply["worker"]["id"].as_str().unwrap().to_string()
}

/// Drive the fake's timeline until the worker reaches `state`.
async fn poll_until(rig: &Rig, id: &str, state: &str) {
    for _ in 0..10 {
        let status = call(rig, Verb::WorkersStatus, json!({ "id": id }))
            .await
            .unwrap();
        if status["worker"]["state"] == state {
            return;
        }
        rig.runtime.poll_once(id).await.unwrap();
    }
    panic!("{id} never reached {state}");
}

#[tokio::test(flavor = "multi_thread")]
async fn two_workers_spawn_list_send_interrupt_cancel_and_collect_fast_forward() {
    let wt = worktree();
    let bundle_dir = tempfile::tempdir().unwrap();
    let bundle = bundle_dir.path().join("result.bundle");
    let tip = bundle_ahead_of(wt.path(), &bundle);
    let rig = rig_with(
        FakeWorkerProvider::new().with_bundle(Some(&bundle.display().to_string())),
        false,
    );
    let base = head(wt.path());
    let first = spawn(&rig, wt.path()).await;
    let second = spawn(&rig, wt.path()).await;
    assert_ne!(first, second);

    let listed = call(&rig, Verb::WorkersList, json!({})).await.unwrap();
    let ids: Vec<&str> = listed["workers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 2, "{listed}");
    assert!(ids.contains(&first.as_str()) && ids.contains(&second.as_str()));
    assert_eq!(listed["workers"][0]["base_sha"], base);

    poll_until(&rig, &first, "running").await;
    assert_eq!(
        call(
            &rig,
            Verb::WorkersSend,
            json!({ "id": first, "message": "also add a test" })
        )
        .await
        .unwrap(),
        json!({ "sent": true })
    );
    assert_eq!(
        call(&rig, Verb::WorkersInterrupt, json!({ "id": first }))
            .await
            .unwrap(),
        json!({ "interrupted": true })
    );

    // Cancel the second; cancelling again is idempotent.
    let cancelled = call(&rig, Verb::WorkersCancel, json!({ "id": second }))
        .await
        .unwrap();
    assert_eq!(cancelled["worker"]["state"], "cancelled");
    call(&rig, Verb::WorkersCancel, json!({ "id": second }))
        .await
        .unwrap();

    // Collecting a running worker is a conflict, not a provider call.
    assert!(matches!(
        call(&rig, Verb::WorkersCollect, json!({ "id": first })).await,
        Err(ControlError::Conflict(_))
    ));
    poll_until(&rig, &first, "completed").await;
    let transcript = call(&rig, Verb::WorkersTranscript, json!({ "id": first }))
        .await
        .unwrap();
    let output = transcript["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "output")
        .expect("output event");
    assert_eq!(output["text"]["untrusted"], true, "{transcript}");

    let collected = call(&rig, Verb::WorkersCollect, json!({ "id": first }))
        .await
        .unwrap();
    assert_eq!(collected["landed"], true, "{collected}");
    assert_eq!(head(wt.path()), tip, "the worktree fast-forwarded");
    let status = call(&rig, Verb::WorkersStatus, json!({ "id": first }))
        .await
        .unwrap();
    assert_eq!(status["worker"]["collected"], true);

    let active = call(&rig, Verb::WorkersList, json!({ "active": true }))
        .await
        .unwrap();
    assert!(active["workers"].as_array().unwrap().is_empty(), "{active}");
}

#[tokio::test(flavor = "multi_thread")]
async fn collect_reports_a_non_local_bundle_without_landing() {
    let wt = worktree();
    let rig = rig();
    let id = spawn(&rig, wt.path()).await;
    poll_until(&rig, &id, "completed").await;
    let before = head(wt.path());
    let collected = call(&rig, Verb::WorkersCollect, json!({ "id": id }))
        .await
        .unwrap();
    assert_eq!(collected["landed"], false);
    assert!(
        collected["landed_note"]
            .as_str()
            .unwrap()
            .contains("not a regular local file")
    );
    assert_eq!(head(wt.path()), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn spawn_refuses_non_agent_only_envs_bad_bodies_and_unknown_workers() {
    let wt = worktree();
    let rig = rig();
    let mut local = spawn_body(wt.path());
    local["env"] = json!("local");
    let err = call(&rig, Verb::WorkersSpawn, local).await.unwrap_err();
    assert!(err.to_string().contains("not agent-only"), "{err}");
    let mut unknown = spawn_body(wt.path());
    unknown["env"] = json!("nope");
    assert!(matches!(
        call(&rig, Verb::WorkersSpawn, unknown).await,
        Err(ControlError::InvalidArgument(_))
    ));
    let mut argv = spawn_body(wt.path());
    argv["argv"] = json!(["sh"]);
    assert!(matches!(
        call(&rig, Verb::WorkersSpawn, argv).await,
        Err(ControlError::InvalidArgument(_))
    ));
    let missing = format!("wk-{}", "0".repeat(32));
    assert!(matches!(
        call(&rig, Verb::WorkersStatus, json!({ "id": missing })).await,
        Err(ControlError::NotFound(_))
    ));
    assert!(matches!(
        call(&rig, Verb::WorkersCancel, json!({ "id": "../x" })).await,
        Err(ControlError::InvalidArgument(_))
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn provider_billing_overrides_and_daily_ceiling_are_enforced() {
    let wt = worktree();
    let mut body = spawn_body(wt.path());
    body["billing"] = json!("included");
    let refused = rig_with(
        FakeWorkerProvider::new().with_billing(thegn_core::worker::BillingClass::Metered),
        false,
    );
    let err = call(&refused, Verb::WorkersSpawn, body.clone())
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("determined by the admitted provider"),
        "{err}"
    );
    body.as_object_mut().unwrap().remove("billing");
    let no_billing = call(&refused, Verb::WorkersSpawn, body.clone())
        .await
        .unwrap_err();
    assert!(
        no_billing.to_string().contains("allow_metered"),
        "{no_billing}"
    );
    let allowed = rig_with(
        FakeWorkerProvider::new().with_billing(thegn_core::worker::BillingClass::Metered),
        true,
    );
    body["billing"] = json!("included");
    let mismatch = call(&allowed, Verb::WorkersSpawn, body.clone())
        .await
        .unwrap_err();
    assert!(
        mismatch
            .to_string()
            .contains("determined by the admitted provider"),
        "{mismatch}"
    );
    body.as_object_mut().unwrap().remove("billing");
    // A metered spawn must carry a budget (worker_budget::MissingBudget).
    body["budget_usd"] = json!(5.0);
    call(&allowed, Verb::WorkersSpawn, body.clone())
        .await
        .unwrap();

    let mut zero = config(true);
    zero.workers.metered_daily_usd = 0.0;
    let zero = rig_with_config(
        FakeWorkerProvider::new().with_billing(thegn_core::worker::BillingClass::Metered),
        zero,
    );
    let err = call(&zero, Verb::WorkersSpawn, body.clone())
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("metered_daily_usd is zero"),
        "{err}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_worker_spawns_reserve_the_last_active_slot() {
    let wt = worktree();
    let mut cfg = config(false);
    cfg.workers.max_active = 1;
    let rig = rig_with_config(FakeWorkerProvider::new(), cfg);
    let (first, second) = tokio::join!(
        call(&rig, Verb::WorkersSpawn, spawn_body(wt.path())),
        call(&rig, Verb::WorkersSpawn, spawn_body(wt.path())),
    );
    let successes = [first.is_ok(), second.is_ok()]
        .into_iter()
        .filter(|ok| *ok)
        .count();
    assert_eq!(successes, 1);
    let refusal = first
        .err()
        .or_else(|| second.err())
        .expect("one spawn refused");
    assert!(
        matches!(refusal, ControlError::ResourceExhausted(_)),
        "{refusal}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lead_drives_only_the_workers_it_spawned() {
    let wt = worktree();
    let rig = rig();
    let path = wt.path().display().to_string();
    // An unregistered worktree is refused for the Lead.
    let err = lead_call(&rig, Verb::WorkersSpawn, spawn_body(wt.path()), "lead:g/0")
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains(thegn_core::lead_confine::REFUSAL_PREFIX),
        "{err}"
    );
    rig.svc
        .with_db(move |db| {
            use thegn_core::store::WorkspaceStore;
            let root = std::path::Path::new(&path)
                .parent()
                .unwrap()
                .display()
                .to_string();
            db.put_workspace(&root, "repo", "repo")?;
            db.put_worktree("repo/main", &root, &path, "main", None, None)?;
            Ok(())
        })
        .await
        .unwrap();
    let owned = lead_call(&rig, Verb::WorkersSpawn, spawn_body(wt.path()), "lead:g/0")
        .await
        .unwrap()["worker"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let operator = spawn(&rig, wt.path()).await;
    let message = |id: &str| json!({ "id": id, "message": "status?" });

    lead_call(&rig, Verb::WorkersSend, message(&owned), "lead:g/0")
        .await
        .expect("the owner may send");
    for (verb, body) in [
        (Verb::WorkersSend, message(&operator)),
        (Verb::WorkersInterrupt, json!({ "id": operator })),
        (Verb::WorkersCancel, json!({ "id": operator })),
    ] {
        let err = lead_call(&rig, verb, body, "lead:g/0").await.unwrap_err();
        assert!(err.to_string().contains("spawned"), "{verb:?}: {err}");
    }
    // Another Lead tab does not own it either.
    let err = lead_call(&rig, Verb::WorkersSend, message(&owned), "lead:g/1")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("spawned"), "{err}");
    // Reads are not ownership-gated.
    lead_call(
        &rig,
        Verb::WorkersStatus,
        json!({ "id": operator }),
        "lead:g/1",
    )
    .await
    .unwrap();
    lead_call(
        &rig,
        Verb::WorkersCancel,
        json!({ "id": owned }),
        "lead:g/0",
    )
    .await
    .expect("the owner may cancel");
}

/// A provider whose workers stay running, so no driver tick ends them.
fn steady_provider() -> FakeWorkerProvider {
    FakeWorkerProvider::new().with_timeline(vec![EventKind::State(
        thegn_core::worker::WorkerState::Running,
    )])
}

fn assert_recovering(result: Result<Value, ControlError>) {
    match result {
        Err(ControlError::Unavailable(message)) => {
            assert!(message.contains("recovering"), "{message}");
        }
        other => panic!("expected a recovering refusal, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn acting_verbs_refuse_while_env_recovers() {
    let wt = worktree();
    let rig = rig_with(steady_provider(), false);
    let id = spawn(&rig, wt.path()).await;
    poll_until(&rig, &id, "running").await;
    let send = json!({ "id": id, "message": "hello" });

    rig.svc.workers.begin_recovery(ENV);
    for (verb, body) in [
        (Verb::WorkersSpawn, spawn_body(wt.path())),
        (Verb::WorkersSend, send.clone()),
        (Verb::WorkersInterrupt, json!({ "id": id })),
        (Verb::WorkersCancel, json!({ "id": id })),
        (Verb::WorkersCollect, json!({ "id": id })),
        (
            Verb::WorkersApprove,
            json!({ "id": id, "request_id": "r1", "allow": true }),
        ),
    ] {
        assert_recovering(call(&rig, verb, body).await);
    }
    // Reads come from the ledger and keep answering, flagged as possibly stale.
    for (verb, body) in [
        (Verb::WorkersList, json!({})),
        (Verb::WorkersStatus, json!({ "id": id })),
        (Verb::WorkersTranscript, json!({ "id": id })),
    ] {
        let reply = call(&rig, verb, body).await.unwrap();
        assert_eq!(reply["recovering"], json!([ENV]), "{verb:?}");
    }

    rig.svc.workers.end_recovery(ENV);
    call(&rig, Verb::WorkersSend, send).await.unwrap();
    for (verb, body) in [
        (Verb::WorkersList, json!({})),
        (Verb::WorkersStatus, json!({ "id": id })),
        (Verb::WorkersTranscript, json!({ "id": id })),
    ] {
        let reply = call(&rig, verb, body).await.unwrap();
        assert!(reply.get("recovering").is_none(), "{verb:?}: {reply}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn recover_env_clears_recovering_after_slow_inventory() {
    let wt = worktree();
    let provider = steady_provider();
    let rig = rig_with(provider.clone(), false);
    let id = spawn(&rig, wt.path()).await;
    poll_until(&rig, &id, "running").await;
    let send = json!({ "id": id, "message": "hello" });
    provider.set_inventory_delay(Duration::from_secs(10));

    // As daemon startup does: mark the env, then recover in the background.
    rig.svc.workers.begin_recovery(ENV);
    let recovery = tokio::spawn(recover_env(
        rig.svc.clone(),
        ENV.to_string(),
        rig.runtime.clone(),
        DriverConfig {
            reconcile_timeout: Duration::from_secs(1),
            ..DriverConfig::default()
        },
    ));
    assert_recovering(call(&rig, Verb::WorkersSend, send.clone()).await);
    tokio::time::timeout(
        Duration::from_secs(1),
        call(&rig, Verb::WorkersList, json!({})),
    )
    .await
    .expect("reads answer while recovery waits on the provider")
    .unwrap();

    tokio::time::timeout(Duration::from_secs(5), recovery)
        .await
        .expect("recovery gives up on the slow inventory")
        .unwrap();
    call(&rig, Verb::WorkersSend, send).await.unwrap();
}
