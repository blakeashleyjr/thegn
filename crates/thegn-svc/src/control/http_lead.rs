//! HTTP adapters for the Lead tool surface (THE-2172).
//!
//! Every route is a `POST` with a typed request body. The [`super::ControlApi`]
//! methods still take and return `serde_json::Value`; these handlers decode the
//! request DTO after authorization, then forward its serialized form. A malformed
//! body is authorized against an empty target before returning 400, so an
//! unauthenticated malformed request receives 401 before the body error.
//!
//! Confinement: a provider-injected route-to-host token (the only
//! target-confined credential, see
//! [`thegn_core::control::RouteToHostTokenBinding`]) is bound to one worktree
//! and is never a Lead caller, so every Lead verb refuses it. `merge.drain`
//! folds a whole repo's queue, so an unbound caller needs `git` (or admin),
//! exactly as the MCP gate for `merge.add`.

use axum::{
    body::Bytes,
    extract::{FromRequest, Request, State},
    response::{IntoResponse, Response},
};
use futures_util::future::BoxFuture;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use thegn_core::approval_request::{
    ApprovalAnswer, ApprovalRedeem, ApprovalRequest, ApprovalResolve, ApprovalsListReply,
    ApprovalsListRequest,
};
use thegn_core::automation_authoring::{
    AutomationRunsQuery, LeadRuleEnable, LeadRulePut, LeadRuleRm,
};
use thegn_core::automation_control::{HaltRequest, MergeDrainRequest};
use thegn_core::control::{RouteToHostTokenBinding, Scope, Verb};
use thegn_core::control_wire::ProfileEnvRequest;
use thegn_core::notification_query::{NotificationsAckRequest, NotificationsListRequest};
use thegn_core::overview::OverviewRequest;

use super::http::{
    ControlState, RequestAuth, authed_shaped, authed_target, bad_request, forbidden_topic_response,
};
use super::{ControlApi, ControlError, ControlResult, LeadCaller, ProfileEnvCaller};

/// A typed body that has to be a JSON object. `Json` alone also fills a struct
/// from an array, by position, so `[]` would pass for a request whose fields
/// are all optional.
pub(super) struct JsonObject<T>(pub(super) T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for JsonObject<T> {
    /// The text of the `400` a handler answers once the caller is authorized.
    type Rejection = String;

    async fn from_request(request: Request, state: &S) -> Result<Self, String> {
        let (parts, body) = request.into_parts();
        let bytes = Bytes::from_request(Request::from_parts(parts.clone(), body), state)
            .await
            .map_err(|rejection| rejection.body_text())?;
        let array = bytes.trim_ascii_start().starts_with(b"[");
        let request = Request::from_parts(parts, bytes.into());
        match axum::Json::<T>::from_request(request, state).await {
            Ok(_) if array => Err("the request body must be a JSON object".into()),
            Ok(axum::Json(value)) => Ok(Self(value)),
            Err(rejection) => Err(rejection.body_text()),
        }
    }
}

/// One Lead verb's trait method, as a plain function pointer (non-capturing
/// closures coerce to it), so one helper serves every Lead route.
type LeadCall = for<'a> fn(&'a dyn ControlApi, Value) -> BoxFuture<'a, ControlResult<Value>>;

/// The audit / authorization target for a Lead body: `worktree` when present,
/// else `name` for the automation verbs, else `""`.
fn lead_target(verb: Verb, body: &Value) -> String {
    if let Some(worktree) = body.get("worktree").and_then(Value::as_str) {
        return worktree.to_string();
    }
    let automation = matches!(
        verb,
        Verb::AutomationsPut | Verb::AutomationsRm | Verb::AutomationsEnable
    );
    if automation && let Some(name) = body.get("name").and_then(Value::as_str) {
        return name.to_string();
    }
    String::new()
}

/// The user-level view topic whose data a Lead-surface verb returns, if any.
/// For an ordinary pairing, `notifications.list` is the inbox itself and
/// `overview.get` folds the same rows into its attention list, so the pairing
/// needs the `notifications` topic for either, exactly as
/// `views.get notifications` does. A paired device's `overview.get` and
/// `notifications.list` are filtered to its worktrees and exempt (see
/// `inbox_refused`).
const INBOX_TOPIC: &str = "notifications";

/// Whether `ctx` may not call `verb` because it would read the notification
/// inbox without the pairing's `--allow-topic notifications` grant. The local
/// OWNER and the Lead (confined by design, never topic-scoped) are exempt; an
/// in-process dispatch admitted for a remote sender is neither.
///
/// A paired device is exempt too: `lead_post` reduces both replies to rows of
/// the policy's own worktrees, and the device policy must name the capability
/// (`pair phone --inbox` for `notifications.list`), so the topic, which guards
/// the whole inbox, has nothing left to guard.
fn inbox_refused(verb: Verb, ctx: &super::auth::AuthCtx) -> bool {
    matches!(verb, Verb::NotificationsList | Verb::OverviewGet)
        && ctx.device.is_none()
        && !ctx.is_local_owner()
        && !ctx.lead_confined
        && !ctx.allows_user_topic(INBOX_TOPIC)
}

/// Authenticate, refuse confined tokens, then validate and forward the body.
async fn lead_post<T>(
    state: &ControlState,
    headers: &RequestAuth,
    verb: Verb,
    body: Result<JsonObject<T>, String>,
    call: LeadCall,
) -> Response
where
    T: DeserializeOwned + Serialize,
{
    let (target, parsed, serialized) = match body {
        Ok(JsonObject(request)) => {
            let value = serde_json::to_value(&request);
            let target = value
                .as_ref()
                .map_or_else(|_| String::new(), |body| lead_target(verb, body));
            (target, Ok(request), Some(value))
        }
        Err(rejection) => (String::new(), Err(rejection), None),
    };
    let ctx = match authed_target(state, headers, verb, &target).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };
    if RouteToHostTokenBinding::parse_label(&ctx.label).is_some() {
        return ControlError::FailedPrecondition("confined token".into()).into_response();
    }
    if inbox_refused(verb, &ctx) {
        return forbidden_topic_response(INBOX_TOPIC);
    }
    if matches!(verb, Verb::ApprovalsRedeem)
        && !super::auth::implicit_local_admin(
            state.local_admin,
            state.daemon_euid,
            headers.peer.as_ref(),
        )
    {
        return ControlError::FailedPrecondition(
            "approvals.redeem is answered only on the local transport or through the signed push inbox; a token cannot redeem".into(),
        )
        .into_response();
    }
    if matches!(verb, Verb::MergeDrain) && !ctx.may_route_merge(&target) {
        return ControlError::NoScope { need: Scope::Git }.into_response();
    }
    match parsed {
        Ok(_) => {}
        Err(rejection) => return bad_request(&rejection),
    }
    let body = match serialized {
        Some(Ok(body)) => body,
        Some(Err(error)) => return ControlError::Internal(error.into()).into_response(),
        None => {
            return ControlError::Internal(anyhow::anyhow!("decoded request body disappeared"))
                .into_response();
        }
    };
    if verb == Verb::OverviewGet
        && let Some(device) = &ctx.device
    {
        let mut request_body = body;
        if let Some(object) = request_body.as_object_mut() {
            drop(object.remove("workspace"));
        }
        let requested: thegn_core::overview::OverviewRequest =
            serde_json::from_value(request_body).unwrap_or_default();
        let limit = requested.effective_limit();
        // Fetch the full bounded set so filtering happens before the caller's limit.
        let full = serde_json::json!({ "limit": thegn_core::overview::MAX_LIMIT });
        return match state.api.overview_get(full).await {
            Ok(reply) => axum::Json(thegn_core::overview::filter_for_device(
                &reply,
                &device.policy,
                limit,
            ))
            .into_response(),
            Err(error) => error.into_response(),
        };
    }
    if verb == Verb::ApprovalsList
        && let Some(device) = &ctx.device
    {
        let request: ApprovalsListRequest = match serde_json::from_value(body) {
            Ok(request) => request,
            Err(error) => return bad_request(&error.to_string()),
        };
        let limit = request
            .limit
            .unwrap_or(50)
            .clamp(1, thegn_core::approval_request::MAX_LIST_LIMIT);
        let mut full = serde_json::json!({"worktrees": device.policy.worktrees});
        if let (Some(issue_id), Some(object)) = (request.issue_id, full.as_object_mut()) {
            object.insert("issue_id".into(), Value::String(issue_id));
        }
        full["limit"] = serde_json::json!(thegn_core::approval_request::MAX_LIST_LIMIT);
        return match state.api.approvals_list(full).await {
            Ok(reply) => match serde_json::from_value::<ApprovalsListReply>(reply) {
                Ok(reply) => axum::Json(filter_approvals_for_device(&device.policy, reply, limit))
                    .into_response(),
                Err(error) => ControlError::Internal(error.into()).into_response(),
            },
            Err(error) => error.into_response(),
        };
    }
    if verb == Verb::NotificationsList
        && let Some(device) = &ctx.device
    {
        let request: NotificationsListRequest = match serde_json::from_value(body.clone()) {
            Ok(request) => request,
            Err(error) => return bad_request(&error.to_string()),
        };
        let limit = request.effective_limit();
        // Fetch the full bounded set so filtering happens before the caller's limit.
        let mut full = body;
        full["limit"] = serde_json::json!(thegn_core::notification_query::MAX_LIMIT);
        return match state.api.notifications_list(full).await {
            Ok(reply) => axum::Json(filter_notifications_for_device(
                &device.policy,
                &reply,
                limit,
            ))
            .into_response(),
            Err(error) => error.into_response(),
        };
    }
    match call(state.api.as_ref(), body).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(error) => error.into_response(),
    }
}

/// Declare one `POST` handler per Lead verb: `(handler, Verb, trait method)`.
macro_rules! lead_handlers {
    ($(($handler:ident, $verb:ident, $method:ident, $request:ty)),+ $(,)?) => {
        $(
            pub(super) async fn $handler(
                State(state): State<ControlState>,
                headers: RequestAuth,
                body: Result<JsonObject<$request>, String>,
            ) -> Response {
                lead_post(&state, &headers, Verb::$verb, body, |api, req| api.$method(req)).await
            }
        )+
    };
}

lead_handlers!(
    (overview_get, OverviewGet, overview_get, OverviewRequest),
    // b163: producer and inbox state (Read; the Lead may call it).
    (
        producers_status,
        ProducersStatus,
        producers_status,
        super::EmptyRequest
    ),
    (
        notifications_list,
        NotificationsList,
        notifications_list,
        NotificationsListRequest
    ),
    (
        notifications_ack,
        NotificationsAck,
        notifications_ack,
        NotificationsAckRequest
    ),
    (
        automations_put,
        AutomationsPut,
        automations_put,
        LeadRulePut
    ),
    (automations_rm, AutomationsRm, automations_rm, LeadRuleRm),
    (
        automations_enable,
        AutomationsEnable,
        automations_enable,
        LeadRuleEnable
    ),
    (
        automations_runs,
        AutomationsRuns,
        automations_runs,
        AutomationRunsQuery
    ),
    (
        approvals_list,
        ApprovalsList,
        approvals_list,
        ApprovalsListRequest
    ),
    (
        approvals_request,
        ApprovalsRequest,
        approvals_request,
        ApprovalRequest
    ),
    (
        approvals_resolve,
        ApprovalsResolve,
        approvals_resolve,
        ApprovalResolve
    ),
    (merge_drain, MergeDrain, merge_drain, MergeDrainRequest),
    // THE-2197 kill switch: pause is Write; resume is Admin (operator only).
    (
        automations_pause,
        AutomationsPause,
        automations_pause,
        super::EmptyRequest
    ),
    (
        automations_resume,
        AutomationsResume,
        automations_resume,
        super::EmptyRequest
    ),
    // b155: the phone's answer (Write; the Lead is refused) and the
    // operator's kill switch (Admin).
    (
        approvals_redeem,
        ApprovalsRedeem,
        approvals_redeem,
        ApprovalRedeem
    ),
    (
        automations_halt,
        AutomationsHalt,
        automations_halt,
        HaltRequest
    ),
);

/// `approvals.answer` is restricted to paired devices and binds attribution
/// from the verified token, never from caller supplied JSON.
pub(super) async fn approvals_answer(
    State(state): State<ControlState>,
    headers: RequestAuth,
    body: Result<JsonObject<ApprovalAnswer>, String>,
) -> Response {
    let parsed = body
        .as_ref()
        .ok()
        .map(|JsonObject(answer)| answer.notification_id);
    let target = parsed.map_or_else(
        || "notification:unknown".into(),
        |id| format!("notification:{id}"),
    );
    let ctx = match authed_target(&state, &headers, Verb::ApprovalsAnswer, &target).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };
    if RouteToHostTokenBinding::parse_label(&ctx.label).is_some() {
        return ControlError::FailedPrecondition("confined token".into()).into_response();
    }
    let Some(device) = &ctx.device else {
        return ControlError::FailedPrecondition(
            "approvals.answer is for paired devices; use approvals.resolve or the push inbox"
                .into(),
        )
        .into_response();
    };
    let answer = match body {
        Ok(JsonObject(answer)) => answer,
        Err(rejection) => return bad_request(&rejection),
    };
    let pending = match state
        .api
        .approvals_list(serde_json::json!({
            "limit": thegn_core::approval_request::MAX_LIST_LIMIT,
            "worktrees": device.policy.worktrees
        }))
        .await
    {
        Ok(reply) => match serde_json::from_value::<ApprovalsListReply>(reply) {
            Ok(reply) => reply.pending,
            Err(error) => return ControlError::Internal(error.into()).into_response(),
        },
        Err(error) => return error.into_response(),
    };
    let Some(row) = pending
        .iter()
        .find(|row| row.notification_id == answer.notification_id)
    else {
        return ControlError::NotFound(format!(
            "no pending approval with id {}",
            answer.notification_id
        ))
        .into_response();
    };
    if row.description.is_empty() {
        return ControlError::FailedPrecondition("approval request is unverified".into())
            .into_response();
    }
    let worktree = Some(row.worktree.as_str());
    let facts = thegn_core::device_policy::TargetFacts {
        verb: Verb::ApprovalsAnswer,
        worktree,
        is_agent_pane: false,
        wait_uses_regex: false,
    };
    if let Err(refusal) = thegn_core::device_policy::check_target(&device.policy, &facts) {
        super::http::audit_device_refusal(
            &ctx.pairing_id,
            &ctx.label,
            Verb::ApprovalsAnswer,
            &target,
        );
        return super::http::error_json(
            axum::http::StatusCode::FORBIDDEN,
            super::ControlErrorCode::NoScope,
            &refusal.to_string(),
        );
    }
    // A paired device, not the Lead: `audit` keeps it out of the Lead call log.
    super::http::audit(
        &ctx,
        Verb::ApprovalsAnswer,
        &target,
        thegn_core::control_audit::AuditOutcome::Ok,
    );
    match state
        .api
        .approvals_answer(
            match serde_json::to_value(answer) {
                Ok(body) => body,
                Err(error) => return ControlError::Internal(error.into()).into_response(),
            },
            format!("device:{}", ctx.pairing_id),
            device.policy.worktrees.clone(),
        )
        .await
    {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(error) => error.into_response(),
    }
}

/// Keep approval history private to devices and filter pending requests by
/// registered worktree before applying the device's requested limit.
fn filter_approvals_for_device(
    policy: &thegn_core::device_policy::DevicePolicy,
    mut reply: thegn_core::approval_request::ApprovalsListReply,
    limit: usize,
) -> thegn_core::approval_request::ApprovalsListReply {
    reply.approvals.clear();
    reply
        .pending
        .retain(|row| thegn_core::device_policy::allows_worktree(policy, &row.worktree));
    reply.pending.truncate(limit);
    reply
}

/// The rows of a `notifications.list` reply tagged with one of the device's
/// worktrees, in reply order. Untagged rows are outside every fence.
fn device_notification_rows<'a>(
    policy: &'a thegn_core::device_policy::DevicePolicy,
    reply: &'a Value,
) -> impl Iterator<Item = &'a Value> {
    reply
        .get("notifications")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(move |row| {
            row.get("worktree_path")
                .and_then(Value::as_str)
                .is_some_and(|path| thegn_core::device_policy::allows_worktree(policy, path))
        })
}

/// Build the `notifications.list` reply visible to a device: only rows from
/// its worktrees, then its limit. `unread_total` is recounted over the rows
/// inside the fence, so a device never learns the size of other inboxes.
fn filter_notifications_for_device(
    policy: &thegn_core::device_policy::DevicePolicy,
    reply: &Value,
    limit: usize,
) -> Value {
    let rows: Vec<&Value> = device_notification_rows(policy, reply).collect();
    let unread_total = rows
        .iter()
        .filter(|row| row.get("read").and_then(Value::as_bool) == Some(false))
        .count();
    let notifications: Vec<&Value> = rows.into_iter().take(limit).collect();
    serde_json::json!({ "notifications": notifications, "unread_total": unread_total })
}

/// Whether a listed row is an approval request, which only an approval answer
/// may retire (THE-3421).
fn is_approval_request_row(row: &Value) -> bool {
    row.get("kind").and_then(Value::as_str)
        == Some(thegn_core::notification::NotificationKind::AgentAttention.as_str())
        && row
            .get("issue_id")
            .and_then(Value::as_str)
            .is_some_and(|source| thegn_core::approval_request::parse_source_ref(source).is_some())
}

/// The `worktree` filter values that cover a policy's worktrees. That filter is
/// an exact match while `allows_worktree` ignores a trailing slash, so each
/// worktree is looked up with and without one.
fn device_worktree_filters(
    policy: &thegn_core::device_policy::DevicePolicy,
) -> std::collections::BTreeSet<String> {
    policy
        .worktrees
        .iter()
        .flat_map(|worktree| {
            let path = worktree.trim_end_matches('/');
            [path.to_owned(), format!("{path}/")]
        })
        .collect()
}

/// The ids tagged `worktree` that a device with `policy` may mark read, from
/// the newest `MAX_LIMIT` rows (or unread rows) with that tag. Rows of other
/// worktrees never use up the window.
async fn device_markable_ids(
    state: &ControlState,
    policy: &thegn_core::device_policy::DevicePolicy,
    worktree: &str,
    unread_only: bool,
) -> ControlResult<Vec<i64>> {
    let reply = state
        .api
        .notifications_list(serde_json::json!({
            "limit": thegn_core::notification_query::MAX_LIMIT,
            "unread": unread_only,
            "worktree": worktree,
        }))
        .await?;
    Ok(device_notification_rows(policy, &reply)
        .filter(|row| !is_approval_request_row(row))
        .filter_map(|row| row.get("id").and_then(Value::as_i64))
        .collect())
}

/// The unread ids a device's mark-all-read clears: the newest `MAX_LIMIT` of
/// each worktree filter.
pub(super) async fn device_unread_ids(
    state: &ControlState,
    policy: &thegn_core::device_policy::DevicePolicy,
) -> ControlResult<Vec<i64>> {
    let mut ids = Vec::new();
    for worktree in device_worktree_filters(policy) {
        ids.extend(device_markable_ids(state, policy, &worktree, true).await?);
    }
    Ok(ids)
}

/// Whether a device with `policy` may mark `id` read. Unread rows are searched
/// apart from the full history, so read rows cannot hide an old unread one. A
/// row below both windows of its worktree fails closed.
pub(super) async fn device_may_mark(
    state: &ControlState,
    policy: &thegn_core::device_policy::DevicePolicy,
    id: i64,
) -> ControlResult<bool> {
    let worktrees = device_worktree_filters(policy);
    for unread_only in [true, false] {
        for worktree in &worktrees {
            let ids = device_markable_ids(state, policy, worktree, unread_only).await?;
            if ids.contains(&id) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// `mcp_proxy.profile_env` (THE-2222). Read scope; a Lead-confined caller
/// passes the transport as [`thegn_core::lead_confine::RequestShape::DaemonGated`]
/// and the daemon decides from [`ProfileEnvCaller`], which is built here from
/// the verified token only.
pub(super) async fn mcp_proxy_profile_env(
    State(state): State<ControlState>,
    headers: RequestAuth,
    body: Result<JsonObject<ProfileEnvRequest>, String>,
) -> Response {
    let ctx = match authed_shaped(
        &state,
        &headers,
        Verb::McpProxyProfileEnv,
        "",
        &thegn_core::lead_confine::RequestShape::DaemonGated,
    )
    .await
    {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };
    if RouteToHostTokenBinding::parse_label(&ctx.label).is_some() {
        return ControlError::FailedPrecondition("confined token".into()).into_response();
    }
    let body = match body {
        Ok(JsonObject(body)) => body,
        Err(rejection) => return bad_request(&rejection),
    };
    let caller = profile_env_caller(&ctx);
    let body = match serde_json::to_value(body) {
        Ok(body) => body,
        Err(error) => return ControlError::Internal(error.into()).into_response(),
    };
    match state.api.mcp_proxy_profile_env(body, caller).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(error) => error.into_response(),
    }
}

/// `agents.run` (THE-4051): the Lead's lane start. The body stays raw JSON so
/// that an unknown field reaches the daemon's own check and is refused as
/// `lead-confined:` rather than as a decode error. The [`LeadCaller`] is built
/// here from the verified token only.
pub(super) async fn agents_run(
    State(state): State<ControlState>,
    headers: RequestAuth,
    body: Result<axum::Json<Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let target = body
        .as_ref()
        .ok()
        .and_then(|axum::Json(body)| body.get("issue_id"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let ctx = match authed_shaped(
        &state,
        &headers,
        Verb::AgentRun,
        &target,
        &thegn_core::lead_confine::RequestShape::DaemonGated,
    )
    .await
    {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };
    if RouteToHostTokenBinding::parse_label(&ctx.label).is_some() {
        return ControlError::FailedPrecondition("confined token".into()).into_response();
    }
    let body = match body {
        Ok(axum::Json(body)) if body.is_object() => body,
        Ok(_) => return bad_request("agents.run takes a JSON object"),
        Err(rejection) => return bad_request(&rejection.body_text()),
    };
    let caller = ctx.lead_confined.then(|| LeadCaller {
        pairing_id: ctx.pairing_id.clone(),
        label: ctx.label.clone(),
    });
    match state.api.agents_run(body, caller).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(error) => error.into_response(),
    }
}

/// The trusted caller facts for `mcp_proxy.profile_env`.
fn profile_env_caller(ctx: &super::auth::AuthCtx) -> ProfileEnvCaller {
    ProfileEnvCaller {
        lead_label: ctx.lead_confined.then(|| ctx.label.clone()),
        admin: !ctx.lead_confined && ctx.scopes.allows(Scope::Admin),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        filter_approvals_for_device, filter_notifications_for_device, inbox_refused, lead_target,
        profile_env_caller,
    };
    use crate::control::auth::AuthCtx;
    use thegn_core::control::{ScopeSet, Verb};

    fn pairing(label: &str, lead_confined: bool, allow_topics: &[&str]) -> AuthCtx {
        AuthCtx {
            pairing_id: "p".into(),
            label: label.into(),
            scopes: ScopeSet::parse("read"),
            device: None,
            lead_confined,
            allow_topics: allow_topics.iter().map(|t| (*t).to_string()).collect(),
            admitted: None,
            same_user_peer: false,
        }
    }

    #[test]
    fn inbox_reads_need_the_notifications_topic_for_a_remote_pairing() {
        for verb in [Verb::NotificationsList, Verb::OverviewGet] {
            // A read-scoped remote pairing with no grant is refused.
            assert!(inbox_refused(verb, &pairing("phone", false, &[])));
            // An unrelated topic grant does not help.
            assert!(inbox_refused(verb, &pairing("phone", false, &["calendar"])));
            // The grant, or the wildcard, does.
            assert!(!inbox_refused(
                verb,
                &pairing("phone", false, &["notifications"])
            ));
            assert!(!inbox_refused(verb, &pairing("phone", false, &["*"])));
            // The local peer and the Lead are exempt by design.
            assert!(!inbox_refused(verb, &AuthCtx::local_admin()));
            assert!(!inbox_refused(verb, &pairing("lead:g/0", true, &[])));
            // An envelope admitted for a remote sender is neither: refused.
            assert!(inbox_refused(
                verb,
                &AuthCtx::admitted(verb_capability(verb))
            ));
        }
        // Verbs that do not read the inbox are never refused here.
        assert!(!inbox_refused(
            Verb::ProducersStatus,
            &pairing("phone", false, &[])
        ));
    }

    /// Both device replies are reduced to the policy's own worktrees, so the
    /// topic gate does not apply to them; the capability list still does.
    #[test]
    fn a_device_overview_and_inbox_need_no_notifications_topic() {
        let mut device = pairing("phone", false, &[]);
        device.device = Some(crate::control::auth::DeviceCtx {
            policy: thegn_core::device_policy::DevicePolicy::phone_default(["/work"]),
            bound_peer: Some("device-peer".into()),
        });
        assert!(!inbox_refused(Verb::OverviewGet, &device));
        assert!(!inbox_refused(Verb::NotificationsList, &device));
    }

    fn verb_capability(verb: Verb) -> &'static str {
        match verb {
            Verb::NotificationsList => "notifications.list",
            Verb::OverviewGet => "overview.get",
            other => panic!("no capability fixture for {other:?}"),
        }
    }

    #[test]
    fn profile_env_caller_comes_from_the_token_only() {
        let admin = profile_env_caller(&AuthCtx::local_admin());
        assert!(admin.admin && admin.lead_label.is_none());
        // An envelope admitted for a remote sender never overrides as admin.
        let admitted = profile_env_caller(&AuthCtx::admitted("mcp_proxy.profile_env"));
        assert!(!admitted.admin && admitted.lead_label.is_none());
        let lead = profile_env_caller(&AuthCtx {
            pairing_id: "p".into(),
            label: "lead:g/0".into(),
            scopes: ScopeSet::parse("read,write"),
            device: None,
            lead_confined: true,
            allow_topics: Vec::new(),
            admitted: None,
            same_user_peer: false,
        });
        assert_eq!(lead.lead_label.as_deref(), Some("lead:g/0"));
        assert!(!lead.admin);
        let phone = profile_env_caller(&AuthCtx {
            pairing_id: "p".into(),
            label: "phone".into(),
            scopes: ScopeSet::parse("read"),
            device: None,
            lead_confined: false,
            allow_topics: Vec::new(),
            admitted: None,
            same_user_peer: false,
        });
        assert!(!phone.admin && phone.lead_label.is_none());
        // A confined caller is never admin, even with an admin grant.
        let odd = profile_env_caller(&AuthCtx {
            pairing_id: "p".into(),
            label: "lead".into(),
            scopes: ScopeSet::parse("admin"),
            device: None,
            lead_confined: true,
            allow_topics: Vec::new(),
            admitted: None,
            same_user_peer: false,
        });
        assert!(!odd.admin);
    }
    use serde_json::json;

    #[test]
    fn lead_target_prefers_worktree_then_automation_name() {
        let both = json!({ "worktree": "/w", "name": "r" });
        assert_eq!(lead_target(Verb::AutomationsRm, &both), "/w");
        assert_eq!(
            lead_target(Verb::AutomationsEnable, &json!({ "name": "r" })),
            "r"
        );
        // `name` only names a target for the automation verbs.
        assert_eq!(lead_target(Verb::OverviewGet, &json!({ "name": "r" })), "");
        assert_eq!(lead_target(Verb::NotificationsList, &json!([])), "");
        assert_eq!(lead_target(Verb::MergeDrain, &json!({ "worktree": 3 })), "");
    }

    #[test]
    fn filter_approvals_for_device_filters_trailing_slashes_before_limit() {
        let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work/"]);
        let pending =
            |notification_id, worktree: &str| thegn_core::approval_request::PendingApproval {
                issue_id: format!("i{notification_id}"),
                stage: "s".into(),
                commit_sha: "c".into(),
                worktree: worktree.into(),
                requested_at: notification_id,
                notification_id,
                message: String::new(),
                description: String::new(),
            };
        let reply = thegn_core::approval_request::ApprovalsListReply {
            approvals: Vec::new(),
            pending: vec![
                pending(1, "/other"),
                pending(2, "/work"),
                pending(3, "/work/"),
            ],
        };
        let filtered = filter_approvals_for_device(&policy, reply, 1);
        assert!(filtered.approvals.is_empty());
        assert_eq!(filtered.pending.len(), 1);
        assert_eq!(filtered.pending[0].notification_id, 2);
    }

    #[test]
    fn filter_notifications_for_device_filters_before_limit() {
        let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"]);
        let row = |id: i64, worktree: &str, read: bool| json!({ "id": id, "worktree_path": worktree, "read": read });
        let reply = json!({
            "notifications": [
                row(1, "/other", false),
                row(2, "", false),
                row(3, "/work/", false),
                row(4, "/work", true),
                row(5, "/work", false),
            ],
            "unread_total": 40,
        });
        let filtered = filter_notifications_for_device(&policy, &reply, 1);
        assert_eq!(
            filtered,
            json!({ "notifications": [row(3, "/work/", false)], "unread_total": 2 })
        );
    }
}
