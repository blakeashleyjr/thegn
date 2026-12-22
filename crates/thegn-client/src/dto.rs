//! Control API bodies this client reads and writes.
//!
// TODO(add-native-client 1.1b): use the thegn-proto DTOs. These are the
// minimal local mirrors of `thegn_svc::control::SessionInfo` and friends
// until that move lands; unknown fields are ignored so a newer daemon
// still parses.

use serde::{Deserialize, Serialize};

/// One daemon session, as `GET /v1/sessions` lists it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: String,
    #[serde(default)]
    pub worktree: Option<String>,
    #[serde(default)]
    pub program: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub rows: u16,
    #[serde(default)]
    pub cols: u16,
    #[serde(default)]
    pub attached_clients: u32,
    #[serde(default)]
    pub exited_at_ms: Option<i64>,
    #[serde(default)]
    pub exit_code: Option<i32>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct SessionRoster {
    pub sessions: Vec<SessionInfo>,
}

/// `GET /v1/worktrees`'s envelope.
#[derive(Debug, Deserialize)]
pub(crate) struct WorktreeList {
    #[serde(default)]
    pub worktrees: Vec<thegn_proto::control_dto::WorktreeInfo>,
}

/// How an attach holds the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachKind {
    /// Types into and resizes the PTY.
    Interactive,
    /// Watches only; the daemon rejects input and resize from it.
    Observer,
}

#[derive(Serialize)]
pub(crate) struct InputBody<'a> {
    pub b64: &'a str,
}

#[derive(Serialize)]
pub(crate) struct ResizeBody {
    pub rows: u16,
    pub cols: u16,
}

#[derive(Serialize)]
pub(crate) struct DetachBody<'a> {
    pub client_id: &'a str,
}

/// The daemon's error envelope (`{"error": …, "code": …}`).
#[derive(Deserialize)]
pub(crate) struct ErrorBody {
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
}
