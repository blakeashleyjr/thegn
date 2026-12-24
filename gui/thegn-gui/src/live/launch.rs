//! Live daemon launch catalog and launch-by-id requests.

use std::rc::Rc;

use thegn_client::api;
use thegn_proto::control_dto::LaunchOpenReq;

use super::Ctx;
use super::calls::{Budget, once_typed, read_typed};
use crate::net::{MutationError, NetEvent};

pub(super) async fn catalog(ctx: Rc<Ctx>, generation: u64) {
    let request = api::launch_catalog(&());
    let result = read_typed(&ctx, "launch catalog", request, Budget::Read)
        .await
        .map_err(|error| MutationError::from_client(&error));
    ctx.sink
        .send(NetEvent::LaunchCatalogResult { generation, result });
}

/// Launching starts processes: it is sent once, under the slow budget, and a
/// lost reply is reported as an unknown outcome, never repeated.
pub(super) async fn open(ctx: Rc<Ctx>, body: LaunchOpenReq, generation: u64) {
    let result = once_typed(&ctx, api::launch_open(&body), Budget::Slow)
        .await
        .map_err(|error| MutationError::from_client(&error));
    ctx.sink
        .send(NetEvent::LaunchOpenResult { generation, result });
}
