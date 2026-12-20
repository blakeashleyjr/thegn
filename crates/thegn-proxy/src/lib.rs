//! thegn-proxy — the model proxy daemon (`tgproxy`).
//!
//! The async I/O shell around `thegn_core::proxy`'s pure routing logic: a
//! dual-protocol (OpenAI + Anthropic) local endpoint with ordered failover,
//! per-lane health backoff, token-bucket rate limiting, streaming relay, and
//! per-request cost/spend attribution. Resurrected from the pre-alpha
//! `thegn-proxy` excised in `85f3d1fb`, with the excision's lessons baked in:
//! fresh DB tables, a TOML-native provider registry received from the host, and
//! SecretRef-only key custody resolved inside this process.
//!
//! Not yet wired into the daemon: exact response reuse and context compression.
//! ACP/bouncer/tool interception (the sealed-egress bridge), remote-sandbox
//! tunnels, and the managed-agent dialer stay out of this crate.

pub mod anthropic_stream;
pub mod budget;
pub mod config;
pub mod gateway;
pub mod headers;
pub mod health;
pub mod metrics;
pub mod model;
pub mod relay;
pub mod reset;
pub mod router;
pub mod server;
pub mod shared;
pub mod state;
pub mod upstream;
pub mod usage_snapshot;

use anyhow::{Context, Result};
use thegn_core::db::Db;

use crate::model::ProxyConfig;
use crate::shared::now_ms;
use crate::state::AppState;
use axum::{Router, extract::Query, routing::get};
use serde::Deserialize;

pub const IDENTITY_PROTOCOL: u32 = thegn_core::proxy::attribution::IDENTITY_PROTOCOL_VERSION;

/// Builds the shared state and serves the proxy until the process is signalled.
pub async fn run(config: ProxyConfig) -> Result<()> {
    let secret_path = std::env::var_os("THEGN_MODEL_PROXY_SECRET_FILE")
        .context("THEGN_MODEL_PROXY_SECRET_FILE is required")?;
    let secret = read_secret(std::path::Path::new(&secret_path))?;
    budget::install_attribution_secret(secret.clone())
        .map_err(|_| anyhow::anyhow!("proxy attribution secret was already installed"))?;
    let db = std::sync::Arc::new(std::sync::Mutex::new(Db::open().context("open thegn.db")?));
    serve_with_secret(config, db, secret).await
}

/// Serves the proxy against an explicit DB handle (used by tests).
pub async fn serve(config: ProxyConfig, db: shared::SharedDb) -> Result<()> {
    serve_with_secret(config, db, Vec::new()).await
}

async fn serve_with_secret(
    config: ProxyConfig,
    db: shared::SharedDb,
    secret: Vec<u8>,
) -> Result<()> {
    let listen = config.listen;
    let state = AppState::new(config, db, now_ms());
    let app = server::app(state)
        .merge(Router::new().route("/thegn/identity", get(identity).with_state(secret)));
    // The listen socket IS the single-instance lock: a second bind loses.
    let listener = match tokio::net::TcpListener::bind(listen).await {
        Ok(l) => l,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => return Err(e).with_context(|| format!("tgproxy listen address {listen} is already occupied; verify the existing daemon identity or choose another port")),
        Err(e) => return Err(e).with_context(|| format!("bind {listen}")),
    };
    tracing::info!(%listen, "tgproxy listening");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("axum serve")?;
    Ok(())
}

#[derive(Deserialize)]
struct IdentityQuery {
    challenge: String,
}

async fn identity(
    Query(query): Query<IdentityQuery>,
    axum::extract::State(secret): axum::extract::State<Vec<u8>>,
) -> axum::Json<serde_json::Value> {
    axum::Json(
        serde_json::json!({"protocol": IDENTITY_PROTOCOL, "proof": identity_proof(&secret, &query.challenge)}),
    )
}

fn identity_proof(secret: &[u8], challenge: &str) -> String {
    thegn_core::proxy::attribution::identity_proof(secret, challenge)
}

fn read_secret(path: &std::path::Path) -> Result<Vec<u8>> {
    let raw = thegn_core::fsperm::read_private_secret_file(path, 128)
        .with_context(|| format!("read proxy secret {}", path.display()))?;
    thegn_core::proxy::attribution::parse_secret_hex(&raw)
        .context("proxy secret file must contain 32 bytes encoded as hex")
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await; // best-effort: signal error just ends the wait
                return;
            }
        };
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await; // best-effort: signal error just ends the wait
    }
    tracing::info!("tgproxy shutting down");
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET_HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn read_secret_accepts_owner_only_file_with_surrounding_whitespace() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        std::fs::write(&path, format!(" \n{SECRET_HEX}\n ")).unwrap();
        thegn_core::fsperm::restrict_to_owner(&path).unwrap();

        let secret = read_secret(&path).expect("owner-only secret should be accepted");
        assert_eq!(secret.len(), 32);
        assert_eq!(&secret[..4], &[0x01, 0x23, 0x45, 0x67]);
    }

    #[cfg(unix)]
    #[test]
    fn read_secret_refuses_non_private_or_linked_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        std::fs::write(&path, SECRET_HEX).unwrap();
        thegn_core::fsperm::restrict_to_owner(&path).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for mode in [0o640, 0o604, 0o644] {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
                assert!(read_secret(&path).is_err(), "mode {mode:o} must be refused");
            }
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        let alias = dir.path().join("alias");
        match std::fs::hard_link(&path, &alias) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => return,
            Err(error) => panic!("could not create hard link fixture: {error}"),
        }
        assert!(read_secret(&path).is_err());
    }

    #[test]
    fn read_secret_refuses_oversized_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        std::fs::write(&path, format!("{}{SECRET_HEX}", " ".repeat(128))).unwrap();
        thegn_core::fsperm::restrict_to_owner(&path).unwrap();
        assert!(read_secret(&path).is_err());
    }
}
