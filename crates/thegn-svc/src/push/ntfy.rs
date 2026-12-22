//! The ntfy publisher — POST a notification to `{server}/{topic}`.
//!
//! ntfy (`ntfy.sh`, self-hostable) is a store-and-forward pub/sub server: a
//! plain HTTP POST to a topic URL reaches every subscribed phone with no
//! inbound port and no companion app. The message is the request body; the
//! title, priority and tags ride headers.
//!
//! Request shaping is pure ([`NtfyPublisher::publish_url`], [`ntfy_priority`]);
//! [`NtfyPublisher::publish`] is a thin reqwest wrapper with a bounded retry.

use std::time::Duration;

use thegn_core::config::{PushConfig, PushKind};
use thegn_core::notification::Priority;
use thegn_core::seam::{Availability, BoxFuture, ProbeReport};

use super::{PushError, PushMessage, PushProvider};

/// Per-publish deadline. Bounds a hung POST so a stalled server can't wedge the
/// publisher worker; this overrides the shared client's default deadline.
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(10);
/// Total attempts (1 initial + up to 2 retries), then the message is dropped.
const MAX_ATTEMPTS: u32 = 3;
const RETRY_BACKOFF: Duration = Duration::from_millis(400);

/// An ntfy topic publisher.
pub struct NtfyPublisher {
    /// Server base, trailing slash trimmed, e.g. `"https://ntfy.sh"`.
    server: String,
    topic: String,
    /// Resolved bearer token (SecretRef expanded), or `None` for a public topic.
    token: Option<String>,
    client: reqwest::Client,
    /// Re-attempts this provider actually made (reported to the delivery view).
    retries: std::sync::atomic::AtomicU64,
}

impl NtfyPublisher {
    /// Build a publisher, failing closed when an explicitly configured token
    /// reference cannot be resolved. An intentionally empty token remains a
    /// public topic.
    pub fn new(cfg: &PushConfig) -> Result<Self, PushError> {
        let token = cfg
            .resolve_token()
            .map_err(|()| PushError::Other("ntfy auth token reference did not resolve".into()))?;
        Ok(NtfyPublisher {
            server: cfg.server.trim().trim_end_matches('/').to_string(),
            topic: cfg.topic.trim().to_string(),
            token,
            client: crate::provider::provider_http_client(),
            retries: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// The publish endpoint: `{server}/{topic}`.
    pub fn publish_url(&self) -> String {
        format!("{}/{}", self.server, self.topic)
    }

    async fn post_once(&self, msg: &PushMessage) -> Result<(), (PushError, bool)> {
        let tags = msg.tags.join(",");
        let mut req = self
            .client
            .post(self.publish_url())
            .timeout(PUBLISH_TIMEOUT)
            .header("Title", header_value(&msg.title))
            .header("Priority", ntfy_priority(msg.priority))
            .body(msg.body.clone());
        if !tags.is_empty() {
            req = req.header("Tags", header_value(&tags));
        }
        if let Some(token) = &self.token {
            req = req.header("Authorization", format!("Bearer {token}"));
        }
        match req.send().await {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    Ok(())
                } else {
                    let retry_after = resp
                        .headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|value| value.to_str().ok());
                    let (delay, exceeds_retry_budget) =
                        super::rate_limit::parse_retry_after_within_budget(retry_after);
                    let error = if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                        PushError::RateLimited(delay)
                    } else if status == reqwest::StatusCode::REQUEST_TIMEOUT {
                        // ntfy 408 was historically final; the shared classifier's
                        // transient policy must not broaden this provider's retries.
                        PushError::Other(format!("upstream returned {status}"))
                    } else {
                        super::classify_response(status, retry_after)
                    };
                    Err((error, exceeds_retry_budget))
                }
            }
            Err(e) => Err((super::transport_error(&e), false)),
        }
    }
}

impl PushProvider for NtfyPublisher {
    fn kind(&self) -> PushKind {
        PushKind::Ntfy
    }

    fn retries_made(&self) -> u64 {
        self.retries.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn publish<'a>(&'a self, msg: &'a PushMessage) -> BoxFuture<'a, Result<(), PushError>> {
        Box::pin(async move {
            let mut last = PushError::Other("no attempt made".into());
            for attempt in 0..MAX_ATTEMPTS {
                if attempt > 0 {
                    self.retries
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                match self.post_once(msg).await {
                    Ok(()) => return Ok(()),
                    // Preserve a server delay beyond the bounded retry window:
                    // retrying at the clamped value would still be too early.
                    Err((error @ PushError::RateLimited(_), true)) => return Err(error),
                    // Only transient failures are worth retrying; auth/4xx are final.
                    Err((e @ PushError::Transient(_), _)) => {
                        last = e;
                        if attempt + 1 < MAX_ATTEMPTS {
                            tokio::time::sleep(RETRY_BACKOFF * (attempt + 1)).await;
                        }
                    }
                    // 429: honour the bounded Retry-After instead of
                    // hammering the server on the transient backoff.
                    Err((e @ PushError::RateLimited(delay), _)) => {
                        last = e;
                        if attempt + 1 < MAX_ATTEMPTS {
                            tokio::time::sleep(delay).await;
                        }
                    }
                    Err((other, _)) => return Err(other),
                }
            }
            Err(last)
        })
    }

    fn probe(&self) -> ProbeReport {
        // A network provider: no offline round-trip (probes are cheap by
        // contract). Report the effective config so `doctor` shows where push
        // goes and whether a token is set.
        let avail = if self.topic.is_empty() || self.server.is_empty() {
            Availability::Unavailable("server/topic not configured".into())
        } else {
            Availability::Ready
        };
        ProbeReport::new("push", "ntfy", avail)
            .note(format!("publishes to {}", self.publish_url()))
            .note(if self.token.is_some() {
                "auth token: set"
            } else {
                "auth token: none (public topic)"
            })
            .note("network provider; not probed offline")
    }
}

/// Map thegn's priority onto ntfy's named priority scale.
/// `Alert → high`, `Notice → default`, `Info → low`.
pub fn ntfy_priority(p: Priority) -> &'static str {
    match p {
        Priority::Alert => "high",
        Priority::Notice => "default",
        Priority::Info => "low",
    }
}

/// Strip control characters (CR/LF especially) from a header value: ntfy header
/// fields are single-line, and a newline in a notification message must never
/// split into a spoofed second header.
fn header_value(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn publisher(server: &str, topic: &str, token: Option<&str>) -> NtfyPublisher {
        NtfyPublisher {
            server: server.trim_end_matches('/').to_string(),
            topic: topic.to_string(),
            token: token.map(str::to_string),
            client: crate::provider::provider_http_client(),
            retries: std::sync::atomic::AtomicU64::new(0),
        }
    }

    #[test]
    fn publish_url_joins_server_and_topic() {
        let p = publisher("https://ntfy.sh/", "thegn-alerts", None);
        assert_eq!(p.publish_url(), "https://ntfy.sh/thegn-alerts");
    }

    #[test]
    fn new_refuses_an_unresolved_token_reference_but_keeps_public_topics() {
        let unresolved = PushConfig {
            server: "https://ntfy.sh".into(),
            topic: "alerts".into(),
            token: "env:THEGN_NTFY_TOKEN_UNSET_6291".into(),
            ..Default::default()
        };
        let error = NtfyPublisher::new(&unresolved)
            .err()
            .expect("unresolved ref must fail closed");
        assert!(!error.to_string().contains("THEGN_NTFY_TOKEN_UNSET_6291"));
        assert!(!error.to_string().contains("env:"));

        let public = PushConfig {
            topic: "alerts".into(),
            ..Default::default()
        };
        assert!(NtfyPublisher::new(&public).is_ok());
    }

    #[test]
    fn priority_mapping() {
        assert_eq!(ntfy_priority(Priority::Alert), "high");
        assert_eq!(ntfy_priority(Priority::Notice), "default");
        assert_eq!(ntfy_priority(Priority::Info), "low");
    }

    #[test]
    fn header_value_strips_newlines_to_prevent_injection() {
        assert_eq!(header_value("hello\r\nX-Evil: 1"), "helloX-Evil: 1");
        assert_eq!(header_value("  spaced  "), "spaced");
    }

    #[tokio::test]
    async fn too_many_requests_is_rate_limited_and_honours_retry_after() {
        use axum::Router;
        use axum::routing::post;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use thegn_core::seam::{ErrorClass, SeamError};

        let hits = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&hits);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route(
                    "/t",
                    post(move || {
                        seen.fetch_add(1, Ordering::SeqCst);
                        async {
                            (
                                axum::http::StatusCode::TOO_MANY_REQUESTS,
                                [("retry-after", "0")],
                                "slow down",
                            )
                        }
                    }),
                ),
            )
            .await
            .unwrap();
        });
        let p = publisher(&format!("http://{address}"), "t", None);
        let msg = PushMessage {
            title: "t".into(),
            body: "b".into(),
            priority: Priority::Notice,
            tags: Vec::new(),
        };
        let error = p.publish(&msg).await.expect_err("429 must fail");
        assert_eq!(error.class(), ErrorClass::RateLimited, "{error}");
        assert_eq!(hits.load(Ordering::SeqCst), MAX_ATTEMPTS as usize);
        server.abort();
    }

    #[tokio::test]
    async fn over_budget_retry_after_drops_without_a_second_post() {
        use axum::Router;
        use axum::routing::post;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use thegn_core::seam::{ErrorClass, SeamError};

        let hits = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&hits);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route(
                    "/t",
                    post(move || {
                        seen.fetch_add(1, Ordering::SeqCst);
                        async {
                            (
                                axum::http::StatusCode::TOO_MANY_REQUESTS,
                                [("retry-after", "120")],
                                "slow down",
                            )
                        }
                    }),
                ),
            )
            .await
            .unwrap();
        });
        let p = publisher(&format!("http://{address}"), "t", None);
        let msg = PushMessage {
            title: "t".into(),
            body: "b".into(),
            priority: Priority::Notice,
            tags: Vec::new(),
        };

        let error = p.publish(&msg).await.expect_err("429 must fail");
        assert_eq!(error.class(), ErrorClass::RateLimited, "{error}");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[tokio::test]
    async fn in_budget_retry_after_delays_the_next_post() {
        use axum::Router;
        use axum::routing::post;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let hits = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&hits);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route(
                    "/t",
                    post(move || {
                        let attempt = seen.fetch_add(1, Ordering::SeqCst);
                        async move {
                            if attempt == 0 {
                                (
                                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                                    [("retry-after", "1")],
                                    "slow down",
                                )
                            } else {
                                (axum::http::StatusCode::OK, [("retry-after", "")], "ok")
                            }
                        }
                    }),
                ),
            )
            .await
            .unwrap();
        });
        let p = publisher(&format!("http://{address}"), "t", None);
        let msg = PushMessage {
            title: "t".into(),
            body: "b".into(),
            priority: Priority::Notice,
            tags: Vec::new(),
        };
        let start = tokio::time::Instant::now();

        p.publish(&msg).await.expect("second POST succeeds");
        assert!(start.elapsed() >= Duration::from_millis(900));
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        server.abort();
    }

    #[tokio::test]
    async fn request_timeout_is_final_for_ntfy() {
        use axum::Router;
        use axum::routing::post;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use thegn_core::seam::{ErrorClass, SeamError};

        let hits = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&hits);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route(
                    "/t",
                    post(move || {
                        seen.fetch_add(1, Ordering::SeqCst);
                        async { (axum::http::StatusCode::REQUEST_TIMEOUT, "timed out") }
                    }),
                ),
            )
            .await
            .unwrap();
        });
        let p = publisher(&format!("http://{address}"), "t", None);
        let msg = PushMessage {
            title: "t".into(),
            body: "b".into(),
            priority: Priority::Notice,
            tags: Vec::new(),
        };

        assert_eq!(
            p.publish(&msg).await.expect_err("408 must fail").class(),
            ErrorClass::Other
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[test]
    fn probe_reports_url_and_token_state() {
        let p = publisher("https://ntfy.sh", "t", Some("tok"));
        let r = p.probe();
        assert_eq!(r.seam, "push");
        assert_eq!(r.id, "ntfy");
        assert!(r.availability.is_ready());
        assert!(r.notes.iter().any(|n| n.contains("ntfy.sh/t")));
        assert!(r.notes.iter().any(|n| n.contains("token: set")));
        // No topic ⇒ unavailable.
        let p = publisher("https://ntfy.sh", "", None);
        assert!(p.probe().availability.is_unavailable());
    }
}
