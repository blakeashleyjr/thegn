//! Request/response type per control capability: the data source for the
//! route reference's Request/Response columns (THE-192).

/// (capability id, request, response). A cell is a wire type name that
/// exists in docs/api/control-v1.json (`types` or `definitions`), an
/// inline JSON shape starting with `{` (ad-hoc replies, or a Rust type the
/// wire snapshot does not pin), or `—` (none). For query-string routes the
/// request cell names the query type.
pub static ROUTE_TYPES: &[(&str, &str, &str)] = &[
    (
        "me",
        "—",
        "{pairing_id, label, scopes, expires_at?, hard_expires_at?, device?}",
    ),
    ("fleet.list", "—", "{generated_ms, view, cost, agents}"),
    (
        "env.status",
        "WorktreeQuery",
        "{generated_ms, worktree, env, provider, sandbox_id, state, cost, health}",
    ),
    ("hello", "—", "{proto, server, features, scopes}"),
    ("actions.list", "—", "ActionsListReply"),
    ("actions.invoke", "ActionInvokeReq", "ActionInvokeReply"),
    ("auth.ws_ticket", "—", "{ticket, protocols, expires_at}"),
    ("sessions.list", "—", "{sessions:[SessionInfo]}"),
    (
        "sessions.search",
        "SessionSearchQuery",
        "SessionSearchReply",
    ),
    ("sessions.open", "OpenSpec", "SessionInfo"),
    ("launch.catalog", "—", "LaunchCatalogReply"),
    ("launch.open", "LaunchOpenReq", "LaunchOpenReply"),
    ("sessions.fork", "ForkSpec", "SessionInfo"),
    (
        "sessions.snapshot",
        "—",
        "{session, seq, cols, rows, ansi_b64}",
    ),
    ("sessions.layout", "—", "LayoutSnapshot"),
    ("sessions.layout_update", "LayoutUpdate", "LayoutSnapshot"),
    ("session.model", "—", "SessionModel"),
    (
        "session.apply_layout",
        "ApplyLayoutRequest",
        "LayoutApplyReply",
    ),
    ("session.subscribe_layout", "—", "{stream}"),
    ("sessions.input", "InputBody", "{sent}"),
    ("sessions.resize", "ResizeBody", "{resized}"),
    ("sessions.wait", "WaitBody", "WaitOutcome"),
    ("sessions.split", "SplitBody", "SessionInfo"),
    ("sessions.record", "RecordSpec", "RecordStatus"),
    ("sessions.detach", "DetachBody", "{detached}"),
    ("sessions.attach", "AttachQuery", "{stream}"),
    ("sessions.kill", "—", "{killed}"),
    ("events.subscribe", "EventsQuery", "{stream}"),
    ("views.subscribe", "ViewCommand", "{stream}"),
    ("views.get", "—", "ViewReply"),
    (
        "leases.list",
        "—",
        "{leases:[{lease_id, session, kind, client, expires_at}]}",
    ),
    ("worktrees.list", "—", "{worktrees:[WorktreeInfo]}"),
    ("worktrees.create", "WorktreeCreateReq", "WorktreeInfo"),
    ("folders.assign", "FolderAssignReq", "{ok}"),
    (
        "worktrees.remove",
        "WorktreeRemoveReq",
        "WorktreeRemoveReply",
    ),
    ("worktrees.rename", "WorktreeRenameReq", "WorktreeInfo"),
    ("sidebar.reorder", "SidebarReorderReq", "{ok}"),
    ("workspaces.list", "—", "{workspaces:[WorkspaceInfo]}"),
    ("workspaces.add", "WorkspaceAddReq", "WorkspaceInfo"),
    (
        "workspaces.remove",
        "WorkspaceRemoveReq",
        "WorkspaceRemoveReply",
    ),
    ("bindings.list", "BindingsQuery", "BindingsReply"),
    ("bindings.set", "BindingSetReq", "BindingsReply"),
    ("connections.act", "ConnectionActionReq", "BindingsReply"),
    ("pool.target_adjust", "PoolTargetReq", "PoolTargetReply"),
    ("notify.mark_read", "NotifyMarkReadReq", "{ok}"),
    ("notify.mark_all_read", "NotifyMarkAllReadReq", "{ok}"),
    ("git.sync", "GitSyncReq", "GitSyncReply"),
    ("git.diff", "GitDiffQuery", "GitDiffReply"),
    ("git.unstage", "GitUnstageReq", "GitUnstageReply"),
    ("git.discard", "GitDiscardReq", "GitDiscardReply"),
    ("git.stage_lines", "GitStageLinesReq", "GitStageLinesReply"),
    ("search.query", "SearchQueryReq", "SearchQueryReply"),
    ("search.replace", "SearchReplaceReq", "SearchReplaceReply"),
    (
        "worktrees.sandbox_profile",
        "SandboxProfileQuery",
        "SandboxProfileReply",
    ),
    (
        "worktrees.sandbox_profile_set",
        "SandboxProfileSetReq",
        "SandboxProfileReply",
    ),
    ("zones.list", "ZoneListReq", "ZoneListReply"),
    ("zones.assign", "ZoneAssignReq", "ZoneAssignReply"),
    ("worktrees.open", "OpenWorktreeBody", "{opened}"),
    ("skills.list", "—", "SkillsList"),
    ("editor.open", "EditorOpenRequest", "{queued}"),
    (
        "issues.list",
        "IssuesQuery",
        "{issues, cursor, complete, incomplete}",
    ),
    ("issues.create", "{IssueDraft}", "{Issue}"),
    ("issues.get", "IssueRepoQuery", "{IssueDetail}"),
    ("issues.update", "{IssuePatch}", "{Issue}"),
    ("issues.comment", "CommentBody", "{commented}"),
    (
        "dispatches.list",
        "DispatchesQuery",
        "{dispatches, truncated, next_before}",
    ),
    ("dispatches.put", "DispatchPutReq", "{AgentDispatch}"),
    (
        "dispatches.set_status",
        "DispatchStatusBody",
        "{id, status}",
    ),
    (
        "dispatches.report",
        "{text, token}",
        "{id, bytes, pass_without_gate_evidence}",
    ),
    (
        "dispatches.note",
        "{text, token}",
        "{id, note_id, created_at_ms}",
    ),
    ("preview.fetch", "PreviewFetchRequest", "PreviewFetchReply"),
    ("git.status", "WorktreeQuery", "{files:[GitFileStatus]}"),
    ("git.stage", "StageBody", "{staged}"),
    ("git.commit", "CommitBody", "{commit}"),
    ("merge.list", "WorktreeQuery", "{queue}"),
    ("merge.add", "MergeBody", "{queued, message}"),
    ("merge.clear", "MergeBody", "{cleared}"),
    ("pr.status", "—", "{prs:[PrStatusRow]}"),
    ("pr_queue.list", "PrQueueQuery", "PrQueueListReply"),
    ("pr_queue.add", "PrQueueAddReq", "PrQueueAddReply"),
    (
        "pr_queue.refresh",
        "PrQueueRefreshReq",
        "PrQueueRefreshReply",
    ),
    ("shares.start", "ShareStartReq", "ShareStartReply"),
    ("shares.stop", "ShareStopReq", "ShareStopReply"),
    ("forwards.add", "ForwardAddReq", "ForwardAddReply"),
    ("forwards.remove", "ForwardRemoveReq", "ForwardRemoveReply"),
    ("info.get", "InfoQuery", "InfoReply"),
    (
        "placement.inspect",
        "PlacementInspectQuery",
        "PlacementInspectReply",
    ),
    ("ci.runs", "{worktree, limit}", "CiRunsReply"),
    ("ci.logs", "{worktree, run, job, tail_lines}", "CiLogsReply"),
    ("ci.rerun", "CiRerunReq", "CiRerunReply"),
    ("ci.cancel", "CiCancelReq", "CiCancelReply"),
    ("ci.trigger", "CiTriggerReq", "CiTriggerReply"),
    (
        "agent.sessions",
        "AgentSessionsQuery",
        "{sessions:[SessionRecord]}",
    ),
    ("notify.push", "PushedNote", "{id}"),
    ("automations.list", "—", "{rules:[AutomationRuleInfo]}"),
    (
        "automations.test",
        "AutomationTestRequest",
        "AutomationTestReply",
    ),
    ("tools.run", "ToolRunRequest", "SessionInfo"),
    // Lead tool surface (THE-2172). The typed DTOs live in thegn-core and are
    // not pinned in the wire snapshot, so every cell is an inline shape.
    ("overview.get", "{workspace, limit}", "{OverviewReply}"),
    ("producers.status", "{}", "{ProducersStatusReply}"),
    (
        "notifications.list",
        "{kind, unread, since, worktree, limit}",
        "{notifications:[Notification], unread_total}",
    ),
    ("notifications.ack", "{id, all, worktree}", "{acked}"),
    (
        "automations.put",
        "{rule: AutomationRuleConfig}",
        "{id, created, inert_reason}",
    ),
    ("automations.rm", "{name}", "{removed}"),
    ("automations.enable", "{name, enabled}", "{name, enabled}"),
    (
        "automations.runs",
        "{rule, limit}",
        "{runs:[AutomationRunRow]}",
    ),
    (
        "approvals.list",
        "{issue_id, limit}",
        "{approvals:[ApprovalView], pending:[PendingApproval]}",
    ),
    (
        "approvals.request",
        "{issue_id, stage, commit_sha, worktree, reason}",
        "{requested, notification_id}",
    ),
    ("approvals.resolve", "{ApprovalResolve}", "{resolved}"),
    ("merge.drain", "{worktree}", "{started, repo, pid}"),
    // Automation kill switch (THE-2197).
    ("automations.pause", "{}", "{paused}"),
    ("automations.resume", "{relaunch}", "{paused}"),
    // b155 Lead spine.
    ("approvals.redeem", "{nonce, decision}", "{resolved}"),
    ("approvals.answer", "ApprovalAnswer", "{resolved, issue_id, stage}"),
    (
        "automations.halt",
        "{keep_sessions}",
        "{paused, killed, rows_abandoned}",
    ),
    // Agent-only cloud worker requests (THE-2878) are registered below;
    // response DTOs still need schema-backed snapshot coverage.
    (
        "workers.spawn",
        "{env, worktree, prompt, billing, model, effort, budget_usd, issue_id}",
        "{worker: WorkerView}",
    ),
    ("workers.list", "{env, active}", "{workers:[WorkerView]}"),
    ("workers.status", "{id}", "{worker: WorkerView}"),
    (
        "workers.transcript",
        "{id, after_seq, limit}",
        "{id, events:[WorkerEventView], next_after_seq}",
    ),
    ("workers.send", "{id, message}", "{sent}"),
    ("workers.interrupt", "{id}", "{interrupted}"),
    (
        "workers.collect",
        "{id}",
        "{id, artifacts, bundle, landed, landed_note}",
    ),
    ("workers.cancel", "{id}", "{cancelled, worker: WorkerView}"),
    ("workers.approve", "{id, request_id, allow}", "{approved}"),
    ("mcp_proxy.profile_env", "{profile}", "{env}"),
    (
        "mcp_proxy.status",
        "—",
        "{enabled, daemon_owned, upstreams}",
    ),
    ("mcp_proxy.reload", "—", "{actions, tools_changed}"),
    ("plugins.status", "—", "PluginsStatusReply"),
    (
        "calendar.events",
        "CalendarQuery",
        "{events, skipped_rows, incomplete}",
    ),
    ("calendar.clocks", "—", "{clocks}"),
    ("pairings.list", "—", "{pairings}"),
    (
        "pairings.issue",
        "IssueBody",
        "{pairing_id, code, scopes, expires_at}",
    ),
    ("pairings.revoke", "—", "{revoked}"),
    ("pairings.approve", "—", "{approved}"),
    ("daemon.shutdown", "—", "{shutdown}"),
];

/// Routes that sit outside the capability catalog (THE-3969): `(method, path,
/// request, response)`. `/v1/events/sse` is a second path of the
/// `events.subscribe` capability, so it has no `API_CALLS` row of its own.
/// Cells follow the same rules as [`ROUTE_TYPES`]; the pairing HTML page and
/// the event stream have no JSON body, so they are `—`. `/health` replies
/// with `{"ok": true}`.
pub static PUBLIC_ROUTES: &[(&str, &str, &str, &str)] = &[
    ("GET", "/health", "—", "{ok}"),
    ("GET", "/pair", "—", "—"),
    ("POST", "/v1/pair", "PairBody", "PairReply"),
    ("GET", "/v1/events/sse", "EventsQuery", "—"),
];

/// Render one request/reply cell for the committed schema: `null` for `—`,
/// `{"inline": shape}` for an inline JSON shape, otherwise a `$ref` into the
/// snapshot's `types` (preferred) or `definitions`. `None` when a named type
/// is in neither map.
pub fn cell_schema(
    cell: &str,
    types: &serde_json::Map<String, serde_json::Value>,
    definitions: &serde_json::Map<String, serde_json::Value>,
) -> Option<serde_json::Value> {
    if cell == "—" {
        return Some(serde_json::Value::Null);
    }
    if cell.starts_with('{') {
        return Some(serde_json::json!({ "inline": cell }));
    }
    let section = if types.contains_key(cell) {
        "types"
    } else if definitions.contains_key(cell) {
        "definitions"
    } else {
        return None;
    };
    Some(serde_json::json!({ "$ref": format!("#/{section}/{cell}") }))
}

/// How many [`ROUTE_TYPES`] cells are inline `{...}` shapes rather than a
/// named wire type.
pub fn inline_shape_count() -> usize {
    ROUTE_TYPES
        .iter()
        .flat_map(|(_, req, resp)| [req, resp])
        .filter(|cell| cell.starts_with('{'))
        .count()
}

/// The `(request, response)` cells for a capability, if it has a row.
pub fn route_types_for(cap: &str) -> Option<(&'static str, &'static str)> {
    ROUTE_TYPES
        .iter()
        .find(|(c, _, _)| *c == cap)
        .map(|(_, req, resp)| (*req, *resp))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::routes::API_CALLS;
    use std::collections::BTreeSet;

    fn wire_type_names() -> BTreeSet<String> {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/api/control-v1.json");
        let text = std::fs::read_to_string(&path).expect("read control-v1.json");
        let doc: serde_json::Value = serde_json::from_str(&text).expect("parse control-v1.json");
        let mut names = BTreeSet::new();
        for key in ["types", "definitions"] {
            if let Some(map) = doc.get(key).and_then(|v| v.as_object()) {
                names.extend(map.keys().cloned());
            }
        }
        names
    }

    #[test]
    fn route_types_cover_every_api_call_exactly_once() {
        let mut have: Vec<&str> = ROUTE_TYPES.iter().map(|(c, _, _)| *c).collect();
        have.sort_unstable();
        let mut want: Vec<&str> = API_CALLS.iter().map(|(c, _, _)| *c).collect();
        want.sort_unstable();
        let missing: Vec<&&str> = want.iter().filter(|c| !have.contains(c)).collect();
        let extra: Vec<&&str> = have.iter().filter(|c| !want.contains(c)).collect();
        assert_eq!(
            have, want,
            "ROUTE_TYPES must have exactly one row per API_CALLS capability; missing {missing:?}, extra/duplicate {extra:?}"
        );
    }

    #[test]
    fn route_type_names_resolve_in_the_wire_snapshot() {
        let names = wire_type_names();
        for (cap, req, resp) in ROUTE_TYPES {
            for cell in [req, resp] {
                if *cell == "—" || cell.starts_with('{') {
                    continue;
                }
                assert!(
                    names.contains(*cell),
                    "{cap}: `{cell}` is not a type in docs/api/control-v1.json"
                );
            }
        }
    }

    #[test]
    fn route_type_inline_shapes_are_balanced() {
        for (cap, req, resp) in ROUTE_TYPES {
            for cell in [req, resp] {
                if !cell.starts_with('{') {
                    continue;
                }
                let count = |c: char| cell.chars().filter(|x| *x == c).count();
                assert_eq!(count('{'), count('}'), "{cap}: unbalanced braces in {cell}");
                assert_eq!(
                    count('['),
                    count(']'),
                    "{cap}: unbalanced brackets in {cell}"
                );
                assert!(
                    !cell.contains('`') && !cell.contains('|'),
                    "{cap}: {cell} would break a Markdown table cell"
                );
            }
        }
    }

    /// Shrink-only ratchet (THE-3969): replacing an inline shape with a named
    /// wire type lowers the count, so lower this pin in the same change. A new
    /// inline string raises the count and fails the test: add a DTO instead.
    const INLINE_SHAPE_PIN: usize = 112;

    #[test]
    fn inline_shape_count_is_pinned_and_shrink_only() {
        let count = inline_shape_count();
        assert!(
            count <= INLINE_SHAPE_PIN,
            "ROUTE_TYPES has {count} inline shapes, pin is {INLINE_SHAPE_PIN}: \
             add a named DTO to the wire snapshot instead of a new inline string"
        );
        assert_eq!(
            count, INLINE_SHAPE_PIN,
            "inline shapes shrank to {count}: lower INLINE_SHAPE_PIN to match"
        );
    }

    #[test]
    fn cell_schema_renders_null_inline_and_refs() {
        let mut types = serde_json::Map::new();
        types.insert("A".to_owned(), serde_json::json!({}));
        let mut defs = serde_json::Map::new();
        defs.insert("B".to_owned(), serde_json::json!({}));
        assert_eq!(
            cell_schema("—", &types, &defs),
            Some(serde_json::Value::Null)
        );
        assert_eq!(
            cell_schema("{x}", &types, &defs),
            Some(serde_json::json!({ "inline": "{x}" }))
        );
        assert_eq!(
            cell_schema("A", &types, &defs),
            Some(serde_json::json!({ "$ref": "#/types/A" }))
        );
        assert_eq!(
            cell_schema("B", &types, &defs),
            Some(serde_json::json!({ "$ref": "#/definitions/B" }))
        );
        assert_eq!(cell_schema("C", &types, &defs), None);
    }

    #[test]
    fn route_types_for_looks_up_by_capability() {
        assert!(matches!(
            route_types_for("git.commit"),
            Some(("CommitBody", _))
        ));
        assert_eq!(route_types_for("nope.nope"), None);
    }
}
