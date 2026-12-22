//! The in-process host as a neighbour: where its socket lives, what panes are
//! told about it, what a program in a pane may do through it, and what the
//! handle says about the version of the service it reached.

use std::sync::atomic::Ordering;

use thegn_proto::view::FEATURE_VIEWS_V1;
use thegn_svc::control::OpenSpec;
use thegn_svc::control::client::ControlRequestError;
use thegn_svc::ipc::{BindOutcome, IpcEndpoint, IpcListener};

use super::fixture::{hosted, seed};
use super::*;
use crate::testenv::IsolatedState;

fn cat() -> OpenSpec {
    let sh = thegn_core::util::which_path("sh").unwrap_or_else(|| "/bin/sh".into());
    OpenSpec {
        argv: vec![sh, "-c".into(), "exec cat".into()],
        rows: 24,
        cols: 80,
        ..Default::default()
    }
}

#[tokio::test]
async fn panes_are_offered_only_the_socket_the_host_actually_bound() {
    let state = IsolatedState::new();
    let (handle, wake) = hosted(&state, "offer");
    assert_eq!(
        handle.pane_control_socket().await,
        None,
        "nothing bound yet"
    );

    let _over = handle.over_its_socket(wake).await;
    let offered = handle.pane_control_socket().await.expect("bound");
    assert_eq!(Some(offered.as_path()), handle.hosted_control_socket());
    assert!(offered.exists());

    handle.shutdown().await;
    assert_eq!(
        handle.pane_control_socket().await,
        None,
        "after shutdown there is nothing to offer"
    );
}

#[tokio::test]
async fn a_taken_canonical_path_neither_blocks_the_host_nor_is_offered_to_panes() {
    let state = IsolatedState::new();
    let seed = seed(&state, "taken");
    let canonical = seed.socket.clone();
    // Another service (a daemon, another UI) already owns the canonical path.
    std::fs::create_dir_all(canonical.parent().unwrap()).unwrap();
    let BindOutcome::Bound(_other) =
        IpcListener::bind_exclusive(&IpcEndpoint::for_socket_path(&canonical))
            .await
            .unwrap()
    else {
        panic!("the canonical path was free");
    };

    let handle = ControlHandle::in_process(seed, Arc::new(NoWake));
    handle.try_bind().await;
    let offered = handle
        .pane_control_socket()
        .await
        .expect("the host binds a path of its own");
    assert_ne!(offered, canonical, "never the other service's endpoint");
    handle.shutdown().await;
}

#[tokio::test]
async fn when_the_host_cannot_bind_panes_are_offered_nothing_and_sessions_still_open() {
    let state = IsolatedState::new();
    let mut seed = seed(&state, "blocked");
    // A directory cannot be made under a file, so the bind must fail.
    let blocker = state.root().join("not-a-directory");
    std::fs::write(&blocker, b"x").unwrap();
    seed.socket = blocker.join("c.sock");

    let handle = ControlHandle::in_process(seed, Arc::new(NoWake));
    handle.try_bind().await;
    assert_eq!(handle.pane_control_socket().await, None);
    assert!(!handle.hosted_control_socket_bound().await);
    // Not retried on the next attempt either (the failure was logged once).
    handle.try_bind().await;
    assert_eq!(handle.pane_control_socket().await, None);

    let info = handle.open(cat()).await.expect("a session opens anyway");
    handle.kill(&info.id).await.unwrap();
    handle.shutdown().await;
}

#[tokio::test]
async fn a_program_in_a_pane_cannot_shut_the_host_service_down_through_its_socket() {
    let state = IsolatedState::new();
    let (handle, wake) = hosted(&state, "shutdown");
    let from_a_pane = handle.over_its_socket(wake).await;
    let Transport::Socket(client) = &*from_a_pane.transport else {
        unreachable!("over_its_socket returns a socket handle");
    };

    let error = client
        .call_raw("POST", "/v1/daemon/shutdown", None)
        .await
        .expect_err("the shutdown verb is refused on the host's socket");
    let refusal = error
        .downcast_ref::<ControlRequestError>()
        .expect("a typed refusal");
    assert_eq!(refusal.code(), Some(ControlErrorCode::FailedPrecondition));
    assert!(refusal.to_string().contains("quit the UI"), "{refusal}");

    // The service is untouched: still accepting, still answering on the socket.
    assert!(handle.hosted_service().accepting.load(Ordering::SeqCst));
    from_a_pane
        .sessions()
        .await
        .expect("the socket still answers");
    let info = handle.open(cat()).await.expect("and sessions still open");
    handle.kill(&info.id).await.unwrap();

    // The UI itself still stops its service when it quits.
    handle.shutdown().await;
    assert!(!handle.hosted_service().accepting.load(Ordering::SeqCst));
}

#[tokio::test]
async fn the_handle_reports_the_same_features_in_process_and_over_the_socket() {
    let state = IsolatedState::new();
    let (hosting, wake) = hosted(&state, "features");
    let over = hosting.over_its_socket(wake).await;

    let direct = hosting.features().await.unwrap();
    assert!(direct.iter().any(|f| f == FEATURE_VIEWS_V1), "{direct:?}");
    assert_eq!(over.features().await.unwrap(), direct);

    assert_eq!(over.skew(&[FEATURE_VIEWS_V1]).await.unwrap(), Skew::Ok);
    assert_eq!(
        over.skew(&[FEATURE_VIEWS_V1, "from-the-future"])
            .await
            .unwrap(),
        Skew::Degraded {
            missing: vec!["from-the-future".to_owned()]
        }
    );

    // Read once per connection: the answer outlives the service that gave it.
    hosting.shutdown().await;
    assert_eq!(over.features().await.unwrap(), direct);
}

#[tokio::test]
async fn an_unreachable_service_has_no_features_to_report_and_nothing_is_remembered() {
    let state = IsolatedState::new();
    let handle = ControlHandle::socket(
        ControlClient::new(ControlAddr::Unix(state.root().join("nobody.sock"))),
        Arc::new(NoWake),
    );
    assert!(matches!(
        handle.features().await,
        Err(HandleError::Transport(_))
    ));
    assert!(matches!(
        handle.skew(&[FEATURE_VIEWS_V1]).await,
        Err(HandleError::Transport(_))
    ));
}

#[tokio::test]
async fn starting_a_producer_through_the_handle_is_idempotent_and_a_socket_starts_none() {
    let state = IsolatedState::new();
    let (handle, wake) = hosted(&state, "producers");
    // The push inbox is off in the default configuration, so starting it
    // spawns nothing, which keeps this test free of a live background task.
    assert_eq!(
        handle.start_producers(&[Producer::PushInbox]),
        vec![Producer::PushInbox]
    );
    assert!(handle.start_producers(&[Producer::PushInbox]).is_empty());
    assert!(handle.start_producers(&[]).is_empty());

    let over = handle.over_its_socket(wake).await;
    assert!(
        over.start_producers(&Producer::ALL).is_empty(),
        "a daemon already runs its own producers"
    );
    handle.shutdown().await;
}
