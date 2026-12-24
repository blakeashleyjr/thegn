//! HTTP adapters for the agent-only cloud worker verbs (THE-2878).
//!
//! Every route is a `POST` with a typed `thegn_core::worker_api` body, so the
//! generic client's `build_call` and `thegn api call` carry those shapes
//! unchanged. The handlers authenticate, apply the Lead confinement shape, and
//! forward to [`super::ControlApi::workers_call`]; the daemon owns behaviour.
//!
//! Confinement: a Lead-confined caller reaches `spawn`/`send`/`interrupt`/
//! `cancel` only through the daemon's ownership check (the verb rows are
//! `AllowIf` with a daemon-gated shape); `collect` and `approve` are refused
//! for the Lead by their rows. A provider-injected route-to-host token is
//! bound to one worktree and is never a worker caller.

use axum::{
    extract::State,
    response::{IntoResponse, Response},
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use thegn_core::control::{RouteToHostTokenBinding, Scope, Verb};
use thegn_core::lead_confine::RequestShape;
use thegn_core::worker_api::{
    WorkerApproveRequest, WorkerIdRequest, WorkerListRequest, WorkerSendRequest,
    WorkerSpawnRequest, WorkerTranscriptRequest,
};

use super::http::{ControlState, RequestAuth, authed_shaped, authed_shaped_also, bad_request};
use super::{ControlError, LeadCaller};

/// The audit target of a worker body: the worker id, else the worktree.
fn worker_target(body: &Value) -> String {
    ["id", "worktree"]
        .into_iter()
        .find_map(|key| body.get(key).and_then(Value::as_str))
        .unwrap_or_default()
        .to_string()
}

async fn worker_post<T>(
    state: &ControlState,
    headers: &RequestAuth,
    verb: Verb,
    body: Result<axum::Json<T>, axum::extract::rejection::JsonRejection>,
) -> Response
where
    T: DeserializeOwned + Serialize,
{
    let (target, parsed) = match body {
        Ok(axum::Json(request)) => {
            let value = serde_json::to_value(&request).unwrap_or_default();
            (worker_target(&value), Ok(request))
        }
        Err(rejection) => (String::new(), Err(rejection)),
    };
    // Granting an approval is the operator's: the catalog write scope and the
    // device-policy and Lead gates run first, then the admin requirement is
    // enforced before the `ok` audit, so a refused write token is audited as
    // `no_scope` and never as an allowed `workers.approve`.
    let shape = RequestShape::DaemonGated;
    let authorized = if verb == Verb::WorkersApprove {
        authed_shaped_also(state, headers, verb, Scope::Admin, &target, &shape).await
    } else {
        authed_shaped(state, headers, verb, &target, &shape).await
    };
    let ctx = match authorized {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };
    if RouteToHostTokenBinding::parse_label(&ctx.label).is_some() {
        return ControlError::FailedPrecondition("confined token".into()).into_response();
    }
    let request = match parsed {
        Ok(request) => request,
        Err(rejection) => return bad_request(&rejection.body_text()),
    };
    let body = match serde_json::to_value(request) {
        Ok(body) => body,
        Err(error) => return super::ControlError::Internal(error.into()).into_response(),
    };
    let caller = ctx.lead_confined.then(|| LeadCaller {
        pairing_id: ctx.pairing_id.clone(),
        label: ctx.label.clone(),
    });
    match state.api.workers_call(verb, body, caller).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(error) => error.into_response(),
    }
}

/// Declare one `POST` handler per worker verb.
macro_rules! worker_handlers {
    ($(($handler:ident, $verb:ident, $request:ty)),+ $(,)?) => {
        $(
            pub(super) async fn $handler(
                State(state): State<ControlState>,
                headers: RequestAuth,
                body: Result<axum::Json<$request>, axum::extract::rejection::JsonRejection>,
            ) -> Response {
                worker_post(&state, &headers, Verb::$verb, body).await
            }
        )+
    };
}

worker_handlers!(
    (workers_spawn, WorkersSpawn, WorkerSpawnRequest),
    (workers_list, WorkersList, WorkerListRequest),
    (workers_status, WorkersStatus, WorkerIdRequest),
    (workers_transcript, WorkersTranscript, WorkerTranscriptRequest),
    (workers_send, WorkersSend, WorkerSendRequest),
    (workers_interrupt, WorkersInterrupt, WorkerIdRequest),
    (workers_collect, WorkersCollect, WorkerIdRequest),
    (workers_cancel, WorkersCancel, WorkerIdRequest),
    (workers_approve, WorkersApprove, WorkerApproveRequest),
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_prefers_the_worker_id() {
        assert_eq!(
            worker_target(&serde_json::json!({"id": "wk-1", "worktree": "/w"})),
            "wk-1"
        );
        assert_eq!(worker_target(&serde_json::json!({"worktree": "/w"})), "/w");
        assert_eq!(worker_target(&serde_json::json!({})), "");
    }
}
