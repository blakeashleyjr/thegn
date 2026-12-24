//! The default timeouts every control client uses, defined once.
//!
//! The CLI and host client (`thegn-svc`) and the graphical client's native and
//! browser transports (`thegn-client`) all take their defaults from here.

use std::time::Duration;

/// Time allowed to establish a control connection (socket connect, and for
/// streams the WebSocket upgrade).
pub const CONNECT: Duration = Duration::from_secs(10);
/// Total deadline for an ordinary finite control request.
pub const REQUEST: Duration = Duration::from_secs(60);
/// Total deadline for requests that legitimately run longer (session launch,
/// worktree creation, tool runs, CI logs, previews).
pub const LONG_REQUEST: Duration = Duration::from_secs(300);
/// How often a remote stream is pinged.
pub const PING_EVERY: Duration = Duration::from_secs(15);
/// A remote stream with no inbound traffic (Pong included) for this long is
/// dead.
pub const READ_IDLE: Duration = Duration::from_secs(45);
