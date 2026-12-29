//! The daemon's shared state, handed to every axum handler behind an `Arc`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use thegn_core::proxy::ratelimit::{InflightTracker, RateLimiter};

use crate::health::Health;
use crate::metrics::Metrics;
use crate::model::ProxyConfig;
use crate::shared::SharedDb;
use crate::upstream::Upstreams;

/// Upstream timeout policy: TCP connect is capped at 10s; buffered calls must
/// receive headers within `relay.first_byte`, each body chunk within
/// `relay.idle`, and finish within 300s total. Streams share `relay.first_byte`
/// across opening headers and first usable output, then use `relay.idle` between
/// chunks and terminate after `stream_total` even while data continues.
#[derive(Debug, Clone, Copy)]
pub struct UpstreamDeadlines {
    pub connect: std::time::Duration,
    pub buffered_total: std::time::Duration,
    pub stream_total: std::time::Duration,
}

impl Default for UpstreamDeadlines {
    fn default() -> Self {
        Self {
            connect: std::time::Duration::from_secs(10),
            buffered_total: std::time::Duration::from_secs(300),
            stream_total: std::time::Duration::from_secs(3600),
        }
    }
}

/// Process-wide proxy state. Cheap to clone (everything is `Arc`/shared).
pub struct AppState {
    pub config: ProxyConfig,
    pub health: Arc<Health>,
    pub limiter: Arc<RateLimiter>,
    pub inflight: Arc<InflightTracker>,
    pub metrics: Arc<Metrics>,
    pub client: reqwest::Client,
    pub deadlines: UpstreamDeadlines,
    /// The upstream dispatch seam (adapters keyed by wire protocol).
    pub upstreams: Upstreams,
    pub db: SharedDb,
    /// Route name → identity of the backend that last served it (`/resolved`).
    resolved: Mutex<HashMap<String, String>>,
    /// Latest `[usage]` account-headroom snapshot for usage-aware ordering:
    /// provider name → peak used percent (0–100). Empty unless `usage_aware`.
    usage_snapshot: RwLock<HashMap<String, f32>>,
    /// Daemon start (epoch ms) — `/metrics` uptime + `/stats`.
    pub started_ms: i64,
}

/// Handlers receive `State<SharedState>`.
pub type SharedState = Arc<AppState>;

impl AppState {
    pub fn new(config: ProxyConfig, db: SharedDb, now_ms: i64) -> Arc<Self> {
        Self::with_deadlines(config, db, now_ms, UpstreamDeadlines::default())
    }

    pub fn with_deadlines(
        config: ProxyConfig,
        db: SharedDb,
        now_ms: i64,
        deadlines: UpstreamDeadlines,
    ) -> Arc<Self> {
        Arc::new(Self {
            config,
            health: Arc::new(Health::new()),
            limiter: Arc::new(RateLimiter::new()),
            inflight: Arc::new(InflightTracker::new()),
            metrics: Arc::new(Metrics::new()),
            client: thegn_svc::reqwest_client_builder()
                .connect_timeout(deadlines.connect)
                // Upstream credentials travel in provider headers (`Authorization`,
                // `x-api-key`, `api-key`); following a redirect could replay them to
                // another host, so every redirect is refused as a dispatch error.
                .redirect(reqwest::redirect::Policy::custom(|attempt| {
                    attempt.error("upstream redirects are refused")
                }))
                .build()
                .expect("upstream deadline policy builds a reqwest client"),
            deadlines,
            upstreams: Upstreams::new(),
            db,
            resolved: Mutex::new(HashMap::new()),
            usage_snapshot: RwLock::new(HashMap::new()),
            started_ms: now_ms,
        })
    }

    pub fn set_resolved(&self, route: &str, backend_identity: &str) {
        self.resolved
            .lock()
            .unwrap()
            .insert(route.to_string(), backend_identity.to_string());
    }

    pub fn resolved_snapshot(&self) -> HashMap<String, String> {
        self.resolved.lock().unwrap().clone()
    }

    /// Replaces the usage-headroom snapshot (called by the background refresher).
    pub fn set_usage_snapshot(&self, snapshot: HashMap<String, f32>) {
        if let Ok(mut g) = self.usage_snapshot.write() {
            *g = snapshot;
        }
    }

    /// Peak used percent for a provider account, if the snapshot knows it.
    pub fn provider_used_percent(&self, provider: &str) -> Option<f32> {
        self.usage_snapshot
            .read()
            .ok()
            .and_then(|g| g.get(provider).copied())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use thegn_core::db::Db;

    #[tokio::test]
    async fn proxy_client_refuses_upstream_redirects() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target.local_addr().unwrap();
        let target_hits = Arc::new(AtomicUsize::new(0));
        let hits = target_hits.clone();
        let target_task = tokio::spawn(async move {
            let (mut socket, _) = target.accept().await.unwrap();
            hits.fetch_add(1, Ordering::SeqCst);
            let mut scratch = [0_u8; 1024];
            assert!(socket.read(&mut scratch).await.unwrap() > 0);
            assert!(
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok"
                    )
                    .await
                    .is_ok()
            );
        });
        let redirect = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect_addr = redirect.local_addr().unwrap();
        let redirect_task = tokio::spawn(async move {
            let (mut socket, _) = redirect.accept().await.unwrap();
            let mut scratch = [0_u8; 1024];
            assert!(socket.read(&mut scratch).await.unwrap() > 0);
            let response = format!(
                "HTTP/1.1 302 Found\r\nlocation: http://{target_addr}/leaked\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            );
            assert!(socket.write_all(response.as_bytes()).await.is_ok());
        });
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
        let state = AppState::new(config, Arc::new(Mutex::new(Db::open_memory().unwrap())), 0);

        // Refused as an error, so a redirect never counts as an answer.
        let error = state
            .client
            .get(format!("http://{redirect_addr}/"))
            .header("x-api-key", "fixture-secret")
            .send()
            .await
            .expect_err("a redirect must not be returned as a response");

        assert!(error.is_redirect(), "{error}");
        assert_eq!(target_hits.load(Ordering::SeqCst), 0);
        redirect_task.abort();
        target_task.abort();
    }
}
