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

/// A normalized backend reply in OpenAI shape. `headers` carries the upstream
/// response headers for cost / Retry-After extraction (see [`crate::headers`]).
pub struct BackendResponse {
    pub status: u16,
    pub body: Vec<u8>,
    pub headers: reqwest::header::HeaderMap,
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
        body_openai: &'a [u8],
        deadlines: DispatchDeadlines,
    ) -> BoxFuture<'a, Result<BackendResponse>>;
    /// Opens a live streaming upstream response (OpenAI SSE). Adapters without
    /// `caps().streaming` return an error and the router uses buffered synthesis.
    fn open_stream<'a>(
        &'a self,
        client: &'a reqwest::Client,
        backend: &'a Backend,
        body: &'a [u8],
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
        body: &'a [u8],
        deadlines: DispatchDeadlines,
    ) -> BoxFuture<'a, Result<BackendResponse>> {
        Box::pin(async move {
            let url = format!(
                "{}/chat/completions",
                backend.base_url.trim_end_matches('/')
            );
            let req = openai_compat_request(client, backend, &url, body);
            let resp = tokio::time::timeout(deadlines.first_byte, req.send())
                .await
                .map_err(|_| anyhow::Error::new(DispatchTimeout::FirstByte))?
                .with_context(|| format!("POST {url}"))?;
            let status = resp.status().as_u16();
            let headers = resp.headers().clone();
            let mut stream = resp.bytes_stream();
            let mut bytes = Vec::new();
            let body_cap = if (200..300).contains(&status) {
                usize::MAX
            } else {
                64 * 1024
            };
            while bytes.len() < body_cap {
                match tokio::time::timeout(deadlines.idle, stream.next()).await {
                    Err(_) => return Err(anyhow::Error::new(DispatchTimeout::Idle)),
                    Ok(None) => break,
                    Ok(Some(Err(error))) => return Err(error).context("read upstream body"),
                    Ok(Some(Ok(chunk))) => {
                        let remaining = body_cap - bytes.len();
                        bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                    }
                }
            }
            Ok(BackendResponse {
                status,
                body: bytes,
                headers,
            })
        })
    }
    fn open_stream<'a>(
        &'a self,
        client: &'a reqwest::Client,
        backend: &'a Backend,
        body: &'a [u8],
    ) -> BoxFuture<'a, Result<reqwest::Response>> {
        Box::pin(async move {
            let url = format!(
                "{}/chat/completions",
                backend.base_url.trim_end_matches('/')
            );
            openai_compat_request(client, backend, &url, body)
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
        body: &'a [u8],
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
            let mut stream = resp.bytes_stream();
            let mut bytes = Vec::new();
            let body_cap = if (200..300).contains(&status) {
                usize::MAX
            } else {
                64 * 1024
            };
            while bytes.len() < body_cap {
                match tokio::time::timeout(deadlines.idle, stream.next()).await {
                    Err(_) => return Err(anyhow::Error::new(DispatchTimeout::Idle)),
                    Ok(None) => break,
                    Ok(Some(Err(error))) => return Err(error).context("read Azure OpenAI body"),
                    Ok(Some(Ok(chunk))) => {
                        let remaining = body_cap - bytes.len();
                        bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                    }
                }
            }
            Ok(BackendResponse {
                status,
                body: bytes,
                headers,
            })
        })
    }
    fn open_stream<'a>(
        &'a self,
        client: &'a reqwest::Client,
        backend: &'a Backend,
        body: &'a [u8],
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
    body: &[u8],
) -> reqwest::RequestBuilder {
    let req = client.post(url).header("content-type", "application/json");
    if !backend.api_key.is_empty() {
        req.bearer_auth(&backend.api_key).body(body.to_vec())
    } else {
        req.body(body.to_vec())
    }
}

fn azure_openai_request(
    client: &reqwest::Client,
    backend: &Backend,
    url: &str,
    body: &[u8],
) -> Result<reqwest::RequestBuilder> {
    anyhow::ensure!(
        !backend.api_key.trim().is_empty(),
        "Azure OpenAI API key could not be resolved"
    );
    Ok(client
        .post(url)
        .header("content-type", "application/json")
        .header("api-key", &backend.api_key)
        .body(body.to_vec()))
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
        body_openai: &'a [u8],
        deadlines: DispatchDeadlines,
    ) -> BoxFuture<'a, Result<BackendResponse>> {
        Box::pin(async move {
            // OpenAI → Anthropic, forcing non-streaming upstream.
            let anthropic_body = translate::openai_to_anthropic(
                &translate::openai_request_without_stream(body_openai),
                &backend.model,
            )
            .context("translate request to anthropic")?;
            let url = format!("{}/messages", backend.base_url.trim_end_matches('/'));
            let req = client
                .post(&url)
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
            let mut stream = resp.bytes_stream();
            let mut raw = Vec::new();
            let body_cap = if (200..300).contains(&status) {
                usize::MAX
            } else {
                64 * 1024
            };
            while raw.len() < body_cap {
                match tokio::time::timeout(deadlines.idle, stream.next()).await {
                    Err(_) => return Err(anyhow::Error::new(DispatchTimeout::Idle)),
                    Ok(None) => break,
                    Ok(Some(Err(error))) => return Err(error).context("read anthropic body"),
                    Ok(Some(Ok(chunk))) => {
                        let remaining = body_cap - raw.len();
                        raw.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                    }
                }
            }
            if !(200..300).contains(&status) {
                // Pass the upstream error through unchanged so the router classifies it.
                return Ok(BackendResponse {
                    status,
                    body: raw,
                    headers,
                });
            }
            let mut openai =
                translate::anthropic_to_openai_completion(&raw, &backend.model, now_unix())
                    .context("translate anthropic response to openai")?;
            // Thread Anthropic cache-token counts into the OpenAI usage block so
            // accounting sees them (translate keeps only prompt/completion).
            merge_anthropic_cache_tokens(&raw, &mut openai);
            Ok(BackendResponse {
                status,
                body: serde_json::to_vec(&openai)?,
                headers,
            })
        })
    }
    fn open_stream<'a>(
        &'a self,
        _client: &'a reqwest::Client,
        _backend: &'a Backend,
        _body: &'a [u8],
    ) -> BoxFuture<'a, Result<reqwest::Response>> {
        Box::pin(async move {
            anyhow::bail!("anthropic upstream does not support live streaming (buffered synthesis)")
        })
    }
}

/// Copies Anthropic `usage.cache_read_input_tokens` /
/// `cache_creation_input_tokens` into the translated OpenAI `usage` object under
/// the keys the router's usage parser reads.
fn merge_anthropic_cache_tokens(anthropic_raw: &[u8], openai: &mut serde_json::Value) {
    let Ok(a): Result<serde_json::Value, _> = serde_json::from_slice(anthropic_raw) else {
        return;
    };
    let Some(usage) = a.get("usage") else { return };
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
        let response = AzureOpenAiUpstream
            .open_stream(&reqwest::Client::new(), &backend, b"{}")
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(
            response.bytes().await.unwrap().as_ref(),
            fixture["stream_body"].as_str().unwrap().as_bytes()
        );
        let dispatched = AzureOpenAiUpstream
            .dispatch(
                &reqwest::Client::new(),
                &backend,
                b"{}",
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
        let error = azure_openai_request(
            &reqwest::Client::new(),
            &backend,
            "https://resource.openai.azure.com/openai/deployments/m/chat/completions?api-version=2024-10-21",
            b"{}",
        )
        .expect_err("unresolved Azure credentials must fail closed");
        assert!(error.to_string().contains("API key could not be resolved"));
    }

    #[test]
    fn merges_anthropic_cache_tokens() {
        let raw = br#"{"usage":{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":40,"cache_creation_input_tokens":7,"cache_creation":{"ephemeral_5m_input_tokens":3,"ephemeral_1h_input_tokens":4}}}"#;
        let mut openai = serde_json::json!({"usage":{"prompt_tokens":10,"completion_tokens":5}});
        merge_anthropic_cache_tokens(raw, &mut openai);
        assert_eq!(openai["usage"]["cache_read_tokens"], 40);
        assert_eq!(openai["usage"]["cache_creation_tokens"], 7);
        assert_eq!(openai["usage"]["cache_write_5m_tokens"], 3);
        assert_eq!(openai["usage"]["cache_write_1h_tokens"], 4);

        let raw_without_aggregate = br#"{"usage":{"input_tokens":10,"output_tokens":5,"cache_creation":{"ephemeral_5m_input_tokens":3}}}"#;
        let mut openai = serde_json::json!({"usage":{"prompt_tokens":13,"completion_tokens":5}});
        merge_anthropic_cache_tokens(raw_without_aggregate, &mut openai);
        assert_eq!(openai["usage"]["cache_write_5m_tokens"], 3);
        assert!(openai["usage"].get("cache_creation_tokens").is_none());
    }
}
