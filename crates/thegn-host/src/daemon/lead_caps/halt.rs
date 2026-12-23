//! `automations.halt` (b155 6f): the operator's kill switch. Sets the pause
//! flag, kills every live session carrying an automation origin or opened by
//! a Lead-confined caller (unless `keep_sessions`), cancels in-flight
//! executor validations, and reports what it stopped. Admin scope, HTTP + CLI
//! only; `thegn_core::lead_confine` refuses it for a Lead.
//!
//! Kills go through the daemon's own `kill` (a `SessionMsg::Kill` to the
//! session actor), so every child is reaped by its actor as on any other
//! kill. The Lead tab itself is the owner's session (no automation origin, no
//! Lead opener) and stays open.
//!
//! Before a kill, the session's active roster rows move to `abandoned` with a
//! resumable marker (`thegn_core::db::HALTED_NOTE`). The exit
//! observer skips terminal rows, so a killed lane is not parked
//! `waiting_human` and its issue stays free; `thegn lead resume --relaunch`
//! revives marked rows.
//!
//! A headless Lead turn (`lead.wake`'s single-flight runner) is cancelled
//! through `lead::wake::cancel_headless_turns`. A turn in another process
//! (the UI) watches the pause flag itself.

use std::collections::{BTreeSet, HashMap};

use super::{JsonResult, decode, encode};
use crate::daemon::service::DaemonService;
use thegn_core::automation_control::HaltRequest;
use thegn_core::db::{Db, HALT_KILL_FAILED_NOTE};
use thegn_core::store::NotificationStore;
use thegn_svc::control::{ControlApi, ControlError};

/// The reply's note when a headless Lead turn was cancelled.
const HEADLESS_CANCELLED: &str = "a running headless Lead turn was cancelled";
/// The reply's note when the daemon ran no headless Lead turn.
const HEADLESS_IDLE: &str = "no headless Lead turn was running";

fn headless_note(cancelled: usize) -> &'static str {
    if cancelled > 0 {
        HEADLESS_CANCELLED
    } else {
        HEADLESS_IDLE
    }
}

/// The reply of `automations.halt`.
#[derive(Debug, PartialEq, Eq, serde::Serialize)]
struct HaltReply {
    paused: bool,
    /// Session ids killed, sorted.
    killed: Vec<String>,
    /// Roster rows abandoned with the resumable marker.
    rows_abandoned: usize,
    /// In-flight executor validations cancelled.
    validations_cancelled: usize,
    /// Sessions skipped because of `keep_sessions`.
    kept_sessions: bool,
    /// Headless Lead turns cancelled in the daemon (0 or 1).
    headless_turns_cancelled: usize,
    headless_lead_turn: &'static str,
    /// The dispatch roster could not be read, so live automation lanes with
    /// no in-memory origin may have been missed. Omitted when false.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    lanes_unreadable: bool,
    /// Some killed lanes could not be recorded as halted, so the exit
    /// observer may park them. Omitted when false.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    rows_unrecorded: bool,
}

/// One live session as the kill switch sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LiveSession {
    pub id: String,
    /// Opened by a Lead-confined `sessions.open` (`SessionEntry::lead_opener`).
    pub lead_opened: bool,
}

/// Which live sessions halt kills: those with an automation origin, those a
/// Lead opened, and those running an active automation lane on the dispatch
/// roster (covers lanes the in-memory origin map lost: a transport-retry
/// relaunch or a daemon restart). Pure; sorted and de-duplicated. An origin
/// or lane with no live session (it already exited) is not a target.
pub(crate) fn halt_targets(
    live: &[LiveSession],
    origins: &BTreeSet<String>,
    lane_sessions: &BTreeSet<String>,
) -> Vec<String> {
    live.iter()
        .filter(|s| s.lead_opened || origins.contains(&s.id) || lane_sessions.contains(&s.id))
        .map(|s| s.id.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// `targets` plus every live session opened under one of them: killing a
/// session closes the sessions it opened, so their rows are halted too.
/// `parents` is `(id, parent)` for each live session. Pure.
fn with_descendants(targets: &[String], parents: &[(String, Option<String>)]) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = targets.iter().cloned().collect();
    loop {
        let before = out.len();
        for (id, parent) in parents {
            if parent.as_ref().is_some_and(|parent| out.contains(parent)) {
                out.insert(id.clone());
            }
        }
        if out.len() == before {
            return out;
        }
    }
}

/// Abandon every active row whose session is about to be killed, first
/// persisting the launch-assigned native id: the exit observer, which
/// normally records it, returns early on a terminal row, and exact resume
/// needs it. Returns the abandoned rows by session and whether any row could
/// not be recorded; one bad row never stops the others.
fn abandon_rows(
    db: &Db,
    sessions: &BTreeSet<String>,
    natives: &HashMap<String, String>,
) -> anyhow::Result<(HashMap<String, Vec<i64>>, bool)> {
    let mut abandoned: HashMap<String, Vec<i64>> = HashMap::new();
    let mut unrecorded = false;
    for row in db.list_dispatches()? {
        let Some(session) = row.session_id.filter(|sid| sessions.contains(sid)) else {
            continue;
        };
        if !row.status.is_active() {
            continue;
        }
        let outcome = (|| {
            // A run that moved to another session is not the one being killed.
            let Some(run) = db
                .dispatch_run_ref(row.id)?
                .filter(|run| run.session_id == session)
            else {
                return Ok(false);
            };
            if let Some(native) = natives.get(&session) {
                db.set_dispatch_native_session(&run, native)?;
            }
            db.halt_abandon_run(&run, row.status)
        })();
        match outcome {
            Ok(true) => abandoned.entry(session).or_default().push(row.id),
            // A newer verdict won; it stands.
            Ok(false) => {}
            Err(error) => {
                unrecorded = true;
                tracing::warn!(
                    target: "thegn::automation",
                    row = row.id,
                    error = %format!("{error:#}"),
                    "automations.halt could not record a halted lane"
                );
            }
        }
    }
    Ok((abandoned, unrecorded))
}

/// Answer `automations.halt` (`{keep_sessions}`).
pub(crate) async fn halt(svc: &DaemonService, req: serde_json::Value) -> JsonResult {
    let HaltRequest { keep_sessions } = decode(req)?;
    // The flag first: from here on the runtime, executor and approval
    // effects refuse, so nothing new starts while we kill. A failed write
    // still lets the kill run (the operator asked to stop things), then the
    // error is returned.
    let paused = svc
        .with_db(|db| thegn_core::automation_control::set_paused(db, true))
        .await;

    let mut killed = Vec::new();
    let mut lanes_unreadable = false;
    let mut rows_abandoned = 0;
    let mut rows_unrecorded = false;
    if !keep_sessions {
        // Automation lanes from the roster: the origin map is in-memory
        // only. No status filter: a Lead can `dispatches.set_status` a row
        // to done while its worker still runs, and `halt_targets` keeps only
        // sessions that are live. A read error never skips the kill.
        let lane_sessions = match svc
            .with_db(|db| {
                let mut out = BTreeSet::new();
                for row in db.list_dispatches()? {
                    if let Some(sid) = row.session_id.clone()
                        && db.dispatch_automation(row.id)?.1.is_some()
                    {
                        out.insert(sid);
                    }
                }
                Ok(out)
            })
            .await
        {
            Ok(set) => set,
            Err(error) => {
                tracing::warn!(
                    target: "thegn::automation",
                    %error,
                    "automations.halt could not read the dispatch roster; killing by origin only"
                );
                lanes_unreadable = true;
                BTreeSet::new()
            }
        };
        let (live, parents): (Vec<LiveSession>, Vec<_>) = svc
            .sessions
            .lock()
            .await
            .iter()
            .map(|(id, entry)| {
                (
                    LiveSession {
                        id: id.clone(),
                        lead_opened: entry.lead_opener.is_some(),
                    },
                    (id.clone(), entry.meta.parent_session.clone()),
                )
            })
            .unzip();
        let origins = crate::automation_runtime::origin_session_ids();
        let targets = halt_targets(&live, &origins, &lane_sessions);

        // Abandon before killing: in the other order the exit observer races
        // this write and parks the row. A database error never skips the kill.
        let sessions = with_descendants(&targets, &parents);
        let natives: HashMap<String, String> = {
            let ids = svc.native_ids.lock().unwrap_or_else(|p| p.into_inner());
            sessions
                .iter()
                .filter_map(|sid| Some((sid.clone(), ids.get(sid)?.clone())))
                .collect()
        };
        let abandoned = match svc
            .with_db(move |db| abandon_rows(db, &sessions, &natives))
            .await
        {
            Ok((rows, unrecorded)) => {
                rows_unrecorded = unrecorded;
                rows
            }
            Err(error) => {
                tracing::warn!(
                    target: "thegn::automation",
                    %error,
                    "automations.halt could not record the halted lanes; killing them anyway"
                );
                rows_unrecorded = true;
                HashMap::new()
            }
        };
        rows_abandoned = abandoned.values().map(Vec::len).sum();
        if rows_abandoned > 0 {
            svc.views.poke(&thegn_core::view::TopicId::Pipeline);
        }

        for id in targets {
            match ControlApi::kill(svc, &id).await {
                Ok(()) => killed.push(id),
                // Exited between the snapshot and the kill: nothing to stop.
                Err(ControlError::NotFound(_)) => {}
                Err(error) => {
                    tracing::warn!(
                        target: "thegn::automation",
                        session = %id,
                        %error,
                        "automations.halt could not kill a session"
                    );
                    spend_markers(svc, abandoned.get(&id).cloned().unwrap_or_default()).await;
                }
            }
        }
    }
    let validations_cancelled = crate::daemon::stage_executor::cancel_all();
    let headless_turns_cancelled = crate::lead::wake::cancel_headless_turns();

    tracing::warn!(
        target: "thegn::automation",
        killed = killed.len(),
        rows_abandoned,
        headless_turns_cancelled,
        validations_cancelled,
        keep_sessions,
        "automations halted"
    );
    paused?;
    encode(&HaltReply {
        paused: true,
        killed,
        rows_abandoned,
        validations_cancelled,
        kept_sessions: keep_sessions,
        headless_turns_cancelled,
        headless_lead_turn: headless_note(headless_turns_cancelled),
        lanes_unreadable,
        rows_unrecorded,
    })
}

/// Make rows non-resumable because their worker survived the kill: a relaunch
/// would run a second one beside it.
async fn spend_markers(svc: &DaemonService, rows: Vec<i64>) {
    if rows.is_empty() {
        return;
    }
    let noted = svc
        .with_db(move |db| {
            for row in rows {
                db.append_dispatch_note(row, HALT_KILL_FAILED_NOTE)?;
            }
            Ok(())
        })
        .await;
    if let Err(error) = noted {
        tracing::warn!(
            target: "thegn::automation",
            %error,
            "automations.halt could not mark a surviving lane as not resumable"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live(id: &str, lead_opened: bool) -> LiveSession {
        LiveSession {
            id: id.into(),
            lead_opened,
        }
    }

    #[test]
    fn halt_targets_are_automation_origins_and_lead_opened_live_sessions() {
        let sessions = [
            live("user-shell", false),
            live("lead-tab", false),
            live("auto-1", false),
            live("lead-worker", true),
            live("auto-and-lead", true),
            live("relaunched-lane", false),
            live("lane-and-origin", false),
        ];
        let origins: BTreeSet<String> =
            ["auto-1", "auto-and-lead", "lane-and-origin", "gone-already"]
                .into_iter()
                .map(String::from)
                .collect();
        let lanes: BTreeSet<String> = ["relaunched-lane", "lane-and-origin", "lane-exited"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            halt_targets(&sessions, &origins, &lanes),
            vec![
                "auto-1",
                "auto-and-lead",
                "lane-and-origin",
                "lead-worker",
                "relaunched-lane"
            ]
        );
    }

    #[test]
    fn halt_targets_empty_inputs_kill_nothing() {
        let none = BTreeSet::new();
        assert!(halt_targets(&[], &none, &none).is_empty());
        assert!(halt_targets(&[live("user", false)], &none, &none).is_empty());
        let origins: BTreeSet<String> = ["dead".to_string()].into();
        assert!(halt_targets(&[], &origins, &none).is_empty());
        let lanes: BTreeSet<String> = ["dead-lane".to_string()].into();
        assert!(halt_targets(&[], &none, &lanes).is_empty());
        assert!(halt_targets(&[live("user", false)], &none, &lanes).is_empty());
        // Only in the lane set: still a target.
        assert_eq!(
            halt_targets(&[live("dead-lane", false)], &none, &lanes),
            vec!["dead-lane"]
        );
    }

    #[test]
    fn halt_reply_shape() {
        let reply = encode(&HaltReply {
            paused: true,
            killed: vec!["a".into()],
            rows_abandoned: 3,
            validations_cancelled: 2,
            kept_sessions: false,
            headless_turns_cancelled: 1,
            headless_lead_turn: headless_note(1),
            lanes_unreadable: false,
            rows_unrecorded: false,
        })
        .unwrap();
        assert!(reply.get("lanes_unreadable").is_none());
        assert!(reply.get("rows_unrecorded").is_none());
        assert_eq!(reply["rows_abandoned"], 3);
        assert_eq!(reply["headless_turns_cancelled"], 1);
        assert_eq!(reply["paused"], true);
        assert_eq!(reply["killed"], serde_json::json!(["a"]));
        assert_eq!(reply["validations_cancelled"], 2);
        assert_eq!(
            reply["headless_lead_turn"],
            "a running headless Lead turn was cancelled"
        );
        assert_eq!(headless_note(0), "no headless Lead turn was running");
    }

    #[test]
    fn halt_rejects_unknown_fields() {
        assert!(decode::<HaltRequest>(serde_json::json!({"keep": true})).is_err());
        let req: HaltRequest = decode(serde_json::json!({"keep_sessions": true})).unwrap();
        assert!(req.keep_sessions);
    }

    #[test]
    fn descendants_of_a_target_are_halted_with_it() {
        let parents = [
            ("grandchild", Some("child")),
            ("child", Some("lane")),
            ("lane", None),
            ("user", None),
            ("user-child", Some("user")),
        ]
        .map(|(id, parent)| (id.to_string(), parent.map(str::to_string)));
        assert_eq!(
            with_descendants(&["lane".to_string()], &parents),
            ["child", "grandchild", "lane"].map(String::from).into()
        );
    }

    /// The whole path: halt a live automation lane, let its killed worker
    /// exit, resume. The issue must be free and the lane resumable by its
    /// native id. One test drives the process-wide registries (validations,
    /// the headless turn), under the lock their other tests take.
    #[cfg(unix)]
    #[test]
    fn halt_then_resume_leaves_no_active_issue_row() {
        use crate::daemon::pipeline_retry::tests::{bury, running_row, test_service};
        use crate::daemon::session::SessionMsg;
        use thegn_core::issue::AgentDispatchStatus as St;

        const SESSION: &str = "halt-lane-4052";
        const ISSUE: &str = "linear:THE-4052";
        let _registry = crate::daemon::stage_executor::registry_test_lock();
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let (svc, _profile) = test_service(thegn_core::config::Config::default());
            let row = running_row(&svc, ISSUE, "claude");
            {
                let db = svc.db.lock().unwrap();
                db.stamp_dispatch_run(row, SESSION, "a.md").unwrap();
                db.set_dispatch_automation(row, "review", "nightly")
                    .unwrap();
            }
            svc.native_ids
                .lock()
                .unwrap()
                .insert(SESSION.into(), "0c1f-uuid".into());
            let (msg_tx, mut msg_rx) = tokio::sync::mpsc::channel(4);
            svc.sessions.lock().await.insert(
                SESSION.into(),
                crate::daemon::service::tests::shutdown_test_entry(msg_tx),
            );

            // Pausing without killing abandons nothing.
            halt(&svc, serde_json::json!({"keep_sessions": true}))
                .await
                .unwrap();
            assert!(msg_rx.try_recv().is_err());
            assert_eq!(
                svc.db
                    .lock()
                    .unwrap()
                    .get_dispatch(row)
                    .unwrap()
                    .unwrap()
                    .status,
                St::Running
            );

            let turn = crate::lead::wake::tests::spawn_registered_turn();
            let started = std::time::Instant::now();
            let reply = halt(&svc, serde_json::json!({})).await.unwrap();
            assert_eq!(reply["killed"], serde_json::json!([SESSION]));
            assert_eq!(reply["rows_abandoned"], 1);
            assert_eq!(reply["headless_turns_cancelled"], 1);
            let ended = turn.join().unwrap().unwrap_err();
            assert!(ended.starts_with("interrupted"), "{ended}");
            assert!(started.elapsed() < std::time::Duration::from_secs(2));
            assert!(matches!(msg_rx.try_recv(), Ok(SessionMsg::Kill)));

            // The killed worker's exit reaches the observer.
            svc.sessions.lock().await.remove(SESSION);
            bury(&svc, SESSION, b"", Some(137)).await;
            crate::daemon::pipeline_retry::handle_exit(&svc, SESSION, Some(137), None)
                .await
                .unwrap();
            super::super::automations_pause::resume(&svc, serde_json::json!({}))
                .await
                .unwrap();

            let db = svc.db.lock().unwrap();
            let after = db.get_dispatch(row).unwrap().unwrap();
            assert_eq!(after.status, St::Abandoned, "not parked by its exit");
            assert!(!after.status.holds_slot());
            crate::cmd::session_track::refuse_active_issue(&db, ISSUE, 64, false)
                .expect("the issue is free after halt and resume");
            assert_eq!(db.halted_dispatches(10).unwrap().len(), 1);
            let run = db.dispatch_run_ref(row).unwrap().unwrap();
            assert_eq!(
                db.dispatch_native_session(&run).unwrap().as_deref(),
                Some("0c1f-uuid")
            );
        });
    }
}
