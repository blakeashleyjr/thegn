use super::*;

/// THE-121: `session open --stage` is headless, so it never reaches the
/// compositor's PTY drain. The daemon event observer must stamp both a clean
/// and a failed headless process exit, with duplicate observers remaining
/// harmless.
#[tokio::test]
async fn daemon_session_exit_stamps_a_headless_dispatch_once() {
    use crate::daemon::pipeline_retry;
    use thegn_core::issue::{AgentDispatchStatus as St, NewDispatch};
    use thegn_core::store::NotificationStore;

    let (svc, rx) = service(0);
    let (row_id, failed_row_id) = {
        let db = svc.db.lock().unwrap();
        let id = db
            .put_agent_dispatch(NewDispatch {
                session_id: Some("s-headless"),
                stage: Some("code"),
                ..NewDispatch::new("linear:THE-121", "/wt/121", "claude")
            })
            .unwrap();
        db.update_dispatch_status(id, St::Running).unwrap();
        let failed = db
            .put_agent_dispatch(NewDispatch {
                session_id: Some("s-headless-failed"),
                stage: Some("code"),
                ..NewDispatch::new("linear:THE-121", "/wt/122", "claude")
            })
            .unwrap();
        db.update_dispatch_status(failed, St::Running).unwrap();
        (id, failed)
    };
    let svc = Arc::new(svc);
    pipeline_retry::spawn(svc.clone(), rx);
    svc.emit(EventFrame::SessionExit {
        session: "s-headless".into(),
        code: Some(0),
    });
    svc.emit(EventFrame::SessionExit {
        session: "s-headless-failed".into(),
        code: Some(9),
    });

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    let (first, failed) = loop {
        let (row, failed) = {
            let db = svc.db.lock().unwrap();
            (
                db.get_dispatch(row_id).unwrap().unwrap(),
                db.get_dispatch(failed_row_id).unwrap().unwrap(),
            )
        };
        if row.exited_at_ms.is_some() && failed.exited_at_ms.is_some() {
            break (row, failed);
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "exit was not stamped"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    };
    assert_eq!(first.exit_code, Some(0));
    assert_eq!(first.status, St::Running, "exit is not a verdict");
    assert_eq!(failed.exit_code, Some(9));
    assert_eq!(failed.status, St::Running, "exit is not a verdict");

    // Model the adopted-pane observer seeing the same event after the
    // daemon observer. The first observation is the durable exit fact.
    {
        let db = svc.db.lock().unwrap();
        let run = db.dispatch_run_ref(row_id).unwrap().unwrap();
        assert_eq!(
            db.stamp_dispatch_exit(&run, Some(9)).unwrap(),
            thegn_core::issue::ExitStamp::AlreadyStamped
        );
    }
    let repeated = svc
        .db
        .lock()
        .unwrap()
        .get_dispatch(row_id)
        .unwrap()
        .unwrap();
    assert_eq!(repeated.exit_code, Some(0));
    assert_eq!(repeated.exited_at_ms, first.exited_at_ms);
}

/// The exit observer's contract (THE-86), driven as a stub: a synthetic
/// nonzero exit on a headless row's session. It ignores the terminal screen
/// and parks because the session event has no typed exit category.
#[tokio::test]
async fn transport_retry_observer_stamps_waiting_human_and_note_never_terminal() {
    use crate::daemon::pipeline_retry;
    use thegn_core::control_wire::EventFrame;
    use thegn_core::issue::{AgentDispatchStatus as St, NewDispatch};
    use thegn_core::store::NotificationStore;

    let (svc, _rx) = service(0);
    // A headless pipeline row mid-flight, run by session "s-retry".
    let row_id = {
        let db = svc.db.lock().unwrap();
        let id = db
            .put_agent_dispatch(NewDispatch {
                session_id: Some("s-retry"),
                stage: Some("code"),
                ..NewDispatch::new("linear:THE-86", "/wt/86", "aider")
            })
            .unwrap();
        // Mid-flight means running: a queued row cannot be parked (THE-242).
        db.update_dispatch_status(id, thegn_core::issue::AgentDispatchStatus::Running)
            .unwrap();
        id
    };

    // The corpse has transport-looking output, but the screen is untrusted
    // and nobody was attached. The stamps and human-review park are pinned.
    let tomb = crate::daemon::tombstone::Tombstone {
        attached: 0,
        final_screen: EventFrame::PaneSnapshot {
            session: "s-retry".into(),
            seq: 0,
            cols: 80,
            rows: 24,
            bytes: b"Connection error. SDK retry budget exhausted".to_vec(),
        },
        ..crate::daemon::tombstone::tests::tomb("s-retry", Some(1))
    };
    svc.tombs
        .lock()
        .await
        .insert("s-retry".into(), tomb, now_ms());

    // A limit-looking screen is ignored; absent typed evidence parks.
    let tomb = crate::daemon::tombstone::Tombstone {
        final_screen: EventFrame::PaneSnapshot {
            session: "s-retry".into(),
            seq: 0,
            cols: 80,
            rows: 24,
            bytes: b"You have hit your weekly limit".to_vec(),
        },
        ..crate::daemon::tombstone::tests::tomb("s-limit", Some(1))
    };
    let limit_row = {
        let db = svc.db.lock().unwrap();
        let id = db
            .put_agent_dispatch(NewDispatch {
                session_id: Some("s-limit"),
                stage: Some("code"),
                ..NewDispatch::new("linear:THE-86", "/wt/86", "aider")
            })
            .unwrap();
        db.update_dispatch_status(id, thegn_core::issue::AgentDispatchStatus::Running)
            .unwrap();
        id
    };
    svc.tombs
        .lock()
        .await
        .insert("s-limit".into(), tomb, now_ms());

    // Drive both synthetic exits through the observer's real path.
    pipeline_retry::handle_exit(&svc, "s-retry", Some(1), None)
        .await
        .expect("transport exit handled");
    pipeline_retry::handle_exit(&svc, "s-limit", Some(1), None)
        .await
        .expect("limit exit handled");

    let (row, limit) = {
        let db = svc.db.lock().unwrap();
        (
            db.get_dispatch(row_id).unwrap().unwrap(),
            db.get_dispatch(limit_row).unwrap().unwrap(),
        )
    };
    assert_eq!(row.status, St::WaitingHuman);
    assert!(row.note.is_some(), "the attempt note is the durable ledger");
    assert_ne!(row.status, St::Done, "the observer never finishes a row");
    assert_ne!(row.status, St::Failed, "the observer never fails a row");
    assert_eq!(limit.status, St::WaitingHuman);
    assert!(
        limit
            .note
            .as_deref()
            .unwrap_or_default()
            .contains("final screen is untrusted")
    );
}

/// A concurrent human verdict wins after unknown exit evidence parks
/// the row; the observer does not launch or overwrite the verdict.
#[tokio::test]
async fn unknown_exit_preserves_a_row_closed_concurrently_after_park() {
    use crate::daemon::pipeline_retry;
    use thegn_core::control_wire::EventFrame;
    use thegn_core::issue::{AgentDispatchStatus as St, NewDispatch};
    use thegn_core::store::NotificationStore;

    let mut cfg = thegn_core::config::Config::default();
    cfg.pipeline.transport_retry.backoff_ms = 150;
    let (svc, _rx) = service_with_config(0, cfg);
    // A screen hint is not consulted and cannot reach an automatic retry.
    let row_id = {
        let db = svc.db.lock().unwrap();
        let id = db
            .put_agent_dispatch(NewDispatch {
                session_id: Some("s-race"),
                stage: Some("code"),
                ..NewDispatch::new("linear:THE-86", "/wt/86", "claude")
            })
            .unwrap();
        // A queued row cannot be parked (THE-242): the exiting run was running.
        db.update_dispatch_status(id, thegn_core::issue::AgentDispatchStatus::Running)
            .unwrap();
        id
    };
    let tomb = crate::daemon::tombstone::Tombstone {
        attached: 0,
        final_screen: EventFrame::PaneSnapshot {
            session: "s-race".into(),
            seq: 0,
            cols: 80,
            rows: 24,
            bytes: b"Connection error. SDK retry budget exhausted".to_vec(),
        },
        ..crate::daemon::tombstone::tests::tomb("s-race", Some(1))
    };
    svc.tombs
        .lock()
        .await
        .insert("s-race".into(), tomb, now_ms());

    // The concurrent verdict wins as soon as the observer parks the row.
    let flipper = {
        let db_handle = svc.db.clone();
        tokio::spawn(async move {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                {
                    let db = db_handle.lock().unwrap();
                    if db.get_dispatch(row_id).unwrap().unwrap().status == St::WaitingHuman {
                        db.update_dispatch_status(row_id, St::Done).unwrap();
                        break;
                    }
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "the observer never parked the row"
                );
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
    };

    pipeline_retry::handle_exit(&svc, "s-race", Some(1), None)
        .await
        .expect("transport exit handled");
    flipper.await.unwrap();

    let row = {
        let db = svc.db.lock().unwrap();
        db.get_dispatch(row_id).unwrap().unwrap()
    };
    assert_eq!(row.status, St::Done, "the Lead's verdict must survive");
    assert_eq!(
        svc.db
            .lock()
            .unwrap()
            .dispatch_retry_attempt(row_id)
            .unwrap(),
        Some(0),
        "missing typed evidence did not spend a durable attempt"
    );
    let note = row.note.unwrap_or_default();
    assert!(note.contains("final screen is untrusted"), "{note}");
    assert!(!note.contains("relaunch failed"), "{note}");
}

fn transport_tomb(session: &str) -> crate::daemon::tombstone::Tombstone {
    use thegn_core::control_wire::EventFrame;
    crate::daemon::tombstone::Tombstone {
        attached: 0,
        final_screen: EventFrame::PaneSnapshot {
            session: session.into(),
            seq: 0,
            cols: 80,
            rows: 24,
            bytes: b"Connection error. SDK retry budget exhausted".to_vec(),
        },
        ..crate::daemon::tombstone::tests::tomb(session, Some(1))
    }
}

async fn wait_parked(svc: &DaemonService, ids: &[i64]) {
    use thegn_core::issue::AgentDispatchStatus as St;
    use thegn_core::store::NotificationStore;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let all = {
            let db = svc.db.lock().unwrap();
            ids.iter()
                .all(|id| db.get_dispatch(*id).unwrap().unwrap().status == St::WaitingHuman)
        };
        if all {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "rows were not parked"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// THE-265: the native id assigned at launch is made durable by the exit
/// observer, fenced to the run that owned the session; an id for a session
/// the row no longer carries is never recorded.
#[tokio::test]
async fn exit_observer_records_the_native_id_fenced_to_its_run() {
    use crate::daemon::pipeline_retry;
    use thegn_core::issue::NewDispatch;
    use thegn_core::store::NotificationStore;

    let (svc, _rx) = service(0);
    let (cur, other) = {
        let db = svc.db.lock().unwrap();
        let cur = db
            .put_agent_dispatch(NewDispatch {
                session_id: Some("s-cur"),
                stage: Some("code"),
                ..NewDispatch::new("linear:THE-265", "/wt/n1", "aider")
            })
            .unwrap();
        let other = db
            .put_agent_dispatch(NewDispatch {
                session_id: Some("s-new-run"),
                stage: Some("code"),
                ..NewDispatch::new("linear:THE-265", "/wt/n2", "aider")
            })
            .unwrap();
        // A queued row cannot be parked (THE-242): the exiting runs were running.
        for id in [cur, other] {
            db.update_dispatch_status(id, thegn_core::issue::AgentDispatchStatus::Running)
                .unwrap();
        }
        (cur, other)
    };
    for (sid, native) in [("s-cur", "native-cur"), ("s-old-run", "native-old")] {
        svc.native_ids
            .lock()
            .unwrap()
            .insert(sid.into(), native.into());
        let mut t = transport_tomb(sid);
        t.final_screen = EventFrame::PaneSnapshot {
            session: sid.into(),
            seq: 0,
            cols: 80,
            rows: 24,
            bytes: b"plain failure".to_vec(),
        };
        svc.tombs.lock().await.insert(sid.into(), t, now_ms());
    }
    pipeline_retry::handle_exit(&svc, "s-cur", Some(1), None)
        .await
        .unwrap();
    // The row `other` has moved on to "s-new-run"; "s-old-run" is stale.
    // (No row carries it, so there is nothing to record against.)
    pipeline_retry::handle_exit(&svc, "s-old-run", Some(1), None)
        .await
        .unwrap();
    let db = svc.db.lock().unwrap();
    let run = db.dispatch_run_ref(cur).unwrap().unwrap();
    assert_eq!(
        db.dispatch_native_session(&run).unwrap().as_deref(),
        Some("native-cur")
    );
    let run = db.dispatch_run_ref(other).unwrap().unwrap();
    assert_eq!(db.dispatch_native_session(&run).unwrap(), None);
    assert!(
        svc.native_ids.lock().unwrap().is_empty(),
        "entries consumed"
    );
}

/// THE-266: row A sitting in a long backoff must not delay row B's
/// classification. Pre-fix the receive loop awaited A's whole retry cycle
/// inline, so B was never parked inside the window.
#[tokio::test]
async fn transport_backoff_of_one_row_does_not_block_another() {
    use crate::daemon::pipeline_retry;
    use thegn_core::issue::NewDispatch;
    use thegn_core::store::NotificationStore;

    let mut cfg = thegn_core::config::Config::default();
    cfg.pipeline.transport_retry.backoff_ms = 60_000;
    let (svc, rx) = service_with_config(0, cfg);
    let ids: Vec<i64> = ["a", "b"]
        .iter()
        .map(|n| {
            let db = svc.db.lock().unwrap();
            let id = db
                .put_agent_dispatch(NewDispatch {
                    session_id: Some(&format!("s-{n}")),
                    stage: Some("code"),
                    ..NewDispatch::new("linear:THE-266", &format!("/wt/{n}"), "claude")
                })
                .unwrap();
            // A queued row cannot be parked (THE-242): the exiting run was running.
            db.update_dispatch_status(id, thegn_core::issue::AgentDispatchStatus::Running)
                .unwrap();
            id
        })
        .collect();
    for n in ["a", "b"] {
        let sid = format!("s-{n}");
        svc.tombs
            .lock()
            .await
            .insert(sid.clone(), transport_tomb(&sid), now_ms());
    }
    let svc = Arc::new(svc);
    pipeline_retry::spawn(svc.clone(), rx);
    svc.emit(EventFrame::SessionExit {
        session: "s-a".into(),
        code: Some(1),
    });
    svc.emit(EventFrame::SessionExit {
        session: "s-b".into(),
        code: Some(1),
    });
    wait_parked(&svc, &ids).await;
}

/// THE-266: an exit the bounded broadcast dropped is recovered from the
/// durable roster + tombstone instead of being lost.
#[tokio::test]
async fn lagged_receiver_reconciles_missed_exits_from_durable_state() {
    use crate::daemon::pipeline_retry;
    use thegn_core::issue::NewDispatch;
    use thegn_core::store::NotificationStore;

    let mut cfg = thegn_core::config::Config::default();
    cfg.pipeline.transport_retry.backoff_ms = 60_000;
    let (svc, rx) = service_with_config(0, cfg);
    let id = {
        let db = svc.db.lock().unwrap();
        let id = db
            .put_agent_dispatch(NewDispatch {
                session_id: Some("s-lag"),
                stage: Some("code"),
                ..NewDispatch::new("linear:THE-266", "/wt/lag", "claude")
            })
            .unwrap();
        db.update_dispatch_status(id, thegn_core::issue::AgentDispatchStatus::Running)
            .unwrap();
        id
    };
    svc.tombs
        .lock()
        .await
        .insert("s-lag".into(), transport_tomb("s-lag"), now_ms());
    let svc = Arc::new(svc);
    // The frame for s-lag is followed by more than the channel capacity
    // (64) before the observer first polls, so it is overwritten.
    svc.emit(EventFrame::SessionExit {
        session: "s-lag".into(),
        code: Some(1),
    });
    for i in 0..80 {
        svc.emit(EventFrame::SessionExit {
            session: format!("filler-{i}"),
            code: Some(0),
        });
    }
    pipeline_retry::spawn(svc.clone(), rx);
    wait_parked(&svc, &[id]).await;
}
