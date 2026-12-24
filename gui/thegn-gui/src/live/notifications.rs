//! Existing write-scoped notification control routes.

use std::rc::Rc;

use thegn_client::api;
use thegn_proto::control_dto::{NotifyMarkAllReadReq, NotifyMarkReadReq};

use super::Ctx;
use super::calls::{Budget, announce_unknown, once_typed};
use crate::net::fault::describe;
use crate::net::{Affects, Fault, NetEvent};

/// A notification that no longer exists is read, as far as the user cares: the
/// request's purpose is met, so it is not a failure.
fn settle(result: Result<serde_json::Value, thegn_client::ClientError>) -> Result<(), String> {
    match result {
        Ok(_) => Ok(()),
        Err(e) if Fault::of(&e) == Fault::Gone => Ok(()),
        Err(e) => Err(describe(&e)),
    }
}

pub(super) async fn mark_read(ctx: Rc<Ctx>, id: i64, req: u64) {
    let request = api::notify_mark_read(&NotifyMarkReadReq { id });
    let result = once_typed(&ctx, request, Budget::Quick)
        .await
        .inspect_err(|e| announce_unknown(&ctx, e, Affects::Notifications, "mark read"));
    let result = settle(result);
    if result.is_ok() {
        ctx.chrome.refresh(&ctx);
    }
    ctx.sink.send(NetEvent::NotificationResult {
        req,
        all: false,
        id: Some(id),
        result,
    });
}

pub(super) async fn mark_all_read(ctx: Rc<Ctx>, req: u64) {
    let request = api::notify_mark_all_read(&NotifyMarkAllReadReq { worktree: None });
    let result = once_typed(&ctx, request, Budget::Quick)
        .await
        .inspect_err(|e| announce_unknown(&ctx, e, Affects::Notifications, "mark all read"));
    let result = settle(result);
    if result.is_ok() {
        ctx.chrome.refresh(&ctx);
    }
    ctx.sink.send(NetEvent::NotificationResult {
        req,
        all: true,
        id: None,
        result,
    });
}
