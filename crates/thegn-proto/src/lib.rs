//! thegn's wire protocol and control-plane model.
//!
//! Everything here is pure data and pure functions: no I/O, no clock, no
//! runtime. It is the contract between the daemon and every client — the TUI,
//! the CLI, and the graphical desktop, web and mobile clients — so it must
//! compile wherever a client runs, including `wasm32-unknown-unknown`.
//!
//! `thegn-core` re-exports each module under its original path.

pub mod action_authz;
pub mod attach_stream;
pub mod capability;
pub mod caps;
pub mod client_timeouts;
pub mod control;
pub mod control_dto;
pub mod control_error;
pub mod control_invite;
pub mod control_routes;
pub mod control_wire;
pub mod open_fields;
pub mod stream_class;

pub mod features;
pub mod term_snapshot;
pub mod termcaps;
pub mod terminal_text;
pub mod theme;
pub mod thread_name;
pub mod view;

#[cfg(test)]
mod api_rule_ratchet_tests;
#[cfg(test)]
mod error_code_contract_tests;
#[cfg(test)]
mod mutating_verb_contract_tests;
