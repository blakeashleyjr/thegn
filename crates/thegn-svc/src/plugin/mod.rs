//! Running an external program as a **data source**.
//!
//! Deliberately not calendar-specific. thegn already launches arbitrary
//! commands in a dozen places, but none of them can read *structured* data back
//! — `agent_run` caps and discards stdout, and its exit code is advisory. This
//! is the missing primitive, so the next data-source tile (mail, RSS, tasks…)
//! gets it for free.
//!
//! The wire format is newline-delimited JSON framed by
//! [`thegn_core::plugin_api::RpcMessage`], chosen over "print one big JSON
//! array" because the same reader then serves both a one-shot poll and a
//! long-lived watcher, and over LSP-style `Content-Length` framing because that
//! makes shell-script plugins impossible to write.

pub mod ci_provider;
mod env;
#[cfg(test)]
mod frame_corpus_tests;
pub mod loader;
pub(crate) mod platform;
pub mod proc;
pub mod provider;
pub mod sandbox;
pub mod session;

pub use ci_provider::PluginCiProvider;
pub use env::{PLUGIN_STATE_DIR_ENV, ensure_plugin_state_dir, resolve_env, resolve_launch_env};
pub use loader::{
    LoadedPlugin, SpecProblem, check_spec, check_specs, discover, host_contract, negotiate,
};
pub use proc::{PluginError, PluginRun, spawn_ndjson, spawn_ndjson_cancellable};
pub use provider::{BridgeError, BridgeStats, PluginIssueBackend, ProviderBridge};
pub use sandbox::{PluginLaunch, resolve_launch};
pub use session::{ResidentSession, ResidentSupervisor, SessionEvent, SessionWriter};
