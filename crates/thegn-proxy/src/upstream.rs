//! The upstream dispatch seam.
//!
//! Provider dispatch is a provider seam keyed by *wire protocol*, not vendor: an
//! object-safe [`ModelUpstream`] trait (BoxFuture methods so it stays
//! object-safe and dodges the async-fn-in-trait ratchet), capability bits, and
//! two implementations that cover the ecosystem:
//!
//! - [`AnthropicUpstream`] — the Anthropic `/v1/messages` surface (Claude).
//! - [`OpenAiCompatUpstream`] — the OpenAI `/v1/chat/completions` surface, which
//!   also covers OpenRouter, DeepSeek, Groq, and **local runtimes** (Ollama,
//!   vLLM) — they are just another base URL, no special case here.
//!
//! Vendor quirks (header shapes, translation) live only inside these impls; the
//! router stays in OpenAI space and never branches on a vendor name.

use anyhow::{Context, Result};
use axum::body::Bytes;
use futures::{StreamExt, future::BoxFuture};
use thegn_core::proxy::translate;

use crate::model::{Backend, Wire};
use crate::shared::now_unix;

/// Anthropic API version pinned for the `/v1/messages` surface.
const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Phase budgets for buffered dispatch. The router owns the overall deadline.
#[derive(Clone, Copy)]
pub struct DispatchDeadlines {
    pub first_byte: std::time::Duration,
    pub idle: std::time::Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchTimeout {
    FirstByte,
    Idle,
}
impl std::fmt::Display for DispatchTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::FirstByte => "first-byte timeout",
            Self::Idle => "idle timeout",
        })
    }
}
impl std::error::Error for DispatchTimeout {}

/// Upper bound on a buffered 2xx upstream body. A larger (or endless) reply is
/// abandoned as a network error instead of being held in memory until the
/// router's total deadline.
pub const SUCCESS_BODY_CAP: usize = 64 * 1024 * 1024;
/// Upper bound on a buffered non-2xx body: only the error message is classified,
/// so the tail is discarded rather than treated as a failure.
const ERROR_BODY_CAP: usize = 64 * 1024;

/// A 2xx upstream body exceeded [`SUCCESS_BODY_CAP`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BodyTooLarge {
    pub cap: usize,
}
impl std::fmt::Display for BodyTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "upstream response body exceeds {} bytes", self.cap)
    }
}
impl std::error::Error for BodyTooLarge {}

/// Buffers an upstream body under the idle deadline. Non-2xx bodies are
/// truncated at [`ERROR_BODY_CAP`]; a 2xx body larger than `success_cap` fails
/// with [`BodyTooLarge`] so the router falls through to the next lane. A
/// non-2xx read failure or idle timeout stops the read and returns the partial
/// bytes together with the failure reason so the status can still drive lane
/// health while observability retains the read error.
async fn read_buffered_body(
    resp: reqwest::Response,
    status: u16,
    success_cap: usize,
    idle: std::time::Duration,
    what: &'static str,
) -> Result<(Vec<u8>, Option<(&'static str, anyhow::Error)>)> {
    let success = (200..300).contains(&status);
    let cap = if success { success_cap } else { ERROR_BODY_CAP };
    let mut stream = resp.bytes_stream();
    let mut bytes = Vec::new();
    let mut read_error = None;
    loop {
        match tokio::time::timeout(idle, stream.next()).await {
            Err(_) => {
                if success {
                    return Err(anyhow::Error::new(DispatchTimeout::Idle));
                }
                read_error = Some((
                    "idle_timeout",
                    anyhow::anyhow!("{what}: error body idle timeout"),
                ));
                break;
            }
            Ok(None) => break,
            Ok(Some(Err(error))) => {
                if success {
                    return Err(error).context(what);
                }
                read_error = Some(("network_error", anyhow::Error::new(error).context(what)));
                break;
            }
            Ok(Some(Ok(chunk))) => {
                let remaining = cap - bytes.len();
                if chunk.len() > remaining {
                    if success {
                        return Err(anyhow::Error::new(BodyTooLarge { cap })).context(what);
                    }
                    bytes.extend_from_slice(&chunk[..remaining]);
                    break;
                }
                bytes.extend_from_slice(&chunk);
                if !success && bytes.len() == cap {
                    break;
                }
            }
        }
    }
    Ok((bytes, read_error))
}

/// A normalized backend reply in OpenAI shape. `headers` carries the upstream
/// response headers for cost / Retry-After extraction (see [`crate::headers`]).
pub struct BackendResponse {
    pub status: u16,
    pub body: Vec<u8>,
    pub headers: reqwest::header::HeaderMap,
    /// Set when a non-2xx body stalled or broke mid-read. The status and partial
    /// body are still returned for classification so the lane health decision
    /// is preserved while the router can report the read failure separately.
    pub body_read_error: Option<(&'static str, anyhow::Error)>,
}

/// Capability bits a wire adapter advertises (caps ⇔ optional ops).
#[derive(Debug, Clone, Copy)]
pub struct UpstreamCaps {
    /// Supports a live SSE stream (`open_stream`) rather than buffered synthesis.
    pub streaming: bool,
    /// Passes tool/function-call definitions through unmodified.
    pub tool_passthrough: bool,
    /// Reports prompt-cache token counts in its usage block.
    pub cache_tokens: bool,
}

/// Object-safe upstream dispatch seam. One implementation per wire protocol.
pub trait ModelUpstream: Send + Sync {
    /// Which wire protocol this adapter speaks.
    fn wire(&self) -> Wire;
    /// The adapter's capability bits.
    fn caps(&self) -> UpstreamCaps;
    /// Non-streaming dispatch: takes an OpenAI-shaped request body and returns a
    /// normalized OpenAI-shaped response (translating around Anthropic backends).
    fn dispatch<'a>(
        &'a self,
        client: &'a reqwest::Client,
        backend: &'a Backend,
        body_openai: Bytes,
        deadlines: DispatchDeadlines,
    ) -> BoxFuture<'a, Result<BackendResponse>>;
    /// Opens a live streaming upstream response (OpenAI SSE). Adapters without
    /// `caps().streaming` return an error and the router uses buffered synthesis.
    fn open_stream<'a>(
        &'a self,
        client: &'a reqwest::Client,
        backend: &'a Backend,
        body: Bytes,
    ) -> BoxFuture<'a, Result<reqwest::Response>>;
}

/// Selects the wire adapter for a backend. Cheap; the adapters are stateless.
#[derive(Default)]
pub struct Upstreams {
    openai: OpenAiCompatUpstream,
    anthropic: AnthropicUpstream,
    azure_openai: AzureOpenAiUpstream,
}

impl Upstreams {
    pub fn new() -> Self {
        Self::default()
    }
    /// The adapter for a backend's wire protocol.
    pub fn for_backend(&self, backend: &Backend) -> &dyn ModelUpstream {
        match backend.wire {
            Wire::OpenAi => &self.openai,
            Wire::AzureOpenAi => &self.azure_openai,
            Wire::Anthropic => &self.anthropic,
        }
    }
}

// ── OpenAI-compatible surface ───────────────────────────────────────────────

/// Builds a provider endpoint URL from a base URL and a fixed API suffix.
/// Credentials, query strings, and fragments in the base are refused: a secret
/// embedded there would be sent upstream and echoed by request errors into logs.
fn upstream_endpoint_url(base: &str, suffix: &str, label: &str) -> Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(base.trim())
        .with_context(|| format!("parse {label} base_url"))?;
    anyhow::ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some_and(|host| !host.is_empty()),
        "{label} base_url must be an HTTP(S) URL with a host"
    );
    anyhow::ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "{label} base_url must not contain credentials, query, or fragment"
    );
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("{label} base_url must be a hierarchical URL"))?;
        segments.pop_if_empty();
        for segment in suffix
            .trim_start_matches('/')
            .split('/')
            .filter(|segment| !segment.is_empty())
        {
            segments.push(segment);
        }
    }
    Ok(url)
}

/// `/v1/chat/completions` — OpenAI and every openai-compatible endpoint
/// (OpenRouter, DeepSeek, Groq, Ollama, vLLM, …).
#[derive(Default)]
pub struct OpenAiCompatUpstream;

impl ModelUpstream for OpenAiCompatUpstream {
    fn wire(&self) -> Wire {
        Wire::OpenAi
    }
    fn caps(&self) -> UpstreamCaps {
        UpstreamCaps {
            streaming: true,
            tool_passthrough: true,
            cache_tokens: true,
        }
    }
    fn dispatch<'a>(
        &'a self,
        client: &'a reqwest::Client,
        backend: &'a Backend,
        body: Bytes,
        deadlines: DispatchDeadlines,
    ) -> BoxFuture<'a, Result<BackendResponse>> {
        Box::pin(async move {
            let url = upstream_endpoint_url(
                &backend.base_url,
                "/chat/completions",
                "OpenAI-compatible",
            )?;
            let req = openai_compat_request(client, backend, url.as_str(), body);
            let resp = tokio::time::timeout(deadlines.first_byte, req.send())
                .await
                .map_err(|_| anyhow::Error::new(DispatchTimeout::FirstByte))?
                .with_context(|| format!("POST {url}"))?;
            let status = resp.status().as_u16();
            let headers = resp.headers().clone();
            let (bytes, body_read_error) = read_buffered_body(
                resp,
                status,
                SUCCESS_BODY_CAP,
                deadlines.idle,
                "read upstream body",
            )
            .await?;
            Ok(BackendResponse {
                status,
                body: bytes,
                headers,
                body_read_error,
            })
        })
    }
    fn open_stream<'a>(
        &'a self,
        client: &'a reqwest::Client,
        backend: &'a Backend,
        body: Bytes,
    ) -> BoxFuture<'a, Result<reqwest::Response>> {
        Box::pin(async move {
            let url = upstream_endpoint_url(
                &backend.base_url,
                "/chat/completions",
                "OpenAI-compatible",
            )?;
            openai_compat_request(client, backend, url.as_str(), body)
                .send()
                .await
                .with_context(|| format!("POST {url}"))
        })
    }
}

/// Azure uses the same Chat Completions JSON/SSE shapes but has a deployment
/// path, pinned API version, and `api-key` authentication header.
#[derive(Default)]
pub struct AzureOpenAiUpstream;

impl ModelUpstream for AzureOpenAiUpstream {
    fn wire(&self) -> Wire {
        Wire::AzureOpenAi
    }
    fn caps(&self) -> UpstreamCaps {
        UpstreamCaps {
            streaming: true,
            tool_passthrough: true,
            cache_tokens: true,
        }
    }
    fn dispatch<'a>(
        &'a self,
        client: &'a reqwest::Client,
        backend: &'a Backend,
        body: Bytes,
        deadlines: DispatchDeadlines,
    ) -> BoxFuture<'a, Result<BackendResponse>> {
        Box::pin(async move {
            let url = azure_chat_completions_url(
                &backend.base_url,
                &backend.model,
                &backend.api_version,
            )?;
            let request = azure_openai_request(client, backend, url.as_str(), body)?;
            let resp = tokio::time::timeout(deadlines.first_byte, request.send())
                .await
                .map_err(|_| anyhow::Error::new(DispatchTimeout::FirstByte))?
                .with_context(|| format!("POST {url}"))?;
            let status = resp.status().as_u16();
            let headers = resp.headers().clone();
            let (bytes, body_read_error) = read_buffered_body(
                resp,
                status,
                SUCCESS_BODY_CAP,
                deadlines.idle,
                "read Azure OpenAI body",
            )
            .await?;
            Ok(BackendResponse {
                status,
                body: bytes,
                headers,
                body_read_error,
            })
        })
    }
    fn open_stream<'a>(
        &'a self,
        client: &'a reqwest::Client,
        backend: &'a Backend,
        body: Bytes,
    ) -> BoxFuture<'a, Result<reqwest::Response>> {
        Box::pin(async move {
            let url = azure_chat_completions_url(
                &backend.base_url,
                &backend.model,
                &backend.api_version,
            )?;
            azure_openai_request(client, backend, url.as_str(), body)?
                .send()
                .await
                .with_context(|| format!("POST {url}"))
        })
    }
}

fn openai_compat_request(
    client: &reqwest::Client,
    backend: &Backend,
    url: &str,
    body: Bytes,
) -> reqwest::RequestBuilder {
    let req = client.post(url).header("content-type", "application/json");
    if !backend.api_key.is_empty() {
        req.bearer_auth(&backend.api_key).body(body)
    } else {
        req.body(body)
    }
}

fn azure_openai_request(
    client: &reqwest::Client,
    backend: &Backend,
    url: &str,
    body: Bytes,
) -> Result<reqwest::RequestBuilder> {
    anyhow::ensure!(
        !backend.api_key.trim().is_empty(),
        "Azure OpenAI API key could not be resolved"
    );
    Ok(client
        .post(url)
        .header("content-type", "application/json")
        .header("api-key", &backend.api_key)
        .body(body))
}

fn azure_chat_completions_url(
    base: &str,
    deployment: &str,
    api_version: &str,
) -> Result<reqwest::Url> {
    anyhow::ensure!(
        !api_version.trim().is_empty(),
        "Azure OpenAI api_version is required"
    );
    let mut url = reqwest::Url::parse(base.trim()).context("parse Azure OpenAI endpoint")?;
    anyhow::ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.path() == "/",
        "Azure OpenAI base_url must be a root endpoint without credentials, path, query, or fragment"
    );
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("Azure OpenAI endpoint cannot be a base URL"))?;
        segments
            .pop_if_empty()
            .push("openai")
            .push("deployments")
            .push(deployment)
            .push("chat")
            .push("completions");
    }
    url.query_pairs_mut()
        .append_pair("api-version", api_version);
    Ok(url)
}

// ── Anthropic surface ───────────────────────────────────────────────────────

fn openai_tool_choice_disables_tools(request: &serde_json::Value) -> bool {
    let Some(choice) = request.get("tool_choice") else {
        return false;
    };
    choice.as_str() == Some("none")
        || choice.get("type").and_then(serde_json::Value::as_str) == Some("none")
}

fn has_openai_tool_history(request: &serde_json::Value) -> bool {
    request
        .get("messages")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|messages| {
            messages.iter().any(|message| {
                message.get("role").and_then(serde_json::Value::as_str) == Some("tool")
                    || (message.get("role").and_then(serde_json::Value::as_str)
                        == Some("assistant")
                        && message
                            .get("tool_calls")
                            .and_then(serde_json::Value::as_array)
                            .is_some_and(|calls| !calls.is_empty()))
            })
        })
}

/// `/v1/messages` — the proxy translates OpenAI⇄Anthropic around it so the
/// router stays in OpenAI space. Streaming is buffered-then-synthesized (no live
/// stream), so `caps().streaming` is false.
#[derive(Default)]
pub struct AnthropicUpstream;

impl ModelUpstream for AnthropicUpstream {
    fn wire(&self) -> Wire {
        Wire::Anthropic
    }
    fn caps(&self) -> UpstreamCaps {
        UpstreamCaps {
            streaming: false,
            tool_passthrough: true,
            cache_tokens: true,
        }
    }
    fn dispatch<'a>(
        &'a self,
        client: &'a reqwest::Client,
        backend: &'a Backend,
        body_openai: Bytes,
        deadlines: DispatchDeadlines,
    ) -> BoxFuture<'a, Result<BackendResponse>> {
        Box::pin(async move {
            // OpenAI → Anthropic, forcing non-streaming upstream.
            let mut anthropic_body =
                translate::openai_to_anthropic(body_openai.as_ref(), &backend.model)
                    .context("translate request to anthropic")?;
            if let Some(body) = anthropic_body.as_object_mut() {
                body.remove("stream");
            }
            if backend.name.eq_ignore_ascii_case("minimax") {
                let request: serde_json::Value = serde_json::from_slice(body_openai.as_ref())
                    .context("parse request for MiniMax tool policy")?;
                if openai_tool_choice_disables_tools(&request) {
                    if has_openai_tool_history(&request) {
                        return Err(anyhow::anyhow!(
                            "MiniMax cannot honor tool_choice none with tool history"
                        ));
                    }
                    if let Some(body) = anthropic_body.as_object_mut() {
                        body.remove("tools");
                        body.remove("tool_choice");
                    }
                }
            }
            let url = upstream_endpoint_url(&backend.base_url, "/messages", "Anthropic")?;
            let req = client
                .post(url.as_str())
                .header("content-type", "application/json")
                .header("x-api-key", &backend.api_key)
                .header("anthropic-version", ANTHROPIC_VERSION)
                .body(serde_json::to_vec(&anthropic_body)?);
            let resp = tokio::time::timeout(deadlines.first_byte, req.send())
                .await
                .map_err(|_| anyhow::Error::new(DispatchTimeout::FirstByte))?
                .with_context(|| format!("POST {url}"))?;
            let status = resp.status().as_u16();
            let headers = resp.headers().clone();
            let (raw, body_read_error) = read_buffered_body(
                resp,
                status,
                SUCCESS_BODY_CAP,
                deadlines.idle,
                "read anthropic body",
            )
            .await?;
            if !(200..300).contains(&status) {
                // Pass the upstream error through unchanged so the router classifies it.
                return Ok(BackendResponse {
                    status,
                    body: raw,
                    headers,
                    body_read_error,
                });
            }
            let anthropic_response: serde_json::Value = serde_json::from_slice(&raw)
                .context("translate anthropic response to openai")?;
            let mut openai = translate::anthropic_to_openai_completion_from_value(
                &anthropic_response,
                &backend.model,
                now_unix(),
            );
            // Thread Anthropic cache-token counts into the OpenAI usage block so
            // accounting sees them (translate keeps only prompt/completion).
            merge_anthropic_cache_tokens(&anthropic_response, &mut openai);
            Ok(BackendResponse {
                status,
                body: serde_json::to_vec(&openai)?,
                headers,
                body_read_error: None,
            })
        })
    }
    fn open_stream<'a>(
        &'a self,
        _client: &'a reqwest::Client,
        _backend: &'a Backend,
        _body: Bytes,
    ) -> BoxFuture<'a, Result<reqwest::Response>> {
        Box::pin(async move {
            anyhow::bail!("anthropic upstream does not support live streaming (buffered synthesis)")
        })
    }
}

/// Copies Anthropic `usage.cache_read_input_tokens` /
/// `cache_creation_input_tokens` into the translated OpenAI `usage` object under
/// the keys the router's usage parser reads.
fn merge_anthropic_cache_tokens(anthropic: &serde_json::Value, openai: &mut serde_json::Value) {
    let Some(usage) = anthropic.get("usage") else { return };
    let read = usage
        .get("cache_read_input_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let create = usage
        .get("cache_creation_input_tokens")
        .and_then(serde_json::Value::as_u64);
    let cache_creation = usage.get("cache_creation");
    let write_5m = cache_creation
        .and_then(|c| c.get("ephemeral_5m_input_tokens"))
        .and_then(serde_json::Value::as_u64);
    let write_1h = cache_creation
        .and_then(|c| c.get("ephemeral_1h_input_tokens"))
        .and_then(serde_json::Value::as_u64);
    if read == 0 && create.unwrap_or(0) == 0 && write_5m.is_none() && write_1h.is_none() {
        return;
    }
    if let Some(u) = openai
        .get_mut("usage")
        .and_then(serde_json::Value::as_object_mut)
    {
        u.insert("cache_read_tokens".into(), serde_json::json!(read));
        if let Some(count) = create {
            u.insert("cache_creation_tokens".into(), serde_json::json!(count));
        }
        if let Some(count) = write_5m {
            u.insert("cache_write_5m_tokens".into(), serde_json::json!(count));
        }
        if let Some(count) = write_1h {
            u.insert("cache_write_1h_tokens".into(), serde_json::json!(count));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn anthropic_backend(name: &str, base_url: String) -> Backend {
        Backend {
            name: name.into(),
            key_id: String::new(),
            base_url,
            api_version: String::new(),
            model: "fixture-model".into(),
            api_key: "fixture-secret".into(),
            wire: Wire::Anthropic,
            context_limit: 0,
            defaults: serde_json::Map::new(),
            rate: thegn_core::proxy::ratelimit::RatePolicy {
                rpm: 60.0,
                burst: 5.0,
            },
            inflight_cap: 0,
            pool: None,
        }
    }

    #[tokio::test]
    async fn minimax_tool_choice_none_is_enforced_at_outbound_request_boundary() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0_u8; 4096];
            loop {
                let n = stream.read(&mut chunk).unwrap();
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..n]);
                if let Some(header_end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&request[..header_end]);
                    let content_length = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if request.len() >= header_end + 4 + content_length {
                        break;
                    }
                }
            }
            let response = br#"{
                "id":"msg-fixture",
                "type":"message",
                "role":"assistant",
                "model":"fixture-model",
                "content":[{"type":"text","text":"ok"}],
                "stop_reason":"end_turn",
                "usage":{"input_tokens":1,"output_tokens":1}
            }"#;
            let response_head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                response.len()
            );
            stream.write_all(response_head.as_bytes()).unwrap();
            stream.write_all(response).unwrap();
            request
        });

        let request = br#"{
            "model":"m",
            "messages":[{"role":"user","content":"hi"}],
            "tools":[{"type":"function","function":{"name":"f"}}],
            "tool_choice":"none"
        }"#;
        AnthropicUpstream
            .dispatch(
                &thegn_svc::reqwest_client(),
                &anthropic_backend("minimax", format!("http://{addr}")),
                Bytes::from_static(request),
                DispatchDeadlines {
                    first_byte: std::time::Duration::from_secs(2),
                    idle: std::time::Duration::from_secs(2),
                },
            )
            .await
            .unwrap();

        let request = server.join().unwrap();
        let body_start = request
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap()
            + 4;
        let sent: serde_json::Value = serde_json::from_slice(&request[body_start..]).unwrap();
        assert!(sent.get("tools").is_none());
        assert!(sent.get("tool_choice").is_none());
    }

    #[tokio::test]
    async fn minimax_tool_choice_none_rejects_tool_history_before_dispatch() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let request = br#"{
            "model":"m",
            "messages":[
                {
                    "role":"assistant",
                    "content":null,
                    "tool_calls":[{"id":"call-1","type":"function","function":{"name":"f","arguments":"{}"}}]
                },
                {"role":"tool","tool_call_id":"call-1","content":"done"}
            ],
            "tools":[{"type":"function","function":{"name":"f"}}],
            "tool_choice":"none"
        }"#;

        let result = AnthropicUpstream
            .dispatch(
                &thegn_svc::reqwest_client(),
                &anthropic_backend("minimax", format!("http://{addr}")),
                Bytes::from_static(request),
                DispatchDeadlines {
                    first_byte: std::time::Duration::from_secs(2),
                    idle: std::time::Duration::from_secs(2),
                },
            )
            .await;
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("MiniMax dispatch unexpectedly accepted tool history"),
        };

        assert!(error.to_string().contains("cannot honor tool_choice none"));
        assert!(matches!(
            listener.accept(),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
        ));
    }

    #[tokio::test]
    async fn anthropic_dispatch_forces_streaming_request_to_buffered_body() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0_u8; 4096];
            loop {
                let n = stream.read(&mut chunk).unwrap();
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..n]);
                if let Some(header_end) =
                    request.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    let headers = String::from_utf8_lossy(&request[..header_end]);
                    let content_length = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if request.len() >= header_end + 4 + content_length {
                        break;
                    }
                }
            }
            let response = br#"{"id":"msg-fixture","type":"message","role":"assistant","model":"fixture-model","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#;
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                response.len()
            );
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(response).unwrap();
            request
        });

        let body = br#"{"model":"m","stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
        AnthropicUpstream
            .dispatch(
                &thegn_svc::reqwest_client(),
                &anthropic_backend("anthropic", format!("http://{addr}")),
                Bytes::from_static(body),
                DispatchDeadlines {
                    first_byte: std::time::Duration::from_secs(2),
                    idle: std::time::Duration::from_secs(2),
                },
            )
            .await
            .unwrap();

        let request = server.join().unwrap();
        let body_start = request
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap()
            + 4;
        let sent: serde_json::Value = serde_json::from_slice(&request[body_start..]).unwrap();
        assert!(sent.get("stream").is_none());
        assert_eq!(sent["model"], "fixture-model");
    }

    #[test]
    fn azure_endpoint_validation_and_dispatch_both_trim_unicode_whitespace() {
        let base_url = "\u{00a0}https://res.openai.azure.com";
        let config = thegn_core::config::ModelProxyConfig {
            enabled: true,
            providers: vec![thegn_core::config::ProviderEntry {
                name: "azure".into(),
                kind: thegn_core::config::ModelProviderKind::AzureOpenai,
                base_url: base_url.into(),
                api_version: "2024-10-21".into(),
                api_key: "env:AZURE_KEY".into(),
                ..Default::default()
            }],
            ..Default::default()
        };

        assert!(config.validate().is_empty());
        let url = azure_chat_completions_url(base_url, "model", "2024-10-21")
            .expect("validated endpoint should dispatch");
        assert_eq!(url.host_str(), Some("res.openai.azure.com"));
    }

    #[test]
    fn registry_dispatches_by_wire() {
        let ups = Upstreams::new();
        let mut b = Backend {
            name: "p".into(),
            key_id: String::new(),
            base_url: "http://x".into(),
            api_version: String::new(),
            model: "m".into(),
            api_key: "k".into(),
            wire: Wire::OpenAi,
            context_limit: 0,
            defaults: serde_json::Map::new(),
            rate: thegn_core::proxy::ratelimit::RatePolicy {
                rpm: 60.0,
                burst: 5.0,
            },
            inflight_cap: 0,
            pool: None,
        };
        assert_eq!(ups.for_backend(&b).wire(), Wire::OpenAi);
        assert!(ups.for_backend(&b).caps().streaming);
        b.wire = Wire::Anthropic;
        assert_eq!(ups.for_backend(&b).wire(), Wire::Anthropic);
        assert!(!ups.for_backend(&b).caps().streaming);
        b.wire = Wire::AzureOpenAi;
        assert_eq!(ups.for_backend(&b).wire(), Wire::AzureOpenAi);
        assert!(ups.for_backend(&b).caps().streaming);
    }

    #[tokio::test]
    async fn azure_chat_uses_deployment_path_api_version_and_api_key_auth() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/azure-openai-chat-2024-10-21.json"
        ))
        .unwrap();
        let fixture_response = serde_json::to_vec(&fixture["response_body"]).unwrap();
        let fixture_stream = fixture["stream_body"].as_str().unwrap().as_bytes().to_vec();
        let server = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for (body, content_type) in [
                (fixture_stream, "text/event-stream"),
                (fixture_response, "application/json"),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut chunk = [0_u8; 1024];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    let n = stream.read(&mut chunk).unwrap();
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..n]);
                }
                requests.push(String::from_utf8_lossy(&request).to_ascii_lowercase());
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    String::from_utf8(body).unwrap()
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
            requests
        });
        let backend = Backend {
            name: "azure".into(),
            key_id: String::new(),
            base_url: format!("http://{addr}"),
            api_version: "2024-10-21".into(),
            model: "fixture-deployment".into(),
            api_key: "fixture-secret".into(),
            wire: Wire::AzureOpenAi,
            context_limit: 0,
            defaults: serde_json::Map::new(),
            rate: thegn_core::proxy::ratelimit::RatePolicy {
                rpm: 60.0,
                burst: 5.0,
            },
            inflight_cap: 0,
            pool: None,
        };
        let client = thegn_svc::reqwest_client();
        let response = AzureOpenAiUpstream
            .open_stream(&client, &backend, Bytes::from_static(b"{}"))
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(
            response.bytes().await.unwrap().as_ref(),
            fixture["stream_body"].as_str().unwrap().as_bytes()
        );
        let dispatched = AzureOpenAiUpstream
            .dispatch(
                &client,
                &backend,
                Bytes::from_static(b"{}"),
                DispatchDeadlines {
                    first_byte: std::time::Duration::from_secs(2),
                    idle: std::time::Duration::from_secs(2),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            dispatched.status,
            u16::try_from(fixture["response_status"].as_u64().unwrap()).unwrap()
        );
        assert_eq!(
            dispatched.body,
            serde_json::to_vec(&fixture["response_body"]).unwrap()
        );
        for request in server.join().unwrap() {
            assert!(
                request.starts_with(
                    fixture["method"]
                        .as_str()
                        .unwrap()
                        .to_ascii_lowercase()
                        .as_str()
                )
            );
            assert!(request.contains(fixture["path"].as_str().unwrap()));
            let auth_header = format!(
                "{}: fixture-secret",
                fixture["auth_header"].as_str().unwrap()
            );
            assert!(request.contains(auth_header.as_str()));
            assert!(!request.contains("authorization: bearer"));
        }
    }

    fn test_backend(base_url: String, wire: Wire) -> Backend {
        Backend {
            name: "p".into(),
            key_id: String::new(),
            base_url,
            api_version: String::new(),
            model: "m".into(),
            api_key: "k".into(),
            wire,
            context_limit: 0,
            defaults: serde_json::Map::new(),
            rate: thegn_core::proxy::ratelimit::RatePolicy {
                rpm: 60.0,
                burst: 5.0,
            },
            inflight_cap: 0,
            pool: None,
        }
    }

    /// Serves a finite body with the declared length, in bounded chunks.
    async fn finite_body_server(status: &'static str, body_len: usize) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut scratch = [0_u8; 4096];
            assert!(socket.read(&mut scratch).await.unwrap() > 0);
            let head = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {body_len}\r\n\r\n"
            );
            if socket.write_all(head.as_bytes()).await.is_err() {
                return;
            }
            let chunk = vec![b' '; 1024 * 1024];
            let mut remaining = body_len;
            while remaining > 0 {
                let length = remaining.min(chunk.len());
                if socket.write_all(&chunk[..length]).await.is_err() {
                    return;
                }
                remaining -= length;
            }
        });
        format!("http://{addr}")
    }

    /// Sends exactly one capped error body and keeps the connection open.
    async fn exact_cap_error_body_server(status: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut scratch = [0_u8; 4096];
            assert!(socket.read(&mut scratch).await.unwrap() > 0);
            let head = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\n\r\n"
            );
            if socket.write_all(head.as_bytes()).await.is_err() {
                return;
            }
            let body = vec![b' '; ERROR_BODY_CAP];
            let frame = [
                format!("{:x}\r\n", body.len()).into_bytes(),
                body,
                b"\r\n".to_vec(),
            ]
            .concat();
            if socket.write_all(&frame).await.is_ok() {
                std::future::pending::<()>().await;
            }
        });
        format!("http://{addr}")
    }

    /// Sends HTTP error headers and then stalls without the promised body.
    async fn stalled_error_body_server(status: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut scratch = [0_u8; 4096];
            assert!(socket.read(&mut scratch).await.unwrap() > 0);
            let head = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: 128\r\n\r\n"
            );
            if socket.write_all(head.as_bytes()).await.is_ok() {
                std::future::pending::<()>().await;
            }
        });
        format!("http://{addr}")
    }

    /// Sends HTTP headers promising 128 bytes, writes a prefix, then closes early.
    async fn truncated_body_server(status: &'static str, prefix: &'static [u8]) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut scratch = [0_u8; 4096];
            assert!(socket.read(&mut scratch).await.unwrap() > 0);
            let head = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: 128\r\nconnection: close\r\n\r\n"
            );
            if socket.write_all(head.as_bytes()).await.is_ok()
                && let Err(error) = socket.write_all(prefix).await
            {
                tracing::debug!(%error, "fixture truncated response write failed");
            }
        });
        format!("http://{addr}")
    }

    fn quick_deadlines() -> DispatchDeadlines {
        DispatchDeadlines {
            first_byte: std::time::Duration::from_secs(5),
            idle: std::time::Duration::from_secs(5),
        }
    }

    #[tokio::test]
    async fn error_status_survives_a_stalled_error_body() {
        for wire in [Wire::OpenAi, Wire::Anthropic] {
            let backend = test_backend(
                stalled_error_body_server("429 Too Many Requests").await,
                wire,
            );
            let upstreams = Upstreams::new();
            let response = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                upstreams.for_backend(&backend).dispatch(
                    &thegn_svc::reqwest_client(),
                    &backend,
                    Bytes::from_static(br#"{"model":"m","messages":[]}"#),
                    DispatchDeadlines {
                        first_byte: std::time::Duration::from_secs(2),
                        idle: std::time::Duration::from_millis(50),
                    },
                ),
            )
            .await
            .unwrap()
            .unwrap_or_else(|error| panic!("{wire:?}: {error:#}"));
            assert_eq!(response.status, 429);
            assert!(response.body.is_empty());
            assert_eq!(
                response.body_read_error.as_ref().map(|pair| pair.0),
                Some("idle_timeout")
            );
        }
    }

    #[tokio::test]
    async fn error_status_survives_a_truncated_error_body() {
        for wire in [Wire::OpenAi, Wire::Anthropic] {
            let backend = test_backend(
                truncated_body_server("429 Too Many Requests", b"{\"error\":").await,
                wire,
            );
            let upstreams = Upstreams::new();
            let response = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                upstreams.for_backend(&backend).dispatch(
                    &thegn_svc::reqwest_client(),
                    &backend,
                    Bytes::from_static(br#"{\"model\":\"m\",\"messages\":[]}"#),
                    DispatchDeadlines {
                        first_byte: std::time::Duration::from_secs(2),
                        idle: std::time::Duration::from_millis(50),
                    },
                ),
            )
            .await
            .unwrap()
            .unwrap_or_else(|error| panic!("{wire:?}: {error:#}"));
            assert_eq!(response.status, 429);
            assert_eq!(response.body, b"{\"error\":");
            assert_eq!(
                response.body_read_error.as_ref().map(|pair| pair.0),
                Some("network_error")
            );
        }
    }

    #[tokio::test]
    async fn truncated_success_body_fails_as_a_network_error() {
        for wire in [Wire::OpenAi, Wire::Anthropic] {
            let backend = test_backend(
                truncated_body_server("200 OK", b"{\"choices\":").await,
                wire,
            );
            let upstreams = Upstreams::new();
            let error = upstreams
                .for_backend(&backend)
                .dispatch(
                    &thegn_svc::reqwest_client(),
                    &backend,
                    Bytes::from_static(br#"{\"model\":\"m\",\"messages\":[]}"#),
                    quick_deadlines(),
                )
                .await
                .err()
                .unwrap_or_else(|| panic!("{wire:?}: a truncated 2xx body must fail"));
            assert!(error.downcast_ref::<DispatchTimeout>().is_none());
            assert!(error.downcast_ref::<BodyTooLarge>().is_none());
        }
    }

    #[tokio::test]
    async fn finite_success_body_over_cap_fails_as_a_network_error() {
        for wire in [Wire::OpenAi, Wire::Anthropic] {
            let backend = test_backend(
                finite_body_server("200 OK", SUCCESS_BODY_CAP + 1).await,
                wire,
            );
            let upstreams = Upstreams::new();
            let error = upstreams
                .for_backend(&backend)
                .dispatch(
                    &thegn_svc::reqwest_client(),
                    &backend,
                    Bytes::from_static(br#"{"model":"m","messages":[]}"#),
                    quick_deadlines(),
                )
                .await
                .err()
                .unwrap_or_else(|| panic!("{wire:?}: an oversized 2xx body must fail"));
            assert_eq!(
                error.downcast_ref::<BodyTooLarge>(),
                Some(&BodyTooLarge {
                    cap: SUCCESS_BODY_CAP
                }),
                "{wire:?}: {error:#}"
            );
            assert!(error.downcast_ref::<DispatchTimeout>().is_none());
        }
    }

    #[tokio::test]
    async fn finite_oversized_error_body_is_truncated_not_failed() {
        let backend = test_backend(
            finite_body_server("500 Internal Server Error", ERROR_BODY_CAP + 1).await,
            Wire::OpenAi,
        );
        let response = OpenAiCompatUpstream
            .dispatch(
                &thegn_svc::reqwest_client(),
                &backend,
                Bytes::from_static(b"{}"),
                quick_deadlines(),
            )
            .await
            .expect("an oversized error body is truncated for classification");
        assert_eq!(response.status, 500);
        assert_eq!(response.body.len(), ERROR_BODY_CAP);
    }

    #[tokio::test]
    async fn exact_cap_success_body_waits_for_eof_and_succeeds() {
        let backend = test_backend(
            finite_body_server("200 OK", SUCCESS_BODY_CAP).await,
            Wire::OpenAi,
        );
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            OpenAiCompatUpstream.dispatch(
                &thegn_svc::reqwest_client(),
                &backend,
                Bytes::from_static(b"{}"),
                quick_deadlines(),
            ),
        )
        .await
        .expect("an exact-cap success body must be allowed to reach EOF")
        .expect("an exact-cap success response is complete");

        assert_eq!(response.status, 200);
        assert_eq!(response.body.len(), SUCCESS_BODY_CAP);
    }

    #[tokio::test]
    async fn exact_cap_error_body_returns_without_waiting_for_eof() {
        let backend = test_backend(
            exact_cap_error_body_server("429 Too Many Requests").await,
            Wire::OpenAi,
        );
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            OpenAiCompatUpstream.dispatch(
                &thegn_svc::reqwest_client(),
                &backend,
                Bytes::from_static(b"{}"),
                quick_deadlines(),
            ),
        )
        .await
        .expect("an exact-cap error body must not wait for EOF")
        .expect("the capped error response remains classifiable");

        assert_eq!(response.status, 429);
        assert_eq!(response.body.len(), ERROR_BODY_CAP);
    }

    #[test]
    fn azure_openai_refuses_an_unresolved_api_key_before_building_a_request() {
        let backend = Backend {
            name: "azure".into(),
            key_id: String::new(),
            base_url: "https://resource.openai.azure.com".into(),
            api_version: "2024-10-21".into(),
            model: "fixture-deployment".into(),
            api_key: String::new(),
            wire: Wire::AzureOpenAi,
            context_limit: 0,
            defaults: serde_json::Map::new(),
            rate: thegn_core::proxy::ratelimit::RatePolicy {
                rpm: 60.0,
                burst: 5.0,
            },
            inflight_cap: 0,
            pool: None,
        };
        let client = thegn_svc::reqwest_client();
        let error = azure_openai_request(
            &client,
            &backend,
            "https://resource.openai.azure.com/openai/deployments/m/chat/completions?api-version=2024-10-21",
            Bytes::from_static(b"{}"),
        )
        .expect_err("unresolved Azure credentials must fail closed");
        assert!(error.to_string().contains("API key could not be resolved"));
    }

    #[tokio::test]
    async fn openai_and_anthropic_endpoints_reject_invalid_base_urls() {
        let body = br#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#;
        let client = thegn_svc::reqwest_client();
        for (base, expected) in [
            (
                "http://user:secret@127.0.0.1:1/v1",
                "must not contain credentials, query, or fragment",
            ),
            (
                "http://127.0.0.1:1/v1?api-key=secret",
                "must not contain credentials, query, or fragment",
            ),
            (
                "http://127.0.0.1:1/v1#secret",
                "must not contain credentials, query, or fragment",
            ),
            ("http:// ", "base_url"),
        ] {
            for wire in [Wire::OpenAi, Wire::Anthropic] {
                let backend = test_backend(base.into(), wire);
                let upstreams = Upstreams::new();
                let error = upstreams
                    .for_backend(&backend)
                    .dispatch(&client, &backend, Bytes::from_static(body), quick_deadlines())
                    .await
                    .err()
                    .expect("malformed base_url must be refused");
                let rendered = error.to_string();
                assert!(rendered.contains(expected), "{base} {wire:?}: {rendered}");
                assert!(!rendered.contains("secret"), "{base} {wire:?}: {rendered}");
            }
            let backend = test_backend(base.into(), Wire::OpenAi);
            let error = OpenAiCompatUpstream
                .open_stream(&client, &backend, Bytes::from_static(body))
                .await
                .expect_err("malformed base_url must be refused on streaming dispatch");
            let rendered = error.to_string();
            assert!(rendered.contains(expected), "{base} streaming: {rendered}");
            assert!(!rendered.contains("secret"), "{base} streaming: {rendered}");
        }
    }

    #[test]
    fn openai_endpoint_url_preserves_base_path_and_rejects_missing_host() {
        let with_v1 = upstream_endpoint_url(
            "https://example.test/v1",
            "/chat/completions",
            "OpenAI-compatible",
        )
        .expect("a base URL with /v1 keeps its path and appends the API suffix");
        assert_eq!(with_v1.as_str(), "https://example.test/v1/chat/completions");

        let trailing_slash = upstream_endpoint_url(
            "https://example.test/v1/",
            "/chat/completions",
            "OpenAI-compatible",
        )
        .expect("a trailing slash does not duplicate the path separator");
        assert_eq!(
            trailing_slash.as_str(),
            "https://example.test/v1/chat/completions"
        );

        assert!(
            upstream_endpoint_url("http:// ", "/chat/completions", "OpenAI-compatible").is_err(),
            "a trimmed base URL with no host must be refused"
        );
    }

    #[tokio::test]
    async fn upstream_client_refuses_redirects_without_replaying_credentials() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target.local_addr().unwrap();
        let target_hits = Arc::new(AtomicUsize::new(0));
        let hits = target_hits.clone();
        let target_task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = target.accept().await else {
                    break;
                };
                hits.fetch_add(1, Ordering::SeqCst);
                if socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                    )
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        let source = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source_addr = source.local_addr().unwrap();
        let source_task = tokio::spawn(async move {
            let (mut socket, _) = source.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0_u8; 4096];
            loop {
                let read = socket.read(&mut chunk).await.unwrap();
                assert!(read > 0, "client closed before sending a complete request");
                request.extend_from_slice(&chunk[..read]);
                let Some(header_end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                let content_length = {
                    let headers = String::from_utf8_lossy(&request[..header_end]);
                    headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            if name.eq_ignore_ascii_case("content-length") {
                                Some(value.trim().parse::<usize>().unwrap())
                            } else {
                                None
                            }
                        })
                        .unwrap_or(0)
                };
                if request.len() >= header_end + 4 + content_length {
                    break;
                }
            }
            let location = format!("http://{target_addr}/steal");
            let response = format!(
                "HTTP/1.1 307 Temporary Redirect\r\nlocation: {location}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        let config = crate::config::build(&thegn_core::config_model_proxy::ModelProxyConfig {
            enabled: true,
            ..Default::default()
        })
        .unwrap();
        let state = crate::state::AppState::new(
            config,
            Arc::new(std::sync::Mutex::new(
                thegn_core::db::Db::open_memory().unwrap(),
            )),
            crate::shared::now_ms(),
        );
        let sent = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            state
                .client
                .post(format!("http://{source_addr}/v1/messages"))
                .header("x-api-key", "fixture-secret")
                .body("{}")
                .send(),
        )
        .await
        .expect("redirect request must finish within the test bound");
        source_task.abort();
        target_task.abort();
        let error = match sent {
            Ok(_) => panic!("upstream redirect must fail dispatch"),
            Err(error) => error,
        };
        assert!(
            error.is_redirect(),
            "redirect must be refused as a redirect error: {error}"
        );
        assert_eq!(
            target_hits.load(Ordering::SeqCst),
            0,
            "redirect target must not receive the request or credentials"
        );
    }

    #[test]
    fn merges_anthropic_cache_tokens() {
        let raw: serde_json::Value = serde_json::from_slice(
            br#"{"usage":{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":40,"cache_creation_input_tokens":7,"cache_creation":{"ephemeral_5m_input_tokens":3,"ephemeral_1h_input_tokens":4}}}"#,
        )
        .unwrap();
        let mut openai = serde_json::json!({"usage":{"prompt_tokens":10,"completion_tokens":5}});
        merge_anthropic_cache_tokens(&raw, &mut openai);
        assert_eq!(openai["usage"]["cache_read_tokens"], 40);
        assert_eq!(openai["usage"]["cache_creation_tokens"], 7);
        assert_eq!(openai["usage"]["cache_write_5m_tokens"], 3);
        assert_eq!(openai["usage"]["cache_write_1h_tokens"], 4);

        let raw_without_aggregate: serde_json::Value = serde_json::from_slice(
            br#"{"usage":{"input_tokens":10,"output_tokens":5,"cache_creation":{"ephemeral_5m_input_tokens":3}}}"#,
        )
        .unwrap();
        let mut openai = serde_json::json!({"usage":{"prompt_tokens":13,"completion_tokens":5}});
        merge_anthropic_cache_tokens(&raw_without_aggregate, &mut openai);
        assert_eq!(openai["usage"]["cache_write_5m_tokens"], 3);
        assert!(openai["usage"].get("cache_creation_tokens").is_none());
    }

    #[test]
    fn shared_anthropic_response_preserves_cache_accounting() {
        let anthropic: serde_json::Value = serde_json::from_slice(
            br#"{
                "id": "msg_1",
                "stop_reason": "end_turn",
                "content": [{"type": "text", "text": "hello"}],
                "usage": {
                    "input_tokens": 10,
                    "output_tokens": 5,
                    "cache_read_input_tokens": 40,
                    "cache_creation_input_tokens": 7,
                    "cache_creation": {
                        "ephemeral_5m_input_tokens": 3,
                        "ephemeral_1h_input_tokens": 4
                    }
                }
            }"#,
        )
        .unwrap();
        let mut openai = translate::anthropic_to_openai_completion_from_value(
            &anthropic,
            "claude-x",
            1234,
        );
        merge_anthropic_cache_tokens(&anthropic, &mut openai);
        assert_eq!(openai["choices"][0]["message"]["content"], json!("hello"));
        // prompt = input 10 + aggregate creation 7 + cache read 40.
        assert_eq!(openai["usage"]["prompt_tokens"], json!(57));
        assert_eq!(openai["usage"]["completion_tokens"], json!(5));
        assert_eq!(openai["usage"]["total_tokens"], json!(62));
        assert_eq!(openai["usage"]["cache_read_tokens"], json!(40));
        assert_eq!(openai["usage"]["cache_creation_tokens"], json!(7));
        assert_eq!(openai["usage"]["cache_write_5m_tokens"], json!(3));
        assert_eq!(openai["usage"]["cache_write_1h_tokens"], json!(4));
    }
}
