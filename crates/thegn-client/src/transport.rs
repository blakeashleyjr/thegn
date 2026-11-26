//! The seam between the client core and a platform's networking.
//!
//! A transport performs one HTTP request, opens one WebSocket, and sleeps. It
//! knows nothing about frames, sequences or reconnects — those live in the
//! core, so every platform reconnects and resnapshots identically.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use crate::error::ClientError;

/// A boxed, sendable future (object-safe trait methods return these).
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// One control API request. `path` includes the query string; `body` is JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: &'static str,
    pub path: String,
    pub body: Option<Vec<u8>>,
    /// Per-call bound, or the platform transport's configured default.
    pub timeout: Option<Duration>,
    /// Optional `Idempotency-Key` request header.
    pub idempotency_key: Option<String>,
}

/// A complete response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// What a WebSocket produced. Ping/pong is the transport's business and never
/// surfaces here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsIncoming {
    Binary(Vec<u8>),
    Text(String),
    /// A message over the transport's size limit.
    Oversized(String),
    /// The connection ended. `clean` is a close handshake; otherwise the
    /// stream ended or failed underneath. Either way it is not a session exit.
    Closed {
        clean: bool,
        reason: String,
    },
}

/// What the client sends on a WebSocket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsOutgoing {
    Binary(Vec<u8>),
    Text(String),
    /// Start the close handshake.
    Close,
}

/// One open WebSocket. `recv` must be cancel-safe: the stream drops a pending
/// `recv` when outgoing input is ready and calls it again afterwards.
pub trait WsConnection: Send {
    fn recv(&mut self) -> BoxFuture<'_, WsIncoming>;
    fn send(&mut self, msg: WsOutgoing) -> BoxFuture<'_, Result<(), ClientError>>;
}

/// A platform's networking. See the module docs.
pub trait Transport: Send + Sync + 'static {
    /// Perform one request against the control API. Honor `req.timeout` when
    /// present, otherwise use the transport default; report elapsed deadlines
    /// as [`ClientError::RequestTimeout`].
    fn request(&self, req: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, ClientError>>;
    /// Open a WebSocket on `path` (with the query string), authenticated the
    /// same way as [`Self::request`].
    fn websocket(&self, path: String) -> BoxFuture<'_, Result<Box<dyn WsConnection>, ClientError>>;
    /// Wait out a reconnect backoff.
    fn sleep(&self, delay: Duration) -> BoxFuture<'_, ()>;
}
