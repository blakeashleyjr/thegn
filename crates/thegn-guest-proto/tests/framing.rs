use std::io::{self, Cursor, ErrorKind, Write};
use std::net::{TcpListener, TcpStream};
use std::thread;
use thegn_guest_proto::{
    Assignment, Envelope, Hello, MAX_FRAME_BYTES, PROTOCOL_CURRENT, PROTOCOL_PREVIOUS, ResultAck,
    ResultCommit, SPEC_V0, envelope::Body, read_frame, sign_assignment, verify_assignment,
    write_frame,
};

const GOLDEN: &[u8] = include_bytes!("fixtures/hello.frame");
const ASSIGNMENT_GOLDEN: &[u8] = include_bytes!("fixtures/assignment.frame");

#[test]
fn assignment_has_a_stable_golden_frame() {
    let message = Envelope {
        body: Some(Body::Assignment(Assignment {
            run_id: "r".into(),
            attempt_id: "a".into(),
            worker_id: "w".into(),
            epoch: 1,
            lease_deadline_ms: 2,
            authenticator: Vec::new(),
        })),
    };
    let mut out = Vec::new();
    write_frame(&mut out, &message, MAX_FRAME_BYTES).unwrap();
    assert_eq!(out, ASSIGNMENT_GOLDEN);
    assert_eq!(
        read_frame(&mut &ASSIGNMENT_GOLDEN[..], MAX_FRAME_BYTES).unwrap(),
        message
    );
}

#[test]
fn independent_protobuf_encoder_agrees_on_frame_and_handshake() {
    let message = Envelope {
        body: Some(Body::Hello(Hello {
            agent_version: "0.1".into(),
            protocol_versions: vec![PROTOCOL_PREVIOUS],
            spec_versions: vec![SPEC_V0.into()],
            capabilities: vec!["services".into()],
            max_frame_bytes: 4096,
        })),
    };
    let mut out = Vec::new();
    write_frame(&mut out, &message, MAX_FRAME_BYTES).unwrap();
    assert_eq!(out, GOLDEN);
    let mut input = GOLDEN;
    let decoded = read_frame(&mut input, MAX_FRAME_BYTES).unwrap();
    assert_eq!(decoded, message);
    let Some(Body::Hello(mut hello)) = decoded.body else {
        panic!("missing hello")
    };
    assert_eq!(hello.negotiate_v0(2000).unwrap(), 2000);
    let mut local = Hello {
        agent_version: "host".into(),
        protocol_versions: vec![PROTOCOL_CURRENT, PROTOCOL_PREVIOUS],
        spec_versions: vec![SPEC_V0.into()],
        capabilities: vec!["services".into()],
        max_frame_bytes: 2000,
    };
    assert_eq!(
        hello.negotiate(&local).unwrap().protocol_version,
        PROTOCOL_PREVIOUS
    );
    hello.protocol_versions = vec![PROTOCOL_CURRENT, PROTOCOL_PREVIOUS];
    assert_eq!(
        hello.negotiate(&local).unwrap().protocol_version,
        PROTOCOL_CURRENT
    );
    hello.protocol_versions = vec![77];
    hello.capabilities.clear();
    local.capabilities.push("pty".into());
    let mismatch = hello.negotiate(&local).unwrap_err();
    assert!(mismatch.iter().any(|m| m.field == "protocol_versions"));
    assert!(
        mismatch
            .iter()
            .any(|m| m.field == "capabilities" && m.detail.contains("pty"))
    );
    hello.spec_versions.clear();
    hello.agent_version.clear();
    local.max_frame_bytes = 0;
    let mismatch = hello.negotiate(&local).unwrap_err();
    for field in ["spec_versions", "agent_version", "max_frame_bytes"] {
        assert!(mismatch.iter().any(|m| m.field == field), "missing {field}");
    }
    assert_eq!(
        hello.negotiate_v0(2000).unwrap_err().kind(),
        ErrorKind::Unsupported
    );
}

#[test]
fn negotiate_stays_linear_for_a_frame_sized_peer_capability_list() {
    // THE-3815: a peer Hello near the frame cap carries ~100k capabilities.
    // Nested `Vec::contains` made every local capability rescan that list.
    let peer_caps: Vec<String> = (0..100_000).map(|i| format!("p{i:05}")).collect();
    let mut local_caps: Vec<String> = (80_000..100_000).map(|i| format!("p{i:05}")).collect();
    local_caps.push("pty".into());
    let mut protocol_versions = vec![9; 100_000];
    protocol_versions.push(PROTOCOL_PREVIOUS);
    let mut spec_versions = vec!["thegn.dev/jobs/v9".to_owned(); 5_000];
    spec_versions.push(SPEC_V0.into());
    let peer = Hello {
        agent_version: "peer".into(),
        protocol_versions,
        spec_versions,
        capabilities: peer_caps,
        max_frame_bytes: 4096,
    };
    let frame = Envelope {
        body: Some(Body::Hello(peer.clone())),
    };
    write_frame(&mut Vec::new(), &frame, MAX_FRAME_BYTES).expect("peer hello fits in one frame");
    let local = Hello {
        agent_version: "host".into(),
        protocol_versions: vec![PROTOCOL_CURRENT, PROTOCOL_PREVIOUS],
        spec_versions: vec![SPEC_V0.into()],
        capabilities: local_caps,
        max_frame_bytes: 4096,
    };
    let started = std::time::Instant::now();
    let mismatch = peer.negotiate(&local).unwrap_err();
    let elapsed = started.elapsed();
    assert_eq!(mismatch.len(), 1, "{mismatch:?}");
    assert_eq!(mismatch[0].field, "capabilities");
    assert_eq!(mismatch[0].detail, "missing pty");
    // Quadratic matching performs ~2e9 string comparisons here and takes many
    // seconds even optimised; the linear path takes milliseconds.
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "negotiate took {elapsed:?}"
    );

    let mut accepted = local.clone();
    accepted.capabilities.pop();
    let negotiated = peer.negotiate(&accepted).unwrap();
    assert_eq!(negotiated.protocol_version, PROTOCOL_PREVIOUS);
    assert_eq!(negotiated.spec_version, SPEC_V0);
    assert_eq!(negotiated.capabilities, accepted.capabilities);
}

#[test]
fn assignment_authentication_binds_attempt_and_epoch() {
    let key = [0x5a; 32];
    let mut assignment = Assignment {
        run_id: "run-1".into(),
        attempt_id: "attempt-1".into(),
        worker_id: "worker-1".into(),
        epoch: 7,
        lease_deadline_ms: 9000,
        authenticator: Vec::new(),
    };
    sign_assignment(&mut assignment, &key).unwrap();
    verify_assignment(&assignment, &key, 8999).unwrap();
    assignment.epoch += 1;
    assert!(verify_assignment(&assignment, &key, 8999).is_err());
}

/// Independent reference: HMAC over prost's own encoding of the assignment
/// with `authenticator` cleared, which is the wire contract in guest.proto.
fn reference_authenticator(assignment: &Assignment, key: &[u8]) -> Vec<u8> {
    use hmac::{Hmac, KeyInit, Mac};
    use prost::Message;
    let mut unsigned = assignment.clone();
    unsigned.authenticator.clear();
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(key).unwrap();
    mac.update(&unsigned.encode_to_vec());
    mac.finalize().into_bytes().to_vec()
}

#[test]
fn assignment_authenticator_matches_canonical_unsigned_encoding() {
    let key = [0x3c; 48];
    let long = "x".repeat(300);
    let cases = [
        ("r", "a", "w", 1, 2),
        ("run-1", "attempt-1", "worker-1", 7, 9000),
        // Multi-byte length varints and maximal scalar varints.
        (
            long.as_str(),
            "ä-attempt",
            long.as_str(),
            u64::MAX,
            u64::MAX,
        ),
        ("run", "attempt", "worker", 128, 1 << 35),
    ];
    for (run_id, attempt_id, worker_id, epoch, lease_deadline_ms) in cases {
        let mut assignment = Assignment {
            run_id: run_id.into(),
            attempt_id: attempt_id.into(),
            worker_id: worker_id.into(),
            epoch,
            lease_deadline_ms,
            // A stale authenticator must not leak into the signed bytes.
            authenticator: vec![0xff; 32],
        };
        let expected = reference_authenticator(&assignment, &key);
        sign_assignment(&mut assignment, &key).unwrap();
        assert_eq!(assignment.authenticator, expected);
        verify_assignment(&assignment, &key, 0).unwrap();
        for byte in 0..assignment.authenticator.len() {
            let mut forged = assignment.clone();
            forged.authenticator[byte] ^= 1;
            assert!(verify_assignment(&forged, &key, 0).is_err());
        }
    }
}

#[test]
fn verified_assignment_is_rejected_once_its_lease_expires() {
    let key = [0x5a; 32];
    let mut assignment = Assignment {
        run_id: "run-1".into(),
        attempt_id: "attempt-1".into(),
        worker_id: "worker-1".into(),
        epoch: 7,
        lease_deadline_ms: 9000,
        authenticator: Vec::new(),
    };
    sign_assignment(&mut assignment, &key).unwrap();
    verify_assignment(&assignment, &key, 0).unwrap();
    verify_assignment(&assignment, &key, 8999).unwrap();
    for now_ms in [9000, 9001, u64::MAX] {
        let error = verify_assignment(&assignment, &key, now_ms).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(error.to_string().contains("lease expired"), "{error}");
    }
}

/// Accepts the first `write` call whole and fails every later one, exposing
/// whether a frame is offered as one contiguous buffer.
struct FailAfterFirstWrite {
    written: Vec<u8>,
    calls: usize,
}

impl Write for FailAfterFirstWrite {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.calls += 1;
        if self.calls > 1 {
            return Err(io::Error::new(ErrorKind::TimedOut, "send timed out"));
        }
        self.written.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn write_frame_offers_the_complete_frame_in_one_write_call() {
    let mut writer = FailAfterFirstWrite {
        written: Vec::new(),
        calls: 0,
    };
    let message = read_frame(&mut &GOLDEN[..], MAX_FRAME_BYTES).unwrap();
    write_frame(&mut writer, &message, MAX_FRAME_BYTES).unwrap();
    assert_eq!(writer.calls, 1, "frame must be written in one write call");
    assert_eq!(writer.written, GOLDEN);
}

#[test]
fn synthetic_endpoint_replays_receipt_after_commit_reconnect() {
    const RECEIPT: &str = "receipt-7";
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let endpoint = thread::spawn(move || {
        let mut saved_receipt: Option<String> = None;
        for reconnect in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_frame(&mut stream, MAX_FRAME_BYTES).unwrap();
            let Some(Body::ResultCommit(commit)) = request.body else {
                panic!("expected result commit")
            };
            let replay = saved_receipt.is_some();
            if saved_receipt.is_none() {
                assert_eq!(commit.fingerprint, "sha256:outputs");
                saved_receipt = Some(RECEIPT.to_owned());
            }
            if reconnect == 1 {
                let ack = Envelope {
                    body: Some(Body::ResultAck(ResultAck {
                        run_id: commit.run_id,
                        attempt_id: commit.attempt_id,
                        epoch: commit.epoch,
                        receipt: saved_receipt.clone().unwrap(),
                        replay,
                    })),
                };
                write_frame(&mut stream, &ack, MAX_FRAME_BYTES).unwrap();
            }
        }
    });

    let commit = Envelope {
        body: Some(Body::ResultCommit(ResultCommit {
            run_id: "run-1".into(),
            attempt_id: "attempt-1".into(),
            epoch: 7,
            fingerprint: "sha256:outputs".into(),
            output_digests: vec!["sha256:artifact".into()],
        })),
    };
    let mut first = TcpStream::connect(address).unwrap();
    write_frame(&mut first, &commit, MAX_FRAME_BYTES).unwrap();
    drop(first); // Endpoint recorded the commit; acknowledgement was lost.

    let mut reconnected = TcpStream::connect(address).unwrap();
    write_frame(&mut reconnected, &commit, MAX_FRAME_BYTES).unwrap();
    let ack = read_frame(&mut reconnected, MAX_FRAME_BYTES).unwrap();
    let Some(Body::ResultAck(ack)) = ack.body else {
        panic!("expected result acknowledgement")
    };
    assert_eq!(ack.receipt, RECEIPT);
    assert!(ack.replay);
    endpoint.join().unwrap();
}

#[test]
fn oversized_frame_stops_after_header_and_partial_frames_fail() {
    let mut input = Cursor::new(GOLDEN);
    assert_eq!(
        read_frame(&mut input, 1).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
    assert_eq!(input.position(), 4);
    let mut truncated = &GOLDEN[..GOLDEN.len() - 1];
    assert_eq!(
        read_frame(&mut truncated, MAX_FRAME_BYTES)
            .unwrap_err()
            .kind(),
        ErrorKind::UnexpectedEof
    );
    assert!(read_frame(&mut &b"\x00\x00\x00\x02\x10\x01"[..], 20).is_err());
}
