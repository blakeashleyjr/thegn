//! Idempotency keys on mutations and pane input.

use super::*;

#[tokio::test]
async fn idempotency_key_replays_a_mutation_without_applying_it_twice() {
    let r = rig(false);
    let bearer = token(&r, "admin");
    let key = "AbCdEfGhIjKlMnOpQrStUv";
    let app = router(r.state.clone());

    let send = |branch: &str| {
        Request::builder()
            .method("POST")
            .uri("/v1/worktrees")
            .header("authorization", format!("Bearer {bearer}"))
            .header("idempotency-key", key)
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({"branch": branch, "repo": "/r"}).to_string(),
            ))
            .unwrap()
    };

    let first = app.clone().oneshot(send("feature-a")).await.unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    let first_body = axum::body::to_bytes(first.into_body(), 64 * 1024)
        .await
        .unwrap();
    let replay = app.clone().oneshot(send("feature-a")).await.unwrap();
    assert_eq!(replay.status(), StatusCode::OK);
    assert_eq!(replay.headers()["idempotent-replay"], "true");
    let replay_body = axum::body::to_bytes(replay.into_body(), 64 * 1024)
        .await
        .unwrap();
    assert_eq!(first_body, replay_body);
    assert_eq!(
        r.api
            .calls()
            .iter()
            .filter(|call| call.starts_with("worktree_create:"))
            .count(),
        1
    );

    let mismatch = app.oneshot(send("feature-b")).await.unwrap();
    assert_eq!(mismatch.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        r.api
            .calls()
            .iter()
            .filter(|call| call.starts_with("worktree_create:"))
            .count(),
        1
    );
}

/// `pr_queue.add` is keyed: a retry with the same key replays the reply
/// without a second forge call, and the same key with another body is refused.
/// `pr_queue.refresh` is naturally idempotent (single-flight in the daemon), so
/// a key does not turn a second request into a replay.
#[tokio::test]
async fn pr_queue_add_is_replayed_by_key_and_refresh_is_not() {
    let r = rig(false);
    let bearer = token(&r, "git");
    let key = "AbCdEfGhIjKlMnOpQrStUv";
    let app = router(r.state.clone());
    let send = |uri: &str, body: serde_json::Value| {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header("authorization", format!("Bearer {bearer}"))
            .header("idempotency-key", key)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    let count = |prefix: &str| {
        r.api
            .calls()
            .iter()
            .filter(|call| call.starts_with(prefix))
            .count()
    };

    let add = serde_json::json!({"worktree": "/w", "pr": 7});
    let first = app
        .clone()
        .oneshot(send("/v1/pr_queue/add", add.clone()))
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    let replay = app
        .clone()
        .oneshot(send("/v1/pr_queue/add", add))
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::OK);
    assert_eq!(replay.headers()["idempotent-replay"], "true");
    assert_eq!(
        count("pr_queue_add:"),
        1,
        "one forge call however many retries"
    );
    let mismatch = app
        .clone()
        .oneshot(send(
            "/v1/pr_queue/add",
            serde_json::json!({"worktree": "/w", "pr": 8}),
        ))
        .await
        .unwrap();
    assert_eq!(mismatch.status(), StatusCode::BAD_REQUEST);
    assert_eq!(count("pr_queue_add:"), 1);

    // Refresh is not keyed: both requests reach the API (it answers the second
    // with `already_running` itself).
    for _ in 0..2 {
        let status = app
            .clone()
            .oneshot(send(
                "/v1/pr_queue/refresh",
                serde_json::json!({"repo": "/r"}),
            ))
            .await
            .unwrap();
        assert_eq!(status.status(), StatusCode::OK);
    }
    assert_eq!(count("pr_queue_refresh:"), 2);
}

/// One keyed `POST /v1/worktrees` through the real router.
fn keyed_create(
    bearer: Option<&str>,
    key: &str,
    body: serde_json::Value,
    uri: &str,
) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri(uri)
        .header("idempotency-key", key)
        .header("content-type", "application/json");
    if let Some(bearer) = bearer {
        builder = builder.header("authorization", format!("Bearer {bearer}"));
    }
    builder.body(Body::from(body.to_string())).unwrap()
}

/// A keyed request to a path the router does not serve (here a trailing
/// slash) is a plain 404: it must not claim the key, or the caller's corrected
/// retry is refused as a reuse of that key for a different request.
#[tokio::test]
async fn idempotency_key_is_not_claimed_by_an_unrouted_path() {
    let r = rig(false);
    let bearer = token(&r, "admin");
    let key = "AbCdEfGhIjKlMnOpQrStUv";
    let app = router(r.state.clone());

    let send = |uri: &str| {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header("authorization", format!("Bearer {bearer}"))
            .header("idempotency-key", key)
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({"branch": "feature-a", "repo": "/r"}).to_string(),
            ))
            .unwrap()
    };

    let unrouted = app.clone().oneshot(send("/v1/worktrees/")).await.unwrap();
    assert_eq!(unrouted.status(), StatusCode::NOT_FOUND);
    assert_eq!(create_calls(&r), 0);

    let corrected = app.clone().oneshot(send("/v1/worktrees")).await.unwrap();
    assert_eq!(corrected.status(), StatusCode::OK);
    assert!(corrected.headers().get("idempotent-replay").is_none());
    assert_eq!(create_calls(&r), 1);
}

/// Matchit accepts an empty interior parameter, so `POST /v1/sessions//split`
/// reaches the split handler with `s = ""`. The idempotency adapter resolves it
/// by the router's matched template: a malformed key is still refused, and a
/// valid key still claims and replays without dispatching twice.
#[tokio::test]
async fn idempotency_key_still_guards_an_empty_interior_parameter() {
    let r = rig(false);
    let bearer = token(&r, "admin");
    let app = router(r.state.clone());
    let body = serde_json::json!({"dir": "right"}).to_string();
    let send = |key: &str, body: &str| {
        Request::builder()
            .method("POST")
            .uri("/v1/sessions//split")
            .header("authorization", format!("Bearer {bearer}"))
            .header("idempotency-key", key)
            .header("content-type", "application/json")
            .body(Body::from(body.to_owned()))
            .unwrap()
    };
    let split_calls = || {
        r.api
            .calls()
            .iter()
            .filter(|call| call.starts_with("split:"))
            .count()
    };

    let malformed = app.clone().oneshot(send("short", &body)).await.unwrap();
    assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
    assert_eq!(split_calls(), 0, "a malformed key never runs the handler");

    let key = "AbCdEfGhIjKlMnOpQrStUv";
    let first = app.clone().oneshot(send(key, &body)).await.unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    let replay = app.clone().oneshot(send(key, &body)).await.unwrap();
    assert_eq!(replay.status(), StatusCode::OK);
    assert_eq!(replay.headers()["idempotent-replay"], "true");
    assert_eq!(split_calls(), 1, "one split however many retries");

    let other = serde_json::json!({"dir": "down"}).to_string();
    let mismatch = app.oneshot(send(key, &other)).await.unwrap();
    assert_eq!(mismatch.status(), StatusCode::BAD_REQUEST);
    assert_eq!(split_calls(), 1);
}

fn create_calls(r: &Rig) -> usize {
    r.api
        .calls()
        .iter()
        .filter(|call| call.starts_with("worktree_create:"))
        .count()
}

/// The principal of the only pairing the rig has minted so far.
fn sole_principal(r: &Rig) -> String {
    use thegn_core::store::ControlStore as _;
    let rows = r.db.lock().unwrap().pairings().unwrap();
    assert_eq!(rows.len(), 1, "call before anything else mints a pairing");
    format!("t:{}", rows[0].pairing_id)
}

#[tokio::test]
async fn idempotent_work_finishes_and_is_recorded_when_the_caller_goes_away() {
    let r = rig(false);
    r.api
        .create_delay_ms
        .store(150, std::sync::atomic::Ordering::Relaxed);
    let bearer = token(&r, "admin");
    let key = "AbCdEfGhIjKlMnOpQrStUv";
    let app = router(r.state.clone());
    let body = serde_json::json!({"branch": "feature-a", "repo": "/r"});

    // The client gives up after 20 ms; the request future is dropped.
    let abandoned = tokio::time::timeout(
        std::time::Duration::from_millis(20),
        app.clone().oneshot(keyed_create(
            Some(&bearer),
            key,
            body.clone(),
            "/v1/worktrees",
        )),
    )
    .await;
    assert!(abandoned.is_err(), "the caller went away before the reply");

    // The retry right away finds the work still running, not a second run.
    let during = app
        .clone()
        .oneshot(keyed_create(
            Some(&bearer),
            key,
            body.clone(),
            "/v1/worktrees",
        ))
        .await
        .unwrap();
    assert_eq!(during.status(), StatusCode::CONFLICT);
    assert_eq!(body_json(during).await["code"], "in_progress");

    // The handler was not cancelled with the request: it completes and the
    // outcome is recorded, so the next retry replays it.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let replay = app
        .clone()
        .oneshot(keyed_create(Some(&bearer), key, body, "/v1/worktrees"))
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::OK);
    assert_eq!(replay.headers()["idempotent-replay"], "true");
    assert_eq!(create_calls(&r), 1, "one application however many retries");
}

#[tokio::test]
async fn a_key_is_scoped_to_its_pairing_and_never_reveals_another_pairings_outcome() {
    let r = rig(false);
    let a = token_with_label(&r, "admin", "pairing-a".into());
    let b = token_with_label(&r, "admin", "pairing-b".into());
    let key = "AbCdEfGhIjKlMnOpQrStUv";
    let app = router(r.state.clone());
    let first = app
        .clone()
        .oneshot(keyed_create(
            Some(&a),
            key,
            serde_json::json!({"branch": "mine", "repo": "/r"}),
            "/v1/worktrees",
        ))
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);

    // The same key from pairing B, with ANOTHER body: not a mismatch (it
    // cannot even see that A used the key), not a replay, a fresh application.
    let other = app
        .clone()
        .oneshot(keyed_create(
            Some(&b),
            key,
            serde_json::json!({"branch": "theirs", "repo": "/r"}),
            "/v1/worktrees",
        ))
        .await
        .unwrap();
    assert_eq!(other.status(), StatusCode::OK);
    assert!(other.headers().get("idempotent-replay").is_none());
    assert_eq!(body_json(other).await["branch"], "theirs");
    assert_eq!(create_calls(&r), 2);

    // The same key AND body from pairing B replays B's own reply, once.
    let again = app
        .clone()
        .oneshot(keyed_create(
            Some(&b),
            key,
            serde_json::json!({"branch": "theirs", "repo": "/r"}),
            "/v1/worktrees",
        ))
        .await
        .unwrap();
    assert_eq!(again.headers()["idempotent-replay"], "true");
    assert_eq!(create_calls(&r), 2);
}

#[tokio::test]
async fn an_unauthenticated_or_unscoped_caller_never_reaches_the_key_store() {
    let r = rig(false);
    let key = "AbCdEfGhIjKlMnOpQrStUv";
    let app = router(r.state.clone());
    let body = serde_json::json!({"branch": "feature-a", "repo": "/r"});
    for bearer in [None, Some("not-a-real-token")] {
        let response = app
            .clone()
            .oneshot(keyed_create(bearer, key, body.clone(), "/v1/worktrees"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    // A read-only token is refused for the scope before any claim.
    let read = token(&r, "read");
    let refused = app
        .clone()
        .oneshot(keyed_create(
            Some(&read),
            key,
            body.clone(),
            "/v1/worktrees",
        ))
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert_eq!(create_calls(&r), 0);
    // Nothing was claimed under the key by any of them: a legitimate caller
    // starts fresh and is not told the key was ever used.
    let admin = token(&r, "admin");
    let ok = app
        .oneshot(keyed_create(Some(&admin), key, body, "/v1/worktrees"))
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
    assert!(ok.headers().get("idempotent-replay").is_none());
}

#[tokio::test]
async fn the_fingerprint_covers_the_body_the_query_and_the_path() {
    let r = rig(false);
    let bearer = token(&r, "admin");
    let key = "AbCdEfGhIjKlMnOpQrStUv";
    let app = router(r.state.clone());
    let body = serde_json::json!({"branch": "feature-a", "repo": "/r"});
    let send = |body: serde_json::Value, uri: &'static str| {
        app.clone()
            .oneshot(keyed_create(Some(&bearer), key, body, uri))
    };
    assert_eq!(
        send(body.clone(), "/v1/worktrees").await.unwrap().status(),
        StatusCode::OK
    );
    // Same body, key-order shuffled: the canonical form is the same request.
    let shuffled = serde_json::json!({"repo": "/r", "branch": "feature-a"});
    assert_eq!(
        send(shuffled, "/v1/worktrees").await.unwrap().headers()["idempotent-replay"],
        "true"
    );
    // A query parameter changes the request.
    let q = send(body.clone(), "/v1/worktrees?force=1").await.unwrap();
    assert_eq!(q.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(q).await["code"], "bad_request");
    // A different capability on the same key is also a different request.
    let other = app
        .clone()
        .oneshot(keyed_create(
            Some(&bearer),
            key,
            serde_json::json!({"repo": "/r"}),
            // Another BY-KEY capability: a route that is not replayed by key
            // (workspaces.add) never reaches the claim and answers for itself.
            "/v1/git/sync",
        ))
        .await
        .unwrap();
    assert_eq!(other.status(), StatusCode::BAD_REQUEST);
    assert_eq!(create_calls(&r), 1);
}

#[tokio::test]
async fn malformed_duplicate_or_missing_keys_are_handled_without_running_unprotected() {
    let r = rig(false);
    let bearer = token(&r, "admin");
    let app = router(r.state.clone());
    let body = serde_json::json!({"branch": "feature-a", "repo": "/r"}).to_string();
    let build = |keys: &[&[u8]]| {
        let mut builder = Request::builder()
            .method("POST")
            .uri("/v1/worktrees")
            .header("authorization", format!("Bearer {bearer}"))
            .header("content-type", "application/json");
        for key in keys {
            builder = builder.header(
                "idempotency-key",
                axum::http::HeaderValue::from_bytes(key).unwrap(),
            );
        }
        builder.body(Body::from(body.clone())).unwrap()
    };
    for keys in [
        vec![b"short".as_slice()],
        vec![
            b"AbCdEfGhIjKlMnOpQrStUv".as_slice(),
            b"AbCdEfGhIjKlMnOpQrStUw".as_slice(),
        ],
        vec!["AbCdEfGhIjKlMnOpQrStU\u{e9}".as_bytes()],
    ] {
        let response = app.clone().oneshot(build(&keys)).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{keys:?}");
    }
    assert_eq!(
        create_calls(&r),
        0,
        "a bad key never falls back to an unkeyed run"
    );
    // No key at all keeps today's behavior: it just runs, every time.
    for _ in 0..2 {
        let response = app.clone().oneshot(build(&[])).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    assert_eq!(create_calls(&r), 2);
}

#[tokio::test]
async fn a_refusal_frees_the_key_and_an_uncertain_failure_poisons_it() {
    let r = rig(false);
    let bearer = token(&r, "admin");
    let app = router(r.state.clone());
    let send = |key: &str, branch: &str| {
        app.clone().oneshot(keyed_create(
            Some(&bearer),
            key,
            serde_json::json!({"branch": branch, "repo": "/r"}),
            "/v1/worktrees",
        ))
    };
    // 429: the handler declined before doing anything. The retry with the SAME
    // key runs again instead of replaying the refusal forever.
    let busy_key = "BusyBusyBusyBusyBusyBusy";
    assert_eq!(
        send(busy_key, "busy").await.unwrap().status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        send(busy_key, "busy").await.unwrap().status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(create_calls(&r), 2, "a released key lets the retry run");
    // 503 without `retryable`: the effect is uncertain. The caller sees the
    // failure now; every later use of the key answers outcome_unknown and does
    // NOT run the verb a second time.
    let flaky_key = "FlakyFlakyFlakyFlakyFlaky";
    assert_eq!(
        send(flaky_key, "flaky").await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let retry = send(flaky_key, "flaky").await.unwrap();
    assert_eq!(retry.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body_json(retry).await["code"], "outcome_unknown");
    assert_eq!(create_calls(&r), 3);
    // A deterministic refusal (404) is a real answer and is replayed.
    let missing_key = "MissingMissingMissingMissing";
    assert_eq!(
        send(missing_key, "missing").await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    let replay = send(missing_key, "missing").await.unwrap();
    assert_eq!(replay.status(), StatusCode::NOT_FOUND);
    assert_eq!(replay.headers()["idempotent-replay"], "true");
    assert_eq!(create_calls(&r), 4);
}

#[tokio::test]
async fn a_prior_daemon_epochs_claim_answers_outcome_unknown_and_is_not_rerun() {
    let r = rig(false);
    let bearer = token(&r, "admin");
    let key = "AbCdEfGhIjKlMnOpQrStUv";
    let app = router(r.state.clone());
    let body = serde_json::json!({"branch": "feature-a", "repo": "/r"});
    // Plant the row a crashed daemon left behind: claimed, never completed.
    // Same fingerprint as the real request, a DIFFERENT epoch.
    let route = crate::control::routes::route_row_for_template("POST", "/v1/worktrees").unwrap();
    let fp = crate::control::idempotency_http::request_fingerprint(
        "worktrees.create",
        body.to_string().as_bytes(),
        &route,
        "/v1/worktrees",
        "",
    );
    let principal = sole_principal(&r);
    {
        use thegn_core::idempotency::{IdempotencyKey, IdempotencyRecord, IdempotencyState};
        use thegn_core::store::IdempotencyStore as _;
        r.db.lock()
            .unwrap()
            .insert_idempotency_if_absent(&IdempotencyRecord {
                identity: IdempotencyKey {
                    principal,
                    key: key.into(),
                },
                capability: "worktrees.create".into(),
                fingerprint: fp,
                state: IdempotencyState::InFlight,
                epoch: "a-previous-daemon".into(),
                created_ms: 1,
                completed_ms: None,
            })
            .unwrap();
    }
    let retry = app
        .clone()
        .oneshot(keyed_create(Some(&bearer), key, body, "/v1/worktrees"))
        .await
        .unwrap();
    assert_eq!(retry.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body_json(retry).await["code"], "outcome_unknown");
    assert_eq!(
        create_calls(&r),
        0,
        "an uncertain effect is never applied again"
    );
}

#[tokio::test]
async fn a_secret_bearing_reply_is_never_stored_and_its_replay_is_already_applied() {
    let r = rig(false);
    let bearer = token(&r, "admin");
    let key = "AbCdEfGhIjKlMnOpQrStUv";
    let app = router(r.state.clone());
    let send = || {
        app.clone().oneshot(keyed_create(
            Some(&bearer),
            key,
            serde_json::json!({"scope": "read", "label": "phone"}),
            "/v1/pairings",
        ))
    };
    let principal = sole_principal(&r);
    let first = send().await.unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    let issued = body_json(first).await;
    // The secret is the longest string the reply carries (the pairing code).
    let secret = issued
        .as_object()
        .unwrap()
        .values()
        .filter_map(|value| value.as_str())
        .max_by_key(|value| value.len())
        .expect("the issue reply carries a code")
        .to_owned();
    assert!(secret.len() >= 8, "{issued}");
    let replay = send().await.unwrap();
    assert_eq!(replay.status(), StatusCode::CONFLICT);
    let replayed = body_json(replay).await;
    assert_eq!(replayed["code"], "already_applied");
    assert!(
        !replayed.to_string().contains(&secret),
        "the secret is never served twice"
    );
    // The stored row carries the status but no body.
    let row = {
        use thegn_core::store::IdempotencyStore as _;
        r.db.lock()
            .unwrap()
            .idempotency_record(&thegn_core::idempotency::IdempotencyKey {
                principal,
                key: key.into(),
            })
            .unwrap()
            .expect("the claim was recorded")
    };
    let thegn_core::idempotency::IdempotencyState::Done(stored) = row.state else {
        panic!("completed")
    };
    assert!(stored.body.is_none() && stored.truncated);
    assert!(
        stored.code.as_deref() != Some(secret.as_str()),
        "the issued pairing code is never persisted as replay metadata"
    );
}

#[tokio::test]
async fn a_local_unix_caller_may_use_keys_under_the_local_principal() {
    let r = rig(true);
    let app = router(r.state.clone());
    let key = "AbCdEfGhIjKlMnOpQrStUv";
    let send = || {
        let mut req = keyed_create(
            None,
            key,
            serde_json::json!({"branch": "feature-a", "repo": "/r"}),
            "/v1/worktrees",
        );
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(crate::ipc::IpcConnectInfo {
                endpoint: "test".into(),
                peer: crate::ipc::PeerIdentity::UnixEuid(1000),
            }));
        app.clone().oneshot(req)
    };
    assert_eq!(send().await.unwrap().status(), StatusCode::OK);
    assert_eq!(send().await.unwrap().headers()["idempotent-replay"], "true");
    assert_eq!(create_calls(&r), 1);
}

async fn post_input_keyed(
    r: &Rig,
    bearer: &str,
    key: Option<&str>,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    post_input_keyed_path(r, bearer, key, "/v1/sessions/s1/input", body).await
}

async fn post_input_keyed_path(
    r: &Rig,
    bearer: &str,
    key: Option<&str>,
    path: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    post_input_keyed_state(
        r.state.clone(),
        bearer.to_owned(),
        key.map(str::to_owned),
        path.to_owned(),
        body,
    )
    .await
}

async fn post_input_keyed_state(
    state: ControlState,
    bearer: String,
    key: Option<String>,
    path: String,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let mut request = Request::builder()
        .method("POST")
        .uri(path)
        .header("authorization", format!("Bearer {bearer}"))
        .header("content-type", "application/json")
        .header("x-thegn-caller", "user");
    if let Some(key) = key.as_deref() {
        request = request.header("idempotency-key", key);
    }
    let request = request.body(Body::from(body.to_string())).unwrap();
    let response = router(state).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, value)
}

#[tokio::test]
async fn input_with_same_key_is_delivered_once() {
    let r = rig(false);
    let bearer = token(&r, "read,write");
    let key = "k".repeat(20);
    let body = serde_json::json!({"text":"ls","enter":true});
    let first = post_input_keyed(&r, &bearer, Some(&key), body.clone()).await;
    let replay = post_input_keyed(&r, &bearer, Some(&key), body).await;
    assert_eq!(first, (StatusCode::OK, serde_json::json!({"sent":true})));
    assert_eq!(replay, (StatusCode::OK, serde_json::json!({"sent":true})));
    assert_eq!(r.api.calls(), ["send_input"]);
}

#[tokio::test]
async fn concurrent_input_retry_waits_for_and_replays_first_result() {
    let r = rig(false);
    r.api
        .hold_send_input
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let bearer = token(&r, "read,write");
    let key = "k".repeat(20);
    let body = serde_json::json!({"text":"ls"});
    let first = tokio::spawn(post_input_keyed_state(
        r.state.clone(),
        bearer.clone(),
        Some(key.clone()),
        "/v1/sessions/s1/input".into(),
        body.clone(),
    ));
    r.api.send_input_started.notified().await;
    let second = tokio::spawn(post_input_keyed_state(
        r.state.clone(),
        bearer,
        Some(key),
        "/v1/sessions/s1/input".into(),
        body,
    ));
    r.api.release_send_input.notify_one();
    assert_eq!(first.await.unwrap().0, StatusCode::OK);
    assert_eq!(second.await.unwrap().0, StatusCode::OK);
    assert_eq!(r.api.calls(), ["send_input"]);
}

#[tokio::test]
async fn completed_api_error_is_replayed_without_redispatch() {
    let r = rig(false);
    r.api
        .fail_send_input
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let bearer = token(&r, "read,write");
    let key = "k".repeat(20);
    let body = serde_json::json!({"text":"ls"});
    let first = post_input_keyed(&r, &bearer, Some(&key), body.clone()).await;
    let replay = post_input_keyed(&r, &bearer, Some(&key), body).await;
    assert_eq!(first, replay);
    assert_eq!(first.0, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(r.api.calls(), ["send_input"]);
}

#[tokio::test]
async fn completed_internal_input_error_is_correlated_and_replayed() {
    let r = rig(false);
    r.api
        .fail_send_input_internal
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let bearer = token(&r, "read,write");
    let key = "k".repeat(20);
    let body = serde_json::json!({"text":"ls"});
    let first = post_input_keyed(&r, &bearer, Some(&key), body.clone()).await;
    let replay = post_input_keyed(&r, &bearer, Some(&key), body).await;
    assert_eq!(first.0, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(first.1, replay.1);
    let request_id = first.1["request_id"].as_str().expect("request id");
    assert!(crate::control::http::valid_internal_request_id(request_id));
    let logged = crate::control::http::internal_error_log_line(
        request_id,
        &anyhow::anyhow!("internal input write failed"),
    );
    assert!(logged.contains(&format!("request_id={request_id}")));
    assert!(logged.contains("internal input write failed"));
    assert_eq!(r.api.calls(), ["send_input"]);
}

#[tokio::test]
async fn cancelled_input_reservation_is_retryable() {
    let r = rig(false);
    r.api
        .hold_send_input
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let bearer = token(&r, "read,write");
    let key = "k".repeat(20);
    let body = serde_json::json!({"text":"ls"});
    let first = tokio::spawn(post_input_keyed_state(
        r.state.clone(),
        bearer.clone(),
        Some(key.clone()),
        "/v1/sessions/s1/input".into(),
        body.clone(),
    ));
    r.api.send_input_started.notified().await;
    first.abort();
    assert!(first.await.is_err());
    r.api
        .hold_send_input
        .store(false, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        post_input_keyed(&r, &bearer, Some(&key), body).await.0,
        StatusCode::OK
    );
    assert_eq!(r.api.calls(), ["send_input", "send_input"]);
}

#[tokio::test]
async fn input_with_same_key_and_different_body_is_409() {
    let r = rig(false);
    let bearer = token(&r, "read,write");
    let key = "k".repeat(20);
    assert_eq!(
        post_input_keyed(&r, &bearer, Some(&key), serde_json::json!({"text":"a"}))
            .await
            .0,
        StatusCode::OK
    );
    let (status, body) =
        post_input_keyed(&r, &bearer, Some(&key), serde_json::json!({"text":"b"})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "conflict");
    let (status, _) =
        post_input_keyed(&r, &bearer, Some(&key), serde_json::json!({"b64":"YQ=="})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(r.api.calls(), ["send_input"]);
}

#[tokio::test]
async fn input_without_key_is_unchanged() {
    let r = rig(false);
    let bearer = token(&r, "read,write");
    let body = serde_json::json!({"text":"ls","enter":true});
    assert_eq!(
        post_input_keyed(&r, &bearer, None, body.clone()).await.0,
        StatusCode::OK
    );
    assert_eq!(
        post_input_keyed(&r, &bearer, None, body).await.0,
        StatusCode::OK
    );
    assert_eq!(r.api.calls(), ["send_input", "send_input"]);
}

#[test]
fn idempotency_cache_is_bounded() {
    let cache = crate::control::idempotency::InputIdempotency::default();
    let hash = crate::control::idempotency::body_hash(b"input");
    for index in 0..=crate::control::idempotency::INPUT_IDEMPOTENCY_CAP {
        let key = format!("key-{index:012}");
        let crate::control::idempotency::Begin::Fresh(reservation) =
            cache.begin("p", "s", &key, hash)
        else {
            panic!("expected fresh reservation")
        };
        reservation.finish(crate::control::idempotency::ReplayResponse {
            status: 200,
            body: serde_json::json!({"sent":true}),
        });
    }
    assert_eq!(
        cache.len(),
        crate::control::idempotency::INPUT_IDEMPOTENCY_CAP
    );
    assert!(matches!(
        cache.begin("p", "s", "key-000000000000", hash),
        crate::control::idempotency::Begin::Fresh(_)
    ));
    assert!(matches!(
        cache.begin("p", "s", "key-000000001000", hash),
        crate::control::idempotency::Begin::Replay(_)
    ));
}

#[tokio::test]
async fn key_is_scoped_to_the_pairing() {
    let r = rig(false);
    let first = token(&r, "read,write");
    let second = token(&r, "read,write");
    let key = "k".repeat(20);
    let body = serde_json::json!({"text":"ls"});
    assert_eq!(
        post_input_keyed(&r, &first, Some(&key), body.clone())
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        post_input_keyed(&r, &second, Some(&key), body).await.0,
        StatusCode::OK
    );
    assert_eq!(r.api.calls(), ["send_input", "send_input"]);
}

#[tokio::test]
async fn invalid_idempotency_key_is_400() {
    let r = rig(false);
    let bearer = token(&r, "read,write");
    for key in [
        "k".repeat(15),
        "k".repeat(65),
        format!("{}x/y", "k".repeat(16)),
        format!("{} x", "k".repeat(16)),
    ] {
        let (status, _) =
            post_input_keyed(&r, &bearer, Some(&key), serde_json::json!({"text":"a"})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "key {key:?}");
    }
    assert!(r.api.calls().is_empty());
}

#[tokio::test]
async fn lead_input_replay_writes_once() {
    let r = rig(false);
    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());
    let key = "k".repeat(20);
    let body = serde_json::json!({"text":"ls"});
    assert_eq!(
        post_input_keyed_path(&r, &lead, Some(&key), "/v1/sessions/w1/input", body.clone())
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        post_input_keyed_path(&r, &lead, Some(&key), "/v1/sessions/w1/input", body)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        r.api.calls(),
        [
            format!("lead_input_precheck:{LEAD_LABEL}:w1"),
            format!("send_input_confined:{LEAD_LABEL}:w1:ls"),
            format!("lead_input_precheck:{LEAD_LABEL}:w1"),
        ]
    );
}

#[tokio::test]
async fn ordinary_listener_success_does_not_bypass_lead_session_authorization_on_replay() {
    let mut r = rig(false);
    let bearer = token(&r, "read,write");
    let key = "k".repeat(20);
    let body = serde_json::json!({"text":"ls"});
    assert_eq!(
        post_input_keyed(&r, &bearer, Some(&key), body.clone())
            .await
            .0,
        StatusCode::OK
    );
    r.state.lead_listener = true;
    r.api
        .reject_confined_input
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        post_input_keyed_path(&r, &bearer, Some(&key), "/v1/sessions/s1/input", body)
            .await
            .0,
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(r.api.calls(), ["send_input", "lead_input_precheck:test:s1"]);
}

/// THE-4058: a keyed retry is answered from the store and adds no event, so
/// the request path never becomes the resource ("opened agent in sessions").
#[tokio::test]
async fn a_keyed_lead_retry_is_logged_once_and_never_names_the_route() {
    use crate::control::lead_audit::captured;
    let r = rig(false);
    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());
    let key = "k".repeat(thegn_core::idempotency::KEY_MIN_LEN);
    let mut events = Vec::new();
    for _ in 0..2 {
        let (status, reply) =
            post_input_keyed_path(&r, &lead, Some(&key), "/v1/sessions", agent_open_body()).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        events.extend(captured::take());
    }
    assert_eq!(r.api.calls(), [format!("open_confined:{LEAD_LABEL}")]);
    let described: Vec<_> = events
        .iter()
        .map(|event| {
            thegn_core::lead_events::describe(&event.capability, &event.resource, &event.outcome)
        })
        .collect();
    assert_eq!(described, ["opened agent in feature"]);
}

/// THE-4058: a keyed call refused for scope, before its handler runs, is
/// logged with the reply's text and no resource.
#[tokio::test]
async fn a_keyed_lead_scope_refusal_is_logged_with_its_text() {
    use crate::control::lead_audit::captured;
    let mut r = rig(false);
    r.state.lead_listener = true;
    let lead = token_with_label(&r, "read", LEAD_LABEL.to_string());
    let key = "k".repeat(thegn_core::idempotency::KEY_MIN_LEN);
    for (path, body, capability) in [
        ("/v1/sessions", agent_open_body(), "sessions.open"),
        (
            "/v1/actions/invoke",
            serde_json::json!({"id": "mark-all-read"}),
            "actions.invoke",
        ),
    ] {
        let (status, reply) = post_input_keyed_path(&r, &lead, Some(&key), path, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {reply}");
        let events = captured::take();
        assert_eq!(events.len(), 1, "{path}: {events:?}");
        let event = &events[0];
        assert_eq!(event.capability, capability);
        assert_eq!(event.outcome, "no_scope");
        assert_eq!(event.resource, "");
        assert!(!refusal_text(&reply).is_empty(), "{path}: {reply}");
        assert_eq!(event.refusal, Some(refusal_text(&reply)));
        let args = event.args.as_deref().unwrap();
        assert!(!args.contains("review the diff"), "{args}");
    }
    assert!(r.api.calls().is_empty(), "{:?}", r.api.calls());
}

/// The generic client's path end to end: `build_call` plus a real connection to
/// the real router over the fake API, on both HTTP transports.
#[tokio::test]
async fn two_raw_client_calls_with_one_key_create_once() {
    use crate::control::client::{ControlAddr, ControlClient};

    for origin in [false, true] {
        let r = rig(false);
        let token = token(&r, "admin");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let app = router(r.state.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = ControlClient::new(if origin {
            ControlAddr::HttpOrigin {
                origin: format!("http://{addr}"),
                token,
            }
        } else {
            ControlAddr::Tcp { addr, token }
        });
        let create = async |key: Option<&str>| {
            let params = serde_json::json!({"branch": "feature-a", "repo": "/r"});
            let (method, path, body) = crate::control::routes::build_call(
                "worktrees.create",
                params.as_object().unwrap().clone(),
            )
            .unwrap();
            client
                .call_raw_keyed(method, &path, body, key)
                .await
                .unwrap()
        };

        let key = Some("AbCdEfGhIjKlMnOpQrStUv");
        let first = create(key).await;
        let second = create(key).await;
        assert_eq!(first, second, "origin={origin}");
        assert_eq!(create_calls(&r), 1, "origin={origin}");
        // Without a key the same call runs again.
        create(None).await;
        assert_eq!(create_calls(&r), 2, "origin={origin}");
        server.abort();
    }
}
