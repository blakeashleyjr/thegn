//! Existing catalog action route used by session and attention commands.

use std::rc::Rc;

use thegn_client::api::{self, ApiRequest};

use super::Ctx;
use super::calls::{Budget, announce_unknown, once_typed};
use crate::net::fault::describe;
use crate::net::{
    Affects, NetEvent,
    session_actions::{self, Invoke},
};

pub(super) async fn invoke(ctx: Rc<Ctx>, action: Invoke) {
    // The app reads the reply as JSON, whatever the action answers.
    let request = api::actions_invoke(&session_actions::body(&action)).map(ApiRequest::untyped);
    let result = once_typed(&ctx, request, Budget::Slow)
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
