//! Typed requests for the control API's routes.
//!
//! Every row of [`thegn_proto::for_each_control_route!`] — the table the daemon
//! builds its own `API_CALLS` and `ROUTE_TYPES` from — generates one builder
//! here, named after the capability: path parameters first, then the request.
//! It returns an [`ApiRequest`] knowing its reply type (a [`StreamRequest`] for
//! a stream), so a caller never spells a method, a path or a JSON body. Send
//! one with [`Client::send`](crate::Client::send), or hand its parts to
//! [`Client::call_json_with`](crate::Client::call_json_with) and
//! [`ApiRequest::decode`] the answer.
//!
//! A request or reply is `Value` where the schema describes it inline, or names
//! a type `thegn-proto` does not hold yet; a test pins that second list.
//!
//! Method, path, query and body come from the daemon's own routing rules
//! ([`build_call`]), which also serve [`Client::call_cap`](crate::Client::call_cap).

use std::marker::PhantomData;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use thegn_proto::control_dto::*;
use thegn_proto::control_routes::{api_call_for, build_call, encode_query, fill_path};
use thegn_proto::control_wire::{
    ApplyLayoutRequest, LayoutApplyReply, ProfileEnvRequest, SessionModel,
};
use thegn_proto::view::{ViewCommand, ViewReply};

use crate::error::ClientError;

/// One control API request, ready to send, and the type its answer decodes to.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiRequest<R> {
    /// The capability it invokes.
    pub cap: &'static str,
    /// The HTTP method.
    pub method: &'static str,
    /// The path and query string, already escaped.
    pub path: String,
    /// The JSON body; `None` for a `GET`, a `DELETE` or a route taking none.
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

/// The entry point of a streaming capability: where to open it. The attach,
/// event and view streams are driven by [`Client::attach`](crate::Client::attach),
/// [`Client::subscribe_events`](crate::Client::subscribe_events) and
/// [`Client::subscribe_views`](crate::Client::subscribe_views).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamRequest {
    /// The capability it invokes.
    pub cap: &'static str,
    /// The path and query string, already escaped.
    pub path: String,
}

/// The path template of `cap`, or `None` when it has no HTTP route.
pub fn route_path(cap: &str) -> Option<&'static str> {
    api_call_for(cap).map(|(_, path)| path)
}

/// `req` as the parameter map the routing rules take, and whether it was empty
/// (`()`), so no body is owed.
fn params(req: &impl Serialize) -> Result<(Map<String, Value>, bool), ClientError> {
    match serde_json::to_value(req) {
        Ok(Value::Null) => Ok((Map::new(), true)),
        Ok(Value::Object(fields)) => Ok((fields, false)),
        Ok(_) => Err(ClientError::InvalidRequest(
            "a request must be a JSON object".into(),
        )),
        Err(e) => Err(ClientError::InvalidRequest(e.to_string())),
    }
}

/// The request for `cap` from JSON parameters, path parameters included, under
/// the daemon's routing rules.
pub(crate) fn build(cap: &str, req: &impl Serialize) -> Result<ApiRequest<Value>, ClientError> {
    let (fields, empty) = params(req)?;
    finish(cap, fields, empty)
}

fn finish<R>(
    cap: &str,
    fields: Map<String, Value>,
    empty: bool,
) -> Result<ApiRequest<R>, ClientError> {
    let (method, path, body) = build_call(cap, fields).map_err(ClientError::InvalidRequest)?;
    let cap = thegn_proto::control_routes::API_CALLS
        .iter()
        .find(|(id, _, _)| *id == cap)
        .map(|(id, _, _)| *id)
        .ok_or(ClientError::InvalidRequestOption("unknown capability"))?;
    Ok(ApiRequest {
        cap,
        method,
        path,
        // A route sent `()` takes no body at all.
        body: body.filter(|body| !(empty && body.as_object().is_some_and(Map::is_empty))),
        reply: PhantomData,
    })
}

/// Add the path parameters to `fields`; one the request also carries would be
/// silently replaced, so it is refused.
fn add_path_params(
    fields: &mut Map<String, Value>,
    path_params: &[(&str, &str)],
) -> Result<(), ClientError> {
    for (name, value) in path_params {
        if fields
            .insert((*name).to_owned(), Value::String((*value).to_owned()))
            .is_some()
        {
            return Err(ClientError::InvalidRequest(format!(
                "request field {name:?} collides with the path parameter"
            )));
        }
    }
    Ok(())
}

/// [`build`] for a typed builder: an unset optional field of a `GET`'s DTO is
/// left out of the query rather than sent as `null`.
fn typed<R>(
    cap: &str,
    path_params: &[(&str, &str)],
    req: &impl Serialize,
) -> Result<ApiRequest<R>, ClientError> {
    let (mut fields, empty) = params(req)?;
    if matches!(api_call_for(cap), Some(("GET" | "DELETE", _))) {
        fields.retain(|_, value| !value.is_null());
    }
    add_path_params(&mut fields, path_params)?;
    finish(cap, fields, empty)
}

/// The entry point of the stream `cap`, its request in the query.
fn stream(
    cap: &'static str,
    template: &str,
    path_params: &[(&str, &str)],
    req: &impl Serialize,
) -> Result<StreamRequest, ClientError> {
    let (mut query, _) = params(req)?;
    query.retain(|_, value| !value.is_null());
    let mut fields = Map::new();
    add_path_params(&mut fields, path_params)?;
    let mut path = fill_path(template, &mut fields).map_err(ClientError::InvalidRequest)?;
    if !query.is_empty() {
        path = format!("{path}?{}", encode_query(&query));
    }
    Ok(StreamRequest { cap, path })
}

/// One row's builder: a stream for `WS`, a request otherwise.
macro_rules! route_fn {
    ($name:ident [$($param:ident)*] WS $cap:literal $path:literal, $req:ty, $reply:ty) => {
        #[doc = concat!("`WS ", $path, "` (`", $cap, "`).")]
        pub fn $name($($param: &str,)* req: &$req) -> Result<StreamRequest, ClientError> {
            stream($cap, $path, &[$((stringify!($param), $param)),*], req)
        }
    };
    ($name:ident [$($param:ident)*] $method:ident $cap:literal $path:literal, $req:ty, $reply:ty) => {
        #[doc = concat!("`", stringify!($method), " ", $path, "` (`", $cap, "`).")]
        pub fn $name($($param: &str,)* req: &$req) -> Result<ApiRequest<$reply>, ClientError> {
            typed($cap, &[$((stringify!($param), $param)),*], req)
        }
    };
}

macro_rules! typed_routes {
    ($($name:ident $params:tt $method:tt $cap:literal $path:literal,
        $req:ty => $req_cell:literal, $reply:ty => $reply_cell:literal;)*) => {
        $(route_fn!($name $params $method $cap $path, $req, $reply);)*

        /// `(capability, request type, reply type)` of every builder.
        #[cfg(test)]
        const TYPED_ROUTES: &[(&str, &str, &str)] =
            &[$(($cap, stringify!($req), stringify!($reply))),*];
    };
}

thegn_proto::for_each_control_route!(typed_routes);

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use thegn_svc::control::{route_types::route_types_for, routes::implemented_caps};

    use super::*;

    /// Schema names whose DTO still lives in `thegn-svc` or `thegn-core`, so the
    /// builder takes or answers `Value`. Shrink only.
    const UNSHARED: &[&str] = &[
        "AgentSessionsQuery",
        "ApprovalAnswer",
        "AttachQuery",
        "CalendarQuery",
        "CommentBody",
        "DetachBody",
        "DispatchPutReq",
        "DispatchStatusBody",
        "DispatchesQuery",
        "EditorOpenRequest",
        "EventsQuery",
        "InputBody",
        "IssueBody",
        "IssueRepoQuery",
        "LayoutSnapshot",
        "LayoutUpdate",
        "OpenWorktreeBody",
        "PluginsStatusReply",
        "ResizeBody",
        "SandboxProfileSetReq",
        "SkillsList",
        "SplitBody",
        "WaitBody",
        "ZoneAssignReq",
    ];

    /// The Lead, automation, approval and worker DTOs. The daemon used to
    /// describe them inline; naming them (THE-3976) made this debt visible.
    /// They live in `thegn-core`. Shrink only.
    const UNSHARED_LEAD: &[&str] = &[
        "ApprovalAnswerReply",
        "ApprovalRedeem",
        "ApprovalRequest",
        "ApprovalResolve",
        "ApprovalResolvedReply",
        "ApprovalsListReply",
        "ApprovalsListRequest",
        "ApprovalsRequestReply",
        "AutomationRunsQuery",
        "AutomationRunsReply",
        "AutomationsPauseReply",
        "HaltReply",
        "HaltRequest",
        "LeadRuleEnable",
        "LeadRuleEnableReply",
        "LeadRulePut",
        "LeadRulePutReply",
        "LeadRuleRm",
        "LeadRuleRmReply",
        "MergeDrainReply",
        "MergeDrainRequest",
        "NotificationsAckReply",
        "NotificationsAckRequest",
        "NotificationsListReply",
        "NotificationsListRequest",
        "OverviewReply",
        "OverviewRequest",
        "ProducersStatusReply",
        "WorkerApproveReply",
        "WorkerApproveRequest",
        "WorkerCancelReply",
        "WorkerCollectReply",
        "WorkerIdRequest",
        "WorkerInterruptReply",
        "WorkerListReply",
        "WorkerListRequest",
        "WorkerSendReply",
        "WorkerSendRequest",
        "WorkerSpawnReply",
        "WorkerSpawnRequest",
        "WorkerStatusReply",
        "WorkerTranscriptReply",
        "WorkerTranscriptRequest",
    ];

    /// The daemon describes these requests inline, but `thegn-proto` has them.
    const TYPED_INLINE: &[&str] = &["CiLogsQuery"];

    #[test]
    fn every_routed_capability_has_exactly_one_typed_builder() {
        let typed: BTreeSet<&str> = TYPED_ROUTES.iter().map(|(cap, _, _)| *cap).collect();
        assert_eq!(typed.len(), TYPED_ROUTES.len(), "a capability listed twice");
        let routed: BTreeSet<&str> = implemented_caps().into_iter().collect();
        assert_eq!(typed, routed);
    }

    #[test]
    fn typed_request_and_reply_types_match_route_types() {
        let mut unshared = BTreeSet::new();
        for (cap, req, reply) in TYPED_ROUTES {
            let (server_req, server_reply) =
                route_types_for(cap).unwrap_or_else(|| panic!("{cap} has no ROUTE_TYPES row"));
            for (ours, cell) in [(*req, server_req), (*reply, server_reply)] {
                if cell == "—" {
                    assert_eq!(ours, "()", "{cap}");
                } else if cell.starts_with('{') {
                    assert!(ours == "Value" || TYPED_INLINE.contains(&ours), "{cap}");
                } else if ours == "Value" {
                    unshared.insert(cell);
                } else {
                    assert_eq!(ours, cell, "{cap}");
                }
            }
        }
        let expected = UNSHARED.iter().chain(UNSHARED_LEAD).copied().collect();
        assert_eq!(unshared, expected);
    }

    // A name match cannot tell two types called alike apart, so the replies
    // that had a local stand-in are pinned by signature.
    const _: fn(
        &OpenSpec,
    ) -> Result<ApiRequest<thegn_proto::control_dto::SessionInfo>, ClientError> = sessions_open;
    const _: fn(
        &ForkSpec,
    ) -> Result<ApiRequest<thegn_proto::control_dto::SessionInfo>, ClientError> = sessions_fork;
    const _: fn(
        &CiRunsQuery,
    ) -> Result<ApiRequest<thegn_proto::control_dto::CiRunsReply>, ClientError> = ci_runs;
    const _: fn(
        &CiLogsQuery,
    ) -> Result<ApiRequest<thegn_proto::control_dto::CiLogsReply>, ClientError> = ci_logs;
    const _: fn(
        &SessionSearchQuery,
    )
        -> Result<ApiRequest<thegn_proto::control_dto::SessionSearchReply>, ClientError> =
        sessions_search;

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
    fn query_values_are_escaped() {
        let runs = ci_runs(&CiRunsQuery {
            worktree: "a b&c=d/é".into(),
            limit: Some(100),
        })
        .unwrap();
        assert_eq!(
            split(&runs.path).1,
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
    }

    #[test]
    fn query_names_are_escaped() {
        let req = build("git.status", &serde_json::json!({"a&b": "1"})).unwrap();
        assert_eq!(req.path, "/v1/git/status?a%26b=1");
    }

    #[test]
    fn path_parameters_are_filled_for_typed_and_generic_calls() {
        assert_eq!(
            sessions_kill("a/b c", &()).unwrap().path,
            "/v1/sessions/a%2Fb%20c"
        );
        let snapshot = build("sessions.snapshot", &serde_json::json!({"s": "s1"})).unwrap();
        assert_eq!(snapshot.path, "/v1/sessions/s1/snapshot");
        assert_eq!((snapshot.method, snapshot.body), ("GET", None));
        let input = sessions_input("s1", &serde_json::json!({"b64": "AA=="})).unwrap();
        assert_eq!(input.path, "/v1/sessions/s1/input");
        assert_eq!(input.body, Some(serde_json::json!({"b64": "AA=="})));
    }

    #[test]
    fn a_bad_path_segment_is_refused() {
        for bad in ["", ".", ".."] {
            assert!(sessions_kill(bad, &()).is_err(), "{bad:?}");
            assert!(build("sessions.kill", &serde_json::json!({"s": bad})).is_err());
        }
        assert!(build("sessions.kill", &()).is_err(), "missing");
        assert!(sessions_input("s1", &serde_json::json!({"s": "s2"})).is_err());
    }

    #[test]
    fn a_post_splits_its_declared_query_fields_from_the_body() {
        let req = issues_create(&serde_json::json!({
            "account": "work", "repo": "/r", "title": "x"
        }))
        .unwrap();
        assert_eq!(req.method, "POST");
        assert_eq!(
            split(&req.path),
            ("/v1/issues", BTreeSet::from(["account=work", "repo=%2Fr"]))
        );
        assert_eq!(req.body, Some(serde_json::json!({"title": "x"})));
    }

    #[test]
    fn strict_query_routes_keep_their_validation() {
        let listed = |value: Value| build("issues.list", &value);
        assert!(listed(serde_json::json!({"unknown": "x"})).is_err());
        assert!(listed(serde_json::json!({"limit": "abc"})).is_err());
        assert!(listed(serde_json::json!({"cursor": ""})).is_err());
        // An unknown `null` reaches the daemon for it to refuse.
        let zones = build("zones.list", &serde_json::json!({"nope": null})).unwrap();
        assert_eq!(zones.path, "/v1/zones?nope=null");
    }

    #[test]
    fn streams_have_an_entry_point_and_are_not_generically_callable() {
        let attach = sessions_attach("s 1", &serde_json::json!({"client_id": "c"})).unwrap();
        assert_eq!(attach.path, "/v1/sessions/s%201/attach?client_id=c");
        let layout = session_subscribe_layout("s1", &()).unwrap();
        assert_eq!(layout.path, "/v1/sessions/s1/layout/subscribe");
        assert!(build("sessions.attach", &serde_json::json!({"s": "s1"})).is_err());
    }

    #[test]
    fn an_empty_request_has_no_query_and_no_body() {
        assert_eq!(pr_status(&()).unwrap().path, "/v1/pr/status");
        assert_eq!(
            issues_list(&IssuesQuery::default()).unwrap().path,
            "/v1/issues"
        );
        assert_eq!(mcp_proxy_reload(&()).unwrap().body, None);
    }

    #[test]
    fn a_request_that_is_not_an_object_is_refused() {
        assert!(matches!(
            build("git.diff", &serde_json::json!("x")),
            Err(ClientError::InvalidRequest(_))
        ));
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
