//! A minimal **MCP-over-HTTP client** — thegn's first (the rest of the codebase
//! only *serves* MCP or passes declared servers to the agent; this connects
//! *out* to a remote MCP server and calls its tools). Purpose-built for
//! [machine0](https://docs.machine0.io)'s remote MCP endpoint
//! (`https://app.machine0.io/mcp`, auth via an `x-api-key` header), but the
//! transport is generic JSON-RPC 2.0 `tools/list` and `tools/call`.
//!
//! The endpoint is a **Streamable-HTTP** MCP server: a `POST` may answer with a
//! single `application/json` body *or* a one-shot `text/event-stream` (SSE)
//! frame carrying the same JSON-RPC response. machine0's server is documented as
//! *stateless* JSON-over-HTTP, so the `initialize` handshake is best-effort: we
//! run it once (capturing any `Mcp-Session-Id`) but never let its absence block a
//! `tools/call`. A transport failure does not spend the one-shot, and a 404 to a
//! request that carried a session id (an expired session on a stateful server)
//! clears it and re-runs the handshake before one retry of an idempotent tool.
//!
//! Request/response shaping lives in **pure** functions (`tools_call_body`,
//! `parse_rpc_body`, `sse_data_events`, `unwrap_tool_result`) so the wire format is unit-tested
//! without a live endpoint; the async methods are thin reqwest wrappers.

use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use thegn_core::mcp::protocol::JsonRpcResponse;

use crate::provider::{CONTROL_TIMEOUT, transient_status};

#[derive(Debug)]
pub(super) struct DefiniteRefusal {
    message: String,
    /// The refusal is a non-success HTTP status from the MCP transport itself.
    transport: bool,
}

impl DefiniteRefusal {
    pub(super) fn new(message: String) -> Self {
        Self {
            message,
            transport: false,
        }
    }

    fn transport(message: String) -> Self {
        Self {
            message,
            transport: true,
        }
    }
}

impl std::fmt::Display for DefiniteRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for DefiniteRefusal {}

/// A non-refusal (5xx, 408, 429) HTTP status from the MCP transport.
#[derive(Debug)]
struct TransportStatus(String);

impl std::fmt::Display for TransportStatus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for TransportStatus {}

#[derive(Debug)]
struct JsonRpcError(String);

impl std::fmt::Display for JsonRpcError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for JsonRpcError {}

pub(super) fn is_definite_refusal(error: &anyhow::Error) -> bool {
    error.downcast_ref::<DefiniteRefusal>().is_some()
}

/// Whether the error came from a machine0 business refusal inside a successful
/// MCP tool response. JSON-RPC and transport errors are deliberately excluded.
pub(super) fn is_vm_absence(error: &anyhow::Error) -> bool {
    let Some(refusal) = error.downcast_ref::<DefiniteRefusal>() else {
        return false;
    };
    if refusal.transport {
        return false;
    }
    let Some((_, payload)) = refusal.message.split_once(": ") else {
        return false;
    };
    let payload = payload.to_ascii_lowercase();
    let names_vm =
        payload.contains("vm") || payload.contains("machine") || payload.contains("instance");
    let indicates_absence = payload.contains("not found")
        || payload.contains("does not exist")
        || payload.contains("no such")
        || payload.contains("no machine")
        || payload.contains("unknown machine");
    let indicates_method_error =
        payload.contains("method not found") || payload.contains("no such method");
    names_vm && indicates_absence && !indicates_method_error
}

fn definite_refusal_status(status: reqwest::StatusCode) -> bool {
    status.is_client_error()
        && status != reqwest::StatusCode::REQUEST_TIMEOUT
        && status != reqwest::StatusCode::TOO_MANY_REQUESTS
}

/// Whether a reqwest transport error is worth retrying. Broader than the shared
/// `provider::transient_err`: it also covers a generic "error sending request"
/// (`is_request`) — the failure mode when a **pooled keep-alive socket** to the
/// MCP endpoint's edge (Cloudflare/Railway) is reset between calls. We pair this
/// with a no-keep-alive client (below) so such a send is safe to re-dial.
fn retryable_err(e: &reqwest::Error) -> bool {
    e.is_timeout() || e.is_connect() || e.is_request()
}

/// A dedicated HTTP client for the MCP endpoint that **disables keep-alive
/// pooling** (`pool_max_idle_per_host(0)`), so every call dials a fresh
/// connection instead of risking a reused-but-reset socket — the observed
/// "error sending request" mid-poll. Its calls share the provider control gate
/// and it refuses redirects so the `x-api-key` is never replayed elsewhere.
fn mcp_http_client() -> reqwest::Client {
    crate::reqwest_client_builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(CONTROL_TIMEOUT)
        .pool_max_idle_per_host(0)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("machine0 MCP HTTP client policy must be supported")
}

/// Whether a tool is safe to **retry after an ambiguous transport failure**
/// (timeout / connection reset / 5xx) — i.e. re-issuing it cannot mint a second
/// resource or otherwise double-apply. Reads (`*_list`, `*_get*`) and idempotent
/// upserts are retryable; **create** verbs are NOT: a `vm_create` /
/// `image_create` / `ssh_key_create*` whose request was accepted server-side but
/// whose *response* was lost at the edge would, on retry, either mint a duplicate
/// billing resource or fail the whole call with a spurious name-conflict while
/// the first resource silently exists. We conservatively treat any `*_create*`
/// as non-idempotent and everything else as retryable. Pure.
fn is_idempotent_tool(name: &str) -> bool {
    !name.to_ascii_lowercase().contains("create")
}

/// The protocol version we advertise in `initialize` (and echo on later calls
/// via the `MCP-Protocol-Version` header). A recent spec revision; the server
/// negotiates down if it wants an older one.
const PROTOCOL_VERSION: &str = "2025-06-18";

/// machine0's default remote MCP endpoint (empty config ⇒ this).
pub const DEFAULT_ENDPOINT: &str = "https://app.machine0.io/mcp";

/// Control-plane retry budget for the idempotent JSON-RPC calls (mirrors the
/// provider create/list policy): a transient 5xx/429/408 or a request timeout
/// can clear on a retry; other 4xx are terminal.
const ATTEMPTS: u32 = 3;
const BACKOFF: std::time::Duration = std::time::Duration::from_millis(500);
const MAX_TOOLS_LIST_PAGES: usize = 10;

/// A JSON-RPC MCP client over HTTP. Owns its reqwest client; cheap to clone the
/// endpoint/key but the `session`/`id` state is per-instance.
pub struct Mcp0Client {
    http: reqwest::Client,
    endpoint: String,
    api_key: String,
    /// Streamable-HTTP session id captured from `initialize` (if the server is
    /// stateful). `None` for a stateless server — tool calls still work.
    session: tokio::sync::Mutex<Option<String>>,
    /// Whether the one-shot `initialize` handshake has been attempted.
    initialized: tokio::sync::Mutex<bool>,
    /// Monotonic JSON-RPC request id.
    next_id: AtomicU64,
}

impl Mcp0Client {
    /// `endpoint` empty ⇒ [`DEFAULT_ENDPOINT`]; `api_key` is the resolved
    /// `x-api-key` (never logged / never on an argv).
    pub fn new(endpoint: &str, api_key: &str) -> Self {
        let ep = endpoint.trim().trim_end_matches('/');
        Mcp0Client {
            http: mcp_http_client(),
            endpoint: if ep.is_empty() {
                DEFAULT_ENDPOINT.to_string()
            } else {
                ep.to_string()
            },
            api_key: api_key.to_string(),
            session: tokio::sync::Mutex::new(None),
            initialized: tokio::sync::Mutex::new(false),
            next_id: AtomicU64::new(1),
        }
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Best-effort, once: run the MCP `initialize` handshake so a *stateful*
    /// server hands us a session id (captured for later calls) and then send the
    /// `notifications/initialized` acknowledgement. A stateless server (machine0)
    /// may 4xx or omit the session — we swallow that and proceed; the point is to
    /// never *block* a tool call on the handshake.
    async fn ensure_initialized(&self, priority: bool) -> Option<String> {
        let mut done = self.initialized.lock().await;
        if *done {
            return self.session.lock().await.clone();
        }
        let Ok(authority) = crate::provider::authority_key(&self.endpoint) else {
            return None;
        };
        let init_permit = if priority {
            crate::provider::CONTROL_GATE
                .acquire_priority(&authority)
                .await
        } else {
            crate::provider::CONTROL_GATE.acquire(&authority).await
        };
        let Ok(_permit) = init_permit else {
            return None;
        };
        let body = json!({
            "jsonrpc": "2.0",
            "id": self.id(),
            "method": "initialize",
            "params": {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "thegn", "version": env!("CARGO_PKG_VERSION") },
            },
        });
        let resp = self
            .http
            .post(&self.endpoint)
            .header("x-api-key", &self.api_key)
            .header("MCP-Protocol-Version", PROTOCOL_VERSION)
            .header(
                reqwest::header::ACCEPT,
                "application/json, text/event-stream",
            )
            .timeout(CONTROL_TIMEOUT)
            .json(&body)
            .send()
            .await;
        if let Ok(r) = resp {
            // Any HTTP answer (even a stateless server's 4xx) settles the
            // handshake; a transport failure leaves it for the next call.
            *done = true;
            if let Some(sid) = r
                .headers()
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
            {
                *self.session.lock().await = Some(sid);
            }
            // Snapshot the session while the handshake state lock is still held,
            // so a concurrent expiry reset cannot expose an intermediate None.
            let sid = self.session.lock().await.clone();
            // Acknowledge — again best-effort (a stateless server ignores it).
            let mut req = self
                .http
                .post(&self.endpoint)
                .header("x-api-key", &self.api_key)
                .header("MCP-Protocol-Version", PROTOCOL_VERSION)
                .header(
                    reqwest::header::ACCEPT,
                    "application/json, text/event-stream",
                )
                .timeout(CONTROL_TIMEOUT)
                .json(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
            if let Some(s) = &sid {
                req = req.header("Mcp-Session-Id", s);
            }
            let _ = req.send().await; // best-effort: fire-and-forget notification; no response expected
            sid
        } else {
            None
        }
    }

    /// Forget an expired session so the next `ensure_initialized` call
    /// re-runs the handshake. Only clears when the stored session is still the
    /// `stale` one: a concurrent call that already re-handshook keeps its fresh
    /// session.
    async fn reset_session(&self, stale: &str) {
        let mut done = self.initialized.lock().await;
        let mut session = self.session.lock().await;
        if session.as_deref() == Some(stale) {
            *session = None;
            *done = false;
        }
    }

    /// Call an MCP tool by name and return its **unwrapped** result value
    /// (`structuredContent` when present, else the parsed text content). Errors
    /// on a JSON-RPC error, an `isError` tool result, or a non-success HTTP
    /// status after the retry budget. Each attempt shares the provider control
    /// gate with the other provider control-plane requests.
    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value> {
        self.call_tool_with_options(name, arguments, false, None)
            .await
    }

    /// List MCP tool names, following pagination up to a fixed page bound.
    /// This is a read, so transient transport failures may be retried.
    pub async fn list_tools(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors = std::collections::HashSet::new();
        for _ in 0..MAX_TOOLS_LIST_PAGES {
            let (page_names, next_cursor) = self.list_tools_page(cursor.as_deref()).await?;
            names.extend(page_names);
            let Some(next_cursor) = next_cursor.filter(|cursor| !cursor.is_empty()) else {
                return Ok(names);
            };
            anyhow::ensure!(
                seen_cursors.insert(next_cursor.clone()),
                "machine0 mcp tools/list: server repeated a pagination cursor"
            );
            cursor = Some(next_cursor);
        }
        anyhow::bail!("machine0 mcp tools/list: exceeded the {MAX_TOOLS_LIST_PAGES}-page limit")
    }

    async fn list_tools_page(&self, cursor: Option<&str>) -> Result<(Vec<String>, Option<String>)> {
        let mut session = self.ensure_initialized(false).await;
        let authority = crate::provider::authority_key(&self.endpoint)
            .context("machine0 mcp tools/list: endpoint")?;
        let mut attempt = 0;
        let mut session_refreshed = false;
        let mut last = String::new();
        while attempt < ATTEMPTS {
            let this_attempt = attempt;
            attempt += 1;
            let permit = crate::provider::CONTROL_GATE
                .acquire(&authority)
                .await
                .context("machine0 mcp tools/list")?;
            let request_id = self.id();
            let mut params = serde_json::Map::new();
            if let Some(cursor) = cursor {
                params.insert("cursor".to_string(), Value::String(cursor.to_string()));
            }
            let body = json!({
                "jsonrpc": "2.0",
                "id": request_id,
                "method": "tools/list",
                "params": params,
            });
            let mut req = self
                .http
                .post(&self.endpoint)
                .header("x-api-key", &self.api_key)
                .header("MCP-Protocol-Version", PROTOCOL_VERSION)
                .header(
                    reqwest::header::ACCEPT,
                    "application/json, text/event-stream",
                )
                .timeout(CONTROL_TIMEOUT)
                .json(&body);
            if let Some(session_id) = &session {
                req = req.header("Mcp-Session-Id", session_id);
            }
            match req.send().await {
                Ok(resp) => {
                    let status = resp.status();
                    let content_type = resp
                        .headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    if !status.is_success() {
                        if status == reqwest::StatusCode::UNAUTHORIZED {
                            return Err(crate::provider::lifecycle_status_error(
                                "machine0",
                                "mcp tools/list",
                                status,
                            ));
                        }
                        if status == reqwest::StatusCode::NOT_FOUND
                            && let Some(stale) = session.as_deref()
                        {
                            self.reset_session(stale).await;
                            if !session_refreshed {
                                drop(resp);
                                drop(permit);
                                session_refreshed = true;
                                session = self.ensure_initialized(false).await;
                                attempt = this_attempt;
                                continue;
                            }
                        }
                        drop(resp);
                        last = format!("machine0 mcp tools/list: HTTP {status}");
                        if transient_status(status) && this_attempt + 1 < ATTEMPTS {
                            drop(permit);
                            tokio::time::sleep(BACKOFF).await;
                            continue;
                        }
                        if definite_refusal_status(status) {
                            return Err(DefiniteRefusal::transport(last).into());
                        }
                        return Err(TransportStatus(last).into());
                    }
                    let text = crate::provider::response_text(resp, "machine0", "mcp tools/list")
                        .await
                        .context("machine0 mcp tools/list: read response")?;
                    let rpc = parse_rpc_body(&content_type, &text, request_id)
                        .context("machine0 mcp tools/list: decode response")?;
                    if rpc.error.is_some() {
                        return Err(JsonRpcError(
                            "machine0 mcp tools/list: server returned a JSON-RPC error".to_string(),
                        )
                        .into());
                    }
                    let result = rpc.result.ok_or_else(|| {
                        anyhow!("machine0 mcp tools/list: response had no result")
                    })?;
                    let tools = result
                        .get("tools")
                        .and_then(Value::as_array)
                        .ok_or_else(|| {
                            anyhow!("machine0 mcp tools/list: result had no tools array")
                        })?;
                    let names = tools
                        .iter()
                        .filter_map(|tool| tool.get("name").and_then(Value::as_str))
                        .map(str::to_string)
                        .collect();
                    let next_cursor = result
                        .get("nextCursor")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    return Ok((names, next_cursor));
                }
                Err(error) => {
                    let should_retry = retryable_err(&error) && this_attempt + 1 < ATTEMPTS;
                    last = format!(
                        "machine0 mcp tools/list: {}",
                        crate::provider::redacted_transport_error(
                            "machine0",
                            "mcp tools/list",
                            &error
                        )
                    );
                    if should_retry {
                        drop(permit);
                        tokio::time::sleep(BACKOFF).await;
                        continue;
                    }
                    return Err(anyhow!(last));
                }
            }
        }
        Err(anyhow!(last))
    }

    /// Call a tool with a caller-owned JSON-RPC id. Machine0 create intents
    /// persist this id before the request, so the request can be correlated
    /// with its durable operation generation after an interrupted response.
    pub(crate) async fn call_tool_with_request_id(
        &self,
        name: &str,
        arguments: Value,
        request_id: u64,
    ) -> Result<Value> {
        self.call_tool_with_options(name, arguments, false, Some(request_id))
            .await
    }

    pub(crate) async fn call_tool_priority(&self, name: &str, arguments: Value) -> Result<Value> {
        self.call_tool_with_options(name, arguments, true, None)
            .await
    }

    async fn call_tool_with_options(
        &self,
        name: &str,
        arguments: Value,
        priority: bool,
        request_id: Option<u64>,
    ) -> Result<Value> {
        let mut session = self.ensure_initialized(priority).await;
        let authority = crate::provider::authority_key(&self.endpoint)
            .with_context(|| format!("machine0 mcp {name}: endpoint"))?;
        // Non-idempotent tools (create verbs) must never be retried after an
        // ambiguous transport failure: the request may have been accepted while
        // only the response was lost, and a retry would duplicate a billing VM /
        // image (or fail spuriously on a name conflict). Reads/upserts retry.
        let retry_ok = is_idempotent_tool(name);
        let mut last = String::new();
        // A stateful server answers 404 to a request carrying an expired
        // `Mcp-Session-Id`; we re-handshake once per call and retry (idempotent
        // tools only). That retry does not spend the transient-retry budget.
        let mut session_refreshed = false;
        let mut attempt = 0;
        while attempt < ATTEMPTS {
            let this_attempt = attempt;
            attempt += 1;
            let permit = if priority {
                crate::provider::CONTROL_GATE
                    .acquire_priority(&authority)
                    .await
            } else {
                crate::provider::CONTROL_GATE.acquire(&authority).await
            }
            .with_context(|| format!("machine0 mcp {name}"))?;
            let persisted_request_id = request_id;
            let request_id = persisted_request_id.unwrap_or_else(|| self.id());
            let body = tools_call_body(request_id, name, arguments.clone());
            let mut req = self
                .http
                .post(&self.endpoint)
                .header("x-api-key", &self.api_key)
                .header("MCP-Protocol-Version", PROTOCOL_VERSION)
                .header(
                    reqwest::header::ACCEPT,
                    "application/json, text/event-stream",
                )
                .timeout(CONTROL_TIMEOUT)
                .json(&body);
            if let Some(s) = &session {
                req = req.header("Mcp-Session-Id", s);
            }
            match req.send().await {
                Ok(resp) => {
                    let status = resp.status();
                    let ctype = resp
                        .headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    if !status.is_success() {
                        if status == reqwest::StatusCode::UNAUTHORIZED {
                            return Err(crate::provider::lifecycle_status_error(
                                "machine0",
                                &format!("mcp {name}"),
                                status,
                            ));
                        }
                        if status == reqwest::StatusCode::NOT_FOUND
                            && let Some(stale) = session.as_deref()
                        {
                            self.reset_session(stale).await;
                            if retry_ok && !session_refreshed {
                                drop(resp);
                                drop(permit);
                                session_refreshed = true;
                                session = self.ensure_initialized(priority).await;
                                attempt = this_attempt;
                                continue;
                            }
                        }
                        let text = match crate::provider::response_text(
                            resp,
                            "machine0",
                            &format!("mcp {name}"),
                        )
                        .await
                        {
                            Ok(text) => error_body_snippet(&text),
                            Err(error) => format!("(error body unavailable: {error})"),
                        };
                        last = format!("machine0 mcp {name}: HTTP {status}: {text}");
                        if retry_ok && transient_status(status) && this_attempt + 1 < ATTEMPTS {
                            drop(permit);
                            tokio::time::sleep(BACKOFF).await;
                            continue;
                        }
                        if definite_refusal_status(status) {
                            return Err(DefiniteRefusal::transport(last).into());
                        }
                        return Err(TransportStatus(last).into());
                    }
                    let text =
                        crate::provider::response_text(resp, "machine0", &format!("mcp {name}"))
                            .await
                            .with_context(|| format!("machine0 mcp {name}: read response"))?;
                    let rpc = parse_rpc_body(&ctype, &text, request_id)
                        .with_context(|| format!("machine0 mcp {name}: decode response"))?;
                    if let Some(expected_id) = persisted_request_id
                        && rpc.id != json!(expected_id)
                    {
                        return Err(anyhow!(
                            "machine0 mcp {name}: response id did not match persisted request id"
                        ));
                    }
                    if let Some(err) = rpc.error {
                        return Err(JsonRpcError(format!(
                            "machine0 mcp {name}: rpc error {}: {}",
                            err.code, err.message
                        ))
                        .into());
                    }
                    let result = rpc
                        .result
                        .ok_or_else(|| anyhow!("machine0 mcp {name}: response had no result"))?;
                    return unwrap_tool_result(result)
                        .with_context(|| format!("machine0 mcp {name}: tool error"));
                }
                Err(e) => {
                    let should_retry = retry_ok && retryable_err(&e) && this_attempt + 1 < ATTEMPTS;
                    last = format!(
                        "machine0 mcp {name}: {}",
                        crate::provider::redacted_transport_error(
                            "machine0",
                            &format!("mcp {name}"),
                            &e
                        )
                    );
                    if should_retry {
                        drop(permit);
                        tokio::time::sleep(BACKOFF).await;
                        continue;
                    }
                    return Err(anyhow!(last));
                }
            }
        }
        Err(anyhow!(last))
    }
}

fn error_body_snippet(body: &str) -> String {
    let limit = crate::http::MAX_ERROR_BODY_BYTES;
    let mut end = 0;
    for (index, character) in body.char_indices() {
        let next_end = index + character.len_utf8();
        if next_end > limit {
            break;
        }
        end = next_end;
    }
    if end < body.len() {
        format!("{} [truncated]", &body[..end])
    } else {
        body.to_string()
    }
}

// --- pure request/response shaping (unit-tested) ---------------------------

/// The JSON-RPC `tools/call` envelope for `name` + `arguments`.
pub fn tools_call_body(id: u64, name: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": { "name": name, "arguments": arguments },
    })
}

/// Parse the JSON-RPC response to request `request_id` from a body that is
/// either a plain `application/json` object or a `text/event-stream` (SSE)
/// stream. Streamable HTTP lets the server interleave notifications and its own
/// requests with the response on one SSE stream, so every `data:` event is
/// decoded and the one whose `id` equals `request_id` and that carries a
/// `result` or `error` is chosen; anything else on the stream is ignored.
pub fn parse_rpc_body(content_type: &str, body: &str, request_id: u64) -> Result<JsonRpcResponse> {
    // Compare only the media type; parameters can contain arbitrary text.
    let media_type = content_type
        .split_once(';')
        .map_or(content_type, |(media_type, _)| media_type);
    if !media_type.trim().eq_ignore_ascii_case("text/event-stream") {
        let response =
            serde_json::from_str::<JsonRpcResponse>(body.trim()).context("json-rpc decode")?;
        anyhow::ensure!(
            rpc_id_matches(Some(&response.id), request_id),
            "json-rpc response id did not match request id"
        );
        return Ok(response);
    }
    let events = sse_data_events(body);
    if events.is_empty() {
        return Err(anyhow!("empty SSE stream"));
    }
    events
        .iter()
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .find(|message| {
            rpc_id_matches(message.get("id"), request_id)
                && (message.get("result").is_some() || message.get("error").is_some())
        })
        .ok_or_else(|| anyhow!("SSE stream carried no response for request id {request_id}"))
        .and_then(|message| {
            serde_json::from_value::<JsonRpcResponse>(message).context("json-rpc decode")
        })
}

/// Whether a JSON-RPC `id` equals the numeric id we sent as a JSON number. Pure.
fn rpc_id_matches(id: Option<&Value>, request_id: u64) -> bool {
    match id {
        Some(Value::Number(n)) => n.as_u64() == Some(request_id),
        _ => false,
    }
}

/// Every event's concatenated `data:` payload from an SSE stream, in order.
/// Events are separated by blank lines; `data:` lines within an event are joined
/// with newlines (per the SSE spec). Non-`data:` fields (`event:`, `id:`, …) are
/// ignored. Pure.
pub fn sse_data_events(body: &str) -> Vec<String> {
    let mut events: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut have = false;
    for line in body.lines() {
        if line.is_empty() {
            if have {
                events.push(std::mem::take(&mut cur));
                have = false;
            }
        } else if let Some(rest) = line.strip_prefix("data:") {
            let rest = rest.strip_prefix(' ').unwrap_or(rest);
            if have {
                cur.push('\n');
            }
            cur.push_str(rest);
            have = true;
        }
    }
    if have {
        events.push(cur);
    }
    events
}

/// Unwrap an MCP `tools/call` result into the useful value:
/// - `structuredContent` when the tool returns it;
/// - else the first text content block, parsed as JSON if it is JSON, otherwise
///   returned as a JSON string;
/// - an `isError: true` result (or an error text block) becomes an `Err`.
///
/// Pure (unit-tested).
pub fn unwrap_tool_result(result: Value) -> Result<Value> {
    let text = first_text_content(&result);
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        let raw = text.unwrap_or_else(|| result.to_string());
        if let Some(message) = business_error_refusal(&raw) {
            return Err(DefiniteRefusal::new(message).into());
        }
        // Unrecognized tool errors retain the existing human-readable message.
        return Err(anyhow!(business_error_message(&raw)));
    }
    if let Some(sc) = result.get("structuredContent")
        && !sc.is_null()
    {
        return Ok(sc.clone());
    }
    match text {
        Some(t) => Ok(serde_json::from_str::<Value>(&t).unwrap_or(Value::String(t))),
        // No content at all — hand back the raw result so callers can inspect it.
        None => Ok(result),
    }
}

fn business_error_refusal(raw: &str) -> Option<String> {
    let value = serde_json::from_str::<Value>(raw).ok()?;
    let code = value.get("error").and_then(Value::as_str)?;
    let message = value.get("message").and_then(Value::as_str);
    Some(match message {
        Some(message) if message != code => format!("{code}: {message}"),
        _ => code.to_string(),
    })
}

/// Turn a machine0 error text block into a human message. When it is the
/// documented `{"error":CODE,"message":MSG}` shape, return `CODE: MSG` (or just
/// whichever field is present); otherwise hand back the text unchanged. Pure.
pub fn business_error_message(raw: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(raw) {
        let code = v.get("error").and_then(Value::as_str);
        let msg = v.get("message").and_then(Value::as_str);
        match (code, msg) {
            (Some(c), Some(m)) if c != m => return format!("{c}: {m}"),
            (Some(c), _) => return c.to_string(),
            (None, Some(m)) => return m.to_string(),
            _ => {}
        }
    }
    raw.to_string()
}

/// The first `content[].text` block of a tool result, if any. Pure.
fn first_text_content(result: &Value) -> Option<String> {
    result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find_map(|c| {
            (c.get("type").and_then(Value::as_str) == Some("text"))
                .then(|| c.get("text").and_then(Value::as_str))
                .flatten()
                .map(str::to_string)
        })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    pub(in crate::machine0) async fn fault_server(
        reply: impl Fn(&str) -> Vec<u8> + Send + 'static,
    ) -> (String, tokio::task::JoinHandle<usize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut tool_calls = 0;
            loop {
                let accepted =
                    tokio::time::timeout(std::time::Duration::from_secs(2), listener.accept())
                        .await;
                let (mut stream, _) = match accepted {
                    Ok(Ok(accepted)) => accepted,
                    Ok(Err(_)) | Err(_) => break,
                };
                let Some(request) = read_http_request(&mut stream).await else {
                    continue;
                };
                let request = String::from_utf8_lossy(&request);
                let response = if request.contains("tools/call") {
                    tool_calls += 1;
                    reply(&request)
                } else {
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
                };
                if stream.write_all(&response).await.is_err() {
                    break;
                }
            }
            tool_calls
        });
        (format!("http://{address}/mcp"), task)
    }

    async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 4096];
        let body_end = loop {
            if let Some(header_start) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                let header_end = header_start + 4;
                let headers = String::from_utf8_lossy(&bytes[..header_start]);
                let content_length = headers.lines().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })?;
                let body_end = header_end.checked_add(content_length)?;
                if bytes.len() >= body_end {
                    break body_end;
                }
            }
            let count = stream.read(&mut buffer).await.ok()?;
            if count == 0 {
                return None;
            }
            bytes.extend_from_slice(&buffer[..count]);
        };
        // The whole request (headers + body), so a scripted server can read headers.
        bytes.truncate(body_end);
        Some(bytes)
    }

    fn torn_success_response() -> Vec<u8> {
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n1234567890".to_vec()
    }

    /// A server that hands every request (lower-cased headers + body) to
    /// `reply`; `None` drops the connection unanswered (a transport blip).
    /// Returns the endpoint and a handle yielding how many requests it saw.
    async fn scripted_server(
        mut reply: impl FnMut(&str) -> Option<Vec<u8>> + Send + 'static,
    ) -> (String, tokio::task::JoinHandle<usize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut seen = 0;
            loop {
                let accepted =
                    tokio::time::timeout(std::time::Duration::from_secs(2), listener.accept())
                        .await;
                let (mut stream, _) = match accepted {
                    Ok(Ok(accepted)) => accepted,
                    Ok(Err(_)) | Err(_) => break,
                };
                let Some(request) = read_http_request(&mut stream).await else {
                    continue;
                };
                seen += 1;
                let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
                match reply(&request) {
                    Some(response) => {
                        let _ = stream.write_all(&response).await;
                    }
                    None => drop(stream),
                }
            }
            seen
        });
        (format!("http://{address}/mcp"), task)
    }

    fn http_response(status: &str, extra_headers: &str, content_type: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status}\r\n{extra_headers}Content-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    /// The JSON-RPC `id` of a lower-cased request body.
    fn request_rpc_id(request: &str) -> u64 {
        let body = &request[request.find("\r\n\r\n").unwrap() + 4..];
        serde_json::from_str::<Value>(body).unwrap()["id"]
            .as_u64()
            .unwrap()
    }

    fn ok_result(id: u64) -> String {
        format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"structuredContent":{{"ok":true}}}}}}"#)
    }

    #[tokio::test]
    async fn list_tools_follows_next_cursor() {
        let mut pages = 0;
        let (endpoint, server) = scripted_server(move |request| {
            if request.contains(r#""method":"initialize""#)
                || request.contains("notifications/initialized")
            {
                return Some(http_response("202 Accepted", "", "application/json", ""));
            }
            pages += 1;
            let id = request_rpc_id(request);
            let body = if pages == 1 {
                format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"tools":[{{"name":"vm_list"}}],"nextCursor":"page-2"}}}}"#)
            } else {
                assert!(request.contains(r#""cursor":"page-2""#));
                format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"tools":[{{"name":"vm_stop"}}]}}}}"#)
            };
            Some(http_response("200 OK", "", "application/json", &body))
        })
        .await;

        let names = Mcp0Client::new(&endpoint, "test-api-key")
            .list_tools()
            .await
            .unwrap();

        assert_eq!(names, vec!["vm_list".to_string(), "vm_stop".to_string()]);
        assert_eq!(server.await.unwrap(), 4);
    }

    #[tokio::test]
    async fn list_tools_rejects_a_mismatched_json_response_id() {
        let (endpoint, server) = scripted_server(|request| {
            if request.contains(r#""method":"initialize""#)
                || request.contains("notifications/initialized")
            {
                return Some(http_response("202 Accepted", "", "application/json", ""));
            }
            let id = request_rpc_id(request);
            let body = format!(
                r#"{{"jsonrpc":"2.0","id":{},"result":{{"tools":[{{"name":"vm_stop"}}]}}}}"#,
                id + 1
            );
            Some(http_response("200 OK", "", "application/json", &body))
        })
        .await;

        let error = Mcp0Client::new(&endpoint, "test-api-key")
            .list_tools()
            .await
            .expect_err("tools/list must reject a response for a different request id");

        assert!(format!("{error:#}").contains("response id did not match request id"));
        assert_eq!(server.await.unwrap(), 3);
    }

    #[tokio::test]
    async fn list_tools_errors_do_not_expose_server_supplied_credentials() {
        const CREDENTIAL: &str = "credential-sentinel-from-server";
        for json_rpc_error in [false, true] {
            let (endpoint, server) = scripted_server(move |request| {
                if request.contains(r#""method":"initialize""#)
                    || request.contains("notifications/initialized")
                {
                    return Some(http_response("202 Accepted", "", "application/json", ""));
                }
                if json_rpc_error {
                    let id = request_rpc_id(request);
                    let body = format!(
                        r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32000,"message":"{CREDENTIAL}"}}}}"#
                    );
                    Some(http_response("200 OK", "", "application/json", &body))
                } else {
                    Some(http_response("400 Bad Request", "", "text/plain", CREDENTIAL))
                }
            })
            .await;

            let error = Mcp0Client::new(&endpoint, "test-api-key")
                .list_tools()
                .await
                .expect_err("server error must fail tools/list");

            assert!(
                !format!("{error:#}").contains(CREDENTIAL),
                "server-supplied text must not be rendered in diagnostics"
            );
            assert_eq!(server.await.unwrap(), 3);
        }
    }

    #[tokio::test]
    async fn list_tools_refuses_an_oversized_success_body() {
        let (endpoint, server) = scripted_server(|request| {
            if request.contains(r#""method":"initialize""#)
                || request.contains("notifications/initialized")
            {
                return Some(http_response("202 Accepted", "", "application/json", ""));
            }
            let body = vec![b'x'; crate::provider::CONTROL_BODY_LIMIT + 1];
            let mut response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n",
                body.len()
            )
            .into_bytes();
            response.extend_from_slice(&body);
            response.extend_from_slice(b"\r\n0\r\n\r\n");
            Some(response)
        })
        .await;

        let error = Mcp0Client::new(&endpoint, "test-api-key")
            .list_tools()
            .await
            .expect_err("oversized tools/list response must be refused");

        assert!(format!("{error:#}").contains("body limit"));
        assert_eq!(server.await.unwrap(), 3);
    }

    #[tokio::test]
    async fn list_tools_reports_a_torn_success_body() {
        let (endpoint, server) = scripted_server(|request| {
            if request.contains(r#""method":"initialize""#)
                || request.contains("notifications/initialized")
            {
                Some(http_response("202 Accepted", "", "application/json", ""))
            } else {
                Some(torn_success_response())
            }
        })
        .await;

        let error = Mcp0Client::new(&endpoint, "test-api-key")
            .list_tools()
            .await
            .expect_err("torn tools/list response must fail");

        assert!(format!("{error:#}").contains("response body failed"));
        assert_eq!(server.await.unwrap(), 3);
    }

    #[tokio::test]
    async fn call_tool_reinitializes_after_an_expired_session_404() {
        // HUNT-svc-32: a stateful server expires session s1 (404); the client
        // must drop it, re-handshake to get s2, and retry the idempotent tool.
        let mut inits = 0;
        let (endpoint, server) = scripted_server(move |request| {
            Some(if request.contains(r#""method":"initialize""#) {
                inits += 1;
                http_response(
                    "200 OK",
                    &format!("Mcp-Session-Id: s{inits}\r\n"),
                    "application/json",
                    r#"{"jsonrpc":"2.0","id":0,"result":{}}"#,
                )
            } else if request.contains("notifications/initialized") {
                http_response("202 Accepted", "", "application/json", "")
            } else if request.contains("mcp-session-id: s1\r\n") {
                http_response("404 Not Found", "", "text/plain", "session expired")
            } else if request.contains("mcp-session-id: s2\r\n") {
                http_response(
                    "200 OK",
                    "",
                    "application/json",
                    &ok_result(request_rpc_id(request)),
                )
            } else {
                http_response("400 Bad Request", "", "text/plain", "no session")
            })
        })
        .await;
        let result = Mcp0Client::new(&endpoint, "test-api-key")
            .call_tool("vm_list", json!({}))
            .await
            .expect("expired session must be refreshed");
        assert_eq!(result, json!({"ok": true}));
        // init, initialized, call(404), init, initialized, call(200)
        assert_eq!(server.await.unwrap(), 6);
    }

    #[tokio::test]
    async fn call_tool_does_not_refresh_a_session_for_a_create_verb() {
        let mut inits = 0;
        let (endpoint, server) = scripted_server(move |request| {
            Some(if request.contains(r#""method":"initialize""#) {
                inits += 1;
                http_response(
                    "200 OK",
                    &format!("Mcp-Session-Id: s{inits}\r\n"),
                    "application/json",
                    r#"{"jsonrpc":"2.0","id":0,"result":{}}"#,
                )
            } else if request.contains("notifications/initialized") {
                http_response("202 Accepted", "", "application/json", "")
            } else if request.contains("mcp-session-id: s1\r\n") {
                http_response("404 Not Found", "", "text/plain", "session expired")
            } else if request.contains("mcp-session-id: s2\r\n") {
                http_response(
                    "200 OK",
                    "",
                    "application/json",
                    &ok_result(request_rpc_id(request)),
                )
            } else {
                http_response("400 Bad Request", "", "text/plain", "no session")
            })
        })
        .await;
        let client = Mcp0Client::new(&endpoint, "test-api-key");
        let error = client
            .call_tool("vm_create", json!({"name":"first"}))
            .await
            .expect_err("a create verb is never re-sent");
        assert!(error.to_string().contains("404"));
        let result = client
            .call_tool("vm_create", json!({"name":"second"}))
            .await
            .expect("an independent create re-handshakes after the expired session");
        assert_eq!(result, json!({"ok": true}));
        // init, initialized, first create(404), init, initialized, second create(200)
        assert_eq!(server.await.unwrap(), 6);
    }

    #[tokio::test]
    async fn concurrent_call_during_session_refresh_never_sends_without_a_session() {
        let mut inits = 0;
        let mut calls = 0;
        let (endpoint, server) = scripted_server(move |request| {
            Some(if request.contains(r#""method":"initialize""#) {
                inits += 1;
                http_response(
                    "200 OK",
                    &format!("Mcp-Session-Id: s{inits}\r\n"),
                    "application/json",
                    r#"{"jsonrpc":"2.0","id":0,"result":{}}"#,
                )
            } else if request.contains("notifications/initialized") {
                http_response("202 Accepted", "", "application/json", "")
            } else {
                calls += 1;
                if request.contains("mcp-session-id: s1\r\n") && calls == 1 {
                    http_response("404 Not Found", "", "text/plain", "session expired")
                } else if request.contains("mcp-session-id: s1\r\n")
                    || request.contains("mcp-session-id: s2\r\n")
                {
                    http_response(
                        "200 OK",
                        "",
                        "application/json",
                        &ok_result(request_rpc_id(request)),
                    )
                } else {
                    http_response("400 Bad Request", "", "text/plain", "no session")
                }
            })
        })
        .await;
        let client = std::sync::Arc::new(Mcp0Client::new(&endpoint, "test-api-key"));
        let first_client = client.clone();
        let first =
            tokio::spawn(async move { first_client.call_tool("vm_list", json!({"call":1})).await });
        let second_client = client.clone();
        let second =
            tokio::spawn(
                async move { second_client.call_tool("vm_list", json!({"call":2})).await },
            );
        assert_eq!(first.await.unwrap().unwrap(), json!({"ok": true}));
        assert_eq!(second.await.unwrap().unwrap(), json!({"ok": true}));
        assert!(server.await.unwrap() >= 6);
    }

    #[tokio::test]
    async fn call_tool_retries_initialize_after_a_transport_failure() {
        // HUNT-svc-32: a blip on the first initialize must not leave the client
        // without a session for its lifetime.
        let mut inits = 0;
        let (endpoint, server) = scripted_server(move |request| {
            if request.contains(r#""method":"initialize""#) {
                inits += 1;
                if inits == 1 {
                    return None;
                }
                return Some(http_response(
                    "200 OK",
                    "Mcp-Session-Id: s1\r\n",
                    "application/json",
                    r#"{"jsonrpc":"2.0","id":0,"result":{}}"#,
                ));
            }
            Some(if request.contains("notifications/initialized") {
                http_response("202 Accepted", "", "application/json", "")
            } else if request.contains("mcp-session-id: s1\r\n") {
                http_response(
                    "200 OK",
                    "",
                    "application/json",
                    &ok_result(request_rpc_id(request)),
                )
            } else {
                http_response("400 Bad Request", "", "text/plain", "no session")
            })
        })
        .await;
        let client = Mcp0Client::new(&endpoint, "test-api-key");
        let first = client.call_tool("vm_list", json!({})).await;
        assert!(first.unwrap_err().to_string().contains("400"));
        let second = client
            .call_tool("vm_list", json!({}))
            .await
            .expect("the handshake is retried on the next call");
        assert_eq!(second, json!({"ok": true}));
        // init(dropped), call(400), init, initialized, call(200)
        assert_eq!(server.await.unwrap(), 5);
    }

    #[tokio::test]
    async fn call_tool_takes_the_sse_event_matching_its_request_id() {
        // HUNT-svc-32: a log notification after the response on the same SSE
        // stream must not be decoded as the result.
        let (endpoint, server) = scripted_server(move |request| {
            Some(if request.contains("tools/call") {
                let id = request_rpc_id(request);
                let body = format!(
                    "event: message\ndata: {}\n\nevent: message\ndata: {}\n\n",
                    ok_result(id),
                    r#"{"jsonrpc":"2.0","method":"notifications/message","params":{"level":"info","data":"done"}}"#
                );
                http_response("200 OK", "", "text/event-stream", &body)
            } else {
                http_response("200 OK", "", "application/json", "")
            })
        })
        .await;
        let result = Mcp0Client::new(&endpoint, "test-api-key")
            .call_tool("vm_list", json!({}))
            .await
            .expect("the matching response is used");
        assert_eq!(result, json!({"ok": true}));
        assert_eq!(server.await.unwrap(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn call_tool_waits_for_the_shared_control_gate() {
        let endpoint = "http://127.0.0.1:19/mcp";
        let authority = crate::provider::authority_key(endpoint).unwrap();
        let permits = (0..crate::provider::CONTROL_PER_AUTHORITY_CONCURRENCY)
            .map(|_| {
                crate::provider::CONTROL_GATE
                    .try_acquire(&authority)
                    .unwrap()
            })
            .collect::<Vec<_>>();

        let error = Mcp0Client::new(endpoint, "test-api-key")
            .call_tool("vm_list", json!({}))
            .await
            .unwrap_err();

        assert!(format!("{error:#}").contains("provider concurrency cap reached"));
        drop(permits);
    }

    #[tokio::test]
    async fn call_tool_releases_its_control_permit_after_a_response() {
        // Positive control: this succeeds without the change too; it checks that
        // the newly acquired permit is released after the response is consumed.
        let body = r#"{"jsonrpc":"2.0","id":1,"result":{"structuredContent":{"ok":true}}}"#;
        let (endpoint, server) = fault_server(move |_| {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .into_bytes()
        })
        .await;
        let result = Mcp0Client::new(&endpoint, "test-api-key")
            .call_tool("vm_list", json!({}))
            .await
            .unwrap();
        assert!(result["ok"].as_bool().unwrap());

        let authority = crate::provider::authority_key(&endpoint).unwrap();
        let permits = (0..crate::provider::CONTROL_PER_AUTHORITY_CONCURRENCY)
            .map(|_| {
                crate::provider::CONTROL_GATE
                    .try_acquire(&authority)
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            permits.len(),
            crate::provider::CONTROL_PER_AUTHORITY_CONCURRENCY
        );
        drop(permits);
        assert_eq!(server.await.unwrap(), 1);
    }

    #[test]
    fn create_verbs_are_not_retried() {
        // Reads / idempotent tools may be retried after a transport blip.
        assert!(is_idempotent_tool("vm_list"));
        assert!(is_idempotent_tool("vm_get_by_name"));
        assert!(is_idempotent_tool("vm_start"));
        assert!(is_idempotent_tool("vm_stop"));
        assert!(is_idempotent_tool("size_list"));
        // Create verbs must NOT be retried — a lost response after a server-side
        // accept would duplicate a billing VM/image or fail spuriously.
        assert!(!is_idempotent_tool("vm_create"));
        assert!(!is_idempotent_tool("image_create"));
        assert!(!is_idempotent_tool("ssh_key_create_public"));
        assert!(!is_idempotent_tool("VM_CREATE")); // case-insensitive
    }

    #[test]
    fn tools_call_body_shape() {
        let b = tools_call_body(7, "vm_list", json!({}));
        assert_eq!(b["jsonrpc"], "2.0");
        assert_eq!(b["id"], 7);
        assert_eq!(b["method"], "tools/call");
        assert_eq!(b["params"]["name"], "vm_list");
        assert_eq!(b["params"]["arguments"], json!({}));
    }

    #[test]
    fn sse_data_events_splits_events() {
        let stream = "event: message\ndata: {\"a\":1}\n\nevent: message\ndata: {\"b\":2}\n\n";
        assert_eq!(sse_data_events(stream), vec!["{\"a\":1}", "{\"b\":2}"]);
        // consecutive data: lines within one event are newline-joined (SSE spec)
        let multi = "data: a\ndata: b\n\n";
        assert_eq!(sse_data_events(multi), vec!["a\nb"]);
        assert!(sse_data_events("").is_empty());
    }

    #[test]
    fn parse_rpc_body_json_and_sse() {
        let json_body = r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#;
        let r = parse_rpc_body("application/json", json_body, 1).unwrap();
        assert_eq!(r.result.unwrap()["ok"], true);
        let sse = "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n\n";
        let r = parse_rpc_body("text/event-stream; charset=utf-8", sse, 1).unwrap();
        assert_eq!(r.result.unwrap()["ok"], true);
    }

    #[test]
    fn parse_rpc_body_json_rejects_a_mismatched_response_id() {
        let body = r#"{"jsonrpc":"2.0","id":2,"result":{"ok":true}}"#;
        let error = parse_rpc_body("application/json", body, 1).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("response id did not match request id")
        );
    }

    #[test]
    fn parse_rpc_body_sse_picks_the_response_matching_the_request_id() {
        // HUNT-svc-32: a trailing notification (or a server request, or a stale
        // response for another id) must not be decoded as the tool response.
        let sse = concat!(
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progress\":1}}\n\n",
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":6,\"result\":{\"stale\":true}}\n\n",
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":\"7\",\"result\":{\"decoy\":true}}\n\n",
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"ok\":true}}\n\n",
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":99,\"method\":\"sampling/createMessage\",\"params\":{}}\n\n",
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\",\"params\":{\"level\":\"info\"}}\n\n",
        );
        let r = parse_rpc_body("text/event-stream", sse, 7).unwrap();
        assert_eq!(r.result.unwrap(), json!({"ok": true}));

        let error = "data: {\"jsonrpc\":\"2.0\",\"id\":8,\"error\":{\"code\":-32000,\"message\":\"nope\"}}\n\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\"}\n\n";
        let r = parse_rpc_body("text/event-stream", error, 8).unwrap();
        assert_eq!(r.error.unwrap().message, "nope");

        let only_notifications =
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\"}\n\n";
        let e = parse_rpc_body("text/event-stream", only_notifications, 1).unwrap_err();
        assert!(e.to_string().contains("no response for request id 1"));
    }

    #[test]
    fn parse_rpc_body_matches_the_sse_media_type_case_insensitively() {
        let sse =
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n\n";
        let r = parse_rpc_body("Text/Event-Stream; charset=UTF-8", sse, 1).unwrap();
        assert_eq!(r.result.unwrap()["ok"], true);
    }

    #[test]
    fn parse_rpc_body_json_ignores_sse_text_in_a_parameter() {
        let json_body = r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#;
        let r = parse_rpc_body(
            "application/json; profile=\"https://example.test/Text/Event-Stream\"",
            json_body,
            1,
        )
        .unwrap();
        assert_eq!(r.result.unwrap()["ok"], true);
    }

    #[test]
    fn unwrap_prefers_structured_content() {
        let result = json!({
            "content": [{"type":"text","text":"ignored"}],
            "structuredContent": {"id":"abc"},
        });
        assert_eq!(unwrap_tool_result(result).unwrap(), json!({"id":"abc"}));
    }

    #[test]
    fn unwrap_parses_json_text_content() {
        let result = json!({ "content": [{"type":"text","text":"{\"id\":\"xyz\"}"}] });
        assert_eq!(unwrap_tool_result(result).unwrap(), json!({"id":"xyz"}));
        // plain (non-JSON) text comes back as a JSON string
        let result = json!({ "content": [{"type":"text","text":"hello"}] });
        assert_eq!(unwrap_tool_result(result).unwrap(), json!("hello"));
    }

    #[test]
    fn unwrap_is_error_becomes_err() {
        let result = json!({ "isError": true, "content": [{"type":"text","text":"boom"}] });
        let e = unwrap_tool_result(result).unwrap_err();
        assert!(e.to_string().contains("boom"));
    }

    #[test]
    fn unwrap_is_error_renders_business_error_cleanly() {
        // machine0's `{"error":CODE,"message":MSG}` body renders as `CODE: MSG`,
        // not a raw JSON blob (e.g. the real MACHINE_LIMIT_REACHED rejection).
        let result = json!({
            "isError": true,
            "content": [{"type":"text","text":"{\"error\":\"MACHINE_LIMIT_REACHED\",\"message\":\"machine limit reached\"}"}],
        });
        let e = unwrap_tool_result(result).unwrap_err();
        assert!(is_definite_refusal(&e));
        assert_eq!(
            e.to_string(),
            "MACHINE_LIMIT_REACHED: machine limit reached"
        );
    }

    #[test]
    fn business_error_message_shapes() {
        assert_eq!(
            business_error_message(r#"{"error":"E_CODE","message":"human msg"}"#),
            "E_CODE: human msg"
        );
        // only one field present
        assert_eq!(business_error_message(r#"{"error":"E_CODE"}"#), "E_CODE");
        assert_eq!(
            business_error_message(r#"{"message":"just a message"}"#),
            "just a message"
        );
        // identical code+message collapses to one
        assert_eq!(
            business_error_message(r#"{"error":"x","message":"x"}"#),
            "x"
        );
        // non-JSON / unrelated shapes pass through untouched
        assert_eq!(business_error_message("plain text"), "plain text");
        assert_eq!(business_error_message(r#"{"other":1}"#), r#"{"other":1}"#);
    }

    #[tokio::test]
    async fn call_tool_refuses_an_oversized_success_body() {
        let (endpoint, server) = fault_server(|_| {
            let body = vec![b'x'; crate::provider::CONTROL_BODY_LIMIT + 1];
            let mut response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n",
                body.len()
            )
            .into_bytes();
            response.extend_from_slice(&body);
            response.extend_from_slice(b"\r\n0\r\n\r\n");
            response
        })
        .await;
        let error = Mcp0Client::new(&endpoint, "test-api-key")
            .call_tool("vm_list", json!({}))
            .await
            .expect_err("oversized response must be refused");
        assert!(format!("{error:#}").contains("body limit"));
        assert_eq!(server.await.unwrap(), 1);
    }

    #[tokio::test]
    async fn call_tool_surfaces_typed_auth_and_keeps_404_and_transport_distinct() {
        let body = "response contains secret text";
        let unauthorized = format!(
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes();
        let (endpoint, server) = fault_server(move |_| unauthorized.clone()).await;
        let auth = Mcp0Client::new(&endpoint, "test-api-key")
            .call_tool("vm_list", json!({}))
            .await
            .expect_err("401 must be returned");
        assert!(
            auth.downcast_ref::<crate::provider::ProviderAuthExpired>()
                .is_some()
        );
        assert!(!format!("{auth:#} {auth:?}").contains("secret text"));
        assert_eq!(server.await.unwrap(), 1);

        let not_found =
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec();
        let (endpoint, server) = fault_server(move |_| not_found.clone()).await;
        let missing = Mcp0Client::new(&endpoint, "test-api-key")
            .call_tool("vm_list", json!({}))
            .await
            .expect_err("404 must be returned");
        assert!(
            missing
                .downcast_ref::<crate::provider::ProviderAuthExpired>()
                .is_none()
        );
        assert!(missing.to_string().contains("404"));
        assert_eq!(server.await.unwrap(), 1);

        let (endpoint, server) = fault_server(|_| torn_success_response()).await;
        let transport = Mcp0Client::new(&endpoint, "test-api-key")
            .call_tool("vm_list", json!({}))
            .await
            .expect_err("truncated response must fail");
        assert!(
            transport
                .downcast_ref::<crate::provider::ProviderAuthExpired>()
                .is_none()
        );
        assert_eq!(server.await.unwrap(), 1);
    }

    #[tokio::test]
    async fn call_tool_does_not_follow_a_redirect_with_the_api_key() {
        let second = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let second_address = second.local_addr().unwrap();
        let second_server = tokio::spawn(async move {
            match tokio::time::timeout(std::time::Duration::from_secs(3), second.accept()).await {
                Ok(Ok((mut stream, _))) => {
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await
                        .unwrap();
                    1
                }
                Ok(Err(error)) => panic!("second listener failed: {error}"),
                Err(_) => 0,
            }
        });
        let redirect = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{second_address}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .into_bytes();
        let (endpoint, server) = fault_server(move |_| redirect.clone()).await;
        let error = Mcp0Client::new(&endpoint, "test-api-key")
            .call_tool("vm_list", json!({}))
            .await
            .expect_err("redirect must be reported as an HTTP error");
        assert!(format!("{error:#}").contains("307"));
        assert_eq!(server.await.unwrap(), 1);
        assert_eq!(second_server.await.unwrap(), 0);
    }

    #[tokio::test]
    async fn call_tool_bounds_the_error_body_in_the_message() {
        let (endpoint, server) = fault_server(|_| {
            let body = vec![b'e'; 64 * 1024];
            let mut response = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            response.extend_from_slice(&body);
            response
        })
        .await;
        let error = Mcp0Client::new(&endpoint, "test-api-key")
            .call_tool("vm_list", json!({}))
            .await
            .expect_err("HTTP error must be returned");
        let message = format!("{error:#}");
        assert!(message.contains("HTTP 400"));
        assert!(message.len() <= crate::http::MAX_ERROR_BODY_BYTES + 256);
        assert!(message.contains("[truncated]"));
        assert_eq!(server.await.unwrap(), 1);
    }

    #[tokio::test]
    async fn call_tool_reports_a_torn_success_body() {
        let (endpoint, server) = fault_server(|_| torn_success_response()).await;
        let error = Mcp0Client::new(&endpoint, "test-api-key")
            .call_tool("vm_list", json!({}))
            .await
            .expect_err("torn successful response must be an error");
        assert!(format!("{error:#}").contains("response body failed"));
        assert_eq!(server.await.unwrap(), 1);
    }

    #[tokio::test]
    async fn call_tool_sends_a_create_verb_once_after_a_torn_body() {
        // Positive control: the create retry guard already passes this case on main.
        let (endpoint, server) = fault_server(|_| torn_success_response()).await;
        let result = Mcp0Client::new(&endpoint, "test-api-key")
            .call_tool("vm_create", json!({}))
            .await;
        assert!(result.is_err());
        assert_eq!(server.await.unwrap(), 1);
    }

    #[tokio::test]
    async fn call_tool_uses_the_persisted_request_id() {
        let (endpoint, server) = fault_server(|request| {
            assert!(request.contains(r#""id":424242"#), "{request}");
            let body = r#"{"jsonrpc":"2.0","id":424242,"result":{"structuredContent":{"ok":true}}}"#;
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .into_bytes()
        })
        .await;
        let result = Mcp0Client::new(&endpoint, "test-api-key")
            .call_tool_with_request_id("vm_create", json!({}), 424242)
            .await
            .unwrap();

        assert!(result["ok"].as_bool().unwrap());
        assert_eq!(server.await.unwrap(), 1);
    }

    #[tokio::test]
    async fn mismatched_reply_id_is_ambiguous_for_a_persisted_create() {
        let (endpoint, server) = fault_server(|_| {
            let body = r#"{"jsonrpc":"2.0","id":99,"result":{"isError":true,"content":[{"type":"text","text":"refused"}]}}"#;
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .into_bytes()
        })
        .await;
        let error = Mcp0Client::new(&endpoint, "test-api-key")
            .call_tool_with_request_id("vm_create", json!({}), 424242)
            .await
            .expect_err("a response for another JSON-RPC request must not be accepted");

        assert!(error.to_string().contains("response id did not match"));
        assert!(!is_definite_refusal(&error), "mismatches remain ambiguous");
        assert_eq!(server.await.unwrap(), 1);
    }

    #[test]
    fn only_nontransient_http_client_errors_are_definite_refusals() {
        assert!(definite_refusal_status(reqwest::StatusCode::BAD_REQUEST));
        assert!(!definite_refusal_status(
            reqwest::StatusCode::REQUEST_TIMEOUT
        ));
        assert!(!definite_refusal_status(
            reqwest::StatusCode::TOO_MANY_REQUESTS
        ));
        assert!(!definite_refusal_status(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR
        ));
    }
}
