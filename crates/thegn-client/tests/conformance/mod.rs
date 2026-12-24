//! The client protocol conformance script, run over every transport.
//!
//! One script drives a client against the real control router and writes a
//! transcript of what the client observed: the greeting and its protocol
//! range, an attach with its snapshot and delta, a burst of sequenced input
//! across a forced connection drop, the reconnect's resnapshot, an idempotent
//! retry after a lost response, and the refusal of an unknown session. The
//! script runs once per transport (in-process, unix socket, TCP, web origin,
//! and Iroh with `--features iroh`) and every transcript must be identical:
//! the wire contract does not depend on the carrier.
//!
//! Declared as a child of `attach_integration.rs`, so it reuses that target's
//! scripted daemon. Run it with
//! `cargo nextest run -p thegn-client --features iroh --test attach_integration conformance::`;
//! `docs/api/client-conformance.md` explains how a third-party client runs the
//! same script against its own transport.

use std::time::Duration;

use thegn_client::{AttachKind, CallOptions, ClientError, EventFrame, ReconnectPolicy, StreamItem};

use super::chaos::{ChaosLink, Fault};
use super::via::{Via, every_transport};
use super::{DEADLINE, Script, client, daemon, delta, next_frame, quick_reconnect};

/// One frame as a transcript line.
fn describe(frame: &EventFrame) -> String {
    match frame {
        EventFrame::PaneSnapshot { seq, .. } => format!("snapshot seq={seq}"),
        EventFrame::PaneDelta { seq, .. } => format!("delta seq={seq}"),
        EventFrame::SessionExit { code, .. } => format!("exit code={code:?}"),
        _ => "other frame".to_owned(),
    }
}

/// Run the whole script over `via` and return the transcript.
async fn run_script(via: Via) -> Vec<String> {
    let mut t: Vec<String> = Vec::new();
    let d = daemon(
        via,
        vec![
            Script {
                snapshot_seq: 5,
                frames: vec![delta("s1", 6)],
                drop_after: false,
            },
            Script {
                snapshot_seq: 20,
                frames: vec![delta("s1", 19), delta("s1", 21)],
                drop_after: false,
            },
        ],
    )
    .await;

    // A plain request.
    let sessions = client(&d, ReconnectPolicy::never())
        .list_sessions()
        .await
        .unwrap();
    for s in &sessions {
        t.push(format!("sessions: {} {}x{}", s.id, s.cols, s.rows));
    }

    // Hello first, its protocol range, then the snapshot and a delta.
    let link = ChaosLink::new(d.served.transport(), Fault::HalfOpen);
    let mut s = thegn_client::Client::new(link.clone())
        .with_reconnect(quick_reconnect())
        .attach("s1", AttachKind::Interactive, 24, 80)
        .await
        .unwrap();
    let EventFrame::Hello(hello) = next_frame(&mut s).await else {
        panic!("Hello must be the first frame");
    };
    t.push(format!(
        "hello: proto={} range={}..={} server={} input-ack={}",
        hello.proto,
        hello.proto_min,
        hello.proto_max,
        hello.server,
        s.supports("input-ack.v1"),
    ));
    t.push(describe(&next_frame(&mut s).await));
    t.push(describe(&next_frame(&mut s).await));

    // A burst of sequenced input; the first acknowledgment is lost and the
    // connection is then dropped, so some of the burst must be replayed.
    let burst: Vec<Vec<u8>> = (0..10).map(|n| format!("k{n};").into_bytes()).collect();
    let expected: Vec<u8> = burst.concat();
    link.drop_next_frames(1);
    for chunk in &burst {
        s.sender().send_input(chunk.clone()).unwrap();
    }
    let sever_link = link.clone();
    let fault = tokio::spawn(async move {
        tokio::time::timeout(DEADLINE, async {
            while sever_link.frames_dropped() == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the first input acknowledgment was dropped");
        sever_link.sever();
    });

    // The reconnect resnapshots; the stale delta behind the new snapshot is
    // discarded rather than delivered.
    let mut reconnecting = false;
    let resnapshot_seq;
    let deadline = tokio::time::Instant::now() + DEADLINE;
    loop {
        match tokio::time::timeout_at(deadline, s.next())
            .await
            .expect("stream stalled")
            .expect("stream error")
            .expect("stream ended")
        {
            StreamItem::Reconnecting { .. } => reconnecting = true,
            StreamItem::Frame(EventFrame::PaneSnapshot { seq: 20, .. }) => {
                resnapshot_seq = 20;
                break;
            }
            _ => {}
        }
    }
    fault.await.unwrap();
    t.push(format!(
        "reconnect: reconnecting={reconnecting} snapshot seq={resnapshot_seq}"
    ));

    // Drive the stream until the daemon holds every byte of the burst.
    let mut saw_21 = false;
    tokio::time::timeout(DEADLINE, async {
        loop {
            let held = d.api.inputs.lock().unwrap().concat().len();
            if held >= expected.len() {
                break;
            }
            tokio::select! {
                item = s.next() => {
                    let item = item.expect("attach reconnect failed").expect("attach ended");
                    if matches!(item, StreamItem::Frame(EventFrame::PaneDelta { seq: 21, .. })) {
                        saw_21 = true;
                    }
                }
                () = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
        }
    })
    .await
    .expect("the burst never reached the daemon");
    while !saw_21 {
        let item = tokio::time::timeout(DEADLINE, s.next())
            .await
            .expect("stream stalled")
            .expect("stream error")
            .expect("stream ended");
        if matches!(
            item,
            StreamItem::Frame(EventFrame::PaneDelta { seq: 21, .. })
        ) {
            saw_21 = true;
        }
    }
    // Give a duplicate replay time to show up before counting: a replayed
    // chunk is resent within one reconnect backoff (`quick_reconnect`, tens of
    // milliseconds) and the daemon applies it at once, so 300 ms is ample.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let delivered = d.api.inputs.lock().unwrap().concat();
    assert_eq!(
        String::from_utf8_lossy(&delivered),
        String::from_utf8_lossy(&expected),
        "every byte of the burst must reach the program exactly once, in order",
    );
    t.push(format!(
        "input: {} bytes delivered once: {}",
        delivered.len(),
        String::from_utf8_lossy(&delivered)
    ));
    t.push(format!("delta seq=21 seen={saw_21}"));
    t.push(format!("discarded={}", s.discarded()));
    let attaches = d.api.attaches.lock().unwrap().clone();
    t.push(format!(
        "attaches={} history={:?}",
        attaches.len(),
        attaches.iter().map(|a| a.1).collect::<Vec<_>>()
    ));
    s.detach().await.unwrap();
    t.push("detach: ok".to_owned());

    // A keyed mutation retried after a lost response runs once.
    let keyed =
        thegn_client::Client::new(ChaosLink::new(d.served.transport(), Fault::DropResponse));
    let body = serde_json::json!({ "title": "conformance" });
    let options = CallOptions {
        idempotency_key: Some(thegn_client::Client::new_idempotency_key().unwrap()),
        ..Default::default()
    };
    let first = keyed
        .call_json_with("POST", "/v1/notify".into(), Some(&body), options.clone())
        .await;
    assert!(matches!(first, Err(ClientError::Transport(_))), "{first:?}");
    let after_lost = d.api.pushes.lock().unwrap().len();
    assert_eq!(after_lost, 1);
    keyed
        .call_json_with("POST", "/v1/notify".into(), Some(&body), options)
        .await
        .unwrap();
    let after_retry = d.api.pushes.lock().unwrap().len();
    assert_eq!(
        after_retry, 1,
        "the keyed retry executed the mutation twice"
    );
    t.push(format!(
        "keyed retry: lost response surfaced, pushes {after_lost} then {after_retry}"
    ));

    // An unkeyed mutation is surfaced, never retried behind the caller's back.
    let unkeyed =
        thegn_client::Client::new(ChaosLink::new(d.served.transport(), Fault::DropResponse));
    let first = unkeyed
        .call_json_with(
            "POST",
            "/v1/notify".into(),
            Some(&body),
            CallOptions::default(),
        )
        .await;
    assert!(matches!(first, Err(ClientError::Transport(_))), "{first:?}");
    let after_unkeyed = d.api.pushes.lock().unwrap().len();
    assert_eq!(after_unkeyed, 2);
    t.push(format!(
        "unkeyed: lost response surfaced, pushes {after_unkeyed}"
    ));

    // The scripted attaches are used up, so the daemon has no such session.
    let err = client(&d, ReconnectPolicy::never())
        .attach("missing", AttachKind::Observer, 24, 80)
        .await
        .err()
        .unwrap();
    assert!(
        matches!(err, ClientError::Refused(ref m) if m.contains("missing")),
        "{err:?}"
    );
    t.push(format!("unknown session: refused: {err}"));
    t
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_transport_produces_the_same_transcript() {
    use std::io::Write as _;

    let mut reference: Option<(Via, Vec<String>)> = None;
    for via in every_transport() {
        let transcript = run_script(via).await;
        writeln!(
            std::io::stdout().lock(),
            "transcript over {via:?}:\n{}",
            transcript.join("\n")
        )
        .expect("write conformance transcript");
        match &reference {
            None => reference = Some((via, transcript)),
            Some((first, want)) => assert_eq!(
                &transcript, want,
                "the transcript over {via:?} diverged from the one over {first:?}"
            ),
        }
    }
}
