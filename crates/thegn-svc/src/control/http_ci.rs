//! HTTP adapters for the cache-first CI read capabilities.
//!
//! The provider/cache policy belongs to [`super::ControlApi`]; these handlers
//! only authenticate, decode query parameters, and serialize the bounded wire
//! response.

use axum::{
    extract::{Query, State},
    response::{IntoResponse, Response},
};
use thegn_core::control::Verb;

use super::http::{ControlState, RequestAuth, authed_target};
pub(super) use thegn_core::control_dto::CiRunsQuery;

/// Query parameters for the CI log endpoint. Kept local so the service's
/// OpenAPI projection can register its schema.
#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
pub struct CiLogsQuery {
    #[serde(default)]
    pub worktree: String,
    pub run: String,
    pub job: String,
    pub tail_lines: Option<usize>,
}

pub(super) async fn ci_runs(
    State(state): State<ControlState>,
    headers: RequestAuth,
    Query(query): Query<CiRunsQuery>,
) -> Response {
    if let Err(response) = authed_target(&state, &headers, Verb::CiRuns, &query.worktree).await {
        return response;
    }
    match state
        .api
        .ci_runs(&query.worktree, query.limit.unwrap_or(0))
        .await
    {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(super) async fn ci_logs(
    State(state): State<ControlState>,
    headers: RequestAuth,
    Query(query): Query<CiLogsQuery>,
) -> Response {
    if let Err(response) = authed_target(&state, &headers, Verb::CiLogs, &query.worktree).await {
        return response;
    }
    if query.run.is_empty() || query.job.is_empty() {
        return super::http::bad_request("ci logs requires `run` and `job`");
    }
    match state
        .api
        .ci_logs(&query.worktree, &query.run, &query.job, query.tail_lines)
        .await
    {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(super) async fn ci_rerun(
    State(state): State<ControlState>,
    headers: RequestAuth,
    axum::Json(body): axum::Json<super::CiRerunReq>,
) -> Response {
    if let Err(response) = authed_target(&state, &headers, Verb::CiRerun, &body.worktree).await {
        return response;
    }
    match state.api.ci_rerun(body).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(super) async fn ci_cancel(
    State(state): State<ControlState>,
    headers: RequestAuth,
    axum::Json(body): axum::Json<super::CiCancelReq>,
) -> Response {
    if let Err(response) = authed_target(&state, &headers, Verb::CiCancel, &body.worktree).await {
        return response;
    }
    match state.api.ci_cancel(body).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(super) async fn ci_trigger(
    State(state): State<ControlState>,
    headers: RequestAuth,
    axum::Json(body): axum::Json<super::CiTriggerReq>,
) -> Response {
    if let Err(response) = authed_target(&state, &headers, Verb::CiTrigger, &body.worktree).await {
        return response;
    }
    match state.api.ci_trigger(body).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(error) => error.into_response(),
    }
}
