//! The automation kill switch: `automations.pause` / `automations.resume`
//! (THE-2197).
//!
//! Both verbs flip the durable `ui_state` flag in
//! [`thegn_core::automation_control`]; the runtime reads it per event before
//! admission, so a paused event is audited as `paused` and nothing executes.
//! Pause takes no argument (the MCP spec has none, so the request struct denies
//! unknown fields). Resume takes `{relaunch}`: revive the lanes
//! `automations.halt` abandoned. Pause is Write and a Lead may call it; resume is
//! Admin, never MCP, and refused for a Lead-confined caller by
//! `thegn_core::lead_confine`: a Lead can stop automations, never restart them.

use std::time::{Duration, Instant};

use super::{JsonResult, decode, encode};
use crate::daemon::pipeline_retry::{HaltRelaunch, relaunch_halted};
use crate::daemon::service::DaemonService;
use thegn_svc::control::ControlResult;

/// The (empty) request body of `automations.pause`.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PauseRequest {}

/// The request body of `automations.resume`.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ResumeRequest {
    /// Also relaunch the lanes `automations.halt` abandoned.
    #[serde(default)]
    relaunch: bool,
}

/// The reply of both verbs: the flag as it now stands and, for a resume with
/// `relaunch`, what became of each halted row.
#[derive(Debug, Default, serde::Serialize)]
struct PauseReply {
    paused: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    relaunched: Vec<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    skipped: Vec<SkippedRow>,
}

/// A halted row that was not relaunched.
#[derive(Debug, serde::Serialize)]
struct SkippedRow {
    id: i64,
    reason: String,
}

/// The most halted rows one resume considers.
const RELAUNCH_LIMIT: usize = 512; // mechanism: one-reply bound
/// When a resume stops starting relaunches. The client gives up after 300 s;
/// the reply must land first. Rows not reached stay halted.
const RELAUNCH_BUDGET: Duration = Duration::from_secs(200); // mechanism: below the client deadline
const OUT_OF_TIME: &str = "not reached in time; run `thegn lead resume --relaunch` again";

/// Set the pause flag to `paused`.
async fn set(svc: &DaemonService, paused: bool) -> ControlResult<()> {
    svc.with_db(move |db| thegn_core::automation_control::set_paused(db, paused))
        .await?;
    tracing::info!(
        target: "thegn::automation",
        paused,
        "automation pause flag set"
    );
    Ok(())
}

/// Answer `automations.pause`.
pub(crate) async fn pause(svc: &DaemonService, req: serde_json::Value) -> JsonResult {
    let PauseRequest {} = decode(req)?;
    set(svc, true).await?;
    encode(&PauseReply {
        paused: true,
        ..Default::default()
    })
}

/// Answer `automations.resume` (Admin; the transport refuses a Lead).
pub(crate) async fn resume(svc: &DaemonService, req: serde_json::Value) -> JsonResult {
    let ResumeRequest { relaunch } = decode(req)?;
    // The flag first: a relaunch while paused is refused.
    set(svc, false).await?;
    let mut reply = PauseReply::default();
    if relaunch {
        relaunch_halted_rows(svc, RELAUNCH_BUDGET, &mut reply).await?;
    }
    encode(&reply)
}

/// Relaunch the halted rows one at a time, oldest first.
async fn relaunch_halted_rows(
    svc: &DaemonService,
    budget: Duration,
    reply: &mut PauseReply,
) -> ControlResult<()> {
    let started = Instant::now();
    let rows = svc
        .with_db(|db| db.halted_dispatches(RELAUNCH_LIMIT))
        .await?;
    for row in rows {
        let id = row.id;
        let outcome = if started.elapsed() >= budget {
            HaltRelaunch::Skipped(OUT_OF_TIME.into())
        } else {
            // One row's database error must not hide what already relaunched.
            relaunch_halted(svc, row)
                .await
                .unwrap_or_else(|e| HaltRelaunch::Skipped(format!("relaunch failed: {e:#}")))
        };
        match outcome {
            HaltRelaunch::Relaunched => reply.relaunched.push(id),
            HaltRelaunch::Skipped(reason) => reply.skipped.push(SkippedRow { id, reason }),
        }
    }
    svc.views.poke(&thegn_core::view::TopicId::Pipeline);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::session::IdleTransition;
    use crate::daemon::tombstone::{MAX_TOMBSTONES, TOMBSTONE_TTL_MS};
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};
    use thegn_core::{db::Db, graveyard::Graveyard};
    use thegn_svc::control::ControlError;
    use tokio::sync::{broadcast, mpsc};

    fn service() -> (DaemonService, tempfile::TempDir) {
        let profile = tempfile::Builder::new()
            .prefix("lead-automations-pause-")
            .tempdir()
            .expect("private profile tempdir");
        let (events, _rx) = broadcast::channel(16);
        let (idle_tx, _idle_rx) = mpsc::unbounded_channel::<IdleTransition>();
        let svc = DaemonService {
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
            config: Arc::new(thegn_core::config::Config::default()),
            profile_root: profile.path().to_path_buf(),
            endpoint: std::sync::RwLock::new("/tmp/test.sock".into()),
            workers: Default::default(),
            shares: Default::default(),
        };
        (svc, profile)
    }

    async fn flag(svc: &DaemonService) -> bool {
        svc.with_db(|db| Ok(thegn_core::automation_control::paused(db)))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn pause_and_resume_round_trip_the_durable_flag() {
        let (svc, _profile) = service();
        assert!(!flag(&svc).await);
        assert_eq!(
            pause(&svc, json!({})).await.unwrap(),
            json!({"paused": true})
        );
        assert!(flag(&svc).await);
        // Idempotent.
        assert_eq!(
            pause(&svc, json!({})).await.unwrap(),
            json!({"paused": true})
        );
        assert!(flag(&svc).await);
        assert_eq!(
            resume(&svc, json!({})).await.unwrap(),
            json!({"paused": false})
        );
        assert!(!flag(&svc).await);
        assert_eq!(
            resume(&svc, json!({})).await.unwrap(),
            json!({"paused": false})
        );
        assert!(!flag(&svc).await);
    }

    #[tokio::test]
    async fn unknown_fields_are_refused_and_leave_the_flag_alone() {
        let (svc, _profile) = service();
        assert!(matches!(
            pause(&svc, json!({"rule": "x"})).await,
            Err(ControlError::InvalidArgument(_))
        ));
        assert!(!flag(&svc).await);
        pause(&svc, json!({})).await.unwrap();
        assert!(matches!(
            resume(&svc, json!({"force": true})).await,
            Err(ControlError::InvalidArgument(_))
        ));
        assert!(flag(&svc).await, "a refused resume must not clear the flag");
    }

    #[tokio::test]
    async fn resume_rejects_unknown_fields_but_accepts_relaunch() {
        let (svc, _profile) = service();
        pause(&svc, json!({})).await.unwrap();
        assert!(resume(&svc, json!({"relaunch": "yes"})).await.is_err());
        assert!(resume(&svc, json!({"relaunched": true})).await.is_err());
        assert!(flag(&svc).await);
        // Nothing halted: the reply keeps its old shape.
        assert_eq!(
            resume(&svc, json!({"relaunch": true})).await.unwrap(),
            json!({"paused": false})
        );
        assert!(!flag(&svc).await);
    }

    /// `automations.pause` is Lead-callable over MCP; it gains no argument.
    #[tokio::test]
    async fn pause_still_rejects_relaunch() {
        let (svc, _profile) = service();
        assert!(matches!(
            pause(&svc, json!({"relaunch": true})).await,
            Err(ControlError::InvalidArgument(_))
        ));
        assert!(!flag(&svc).await);
    }

    #[tokio::test]
    async fn resume_reports_halted_rows_only_when_asked_to_relaunch() {
        use thegn_core::issue::{AgentDispatchStatus, NewDispatch};
        use thegn_core::store::NotificationStore;
        let (svc, _profile) = service();
        let id = svc
            .with_db(|db| {
                let id = db.put_agent_dispatch(NewDispatch {
                    session_id: Some("s1"),
                    ..NewDispatch::new("linear:THE-4052", "/wt/4052", "claude")
                })?;
                db.update_dispatch_status(id, AgentDispatchStatus::Running)?;
                let run = db.dispatch_run_ref(id)?.expect("run");
                db.halt_abandon_run(&run, AgentDispatchStatus::Running)?;
                Ok(id)
            })
            .await
            .unwrap();
        assert_eq!(
            resume(&svc, json!({})).await.unwrap(),
            json!({"paused": false})
        );
        assert_eq!(
            resume(&svc, json!({"relaunch": true})).await.unwrap(),
            json!({"paused": false, "skipped": [{"id": id, "reason": "no stage"}]})
        );
        // Out of time: the row is reported and stays halted.
        let mut reply = PauseReply::default();
        relaunch_halted_rows(&svc, Duration::ZERO, &mut reply)
            .await
            .unwrap();
        assert_eq!(reply.skipped[0].reason, OUT_OF_TIME);
        let halted = svc.with_db(|db| db.halted_dispatches(10)).await.unwrap();
        assert_eq!(halted.len(), 1);
    }
}
