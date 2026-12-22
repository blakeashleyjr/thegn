//! Existing `/v1/bindings` control routes.

use std::rc::Rc;

use super::Ctx;
use super::calls::{Budget, announce_unknown, once, read};
use crate::net::fault::describe;
use crate::net::{Affects, BindingSetReq, ConnectionActionReq, NetEvent, routes};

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

/// `connections.act`: the body is the confirmation as it was shown. It has no
/// credential field, so nothing secret can ride on this request.
pub(super) async fn act(ctx: Rc<Ctx>, body: ConnectionActionReq, req: u64) {
    let result = match serde_json::to_value(&body) {
        Ok(value) => once(
            &ctx,
            "POST",
            routes::CONNECTIONS_ACT.into(),
            Some(&value),
            // A reconnect waits on the provider.
            Budget::Slow,
        )
        .await
        .inspect_err(|e| announce_unknown(&ctx, e, Affects::Bindings, "account access"))
        .and_then(|v| {
            serde_json::from_value(v).map_err(|e| {
                thegn_client::ClientError::InvalidResponse(format!("connections act: {e}"))
            })
        })
        .map_err(|e| describe(&e)),
        Err(e) => Err(format!("connections act: {e}")),
    };
    ctx.sink.send(NetEvent::ConnectionAct { req, result });
}
