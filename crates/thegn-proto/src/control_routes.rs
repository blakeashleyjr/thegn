//! The one table of the control API's routed capabilities, and the pure
//! routing rules that turn a capability id and JSON parameters into a request.
//!
//! [`for_each_control_route!`](crate::for_each_control_route) is the source:
//! [`API_CALLS`] here, the daemon's `ROUTE_TYPES` and `thegn_client::api`'s
//! typed builders are all expansions of it, so they cannot drift apart.

use serde_json::{Map, Value};

/// Hand every routed capability, in route-table order, to the macro `$apply`.
///
/// A row is `name [path params] METHOD "capability" "path",
/// Request => "request cell", Reply => "reply cell";`. A cell is a type name
/// in the published schema, an inline `{…}` shape, or `—` (none). `METHOD` is
/// `GET`, `POST`, `DELETE` or `WS` (a stream). A type is `Value` where the
/// cell is inline or names a type this crate does not hold, and is resolved
/// where `$apply` expands, so an expansion that uses the types imports them.
#[macro_export]
macro_rules! for_each_control_route {
    ($apply:ident) => {
        $apply! {
            me [] GET "me" "/v1/me",
                () => "—", Value => "{pairing_id, label, scopes, expires_at?, hard_expires_at?, device?}";
            fleet_list [] GET "fleet.list" "/v1/fleet",
                () => "—", Value => "{generated_ms, view, cost, agents}";
            env_status [] GET "env.status" "/v1/env/status",
                WorktreeQuery => "WorktreeQuery", Value => "{generated_ms, worktree, env, provider, sandbox_id, state, cost, health}";
            hello [] GET "hello" "/v1/hello",
                () => "—", Value => "{proto, server, features, scopes}";
            actions_list [] GET "actions.list" "/v1/actions",
                () => "—", ActionsListReply => "ActionsListReply";
            actions_invoke [] POST "actions.invoke" "/v1/actions/invoke",
                ActionInvokeReq => "ActionInvokeReq", ActionInvokeReply => "ActionInvokeReply";
            auth_ws_ticket [] POST "auth.ws_ticket" "/v1/auth/ws-ticket",
                () => "—", Value => "{ticket, protocols, expires_at}";
            sessions_list [] GET "sessions.list" "/v1/sessions",
                () => "—", Value => "{sessions:[SessionInfo]}";
            sessions_search [] GET "sessions.search" "/v1/sessions/search",
                SessionSearchQuery => "SessionSearchQuery", SessionSearchReply => "SessionSearchReply";
            sessions_open [] POST "sessions.open" "/v1/sessions",
                OpenSpec => "OpenSpec", SessionInfo => "SessionInfo";
            launch_catalog [] GET "launch.catalog" "/v1/launch/catalog",
                () => "—", LaunchCatalogReply => "LaunchCatalogReply";
            launch_open [] POST "launch.open" "/v1/launch/open",
                LaunchOpenReq => "LaunchOpenReq", LaunchOpenReply => "LaunchOpenReply";
            sessions_fork [] POST "sessions.fork" "/v1/sessions/fork",
                ForkSpec => "ForkSpec", SessionInfo => "SessionInfo";
            sessions_snapshot [s] GET "sessions.snapshot" "/v1/sessions/{s}/snapshot",
                () => "—", Value => "{session, seq, cols, rows, ansi_b64}";
            sessions_layout [s] GET "sessions.layout" "/v1/sessions/{s}/layout",
                () => "—", Value => "LayoutSnapshot";
            sessions_layout_update [s] POST "sessions.layout_update" "/v1/sessions/{s}/layout",
                Value => "LayoutUpdate", Value => "LayoutSnapshot";
            session_model [s] GET "session.model" "/v1/sessions/{s}/model",
                () => "—", SessionModel => "SessionModel";
            session_apply_layout [s] POST "session.apply_layout" "/v1/sessions/{s}/layout/apply",
                ApplyLayoutRequest => "ApplyLayoutRequest", LayoutApplyReply => "LayoutApplyReply";
            session_subscribe_layout [s] WS "session.subscribe_layout" "/v1/sessions/{s}/layout/subscribe",
                () => "—", Value => "{stream}";
            sessions_input [s] POST "sessions.input" "/v1/sessions/{s}/input",
                Value => "InputBody", Value => "{sent}";
            sessions_resize [s] POST "sessions.resize" "/v1/sessions/{s}/resize",
                Value => "ResizeBody", Value => "{resized}";
            sessions_wait [s] POST "sessions.wait" "/v1/sessions/{s}/wait",
                Value => "WaitBody", WaitOutcome => "WaitOutcome";
            sessions_split [s] POST "sessions.split" "/v1/sessions/{s}/split",
                Value => "SplitBody", SessionInfo => "SessionInfo";
            sessions_record [s] POST "sessions.record" "/v1/sessions/{s}/record",
                RecordSpec => "RecordSpec", RecordStatus => "RecordStatus";
            sessions_detach [s] POST "sessions.detach" "/v1/sessions/{s}/detach",
                Value => "DetachBody", Value => "{detached}";
            sessions_attach [s] WS "sessions.attach" "/v1/sessions/{s}/attach",
                Value => "AttachQuery", Value => "{stream}";
            sessions_kill [s] DELETE "sessions.kill" "/v1/sessions/{s}",
                () => "—", Value => "{killed}";
            events_subscribe [] WS "events.subscribe" "/v1/events",
                Value => "EventsQuery", Value => "{stream}";
            views_subscribe [] WS "views.subscribe" "/v1/views",
                ViewCommand => "ViewCommand", Value => "{stream}";
            views_get [topic] GET "views.get" "/v1/views/{topic}",
                () => "—", ViewReply => "ViewReply";
            leases_list [] GET "leases.list" "/v1/leases",
                () => "—", Value => "{leases:[{lease_id, session, kind, client, expires_at}]}";
            worktrees_list [] GET "worktrees.list" "/v1/worktrees",
                () => "—", Value => "{worktrees:[WorktreeInfo]}";
            worktrees_create [] POST "worktrees.create" "/v1/worktrees",
                WorktreeCreateReq => "WorktreeCreateReq", WorktreeInfo => "WorktreeInfo";
            folders_assign [] POST "folders.assign" "/v1/worktrees/folder",
                FolderAssignReq => "FolderAssignReq", Value => "{ok}";
            worktrees_sandbox_profile [] GET "worktrees.sandbox_profile" "/v1/worktrees/sandbox-profile",
                SandboxProfileQuery => "SandboxProfileQuery", SandboxProfileReply => "SandboxProfileReply";
            worktrees_sandbox_profile_set [] POST "worktrees.sandbox_profile_set" "/v1/worktrees/sandbox-profile/set",
                Value => "SandboxProfileSetReq", SandboxProfileReply => "SandboxProfileReply";
            zones_list [] GET "zones.list" "/v1/zones",
                ZoneListReq => "ZoneListReq", ZoneListReply => "ZoneListReply";
            zones_assign [] POST "zones.assign" "/v1/zones/assign",
                Value => "ZoneAssignReq", ZoneAssignReply => "ZoneAssignReply";
            worktrees_open [] POST "worktrees.open" "/v1/worktrees/open",
                Value => "OpenWorktreeBody", Value => "{opened}";
            skills_list [] GET "skills.list" "/v1/skills",
                () => "—", Value => "SkillsList";
            editor_open [] POST "editor.open" "/v1/editor/open",
                Value => "EditorOpenRequest", Value => "{queued}";
            worktrees_remove [] POST "worktrees.remove" "/v1/worktrees/remove",
                WorktreeRemoveReq => "WorktreeRemoveReq", WorktreeRemoveReply => "WorktreeRemoveReply";
            worktrees_rename [] POST "worktrees.rename" "/v1/worktrees/rename",
                WorktreeRenameReq => "WorktreeRenameReq", WorktreeInfo => "WorktreeInfo";
            sidebar_reorder [] POST "sidebar.reorder" "/v1/sidebar/reorder",
                SidebarReorderReq => "SidebarReorderReq", Value => "{ok}";
            workspaces_list [] GET "workspaces.list" "/v1/workspaces",
                () => "—", Value => "{workspaces:[WorkspaceInfo]}";
            workspaces_add [] POST "workspaces.add" "/v1/workspaces",
                WorkspaceAddReq => "WorkspaceAddReq", WorkspaceInfo => "WorkspaceInfo";
            workspaces_remove [] POST "workspaces.remove" "/v1/workspaces/remove",
                WorkspaceRemoveReq => "WorkspaceRemoveReq", WorkspaceRemoveReply => "WorkspaceRemoveReply";
            bindings_list [] GET "bindings.list" "/v1/bindings",
                BindingsQuery => "BindingsQuery", BindingsReply => "BindingsReply";
            bindings_set [] POST "bindings.set" "/v1/bindings",
                BindingSetReq => "BindingSetReq", BindingsReply => "BindingsReply";
            connections_act [] POST "connections.act" "/v1/connections/act",
                ConnectionActionReq => "ConnectionActionReq", BindingsReply => "BindingsReply";
            pool_target_adjust [] POST "pool.target_adjust" "/v1/pool/target",
                PoolTargetReq => "PoolTargetReq", PoolTargetReply => "PoolTargetReply";
            notify_mark_read [] POST "notify.mark_read" "/v1/notify/read",
                NotifyMarkReadReq => "NotifyMarkReadReq", Value => "{ok}";
            notify_mark_all_read [] POST "notify.mark_all_read" "/v1/notify/read-all",
                NotifyMarkAllReadReq => "NotifyMarkAllReadReq", Value => "{ok}";
            git_sync [] POST "git.sync" "/v1/git/sync",
                GitSyncReq => "GitSyncReq", GitSyncReply => "GitSyncReply";
            git_diff [] GET "git.diff" "/v1/git/diff",
                GitDiffQuery => "GitDiffQuery", GitDiffReply => "GitDiffReply";
            git_unstage [] POST "git.unstage" "/v1/git/unstage",
                GitUnstageReq => "GitUnstageReq", GitUnstageReply => "GitUnstageReply";
            git_discard [] POST "git.discard" "/v1/git/discard",
                GitDiscardReq => "GitDiscardReq", GitDiscardReply => "GitDiscardReply";
            git_stage_lines [] POST "git.stage_lines" "/v1/git/stage-lines",
                GitStageLinesReq => "GitStageLinesReq", GitStageLinesReply => "GitStageLinesReply";
            search_query [] POST "search.query" "/v1/search/query",
                SearchQueryReq => "SearchQueryReq", SearchQueryReply => "SearchQueryReply";
            search_replace [] POST "search.replace" "/v1/search/replace",
                SearchReplaceReq => "SearchReplaceReq", SearchReplaceReply => "SearchReplaceReply";
            issues_list [] GET "issues.list" "/v1/issues",
                IssuesQuery => "IssuesQuery", Value => "{issues, cursor, complete, incomplete}";
            issues_create [] POST "issues.create" "/v1/issues",
                Value => "{IssueDraft}", Value => "{Issue}";
            issues_get [id] GET "issues.get" "/v1/issues/{id}",
                Value => "IssueRepoQuery", Value => "{IssueDetail}";
            issues_update [id] POST "issues.update" "/v1/issues/{id}",
                Value => "{IssuePatch}", Value => "{Issue}";
            issues_comment [id] POST "issues.comment" "/v1/issues/{id}/comment",
                Value => "CommentBody", Value => "{commented}";
            dispatches_list [] GET "dispatches.list" "/v1/dispatches",
                Value => "DispatchesQuery", Value => "{dispatches, truncated, next_before}";
            dispatches_put [] POST "dispatches.put" "/v1/dispatches",
                Value => "DispatchPutReq", Value => "{AgentDispatch}";
            dispatches_set_status [id] POST "dispatches.set_status" "/v1/dispatches/{id}/status",
                Value => "DispatchStatusBody", Value => "{id, status}";
            dispatches_report [id] POST "dispatches.report" "/v1/dispatches/{id}/report",
                Value => "{text, token}", Value => "{id, bytes, pass_without_gate_evidence}";
            dispatches_note [id] POST "dispatches.note" "/v1/dispatches/{id}/note",
                Value => "{text, token}", Value => "{id, note_id, created_at_ms}";
            preview_fetch [] POST "preview.fetch" "/v1/preview/fetch",
                PreviewFetchRequest => "PreviewFetchRequest", PreviewFetchReply => "PreviewFetchReply";
            git_status [] GET "git.status" "/v1/git/status",
                WorktreeQuery => "WorktreeQuery", Value => "{files:[GitFileStatus]}";
            git_stage [] POST "git.stage" "/v1/git/stage",
                StageBody => "StageBody", Value => "{staged}";
            git_commit [] POST "git.commit" "/v1/git/commit",
                CommitBody => "CommitBody", Value => "{commit}";
            merge_list [] GET "merge.list" "/v1/merge/list",
                WorktreeQuery => "WorktreeQuery", Value => "{queue}";
            merge_add [] POST "merge.add" "/v1/merge/add",
                MergeBody => "MergeBody", Value => "{queued, message}";
            merge_clear [] POST "merge.clear" "/v1/merge/clear",
                MergeBody => "MergeBody", Value => "{cleared}";
            pr_status [] GET "pr.status" "/v1/pr/status",
                () => "—", Value => "{prs:[PrStatusRow]}";
            pr_queue_list [] GET "pr_queue.list" "/v1/pr_queue",
                PrQueueQuery => "PrQueueQuery", PrQueueListReply => "PrQueueListReply";
            pr_queue_add [] POST "pr_queue.add" "/v1/pr_queue/add",
                PrQueueAddReq => "PrQueueAddReq", PrQueueAddReply => "PrQueueAddReply";
            pr_queue_refresh [] POST "pr_queue.refresh" "/v1/pr_queue/refresh",
                PrQueueRefreshReq => "PrQueueRefreshReq", PrQueueRefreshReply => "PrQueueRefreshReply";
            shares_start [] POST "shares.start" "/v1/shares/start",
                ShareStartReq => "ShareStartReq", ShareStartReply => "ShareStartReply";
            shares_stop [] POST "shares.stop" "/v1/shares/stop",
                ShareStopReq => "ShareStopReq", ShareStopReply => "ShareStopReply";
            forwards_add [] POST "forwards.add" "/v1/forwards/add",
                ForwardAddReq => "ForwardAddReq", ForwardAddReply => "ForwardAddReply";
            forwards_remove [] POST "forwards.remove" "/v1/forwards/remove",
                ForwardRemoveReq => "ForwardRemoveReq", ForwardRemoveReply => "ForwardRemoveReply";
            info_get [] GET "info.get" "/v1/info",
                InfoQuery => "InfoQuery", InfoReply => "InfoReply";
            placement_inspect [] POST "placement.inspect" "/v1/placement/inspect",
                PlacementInspectQuery => "PlacementInspectQuery", PlacementInspectReply => "PlacementInspectReply";
            ci_runs [] GET "ci.runs" "/v1/ci/runs",
                CiRunsQuery => "{worktree, limit}", CiRunsReply => "CiRunsReply";
            ci_logs [] GET "ci.logs" "/v1/ci/logs",
                CiLogsQuery => "{worktree, run, job, tail_lines}", CiLogsReply => "CiLogsReply";
            ci_rerun [] POST "ci.rerun" "/v1/ci/rerun",
                CiRerunReq => "CiRerunReq", CiRerunReply => "CiRerunReply";
            ci_cancel [] POST "ci.cancel" "/v1/ci/cancel",
                CiCancelReq => "CiCancelReq", CiCancelReply => "CiCancelReply";
            ci_trigger [] POST "ci.trigger" "/v1/ci/trigger",
                CiTriggerReq => "CiTriggerReq", CiTriggerReply => "CiTriggerReply";
            agent_sessions [] GET "agent.sessions" "/v1/agent/sessions",
                Value => "AgentSessionsQuery", Value => "{sessions:[SessionRecord]}";
            notify_push [] POST "notify.push" "/v1/notify",
                PushedNote => "PushedNote", Value => "{id}";
            automations_list [] GET "automations.list" "/v1/automations",
                () => "—", Value => "{rules:[AutomationRuleInfo]}";
            automations_test [] POST "automations.test" "/v1/automations/test",
                AutomationTestRequest => "AutomationTestRequest", AutomationTestReply => "AutomationTestReply";
            tools_run [] POST "tools.run" "/v1/tools/run",
                ToolRunRequest => "ToolRunRequest", SessionInfo => "SessionInfo";
            // Lead tool surface (THE-2172).
            overview_get [] POST "overview.get" "/v1/overview",
                Value => "{workspace, limit}", Value => "{OverviewReply}";
            producers_status [] POST "producers.status" "/v1/producers/status",
                Value => "{}", Value => "{ProducersStatusReply}";
            notifications_list [] POST "notifications.list" "/v1/notifications/list",
                Value => "{kind, unread, since, worktree, limit}", Value => "{notifications:[Notification], unread_total}";
            notifications_ack [] POST "notifications.ack" "/v1/notifications/ack",
                Value => "{id, all, worktree}", Value => "{acked}";
            automations_put [] POST "automations.put" "/v1/automations/put",
                Value => "{rule: AutomationRuleConfig}", Value => "{id, created, inert_reason}";
            automations_rm [] POST "automations.rm" "/v1/automations/rm",
                Value => "{name}", Value => "{removed}";
            automations_enable [] POST "automations.enable" "/v1/automations/enable",
                Value => "{name, enabled}", Value => "{name, enabled}";
            automations_runs [] POST "automations.runs" "/v1/automations/runs",
                Value => "{rule, limit}", Value => "{runs:[AutomationRunRow]}";
            approvals_list [] POST "approvals.list" "/v1/approvals/list",
                Value => "{issue_id, limit}", Value => "{approvals:[ApprovalView], pending:[PendingApproval]}";
            approvals_request [] POST "approvals.request" "/v1/approvals/request",
                Value => "{issue_id, stage, commit_sha, worktree, reason}", Value => "{requested, notification_id}";
            approvals_resolve [] POST "approvals.resolve" "/v1/approvals/resolve",
                Value => "{ApprovalResolve}", Value => "{resolved}";
            merge_drain [] POST "merge.drain" "/v1/merge/drain",
                Value => "{worktree}", Value => "{started, repo, pid}";
            // Automation kill switch (THE-2197): no arguments.
            automations_pause [] POST "automations.pause" "/v1/automations/pause",
                Value => "{}", Value => "{paused}";
            automations_resume [] POST "automations.resume" "/v1/automations/resume",
                Value => "{}", Value => "{paused}";
            // b155 Lead spine.
            approvals_redeem [] POST "approvals.redeem" "/v1/approvals/redeem",
                Value => "{nonce, decision}", Value => "{resolved}";
            approvals_answer [] POST "approvals.answer" "/v1/approvals/answer",
                Value => "ApprovalAnswer", Value => "{resolved, issue_id, stage}";
            automations_halt [] POST "automations.halt" "/v1/automations/halt",
                Value => "{keep_sessions}", Value => "{paused, killed}";
            // The Lead's lane start (THE-4051).
            agents_run [] POST "agents.run" "/v1/agents/run",
                AgentRunReq => "AgentRunReq", AgentRunReply => "AgentRunReply";
            // Agent-only cloud workers (THE-2878).
            workers_spawn [] POST "workers.spawn" "/v1/workers/spawn",
                Value => "{env, worktree, prompt, billing, model, effort, budget_usd, issue_id}", Value => "{worker: WorkerView}";
            workers_list [] POST "workers.list" "/v1/workers/list",
                Value => "{env, active}", Value => "{workers:[WorkerView]}";
            workers_status [] POST "workers.status" "/v1/workers/status",
                Value => "{id}", Value => "{worker: WorkerView}";
            workers_transcript [] POST "workers.transcript" "/v1/workers/transcript",
                Value => "{id, after_seq, limit}", Value => "{id, events:[WorkerEventView], next_after_seq}";
            workers_send [] POST "workers.send" "/v1/workers/send",
                Value => "{id, message}", Value => "{sent}";
            workers_interrupt [] POST "workers.interrupt" "/v1/workers/interrupt",
                Value => "{id}", Value => "{interrupted}";
            workers_collect [] POST "workers.collect" "/v1/workers/collect",
                Value => "{id}", Value => "{id, artifacts, bundle, landed, landed_note}";
            workers_cancel [] POST "workers.cancel" "/v1/workers/cancel",
                Value => "{id}", Value => "{cancelled, worker: WorkerView}";
            workers_approve [] POST "workers.approve" "/v1/workers/approve",
                Value => "{id, request_id, allow}", Value => "{approved}";
            mcp_proxy_profile_env [] POST "mcp_proxy.profile_env" "/v1/mcp_proxy/profile_env",
                Value => "{profile}", Value => "{env}";
            mcp_proxy_status [] GET "mcp_proxy.status" "/v1/mcp_proxy/status",
                () => "—", Value => "{enabled, daemon_owned, upstreams}";
            mcp_proxy_reload [] POST "mcp_proxy.reload" "/v1/mcp_proxy/reload",
                () => "—", Value => "{actions, tools_changed}";
            plugins_status [] GET "plugins.status" "/v1/plugins/status",
                () => "—", Value => "PluginsStatusReply";
            calendar_events [] GET "calendar.events" "/v1/calendar/events",
                Value => "CalendarQuery", Value => "{events, skipped_rows, incomplete}";
            calendar_clocks [] GET "calendar.clocks" "/v1/calendar/clocks",
                () => "—", Value => "{clocks}";
            pairings_list [] GET "pairings.list" "/v1/pairings",
                () => "—", Value => "{pairings}";
            pairings_issue [] POST "pairings.issue" "/v1/pairings",
                Value => "IssueBody", Value => "{pairing_id, code, scopes, expires_at}";
            pairings_revoke [id] DELETE "pairings.revoke" "/v1/pairings/{id}",
                () => "—", Value => "{revoked}";
            pairings_approve [id] POST "pairings.approve" "/v1/pairings/{id}/approve",
                () => "—", Value => "{approved}";
            daemon_shutdown [] POST "daemon.shutdown" "/v1/daemon/shutdown",
                () => "—", Value => "{shutdown}";
        }
    };
}

macro_rules! api_calls {
    ($($name:ident [$($param:ident)*] $method:ident $cap:literal $path:literal,
        $req:ty => $req_cell:literal, $reply:ty => $reply_cell:literal;)*) => {
        /// `(capability, HTTP method, path template)` for every routed
        /// capability. Method `"WS"` marks a stream.
        pub static API_CALLS: &[(&str, &str, &str)] =
            &[$(($cap, stringify!($method), $path)),*];
    };
}

crate::for_each_control_route!(api_calls);

/// The `(method, path)` for a capability, if it is generically callable.
pub fn api_call_for(cap: &str) -> Option<(&'static str, &'static str)> {
    API_CALLS
        .iter()
        .find(|(c, _, _)| *c == cap)
        .map(|(_, m, p)| (*m, *p))
}

fn api_query_fields(cap: &str) -> &'static [&'static str] {
    match cap {
        "issues.create" | "issues.update" | "issues.comment" => &["account", "repo"],
        _ => &[],
    }
}

fn api_strict_query_fields(cap: &str) -> &'static [&'static str] {
    match cap {
        "sessions.search" => &["query", "scope", "regex", "worktree"],
        "worktrees.sandbox_profile" => &["worktree"],
        "zones.list" => &["repo"],
        "issues.list" => &["status", "limit", "project", "query", "repo"],
        "issues.get" => &["account", "repo"],
        _ => &[],
    }
}

/// Resolve a `(method, path, body)` HTTP call for a capability from JSON params
/// — the shared spine of `thegn api call` (the generic CLI client), the push
/// command inbox (the daemon's in-process dispatch) and `thegn-client`.
/// `{placeholders}` in the path template are filled from `params` (and
/// removed); remaining params ride the percent-encoded query string on
/// `GET`/`DELETE`; declared query values do so on every method. Other values
/// ride in the JSON body on `POST`. Non-string query values, including arrays,
/// retain their existing JSON text representation as one value; an empty query
/// value remains `name=`. Recognized optional query fields with JSON `null` are
/// omitted; unknown fields on strict query routes retain their value for
/// handler validation (`issues.list` rejects unknown filters here, before
/// routing). Path placeholders accept strings, numbers and booleans, but reject
/// `null`, arrays and objects. `Err` names the problem (unknown/unrouted cap,
/// streaming cap, missing, null, structured or unsafe placeholder).
///
/// This is the ONE place the catalog id → HTTP call mapping lives, so a new door
/// (the inbox) reuses it rather than growing a second dispatch table.
pub fn build_call(
    cap: &str,
    mut params: Map<String, Value>,
) -> Result<(&'static str, String, Option<Value>), String> {
    if cap == "issues.list" {
        if let Some(state) = params.remove("state") {
            if params.contains_key("status") {
                return Err("issues.list accepts either `status` or `state`, not both".into());
            }
            params.insert("status".into(), state);
        }
        const FIELDS: &[&str] = &[
            "status", "limit", "project", "query", "cursor", "repo", "team", "label",
        ];
        for key in params.keys() {
            if !FIELDS.contains(&key.as_str()) {
                return Err(format!("unknown issues.list filter `{key}`"));
            }
        }
        for key in [
            "status", "project", "query", "cursor", "repo", "team", "label",
        ] {
            if params.get(key).is_some_and(|value| !value.is_string()) {
                return Err(format!("issues.list filter `{key}` must be a string"));
            }
        }
        if params
            .get("limit")
            .is_some_and(|value| value.as_u64().is_none())
        {
            return Err("issues.list filter `limit` must be a non-negative integer".into());
        }
        if params.get("cursor").and_then(Value::as_str) == Some("") {
            return Err("issues.list filter `cursor` must not be empty".into());
        }
    }
    if crate::capability::lookup(cap).is_none() {
        return Err(format!("unknown capability {cap} — see `thegn api list`"));
    }
    let Some((method, template)) = api_call_for(cap) else {
        return Err(format!("{cap} has no HTTP route yet"));
    };
    if method == "WS" {
        return Err(format!(
            "{cap} is a streaming capability — not callable generically"
        ));
    }
    let mut path = fill_path(template, &mut params)?;
    let mut query = Map::new();
    for key in api_query_fields(cap) {
        if let Some(value) = params.remove(*key)
            && !value.is_null()
        {
            query.insert((*key).to_string(), value);
        }
    }
    let body = if method == "GET" || method == "DELETE" {
        let strict_query_fields = api_strict_query_fields(cap);
        for (key, value) in params {
            if !value.is_null()
                || (!strict_query_fields.is_empty() && !strict_query_fields.contains(&key.as_str()))
            {
                query.insert(key, value);
            }
        }
        if !query.is_empty() {
            path = format!("{path}?{}", encode_query(&query));
        }
        None
    } else {
        if !query.is_empty() {
            path = format!("{path}?{}", encode_query(&query));
        }
        Some(Value::Object(params))
    };
    Ok((method, path, body))
}

/// The query string (without `?`) for `query`, in key order, names and values
/// percent-encoded.
pub fn encode_query(query: &Map<String, Value>) -> String {
    let mut entries: Vec<_> = query.iter().collect();
    entries.sort_unstable_by_key(|(left, _)| *left);
    entries
        .into_iter()
        .map(|(k, v)| {
            let v = match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            format!("{}={}", percent_encode(k), percent_encode(&v))
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// Fill `{placeholders}` in a path template from `params`, removing the used
/// keys. Errors on a placeholder with no matching param, a `null` one, or an
/// array/object one (only strings, numbers and booleans name a resource), and
/// on an empty or dot-segment value.
pub fn fill_path(template: &str, params: &mut Map<String, Value>) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        let close = rest[open..]
            .find('}')
            .map(|i| open + i)
            .ok_or_else(|| "unbalanced path template".to_string())?;
        out.push_str(&rest[..open]);
        let key = &rest[open + 1..close];
        let val = params
            .remove(key)
            .ok_or_else(|| format!("missing path parameter {key:?}"))?;
        let raw = match val {
            Value::String(s) => s,
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            Value::Null => {
                return Err(format!("missing path parameter {key:?} (null)"));
            }
            Value::Array(_) | Value::Object(_) => {
                return Err(format!(
                    "path parameter {key:?} must be a string, number or boolean"
                ));
            }
        };
        if raw.is_empty() {
            return Err(format!("path parameter {key:?} must not be empty"));
        }
        // URL implementations normalize even percent-encoded dot segments.
        if raw == "." || raw == ".." {
            return Err(format!("path parameter {key:?} must not be a dot segment"));
        }
        out.push_str(&percent_encode(&raw));
        rest = &rest[close + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Percent-encode everything but RFC 3986 unreserved bytes. Spaces use `%20`
/// rather than `+` so a call round-trips through query decoders without form
/// semantics.
fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(char::from(b"0123456789ABCDEF"[usize::from(byte >> 4)]));
            out.push(char::from(b"0123456789ABCDEF"[usize::from(byte & 15)]));
        }
    }
    out
}
