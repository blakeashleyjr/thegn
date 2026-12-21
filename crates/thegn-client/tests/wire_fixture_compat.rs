//! Compatibility corpus for the released v1 daemon/client wire contract.
//!
//! The corpus bytes live under `test/wire-fixtures/v1/`. When updating, this
//! test imports the canonical v1 fixtures from `docs/api/fixtures/control-wire-v1/`
//! before checking both today's decoder and the frozen released-v1 decoder.

mod support;

use std::collections::BTreeSet;
use std::path::PathBuf;

use thegn_proto::control_wire::EventDecoder;

use support::old_client_v1::{self, Decoded};

const FIXTURES: &[&str] = &[
    "hello.bin",
    "hello-features.bin",
    "hello-ranged.bin",
    "snapshot.bin",
    "delta.bin",
    "activity.bin",
    "lease.bin",
    "pairing.bin",
    "sessions.bin",
    "exit.bin",
    "lagged.bin",
    "view-snapshot.bin",
    "view-snapshot-stale.bin",
    "view-delta.bin",
    "view-gone.bin",
];

fn corpus_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../test/wire-fixtures/v1")
}

fn canonical_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/api/fixtures/control-wire-v1")
}

fn fixture(name: &str) -> Vec<u8> {
    let path = corpus_dir().join(name);
    if std::env::var_os("THEGN_UPDATE_SNAPSHOTS").is_some() {
        std::fs::create_dir_all(corpus_dir()).unwrap();
        let source = canonical_dir().join(name);
        let bytes = std::fs::read(&source).unwrap_or_else(|e| panic!("{}: {e}", source.display()));
        std::fs::write(&path, &bytes).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        return bytes;
    }
    std::fs::read(&path).unwrap_or_else(|e| {
        panic!(
            "missing compatibility fixture {} ({e}); run THEGN_UPDATE_SNAPSHOTS=1 with the canonical v1 corpus present",
            path.display()
        )
    })
}

fn fixture_names() -> impl Iterator<Item = &'static str> {
    FIXTURES.iter().copied()
}

#[test]
fn v1_daemon_fixtures_decode_in_current_and_frozen_clients() {
    let mut covered = BTreeSet::new();
    for name in fixture_names() {
        let bytes = fixture(name);
        let current = EventDecoder::decode_message(&bytes)
            .unwrap_or_else(|e| panic!("current client rejects {name}: {e}"));
        assert_eq!(current.encode(), bytes, "current decoder changed {name}");
        let tag = bytes[0];
        assert_eq!(
            old_client_v1::decode_message(&bytes)
                .unwrap_or_else(|e| panic!("released v1 client rejects {name}: {e}")),
            old_client_v1::Decoded::Known(tag),
            "old client did not decode {name} as its own tag"
        );
        covered.insert(tag);
    }
    // Every tag with a golden fixture is represented. Tag 9 is the opt-in Lead
    // feed `Notice` frame (no golden fixture yet; regenerate to add one).
    assert_eq!(covered, (0u8..=8).chain(13..=15).collect());
}

#[test]
fn corpus_is_complete_and_contains_only_single_frames() {
    let expected: BTreeSet<String> = fixture_names().map(str::to_owned).collect();
    let on_disk: BTreeSet<_> = std::fs::read_dir(corpus_dir())
        .unwrap_or_else(|e| panic!("{}: {e}", corpus_dir().display()))
        .filter_map(|entry| {
            let entry = entry.unwrap();
            (entry.path().extension().is_some_and(|ext| ext == "bin")).then(|| {
                entry
                    .file_name()
                    .into_string()
                    .expect("fixture filenames are UTF-8")
            })
        })
        .collect();
    assert_eq!(on_disk, expected, "unexpected or missing v1 fixture files");
    for name in &expected {
        let bytes = fixture(name);
        assert_eq!(
            bytes.len(),
            5 + u32::from_be_bytes(bytes[1..5].try_into().unwrap()) as usize,
            "{name}"
        );
    }
}

fn frame(tag: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

#[test]
fn the_frozen_client_skips_an_unknown_tag_and_resyncs_on_the_next_frame() {
    let mut stream = frame(200, b"a frame from a future daemon");
    stream.extend_from_slice(&frame(201, b""));
    stream.extend_from_slice(&fixture("hello.bin"));
    assert_eq!(
        old_client_v1::decode_stream(&stream).unwrap(),
        vec![
            Decoded::Skipped(200),
            Decoded::Skipped(201),
            Decoded::Known(0)
        ]
    );
    // Today's decoder agrees about every frame it is given on its own.
    for message in [frame(200, b"x"), fixture("hello.bin")] {
        assert!(EventDecoder::decode_message(&message).is_ok());
    }
}

#[test]
fn the_frozen_client_tolerates_future_reply_values_and_fields() {
    let hello = br#"{"proto":1,"server":"9.9","scopes":["read","observe"],"features":["x"],"epoch":7,"proto_min":1,"proto_max":3}"#;
    assert_eq!(
        old_client_v1::decode_message(&frame(0, hello)).unwrap(),
        Decoded::Known(0)
    );
    let lease = br#"{"session":"s","kind":"paused","expires_at":null,"owner":"x"}"#;
    assert_eq!(
        old_client_v1::decode_message(&frame(4, lease)).unwrap(),
        Decoded::Known(4)
    );
    let pairing = br#"{"pairing_id":"p","label":"l","scope":"read","state":"expired"}"#;
    assert_eq!(
        old_client_v1::decode_message(&frame(5, pairing)).unwrap(),
        Decoded::Known(5)
    );
}

#[test]
fn the_frozen_client_still_rejects_what_no_client_could_read() {
    let hello = fixture("hello.bin");
    assert!(
        old_client_v1::decode_message(&hello[..hello.len() - 1]).is_err(),
        "truncated"
    );
    let mut trailing = hello.clone();
    trailing.push(0);
    assert!(
        old_client_v1::decode_message(&trailing).is_err(),
        "trailing bytes"
    );
    assert!(
        old_client_v1::decode_message(&frame(0, b"not json")).is_err(),
        "known tag, bad payload"
    );
    assert!(
        old_client_v1::decode_message(&frame(6, b"x")).is_err(),
        "sessions carries nothing"
    );
    let too_big = {
        let mut f = vec![200u8];
        f.extend_from_slice(&((1u32 << 20) + 1).to_be_bytes());
        f
    };
    assert!(
        old_client_v1::decode_stream(&too_big).is_err(),
        "over the 1 MiB cap"
    );
    assert!(
        old_client_v1::decode_stream(&hello[..3]).is_err(),
        "short header"
    );
}

#[test]
fn the_frozen_decoder_is_a_copy_and_never_calls_the_live_one() {
    let source = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/support/old_client_v1.rs"),
    )
    .unwrap();
    for (n, line) in source.lines().enumerate() {
        let code = line.trim_start();
        if code.starts_with("//") {
            continue;
        }
        for live in ["thegn_proto", "thegn_core", "thegn_client", "EventDecoder"] {
            assert!(
                !code.contains(live),
                "old_client_v1.rs:{} references the live decoder ({live}): it must stay a frozen copy",
                n + 1
            );
        }
    }
}
