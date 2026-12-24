//! HTTP adapter for the durable control idempotency state machine.
//!
//! The middleware runs before the handler (and therefore before any git
//! reservation), and only claims a key for capabilities marked `by-key` in
//! `test/mutating-verbs.tsv`.

use axum::{
    body::{Body, to_bytes},
    extract::{MatchedPath, State},
    http::{HeaderName, HeaderValue, Request, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde_json::Value;
use std::sync::OnceLock;

use thegn_core::{
    control::required_scope,
    control_audit::AuditOutcome,
    idempotency::{
        BeginOutcome, IdempotencyKey, IdempotencyRecord, IdempotencyState, ReplyDisposition,
        StoredResponse, begin_in, classify_reply, complete_in, fingerprint, release_in,
        reply_is_cacheable, valid_key,
    },
};

use super::{ControlErrorCode, http, http::ControlState};

/// Largest keyed request body. Matches axum's own default extractor limit, so
/// a keyed call is never refused where the same call without a key would run.
pub(super) const REQUEST_BODY_LIMIT: usize = 2 * 1024 * 1024;
const REPLY_BODY_LIMIT: usize = 8 * 1024 * 1024;
const REPLAY_HEADER: HeaderName = HeaderName::from_static("idempotent-replay");
const KEY_HEADER: &str = "idempotency-key";

static PROCESS_EPOCH: OnceLock<String> = OnceLock::new();

fn process_epoch() -> &'static str {
    PROCESS_EPOCH.get_or_init(|| format!("{}-{}", std::process::id(), http::now_ms()))
}

/// The capability a key is recorded against. `actions.invoke` is a transport
/// wrapper: when its action routes to a keyed catalog verb the row names that
/// TARGET capability (so a replay is attributed to the work the key protects),
/// otherwise the wrapper itself.
///
/// A key is bound to the exact request that claimed it, wrapper included: the
/// same key sent directly to the target route and through `actions.invoke` is
/// a different request and is refused as a reuse (`bad_request`), never applied
/// twice. The two do not share a replayable record.
fn recorded_capability(request_capability: &'static str, body: &[u8]) -> &'static str {
    if request_capability != "actions.invoke" {
        return request_capability;
    }
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| value.get("id").and_then(Value::as_str).map(str::to_owned))
        .and_then(|id| thegn_core::action_authz::route(&id).map(|route| route.target))
        .filter(|target| {
            // A target whose reply must never be stored keeps its own name even
            // when it is not keyed, so the wrapper cannot launder its secret.
            super::routes::durable_idempotency(target) || !reply_is_cacheable(target)
        })
        .unwrap_or(request_capability)
}

/// The request fingerprint: capability, canonical body, method, route
/// template, the concrete path (the worktree or session named in it) and the
/// query string. Anything that can change what the verb does is in it.
pub(super) fn request_fingerprint(
    capability: &str,
    body: &[u8],
    route: &super::routes::RouteRow,
    path: &str,
    query: &str,
) -> thegn_core::idempotency::Fingerprint {
    let canonical = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| serde_json::to_vec(&sorted_keys(value)).ok())
        .unwrap_or_else(|| body.to_vec());
    fingerprint(
        capability,
        &canonical,
        &[route.method, route.path, path, query],
    )
}

/// `value` with every object's keys in sorted order. The workspace builds
/// serde_json with `preserve_order`, so a parsed body keeps the sender's key
/// order; the fingerprint must not, or a retry that serializes the same body
/// with its keys shuffled would be refused as a different request.
fn sorted_keys(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = map.into_iter().collect();
            entries.sort_by(|(a, _), (b, _)| a.cmp(b));
            Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| (key, sorted_keys(value)))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sorted_keys).collect()),
        other => other,
    }
}

pub(super) async fn middleware(
    State(state): State<ControlState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let path = request.uri().path().to_owned();
    let query = request.uri().query().unwrap_or_default().to_owned();
    // Axum inserts `MatchedPath` before the method router runs, so this names
    // the template of the handler the request will reach. A path the router
    // did not match has no template and reaches the fallback unclaimed.
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .and_then(|matched| {
            super::routes::route_row_for_template(request.method().as_str(), matched.as_str())
        });
    let Some(route) = route else {
        return next.run(request).await;
    };
    // Session input and anything else main's in-memory store owns is left to
    // its handler; see `routes::durable_idempotency` for the boundary.
    if !route.durable_idempotency {
        return next.run(request).await;
    }
    let key = {
        let mut values = request.headers().get_all(KEY_HEADER).iter();
        let Some(first) = values.next() else {
            // A missing key keeps today's behavior.
            return next.run(request).await;
        };
        // Two keys are ambiguous and a non-text key is malformed: neither may
        // silently fall back to running the mutation unprotected.
        match (values.next(), first.to_str()) {
            (None, Ok(key)) if valid_key(key) => key.to_owned(),
            _ => {
                return http::error_json(
                    StatusCode::BAD_REQUEST,
                    ControlErrorCode::BadRequest,
                    "invalid Idempotency-Key",
                );
            }
        }
    };
    let request_capability = route.capability;
    let Some(request_cap) = thegn_core::capability::lookup(request_capability) else {
        return next.run(request).await;
    };

    let (parts, body) = request.into_parts();
    let body = match to_bytes(body, REQUEST_BODY_LIMIT).await {
        Ok(body) => body,
        Err(_) => {
            return http::error_json(
                StatusCode::PAYLOAD_TOO_LARGE,
                ControlErrorCode::ResourceExhausted,
                "idempotent request body exceeds the size limit",
            );
        }
    };
    let capability = recorded_capability(request_capability, &body);
    let Some(cap) = thegn_core::capability::lookup(capability) else {
        let request = Request::from_parts(parts, Body::from(body));
        return next.run(request).await;
    };
    let fp = request_fingerprint(capability, &body, &route, &path, &query);

    // Authenticate BEFORE the store is consulted: an unauthenticated caller
    // learns nothing about which keys exist, and the key adds no privilege.
    let auth = http::request_auth_from_parts(&parts);
    let ctx = match http::authenticate(&state, &auth, request_cap.verb, &path, false).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };
    if request_capability == "actions.invoke" {
        // Same device policy the handler applies: a device caller is refused
        // before a key is claimed, whatever the body says.
        if let Err(response) = http::device_actions_invoke_gate(&ctx, &path) {
            return response;
        }
        let Ok(action) = serde_json::from_slice::<super::ActionInvokeReq>(&body) else {
            if let Err(error) = ctx.require(required_scope(request_cap.verb)) {
                return http::audit_keyed_refusal(
                    &state,
                    &ctx,
                    request_cap.verb,
                    &path,
                    AuditOutcome::NoScope,
                    &body,
                    error.into_response(),
                )
                .await;
            }
            let request = Request::from_parts(parts, Body::from(body));
            return next.run(request).await;
        };
        let mut refused = None;
        let authorized = super::action_authz::authorize_invoke(
            &ctx,
            &action,
            &mut |verb, target, outcome| {
                // The handler audits success itself; this middleware only
                // records a refusal it short-circuits before the handler runs.
                if outcome != AuditOutcome::Ok {
                    refused = Some((verb, target.to_owned(), outcome));
                }
            },
        );
        if let Err(error) = authorized {
            let response = error.into_response();
            let Some((verb, target, outcome)) = refused else {
                return response;
            };
            return http::audit_keyed_refusal(&state, &ctx, verb, &target, outcome, &body, response)
                .await;
        }
    } else if let Err(error) = ctx.require(required_scope(request_cap.verb)) {
        return http::audit_keyed_refusal(
            &state,
            &ctx,
            request_cap.verb,
            &path,
            AuditOutcome::NoScope,
            &body,
            error.into_response(),
        )
        .await;
    }
    let identity = IdempotencyKey {
        principal: ctx.principal(),
        key,
    };
    let claim = IdempotencyRecord {
        identity: identity.clone(),
        capability: capability.to_owned(),
        fingerprint: fp,
        state: IdempotencyState::InFlight,
        epoch: process_epoch().to_owned(),
        created_ms: http::now_ms(),
        completed_ms: None,
    };
    let outcome = {
        let store = state.store.lock().expect("control store lock");
        match begin_in(&*store, claim.clone(), process_epoch(), claim.created_ms) {
            Ok(outcome) => outcome,
            Err(error) => {
                tracing::error!(capability, error = %error, "idempotency claim failed");
                return http::error_json(
                    StatusCode::SERVICE_UNAVAILABLE,
                    ControlErrorCode::OutcomeUnknown,
                    "could not record idempotent request state",
                );
            }
        }
    };

    match outcome {
        BeginOutcome::Started => {}
        BeginOutcome::InProgress => {
            return http::error_json_with_retry(
                StatusCode::CONFLICT,
                ControlErrorCode::InProgress,
                "an operation with this key is still running",
                true,
                Some(2_000),
            );
        }
        BeginOutcome::FingerprintMismatch => {
            return http::error_json(
                StatusCode::BAD_REQUEST,
                ControlErrorCode::BadRequest,
                "idempotency key reused for a different request",
            );
        }
        BeginOutcome::OutcomeUnknown => {
            return http::error_json(
                StatusCode::SERVICE_UNAVAILABLE,
                ControlErrorCode::OutcomeUnknown,
                "the earlier operation may have completed; inspect state before retrying",
            );
        }
        BeginOutcome::Replay(stored) => {
            // One `Replayed` record, and no `Ok`: the handler never runs, so a
            // replay is not counted as a second action.
            http::audit_replayed(&ctx, cap.verb, &path);
            if stored.truncated || stored.body.is_none() {
                return already_applied();
            }
            let mut response = replay_response(stored);
            response
                .headers_mut()
                .insert(REPLAY_HEADER, HeaderValue::from_static("true"));
            return response;
        }
    }

    // The work must finish and be RECORDED even when the caller goes away: a
    // dropped request future would cancel the handler mid-flight and leave the
    // claim `InFlight` (every retry then answers `in_progress` until a
    // restart). So the handler runs in its own task, and a supervisor task
    // records whatever it did, panic included. The request future only waits
    // for the supervisor; dropping it detaches both.
    let request = Request::from_parts(parts, Body::from(body));
    let work = tokio::spawn(next.run(request));
    let supervisor = tokio::spawn(finish(state, claim, capability, work));
    match supervisor.await {
        Ok(response) => response,
        Err(_) => http::error_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            ControlErrorCode::Internal,
            "the idempotency supervisor failed; inspect state before retrying",
        ),
    }
}

/// Poison a claim whose outcome is uncertain. If the store cannot even record
/// that, the row stays `InFlight` and the next daemon epoch turns it
/// `Unknown`; it is never left looking like a success.
fn mark_unknown(state: &ControlState, claim: &IdempotencyRecord, capability: &str) {
    let store = state.store.lock().expect("control store lock");
    if let Err(error) = store.mark_idempotency_unknown(&claim.identity) {
        tracing::error!(capability, error = %error, "could not mark idempotency row unknown");
    }
}

/// Wait for the handler, then record, release or poison the claim according to
/// [`classify_reply`], and return the reply the caller should see.
async fn finish(
    state: ControlState,
    claim: IdempotencyRecord,
    capability: &'static str,
    work: tokio::task::JoinHandle<Response>,
) -> Response {
    let unknown = |message: &str| {
        mark_unknown(&state, &claim, capability);
        http::error_json(
            StatusCode::SERVICE_UNAVAILABLE,
            ControlErrorCode::OutcomeUnknown,
            message,
        )
    };
    let response = match work.await {
        Ok(response) => response,
        Err(_) => {
            return unknown("the operation failed part-way; inspect state before retrying");
        }
    };
    let (parts, body) = response.into_parts();
    let response_body = match to_bytes(body, REPLY_BODY_LIMIT).await {
        Ok(body) => body,
        Err(_) => return unknown("the reply could not be retained; inspect state before retrying"),
    };
    // Only a JSON object can carry `code`/`retryable`; anything else has neither.
    let envelope = serde_json::from_slice::<Value>(&response_body)
        .ok()
        .filter(Value::is_object);
    let code = envelope
        .as_ref()
        .and_then(|value| value.get("code").and_then(Value::as_str).map(str::to_owned));
    let retryable = envelope
        .as_ref()
        .and_then(|value| value.get("retryable").and_then(Value::as_bool))
        .unwrap_or(false);
    let status = parts.status.as_u16();
    match classify_reply(status, retryable) {
        ReplyDisposition::Release => {
            let released = {
                let store = state.store.lock().expect("control store lock");
                release_in(&*store, &claim)
            };
            if let Err(error) = released {
                tracing::error!(capability, error = %error, "could not release idempotency claim");
            }
            Response::from_parts(parts, Body::from(response_body))
        }
        ReplyDisposition::Unknown => {
            // The caller still gets the real failure now; the KEY answers
            // `outcome_unknown` from here on.
            mark_unknown(&state, &claim, capability);
            Response::from_parts(parts, Body::from(response_body))
        }
        ReplyDisposition::Record => {
            let stored = StoredResponse::for_capability(
                capability,
                status,
                code,
                Some(response_body.to_vec()),
            );
            let completed = {
                let store = state.store.lock().expect("control store lock");
                complete_in(&*store, &claim, stored, http::now_ms())
            };
            match completed {
                Ok(true) => Response::from_parts(parts, Body::from(response_body)),
                Ok(false) | Err(_) => unknown(
                    "the operation ran but its reply was not recorded; inspect state before retrying",
                ),
            }
        }
    }
}

fn replay_response(stored: StoredResponse) -> Response {
    let status = StatusCode::from_u16(stored.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(stored.body.unwrap_or_default()))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn already_applied() -> Response {
    http::error_json(
        StatusCode::CONFLICT,
        ControlErrorCode::AlreadyApplied,
        "this operation already ran; its reply carried a secret and cannot be replayed",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_validation_rejects_short_or_unsafe_values() {
        assert!(valid_key("AbCdEfGhIjKlMnOpQrStUv"));
        assert!(!valid_key("short"));
        assert!(!valid_key("AbCdEfGhIjKlMnOpQrSt U"));
    }
}
