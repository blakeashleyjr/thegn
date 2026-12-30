use super::*;

#[tokio::test]
async fn session_search_includes_recent_tombstone_history() {
    let (svc, _) = service(0);
    let mut tomb = crate::daemon::tombstone::tests::tomb("closed-pane", Some(0));
    tomb.exited_at_ms = now_ms();
    tomb.history_tail = vec!["unique-marker-123".into()];
    svc.tombs
        .lock()
        .await
        .insert("closed-pane".into(), tomb, now_ms());

    let reply = svc
        .search_sessions("unique-marker-123", None, false)
        .await
        .expect("tombstone history search");

    assert_eq!(reply.hits.len(), 1);
    assert_eq!(reply.hits[0].session_id, "closed-pane");
    assert_eq!(reply.hits[0].line, "unique-marker-123");
    assert_eq!(reply.hits[0].captured_at_ms, None);
    assert!(reply.hits[0].closed_at_ms.is_some());

    let other_worktree = svc
        .search_sessions("unique-marker-123", Some("/wt/other"), false)
        .await
        .expect("worktree-scoped tombstone search");
    assert!(other_worktree.hits.is_empty());
}

#[tokio::test]
async fn tombstone_search_returns_a_locator_that_replays_at_the_match() {
    let _state = crate::daemon::support::IsolatedState::new();
    let (svc, _) = service(0);
    let session = svc
        .open(OpenSpec {
            argv: vec![
                "sh".into(),
                "-c".into(),
                "printf 'before marker\\nunique-marker-123\\nafter\\n'; exit 0".into(),
            ],
            rows: 24,
            cols: 80,
            ..Default::default()
        })
        .await
        .expect("open marker pane");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let closed_at_ms = loop {
        let closed_at_ms = {
            let tombs = svc.tombs.lock().await;
            tombs
                .get(&session.id, now_ms())
                .map(|tomb| u64::try_from(tomb.exited_at_ms).expect("positive close timestamp"))
        };
        if let Some(closed_at_ms) = closed_at_ms {
            break closed_at_ms;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "pane exits and is retained"
        );
        tokio::task::yield_now().await;
    };

    let reply = svc
        .search_tombstones("unique-marker-123", None, false)
        .await
        .expect("tombstone history search");

    assert_eq!(reply.hits.len(), 1);
    let hit = &reply.hits[0];
    assert_eq!(hit.session_id, session.id);
    assert_eq!(hit.pane, session.id);
    assert_eq!(hit.label, session.program);
    assert_eq!(hit.line, "unique-marker-123");
    assert_eq!(hit.closed_at_ms, closed_at_ms);
    assert_eq!(hit.locator.closed_at_ms, hit.closed_at_ms);
    let replay = svc
        .tombstone_replay_tail(hit.locator.clone())
        .await
        .expect("retained replay tail");
    assert_eq!(replay.lines[replay.match_line_index], hit.line);
}

#[tokio::test]
async fn tombstone_search_hides_live_overlap_then_resolves_after_removal() {
    let (svc, _) = service(0);
    let now = now_ms();
    let mut tomb = crate::daemon::tombstone::tests::tomb("closed-pane", Some(0));
    tomb.exited_at_ms = now;
    tomb.history_tail = vec!["overlap-marker".into()];
    svc.tombs
        .lock()
        .await
        .insert("closed-pane".into(), tomb, now);
    let (msg_tx, _msg_rx) = mpsc::channel(1);
    let mut live = shutdown_test_entry(msg_tx);
    live.meta.id = "closed-pane".into();
    svc.sessions.lock().await.insert("closed-pane".into(), live);
    let locator = TombstoneMatchLocator {
        daemon_id: svc.daemon_id.clone(),
        session_id: "closed-pane".into(),
        closed_at_ms: u64::try_from(now).expect("positive close timestamp"),
        line_index: 0,
    };

    let overlap = svc
        .search_tombstones("overlap-marker", None, false)
        .await
        .expect("search during the staged overlap");
    assert!(overlap.hits.is_empty());
    assert!(matches!(
        svc.tombstone_replay_tail(locator).await,
        Err(ControlError::NotFound(_))
    ));

    svc.sessions.lock().await.remove("closed-pane");
    let closed = svc
        .search_tombstones("overlap-marker", None, false)
        .await
        .expect("search after live removal");
    let hit = closed.hits.first().expect("closed hit becomes visible");
    let replay = svc
        .tombstone_replay_tail(hit.locator.clone())
        .await
        .expect("returned locator resolves after live removal");
    assert_eq!(replay.lines[replay.match_line_index], "overlap-marker");
}

#[tokio::test]
async fn tombstone_search_and_lookup_stay_inside_the_active_profile() {
    let (mut profile_a, _) = service(0);
    let (mut profile_b, _) = service(0);
    profile_a.daemon_id = "daemon-a".into();
    profile_b.daemon_id = "daemon-b".into();
    let now = now_ms();
    let closed_at_ms = u64::try_from(now).expect("positive wall clock");
    let mut tomb_a = crate::daemon::tombstone::tests::tomb("shared-pane", Some(0));
    tomb_a.exited_at_ms = now;
    tomb_a.history_tail = vec!["profile-a-marker".into()];
    let mut tomb_b = crate::daemon::tombstone::tests::tomb("shared-pane", Some(0));
    tomb_b.exited_at_ms = now;
    tomb_b.history_tail = vec!["profile-b-marker".into()];
    profile_a
        .tombs
        .lock()
        .await
        .insert("shared-pane".into(), tomb_a, now);
    profile_b
        .tombs
        .lock()
        .await
        .insert("shared-pane".into(), tomb_b, now);

    let profile_a_hit = profile_a
        .search_tombstones("profile-a-marker", None, false)
        .await
        .expect("search in profile A");
    let profile_b_hit = profile_b
        .search_tombstones("profile-b-marker", None, false)
        .await
        .expect("search in profile B");
    assert_eq!(profile_a_hit.hits[0].closed_at_ms, closed_at_ms);
    assert_eq!(profile_b_hit.hits[0].closed_at_ms, closed_at_ms);
    assert_eq!(
        profile_a_hit.hits[0].session_id,
        profile_b_hit.hits[0].session_id
    );
    assert_eq!(
        profile_a_hit.hits[0].locator.line_index,
        profile_b_hit.hits[0].locator.line_index
    );
    assert_eq!(profile_b_hit.hits[0].line, "profile-b-marker");
    let own_replay = profile_b
        .tombstone_replay_tail(profile_b_hit.hits[0].locator.clone())
        .await
        .expect("profile B accepts its own locator");
    assert_eq!(own_replay.lines[0], "profile-b-marker");
    assert!(matches!(
        profile_b
            .tombstone_replay_tail(profile_a_hit.hits[0].locator.clone())
            .await,
        Err(ControlError::NotFound(_))
    ));
}

#[tokio::test]
async fn tombstone_replay_lookup_refuses_expired_and_mismatched_locators() {
    let (svc, _) = service(0);
    let now = now_ms();
    let mut tomb = crate::daemon::tombstone::tests::tomb("expired-pane", Some(0));
    tomb.exited_at_ms = now;
    tomb.history_tail = vec!["expired-distinctive-marker".into()];
    svc.tombs.lock().await.insert(
        "expired-pane".into(),
        tomb,
        now - crate::daemon::tombstone::TOMBSTONE_TTL_MS - 1,
    );
    let expired = TombstoneMatchLocator {
        daemon_id: svc.daemon_id.clone(),
        session_id: "expired-pane".into(),
        closed_at_ms: u64::try_from(now).expect("positive wall clock"),
        line_index: 0,
    };
    assert!(matches!(
        svc.tombstone_replay_tail(expired).await,
        Err(ControlError::NotFound(_))
    ));
    let expired_search = svc
        .search_tombstones("expired-distinctive-marker", None, false)
        .await
        .expect("expired tombstones are omitted from search");
    assert!(expired_search.hits.is_empty());

    let mut tomb = crate::daemon::tombstone::tests::tomb("changed-pane", Some(0));
    tomb.exited_at_ms = now;
    tomb.history_tail = vec!["retained line".into()];
    svc.tombs
        .lock()
        .await
        .insert("changed-pane".into(), tomb, now);
    let mismatched = TombstoneMatchLocator {
        daemon_id: svc.daemon_id.clone(),
        session_id: "changed-pane".into(),
        closed_at_ms: u64::try_from(now - 1).expect("positive wall clock"),
        line_index: 0,
    };
    assert!(matches!(
        svc.tombstone_replay_tail(mismatched).await,
        Err(ControlError::NotFound(_))
    ));
}

#[tokio::test]
async fn list_sessions_keeps_final_state_for_tombstone() {
    let (svc, _rx) = service(0);
    svc.tombs.lock().await.insert(
        "dead1".into(),
        crate::daemon::tombstone::tests::tomb("dead1", Some(0)),
        now_ms(),
    );

    let rows = svc.list_sessions().await.expect("roster");
    let row = rows
        .iter()
        .find(|row| row.id == "dead1")
        .expect("corpse row");
    assert_eq!(row.final_state.as_deref(), Some("done"));
    assert!(row.state.is_none());
    assert!(!row.agent);
}

/// A supervisor waiting for a line the agent never printed still has to
/// learn how the run ended. The actor buries the tombstone before dropping
/// its matchers, so by the time the waiter sees a closed channel the exit
/// code is knowable — reporting `None` would make a crash indistinguishable
/// from a clean finish.
#[tokio::test]
async fn a_matcher_wait_reports_the_exit_code_of_a_session_that_died() {
    let (svc, _rx) = service(0);
    let (msg_tx, mut msg_rx) = mpsc::channel(4);
    svc.sessions.lock().await.insert(
        "s1".into(),
        SessionEntry {
            msg_tx,
            exit_result: Arc::new(std::sync::Mutex::new(None)),
            meta: SessionMeta {
                id: "s1".into(),
                worktree: None,
                program: "claude".into(),
                agent_launch: false,
                cwd: None,
                created_at_ms: 0,
                pid: None,
                forked_from: None,
                parent_session: None,
            },
            live: Arc::new(Mutex::new(LiveMeta {
                rows: 24,
                cols: 80,
                attached: 0,
                ..Default::default()
            })),
            recipe: None,
            process: None,
            lead_opener: None,
            draft: Default::default(),
        },
    );

    // Stand in for the actor's teardown, in its real order: bury the
    // corpse, *then* drop the matcher's reply sender.
    let tombs = Arc::clone(&svc.tombs);
    tokio::spawn(async move {
        let Some(SessionMsg::WatchOutput { reply, .. }) = msg_rx.recv().await else {
            panic!("the wait must register a matcher");
        };
        tombs.lock().await.insert(
            "s1".into(),
            crate::daemon::tombstone::tests::tomb("s1", Some(9)),
            now_ms(),
        );
        drop(reply);
    });

    let out = svc
        .wait(
            "s1",
            WaitCondition::OutputMatches {
                regex: "NEVER".into(),
            },
            Some(5_000),
        )
        .await
        .expect("wait resolves");
    assert_eq!(out.condition, "exited", "it ended rather than matching");
    assert_eq!(out.exit_code, Some(9), "and the outcome survives");
}

/// Stand in for the actor's teardown in its real order (close mailbox,
/// bury, send `SessionExit`, leave the table), then flood the feed past
/// its capacity so a parked waiter's receiver lags over the exit frame.
async fn die_under_a_flood(
    svc: &DaemonService,
    msg_rx: &mut mpsc::Receiver<SessionMsg>,
    id: &str,
    code: Option<i32>,
    flood: usize,
) {
    msg_rx.close();
    let exit_result = svc
        .sessions
        .lock()
        .await
        .get(id)
        .map(|entry| Arc::clone(&entry.exit_result));
    if let Some(exit_result) = exit_result {
        *exit_result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(code);
    }
    svc.tombs.lock().await.insert(
        id.into(),
        crate::daemon::tombstone::tests::tomb(id, code),
        now_ms(),
    );
    svc.emit(EventFrame::SessionExit {
        session: id.into(),
        code,
    });
    for _ in 0..flood {
        svc.emit(EventFrame::Sessions);
    }
    for index in 0..=crate::daemon::tombstone::MAX_TOMBSTONES {
        let filler = format!("filler-{index}");
        svc.tombs.lock().await.insert(
            filler.clone(),
            crate::daemon::tombstone::tests::tomb(&filler, Some(0)),
            now_ms(),
        );
    }
}

/// Park a wait on the feed: spawn it, then let it subscribe and pass its
/// level checks before the test mutates anything.
async fn park_wait(
    svc: &Arc<DaemonService>,
    id: &'static str,
    cond: WaitCondition,
) -> tokio::task::JoinHandle<ControlResult<WaitOutcome>> {
    let waiter = {
        let svc = Arc::clone(svc);
        tokio::spawn(async move { svc.wait(id, cond, Some(2_000)).await })
    };
    while svc.events.receiver_count() == 0 {
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    waiter
}

/// THE-3646: a `wait --until exited` whose receiver lags past the session's
/// `SessionExit` frame must still resolve, from the tombstone, instead of
/// blocking until its timeout (forever without one).
#[tokio::test]
async fn an_exited_wait_resolves_when_the_feed_lags_past_the_exit_frame() {
    let capacity = 4;
    let (svc, rx) = service_with_feed_capacity(0, thegn_core::config::Config::default(), capacity);
    drop(rx);
    let svc = Arc::new(svc);
    let (msg_tx, mut msg_rx) = mpsc::channel(4);
    svc.sessions
        .lock()
        .await
        .insert("s1".into(), fake_live_entry(msg_tx, "s1"));

    let waiter = park_wait(&svc, "s1", WaitCondition::Exited).await;
    assert!(!waiter.is_finished(), "the session is still live");
    die_under_a_flood(&svc, &mut msg_rx, "s1", Some(7), capacity * 4).await;

    let out = waiter.await.expect("join").expect("wait resolves");
    assert!(out.matched, "the lagged waiter must not time out");
    assert_eq!(out.condition, "exited");
    assert_eq!(
        out.exit_code,
        Some(7),
        "the retained terminal code is reported"
    );
    assert!(
        svc.tombstone("s1").await.is_none(),
        "the graveyard evicted the target"
    );
    assert!(
        svc.sessions.lock().await.contains_key("s1"),
        "the live entry remains"
    );
}

/// THE-3646: the output-match fallback that waits for the exit frame after
/// the actor dropped its matcher used to `continue` on a lag, so a skipped
/// `SessionExit` left it blocked until the timeout (forever without one).
#[tokio::test]
async fn the_exit_frame_fallback_resolves_when_the_feed_lags_past_the_exit() {
    let capacity = 4;
    let (svc, rx) = service_with_feed_capacity(0, thegn_core::config::Config::default(), capacity);
    drop(rx);
    let (msg_tx, mut msg_rx) = mpsc::channel(4);
    svc.sessions
        .lock()
        .await
        .insert("s1".into(), fake_live_entry(msg_tx, "s1"));
    let mut rx = svc.events.subscribe();
    msg_rx.close();
    svc.tombs.lock().await.insert(
        "s1".into(),
        crate::daemon::tombstone::tests::tomb("s1", Some(5)),
        now_ms(),
    );
    svc.emit(EventFrame::SessionExit {
        session: "s1".into(),
        code: Some(5),
    });
    for _ in 0..capacity * 4 {
        svc.emit(EventFrame::Sessions);
    }

    let out = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        svc.exited_after_live_feed(&mut rx, "s1", None),
    )
    .await
    .expect("a lagged fallback must not block past the dropped exit frame");
    assert!(out.matched);
    assert_eq!(out.condition, "exited");
    assert_eq!(out.exit_code, Some(5));
}

/// THE-3646: if the exit frame is skipped, the tombstone is later evicted
/// from the graveyard, and the closed live entry remains in `sessions`, the
/// output-match fallback still resolves with the retained exit code.
#[tokio::test]
async fn an_output_match_wait_resolves_from_the_retained_exit_when_the_tombstone_is_evicted() {
    let capacity = 4;
    let (svc, rx) = service_with_feed_capacity(0, thegn_core::config::Config::default(), capacity);
    drop(rx);
    let svc = Arc::new(svc);
    let (msg_tx, mut msg_rx) = mpsc::channel(4);
    svc.sessions
        .lock()
        .await
        .insert("s1".into(), fake_live_entry(msg_tx, "s1"));
    let actor_svc = Arc::clone(&svc);
    // Stay alive until the wait is parked: dying on receipt can resolve it
    // before `park_wait` ever observes its subscription.
    let (die_tx, die_rx) = oneshot::channel::<()>();
    let actor = tokio::spawn(async move {
        let Some(SessionMsg::WatchOutput { reply, .. }) = msg_rx.recv().await else {
            panic!("the wait must register a matcher");
        };
        die_rx.await.expect("the test releases the actor");
        die_under_a_flood(&actor_svc, &mut msg_rx, "s1", Some(9), capacity * 4).await;
        drop(reply);
    });

    let waiter = park_wait(
        &svc,
        "s1",
        WaitCondition::OutputMatches {
            regex: "NEVER".into(),
        },
    )
    .await;
    assert!(!waiter.is_finished(), "the session is still live");
    die_tx.send(()).expect("the actor waits for its release");
    actor.await.expect("actor drains the matcher");

    let out = waiter.await.expect("join").expect("wait resolves");
    assert!(out.matched, "the lagged waiter must not time out");
    assert_eq!(out.condition, "exited");
    assert_eq!(out.exit_code, Some(9));
    assert!(
        svc.tombstone("s1").await.is_none(),
        "the graveyard evicted the target"
    );
    assert!(
        svc.sessions.lock().await.contains_key("s1"),
        "the live entry remains"
    );
}

/// THE-3646: the agent-state waits (`idle`/`blocked`/`done`) resolve as
/// `exited` too when the dropped frames include the session's exit.
#[tokio::test]
async fn a_state_wait_resolves_when_the_feed_lags_past_the_exit_frame() {
    let capacity = 4;
    let (svc, rx) = service_with_feed_capacity(0, thegn_core::config::Config::default(), capacity);
    drop(rx);
    let svc = Arc::new(svc);
    let (msg_tx, mut msg_rx) = mpsc::channel(4);
    svc.sessions
        .lock()
        .await
        .insert("s1".into(), fake_live_entry(msg_tx, "s1"));
    // Answer the wait's up-front probe: busy, not idle yet.
    let actor = tokio::spawn(async move {
        let Some(SessionMsg::Probe { reply }) = msg_rx.recv().await else {
            panic!("the wait must probe first");
        };
        let _ = reply.send(ProbeReply {
            state: PaneAgentState::Working,
            ever_busy: true,
        });
        msg_rx
    });
    let waiter = park_wait(&svc, "s1", WaitCondition::Idle).await;
    let mut msg_rx = actor.await.expect("probe answered");
    assert!(!waiter.is_finished(), "the agent is still busy");
    die_under_a_flood(&svc, &mut msg_rx, "s1", Some(3), capacity * 4).await;

    let out = waiter.await.expect("join").expect("wait resolves");
    assert!(out.matched, "the lagged waiter must not time out");
    assert_eq!(out.condition, "exited");
    assert_eq!(out.exit_code, Some(3));
}

/// THE-3646: a lag that dropped the session's transition into the wanted
/// state is caught by re-probing the still-live actor.
#[tokio::test]
async fn a_state_wait_reprobes_a_live_session_after_a_lag() {
    let capacity = 4;
    let (svc, rx) = service_with_feed_capacity(0, thegn_core::config::Config::default(), capacity);
    drop(rx);
    let svc = Arc::new(svc);
    let (msg_tx, mut msg_rx) = mpsc::channel(4);
    svc.sessions
        .lock()
        .await
        .insert("s1".into(), fake_live_entry(msg_tx, "s1"));
    // First probe: still working. Every later probe: finished its turn.
    tokio::spawn(async move {
        let mut first = true;
        while let Some(msg) = msg_rx.recv().await {
            if let SessionMsg::Probe { reply } = msg {
                let state = if first {
                    PaneAgentState::Working
                } else {
                    PaneAgentState::Idle
                };
                first = false;
                let _ = reply.send(ProbeReply {
                    state,
                    ever_busy: true,
                });
            }
        }
    });
    let waiter = park_wait(&svc, "s1", WaitCondition::Idle).await;
    assert!(!waiter.is_finished(), "the agent is still busy");
    // The fake actor transitions to idle and publishes that matching
    // activity frame before the rest of the burst overwrites it.
    svc.emit(EventFrame::Activity {
        json: serde_json::json!({
            "session": "s1",
            "worktree": null,
            "state": "idle",
            "activity": "active",
            "since_ms": 1,
            "seq": 1,
            "message": null,
            "error_active": false
        })
        .to_string(),
    });
    for _ in 0..capacity * 4 {
        svc.emit(EventFrame::Sessions);
    }

    let out = waiter.await.expect("join").expect("wait resolves");
    assert!(out.matched, "the lagged waiter must not time out");
    assert_eq!(out.condition, "idle");
    assert_eq!(out.exit_code, None);
}

/// An expired corpse is gone from the roster too — the graveyard's TTL is
/// what stops a long-lived daemon accumulating stale rows.
#[tokio::test]
async fn an_expired_corpse_leaves_the_roster() {
    let (svc, _rx) = service(0);
    let buried = now_ms() - crate::daemon::tombstone::TOMBSTONE_TTL_MS - 1;
    svc.tombs.lock().await.insert(
        "old".into(),
        crate::daemon::tombstone::tests::tomb("old", Some(0)),
        buried,
    );
    let rows = svc.list_sessions().await.expect("roster");
    assert!(
        !rows.iter().any(|r| r.id == "old"),
        "expired rows are swept"
    );
}

// --- retroactive supervision coverage (THE-57) --------------------------
// The substrate landed in d51ab92e; these lock the wait/tombstone contracts
// the orchestration surface depends on, using injected corpses (no PTY).

/// A dead session answers every activity condition uniformly as `exited`
/// with its code — no supervisor ever blocks on a corpse, and the exit code
/// is the answer it actually wanted.
#[tokio::test]
async fn every_wait_on_a_dead_session_resolves_to_its_exit_code() {
    for cond in [
        WaitCondition::Exited,
        WaitCondition::Idle,
        WaitCondition::Blocked,
        WaitCondition::Done,
    ] {
        let (svc, _rx) = service(0);
        svc.tombs.lock().await.insert(
            "gone".into(),
            crate::daemon::tombstone::tests::tomb("gone", Some(5)),
            now_ms(),
        );
        let out = svc.wait("gone", cond.clone(), Some(1_000)).await.unwrap();
        assert!(
            out.matched,
            "a corpse never leaves a waiter hanging: {cond:?}"
        );
        assert_eq!(out.condition, "exited", "{cond:?}");
        assert_eq!(out.exit_code, Some(5), "the outcome survives: {cond:?}");
    }
}

/// The actor's exit frame can precede removal from the live table. A
/// waiter that subscribes in that interval has already missed the frame,
/// but the tombstone written before the broadcast makes the result
/// available from the one live lookup's follow-up check.
#[tokio::test]
async fn wait_after_exit_broadcast_before_live_removal_keeps_the_exit_code() {
    let (svc, _rx) = service(0);
    let (msg_tx, _msg_rx) = mpsc::channel(1);
    svc.sessions
        .lock()
        .await
        .insert("s1".into(), shutdown_test_entry(msg_tx));
    svc.tombs.lock().await.insert(
        "s1".into(),
        crate::daemon::tombstone::tests::tomb("s1", Some(17)),
        now_ms(),
    );
    svc.emit(EventFrame::SessionExit {
        session: "s1".into(),
        code: Some(17),
    });

    let out = svc
        .wait("s1", WaitCondition::Exited, Some(5_000))
        .await
        .unwrap();
    assert_eq!(out.condition, "exited");
    assert_eq!(out.exit_code, Some(17));
}

/// Teardown closes and drains the actor mailbox only after the tombstone
/// is written. Even while the live entry is still visible, a rejected
/// output-watch request therefore resolves with the known child status.
#[tokio::test]
async fn output_wait_after_mailbox_close_keeps_the_tombstone_exit_code() {
    let (svc, _rx) = service(0);
    let svc = Arc::new(svc);
    let (msg_tx, msg_rx) = mpsc::channel(1);
    svc.sessions
        .lock()
        .await
        .insert("s1".into(), shutdown_test_entry(msg_tx));
    drop(msg_rx);

    let waiter = tokio::spawn({
        let svc = Arc::clone(&svc);
        async move {
            svc.wait(
                "s1",
                WaitCondition::OutputMatches {
                    regex: "never-seen".into(),
                },
                Some(5_000),
            )
            .await
        }
    });
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    svc.tombs.lock().await.insert(
        "s1".into(),
        crate::daemon::tombstone::tests::tomb("s1", Some(23)),
        now_ms(),
    );
    svc.emit(EventFrame::SessionExit {
        session: "s1".into(),
        code: Some(23),
    });

    let out = waiter.await.unwrap().unwrap();
    assert_eq!(out.condition, "exited");
    assert_eq!(out.exit_code, Some(23));
}

/// A session that exits while a wait is being resolved still answers
/// `exited` with its code (THE-3426). The interleave is forced with the
/// session-table lock on the current-thread runtime: the waiter's lookup
/// sees the live session, and the teardown (remove from the table, bury the
/// tombstone, drop the mailbox, emit the exit) lands before the waiter can
/// read the table again. A second lookup there answered 404 / Conflict.
#[tokio::test]
async fn a_wait_racing_the_session_teardown_still_answers_exited() {
    for cond in [
        WaitCondition::Exited,
        WaitCondition::Idle,
        WaitCondition::Blocked,
        WaitCondition::Done,
        WaitCondition::OutputMatches {
            regex: "NEVER".into(),
        },
    ] {
        let (svc, _rx) = service(0);
        let svc = Arc::new(svc);
        let (msg_tx, msg_rx) = mpsc::channel(4);
        svc.sessions
            .lock()
            .await
            .insert("s1".into(), shutdown_test_entry(msg_tx));

        let table = Arc::clone(&svc.sessions);
        let held = table.lock().await;
        let waiter = tokio::spawn({
            let svc = Arc::clone(&svc);
            let cond = cond.clone();
            async move { svc.wait("s1", cond, Some(5_000)).await }
        });
        // Let the waiter subscribe and queue on the table lock.
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        drop(held);
        // FIFO: the waiter's lookup runs first, then this teardown.
        let mut guard = table.lock().await;
        guard.remove("s1");
        svc.tombs.lock().await.insert(
            "s1".into(),
            crate::daemon::tombstone::tests::tomb("s1", Some(7)),
            now_ms(),
        );
        drop(msg_rx);
        svc.emit(EventFrame::SessionExit {
            session: "s1".into(),
            code: Some(7),
        });
        drop(guard);

        let out = waiter
            .await
            .unwrap()
            .unwrap_or_else(|e| panic!("a closed session still answers {cond:?}: {e:?}"));
        assert!(out.matched, "{cond:?}");
        assert_eq!(out.condition, "exited", "{cond:?}");
        assert_eq!(out.exit_code, Some(7), "the outcome survives: {cond:?}");
    }
}

/// An `OutputMatches` wait that lands after the session died still sees the
/// pattern in the corpse's retained scrollback — "exited" would be a lie
/// when the line the caller wanted is right there in the tail.
#[tokio::test]
async fn a_matcher_wait_on_a_dead_session_scans_the_retained_tail() {
    let (svc, _rx) = service(0);
    // `tomb()` seeds the tail with "one"/"two".
    svc.tombs.lock().await.insert(
        "dead".into(),
        crate::daemon::tombstone::tests::tomb("dead", Some(0)),
        now_ms(),
    );
    // A pattern present in the tail matches (not "exited").
    let hit = svc
        .wait(
            "dead",
            WaitCondition::OutputMatches {
                regex: "two".into(),
            },
            Some(1_000),
        )
        .await
        .unwrap();
    assert!(hit.matched);
    assert_eq!(hit.condition, "output_matches");
    // A pattern absent from the tail falls back to the exit outcome.
    let miss = svc
        .wait(
            "dead",
            WaitCondition::OutputMatches {
                regex: "NEVER".into(),
            },
            Some(1_000),
        )
        .await
        .unwrap();
    assert_eq!(miss.condition, "exited");
    assert_eq!(miss.exit_code, Some(0));
}

/// `snapshot` on a corpse serves its final screen rather than 404ing — the
/// late-poller-reads-the-corpse contract.
#[tokio::test]
async fn snapshot_reads_a_dead_sessions_final_screen() {
    let (svc, _rx) = service(0);
    svc.tombs.lock().await.insert(
        "corpse".into(),
        crate::daemon::tombstone::tests::tomb("corpse", Some(0)),
        now_ms(),
    );
    let frame = svc.snapshot("corpse").await.expect("the corpse answers");
    match frame {
        EventFrame::PaneSnapshot { bytes, .. } => assert_eq!(bytes, b"final"),
        other => panic!("expected the final screen, got {other:?}"),
    }
    // An id that never existed is still a genuine not-found.
    assert!(matches!(
        svc.snapshot("nobody").await,
        Err(ControlError::NotFound(_))
    ));
}

/// A caller can hold the live sender after teardown has published its
/// tombstone but before the live table entry is removed. Failed sends in
/// that overlap still resolve as the exited session.
#[tokio::test]
async fn closed_live_sender_uses_retained_tombstone_for_snapshot_and_attach() {
    let (svc, _rx) = service(0);
    let (msg_tx, msg_rx) = mpsc::channel(1);
    drop(msg_rx);
    svc.sessions
        .lock()
        .await
        .insert("s1".into(), shutdown_test_entry(msg_tx));
    svc.tombs.lock().await.insert(
        "s1".into(),
        crate::daemon::tombstone::tests::tomb("s1", Some(17)),
        now_ms(),
    );

    let frame = svc
        .snapshot("s1")
        .await
        .expect("closed sender falls back to the final screen");
    match frame {
        EventFrame::PaneSnapshot { bytes, .. } => assert_eq!(bytes, b"final"),
        other => panic!("expected the final screen, got {other:?}"),
    }
    assert!(matches!(
        svc.attach("client", "s1", AttachKind::Interactive, 24, 80, false)
            .await,
        Err(ControlError::Conflict(message)) if message.contains("exited")
    ));
}

/// The `idle` condition requires the session to have been busy at least
/// once: a just-spawned agent that has done nothing is *not* "done", so a
/// `wait --until idle` on it must not return instantly.
#[test]
fn idle_wait_requires_ever_busy_but_done_and_blocked_are_level_triggered() {
    use thegn_core::attention::PaneAgentState as S;
    let fresh_idle = ProbeReply {
        state: S::Idle,
        ever_busy: false,
    };
    let worked_then_idle = ProbeReply {
        state: S::Idle,
        ever_busy: true,
    };
    // Idle is "not working, and it has worked" — a fresh spawn fails it.
    assert!(!satisfied(&fresh_idle, S::Idle));
    assert!(satisfied(&worked_then_idle, S::Idle));
    // Done satisfies an idle wait too (finished ⇒ not working).
    assert!(satisfied(
        &ProbeReply {
            state: S::Done,
            ever_busy: true
        },
        S::Idle
    ));
    // Blocked/Done are exact level checks, no ever-busy gate.
    assert!(satisfied(
        &ProbeReply {
            state: S::Blocked,
            ever_busy: false
        },
        S::Blocked
    ));
}
