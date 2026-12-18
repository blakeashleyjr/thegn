//! Portable wire types and helpers shared by thegn clients.
//!
//! The crate contains only leaf modules that can be linked without the store
//! or host substrate. `thegn-core` re-exports each module under its original
//! path.

pub mod control_error;
pub mod term_snapshot;
pub mod termcaps;
pub mod terminal_text;
pub mod thread_name;
