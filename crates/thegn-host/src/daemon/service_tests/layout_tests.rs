use super::*;

#[test]
fn stale_initial_layout_update_is_rejected_before_snapshot_creation() {
    let stale_epoch = LayoutUpdate {
        session_id: "session".into(),
        expected_epoch: "previous-daemon".into(),
        expected_sequence: 0,
        panes: vec!["session".into()],
    };
    assert!(matches!(
        DaemonService::check_initial_layout_update(&stale_epoch, "current-daemon"),
        Err(ControlError::Conflict(_))
    ));

    let stale_sequence = LayoutUpdate {
        expected_epoch: "current-daemon".into(),
        expected_sequence: 1,
        ..stale_epoch.clone()
    };
    assert!(matches!(
        DaemonService::check_initial_layout_update(&stale_sequence, "current-daemon"),
        Err(ControlError::Conflict(_))
    ));

    let initial = LayoutUpdate {
        expected_epoch: "current-daemon".into(),
        expected_sequence: 0,
        ..stale_epoch
    };
    assert!(DaemonService::check_initial_layout_update(&initial, "current-daemon").is_ok());
}

/// Shared-layout authority does not outlive its session (THE-3426): once a
/// session leaves the live table, the next layout call drops its snapshot
/// and every owner row — including one left by a client that disconnected
/// without releasing — so a long-running daemon's maps stay bounded.
#[tokio::test]
async fn layout_authority_is_pruned_once_its_session_ends() {
    let (svc, _rx) = service(0);
    let ctx = thegn_svc::control::auth::AuthCtx::scoped_token(
        "pair-1",
        "remote client",
        thegn_core::control::ScopeSet::parse("write"),
    );
    for id in ["ended", "alive"] {
        let (msg_tx, _msg_rx) = mpsc::channel(1);
        svc.sessions
            .lock()
            .await
            .insert(id.into(), shutdown_test_entry(msg_tx));
        svc.admit_layout(&ctx, "client-a", id).await.expect("admit");
    }
    svc.shared_layouts.lock().unwrap().insert(
        "ended".into(),
        LayoutSnapshot {
            binding: thegn_core::shared_layout::LayoutBinding {
                session_id: "ended".into(),
                workspace: "/w".into(),
                owner: "pair-1".into(),
                epoch: "d0".into(),
            },
            sequence: 0,
            panes: vec!["ended".into()],
        },
    );
    // The session ends; its client never releases.
    svc.sessions.lock().await.remove("ended");

    let ended_read = svc.shared_layout_read(&ctx, "ended").await;
    assert!(
        matches!(
            &ended_read,
            Err(ControlError::FailedPrecondition(message)) if message.contains("expired")
        ),
        "an ended binding keeps its expired response: {ended_read:?}"
    );
    assert!(
        !svc.shared_layouts.lock().unwrap().contains_key("ended"),
        "the expired response does not retain the snapshot"
    );
    assert!(
        svc.layout_owners
            .lock()
            .unwrap()
            .keys()
            .all(|(session, _)| session != "ended"),
        "the expired response does not retain authority"
    );

    svc.admit_layout(&ctx, "client-b", "alive")
        .await
        .expect("admit on the live session");

    let owners = svc.layout_owners.lock().unwrap();
    assert!(
        owners.keys().all(|(session, _)| session == "alive"),
        "owner rows of an ended session are dropped: {owners:?}"
    );
    assert_eq!(owners.len(), 2, "the live session keeps both clients");
    assert!(
        !svc.shared_layouts.lock().unwrap().contains_key("ended"),
        "an ended session's snapshot is dropped"
    );
}

/// Releasing an older attach attempt cannot remove a same-pairing
/// reconnect's layout admission.
#[tokio::test]
async fn stale_layout_admission_release_preserves_replacement() {
    let (svc, _rx) = service(0);
    let ctx = thegn_svc::control::auth::AuthCtx::scoped_token(
        "pair-1",
        "remote client",
        thegn_core::control::ScopeSet::parse("write"),
    );
    let (msg_tx, _msg_rx) = mpsc::channel(1);
    svc.sessions
        .lock()
        .await
        .insert("alive".into(), shutdown_test_entry(msg_tx));

    let old = svc.admit_layout(&ctx, "client", "alive").await.unwrap();
    let replacement = svc.admit_layout(&ctx, "client", "alive").await.unwrap();
    svc.release_layout(&ctx, "client", "alive", old);
    assert!(svc.layout_admitted(&ctx, "alive"));
    assert_eq!(
        svc.layout_admissions
            .lock()
            .unwrap()
            .get(&("alive".into(), "client".into())),
        Some(&replacement)
    );

    svc.release_layout(&ctx, "client", "alive", replacement);
    assert!(!svc.layout_admitted(&ctx, "alive"));
}

/// Hold the first layout map after the sweep has started. A registration
/// racing that sweep must wait for the session-membership lock and then
/// install fresh authority after cleanup, rather than being removed using
/// the sweep's stale live-session snapshot.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn layout_sweep_serializes_with_concurrent_session_registration() {
    let (svc, _rx) = service(0);
    let svc = Arc::new(svc);
    let layouts = Arc::clone(&svc.shared_layouts);
    let (locked_tx, locked_rx) = oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let lock_task = tokio::task::spawn_blocking(move || {
        let _guard = layouts.lock().unwrap();
        locked_tx.send(()).expect("report layout-map lock acquired");
        release_rx.recv().expect("release layout-map lock");
    });
    locked_rx.await.expect("layout-map lock is held");

    let sweep_svc = Arc::clone(&svc);
    let sweep = tokio::spawn(async move { sweep_svc.sweep_ended_layouts("ended").await });
    tokio::task::yield_now().await;

    let registration_svc = Arc::clone(&svc);
    let (started_tx, started_rx) = oneshot::channel();
    let registration = tokio::spawn(async move {
        started_tx.send(()).expect("report registration start");
        let (msg_tx, _msg_rx) = mpsc::channel(1);
        registration_svc
            .sessions
            .lock()
            .await
            .insert("fresh".into(), shutdown_test_entry(msg_tx));
        registration_svc
            .layout_owners
            .lock()
            .unwrap()
            .insert(("fresh".into(), "client".into()), "pair".into());
        registration_svc.shared_layouts.lock().unwrap().insert(
            "fresh".into(),
            LayoutSnapshot {
                binding: thegn_core::shared_layout::LayoutBinding {
                    session_id: "fresh".into(),
                    workspace: "/w".into(),
                    owner: "pair".into(),
                    epoch: "d0".into(),
                },
                sequence: 0,
                panes: vec!["fresh".into()],
            },
        );
    });
    started_rx.await.expect("registration task started");
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    release_tx.send(()).expect("release layout-map lock");
    lock_task.await.expect("layout-map lock task completes");
    sweep.await.expect("sweep completes");
    registration.await.expect("registration completes");

    assert!(svc.sessions.lock().await.contains_key("fresh"));
    assert!(
        svc.layout_owners
            .lock()
            .unwrap()
            .contains_key(&("fresh".into(), "client".into()))
    );
    assert!(svc.shared_layouts.lock().unwrap().contains_key("fresh"));
}
