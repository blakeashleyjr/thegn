use super::*;

/// `notify.push` appends a tray row like any other producer: explicit
/// kinds and worktrees survive, while legacy urgency and source defaults
/// remain compatible.
#[tokio::test]
async fn notify_push_stores_a_tray_row_with_urgency_mapped_to_kind() {
    use thegn_core::store::NotificationStore;
    let (svc, _rx) = service(0);
    let id = svc
        .notify_push(thegn_svc::control::PushedNote {
            title: "build done".into(),
            body: "all green".into(),
            urgency: None,
            source: None,
            kind: None,
            worktree: None,
            automation_origin: None,
        })
        .await
        .unwrap();
    let id2 = svc
        .notify_push(thegn_svc::control::PushedNote {
            title: "build broke".into(),
            body: String::new(),
            urgency: Some("alert".into()),
            source: Some("ci".into()),
            kind: None,
            worktree: None,
            automation_origin: None,
        })
        .await
        .unwrap();
    let id3 = svc
        .notify_push(thegn_svc::control::PushedNote {
            title: "pipeline finished".into(),
            body: String::new(),
            urgency: None,
            source: Some("pipeline:THE-1".into()),
            kind: Some("queue_landed".into()),
            worktree: Some("/worktrees/issue-1".into()),
            automation_origin: None,
        })
        .await
        .unwrap();
    assert_ne!(id, id2);
    assert_ne!(id2, id3);

    let db = svc.db.lock().unwrap();
    let all = db.get_all_notifications(10).unwrap();
    assert_eq!(all.len(), 3);
    let normal = all.iter().find(|n| n.id == id).unwrap();
    assert_eq!(normal.kind.as_str(), "agent_done");
    assert_eq!(normal.source_ref, "api");
    assert_eq!(normal.message, "build done — all green");
    let alert = all.iter().find(|n| n.id == id2).unwrap();
    assert_eq!(alert.kind.as_str(), "agent_attention");
    assert_eq!(alert.source_ref, "ci");
    assert_eq!(alert.message, "build broke", "empty body ⇒ title only");
    let custom = all.iter().find(|n| n.id == id3).unwrap();
    assert_eq!(custom.kind.as_str(), "queue_landed");
    assert_eq!(custom.source_ref, "pipeline:THE-1");
    assert_eq!(custom.message, "pipeline finished");
    assert_eq!(custom.worktree_path, "/worktrees/issue-1");
}

/// `publish_pairing` lands on the broadcast feed — the producer half of
/// the pairing lifecycle events the HTTP handlers emit.
#[tokio::test]
async fn publish_pairing_reaches_the_event_feed() {
    let (svc, mut rx) = service(0);
    svc.publish_pairing("p1", "phone", "read,git", PairingState::Requested);
    loop {
        let frame = rx.try_recv().expect("a pairing frame was emitted");
        if let EventFrame::Pairing {
            pairing_id,
            label,
            scope,
            state,
        } = &*frame
        {
            assert_eq!(pairing_id, "p1");
            assert_eq!(label, "phone");
            assert_eq!(scope, "read,git");
            assert_eq!(*state, PairingState::Requested);
            return;
        }
    }
}

/// Keep the public observer vocabulary honest by driving every actual
/// daemon producer rather than merely constructing each frame variant.
/// Session creation/exit supplies `sessions` + `exit`, an agent-bearing
/// PTY supplies `activity`, and the service lifecycle methods supply
/// `lease` + `pairing`; together they must equal the advertised set.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn advertised_observer_kinds_are_emitted_by_real_daemon_producers() {
    let temp = tempfile::tempdir().unwrap();
    let agent = temp.path().join("claude");
    let sh = thegn_core::util::which_path("sh").expect("shell on test host");
    std::fs::copy(sh, &agent).expect("agent-named shell fixture");

    let mut config = thegn_core::config::Config::default();
    config.activity.spawn_grace_secs = 0.0;
    let (svc, mut rx) = service_with_config(0, config);
    let profile_root = svc.profile_root.clone();
    let session = svc
        .open(OpenSpec {
            argv: vec![
                agent.to_string_lossy().into_owned(),
                "-c".into(),
                "printf 'agent output\\n'; sleep 0.2; exit 0".into(),
            ],
            rows: 24,
            cols: 80,
            ..Default::default()
        })
        .await
        .expect("open agent-bearing producer fixture");
    svc.on_session_idle(&session.id).await;
    svc.publish_pairing("p1", "phone", "read", PairingState::Requested);

    let expected: std::collections::BTreeSet<&str> = thegn_core::control_wire::OBSERVER_KINDS
        .iter()
        .copied()
        .collect();
    let mut observed = std::collections::BTreeSet::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while observed != expected && std::time::Instant::now() < deadline {
        if let Ok(Ok(frame)) =
            tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv()).await
            && expected.contains(frame.kind())
        {
            observed.insert(frame.kind());
        }
    }
    assert_eq!(
        observed, expected,
        "every advertised observer kind must come from a real daemon producer"
    );
    let _ = std::fs::remove_dir_all(profile_root);
}
