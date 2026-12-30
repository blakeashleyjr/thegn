//! Terminal-free helpers for native thegn plugins.
//!
//! A native plugin is a separate process that thegn starts and talks to over
//! stdin and stdout. Stdout is exclusively NDJSON: one canonical JSON-RPC
//! frame per line. This crate provides bounded framing, request tracking,
//! session dispatch, private state, credential storage, and browser opening.
//!
//! The wire types ([`RpcMessage`], [`RpcResponse`], [`RpcError`],
//! [`RpcErrorCode`]) and [`plugin_app`] view model are re-exported from
//! `thegn-core`, so a plugin can depend on this crate alone.
//!
//! # Example
//!
//! ```ignore
//! use std::io::Cursor;
//! use thegn_plugin_sdk::{FrameReader, FrameWriter};
//!
//! # fn main() -> std::io::Result<()> {
//! let mut writer = FrameWriter::new(Vec::new());
//! writer.write(&serde_json::json!({"method": "ready"}))?;
//! let mut reader = FrameReader::new(Cursor::new(writer.into_inner()));
//! assert!(reader.read()?.is_some());
//! # Ok(())
//! # }
//! ```
#![warn(missing_docs, missing_debug_implementations)]
#![warn(clippy::missing_errors_doc, clippy::missing_panics_doc)]
#![forbid(unsafe_code)]
mod canonical;
mod framing;
mod local;
mod platform;
#[cfg(test)]
mod platform_ratchet_tests;
mod requests;
mod runtime;
/// NDJSON frame readers, writers, and size limits.
pub use framing::{FrameReader, FrameWriter, MAX_FRAME_BYTES};
/// Host-local credential, browser, private state, and process lease helpers.
pub use local::{
    Browser, CredentialStore, OsBrowser, OsCredentialStore, PrivateState, ProcessLease,
};
/// Correlation tracker and limits for plugin-originated requests.
pub use requests::{MAX_PENDING_REQUESTS, RequestLimit, RequestTracker};
/// Session state and typed request response helpers.
pub use runtime::{
    Cancellation, SessionContext, error_response, handle_app_request, success_response,
};
/// Plugin RPC wire types.
pub use thegn_core::plugin_api::{RpcError, RpcErrorCode, RpcMessage, RpcResponse};
/// Plugin application view-model types.
pub use thegn_core::plugin_app;
