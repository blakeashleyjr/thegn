//! Core tests over a scripted in-memory transport, replaying the published
//! wire fixtures (`docs/api/fixtures/control-wire-v1/`).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::executor::block_on;
use thegn_proto::attach_stream::StreamError;
use thegn_proto::control::Scope;
use thegn_proto::control_wire::{EventDecoder, EventFrame, Hello, PROTO_VERSION, WireError};

use crate::*;

fn fixture(name: &str) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/api/fixtures/control-wire-v1")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// Split a `.stream` fixture into one WebSocket message per frame.
fn messages(stream: &[u8]) -> Vec<WsIncoming> {
    let mut d = EventDecoder::new();
    d.push(stream);
    d.drain()
        .unwrap()
        .iter()
        .map(|f| WsIncoming::Binary(f.encode()))
        .collect()
}

fn bin(frame: EventFrame) -> WsIncoming {
    WsIncoming::Binary(frame.encode())
}

fn hello() -> EventFrame {
    EventFrame::Hello(Hello {
        proto: PROTO_VERSION,
        proto_min: PROTO_VERSION,
        proto_max: PROTO_VERSION,
        server: "mock".into(),
        scopes: vec![Scope::Read, Scope::Write],
        features: vec!["mock-feature".into()],
        limits: Box::default(),
    })
}

fn hello_with_ack() -> EventFrame {
    let EventFrame::Hello(mut hello) = hello() else {
        unreachable!();
    };
    hello
        .features
        .push(thegn_proto::control_wire::FEATURE_INPUT_ACK_V1.into());
    EventFrame::Hello(hello)
}

fn snap(seq: u64) -> EventFrame {
    EventFrame::PaneSnapshot {
        session: "s1".into(),
        seq,
        cols: 80,
        rows: 24,
        bytes: b"screen".to_vec(),
    }
}

fn delta(seq: u64) -> EventFrame {
    EventFrame::PaneDelta {
        session: "s1".into(),
        seq,
        bytes: format!("d{seq}").into_bytes(),
    }
}

fn closed() -> WsIncoming {
    WsIncoming::Closed {
        clean: false,
        reason: "reset".into(),
    }
}

#[derive(Default)]
struct Log {
    paths: Vec<String>,
    sent: Vec<WsOutgoing>,
    sleeps: Vec<Duration>,
    requests: Vec<HttpRequest>,
}

/// Each `websocket` call takes the next script: either a connect error or the
/// messages that connection will deliver (then an unclean close).
struct Scripted {
    sockets: Mutex<VecDeque<Result<Vec<WsIncoming>, ClientError>>>,
    responses: Mutex<VecDeque<Result<HttpResponse, ClientError>>>,
    log: Arc<Mutex<Log>>,
}

impl Scripted {
    fn new(sockets: Vec<Result<Vec<WsIncoming>, ClientError>>) -> (Arc<Self>, Arc<Mutex<Log>>) {
        let log = Arc::new(Mutex::new(Log::default()));
        (
            Arc::new(Self {
                sockets: Mutex::new(sockets.into()),
                responses: Mutex::new(VecDeque::new()),
                log: log.clone(),
            }),
            log,
        )
    }

    fn http(responses: Vec<Result<HttpResponse, ClientError>>) -> (Arc<Self>, Arc<Mutex<Log>>) {
        let (t, log) = Self::new(vec![]);
        *t.responses.lock().unwrap() = responses.into();
        (t, log)
    }
}

struct ScriptedWs {
    incoming: VecDeque<WsIncoming>,
    log: Arc<Mutex<Log>>,
    send_fails: bool,
}

impl WsConnection for ScriptedWs {
    fn recv(&mut self) -> BoxFuture<'_, WsIncoming> {
        // Pop on poll, not on call: `recv` must be cancel-safe.
        Box::pin(async move { self.incoming.pop_front().unwrap_or_else(closed) })
    }

    fn send(&mut self, msg: WsOutgoing) -> BoxFuture<'_, Result<(), ClientError>> {
        self.log.lock().unwrap().sent.push(msg);
        let fails = self.send_fails;
        Box::pin(async move {
            if fails {
                Err(ClientError::Transport("broken pipe".into()))
            } else {
                Ok(())
            }
        })
    }
}

impl Transport for Scripted {
    fn request(&self, req: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, ClientError>> {
        self.log.lock().unwrap().requests.push(req);
        let resp = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("unscripted request");
        Box::pin(async move { resp })
    }

    fn websocket(&self, path: String) -> BoxFuture<'_, Result<Box<dyn WsConnection>, ClientError>> {
        self.log.lock().unwrap().paths.push(path);
        let script = self
            .sockets
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(ClientError::Connect("no more scripts".into())));
        let log = self.log.clone();
        Box::pin(async move {
            let incoming = script?;
            let send_fails = incoming
                .iter()
                .any(|m| matches!(m, WsIncoming::Text(t) if t == "FAIL-SENDS"));
            let incoming = incoming
                .into_iter()
                .filter(|m| !matches!(m, WsIncoming::Text(t) if t == "FAIL-SENDS"))
                .collect();
            Ok(Box::new(ScriptedWs {
                incoming,
                log,
                send_fails,
            }) as Box<dyn WsConnection>)
        })
    }

    fn sleep(&self, delay: Duration) -> BoxFuture<'_, ()> {
        self.log.lock().unwrap().sleeps.push(delay);
        // A frozen test clock moves only if the sleep future is polled: a timer
        // that loses a select must not age input.
        Box::pin(async move { crate::platform::test_clock::advance(delay) })
    }
}

fn fast() -> ReconnectPolicy {
    ReconnectPolicy {
        base: Duration::from_millis(1),
        max: Duration::from_millis(4),
        max_attempts: Some(3),
    }
}

fn client(t: Arc<Scripted>, policy: ReconnectPolicy) -> Client {
    crate::Client::new(t).with_reconnect(policy)
}

#[test]
fn call_json_with_forwards_options_and_marks_mutation_timeouts_unknown() {
    let (t, log) = Scripted::http(vec![Err(ClientError::RequestTimeout {
        timeout: Duration::from_secs(91),
    })]);
    block_on(async {
        let result = crate::Client::new(t)
            .call_json_with(
                "POST",
                "/v1/worktrees".into(),
                None,
                CallOptions {
                    timeout: Some(Duration::from_secs(91)),
                    idempotency_key: Some("client-key-1".into()),
                },
            )
            .await;
        assert_eq!(
            result,
            Err(ClientError::OutcomeUnknown {
                capability: "/v1/worktrees".into(),
            })
        );
    });
    let requests = &log.lock().unwrap().requests;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].timeout, Some(Duration::from_secs(91)));
    assert_eq!(requests[0].idempotency_key.as_deref(), Some("client-key-1"));
}

#[test]
fn a_read_timeout_remains_a_request_timeout() {
    let (t, _) = Scripted::http(vec![Err(ClientError::RequestTimeout {
        timeout: Duration::from_secs(12),
    })]);
    let result = block_on(crate::Client::new(t).call_json_with(
        "GET",
        "/v1/sessions".into(),
        None,
        CallOptions {
            timeout: Some(Duration::from_secs(12)),
            idempotency_key: None,
        },
    ));
    assert_eq!(
        result,
        Err(ClientError::RequestTimeout {
            timeout: Duration::from_secs(12),
        })
    );
}

#[test]
fn read_only_post_routes_keep_request_timeout_errors() {
    let timeout = ClientError::RequestTimeout {
        timeout: Duration::from_secs(5),
    };
    let (t, _) = Scripted::http(vec![
        Err(timeout.clone()),
        Err(timeout.clone()),
        Err(timeout.clone()),
    ]);
    block_on(async {
        let client = crate::Client::new(t);
        for path in [
            "/v1/search/query?worktree=%2Fw",
            "/v1/sessions/s1/wait",
            "/v1/automations/test",
        ] {
            assert_eq!(
                client
                    .call_json_with("POST", path.into(), None, CallOptions::default())
                    .await,
                Err(timeout.clone()),
                "{path} is read-only despite POST"
            );
        }
    });
}

/// A ticket mint is read-scoped and single-use: a retry just mints another, so
/// a timeout is a plain timeout, not an unknown outcome (the daemon's scope
/// policy decides, see `tests/mutating_classification.rs`).
#[test]
fn a_ticket_mint_timeout_is_a_plain_timeout() {
    let (t, _) = Scripted::http(vec![Err(ClientError::RequestTimeout {
        timeout: Duration::from_secs(5),
    })]);
    let result = block_on(crate::Client::new(t).call_json_with(
        "POST",
        "/v1/auth/ws-ticket".into(),
        None,
        CallOptions::default(),
    ));
    assert_eq!(
        result,
        Err(ClientError::RequestTimeout {
            timeout: Duration::from_secs(5),
        })
    );
}

#[test]
fn an_invalid_idempotency_key_is_rejected_before_transport() {
    let (t, log) = Scripted::http(vec![]);
    let result = block_on(crate::Client::new(t).call_json_with(
        "POST",
        "/v1/worktrees".into(),
        None,
        CallOptions {
            timeout: None,
            idempotency_key: Some("key\r\nX-Forged: yes".into()),
        },
    ));
    assert!(matches!(result, Err(ClientError::InvalidRequestOption(_))));
    assert!(log.lock().unwrap().requests.is_empty());
}

fn frame(item: Option<StreamItem>) -> EventFrame {
    match item {
        Some(StreamItem::Frame(f)) => f,
        other => panic!("expected a frame, got {other:?}"),
    }
}

#[test]
fn stale_delta_fixture_is_discarded() {
    let (t, log) = Scripted::new(vec![Ok(messages(&fixture("skew-stale-delta.stream")))]);
    block_on(async {
        let mut s = client(t, ReconnectPolicy::never())
            .attach("s1", AttachKind::Observer, 24, 80)
            .await
            .unwrap();
        assert!(matches!(
            frame(s.next().await.unwrap()),
            EventFrame::Hello(_)
        ));
        assert!(matches!(
            frame(s.next().await.unwrap()),
            EventFrame::PaneSnapshot { seq: 10, .. }
        ));
        assert!(matches!(
            frame(s.next().await.unwrap()),
            EventFrame::PaneDelta { seq: 11, .. }
        ));
        assert_eq!(s.discarded(), 1);
        assert_eq!(s.last_seq(), Some(11));
        // The script ends: an unclean close, not a session exit.
        assert!(matches!(s.next().await, Err(ClientError::Transport(_))));
        assert_eq!(s.next().await, Ok(None));
    });
    let paths = &log.lock().unwrap().paths;
    assert_eq!(paths.len(), 1);
    assert!(paths[0].starts_with("/v1/sessions/s1/attach?client_id=thegn-gui-"));
    assert!(paths[0].ends_with("&rows=24&cols=80&observer=true&history=true&caps=input-ack.v1"));
}

#[test]
fn missing_hello_fixture_fails_the_attach() {
    let (t, _) = Scripted::new(vec![Ok(messages(&fixture("skew-missing-hello.stream")))]);
    let err = block_on(client(t, fast()).attach("s1", AttachKind::Interactive, 1, 1))
        .err()
        .unwrap();
    assert_eq!(
        err,
        ClientError::Protocol(StreamError::MissingHello { first: "snapshot" })
    );
    assert!(!err.reconnects());
}

#[test]
fn unknown_tag_fixture_is_discarded_without_ending_the_stream() {
    let (t, log) = Scripted::new(vec![Ok(vec![
        bin(hello()),
        bin(snap(1)),
        WsIncoming::Binary(fixture("skew-unknown-tag.bin")),
        bin(delta(2)),
    ])]);
    block_on(async {
        let mut s = client(t, fast())
            .attach("s1", AttachKind::Interactive, 24, 80)
            .await
            .unwrap();
        s.next().await.unwrap();
        s.next().await.unwrap();
        assert!(matches!(
            s.next().await,
            Ok(Some(StreamItem::Frame(EventFrame::PaneDelta {
                seq: 2,
                ..
            })))
        ));
        assert_eq!(s.discarded(), 1);
    });
    assert_eq!(log.lock().unwrap().paths.len(), 1);
}

#[test]
fn truncated_fixture_is_a_decode_error() {
    let (t, _) = Scripted::new(vec![Ok(vec![
        bin(hello()),
        bin(snap(1)),
        WsIncoming::Binary(fixture("skew-truncated.bin")),
    ])]);
    block_on(async {
        let mut s = client(t, fast())
            .attach("s1", AttachKind::Interactive, 24, 80)
            .await
            .unwrap();
        s.next().await.unwrap();
        s.next().await.unwrap();
        assert!(matches!(
            s.next().await,
            Err(ClientError::Decode(WireError::TruncatedFrame { .. }))
        ));
    });
}

#[test]
fn version_mismatch_is_distinct() {
    let future = EventFrame::Hello(Hello {
        proto: PROTO_VERSION + 1,
        proto_min: PROTO_VERSION + 1,
        proto_max: PROTO_VERSION + 1,
        server: "new".into(),
        scopes: vec![],
        features: vec![],
        limits: Box::default(),
    });
    let (t, _) = Scripted::new(vec![Ok(vec![bin(future)])]);
    let err = block_on(client(t, fast()).attach("s1", AttachKind::Interactive, 1, 1))
        .err()
        .unwrap();
    assert_eq!(
        err,
        ClientError::VersionMismatch {
            server: "new".into(),
            server_proto: PROTO_VERSION + 1,
            client_proto: PROTO_VERSION,
        }
    );
    assert!(err.to_string().contains("restart the daemon"));
}

#[test]
fn a_pre_greeting_refusal_is_typed() {
    let (t, _) = Scripted::new(vec![Ok(vec![WsIncoming::Text(
        r#"{"error":"no such session"}"#.into(),
    )])]);
    let err = block_on(client(t, fast()).attach("gone", AttachKind::Interactive, 1, 1))
        .err()
        .unwrap();
    assert_eq!(err, ClientError::Refused("no such session".into()));
    let (t, _) = Scripted::new(vec![Ok(vec![WsIncoming::Text("plain".into())])]);
    let err = block_on(client(t, fast()).attach("gone", AttachKind::Interactive, 1, 1))
        .err()
        .unwrap();
    assert_eq!(err, ClientError::Refused("plain".into()));
}

#[test]
fn greeting_failures_are_typed() {
    let (t, _) = Scripted::new(vec![Ok(vec![WsIncoming::Oversized("big".into())])]);
    let err = block_on(client(t, fast()).attach("s1", AttachKind::Interactive, 1, 1))
        .err()
        .unwrap();
    assert_eq!(err, ClientError::Oversized("big".into()));
    let (t, _) = Scripted::new(vec![Ok(vec![])]);
    let err = block_on(client(t, fast()).attach("s1", AttachKind::Interactive, 1, 1))
        .err()
        .unwrap();
    assert!(matches!(err, ClientError::Transport(_)));
    let (t, _) = Scripted::new(vec![Err(ClientError::Connect("refused".into()))]);
    let err = block_on(client(t, fast()).attach("s1", AttachKind::Interactive, 1, 1))
        .err()
        .unwrap();
    assert_eq!(err, ClientError::Connect("refused".into()));
}

#[test]
fn reconnect_resnapshots_without_history_and_discards_stale_deltas() {
    // The scripted sleep, not the wall clock, moves reconnect time: otherwise
    // a millisecond boundary between a failure and the next poll skips the
    // sleep and `sleeps.len()` is 0 or 1.
    let _clock = crate::platform::test_clock::freeze();
    let (t, log) = Scripted::new(vec![
        Ok(vec![bin(hello()), bin(snap(5)), bin(delta(6)), closed()]),
        Err(ClientError::Connect("daemon restarting".into())),
        Ok(vec![
            bin(hello()),
            bin(snap(20)),
            bin(delta(20)),
            bin(delta(21)),
            bin(EventFrame::SessionExit {
                session: "s1".into(),
                code: Some(3),
            }),
            WsIncoming::Closed {
                clean: true,
                reason: "bye".into(),
            },
        ]),
    ]);
    block_on(async {
        let mut s = client(t, fast())
            .attach("s1", AttachKind::Interactive, 24, 80)
            .await
            .unwrap();
        assert!(s.supports("mock-feature"));
        assert!(s.client_id().unwrap().starts_with("thegn-gui-"));
        assert!(matches!(
            frame(s.next().await.unwrap()),
            EventFrame::Hello(_)
        ));
        assert!(matches!(
            frame(s.next().await.unwrap()),
            EventFrame::PaneSnapshot { seq: 5, .. }
        ));
        assert!(matches!(
            frame(s.next().await.unwrap()),
            EventFrame::PaneDelta { seq: 6, .. }
        ));
        let Some(StreamItem::Reconnecting {
            attempt: 1, cause, ..
        }) = s.next().await.unwrap()
        else {
            panic!("expected a reconnect notice");
        };
        assert!(matches!(cause, ClientError::Transport(_)));
        let Some(StreamItem::Reconnecting {
            attempt: 2, cause, ..
        }) = s.next().await.unwrap()
        else {
            panic!("expected a second reconnect notice");
        };
        assert_eq!(cause, ClientError::Connect("daemon restarting".into()));
        assert!(matches!(
            frame(s.next().await.unwrap()),
            EventFrame::Hello(_)
        ));
        assert!(matches!(
            frame(s.next().await.unwrap()),
            EventFrame::PaneSnapshot { seq: 20, .. }
        ));
        assert!(matches!(
            frame(s.next().await.unwrap()),
            EventFrame::PaneDelta { seq: 21, .. }
        ));
        assert_eq!(s.discarded(), 1);
        assert_eq!(
            frame(s.next().await.unwrap()),
            EventFrame::SessionExit {
                session: "s1".into(),
                code: Some(3)
            }
        );
        assert_eq!(s.phase(), StreamPhase::Ended);
        assert_eq!(s.next().await, Ok(None));
        assert_eq!(s.next().await, Ok(None));
    });
    let log = log.lock().unwrap();
    assert_eq!(log.paths.len(), 3);
    assert!(log.paths[0].ends_with("history=true&caps=input-ack.v1"));
    // Only a reconnect asks the daemon to keep the shared PTY's size.
    assert!(!log.paths[0].contains("resize="));
    assert!(log.paths[1].ends_with("history=false&resize=keep&caps=input-ack.v1"));
    assert!(log.paths[2].ends_with("history=false&resize=keep&caps=input-ack.v1"));
    // Delays are jittered into [50%, 100%] of the policy's 1 ms and 2 ms.
    assert_eq!(log.sleeps.len(), 2);
    for (slept, full) in log.sleeps.iter().zip([1u64, 2]) {
        let full = Duration::from_millis(full);
        assert!(
            *slept >= full / 2 && *slept <= full,
            "{slept:?} vs {full:?}"
        );
    }
}

/// The sequenced envelope input rides in once Hello advertised input acks.
fn acked_input(seq: u64, bytes: &[u8]) -> WsOutgoing {
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
    WsOutgoing::Text(serde_json::json!({ "type": "input", "b64": b64, "seq": seq }).to_string())
}

#[test]
fn queued_and_unacked_input_is_dropped_after_a_suspend() {
    let _clock = crate::platform::test_clock::freeze();
    let (t, log) = Scripted::new(vec![
        Ok(vec![bin(hello_with_ack()), bin(snap(1))]),
        Ok(vec![bin(hello_with_ack()), bin(snap(2))]),
    ]);
    block_on(async {
        let mut s = client(t, fast())
            .attach("s1", AttachKind::Interactive, 24, 80)
            .await
            .unwrap();
        assert!(matches!(
            frame(s.next().await.unwrap()),
            EventFrame::Hello(_)
        ));
        assert!(matches!(
            frame(s.next().await.unwrap()),
            EventFrame::PaneSnapshot { seq: 1, .. }
        ));
        s.sender().send_input(b"make deploy\r".to_vec()).unwrap();
        assert!(matches!(
            s.next().await.unwrap(),
            Some(StreamItem::Reconnecting { .. })
        ));
        s.sender().send_input(b"y".to_vec()).unwrap();
        crate::platform::test_clock::suspend(Duration::from_secs(3_600));

        assert!(matches!(
            frame(s.next().await.unwrap()),
            EventFrame::Hello(_)
        ));
        assert_eq!(
            s.next().await.unwrap(),
            Some(StreamItem::Notice {
                code: Some("input_dropped".into()),
                message: "dropped 2 stale queued input message(s)".into(),
            })
        );
    });
    assert_eq!(
        log.lock().unwrap().sent,
        vec![acked_input(1, b"make deploy\r")]
    );
}

#[test]
fn queued_input_without_a_suspend_is_replayed_after_reconnect() {
    let _clock = crate::platform::test_clock::freeze();
    let (t, log) = Scripted::new(vec![
        Ok(vec![bin(hello_with_ack()), bin(snap(1))]),
        Ok(vec![bin(hello_with_ack()), bin(snap(2))]),
    ]);
    block_on(async {
        let mut s = client(t, fast())
            .attach("s1", AttachKind::Interactive, 24, 80)
            .await
            .unwrap();
        s.next().await.unwrap();
        s.next().await.unwrap();
        s.sender().send_input(b"make deploy\r".to_vec()).unwrap();
        assert!(matches!(
            s.next().await.unwrap(),
            Some(StreamItem::Reconnecting { .. })
        ));
        s.sender().send_input(b"y".to_vec()).unwrap();

        assert!(matches!(
            frame(s.next().await.unwrap()),
            EventFrame::Hello(_)
        ));
        assert!(matches!(
            frame(s.next().await.unwrap()),
            EventFrame::PaneSnapshot { seq: 2, .. }
        ));
        assert!(matches!(
            s.next().await.unwrap(),
            Some(StreamItem::Reconnecting { .. })
        ));
    });
    assert_eq!(
        log.lock().unwrap().sent,
        vec![
            // Unacknowledged, so it is replayed under its original number.
            acked_input(1, b"make deploy\r"),
            acked_input(1, b"make deploy\r"),
            acked_input(2, b"y"),
        ]
    );
}

#[test]
fn reconnects_stop_when_the_policy_is_exhausted() {
    let (t, _) = Scripted::new(vec![Ok(vec![bin(hello()), bin(snap(1)), closed()])]);
    block_on(async {
        let mut s = client(
            t,
            ReconnectPolicy {
                max_attempts: Some(1),
                ..fast()
            },
        )
        .attach("s1", AttachKind::Interactive, 24, 80)
        .await
        .unwrap();
        s.next().await.unwrap();
        s.next().await.unwrap();
        assert!(matches!(
            s.next().await,
            Ok(Some(StreamItem::Reconnecting { attempt: 1, .. }))
        ));
        // The only script is used up: the reconnect fails to connect.
        assert_eq!(
            s.next().await,
            Err(ClientError::Connect("no more scripts".into()))
        );
        assert_eq!(s.next().await, Ok(None));
    });
}

#[test]
fn a_gap_reconnects_for_a_resnapshot() {
    let (t, log) = Scripted::new(vec![
        Ok(vec![bin(hello()), bin(snap(1)), bin(delta(5))]),
        Ok(vec![bin(hello()), bin(snap(9))]),
    ]);
    block_on(async {
        let mut s = client(t, fast())
            .attach("s1", AttachKind::Interactive, 24, 80)
            .await
            .unwrap();
        s.next().await.unwrap();
        s.next().await.unwrap();
        let Some(StreamItem::Reconnecting { cause, .. }) = s.next().await.unwrap() else {
            panic!("expected a reconnect");
        };
        assert_eq!(
            cause,
            ClientError::Protocol(StreamError::SequenceGap {
                expected: 2,
                got: 5
            })
        );
        assert!(matches!(
            frame(s.next().await.unwrap()),
            EventFrame::Hello(_)
        ));
        assert!(matches!(
            frame(s.next().await.unwrap()),
            EventFrame::PaneSnapshot { seq: 9, .. }
        ));
    });
    assert_eq!(log.lock().unwrap().paths.len(), 2);
}

#[test]
fn mid_stream_oversize_is_fatal() {
    let (t, _) = Scripted::new(vec![Ok(vec![
        bin(hello()),
        WsIncoming::Oversized("2 MiB".into()),
    ])]);
    block_on(async {
        let mut s = client(t, fast())
            .attach("s1", AttachKind::Interactive, 24, 80)
            .await
            .unwrap();
        s.next().await.unwrap();
        assert_eq!(s.next().await, Err(ClientError::Oversized("2 MiB".into())));
    });
}

#[test]
fn a_mid_stream_refusal_is_a_notice_and_the_stream_continues() {
    let (t, _) = Scripted::new(vec![Ok(vec![
        bin(hello()),
        bin(snap(1)),
        WsIncoming::Text(r#"{"error":"observer is read-only","code":"no_scope"}"#.into()),
        WsIncoming::Text("plain words".into()),
        bin(delta(2)),
    ])]);
    block_on(async {
        let mut s = client(t, fast())
            .attach("s1", AttachKind::Interactive, 24, 80)
            .await
            .unwrap();
        s.next().await.unwrap();
        s.next().await.unwrap();
        assert_eq!(
            s.next().await.unwrap(),
            Some(StreamItem::Notice {
                code: Some("no_scope".into()),
                message: "observer is read-only".into()
            })
        );
        assert_eq!(
            s.next().await.unwrap(),
            Some(StreamItem::Notice {
                code: None,
                message: "plain words".into()
            })
        );
        assert!(matches!(
            frame(s.next().await.unwrap()),
            EventFrame::PaneDelta { seq: 2, .. }
        ));
    });
}

#[test]
fn an_observer_sender_is_read_only_and_queues_nothing() {
    let (t, log) = Scripted::new(vec![Ok(vec![bin(hello()), bin(snap(1))])]);
    block_on(async {
        let mut s = client(t, ReconnectPolicy::never())
            .attach("s1", AttachKind::Observer, 24, 80)
            .await
            .unwrap();
        let sender = s.sender();
        assert_eq!(sender.send_input(b"x".to_vec()), Err(ClientError::ReadOnly));
        assert_eq!(sender.resize(10, 10), Err(ClientError::ReadOnly));
        s.next().await.unwrap();
        s.next().await.unwrap();
    });
    assert!(
        log.lock().unwrap().sent.is_empty(),
        "nothing reached the wire"
    );
    // An interactive attach still takes input.
    let (t, _) = Scripted::new(vec![Ok(vec![bin(hello())])]);
    block_on(async {
        let s = client(t, ReconnectPolicy::never())
            .attach("s1", AttachKind::Interactive, 24, 80)
            .await
            .unwrap();
        assert_eq!(s.sender().send_input(b"x".to_vec()), Ok(()));
    });
}

/// A daemon that greets and then closes, forever: the attempt count must keep
/// climbing to the policy's end, never reset by the greeting alone.
#[test]
fn a_greet_then_close_storm_keeps_backing_off() {
    // See `reconnect_resnapshots_without_history_and_discards_stale_deltas`.
    let _clock = crate::platform::test_clock::freeze();
    let scripts = (0..8).map(|_| Ok(vec![bin(hello())])).collect();
    let (t, log) = Scripted::new(scripts);
    let policy = ReconnectPolicy {
        base: Duration::from_millis(1),
        max: Duration::from_millis(8),
        max_attempts: Some(5),
    };
    block_on(async {
        let mut s = client(t, policy)
            .attach("s1", AttachKind::Observer, 24, 80)
            .await
            .unwrap();
        assert!(matches!(
            frame(s.next().await.unwrap()),
            EventFrame::Hello(_)
        ));
        let mut attempts = Vec::new();
        loop {
            match s.next().await {
                Ok(Some(StreamItem::Reconnecting { attempt, .. })) => attempts.push(attempt),
                Ok(Some(StreamItem::Frame(EventFrame::Hello(_)))) => {}
                Err(e) => {
                    assert!(matches!(e, ClientError::Transport(_)), "{e:?}");
                    break;
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(attempts, vec![1, 2, 3, 4, 5]);
    });
    let sleeps = log.lock().unwrap().sleeps.clone();
    assert_eq!(sleeps.len(), 5);
    for (slept, attempt) in sleeps.iter().zip(1u32..) {
        let full = policy.delay(attempt).unwrap();
        assert!(
            *slept >= full / 2 && *slept <= full,
            "attempt {attempt}: {slept:?}"
        );
    }
}

#[test]
fn input_and_resize_ride_the_attach_and_resize_sticks_across_reconnect() {
    let (t, log) = Scripted::new(vec![
        Ok(vec![bin(hello()), bin(snap(1))]),
        Ok(vec![bin(hello()), bin(snap(2))]),
    ]);
    block_on(async {
        let mut s = client(t, fast())
            .attach("s1", AttachKind::Interactive, 24, 80)
            .await
            .unwrap();
        let tx = s.sender();
        tx.send_input(b"ls\r".to_vec()).unwrap();
        tx.resize(50, 132).unwrap();
        s.next().await.unwrap(); // hello (pending, before any I/O)
        s.next().await.unwrap(); // snapshot, after both sends flushed
        assert!(matches!(
            s.next().await,
            Ok(Some(StreamItem::Reconnecting { .. }))
        ));
        s.next().await.unwrap(); // hello
        s.next().await.unwrap(); // snapshot, after the resend
    });
    let log = log.lock().unwrap();
    // The first socket died with nothing proving the resize arrived, so the
    // reconnect sends it again.
    assert_eq!(
        log.sent,
        vec![
            WsOutgoing::Binary(b"ls\r".to_vec()),
            resize_msg(50, 132),
            resize_msg(50, 132),
        ]
    );
    assert!(log.paths[1].contains("&rows=50&cols=132&"));
}

fn resize_msg(rows: u16, cols: u16) -> WsOutgoing {
    WsOutgoing::Text(format!(
        r#"{{"type":"resize","rows":{rows},"cols":{cols}}}"#
    ))
}

/// Attach at 24x80, lose the connection after `first`, run `offline` between
/// `Reconnecting` and the next `Hello`, then read on until the second loss.
/// Returns what was sent after the first loss, and the reconnect's path.
fn sent_after_reconnect(
    first: Vec<WsIncoming>,
    online: impl FnOnce(&StreamSender),
    offline: impl FnOnce(&StreamSender),
) -> (Vec<WsOutgoing>, String) {
    let _clock = crate::platform::test_clock::freeze();
    let (t, log) = Scripted::new(vec![
        Ok(first),
        Ok(vec![bin(hello_with_ack()), bin(snap(9))]),
    ]);
    let before = block_on(async {
        let mut s = client(t, fast())
            .attach("s1", AttachKind::Interactive, 24, 80)
            .await
            .unwrap();
        let tx = s.sender();
        online(&tx);
        while !matches!(
            s.next().await.unwrap(),
            Some(StreamItem::Reconnecting { .. })
        ) {}
        let before = log.lock().unwrap().sent.len();
        offline(&tx);
        assert!(matches!(
            frame(s.next().await.unwrap()),
            EventFrame::Hello(_)
        ));
        while !matches!(
            s.next().await.unwrap(),
            Some(StreamItem::Reconnecting { .. })
        ) {}
        before
    });
    let log = log.lock().unwrap();
    (log.sent[before..].to_vec(), log.paths[1].clone())
}

#[test]
fn a_resize_while_disconnected_is_sent_once_after_the_greeting() {
    let (sent, path) = sent_after_reconnect(
        vec![bin(hello_with_ack()), bin(snap(1))],
        |_| {},
        |tx| {
            tx.send_input(b"y".to_vec()).unwrap();
            tx.resize(40, 100).unwrap();
            tx.resize(50, 132).unwrap();
        },
    );
    // Only the latest size, and ahead of the replayed input.
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[0], resize_msg(50, 132));
    assert!(matches!(&sent[1], WsOutgoing::Text(t) if t.contains(r#""type":"input""#)));
    assert!(
        path.contains("&resize=keep"),
        "the attach still keeps the size"
    );
}

#[test]
fn a_reconnect_without_a_size_change_sends_no_resize() {
    let first = || vec![bin(hello_with_ack()), bin(snap(1))];
    let (sent, _) = sent_after_reconnect(first(), |_| {}, |_| {});
    assert_eq!(sent, vec![]);
    // Resized and back while disconnected: the daemon still has this size.
    let (sent, _) = sent_after_reconnect(
        first(),
        |_| {},
        |tx| {
            tx.resize(50, 132).unwrap();
            tx.resize(24, 80).unwrap();
        },
    );
    assert_eq!(sent, vec![]);
}

#[test]
fn a_resize_the_daemon_is_known_to_have_is_not_sent_again() {
    // The acknowledgement of input written after the resize proves it.
    let (sent, _) = sent_after_reconnect(
        vec![
            bin(hello_with_ack()),
            bin(snap(1)),
            bin(EventFrame::InputAck { seq: 1 }),
        ],
        |tx| {
            tx.resize(50, 132).unwrap();
            tx.send_input(b"y".to_vec()).unwrap();
        },
        |_| {},
    );
    assert_eq!(sent, vec![]);
    // The acknowledgement of earlier input does not.
    let (sent, _) = sent_after_reconnect(
        vec![
            bin(hello_with_ack()),
            bin(snap(1)),
            bin(EventFrame::InputAck { seq: 1 }),
        ],
        |tx| {
            tx.send_input(b"y".to_vec()).unwrap();
            tx.resize(50, 132).unwrap();
        },
        |_| {},
    );
    assert_eq!(sent, vec![resize_msg(50, 132)]);
}

#[test]
fn a_snapshot_already_in_flight_does_not_prove_a_resize() {
    // The daemon took the 24x80 snapshot before it read either resize, and may
    // have read only the first one before the connection died.
    let (sent, _) = sent_after_reconnect(
        vec![bin(hello_with_ack()), bin(snap(1))],
        |tx| {
            tx.resize(50, 132).unwrap();
            tx.resize(24, 80).unwrap();
        },
        |_| {},
    );
    assert_eq!(sent, vec![resize_msg(24, 80)]);
}

#[test]
fn repeating_a_known_size_keeps_it_known() {
    // No proof of the repeat arrives, and none is needed: a resend could undo
    // another client's newer size.
    let (sent, _) = sent_after_reconnect(
        vec![bin(hello_with_ack()), bin(snap(1))],
        |tx| tx.resize(24, 80).unwrap(),
        |_| {},
    );
    assert_eq!(sent, vec![]);
}

#[test]
fn a_resize_racing_the_reconnect_is_sent_once() {
    let _clock = crate::platform::test_clock::freeze();
    let (t, log) = Scripted::new(vec![
        Ok(vec![bin(hello_with_ack()), bin(snap(1))]),
        Ok(vec![bin(hello_with_ack()), bin(snap(9))]),
    ]);
    block_on(async {
        let mut s = client(t, fast())
            .attach("s1", AttachKind::Interactive, 24, 80)
            .await
            .unwrap();
        while !matches!(
            s.next().await.unwrap(),
            Some(StreamItem::Reconnecting { .. })
        ) {}
        let tx = s.sender();
        tx.resize(40, 100).unwrap();
        let (handle_tx, handle_rx) = std::sync::mpsc::channel();
        crate::stream::MID_RESTAGE.set(Some(Box::new(move || {
            let sender = std::thread::spawn(move || tx.resize(50, 132));
            std::thread::sleep(Duration::from_millis(50));
            assert!(
                !sender.is_finished(),
                "a resize must not land between the discard and the resend"
            );
            handle_tx.send(sender).unwrap();
        })));
        assert!(matches!(
            frame(s.next().await.unwrap()),
            EventFrame::Hello(_)
        ));
        handle_rx.recv().unwrap().join().unwrap().unwrap();
        while !matches!(
            s.next().await.unwrap(),
            Some(StreamItem::Reconnecting { .. })
        ) {}
    });
    assert_eq!(
        log.lock().unwrap().sent,
        vec![resize_msg(40, 100), resize_msg(50, 132)]
    );
}

#[test]
fn a_failed_send_is_a_transport_loss() {
    let (t, _) = Scripted::new(vec![Ok(vec![
        WsIncoming::Text("FAIL-SENDS".into()),
        bin(hello()),
        bin(snap(1)),
    ])]);
    block_on(async {
        let mut s = client(t, ReconnectPolicy::never())
            .attach("s1", AttachKind::Interactive, 24, 80)
            .await
            .unwrap();
        s.next().await.unwrap();
        s.sender().send_input(b"x".to_vec()).unwrap();
        assert_eq!(
            s.next().await,
            Err(ClientError::Transport("broken pipe".into()))
        );
        assert_eq!(
            s.sender().send_input(b"y".to_vec()),
            Ok(()),
            "the queue outlives the connection"
        );
    });
}

#[test]
fn detach_closes_the_socket() {
    let (t, log) = Scripted::new(vec![Ok(vec![bin(hello()), bin(snap(1))])]);
    block_on(async {
        let s = client(t, fast())
            .attach("s1", AttachKind::Interactive, 24, 80)
            .await
            .unwrap();
        s.detach().await.unwrap();
    });
    assert_eq!(log.lock().unwrap().sent, vec![WsOutgoing::Close]);

    // A detach after the connection broke is still a successful detach.
    let (t, _) = Scripted::new(vec![Ok(vec![
        WsIncoming::Text("FAIL-SENDS".into()),
        bin(hello()),
    ])]);
    block_on(async {
        let s = client(t, fast())
            .attach("s1", AttachKind::Interactive, 24, 80)
            .await
            .unwrap();
        s.detach().await.unwrap();
    });
}

#[test]
fn the_event_feed_rejects_pane_frames_and_input() {
    let (t, log) = Scripted::new(vec![Ok(vec![
        bin(hello()),
        bin(EventFrame::Sessions),
        bin(EventFrame::Lagged { missed: 2 }),
        bin(snap(1)),
    ])]);
    block_on(async {
        let filter = FeedFilter::parse(Some("sessions,exit"), Some("a b"), true).unwrap();
        let mut s = client(t, ReconnectPolicy::never())
            .subscribe_events(&filter)
            .await
            .unwrap();
        assert_eq!(s.client_id(), None);
        assert_eq!(
            s.sender().send_input(b"x".to_vec()),
            Err(ClientError::Unsupported(
                "input and resize on the event feed"
            ))
        );
        assert!(s.sender().resize(1, 1).is_err());
        assert!(matches!(
            frame(s.next().await.unwrap()),
            EventFrame::Hello(_)
        ));
        assert_eq!(frame(s.next().await.unwrap()), EventFrame::Sessions);
        assert_eq!(
            frame(s.next().await.unwrap()),
            EventFrame::Lagged { missed: 2 }
        );
        assert!(matches!(
            s.next().await,
            Err(ClientError::Protocol(StreamError::UnexpectedFrame {
                kind: "snapshot",
                ..
            }))
        ));
    });
    assert_eq!(
        log.lock().unwrap().paths[0],
        "/v1/events?kinds=sessions%2Cexit&session=a%20b&signal_lag=1&caps=input-ack.v1"
    );
    let (t, log) = Scripted::new(vec![Ok(vec![bin(hello())])]);
    block_on(client(t, fast()).subscribe_events(&FeedFilter::default())).unwrap();
    assert_eq!(log.lock().unwrap().paths[0], "/v1/events?caps=input-ack.v1");
}

fn ok(body: &str) -> Result<HttpResponse, ClientError> {
    Ok(HttpResponse {
        status: 200,
        body: body.as_bytes().to_vec(),
    })
}

#[test]
fn rpc_calls_build_the_documented_requests() {
    let (t, log) = Scripted::http(vec![
        ok(
            r#"{"sessions":[{"id":"s1","program":"sh","rows":24,"cols":80,"attached_clients":1,"created_at_ms":5,"future_field":true}]}"#,
        ),
        ok(r#"{"sent":true}"#),
        ok(r#"{"resized":true}"#),
        ok(r#"{"detached":true}"#),
    ]);
    let c = client(t, fast());
    block_on(async {
        let sessions = c.list_sessions().await.unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "s1");
        assert_eq!((sessions[0].rows, sessions[0].cols), (24, 80));
        c.send_input("s/1", b"hi\r").await.unwrap();
        c.resize("s1", 30, 100).await.unwrap();
        c.detach("s1", "cid").await.unwrap();
    });
    let log = log.lock().unwrap();
    let r = &log.requests;
    assert_eq!((r[0].method, r[0].path.as_str()), ("GET", "/v1/sessions"));
    assert_eq!(r[0].body, None);
    assert_eq!(
        (r[1].method, r[1].path.as_str()),
        ("POST", "/v1/sessions/s%2F1/input")
    );
    assert_eq!(r[1].body.as_deref(), Some(&br#"{"b64":"aGkN"}"#[..]));
    assert_eq!(r[2].path, "/v1/sessions/s1/resize");
    assert_eq!(
        r[2].body.as_deref(),
        Some(&br#"{"rows":30,"cols":100}"#[..])
    );
    assert_eq!(r[3].path, "/v1/sessions/s1/detach");
    assert_eq!(r[3].body.as_deref(), Some(&br#"{"client_id":"cid"}"#[..]));
}

#[test]
fn rpc_errors_are_typed() {
    let (t, _) = Scripted::http(vec![
        Ok(HttpResponse {
            status: 403,
            body: br#"{"error":"needs write","code":"forbidden"}"#.to_vec(),
        }),
        ok("not json"),
        Err(ClientError::Connect("down".into())),
    ]);
    let c = client(t, fast());
    block_on(async {
        assert_eq!(
            c.resize("s1", 1, 1).await,
            Err(ClientError::Http {
                status: 403,
                code: Some("forbidden".into()),
                message: "needs write".into()
            })
        );
        assert!(matches!(
            c.list_sessions().await,
            Err(ClientError::InvalidResponse(_))
        ));
        assert_eq!(
            c.list_sessions().await,
            Err(ClientError::Connect("down".into()))
        );
    });
}

#[test]
fn errors_classify_and_display() {
    let cases: Vec<(ClientError, bool, &str)> = vec![
        (ClientError::Connect("x".into()), true, "cannot connect"),
        (ClientError::Transport("x".into()), true, "lost"),
        (
            ClientError::RequestTimeout {
                timeout: Duration::from_secs(1),
            },
            false,
            "timed out",
        ),
        (
            ClientError::OutcomeUnknown {
                capability: "/v1/worktrees".into(),
            },
            false,
            "outcome unknown",
        ),
        (
            ClientError::Decode(WireError::UnknownTag(200)),
            false,
            "tag 200",
        ),
        (
            ClientError::VersionMismatch {
                server: "s".into(),
                server_proto: 2,
                client_proto: 1,
            },
            false,
            "protocol 2",
        ),
        (
            ClientError::Protocol(StreamError::DuplicateHello),
            false,
            "violation",
        ),
        (
            ClientError::Protocol(StreamError::SequenceGap {
                expected: 1,
                got: 3,
            }),
            true,
            "gap",
        ),
        (ClientError::Refused("r".into()), false, "refused: r"),
        (ClientError::Oversized("o".into()), false, "too large"),
        (
            ClientError::Http {
                status: 500,
                code: None,
                message: "m".into(),
            },
            false,
            "error 500: m",
        ),
        (
            ClientError::Http {
                status: 403,
                code: Some("forbidden".into()),
                message: "m".into(),
            },
            false,
            "(forbidden)",
        ),
        (ClientError::InvalidResponse("i".into()), false, "invalid"),
        (ClientError::Unsupported("u"), false, "not supported: u"),
        (ClientError::Closed, false, "ended"),
    ];
    for (err, reconnects, needle) in cases {
        assert_eq!(err.reconnects(), reconnects, "{err:?}");
        assert!(err.to_string().contains(needle), "{err} lacks {needle}");
    }
    assert_eq!(
        ClientError::from(StreamError::TransportClosed {
            reason: "eof".into()
        }),
        ClientError::Transport("eof".into())
    );
}

#[test]
fn endpoint_debug_redacts_the_token() {
    let e = Endpoint::Tcp {
        addr: "h:1".into(),
        token: "secret".into(),
    };
    let text = format!("{e:?}");
    assert!(text.contains("h:1") && !text.contains("secret"));
    assert!(format!("{:?}", Endpoint::Unix("/s".into())).contains("/s"));
    assert!(default_transport(e).is_ok());
    assert!(Client::connect(Endpoint::Unix("/s".into())).is_ok());
    assert_eq!(
        crate::Client::new(Scripted::new(vec![]).0)
            .with_reconnect(ReconnectPolicy::never())
            .reconnect_policy(),
        ReconnectPolicy::never()
    );
}

// --- the view stream ---------------------------------------------------------

fn view_snap(topic: &str, rev: u64, body: &str) -> EventFrame {
    EventFrame::ViewSnapshot {
        topic: topic.into(),
        epoch: 1,
        incarnation: 1,
        rev,
        schema: 1,
        stale: false,
        stale_since_ms: None,
        body: body.into(),
    }
}

fn view_delta(topic: &str, base_rev: u64, rev: u64, body: &str) -> EventFrame {
    EventFrame::ViewDelta {
        topic: topic.into(),
        epoch: 1,
        incarnation: 1,
        base_rev,
        rev,
        body: body.into(),
    }
}

/// The text messages the client wrote, in order.
fn texts(log: &Arc<Mutex<Log>>) -> Vec<String> {
    log.lock()
        .unwrap()
        .sent
        .iter()
        .filter_map(|m| match m {
            WsOutgoing::Text(t) => Some(t.clone()),
            _ => None,
        })
        .collect()
}

async fn next_view(s: &mut ViewStream) -> ViewEvent {
    s.next().await.unwrap().expect("an event")
}

#[test]
fn views_subscribe_then_fold_snapshots_and_deltas_into_the_cache() {
    let (t, log) = Scripted::new(vec![Ok(vec![
        bin(hello()),
        bin(view_snap("status", 1, r#"{"session_count":1}"#)),
        bin(view_snap(
            "panel:%2Fw",
            4,
            r#"{"worktree":"/w","git":{"state":"not_configured"}}"#,
        )),
        bin(view_delta("status", 1, 2, r#"{"session_count":2}"#)),
        bin(EventFrame::ViewGone {
            topic: "panel:%2Fw".into(),
            epoch: 1,
            incarnation: 1,
        }),
    ])]);
    block_on(async {
        let topics = [TopicId::Status, TopicId::Panel("/w".into())];
        let mut s = client(t, ReconnectPolicy::never())
            .subscribe_views(&topics)
            .await
            .unwrap();
        assert!(matches!(next_view(&mut s).await, ViewEvent::Hello(_)));
        assert!(s.hello().is_some());
        assert_eq!(next_view(&mut s).await, ViewEvent::Updated(TopicId::Status));
        assert_eq!(s.cache().status().unwrap().session_count, 1);
        assert_eq!(
            next_view(&mut s).await,
            ViewEvent::Updated(TopicId::Panel("/w".into()))
        );
        assert_eq!(s.cache().panel("/w").unwrap().worktree, "/w");
        assert_eq!(next_view(&mut s).await, ViewEvent::Updated(TopicId::Status));
        assert_eq!(s.cache().status().unwrap().session_count, 2);
        assert_eq!(s.cache().rev(&TopicId::Status), Some(2));
        assert_eq!(
            next_view(&mut s).await,
            ViewEvent::Removed(TopicId::Panel("/w".into()))
        );
        assert!(s.cache().panel("/w").is_none());
    });
    assert_eq!(log.lock().unwrap().paths[0], "/v1/views?caps=input-ack.v1");
}

#[test]
fn views_send_one_subscribe_for_the_initial_topics() {
    let (t, log) = Scripted::new(vec![Ok(vec![bin(hello())])]);
    block_on(async {
        let _s = client(t, ReconnectPolicy::never())
            .subscribe_views(&[TopicId::Sessions, TopicId::Panel("/a b".into())])
            .await
            .unwrap();
    });
    assert_eq!(
        texts(&log),
        vec![r#"{"type":"subscribe","topics":["sessions","panel:%2Fa%20b"]}"#]
    );
    // Nothing subscribed: nothing sent.
    let (t, log) = Scripted::new(vec![Ok(vec![bin(hello())])]);
    block_on(client(t, ReconnectPolicy::never()).subscribe_views(&[])).unwrap();
    assert!(texts(&log).is_empty());
}

#[test]
fn a_missed_delta_resubscribes_and_the_snapshot_repairs_the_cache() {
    let (t, log) = Scripted::new(vec![Ok(vec![
        bin(hello()),
        bin(view_snap("status", 1, r#"{"session_count":1}"#)),
        // rev 2 was lost: the delta at 3 is based on 2.
        bin(view_delta("status", 2, 3, r#"{"session_count":3}"#)),
        // The daemon answers the resubscribe with a fresh snapshot.
        bin(view_snap("status", 3, r#"{"session_count":3}"#)),
    ])]);
    block_on(async {
        let mut s = client(t, ReconnectPolicy::never())
            .subscribe_views(&[TopicId::Status])
            .await
            .unwrap();
        next_view(&mut s).await; // hello
        next_view(&mut s).await; // snapshot rev 1
        // The broken delta is swallowed; the caller sees the repair.
        assert_eq!(next_view(&mut s).await, ViewEvent::Updated(TopicId::Status));
        assert_eq!(s.cache().rev(&TopicId::Status), Some(3));
        assert_eq!(s.cache().status().unwrap().session_count, 3);
    });
    assert_eq!(
        texts(&log),
        vec![
            r#"{"type":"subscribe","topics":["status"]}"#,
            r#"{"type":"subscribe","topics":["status"]}"#,
        ],
        "the second subscribe is the resync request"
    );
}

#[test]
fn a_reconnect_resubscribes_every_held_topic_and_replaces_the_data() {
    let (t, log) = Scripted::new(vec![
        Ok(vec![
            bin(hello()),
            bin(view_snap("sessions", 5, r#"{"sessions":[]}"#)),
        ]),
        Ok(vec![
            bin(hello()),
            bin(view_snap(
                "sessions",
                1,
                r#"{"sessions":[],"truncated":true}"#,
            )),
        ]),
    ]);
    block_on(async {
        let mut s = client(t, fast())
            .subscribe_views(&[TopicId::Sessions])
            .await
            .unwrap();
        next_view(&mut s).await;
        next_view(&mut s).await;
        assert_eq!(s.cache().rev(&TopicId::Sessions), Some(5));
        // The scripted socket now closes: reconnecting, then a new greeting.
        assert!(matches!(
            next_view(&mut s).await,
            ViewEvent::Reconnecting { attempt: 1, .. }
        ));
        assert!(
            s.cache().sessions().is_some(),
            "the last data stays drawable while reconnecting"
        );
        assert_eq!(
            s.cache().is_stale(&TopicId::Sessions),
            Some(true),
            "but it is no longer confirmed"
        );
        assert!(matches!(next_view(&mut s).await, ViewEvent::Hello(_)));
        // A snapshot is unconditional, even one behind the old revision.
        assert_eq!(
            next_view(&mut s).await,
            ViewEvent::Updated(TopicId::Sessions)
        );
        assert_eq!(s.cache().rev(&TopicId::Sessions), Some(1));
        assert!(s.cache().sessions().unwrap().truncated);
        assert_eq!(s.cache().is_stale(&TopicId::Sessions), Some(false));
    });
    assert_eq!(
        texts(&log),
        vec![
            r#"{"type":"subscribe","topics":["sessions"]}"#,
            r#"{"type":"subscribe","topics":["sessions"]}"#
        ]
    );
    assert_eq!(
        log.lock().unwrap().paths,
        vec!["/v1/views?caps=input-ack.v1", "/v1/views?caps=input-ack.v1"]
    );
}

#[test]
fn topics_added_and_dropped_on_a_live_stream_follow_across_a_reconnect() {
    let (t, log) = Scripted::new(vec![
        Ok(vec![bin(hello()), bin(view_snap("sessions", 1, "{}"))]),
        Ok(vec![bin(hello())]),
    ]);
    block_on(async {
        let mut s = client(t, fast())
            .subscribe_views(&[TopicId::Sessions])
            .await
            .unwrap();
        next_view(&mut s).await;
        s.subscribe(&[TopicId::Worktrees, TopicId::Sessions])
            .unwrap();
        s.unsubscribe(&[TopicId::Sessions]).unwrap();
        next_view(&mut s).await; // the snapshot already queued
        assert!(matches!(
            next_view(&mut s).await,
            ViewEvent::Reconnecting { .. }
        ));
        assert!(matches!(next_view(&mut s).await, ViewEvent::Hello(_)));
    });
    let sent = texts(&log);
    assert_eq!(
        sent,
        vec![
            r#"{"type":"subscribe","topics":["sessions"]}"#,
            r#"{"type":"subscribe","topics":["worktrees","sessions"]}"#,
            r#"{"type":"unsubscribe","topics":["sessions"]}"#,
            // Only what is still held is resubscribed.
            r#"{"type":"subscribe","topics":["worktrees"]}"#,
        ]
    );
}

struct GatedTransport {
    inner: Arc<Scripted>,
    gate: Arc<std::sync::atomic::AtomicBool>,
}

impl Transport for GatedTransport {
    fn request(&self, req: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, ClientError>> {
        self.inner.request(req)
    }

    fn websocket(&self, path: String) -> BoxFuture<'_, Result<Box<dyn WsConnection>, ClientError>> {
        let opened = self.inner.websocket(path);
        let gate = self.gate.clone();
        Box::pin(async move {
            let inner = opened.await?;
            // The scripted socket is boxed; re-wrap it so its sends can stall.
            Ok(Box::new(GatedBoxed { inner, gate }) as Box<dyn WsConnection>)
        })
    }

    fn sleep(&self, delay: Duration) -> BoxFuture<'_, ()> {
        self.inner.sleep(delay)
    }
}

/// A connection whose sends stall until `gate` opens: a half-open link.
struct GatedBoxed {
    inner: Box<dyn WsConnection>,
    gate: Arc<std::sync::atomic::AtomicBool>,
}

impl WsConnection for GatedBoxed {
    fn recv(&mut self) -> BoxFuture<'_, WsIncoming> {
        self.inner.recv()
    }

    fn send(&mut self, msg: WsOutgoing) -> BoxFuture<'_, Result<(), ClientError>> {
        let gate = self.gate.clone();
        let sent = self.inner.send(msg);
        Box::pin(async move {
            futures::future::poll_fn(|cx| {
                if gate.load(std::sync::atomic::Ordering::SeqCst) {
                    std::task::Poll::Ready(())
                } else {
                    cx.waker().wake_by_ref();
                    std::task::Poll::Pending
                }
            })
            .await;
            sent.await
        })
    }
}

/// A caller may drop `next()` at any await: here, while the resubscribe after
/// a reconnect is stuck on a stalled link. The greeting must still arrive, and
/// the subscribe must still be written before it.
#[test]
fn cancelling_next_during_the_resubscribe_loses_neither_the_hello_nor_the_subscribe() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (scripted, log) = Scripted::new(vec![
        Ok(vec![bin(hello()), bin(view_snap("sessions", 1, "{}"))]),
        Ok(vec![bin(hello())]),
    ]);
    let gate = Arc::new(AtomicBool::new(true));
    let transport = Arc::new(GatedTransport {
        inner: scripted,
        gate: gate.clone(),
    });
    block_on(async {
        let mut s = crate::Client::new(transport)
            .with_reconnect(fast())
            .subscribe_views(&[TopicId::Sessions])
            .await
            .unwrap();
        assert!(matches!(next_view(&mut s).await, ViewEvent::Hello(_)));
        assert!(matches!(next_view(&mut s).await, ViewEvent::Updated(_)));
        assert!(matches!(
            next_view(&mut s).await,
            ViewEvent::Reconnecting { .. }
        ));

        // The link stalls; `next()` connects, then sticks in the subscribe.
        gate.store(false, Ordering::SeqCst);
        for _ in 0..3 {
            let mut attempt = Box::pin(s.next());
            for _ in 0..20 {
                assert!(
                    futures::poll!(&mut attempt).is_pending(),
                    "a stalled subscribe must not complete"
                );
            }
            // Dropped here: the cancellation under test.
        }

        gate.store(true, Ordering::SeqCst);
        assert!(
            matches!(next_view(&mut s).await, ViewEvent::Hello(_)),
            "the greeting survived the cancellations"
        );
    });
    let subscribes = texts(&log)
        .iter()
        .filter(|t| t.contains("\"subscribe\""))
        .count();
    assert!(
        subscribes >= 2,
        "the subscribe was written for the new connection ({subscribes} total)"
    );
}

#[test]
fn the_view_stream_rejects_other_frames_and_other_streams_reject_view_commands() {
    let (t, _log) = Scripted::new(vec![Ok(vec![bin(hello()), bin(EventFrame::Sessions)])]);
    block_on(async {
        let mut s = client(t, ReconnectPolicy::never())
            .subscribe_views(&[TopicId::Sessions])
            .await
            .unwrap();
        next_view(&mut s).await;
        assert!(matches!(
            s.next().await,
            Err(ClientError::Protocol(StreamError::UnexpectedFrame { .. }))
        ));
    });
    let (t, _log) = Scripted::new(vec![Ok(vec![bin(hello())])]);
    block_on(async {
        let s = client(t, ReconnectPolicy::never())
            .subscribe_events(&FeedFilter::default())
            .await
            .unwrap();
        assert!(matches!(
            s.sender()
                .view_command(thegn_proto::view::ViewCommand::Unsubscribe { topics: vec![] }),
            Err(ClientError::Unsupported(_))
        ));
    });
}

#[test]
fn a_view_stream_ends_cleanly_when_the_daemon_closes_it() {
    let (t, _log) = Scripted::new(vec![Ok(vec![
        bin(hello()),
        WsIncoming::Closed {
            clean: true,
            reason: "bye".into(),
        },
    ])]);
    block_on(async {
        let mut s = client(t, ReconnectPolicy::never())
            .subscribe_views(&[])
            .await
            .unwrap();
        next_view(&mut s).await;
        // A close with no reason to reconnect surfaces as a typed transport
        // error, never as quiet success.
        assert!(matches!(s.next().await, Err(ClientError::Transport(_))));
        assert!(s.next().await.unwrap().is_none());
    });
}

#[test]
fn closing_a_view_stream_sends_a_close() {
    let (t, log) = Scripted::new(vec![Ok(vec![bin(hello())])]);
    block_on(async {
        let s = client(t, ReconnectPolicy::never())
            .subscribe_views(&[])
            .await
            .unwrap();
        s.close().await.unwrap();
    });
    assert!(log.lock().unwrap().sent.contains(&WsOutgoing::Close));
}

#[test]
fn one_topic_can_be_read_without_subscribing() {
    let (t, log) = Scripted::http(vec![ok(
        r#"{"topic":"panel:%2Fa%20b","rev":0,"schema":1,"body":{"worktree":"/a b"}}"#,
    )]);
    block_on(async {
        let reply = client(t, fast())
            .view(&TopicId::Panel("/a b".into()))
            .await
            .unwrap();
        assert_eq!(reply.topic, TopicId::Panel("/a b".into()));
        assert_eq!(reply.body["worktree"], "/a b");
    });
    let log = log.lock().unwrap();
    assert_eq!(log.requests[0].method, "GET");
    // The wire form's own `%` is encoded again: the router decodes the segment
    // once and must recover the wire form.
    assert_eq!(log.requests[0].path, "/v1/views/panel%3A%252Fa%2520b");
}

#[test]
fn a_view_reply_that_is_not_json_is_an_invalid_response() {
    let (t, _log) = Scripted::http(vec![ok("nope")]);
    let result = block_on(client(t, fast()).view(&TopicId::Sessions));
    assert!(matches!(result, Err(ClientError::InvalidResponse(_))));
}

#[test]
fn a_view_stream_surfaces_a_notice_and_a_greet_close_storm_keeps_backing_off() {
    let (t, _log) = Scripted::new(vec![Ok(vec![
        bin(hello()),
        WsIncoming::Text(r#"{"error":"nope","code":"bad_request"}"#.into()),
    ])]);
    block_on(async {
        let mut s = client(t, ReconnectPolicy::never())
            .subscribe_views(&[])
            .await
            .unwrap();
        next_view(&mut s).await;
        assert_eq!(
            next_view(&mut s).await,
            ViewEvent::Notice {
                code: Some("bad_request".into()),
                message: "nope".into()
            }
        );
    });

    let scripts = (0..6).map(|_| Ok(vec![bin(hello())])).collect();
    let (t, _log) = Scripted::new(scripts);
    let policy = ReconnectPolicy {
        base: Duration::from_millis(1),
        max: Duration::from_millis(4),
        max_attempts: Some(3),
    };
    block_on(async {
        let mut s = client(t, policy)
            .subscribe_views(&[TopicId::Status])
            .await
            .unwrap();
        let mut attempts = Vec::new();
        loop {
            match s.next().await {
                Ok(Some(ViewEvent::Reconnecting { attempt, .. })) => attempts.push(attempt),
                Ok(Some(ViewEvent::Hello(_))) => {}
                Err(_) => break,
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(attempts, vec![1, 2, 3]);
    });
}

#[test]
fn a_view_snapshot_plus_a_change_counts_as_a_healthy_connection() {
    // Hello + snapshot + delta, then close: the stream earned its reset, so the
    // next failure is attempt 1 again rather than 2.
    let (t, _log) = Scripted::new(vec![
        Ok(vec![
            bin(hello()),
            bin(view_snap("status", 1, "{}")),
            bin(view_delta("status", 1, 2, "{}")),
        ]),
        Ok(vec![
            bin(hello()),
            bin(view_snap("status", 1, "{}")),
            bin(view_delta("status", 1, 2, "{}")),
        ]),
    ]);
    block_on(async {
        let mut s = client(t, fast())
            .subscribe_views(&[TopicId::Status])
            .await
            .unwrap();
        let mut attempts = Vec::new();
        for _ in 0..12 {
            match s.next().await {
                Ok(Some(ViewEvent::Reconnecting { attempt, .. })) => attempts.push(attempt),
                Ok(Some(_)) => {}
                _ => break,
            }
        }
        assert_eq!(attempts.first(), Some(&1));
        assert_eq!(attempts.get(1), Some(&1), "{attempts:?}");
    });
}

#[test]
fn transport_options_are_safe_by_default_and_read_the_documented_variable() {
    assert!(!TransportOptions::default().allow_plaintext_remote);
    assert!(!TransportOptions::from_value(None).allow_plaintext_remote);
    assert!(!TransportOptions::from_value(Some("0")).allow_plaintext_remote);
    assert!(!TransportOptions::from_value(Some("")).allow_plaintext_remote);
    assert!(TransportOptions::from_value(Some("1")).allow_plaintext_remote);
    assert!(TransportOptions::from_value(Some("true")).allow_plaintext_remote);
    assert_eq!(ALLOW_PLAINTEXT_REMOTE_ENV, "THEGN_ALLOW_PLAINTEXT_REMOTE");
}

#[test]
fn send_decodes_the_reply_and_names_the_cap_on_failure() {
    let ok = |body: &str| {
        Ok(HttpResponse {
            status: 200,
            body: body.as_bytes().to_vec(),
        })
    };
    let (t, log) = Scripted::http(vec![
        ok(r#"{"worktree":"/w","profile":"sealed"}"#),
        ok(r#"{"profile":7}"#),
    ]);
    let client = crate::Client::new(t);
    let req = api::worktrees_sandbox_profile(&thegn_proto::control_dto::SandboxProfileQuery {
        worktree: "/w".into(),
    })
    .unwrap();
    let options = CallOptions {
        timeout: Some(Duration::from_secs(3)),
        idempotency_key: None,
    };
    let reply = block_on(client.send(&req, options.clone())).unwrap();
    assert_eq!(reply.profile.as_deref(), Some("sealed"));
    {
        let log = log.lock().unwrap();
        assert_eq!(
            (log.requests[0].method, log.requests[0].path.as_str()),
            ("GET", "/v1/worktrees/sandbox-profile?worktree=%2Fw")
        );
        assert_eq!(log.requests[0].timeout, Some(Duration::from_secs(3)));
    }
    let Err(ClientError::InvalidResponse(why)) = block_on(client.send(&req, options)) else {
        panic!("a reply of another shape must not decode");
    };
    assert!(why.starts_with("worktrees.sandbox_profile: "), "{why}");
}

#[test]
fn call_cap_refuses_what_it_cannot_route_and_fills_path_parameters() {
    let (t, log) = Scripted::http(vec![ok(r#"{"queued":true}"#), ok(r#"{"killed":true}"#)]);
    let client = crate::Client::new(t);
    for (cap, req) in [
        ("no.such_cap", serde_json::json!({})),
        ("views.subscribe", serde_json::json!({})),
        ("sessions.kill", serde_json::json!({})),
        ("sessions.kill", serde_json::json!({"s": ".."})),
    ] {
        assert!(
            matches!(
                block_on(client.call_cap(cap, &req, CallOptions::default())),
                Err(ClientError::InvalidRequest(_))
            ),
            "{cap}"
        );
    }
    assert!(block_on(client.kill_session("")).is_err());
    assert!(log.lock().unwrap().requests.is_empty(), "nothing was sent");

    let body = thegn_proto::control_dto::MergeBody {
        worktree: "/w".into(),
    };
    let reply = block_on(client.call_cap("merge.add", &body, CallOptions::default())).unwrap();
    assert_eq!(reply["queued"], true);
    let killed = serde_json::json!({"s": "s1"});
    block_on(client.call_cap("sessions.kill", &killed, CallOptions::default())).unwrap();
    let log = log.lock().unwrap();
    assert_eq!(log.requests[0].path, "/v1/merge/add");
    assert_eq!(
        log.requests[0].body.as_deref(),
        Some(&br#"{"worktree":"/w"}"#[..])
    );
    assert_eq!(
        (log.requests[1].method, log.requests[1].path.as_str()),
        ("DELETE", "/v1/sessions/s1")
    );
}

fn guarded_spec() -> thegn_proto::control_dto::OpenSpec {
    thegn_proto::control_dto::OpenSpec {
        secret_env_file_path: Some("/state/thegn/sandbox-env/pane.env".into()),
        ..Default::default()
    }
}

#[test]
fn an_acknowledged_open_is_returned() {
    let (t, log) = Scripted::http(vec![ok(
        r#"{"id":"s1","worktree":null,"program":"sh","cwd":null,"rows":1,"cols":1,
            "created_at_ms":0,"attached_clients":0,"lease_expires_at":null,
            "honoured":["secret_env_file_path"]}"#,
    )]);
    let client = crate::Client::new(t);
    let req = api::sessions_open(&guarded_spec()).unwrap();
    let info = block_on(client.send(&req, CallOptions::default())).unwrap();
    assert_eq!(info.honoured, ["secret_env_file_path"]);
    assert_eq!(log.lock().unwrap().requests.len(), 1);
}

#[test]
fn an_unacknowledged_open_is_refused_and_its_session_killed() {
    let reply = r#"{"id":"s1","program":"sh"}"#;
    let (t, log) = Scripted::http(vec![
        ok(reply),
        ok(r#"{"killed":true}"#),
        ok(reply),
        ok(r#"{"killed":true}"#),
    ]);
    let client = crate::Client::new(t);
    let refused = block_on(client.open_session(&guarded_spec())).unwrap_err();
    assert!(matches!(refused, ClientError::DaemonSkew(_)), "{refused}");
    let generic =
        block_on(client.call_cap("sessions.open", &guarded_spec(), CallOptions::default()));
    assert!(matches!(generic, Err(ClientError::DaemonSkew(_))));
    let log = log.lock().unwrap();
    for kill in [&log.requests[1], &log.requests[3]] {
        assert_eq!(
            (kill.method, kill.path.as_str()),
            ("DELETE", "/v1/sessions/s1")
        );
    }
}

fn hello_with_paste_limit(paste_bytes: Option<u64>) -> EventFrame {
    let EventFrame::Hello(mut greeting) = hello() else {
        unreachable!("hello() builds a Hello");
    };
    greeting.limits.paste_bytes = paste_bytes;
    EventFrame::Hello(greeting)
}

async fn attach_with_paste_limits(greetings: &[Option<u64>]) -> LiveStream {
    let sockets = greetings
        .iter()
        .map(|limit| Ok(vec![bin(hello_with_paste_limit(*limit)), bin(snap(1))]))
        .collect();
    let (t, _) = Scripted::new(sockets);
    client(t, ReconnectPolicy::default())
        .attach("s1", AttachKind::Interactive, 24, 80)
        .await
        .unwrap()
}

#[test]
fn a_paste_over_the_advertised_limit_is_refused_locally() {
    block_on(async {
        let s = attach_with_paste_limits(&[Some(4)]).await;
        assert_eq!(s.limits().unwrap().paste_bytes, Some(4));
        let err = s.sender().send_paste("hello").unwrap_err();
        assert!(
            matches!(&err, ClientError::Oversized(m) if m.contains("5 bytes") && m.contains("4 byte")),
            "{err:?}"
        );
        assert_eq!(s.sender().send_paste("hiya"), Ok(()));

        // An older daemon advertises nothing, so nothing is refused here.
        let s = attach_with_paste_limits(&[None]).await;
        assert_eq!(s.sender().send_paste("x".repeat(100_000)), Ok(()));

        let s = attach_with_paste_limits(&[Some(0)]).await;
        assert!(matches!(
            s.sender().send_paste("x"),
            Err(ClientError::Oversized(_))
        ));
    });
}

#[test]
fn a_reconnect_adopts_the_new_daemons_paste_limit() {
    block_on(async {
        let mut s = attach_with_paste_limits(&[Some(4), Some(0)]).await;
        let sender = s.sender();
        assert!(sender.send_paste("hello").is_err());
        let mut greetings = 0;
        while greetings < 2 {
            let item = s
                .next()
                .await
                .unwrap_or_else(|error| panic!("stream failed: {error:?}"));
            let Some(item) = item else {
                panic!("stream ended after {greetings} greetings");
            };
            if let StreamItem::Frame(EventFrame::Hello(_)) = item {
                greetings += 1;
            }
        }
        assert!(matches!(
            sender.send_paste("hello"),
            Err(ClientError::Oversized(_))
        ));
    });
}
