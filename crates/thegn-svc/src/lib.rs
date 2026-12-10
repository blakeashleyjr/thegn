//! thegn-svc — the native service layer.
//!
//! Each external service is a provider seam (`thegn_core::seam`): a trait with
//! a `Native` impl where one exists (gix for git reads, shared tracker HTTP for GitHub)
//! and a `Cli` fallback that wraps thegn-core's already-tested subprocess code,
//! kept permanently so a native gap degrades to "slower but works," never
//! "broken." ssh has no native impl — the `ssh` CLI is the transport.

pub mod bg_runtime;
pub mod bridge;
pub mod calendar;
pub mod ci;
pub mod ci_credential_report;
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
pub mod log;
pub mod lsp;
pub mod machine0;
mod op_budget;
#[cfg(test)]
mod platform_ratchet_tests;
#[cfg(test)]
mod network_inventory_ratchet_tests;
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

#[cfg(test)]
mod crypto_provider_tests {
    #[test]
    fn ring_provider_install_is_idempotent() {
        super::install_ring_crypto_provider();
        super::install_ring_crypto_provider();
    }
}
