//! Live daemon launch catalog and launch-by-id requests.

use std::rc::Rc;

use thegn_client::ClientError;
use thegn_proto::control_dto::{LaunchCatalogReply, LaunchOpenReply, LaunchOpenReq};

use super::Ctx;
use super::calls::{Budget, read};
use super::search::{Kind, call};
use crate::net::{MutationError, NetEvent, routes};

pub(super) async fn catalog(ctx: Rc<Ctx>, generation: u64) {
    let result: Result<LaunchCatalogReply, _> = read(
        &ctx,
        "launch catalog",
        "GET",
        routes::LAUNCH_CATALOG.into(),
        None,
        Budget::Read,
    )
    .await
    .and_then(|value| {
        serde_json::from_value(value)
            .map_err(|error| ClientError::InvalidResponse(format!("launch catalog: {error}")))
    })
    .map_err(|error| MutationError::from_client(&error));
    ctx.sink
        .send(NetEvent::LaunchCatalogResult { generation, result });
}

/// Launching starts processes: it is sent once, under the slow budget, and a
/// lost reply is reported as an unknown outcome, never repeated.
pub(super) async fn open(ctx: Rc<Ctx>, body: LaunchOpenReq, generation: u64) {
    let result: Result<LaunchOpenReply, _> = call(
        &ctx,
        routes::LAUNCH_OPEN,
        "launch open",
        &body,
        Kind::Mutation(Budget::Slow),
    )
    .await;
    ctx.sink
        .send(NetEvent::LaunchOpenResult { generation, result });
}
