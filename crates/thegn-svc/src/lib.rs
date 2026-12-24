//! thegn-svc — the native service layer.
//!
//! Each external service is a provider seam (`thegn_core::seam`): a trait with
//! a `Native` impl where one exists (gix for git reads, shared tracker HTTP for GitHub)
//! and a `Cli` fallback that wraps thegn-core's already-tested subprocess code,
//! kept permanently so a native gap degrades to "slower but works," never
//! "broken." ssh has no native impl — the `ssh` CLI is the transport.

pub mod aws_key;
pub mod bg_runtime;
pub mod bridge;
pub mod calendar;
pub mod ci;
pub mod ci_credential_report;
pub mod claude_cloud;
pub mod codex_cloud_probe;

pub mod claude_managed;

pub mod codex_cloud_transport;
pub mod conformance;
pub mod control;
pub mod fly;
pub mod forge;
pub mod forward;
pub mod git;
pub mod host;
pub mod host_discovery;
pub(crate) mod http;
pub mod inbox;
pub mod ipc;
#[cfg(feature = "iroh")]
pub mod iroh_reach;
#[cfg(not(feature = "iroh"))]
#[path = "iroh_reach_off.rs"]
pub mod iroh_reach;
pub mod issue;
pub mod lane_verification;
pub mod log;
pub mod lsp;
pub mod machine0;
#[cfg(test)]
mod network_inventory_ratchet_tests;
mod op_budget;
#[cfg(test)]
mod platform_ratchet_tests;
pub mod plugin;
pub mod projection;
pub mod provider;
pub mod provider_conformance;
pub mod push;
pub mod revtunnel;
pub mod seam;
pub mod secret;
pub mod selected_job;
pub mod sessions;
pub mod share;
pub mod snapshot;
#[cfg(test)]
mod spawn_ratchet_tests;
pub mod sprites;
pub mod ssh_job;
pub mod state_promote;
pub mod sync_journal;
pub mod usage;
pub mod vercel;
pub mod voice;
pub mod voice_http;
pub mod voice_models;
mod voice_runtime;
pub mod vpn;
pub mod vps;
pub mod weather;
pub mod worker;

/// Installs the process-wide ring provider used by reqwest's TLS backend.
///
/// This is safe to call repeatedly, including after another caller installed
/// the same provider.
#[allow(deprecated)]
pub fn install_ring_crypto_provider() {
    match rustls::crypto::ring::default_provider().install_default() {
        Ok(()) | Err(_) => {}
    }
}
/// Create an async reqwest builder with the ring provider and WebPKI roots.
pub fn reqwest_client_builder() -> reqwest::ClientBuilder {
    install_ring_crypto_provider();
    reqwest::Client::builder().tls_backend_preconfigured(webpki_rustls_config())
}

/// Create a blocking reqwest builder with the ring provider and WebPKI roots.
pub fn blocking_reqwest_client_builder() -> reqwest::blocking::ClientBuilder {
    install_ring_crypto_provider();
    reqwest::blocking::Client::builder().tls_backend_preconfigured(webpki_rustls_config())
}

/// Build a reqwest client through the configured async builder.
pub fn reqwest_client() -> reqwest::Client {
    reqwest_client_builder()
        .build()
        .expect("the shared reqwest TLS configuration must be valid")
}

/// Build a reqwest client through the configured blocking builder.
pub fn blocking_reqwest_client() -> reqwest::blocking::Client {
    blocking_reqwest_client_builder()
        .build()
        .expect("the shared reqwest TLS configuration must be valid")
}

fn webpki_rustls_config() -> rustls::ClientConfig {
    // Ring is pinned explicitly (ring-only policy: never aws-lc). rustls 0.23.48 deprecates the ring constructor
    // because ring lacks post-quantum key exchange; there is no non-deprecated ring entry point.
    #[expect(
        deprecated,
        reason = "ring-only policy; rustls deprecates ring::default_provider for lacking post-quantum KEMs"
    )]
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("ring supports rustls default protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth()
}
