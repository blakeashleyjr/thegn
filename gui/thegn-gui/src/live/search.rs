//! Workspace search and guarded replacement requests.

use std::rc::Rc;

use serde::Serialize;
use serde::de::DeserializeOwned;
use thegn_client::ClientError;
use thegn_proto::control_dto::{
    SearchQueryReply, SearchQueryReq, SearchReplaceReply, SearchReplaceReq,
};

use super::Ctx;
use super::calls::{Budget, once, read};
use crate::net::{MutationError, NetEvent, routes};

/// Whether a call changes anything. A read is repeated after a rate limit; a
/// mutation is sent once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// Changes nothing (a search, a replacement preview, the launch catalog).
    Read(Budget),
    /// Changes something (a replacement apply, a launch).
    Mutation(Budget),
}

/// One JSON call: the body is encoded here so a failure to encode is a
/// refusal the caller can show, not a panic.
pub(super) async fn call<B: Serialize, R: DeserializeOwned>(
    ctx: &Ctx,
    path: &str,
    label: &str,
    body: &B,
    kind: Kind,
) -> Result<R, MutationError> {
    let body = serde_json::to_value(body)
        .map_err(|error| MutationError::from(format!("{label}: {error}")))?;
    let value = match kind {
        Kind::Read(budget) => read(ctx, label, "POST", path.into(), Some(&body), budget).await,
        Kind::Mutation(budget) => once(ctx, "POST", path.into(), Some(&body), budget).await,
    }
    .map_err(|error| MutationError::from_client(&error))?;
    serde_json::from_value(value).map_err(|error| {
        MutationError::from_client(&ClientError::InvalidResponse(format!("{label}: {error}")))
    })
}

pub(super) async fn query(ctx: Rc<Ctx>, body: SearchQueryReq, generation: u64) {
    let result: Result<SearchQueryReply, _> = call(
        &ctx,
        routes::SEARCH_QUERY,
        "search",
        &body,
        Kind::Read(Budget::Search),
    )
    .await;
    ctx.sink
        .send(NetEvent::SearchQueryResult { generation, result });
}

pub(super) async fn replace(ctx: Rc<Ctx>, body: SearchReplaceReq, generation: u64) {
    // A preview (no plan id) writes nothing: it is a read, repeated after a
    // rate limit, and a timeout is just a timeout. Applying a plan writes
    // files: it is sent once, and a lost reply is an unknown outcome.
    let kind = if body.plan_id.is_none() {
        Kind::Read(Budget::Search)
    } else {
        Kind::Mutation(Budget::Slow)
    };
    let mut result: Result<SearchReplaceReply, _> =
        call(&ctx, routes::SEARCH_REPLACE, "search replace", &body, kind).await;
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
