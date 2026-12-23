//! The isolated health probe listener for `thegn serve`.
//!
//! This router deliberately shares nothing with the control API: it has exactly
//! two unauthenticated routes, `GET /health` (liveness) and `GET /ready`
//! (readiness), and no fallback, browser bundle, pairing page, or gRPC service.
//! A private-network probe can therefore never reach a privileged control route
//! or a pairing credential.
//!
//! Readiness is evaluated off the event loop because the database probe runs a
//! real SQLite query. The daemon and relay probes read live state only.

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};

/// One dependency's readiness result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Check {
    ready: bool,
    configured: bool,
    reason: Option<String>,
}

impl Check {
    pub(crate) fn ready() -> Self {
        Self {
            ready: true,
            configured: true,
            reason: None,
        }
    }

    pub(crate) fn disabled() -> Self {
        Self {
            ready: true,
            configured: false,
            reason: None,
        }
    }

    pub(crate) fn failed(reason: impl Into<String>) -> Self {
        Self {
            ready: false,
            configured: true,
            reason: Some(reason.into()),
        }
    }

    fn as_json(&self) -> serde_json::Value {
        let mut value = serde_json::Map::new();
        value.insert("ready".into(), serde_json::Value::Bool(self.ready));
        if !self.configured {
            value.insert("configured".into(), serde_json::Value::Bool(false));
        }
        if let Some(reason) = &self.reason {
            value.insert("reason".into(), serde_json::Value::String(reason.clone()));
        }
        serde_json::Value::Object(value)
    }
}

/// A readiness probe for one dependency.
pub(crate) type Probe = Arc<dyn Fn() -> Check + Send + Sync>;

pub(crate) fn probe(check: impl Fn() -> Check + Send + Sync + 'static) -> Probe {
    Arc::new(check)
}

#[derive(Clone)]
pub(crate) struct HealthState {
    db: Probe,
    daemon: Probe,
    relay: Probe,
}

impl HealthState {
    pub(crate) fn new(db: Probe, daemon: Probe, relay: Probe) -> Self {
        Self { db, daemon, relay }
    }

    fn evaluate(&self) -> (bool, serde_json::Value) {
        let db = (self.db)();
        let daemon = (self.daemon)();
        let relay = (self.relay)();
        let ok = db.ready && daemon.ready && relay.ready;
        let checks = serde_json::json!({
            "db": db.as_json(),
            "daemon": daemon.as_json(),
            "relay": relay.as_json(),
        });
        (ok, checks)
    }
}

/// Build the health-only router. No other route is mounted here.
pub(crate) fn router(state: HealthState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/ready", get(ready))
        .with_state(state)
}

async fn health() -> Response {
    Json(serde_json::json!({ "ok": true })).into_response()
}

async fn ready(State(state): State<HealthState>) -> Response {
    match tokio::task::spawn_blocking(move || state.evaluate()).await {
        Ok((ok, checks)) => {
            let status = if ok {
                StatusCode::OK
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            };
            (
                status,
                Json(serde_json::json!({ "ok": ok, "checks": checks })),
            )
                .into_response()
        }
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "ok": false,
                "error": "readiness probe task failed",
            })),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use serde_json::Value;
    use tower::ServiceExt as _;

    fn fixed(check: Check) -> Probe {
        probe(move || check.clone())
    }

    fn all_ready() -> HealthState {
        HealthState::new(
            fixed(Check::ready()),
            fixed(Check::ready()),
            fixed(Check::disabled()),
        )
    }

    async fn get(app: &Router, path: &str) -> (StatusCode, Value) {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        (status, body)
    }

    #[tokio::test]
    async fn health_router_serves_only_health_and_ready() {
        let app = router(all_ready());
        assert_eq!(get(&app, "/health").await.0, StatusCode::OK);
        assert_eq!(get(&app, "/ready").await.0, StatusCode::OK);

        for path in [
            "/",
            "/pair",
            "/v1/pair",
            "/v1/me",
            "/v1/pairings",
            "/v1/sessions",
            "/daemon/scope",
            "/healthz",
            "/readyz",
        ] {
            let (status, _) = get(&app, path).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        }

        let post = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/pair")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(post.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn readiness_fails_for_each_unavailable_dependency() {
        let cases = [
            (
                "db",
                HealthState::new(
                    fixed(Check::failed("database unavailable")),
                    fixed(Check::ready()),
                    fixed(Check::disabled()),
                ),
            ),
            (
                "daemon",
                HealthState::new(
                    fixed(Check::ready()),
                    fixed(Check::failed("daemon unavailable")),
                    fixed(Check::disabled()),
                ),
            ),
            (
                "relay",
                HealthState::new(
                    fixed(Check::ready()),
                    fixed(Check::ready()),
                    fixed(Check::failed("configured relay is offline")),
                ),
            ),
        ];
        for (unavailable, state) in cases {
            let app = router(state);
            let (status, body) = get(&app, "/ready").await;
            assert_eq!(
                status,
                StatusCode::SERVICE_UNAVAILABLE,
                "{unavailable}: {body}"
            );
            assert_eq!(body["ok"].as_bool(), Some(false), "{unavailable}: {body}");
            assert_eq!(
                body["checks"][unavailable]["ready"].as_bool(),
                Some(false),
                "{body}"
            );
            for healthy in ["db", "daemon", "relay"] {
                if healthy != unavailable {
                    assert_eq!(
                        body["checks"][healthy]["ready"].as_bool(),
                        Some(true),
                        "{body}"
                    );
                }
            }
            // Liveness stays positive: the process is up, only readiness is down.
            assert_eq!(get(&app, "/health").await.0, StatusCode::OK);
        }
    }

    #[tokio::test]
    async fn readiness_succeeds_when_all_dependencies_are_ready() {
        let app = router(all_ready());
        let (status, body) = get(&app, "/ready").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ok"].as_bool(), Some(true));
        assert_eq!(body["checks"]["db"]["ready"].as_bool(), Some(true));
        assert_eq!(body["checks"]["daemon"]["ready"].as_bool(), Some(true));
        assert_eq!(body["checks"]["relay"]["ready"].as_bool(), Some(true));
        assert_eq!(body["checks"]["relay"]["configured"].as_bool(), Some(false));
    }
}
