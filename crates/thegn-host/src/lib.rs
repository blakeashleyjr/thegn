//! Shared test-facing pieces of the thegn host.

/// The pane emulator lives in `thegn-term` (shared with the graphical client);
/// integration tests reach it through this re-export.
pub use thegn_term::emulator;
