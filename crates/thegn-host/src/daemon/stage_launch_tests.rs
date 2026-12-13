use std::sync::Mutex;

use thegn_svc::control::client::{ControlBoundError, ControlRequestError};
use thegn_svc::control::{LeadCaller, OpenSpec, SessionInfo};

use super::{
    DurableLaunchIdentity, LaunchAdmit, LaunchGuard, LaunchRegistry, STAGE_LAUNCH_ENV,
    launch_id_of, open_error_is_ambiguous, open_with_reconcile, should_reconcile_existing_run,
};

fn info(id: &str) -> SessionInfo {
    SessionInfo {
        id: id.into(),
        ..Default::default()
    }
}

fn fingerprint(byte: u8) -> [u8; 32] {
    [byte; 32]
}

#[test]
fn stage_launch_id_is_32_lower_hex_and_unique() {
    let first = super::mint_launch_id().expect("entropy available");
    let second = super::mint_launch_id().expect("entropy available");
    assert_eq!(first.len(), 32);
    assert!(
        first
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    );
    assert_ne!(first, second);
}

#[test]
fn stage_launch_id_rejects_malformed_values() {
    let values = [
        String::new(),
        "0".repeat(31),
        "0".repeat(33),
        "A".repeat(32),
        "g".repeat(32),
    ];
    for value in values {
        let spec = OpenSpec {
            env: vec![(STAGE_LAUNCH_ENV.into(), value.clone())],
            ..Default::default()
        };
        assert!(matches!(launch_id_of(&spec), Some(Err(_))), "{value:?}");
    }
}

#[test]
fn stage_launch_fingerprint_covers_the_entire_open_request() {
    let first = OpenSpec {
        worktree: Some("/w".into()),
        env: vec![("THEGN_STAGE_LAUNCH".into(), "a".repeat(32))],
        ..Default::default()
    };
    let changed = OpenSpec {
        env: vec![
            ("THEGN_STAGE_LAUNCH".into(), "a".repeat(32)),
            ("THEGN_STAGE_CONFIG_DIGEST".into(), "revision-b".into()),
        ],
        ..first.clone()
    };
    assert_ne!(
        super::request_fingerprint(&first, None).unwrap(),
        super::request_fingerprint(&changed, None).unwrap()
    );
}

#[test]
fn stage_launch_fingerprint_covers_authenticated_authority() {
    let spec = OpenSpec::default();
    let first = LeadCaller {
        pairing_id: "pairing-a".into(),
        label: "lead:group/tab".into(),
    };
    let changed = LeadCaller {
        pairing_id: "pairing-b".into(),
        label: "lead:group/tab".into(),
    };
    assert_ne!(
        super::request_fingerprint(&spec, Some(&first)).unwrap(),
        super::request_fingerprint(&spec, Some(&changed)).unwrap()
    );
    assert_ne!(
        super::request_fingerprint(&spec, None).unwrap(),
        super::request_fingerprint(&spec, Some(&first)).unwrap()
    );
}

#[test]
fn stage_launch_registry_replays_opened_and_refused_entries() {
    let mut registry = LaunchRegistry::default();
    assert!(matches!(
        registry.begin("a", Some(1), Some("/w"), fingerprint(1), 10),
        LaunchAdmit::Fresh
    ));
    registry.commit("a", &info("session-a"));
    assert!(
        matches!(registry.begin("a", Some(1), Some("/w"), fingerprint(1), 11), LaunchAdmit::Replay(ref replay) if replay.id == "session-a")
    );

    assert!(matches!(
        registry.begin("b", Some(2), None, fingerprint(2), 10),
        LaunchAdmit::Fresh
    ));
    registry.refuse("b");
    assert!(
        matches!(registry.begin("b", Some(2), None, fingerprint(2), 11), LaunchAdmit::Refused(message) if message.contains("first open"))
    );
}

#[test]
fn stage_launch_registry_refuses_reuse_for_another_row_or_worktree() {
    let mut registry = LaunchRegistry::default();
    assert!(matches!(
        registry.begin("a", Some(1), Some("/w"), fingerprint(1), 10),
        LaunchAdmit::Fresh
    ));
    assert!(matches!(
        registry.begin("a", Some(2), Some("/w"), fingerprint(1), 11),
        LaunchAdmit::Mismatch
    ));
    assert!(matches!(
        registry.begin("a", Some(1), Some("/other"), fingerprint(1), 11),
        LaunchAdmit::Mismatch
    ));
}

#[test]
fn stage_launch_registry_refuses_reuse_for_a_changed_open_request() {
    let mut registry = LaunchRegistry::default();
    assert!(matches!(
        registry.begin("a", Some(1), Some("/w"), fingerprint(1), 10),
        LaunchAdmit::Fresh
    ));
    assert!(matches!(
        registry.begin("a", Some(1), Some("/w"), fingerprint(2), 11),
        LaunchAdmit::Mismatch
    ));
}

#[test]
fn durable_stage_launch_identity_matches_only_its_published_session() {
    let durable = DurableLaunchIdentity {
        row: 42,
        run_gen: 9,
        stage: "review".into(),
        issuer: "claude".into(),
        worktree: "/work/42".into(),
        session_id: "session-42".into(),
    };
    assert_eq!(durable.request_key(), "dispatch:42:run:9");
    assert!(durable.matches_request(42, "review", "claude", "/work/42"));
    assert!(!durable.matches_request(42, "code", "claude", "/work/42"));
    assert!(!durable.matches_request(42, "review", "codex", "/work/42"));
    assert!(!durable.matches_request(42, "review", "claude", "/work/other"));
    assert!(durable.matches_session(&SessionInfo {
        id: "session-42".into(),
        worktree: Some("/work/42".into()),
        ..Default::default()
    }));
    assert!(!durable.matches_session(&SessionInfo {
        id: "session-42".into(),
        worktree: Some("/work/replaced".into()),
        ..Default::default()
    }));
    assert!(!durable.matches_session(&SessionInfo {
        id: "replacement-session".into(),
        worktree: Some("/work/42".into()),
        ..Default::default()
    }));
}

#[test]
fn bound_unpublished_stage_run_is_reconciled_without_a_second_spawn() {
    use thegn_core::issue::AgentDispatchStatus as Status;

    assert!(should_reconcile_existing_run(
        Status::Queued,
        "bound-session"
    ));
    assert!(should_reconcile_existing_run(
        Status::Spawning,
        "bound-session"
    ));
    assert!(!should_reconcile_existing_run(Status::Queued, ""));
    assert!(!should_reconcile_existing_run(Status::Spawning, ""));
    assert!(should_reconcile_existing_run(Status::Failed, ""));
    assert!(should_reconcile_existing_run(Status::Done, ""));
}

#[test]
fn stage_launch_registry_reports_still_opening() {
    let mut registry = LaunchRegistry::default();
    assert!(matches!(
        registry.begin("a", Some(1), None, fingerprint(1), 10),
        LaunchAdmit::Fresh
    ));
    assert!(matches!(
        registry.begin("a", Some(1), None, fingerprint(1), 11),
        LaunchAdmit::StillOpening
    ));
}

#[test]
fn stage_launch_registry_never_evicts_a_finished_entry_inside_its_ttl() {
    // THE-3428: a full registry used to evict the oldest Opened entry, so a
    // client retrying that lost launch was admitted Fresh and opened a
    // second worker.
    let mut registry = LaunchRegistry::default();
    for index in 0..super::MAX_TOMBSTONES {
        let id = format!("{index}");
        assert!(matches!(
            registry.begin(&id, None, None, fingerprint(0), index as i64),
            LaunchAdmit::Fresh
        ));
        registry.commit(&id, &info(&format!("session-{index}")));
    }
    assert!(matches!(
        registry.begin("burst", None, None, fingerprint(0), 100),
        LaunchAdmit::Refused(_)
    ));
    assert!(matches!(
        registry.begin("0", None, None, fingerprint(0), 101),
        LaunchAdmit::Replay(ref replay) if replay.id == "session-0"
    ));
}

#[test]
fn automatic_advance_can_retry_after_registry_capacity_refusal() {
    let mut registry = LaunchRegistry::default();
    for index in 0..super::MAX_TOMBSTONES {
        let id = format!("{index}");
        assert!(matches!(
            registry.begin(&id, None, None, fingerprint(0), index as i64),
            LaunchAdmit::Fresh
        ));
        registry.commit(&id, &info(&format!("session-{index}")));
    }

    // The executor reserves capacity before it writes a child dispatch row.
    let child_launch = "automatic-child-launch";
    assert!(!registry.reserve(child_launch, 100));
    assert!(!registry.entries.contains_key(child_launch));

    // Once the full registry's oldest replay record expires, the same parent
    // can retry its advance using the reserved launch identity exactly once.
    let retry_at = super::TOMBSTONE_TTL_MS + 1;
    assert!(registry.reserve(child_launch, retry_at));
    assert!(matches!(
        registry.begin(child_launch, None, None, fingerprint(1), retry_at),
        LaunchAdmit::Fresh
    ));
    registry.commit(child_launch, &info("child-session"));
    assert!(matches!(
        registry.begin(child_launch, None, None, fingerprint(1), retry_at + 1),
        LaunchAdmit::Replay(ref replay) if replay.id == "child-session"
    ));
}

#[test]
fn stage_launch_registry_is_bounded_and_never_evicts_opening() {
    let mut registry = LaunchRegistry::default();
    for index in 0..super::MAX_TOMBSTONES {
        assert!(matches!(
            registry.begin(
                &format!("{index}"),
                None,
                None,
                fingerprint(0),
                index as i64
            ),
            LaunchAdmit::Fresh
        ));
    }
    assert!(matches!(
        registry.begin("overflow", None, None, fingerprint(0), 100),
        LaunchAdmit::Refused(_)
    ));

    // A finished entry inside its TTL is not evicted either; it frees once
    // it ages out.
    registry.refuse("0");
    assert!(matches!(
        registry.begin("replacement", None, None, fingerprint(0), 101),
        LaunchAdmit::Refused(_)
    ));
    assert!(registry.entries.contains_key("0"));
    let aged = super::TOMBSTONE_TTL_MS + 1;
    assert!(matches!(
        registry.begin("replacement", None, None, fingerprint(0), aged),
        LaunchAdmit::Fresh
    ));
    assert!(!registry.entries.contains_key("0"));
    assert!(
        registry.entries.contains_key("1"),
        "Opening is never dropped"
    );
    assert_eq!(registry.entries.len(), super::MAX_TOMBSTONES);
}

#[test]
fn stage_launch_dropped_guard_records_a_refusal() {
    let registry = Mutex::new(LaunchRegistry::default());
    assert!(matches!(
        registry
            .lock()
            .unwrap()
            .begin("a", None, None, fingerprint(0), 10),
        LaunchAdmit::Fresh
    ));
    drop(LaunchGuard::new(&registry, "a"));
    assert!(matches!(
        registry
            .lock()
            .unwrap()
            .begin("a", None, None, fingerprint(0), 11),
        LaunchAdmit::Refused(_)
    ));
}

#[test]
fn stage_launch_open_error_classification() {
    let status = anyhow::Error::new(ControlRequestError::new(409, "conflict"));
    assert!(!open_error_is_ambiguous(&status));
    assert!(!open_error_is_ambiguous(&status.context("wrapped")));
    assert!(open_error_is_ambiguous(&anyhow::Error::new(
        ControlBoundError::RequestTimeout
    )));
    assert!(open_error_is_ambiguous(&anyhow::Error::new(
        std::io::Error::other("reset")
    )));
}

#[tokio::test]
async fn stage_launch_reconcile_retries_once_after_an_ambiguous_error() {
    let calls = std::cell::Cell::new(0);
    let opened = info("same-session");
    let result = open_with_reconcile(|| {
        let call = calls.get();
        calls.set(call + 1);
        std::future::ready(if call == 0 {
            Err(anyhow::Error::new(ControlBoundError::RequestTimeout))
        } else {
            Ok(opened.clone())
        })
    })
    .await
    .expect("retry adopts session");
    assert_eq!(result.id, "same-session");
    assert_eq!(calls.get(), 2);
}

#[tokio::test]
async fn stage_launch_reconcile_never_retries_a_typed_refusal() {
    let calls = std::cell::Cell::new(0);
    let result = open_with_reconcile(|| {
        calls.set(calls.get() + 1);
        std::future::ready(Err(anyhow::Error::new(ControlRequestError::new(
            409, "refused",
        ))))
    })
    .await;
    assert!(matches!(result, Err(error) if error.downcast_ref::<ControlRequestError>().is_some()));
    assert_eq!(calls.get(), 1);
}
