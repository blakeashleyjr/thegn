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

use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use reqwest::Client;
use serde::Deserialize;

/// The device-flow client id Kaneo allowlists by default.
pub const DEFAULT_CLIENT_ID: &str = "kaneo-cli";

const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";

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

fn server_poll_interval(interval_secs: u64) -> Duration {
    Duration::from_secs(interval_secs.max(1))
}

fn bounded_poll_wait(interval: Duration, remaining: Duration) -> Duration {
    interval.min(remaining)
}

fn client() -> Client {
    Client::builder()
        .timeout(Duration::from_secs(10))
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
    let body = resp.text().await.unwrap_or_default();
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

/// Pure interpreter of a token-endpoint response (HTTP status + JSON body),
/// factored out so the OAuth error vocabulary is unit-tested without a live
/// server. A body that was not JSON arrives as `Value::Null`.
fn classify_token_response(status: reqwest::StatusCode, body: &serde_json::Value) -> TokenPoll {
    if status.is_success()
        && let Some(tok) = body.get("access_token").and_then(|t| t.as_str())
    {
        return TokenPoll::Token(tok.to_string());
    }
    match body.get("error").and_then(|e| e.as_str()) {
        Some("authorization_pending") => TokenPoll::Pending,
        Some("slow_down") => TokenPoll::SlowDown,
        Some("access_denied") => TokenPoll::Denied,
        Some("expired_token") => TokenPoll::Expired,
        Some(_) => TokenPoll::Other(format!("HTTP {status}: unexpected OAuth error")),
        // Never include server-controlled body content in a diagnostic.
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
    let started = Instant::now();
    let mut interval = server_poll_interval(interval_secs);
    let url = device_url(base_url, "token");
    let mut first = true;
    loop {
        if !first {
            let remaining = timeout.saturating_sub(started.elapsed());
            // The server's interval is a minimum. If it reaches the deadline,
            // wait only for expiry and do not issue another request.
            tokio::time::sleep(bounded_poll_wait(interval, remaining)).await;
        }
        first = false;
        if started.elapsed() >= timeout {
            bail!("device authorization timed out waiting for approval");
        }

        let remaining = timeout.saturating_sub(started.elapsed());
        let poll = async {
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
            let body = response
                .json::<serde_json::Value>()
                .await
                .unwrap_or(serde_json::Value::Null);
            Ok::<_, reqwest::Error>((status, body))
        };
        let resp = match tokio::time::timeout(remaining, poll).await {
            Ok(resp) => resp,
            Err(_) => bail!("device authorization timed out waiting for approval"),
        };
        let (status, body) = match resp {
            Ok(response) => response,
            // A transient network error: keep polling until the timeout.
            Err(_) => {
                on_wait();
                continue;
            }
        };
        match classify_token_response(status, &body) {
            TokenPoll::Token(t) => return Ok(t),
            TokenPoll::Pending => on_wait(),
            TokenPoll::SlowDown => {
                interval = slow_down_interval(interval);
                on_wait();
            }
            TokenPoll::Denied => bail!("device authorization was denied"),
            TokenPoll::Expired => bail!("device code expired; start login again"),
            TokenPoll::Other(msg) => bail!("device/token failed: {msg}"),
        }
    }
}

fn slow_down_interval(interval: Duration) -> Duration {
    interval.saturating_add(Duration::from_secs(5))
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::StatusCode;
    use serde_json::json;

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
            classify_token_response(StatusCode::BAD_REQUEST, &json!({ "error": "slow_down" })),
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
        // A 200 with no access_token but no error also falls through to Other.
        assert!(matches!(
            classify_token_response(StatusCode::OK, &json!({})),
            TokenPoll::Other(_)
        ));
    }

    #[test]
    fn unexpected_token_response_diagnostic_redacts_server_content() {
        let secret = "server-echoed-access-token";
        assert_eq!(
            classify_token_response(StatusCode::BAD_GATEWAY, &serde_json::Value::Null),
            TokenPoll::Other("HTTP 502 Bad Gateway: unexpected token response".into())
        );
        assert_eq!(
            classify_token_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "access_token": secret })
            ),
            TokenPoll::Other("HTTP 500 Internal Server Error: unexpected token response".into())
        );
        assert_eq!(
            classify_token_response(StatusCode::BAD_REQUEST, &json!({ "error": secret })),
            TokenPoll::Other("HTTP 400 Bad Request: unexpected OAuth error".into())
        );
    }

    /// A token endpoint that always answers with `error`.
    async fn token_server(
        error: &'static str,
    ) -> (
        String,
        tokio::task::JoinHandle<()>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use axum::routing::post;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let route_calls = std::sync::Arc::clone(&calls);
        let app = axum::Router::new().route(
            "/api/auth/device/token",
            post(move || {
                route_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move {
                    (
                        axum::http::StatusCode::BAD_REQUEST,
                        axum::Json(json!({ "error": error })),
                    )
                }
            }),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (base, server, calls)
    }

    #[tokio::test]
    async fn long_server_interval_does_not_overshoot_the_timeout() {
        let (base, server, calls) = token_server("slow_down").await;
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            poll_access_token(
                &base,
                DEFAULT_CLIENT_ID,
                "dc",
                3600,
                Duration::from_millis(300),
                || {},
            ),
        )
        .await
        .expect("poll must report the timeout instead of sleeping the full interval");
        let err = result.unwrap_err().to_string();
        assert!(err.contains("timed out"), "{err}");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        server.abort();
    }

    #[tokio::test]
    async fn slow_down_with_a_huge_server_interval_does_not_panic() {
        let (base, server, calls) = token_server("slow_down").await;
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            poll_access_token(
                &base,
                DEFAULT_CLIENT_ID,
                "dc",
                u64::MAX,
                Duration::from_millis(300),
                || {},
            ),
        )
        .await
        .expect("poll must finish within the timeout");
        let err = result.unwrap_err().to_string();
        assert!(err.contains("timed out"), "{err}");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        server.abort();
    }

    #[test]
    fn server_interval_and_slow_down_increment_are_preserved() {
        let interval = server_poll_interval(900);
        assert_eq!(bounded_poll_wait(interval, Duration::from_secs(1800)), interval);
        assert_eq!(slow_down_interval(interval), Duration::from_secs(905));
        assert_eq!(
            bounded_poll_wait(
                slow_down_interval(server_poll_interval(600)),
                Duration::from_secs(1800)
            ),
            Duration::from_secs(605)
        );
        assert_eq!(
            bounded_poll_wait(interval, Duration::from_secs(600)),
            Duration::from_secs(600)
        );
        assert_eq!(
            slow_down_interval(Duration::from_secs(u64::MAX)),
            Duration::new(u64::MAX, 999_999_999)
        );
    }

    #[tokio::test]
    async fn token_poll_timeout_covers_response_body_after_headers() {
        use axum::body::Body;
        use axum::response::IntoResponse;
        use axum::routing::post;
        use futures_util::StreamExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let route_calls = std::sync::Arc::clone(&calls);
        let app = axum::Router::new().route(
            "/api/auth/device/token",
            post(move || {
                route_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move {
                    let first = futures_util::stream::iter([Ok::<_, std::io::Error>(
                        r#"{"access_token":"late-token"}"#.as_bytes().to_vec(),
                    )]);
                    let stalled = futures_util::stream::pending::<
                        Result<Vec<u8>, std::io::Error>,
                    >();
                    (axum::http::StatusCode::OK, Body::from_stream(first.chain(stalled)))
                        .into_response()
                }
            }),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let result = tokio::time::timeout(
            Duration::from_secs(3),
            poll_access_token(
                &base,
                DEFAULT_CLIENT_ID,
                "dc",
                1,
                Duration::from_millis(300),
                || {},
            ),
        )
        .await
        .expect("authorization deadline should bound a stalled response body");
        let err = result.unwrap_err().to_string();
        assert!(err.contains("timed out"), "{err}");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        server.abort();
    }
}
