//! A reconnecting thegn control-plane client for graphical frontends.
//!
//! ```text
//! Client ──► Transport (trait) ──► platform::native  (tokio: unix socket / TCP + bearer; TLS with `tls`)
//!   │                         ├──► platform::IrohTransport (`iroh` feature: one Iroh
//!   │                         │      QUIC connection, a stream per request + bearer)
//!   │                         └──► platform::web     (browser: fetch + WebSocket)
//!   └─► LiveStream ── thegn_proto::attach_stream::StreamState (the contract)
//! ```
//!
//! - [`Client::list_sessions`], [`Client::send_input`], [`Client::resize`] and
//!   [`Client::detach`] are one HTTP request each.
//! - [`Client::attach`] and [`Client::subscribe_events`] return a
//!   [`LiveStream`]: pull [`LiveStream::next`] for decoded frames. The first
//!   frame is always `Hello`; an attach then yields a snapshot and deltas.
//!   When the transport drops, the stream yields
//!   [`StreamItem::Reconnecting`], waits out a backoff, reconnects, and yields
//!   a fresh `Hello` and snapshot; deltas at or behind that snapshot are
//!   discarded. Only a `SessionExit` frame means the session ended — a lost
//!   transport, a decode failure and a version mismatch are distinct
//!   [`ClientError`]s.
//! - [`Client::subscribe_views`] returns a [`ViewStream`]: named, revisioned
//!   topics (`sessions`, `worktrees`, `panel:<worktree>`, `status`) folded into a
//!   [`ViewCache`], with automatic resubscribe on reconnect and on a missed
//!   delta. [`Client::view`] reads one topic once.
//! - [`api`] builds typed requests for the other routes; [`Client::send`]
//!   sends one, and [`Client::call_cap`] calls any routed capability untyped.
//!
//! No threads and no background tasks: everything runs inside the caller's
//! `next()` future, so the native transport only needs a tokio runtime to be
//! current when it is polled.

pub mod api;
mod backoff;
mod client;
mod dto;
mod error;
mod http;
// Invitation parsing needs iroh's endpoint-id and relay types, so it is
// compiled out with the transport on wasm32 and without the `iroh` feature.
#[cfg(all(feature = "iroh", not(target_arch = "wasm32")))]
pub mod invitation;
pub mod platform;
mod stream;
mod transport;
mod views;

pub use backoff::ReconnectPolicy;
pub use client::{
    CallOptions, Client, Endpoint, PIPE_PREFIX, is_mutating_request, validate_pipe_name,
};
pub use dto::{AttachKind, SessionInfo};
pub use error::ClientError;
pub use stream::{LiveStream, StreamItem, StreamSender};
pub use transport::{
    BoxFuture, HttpRequest, HttpResponse, Transport, WsConnection, WsIncoming, WsOutgoing,
};
pub use views::{ViewEvent, ViewStream};

pub use thegn_proto::attach_stream::{StreamError, StreamPhase};
pub use thegn_proto::control_wire::{EventFrame, FeedFilter, Hello, HelloLimits, PROTO_VERSION};
pub use thegn_proto::view::{self as view_model, TopicId, ViewCache, ViewData, ViewReply};

/// The platform's default transport for `endpoint`.
pub fn default_transport(endpoint: Endpoint) -> Result<std::sync::Arc<dyn Transport>, ClientError> {
    platform::default_transport(endpoint)
}

/// Choices a caller makes about how a transport may reach the daemon. The
/// defaults are the safe ones.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TransportOptions {
    /// Allow the native transport to send the bearer token and every
    /// keystroke over plaintext `http://` to a **non-loopback** daemon, such
    /// as one on a tailnet or WireGuard. Off by default: it is refused with an
    /// error that names this option. Loopback is always allowed, and so is a
    /// unix socket. The browser transport ignores it.
    pub allow_plaintext_remote: bool,
}

/// The environment variable [`TransportOptions::from_env`] reads.
pub const ALLOW_PLAINTEXT_REMOTE_ENV: &str = "THEGN_ALLOW_PLAINTEXT_REMOTE";

impl TransportOptions {
    /// Options from the environment: `THEGN_ALLOW_PLAINTEXT_REMOTE=1` (or
    /// `true`) sets [`Self::allow_plaintext_remote`]. A frontend combines this
    /// with its own flag, so the owner can reach the opt-in whichever way is
    /// handier.
    pub fn from_env() -> Self {
        Self::from_value(std::env::var(ALLOW_PLAINTEXT_REMOTE_ENV).ok().as_deref())
    }

    fn from_value(value: Option<&str>) -> Self {
        Self {
            allow_plaintext_remote: matches!(value, Some("1" | "true")),
        }
    }
}

/// [`default_transport`] with the caller's [`TransportOptions`].
pub fn default_transport_with(
    endpoint: Endpoint,
    options: TransportOptions,
) -> Result<std::sync::Arc<dyn Transport>, ClientError> {
    platform::default_transport_with(endpoint, options)
}

#[cfg(test)]
mod tests;
