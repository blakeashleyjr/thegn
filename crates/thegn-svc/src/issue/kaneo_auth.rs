//! Kaneo OAuth 2.0 device-authorization flow — the engine behind
//! `thegn kaneo login`.
//!
//! Ported from Kaneo's own CLI/MCP reference (`packages/mcp/src/auth/
//! device-flow.ts`). Two steps against `{base_url}/api/auth/device/*`:
//!   1. `POST /device/code` `{ client_id }` → a `user_code` + `verification_uri`
//!      the user opens in a browser to approve.
//!   2. Poll `POST /device/token` (device-code grant) until it returns an
//!      `access_token` (or a terminal error).
//!
//! The default `client_id` `kaneo-cli` is allowlisted by Kaneo out of the box
//! (`DEVICE_AUTH_CLIENT_IDS` defaults to `kaneo-cli,kaneo-mcp`).

use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use reqwest::Client;
use serde::Deserialize;

use crate::http::{BodyReadError, read_bounded_response};

/// The device-flow client id Kaneo allowlists by default.
pub const DEFAULT_CLIENT_ID: &str = "kaneo-cli";

const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";

/// Per-request timeout of the device-flow client.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Largest device-flow response body buffered in memory. The real payloads are
/// a few hundred bytes; the server is whatever origin the user configured.
const MAX_DEVICE_RESPONSE_BYTES: usize = 64 * 1024;

/// `POST /device/code` response.
#[derive(Debug, Clone, Deserialize)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    /// A URL with the code pre-filled, when the server provides one.
    #[serde(default)]
    pub verification_uri_complete: Option<String>,
    /// Seconds to wait between polls (default 5 when the server omits it).
    #[serde(default = "default_interval")]
    pub interval: u64,
    /// Seconds until the device code expires.
    #[serde(default)]
    pub expires_in: u64,
}

fn default_interval() -> u64 {
    5
}

fn client() -> Client {
    crate::reqwest_client_builder()
        .timeout(REQUEST_TIMEOUT)
        .connect_timeout(Duration::from_secs(5))
        .build()
        .unwrap_or_default()
}

fn device_url(base_url: &str, leaf: &str) -> String {
    format!("{}/api/auth/device/{leaf}", base_url.trim_end_matches('/'))
}

/// Step 1: request a device + user code.
pub async fn request_device_code(base_url: &str, client_id: &str) -> Result<DeviceCode> {
    let resp = client()
        .post(device_url(base_url, "code"))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .json(&serde_json::json!({ "client_id": client_id }))
        .send()
        .await?;
    let status = resp.status();
    let read_deadline = tokio::time::Instant::now() + REQUEST_TIMEOUT;
    let body = match read_bounded_response(resp, read_deadline, MAX_DEVICE_RESPONSE_BYTES).await {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(BodyReadError::Limit) => bail!(
            "device/code: response body exceeds {MAX_DEVICE_RESPONSE_BYTES} bytes (HTTP {status})"
        ),
        Err(_) => String::new(),
    };
    if !status.is_success() {
        bail!("device/code failed (HTTP {status}): {body}");
    }
    let code: DeviceCode = serde_json::from_str(&body)
        .map_err(|e| anyhow!("device/code: unexpected response ({e}): {body}"))?;
    if code.device_code.is_empty() || code.user_code.is_empty() || code.verification_uri.is_empty()
    {
        bail!("device/code: missing device_code/user_code/verification_uri: {body}");
    }
    Ok(code)
}

/// Classification of one `POST /device/token` poll response.
#[derive(Debug, PartialEq, Eq)]
enum TokenPoll {
    Token(String),
    Pending,
    SlowDown,
    Denied,
    Expired,
    Other(String),
}

/// Pure interpreter of a token-endpoint response body (status + JSON), factored
/// out so the OAuth error vocabulary is unit-tested without a live server.
fn classify_token_response(status: reqwest::StatusCode, body: &serde_json::Value) -> TokenPoll {
    if status.is_success()
        && let Some(tok) = body.get("access_token").and_then(|t| t.as_str())
    {
        return TokenPoll::Token(tok.to_string());
    }
    match body
        .get("error")
        .and_then(|e| e.as_str())
        .map(str::trim)
        .filter(|code| !code.is_empty())
    {
        Some("authorization_pending") => TokenPoll::Pending,
        Some("slow_down") => TokenPoll::SlowDown,
        Some("access_denied") => TokenPoll::Denied,
        Some("expired_token") => TokenPoll::Expired,
        // Never include server-controlled response content in a diagnostic.
        Some(_) => TokenPoll::Other(format!("HTTP {status}: unexpected OAuth error")),
        None => TokenPoll::Other(format!("HTTP {status}: unexpected token response")),
    }
}

/// Step 2: poll the token endpoint until the user approves (returns the access
/// token), the request is denied/expired, or `timeout` elapses.
///
/// `on_wait` is invoked once per pending poll so the caller can show progress.
pub async fn poll_access_token(
    base_url: &str,
    client_id: &str,
    device_code: &str,
    interval_secs: u64,
    timeout: Duration,
    mut on_wait: impl FnMut(),
) -> Result<String> {
    let http = client();
    let deadline = tokio::time::Instant::now() + timeout;
    let mut interval = Duration::from_secs(interval_secs.max(1));
    let url = device_url(base_url, "token");
    let mut first = true;
    // The last transient server error, kept for the timeout message.
    let mut last_server_error: Option<reqwest::StatusCode> = None;
    loop {
        if !first
            && tokio::time::timeout_at(deadline, tokio::time::sleep(interval))
                .await
                .is_err()
        {
            return Err(device_timeout_error(last_server_error));
        }
        first = false;
        if tokio::time::Instant::now() >= deadline {
            return Err(device_timeout_error(last_server_error));
        }

        let resp = tokio::time::timeout_at(deadline, async {
            let response = http
                .post(&url)
                .header("Content-Type", "application/json")
                .header("Accept", "application/json")
                .json(&serde_json::json!({
                    "grant_type": DEVICE_GRANT,
                    "device_code": device_code,
                    "client_id": client_id,
                }))
                .send()
                .await?;
            let status = response.status();
            let body = read_bounded_response(response, deadline, MAX_DEVICE_RESPONSE_BYTES).await;
            Ok::<_, reqwest::Error>((status, body))
        })
        .await;
        // The shared body reader uses the same deadline, so it can report a
        // timeout before the outer timeout fires. Check the absolute deadline
        // before interpreting any poll result.
        if tokio::time::Instant::now() >= deadline {
            return Err(device_timeout_error(last_server_error));
        }
        let (status, body) = match resp {
            Err(_) => return Err(device_timeout_error(last_server_error)),
            // A transient network error: keep polling until the timeout.
            Ok(Err(_)) => {
                on_wait();
                continue;
            }
            Ok(Ok((status, body))) => (status, body),
        };
        let (value, oversized) = match body {
            Ok(bytes) => (
                serde_json::from_slice::<serde_json::Value>(&bytes)
                    .unwrap_or(serde_json::Value::Null),
                false,
            ),
            Err(BodyReadError::Timeout) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(device_timeout_error(last_server_error));
                }
                on_wait();
                continue;
            }
            Err(BodyReadError::Limit) => (serde_json::Value::Null, true),
            Err(BodyReadError::Network(_)) => (serde_json::Value::Null, false),
        };
        // A 5xx without an OAuth `error` code (e.g. a reverse proxy's
        // 502/503) is transient like a network error: keep polling.
        let oauth_error = value
            .get("error")
            .and_then(|error| error.as_str())
            .map(str::trim)
            .filter(|code| !code.is_empty());
        if status.is_server_error() && oauth_error.is_none() {
            last_server_error = Some(status);
            on_wait();
            continue;
        }
        let poll = if oversized {
            TokenPoll::Other(format!(
                "HTTP {status}: unexpected token response \
                 (body exceeds {MAX_DEVICE_RESPONSE_BYTES} bytes)"
            ))
        } else {
            classify_token_response(status, &value)
        };
        match poll {
            TokenPoll::Token(t) => return Ok(t),
            TokenPoll::Pending => on_wait(),
            TokenPoll::SlowDown => {
                interval = interval.saturating_add(Duration::from_secs(5));
                on_wait();
            }
            TokenPoll::Denied => bail!("device authorization was denied"),
            TokenPoll::Expired => bail!("device code expired; start login again"),
            TokenPoll::Other(msg) => bail!("device/token failed: {msg}"),
        }
    }
}

fn device_timeout_error(last_server_error: Option<reqwest::StatusCode>) -> anyhow::Error {
    match last_server_error {
        Some(status) => anyhow!(
            "device authorization timed out waiting for approval \
             (last server error: HTTP {status})"
        ),
        None => anyhow!("device authorization timed out waiting for approval"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Serve `/api/auth/device/token` from a script: each poll takes the next
    /// `(status, body)` and the last one repeats.
    async fn token_server(
        script: Vec<(u16, serde_json::Value)>,
    ) -> (
        String,
        tokio::task::JoinHandle<()>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use axum::http::StatusCode;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let polls = Arc::new(AtomicUsize::new(0));
        let route_polls = Arc::clone(&polls);
        let script = Arc::new(script);
        let app = axum::Router::new().route(
            "/api/auth/device/token",
            axum::routing::post(move || {
                let script = Arc::clone(&script);
                let n = route_polls.fetch_add(1, Ordering::SeqCst);
                async move {
                    let (status, body) = script[n.min(script.len() - 1)].clone();
                    (StatusCode::from_u16(status).unwrap(), axum::Json(body))
                }
            }),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{address}"), server, polls)
    }

    #[tokio::test]
    async fn transient_5xx_without_oauth_error_keeps_polling() {
        let (base, server, polls) = token_server(vec![
            (502, json!({ "error": "" })),
            (503, json!({ "error": "  " })),
            (200, json!({ "access_token": "tok" })),
        ])
        .await;
        let token = poll_access_token(&base, "kaneo-cli", "dc", 1, Duration::from_secs(30), || {})
            .await
            .unwrap();
        assert_eq!(token, "tok");
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 3);
        server.abort();
    }

    #[tokio::test]
    async fn long_poll_interval_is_bounded_by_deadline_and_reports_last_server_error() {
        let (base, server, polls) = token_server(vec![(503, json!({}))]).await;
        let started = tokio::time::Instant::now();
        let error = poll_access_token(
            &base,
            "kaneo-cli",
            "dc",
            60,
            Duration::from_millis(150),
            || {},
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("last server error: HTTP 503"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 1);
        server.abort();
    }

    #[tokio::test]
    async fn persistent_5xx_times_out_reporting_the_http_status() {
        let (base, server, _) = token_server(vec![(503, json!({}))]).await;
        let error = poll_access_token(
            &base,
            "kaneo-cli",
            "dc",
            1,
            Duration::from_millis(1500),
            || {},
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("timed out"), "{error}");
        assert!(error.contains("503"), "{error}");
        server.abort();
    }

    #[tokio::test]
    async fn oauth_error_in_a_5xx_is_still_terminal() {
        let (base, server, polls) =
            token_server(vec![(500, json!({ "error": "access_denied" }))]).await;
        let error = poll_access_token(&base, "kaneo-cli", "dc", 1, Duration::from_secs(30), || {})
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("denied"), "{error}");
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 1);
        server.abort();
    }

    /// Serve one fixed `(status, body)` for every device-flow route.
    async fn fixed_server(status: u16, body: String) -> (String, tokio::task::JoinHandle<()>) {
        use axum::http::StatusCode;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = axum::Router::new().fallback(axum::routing::any(move || {
            let body = body.clone();
            async move {
                (
                    StatusCode::from_u16(status).unwrap(),
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    body,
                )
            }
        }));
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{address}"), server)
    }

    #[tokio::test]
    async fn oversized_device_code_response_is_refused_not_buffered() {
        // Regression: the whole body used to be buffered and echoed into the error.
        let (base, server) = fixed_server(500, "x".repeat(MAX_DEVICE_RESPONSE_BYTES * 4)).await;
        let error = request_device_code(&base, "kaneo-cli")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("exceeds"),
            "{}",
            &error[..error.len().min(200)]
        );
        assert!(error.len() < 200, "error carried {} bytes", error.len());
        server.abort();
    }

    #[tokio::test]
    async fn small_device_code_error_body_is_still_reported() {
        let (base, server) = fixed_server(403, r#"{"error":"invalid_client"}"#.into()).await;
        let error = request_device_code(&base, "nope")
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("HTTP 403"), "{error}");
        assert!(error.contains("invalid_client"), "{error}");
        server.abort();
    }

    #[tokio::test]
    async fn oversized_token_response_is_not_buffered_or_accepted() {
        // Regression: an unbounded body was parsed in full on every poll.
        let body = json!({
            "access_token": "tok",
            "padding": "x".repeat(MAX_DEVICE_RESPONSE_BYTES * 4),
        })
        .to_string();
        let (base, server) = fixed_server(200, body).await;
        let error = poll_access_token(&base, "kaneo-cli", "dc", 1, Duration::from_secs(30), || {})
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("unexpected token response"), "{error}");
        assert!(error.contains("HTTP 200"), "{error}");
        assert!(!error.contains("access_token"), "{error}");
        assert!(!error.contains("xxxx"), "{error}");
        assert!(error.len() < 200, "diagnostic carried {} bytes", error.len());
        server.abort();
    }

    /// Serve one transient 503, then HTTP 200 headers with a body that stalls
    /// until the caller's deadline.
    async fn transient_then_stalled_token_server() -> (String, tokio::task::JoinHandle<()>) {
        use axum::body::Body;
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        use futures_util::StreamExt as _;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let polls = Arc::new(AtomicUsize::new(0));
        let route_polls = Arc::clone(&polls);
        let app = axum::Router::new().route(
            "/api/auth/device/token",
            axum::routing::post(move || {
                let n = route_polls.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n == 0 {
                        return (StatusCode::SERVICE_UNAVAILABLE, axum::Json(json!({})))
                            .into_response();
                    }
                    let first = futures_util::stream::once(async {
                        Ok::<_, std::io::Error>(b"{".to_vec())
                    });
                    let stalled =
                        futures_util::stream::pending::<Result<Vec<u8>, std::io::Error>>();
                    let mut response = (StatusCode::OK, Body::from_stream(first.chain(stalled)))
                        .into_response();
                    response.headers_mut().insert(
                        reqwest::header::CONTENT_TYPE,
                        axum::http::HeaderValue::from_static("application/json"),
                    );
                    response
                }
            }),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{address}"), server)
    }

    #[tokio::test]
    async fn stalled_token_body_times_out_instead_of_reporting_an_unexpected_response() {
        // Regression: the shared body reader times out at the poll deadline and
        // used to be flattened to a null body, reporting an unexpected response
        // instead of the authorization timeout and its last server error.
        let (base, server) = transient_then_stalled_token_server().await;
        let error = poll_access_token(
            &base,
            "kaneo-cli",
            "dc",
            1,
            Duration::from_millis(1500),
            || {},
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("timed out"), "{error}");
        assert!(error.contains("last server error: HTTP 503"), "{error}");
        assert!(!error.contains("unexpected"), "{error}");
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[test]
    fn device_url_normalizes_trailing_slash() {
        assert_eq!(
            device_url("https://k.example.com/", "code"),
            "https://k.example.com/api/auth/device/code"
        );
        assert_eq!(
            device_url("https://k.example.com", "token"),
            "https://k.example.com/api/auth/device/token"
        );
    }

    #[test]
    fn device_code_deserializes_with_defaults() {
        let c: DeviceCode = serde_json::from_value(json!({
            "device_code": "dc", "user_code": "WXYZ-1234",
            "verification_uri": "https://k/device"
        }))
        .unwrap();
        assert_eq!(c.interval, 5, "interval defaults to 5");
        assert_eq!(c.expires_in, 0);
        assert!(c.verification_uri_complete.is_none());
    }

    #[test]
    fn classify_covers_the_oauth_vocabulary() {
        use reqwest::StatusCode;

        assert_eq!(
            classify_token_response(StatusCode::OK, &json!({ "access_token": "tok" })),
            TokenPoll::Token("tok".into())
        );
        // A 4xx with a pending error is a keep-polling signal, not a failure.
        assert_eq!(
            classify_token_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "authorization_pending" })
            ),
            TokenPoll::Pending
        );
        assert_eq!(
            classify_token_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "slow_down" })
            ),
            TokenPoll::SlowDown
        );
        assert_eq!(
            classify_token_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "access_denied" })
            ),
            TokenPoll::Denied
        );
        assert_eq!(
            classify_token_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "expired_token" })
            ),
            TokenPoll::Expired
        );
        // An unknown error and an empty body both surface as Other.
        assert!(matches!(
            classify_token_response(StatusCode::BAD_REQUEST, &json!({ "error": "weird" })),
            TokenPoll::Other(_)
        ));
        assert!(matches!(
            classify_token_response(StatusCode::BAD_REQUEST, &json!({})),
            TokenPoll::Other(_)
        ));
        // A 200 with no access_token but no error also falls through to Other,
        // keeping the HTTP status in the fixed diagnostic.
        match classify_token_response(StatusCode::OK, &json!({})) {
            TokenPoll::Other(message) => {
                assert!(message.contains("HTTP 200"), "{message}");
                assert!(message.contains("unexpected token response"), "{message}");
            }
            other => panic!("expected an unexpected-response classification, got {other:?}"),
        }
    }
}
