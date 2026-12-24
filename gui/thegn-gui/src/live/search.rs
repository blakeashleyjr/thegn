//! Workspace search and guarded replacement requests.

use std::rc::Rc;

use thegn_client::api;
use thegn_proto::control_dto::{SearchQueryReq, SearchReplaceReq};

use super::Ctx;
use super::calls::{Budget, once_typed, read_typed};
use crate::net::{MutationError, NetEvent};

pub(super) async fn query(ctx: Rc<Ctx>, body: SearchQueryReq, generation: u64) {
    let result = read_typed(&ctx, "search", api::search_query(&body), Budget::Search)
        .await
        .map_err(|error| MutationError::from_client(&error));
    ctx.sink
        .send(NetEvent::SearchQueryResult { generation, result });
}

pub(super) async fn replace(ctx: Rc<Ctx>, body: SearchReplaceReq, generation: u64) {
    // A preview (no plan id) writes nothing: it is a read, repeated after a
    // rate limit, and a timeout is just a timeout. Applying a plan writes
    // files: it is sent once, and a lost reply is an unknown outcome.
    let request = api::search_replace(&body);
    let mut result = if body.plan_id.is_none() {
        read_typed(&ctx, "search replace", request, Budget::Search).await
    } else {
        once_typed(&ctx, request, Budget::Slow).await
    }
    .map_err(|error| MutationError::from_client(&error));
    if body.plan_id.is_none()
        && let Err(e) = &result
        && e.is_outcome_unknown()
    {
        result = Err(MutationError::from(
            "the preview did not finish in time; try again",
        ));
    }
    ctx.sink
        .send(NetEvent::SearchReplaceResult { generation, result });
}
