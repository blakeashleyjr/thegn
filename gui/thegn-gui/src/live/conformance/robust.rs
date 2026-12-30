//! What the live driver does with the client library's robustness answers,
//! against the scripted daemon: per-call deadlines, a lost reply to a
//! mutation, a rate limit, a stream refused for budget, a body this build
//! cannot read, and typing across a slow reconnect.
//!
//! Every scenario asserts REQUEST COUNTS on the daemon, not just what the app
//! saw: a mutation that was sent twice, or a malformed topic that is
//! re-requested in a loop, is invisible from the UI side.

use super::*;
use crate::net::fault::OUTCOME_UNKNOWN_TEXT;
use crate::net::{Affects, ConnState};

/// The path the driver calls `cap` on.
fn path_of(cap: &str) -> &'static str {
    thegn_client::api::route_path(cap).unwrap()
}

fn requests_to(d: &Daemon, method: &str, route: &str) -> usize {
    d.0.lock()
        .unwrap()
        .requests
        .iter()
        .filter(|(m, r, _)| m == method && r == route)
        .count()
}

fn asked_timeout(d: &Daemon, method: &str, route: &str) -> Option<Duration> {
    d.0.lock()
        .unwrap()
        .requests
        .iter()
        .find(|(m, r, _)| m == method && r == route)
        .and_then(|(_, _, t)| *t)
}

fn fault(method: &'static str, route: &'static str, reply: Reply) -> Fault {
    Fault {
        method,
        route,
        reply,
    }
}

async fn live(d: &Daemon) -> (Harness, tokio::task::JoinHandle<()>) {
    let (h, crx, sink) = harness();
    let client = Client::new(Arc::new(Scripted(d.clone())));
    let driver = tokio::task::spawn_local(live::run(client, crx, sink, live::Programs::remote()));
    h.until("connection", |t| {
        t.iter()
            .any(|e| matches!(e, NetEvent::Conn(ConnState::Connected)))
    })
    .await;
    (h, driver)
}

#[test]
fn every_call_hands_the_library_its_budget() {
    let d = scripted(Daemons::Old);
    run_local(async {
        let (h, driver) = live(&d).await;
        h.send(NetCmd::GitDiffList {
            worktree: "/demo".into(),
            offset: 0,
            req: 1,
        });
        h.send(NetCmd::GitSync {
            worktree: "/demo".into(),
            op: thegn_proto::control_dto::GitSyncOp::Fetch,
            req: 2,
        });
        h.send(NetCmd::SearchQuery {
            body: thegn_proto::control_dto::SearchQueryReq {
                worktree: Some("/demo".into()),
                all_worktrees: false,
                query: "x".into(),
                regex: false,
                case_sensitive: false,
                whole_word: false,
                include_globs: vec![],
                exclude_globs: vec![],
                offset: 0,
                limit: 10,
            },
            generation: 1,
        });
        h.send(NetCmd::LaunchOpen {
            body: thegn_proto::control_dto::LaunchOpenReq {
                id: "shell".into(),
                worktree: "/demo".into(),
                rows: 24,
                cols: 80,
                env: Vec::new(),
            },
            generation: 1,
        });
        h.send(NetCmd::CiRerun {
            worktree: "/demo".into(),
            run_id: "1".into(),
            scope: thegn_proto::control_dto::CiRerunScope::All,
            req: 3,
        });
        let term = PaneTerm::new(24, 80);
        open_shell(&h, &term, 24, 80);
        h.until("every reply", |t| {
            t.iter()
                .any(|e| matches!(e, NetEvent::GitDiffList { req: 1, .. }))
                && t.iter()
                    .any(|e| matches!(e, NetEvent::GitResult { req: 2, .. }))
                && t.iter()
                    .any(|e| matches!(e, NetEvent::SearchQueryResult { .. }))
                && t.iter()
                    .any(|e| matches!(e, NetEvent::LaunchOpenResult { .. }))
                && t.iter()
                    .any(|e| matches!(e, NetEvent::CiResult { req: 3, .. }))
                && t.iter()
                    .any(|e| matches!(e, NetEvent::PaneSession { pane: 1, .. }))
        })
        .await;
        let secs = Duration::from_secs;
        assert_eq!(
            asked_timeout(&d, "GET", path_of("git.diff")),
            Some(secs(15)),
            "a read is short"
        );
        assert_eq!(
            asked_timeout(&d, "POST", path_of("git.sync")),
            Some(secs(15 * 60 + 30)),
            "a git mutation gets the daemon's deadline plus 30 s"
        );
        assert_eq!(
            asked_timeout(&d, "POST", path_of("search.query")),
            Some(secs(25))
        );
        assert_eq!(
            asked_timeout(&d, "POST", path_of("launch.open")),
            Some(secs(60))
        );
        assert_eq!(
            asked_timeout(&d, "POST", path_of("ci.rerun")),
            Some(secs(60))
        );
        assert_eq!(
            asked_timeout(&d, "POST", path_of("sessions.open")),
            Some(secs(60)),
            "opening a session starts a process"
        );
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
}

#[test]
fn a_lost_git_reply_is_an_unknown_outcome_and_the_mutation_is_sent_exactly_once() {
    let d = scripted(Daemons::Old);
    d.0.lock()
        .unwrap()
        .faults
        .push(fault("POST", path_of("git.sync"), Reply::Timeout));
    run_local(async {
        let (h, driver) = live(&d).await;
        h.send(NetCmd::GitSync {
            worktree: "/demo".into(),
            op: thegn_proto::control_dto::GitSyncOp::Push,
            req: 7,
        });
        h.until("the result", |t| {
            t.iter()
                .any(|e| matches!(e, NetEvent::GitResult { req: 7, .. }))
        })
        .await;
        // Give a (wrong) automatic retry time to show itself.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let result = h
            .trace
            .borrow()
            .iter()
            .find_map(|e| match e {
                NetEvent::GitResult { req: 7, result, .. } => Some(result.clone()),
                _ => None,
            })
            .unwrap();
        let err = result.expect_err("the reply was lost");
        assert!(err.is_outcome_unknown(), "{err:?}");
        assert_eq!(err.message, OUTCOME_UNKNOWN_TEXT);
        assert_eq!(
            requests_to(&d, "POST", path_of("git.sync")),
            1,
            "never resent"
        );
        assert!(
            d.0.lock().unwrap().git_calls.is_empty(),
            "and the daemon never saw it twice"
        );
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
}

#[test]
fn the_text_only_channels_announce_a_lost_reply_before_their_result_and_send_once() {
    let d = scripted(Daemons::Old);
    d.0.lock()
        .unwrap()
        .faults
        .push(fault("POST", path_of("notify.mark_read"), Reply::Timeout));
    run_local(async {
        let (h, driver) = live(&d).await;
        h.send(NetCmd::NotificationRead { id: 4, req: 5 });
        h.until("its result", |t| {
            t.iter()
                .any(|e| matches!(e, NetEvent::NotificationResult { req: 5, .. }))
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let trace = h.trace.borrow().clone();
        let unknown = trace
            .iter()
            .position(|e| {
                matches!(
                    e,
                    NetEvent::OutcomeUnknown {
                        affects: Affects::Notifications,
                        ..
                    }
                )
            })
            .expect("announced");
        let result = trace
            .iter()
            .position(|e| matches!(e, NetEvent::NotificationResult { req: 5, .. }))
            .unwrap();
        assert!(unknown < result, "the announcement comes first: {trace:#?}");
        assert!(matches!(
            &trace[result],
            NetEvent::NotificationResult { result: Err(why), .. } if why == OUTCOME_UNKNOWN_TEXT
        ));
        assert_eq!(
            requests_to(&d, "POST", path_of("notify.mark_read")),
            1,
            "never resent"
        );
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
}

#[test]
fn a_gone_notification_counts_as_read() {
    let d = scripted(Daemons::Old);
    d.0.lock().unwrap().faults.push(fault(
        "POST",
        path_of("notify.mark_read"),
        Reply::Status(
            410,
            serde_json::json!({"error": "no such notification", "code": "gone"}),
        ),
    ));
    run_local(async {
        let (h, driver) = live(&d).await;
        h.send(NetCmd::NotificationRead { id: 4, req: 5 });
        h.until("its result", |t| {
            t.iter().any(|e| {
                matches!(
                    e,
                    NetEvent::NotificationResult {
                        req: 5,
                        result: Ok(()),
                        ..
                    }
                )
            })
        })
        .await;
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
}

#[test]
fn a_rate_limited_read_is_repeated_after_the_wait_with_a_countdown_but_a_mutation_is_not() {
    let d = scripted(Daemons::Old);
    {
        let mut st = d.0.lock().unwrap();
        let busy = || {
            Reply::Status(
                429,
                serde_json::json!({"error": "busy", "code": "rate_limited"}),
            )
        };
        st.faults.push(fault("GET", path_of("git.diff"), busy()));
        st.faults.push(fault("POST", path_of("git.stage"), busy()));
    }
    run_local(async {
        let (h, driver) = live(&d).await;
        h.send(NetCmd::GitDiffList {
            worktree: "/demo".into(),
            offset: 0,
            req: 1,
        });
        h.send(NetCmd::GitStage {
            worktree: "/demo".into(),
            paths: vec!["a.rs".into()],
            staged: true,
            req: 2,
        });
        h.until("the read, repeated", |t| {
            t.iter().any(|e| {
                matches!(
                    e,
                    NetEvent::GitDiffList {
                        req: 1,
                        result: Ok(_)
                    }
                )
            }) && t
                .iter()
                .any(|e| matches!(e, NetEvent::GitResult { req: 2, .. }))
        })
        .await;
        assert_eq!(
            requests_to(&d, "GET", path_of("git.diff")),
            2,
            "one refusal, one repeat"
        );
        let trace = h.trace.borrow().clone();
        let throttles: Vec<u64> = trace
            .iter()
            .filter_map(|e| match e {
                NetEvent::Throttled {
                    what,
                    retry_in_ms,
                    attempt: 1,
                } if what == "diff" => Some(*retry_in_ms),
                _ => None,
            })
            .collect();
        assert!(
            !throttles.is_empty(),
            "the user is shown a countdown: {trace:#?}"
        );
        assert!(
            throttles.windows(2).all(|w| w[0] > w[1]),
            "and it counts down: {throttles:?}"
        );
        assert!(
            throttles[0] <= 1_000,
            "the daemon's own default wait: {throttles:?}"
        );
        assert!(
            trace
                .iter()
                .any(|e| matches!(e, NetEvent::Throttled { retry_in_ms: 0, .. })),
            "and the countdown is cleared when the wait ends"
        );
        let stage = trace
            .iter()
            .find_map(|e| match e {
                NetEvent::GitResult { req: 2, result, .. } => Some(result.clone()),
                _ => None,
            })
            .unwrap();
        assert!(stage.expect_err("refused").is_rate_limited());
        assert_eq!(
            requests_to(&d, "POST", path_of("git.stage")),
            1,
            "a mutation is never repeated"
        );
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
}

#[test]
fn a_read_that_stays_rate_limited_gives_up_after_its_bound() {
    let d = scripted(Daemons::Old);
    {
        let mut st = d.0.lock().unwrap();
        for _ in 0..10 {
            st.faults.push(fault(
                "GET",
                path_of("git.diff"),
                Reply::Status(
                    429,
                    serde_json::json!({"error": "busy", "code": "rate_limited"}),
                ),
            ));
        }
    }
    run_local(async {
        let (h, driver) = live(&d).await;
        h.send(NetCmd::GitDiffList {
            worktree: "/demo".into(),
            offset: 0,
            req: 1,
        });
        h.until("the failure", |t| {
            t.iter().any(|e| {
                matches!(
                    e,
                    NetEvent::GitDiffList {
                        req: 1,
                        result: Err(_)
                    }
                )
            })
        })
        .await;
        assert_eq!(
            requests_to(&d, "GET", path_of("git.diff")),
            1 + crate::net::fault::MAX_READ_RETRIES as usize,
            "the first try and no more than the bound"
        );
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
}

#[test]
fn a_connection_that_breaks_after_a_mutation_was_written_is_an_unknown_outcome_but_a_read_is_just_an_error()
 {
    let d = scripted(Daemons::Old);
    {
        let mut st = d.0.lock().unwrap();
        st.faults
            .push(fault("POST", path_of("git.commit"), Reply::Broken));
        st.faults
            .push(fault("GET", path_of("git.diff"), Reply::Broken));
    }
    run_local(async {
        let (h, driver) = live(&d).await;
        h.send(NetCmd::GitCommit {
            worktree: "/demo".into(),
            message: "m".into(),
            expected_index_tree: None,
            req: 1,
        });
        h.send(NetCmd::GitDiffList {
            worktree: "/demo".into(),
            offset: 0,
            req: 2,
        });
        h.until("both answers", |t| {
            t.iter()
                .any(|e| matches!(e, NetEvent::GitResult { req: 1, .. }))
                && t.iter()
                    .any(|e| matches!(e, NetEvent::GitDiffList { req: 2, .. }))
        })
        .await;
        let trace = h.trace.borrow().clone();
        let commit = trace
            .iter()
            .find_map(|e| match e {
                NetEvent::GitResult { req: 1, result, .. } => Some(result.clone()),
                _ => None,
            })
            .unwrap();
        assert!(
            commit.expect_err("broken").is_outcome_unknown(),
            "the reply to a mutation may be lost with the connection"
        );
        let diff = trace
            .iter()
            .find_map(|e| match e {
                NetEvent::GitDiffList { req: 2, result } => Some(result.clone()),
                _ => None,
            })
            .unwrap();
        assert!(
            !diff.expect_err("broken").contains("outcome unknown"),
            "a read has no outcome to be unknown about"
        );
        assert_eq!(
            requests_to(&d, "POST", path_of("git.commit")),
            1,
            "never resent"
        );
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
}

#[test]
fn a_view_socket_refused_for_budget_is_retried_never_replaced_by_polling() {
    for status in [429, 0] {
        a_view_socket_refused_with(status);
    }
}

fn a_view_socket_refused_with(status: u16) {
    let d = scripted(Daemons::Stream);
    d.0.lock().unwrap().views_busy = Some((status, 1));
    run_local(async {
        let (h, crx, sink) = harness();
        let client = Client::new(Arc::new(Scripted(d.clone())));
        let driver =
            tokio::task::spawn_local(live::run(client, crx, sink, live::Programs::remote()));
        h.until("the roster, from the stream", |t| {
            t.iter().any(|e| is_view(e, &Topic::Sessions))
        })
        .await;
        {
            let st = d.0.lock().unwrap();
            assert_eq!(st.view_attempts, 2, "one refusal, then the stream");
            assert!(
                st.view_topics.contains("sessions"),
                "the stream carries the chrome, not a poll"
            );
        }
        assert_eq!(
            requests_to(&d, "GET", path_of("sessions.open")),
            0,
            "it never fell back to polling the list"
        );
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
}

/// Run the driver against a daemon that refuses the upgrade of `route` with a
/// coded 401 until `seen`, then give a (wrong) retry time to show itself.
/// Returns what the app was told and how often the socket was asked for.
fn refused_socket(
    route: &'static str,
    code: &str,
    seen: impl Fn(&NetEvent) -> bool,
) -> (Vec<NetEvent>, Daemon) {
    let d = scripted(Daemons::Stream);
    d.0.lock().unwrap().upgrade_refusals.insert(
        route,
        (
            401,
            serde_json::json!({ "error": "not this token", "code": code }),
        ),
    );
    let mut trace = Vec::new();
    run_local(async {
        let (h, crx, sink) = harness();
        let client = Client::new(Arc::new(Scripted(d.clone())));
        let driver = tokio::task::spawn_local(live::run(client, crx, sink, vec!["/bin/sh".into()]));
        h.until("the verdict on the token", |t| t.iter().any(&seen))
            .await;
        tokio::time::sleep(live::BACKOFF_MIN * 3).await;
        h.drain();
        trace = h.trace.borrow().clone();
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
    for e in &trace {
        assert!(
            !format!("{e:?}").contains("not this token"),
            "the refusal's body never reaches the user: {e:?}"
        );
    }
    (trace, d)
}

fn upgrades_refused(d: &Daemon, route: &str) -> u32 {
    let st = d.0.lock().unwrap();
    st.refused_upgrades.get(route).copied().unwrap_or(0)
}

#[test]
fn a_revoked_token_on_the_event_or_view_socket_is_unauthorized_and_never_retried() {
    for route in ["/v1/events", "/v1/views"] {
        let (trace, d) = refused_socket(route, "unauthorized", |e| {
            matches!(e, NetEvent::Unauthorized)
        });
        assert_eq!(
            trace
                .iter()
                .filter(|e| matches!(e, NetEvent::Unauthorized))
                .count(),
            1,
            "{route}: said once: {trace:#?}"
        );
        assert_eq!(upgrades_refused(&d, route), 1, "{route}: never retried");
        assert_eq!(
            requests_to(&d, "GET", path_of("sessions.list")),
            0,
            "{route}: and not replaced by polling"
        );
    }
}

#[test]
fn a_token_awaiting_approval_shows_the_waiting_state_and_keeps_asking() {
    let (trace, d) = refused_socket("/v1/events", "pending_approval", |e| {
        matches!(e, NetEvent::AwaitingApproval)
    });
    assert_eq!(
        trace
            .iter()
            .filter(|e| matches!(e, NetEvent::AwaitingApproval))
            .count(),
        1,
        "said once: {trace:#?}"
    );
    assert!(
        !trace.iter().any(|e| matches!(
            e,
            NetEvent::Unauthorized | NetEvent::Conn(ConnState::Failed(_))
        )),
        "a parked token is not a refused one: {trace:#?}"
    );
    assert!(
        upgrades_refused(&d, "/v1/events") >= 2,
        "it is asked for again, so an approval is noticed"
    );
}

#[test]
fn a_body_this_build_cannot_read_is_reported_once_and_requested_a_bounded_number_of_times() {
    let d = scripted(Daemons::Stream);
    d.0.lock().unwrap().malformed.insert("status".into());
    run_local(async {
        let (h, crx, sink) = harness();
        let client = Client::new(Arc::new(Scripted(d.clone())));
        let driver =
            tokio::task::spawn_local(live::run(client, crx, sink, live::Programs::remote()));
        h.until("the unreadable topic, and the rest", |t| {
            t.iter().any(|e| {
                matches!(
                    e,
                    NetEvent::View {
                        topic: Topic::Status,
                        body: ViewBody::Malformed,
                        ..
                    }
                )
            }) && t.iter().any(|e| is_view(e, &Topic::Sessions))
        })
        .await;
        // Long enough for the first retry (1 s) and not the second (2 s later).
        tokio::time::sleep(Duration::from_millis(2_500)).await;
        h.drain();
        let subscribes =
            d.0.lock()
                .unwrap()
                .subscribes
                .get("status")
                .copied()
                .unwrap_or(0);
        assert!(
            (1..=3).contains(&subscribes),
            "the unreadable topic is asked for at most a couple of times, not in a loop: {subscribes}"
        );
        let trace = h.trace.borrow().clone();
        let malformed = trace
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    NetEvent::View {
                        topic: Topic::Status,
                        body: ViewBody::Malformed,
                        ..
                    }
                )
            })
            .count();
        assert!(malformed >= 1);
        assert!(
            trace
                .iter()
                .any(|e| matches!(e, NetEvent::Notice(n) if n.contains("needs a newer app"))),
            "the library's own words reach the status line"
        );
        assert!(
            trace.iter().any(|e| is_view(e, &Topic::Worktrees)),
            "the other topics were not held up"
        );
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
}

#[test]
fn typing_across_a_slow_reconnect_sends_what_is_fresh_drops_what_is_stale_and_says_so_once() {
    let d = scripted(Daemons::Stream);
    d.0.lock().unwrap().attach_delay = Duration::from_millis(3_400);
    run_local(async {
        let (h, crx, sink) = harness();
        let client = Client::new(Arc::new(Scripted(d.clone())));
        let driver =
            tokio::task::spawn_local(live::run(client, crx, sink, live::Programs::remote()));
        let term = PaneTerm::new(4, 20);
        open_shell(&h, &term, 4, 20);
        h.until("attached", |t| attached_count(t) == 1).await;
        h.send(NetCmd::Input {
            pane: 1,
            bytes: b"before".to_vec(),
        });
        for _ in 0..2500 {
            if d.0.lock().unwrap().inputs == b"before" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        // The connection drops; the daemon is slow to take it back.
        d.0.lock()
            .unwrap()
            .attach_txs
            .last()
            .unwrap()
            .unbounded_send(WsIncoming::Closed {
                clean: false,
                reason: "reset".into(),
            })
            .unwrap();
        h.until("reconnecting", |t| {
            t.iter().any(|e| {
                matches!(
                    e,
                    NetEvent::PaneStatus {
                        pane: 1,
                        status: PaneStatus::Reconnecting(_)
                    }
                )
            })
        })
        .await;
        h.send(NetCmd::Input {
            pane: 1,
            bytes: b"stale".to_vec(),
        });
        // 3.2 s into the outage: older input is now past the library's bound, this is fresh.
        tokio::time::sleep(Duration::from_millis(3_200)).await;
        h.send(NetCmd::Input {
            pane: 1,
            bytes: b"fresh".to_vec(),
        });
        h.until("attached again", |t| attached_count(t) >= 2).await;
        for _ in 0..2500 {
            if d.0.lock().unwrap().inputs == b"beforefresh" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        h.settle().await;
        assert_eq!(
            d.0.lock().unwrap().inputs,
            b"beforefresh",
            "the stale keystrokes were dropped once, the fresh ones arrived in order"
        );
        let trace = h.trace.borrow().clone();
        let notices: Vec<&String> = trace
            .iter()
            .filter_map(|e| match e {
                NetEvent::Notice(n) if n.contains("stale") || n.contains("dropped") => Some(n),
                _ => None,
            })
            .collect();
        assert_eq!(
            notices.len(),
            1,
            "one place drops input, so the user is told once: {notices:?}"
        );
        assert!(
            notices[0].contains("reconnected") && notices[0].contains("pane 1"),
            "{notices:?}"
        );
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
}
