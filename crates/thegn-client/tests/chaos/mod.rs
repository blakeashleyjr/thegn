//! Deterministic link faults shared by the attach and views integration tests.
//!
//! Run the chaos checks with:
//! `cargo nextest run -p thegn-client --test views_integration --test attach_integration chaos_`
//!
//! The exactly-once checks (a keyed mutation applied once after a lost
//! response, no input byte delivered twice, lost or stale across a reconnect)
//! run in the default suite: `idempotency.v1` and `input-ack.v1` are
//! implemented, so none is `#[ignore]`d. A new invariant whose server half is
//! missing is the only reason to ignore a chaos test, and the reason must name
//! exactly what is missing.

// Each integration target uses a different subset of the controls.
#[allow(dead_code)]
mod link;

#[allow(unused_imports)]
pub use link::{ChaosLink, Fault};
