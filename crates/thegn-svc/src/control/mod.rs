//! The control-plane service seam: the API a pane daemon exposes and every
//! transport adapts.
//!
//! [`ControlApi`] is implemented once (by the daemon's session table, host
//! side) and adapted thinly: the axum HTTP+WS surface ([`http`]), the tonic
//! gRPC surface (feature `control-grpc`), and the CLI's [`client`]. Auth is
//! NOT this trait's job — adapters resolve the caller's [`auth::AuthCtx`]
//! ([`auth`]) and check [`thegn_core::control::required_scope`] *before*
//! calling in, so a rejected request performs no action.
//!
//! Methods return [`BoxFuture`]s (not native `async fn`) so the trait stays
//! dyn-compatible — adapters hold an `Arc<dyn ControlApi>`.

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use thegn_core::control::Scope;
pub use thegn_core::control_error::ControlErrorCode;
pub use thegn_core::control_wire::{
    ApplyLayoutRequest, LayoutApplyReply, LayoutDelta, SessionModel,
};
use thegn_core::control_wire::{EventFrame, PairingState};
pub use thegn_core::plugin_status::PluginStatusRow;
pub use thegn_core::shared_layout::{LayoutBinding, LayoutSeed, LayoutSnapshot, LayoutUpdate};
use thegn_core::store::LeaseRow;

/// Give each observer stream a private daemon subscription identity so it
/// cannot replace or detach an interactive subscriber that chose the same id.
pub(super) fn observer_subscription_id(client_id: &str) -> String {
    let mut nonce = [0_u8; 16];
    getrandom::fill(&mut nonce).expect("CSPRNG for observer subscription identity");
    format!("{client_id}:observer:{nonce:02x?}")
}

/// The `agent.sessions` response row — re-exported from the harness seam so the
/// control-wire snapshot pins it alongside the other v1 wire types.
pub use thegn_core::harness::SessionRecord;

pub mod action_authz;
pub mod auth;
pub mod client;
#[cfg(feature = "control-grpc")]
pub mod grpc;
pub mod http;
pub mod http_ci;
pub mod http_lead;
mod http_liveness;
pub mod http_workers;
pub mod idempotency;
mod idempotency_http;
#[cfg(feature = "iroh")]
pub mod iroh;
#[cfg(feature = "iroh")]
mod iroh_session;
#[cfg(test)]
mod locality_ratchet_tests;
pub mod open_fields;
pub mod route_docs;
pub mod route_types;
pub mod routes;
pub mod stream_guard;
#[cfg(test)]
pub(super) mod tests;
pub mod ws_policy;
pub mod ws_ticket;

pub use thegn_core::control_dto::{
    AccountBindings, AccountChoice, AccountVerification, AccountVerificationStatus,
    ActionInvokeReply, ActionInvokeReq, ActionRegistryEntry, ActionRouteKind, ActionsListReply,
    AgentLaunch, AttachKind, AutomationOrigin, BindingKind, BindingSetReq, BindingsQuery,
    BindingsReply, CiCancelReply, CiCancelReq, CiControlCaps, CiRerunReply, CiRerunReq,
    CiRerunScope, CiTriggerReply, CiTriggerReq, ConnectionAction, ConnectionActionReq,
    ConnectionActionState, ConnectionOwnerKind, ConnectionRow, ForkSpec, GitDiffAgainst,
    GitDiffFile, GitDiffFileBody, GitDiffHunk, GitDiffLine, GitDiffLineKind, GitDiffQuery,
    GitDiffReply, GitDiscardFile, GitDiscardReply, GitDiscardReq, GitDiscardSkipped, GitStageHunk,
    GitStageLinesReply, GitStageLinesReq, GitStageTarget, GitSyncOp, GitSyncReply, GitSyncReq,
    GitUnstageReply, GitUnstageReq, InfoQuery, InfoReply, LaunchCatalogEntry, LaunchCatalogReply,
    LaunchOpenReply, LaunchOpenReq, MAX_PTY_COLS, MAX_PTY_ROWS, NamedBindings,
    NotifyMarkAllReadReq, NotifyMarkReadReq, OpenSpec, PlacementCandidate, PlacementDecisionTrace,
    PlacementInspectQuery, PlacementInspectReply, PlacementPlan, PoolTargetReply, PoolTargetReq,
    PrQueueAddReply, PrQueueAddReq, PrQueueChecks, PrQueueListReply, PrQueueListRow,
    PrQueueRefreshReply, PrQueueRefreshReq, PreviewFetchReply, PreviewFetchRequest, RecordSpec,
    RecordStatus, ReorderDirection, SESSION_PROGRAM_ENV_ALLOWLIST, SearchApplyFile,
    SearchQueryReply, SearchQueryReq, SearchReplaceReply, SearchReplaceReq, SearchResultRow,
    SessionActivityEvent, SessionInfo, SessionProgram, SidebarReorderReq, SplitDir, WaitCondition,
    WaitOutcome, WorkspaceAddReq, WorkspaceInfo, WorkspaceRemoveReply, WorkspaceRemoveReq,
    WorktreeInfo, WorktreeRemoveReply, WorktreeRemoveReq, WorktreeRenameReq,
};
pub use thegn_core::control_dto::{
    ForwardAddReply, ForwardAddReq, ForwardRemoveReply, ForwardRemoveReq, ShareStartReply,
    ShareStartReq, ShareStopReply, ShareStopReq,
};
/// Typed calendar-topic bodies are re-exported with the other control wire
/// DTOs so HTTP, CLI and thin clients share one published schema.
pub use thegn_core::view::{
    CalendarClockZone, CalendarDayView, CalendarEventWhen, CalendarView, ContainerViewItem,
    ContainersView, PipelineRowView, PipelineView, ShareViewItem, SharesView,
    CalendarClockZone, CalendarDayView, CalendarEventWhen, CalendarView, PipelineRowView,
    PipelineView, PluginCountersView, PluginSegmentView, PluginsView, ShareViewItem, SharesView,
};

/// Metadata-only description of one embedded or configured skill. The control
/// API never returns target paths and never exposes a seed operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SkillInfo {
    pub name: String,
    pub description: String,
    pub harnesses: Vec<String>,
    pub gate: String,
    pub when: Vec<String>,
    pub source: thegn_core::skills::SkillSource,
}

/// The bounded registry projection returned by `GET /v1/skills`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SkillsList {
    pub skills: Vec<SkillInfo>,
    pub diagnostics: Vec<String>,
}

/// A safe editor-handoff request (`editor.open`).
///
/// The caller selects only a worktree and an optional relative file location;
/// provider choice, executable argv and environment stay local to the owning
/// compositor. [`EditorOpenRequest::target`] applies the core target policy at
/// every transport boundary before the request reaches [`ControlApi`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EditorOpenRequest {
    /// Absolute worktree path on the daemon/compositor host.
    pub worktree: String,
    /// File path relative to `worktree`; omitted to open the project itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// 1-based line number; requires `path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    /// 1-based column number; requires `path` and `line`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub col: Option<usize>,
}

impl EditorOpenRequest {
    /// Validate this wire request through the core editor target policy.
    pub fn target(
        &self,
    ) -> Result<thegn_core::editor::EditorTarget, thegn_core::editor::EditorError> {
        thegn_core::editor::EditorTarget::new(
            &self.worktree,
            self.path.as_deref(),
            self.line,
            self.col,
        )
    }
}

/// What the daemon knows about one session's worktree and agent-pane status.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SessionFacts {
    /// Worktree hint (path) the session was opened for, if any.
    pub worktree: Option<String>,
    /// Whether the launched program is an agent by the sidebar's rule.
    pub is_agent_pane: bool,
    /// `false` when the facts come from a recently finished session's tombstone.
    pub live: bool,
}

/// One bounded terminal-history search hit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SessionSearchHit {
    pub session_id: String,
    pub worktree: Option<String>,
    /// The daemon owns a PTY per session; its stable id is the pane identifier.
    pub pane: String,
    pub line: String,
    /// Unix milliseconds when the history line was captured.
    pub captured_at_ms: Option<u64>,
    /// Unix milliseconds when the session exited, for a tombstone hit.
    pub closed_at_ms: Option<u64>,
}

/// Search output is capped by both hit count and serialized byte size.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SessionSearchReply {
    pub hits: Vec<SessionSearchHit>,
    pub truncated: bool,
}

/// A stable pointer to one line in a retained closed-session history tail.
/// The daemon identity and close timestamp fence an id that has since been
/// reused by another daemon instance or a new pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TombstoneMatchLocator {
    pub daemon_id: String,
    pub session_id: String,
    pub closed_at_ms: u64,
    /// Index into the retained tail, with zero denoting its oldest line.
    pub line_index: usize,
}

/// One bounded match from closed-session history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TombstoneSearchHit {
    pub session_id: String,
    pub worktree: Option<String>,
    pub pane: String,
    /// The closed pane's program name, suitable for a result label.
    pub label: String,
    pub line: String,
    pub closed_at_ms: u64,
    pub locator: TombstoneMatchLocator,
}

/// Bounded tombstone-only search output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TombstoneSearchReply {
    pub hits: Vec<TombstoneSearchHit>,
    pub truncated: bool,
}

/// The retained history needed to open replay at a tombstone search match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TombstoneReplayTail {
    pub session_id: String,
    pub closed_at_ms: u64,
    pub lines: Vec<String>,
    /// Index within `lines` of the matched line.
    pub match_line_index: usize,
}
/// Who is asking for an MCP proxy profile's env (`mcp_proxy.profile_env`,
/// THE-2222). Built by the transport from the verified token, never from the
/// request: `lead_label` is the Lead token's pairing label when the caller is
/// Lead-confined; `admin` is an admin-scoped or implicit-admin caller.
#[derive(Debug, Clone)]
pub struct ProfileEnvCaller {
    pub lead_label: Option<String>,
    pub admin: bool,
}

/// The authenticated Lead caller behind a [`ControlApi::open_confined`] call,
/// for the audit record. Built by the transport from the verified token,
/// never from the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeadCaller {
    /// The token's public id.
    pub pairing_id: String,
    /// The pairing label (`lead` / `lead:<group>/<tab>`).
    pub label: String,
}

/// The parts of an [`OpenSpec`] the Lead confinement
/// ([`thegn_core::lead_confine::check`]) inspects. Shared by the HTTP
/// transport and the daemon's own re-check, so both judge the same fields.
pub fn lead_open_shape(spec: &OpenSpec) -> thegn_core::lead_confine::OpenShape<'_> {
    use thegn_core::lead_confine::{AgentShape, OpenShape};
    OpenShape {
        argv_len: spec.argv.len(),
        env_len: spec.env.len(),
        cwd: spec.cwd.as_deref(),
        worktree: spec.worktree.as_deref(),
        agent: spec.agent.as_ref().map(|a| AgentShape {
            name: a.agent.as_str(),
            prompt_len: a.prompt.len(),
            widen_permissions: a.widen_permissions,
            permissions_set: !a.permissions.is_empty(),
            fork: a.fork,
            native_session_id: a.native_session_id.is_some(),
            resume: a.resume.is_some(),
            continue_last: a.continue_last,
        }),
        already_capped: spec.already_capped,
        automation_origin: spec.automation_origin.is_some(),
        program_set: spec.program.is_some(),
        parent_session_set: spec.parent_session.is_some(),
    }
}

/// Refuse a PTY geometry over [`MAX_PTY_ROWS`] x [`MAX_PTY_COLS`].
///
/// Only the upper end is bounded: zero keeps its existing meaning (`open`
/// raises it to 1; `attach` treats it as "no size").
pub fn check_pty_size(rows: u16, cols: u16) -> Result<(), ControlError> {
    if rows > MAX_PTY_ROWS || cols > MAX_PTY_COLS {
        return Err(ControlError::InvalidArgument(format!(
            "terminal size {cols}x{rows} exceeds the {MAX_PTY_COLS}x{MAX_PTY_ROWS} limit"
        )));
    }
    Ok(())
}

/// The sibling spec for a split of the live session `target`: the target's
/// worktree when `spec` names none, and its cwd and rows/cols where `spec`
/// leaves them unset (`None` / zero).
pub fn split_spec(spec: OpenSpec, target: SessionInfo) -> OpenSpec {
    OpenSpec {
        cwd: spec.cwd.or(target.cwd),
        worktree: spec.worktree.or(target.worktree),
        rows: if spec.rows == 0 {
            target.rows
        } else {
            spec.rows
        },
        cols: if spec.cols == 0 {
            target.cols
        } else {
            spec.cols
        },
        ..spec
    }
}

/// The principal that owns attach subscriptions opened by a local peer (the
/// unix socket with `local_admin`, or the in-process host). A remote token's
/// principal is `t:<pairing id>` ([`auth::AuthCtx::principal`]), so no remote
/// caller can ever collide with, replace or detach a local client.
pub const LOCAL_PRINCIPAL: &str = "local";

/// What the `read` scope grants, stated where a token is issued (the `thegn
/// serve` banner and `thegn pair new`). `read` is not "harmless": an observer
/// attach streams every terminal's screen, scrollback and live output.
pub const READ_SCOPE_NOTICE: &str = "read scope includes the live contents of every terminal \
(screen, scrollback and output, secrets included), not just lists and status";

/// Largest `paste` message an attach connection may send. A paste is one
/// buffer written to the PTY as a unit, so it is bounded like any other
/// single message; a larger one is refused, not truncated.
pub const MAX_PASTE_BYTES: usize = 1 << 20;

/// A successful attach: the warm snapshot, then the live per-subscriber frame
/// stream (bounded; a lagging subscriber gets a fresh
/// [`EventFrame::PaneSnapshot`] resync instead of blocking the PTY).
pub struct AttachReply {
    /// Identity of this exact subscription, used to avoid a stale reconnect
    /// stream detaching its replacement.
    pub attachment_id: u64,
    /// [`EventFrame::PaneSnapshot`] of the current screen — apply first.
    pub snapshot: EventFrame,
    /// Live frames from the snapshot's `seq + 1` on (deltas, resyncs, exit is
    /// signaled by the channel closing after a `Lease`/exit event).
    pub frames: tokio::sync::mpsc::Receiver<EventFrame>,
    /// Connection-unique token for the subscription this attach created, when
    /// the adapter tracks one. A transport that detaches on connection close
    /// passes it to [`ControlApi::detach_subscription`] so a stale socket
    /// closing after a same-`client_id` reconnect cannot detach the newer
    /// subscription. `None` means the adapter has no per-attach identity.
    pub subscription: Option<u64>,
}

/// A live view subscription (`views.subscribe`): the frames the service
/// pushes, and the handle that chooses which topics produce them.
///
/// Like [`AttachReply`] it is transport-agnostic: the WebSocket route, an
/// in-process host and a test all consume it the same way. Frames are only
/// [`EventFrame::ViewSnapshot`], [`EventFrame::ViewDelta`] and
/// [`EventFrame::ViewGone`]; the transport adds the leading `Hello`.
pub struct ViewSubscription {
    /// Bounded, and fed with the **latest value** of each held topic: a
    /// consumer that falls behind sees a topic's revision jump (every body is
    /// whole, so nothing is lost) and always converges on the newest body
    /// without waiting for another change. The service never blocks on it.
    pub frames: tokio::sync::mpsc::Receiver<EventFrame>,
    /// Dropping this releases every topic the subscription held.
    pub control: Box<dyn ViewControl>,
}

/// Chooses a [`ViewSubscription`]'s topics. Both calls return immediately:
/// a topic with a published snapshot answers with it at once, and anything
/// that needs hydrating is built in the background and arrives as a frame.
pub trait ViewControl: Send + Sync {
    /// Start delivery of `topics`. A topic already held is resent as a fresh
    /// snapshot (the client's resynchronisation). A topic the service does
    /// not serve, or the subscription has no room for, is answered with
    /// [`EventFrame::ViewGone`].
    fn subscribe(&self, topics: &[thegn_core::view::TopicId]);
    /// Stop delivery of `topics`; nothing further arrives for them.
    fn unsubscribe(&self, topics: &[thegn_core::view::TopicId]);
    /// Ask for a fresh build of held `topics` whose source changes with time
    /// (weather, usage, metrics), paced by the topic's own spacing. A topic
    /// that follows events, or is not held, is left alone. This is the one
    /// way a client asks for a rebuild: a re-subscribe only resends the
    /// current snapshot.
    fn refresh(&self, topics: &[thegn_core::view::TopicId]);
}

/// One account whose `issues.list` result is missing or incomplete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueListGap {
    pub account: String,
    pub provider: String,
    /// `partial` (some rows returned) or `failed` (none).
    pub kind: String,
    pub reason: String,
}

/// The `issues.list` answer: rows plus every account that was not read completely.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueListing {
    pub issues: Vec<thegn_core::issue::Issue>,
    /// Opaque cursor for the next page, absent when the listing has no next page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// True only when every configured account answered completely.
    pub complete: bool,
    pub incomplete: Vec<IssueListGap>,
}

/// One changed file in a worktree (the mobile stage/commit contract).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GitFileStatus {
    pub path: String,
    /// Porcelain-style two-letter code (`"M "`, `" M"`, `"??"`, …).
    pub code: String,
    /// The file's worktree blob id (`git hash-object`): the `expected_blob` a
    /// `git.discard` of this row must echo. Empty when the file has none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub blob: String,
}

/// One worktree's cached PR facts (the `pr.status` verb). Projected from the
/// daemon's `pr_cache` table — a TTL'd read-through cache of the forge's
/// answer, so `fetched_at` tells the client how stale the row is (the forge
/// itself stays the source of truth).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PrStatusRow {
    /// Absolute worktree path the PR is cached for.
    pub worktree: String,
    /// The PR's head branch.
    pub branch: String,
    pub number: u64,
    pub title: String,
    /// Forge state word: `OPEN` | `CLOSED` | `MERGED`.
    pub state: String,
    pub url: String,
    #[serde(default)]
    pub is_draft: bool,
    /// Unix seconds the cache row was fetched at.
    pub fetched_at: i64,
}

/// Cached CI run history projected through the control plane. `runs` is kept
/// as JSON because the provider-neutral CI model intentionally belongs to
/// `thegn-core` without a control-wire schema dependency; the response still
/// carries its source (`cache`, `provider`, or `stale-cache`) and timestamp
/// explicitly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CiRunsReply {
    pub worktree: String,
    pub runs: serde_json::Value,
    /// Malformed rows discarded from provider output or cached values.
    #[serde(default)]
    pub discarded_rows: usize,
    pub source: String,
    pub fetched_at: i64,
    /// Provider operations available for runs and jobs in this response.
    #[serde(default)]
    pub caps: CiControlCaps,
    /// Why a cached list was served after a failed or incomplete provider read (`source == "stale-cache"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_reason: Option<String>,
}

/// One cache-first CI log projection. Entries contain only the bounded,
/// redacted cache shape; the response metadata makes a provider fill explicit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CiLogsReply {
    pub worktree: String,
    pub run_id: String,
    pub job_id: String,
    pub logs: Vec<serde_json::Value>,
    pub source: String,
    pub fetched_at: i64,
    pub truncated: bool,
    pub redacted: bool,
    /// Whether the redactor changed the served entry text: Some(true) when redactor output is present, Some(false) when it found nothing to change, null for a row cached before schema v103. Metadata only, not proof that every secret shape was recognised.
    #[serde(default)]
    pub redaction_changed: Option<bool>,
    /// Provider-fill problems with the run detail (unavailable, incomplete job list, unlisted job); empty on cache hits.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// The `notify.push` verb payload — a desktop-notification-shaped note pushed
/// into the tray over the API (the wire mirror of `thegn notify push`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PushedNote {
    /// Short summary line (the inbox message when `body` is empty).
    pub title: String,
    /// Longer detail, appended to the inbox message when non-empty.
    #[serde(default)]
    pub body: String,
    /// `"alert"`/`"critical"` raise the red-flag priority; anything else (or
    /// absent) lands at the normal notice tier.
    #[serde(default)]
    pub urgency: Option<String>,
    /// Opaque source reference stored on the row; defaults to `"api"`.
    #[serde(default)]
    pub source: Option<String>,
    /// Explicit notification kind. When absent, the daemon keeps the legacy
    /// urgency mapping for existing API clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Worktree authorized for this notification. The daemon derives it from
    /// `source` for legacy agent-hook notes when this is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// Automation ancestry for loop prevention; absent for human/API pushes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automation_origin: Option<AutomationOrigin>,
}

/// Extract the worktree encoded in an agent-hook notification source.
///
/// The source format is `agent-hook:<agent>@<worktree>` for legacy notes that
/// do not provide the separate worktree field. An agent name is one path
/// component, so it holds no `/` or `\` but may hold an `@` (`claude@work`).
/// The delimiter is an `@` in the agent-name portion whose remainder is an
/// absolute path (`/…`, `\…`, or a Windows drive prefix); when none matches,
/// the first `@` splits the source, preserving the legacy relative-path form.
pub fn agent_hook_worktree(source: &str) -> Option<&str> {
    let rest = source.strip_prefix("agent-hook:")?;
    let agent_end = rest.find(['/', '\\']).unwrap_or(rest.len());
    for (at, _) in rest[..agent_end].match_indices('@') {
        let worktree = &rest[at + 1..];
        if is_absolute_worktree(worktree) {
            return Some(worktree);
        }
    }
    rest.split_once('@').map(|(_, worktree)| worktree)
}

fn is_absolute_worktree(path: &str) -> bool {
    if path.starts_with('/') || path.starts_with('\\') {
        return true;
    }
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\')
}
/// One trusted automation rule projected for control clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AutomationRuleInfo {
    pub name: String,
    pub enabled: bool,
    pub trusted_layer: String,
    pub event: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inert_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent_outcome: Option<String>,
}

/// Pure `automations.test` input. `event` is decoded as the core normalized
/// event by the implementation so the transport schema stays substrate-free.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AutomationTestRequest {
    pub rule: String,
    pub event: serde_json::Value,
    #[serde(default)]
    pub at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AutomationTestReply {
    pub rule: String,
    pub decisions: serde_json::Value,
    pub executed: bool,
}

/// Name-only configured-tool request. The daemon resolves the command,
/// sandbox, environment, and resource limits from its trusted config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ToolRunRequest {
    pub name: String,
    #[serde(default)]
    pub worktree: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automation_origin: Option<AutomationOrigin>,
}

/// One upstream instance in the mcp-proxy hub, as `mcp_proxy.status` reports.
/// Never carries a secret value — env refs are named by their pointer only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct McpProxyUpstreamStatus {
    /// The `[mcp_servers.<name>]` key.
    pub name: String,
    /// Partition key of this instance (`global` / `workspace:<w>` / …).
    pub partition_key: String,
    /// Declared scope (`global` | `workspace` | `worktree`).
    pub scope: String,
    /// Whether an upstream process is currently running for this instance.
    pub running: bool,
    /// Breaker state: `closed` | `open` | `half_open`.
    pub breaker: String,
    /// How long ago (ms) the last health check ran, if any.
    #[serde(default)]
    pub health_checked_ms_ago: Option<i64>,
    /// Count of tools this upstream exposes through the proxy (post-filter).
    pub exposed_tools: usize,
    /// Count of the upstream's tools hidden by the default-deny filter.
    pub hidden_tools: usize,
    /// The exposed tools' original names (for `mcp list` / doctor).
    #[serde(default)]
    pub exposed_names: Vec<String>,
    /// Set when this upstream is withheld from the reporting context (e.g. a
    /// scoped upstream and no worktree context) — the inspectable reason.
    #[serde(default)]
    pub withheld_reason: Option<String>,
}

/// The `mcp_proxy.status` payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct McpProxyStatus {
    /// `[mcp_proxy] enabled`.
    pub enabled: bool,
    /// Whether the daemon owns shared upstream processes (vs. per-shim
    /// in-process fallback).
    pub daemon_owned: bool,
    pub upstreams: Vec<McpProxyUpstreamStatus>,
}

/// The `plugins.status` payload.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PluginsStatusReply {
    /// A valid snapshot file was found.
    pub published: bool,
    /// The process that wrote it (`pid`) is still running.
    pub live: bool,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub published_at_ms: Option<i64>,
    #[serde(default)]
    pub rows: Vec<PluginStatusRow>,
}

/// One reconcile action taken by `mcp_proxy.reload`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct McpProxyReloadAction {
    /// `start` | `stop` | `restart` | `refilter`.
    pub kind: String,
    pub upstream: String,
    pub partition_key: String,
}

/// The `mcp_proxy.reload` payload — what reconciling the config did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct McpProxyReloadReport {
    pub actions: Vec<McpProxyReloadAction>,
    /// Whether the advertised tool set changed (⇒ `notifications/tools/
    /// list_changed` was emitted to connected agents).
    pub tools_changed: bool,
}

/// The `worktrees.create` verb payload (THE-57). Creates a worktree, optionally
/// from a tracker issue — deriving the branch from the issue's provider hint and
/// linking the issue to the new worktree — the headless twin of the `D` key's
/// dispatch pipeline, sharing the same branch-derivation rule so the two cannot
/// drift.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorktreeCreateReq {
    /// A path inside the repo to anchor to (any worktree of it). Empty ⇒ the
    /// daemon resolves the repo from its own cwd.
    #[serde(default)]
    pub repo: Option<String>,
    /// Tracker issue id (`"<provider>:<key>"`). When given and `branch` is
    /// empty, the branch derives from the issue's `branch_hint` (naming fallback
    /// otherwise) and the issue is linked to the new worktree.
    #[serde(default)]
    pub issue: Option<String>,
    /// Explicit branch name. Overrides issue-hint derivation when set.
    #[serde(default)]
    pub branch: Option<String>,
    /// Optional `[env.<name>]` selection recorded on the created worktree.
    #[serde(default)]
    pub env_name: Option<String>,
    /// Ref to branch the worktree from. Omitted: the template's `base`, else
    /// the configured or auto-resolved base. Must name an existing commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// A `[[worktree_templates]]` name. The service applies the template's
    /// `base`; its layout, pins, preset, agent and sandbox are session-side
    /// choices the client applies to the new worktree's tab. Unknown: refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
}

/// Assign or clear a worktree's repo-local sidebar folder (`folders.assign`).
/// A name is resolved within the worktree's own repository. Clearing is always
/// explicit (`clear: true`) and never deletes the folder; supplying neither or
/// both of `folder` / `clear` is an invalid argument, so a malformed request can
/// never silently unfile a worktree.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FolderAssignReq {
    /// Absolute path to a Git worktree.
    pub worktree: String,
    /// Folder name to assign. Mutually exclusive with `clear`.
    #[serde(default)]
    pub folder: Option<String>,
    /// `true` to unfile the worktree (the folder itself is kept). Mutually
    /// exclusive with `folder`.
    #[serde(default)]
    pub clear: bool,
}

/// Query for `worktrees.sandbox_profile`: which worktree's pin to read. The
/// path is matched exactly as registered (no canonicalization).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SandboxProfileQuery {
    /// Absolute path of a registered worktree, exactly as registered.
    pub worktree: String,
}

/// Pin or clear a worktree's sandbox profile (`worktrees.sandbox_profile_set`).
/// Clearing is always explicit (`clear: true`), and unknown keys are refused, so
/// a misspelled `profile` can never silently clear a pin. The path is matched
/// exactly as registered (no canonicalization).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SandboxProfileSetReq {
    /// Absolute path of a registered worktree, exactly as registered.
    pub worktree: String,
    /// `standard` or `sealed`. Mutually exclusive with `clear`.
    #[serde(default)]
    pub profile: Option<String>,
    /// `true` to clear the pin (the configured policy applies again). Mutually
    /// exclusive with `profile`.
    #[serde(default)]
    pub clear: bool,
}

impl SandboxProfileSetReq {
    /// Exactly one of `{profile: Some, clear: true}` is valid. `Ok(Some(p))`
    /// pins `p`, `Ok(None)` clears.
    pub fn action(&self) -> ControlResult<Option<&str>> {
        match (self.profile.as_deref(), self.clear) {
            (Some(profile), false) => Ok(Some(profile)),
            (None, true) => Ok(None),
            (Some(_), true) => Err(ControlError::InvalidArgument(
                "worktrees.sandbox_profile_set takes either `profile` or `clear: true`, not both"
                    .into(),
            )),
            (None, false) => Err(ControlError::InvalidArgument(
                "worktrees.sandbox_profile_set needs `profile` (pin) or `clear: true` (clear)"
                    .into(),
            )),
        }
    }
}

/// A worktree's pinned sandbox profile; `profile` is null when nothing is
/// pinned (the configured policy applies).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SandboxProfileReply {
    /// The worktree path the pin belongs to.
    pub worktree: String,
    /// The pinned profile's wire name, or null when inheriting.
    pub profile: Option<String>,
}

/// List configured zones, optionally including one repository's assignment.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ZoneListReq {
    /// Absolute repository/worktree path whose membership should be returned.
    #[serde(default)]
    pub repo: Option<String>,
}

/// Available zone choices and the selected repository's current membership.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ZoneListReply {
    pub zones: Vec<String>,
    pub current: Option<String>,
}

/// The resulting zone membership after an assignment.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ZoneAssignReply {
    pub repo: String,
    pub zone: Option<String>,
}

/// Assign or clear a repository's zone. A possible policy widening is refused
/// unless the normal picker has obtained explicit confirmation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ZoneAssignReq {
    /// Absolute repository/worktree path; resolved to its main worktree.
    pub repo: String,
    /// Zone to assign. Mutually exclusive with `clear`.
    #[serde(default)]
    pub zone: Option<String>,
    /// Explicitly remove the repository's zone assignment.
    #[serde(default)]
    pub clear: bool,
    /// Explicit confirmation for a change that may widen policy.
    #[serde(default)]
    pub confirm_widen: bool,
}

impl ZoneAssignReq {
    /// Validate that assignment or clearing was explicit.
    pub fn action(&self) -> ControlResult<Option<&str>> {
        match (self.zone.as_deref(), self.clear) {
            (Some(zone), false) if !zone.trim().is_empty() => Ok(Some(zone)),
            (None, true) => Ok(None),
            (Some(_), true) => Err(ControlError::InvalidArgument(
                "zones.assign takes either `zone` or `clear: true`, not both".into(),
            )),
            (None, false) => Err(ControlError::InvalidArgument(
                "zones.assign needs `zone` (assign) or `clear: true`".into(),
            )),
            (Some(_), false) => Err(ControlError::InvalidArgument(
                "zones.assign zone name must not be empty".into(),
            )),
        }
    }
}

/// The validated intent of a [`FolderAssignReq`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderAction<'a> {
    Assign(&'a str),
    Clear,
}

impl FolderAssignReq {
    /// Exactly one of `{folder: Some, clear: true}` is valid.
    pub fn action(&self) -> ControlResult<FolderAction<'_>> {
        match (self.folder.as_deref(), self.clear) {
            (Some(name), false) => Ok(FolderAction::Assign(name)),
            (None, true) => Ok(FolderAction::Clear),
            (Some(_), true) => Err(ControlError::InvalidArgument(
                "folders.assign takes either `folder` or `clear: true`, not both".into(),
            )),
            (None, false) => Err(ControlError::InvalidArgument(
                "folders.assign needs `folder` (assign) or `clear: true` (unfile)".into(),
            )),
        }
    }
}

/// A Lead-lease proof presented with a pipeline mutation (THE-208). Optional
/// on the wire; absent means no proof, so a lease-bound row is refused.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DispatchLeadReq {
    pub lease: String,
    pub owner: String,
    /// The generation returned by `thegn dispatch lease acquire`; when present the proof is fenced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_gen: Option<i64>,
}

impl DispatchLeadReq {
    pub fn proof(&self) -> thegn_core::db::LeadProof<'_> {
        match self.lease_gen {
            Some(generation) => thegn_core::db::LeadProof::Fenced {
                name: &self.lease,
                owner: &self.owner,
                generation,
            },
            None => thegn_core::db::LeadProof::Lease {
                name: &self.lease,
                owner: &self.owner,
            },
        }
    }
}

/// The `dispatches.put` verb payload (THE-57): one row appended to the roster.
///
/// The four pipeline fields (v56) are optional and default-absent, so a caller
/// written against the three-string version keeps working unchanged. `put`
/// carries them all: the roster gains columns, not verbs — there is deliberately
/// no `dispatches.update`, because a mutable stage field invites thegn to become
/// the thing that advances it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DispatchPutReq {
    pub issue_id: String,
    pub worktree_path: String,
    pub agent_name: String,
    /// Which `[[pipeline.stages]]` step this row is. Stored and grouped by;
    /// never advanced by thegn.
    #[serde(default)]
    pub stage: Option<String>,
    /// The roster row this one was chunked out of (architect → coder fan-out).
    #[serde(default)]
    pub parent_id: Option<i64>,
    /// The daemon session running this dispatch — the row's identity for
    /// pane-exit attribution when several stages share one worktree.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Path to the handoff artifact committed in the worktree. A pointer, never
    /// the payload.
    #[serde(default)]
    pub artifact_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead: Option<DispatchLeadReq>,
}

/// One newest-first page of the dispatch roster (`dispatches.list`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchPage {
    /// Dispatch rows in newest-first order.
    pub dispatches: Vec<thegn_core::issue::AgentDispatch>,
    /// Whether older rows exist beyond this page.
    #[serde(default)]
    pub truncated: bool,
    /// Pass this row id as `before` to read older rows; set only when truncated.
    #[serde(default)]
    pub next_before: Option<i64>,
}

/// A capability-authenticated worker write. The token is never included in
/// formatted diagnostics.
#[derive(Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DispatchWorkerWriteReq {
    pub text: String,
    pub token: String,
}

impl std::fmt::Debug for DispatchWorkerWriteReq {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DispatchWorkerWriteReq")
            .field("text", &self.text)
            .field("token", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DispatchReportReply {
    pub id: i64,
    pub bytes: usize,
    pub pass_without_gate_evidence: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DispatchNoteReply {
    pub id: i64,
    pub note_id: i64,
    pub created_at_ms: i64,
}

/// Why a control call failed. Adapters map these to transport status codes
/// (HTTP 404/403/409/501/500; gRPC NotFound/PermissionDenied/…).
#[derive(Debug)]
pub enum ControlError {
    NotFound(String),
    InvalidArgument(String),
    /// The caller's token lacks the required scope. Produced by adapters (the
    /// trait impl never sees an under-scoped call).
    NoScope {
        need: Scope,
    },
    Conflict(String),
    FailedPrecondition(String),
    ResourceExhausted(String),
    Unavailable(String),
    Unimplemented(&'static str),
    ActionRouteRefused {
        code: ControlErrorCode,
        action: String,
    },
    Internal(anyhow::Error),
}

impl ControlError {
    /// The stable machine-readable code for this control error.
    pub fn code(&self) -> ControlErrorCode {
        match self {
            Self::NotFound(_) => ControlErrorCode::NotFound,
            // `InvalidArgument` reuses the existing `BadRequest` identifier
            // rather than adding a synonym for the same condition.
            Self::InvalidArgument(_) => ControlErrorCode::BadRequest,
            Self::NoScope { .. } => ControlErrorCode::NoScope,
            Self::Conflict(_) => ControlErrorCode::Conflict,
            Self::FailedPrecondition(_) => ControlErrorCode::FailedPrecondition,
            Self::ResourceExhausted(_) => ControlErrorCode::ResourceExhausted,
            Self::Unavailable(_) => ControlErrorCode::Unavailable,
            Self::Unimplemented(_) => ControlErrorCode::Unimplemented,
            Self::ActionRouteRefused { code, .. } => *code,
            Self::Internal(_) => ControlErrorCode::Internal,
        }
    }
}

/// The refusal text when every search slot is taken. The HTTP boundary matches
/// on it to answer `429 rate_limited` (a typed error variant would change the
/// public `ControlError` enum), so the producer and the matcher share ONE
/// constant instead of two copies of the sentence.
pub const SEARCH_BUSY_MESSAGE: &str = "too many searches are running; retry shortly";

/// The refusal text when every `info.get` slot is taken; answered `429
/// rate_limited` like [`SEARCH_BUSY_MESSAGE`].
pub const INFO_BUSY_MESSAGE: &str = "too many info reports are running; retry shortly";

/// The refusal text when the forge is rate limiting a PR queue call; answered
/// `429 rate_limited` like [`SEARCH_BUSY_MESSAGE`].
pub const FORGE_BUSY_MESSAGE: &str = "the forge is rate limiting requests; retry shortly";

/// Every `Unavailable` text the HTTP boundary answers `429 rate_limited`.
pub const BUSY_MESSAGES: [&str; 3] = [SEARCH_BUSY_MESSAGE, INFO_BUSY_MESSAGE, FORGE_BUSY_MESSAGE];

/// The additive HTTP error envelope. `error` retains the existing human
/// message; `code` is stable for machine-readable branching. Internal errors
/// include an optional request ID for daemon log correlation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ErrorBody {
    pub error: String,
    pub code: ControlErrorCode,
    /// Correlates an internal HTTP error with the daemon log entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// Whether retrying this request can make progress without changing it.
    #[serde(default)]
    pub retryable: bool,
    /// Suggested delay before retrying, when the server can estimate one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
}

impl std::fmt::Display for ControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ControlError::NotFound(what) => write!(f, "not found: {what}"),
            ControlError::InvalidArgument(what) => write!(f, "invalid argument: {what}"),
            ControlError::NoScope { need } => {
                write!(f, "missing required scope: {}", need.as_str())
            }
            ControlError::Conflict(what) => write!(f, "conflict: {what}"),
            ControlError::FailedPrecondition(what) => {
                write!(f, "failed precondition: {what}")
            }
            ControlError::ResourceExhausted(what) => {
                write!(f, "resource exhausted: {what}")
            }
            ControlError::Unavailable(what) => write!(f, "unavailable: {what}"),
            ControlError::Unimplemented(what) => write!(f, "not implemented: {what}"),
            ControlError::ActionRouteRefused { code, action } => {
                write!(f, "action {action} refused: {code}")
            }
            ControlError::Internal(_) => write!(
                f,
                "the daemon could not complete the request; check daemon health with `thegn doctor` and retry"
            ),
        }
    }
}

impl std::error::Error for ControlError {}

impl From<anyhow::Error> for ControlError {
    fn from(e: anyhow::Error) -> Self {
        ControlError::Internal(e)
    }
}

pub type ControlResult<T> = Result<T, ControlError>;

/// Calendar event occurrences and cache-quality metadata.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CalendarEventsReply {
    pub events: Vec<thegn_core::calendar::CalEvent>,
    pub skipped_rows: u32,
    pub incomplete: bool,
}

/// The service trait. One impl (the daemon), many thin adapters.
///
/// Everything here is async-off-the-render-loop by construction: impls run on
/// the daemon's tokio runtime; the compositor only ever consumes results
/// through its mpsc + `TerminalWaker` path.
pub trait ControlApi: Send + Sync + 'static {
    /// Search registered local worktrees with the host's bounded text-search worker.
    fn search_query(&self, _req: SearchQueryReq) -> BoxFuture<'_, ControlResult<SearchQueryReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("search.query is not available")) })
    }

    /// Preview or apply a stale-plan-checked workspace text replacement.
    fn search_replace(
        &self,
        _req: SearchReplaceReq,
    ) -> BoxFuture<'_, ControlResult<SearchReplaceReply>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "search.replace is not available",
            ))
        })
    }

    fn list_sessions(&self) -> BoxFuture<'_, ControlResult<Vec<SessionInfo>>>;

    /// Read the worktree and agent-pane status of one live or recently
    /// finished session. Unknown ids are `NotFound`, as they are for `snapshot`.
    /// The default refuses so implementations that omit this lookup fail closed.
    fn session_facts<'a>(
        &'a self,
        _session: &'a str,
    ) -> BoxFuture<'a, ControlResult<SessionFacts>> {
        Box::pin(async {
            Err(ControlError::FailedPrecondition(
                "session facts unavailable".into(),
            ))
        })
    }

    /// Admit an authenticated attach client to the session's shared layout.
    /// The daemon records the pairing identity; client ids are not identities.
    fn admit_layout<'a>(
        &'a self,
        _ctx: &'a auth::AuthCtx,
        _client_id: &'a str,
        _session: &'a str,
    ) -> BoxFuture<'a, ControlResult<u64>> {
        Box::pin(async { Ok(0) })
    }

    fn release_layout<'a>(
        &'a self,
        _ctx: &'a auth::AuthCtx,
        _client_id: &'a str,
        _session: &'a str,
        _admission_id: u64,
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Read the layout bound to this authenticated session and owner.
    fn shared_layout<'a>(
        &'a self,
        _ctx: &'a auth::AuthCtx,
        _session: &'a str,
    ) -> BoxFuture<'a, ControlResult<LayoutSnapshot>> {
        Box::pin(async { Err(ControlError::Unimplemented("shared layout read")) })
    }

    /// Apply a roster update after validating identity, workspace, owner,
    /// epoch, sequence, and every pane against the daemon's live roster.
    fn apply_shared_layout<'a>(
        &'a self,
        _ctx: &'a auth::AuthCtx,
        _update: LayoutUpdate,
    ) -> BoxFuture<'a, ControlResult<LayoutSnapshot>> {
        Box::pin(async { Err(ControlError::Unimplemented("shared layout write")) })
    }

    /// Read a semantic session model snapshot. Transport-only implementations
    /// fail closed until they own or can project that model.
    fn session_model<'a>(
        &'a self,
        _ctx: &'a auth::AuthCtx,
        _session: &'a str,
    ) -> BoxFuture<'a, ControlResult<SessionModel>> {
        Box::pin(async { Err(ControlError::Unimplemented("session model read")) })
    }

    /// Apply ordered semantic layout operations. Implementations must enforce
    /// the authenticated binding owner and epoch before accepting a request.
    fn apply_layout<'a>(
        &'a self,
        _ctx: &'a auth::AuthCtx,
        _request: ApplyLayoutRequest,
    ) -> BoxFuture<'a, ControlResult<LayoutApplyReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("semantic layout write")) })
    }

    fn search_sessions<'a>(
        &'a self,
        _query: &'a str,
        _worktree: Option<&'a str>,
        _regex: bool,
    ) -> BoxFuture<'a, ControlResult<SessionSearchReply>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "session search is not available",
            ))
        })
    }

    /// Search only recent closed-session tails held by the active daemon
    /// profile. A worktree filter is confined to that profile's registry.
    fn search_tombstones<'a>(
        &'a self,
        _query: &'a str,
        _worktree: Option<&'a str>,
        _regex: bool,
    ) -> BoxFuture<'a, ControlResult<TombstoneSearchReply>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "closed-session search is not available",
            ))
        })
    }

    /// Resolve a match only while its exact tombstone remains retained in the
    /// active daemon profile.
    fn tombstone_replay_tail(
        &self,
        _locator: TombstoneMatchLocator,
    ) -> BoxFuture<'_, ControlResult<TombstoneReplayTail>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "closed-session replay is not available",
            ))
        })
    }

    /// Read-only provider fleet report (`fleet.list`). The payload is the
    /// existing CLI JSON report so the control surface cannot drift models.
    fn fleet_list(&self) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "fleet listing is not available",
            ))
        })
    }

    /// Read-only remote sandbox health of one worktree (`env.status`): the
    /// existing `thegn env status --json` report, so the control surface cannot
    /// drift from the CLI model.
    fn env_status<'a>(
        &'a self,
        _worktree: &'a str,
    ) -> BoxFuture<'a, ControlResult<serde_json::Value>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "remote sandbox health is not available",
            ))
        })
    }

    /// List the host action palette with its audited dispatch route.
    fn list_actions(&self) -> BoxFuture<'_, ControlResult<ActionsListReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("actions.list is not available")) })
    }

    /// Invoke a native action after the adapter has enforced its effective scope.
    fn invoke_action(
        &self,
        _req: ActionInvokeReq,
    ) -> BoxFuture<'_, ControlResult<ActionInvokeReply>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "actions.invoke is not available",
            ))
        })
    }

    /// Configured launch-menu rows (`launch.catalog`).
    fn launch_catalog(&self) -> BoxFuture<'_, ControlResult<LaunchCatalogReply>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "launch catalog is not available",
            ))
        })
    }

    /// Launch a daemon-configured launch-menu row by opaque id (`launch.open`).
    fn launch_open(&self, _req: LaunchOpenReq) -> BoxFuture<'_, ControlResult<LaunchOpenReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("launch open is not available")) })
    }

    /// Worktrees registered with thegn (`worktrees.list`). Defaulted like the
    /// calendar verbs so transport-only impls and test fakes need no wiring.
    fn list_worktrees(&self) -> BoxFuture<'_, ControlResult<Vec<WorktreeInfo>>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "worktree listing is not available",
            ))
        })
    }

    /// Embedded and configured skill metadata (`skills.list`). Read-only and
    /// path-free; seeding remains a local CLI operation.
    fn list_skills(&self) -> BoxFuture<'_, ControlResult<SkillsList>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "skill listing is not available",
            ))
        })
    }

    /// Open a fresh session (a PTY running `spec.argv`).
    fn open(&self, spec: OpenSpec) -> BoxFuture<'_, ControlResult<SessionInfo>>;

    /// Open a session for a Lead-confined caller ([`thegn_core::lead_confine`]).
    /// The transport has already checked the request's shape (a configured
    /// agent by name, no argv/env); the impl must also refuse a worktree that
    /// is not registered and a launch that does not resolve to a contained
    /// sandbox backend ([`thegn_core::lead_confine::check_resolved_open`]),
    /// auditing the refusal. The default refuses: an impl that cannot prove
    /// both launches nothing for the Lead.
    fn open_confined(
        &self,
        _spec: OpenSpec,
        _caller: LeadCaller,
    ) -> BoxFuture<'_, ControlResult<SessionInfo>> {
        Box::pin(async {
            Err(ControlError::FailedPrecondition(format!(
                "{}this daemon cannot verify a Lead worker's sandbox",
                thegn_core::lead_confine::REFUSAL_PREFIX
            )))
        })
    }

    /// Fork a live daemon or recorded harness session. The default keeps
    /// transport-only adapters honest until they implement the spawn owner.
    fn fork(&self, _spec: ForkSpec) -> BoxFuture<'_, ControlResult<SessionInfo>> {
        Box::pin(async { Err(ControlError::Unimplemented("session fork is not available")) })
    }

    /// Warm-attach: registers `client_id` as a subscriber and returns the
    /// current screen snapshot + live stream. An `Interactive` attach cancels
    /// any relay lease; an `Observer` never touches it. `history` selects
    /// whether the snapshot carries the scrollback history tail — the first
    /// attach of a fresh client emulator wants it, a reconnect re-feeding an
    /// emulator that already holds the history must pass `false` or the tail
    /// duplicates in the client's scrollback.
    fn attach<'a>(
        &'a self,
        client_id: &'a str,
        session: &'a str,
        kind: AttachKind,
        rows: u16,
        cols: u16,
        history: bool,
    ) -> BoxFuture<'a, ControlResult<AttachReply>>;

    /// Detach without killing the PTY; the last client out opens a relay lease.
    /// Explicit `sessions.detach` calls use this: it removes whatever
    /// subscription `client_id` currently holds.
    fn detach<'a>(
        &'a self,
        client_id: &'a str,
        session: &'a str,
    ) -> BoxFuture<'a, ControlResult<()>>;

    /// Detach this exact attachment if it is still current for `client_id`.
    fn detach_attachment<'a>(
        &'a self,
        client_id: &'a str,
        session: &'a str,
        attachment_id: u64,
    ) -> BoxFuture<'a, ControlResult<()>>;

    /// [`Self::detach_attachment`] for `principal`'s own subscription only.
    /// Every attach transport closes with this, naming the principal it
    /// attached as: a client id is chosen by the client, so it is never a
    /// capability, and the server-held attachment id alone must not reach a
    /// subscription another principal owns. Adapters without principals
    /// inherit the unscoped detach.
    fn detach_attachment_as<'a>(
        &'a self,
        _principal: &'a str,
        client_id: &'a str,
        session: &'a str,
        attachment_id: u64,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.detach_attachment(client_id, session, attachment_id)
    }
    /// Connection-owned detach: remove `client_id`'s subscription only if it is
    /// still the one identified by `subscription` (from
    /// [`AttachReply::subscription`]). A transport calls this when its attach
    /// connection closes, so an old socket closing after the same client
    /// reattached leaves the replacement attached. With `None` it is
    /// [`Self::detach`]; adapters without per-attach identity inherit that.
    fn detach_subscription<'a>(
        &'a self,
        client_id: &'a str,
        session: &'a str,
        _subscription: Option<u64>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.detach(client_id, session)
    }

    /// [`Self::attach`] on behalf of `principal` (see [`LOCAL_PRINCIPAL`]).
    /// Subscriptions are keyed on `(principal, client_id)`: an attach replaces
    /// only its own principal's subscription of that id, so one caller can
    /// never evict another's by guessing its client id. Transports call this
    /// with [`auth::AuthCtx::principal`]. The default ignores the principal,
    /// which is correct only for an implementation with no per-client state
    /// (test fakes); the daemon overrides it.
    #[allow(clippy::too_many_arguments)]
    fn attach_as<'a>(
        &'a self,
        _principal: &'a str,
        client_id: &'a str,
        session: &'a str,
        kind: AttachKind,
        rows: u16,
        cols: u16,
        history: bool,
    ) -> BoxFuture<'a, ControlResult<AttachReply>> {
        self.attach(client_id, session, kind, rows, cols, history)
    }

    /// [`Self::detach`] for `principal`'s own subscription only.
    fn detach_as<'a>(
        &'a self,
        _principal: &'a str,
        client_id: &'a str,
        session: &'a str,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.detach(client_id, session)
    }

    /// [`Self::detach_subscription`] for `principal`'s own subscription only.
    fn detach_subscription_as<'a>(
        &'a self,
        _principal: &'a str,
        client_id: &'a str,
        session: &'a str,
        subscription: Option<u64>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.detach_subscription(client_id, session, subscription)
    }

    /// Admission control for remote attach streams, shared by every listener
    /// of this service. `None` (the default) means no bound.
    fn attach_admission(&self) -> Option<&stream_guard::AttachAdmission> {
        None
    }

    /// Independent admission pool for events, views and SSE feeds.
    fn feed_admission(&self) -> Option<&stream_guard::FeedAdmission> {
        None
    }

    /// Send `text` to the session as ONE paste: bracketed and sanitised
    /// according to the session's current bracketed-paste mode, so a thin
    /// client does not reimplement it. [`Self::send_input`] stays raw
    /// keystrokes by design. Refuses text over [`MAX_PASTE_BYTES`].
    fn paste<'a>(&'a self, _session: &'a str, _text: String) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async { Err(ControlError::Unimplemented("paste is not available")) })
    }

    fn send_input<'a>(
        &'a self,
        session: &'a str,
        bytes: Vec<u8>,
    ) -> BoxFuture<'a, ControlResult<()>>;

    /// Validate a Lead's ownership of a session without writing input.
    /// Cached HTTP replays use this to preserve listener confinement while
    /// still returning the original response without dispatching again.
    /// Implementations must audit both authorized and refused checks. The
    /// default refuses so an API without Lead ownership tracking fails closed.
    fn lead_input_precheck<'a>(
        &'a self,
        session: &'a str,
        _caller: LeadCaller,
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            Err(ControlError::FailedPrecondition(format!(
                "{}this daemon does not record who opened {session}",
                thegn_core::lead_confine::REFUSAL_PREFIX
            )))
        })
    }

    /// `sessions.input` for a Lead-confined caller ([`thegn_core::lead_confine`]).
    /// The transport has already checked the bytes are plain text and Enter
    /// ([`thegn_core::lead_input::check`]); the impl must also prove, before
    /// writing a byte, that `session` is a live session a Lead opened (and
    /// still the same session), auditing both outcomes with the caller's label
    /// and the session id, never the text. The default refuses: an impl that
    /// does not record who opened a session types nothing for the Lead.
    fn send_input_confined<'a>(
        &'a self,
        session: &'a str,
        _bytes: Vec<u8>,
        _caller: LeadCaller,
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            Err(ControlError::FailedPrecondition(format!(
                "{}this daemon does not record who opened {session}",
                thegn_core::lead_confine::REFUSAL_PREFIX
            )))
        })
    }

    /// Keystrokes the user typed into the pane (the attach socket's input),
    /// as opposed to a message a supervisor injects through
    /// [`ControlApi::send_input`]. The default is plain input; the daemon
    /// overrides it to record the user's unfinished draft.
    fn send_typed_input<'a>(
        &'a self,
        session: &'a str,
        bytes: Vec<u8>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.send_input(session, bytes)
    }

    /// Send sequenced attach input. Implementations with a session actor keep
    /// the high-water mark per `(principal, client_id, session)` and return
    /// the last applied sequence; simple adapters retain the legacy behavior.
    fn send_input_sequenced<'a>(
        &'a self,
        _principal: &'a str,
        _client_id: &'a str,
        session: &'a str,
        seq: u64,
        bytes: Vec<u8>,
    ) -> BoxFuture<'a, ControlResult<u64>> {
        Box::pin(async move {
            self.send_input(session, bytes).await?;
            Ok(seq)
        })
    }

    fn resize<'a>(
        &'a self,
        session: &'a str,
        rows: u16,
        cols: u16,
    ) -> BoxFuture<'a, ControlResult<()>>;

    /// One-shot screen snapshot ([`EventFrame::PaneSnapshot`]) without attaching.
    fn snapshot<'a>(&'a self, session: &'a str) -> BoxFuture<'a, ControlResult<EventFrame>>;

    /// Kill the session's PTY and drop it from the registry.
    fn kill<'a>(&'a self, session: &'a str) -> BoxFuture<'a, ControlResult<()>>;

    /// Open/focus a worktree in the owning instance (the `thegn open` verb).
    fn open_worktree<'a>(
        &'a self,
        repo: &'a str,
        branch: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<()>>;

    /// Queue a validated editor target for the owning compositor. The daemon
    /// acknowledges the mailbox write only; it never resolves or launches an
    /// editor itself.
    fn open_editor(
        &self,
        _target: thegn_core::editor::EditorTarget,
    ) -> BoxFuture<'_, ControlResult<()>> {
        Box::pin(async { Err(ControlError::Unimplemented("open_editor")) })
    }

    /// Perform one bounded, credential-free HTTP GET for `preview.fetch`.
    fn preview_fetch(
        &self,
        _req: PreviewFetchRequest,
    ) -> BoxFuture<'_, ControlResult<PreviewFetchReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("preview_fetch")) })
    }

    /// Block until `session` reaches `cond` (or `timeout_ms` elapses). The
    /// default answers `Unimplemented`; the daemon overrides it to implement the
    /// `Exited` condition off its event feed (no polling). Activity-derived
    /// conditions light up when the per-pane state feed lands.
    fn wait<'a>(
        &'a self,
        _session: &'a str,
        _cond: WaitCondition,
        _timeout_ms: Option<i64>,
    ) -> BoxFuture<'a, ControlResult<WaitOutcome>> {
        Box::pin(async { Err(ControlError::Unimplemented("wait")) })
    }

    /// Split `session`: create a sibling pane running `spec`. The default opens
    /// a sibling *session* (the daemon registry is flat), which the compositor
    /// places beside the target when it observes the new session; full in-layout
    /// placement over the API lands with server-side layout. `dir` is recorded
    /// for that future placement.
    ///
    /// The target must be a live session (`NotFound` otherwise, and nothing is
    /// opened); the sibling inherits its worktree, and its cwd and geometry
    /// where `spec` leaves them unset ([`split_spec`]). Every transport gets
    /// this, not only the ones that resolve the target themselves.
    fn split<'a>(
        &'a self,
        session: &'a str,
        _dir: SplitDir,
        spec: OpenSpec,
    ) -> BoxFuture<'a, ControlResult<SessionInfo>> {
        Box::pin(async move {
            let target = self
                .list_sessions()
                .await?
                .into_iter()
                .find(|info| info.id == session && info.exited_at_ms.is_none())
                .ok_or_else(|| ControlError::NotFound(format!("session {session}")))?;
            self.open(split_spec(spec, target)).await
        })
    }

    /// Start/stop/query a daemon-side asciicast recording of `session`. The
    /// default answers `Unimplemented`; the daemon owns the recorder in the
    /// session actor so recording continues while every client is detached. The
    /// returned [`RecordStatus`] carries the file path and byte count — never
    /// the recorded contents.
    fn record_session<'a>(
        &'a self,
        _session: &'a str,
        _spec: RecordSpec,
    ) -> BoxFuture<'a, ControlResult<RecordStatus>> {
        Box::pin(async { Err(ControlError::Unimplemented("record_session")) })
    }

    // Git verbs (the mobile stage/commit contract) — impls route through the
    // GitBackend seam on spawn_blocking; git stays the source of truth.
    fn git_status<'a>(
        &'a self,
        worktree: &'a str,
    ) -> BoxFuture<'a, ControlResult<Vec<GitFileStatus>>>;

    fn git_stage<'a>(
        &'a self,
        worktree: &'a str,
        paths: &'a [String],
    ) -> BoxFuture<'a, ControlResult<()>>;

    /// Returns the new commit id.
    fn git_commit<'a>(
        &'a self,
        worktree: &'a str,
        message: &'a str,
    ) -> BoxFuture<'a, ControlResult<String>>;

    /// [`Self::git_commit`] that refuses (`failed_precondition`, nothing
    /// committed) unless the staged index is exactly the tree
    /// `expected_index_tree` names, as `panel:<wt>:git` reported it
    /// (`GitStatusView::index_tree`). `None` is plain [`Self::git_commit`]. An
    /// implementation that cannot check the index must refuse a guarded commit
    /// rather than commit unguarded, which is what the default does.
    fn git_commit_guarded<'a>(
        &'a self,
        worktree: &'a str,
        message: &'a str,
        expected_index_tree: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<String>> {
        match expected_index_tree {
            None => self.git_commit(worktree, message),
            Some(_) => Box::pin(async {
                Err(ControlError::Unimplemented(
                    "git_commit_expected_index_tree",
                ))
            }),
        }
    }

    // Merge-queue verbs — add the worktree's branch / clear / list the queue for
    // the worktree's repo. Impls reuse the host `merge_ops` primitive so behavior
    // matches the CLI and MCP surfaces.
    /// Add the worktree's current branch; returns a status message.
    fn merge_add<'a>(&'a self, worktree: &'a str) -> BoxFuture<'a, ControlResult<String>>;

    /// Clear the queue for the worktree's repo; returns the number removed.
    fn merge_clear<'a>(&'a self, worktree: &'a str) -> BoxFuture<'a, ControlResult<usize>>;

    /// The queue rows for the worktree's repo.
    fn merge_list<'a>(
        &'a self,
        worktree: &'a str,
    ) -> BoxFuture<'a, ControlResult<Vec<thegn_core::db::MergeQueueRow>>>;

    // --- calendar -----------------------------------------------------------
    // Read-only calendar surfaces expose the merged calendar and resolved clocks.
    //
    // Defaulted to `Unsupported` so transport-only impls and test fakes need no
    // wiring, following the `publish_pairing` precedent.

    /// The merged, recurrence-expanded calendar over `[from, to]` (inclusive
    /// ISO dates), plus cache-quality metadata. `skipped_rows` counts rows
    /// that could not be decoded or expanded; `incomplete` is true when that
    /// count is nonzero.
    fn calendar_events<'a>(
        &'a self,
        _from: &'a str,
        _to: &'a str,
    ) -> BoxFuture<'a, ControlResult<CalendarEventsReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("calendar is not configured")) })
    }

    /// The resolved world clocks, evaluated now.
    ///
    /// Returns an array of objects with `label`, `zone`, ISO-like `local`,
    /// popup-rendered `time`, `format` (`"h12"`, `"h24"`, or the custom
    /// strftime string), `show_date`, and timezone metadata including
    /// `utc_offset_secs`, `is_dst`, `abbrev`, `delta_from_home_mins`,
    /// `day_delta` (the signed integer difference between the row's and
    /// home's local dates at the same instant, in `-2..=2`), and `is_home`.
    fn calendar_clocks(&self) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(async { Err(ControlError::Unimplemented("calendar is not configured")) })
    }

    /// Cached PR status, one row per worktree with a `pr_cache` entry (the
    /// `pr.status` verb). A cache read — the forge is the source of truth;
    /// each row's `fetched_at` carries its staleness.
    fn pr_status(&self) -> BoxFuture<'_, ControlResult<Vec<PrStatusRow>>>;

    /// The TUI's persisted PR queue for one repository, joined with cached PR
    /// status for title, author and check counts. Disabled queues are empty
    /// with `configured: false`.
    fn pr_queue_list<'a>(
        &'a self,
        _repo: &'a str,
    ) -> BoxFuture<'a, ControlResult<PrQueueListReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("pr_queue.list is not enabled")) })
    }

    /// Queue a pull request on a registered worktree's repository
    /// (`pr_queue.add`). Asks the forge for the pull request, so it runs off
    /// the request task and is bounded by the forge adapter's own timeouts.
    fn pr_queue_add(&self, _req: PrQueueAddReq) -> BoxFuture<'_, ControlResult<PrQueueAddReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("pr_queue.add is not enabled")) })
    }

    /// Start one refresh pass over a repository's PR queue
    /// (`pr_queue.refresh`). Returns once the pass is started (or joined); the
    /// pass's result is the queue, read with `pr_queue.list`.
    fn pr_queue_refresh(
        &self,
        _req: PrQueueRefreshReq,
    ) -> BoxFuture<'_, ControlResult<PrQueueRefreshReply>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "pr_queue.refresh is not enabled",
            ))
        })
    }

    /// Start an ingress share the service supervises (`shares.start`).
    fn shares_start(&self, _req: ShareStartReq) -> BoxFuture<'_, ControlResult<ShareStartReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("shares.start is not enabled")) })
    }

    /// Stop service-supervised shares on a worktree (`shares.stop`).
    fn shares_stop(&self, _req: ShareStopReq) -> BoxFuture<'_, ControlResult<ShareStopReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("shares.stop is not enabled")) })
    }

    /// Forward a sandbox port to a host port from the service (`forwards.add`).
    fn forwards_add(&self, _req: ForwardAddReq) -> BoxFuture<'_, ControlResult<ForwardAddReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("forwards.add is not enabled")) })
    }

    /// Remove a service-supervised port forward (`forwards.remove`).
    fn forwards_remove(
        &self,
        _req: ForwardRemoveReq,
    ) -> BoxFuture<'_, ControlResult<ForwardRemoveReply>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "forwards.remove is not enabled",
            ))
        })
    }

    /// The Info report for a registered workspace or worktree (`info.get`).
    /// `full` is the caller's entitlement, decided by the transport from the
    /// authenticated caller (the local admin, or a pairing holding `admin`):
    /// when `false` the implementation returns the redacted subset and names
    /// what it withheld in [`InfoReply::redacted`].
    fn info_get(&self, _query: InfoQuery, _full: bool) -> BoxFuture<'_, ControlResult<InfoReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("info.get is not enabled")) })
    }

    /// Read the fresh placement dry-run and last recorded trace for one worktree.
    fn placement_inspect(
        &self,
        _query: PlacementInspectQuery,
    ) -> BoxFuture<'_, ControlResult<PlacementInspectReply>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "placement.inspect is not enabled",
            ))
        })
    }

    /// Cached CI run history, filled from the provider only on a cache miss.
    fn ci_runs<'a>(
        &'a self,
        _worktree: &'a str,
        _limit: usize,
    ) -> BoxFuture<'a, ControlResult<CiRunsReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("CI runs are not available")) })
    }

    /// One bounded CI job-log entry, filled from the provider only on a cache
    /// miss. `tail_lines` may narrow an already cached entry.
    fn ci_logs<'a>(
        &'a self,
        _worktree: &'a str,
        _run_id: &'a str,
        _job_id: &'a str,
        _tail_lines: Option<usize>,
    ) -> BoxFuture<'a, ControlResult<CiLogsReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("CI logs are not available")) })
    }

    /// Re-run a cached CI run using the configured provider (`ci.rerun`).
    fn ci_rerun(&self, _req: CiRerunReq) -> BoxFuture<'_, ControlResult<CiRerunReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("CI rerun is not available")) })
    }

    /// Cancel an in-flight CI run using the configured provider (`ci.cancel`).
    fn ci_cancel(&self, _req: CiCancelReq) -> BoxFuture<'_, ControlResult<CiCancelReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("CI cancel is not available")) })
    }

    /// Trigger a workflow with validated provider inputs (`ci.trigger`).
    fn ci_trigger(&self, _req: CiTriggerReq) -> BoxFuture<'_, ControlResult<CiTriggerReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("CI trigger is not available")) })
    }

    /// Push a notification into the tray (the `notify.push` verb). Returns
    /// the stored notification's row id.
    fn notify_push(&self, note: PushedNote) -> BoxFuture<'_, ControlResult<i64>>;

    fn automations_list(&self) -> BoxFuture<'_, ControlResult<Vec<AutomationRuleInfo>>> {
        Box::pin(async { Err(ControlError::Unimplemented("automations.list")) })
    }

    fn automations_test(
        &self,
        _request: AutomationTestRequest,
    ) -> BoxFuture<'_, ControlResult<AutomationTestReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("automations.test")) })
    }

    fn tools_run(&self, _request: ToolRunRequest) -> BoxFuture<'_, ControlResult<SessionInfo>> {
        Box::pin(async { Err(ControlError::Unimplemented("tools.run")) })
    }

    // --- Lead tool surface (THE-2172) ---
    // JSON in, JSON out: each verb's typed DTOs live in its owning thegn-core
    // module, so the trait, the routes and MCP stay independent of behaviour.
    // Defaulted to `Unimplemented`; the daemon overrides each.

    /// The cross-workspace Lead overview (`overview.get`).
    fn overview_get(
        &self,
        _req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(async { Err(ControlError::Unimplemented("overview.get")) })
    }

    /// Headless producer arming, leases and per-account inbox state
    /// (`producers.status`, b163). The reply is a
    /// `thegn_core::producer_status::ProducersStatusReply`.
    fn producers_status(
        &self,
        _req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(async { Err(ControlError::Unimplemented("producers.status")) })
    }

    /// Filtered notification listing (`notifications.list`).
    fn notifications_list(
        &self,
        _req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(async { Err(ControlError::Unimplemented("notifications.list")) })
    }

    /// Acknowledge notifications (`notifications.ack`).
    fn notifications_ack(
        &self,
        _req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(async { Err(ControlError::Unimplemented("notifications.ack")) })
    }

    /// Create or replace a Lead-authored automation rule (`automations.put`).
    fn automations_put(
        &self,
        _req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(async { Err(ControlError::Unimplemented("automations.put")) })
    }

    /// Remove a Lead-authored automation rule (`automations.rm`).
    fn automations_rm(
        &self,
        _req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(async { Err(ControlError::Unimplemented("automations.rm")) })
    }

    /// Enable or disable a Lead-authored automation rule (`automations.enable`).
    fn automations_enable(
        &self,
        _req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(async { Err(ControlError::Unimplemented("automations.enable")) })
    }

    /// Recent audited automation runs (`automations.runs`).
    fn automations_runs(
        &self,
        _req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(async { Err(ControlError::Unimplemented("automations.runs")) })
    }

    /// Approval history and pending requests (`approvals.list`).
    fn approvals_list(
        &self,
        _req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(async { Err(ControlError::Unimplemented("approvals.list")) })
    }

    /// Ask a human to approve a pipeline stage (`approvals.request`).
    fn approvals_request(
        &self,
        _req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(async { Err(ControlError::Unimplemented("approvals.request")) })
    }

    /// Grant or deny a pending approval (`approvals.resolve`, Admin).
    fn approvals_resolve(
        &self,
        _req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(async { Err(ControlError::Unimplemented("approvals.resolve")) })
    }

    /// Answer one pending approval from a paired device. The approver comes
    /// from the authenticated endpoint identity, never from the request body.
    fn approvals_answer(
        &self,
        _req: serde_json::Value,
        _approver: String,
        _allowed_worktrees: Vec<String>,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(async { Err(ControlError::Unimplemented("approvals.answer")) })
    }

    /// Start the merge-queue drain for a worktree's repo (`merge.drain`).
    fn merge_drain(
        &self,
        _req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(async { Err(ControlError::Unimplemented("merge.drain")) })
    }

    /// Pause every automation rule (`automations.pause`, THE-2197); replies
    /// `{paused: true}`.
    fn automations_pause(
        &self,
        _req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(async { Err(ControlError::Unimplemented("automations.pause")) })
    }

    /// Resume paused automations (`automations.resume`, Admin, THE-2197);
    /// replies `{paused: false}`.
    fn automations_resume(
        &self,
        _req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(async { Err(ControlError::Unimplemented("automations.resume")) })
    }

    // --- b155 Lead spine ------------------------------------------------------

    /// Answer an approval with a single-use push nonce (`approvals.redeem`,
    /// Write; HTTP + CLI; refused for the Lead). Body `{nonce, decision}`.
    fn approvals_redeem(
        &self,
        _req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(async { Err(ControlError::Unimplemented("approvals.redeem")) })
    }

    /// Kill automation-started and Lead-opened sessions (`automations.halt`,
    /// Admin). Body `{keep_sessions}`.
    fn automations_halt(
        &self,
        _req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(async { Err(ControlError::Unimplemented("automations.halt")) })
    }

    /// Resolve an MCP proxy profile's server env (`mcp_proxy.profile_env`,
    /// Read). Body `{profile}`. The daemon answers only the Lead token for its
    /// own `[lead] mcp_profile`, or an admin caller.
    fn mcp_proxy_profile_env(
        &self,
        _req: serde_json::Value,
        _caller: ProfileEnvCaller,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(async { Err(ControlError::Unimplemented("mcp_proxy.profile_env")) })
    }

    // --- agent-only cloud workers (THE-2878) ---------------------------------
    /// Every `workers.*` verb, JSON in and JSON out (the wire shapes live in
    /// `thegn_core::worker_api`). `caller` is the Lead behind a Lead-confined
    /// request: the daemon records it as the owner on `workers.spawn` and
    /// refuses `send`/`interrupt`/`cancel` on a worker it did not spawn. The
    /// default answers `Unimplemented` so transport-only impls need no wiring.
    fn workers_call(
        &self,
        verb: thegn_core::control::Verb,
        _req: serde_json::Value,
        _caller: Option<LeadCaller>,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(async move {
            Err(ControlError::Unimplemented(
                thegn_core::capability::for_verb(verb).map_or("workers", |c| c.id.as_str()),
            ))
        })
    }

    // --- agent orchestration (THE-57) ---------------------------------------
    // The supervisor's hands. Defaulted to `Unimplemented` so transport-only
    // impls and test fakes need no wiring (the calendar precedent); the daemon
    // overrides each. The issue verbs route through `IssueRouter` (the same
    // provider seam the panel uses); the dispatch verbs and `worktree_create`
    // are local DB / git, like the merge verbs.

    /// List tracker issues matching `filter` (`issues.list`); `complete` is false when any account
    /// was partial or failed.
    fn issues_list<'a>(
        &'a self,
        _filter: &'a thegn_core::issue::IssueFilter,
        _repo: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<IssueListing>> {
        Box::pin(async { Err(ControlError::Unimplemented("no issue tracker configured")) })
    }

    /// Read one issue with its detail and comments (`issues.get`). `account`
    /// names the configured tracker account that owns the issue; it routes by
    /// exact provider + account instead of by id prefix.
    fn issues_get<'a>(
        &'a self,
        _id: &'a str,
        _repo: Option<&'a str>,
        _account: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<thegn_core::issue::IssueDetail>> {
        Box::pin(async { Err(ControlError::Unimplemented("no issue tracker configured")) })
    }

    /// Create one issue through the repo-bound tracker account (`issues.create`).
    fn issues_create<'a>(
        &'a self,
        _draft: &'a thegn_core::issue::IssueDraft,
        _repo: Option<&'a str>,
        _account: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<thegn_core::issue::Issue>> {
        Box::pin(async { Err(ControlError::Unimplemented("no issue tracker configured")) })
    }

    /// [`Self::issues_create`] for a Lead-confined caller; fails closed by default.
    fn issues_create_confined<'a>(
        &'a self,
        _draft: &'a thegn_core::issue::IssueDraft,
        _repo: Option<&'a str>,
        _account: Option<&'a str>,
        _caller: LeadCaller,
    ) -> BoxFuture<'a, ControlResult<thegn_core::issue::Issue>> {
        Box::pin(async { Err(ControlError::Unimplemented("issues.create (Lead-confined)")) })
    }

    /// Patch an issue (`issues.update`); returns the updated issue. `account`
    /// names the configured tracker account that owns the issue; it routes by
    /// exact provider + account instead of by id prefix.
    fn issues_update<'a>(
        &'a self,
        _id: &'a str,
        _patch: &'a thegn_core::issue::IssuePatch,
        _repo: Option<&'a str>,
        _account: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<thegn_core::issue::Issue>> {
        Box::pin(async { Err(ControlError::Unimplemented("no issue tracker configured")) })
    }

    /// [`Self::issues_update`] for a Lead-confined caller (6d): the daemon
    /// needs a live owner approval bound to this call's digest first.
    /// Fails closed by default.
    fn issues_update_confined<'a>(
        &'a self,
        _id: &'a str,
        _patch: &'a thegn_core::issue::IssuePatch,
        _repo: Option<&'a str>,
        _account: Option<&'a str>,
        _caller: LeadCaller,
    ) -> BoxFuture<'a, ControlResult<thegn_core::issue::Issue>> {
        Box::pin(async { Err(ControlError::Unimplemented("issues.update (Lead-confined)")) })
    }

    /// [`Self::issues_comment`] for a Lead-confined caller (6d). Fails
    /// closed by default.
    fn issues_comment_confined<'a>(
        &'a self,
        _id: &'a str,
        _body: &'a str,
        _repo: Option<&'a str>,
        _account: Option<&'a str>,
        _caller: LeadCaller,
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "issues.comment (Lead-confined)",
            ))
        })
    }

    /// Post a comment on an issue (`issues.comment`). `account` names the
    /// configured tracker account that owns the issue; it routes by exact
    /// provider + account instead of by id prefix.
    fn issues_comment<'a>(
        &'a self,
        _id: &'a str,
        _body: &'a str,
        _repo: Option<&'a str>,
        _account: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async { Err(ControlError::Unimplemented("no issue tracker configured")) })
    }

    /// One newest-first keyset page of the agent-dispatch roster (`dispatches.list`).
    fn dispatches_list(
        &self,
        _before: Option<i64>,
        _limit: usize,
    ) -> BoxFuture<'_, ControlResult<DispatchPage>> {
        Box::pin(async { Err(ControlError::Unimplemented("dispatch roster unavailable")) })
    }

    /// Record a new dispatch (`dispatches.put`); returns the stored row.
    fn dispatch_put(
        &self,
        _req: DispatchPutReq,
    ) -> BoxFuture<'_, ControlResult<thegn_core::issue::AgentDispatch>> {
        Box::pin(async { Err(ControlError::Unimplemented("dispatch roster unavailable")) })
    }

    /// [`Self::dispatch_put`] for a Lead-confined caller (b155): the daemon
    /// refuses it while automations are paused. Fails closed by default, so
    /// an impl that cannot apply the pause check refuses the Lead.
    fn dispatch_put_confined(
        &self,
        _req: DispatchPutReq,
        _caller: LeadCaller,
    ) -> BoxFuture<'_, ControlResult<thegn_core::issue::AgentDispatch>> {
        Box::pin(async {
            Err(ControlError::FailedPrecondition(format!(
                "{}this daemon cannot apply the Lead pause check",
                thegn_core::lead_confine::REFUSAL_PREFIX
            )))
        })
    }

    /// Advance a dispatch's status (`dispatches.set_status`).
    fn dispatch_set_status(
        &self,
        _id: i64,
        _status: thegn_core::issue::AgentDispatchStatus,
    ) -> BoxFuture<'_, ControlResult<()>> {
        Box::pin(async { Err(ControlError::Unimplemented("dispatch roster unavailable")) })
    }

    /// Advance a dispatch's status with an explicit Lead-lease proof.
    fn dispatch_set_status_led(
        &self,
        _id: i64,
        _status: thegn_core::issue::AgentDispatchStatus,
        _lead: DispatchLeadReq,
    ) -> BoxFuture<'_, ControlResult<()>> {
        Box::pin(async { Err(ControlError::Unimplemented("dispatch roster unavailable")) })
    }

    fn dispatch_report(
        &self,
        _id: i64,
        _req: DispatchWorkerWriteReq,
    ) -> BoxFuture<'_, ControlResult<DispatchReportReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("dispatch roster unavailable")) })
    }

    fn dispatch_note(
        &self,
        _id: i64,
        _req: DispatchWorkerWriteReq,
    ) -> BoxFuture<'_, ControlResult<DispatchNoteReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("dispatch roster unavailable")) })
    }

    /// Create a worktree, optionally from an issue (`worktrees.create`).
    fn worktree_create(
        &self,
        _req: WorktreeCreateReq,
    ) -> BoxFuture<'_, ControlResult<WorktreeInfo>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "worktree creation is not available",
            ))
        })
    }

    /// Assign or clear a worktree's sidebar folder (`folders.assign`).
    fn folder_assign(&self, _req: FolderAssignReq) -> BoxFuture<'_, ControlResult<()>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "worktree folder assignment is not available",
            ))
        })
    }

    /// Read a worktree's pinned sandbox profile (`worktrees.sandbox_profile`).
    fn worktree_sandbox_profile(
        &self,
        _query: SandboxProfileQuery,
    ) -> BoxFuture<'_, ControlResult<SandboxProfileReply>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "worktree sandbox profile is not available",
            ))
        })
    }

    /// Pin or clear a worktree's sandbox profile
    /// (`worktrees.sandbox_profile_set`).
    fn set_worktree_sandbox_profile(
        &self,
        _req: SandboxProfileSetReq,
    ) -> BoxFuture<'_, ControlResult<SandboxProfileReply>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "worktree sandbox profile pinning is not available",
            ))
        })
    }

    /// List configured zones and optionally the selected repository's current
    /// assignment (`zones.list`).
    fn zone_list(&self, _req: ZoneListReq) -> BoxFuture<'_, ControlResult<ZoneListReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("zone listing is not available")) })
    }

    /// Assign or clear a repository's zone (`zones.assign`).
    fn zone_assign(&self, _req: ZoneAssignReq) -> BoxFuture<'_, ControlResult<ZoneAssignReply>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "zone assignment is not available",
            ))
        })
    }

    // --- rows behind the TUI's own actions (native-client lane K) -----------
    // Every one defaults to `Unimplemented`: only the daemon, which owns the
    // registry, git and the DB, serves them.

    /// Push, pull or fetch a worktree's current branch (`git.sync`).
    fn git_sync(&self, _req: GitSyncReq) -> BoxFuture<'_, ControlResult<GitSyncReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("git sync is not available")) })
    }

    /// A worktree's diff, as a file list or one file's hunks (`git.diff`).
    fn git_diff(&self, _query: GitDiffQuery) -> BoxFuture<'_, ControlResult<GitDiffReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("git diff is not available")) })
    }

    /// Unstage selected paths or the whole index (`git.unstage`).
    fn git_unstage(&self, _req: GitUnstageReq) -> BoxFuture<'_, ControlResult<GitUnstageReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("git unstage is not available")) })
    }

    /// Discard reviewed paths only when their hashes still match (`git.discard`).
    fn git_discard(&self, _req: GitDiscardReq) -> BoxFuture<'_, ControlResult<GitDiscardReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("git discard is not available")) })
    }

    /// Stage or unstage selected diff lines (`git.stage_lines`).
    fn git_stage_lines(
        &self,
        _req: GitStageLinesReq,
    ) -> BoxFuture<'_, ControlResult<GitStageLinesReply>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "git line staging is not available",
            ))
        })
    }

    /// The bindings in effect for a worktree and their choices
    /// (`bindings.list`).
    fn bindings_list(&self, _query: BindingsQuery) -> BoxFuture<'_, ControlResult<BindingsReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("bindings are not available")) })
    }

    /// Apply one confirmed account or agent-access action through its
    /// configured owner (`connections.act`). The reply is the fresh listing.
    fn connections_act(
        &self,
        _req: ConnectionActionReq,
    ) -> BoxFuture<'_, ControlResult<BindingsReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("connections are not available")) })
    }

    /// Pin or clear an account, bundle or identity binding (`bindings.set`).
    fn bindings_set(&self, _req: BindingSetReq) -> BoxFuture<'_, ControlResult<BindingsReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("bindings are not available")) })
    }

    /// The registered workspaces, in display order (`workspaces.list`).
    fn workspaces_list(&self) -> BoxFuture<'_, ControlResult<Vec<WorkspaceInfo>>> {
        Box::pin(async { Err(ControlError::Unimplemented("workspaces are not available")) })
    }

    /// Register a repository as a workspace (`workspaces.add`).
    fn workspace_add(&self, _req: WorkspaceAddReq) -> BoxFuture<'_, ControlResult<WorkspaceInfo>> {
        Box::pin(async { Err(ControlError::Unimplemented("workspaces are not available")) })
    }

    /// Forget a workspace, keeping its files (`workspaces.remove`).
    fn workspace_remove(
        &self,
        _req: WorkspaceRemoveReq,
    ) -> BoxFuture<'_, ControlResult<WorkspaceRemoveReply>> {
        Box::pin(async { Err(ControlError::Unimplemented("workspaces are not available")) })
    }

    /// Close or delete a worktree (`worktrees.remove`).
    fn worktree_remove(
        &self,
        _req: WorktreeRemoveReq,
    ) -> BoxFuture<'_, ControlResult<WorktreeRemoveReply>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "worktree removal is not available",
            ))
        })
    }

    /// Rename a worktree's branch and directory (`worktrees.rename`).
    fn worktree_rename(
        &self,
        _req: WorktreeRenameReq,
    ) -> BoxFuture<'_, ControlResult<WorktreeInfo>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "worktree rename is not available",
            ))
        })
    }

    /// Place a sidebar row in the manual order (`sidebar.reorder`).
    fn sidebar_reorder(&self, _req: SidebarReorderReq) -> BoxFuture<'_, ControlResult<()>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "sidebar reordering is not available",
            ))
        })
    }

    /// Adjust a provider workspace's warm-spare target (`pool.target_adjust`).
    fn pool_target_adjust(
        &self,
        _req: PoolTargetReq,
    ) -> BoxFuture<'_, ControlResult<PoolTargetReply>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "the warm pool is not available",
            ))
        })
    }

    /// Mark one notification read (`notify.mark_read`).
    fn notify_mark_read(&self, _req: NotifyMarkReadReq) -> BoxFuture<'_, ControlResult<()>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "notification state is not available",
            ))
        })
    }

    /// Clear the inbox (`notify.mark_all_read`).
    fn notify_mark_all_read(&self, _req: NotifyMarkAllReadReq) -> BoxFuture<'_, ControlResult<()>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "notification state is not available",
            ))
        })
    }

    /// Discovered coding-agent sessions from each harness's local store (the
    /// `agent.sessions` verb), optionally narrowed to one worktree / harness. A
    /// bounded read-on-demand filesystem scan — never spawns a harness, spends
    /// tokens, or returns credential material. Defaulted `Unimplemented` so
    /// transport-only impls and test fakes need no wiring; the daemon overrides
    /// it to run the scan on `spawn_blocking`.
    fn agent_sessions<'a>(
        &'a self,
        _worktree: Option<&'a str>,
        _harness: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<Vec<thegn_core::harness::SessionRecord>>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "agent session discovery is not available",
            ))
        })
    }

    fn lease_status(&self) -> BoxFuture<'_, ControlResult<Vec<LeaseRow>>>;

    /// The mcp-proxy hub's per-upstream state (`mcp_proxy.status`). Defaulted so
    /// transport-only impls and test fakes need no wiring; the daemon overrides
    /// it against its upstream supervisor.
    fn mcp_proxy_status(&self) -> BoxFuture<'_, ControlResult<McpProxyStatus>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "mcp proxy is not configured on this instance",
            ))
        })
    }

    /// Re-read config and reconcile the mcp-proxy hub (`mcp_proxy.reload`).
    /// Defaulted to `Unimplemented`; the daemon overrides it.
    fn mcp_proxy_reload(&self) -> BoxFuture<'_, ControlResult<McpProxyReloadReport>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "mcp proxy is not configured on this instance",
            ))
        })
    }

    /// Read the UI's published plugin counters (`plugins.status`).
    fn plugins_status(&self) -> BoxFuture<'_, ControlResult<PluginsStatusReply>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "plugin status is not available on this instance",
            ))
        })
    }

    /// Publish a pairing lifecycle event on the broadcast feed
    /// ([`EventFrame::Pairing`]). The transport adapters call this after a
    /// successful pair/approve/revoke so `require_approval` pairings surface
    /// instead of parking silently. Default no-op: transport-only impls and
    /// test fakes need no feed wiring.
    fn publish_pairing(&self, _pairing_id: &str, _label: &str, _scope: &str, _state: PairingState) {
    }

    /// The daemon's in-memory table of single-use browser WebSocket tickets
    /// (`auth.ws_ticket`). `None` (the default) means this implementation
    /// cannot mint or honour tickets: transport-only impls answer the mint
    /// with `Unimplemented` and refuse every presented ticket. The daemon
    /// returns one table shared by all of its listeners.
    fn ws_tickets(&self) -> Option<&ws_ticket::WsTicketStore> {
        None
    }

    /// Open a view subscription (`views.subscribe`). The service runs work for
    /// a topic only while some subscription holds it. Defaulted so
    /// transport-only impls and test fakes need no wiring.
    fn subscribe_views(&self) -> BoxFuture<'_, ControlResult<ViewSubscription>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "the view stream is not available",
            ))
        })
    }

    /// One topic's current body (`views.get`). Answers from the published
    /// snapshot when the topic is being streamed, and builds it once otherwise.
    fn view_get<'a>(
        &'a self,
        _topic: &'a thegn_core::view::TopicId,
    ) -> BoxFuture<'a, ControlResult<thegn_core::view::ViewReply>> {
        Box::pin(async {
            Err(ControlError::Unimplemented(
                "the view stream is not available",
            ))
        })
    }

    /// Whether the registered view topic carries user-level personal data.
    /// Transport adapters use the registry answer when applying pairing grants.
    fn view_topic_user_level(&self, _topic: &thegn_core::view::TopicId) -> bool {
        false
    }

    /// `Hello.features` entries this service advertises on its streams.
    fn features(&self) -> Vec<String> {
        Vec::new()
    }

    /// The broadcast event feed (activity, lease, pairing, session-list
    /// events). Pane bytes ride attach streams, not this feed.
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Arc<EventFrame>>;

    /// Graceful daemon shutdown (admin).
    fn shutdown(&self) -> BoxFuture<'_, ()>;
}

#[cfg(test)]
mod lead_open_shape_tests {
    use super::{AgentLaunch, OpenSpec, lead_open_shape};

    #[test]
    fn per_launch_permissions_mark_the_agent_shape() {
        let mut spec = OpenSpec {
            agent: Some(AgentLaunch {
                agent: "coder".into(),
                backend: None,
                prompt: String::new(),
                headless: None,
                bind_worktree: false,
                resume: None,
                continue_last: false,
                stage: None,
                permissions: Vec::new(),
                widen_permissions: false,
                fork: false,
                native_session_id: None,
            }),
            ..Default::default()
        };
        assert!(!lead_open_shape(&spec).agent.unwrap().permissions_set);
        spec.agent.as_mut().unwrap().permissions = vec!["Bash".into()];
        assert!(lead_open_shape(&spec).agent.unwrap().permissions_set);
    }
}

#[cfg(test)]
mod editor_open_request_tests {
    use super::EditorOpenRequest;

    #[test]
    fn wire_shape_rejects_unknown_fields() {
        let err =
            serde_json::from_str::<EditorOpenRequest>(r#"{"worktree":"/w","provider":"cursor"}"#)
                .unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
    }

    #[test]
    fn target_policy_rejects_unsafe_shapes() {
        for json in [
            r#"{"worktree":"relative"}"#,
            r#"{"worktree":"/w","path":"../escape"}"#,
            r#"{"worktree":"/w","line":1}"#,
            r#"{"worktree":"/w","path":"src/lib.rs","col":1}"#,
            r#"{"worktree":"/w","path":"src/lib.rs","line":0}"#,
        ] {
            let request: EditorOpenRequest = serde_json::from_str(json).unwrap();
            assert!(request.target().is_err(), "accepted unsafe shape: {json}");
        }
    }

    #[test]
    fn valid_wire_shape_builds_the_core_target() {
        let request: EditorOpenRequest =
            serde_json::from_str(r#"{"worktree":"/w","path":"src/./lib.rs","line":12,"col":4}"#)
                .unwrap();
        let target = request.target().unwrap();
        assert_eq!(target.worktree(), std::path::Path::new("/w"));
        assert_eq!(
            target.relative_file(),
            Some(std::path::Path::new("src/lib.rs"))
        );
        assert_eq!(target.line(), Some(12));
        assert_eq!(target.col(), Some(4));
    }
}

#[cfg(test)]
mod pty_size_tests {
    use super::{ControlError, MAX_PTY_COLS, MAX_PTY_ROWS, check_pty_size};

    #[test]
    fn the_bound_itself_is_accepted() {
        assert!(check_pty_size(MAX_PTY_ROWS, MAX_PTY_COLS).is_ok());
        assert!(check_pty_size(1000, 1000).is_ok());
        assert!(check_pty_size(0, 0).is_ok());
    }

    #[test]
    fn over_the_bound_is_invalid_argument_naming_the_limit() {
        for (rows, cols) in [(1001, 80), (24, 1001), (65535, 65535)] {
            match check_pty_size(rows, cols) {
                Err(ControlError::InvalidArgument(msg)) => {
                    assert!(msg.contains("1000x1000 limit"), "{msg}");
                    assert!(msg.contains(&format!("{cols}x{rows}")), "{msg}");
                }
                other => panic!("({rows}, {cols}) gave {other:?}"),
            }
        }
    }
}
