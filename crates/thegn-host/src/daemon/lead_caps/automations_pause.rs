//! The automation kill switch: `automations.pause` / `automations.resume`
//! (THE-2197).
//!
//! Both verbs flip the durable `ui_state` flag in
//! [`thegn_core::automation_control`]; the runtime reads it per event before
//! admission, so a paused event is audited as `paused` and nothing executes.
//! Neither takes an argument (the MCP spec has none, so the request struct
//! denies unknown fields). Pause is Write and a Lead may call it; resume is
//! Admin, never MCP, and refused for a Lead-confined caller by
//! `thegn_core::lead_confine`: a Lead can stop automations, never restart them.

use super::{JsonResult, decode, encode};
use crate::daemon::service::DaemonService;

/// Set the pause flag to `paused` and reply with it.
async fn set(svc: &DaemonService, req: serde_json::Value, paused: bool) -> JsonResult {
    let thegn_core::automation_control::AutomationsPauseRequest {} = decode(req)?;
    svc.with_db(move |db| thegn_core::automation_control::set_paused(db, paused))
        .await?;
    // A streamed `lead` view shows the flag; do not leave it to the slow timer.
    svc.views.poke(&thegn_core::view::TopicId::Lead);
    tracing::info!(
        target: "thegn::automation",
        paused,
        "automation pause flag set"
    );
    encode(&thegn_core::automation_control::AutomationsPauseReply { paused })
}

/// Answer `automations.pause`.
pub(crate) async fn pause(svc: &DaemonService, req: serde_json::Value) -> JsonResult {
    set(svc, req, true).await
}

/// Answer `automations.resume` (Admin; the transport refuses a Lead).
pub(crate) async fn resume(svc: &DaemonService, req: serde_json::Value) -> JsonResult {
    set(svc, req, false).await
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
            lifecycle: Default::default(),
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

    /// Wait for the streamed `lead` body (not a one-shot build) to show `want`.
    /// The bound is well under the topic's 15 s refresh timer.
    async fn streamed_flag_becomes(svc: &DaemonService, want: bool) {
        let topic = thegn_core::view::TopicId::Lead;
        let wait = async {
            loop {
                if let Ok(reply) = svc.views.get(&topic).await
                    && reply.incarnation != 0
                    && reply.body["paused"] == json!(want)
                {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(6), wait)
            .await
            .unwrap_or_else(|_| panic!("the streamed lead view never showed paused={want}"));
    }

    #[tokio::test]
    async fn a_streamed_lead_view_follows_every_flag_write() {
        let state = crate::testenv::IsolatedState::new();
        let svc = DaemonService::new_in_process(crate::daemon::in_process::InProcessSeed {
            config: Arc::new(thegn_core::config::Config::default()),
            db: Arc::new(Mutex::new(Db::open_memory().expect("db"))),
            socket: state.root().join("ctl").join("c.sock"),
            profile_root: state.root().join("profile"),
        });
        let sub = svc.views.connect();
        sub.control.subscribe(&[thegn_core::view::TopicId::Lead]);
        streamed_flag_becomes(&svc, false).await;

        crate::daemon::lead_caps::halt::halt(&svc, json!({"keep_sessions": true}))
            .await
            .unwrap();
        streamed_flag_becomes(&svc, true).await;
        resume(&svc, json!({})).await.unwrap();
        streamed_flag_becomes(&svc, false).await;
        pause(&svc, json!({})).await.unwrap();
        streamed_flag_becomes(&svc, true).await;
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
}
