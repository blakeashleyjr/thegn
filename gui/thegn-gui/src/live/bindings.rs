//! Existing `/v1/bindings` control routes.

use std::rc::Rc;

use super::Ctx;
use super::calls::{Budget, announce_unknown, once, read};
use crate::net::fault::describe;
use crate::net::{Affects, BindingSetReq, NetEvent, routes};

pub(super) async fn list(ctx: Rc<Ctx>, worktree: String, req: u64) {
    let path = routes::bindings_list(&worktree);
    let result = read(&ctx, "bindings", "GET", path, None, Budget::Read)
        .await
        .and_then(|v| {
            serde_json::from_value(v).map_err(|e| {
                thegn_client::ClientError::InvalidResponse(format!("bindings list: {e}"))
            })
        })
        .map_err(|e| describe(&e));
    ctx.sink.send(NetEvent::BindingsList { req, result });
}

pub(super) async fn set(ctx: Rc<Ctx>, body: BindingSetReq, req: u64) {
    let value = serde_json::json!({"worktree": body.worktree, "kind": body.kind, "provider": body.provider, "name": body.name});
    let result = once(
        &ctx,
        "POST",
        routes::BINDINGS_SET.into(),
        Some(&value),
        Budget::Quick,
    )
    .await
    .inspect_err(|e| announce_unknown(&ctx, e, Affects::Bindings, "binding"))
    .and_then(|v| {
        serde_json::from_value(v)
            .map_err(|e| thegn_client::ClientError::InvalidResponse(format!("bindings set: {e}")))
    })
    .map_err(|e| describe(&e));
    ctx.sink.send(NetEvent::BindingsSet { req, result });
}
