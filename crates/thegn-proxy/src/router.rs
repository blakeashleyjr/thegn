//! The cascade router: tries a route's backends in priority order, skipping
//! exhausted/over-context/saturated lanes, classifying each response, cooling
//! down genuine availability failures, and falling through soft failures without
//! a cooldown. Restored from the pre-alpha proxy, adapted to the `[model_proxy]`
//! registry, the upstream seam, the fresh accounting tables, cost-aware ordering,
//! optional usage-aware ordering, and metadata-only audit rows.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use axum::body::{Body, Bytes};
use futures::StreamExt;
use serde_json::Value;
use thegn_core::config_model_proxy::RoutingStrategy;
use thegn_core::proxy::classify::{FailKind, classify_response, error_body_message};
use thegn_core::proxy::cost::{CostSource, PriceTable, Usage, cost_usd};
use thegn_core::proxy::creds::provider_base;
use thegn_core::proxy::transform;
use thegn_core::proxy::usage_order::usage_order;
use thegn_core::store::{ModelProxyRequestRow, ModelProxyStore, NotificationStore};
use thegn_core::usage::{DEFAULT_CRIT_PERCENT, DEFAULT_WARN_PERCENT};

use crate::anthropic_stream::AnthropicSink;
use crate::budget::Identity;
use crate::headers::{header_cost, retry_after_ms};
use crate::model::{Backend, ProxyConfig, Route};
use crate::relay::{self, OpenAiSink, Peek, RelayStats, parse_openai_usage};
use crate::reset::parse_reset_from_body;
use crate::shared::{now_ms, now_unix};
use crate::state::{AppState, SharedState};
use crate::upstream::{DispatchDeadlines, DispatchTimeout};

#[cfg(test)]
mod test_probe {
    use std::cell::Cell;

    thread_local! {
        static REQUEST_PARSES: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn record_request_parse() {
        REQUEST_PARSES.with(|parses| parses.set(parses.get() + 1));
    }

    pub(super) fn take_request_parses() -> usize {
        REQUEST_PARSES.with(|parses| parses.replace(0))
    }
}

fn parse_request_body(body: &[u8]) -> Value {
    #[cfg(test)]
    test_probe::record_request_parse();
    serde_json::from_slice(body).unwrap_or(Value::Null)
}

/// The client-facing wire surface a streaming request arrived on.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    OpenAi,
    Anthropic,
}

fn dispatch_timeout_reason(error: &anyhow::Error) -> Option<&'static str> {
    error
        .downcast_ref::<DispatchTimeout>()
        .map(|timeout| match timeout {
            DispatchTimeout::Idle => "idle_timeout",
        })
}

fn is_connect_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(|request| request.is_connect())
    })
}

fn is_connect_timeout(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(|request| request.is_connect() && request.is_timeout())
    })
}

fn should_refund_connect_failure(is_connect: bool, took_token: bool) -> bool {
    is_connect && took_token
}

fn refund_connect_failure(state: &AppState, ident: &str, is_connect: bool, took_token: bool) {
    if should_refund_connect_failure(is_connect, took_token) {
        state.limiter.refund(ident, Instant::now());
    }
}

fn classify_dispatch_error(
    state: &AppState,
    ident: &str,
    error: &anyhow::Error,
    took_token: bool,
) -> &'static str {
    if let Some(reason) = dispatch_timeout_reason(error) {
        return reason;
    }
    refund_connect_failure(state, ident, is_connect_error(error), took_token);
    if is_connect_timeout(error) {
        "connect_timeout"
    } else {
        "network_error"
    }
}

async fn read_error_body(response: reqwest::Response, cap: usize) -> anyhow::Result<Vec<u8>> {
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while body.len() < cap {
        match stream.next().await {
            Some(Ok(chunk)) => {
                let remaining = cap - body.len();
                body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
            }
            Some(Err(error)) => return Err(error.into()),
            None => break,
        }
    }
    Ok(body)
}

impl Surface {
    /// Audit-row protocol label.
    pub fn protocol(self) -> &'static str {
        match self {
            Surface::OpenAi => "openai",
            Surface::Anthropic => "anthropic",
        }
    }
}

/// Returns the order in which a route's backend lanes should be attempted this
/// request, composing slot ordering (route strategy) with within-slot key
/// ordering (the multi-key pool). `force_cost` overrides the strategy with
/// cheapest-first (used by budget downgrade).
fn ordered_priority(
    route: &Route,
    rand_start: usize,
    prices: &PriceTable,
    force_cost: bool,
) -> Vec<usize> {
    let lanes = &route.priority;

    // 1. Partition into slots, each already key-ordered.
    let mut slots: Vec<Vec<usize>> = Vec::new();
    let mut i = 0;
    while i < lanes.len() {
        match &lanes[i].pool {
            Some(pool) => {
                let mut k = 1;
                while i + k < lanes.len()
                    && lanes[i + k]
                        .pool
                        .as_ref()
                        .is_some_and(|p| Arc::ptr_eq(p, pool))
                {
                    k += 1;
                }
                slots.push(
                    pool.order(k, rand_start)
                        .into_iter()
                        .map(|off| i + off)
                        .collect(),
                );
                i += k;
            }
            None => {
                slots.push(vec![i]);
                i += 1;
            }
        }
    }

    // 2. Order the slots by the route strategy (or cost, when forced).
    let strategy = if force_cost {
        RoutingStrategy::CostAware
    } else {
        route.strategy
    };
    let slot_order: Vec<usize> = match strategy {
        RoutingStrategy::Sequential => (0..slots.len()).collect(),
        RoutingStrategy::LoadBalanced => match &route.order_pool {
            Some(pool) => pool.order(slots.len(), rand_start),
            None => (0..slots.len()).collect(),
        },
        RoutingStrategy::CostAware => {
            // Cheapest backend first (stable, so equal-cost ties keep natural
            // order). Subscription lanes price to 0 and go first. Unpriced
            // lanes (Unknown) go last.
            order_by_cost(slots.len(), |s| slot_cost(prices, &lanes[slots[s][0]]))
        }
    };

    // 3. Flatten slots (in their chosen order) back into a lane-index list.
    slot_order
        .into_iter()
        .flat_map(|s| slots[s].clone())
        .collect()
}

/// Indices `0..n` ordered cheapest first (stable: equal costs keep natural
/// order). `cost` runs exactly once per index, never inside the comparator:
/// pricing a slot is a price-table lookup that allocates.
fn order_by_cost(n: usize, cost: impl FnMut(usize) -> f64) -> Vec<usize> {
    let costs: Vec<f64> = (0..n).map(cost).collect();
    let mut idx: Vec<usize> = (0..n).collect();
    idx.sort_by(|&a, &b| costs[a].total_cmp(&costs[b]));
    idx
}

/// A representative per-request cost for a lane, ordering `CostAware` slots.
fn slot_cost(prices: &PriceTable, lane: &Backend) -> f64 {
    let nominal = Usage {
        prompt_tokens: 1_000_000,
        completion_tokens: 1_000_000,
        ..Default::default()
    };
    let (cost, source) = cost_usd(prices, &lane.name, &lane.model, nominal, None);
    if source == CostSource::Unknown {
        f64::INFINITY
    } else {
        cost
    }
}

/// A per-request seed for the `Random` lane strategy.
fn rand_start() -> usize {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as usize)
        .unwrap_or(0)
}

/// The ordered lane list for one attempt pass over `route`, with upstream-account
/// pinning and (optionally) usage-aware headroom ordering applied.
fn attempt_lanes<'a>(
    state: &AppState,
    route: &'a Route,
    identity: &Identity,
    force_cost: bool,
) -> Vec<&'a Backend> {
    let order = ordered_priority(route, rand_start(), &state.config.price_table, force_cost);
    let mut lanes: Vec<&'a Backend> = order.into_iter().map(|i| &route.priority[i]).collect();

    // Usage-aware ordering: deprioritize/skip lanes whose account is near its
    // window cap (never all — degrades to plain order when every lane is spent).
    if state.config.usage_aware {
        let used: Vec<Option<f32>> = lanes
            .iter()
            .map(|b| state.provider_used_percent(provider_base(b.name.as_str())))
            .collect();
        let survivors = usage_order(&used, DEFAULT_WARN_PERCENT, DEFAULT_CRIT_PERCENT);
        lanes = survivors.into_iter().map(|i| lanes[i]).collect();
    }

    // Upstream-account pinning: the bound provider's lanes lead (stable).
    if let Some(up) = identity.upstream.as_deref() {
        lanes.sort_by_key(|b| provider_base(b.name.as_str()) != up);
    }
    lanes
}

/// The deduped union of every OTHER route's backends (skipping tried identities),
/// for the last-resort tier.
fn last_resort_lanes<'a>(
    config: &'a ProxyConfig,
    route_name: &str,
    tried: &HashSet<String>,
) -> Vec<&'a Backend> {
    let mut seen: HashSet<String> = tried.clone();
    let mut out = Vec::new();
    for r in config.routes.iter().filter(|r| r.name != route_name) {
        for b in &r.priority {
            if seen.insert(b.identity()) {
                out.push(b);
            }
        }
    }
    out
}

/// The result of routing a non-streaming request.
pub struct RouteResult {
    pub status: u16,
    pub body: Vec<u8>,
    pub served_by: String,
    /// Why the chain was exhausted; `None` when a lane served the request.
    pub failure: Option<ChainFailure>,
}

/// Longest upstream error message (in characters) passed on to the client.
const MAX_UPSTREAM_MESSAGE: usize = 300;

/// One lane's failed or skipped attempt. Only `lane`, `status` and `reason` are
/// ever serialized; the upstream message is kept apart so it can only reach the
/// client on a unanimous 4xx, never a 503 body, an audit row or a log.
#[derive(Debug, Clone, serde::Serialize)]
pub struct LaneAttempt {
    /// The lane's health identity, as already reported on `/healthz`.
    pub lane: String,
    /// Upstream HTTP status; `None` when the lane was skipped or never answered.
    pub status: Option<u16>,
    /// The fall-through metric label recorded for this attempt.
    pub reason: &'static str,
    #[serde(skip)]
    health_backend: String,
    #[serde(skip)]
    model: String,
    #[serde(skip)]
    exhausted: bool,
    #[serde(skip)]
    message: Option<String>,
}

impl LaneAttempt {
    fn no_response(backend: &Backend, reason: &'static str) -> Self {
        Self {
            lane: crate::health::status_identity(&backend.identity(), &backend.model),
            health_backend: backend.identity(),
            status: None,
            reason,
            model: backend.model.clone(),
            exhausted: reason == "skipped_exhausted",
            message: None,
        }
    }

    fn live_stream_fallthrough(backend: &Backend, status: u16, reason: &'static str) -> Self {
        Self {
            status: Some(status),
            ..Self::no_response(backend, reason)
        }
    }

    fn exhausted(backend: &Backend, status: u16, reason: &'static str) -> Self {
        Self {
            status: Some(status),
            exhausted: true,
            ..Self::no_response(backend, reason)
        }
    }

    fn soft(backend: &Backend, status: u16, reason: &'static str, message: Option<String>) -> Self {
        Self {
            status: Some(status),
            message,
            ..Self::no_response(backend, reason)
        }
    }
}

/// What the client is told when no lane served its request.
#[derive(Debug, Clone)]
pub struct ChainFailure {
    pub status: u16,
    /// The error `type` in the response body.
    pub kind: &'static str,
    pub message: String,
    pub lanes: Vec<LaneAttempt>,
    pub retry_after_secs: Option<u64>,
    /// Audit-row code: the dominant lane reason.
    pub error_code: String,
}

impl ChainFailure {
    fn error_object(&self) -> Value {
        serde_json::json!({
            "message": self.message,
            "type": self.kind,
            "lanes": self.lanes,
        })
    }

    /// The failure as an OpenAI-surface error body.
    pub fn openai_body(&self) -> Vec<u8> {
        serde_json::json!({"error": self.error_object()})
            .to_string()
            .into_bytes()
    }

    /// The failure as an Anthropic-surface error body.
    pub fn anthropic_body(&self) -> Vec<u8> {
        serde_json::json!({"type": "error", "error": self.error_object()})
            .to_string()
            .into_bytes()
    }
}

/// The client-safe message of a 4xx body: only the upstream's `error` member,
/// credential-redacted and truncated.
fn soft_message(status: u16, body: &[u8], credential: &str) -> Option<String> {
    if !(400..500).contains(&status) {
        return None;
    }
    let message = error_body_message(body)?;
    if !credential.is_empty() && message.contains(&credential.to_lowercase()) {
        return None;
    }
    let message: String = thegn_core::log_redact::redact_text(&message)
        .chars()
        .take(MAX_UPSTREAM_MESSAGE)
        .collect();
    (!message.is_empty()).then_some(message)
}

/// Turns an exhausted chain's attempts into the client's answer. When every lane
/// rejected the request itself with the same 4xx, that status and message pass
/// through, since retrying cannot help. Otherwise it is a 503 naming each lane's
/// reason and when the earliest cooled lane is probed again.
fn summarize_failure(state: &AppState, attempts: Vec<LaneAttempt>, now_ms: i64) -> ChainFailure {
    let mut dominant = ("no_lanes", 0);
    for a in &attempts {
        let count = attempts.iter().filter(|b| b.reason == a.reason).count();
        // Strictly greater: a tie keeps the reason seen first.
        if count > dominant.1 {
            dominant = (a.reason, count);
        }
    }
    let unanimous = attempts
        .first()
        .and_then(|first| first.status)
        .filter(|status| {
            (400..500).contains(status)
                && attempts
                    .iter()
                    .all(|a| a.status == Some(*status) && !a.exhausted)
        });
    if let Some(status) = unanimous {
        return ChainFailure {
            status,
            kind: "upstream_error",
            message: attempts
                .iter()
                .find_map(|a| a.message.clone())
                .unwrap_or_else(|| format!("upstream returned HTTP {status}")),
            lanes: attempts,
            retry_after_secs: None,
            error_code: dominant.0.to_string(),
        };
    }

    let retry_after_secs = attempts
        .iter()
        .filter_map(|a| state.health.next_probe_ms(&a.health_backend, &a.model))
        .min()
        .map(|at| {
            (at.saturating_sub(now_ms).max(0) as u64)
                .div_ceil(1000)
                .max(1)
        });
    ChainFailure {
        status: 503,
        kind: "all_backends_failed",
        message: "all backends failed".to_string(),
        lanes: attempts,
        retry_after_secs,
        error_code: dominant.0.to_string(),
    }
}

/// Routes a non-streaming OpenAI request through `route`. `downgrade` forces
/// cheapest-first ordering (budget breach on a `downgrade`-mode scope).
pub async fn route_nonstreaming(
    state: &AppState,
    identity: &Identity,
    protocol: &str,
    route: &Route,
    body: &[u8],
    downgrade: bool,
) -> RouteResult {
    let started = Instant::now();
    let est_tokens = transform::estimated_request_tokens(body.len());
    let mut tried: HashSet<String> = HashSet::new();
    let mut attempts: Vec<LaneAttempt> = Vec::new();

    let lanes = attempt_lanes(state, route, identity, downgrade);
    if let Some(r) = try_chain(
        state,
        identity,
        protocol,
        route,
        &lanes,
        body,
        est_tokens,
        started,
        &mut tried,
        &mut attempts,
    )
    .await
    {
        return r;
    }
    if state.config.last_resort || route.last_resort {
        let fallback = last_resort_lanes(&state.config, &route.name, &tried);
        if !fallback.is_empty() {
            tracing::info!(route = %route.name, lanes = fallback.len(), "last-resort tier engaged");
            if let Some(r) = try_chain(
                state,
                identity,
                protocol,
                route,
                &fallback,
                body,
                est_tokens,
                started,
                &mut tried,
                &mut attempts,
            )
            .await
            {
                return r;
            }
        }
    }

    state.metrics.inc_request(&route.name, "none", "all_failed");
    let failure = summarize_failure(state, attempts, now_ms());
    audit_failure(
        state,
        identity,
        protocol,
        route,
        started,
        &failure.error_code,
    );
    RouteResult {
        status: failure.status,
        body: failure.openai_body(),
        served_by: "none".to_string(),
        failure: Some(failure),
    }
}

/// Cools `ident`/`model` after an exhausted response. The clock is read here,
/// when the response has arrived, not at attempt start: a relative
/// `Retry-After` or `resets_in_seconds` hint counts from the response, so a
/// slow attempt must not shorten (or erase) the cooldown it asks for.
fn mark_exhausted_from_response(
    state: &AppState,
    ident: &str,
    model: &str,
    reason: &str,
    body: &[u8],
    headers: &reqwest::header::HeaderMap,
) {
    let now = now_ms();
    let until = parse_reset_from_body(body, now).or_else(|| retry_after_ms(headers, now));
    state
        .health
        .mark_exhausted(ident, model, reason, until, now);
}

/// One ordered pass over `lanes` for a non-streaming request.
#[allow(clippy::too_many_arguments)]
async fn try_chain(
    state: &AppState,
    identity: &Identity,
    protocol: &str,
    route: &Route,
    lanes: &[&Backend],
    body: &[u8],
    est_tokens: usize,
    started: Instant,
    tried: &mut HashSet<String>,
    attempts: &mut Vec<LaneAttempt>,
) -> Option<RouteResult> {
    let n = lanes.len();
    for (pos, &backend) in lanes.iter().enumerate() {
        let attempt_started = Instant::now();
        let is_last = pos + 1 == n;
        let now = now_ms();
        let ident = backend.identity();
        tried.insert(ident.clone());

        if state.health.is_exhausted(&ident, &backend.model, now) {
            state.metrics.inc_fallthrough(&ident, "skipped_exhausted");
            attempts.push(LaneAttempt::no_response(backend, "skipped_exhausted"));
            continue;
        }
        if transform::exceeds_context_limit(backend.context_limit, est_tokens) {
            state.metrics.inc_fallthrough(&ident, "skipped_context");
            attempts.push(LaneAttempt::no_response(backend, "skipped_context"));
            continue;
        }

        let Some(_permit) = state.inflight.try_acquire(&ident, backend.inflight_cap) else {
            state.metrics.inc_fallthrough(&ident, "loadshed_inflight");
            attempts.push(LaneAttempt::no_response(backend, "loadshed_inflight"));
            continue;
        };

        let mut took_token = state
            .limiter
            .try_acquire(&ident, backend.rate, Instant::now());
        if !took_token {
            if !is_last {
                state.metrics.inc_fallthrough(&ident, "loadshed");
                attempts.push(LaneAttempt::no_response(backend, "loadshed"));
                continue;
            }
            let wait = state.limiter.reserve(&ident, backend.rate, Instant::now());
            if wait
                > state
                    .deadlines
                    .buffered_total
                    .saturating_sub(attempt_started.elapsed())
            {
                state
                    .metrics
                    .inc_fallthrough(&ident, "rate_wait_exceeds_deadline");
                attempts.push(LaneAttempt::no_response(
                    backend,
                    "rate_wait_exceeds_deadline",
                ));
                continue;
            }
            tokio::time::sleep(wait).await;
            // The reservation can be lost to a concurrent acquire; as the last
            // backend, proceed after waiting either way.
            took_token = state
                .limiter
                .try_acquire(&ident, backend.rate, Instant::now());
            if !took_token {
                tracing::debug!(backend = %ident, "rate reservation lost to a concurrent acquire; proceeding as last lane");
            }
        }
        let backend_body = Bytes::from(apply_transforms(backend, parse_request_body(body), body));
        let attempt = tokio::time::timeout(
            state
                .deadlines
                .buffered_total
                .saturating_sub(attempt_started.elapsed()),
            state.upstreams.for_backend(backend).dispatch(
                &state.client,
                backend,
                backend_body,
                DispatchDeadlines {
                    idle: state.config.relay.idle,
                },
            ),
        )
        .await;

        let mut resp = match attempt {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                tracing::warn!(backend = %ident, error = %e, "backend request error");
                let reason = classify_dispatch_error(state, &ident, &e, took_token);
                state.metrics.inc_backend_attempt(&ident, reason);
                state.metrics.inc_fallthrough(&ident, reason);
                attempts.push(LaneAttempt::no_response(backend, reason));
                continue;
            }
            Err(_) => {
                tracing::warn!(backend = %ident, "backend request exceeded total deadline");
                state.metrics.inc_backend_attempt(&ident, "total_timeout");
                state.metrics.inc_fallthrough(&ident, "total_timeout");
                attempts.push(LaneAttempt::no_response(backend, "total_timeout"));
                continue;
            }
        };

        let read_reason = resp.body_read_error.take().map(|(read_reason, error)| {
            tracing::debug!(backend = %ident, %error, "upstream error body read failed");
            read_reason
        });
        let (kind, reason) = classify_response(resp.status, &resp.body);
        match kind {
            FailKind::Serve => {
                state.health.record_success(&ident, &backend.model);
                state.metrics.inc_backend_attempt(&ident, "ok");
                state.metrics.inc_request(&route.name, &ident, "ok");
                let duration_ms =
                    thegn_core::time_policy::saturating_i64(started.elapsed().as_millis());
                state.metrics.observe_duration(duration_ms);
                finalize_success(
                    state,
                    identity,
                    protocol,
                    route,
                    backend,
                    &resp.body,
                    header_cost(&resp.headers),
                    duration_ms,
                    None,
                );
                return Some(RouteResult {
                    status: resp.status,
                    body: resp.body,
                    served_by: ident,
                    failure: None,
                });
            }
            FailKind::Exhausted => {
                mark_exhausted_from_response(
                    state,
                    &ident,
                    &backend.model,
                    &reason,
                    &resp.body,
                    &resp.headers,
                );
                let fallthrough = read_reason.unwrap_or("exhausted");
                state.metrics.inc_backend_attempt(&ident, fallthrough);
                state.metrics.inc_fallthrough(&ident, fallthrough);
                attempts.push(LaneAttempt::exhausted(backend, resp.status, fallthrough));
            }
            FailKind::Soft => {
                let fallthrough = read_reason.unwrap_or("soft_fail");
                state.metrics.inc_backend_attempt(&ident, fallthrough);
                state.metrics.inc_fallthrough(&ident, fallthrough);
                let message = read_reason
                    .is_none()
                    .then(|| soft_message(resp.status, &resp.body, &backend.api_key))
                    .flatten();
                attempts.push(LaneAttempt::soft(
                    backend,
                    resp.status,
                    fallthrough,
                    message,
                ));
            }
        }
    }
    None
}

/// The result of routing a streaming request.
pub enum StreamOutcome {
    Body(Body),
    Failed(ChainFailure),
}

/// Routes a streaming request and returns the client SSE body.
pub async fn route_streaming(
    state: SharedState,
    identity: Identity,
    surface: Surface,
    route: &Route,
    client_model: &str,
    body: &[u8],
    downgrade: bool,
) -> StreamOutcome {
    let started = Instant::now();
    let mut tried: HashSet<String> = HashSet::new();
    let mut attempts: Vec<LaneAttempt> = Vec::new();
    let lanes = attempt_lanes(&state, route, &identity, downgrade);
    if let Some(b) = try_stream_chain(
        &state,
        &identity,
        surface,
        route,
        &lanes,
        client_model,
        body,
        started,
        &mut tried,
        &mut attempts,
    )
    .await
    {
        return StreamOutcome::Body(b);
    }
    if state.config.last_resort || route.last_resort {
        let fallback = last_resort_lanes(&state.config, &route.name, &tried);
        if !fallback.is_empty() {
            tracing::info!(route = %route.name, lanes = fallback.len(), "last-resort tier engaged (stream)");
            if let Some(b) = try_stream_chain(
                &state,
                &identity,
                surface,
                route,
                &fallback,
                client_model,
                body,
                started,
                &mut tried,
                &mut attempts,
            )
            .await
            {
                return StreamOutcome::Body(b);
            }
        }
    }
    state.metrics.inc_request(&route.name, "none", "all_failed");
    let failure = summarize_failure(&state, attempts, now_ms());
    audit_failure(
        &state,
        &identity,
        surface.protocol(),
        route,
        started,
        &failure.error_code,
    );
    StreamOutcome::Failed(failure)
}

/// One ordered pass over `lanes` for a streaming request.
#[allow(clippy::too_many_arguments)]
async fn try_stream_chain(
    state: &SharedState,
    identity: &Identity,
    surface: Surface,
    route: &Route,
    lanes: &[&Backend],
    client_model: &str,
    body: &[u8],
    started: Instant,
    tried: &mut HashSet<String>,
    attempts: &mut Vec<LaneAttempt>,
) -> Option<Body> {
    let est_tokens = transform::estimated_request_tokens(body.len());
    let cfg = state.config.relay;
    let n = lanes.len();

    for (pos, &backend) in lanes.iter().enumerate() {
        let attempt_started = Instant::now();
        let is_last = pos + 1 == n;
        let now = now_ms();
        let ident = backend.identity();
        tried.insert(ident.clone());
        if state.health.is_exhausted(&ident, &backend.model, now) {
            state.metrics.inc_fallthrough(&ident, "skipped_exhausted");
            attempts.push(LaneAttempt::no_response(backend, "skipped_exhausted"));
            continue;
        }
        if transform::exceeds_context_limit(backend.context_limit, est_tokens) {
            state.metrics.inc_fallthrough(&ident, "skipped_context");
            attempts.push(LaneAttempt::no_response(backend, "skipped_context"));
            continue;
        }
        let Some(permit) = state.inflight.try_acquire(&ident, backend.inflight_cap) else {
            state.metrics.inc_fallthrough(&ident, "loadshed_inflight");
            attempts.push(LaneAttempt::no_response(backend, "loadshed_inflight"));
            continue;
        };

        let mut took_token = state
            .limiter
            .try_acquire(&ident, backend.rate, Instant::now());
        if !took_token {
            if !is_last {
                state.metrics.inc_fallthrough(&ident, "loadshed");
                attempts.push(LaneAttempt::no_response(backend, "loadshed"));
                continue;
            }
            let wait = state.limiter.reserve(&ident, backend.rate, Instant::now());
            let rate_wait_budget = if backend.is_anthropic() {
                state.deadlines.buffered_total
            } else {
                cfg.first_byte
            };
            if wait > rate_wait_budget.saturating_sub(attempt_started.elapsed()) {
                state
                    .metrics
                    .inc_fallthrough(&ident, "rate_wait_exceeds_deadline");
                attempts.push(LaneAttempt::no_response(
                    backend,
                    "rate_wait_exceeds_deadline",
                ));
                continue;
            }
            tokio::time::sleep(wait).await;
            // The reservation can be lost to a concurrent acquire; as the last
            // backend, proceed after waiting either way.
            took_token = state
                .limiter
                .try_acquire(&ident, backend.rate, Instant::now());
            if !took_token {
                tracing::debug!(backend = %ident, "rate reservation lost to a concurrent acquire; proceeding as last lane");
            }
        }

        let backend_body = Bytes::from(apply_transforms(backend, parse_request_body(body), body));

        if backend.is_anthropic() {
            // Anthropic-surface backend in streaming mode: buffer then synthesize.
            let attempt = tokio::time::timeout(
                state
                    .deadlines
                    .buffered_total
                    .saturating_sub(attempt_started.elapsed()),
                state.upstreams.for_backend(backend).dispatch(
                    &state.client,
                    backend,
                    backend_body,
                    DispatchDeadlines { idle: cfg.idle },
                ),
            )
            .await;
            match attempt {
                Ok(Ok(mut resp)) => {
                    let read_reason = resp.body_read_error.take().map(|(read_reason, error)| {
                        tracing::debug!(backend = %ident, %error, "anthropic error body read failed");
                        read_reason
                    });
                    let (kind, reason) = classify_response(resp.status, &resp.body);
                    match kind {
                        FailKind::Serve => {
                            let sse = match surface {
                                Surface::OpenAi => {
                                    thegn_core::proxy::translate::openai_completion_to_stream(
                                        &resp.body,
                                        now_unix(),
                                        "chatcmpl-proxy",
                                    )
                                }
                                Surface::Anthropic => Some(synthesize_anthropic_sse(
                                    &resp.body,
                                    client_model,
                                    est_tokens as u64,
                                )),
                            };
                            let Some(sse) = sse.filter(|sse| !sse.is_empty()) else {
                                state.metrics.inc_backend_attempt(&ident, "soft_fail");
                                state.metrics.inc_fallthrough(&ident, "soft_fail");
                                attempts.push(LaneAttempt::soft(
                                    backend,
                                    resp.status,
                                    "soft_fail",
                                    None,
                                ));
                                continue;
                            };
                            state.health.record_success(&ident, &backend.model);
                            let duration_ms = thegn_core::time_policy::saturating_i64(
                                started.elapsed().as_millis(),
                            );
                            state.metrics.observe_duration(duration_ms);
                            finalize_success(
                                state,
                                identity,
                                surface.protocol(),
                                route,
                                backend,
                                &resp.body,
                                header_cost(&resp.headers),
                                duration_ms,
                                None,
                            );
                            state.metrics.inc_backend_attempt(&ident, "ok");
                            state.metrics.inc_request(&route.name, &ident, "ok_stream");
                            drop(permit);
                            return Some(Body::from(sse));
                        }
                        FailKind::Exhausted => {
                            mark_exhausted_from_response(
                                state,
                                &ident,
                                &backend.model,
                                &reason,
                                &resp.body,
                                &resp.headers,
                            );
                            let fallthrough = read_reason.unwrap_or("exhausted");
                            state.metrics.inc_backend_attempt(&ident, fallthrough);
                            state.metrics.inc_fallthrough(&ident, fallthrough);
                            attempts.push(LaneAttempt::exhausted(
                                backend,
                                resp.status,
                                fallthrough,
                            ));
                        }
                        FailKind::Soft => {
                            let fallthrough = read_reason.unwrap_or("soft_fail");
                            state.metrics.inc_backend_attempt(&ident, fallthrough);
                            state.metrics.inc_fallthrough(&ident, fallthrough);
                            let message = read_reason
                                .is_none()
                                .then(|| soft_message(resp.status, &resp.body, &backend.api_key))
                                .flatten();
                            attempts.push(LaneAttempt::soft(
                                backend,
                                resp.status,
                                fallthrough,
                                message,
                            ));
                        }
                    }
                }
                Ok(Err(e)) => {
                    tracing::warn!(backend = %ident, error = %e, "anthropic stream backend error");
                    let reason = classify_dispatch_error(state, &ident, &e, took_token);
                    state.metrics.inc_backend_attempt(&ident, reason);
                    state.metrics.inc_fallthrough(&ident, reason);
                    attempts.push(LaneAttempt::no_response(backend, reason));
                }
                Err(_) => {
                    state.metrics.inc_backend_attempt(&ident, "total_timeout");
                    state.metrics.inc_fallthrough(&ident, "total_timeout");
                    attempts.push(LaneAttempt::no_response(backend, "total_timeout"));
                }
            }
            continue;
        }

        // OpenAI-surface backend: open the stream and relay it live.
        let first_byte_deadline =
            tokio::time::Instant::now() + cfg.first_byte.saturating_sub(attempt_started.elapsed());
        let opened = tokio::time::timeout_at(
            first_byte_deadline,
            state
                .upstreams
                .for_backend(backend)
                .open_stream(&state.client, backend, backend_body),
        )
        .await;
        let resp = match opened {
            Ok(Ok(r)) if r.status().is_success() => r,
            Ok(Ok(r)) => {
                let status = r.status().as_u16();
                let headers = r.headers().clone();
                let (bytes, read_error) =
                    match tokio::time::timeout(cfg.idle, read_error_body(r, 64 * 1024)).await {
                        Ok(Ok(bytes)) => (bytes, None),
                        Ok(Err(error)) => (Vec::new(), Some(("network_error", error))),
                        Err(_) => (
                            Vec::new(),
                            Some(("idle_timeout", anyhow::anyhow!("error body idle timeout"))),
                        ),
                    };
                // The status alone still decides health (a 429 cools the lane
                // even when its body could not be read), but each attempt
                // records exactly one fall-through reason.
                let (kind, reason) = classify_response(status, &bytes);
                if kind == FailKind::Exhausted {
                    mark_exhausted_from_response(
                        state,
                        &ident,
                        &backend.model,
                        &reason,
                        &bytes,
                        &headers,
                    );
                }
                // A failed read leaves `bytes` empty, so it carries no message.
                let fallthrough = match read_error {
                    Some((read_reason, error)) => {
                        tracing::debug!(backend = %ident, %error, "upstream error body read failed");
                        read_reason
                    }
                    None if kind == FailKind::Exhausted => "exhausted",
                    None => "soft_fail",
                };
                state.metrics.inc_backend_attempt(&ident, fallthrough);
                state.metrics.inc_fallthrough(&ident, fallthrough);
                attempts.push(if kind == FailKind::Exhausted {
                    LaneAttempt::exhausted(backend, status, fallthrough)
                } else {
                    let message = soft_message(status, &bytes, &backend.api_key);
                    LaneAttempt::soft(backend, status, fallthrough, message)
                });
                continue;
            }
            Ok(Err(e)) => {
                tracing::warn!(backend = %ident, error = %e, "stream backend error");
                let reason = classify_dispatch_error(state, &ident, &e, took_token);
                state.metrics.inc_backend_attempt(&ident, reason);
                state.metrics.inc_fallthrough(&ident, reason);
                attempts.push(LaneAttempt::no_response(backend, reason));
                continue;
            }
            Err(_) => {
                state
                    .metrics
                    .inc_backend_attempt(&ident, "first_byte_timeout");
                state.metrics.inc_fallthrough(&ident, "first_byte_timeout");
                attempts.push(LaneAttempt::no_response(backend, "first_byte_timeout"));
                continue;
            }
        };
        let stream_status = resp.status().as_u16();
        let upstream_cost = header_cost(resp.headers());
        let peek_cfg = relay::RelayConfig {
            first_byte: first_byte_deadline.saturating_duration_since(tokio::time::Instant::now()),
            ..cfg
        };

        let commit = match surface {
            Surface::OpenAi => match relay::peek(resp, OpenAiSink::default(), peek_cfg).await {
                Peek::Commit {
                    prefix_out,
                    partial_line,
                    rest,
                    sink,
                } => {
                    let fin = finalize_closure(
                        state,
                        identity,
                        surface.protocol(),
                        &route.name,
                        backend,
                        &ident,
                        upstream_cost,
                        started,
                    );
                    Some(relay::spawn_relay(
                        prefix_out,
                        partial_line,
                        rest,
                        sink,
                        cfg,
                        state.deadlines.stream_total,
                        fin,
                    ))
                }
                other => {
                    if let Some(reason) = note_stream_fallthrough(state, backend, &ident, &other) {
                        attempts.push(LaneAttempt::live_stream_fallthrough(
                            backend,
                            stream_status,
                            reason,
                        ));
                    }
                    None
                }
            },
            Surface::Anthropic => {
                let sink = AnthropicSink::new(
                    format!("msg_{}", now_unix()),
                    client_model,
                    est_tokens as u64,
                );
                match relay::peek(resp, sink, peek_cfg).await {
                    Peek::Commit {
                        prefix_out,
                        partial_line,
                        rest,
                        sink,
                    } => {
                        let fin = finalize_closure(
                            state,
                            identity,
                            surface.protocol(),
                            &route.name,
                            backend,
                            &ident,
                            upstream_cost,
                            started,
                        );
                        Some(relay::spawn_relay(
                            prefix_out,
                            partial_line,
                            rest,
                            sink,
                            cfg,
                            state.deadlines.stream_total,
                            fin,
                        ))
                    }
                    other => {
                        if let Some(reason) =
                            note_stream_fallthrough(state, backend, &ident, &other)
                        {
                            attempts.push(LaneAttempt::live_stream_fallthrough(
                                backend,
                                stream_status,
                                reason,
                            ));
                        }
                        None
                    }
                }
            }
        };

        if let Some(body) = commit {
            state.health.record_success(&ident, &backend.model);
            state.set_resolved(&route.name, &ident);
            state.metrics.inc_backend_attempt(&ident, "ok");
            state.metrics.inc_request(&route.name, &ident, "ok_stream");
            return Some(hold_inflight_permit(body, permit));
        }
    }
    None
}

/// Keeps a backend-attempt permit alive until the client finishes or drops its
/// response body, including when a streamed response is cancelled.
fn hold_inflight_permit(body: Body, permit: thegn_core::proxy::ratelimit::InflightPermit) -> Body {
    let stream = futures::stream::unfold(
        (body.into_data_stream(), permit),
        |(mut body, permit)| async move { body.next().await.map(|chunk| (chunk, (body, permit))) },
    );
    Body::from_stream(stream)
}

/// Records the right health/metrics signal for a pre-commit stream that did not
/// yield usable output: one backend attempt and one fall-through, both labelled
/// with the same reason, which is returned (`None` for a committed stream).
fn note_stream_fallthrough<S: relay::StreamSink>(
    state: &AppState,
    backend: &Backend,
    ident: &str,
    peek: &Peek<S>,
) -> Option<&'static str> {
    let now = now_ms();
    let base = std::time::Duration::from_millis(100);
    match peek {
        Peek::Empty => {
            state.health.mark_soft_cooldown(
                ident,
                &backend.model,
                "stream empty completion",
                base,
                now,
            );
            state.metrics.inc_backend_attempt(ident, "empty");
            state.metrics.inc_fallthrough(ident, "empty");
            Some("empty")
        }
        Peek::TimedOut => {
            state.health.mark_soft_cooldown(
                ident,
                &backend.model,
                "stream first byte timeout",
                base,
                now,
            );
            state.metrics.inc_backend_attempt(ident, "ttfb");
            state.metrics.inc_fallthrough(ident, "ttfb");
            Some("ttfb")
        }
        Peek::Errored(e) => {
            tracing::warn!(backend = %ident, error = %e, "stream pre-commit error");
            state.metrics.inc_backend_attempt(ident, "network_error");
            state.metrics.inc_fallthrough(ident, "network_error");
            Some("network_error")
        }
        Peek::Commit { .. } => None,
    }
}

/// Builds the finalize callback the relay task runs once a committed stream
/// completes: reconcile usage → cost → spend → audit row + metrics.
#[allow(clippy::too_many_arguments)]
fn finalize_closure(
    state: &SharedState,
    identity: &Identity,
    protocol: &'static str,
    route_name: &str,
    backend: &Backend,
    ident: &str,
    upstream_cost: Option<f64>,
    started: Instant,
) -> impl FnOnce(RelayStats) + Send + 'static {
    let state = state.clone();
    let identity = identity.clone();
    let route_name = route_name.to_string();
    let bname = backend.name.clone();
    let bmodel = backend.model.clone();
    let ident = ident.to_string();
    let ttfb_ms = thegn_core::time_policy::saturating_i64(started.elapsed().as_millis());
    move |stats: RelayStats| {
        let usage = bound_usage_for_accounting(stats.usage);
        let duration_ms = thegn_core::time_policy::saturating_i64(started.elapsed().as_millis());
        let (cost, source) = cost_usd(
            &state.config.price_table,
            &bname,
            &bmodel,
            usage,
            upstream_cost,
        );
        state
            .metrics
            .add_tokens(&ident, "prompt", usage.prompt_tokens);
        state
            .metrics
            .add_tokens(&ident, "completion", usage.completion_tokens);
        state.metrics.add_cost(&ident, source.as_str(), cost);
        state.metrics.observe_duration(duration_ms);
        crate::budget::record_spend(
            &state.db,
            &state.config.budget,
            &identity,
            accounting_counter(usage.total()),
            cost,
            now_ms(),
        );
        let outcome = if stats.end.is_truncation() {
            "stream_truncated"
        } else {
            "ok_stream"
        };
        let mut row = build_row(
            &identity,
            protocol,
            &route_name,
            &bname,
            &bmodel,
            usage,
            cost,
            source.as_str(),
            outcome,
            duration_ms,
            Some(ttfb_ms),
        );
        if stats.end.is_truncation() {
            row.error_code = Some(stats.end.as_str().to_string());
        }
        put_audit_row(&state, &row);
        if matches!(
            stats.end,
            relay::StreamEnd::UpstreamError | relay::StreamEnd::IdleTimeout
        ) {
            state.health.mark_soft_cooldown(
                &ident,
                &bmodel,
                "stream truncated after commit",
                std::time::Duration::from_millis(100),
                now_ms(),
            );
        }
        if !stats.tool_proposal_signals.is_empty()
            && let Some(suppressed) = signal_log_permit()
        {
            let signals: Vec<_> = stats
                .tool_proposal_signals
                .iter()
                .map(|signal| signal.as_str())
                .collect();
            deliver_tool_signal(
                &state.db,
                identity.worktree().as_deref().unwrap_or(""),
                &route_name,
                &signals,
                suppressed,
            );
            tracing::warn!(
                target: "thegn::proxy::tool_signal",
                worktree = identity.worktree(),
                route = %route_name,
                signals = ?signals,
                suppressed_previous_window = suppressed,
                "completed tool proposal flagged for review"
            );
        }
    }
}

/// Writes the bounded review signal into the host notification inbox. The
/// persisted fields intentionally contain only worktree, route, categories,
/// and the limiter's suppression count.
fn deliver_tool_signal(
    db: &crate::shared::SharedDb,
    worktree: &str,
    route: &str,
    signals: &[&str],
    suppressed: u64,
) {
    let message = format!(
        "Model proposal review flag: route={route}; categories={}; suppressed_previous_window={suppressed}",
        signals.join(",")
    );
    match db.lock() {
        Ok(db) => {
            if let Err(error) =
                db.put_notification("log_error", "model-proxy-tool-signal", &message, worktree)
            {
                tracing::warn!(%error, "could not deliver model-proxy review signal to notification inbox");
            }
        }
        Err(_) => tracing::warn!(
            "could not deliver model-proxy review signal: notification database lock poisoned"
        ),
    }
}

/// Process-wide cap on review-signal log events; no proposal content is retained.
struct SignalLogWindow {
    started: Instant,
    emitted: u8,
    suppressed: u64,
}

impl SignalLogWindow {
    const PERIOD: std::time::Duration = std::time::Duration::from_secs(60);
    const MAX_EVENTS: u8 = 20;

    fn permit(&mut self, now: Instant) -> Option<u64> {
        if now.duration_since(self.started) >= Self::PERIOD {
            let suppressed = self.suppressed;
            self.started = now;
            self.emitted = 1;
            self.suppressed = 0;
            return Some(suppressed);
        }
        if self.emitted >= Self::MAX_EVENTS {
            self.suppressed = self.suppressed.saturating_add(1);
            return None;
        }
        self.emitted += 1;
        Some(0)
    }
}

fn signal_log_permit() -> Option<u64> {
    use std::sync::{Mutex, OnceLock};
    static WINDOW: OnceLock<Mutex<SignalLogWindow>> = OnceLock::new();
    let window = WINDOW.get_or_init(|| {
        Mutex::new(SignalLogWindow {
            started: Instant::now(),
            emitted: 0,
            suppressed: 0,
        })
    });
    window.lock().ok()?.permit(Instant::now())
}

/// Synthesizes an Anthropic SSE event stream from a buffered OpenAI completion.
fn synthesize_anthropic_sse(completion: &[u8], client_model: &str, input_est: u64) -> Vec<u8> {
    use crate::relay::StreamSink;
    let Some(openai_sse) = thegn_core::proxy::translate::openai_completion_to_stream(
        completion,
        now_unix(),
        "chatcmpl-proxy",
    ) else {
        return Vec::new();
    };
    let mut sink = AnthropicSink::new(format!("msg_{}", now_unix()), client_model, input_est);
    let mut out = Vec::new();
    for line in openai_sse.split_inclusive(|&b| b == b'\n') {
        out.extend_from_slice(&sink.process(line));
    }
    out.extend_from_slice(&sink.finish());
    out
}

/// Applies the per-backend body transforms (model rewrite, injected
/// provider defaults, stream usage) and re-serializes. Falls back to the original bytes on any
/// parse failure. (Token-reduction/compression is out of scope for the
/// resurrection.)
fn apply_transforms(backend: &Backend, mut body: Value, original: &[u8]) -> Vec<u8> {
    if body.is_object() {
        if !backend.model.is_empty() {
            body["model"] = Value::String(backend.model.clone());
        }
        transform::apply_backend_defaults(&mut body, &backend.defaults);
        if body.get("stream").and_then(Value::as_bool) == Some(true) {
            transform::ensure_stream_usage(&mut body);
        }
        serde_json::to_vec(&body).unwrap_or_else(|_| original.to_vec())
    } else {
        original.to_vec()
    }
}

/// Upstream counters are bounded to the largest signed value supported by the
/// budget and audit schemas before they enter accounting.
fn accounting_counter(value: u64) -> i64 {
    value.min(i64::MAX as u64) as i64
}

fn bound_usage_for_accounting(mut usage: Usage) -> Usage {
    usage.prompt_tokens = accounting_counter(usage.prompt_tokens) as u64;
    usage.completion_tokens = accounting_counter(usage.completion_tokens) as u64;
    usage.cache_read_tokens = accounting_counter(usage.cache_read_tokens) as u64;
    usage.cache_creation_tokens = accounting_counter(usage.cache_creation_tokens) as u64;
    usage
}

/// Builds a metadata-only audit row (no message content).
#[allow(clippy::too_many_arguments)]
fn build_row(
    identity: &Identity,
    protocol: &str,
    route_name: &str,
    backend_name: &str,
    backend_model: &str,
    usage: Usage,
    cost: f64,
    cost_source: &str,
    outcome: &str,
    duration_ms: i64,
    ttfb_ms: Option<i64>,
) -> ModelProxyRequestRow {
    ModelProxyRequestRow {
        id: None,
        ts_ms: now_ms(),
        protocol: protocol.to_string(),
        route: route_name.to_string(),
        agent: identity.agent(),
        worktree: identity.worktree(),
        workspace: identity.workspace_label(),
        client_model: format!("model-proxy/{route_name}"),
        backend: backend_name.to_string(),
        backend_model: backend_model.to_string(),
        input_tokens: accounting_counter(usage.prompt_tokens),
        output_tokens: accounting_counter(usage.completion_tokens),
        cache_read_tokens: accounting_counter(usage.cache_read_tokens),
        cache_creation_tokens: accounting_counter(usage.cache_creation_tokens),
        cost_usd: cost,
        cost_source: cost_source.to_string(),
        outcome: outcome.to_string(),
        error_code: None,
        duration_ms,
        ttfb_ms,
    }
}

/// Extracts usage, computes cost, attributes spend, and writes the audit row for
/// a served non-streaming response.
#[allow(clippy::too_many_arguments)]
fn finalize_success(
    state: &AppState,
    identity: &Identity,
    protocol: &str,
    route: &Route,
    backend: &Backend,
    body: &[u8],
    upstream_cost: Option<f64>,
    duration_ms: i64,
    ttfb_ms: Option<i64>,
) {
    let usage = bound_usage_for_accounting(parse_usage(body));
    let (cost, source) = cost_usd(
        &state.config.price_table,
        &backend.name,
        &backend.model,
        usage,
        upstream_cost,
    );
    state
        .metrics
        .add_tokens(&backend.identity(), "prompt", usage.prompt_tokens);
    state
        .metrics
        .add_tokens(&backend.identity(), "completion", usage.completion_tokens);
    state
        .metrics
        .add_cost(&backend.identity(), source.as_str(), cost);

    crate::budget::record_spend(
        &state.db,
        &state.config.budget,
        identity,
        accounting_counter(usage.total()),
        cost,
        now_ms(),
    );

    let row = build_row(
        identity,
        protocol,
        &route.name,
        &backend.name,
        &backend.model,
        usage,
        cost,
        source.as_str(),
        "ok",
        duration_ms,
        ttfb_ms,
    );
    put_audit_row(state, &row);
    state.set_resolved(&route.name, &backend.identity());
}

fn audit_failure(
    state: &AppState,
    identity: &Identity,
    protocol: &str,
    route: &Route,
    started: Instant,
    error_code: &str,
) {
    let row = ModelProxyRequestRow {
        ts_ms: now_ms(),
        protocol: protocol.to_string(),
        route: route.name.clone(),
        agent: identity.agent(),
        worktree: identity.worktree(),
        workspace: identity.workspace_label(),
        client_model: format!("model-proxy/{}", route.name),
        backend: "none".to_string(),
        outcome: "all_failed".to_string(),
        error_code: Some(error_code.to_string()),
        duration_ms: thegn_core::time_policy::saturating_i64(started.elapsed().as_millis()),
        ..Default::default()
    };
    put_audit_row(state, &row);
}

/// Persist one audit row. These rows ARE the spend/usage record: `thegn proxy`'s
/// rollup reads them back, so a dropped row silently under-reports usage — never
/// swallow the failure, even though it must not fail the request that produced it.
fn put_audit_row(state: &AppState, row: &ModelProxyRequestRow) {
    let db = match state.db.lock() {
        Ok(db) => db,
        Err(e) => {
            tracing::warn!(
                target: "thegn::proxy",
                route = %row.route,
                outcome = %row.outcome,
                error = %e,
                "model-proxy audit row dropped: db lock poisoned (rollup under-reports)"
            );
            return;
        }
    };
    if let Err(e) = db.put_model_proxy_request(row) {
        tracing::warn!(
            target: "thegn::proxy",
            route = %row.route,
            backend = %row.backend,
            outcome = %row.outcome,
            error = %e,
            "model-proxy audit row not written (rollup under-reports)"
        );
    }
}

/// Reads usage (incl. cache tokens) from an OpenAI response body.
fn parse_usage(body: &[u8]) -> Usage {
    let v: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return Usage::default(),
    };
    match v.get("usage") {
        Some(u) if !u.is_null() => parse_openai_usage(u),
        _ => Usage::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    use thegn_core::db::Db;
    use thegn_core::proxy::creds::{CredPool, KeyStrategy};
    use thegn_core::proxy::ratelimit::RatePolicy;
    use thegn_core::store::ModelProxyStore;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn signal_log_window_caps_storm_and_reports_suppressed_count() {
        let start = Instant::now();
        let mut window = SignalLogWindow {
            started: start,
            emitted: 0,
            suppressed: 0,
        };
        for _ in 0..SignalLogWindow::MAX_EVENTS {
            assert_eq!(window.permit(start), Some(0));
        }
        assert_eq!(window.permit(start), None);
        assert_eq!(window.permit(start), None);
        assert_eq!(window.permit(start + SignalLogWindow::PERIOD), Some(2));
    }

    #[test]
    fn delivered_tool_signal_contains_only_bounded_metadata_and_suppression() {
        let db = Arc::new(Mutex::new(Db::open_memory().unwrap()));
        let start = Instant::now();
        let mut window = SignalLogWindow {
            started: start,
            emitted: 0,
            suppressed: 0,
        };
        let categories = ["unknown_arguments"];
        for _ in 0..SignalLogWindow::MAX_EVENTS {
            if let Some(suppressed) = window.permit(start) {
                deliver_tool_signal(&db, "/work/build-host-1", "review", &categories, suppressed);
            }
        }
        assert_eq!(window.permit(start), None);
        assert_eq!(window.permit(start), None);
        if let Some(suppressed) = window.permit(start + SignalLogWindow::PERIOD) {
            deliver_tool_signal(&db, "/work/build-host-1", "review", &categories, suppressed);
        }

        let rows = db.lock().unwrap().get_unread_notifications().unwrap();
        assert_eq!(rows.len(), usize::from(SignalLogWindow::MAX_EVENTS) + 1);
        let latest = &rows[0];
        assert_eq!(latest.worktree_path, "/work/build-host-1");
        assert_eq!(latest.source_ref, "model-proxy-tool-signal");
        assert!(latest.message.contains("route=review"));
        assert!(latest.message.contains("categories=unknown_arguments"));
        assert!(latest.message.contains("suppressed_previous_window=2"));
        assert!(!latest.message.contains("rm -rf /"));
        assert!(!latest.message.contains("sensitive-payload"));
    }

    fn proxy_state(relay: crate::relay::RelayConfig) -> SharedState {
        proxy_state_with_deadlines(relay, crate::state::UpstreamDeadlines::default())
    }

    #[test]
    fn hostile_usage_saturates_persisted_budget_and_audit_counters() {
        let state = proxy_state(crate::relay::RelayConfig::default());
        let identity = Identity::global();
        crate::budget::record_spend(&state.db, &state.config.budget, &identity, 7, 0.0, 1);
        let usage = bound_usage_for_accounting(Usage {
            prompt_tokens: u64::MAX,
            completion_tokens: 5,
            ..Default::default()
        });

        crate::budget::record_spend(
            &state.db,
            &state.config.budget,
            &identity,
            accounting_counter(usage.total()),
            0.0,
            2,
        );
        let budget = state
            .db
            .lock()
            .unwrap()
            .model_proxy_budget_state("global")
            .unwrap()
            .unwrap();
        assert_eq!(budget.spent_tokens, i64::MAX);

        let row = build_row(
            &identity,
            "openai",
            "standard",
            "openrouter",
            "model",
            usage,
            0.0,
            "unknown",
            "ok",
            1,
            None,
        );
        put_audit_row(&state, &row);
        let mut audit_rows = state
            .db
            .lock()
            .unwrap()
            .model_proxy_requests_since(0, 10)
            .unwrap();
        let audit = audit_rows.remove(0);
        assert_eq!(audit.input_tokens, i64::MAX);
        assert_eq!(audit.output_tokens, 5);
        assert_eq!(row.input_tokens, i64::MAX);
        assert_eq!(row.output_tokens, 5);
    }

    fn proxy_state_with_deadlines(
        relay: crate::relay::RelayConfig,
        deadlines: crate::state::UpstreamDeadlines,
    ) -> SharedState {
        let config = ProxyConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            routes: Vec::new(),
            relay,
            aliases: Default::default(),
            last_resort: false,
            usage_aware: false,
            auto_tiers: Vec::new(),
            price_table: PriceTable::new(),
            budget: crate::model::BudgetSettings::default(),
        };
        let db = Arc::new(Mutex::new(Db::open_memory().unwrap()));
        crate::state::AppState::with_deadlines(config, db, 0, deadlines)
    }

    fn streaming_route(backend: Backend) -> Route {
        route_with(vec![backend], RoutingStrategy::Sequential)
    }

    async fn mock_stream_server(header_delay: Duration, send_event: bool) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            tokio::time::sleep(header_delay).await;
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n",
                )
                .await
                .unwrap();
            if send_event {
                let event = b"data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\n";
                socket
                    .write_all(format!("{:x}\r\n", event.len()).as_bytes())
                    .await
                    .unwrap();
                socket.write_all(event).await.unwrap();
                socket.write_all(b"\r\n").await.unwrap();
            }
            socket.write_all(b"0\r\n\r\n").await.unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
        });
        format!("http://{addr}")
    }

    async fn drop_after_event_stream_server() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n",
                )
                .await
                .unwrap();
            let event = b"data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\n";
            socket
                .write_all(format!("{:x}\r\n", event.len()).as_bytes())
                .await
                .unwrap();
            socket.write_all(event).await.unwrap();
            socket.write_all(b"\r\n").await.unwrap();
        });
        format!("http://{addr}")
    }

    async fn trickling_stream_server(interval: Duration) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n").await.unwrap();
            let event = b"data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\n";
            socket
                .write_all(format!("{:x}\r\n", event.len()).as_bytes())
                .await
                .unwrap();
            socket.write_all(event).await.unwrap();
            socket.write_all(b"\r\n").await.unwrap();
            loop {
                tokio::time::sleep(interval).await;
                if socket.write_all(b"8\r\n: ping\n\n\r\n").await.is_err() {
                    break;
                }
            }
        });
        format!("http://{addr}")
    }

    async fn stalled_header_server(delay: Duration) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            tokio::time::sleep(delay).await;
        });
        format!("http://{addr}")
    }

    /// Reads one request, then sends the whole response only after `delay`, the
    /// way a non-streaming upstream answers once generation has finished.
    async fn delayed_completion_server(delay: Duration, body: &'static [u8]) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = tokio::io::AsyncReadExt::read_buf(&mut socket, &mut request)
                    .await
                    .unwrap();
                assert_ne!(read, 0, "client closed before sending its headers");
            }
            tokio::time::sleep(delay).await;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.write_all(body).await.unwrap();
        });
        format!("http://{addr}")
    }

    async fn completion_server() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let body = br#"{"choices":[{"message":{"content":"ok"}}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.write_all(body).await.unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
        });
        format!("http://{addr}")
    }

    async fn counted_server(streaming: bool) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let server_calls = calls.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                server_calls.fetch_add(1, Ordering::SeqCst);
                let mut request = vec![0; 8192];
                if tokio::io::AsyncReadExt::read(&mut socket, &mut request)
                    .await
                    .is_err()
                {
                    continue;
                }
                let body = if streaming {
                    b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n\
                      data: [DONE]\n\n"
                        .as_slice()
                } else {
                    br#"{"choices":[{"message":{"content":"ok"}}]}"#.as_slice()
                };
                let content_type = if streaming {
                    "text/event-stream"
                } else {
                    "application/json"
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                if tokio::io::AsyncWriteExt::write_all(&mut socket, response.as_bytes())
                    .await
                    .is_ok()
                    && let Err(error) = tokio::io::AsyncWriteExt::write_all(&mut socket, body).await
                {
                    tracing::debug!(%error, "fixture response write failed");
                }
            }
        });
        (format!("http://{addr}"), calls)
    }

    async fn status_server(status: u16, body: &'static [u8]) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let response = format!(
                "HTTP/1.1 {status} Test\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.write_all(body).await.unwrap();
        });
        format!("http://{addr}")
    }

    async fn oversized_anthropic_receipt_server() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let body = format!(
                r#"{{"id":"msg_1","type":"message","role":"assistant","content":[{{"type":"text","text":"ok"}}],"model":"m","stop_reason":"end_turn","usage":{{"input_tokens":{},"cache_read_input_tokens":2,"output_tokens":1}}}}"#,
                u64::MAX
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.write_all(body.as_bytes()).await.unwrap();
        });
        format!("http://{addr}")
    }

    async fn buffered_idle_server(delay: Duration) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\n\r\n5\r\n{\"x\":\r\n").await.unwrap();
            tokio::time::sleep(delay).await;
        });
        format!("http://{addr}")
    }

    async fn buffered_trickle_server(interval: Duration) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\n\r\n").await.unwrap();
            loop {
                tokio::time::sleep(interval).await;
                if socket.write_all(b"1\r\n \r\n").await.is_err() {
                    break;
                }
            }
        });
        format!("http://{addr}")
    }

    async fn trickling_error_body_server(interval: Duration) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.write_all(b"HTTP/1.1 429 Too Many Requests\r\ncontent-type: application/json\r\nretry-after: 30\r\ntransfer-encoding: chunked\r\n\r\n1\r\nx\r\n").await.unwrap();
            loop {
                tokio::time::sleep(interval).await;
                if socket.write_all(b"1\r\nx\r\n").await.is_err() {
                    break;
                }
            }
        });
        format!("http://{addr}")
    }

    /// Answers one request with a 429 carrying a relative `Retry-After`, but
    /// only after `delay`, so the attempt outlasts the hint it returns.
    async fn slow_rate_limited_server(delay: Duration, retry_after: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            tokio::time::sleep(delay).await;
            let body = br#"{"error":{"message":"rate limited","type":"rate_limit_error"}}"#;
            let response = format!(
                "HTTP/1.1 429 Too Many Requests\r\ncontent-type: application/json\r\nretry-after: {retry_after}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.write_all(body).await.unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
        });
        format!("http://{addr}")
    }

    fn lane(name: &str, key_id: &str, pool: Option<Arc<CredPool>>) -> Backend {
        Backend {
            name: name.into(),
            key_id: key_id.into(),
            base_url: "http://x".into(),
            api_version: String::new(),
            model: "m".into(),
            api_key: "k".into(),
            wire: crate::model::Wire::OpenAi,
            context_limit: 0,
            defaults: serde_json::Map::new(),
            rate: RatePolicy {
                rpm: 60.0,
                burst: 5.0,
            },
            inflight_cap: 0,
            pool,
        }
    }

    fn lane_model(name: &str, model: &str) -> Backend {
        let mut b = lane(name, "", None);
        b.model = model.into();
        b
    }

    fn route_with(priority: Vec<Backend>, strategy: RoutingStrategy) -> Route {
        Route {
            name: "standard".into(),
            priority,
            strategy,
            order_pool: (strategy == RoutingStrategy::LoadBalanced)
                .then(|| Arc::new(CredPool::new(KeyStrategy::RoundRobin, vec![]))),
            last_resort: false,
        }
    }

    fn prices() -> PriceTable {
        let mut t = PriceTable::new();
        t.add_subscription("codex");
        t.add_cost_bearing("openrouter");
        t.set_price(
            "openrouter:pro",
            thegn_core::proxy::cost::PricePoint {
                input_usd_per_mtok: 1.0,
                output_usd_per_mtok: 1.0,
            },
        );
        t
    }

    fn state_with_routes(routes: Vec<Route>, usage_aware: bool) -> SharedState {
        let config = ProxyConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            routes,
            relay: crate::relay::RelayConfig::default(),
            aliases: Default::default(),
            last_resort: false,
            usage_aware,
            auto_tiers: Vec::new(),
            price_table: prices(),
            budget: crate::model::BudgetSettings::default(),
        };
        let db = Arc::new(Mutex::new(Db::open_memory().unwrap()));
        crate::state::AppState::new(config, db, 0)
    }

    #[test]
    fn attempt_lanes_returns_references_to_configured_backends() {
        let route = route_with(
            vec![lane_model("openrouter", "pro"), lane_model("codex", "gpt")],
            RoutingStrategy::CostAware,
        );
        let state = state_with_routes(vec![route], false);
        let route = &state.config.routes[0];
        let lanes = attempt_lanes(&state, route, &Identity::global(), false);
        assert_eq!(lanes.len(), 2);
        assert!(std::ptr::eq(lanes[0], &route.priority[1]));
        assert!(std::ptr::eq(lanes[1], &route.priority[0]));
    }

    #[test]
    fn attempt_lanes_usage_aware_survivors_refer_to_configured_backends() {
        let route = route_with(
            vec![
                lane("alpha", "", None),
                lane("beta", "", None),
                lane("gamma", "", None),
            ],
            RoutingStrategy::Sequential,
        );
        let state = state_with_routes(vec![route], true);
        state.set_usage_snapshot(
            [
                ("alpha".to_string(), 95.0),
                ("beta".to_string(), 10.0),
                ("gamma".to_string(), 80.0),
            ]
            .into_iter()
            .collect(),
        );
        let route = &state.config.routes[0];

        let lanes = attempt_lanes(&state, route, &Identity::global(), false);
        assert_eq!(lanes.len(), 2);
        assert!(std::ptr::eq(lanes[0], &route.priority[1]));
        assert!(std::ptr::eq(lanes[1], &route.priority[2]));

        let mut identity = Identity::global();
        identity.upstream = Some("gamma".to_string());
        let lanes = attempt_lanes(&state, route, &identity, false);
        assert_eq!(lanes.len(), 2);
        assert!(std::ptr::eq(lanes[0], &route.priority[2]));
        assert!(std::ptr::eq(lanes[1], &route.priority[1]));
    }

    #[test]
    fn sequential_keeps_natural_order() {
        let route = route_with(
            vec![lane("a", "", None), lane("b", "", None)],
            RoutingStrategy::Sequential,
        );
        assert_eq!(ordered_priority(&route, 0, &prices(), false), vec![0, 1]);
    }

    #[test]
    fn cost_aware_orders_cheapest_first() {
        // openrouter:pro is paid; codex is subscription ($0) → tried first.
        let route = route_with(
            vec![lane_model("openrouter", "pro"), lane_model("codex", "gpt")],
            RoutingStrategy::CostAware,
        );
        assert_eq!(ordered_priority(&route, 0, &prices(), false), vec![1, 0]);
    }

    #[test]
    fn cost_aware_orders_unpriced_lane_last() {
        let route = route_with(
            vec![
                lane_model("groq", "x"),
                lane_model("openrouter", "pro"),
                lane_model("codex", "gpt"),
            ],
            RoutingStrategy::CostAware,
        );
        assert_eq!(ordered_priority(&route, 0, &prices(), false), vec![2, 1, 0]);
    }

    #[test]
    fn cost_order_prices_each_slot_once_and_is_stable() {
        // THE-3865: the cost must be computed once per slot, not twice per
        // comparison. Enough slots that a comparator-side lookup would be
        // called far more than `n` times.
        let costs = [3.0, 0.0, 2.0, 0.0, 5.0, 1.0, 2.0, 4.0, 0.0, 1.0, 3.0, 2.0];
        let mut calls = vec![0usize; costs.len()];
        let order = order_by_cost(costs.len(), |i| {
            calls[i] += 1;
            costs[i]
        });
        assert_eq!(calls, vec![1; costs.len()]);
        // Cheapest first; equal costs keep natural order.
        assert_eq!(order, vec![1, 3, 8, 5, 9, 2, 6, 11, 0, 10, 7, 4]);
        assert!(order_by_cost(0, |_| unreachable!()).is_empty());
    }

    #[test]
    fn force_cost_overrides_sequential() {
        let route = route_with(
            vec![lane_model("openrouter", "pro"), lane_model("codex", "gpt")],
            RoutingStrategy::Sequential,
        );
        // Sequential normally keeps [0,1]; forced cost puts the free lane first.
        assert_eq!(ordered_priority(&route, 0, &prices(), false), vec![0, 1]);
        assert_eq!(ordered_priority(&route, 0, &prices(), true), vec![1, 0]);
    }

    #[test]
    fn pool_group_round_robins() {
        let pool = Arc::new(CredPool::new(KeyStrategy::RoundRobin, vec![]));
        let route = route_with(
            vec![
                lane("p", "#0", Some(pool.clone())),
                lane("p", "#1", Some(pool.clone())),
            ],
            RoutingStrategy::Sequential,
        );
        assert_eq!(ordered_priority(&route, 0, &prices(), false), vec![0, 1]);
        assert_eq!(ordered_priority(&route, 0, &prices(), false), vec![1, 0]);
    }

    #[test]
    fn last_resort_unions_and_dedups() {
        let cfg = ProxyConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            routes: vec![
                route_with(vec![lane("a", "", None)], RoutingStrategy::Sequential),
                Route {
                    name: "fast".into(),
                    priority: vec![lane("b", "", None), lane("a", "", None)],
                    strategy: RoutingStrategy::Sequential,
                    order_pool: None,
                    last_resort: false,
                },
                Route {
                    name: "free".into(),
                    priority: vec![lane("c", "", None), lane("b", "", None)],
                    strategy: RoutingStrategy::Sequential,
                    order_pool: None,
                    last_resort: false,
                },
            ],
            relay: crate::relay::RelayConfig::default(),
            aliases: Default::default(),
            last_resort: true,
            usage_aware: false,
            auto_tiers: Vec::new(),
            price_table: prices(),
            budget: crate::model::BudgetSettings::default(),
        };
        let tried: HashSet<String> = ["a".to_string()].into();
        let lanes = last_resort_lanes(&cfg, "standard", &tried);
        let names: Vec<&str> = lanes.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(names, vec!["b", "c"]);
        assert!(std::ptr::eq(lanes[0], &cfg.routes[1].priority[0]));
        assert!(std::ptr::eq(lanes[1], &cfg.routes[2].priority[0]));
    }

    #[tokio::test]
    async fn route_last_resort_only_borrows_other_routes_when_this_route_enables_it() {
        for (route_last_resort, expected_status) in [(true, 200), (false, 503)] {
            let primary_url = status_server(500, b"fail").await;
            let mut primary = lane("primary", "", None);
            primary.base_url = primary_url;
            let mut standard = route_with(vec![primary], RoutingStrategy::Sequential);
            standard.last_resort = route_last_resort;

            let fallback_url = completion_server().await;
            let mut fallback = lane("fallback", "", None);
            fallback.base_url = fallback_url;
            let fallback_ident = fallback.identity();
            let free = Route {
                name: "free".into(),
                priority: vec![fallback],
                strategy: RoutingStrategy::Sequential,
                order_pool: None,
                last_resort: false,
            };
            let config = ProxyConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                routes: vec![standard.clone(), free],
                relay: crate::relay::RelayConfig::default(),
                aliases: Default::default(),
                last_resort: false,
                usage_aware: false,
                auto_tiers: Vec::new(),
                price_table: prices(),
                budget: crate::model::BudgetSettings::default(),
            };
            let db = Arc::new(Mutex::new(Db::open_memory().unwrap()));
            let state = crate::state::AppState::with_deadlines(
                config,
                db,
                0,
                crate::state::UpstreamDeadlines::default(),
            );

            let result = route_nonstreaming(
                &state,
                &Identity::global(),
                "openai",
                &standard,
                br#"{"model":"m","messages":[]}"#,
                false,
            )
            .await;
            assert_eq!(result.status, expected_status);
            if expected_status == 200 {
                assert_eq!(result.served_by, fallback_ident);
            }
        }
    }

    #[tokio::test]
    async fn per_route_last_resort_does_not_enable_fallback_for_other_routes() {
        use thegn_core::config_model_proxy::{
            ModelProviderKind, ModelProxyConfig, ProviderEntry, RouteBackend, RouteEntry,
        };

        let healthy_url = completion_server().await;
        let broken = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let broken_addr = broken.local_addr().unwrap();
        drop(broken);
        let raw = ModelProxyConfig {
            enabled: true,
            providers: vec![
                ProviderEntry {
                    name: "healthy".into(),
                    kind: ModelProviderKind::Openai,
                    base_url: healthy_url,
                    subscription: true,
                    ..Default::default()
                },
                ProviderEntry {
                    name: "broken".into(),
                    kind: ModelProviderKind::Openai,
                    base_url: format!("http://{broken_addr}"),
                    subscription: true,
                    ..Default::default()
                },
            ],
            routes: vec![
                RouteEntry {
                    name: "primary".into(),
                    last_resort: true,
                    backends: vec![RouteBackend {
                        provider: "healthy".into(),
                        model: "m".into(),
                    }],
                    ..Default::default()
                },
                RouteEntry {
                    name: "other".into(),
                    backends: vec![RouteBackend {
                        provider: "broken".into(),
                        model: "m".into(),
                    }],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let config = crate::config::build(&raw).unwrap();
        assert!(!config.last_resort);
        let other = config
            .routes
            .iter()
            .find(|route| route.name == "other")
            .unwrap()
            .clone();
        let state = crate::state::AppState::new(
            config,
            Arc::new(Mutex::new(Db::open_memory().unwrap())),
            0,
        );

        let result = route_nonstreaming(
            &state,
            &Identity::global(),
            "openai",
            &other,
            br#"{"model":"m","messages":[]}"#,
            false,
        )
        .await;

        assert_eq!(result.served_by, "none");
        assert_eq!(result.status, 503);
    }

    #[test]
    fn apply_transforms_requests_usage_on_streaming_bodies() {
        let backend = lane("openai", "", None);
        let streaming = br#"{"model":"client","stream":true,"messages":[]}"#;
        let parsed: Value = serde_json::from_slice(streaming).unwrap();
        let transformed = apply_transforms(&backend, parsed, streaming);
        let sent: Value = serde_json::from_slice(&transformed).unwrap();
        assert_eq!(sent["stream_options"]["include_usage"], Value::Bool(true));

        let buffered = br#"{"model":"client","stream":false,"messages":[]}"#;
        let parsed: Value = serde_json::from_slice(buffered).unwrap();
        let transformed = apply_transforms(&backend, parsed, buffered);
        let sent: Value = serde_json::from_slice(&transformed).unwrap();
        assert!(sent.get("stream_options").is_none());
    }

    fn transformed_body(backend: &Backend, raw: &str) -> Value {
        let parsed: Value = serde_json::from_str(raw).unwrap();
        let out = apply_transforms(backend, parsed, raw.as_bytes());
        serde_json::from_slice(&out).unwrap()
    }

    #[test]
    fn apply_transforms_keeps_caller_max_tokens() {
        let backend = lane("openai", "", None);
        let sent = transformed_body(&backend, r#"{"model":"c","max_tokens":10,"messages":[]}"#);
        assert_eq!(sent["max_tokens"], serde_json::json!(10));
        let sent = transformed_body(&backend, r#"{"model":"c","messages":[]}"#);
        assert!(sent.get("max_tokens").is_none());
    }

    #[test]
    fn apply_transforms_injects_opted_in_floor() {
        let mut backend = lane("openai", "", None);
        backend
            .defaults
            .insert("max_tokens".into(), serde_json::json!(32768));
        let sent = transformed_body(&backend, r#"{"model":"c","messages":[]}"#);
        assert_eq!(sent["max_tokens"], serde_json::json!(32768));
        let sent = transformed_body(&backend, r#"{"model":"c","max_completion_tokens":100}"#);
        assert_eq!(sent["max_completion_tokens"], serde_json::json!(100));
        assert!(sent.get("max_tokens").is_none());
    }

    #[test]
    fn parse_usage_reads_cache_tokens() {
        let u = parse_usage(
            br#"{"usage":{"prompt_tokens":10,"completion_tokens":5,"cache_read_tokens":40}}"#,
        );
        assert_eq!(u.prompt_tokens, 10);
        assert_eq!(u.cache_read_tokens, 40);
    }

    #[tokio::test]
    async fn skipped_only_route_does_not_parse_request_body() {
        let mut backend = lane("only", "", None);
        backend.inflight_cap = 1;
        let ident = backend.identity();
        let route = route_with(vec![backend], RoutingStrategy::Sequential);
        let state = proxy_state(crate::relay::RelayConfig::default());
        let _held = state.inflight.try_acquire(&ident, 1).unwrap();
        super::test_probe::take_request_parses();

        let result = route_nonstreaming(
            &state,
            &Identity::global(),
            "openai",
            &route,
            br#"{"model":"m","messages":[]}"#,
            false,
        )
        .await;

        assert_eq!(result.served_by, "none");
        assert_eq!(super::test_probe::take_request_parses(), 0);
    }

    #[tokio::test]
    async fn route_streaming_failure_writes_an_all_failed_audit_row() {
        let mut backend = lane("only", "", None);
        backend.inflight_cap = 1;
        let ident = backend.identity();
        let route = streaming_route(backend);
        let state = proxy_state(crate::relay::RelayConfig::default());
        let _held = state.inflight.try_acquire(&ident, 1).unwrap();
        let outcome = route_streaming(
            state.clone(),
            Identity::global(),
            Surface::Anthropic,
            &route,
            "m",
            br#"{"model":"m","stream":true}"#,
            false,
        )
        .await;
        assert!(matches!(outcome, StreamOutcome::Failed(_)));
        let rows = state
            .db
            .lock()
            .unwrap()
            .model_proxy_requests_since(0, 10)
            .unwrap();
        assert_eq!(rows.len(), 1, "one audit row per failed streaming request");
        assert_eq!(rows[0].outcome, "all_failed");
        assert_eq!(rows[0].protocol, "anthropic");
    }

    #[tokio::test]
    async fn buffered_anthropic_304_falls_through_before_auditing_success() {
        let bad_url = status_server(304, b"").await;
        let mut bad_backend = lane("anthropic-empty", "", None);
        bad_backend.wire = crate::model::Wire::Anthropic;
        bad_backend.base_url = bad_url;
        let mut good_backend = lane("openai-good", "", None);
        good_backend.base_url = mock_stream_server(Duration::ZERO, true).await;
        let route = route_with(vec![bad_backend, good_backend], RoutingStrategy::Sequential);
        let state = proxy_state(crate::relay::RelayConfig::default());

        let outcome = route_streaming(
            state.clone(),
            Identity::global(),
            Surface::OpenAi,
            &route,
            "m",
            br#"{"model":"m","stream":true}"#,
            false,
        )
        .await;

        let StreamOutcome::Body(body) = outcome else {
            panic!("the second lane should produce a usable stream");
        };
        let chunks = body.into_data_stream().collect::<Vec<_>>().await;
        assert!(!chunks.is_empty());
        let rows = state
            .db
            .lock()
            .unwrap()
            .model_proxy_requests_since(0, 10)
            .unwrap();
        assert_eq!(
            rows.len(),
            1,
            "one audit row per successful streaming request"
        );
        assert_eq!(rows[0].outcome, "ok_stream");
        assert_eq!(rows[0].backend, "openai-good");
    }

    #[tokio::test]
    async fn committed_stream_upstream_drop_audits_stream_truncated() {
        let mut backend = lane("dropper", "", None);
        backend.base_url = drop_after_event_stream_server().await;
        let ident = backend.identity();
        let route = streaming_route(backend);
        let state = proxy_state(crate::relay::RelayConfig::default());

        let outcome = route_streaming(
            state.clone(),
            Identity::global(),
            Surface::Anthropic,
            &route,
            "m",
            br#"{"model":"m","stream":true}"#,
            false,
        )
        .await;
        let StreamOutcome::Body(body) = outcome else {
            panic!("the upstream should commit a usable stream");
        };
        let chunks = body.into_data_stream().collect::<Vec<_>>().await;
        let output = chunks
            .into_iter()
            .map(|chunk| chunk.unwrap())
            .collect::<Vec<_>>();
        let output_bytes = output
            .iter()
            .flat_map(|chunk| chunk.iter().copied())
            .collect::<Vec<_>>();
        let output = String::from_utf8_lossy(&output_bytes);
        assert!(output.contains("event: error"));

        let rows = state
            .db
            .lock()
            .unwrap()
            .model_proxy_requests_since(0, 10)
            .unwrap();
        assert_eq!(rows[0].outcome, "stream_truncated");
        assert_eq!(rows[0].error_code.as_deref(), Some("upstream_error"));
        let status = state.health.status(now_ms());
        assert!(status.iter().any(|(key, reason, _, _)| {
            key == &format!("{ident}:m") && reason == "stream truncated after commit"
        }));
    }

    #[tokio::test]
    async fn streaming_counts_one_backend_attempt_per_lane_outcome() {
        let mut buffered_soft = lane("anthropic-empty", "", None);
        buffered_soft.wire = crate::model::Wire::Anthropic;
        buffered_soft.base_url = status_server(304, b"").await;
        let mut stream_soft = lane("openai-500", "", None);
        stream_soft.base_url = status_server(500, b"").await;
        let mut good = lane("openai-good", "", None);
        good.base_url = mock_stream_server(Duration::ZERO, true).await;
        let idents = [
            buffered_soft.identity(),
            stream_soft.identity(),
            good.identity(),
        ];
        let route = route_with(
            vec![buffered_soft, stream_soft, good],
            RoutingStrategy::Sequential,
        );
        let state = proxy_state(crate::relay::RelayConfig::default());

        let outcome = route_streaming(
            state.clone(),
            Identity::global(),
            Surface::OpenAi,
            &route,
            "m",
            br#"{"model":"m","stream":true}"#,
            false,
        )
        .await;
        let StreamOutcome::Body(body) = outcome else {
            panic!("the last lane should produce a usable stream");
        };
        let chunks = body.into_data_stream().collect::<Vec<_>>().await;
        assert!(!chunks.is_empty());

        let rendered = state.metrics.render();
        for (ident, outcome) in [
            (&idents[0], "soft_fail"),
            (&idents[1], "exhausted"),
            (&idents[2], "ok"),
        ] {
            let line = format!(
                "model_proxy_backend_attempts_total{{backend=\"{ident}\",outcome=\"{outcome}\"}} 1"
            );
            assert!(rendered.contains(&line), "missing {line} in:\n{rendered}");
        }
        assert_eq!(
            rendered
                .lines()
                .filter(|l| l.starts_with("model_proxy_backend_attempts_total{"))
                .count(),
            3,
            "exactly one attempt per tried lane:\n{rendered}"
        );
        assert!(rendered.contains(&format!(
            "backend=\"{}\",outcome=\"ok_stream\"}} 1",
            idents[2]
        )));
    }

    #[tokio::test]
    async fn buffered_anthropic_stream_success_counts_ok_attempt_and_ok_stream_request() {
        let mut backend = lane("anthropic", "", None);
        backend.wire = crate::model::Wire::Anthropic;
        backend.base_url = oversized_anthropic_receipt_server().await;
        let ident = backend.identity();
        let route = streaming_route(backend);
        let state = proxy_state(crate::relay::RelayConfig::default());

        let outcome = route_streaming(
            state.clone(),
            Identity::global(),
            Surface::Anthropic,
            &route,
            "m",
            br#"{"model":"m","stream":true}"#,
            false,
        )
        .await;
        assert!(matches!(outcome, StreamOutcome::Body(_)));

        let rendered = state.metrics.render();
        assert!(
            rendered.contains(&format!(
                "model_proxy_backend_attempts_total{{backend=\"{ident}\",outcome=\"ok\"}} 1"
            )),
            "{rendered}"
        );
        let requests: Vec<&str> = rendered
            .lines()
            .filter(|l| l.starts_with("model_proxy_requests_total{"))
            .collect();
        assert_eq!(
            requests,
            vec![format!(
                "model_proxy_requests_total{{route=\"{}\",backend=\"{ident}\",outcome=\"ok_stream\"}} 1",
                route.name
            )],
            "{rendered}"
        );
    }

    const BAD_TOOL: &[u8] = br#"{"error":{"message":"bad tool","type":"invalid_request_error"}}"#;

    /// A sequential route over one lane per canned `(status, body)` answer.
    async fn answering_route(answers: &[(u16, &'static [u8])]) -> Route {
        let mut lanes = Vec::new();
        for (i, (status, body)) in answers.iter().enumerate() {
            let mut backend = lane(&format!("lane-{i}"), "", None);
            backend.base_url = status_server(*status, body).await;
            lanes.push(backend);
        }
        route_with(lanes, RoutingStrategy::Sequential)
    }

    /// Routes one buffered request, returning the result, its JSON body, and the
    /// single audit row it wrote.
    async fn route_buffered(
        state: &SharedState,
        route: &Route,
    ) -> (RouteResult, Value, ModelProxyRequestRow) {
        let result = route_nonstreaming(
            state,
            &Identity::global(),
            "openai",
            route,
            br#"{"model":"m","messages":[]}"#,
            false,
        )
        .await;
        let body = serde_json::from_slice(&result.body).unwrap();
        let mut rows = state
            .db
            .lock()
            .unwrap()
            .model_proxy_requests_since(0, 10)
            .unwrap();
        assert_eq!(rows.len(), 1, "one audit row per failed request");
        (result, body, rows.remove(0))
    }

    #[tokio::test]
    async fn two_soft_400_lanes_pass_the_upstream_400_through() {
        let route = answering_route(&[(400, BAD_TOOL), (400, BAD_TOOL)]).await;
        let state = proxy_state(crate::relay::RelayConfig::default());

        let (result, body, row) = route_buffered(&state, &route).await;

        assert_eq!(result.status, 400);
        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.contains("bad tool"), "{message}");
        assert_eq!(result.failure.unwrap().retry_after_secs, None);
        assert_eq!(row.outcome, "all_failed");
        assert_eq!(row.error_code.as_deref(), Some("soft_fail"));
        assert!(!format!("{row:?}").contains("bad tool"));
    }

    #[tokio::test]
    async fn two_429_lanes_give_503_with_lanes_and_retry_after() {
        let route = answering_route(&[(429, b""), (429, b"")]).await;
        let state = proxy_state(crate::relay::RelayConfig::default());

        let (result, body, row) = route_buffered(&state, &route).await;

        assert_eq!(result.status, 503);
        assert_eq!(body["error"]["type"], "all_backends_failed");
        assert_eq!(
            body["error"]["lanes"],
            serde_json::json!([
                {"lane": "lane-0:m", "status": 429, "reason": "exhausted"},
                {"lane": "lane-1:m", "status": 429, "reason": "exhausted"},
            ])
        );
        assert!(result.failure.unwrap().retry_after_secs.is_some());
        assert_eq!(row.error_code.as_deref(), Some("exhausted"));
    }

    #[tokio::test]
    async fn mixed_400_and_500_gives_503_without_upstream_message() {
        let route = answering_route(&[(400, BAD_TOOL), (500, BAD_TOOL)]).await;
        let state = proxy_state(crate::relay::RelayConfig::default());

        let (result, body, _) = route_buffered(&state, &route).await;

        assert_eq!(result.status, 503);
        assert_eq!(body["error"]["lanes"].as_array().unwrap().len(), 2);
        assert!(!body.to_string().contains("bad tool"), "{body}");
    }

    #[tokio::test]
    async fn stream_two_soft_400_lanes_pass_status_through() {
        let route = answering_route(&[(400, BAD_TOOL), (400, BAD_TOOL)]).await;
        let state = proxy_state(crate::relay::RelayConfig::default());

        let outcome = route_streaming(
            state.clone(),
            Identity::global(),
            Surface::OpenAi,
            &route,
            "m",
            br#"{"model":"m","stream":true}"#,
            false,
        )
        .await;

        let StreamOutcome::Failed(f) = outcome else {
            panic!("both lanes reject the request");
        };
        assert_eq!(f.status, 400);
        assert!(f.message.contains("bad tool"), "{}", f.message);
        assert_eq!(f.lanes.len(), 2);
    }

    #[test]
    fn summary_takes_earliest_probe_and_dominant_reason() {
        let state = proxy_state(crate::relay::RelayConfig::default());
        let (a, b, c) = (
            lane("a", "", None),
            lane("b", "", None),
            lane("c", "", None),
        );
        state
            .health
            .mark_exhausted("a", "m", "429", Some(61_000), 0);
        state.health.mark_exhausted("b", "m", "429", Some(3_500), 0);

        let f = summarize_failure(
            &state,
            vec![
                LaneAttempt::no_response(&c, "network_error"),
                LaneAttempt::exhausted(&a, 429, "exhausted"),
                LaneAttempt::no_response(&b, "skipped_exhausted"),
            ],
            1_000,
        );
        assert_eq!(f.retry_after_secs, Some(3), "2.5s to the earliest probe");
        assert_eq!(
            f.error_code, "network_error",
            "a tie keeps the first reason"
        );

        // A skipped lane never saw the request, so the 400 is not unanimous.
        // Any cooled lane sets the retry hint, whatever this attempt's reason.
        let uncooled = proxy_state(crate::relay::RelayConfig::default());
        for (state, retry_after) in [(&state, Some(3)), (&uncooled, None)] {
            let f = summarize_failure(
                state,
                vec![
                    LaneAttempt::soft(&c, 400, "soft_fail", Some("bad tool".into())),
                    LaneAttempt::no_response(&a, "loadshed"),
                    LaneAttempt::no_response(&b, "loadshed"),
                ],
                1_000,
            );
            assert_eq!((f.status, f.retry_after_secs), (503, retry_after));
            assert_eq!(f.error_code, "loadshed");
        }

        let f = summarize_failure(&state, Vec::new(), 1_000);
        assert_eq!((f.status, f.error_code.as_str()), (503, "no_lanes"));
    }

    #[test]
    fn soft_message_is_4xx_only_redacted_and_truncated() {
        assert_eq!(soft_message(304, BAD_TOOL, ""), None);
        assert_eq!(soft_message(400, b"<html>", ""), None);
        let long = format!(r#"{{"error":"{}"}}"#, "é".repeat(MAX_UPSTREAM_MESSAGE + 50));
        let message = soft_message(400, long.as_bytes(), "").unwrap();
        assert_eq!(message.chars().count(), MAX_UPSTREAM_MESSAGE);
        let echoed = br#"{"error":"rejected header authorization: bearer abc123secret"}"#;
        let message = soft_message(400, echoed, "").unwrap();
        assert!(!message.contains("abc123secret"), "{message}");
        assert_eq!(soft_message(400, echoed, "ABC123SECRET"), None);
    }

    #[tokio::test]
    async fn configured_credential_echo_is_not_returned_to_client() {
        let echoed = br#"{"error":{"message":"credential rejected: synthetic-lane-secret"}}"#;
        let mut backend = lane("credential-lane", "", None);
        backend.api_key = "synthetic-lane-secret".into();
        backend.base_url = status_server(400, echoed).await;
        let route = route_with(vec![backend], RoutingStrategy::Sequential);
        let state = proxy_state(crate::relay::RelayConfig::default());

        let (result, body, _) = route_buffered(&state, &route).await;

        assert_eq!(result.status, 400);
        assert_eq!(body["error"]["message"], "upstream returned HTTP 400");
        assert!(!body.to_string().contains("synthetic-lane-secret"));

        let mut backend = lane("stream-credential-lane", "", None);
        backend.api_key = "synthetic-lane-secret".into();
        backend.base_url = status_server(400, echoed).await;
        let route = streaming_route(backend);
        let outcome = route_streaming(
            proxy_state(crate::relay::RelayConfig::default()),
            Identity::global(),
            Surface::OpenAi,
            &route,
            "m",
            br#"{"model":"m","stream":true}"#,
            false,
        )
        .await;
        let StreamOutcome::Failed(failure) = outcome else {
            panic!("upstream 400 should fail the stream request");
        };
        assert_eq!(failure.status, 400);
        assert!(!failure.message.contains("synthetic-lane-secret"));
    }

    #[tokio::test]
    async fn empty_live_stream_preserves_status_reason_and_retry_on_both_surfaces() {
        for surface in [Surface::OpenAi, Surface::Anthropic] {
            let route = answering_route(&[(200, b"")]).await;
            let state = proxy_state(crate::relay::RelayConfig::default());
            let outcome = route_streaming(
                state,
                Identity::global(),
                surface,
                &route,
                "m",
                br#"{"model":"m","stream":true}"#,
                false,
            )
            .await;
            let StreamOutcome::Failed(failure) = outcome else {
                panic!("empty stream must fall through");
            };
            assert_eq!(failure.lanes[0].status, Some(200));
            assert_eq!(failure.lanes[0].reason, "empty");
            assert_eq!(failure.retry_after_secs, Some(1));
        }
    }

    #[test]
    fn same_backend_models_have_distinct_lane_summaries_and_health_lookup() {
        let state = proxy_state(crate::relay::RelayConfig::default());
        let mut first = lane("shared", "", None);
        first.model = "model-a".into();
        let mut second = first.clone();
        second.model = "model-b".into();
        state
            .health
            .mark_exhausted("shared", "model-a", "429", Some(2_000), 0);
        state
            .health
            .mark_exhausted("shared", "model-b", "429", Some(4_000), 0);

        let failure = summarize_failure(
            &state,
            vec![
                LaneAttempt::exhausted(&first, 429, "exhausted"),
                LaneAttempt::exhausted(&second, 429, "exhausted"),
            ],
            0,
        );

        assert_ne!(failure.lanes[0].lane, failure.lanes[1].lane);
        assert_eq!(failure.retry_after_secs, Some(2));
    }

    #[tokio::test]
    async fn buffered_anthropic_304_writes_one_terminal_failure_audit_row() {
        let mut backend = lane("anthropic-empty", "", None);
        backend.wire = crate::model::Wire::Anthropic;
        backend.base_url = status_server(304, b"").await;
        let route = streaming_route(backend);
        let state = proxy_state(crate::relay::RelayConfig::default());

        let outcome = route_streaming(
            state.clone(),
            Identity::global(),
            Surface::OpenAi,
            &route,
            "m",
            br#"{"model":"m","stream":true}"#,
            false,
        )
        .await;

        assert!(matches!(outcome, StreamOutcome::Failed(_)));
        let rows = state
            .db
            .lock()
            .unwrap()
            .model_proxy_requests_since(0, 10)
            .unwrap();
        assert_eq!(rows.len(), 1, "one audit row per failed streaming request");
        assert_eq!(rows[0].outcome, "all_failed");
    }

    #[tokio::test]
    async fn oversized_anthropic_receipt_is_saturated_through_proxy_accounting() {
        let mut backend = lane("anthropic", "", None);
        backend.wire = crate::model::Wire::Anthropic;
        backend.base_url = oversized_anthropic_receipt_server().await;
        let route = route_with(vec![backend], RoutingStrategy::Sequential);
        let state = proxy_state(crate::relay::RelayConfig::default());

        let result = route_nonstreaming(
            &state,
            &Identity::global(),
            "openai",
            &route,
            br#"{"model":"m","messages":[]}"#,
            false,
        )
        .await;

        assert_eq!(result.status, 200);
        let client: Value = serde_json::from_slice(&result.body).unwrap();
        assert_eq!(client["usage"]["prompt_tokens"], Value::from(u64::MAX));
        assert_eq!(client["usage"]["completion_tokens"], 1);
        assert_eq!(client["usage"]["total_tokens"], Value::from(u64::MAX));

        let db = state.db.lock().unwrap();
        let rows = db.model_proxy_requests_since(0, 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].input_tokens, i64::MAX);
        assert_eq!(rows[0].output_tokens, 1);
        assert_eq!(rows[0].cache_read_tokens, 2);
        let spend = db.model_proxy_budget_state("global").unwrap().unwrap();
        assert_eq!(spend.spent_tokens, i64::MAX);
    }

    #[tokio::test]
    async fn route_streaming_rejects_a_saturated_sole_backend() {
        let mut backend = lane("only", "", None);
        backend.inflight_cap = 1;
        let ident = backend.identity();
        let rate = backend.rate;
        let route = streaming_route(backend);
        let state = proxy_state(crate::relay::RelayConfig::default());
        let held = state.inflight.try_acquire(&ident, 1).unwrap();

        let outcome = route_streaming(
            state.clone(),
            Identity::global(),
            Surface::OpenAi,
            &route,
            "m",
            br#"{"model":"m","stream":true}"#,
            false,
        )
        .await;

        assert!(matches!(outcome, StreamOutcome::Failed(_)));
        assert_eq!(state.inflight.get(&ident), 1);
        assert!(state.limiter.try_acquire(&ident, rate, Instant::now()));
        drop(held);
        assert_eq!(state.inflight.get(&ident), 0);
    }

    #[tokio::test]
    async fn dropped_stream_body_releases_backend_inflight_permit() {
        let url = trickling_stream_server(Duration::from_millis(20)).await;
        let mut backend = lane("stream", "", None);
        backend.base_url = url;
        backend.inflight_cap = 1;
        let ident = backend.identity();
        let route = streaming_route(backend);
        let state = proxy_state(crate::relay::RelayConfig {
            first_byte: Duration::from_millis(500),
            idle: Duration::from_secs(2),
            heartbeat: Duration::from_millis(100),
        });

        let StreamOutcome::Body(body) = route_streaming(
            state.clone(),
            Identity::global(),
            Surface::OpenAi,
            &route,
            "m",
            br#"{"model":"m","stream":true}"#,
            false,
        )
        .await
        else {
            panic!("mock upstream should commit a streamed body");
        };
        assert_eq!(state.inflight.get(&ident), 1);
        drop(body);
        assert_eq!(state.inflight.get(&ident), 0);
    }

    #[tokio::test]
    async fn committed_stream_total_deadline_ends_body_and_releases_permit() {
        let url = trickling_stream_server(Duration::from_millis(20)).await;
        let mut backend = lane("stream-total", "", None);
        backend.base_url = url;
        backend.inflight_cap = 1;
        let ident = backend.identity();
        let route = streaming_route(backend);
        let state = proxy_state_with_deadlines(
            crate::relay::RelayConfig {
                first_byte: Duration::from_millis(400),
                idle: Duration::from_secs(2),
                heartbeat: Duration::from_millis(20),
            },
            crate::state::UpstreamDeadlines {
                stream_total: Duration::from_millis(100),
                ..Default::default()
            },
        );
        let StreamOutcome::Body(body) = route_streaming(
            state.clone(),
            Identity::global(),
            Surface::OpenAi,
            &route,
            "m",
            br#"{"model":"m","stream":true}"#,
            false,
        )
        .await
        else {
            panic!("mock stream should commit")
        };
        let chunks = tokio::time::timeout(Duration::from_millis(500), async {
            body.into_data_stream().collect::<Vec<_>>().await
        })
        .await
        .unwrap();
        assert!(!chunks.is_empty());
        assert_eq!(state.inflight.get(&ident), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn rate_wait_longer_than_stream_first_byte_budget_is_skipped() {
        let mut backend = lane("rate-wait", "", None);
        backend.rate = RatePolicy {
            rpm: 60.0,
            burst: 1.0,
        };
        let ident = backend.identity();
        let route = streaming_route(backend.clone());
        let state = proxy_state(crate::relay::RelayConfig {
            first_byte: Duration::from_millis(20),
            idle: Duration::from_secs(1),
            heartbeat: Duration::from_millis(10),
        });
        assert!(
            state
                .limiter
                .try_acquire(&ident, backend.rate, Instant::now())
        );
        let start = tokio::time::Instant::now();
        let outcome = route_streaming(
            state.clone(),
            Identity::global(),
            Surface::OpenAi,
            &route,
            "m",
            br#"{"model":"m","stream":true}"#,
            false,
        )
        .await;
        assert!(matches!(outcome, StreamOutcome::Failed(_)));
        assert!(start.elapsed() < Duration::from_millis(500));
        assert!(
            state
                .metrics
                .render()
                .contains("reason=\"rate_wait_exceeds_deadline\"")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn anthropic_stream_rate_wait_uses_buffered_total_budget() {
        let mut backend = lane("anthropic-rate-wait", "", None);
        backend.wire = crate::model::Wire::Anthropic;
        backend.rate = RatePolicy {
            rpm: 1.0,
            burst: 1.0,
        };
        backend.base_url = completion_server().await;
        let ident = backend.identity();
        let route = streaming_route(backend.clone());
        let state = proxy_state(crate::relay::RelayConfig {
            first_byte: Duration::from_secs(45),
            idle: Duration::from_secs(120),
            heartbeat: Duration::from_secs(10),
        });
        assert!(
            state
                .limiter
                .try_acquire(&ident, backend.rate, Instant::now())
        );
        let started = tokio::time::Instant::now();

        let outcome = route_streaming(
            state.clone(),
            Identity::global(),
            Surface::OpenAi,
            &route,
            "m",
            br#"{"model":"m","stream":true}"#,
            false,
        )
        .await;

        let metrics = state.metrics.render();
        assert!(matches!(outcome, StreamOutcome::Body(_)), "{metrics}");
        assert!(started.elapsed() >= Duration::from_secs(60));
        assert!(!metrics.contains("rate_wait_exceeds_deadline"), "{metrics}");
    }

    #[tokio::test]
    async fn cancelling_during_bounded_rate_wait_releases_inflight_permit() {
        let mut backend = lane("rate-wait-cancel", "", None);
        backend.rate = RatePolicy {
            rpm: 60.0,
            burst: 1.0,
        };
        let ident = backend.identity();
        let route = streaming_route(backend.clone());
        let state = proxy_state(crate::relay::RelayConfig {
            first_byte: Duration::from_secs(2),
            idle: Duration::from_secs(1),
            heartbeat: Duration::from_millis(10),
        });
        assert!(
            state
                .limiter
                .try_acquire(&ident, backend.rate, Instant::now())
        );
        let mut future = Box::pin(route_streaming(
            state.clone(),
            Identity::global(),
            Surface::OpenAi,
            &route,
            "m",
            br#"{"model":"m","stream":true}"#,
            false,
        ));
        tokio::select! {
            _ = &mut future => panic!("rate wait should still be pending"),
            _ = tokio::time::sleep(Duration::from_millis(30)) => {}
        }
        assert_eq!(state.inflight.get(&ident), 1);
        drop(future);
        assert_eq!(state.inflight.get(&ident), 0);
    }

    #[tokio::test]
    async fn stream_without_headers_falls_through_within_first_byte_budget() {
        let budget = Duration::from_millis(60);
        let url = stalled_header_server(Duration::from_millis(200)).await;
        let mut backend = lane("stalled", "", None);
        backend.base_url = url;
        let route = streaming_route(backend);
        let state = proxy_state(crate::relay::RelayConfig {
            first_byte: budget,
            idle: Duration::from_millis(100),
            heartbeat: Duration::from_millis(10),
        });
        let started = tokio::time::Instant::now();

        let outcome = route_streaming(
            state.clone(),
            Identity::global(),
            Surface::OpenAi,
            &route,
            "m",
            br#"{"model":"m","stream":true}"#,
            false,
        )
        .await;

        assert!(matches!(outcome, StreamOutcome::Failed(_)));
        assert!(started.elapsed() < Duration::from_millis(120));
        assert!(
            state
                .metrics
                .render()
                .contains("reason=\"first_byte_timeout\"")
        );
    }

    #[tokio::test]
    async fn stream_open_and_peek_share_first_byte_budget() {
        let budget = Duration::from_millis(120);
        let url = mock_stream_server(Duration::from_millis(80), false).await;
        let mut backend = lane("stalled", "", None);
        backend.base_url = url;
        let route = streaming_route(backend);
        let state = proxy_state(crate::relay::RelayConfig {
            first_byte: budget,
            idle: Duration::from_millis(100),
            heartbeat: Duration::from_millis(10),
        });
        let started = tokio::time::Instant::now();

        let outcome = route_streaming(
            state,
            Identity::global(),
            Surface::OpenAi,
            &route,
            "m",
            br#"{"model":"m","stream":true}"#,
            false,
        )
        .await;

        assert!(matches!(outcome, StreamOutcome::Failed(_)));
        assert!(started.elapsed() < Duration::from_millis(180));
    }

    #[tokio::test(start_paused = true)]
    async fn nonstreaming_completion_slower_than_first_byte_budget_is_served() {
        let mut slow = lane("slow", "", None);
        slow.base_url = delayed_completion_server(
            Duration::from_secs(60),
            br#"{"choices":[{"message":{"content":"ok"}}]}"#,
        )
        .await;
        let route = route_with(vec![slow.clone()], RoutingStrategy::Sequential);
        let state = proxy_state(crate::relay::RelayConfig {
            first_byte: Duration::from_secs(45),
            idle: Duration::from_secs(120),
            heartbeat: Duration::from_secs(10),
        });
        let started = tokio::time::Instant::now();

        let result = route_nonstreaming(
            &state,
            &Identity::global(),
            "openai",
            &route,
            br#"{"model":"m","messages":[]}"#,
            false,
        )
        .await;

        let metrics = state.metrics.render();
        assert_eq!(result.served_by, slow.identity(), "{metrics}");
        assert!(started.elapsed() >= Duration::from_secs(60));
        assert!(!metrics.contains("first_byte_timeout"), "{metrics}");
        assert!(!metrics.contains("total_timeout"), "{metrics}");
    }

    #[tokio::test(start_paused = true)]
    async fn anthropic_stream_slower_than_first_byte_budget_is_served() {
        let mut slow = lane("anthropic-slow", "", None);
        slow.wire = crate::model::Wire::Anthropic;
        slow.base_url = delayed_completion_server(
            Duration::from_secs(60),
            br#"{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"text","text":"ok"}],"model":"m","stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#,
        )
        .await;
        let ident = slow.identity();
        let route = streaming_route(slow);
        let state = proxy_state(crate::relay::RelayConfig {
            first_byte: Duration::from_secs(45),
            idle: Duration::from_secs(120),
            heartbeat: Duration::from_secs(10),
        });
        let started = tokio::time::Instant::now();

        let outcome = route_streaming(
            state.clone(),
            Identity::global(),
            Surface::OpenAi,
            &route,
            "m",
            br#"{"model":"m","stream":true}"#,
            false,
        )
        .await;

        let metrics = state.metrics.render();
        assert!(matches!(outcome, StreamOutcome::Body(_)), "{metrics}");
        assert!(started.elapsed() >= Duration::from_secs(60));
        assert!(
            metrics.contains(&format!(
                "model_proxy_backend_attempts_total{{backend=\"{ident}\",outcome=\"ok\"}} 1"
            )),
            "{metrics}"
        );
    }

    #[tokio::test]
    async fn buffered_total_deadline_falls_through_and_releases_permit() {
        let stalled_url = stalled_header_server(Duration::from_millis(500)).await;
        let success_url = completion_server().await;
        let mut stalled = lane("stalled", "", None);
        stalled.base_url = stalled_url;
        stalled.inflight_cap = 1;
        stalled.rate = RatePolicy {
            rpm: 60.0,
            burst: 1.0,
        };
        let stalled_rate = stalled.rate;
        let stalled_identity = stalled.identity();
        let mut success = lane("success", "", None);
        success.base_url = success_url;
        let route = route_with(vec![stalled, success.clone()], RoutingStrategy::Sequential);
        let state = proxy_state_with_deadlines(
            crate::relay::RelayConfig::default(),
            crate::state::UpstreamDeadlines {
                connect: Duration::from_secs(1),
                buffered_total: Duration::from_millis(60),
                ..Default::default()
            },
        );
        let started = tokio::time::Instant::now();

        let result = route_nonstreaming(
            &state,
            &Identity::global(),
            "openai",
            &route,
            br#"{"model":"m","messages":[]}"#,
            false,
        )
        .await;

        assert_eq!(result.served_by, success.identity());
        assert!(started.elapsed() < Duration::from_millis(300));
        assert_eq!(state.inflight.get(&stalled_identity), 0);
        assert!(
            !state
                .limiter
                .try_acquire(&stalled_identity, stalled_rate, Instant::now()),
            "a dispatched attempt keeps its rate token when it times out"
        );
        assert!(state.metrics.render().contains("reason=\"total_timeout\""));
    }

    #[tokio::test]
    async fn buffered_connect_deadline_falls_through() {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(1).unwrap();
        let addr = listener.local_addr().unwrap();
        let std_listener = listener.into_std().unwrap();
        let mut queued_connections = Vec::new();
        for _ in 0..8 {
            match std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(100)) {
                Ok(connection) => queued_connections.push(connection),
                Err(_) => break,
            }
        }

        let success_url = completion_server().await;
        let mut stalled = lane("connect-stalled", "", None);
        stalled.base_url = format!("http://{addr}");
        stalled.rate = RatePolicy {
            rpm: 60.0,
            burst: 1.0,
        };
        let stalled_rate = stalled.rate;
        let stalled_identity = stalled.identity();
        let mut success = lane("success", "", None);
        success.base_url = success_url;
        let route = route_with(vec![stalled, success.clone()], RoutingStrategy::Sequential);
        let state = proxy_state_with_deadlines(
            crate::relay::RelayConfig::default(),
            crate::state::UpstreamDeadlines {
                connect: Duration::from_millis(50),
                buffered_total: Duration::from_secs(5),
                ..Default::default()
            },
        );
        let started = tokio::time::Instant::now();

        let result = route_nonstreaming(
            &state,
            &Identity::global(),
            "openai",
            &route,
            br#"{"model":"m","messages":[]}"#,
            false,
        )
        .await;

        assert_eq!(result.served_by, success.identity());
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(
            state
                .metrics
                .render()
                .contains("reason=\"connect_timeout\"")
        );
        assert!(
            state
                .limiter
                .try_acquire(&stalled_identity, stalled_rate, Instant::now())
        );
        drop(std_listener);
        drop(queued_connections);
    }

    #[tokio::test]
    async fn buffered_idle_deadline_falls_through() {
        let mut idle = lane("idle", "", None);
        idle.base_url = buffered_idle_server(Duration::from_secs(1)).await;
        let idle_id = idle.identity();
        let mut fallback = lane("idle-fallback", "", None);
        fallback.base_url = completion_server().await;
        let state = proxy_state(crate::relay::RelayConfig {
            first_byte: Duration::from_millis(300),
            idle: Duration::from_millis(50),
            heartbeat: Duration::from_millis(10),
        });
        let route = route_with(vec![idle, fallback.clone()], RoutingStrategy::Sequential);
        let result = route_nonstreaming(
            &state,
            &Identity::global(),
            "openai",
            &route,
            br#"{"model":"m","messages":[]}"#,
            false,
        )
        .await;
        assert_eq!(result.served_by, fallback.identity());
        assert_eq!(state.inflight.get(&idle_id), 0);
        assert!(state.metrics.render().contains("reason=\"idle_timeout\""));
    }

    #[tokio::test]
    async fn context_limits_skip_small_lane_for_buffered_and_streaming_requests() {
        use std::sync::atomic::Ordering;

        let (small_url, small_calls) = counted_server(false).await;
        let (large_url, large_calls) = counted_server(false).await;
        let mut small = lane("small", "", None);
        small.base_url = small_url;
        small.context_limit = 5;
        let mut large = lane("large", "", None);
        large.base_url = large_url;
        large.context_limit = 20;
        let route = route_with(
            vec![small.clone(), large.clone()],
            RoutingStrategy::Sequential,
        );
        let state = proxy_state(crate::relay::RelayConfig::default());
        let body = br#"{"model":"m","messages":[{"content":"long enough request"}]}"#;

        let result =
            route_nonstreaming(&state, &Identity::global(), "openai", &route, body, false).await;

        assert_eq!(result.served_by, large.identity());
        assert_eq!(small_calls.load(Ordering::SeqCst), 0);
        assert_eq!(large_calls.load(Ordering::SeqCst), 1);

        let (small_stream_url, small_stream_calls) = counted_server(true).await;
        let (large_stream_url, large_stream_calls) = counted_server(true).await;
        small.base_url = small_stream_url;
        large.base_url = large_stream_url;
        let stream_route = route_with(
            vec![small.clone(), large.clone()],
            RoutingStrategy::Sequential,
        );
        let outcome = route_streaming(
            state.clone(),
            Identity::global(),
            Surface::OpenAi,
            &stream_route,
            "m",
            br#"{"model":"m","messages":[{"content":"long enough request"}],"stream":true}"#,
            false,
        )
        .await;

        assert!(matches!(outcome, StreamOutcome::Body(_)));
        assert_eq!(small_stream_calls.load(Ordering::SeqCst), 0);
        assert_eq!(large_stream_calls.load(Ordering::SeqCst), 1);

        let (fits_url, fits_calls) = counted_server(false).await;
        let mut fits = lane("fits", "", None);
        fits.base_url = fits_url;
        fits.context_limit = 100;
        let mut later = lane("later", "", None);
        let (later_url, later_calls) = counted_server(false).await;
        later.base_url = later_url;
        later.context_limit = 200;
        let fits_route = route_with(vec![fits.clone(), later], RoutingStrategy::Sequential);
        let fits_result = route_nonstreaming(
            &state,
            &Identity::global(),
            "openai",
            &fits_route,
            br#"{"model":"m","messages":[]}"#,
            false,
        )
        .await;
        assert_eq!(fits_result.served_by, fits.identity());
        assert_eq!(fits_calls.load(Ordering::SeqCst), 1);
        assert_eq!(later_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn buffered_total_deadline_stops_a_trickling_body() {
        let mut trickle = lane("trickle", "", None);
        trickle.base_url = buffered_trickle_server(Duration::from_millis(20)).await;
        let trickle_id = trickle.identity();
        let mut fallback = lane("trickle-fallback", "", None);
        fallback.base_url = completion_server().await;
        let route = route_with(vec![trickle, fallback.clone()], RoutingStrategy::Sequential);
        let state = proxy_state_with_deadlines(
            crate::relay::RelayConfig {
                first_byte: Duration::from_millis(300),
                idle: Duration::from_millis(200),
                heartbeat: Duration::from_millis(10),
            },
            crate::state::UpstreamDeadlines {
                buffered_total: Duration::from_millis(100),
                ..Default::default()
            },
        );
        let result = route_nonstreaming(
            &state,
            &Identity::global(),
            "openai",
            &route,
            br#"{"model":"m","messages":[]}"#,
            false,
        )
        .await;
        assert_eq!(result.served_by, fallback.identity());
        assert_eq!(state.inflight.get(&trickle_id), 0);
        assert!(state.metrics.render().contains("reason=\"total_timeout\""));
    }

    #[tokio::test]
    async fn stream_error_body_idle_timeout_falls_through() {
        let mut backend = lane("error-body", "", None);
        backend.base_url = trickling_error_body_server(Duration::from_millis(25)).await;
        let ident = backend.identity();
        let model = backend.model.clone();
        let route = streaming_route(backend);
        let state = proxy_state(crate::relay::RelayConfig {
            first_byte: Duration::from_millis(300),
            idle: Duration::from_millis(50),
            heartbeat: Duration::from_millis(10),
        });
        let start = tokio::time::Instant::now();
        let outcome = tokio::time::timeout(
            Duration::from_millis(300),
            route_streaming(
                state.clone(),
                Identity::global(),
                Surface::OpenAi,
                &route,
                "m",
                br#"{"model":"m","stream":true}"#,
                false,
            ),
        )
        .await
        .expect("the total error-body read deadline should fall through");
        assert!(matches!(outcome, StreamOutcome::Failed(_)));
        assert!(start.elapsed() < Duration::from_millis(300));
        let rendered = state.metrics.render();
        assert!(rendered.contains("reason=\"idle_timeout\""));
        assert!(state.health.is_exhausted(&ident, &model, now_ms()));
        // One attempt, one fall-through: the read failure is not counted
        // again as `exhausted`/`soft_fail`.
        let fallthroughs: Vec<&str> = rendered
            .lines()
            .filter(|line| line.starts_with("model_proxy_fallthroughs_total{"))
            .collect();
        assert_eq!(fallthroughs.len(), 1, "{fallthroughs:?}");
        assert!(fallthroughs[0].ends_with(" 1"), "{fallthroughs:?}");
    }

    // A relative `Retry-After` counts from when the 429 arrives. The upstream
    // answers after 600ms with `Retry-After: 0.4`; measured from attempt
    // start the cooldown would already be over when the attempt ends.
    const SLOW_429_DELAY: Duration = Duration::from_millis(600);
    const SLOW_429_RETRY_AFTER: &str = "0.4";

    #[tokio::test]
    async fn slow_buffered_429_cooldown_counts_from_response() {
        let mut backend = lane("slow-429", "", None);
        backend.base_url = slow_rate_limited_server(SLOW_429_DELAY, SLOW_429_RETRY_AFTER).await;
        let ident = backend.identity();
        let model = backend.model.clone();
        let route = streaming_route(backend);
        let state = proxy_state(crate::relay::RelayConfig::default());
        let result = route_nonstreaming(
            &state,
            &Identity::global(),
            "openai",
            &route,
            br#"{"model":"m","messages":[]}"#,
            false,
        )
        .await;
        assert_eq!(result.status, 503);
        assert!(
            state.health.is_exhausted(&ident, &model, now_ms()),
            "Retry-After must be measured from the response, not attempt start"
        );
    }

    #[tokio::test]
    async fn slow_stream_429_cooldown_counts_from_response() {
        let mut backend = lane("slow-429-stream", "", None);
        backend.base_url = slow_rate_limited_server(SLOW_429_DELAY, SLOW_429_RETRY_AFTER).await;
        let ident = backend.identity();
        let model = backend.model.clone();
        let route = streaming_route(backend);
        let state = proxy_state(crate::relay::RelayConfig::default());
        let outcome = route_streaming(
            state.clone(),
            Identity::global(),
            Surface::OpenAi,
            &route,
            "m",
            br#"{"model":"m","stream":true}"#,
            false,
        )
        .await;
        assert!(matches!(outcome, StreamOutcome::Failed(_)));
        assert!(
            state.health.is_exhausted(&ident, &model, now_ms()),
            "Retry-After must be measured from the response, not attempt start"
        );
    }

    #[tokio::test]
    async fn slow_anthropic_stream_429_cooldown_counts_from_response() {
        let mut backend = lane("slow-429-anthropic", "", None);
        backend.wire = crate::model::Wire::Anthropic;
        backend.base_url = slow_rate_limited_server(SLOW_429_DELAY, SLOW_429_RETRY_AFTER).await;
        let ident = backend.identity();
        let model = backend.model.clone();
        let route = streaming_route(backend);
        let state = proxy_state(crate::relay::RelayConfig::default());
        let outcome = route_streaming(
            state.clone(),
            Identity::global(),
            Surface::OpenAi,
            &route,
            "m",
            br#"{"model":"m","stream":true}"#,
            false,
        )
        .await;
        assert!(matches!(outcome, StreamOutcome::Failed(_)));
        assert!(
            state.health.is_exhausted(&ident, &model, now_ms()),
            "Retry-After must be measured from the response, not attempt start"
        );
    }

    #[tokio::test]
    async fn anthropic_stream_fallback_obeys_buffered_total_deadline() {
        let mut backend = lane("anthropic-stalled", "", None);
        backend.wire = crate::model::Wire::Anthropic;
        backend.base_url = stalled_header_server(Duration::from_secs(1)).await;
        let route = streaming_route(backend);
        let state = proxy_state_with_deadlines(
            crate::relay::RelayConfig {
                first_byte: Duration::from_secs(45),
                idle: Duration::from_millis(200),
                heartbeat: Duration::from_millis(10),
            },
            crate::state::UpstreamDeadlines {
                buffered_total: Duration::from_millis(50),
                ..Default::default()
            },
        );
        let start = tokio::time::Instant::now();
        let outcome = route_streaming(
            state.clone(),
            Identity::global(),
            Surface::OpenAi,
            &route,
            "m",
            br#"{"model":"m","stream":true}"#,
            false,
        )
        .await;
        assert!(matches!(outcome, StreamOutcome::Failed(_)));
        assert!(start.elapsed() < Duration::from_millis(250));
        assert!(state.metrics.render().contains("reason=\"total_timeout\""));
    }

    #[tokio::test]
    async fn connect_failure_refunds_rate_token_and_cancellation_releases_permit() {
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        drop(socket);
        let mut backend = lane("refundable", "", None);
        backend.base_url = format!("http://{addr}");
        backend.rate = RatePolicy {
            rpm: 60.0,
            burst: 1.0,
        };
        let ident = backend.identity();
        let route = route_with(vec![backend.clone()], RoutingStrategy::Sequential);
        let state = proxy_state(crate::relay::RelayConfig::default());
        let _response = route_nonstreaming(
            &state,
            &Identity::global(),
            "openai",
            &route,
            br#"{"model":"m","messages":[]}"#,
            false,
        )
        .await;
        assert!(
            state
                .limiter
                .try_acquire(&ident, backend.rate, Instant::now())
        );

        let url = stalled_header_server(Duration::from_secs(1)).await;
        let mut stalled = lane("cancel", "", None);
        stalled.base_url = url;
        let cancel_id = stalled.identity();
        let route = route_with(vec![stalled], RoutingStrategy::Sequential);
        let global = Identity::global();
        let mut future = Box::pin(route_nonstreaming(
            &state,
            &global,
            "openai",
            &route,
            br#"{"model":"m","messages":[]}"#,
            false,
        ));
        tokio::select! {
            _ = &mut future => panic!("stalled upstream unexpectedly completed"),
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
        drop(future);
        assert_eq!(state.inflight.get(&cancel_id), 0);
    }

    #[test]
    fn a_connect_failure_without_a_token_does_not_refund_one() {
        let mut backend = lane("unfunded", "", None);
        backend.rate = RatePolicy {
            rpm: 60.0,
            burst: 1.0,
        };
        let ident = backend.identity();
        let state = proxy_state(crate::relay::RelayConfig::default());
        assert!(
            state
                .limiter
                .try_acquire(&ident, backend.rate, Instant::now())
        );

        refund_connect_failure(&state, &ident, true, false);

        assert!(
            !state
                .limiter
                .try_acquire(&ident, backend.rate, Instant::now())
        );
    }
}
