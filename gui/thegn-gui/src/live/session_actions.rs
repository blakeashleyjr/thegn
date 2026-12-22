//! Existing catalog action route used by session and attention commands.

use std::rc::Rc;

use super::Ctx;
use super::calls::{Budget, announce_unknown, once};
use crate::net::fault::describe;
use crate::net::routes;
use crate::net::{
    Affects, NetEvent,
    session_actions::{self, Invoke},
};

pub(super) async fn invoke(ctx: Rc<Ctx>, action: Invoke) {
    let body = session_actions::body(&action);
    let result = once(
        &ctx,
        "POST",
        routes::ACTIONS_INVOKE.into(),
        Some(&body),
        Budget::Slow,
    )
    .await
    .inspect_err(|e| {
        announce_unknown(&ctx, e, Affects::Sessions, &format!("action {}", action.id));
    })
    .map_err(|e| describe(&e));
    if result.is_ok() {
        ctx.chrome.refresh(&ctx);
    }
    ctx.sink.send(NetEvent::SessionActionResult {
        req: action.req,
        id: action.id,
        result,
    });
}
