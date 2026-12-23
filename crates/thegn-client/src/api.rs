//! Typed requests for the control API's routes.
//!
//! One `typed_routes!` row per capability generates a builder that takes the
//! route's request DTO and returns an [`ApiRequest`] knowing its reply type, so
//! a caller never spells a method, a path or a JSON body. Send one with
//! [`Client::send`](crate::Client::send), or hand its parts to
//! [`Client::call_json_with`](crate::Client::call_json_with) and
//! [`ApiRequest::decode`] the answer.
//!
//! The typed table covers the capabilities the graphical client calls. Every
//! other routed capability is in [`ROUTE_PATHS`] and reachable, untyped,
//! through [`Client::call_cap`](crate::Client::call_cap). Tests pin both
//! tables against the daemon's own.

use std::marker::PhantomData;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use thegn_proto::control_dto::{
    ActionInvokeReply, ActionInvokeReq, BindingSetReq, BindingsQuery, BindingsReply, CiCancelReply,
    CiCancelReq, CiLogsQuery, CiRerunReply, CiRerunReq, CiRunsQuery, CiTriggerReply, CiTriggerReq,
    CommitBody, ConnectionActionReq, FolderAssignReq, GitDiffQuery, GitDiffReply, GitDiscardReply,
    GitDiscardReq, GitStageLinesReply, GitStageLinesReq, GitSyncReply, GitSyncReq, GitUnstageReply,
    GitUnstageReq, InfoQuery, InfoReply, IssuesQuery, LaunchCatalogReply, LaunchOpenReply,
    LaunchOpenReq, NotifyMarkAllReadReq, NotifyMarkReadReq, OpenSpec, PlacementInspectQuery,
    PlacementInspectReply, PrQueueListReply, PrQueueQuery, SandboxProfileQuery,
    SandboxProfileReply, SearchQueryReply, SearchQueryReq, SearchReplaceReply, SearchReplaceReq,
    SidebarReorderReq, StageBody, WorkspaceAddReq, WorkspaceInfo, WorkspaceRemoveReply,
    WorkspaceRemoveReq, WorktreeCreateReq, WorktreeInfo, WorktreeQuery, WorktreeRemoveReply,
    WorktreeRemoveReq, WorktreeRenameReq,
};

use crate::dto::SessionInfo;
use crate::error::ClientError;
use crate::http::escape;

/// One control API request, ready to send, and the type its answer decodes to.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiRequest<R> {
    /// The capability it invokes.
    pub cap: &'static str,
    /// The HTTP method.
    pub method: &'static str,
    /// The path and query string, already escaped.
    pub path: String,
    /// The JSON body; `None` for a `GET` or `DELETE`.
    pub body: Option<Value>,
    reply: PhantomData<fn() -> R>,
}

impl<R: DeserializeOwned> ApiRequest<R> {
    /// Decode the answer; a mismatch names the capability.
    pub fn decode(&self, reply: Value) -> Result<R, ClientError> {
        serde_json::from_value(reply)
            .map_err(|e| ClientError::InvalidResponse(format!("{}: {e}", self.cap)))
    }
}

impl<R> ApiRequest<R> {
    /// The same request with its answer left as JSON, for a caller that reads
    /// it leniently or passes it on.
    pub fn untyped(self) -> ApiRequest<Value> {
        ApiRequest {
            cap: self.cap,
            method: self.method,
            path: self.path,
            body: self.body,
            reply: PhantomData,
        }
    }
}

/// `(capability, HTTP method, path template)` for every routed capability, in
/// step with the daemon's `API_CALLS`. Method `"WS"` marks a stream.
#[rustfmt::skip]
pub const ROUTE_PATHS: &[(&str, &str, &str)] = &[
    ("me", "GET", "/v1/me"),
    ("fleet.list", "GET", "/v1/fleet"),
    ("env.status", "GET", "/v1/env/status"),
    ("hello", "GET", "/v1/hello"),
    ("actions.list", "GET", "/v1/actions"),
    ("actions.invoke", "POST", "/v1/actions/invoke"),
    ("auth.ws_ticket", "POST", "/v1/auth/ws-ticket"),
    ("sessions.list", "GET", "/v1/sessions"),
    ("sessions.search", "GET", "/v1/sessions/search"),
    ("sessions.open", "POST", "/v1/sessions"),
    ("launch.catalog", "GET", "/v1/launch/catalog"),
    ("launch.open", "POST", "/v1/launch/open"),
    ("sessions.fork", "POST", "/v1/sessions/fork"),
    ("sessions.snapshot", "GET", "/v1/sessions/{s}/snapshot"),
    ("sessions.layout", "GET", "/v1/sessions/{s}/layout"),
    ("sessions.layout_update", "POST", "/v1/sessions/{s}/layout"),
    ("session.model", "GET", "/v1/sessions/{s}/model"),
    ("session.apply_layout", "POST", "/v1/sessions/{s}/layout/apply"),
    ("session.subscribe_layout", "WS", "/v1/sessions/{s}/layout/subscribe"),
    ("sessions.input", "POST", "/v1/sessions/{s}/input"),
    ("sessions.resize", "POST", "/v1/sessions/{s}/resize"),
    ("sessions.wait", "POST", "/v1/sessions/{s}/wait"),
    ("sessions.split", "POST", "/v1/sessions/{s}/split"),
    ("sessions.record", "POST", "/v1/sessions/{s}/record"),
    ("sessions.detach", "POST", "/v1/sessions/{s}/detach"),
    ("sessions.attach", "WS", "/v1/sessions/{s}/attach"),
    ("sessions.kill", "DELETE", "/v1/sessions/{s}"),
    ("events.subscribe", "WS", "/v1/events"),
    ("views.subscribe", "WS", "/v1/views"),
    ("views.get", "GET", "/v1/views/{topic}"),
    ("leases.list", "GET", "/v1/leases"),
    ("worktrees.list", "GET", "/v1/worktrees"),
    ("worktrees.create", "POST", "/v1/worktrees"),
    ("folders.assign", "POST", "/v1/worktrees/folder"),
    ("worktrees.sandbox_profile", "GET", "/v1/worktrees/sandbox-profile"),
    ("worktrees.sandbox_profile_set", "POST", "/v1/worktrees/sandbox-profile/set"),
    ("zones.list", "GET", "/v1/zones"),
    ("zones.assign", "POST", "/v1/zones/assign"),
    ("worktrees.open", "POST", "/v1/worktrees/open"),
    ("skills.list", "GET", "/v1/skills"),
    ("editor.open", "POST", "/v1/editor/open"),
    ("worktrees.remove", "POST", "/v1/worktrees/remove"),
    ("worktrees.rename", "POST", "/v1/worktrees/rename"),
    ("sidebar.reorder", "POST", "/v1/sidebar/reorder"),
    ("workspaces.list", "GET", "/v1/workspaces"),
    ("workspaces.add", "POST", "/v1/workspaces"),
    ("workspaces.remove", "POST", "/v1/workspaces/remove"),
    ("bindings.list", "GET", "/v1/bindings"),
    ("bindings.set", "POST", "/v1/bindings"),
    ("connections.act", "POST", "/v1/connections/act"),
    ("pool.target_adjust", "POST", "/v1/pool/target"),
    ("notify.mark_read", "POST", "/v1/notify/read"),
    ("notify.mark_all_read", "POST", "/v1/notify/read-all"),
    ("git.sync", "POST", "/v1/git/sync"),
    ("git.diff", "GET", "/v1/git/diff"),
    ("git.unstage", "POST", "/v1/git/unstage"),
    ("git.discard", "POST", "/v1/git/discard"),
    ("git.stage_lines", "POST", "/v1/git/stage-lines"),
    ("search.query", "POST", "/v1/search/query"),
    ("search.replace", "POST", "/v1/search/replace"),
    ("issues.list", "GET", "/v1/issues"),
    ("issues.create", "POST", "/v1/issues"),
    ("issues.get", "GET", "/v1/issues/{id}"),
    ("issues.update", "POST", "/v1/issues/{id}"),
    ("issues.comment", "POST", "/v1/issues/{id}/comment"),
    ("dispatches.list", "GET", "/v1/dispatches"),
    ("dispatches.put", "POST", "/v1/dispatches"),
    ("dispatches.set_status", "POST", "/v1/dispatches/{id}/status"),
    ("dispatches.report", "POST", "/v1/dispatches/{id}/report"),
    ("dispatches.note", "POST", "/v1/dispatches/{id}/note"),
    ("preview.fetch", "POST", "/v1/preview/fetch"),
    ("git.status", "GET", "/v1/git/status"),
    ("git.stage", "POST", "/v1/git/stage"),
    ("git.commit", "POST", "/v1/git/commit"),
    ("merge.list", "GET", "/v1/merge/list"),
    ("merge.add", "POST", "/v1/merge/add"),
    ("merge.clear", "POST", "/v1/merge/clear"),
    ("pr.status", "GET", "/v1/pr/status"),
    ("pr_queue.list", "GET", "/v1/pr_queue"),
    ("pr_queue.add", "POST", "/v1/pr_queue/add"),
    ("pr_queue.refresh", "POST", "/v1/pr_queue/refresh"),
    ("shares.start", "POST", "/v1/shares/start"),
    ("shares.stop", "POST", "/v1/shares/stop"),
    ("forwards.add", "POST", "/v1/forwards/add"),
    ("forwards.remove", "POST", "/v1/forwards/remove"),
    ("info.get", "GET", "/v1/info"),
    ("placement.inspect", "POST", "/v1/placement/inspect"),
    ("ci.runs", "GET", "/v1/ci/runs"),
    ("ci.logs", "GET", "/v1/ci/logs"),
    ("ci.rerun", "POST", "/v1/ci/rerun"),
    ("ci.cancel", "POST", "/v1/ci/cancel"),
    ("ci.trigger", "POST", "/v1/ci/trigger"),
    ("agent.sessions", "GET", "/v1/agent/sessions"),
    ("notify.push", "POST", "/v1/notify"),
    ("automations.list", "GET", "/v1/automations"),
    ("automations.test", "POST", "/v1/automations/test"),
    ("tools.run", "POST", "/v1/tools/run"),
    ("overview.get", "POST", "/v1/overview"),
    ("producers.status", "POST", "/v1/producers/status"),
    ("notifications.list", "POST", "/v1/notifications/list"),
    ("notifications.ack", "POST", "/v1/notifications/ack"),
    ("automations.put", "POST", "/v1/automations/put"),
    ("automations.rm", "POST", "/v1/automations/rm"),
    ("automations.enable", "POST", "/v1/automations/enable"),
    ("automations.runs", "POST", "/v1/automations/runs"),
    ("approvals.list", "POST", "/v1/approvals/list"),
    ("approvals.request", "POST", "/v1/approvals/request"),
    ("approvals.resolve", "POST", "/v1/approvals/resolve"),
    ("merge.drain", "POST", "/v1/merge/drain"),
    ("automations.pause", "POST", "/v1/automations/pause"),
    ("automations.resume", "POST", "/v1/automations/resume"),
    ("approvals.redeem", "POST", "/v1/approvals/redeem"),
    ("approvals.answer", "POST", "/v1/approvals/answer"),
    ("automations.halt", "POST", "/v1/automations/halt"),
    ("workers.spawn", "POST", "/v1/workers/spawn"),
    ("workers.list", "POST", "/v1/workers/list"),
    ("workers.status", "POST", "/v1/workers/status"),
    ("workers.transcript", "POST", "/v1/workers/transcript"),
    ("workers.send", "POST", "/v1/workers/send"),
    ("workers.interrupt", "POST", "/v1/workers/interrupt"),
    ("workers.collect", "POST", "/v1/workers/collect"),
    ("workers.cancel", "POST", "/v1/workers/cancel"),
    ("workers.approve", "POST", "/v1/workers/approve"),
    ("mcp_proxy.profile_env", "POST", "/v1/mcp_proxy/profile_env"),
    ("mcp_proxy.status", "GET", "/v1/mcp_proxy/status"),
    ("mcp_proxy.reload", "POST", "/v1/mcp_proxy/reload"),
    ("plugins.status", "GET", "/v1/plugins/status"),
    ("calendar.events", "GET", "/v1/calendar/events"),
    ("calendar.clocks", "GET", "/v1/calendar/clocks"),
    ("pairings.list", "GET", "/v1/pairings"),
    ("pairings.issue", "POST", "/v1/pairings"),
    ("pairings.revoke", "DELETE", "/v1/pairings/{id}"),
    ("pairings.approve", "POST", "/v1/pairings/{id}/approve"),
    ("daemon.shutdown", "POST", "/v1/daemon/shutdown"),
];

fn route(cap: &str) -> Option<(&'static str, &'static str, &'static str)> {
    ROUTE_PATHS.iter().copied().find(|(id, _, _)| *id == cap)
}

/// The path template of `cap`, or `None` when it has no HTTP route.
pub fn route_path(cap: &str) -> Option<&'static str> {
    route(cap).map(|(_, _, path)| path)
}

/// `req` as a query string (with its `?`), or empty when it has no field set.
fn query_string(req: Value) -> Result<String, ClientError> {
    const NOT_FLAT: ClientError = ClientError::InvalidRequestOption("query field must be a scalar");
    let fields = match req {
        Value::Null => return Ok(String::new()),
        Value::Object(fields) => fields,
        _ => return Err(NOT_FLAT),
    };
    let mut out = String::new();
    for (key, value) in fields {
        let text = match value {
            Value::Null => continue,
            Value::String(text) => text,
            Value::Bool(_) | Value::Number(_) => value.to_string(),
            Value::Array(_) | Value::Object(_) => return Err(NOT_FLAT),
        };
        out.push(if out.is_empty() { '?' } else { '&' });
        out.push_str(&format!("{key}={}", escape(&text)));
    }
    Ok(out)
}

/// Build the request for `cap`, whose route must take no path parameter: the
/// request DTO is the query of a `GET` and the JSON body of anything else. `()`
/// is neither.
pub(crate) fn build<R>(cap: &str, req: &impl Serialize) -> Result<ApiRequest<R>, ClientError> {
    let (cap, method, template) =
        route(cap).ok_or(ClientError::InvalidRequestOption("unknown capability"))?;
    if method == "WS" {
        return Err(ClientError::InvalidRequestOption(
            "capability is a stream, not a request",
        ));
    }
    if template.contains('{') {
        return Err(ClientError::InvalidRequestOption(
            "route has a path parameter; use its typed builder",
        ));
    }
    let req = serde_json::to_value(req)
        .map_err(|e| ClientError::InvalidResponse(format!("{cap} request: {e}")))?;
    let mut path = template.to_owned();
    let body = if method == "GET" {
        path.push_str(&query_string(req)?);
        None
    } else {
        Some(req).filter(|body| !body.is_null())
    };
    Ok(ApiRequest {
        cap,
        method,
        path,
        body,
        reply: PhantomData,
    })
}

/// One typed builder per row: `name => "capability", Request, Reply;`.
macro_rules! typed_routes {
    ($($(#[$meta:meta])* $name:ident => $cap:literal, $req:ty, $reply:ty;)*) => {
        $(
            $(#[$meta])*
            pub fn $name(req: &$req) -> Result<ApiRequest<$reply>, ClientError> {
                build($cap, req)
            }
        )*

        /// `(capability, request type, reply type)` of every row.
        #[cfg(test)]
        const TYPED_ROUTES: &[(&str, &str, &str)] =
            &[$(($cap, stringify!($req), stringify!($reply))),*];
    };
}

// A reply is `Value` where the daemon's shape has no DTO in `thegn-proto`.
typed_routes! {
    /// `POST /v1/sessions`: open a session.
    sessions_open => "sessions.open", OpenSpec, SessionInfo;
    /// `GET /v1/launch/catalog`: the launch menu's rows.
    launch_catalog => "launch.catalog", (), LaunchCatalogReply;
    /// `POST /v1/launch/open`: launch one catalog row.
    launch_open => "launch.open", LaunchOpenReq, LaunchOpenReply;
    /// `POST /v1/search/query`: search workspace text.
    search_query => "search.query", SearchQueryReq, SearchQueryReply;
    /// `POST /v1/search/replace`: preview or apply a replacement plan.
    search_replace => "search.replace", SearchReplaceReq, SearchReplaceReply;
    /// `POST /v1/notify/read`: mark one notification read.
    notify_mark_read => "notify.mark_read", NotifyMarkReadReq, Value;
    /// `POST /v1/notify/read-all`: mark every notification read.
    notify_mark_all_read => "notify.mark_all_read", NotifyMarkAllReadReq, Value;
    /// `POST /v1/actions/invoke`: invoke a catalog action.
    actions_invoke => "actions.invoke", ActionInvokeReq, ActionInvokeReply;
    /// `GET /v1/bindings`: a worktree's account, bundle and identity bindings.
    bindings_list => "bindings.list", BindingsQuery, BindingsReply;
    /// `POST /v1/bindings`: pin or clear a binding.
    bindings_set => "bindings.set", BindingSetReq, BindingsReply;
    /// `POST /v1/connections/act`: apply one confirmed connection action.
    connections_act => "connections.act", ConnectionActionReq, BindingsReply;
    /// `GET /v1/git/diff`: the changed files, or one file's hunks.
    git_diff => "git.diff", GitDiffQuery, GitDiffReply;
    /// `POST /v1/git/stage-lines`: stage or unstage hunks and lines.
    git_stage_lines => "git.stage_lines", GitStageLinesReq, GitStageLinesReply;
    /// `POST /v1/git/unstage`: remove paths from the index.
    git_unstage => "git.unstage", GitUnstageReq, GitUnstageReply;
    /// `POST /v1/git/discard`: discard file changes.
    git_discard => "git.discard", GitDiscardReq, GitDiscardReply;
    /// `POST /v1/git/sync`: push, pull or fetch.
    git_sync => "git.sync", GitSyncReq, GitSyncReply;
    /// `POST /v1/git/stage`: stage paths.
    git_stage => "git.stage", StageBody, Value;
    /// `POST /v1/git/commit`: commit the index.
    git_commit => "git.commit", CommitBody, Value;
    /// `POST /v1/ci/rerun`: re-run a CI run.
    ci_rerun => "ci.rerun", CiRerunReq, CiRerunReply;
    /// `POST /v1/ci/cancel`: cancel a CI run.
    ci_cancel => "ci.cancel", CiCancelReq, CiCancelReply;
    /// `POST /v1/ci/trigger`: start a CI workflow.
    ci_trigger => "ci.trigger", CiTriggerReq, CiTriggerReply;
    /// `GET /v1/ci/runs`: a worktree's CI runs.
    ci_runs => "ci.runs", CiRunsQuery, Value;
    /// `GET /v1/ci/logs`: the tail of one CI job's log.
    ci_logs => "ci.logs", CiLogsQuery, Value;
    /// `GET /v1/pr/status`: every worktree's pull request row.
    pr_status => "pr.status", (), Value;
    /// `GET /v1/merge/list`: a repository's merge queue.
    merge_list => "merge.list", WorktreeQuery, Value;
    /// `GET /v1/issues`: tracker issues.
    issues_list => "issues.list", IssuesQuery, Value;
    /// `GET /v1/pr_queue`: a repository's pull request queue.
    pr_queue_list => "pr_queue.list", PrQueueQuery, PrQueueListReply;
    /// `GET /v1/info`: the Info report.
    info_get => "info.get", InfoQuery, InfoReply;
    /// `GET /v1/worktrees/sandbox-profile`: a worktree's pinned isolation profile.
    worktrees_sandbox_profile => "worktrees.sandbox_profile", SandboxProfileQuery, SandboxProfileReply;
    /// `POST /v1/placement/inspect`: a worktree's placement plan and last decision.
    placement_inspect => "placement.inspect", PlacementInspectQuery, PlacementInspectReply;
    /// `POST /v1/worktrees`: create a worktree.
    worktrees_create => "worktrees.create", WorktreeCreateReq, WorktreeInfo;
    /// `POST /v1/worktrees/folder`: file a worktree in a folder, or unfile it.
    folders_assign => "folders.assign", FolderAssignReq, Value;
    /// `POST /v1/worktrees/remove`: close or delete a worktree.
    worktrees_remove => "worktrees.remove", WorktreeRemoveReq, WorktreeRemoveReply;
    /// `POST /v1/worktrees/rename`: rename a worktree.
    worktrees_rename => "worktrees.rename", WorktreeRenameReq, WorktreeInfo;
    /// `POST /v1/sidebar/reorder`: place one sidebar row.
    sidebar_reorder => "sidebar.reorder", SidebarReorderReq, Value;
    /// `POST /v1/workspaces`: register a repository.
    workspaces_add => "workspaces.add", WorkspaceAddReq, WorkspaceInfo;
    /// `POST /v1/workspaces/remove`: forget a repository.
    workspaces_remove => "workspaces.remove", WorkspaceRemoveReq, WorkspaceRemoveReply;
}

/// `DELETE /v1/sessions/{s}`: kill one session. The id is one path segment.
pub fn sessions_kill(session: &str) -> ApiRequest<Value> {
    ApiRequest {
        cap: "sessions.kill",
        method: "DELETE",
        path: format!("/v1/sessions/{}", escape(session)),
        body: None,
        reply: PhantomData,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use thegn_proto::control_dto::GitDiffAgainst;
    use thegn_svc::control::{route_types::route_types_for, routes::API_CALLS};

    use super::*;

    #[test]
    fn route_paths_match_the_server_table() {
        let ours: BTreeSet<_> = ROUTE_PATHS.iter().collect();
        let server: BTreeSet<_> = API_CALLS.iter().collect();
        assert_eq!(ours, server, "copy API_CALLS into ROUTE_PATHS");
        assert_eq!(ROUTE_PATHS.len(), API_CALLS.len(), "a duplicate row");
    }

    #[test]
    fn every_typed_cap_is_a_plain_route_listed_once() {
        let mut seen = BTreeSet::new();
        for (cap, _, _) in TYPED_ROUTES {
            assert!(seen.insert(cap), "{cap} is listed twice");
            let (_, method, path) = route(cap).unwrap_or_else(|| panic!("{cap} is not routed"));
            assert!(method != "WS" && !path.contains('{'), "{cap}: {path}");
        }
        assert!(route("sessions.kill").is_some());
    }

    /// The DTO names are the ones the daemon publishes. A cell the daemon only
    /// describes inline (`{…}`) names no type to compare with.
    #[test]
    fn typed_request_and_reply_types_match_route_types() {
        // Named by the daemon, but not in `thegn-proto` yet.
        const SERVICE_ONLY: [&str; 2] = ["CiRunsReply", "CiLogsReply"];
        for (cap, req, reply) in TYPED_ROUTES {
            let (server_req, server_reply) =
                route_types_for(cap).unwrap_or_else(|| panic!("{cap} has no ROUTE_TYPES row"));
            if !server_req.starts_with('{') {
                let ours = if *req == "()" { "—" } else { req };
                assert_eq!(ours, server_req, "{cap} request");
            }
            if server_reply.starts_with('{') || SERVICE_ONLY.contains(&server_reply) {
                assert_eq!(*reply, "Value", "{cap} reply");
            } else {
                assert_eq!(*reply, server_reply, "{cap} reply");
            }
        }
    }

    /// The path before `?`, and the query's `key=value` pairs.
    fn split(path: &str) -> (&str, BTreeSet<&str>) {
        let (route, query) = path.split_once('?').unwrap_or((path, ""));
        (
            route,
            query.split('&').filter(|kv| !kv.is_empty()).collect(),
        )
    }

    #[test]
    fn git_diff_query_matches_the_old_builder() {
        type Case<'a> = (
            Option<&'a str>,
            Option<GitDiffAgainst>,
            usize,
            &'a [&'a str],
        );
        let cases: [Case<'_>; 4] = [
            (None, None, 0, &["worktree=%2Fw", "offset=0"]),
            (
                None,
                Some(GitDiffAgainst::Head),
                5,
                &["worktree=%2Fw", "against=head", "offset=5"],
            ),
            (
                Some("a b.rs"),
                None,
                2,
                &["worktree=%2Fw", "path=a%20b.rs", "offset=2"],
            ),
            (
                Some("a.rs"),
                Some(GitDiffAgainst::Base),
                9,
                &["worktree=%2Fw", "path=a.rs", "against=base", "offset=9"],
            ),
        ];
        for (path, against, offset, want) in cases {
            let req = git_diff(&GitDiffQuery {
                worktree: "/w".into(),
                path: path.map(str::to_owned),
                against,
                offset,
                ..Default::default()
            })
            .unwrap();
            assert_eq!((req.method, &req.body), ("GET", &None));
            assert_eq!(
                split(&req.path),
                ("/v1/git/diff", want.iter().copied().collect())
            );
        }
    }

    #[test]
    fn query_escaping_and_session_segment() {
        let runs = |worktree: &str| {
            ci_runs(&CiRunsQuery {
                worktree: worktree.into(),
                limit: Some(100),
            })
            .unwrap()
            .path
        };
        assert_eq!(
            split(&runs("a b&c=d/é")).1,
            BTreeSet::from(["worktree=a%20b%26c%3Dd%2F%C3%A9", "limit=100"])
        );
        let logs = ci_logs(&CiLogsQuery {
            worktree: "/w".into(),
            run: "1&2".into(),
            job: "j".into(),
            tail_lines: Some(2000),
        })
        .unwrap();
        assert_eq!(
            split(&logs.path),
            (
                "/v1/ci/logs",
                BTreeSet::from(["worktree=%2Fw", "run=1%262", "job=j", "tail_lines=2000"])
            )
        );
        assert_eq!(sessions_kill("top-a1b2").path, "/v1/sessions/top-a1b2");
        assert_eq!(sessions_kill("a/b c").path, "/v1/sessions/a%2Fb%20c");
    }

    #[test]
    fn an_empty_request_has_no_query_and_no_body() {
        assert_eq!(pr_status(&()).unwrap().path, "/v1/pr/status");
        assert_eq!(
            issues_list(&IssuesQuery::default()).unwrap().path,
            "/v1/issues"
        );
        assert_eq!(build::<Value>("mcp_proxy.reload", &()).unwrap().body, None);
    }

    #[test]
    fn a_query_refuses_what_a_query_string_cannot_carry() {
        for bad in [serde_json::json!({"a": [1]}), serde_json::json!("x")] {
            assert_eq!(
                build::<Value>("git.diff", &bad).unwrap_err(),
                ClientError::InvalidRequestOption("query field must be a scalar")
            );
        }
    }

    #[test]
    fn a_mutation_carries_its_dto_as_the_body() {
        let req = git_stage(&StageBody {
            worktree: "/w".into(),
            paths: vec!["a.rs".into()],
        })
        .unwrap();
        assert_eq!((req.cap, req.method), ("git.stage", "POST"));
        assert_eq!(req.path, "/v1/git/stage");
        assert_eq!(
            req.body,
            Some(serde_json::json!({"worktree": "/w", "paths": ["a.rs"]}))
        );
    }
}
