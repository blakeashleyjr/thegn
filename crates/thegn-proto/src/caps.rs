//! Optional wire elements gated by per-connection client advertisement.
//!
//! Add a stable capability here before advertising support for any new frame
//! tag, enum value, or response shape.

/// Optional control-wire capabilities this client can decode.
pub const CLIENT: &[&str] = &[crate::control_wire::FEATURE_INPUT_ACK_V1];
