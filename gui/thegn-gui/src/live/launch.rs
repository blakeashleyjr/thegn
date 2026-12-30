//! Live daemon launch catalog and launch-by-id requests.
//!
//! A pane opened for a worktree is a launch by catalog id: the daemon resolves
//! the command and applies the worktree's sandbox, placement and identity. A
//! raw `sessions.open` argv gets none of those and runs on the daemon's host,
//! so it is kept for what has no worktree.

use std::rc::Rc;

use thegn_client::ClientError;
use thegn_client::api;
use thegn_proto::control_dto::{LaunchOpenReq, OpenSpec};
use thegn_proto::control_error::ControlErrorCode;

use super::calls::{Budget, announce_unknown, once_typed, read_typed};
use super::{Ctx, open_session, tool_argv};
use crate::net::fault::describe;
use crate::net::{Affects, MutationError, NetEvent, OpenKind, ToolKind};

pub(super) async fn catalog(ctx: Rc<Ctx>, generation: u64) {
    let request = api::launch_catalog(&());
    let result = read_typed(&ctx, "launch catalog", request, Budget::Read)
        .await
        .map_err(|error| MutationError::from_client(&error));
    ctx.sink
        .send(NetEvent::LaunchCatalogResult { generation, result });
}

/// Launching starts processes: it is sent once, under the slow budget, and a
/// lost reply is reported as an unknown outcome, never repeated.
pub(super) async fn open(ctx: Rc<Ctx>, body: LaunchOpenReq, generation: u64) {
    let result = once_typed(&ctx, api::launch_open(&body), Budget::Slow)
        .await
        .map_err(|error| MutationError::from_client(&error));
    ctx.sink
        .send(NetEvent::LaunchOpenResult { generation, result });
}

/// Open what a pane runs; the new session's id, or why there is none.
pub(super) async fn open_pane(
    ctx: &Ctx,
    kind: OpenKind,
    worktree: Option<String>,
    rows: u16,
    cols: u16,
) -> Result<String, String> {
    match (kind, worktree) {
        (OpenKind::Tui, _) => {
            let spec = crate::app::tui_mode::launch_spec(rows, cols, ctx.program_tui.get());
            open_spec(ctx, &spec).await
        }
        (OpenKind::Shell, Some(worktree)) => by_id(ctx, "shell".into(), worktree, rows, cols)
            .await
            .map_err(|e| explain(&e)),
        (OpenKind::Shell, None) => open_argv(ctx, ctx.shell.clone(), rows, cols).await,
        (OpenKind::Tool(tool), Some(worktree)) => open_tool(ctx, tool, worktree, rows, cols).await,
        (OpenKind::Tool(tool), None) => open_argv(ctx, tool_argv(tool), rows, cols).await,
    }
}

/// Open a tool in a worktree by its catalog id. There is no fallback to a raw
/// command on the host: that is safe only where the effective isolation is
/// known not to be sealed, and the daemon reports only the worktree's pin. No
/// pin means "inherits", and a zone can raise any pin to sealed.
pub(super) async fn open_tool(
    ctx: &Ctx,
    tool: ToolKind,
    worktree: String,
    rows: u16,
    cols: u16,
) -> Result<String, String> {
    let name = tool.name();
    by_id(ctx, format!("tool:{name}"), worktree, rows, cols)
        .await
        .map_err(|e| match e.control_code() {
            // Also the answer for a worktree the daemon does not know, so its
            // own words are kept.
            Some(ControlErrorCode::NotFound) => format!(
                "{name} refused: the daemon has no way to launch it in this worktree ({}). \
                 Add a [[tools]] entry named \"{name}\" to the daemon's configuration.",
                describe(&e)
            ),
            _ => explain(&e),
        })
}

/// One `launch.open` of an entry that is a single command.
async fn by_id(
    ctx: &Ctx,
    id: String,
    worktree: String,
    rows: u16,
    cols: u16,
) -> Result<String, ClientError> {
    let body = LaunchOpenReq {
        id,
        worktree,
        rows,
        cols,
        env: Vec::new(),
    };
    once_typed(ctx, api::launch_open(&body), Budget::Slow)
        .await
        .and_then(|reply| {
            let first = reply.sessions.into_iter().next();
            first
                .map(|s| s.id)
                .ok_or_else(|| ClientError::InvalidResponse("launch.open: no session".into()))
        })
        .inspect_err(|e| announce_unknown(ctx, e, Affects::Sessions, "open session"))
}

/// A raw command on the daemon's host, outside any sandbox. It takes no
/// worktree on purpose: a worktree's programs open by catalog id.
async fn open_argv(
    ctx: &Ctx,
    argv: Vec<String>,
    rows: u16,
    cols: u16,
) -> Result<String, String> {
    let spec = OpenSpec {
        argv,
        rows,
        cols,
        ..Default::default()
    };
    open_spec(ctx, &spec).await
}

async fn open_spec(ctx: &Ctx, spec: &OpenSpec) -> Result<String, String> {
    open_session(ctx, spec)
        .await
        .map(|info| info.id)
        .map_err(|e| describe(&e))
}

/// Why a launch failed, in the picker's words when the token lacks the scope.
fn explain(e: &ClientError) -> String {
    match e.control_code() {
        Some(ControlErrorCode::NoScope) => {
            crate::surfaces::launch::explain(&MutationError::from_client(e)).text
        }
        _ => describe(e),
    }
}
