//! The control API's wire contract is pinned by a committed JSON-schema
//! snapshot: `docs/api/control-v1.json` must match the schema generated from
//! the current wire types. Change a wire type and this fails until you
//! either revert, or regenerate deliberately:
//!
//! ```sh
//! THEGN_UPDATE_SNAPSHOTS=1 cargo test -p thegn-svc --test control_schema
//! ```
//!
//! Within /v1 the snapshot is normally additive-only. A removal requires an
//! accepted compatibility decision proving the operation has no success path;
//! THE-103 is that decision for the former browser-driving stub.

use thegn_core::approval_request::{
    ApprovalAnswer, ApprovalAnswerReply, ApprovalRedeem, ApprovalRequest, ApprovalResolve,
    ApprovalResolvedReply, ApprovalView, ApprovalsListReply, ApprovalsListRequest,
    ApprovalsRequestReply, Decision, PendingApproval,
};
use thegn_core::automation_authoring::{
    AutomationRunsQuery, AutomationRunsReply, LeadRuleEnable, LeadRuleEnableReply, LeadRulePut,
    LeadRulePutReply, LeadRuleRm, LeadRuleRmReply,
};
use thegn_core::automation_control::{
    AutomationsPauseReply, AutomationsPauseRequest, HaltReply, HaltRequest, MergeDrainReply,
    MergeDrainRequest,
};
use thegn_core::control_wire::{
    ApplyLayoutRequest, FeedFilter, FocusChanged, LayoutApplyReply, LayoutDelta, ProfileEnvRequest,
    SessionModel,
};
use thegn_core::notification::{Notification, NotificationKind};
use thegn_core::notification_query::{
    NotificationsAckReply, NotificationsAckRequest, NotificationsListReply,
    NotificationsListRequest,
};
use thegn_core::overview::{
    CalendarView as OverviewCalendarView, CiView as OverviewCiView, NotificationCounts,
    OverviewReply, OverviewRequest, QueueView, RosterView, WorktreeView,
};
use thegn_core::producer_status::{InboxAccountStatus, ProducerKindStatus, ProducersStatusReply};
use thegn_core::store::AutomationRunRow;
use thegn_core::view::{
    ContainerViewItem, ContainersView, LeadMeterView, LeadStatusView, PanelView, PipelineRowView,
    PipelineView, SessionsView, ShareViewItem, SharesView, StatusView, ViewCommand, ViewReply,
    WorktreesView,
};
use thegn_core::worker_api::{
    WorkerApprovalView, WorkerApproveReply, WorkerApproveRequest, WorkerArtifactView,
    WorkerCancelReply, WorkerCollectReply, WorkerEventView, WorkerIdRequest, WorkerInterruptReply,
    WorkerListReply, WorkerListRequest, WorkerSendReply, WorkerSendRequest, WorkerSpawnReply,
    WorkerSpawnRequest, WorkerStatusReply, WorkerTranscriptReply, WorkerTranscriptRequest,
    WorkerView,
};
use thegn_svc::control::*;
// Named explicitly rather than glob-imported so a collision with an existing
// wire type is a compile error here instead of silently shadowing one.
use thegn_svc::control::http::{
    AgentSessionsQuery, AttachQuery, CalendarQuery, CommentBody, CommitBody, DetachBody,
    DevicePolicySummary, DispatchStatusBody, DispatchesQuery, EventsQuery, InputBody, IssueBody,
    IssueRepoQuery, IssuesQuery, MergeBody, OpenWorktreeBody, PairBody, PairReply, PrQueueQuery,
    ResizeBody, SessionSearchQuery, SplitBody, StageBody, WaitBody, WorktreeQuery,
};

fn wire_schema() -> serde_json::Value {
    // One root object whose properties are the wire types, so a single file
    // pins the whole contract and a type removed from this list is itself a
    // visible diff. Routes are included so path/method changes surface too.
    let mut generator = schemars::generate::SchemaSettings::draft07().into_generator();
    let mut props = serde_json::Map::new();
    macro_rules! add {
        ($($t:ty),* $(,)?) => {$(
            let s = generator.subschema_for::<$t>();
            // A name listed twice is usually an import shadowing another wire
            // type, whose schema would silently leave the contract.
            assert!(
                props.insert(stringify!($t).to_string(), serde_json::to_value(s).unwrap()).is_none(),
                concat!(stringify!($t), " is listed twice"),
            );
        )*};
    }
    add!(
        ApprovalAnswer,
        Decision,
        ActionRouteKind,
        ActionRegistryEntry,
        ActionsListReply,
        ActionInvokeReq,
        ActionInvokeReply,
        WorktreeInfo,
        SkillInfo,
        SkillsList,
        EditorOpenRequest,
        SessionInfo,
        SessionSearchHit,
        SessionSearchReply,
        OpenSpec,
        SessionProgram,
        ForkSpec,
        AttachKind,
        PreviewFetchRequest,
        PreviewFetchReply,
        WaitCondition,
        WaitOutcome,
        SplitDir,
        RecordSpec,
        RecordStatus,
        GitFileStatus,
        PrStatusRow,
        PrQueueChecks,
        PrQueueListRow,
        PrQueueListReply,
        PrQueueAddReq,
        PrQueueAddReply,
        PrQueueRefreshReq,
        PrQueueRefreshReply,
        InfoQuery,
        InfoReply,
        PlacementInspectQuery,
        PlacementInspectReply,
        PlacementCandidate,
        PlacementDecisionTrace,
        PlacementPlan,
        LaunchCatalogEntry,
        LaunchCatalogReply,
        LaunchOpenReq,
        LaunchOpenReply,
        CiRunsReply,
        EmptyRequest,
        CiLogsReply,
        CiControlCaps,
        CiRerunReq,
        CiRerunReply,
        CiCancelReq,
        CiCancelReply,
        CiTriggerReq,
        CiTriggerReply,
        SearchQueryReq,
        SearchResultRow,
        SearchQueryReply,
        SearchReplaceReq,
        SearchReplaceReply,
        SearchApplyFile,
        CiRerunScope,
        PushedNote,
        AutomationOrigin,
        AutomationRuleInfo,
        AutomationTestRequest,
        AutomationTestReply,
        ToolRunRequest,
        WorktreeCreateReq,
        FolderAssignReq,
        SandboxProfileQuery,
        SandboxProfileSetReq,
        SandboxProfileReply,
        ZoneListReq,
        ZoneListReply,
        ZoneAssignReq,
        ZoneAssignReply,
        DispatchPutReq,
        GitSyncOp,
        GitSyncReq,
        GitSyncReply,
        GitDiffQuery,
        GitDiffAgainst,
        GitDiffReply,
        GitDiffFile,
        GitDiffFileBody,
        GitDiffHunk,
        GitDiffLine,
        GitDiffLineKind,
        GitUnstageReq,
        GitUnstageReply,
        GitDiscardFile,
        GitDiscardReq,
        GitDiscardSkipped,
        GitDiscardReply,
        GitStageTarget,
        GitStageHunk,
        GitStageLinesReq,
        GitStageLinesReply,
        BindingKind,
        BindingsQuery,
        BindingsReply,
        AccountBindings,
        AccountChoice,
        NamedBindings,
        BindingSetReq,
        ConnectionActionReq,
        WorkspaceInfo,
        WorkspaceAddReq,
        WorkspaceRemoveReq,
        WorkspaceRemoveReply,
        WorktreeRemoveReq,
        WorktreeRemoveReply,
        WorktreeRenameReq,
        SidebarReorderReq,
        PoolTargetReq,
        PoolTargetReply,
        NotifyMarkReadReq,
        NotifyMarkAllReadReq,
        SessionRecord,
        ErrorBody,
        FeedFilter,
        SessionModel,
        LayoutDelta,
        FocusChanged,
        ApplyLayoutRequest,
        LayoutApplyReply,
        LayoutSnapshot,
        LayoutUpdate,
        ViewCommand,
        ViewReply,
        SessionsView,
        WorktreesView,
        PanelView,
        StatusView,
        CalendarView,
        CalendarClockZone,
        CalendarEventWhen,
        CalendarDayView,
        PipelineRowView,
        PipelineView,
        ShareViewItem,
        SharesView,
        ContainerViewItem,
        ContainersView,
        PluginCountersView,
        PluginSegmentView,
        PluginsView,
        LeadMeterView,
        LeadStatusView,
        ShareStartReq,
        ShareStartReply,
        ShareStopReq,
        ShareStopReply,
        ForwardAddReq,
        ForwardAddReply,
        ForwardRemoveReq,
        ForwardRemoveReply,
    );
    // HTTP-only request DTOs. These exist solely as axum extractor types in
    // `control::http`, so they never reached the published contract even
    // though they ARE the shape a client has to send. The registration test
    // below fails if a new one is added without landing here.
    add!(
        PairBody,
        PairReply,
        DevicePolicySummary,
        IssueBody,
        InputBody,
        ResizeBody,
        WaitBody,
        SplitBody,
        DetachBody,
        OpenWorktreeBody,
        IssuesQuery,
        IssueRepoQuery,
        CommentBody,
        DispatchStatusBody,
        DispatchesQuery,
        WorktreeQuery,
        StageBody,
        CommitBody,
        MergeBody,
        PrQueueQuery,
        CalendarQuery,
        AgentSessionsQuery,
        EventsQuery,
        AttachQuery,
        SessionSearchQuery,
        PluginsStatusReply,
        PluginStatusRow,
    );
    // Cloud-worker request bodies (THE-2878). The handlers take a JSON object
    // and the daemon parses it into these, so they are the shape to send.
    add!(
        WorkerSpawnRequest,
        WorkerIdRequest,
        WorkerListRequest,
        WorkerTranscriptRequest,
        WorkerSendRequest,
        WorkerApproveRequest,
    );
    // The Lead's lane start (THE-4051). Its handler also takes a JSON object,
    // so that the daemon can refuse an unknown field itself.
    add!(AgentRunReq, AgentRunReply);
    // Lead / automation / approval / worker DTOs (THE-3976).
    add!(
        OverviewRequest,
        OverviewReply,
        WorktreeView,
        RosterView,
        QueueView,
        OverviewCiView,
        NotificationCounts,
        OverviewCalendarView,
        Notification,
        NotificationKind,
        NotificationsListRequest,
        NotificationsAckRequest,
        NotificationsListReply,
        NotificationsAckReply,
        ApprovalView,
        PendingApproval,
        ApprovalRequest,
        ApprovalResolve,
        ApprovalRedeem,
        ApprovalsListRequest,
        ApprovalsListReply,
        ApprovalsRequestReply,
        ApprovalResolvedReply,
        ApprovalAnswerReply,
        LeadRulePut,
        LeadRulePutReply,
        LeadRuleRm,
        LeadRuleRmReply,
        LeadRuleEnable,
        LeadRuleEnableReply,
        AutomationRunsQuery,
        AutomationRunsReply,
        AutomationRunRow,
        HaltRequest,
        HaltReply,
        MergeDrainRequest,
        MergeDrainReply,
        AutomationsPauseRequest,
        AutomationsPauseReply,
        ProducersStatusReply,
        ProducerKindStatus,
        InboxAccountStatus,
        WorkerApprovalView,
        WorkerView,
        WorkerListReply,
        WorkerEventView,
        WorkerTranscriptReply,
        WorkerCollectReply,
        WorkerArtifactView,
        WorkerSpawnReply,
        WorkerStatusReply,
        WorkerSendReply,
        WorkerInterruptReply,
        WorkerCancelReply,
        WorkerApproveReply,
        GitStatusReply,
        PrStatusReply,
        CiRunsQuery,
        ProfileEnvRequest,
        ProfileEnvReply,
        ProfileServerEnv,
    );
    // Apply the draft-07 transforms (e.g. tuple `prefixItems` -> `items: [...]`) so the
    // published document is valid draft-07, as its meta-schema claims.
    let definitions = serde_json::to_value(generator.take_definitions(true)).unwrap();
    let definitions_map = definitions.as_object().expect("definitions is an object");
    // Join each route to its request and reply types from `ROUTE_TYPES` (THE-3969):
    // a `$ref` into `types`/`definitions`, `{"inline": shape}` for an ad-hoc JSON
    // shape, or an explicit `null` when the route has no body.
    let cell = |text: &str| {
        route_types::cell_schema(text, &props, definitions_map)
            .unwrap_or_else(|| panic!("route type `{text}` is not in the wire schema"))
    };
    let routes: Vec<serde_json::Value> = routes::API_CALLS
        .iter()
        .map(|(cap, method, path)| {
            let (req, reply) = route_types::route_types_for(cap)
                .unwrap_or_else(|| panic!("ROUTE_TYPES has no row for capability {cap}"));
            serde_json::json!({
                "cap": cap,
                "method": method,
                "path": path,
                "req": cell(req),
                "reply": cell(reply),
            })
        })
        .collect();
    // Routes outside the capability catalog: the pairing pages, `/health` and the SSE path.
    let public: Vec<serde_json::Value> = route_types::PUBLIC_ROUTES
        .iter()
        .map(|(method, path, req, reply)| {
            serde_json::json!({
                "method": method,
                "path": path,
                "req": cell(req),
                "reply": cell(reply),
            })
        })
        .collect();
    serde_json::json!({
        "$comment": "thegn control API v1 wire contract — generated; regenerate with THEGN_UPDATE_SNAPSHOTS=1 cargo test -p thegn-svc --test control_schema",
        "version": "1",
        "routes": routes,
        "public": public,
        "types": serde_json::Value::Object(props),
        "definitions": definitions,
    })
}

fn snapshot_path() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/api/control-v1.json")
}

#[test]
fn control_wire_matches_the_committed_snapshot() {
    let schema = wire_schema();
    let path = snapshot_path();
    if std::env::var_os("THEGN_UPDATE_SNAPSHOTS").is_some() {
        let mut current = serde_json::to_string_pretty(&schema).unwrap();
        current.push('\n');
        std::fs::write(&path, &current).expect("write snapshot");
        return;
    }
    let committed = std::fs::read_to_string(&path).unwrap_or_else(|_| {
        panic!(
            "missing {} — regenerate with THEGN_UPDATE_SNAPSHOTS=1",
            path.display()
        )
    });
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&committed).expect("parse committed snapshot"),
        schema,
        "control wire schema drifted from docs/api/control-v1.json. \
         If the change is additive, regenerate the snapshot (THEGN_UPDATE_SNAPSHOTS=1); \
         otherwise revert the wire change."
    );
}

#[test]
fn removed_browser_drive_is_absent_from_generated_contract_inputs() {
    let schema = wire_schema().to_string();
    assert!(!schema.contains("browser.drive"));
    assert!(!schema.contains("BrowserCommand"));
    assert!(!schema.contains("BrowserAction"));
}

#[test]
fn retired_calendar_ingest_is_absent_from_generated_contract_inputs() {
    let schema = wire_schema();
    let routes = schema.get("routes").unwrap().as_array().unwrap();
    assert!(!routes.iter().any(|route| {
        route.get("cap").and_then(serde_json::Value::as_str) == Some("calendar.ingest")
    }));
    assert!(!schema.to_string().contains("calendar.ingest"));
}

/// Every DTO an HTTP handler accepts must appear in the published contract.
///
/// The `add!` list is hand-maintained, and for HTTP-only types nothing forced
/// it to stay complete: such a DTO exists only as an axum extractor in
/// `control::http`, so adding an endpoint shipped a request shape clients must
/// send but could not discover. This reads the handler signatures as the
/// authority and fails until the new type is registered.
///
/// Scope is request DTOs — `Json<T>` / `Query<T>` in extractor position.
/// Response bodies are built as untyped `serde_json` values and are pinned by
/// the route list plus the snapshot, not here.
#[test]
fn http_dtos_are_all_registered_in_the_published_schema() {
    // Recorded, reviewed exclusions: a representability defect with a named
    // cause. Empty on purpose; the list should stay empty.
    const UNREPRESENTABLE: &[&str] = &[];

    let sources = [
        include_str!("../src/control/http.rs"),
        include_str!("../src/control/http_lead.rs"),
        include_str!("../src/control/http_workers.rs"),
    ];
    let schema = wire_schema();
    let registered = schema
        .get("types")
        .and_then(serde_json::Value::as_object)
        .expect("schema exposes a types object");

    let mut missing: Vec<String> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for source in sources {
        for open in ["Json<", "JsonObject<", "Query<"] {
            let mut rest = source;
            while let Some(at) = rest.find(open) {
                rest = &rest[at + open.len()..];
                let Some(end) = rest.find('>') else { break };
                let name = rest[..end].trim().to_string();
                // Simple identifiers only: a generic or qualified extractor payload
                // (`Json<serde_json::Value>`) is not a DTO type of ours.
                if name.len() < 2
                    || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    || !name.starts_with(|c: char| c.is_ascii_uppercase())
                {
                    continue;
                }
                if !seen.contains(&name) {
                    seen.push(name.clone());
                    if !registered.contains_key(&name) && !UNREPRESENTABLE.contains(&name.as_str())
                    {
                        missing.push(name);
                    }
                }
            }
        }
    }

    assert!(
        seen.len() >= 20,
        "found only {} extractor DTOs; the scan has stopped matching the \
         handler signatures and would pass vacuously: {seen:?}",
        seen.len()
    );
    assert!(
        missing.is_empty(),
        "these HTTP request DTOs are not in the published control schema: \
         {missing:?}\nAdd each to the `add!` list in this file (deriving \
         schemars::JsonSchema on it), then regenerate the snapshot with \
         THEGN_UPDATE_SNAPSHOTS=1 cargo test -p thegn-svc --test control_schema"
    );
}

#[test]
fn empty_request_rejects_undeclared_fields() {
    assert!(serde_json::from_str::<EmptyRequest>("{}").is_ok());
    assert!(serde_json::from_str::<EmptyRequest>(r#"{"unexpected":true}"#).is_err());
}

#[test]
fn lead_skill_actions_use_registered_request_types() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../extensions/skills/lead/SKILL.md");
    let skill = std::fs::read_to_string(path).expect("read Lead skill");
    let schema = wire_schema();
    let types = schema
        .get("types")
        .and_then(serde_json::Value::as_object)
        .expect("schema types");
    let definitions = schema
        .get("definitions")
        .and_then(serde_json::Value::as_object)
        .expect("schema definitions");
    let mut actions = Vec::new();
    for (index, part) in skill.split('`').enumerate() {
        if index % 2 == 0
            || part.is_empty()
            || !part
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_')
        {
            continue;
        }
        let Some((capability, _, _)) = thegn_svc::control::routes::API_CALLS
            .iter()
            .find(|(route, _, _)| route.replace('.', "_") == part)
        else {
            continue;
        };
        let capability = *capability;
        if actions.contains(&capability) {
            continue;
        }
        actions.push(capability);
        let (request, _) = route_types::route_types_for(capability)
            .unwrap_or_else(|| panic!("missing route types for {capability}"));
        if request == "—" {
            continue;
        }
        assert!(
            !request.starts_with('{'),
            "{capability} has inline request {request}"
        );
        assert!(
            types.contains_key(request) || definitions.contains_key(request),
            "{capability} request type {request} is absent from the published schema"
        );
    }
    assert!(!actions.is_empty(), "Lead skill contains no routed actions");
}
