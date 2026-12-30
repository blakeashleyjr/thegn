//! axum HTTP surface. Endpoints mirror the pre-alpha proxy: the OpenAI
//! `/v1/chat/completions` (streaming + non-streaming), the Anthropic
//! `/v1/messages` (+ `count_tokens`), plus `/v1/models`, `/healthz`, `/metrics`,
//! `/resolved`, and `/stats`. `/metrics`, `/resolved`, and `/stats` require the
//! host usage-push token.

use axum::{
    Router,
    body::{Body, Bytes},
    extract::{Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use std::fmt::Write as _;
use thegn_core::proxy::route_select::{RequestFeatures, route_select};
use thegn_core::proxy::{transform, translate};
use thegn_core::store::ModelProxyStore;

use crate::budget::{BudgetVerdict, UsagePushRefusal, check_budget, resolve_identity};
use crate::model::Route;
use crate::router::{ChainFailure, StreamOutcome, Surface, route_nonstreaming, route_streaming};
use crate::shared::{now_ms, now_unix};
use crate::state::SharedState;

/// Builds the axum router with all endpoints bound to `state`.
pub fn app(state: SharedState) -> Router {
    // These expose routing, health, and spend for every caller, and a sandbox
    // can reach the listener, so only the host may read them.
    let host_only_routes = Router::new()
        .route("/metrics", get(metrics))
        .route("/resolved", get(resolved))
        .route("/stats", get(stats))
        .route_layer(axum::middleware::from_fn(host_only));
    Router::new()
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/messages", post(anthropic_messages))
        .route("/v1/messages/count_tokens", post(count_tokens))
        .route("/v1/models", get(models))
        .route("/healthz", get(healthz))
        .route("/usage", post(push_usage))
        .merge(host_only_routes)
        .with_state(state)
}

/// Extracts the virtual key from `Authorization: Bearer <key>` or `x-api-key`.
fn virtual_key(headers: &HeaderMap) -> Option<String> {
    // The auth scheme is case-insensitive (RFC 9110 §11.1).
    if let Some(v) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        && let Some((scheme, rest)) = v.split_once(' ')
        && scheme.eq_ignore_ascii_case("bearer")
    {
        return Some(rest.trim().to_string());
    }
    headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

#[cfg(test)]
mod request_parse_probe {
    use std::cell::Cell;

    thread_local! {
        static PARSES: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn record() {
        PARSES.with(|parses| parses.set(parses.get() + 1));
    }

    pub(super) fn take() -> usize {
        PARSES.with(|parses| parses.replace(0))
    }
}

const INVALID_JSON: &str = "request body is not valid JSON";

fn parse_json(body: &[u8]) -> Option<Value> {
    #[cfg(test)]
    request_parse_probe::record();
    serde_json::from_slice::<Value>(body).ok()
}

fn model_of(parsed: &Value) -> String {
    parsed
        .get("model")
        .and_then(Value::as_str)
        .map(String::from)
        .unwrap_or_default()
}

fn wants_stream(parsed: &Value) -> bool {
    parsed
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Resolves the client model to a route, running the deterministic `auto` tier
/// classifier when the model resolves to `@auto`.
fn resolve_route<'a>(
    state: &'a SharedState,
    model: &str,
    headers: &HeaderMap,
    parsed: &Value,
    body_len: usize,
    streaming: bool,
) -> Option<&'a Route> {
    if state.config.is_auto(model) {
        let features = RequestFeatures {
            est_tokens: transform::estimated_request_tokens(body_len),
            has_tools: transform::request_has_tools(parsed),
            streaming,
            mode_hint: headers
                .get("x-thegn-mode")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string),
        };
        if let Some(tier) = route_select(&state.config.auto_tiers, &features) {
            return state.config.lookup_route(&tier);
        }
    }
    state.config.lookup_route(model)
}

fn json_response(status: u16, body: Vec<u8>) -> Response {
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap()
}

/// Renders an exhausted chain with its own status and, when a cooled lane has a
/// known probe time, a `Retry-After`.
fn failure_response(failure: &ChainFailure, body: Vec<u8>) -> Response {
    let mut response = json_response(failure.status, body);
    if let Some(secs) = failure.retry_after_secs {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from(secs));
    }
    response
}

fn error_json(status: u16, message: &str, kind: &str) -> Response {
    let body = json!({"error": {"message": message, "type": kind}});
    json_response(status, serde_json::to_vec(&body).unwrap_or_default())
}

fn sse_response(body: Body) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(body)
        .unwrap()
}

// ── OpenAI surface ──────────────────────────────────────────────────────────

async fn chat_completions(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let identity = resolve_identity(virtual_key(&headers).as_deref());
    let downgrade = match check_budget(&state.db, &state.config.budget, &identity, now_ms()) {
        BudgetVerdict::Refuse(msg) => return error_json(402, &msg, "budget_exceeded"),
        BudgetVerdict::Unavailable(msg) => return error_json(503, &msg, "budget_unavailable"),
        BudgetVerdict::Downgrade => true,
        BudgetVerdict::Allow => false,
    };
    let Some(parsed) = parse_json(&body) else {
        return error_json(400, INVALID_JSON, "invalid_request_error");
    };
    let model = model_of(&parsed);
    let streaming = wants_stream(&parsed);
    let Some(route) = resolve_route(&state, &model, &headers, &parsed, body.len(), streaming)
    else {
        return error_json(400, "no route for model", "invalid_request");
    };

    if streaming {
        match route_streaming(
            state.clone(),
            identity,
            Surface::OpenAi,
            route,
            &model,
            &body,
            downgrade,
        )
        .await
        {
            StreamOutcome::Body(b) => sse_response(b),
            StreamOutcome::Failed(f) => failure_response(&f, f.openai_body()),
        }
    } else {
        let r = route_nonstreaming(&state, &identity, "openai", route, &body, downgrade).await;
        match &r.failure {
            Some(f) => failure_response(f, r.body),
            None => json_response(r.status, r.body),
        }
    }
}

// ── Anthropic surface ───────────────────────────────────────────────────────

async fn anthropic_messages(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let identity = resolve_identity(virtual_key(&headers).as_deref());
    let downgrade = match check_budget(&state.db, &state.config.budget, &identity, now_ms()) {
        BudgetVerdict::Refuse(msg) => return anthropic_error(402, &msg),
        BudgetVerdict::Unavailable(msg) => return anthropic_error(503, &msg),
        BudgetVerdict::Downgrade => true,
        BudgetVerdict::Allow => false,
    };
    let Some(parsed_raw) = parse_json(&body) else {
        return anthropic_error(400, INVALID_JSON);
    };
    let streaming = wants_stream(&parsed_raw);
    let mut openai_req = match translate::anthropic_to_openai(&body) {
        Ok(v) => v,
        Err(e) => return anthropic_error(400, &format!("invalid request: {e}")),
    };
    let model = openai_req
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let Some(route) = resolve_route(&state, &model, &headers, &parsed_raw, body.len(), streaming)
    else {
        return anthropic_error(400, "no route for model");
    };

    if streaming {
        openai_req["stream"] = json!(true);
        let openai_body = serde_json::to_vec(&openai_req).unwrap_or_default();
        return match route_streaming(
            state.clone(),
            identity,
            Surface::Anthropic,
            route,
            &model,
            &openai_body,
            downgrade,
        )
        .await
        {
            StreamOutcome::Body(b) => sse_response(b),
            StreamOutcome::Failed(f) => failure_response(&f, f.anthropic_body()),
        };
    }

    let openai_body = serde_json::to_vec(&openai_req).unwrap_or_default();
    let r = route_nonstreaming(
        &state,
        &identity,
        "anthropic",
        route,
        &openai_body,
        downgrade,
    )
    .await;
    if let Some(f) = &r.failure {
        return failure_response(f, f.anthropic_body());
    }
    if !(200..300).contains(&r.status) {
        return anthropic_error(r.status, "upstream error");
    }
    let completion: Value = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
    let resp = openai_completion_to_anthropic(&completion, &model);
    json_response(200, serde_json::to_vec(&resp).unwrap_or_default())
}

/// Builds an Anthropic `message` response from an OpenAI completion.
fn openai_completion_to_anthropic(completion: &Value, model: &str) -> Value {
    let blocks = translate::anthropic_content_blocks(completion);
    let finish = completion
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .and_then(|c| c.get("finish_reason"))
        .and_then(Value::as_str)
        .unwrap_or("stop");
    let usage = completion.get("usage");
    let input = usage
        .and_then(|u| u.get("prompt_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output = usage
        .and_then(|u| u.get("completion_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    json!({
        "id": format!("msg_{}", now_unix()),
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": blocks,
        "stop_reason": translate::map_stop_reason(finish),
        "stop_sequence": Value::Null,
        "usage": {"input_tokens": input, "output_tokens": output},
    })
}

async fn count_tokens(body: Bytes) -> Response {
    let est = transform::estimated_request_tokens(body.len());
    json_response(
        200,
        serde_json::to_vec(&json!({"input_tokens": est})).unwrap_or_default(),
    )
}

fn anthropic_error(status: u16, message: &str) -> Response {
    let body = json!({"type": "error", "error": {"type": "proxy_error", "message": message}});
    json_response(status, serde_json::to_vec(&body).unwrap_or_default())
}

// ── Introspection ───────────────────────────────────────────────────────────

async fn models(State(state): State<SharedState>) -> Response {
    let data: Vec<Value> = state
        .config
        .route_names()
        .into_iter()
        .map(|n| json!({"id": format!("model-proxy/{n}"), "object": "model", "owned_by": "model-proxy"}))
        .collect();
    json_response(
        200,
        serde_json::to_vec(&json!({"object": "list", "data": data})).unwrap_or_default(),
    )
}

async fn healthz(State(state): State<SharedState>) -> Response {
    let now = now_ms();
    let mut backends = serde_json::Map::new();
    for (ident, reason, next_probe_ms, healthy) in state.health.status(now) {
        backends.insert(
            ident,
            json!({
                "status": if healthy { "probing" } else { "cooling" },
                "reason": reason,
                "next_probe_ms": next_probe_ms,
            }),
        );
    }
    json_response(
        200,
        serde_json::to_vec(&json!({"status": "ok", "backends": backends})).unwrap_or_default(),
    )
}

async fn metrics(State(state): State<SharedState>) -> impl IntoResponse {
    let mut out = state.metrics.render();
    let now = now_ms();
    writeln!(
        out,
        "# HELP model_proxy_uptime_seconds Daemon uptime.\n# TYPE model_proxy_uptime_seconds gauge\nmodel_proxy_uptime_seconds {}",
        now.saturating_sub(state.started_ms).max(0) / 1000
    )
    .expect("writing to String cannot fail");
    // Each family's samples follow its own HELP/TYPE header; the exposition
    // format does not allow interleaving two families.
    let mut exhausted = String::from(
        "# HELP model_proxy_backend_exhausted Backend is cooling down.\n# TYPE model_proxy_backend_exhausted gauge\n",
    );
    let mut next_probe = String::from(
        "# HELP model_proxy_backend_next_probe_seconds Seconds until a cooling backend is probed again.\n# TYPE model_proxy_backend_next_probe_seconds gauge\n",
    );
    for (ident, _reason, next_probe_ms, healthy) in state.health.status(now) {
        if !healthy {
            let ident = crate::metrics::escape_label(&ident);
            writeln!(
                exhausted,
                "model_proxy_backend_exhausted{{backend=\"{ident}\"}} 1"
            )
            .expect("writing to String cannot fail");
            writeln!(
                next_probe,
                "model_proxy_backend_next_probe_seconds{{backend=\"{ident}\"}} {}",
                (next_probe_ms - now).max(0) / 1000
            )
            .expect("writing to String cannot fail");
        }
    }
    out.push_str(&exhausted);
    out.push_str(&next_probe);
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        out,
    )
}

async fn resolved(State(state): State<SharedState>) -> Response {
    json_response(
        200,
        serde_json::to_vec(&state.resolved_snapshot()).unwrap_or_default(),
    )
}

/// Admits only the host usage-push token. A missing or invalid credential is a
/// 401; a valid agent attribution key is a 403 with `forbidden` as the message.
// The refusal is the response itself, returned to the caller unchanged.
#[allow(clippy::result_large_err)]
fn require_host_token(headers: &HeaderMap, forbidden: &str) -> Result<(), Response> {
    match crate::budget::authorize_usage_push(virtual_key(headers).as_deref()) {
        Ok(()) => Ok(()),
        Err(UsagePushRefusal::Unauthenticated(reason)) => {
            Err(error_json(401, reason, "authentication_error"))
        }
        Err(UsagePushRefusal::NotHost) => Err(error_json(403, forbidden, "permission_error")),
    }
}

/// Middleware for the read routes that only the host may call.
async fn host_only(request: Request, next: Next) -> Response {
    match require_host_token(
        request.headers(),
        "this endpoint accepts only the host usage push token",
    ) {
        Ok(()) => next.run(request).await,
        Err(refusal) => refusal,
    }
}

/// Receives a `[usage]` headroom snapshot from the shell (the proxy never fetches
/// quota itself); feeds usage-aware lane ordering. The push replaces the whole
/// snapshot that orders lanes for every caller, so it requires the host-only
/// usage-push token. An inference virtual key is refused: each routed agent
/// holds one, and none of them may steer the others' lane ordering.
async fn push_usage(State(state): State<SharedState>, headers: HeaderMap, body: Bytes) -> Response {
    if let Err(refusal) = require_host_token(
        &headers,
        "usage snapshots accept only the host usage push token",
    ) {
        return refusal;
    }
    match serde_json::from_slice::<crate::usage_snapshot::UsagePush>(&body) {
        Ok(push) => {
            if push
                .providers
                .values()
                .any(|used| !used.is_finite() || !(0.0..=100.0).contains(used))
            {
                return error_json(
                    400,
                    "invalid usage snapshot: provider percentages must be between 0 and 100",
                    "invalid_request",
                );
            }
            state.set_usage_snapshot(push.providers);
            json_response(200, br#"{"status":"ok"}"#.to_vec())
        }
        Err(e) => error_json(
            400,
            &format!("invalid usage snapshot: {e}"),
            "invalid_request",
        ),
    }
}

#[derive(serde::Deserialize)]
struct StatsQuery {
    /// Rollup window in seconds (default 24h).
    since_secs: Option<i64>,
}

/// The JSON stats rollup behind `/stats` and `thegn proxy stats`.
async fn stats(State(state): State<SharedState>, Query(q): Query<StatsQuery>) -> Response {
    let now = now_ms();
    let since_ms = now.saturating_sub(q.since_secs.unwrap_or(86_400).max(0).saturating_mul(1000));
    // Fold every row in the window: a fixed row cap would silently drop the
    // oldest requests from the totals once a busy window outgrew it. Keep the
    // scan and rollup on a blocking worker over a peer connection so neither
    // occupies a Tokio worker nor holds the inference write-side DB mutex.
    let db = state.db.clone();
    let loaded = match tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let peer = {
            let g = db.lock().map_err(|_| anyhow::anyhow!("db lock poisoned"))?;
            g.open_peer()?
        };
        let mut builder = thegn_core::proxy::stats::RollupBuilder::default();
        peer.for_each_model_proxy_request_since(since_ms, &mut |r| builder.push(r))?;
        let budgets = peer.model_proxy_budget_states()?;
        Ok((builder.finish(), budgets))
    })
    .await
    {
        Ok(result) => result,
        Err(error) => Err(anyhow::anyhow!("stats worker failed: {error}")),
    };
    // A failed read must not masquerade as "no spend": report it.
    let (rollup, budgets) = match loaded {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(target: "thegn::proxy", error = %e, "/stats read failed");
            return error_json(500, "stats unavailable", "proxy_error");
        }
    };
    let health: Vec<Value> = state
        .health
        .status(now)
        .into_iter()
        .map(|(ident, reason, next_probe_ms, healthy)| {
            json!({"backend": ident, "reason": reason, "next_probe_ms": next_probe_ms, "healthy": healthy})
        })
        .collect();
    let body = json!({
        "uptime_secs": now.saturating_sub(state.started_ms).max(0) / 1000,
        "since_ms": since_ms,
        "stats": rollup,
        "budgets": budgets,
        "health": health,
        "resolved": state.resolved_snapshot(),
    });
    json_response(200, serde_json::to_vec(&body).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tempfile::Builder;
    use thegn_core::config_model_proxy::{
        BudgetBreach, BudgetLimit, ModelProviderKind, ModelProxyConfig, ProviderEntry,
        RouteBackend, RouteEntry,
    };
    use thegn_core::db::Db;
    use thegn_core::proxy::attribution::{self, AttributionScope};
    use thegn_core::store::ModelProxyStore;

    #[tokio::test]
    async fn healthz_does_not_return_upstream_error_payloads() {
        let config = crate::model::ProxyConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            routes: Vec::new(),
            relay: Default::default(),
            aliases: Default::default(),
            last_resort: false,
            usage_aware: false,
            auto_tiers: Vec::new(),
            price_table: Default::default(),
            budget: Default::default(),
        };
        let db = Arc::new(Mutex::new(Db::open_memory().unwrap()));
        let state = crate::state::AppState::new(config, db, 0);
        let client = state.client.clone();
        let (_, reason) = thegn_core::proxy::classify::classify_response(
            401,
            br#"{"error":"Bearer private-fixture"}"#,
        );
        state
            .health
            .mark_exhausted("fixture", "model", &reason, None, 0);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app(state)).await.unwrap();
        });
        let body = client
            .get(format!("http://{address}/healthz"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        server.abort();
        assert!(!body.contains("private-fixture"));
        assert!(body.contains("HTTP 401 (auth)"));
    }

    const SCOPE: &str = "worktree:/test/worktree";
    const WORKSPACE: &str = "workspace:/test";

    #[test]
    fn bearer_scheme_is_case_insensitive() {
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, "bearer abc".parse().unwrap());
        assert_eq!(virtual_key(&h).as_deref(), Some("abc"));
        h.insert(header::AUTHORIZATION, "BEARER abc".parse().unwrap());
        assert_eq!(virtual_key(&h).as_deref(), Some("abc"));
    }

    #[tokio::test]
    async fn metrics_endpoint_escapes_counter_and_cooldown_labels() {
        let state = crate::state::AppState::new(
            crate::config::build(&ModelProxyConfig {
                enabled: true,
                ..Default::default()
            })
            .unwrap(),
            Arc::new(Mutex::new(Db::open_memory().unwrap())),
            crate::shared::now_ms(),
        );
        let backend = "provider\"quoted\\name\nnext";
        let now = crate::shared::now_ms();
        state.metrics.inc_backend_attempt(backend, "network_error");
        state.health.mark_exhausted(
            backend,
            "model",
            "auth",
            Some(now.saturating_add(60_000)),
            now,
        );

        let response = metrics(State(state)).await.into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        let escaped_counter_backend = "provider\\\"quoted\\\\name\\nnext";
        // The identity escapes the provider's backslash, the label both again.
        let escaped_gauge_ident = "provider\\\"quoted\\\\\\\\name\\nnext:model";
        assert!(body.contains(&format!(
            "model_proxy_backend_attempts_total{{backend=\"{escaped_counter_backend}\",outcome=\"network_error\"}} 1"
        )));
        assert!(body.contains(&format!(
            "model_proxy_backend_exhausted{{backend=\"{escaped_gauge_ident}\"}} 1"
        )));
        assert!(body.contains(&format!(
            "model_proxy_backend_next_probe_seconds{{backend=\"{escaped_gauge_ident}\"}}"
        )));
    }

    #[tokio::test]
    async fn stats_reports_a_poisoned_db_instead_of_empty_rollup() {
        let db = Arc::new(Mutex::new(Db::open_memory().unwrap()));
        let d2 = db.clone();
        std::thread::spawn(move || {
            let _g = d2.lock().unwrap();
            panic!("poison");
        })
        .join()
        .unwrap_err();
        let config = crate::config::build(&ModelProxyConfig {
            enabled: true,
            ..Default::default()
        })
        .unwrap();
        let state = crate::state::AppState::new(config, db, crate::shared::now_ms());
        let r = stats(State(state), Query(StatsQuery { since_secs: None })).await;
        assert_eq!(r.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn stats_reports_accounting_query_failure_with_healthy_db_lock() {
        let dir = Builder::new()
            .prefix("thegn-proxy-stats-")
            .tempdir()
            .unwrap();
        let path = dir.path().join("stats.db");
        let db = Db::open_at(&path).unwrap();
        Connection::open(&path)
            .unwrap()
            .execute_batch("DROP TABLE model_proxy_requests;")
            .unwrap();
        let config = crate::config::build(&ModelProxyConfig {
            enabled: true,
            ..Default::default()
        })
        .unwrap();
        let state =
            crate::state::AppState::new(config, Arc::new(Mutex::new(db)), crate::shared::now_ms());

        let r = stats(State(state), Query(StatsQuery { since_secs: None })).await;

        assert_eq!(r.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn stats_rolls_up_every_row_in_a_window_larger_than_ten_thousand() {
        let db = Db::open_memory().unwrap();
        let now = crate::shared::now_ms();
        let rows = 10_050_i64;
        for i in 0..rows {
            db.put_model_proxy_request(&thegn_core::store::ModelProxyRequestRow {
                ts_ms: now - 1_000 - i,
                route: "standard".into(),
                backend: "openrouter".into(),
                outcome: "ok".into(),
                output_tokens: 2,
                cost_usd: 0.5,
                duration_ms: 10,
                ..Default::default()
            })
            .unwrap();
        }
        let config = crate::config::build(&ModelProxyConfig {
            enabled: true,
            ..Default::default()
        })
        .unwrap();
        let state = crate::state::AppState::new(config, Arc::new(Mutex::new(db)), now);

        let r = stats(State(state), Query(StatsQuery { since_secs: None })).await;

        assert_eq!(r.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let totals = &body["stats"]["totals"];
        assert_eq!(totals["requests"], json!(rows));
        assert_eq!(totals["output_tokens"], json!(rows * 2));
        let spend = totals["cost_usd"].as_f64().unwrap();
        assert!((spend - rows as f64 * 0.5).abs() < 1e-9, "{spend}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn stats_read_does_not_stall_the_runtime_while_db_is_locked() {
        let state = bare_state();
        state
            .db
            .lock()
            .unwrap()
            .put_model_proxy_request(&thegn_core::store::ModelProxyRequestRow {
                ts_ms: crate::shared::now_ms(),
                route: "standard".into(),
                backend: "openrouter".into(),
                outcome: "ok".into(),
                output_tokens: 2,
                cost_usd: 0.5,
                duration_ms: 10,
                ..Default::default()
            })
            .unwrap();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let auto_released = Arc::new(AtomicBool::new(false));
        let flag = auto_released.clone();
        let holder_db = state.db.clone();
        let holder = std::thread::spawn(move || {
            let _guard = holder_db.lock().unwrap();
            locked_tx.send(()).unwrap();
            if release_rx.recv_timeout(Duration::from_secs(5)).is_err() {
                flag.store(true, Ordering::SeqCst);
            }
        });
        locked_rx.recv().unwrap();

        let stats_task = tokio::spawn(stats(
            State(state.clone()),
            Query(StatsQuery { since_secs: None }),
        ));
        // Yield so the handler polls and reaches the blocked database read.
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let released = release_tx.send(()).is_ok();
        holder.join().unwrap();

        let response = stats_task.await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            released && !auto_released.load(Ordering::SeqCst),
            "stats blocked the async runtime while its DB read waited"
        );
    }

    #[derive(Clone, Copy, Debug)]
    enum RefusalSetup {
        None,
        KillSwitch,
        WorkspaceCap,
    }

    async fn mock_upstream() -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        mock_upstream_status(
            200,
            r#"{"id":"chatcmpl-test","object":"chat.completion","created":1,"model":"test-model","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#,
        )
        .await
    }

    async fn mock_upstream_status(
        status: u16,
        body: &'static str,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let count = accepted.clone();
        let task = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                count.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let header_end = loop {
                        if let Some(index) =
                            request.windows(4).position(|bytes| bytes == b"\r\n\r\n")
                        {
                            break index + 4;
                        }
                        let mut chunk = [0_u8; 4096];
                        let read = socket.read(&mut chunk).await.unwrap();
                        assert!(read > 0, "upstream request ended before its headers");
                        request.extend_from_slice(&chunk[..read]);
                    };
                    let headers = String::from_utf8_lossy(&request[..header_end]);
                    let content_length = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    while request.len() < header_end + content_length {
                        let mut chunk = [0_u8; 4096];
                        let read = socket.read(&mut chunk).await.unwrap();
                        assert!(read > 0, "upstream request ended before its body");
                        request.extend_from_slice(&chunk[..read]);
                    }
                    let response = format!(
                        "HTTP/1.1 {status} Test\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                });
            }
        });
        (format!("http://{address}/v1"), accepted, task)
    }

    fn test_key(secret: &[u8], expiry: i64) -> String {
        attribution::encode_signed(
            &AttributionScope {
                scope: SCOPE.into(),
                workspace: Some(WORKSPACE.into()),
                nonce: "server-test".into(),
                ..Default::default()
            },
            secret,
            expiry,
        )
    }

    fn edited_payload_key() -> String {
        let token = test_key(
            crate::budget::TEST_ATTRIBUTION_SECRET,
            crate::shared::now_ms() + 60_000,
        );
        token.replacen(
            &hex("worktree:/test/worktree"),
            &hex("worktrEE:/test/worktree"),
            1,
        )
    }

    fn hex(value: &str) -> String {
        value.bytes().map(|byte| format!("{byte:02x}")).collect()
    }

    async fn request_status(
        upstream: &str,
        endpoint: &str,
        credential: Option<String>,
        setup: RefusalSetup,
    ) -> StatusCode {
        let body = if endpoint == "/v1/messages" {
            json!({"model":"standard","max_tokens":16,"messages":[{"role":"user","content":"hello"}]})
        } else {
            json!({"model":"standard","messages":[{"role":"user","content":"hello"}]})
        };
        let raw = serde_json::to_vec(&body).unwrap();
        send_raw(upstream, endpoint, credential, setup, raw).await.0
    }

    /// Posts `raw` with a valid credential and no refusal set up.
    async fn post_raw(
        upstream: &str,
        endpoint: &str,
        raw: &[u8],
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let key = test_key(
            crate::budget::TEST_ATTRIBUTION_SECRET,
            crate::shared::now_ms() + 60_000,
        );
        send_raw(
            upstream,
            endpoint,
            Some(key),
            RefusalSetup::None,
            raw.to_vec(),
        )
        .await
    }

    async fn send_raw(
        upstream: &str,
        endpoint: &str,
        credential: Option<String>,
        setup: RefusalSetup,
        request_body: Vec<u8>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let dir = Builder::new()
            .prefix("thegn-proxy-test-")
            .tempdir()
            .unwrap();
        std::fs::write(dir.path().join("provider-key"), "test-upstream-key\n").unwrap();
        thegn_core::fsperm::restrict_to_owner(&dir.path().join("provider-key")).unwrap();
        let mut raw = ModelProxyConfig {
            enabled: true,
            ..Default::default()
        };
        raw.providers.push(ProviderEntry {
            name: "test".into(),
            kind: ModelProviderKind::Openai,
            base_url: upstream.into(),
            api_key: format!("file:{}", dir.path().join("provider-key").display()),
            ..Default::default()
        });
        raw.routes.push(RouteEntry {
            name: "standard".into(),
            backends: vec![RouteBackend {
                provider: "test".into(),
                model: "test-model".into(),
            }],
            ..Default::default()
        });
        if matches!(setup, RefusalSetup::WorkspaceCap) {
            raw.budget.enabled = true;
            raw.budget.on_breach = BudgetBreach::Refuse;
            raw.budget.scopes.insert(
                WORKSPACE.into(),
                BudgetLimit {
                    tokens: Some(1),
                    cost_usd: None,
                },
            );
        }
        let config = crate::config::build(&raw).unwrap();
        let db = Arc::new(Mutex::new(Db::open_memory().unwrap()));
        crate::budget::install_test_attribution_secret();
        match setup {
            RefusalSetup::None => {}
            RefusalSetup::KillSwitch => db
                .lock()
                .unwrap()
                .set_model_proxy_kill_switch(SCOPE, true)
                .unwrap(),
            RefusalSetup::WorkspaceCap => {
                let identity = crate::budget::Identity {
                    scope: SCOPE.into(),
                    workspace: Some(WORKSPACE.into()),
                    ..Default::default()
                };
                crate::budget::record_spend(
                    &db,
                    &config.budget,
                    &identity,
                    1,
                    0.0,
                    crate::shared::now_ms(),
                );
            }
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let service = tokio::spawn(async move {
            axum::serve(
                listener,
                app(crate::state::AppState::new(
                    config,
                    db,
                    crate::shared::now_ms(),
                )),
            )
            .await
            .unwrap();
        });
        let client = thegn_svc::reqwest_client();
        let mut request = client
            .post(format!("http://{address}{endpoint}"))
            .header("content-type", "application/json");
        if let Some(key) = credential {
            request = if endpoint == "/v1/messages" {
                request.header("x-api-key", key)
            } else {
                request.bearer_auth(key)
            };
        }
        let response = request.body(request_body).send().await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = response.bytes().await.unwrap().to_vec();
        service.abort();
        (status, headers, body)
    }

    #[tokio::test]
    async fn both_protocol_surfaces_refuse_bad_credentials_and_budgets_before_upstream() {
        use crate::budget::TEST_ATTRIBUTION_SECRET;

        let (upstream, accepted, upstream_task) = mock_upstream().await;
        for endpoint in ["/v1/chat/completions", "/v1/messages"] {
            let valid = test_key(TEST_ATTRIBUTION_SECRET, crate::shared::now_ms() + 60_000);
            let wrong_secret = test_key(b"another-test-secret", crate::shared::now_ms() + 60_000);
            let expired = test_key(TEST_ATTRIBUTION_SECRET, 0);
            let cases = [
                (None, RefusalSetup::None),
                (Some(edited_payload_key()), RefusalSetup::None),
                (Some(expired), RefusalSetup::None),
                (Some(wrong_secret), RefusalSetup::None),
                (Some(valid.clone()), RefusalSetup::KillSwitch),
                (Some(valid.clone()), RefusalSetup::WorkspaceCap),
            ];
            for (credential, setup) in cases {
                let before = accepted.load(Ordering::SeqCst);
                let status = request_status(&upstream, endpoint, credential, setup).await;
                assert_eq!(status, StatusCode::PAYMENT_REQUIRED, "{endpoint} {setup:?}");
                assert_eq!(
                    accepted.load(Ordering::SeqCst),
                    before,
                    "refused {endpoint} request reached the upstream"
                );
            }

            let before = accepted.load(Ordering::SeqCst);
            let status = request_status(&upstream, endpoint, Some(valid), RefusalSetup::None).await;
            assert_eq!(status, StatusCode::OK, "positive control for {endpoint}");
            assert_eq!(accepted.load(Ordering::SeqCst), before + 1);
        }
        upstream_task.abort();
    }

    #[tokio::test]
    async fn routing_reads_each_request_body_once() {
        use crate::budget::TEST_ATTRIBUTION_SECRET;

        let (upstream, _accepted, upstream_task) = mock_upstream().await;
        let valid = test_key(TEST_ATTRIBUTION_SECRET, crate::shared::now_ms() + 60_000);
        for endpoint in ["/v1/chat/completions", "/v1/messages"] {
            super::request_parse_probe::take();
            let status =
                request_status(&upstream, endpoint, Some(valid.clone()), RefusalSetup::None).await;
            assert_eq!(status, StatusCode::OK, "{endpoint}");
            assert_eq!(
                super::request_parse_probe::take(),
                1,
                "{endpoint} should parse the request body once"
            );
        }
        upstream_task.abort();
    }

    const MESSAGE: &[u8] =
        br#"{"model":"standard","max_tokens":16,"messages":[{"role":"user","content":"hello"}]}"#;
    const STREAMED_MESSAGE: &[u8] = br#"{"model":"standard","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"hello"}]}"#;

    #[tokio::test]
    async fn non_json_body_is_rejected_400_before_any_upstream() {
        let (upstream, accepted, upstream_task) = mock_upstream().await;
        for endpoint in ["/v1/chat/completions", "/v1/messages"] {
            let (status, _, body) = post_raw(&upstream, endpoint, b"not json{").await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{endpoint}");
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["error"]["message"], INVALID_JSON, "{endpoint}");
        }
        assert_eq!(accepted.load(Ordering::SeqCst), 0);
        upstream_task.abort();
    }

    #[tokio::test]
    async fn anthropic_surface_keeps_upstream_400_message() {
        let (upstream, _, upstream_task) = mock_upstream_status(
            400,
            r#"{"error":{"message":"bad tool","type":"invalid_request_error"}}"#,
        )
        .await;
        for request in [MESSAGE, STREAMED_MESSAGE] {
            let (status, headers, body) = post_raw(&upstream, "/v1/messages", request).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(!headers.contains_key(header::RETRY_AFTER));
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["type"], "error");
            let message = body["error"]["message"].as_str().unwrap();
            assert!(message.contains("bad tool"), "{message}");
        }
        upstream_task.abort();
    }

    #[tokio::test]
    async fn exhausted_503_sets_retry_after_header_on_both_surfaces() {
        let (upstream, _, upstream_task) = mock_upstream_status(429, "{}").await;
        for endpoint in ["/v1/chat/completions", "/v1/messages"] {
            for request in [MESSAGE, STREAMED_MESSAGE] {
                let (status, headers, body) = post_raw(&upstream, endpoint, request).await;
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{endpoint}");
                let secs: u64 = headers[header::RETRY_AFTER]
                    .to_str()
                    .unwrap()
                    .parse()
                    .unwrap();
                assert!(secs >= 1);
                let body: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["error"]["lanes"][0]["status"], 429, "{endpoint}");
            }
        }
        upstream_task.abort();
    }

    fn bare_state() -> SharedState {
        let raw = ModelProxyConfig {
            enabled: true,
            ..Default::default()
        };
        let config = crate::config::build(&raw).unwrap();
        let db = Arc::new(Mutex::new(Db::open_memory().unwrap()));
        crate::budget::install_test_attribution_secret();
        crate::state::AppState::new(config, db, crate::shared::now_ms())
    }

    #[tokio::test]
    async fn usage_push_requires_the_host_usage_push_token() {
        use crate::budget::TEST_ATTRIBUTION_SECRET;

        let state = bare_state();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let served = state.clone();
        let service = tokio::spawn(async move {
            axum::serve(listener, app(served)).await.unwrap();
        });
        let client = thegn_svc::reqwest_client();
        let push = |key: Option<String>, percent: f32| {
            let mut request = client
                .post(format!("http://{address}/usage"))
                .json(&json!({"providers": {"anthropic": percent}}));
            if let Some(key) = key {
                request = request.bearer_auth(key);
            }
            request.send()
        };

        let wrong_secret = test_key(b"another-test-secret", crate::shared::now_ms() + 60_000);
        for key in [None, Some(wrong_secret), Some(edited_payload_key())] {
            let response = push(key, 99.0).await.unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(state.provider_used_percent("anthropic"), None);
        }

        let foreign_host = attribution::usage_push_token(b"another-test-secret");
        let response = push(Some(foreign_host), 99.0).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(state.provider_used_percent("anthropic"), None);

        // THE-3890: a valid inference key, which every routed agent holds,
        // must not replace the process-wide snapshot.
        let agent = test_key(TEST_ATTRIBUTION_SECRET, crate::shared::now_ms() + 60_000);
        let response = push(Some(agent), 99.0).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(state.provider_used_percent("anthropic"), None);

        let host = attribution::usage_push_token(TEST_ATTRIBUTION_SECRET);
        let response = push(Some(host.clone()), 42.0).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(state.provider_used_percent("anthropic"), Some(42.0));

        let agent = test_key(TEST_ATTRIBUTION_SECRET, crate::shared::now_ms() + 60_000);
        let response = push(Some(agent), 99.0).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(state.provider_used_percent("anthropic"), Some(42.0));

        // The push token is not an inference credential: it is refused the
        // way every other bad inference key is.
        let response = client
            .post(format!("http://{address}/v1/chat/completions"))
            .bearer_auth(host)
            .json(&json!({"model": "m", "messages": []}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYMENT_REQUIRED);
        service.abort();
    }

    #[tokio::test]
    async fn read_routes_require_the_host_usage_push_token() {
        use crate::budget::TEST_ATTRIBUTION_SECRET;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let state = bare_state();
        let service = tokio::spawn(async move {
            axum::serve(listener, app(state)).await.unwrap();
        });
        let client = thegn_svc::reqwest_client();
        let expiry = crate::shared::now_ms() + 60_000;
        for path in ["/metrics", "/resolved", "/stats"] {
            for (key, expected) in [
                (None, StatusCode::UNAUTHORIZED),
                (
                    Some(test_key(b"another-test-secret", expiry)),
                    StatusCode::UNAUTHORIZED,
                ),
                (
                    Some(test_key(TEST_ATTRIBUTION_SECRET, expiry)),
                    StatusCode::FORBIDDEN,
                ),
                (
                    Some(attribution::usage_push_token(TEST_ATTRIBUTION_SECRET)),
                    StatusCode::OK,
                ),
            ] {
                let mut request = client.get(format!("http://{address}{path}"));
                if let Some(key) = &key {
                    request = request.bearer_auth(key);
                }
                let response = request.send().await.unwrap();
                assert_eq!(response.status(), expected, "{path} with {key:?}");
            }
        }
        service.abort();
    }

    #[tokio::test]
    async fn open_routes_need_no_token() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let state = bare_state();
        let service = tokio::spawn(async move {
            axum::serve(listener, app(state)).await.unwrap();
        });
        let client = thegn_svc::reqwest_client();
        for path in ["/healthz", "/v1/models"] {
            let response = client
                .get(format!("http://{address}{path}"))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
        }
        service.abort();
    }

    #[tokio::test]
    async fn usage_push_rejects_out_of_range_values_without_replacing_snapshot() {
        use crate::budget::TEST_ATTRIBUTION_SECRET;

        let state = bare_state();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let served = state.clone();
        let service = tokio::spawn(async move {
            axum::serve(listener, app(served)).await.unwrap();
        });
        let client = thegn_svc::reqwest_client();
        let push = |percent: f32| {
            client
                .post(format!("http://{address}/usage"))
                .bearer_auth(attribution::usage_push_token(TEST_ATTRIBUTION_SECRET))
                .json(&json!({"providers": {"anthropic": percent}}))
                .send()
        };

        let response = push(42.0).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(state.provider_used_percent("anthropic"), Some(42.0));
        for invalid in [-1.0_f32, 101.0_f32] {
            let response = push(invalid).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{invalid}");
            assert_eq!(state.provider_used_percent("anthropic"), Some(42.0));
        }
        let overflow = client
            .post(format!("http://{address}/usage"))
            .bearer_auth(attribution::usage_push_token(TEST_ATTRIBUTION_SECRET))
            .header("content-type", "application/json")
            .body(r#"{"providers":{"anthropic":1e39}}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(overflow.status(), StatusCode::BAD_REQUEST);
        assert_eq!(state.provider_used_percent("anthropic"), Some(42.0));
        for accepted in [0.0_f32, 100.0_f32] {
            let response = push(accepted).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{accepted}");
            assert_eq!(state.provider_used_percent("anthropic"), Some(accepted));
        }
        service.abort();
    }

    #[tokio::test]
    async fn every_metric_family_has_help_and_type_before_its_samples() {
        let state = bare_state();
        let now = crate::shared::now_ms();
        for backend in ["build-host-1/a", "build-host-1/b"] {
            state.health.mark_exhausted(
                backend,
                "m",
                "HTTP 429 (rate limit)",
                Some(now + 60_000),
                now,
            );
        }
        let response = metrics(State(state)).await.into_response();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains("model_proxy_backend_next_probe_seconds{"));

        let mut helped = std::collections::HashSet::new();
        let mut typed = std::collections::HashSet::new();
        let mut finished = std::collections::HashSet::new();
        let mut current: Option<String> = None;
        for line in text.lines().filter(|line| !line.is_empty()) {
            if let Some(rest) = line.strip_prefix("# HELP ") {
                helped.insert(rest.split(' ').next().unwrap().to_string());
                continue;
            }
            if let Some(rest) = line.strip_prefix("# TYPE ") {
                typed.insert(rest.split(' ').next().unwrap().to_string());
                continue;
            }
            let family = line.split(['{', ' ']).next().unwrap().to_string();
            let family = ["_bucket", "_sum", "_count"]
                .iter()
                .find_map(|suffix| {
                    family
                        .strip_suffix(suffix)
                        .filter(|base| typed.contains(*base))
                        .map(str::to_string)
                })
                .unwrap_or(family);
            assert!(helped.contains(&family), "no HELP before {line:?}");
            assert!(typed.contains(&family), "no TYPE before {line:?}");
            if current.as_deref() != Some(family.as_str()) {
                assert!(
                    finished.insert(family.clone()),
                    "{family} samples are interleaved"
                );
                current = Some(family);
            }
        }
    }

    #[tokio::test]
    async fn colon_ambiguous_lanes_keep_distinct_health_and_metric_identities() {
        let state = bare_state();
        let now = crate::shared::now_ms();
        let first_deadline = now + 60_000;
        let second_deadline = now + 120_000;
        state
            .health
            .mark_exhausted("p:a", "b", "first", Some(first_deadline), now);
        state
            .health
            .mark_exhausted("p", "a:b", "second", Some(second_deadline), now);

        let response = healthz(State(state.clone())).await;
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let health: Value = serde_json::from_slice(&body).unwrap();
        let backends = health["backends"].as_object().unwrap();
        assert_eq!(backends.len(), 2);
        let first = backends.get("p\\:a:b").expect("escaped-colon identity");
        assert_eq!(first["reason"].as_str(), Some("first"));
        assert_eq!(first["next_probe_ms"].as_i64(), Some(first_deadline));
        let second = backends.get("p:a:b").expect("plain-colon identity");
        assert_eq!(second["reason"].as_str(), Some("second"));
        assert_eq!(second["next_probe_ms"].as_i64(), Some(second_deadline));

        let response = metrics(State(state.clone())).await.into_response();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains(r#"model_proxy_backend_exhausted{backend="p\\:a:b"} 1"#));
        assert!(text.contains(r#"model_proxy_backend_exhausted{backend="p:a:b"} 1"#));
        assert_eq!(text.matches("model_proxy_backend_exhausted{").count(), 2);

        state.health.record_success("p:a", "b");
        let response = healthz(State(state.clone())).await;
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let health: Value = serde_json::from_slice(&body).unwrap();
        let backends = health["backends"].as_object().unwrap();
        assert_eq!(backends.len(), 1);
        let second = backends.get("p:a:b").expect("recovered unaffected lane");
        assert_eq!(second["next_probe_ms"].as_i64(), Some(second_deadline));
        assert!(!backends.contains_key("p\\:a:b"));

        let response = metrics(State(state)).await.into_response();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(!text.contains(r#"model_proxy_backend_exhausted{backend="p\\:a:b"}"#));
        assert!(text.contains(r#"model_proxy_backend_exhausted{backend="p:a:b"} 1"#));
        assert_eq!(text.matches("model_proxy_backend_exhausted{").count(), 1);
    }
}
