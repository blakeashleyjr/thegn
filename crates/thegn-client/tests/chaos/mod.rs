//! Deterministic link faults shared by the attach and views integration tests.
//!
//! Run the chaos checks with:
//! `cargo nextest run -p thegn-client --test views_integration --test attach_integration chaos_`
//!
//! The tests marked `#[ignore = "R8 P1: ..."]` state invariants that are not
//! true yet (exactly-once mutations, no replayed or lost keystrokes); they are
//! compiled and listed so the gap is counted, and run with `--run-ignored all`.

// Each integration target uses a different subset of the controls.
#[allow(dead_code)]
mod link;

#[allow(unused_imports)]
pub use link::{ChaosLink, Fault};
