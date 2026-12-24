//! Existing `/v1/bindings` control routes.

use std::rc::Rc;

use thegn_client::api;
use thegn_proto::control_dto::BindingsQuery;

use super::Ctx;
use super::calls::{Budget, announce_unknown, once_typed, read_typed};
use crate::net::fault::describe;
use crate::net::{Affects, BindingSetReq, ConnectionActionReq, NetEvent};

pub(super) async fn list(ctx: Rc<Ctx>, worktree: String, req: u64) {
    let query = api::bindings_list(&BindingsQuery {
        worktree,
        provider: None,
        account: None,
    });
    let result = read_typed(&ctx, "bindings", query, Budget::Read)
        .await
        .map_err(|e| describe(&e));
    ctx.sink.send(NetEvent::BindingsList { req, result });
}

pub(super) async fn set(ctx: Rc<Ctx>, body: BindingSetReq, req: u64) {
    let result = once_typed(&ctx, api::bindings_set(&body), Budget::Quick)
        .await
        .inspect_err(|e| announce_unknown(&ctx, e, Affects::Bindings, "binding"))
        .map_err(|e| describe(&e));
    ctx.sink.send(NetEvent::BindingsSet { req, result });
}

/// `connections.act`: the body is the confirmation as it was shown. It has no
/// credential field, so nothing secret can ride on this request.
pub(super) async fn act(ctx: Rc<Ctx>, body: ConnectionActionReq, req: u64) {
    // A reconnect waits on the provider.
    let result = once_typed(&ctx, api::connections_act(&body), Budget::Slow)
        .await
        .inspect_err(|e| announce_unknown(&ctx, e, Affects::Bindings, "account access"))
        .map_err(|e| describe(&e));
    ctx.sink.send(NetEvent::ConnectionAct { req, result });
}
