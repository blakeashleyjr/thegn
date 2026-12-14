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
pub mod claude_cloud;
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
pub mod ssh_job;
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
pub mod worker;
mod voice_runtime;
pub mod vpn;
pub mod vps;
pub mod weather;
pub mod worker;
