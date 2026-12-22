//! Sidebar requests against a real daemon: each command is one request to its
//! catalog row ([`SidebarCmd::request`]). A command with no row (pinning,
//! renaming a folder or project) is answered with the reason, never sent; the
//! app refuses the ones that need `sidebar.v1` before they get here, and this
//! refuses them again in case it was asked to.

use std::rc::Rc;

use super::Ctx;
use super::calls::{Budget, announce_unknown, once};
use crate::net::fault::describe;
use crate::net::{Affects, NetEvent, SidebarCmd, SidebarOp};
use crate::platform::spawn;

/// Run `op` and answer it with a [`NetEvent::SidebarResult`].
pub(super) fn run(ctx: &Rc<Ctx>, op: SidebarOp) {
    let ctx = ctx.clone();
    spawn(Box::pin(async move {
        let SidebarOp { id, cmd } = op;
        let what = cmd.done_label();
        let result = call(&ctx, &cmd).await;
        // The poll path learns of the change from a re-list; the view stream
        // pushes it by itself.
        ctx.request_refresh();
        ctx.sink.send(NetEvent::SidebarResult { id, what, result });
    }));
}

/// The path a daemon answered with, if it named one.
fn created_path(v: &serde_json::Value) -> Option<String> {
    v.get("path")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

async fn call(ctx: &Ctx, cmd: &SidebarCmd) -> Result<Option<String>, String> {
    if cmd.needs_sidebar_v1() && !ctx.chrome.sidebar_offered() {
        return Err(format!("this daemon does not offer {}", cmd.verb()));
    }
    let (path, body) = cmd.request()?;
    once(ctx, "POST", path.to_string(), Some(&body), Budget::Slow)
        .await
        .inspect_err(|e| announce_unknown(ctx, e, Affects::Sidebar, cmd.verb()))
        .map(|v| created_path(&v))
        .map_err(|e| describe(&e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_created_path_is_read_when_the_daemon_names_one() {
        assert_eq!(
            created_path(&serde_json::json!({"path": "/r/x", "branch": "x"})).as_deref(),
            Some("/r/x")
        );
        assert_eq!(created_path(&serde_json::json!({"ok": true})), None);
        assert_eq!(created_path(&serde_json::Value::Null), None);
    }
}
