//! Shared test-facing pieces of the thegn host.

/// The pane emulator lives in `thegn-term` (shared with the native client);
/// the host's integration tests reach it through this path.
pub use thegn_term::emulator;
