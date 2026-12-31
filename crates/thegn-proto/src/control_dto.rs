//! Control-plane request/response DTOs shared by every frontend.
//!
//! Pure serde data: the session table rows, open/fork/attach requests, the
//! activity payload and the `wait`/`record`/`split`/preview wire shapes. The
//! trait, the transports and anything that needs core's store or a runtime
//! stay in `thegn-svc`, which re-exports each type here under its original
//! `thegn_svc::control::` path. Doc text is the published schema's
//! description (`docs/api/control-v1.json`), so edit it as wire text.

use serde::{Deserialize, Serialize};

/// Read-only placement plan and most recent recorded decision for one worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlacementInspectQuery {
    /// Absolute path identifying the selected worktree on the host.
    pub worktree: String,
}

/// One candidate host and its dry-run eligibility outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PlacementCandidate {
    /// Candidate host or placement lane.
    pub host: String,
    /// `eligible` or the reason this candidate was excluded.
    pub outcome: String,
}

/// A fresh, read-only broker dry-run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PlacementPlan {
    /// The selected broker decision.
    pub decision: String,
    /// The chosen host or lane, empty when the decision has no target.
    pub chosen: String,
    /// Candidate outcomes considered by the broker.
    pub candidates: Vec<PlacementCandidate>,
}

/// The latest persisted placement decision and its candidate trace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PlacementDecisionTrace {
    /// Unix timestamp in milliseconds.
    pub ts: i64,
    /// Exact registered worktree path.
    pub worktree: String,
    /// The decision made by the broker.
    pub decision: String,
    /// The chosen host or lane, empty when the decision had no target.
    pub chosen: String,
    /// Candidate outcomes recorded with the decision.
    pub candidates: Vec<PlacementCandidate>,
}

/// Placement inspection result. `plan: None` means planning is unavailable for
/// this worktree (for example because the engine is disabled); `last_decision:
/// None` means no decision has been recorded for it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PlacementInspectReply {
    /// Exact worktree path the service inspected.
    pub worktree: String,
    /// Fresh dry-run output, or `None` when the planner is unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<PlacementPlan>,
    /// Most recent persisted decision trace, if one exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_decision: Option<PlacementDecisionTrace>,
}

/// Requested set of jobs for a CI run rerun.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CiRerunScope {
    All,
    Failed,
    FailedOrCanceled,
}

/// Re-run a provider CI run (`ci.rerun`, Exec scope).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CiRerunReq {
    pub worktree: String,
    pub run_id: String,
    pub scope: CiRerunScope,
}

/// Result of asking the provider to re-run a CI run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CiRerunReply {
    pub run_id: String,
    pub scope_used: CiRerunScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Cancel a provider CI run (`ci.cancel`, Exec scope).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CiCancelReq {
    pub worktree: String,
    pub run_id: String,
}

/// Result of asking the provider to cancel a CI run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CiCancelReply {
    pub run_id: String,
    pub canceled: bool,
}

/// Trigger a provider workflow (`ci.trigger`, Exec scope).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CiTriggerReq {
    pub worktree: String,
    pub workflow: String,
    #[serde(default)]
    pub inputs: Vec<(String, String)>,
}

/// Result of asking the provider to trigger a workflow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CiTriggerReply {
    pub workflow: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Provider operations advertised to a CI view consumer.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(default)]
pub struct CiControlCaps {
    pub trigger: bool,
    pub rerun_all: bool,
    pub rerun_failed: bool,
    pub rerun_failed_or_canceled: bool,
    pub cancel: bool,
}

/// One changed file in a worktree's git status response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GitFileStatus {
    pub path: String,
    /// Porcelain-style two-letter code.
    pub code: String,
    /// The file's worktree blob id (`git hash-object`): the `expected_blob` a
    /// `git.discard` of this row must echo. Empty when the file has none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub blob: String,
}

/// Reply from `git.status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GitStatusReply {
    pub files: Vec<GitFileStatus>,
}

/// One worktree's cached PR facts.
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

/// Reply from `pr.status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PrStatusReply {
    pub prs: Vec<PrStatusRow>,
}

/// Cached CI run history projected through the control plane. `runs` is kept
/// as JSON because the provider-neutral CI model intentionally belongs to
/// `thegn-core` without a control-wire schema dependency; the response still
/// carries its source (`cache`, `provider`, or `stale-cache`) and timestamp
/// explicitly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CiRunsReply {
    pub worktree: String,
    /// Provider-neutral bounded CI rows.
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

/// Empty request body for routes that do not accept options.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct EmptyRequest {}

impl ProfileEnvReply {
    /// Server `name`'s env, or the reason it has none. A server the daemon
    /// did not answer for is an error (never resolved locally).
    pub fn env_for(
        &self,
        name: &str,
    ) -> std::result::Result<std::collections::BTreeMap<String, String>, String> {
        match self.servers.get(name) {
            Some(ProfileServerEnv {
                error: Some(error), ..
            }) => Err(error.clone()),
            Some(ProfileServerEnv { env, error: None }) => Ok(env.clone()),
            None => Err("the daemon returned no env for this server".to_string()),
        }
    }
}

/// Query parameters for `ci.runs`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CiRunsQuery {
    #[serde(default)]
    pub worktree: String,
    pub limit: Option<usize>,
}

/// One server's slot in an MCP profile reply.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProfileServerEnv {
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl std::fmt::Debug for ProfileServerEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProfileServerEnv")
            .field("env_keys", &self.env.keys().collect::<Vec<_>>())
            .field("error", &self.error)
            .finish()
    }
}

/// Resolved environment for every server in an MCP proxy profile.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProfileEnvReply {
    #[serde(default)]
    pub servers: std::collections::BTreeMap<String, ProfileServerEnv>,
}

impl std::fmt::Debug for ProfileEnvReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProfileEnvReply")
            .field("servers", &self.servers)
            .finish()
    }
}

/// Options shared by the daemon's bounded workspace text search routes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchQueryReq {
    /// A registered worktree path. Omit only when `all_worktrees` is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    #[serde(default)]
    pub all_worktrees: bool,
    pub query: String,
    #[serde(default)]
    pub regex: bool,
    #[serde(default)]
    pub case_sensitive: bool,
    #[serde(default)]
    pub whole_word: bool,
    #[serde(default)]
    pub include_globs: Vec<String>,
    #[serde(default)]
    pub exclude_globs: Vec<String>,
    #[serde(default)]
    pub offset: usize,
    /// Maximum number of returned rows (server clamps this to its hard cap).
    #[serde(default)]
    pub limit: usize,
}

/// One text-search hit, with 1-based line and column coordinates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SearchResultRow {
    pub path: String,
    pub line: usize,
    pub column: usize,
    pub preview: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replacement: Option<String>,
    pub worktree: String,
}

/// A bounded page of workspace text-search hits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SearchQueryReply {
    pub results: Vec<SearchResultRow>,
    pub offset: usize,
    pub truncated: bool,
}

/// Preview or apply one safe text replacement plan. Omitting `plan_id` previews;
/// supplying the returned id applies only while every participating blob is unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchReplaceReq {
    pub worktree: String,
    pub query: String,
    pub replacement: String,
    #[serde(default)]
    pub regex: bool,
    #[serde(default)]
    pub case_sensitive: bool,
    #[serde(default)]
    pub whole_word: bool,
    #[serde(default)]
    pub include_globs: Vec<String>,
    #[serde(default)]
    pub exclude_globs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,
}

/// Exact replacement preview, or the applied count for a confirmed plan.
///
/// A preview (`applied == 0`, `files` empty) lists every replacement and the
/// `plan_id` that binds the options, the worktree and the exact bytes of every
/// file those replacements were computed from. An apply returns the same
/// `plan_id`, no `replacements`, and one `files` entry per file the plan names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SearchReplaceReply {
    pub plan_id: String,
    pub replacements: Vec<SearchResultRow>,
    pub applied: usize,
    /// Per-file outcome of an apply. A plan is verified whole before anything
    /// is written (any mismatch refuses it with `failed_precondition` and
    /// writes nothing); a file in this list with `error` set is one whose
    /// final rename could not happen, and every file after it is also listed
    /// with an error and was left untouched.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<SearchApplyFile>,
}

/// One file's outcome in an applied replacement plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SearchApplyFile {
    pub path: String,
    /// Replacements written to this file (0 when `error` is set).
    pub applied: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The audited dispatch class of one native action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", content = "capability", rename_all = "snake_case")]
pub enum ActionRouteKind {
    Local,
    Session,
    Catalog(String),
    CatalogMissing,
    HostOnly,
    #[serde(other)]
    Unknown,
}

/// One action exposed by the native palette, enriched with the route audit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ActionRegistryEntry {
    pub id: String,
    pub label: String,
    pub group: String,
    pub route: ActionRouteKind,
    pub target_kind: String,
    pub contexts: Vec<String>,
    /// Whether the daemon currently implements this action route.
    #[serde(default)]
    pub invokable: bool,
    /// Name of the typed argument schema, when one is published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params_schema: Option<String>,
    pub default_chords: Vec<String>,
}

/// The complete action palette registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ActionsListReply {
    pub actions: Vec<ActionRegistryEntry>,
}

/// Invoke a catalog-routed or session-routed native action.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ActionInvokeReq {
    pub id: String,
    #[serde(default)]
    pub worktree: Option<String>,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub args: serde_json::Value,
    /// Set by the server's transport, never on the wire. It becomes
    /// [`OpenSpec::remote_composed`] for an action that opens a session.
    #[serde(skip)]
    pub remote_composed: bool,
}

/// Result of a successfully dispatched native action.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ActionInvokeReply {
    pub id: String,
    pub result: serde_json::Value,
}

/// One worktree registered with thegn (the `worktrees.list` capability). A
/// wire type, not the DB row: clients see what they can act on, not sort
/// keys and tab names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorktreeInfo {
    /// Stable opaque identity derived from the registered path. Additive so
    /// older daemon responses still decode.
    #[serde(default)]
    pub id: String,
    /// Absolute path (the session `worktree` hint / `open_worktree` argument).
    pub path: String,
    pub branch: String,
    pub repo_root: String,
    /// Remote-location descriptor (JSON) for a remote worktree; empty = local.
    #[serde(default)]
    pub location: String,
    /// Unix seconds (the DB's `created_at`).
    pub created_at: i64,
}

/// Which optional setup step of `worktrees.create` did not complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeCreateWarningKind {
    /// The checkout's submodules were not initialized.
    Submodules,
    /// The requested issue was not linked to the worktree.
    IssueLink,
    /// The configured default folder was not applied.
    Folder,
    /// The background `post_create` hook was not started.
    PostCreateHook,
    /// A kind this build does not know, sent by a newer daemon.
    #[serde(other)]
    Unknown,
}

impl WorktreeCreateWarningKind {
    /// The fixed text sent for this kind. It never carries the underlying
    /// error, which stays in the daemon log.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Submodules => "submodules were not initialized; the daemon log has the reason",
            Self::IssueLink => "the issue was not linked to the worktree",
            Self::Folder => "the configured default folder was not applied",
            Self::PostCreateHook => "the post_create hook was not started",
            Self::Unknown => "part of the worktree setup did not complete",
        }
    }
}

/// One setup step that did not complete for a worktree that was created.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorktreeCreateWarning {
    pub kind: WorktreeCreateWarningKind,
    /// Fixed human-readable text for `kind`.
    pub message: String,
}

impl From<WorktreeCreateWarningKind> for WorktreeCreateWarning {
    fn from(kind: WorktreeCreateWarningKind) -> Self {
        Self {
            kind,
            message: kind.message().to_string(),
        }
    }
}

/// The `worktrees.create` reply: the created worktree's own fields, plus what
/// did not complete. The worktree exists and is registered either way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorktreeCreateReply {
    #[serde(flatten)]
    pub worktree: WorktreeInfo,
    /// Setup steps that did not complete. Omitted when there are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<WorktreeCreateWarning>,
}

/// One daemon-owned session (= one PTY + emulator). The compositor's tab/pane
/// layout stays client-side; the daemon's registry is flat.
///
/// `Default` is for construction sites (mostly tests) that care about a few
/// fields — see the note on [`OpenSpec`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SessionInfo {
    pub id: String,
    /// Worktree hint (path) when the session was opened for one.
    pub worktree: Option<String>,
    pub program: String,
    pub cwd: Option<String>,
    pub rows: u16,
    pub cols: u16,
    pub created_at_ms: i64,
    pub attached_clients: u32,
    /// Whether the live session currently has a harness-level error banner.
    /// This is included in session listings so a new event subscriber can
    /// bootstrap its cache before consuming activity deltas.
    #[serde(default)]
    pub error_active: bool,
    /// Set while a relay lease is keeping this detached session warm.
    pub lease_expires_at: Option<i64>,
    /// The PTY child's pid on the daemon's host. A same-host compositor uses
    /// it for `/proc`-based cwd/foreground-command capture at persist time.
    #[serde(default)]
    pub pid: Option<u32>,
    /// Set when this row is a session that has **finished** and is still being
    /// held readable (see the daemon's tombstones). `None` means live.
    ///
    /// A supervisor polling its fleet needs "which of my workers are done" to
    /// be answerable in one call, and a worker that exited thirty seconds ago
    /// must not simply vanish from the roster — that is the same lost-result
    /// race the tombstones exist to close, one level up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exited_at_ms: Option<i64>,
    /// The finished child's exit code, when it exited and could be reaped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// The agent state this session held at the moment it finished
    /// (`blocked` · `working` · `done` · `idle`). `None` for a live session —
    /// read `state`, ask `wait`, or read the `Activity` feed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_state: Option<String>,
    /// Live agent state (`blocked` · `working` · `done` · `idle`) for a live
    /// agent session. `None` for a finished session (see `final_state`) and
    /// for a pane that does not run an agent program.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// True when the live pane runs an agent program (same rule the sidebar
    /// uses). Omitted when false. Finished rows report `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub agent: bool,
    /// Set while (or just after) this session is being recorded as an
    /// asciicast: the on-disk path of the `.cast` file. The API returns the
    /// path so a client can audit and locate the recording — never its
    /// contents. `None` when nothing is being recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording: Option<String>,
    /// Stable display form of the source session when this session was forked.
    /// This is lineage metadata only; no launch recipe is included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<String>,
    /// Unix seconds when the session last produced PTY output. `None` when it
    /// has produced none yet, or when the daemon predates this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_output_unix_secs: Option<i64>,
    /// The daemon session that opened this one, when the opener was itself a
    /// session (a `thegn` running in a session opens its panes as sessions of
    /// their own). A hint for grouping or hiding such rows next to the TUI that
    /// owns them; the daemon sets it only for a parent that is a live session.
    /// Closing the parent with `sessions.kill` closes its children (see
    /// [`OpenSpec::parent_session`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session: Option<String>,
    /// Security-relevant `OpenSpec` fields the daemon applied to this session's
    /// spawn (the open reply only). Empty, and so never serialised, until a
    /// field's owner fills it; see `thegn_svc::control::open_fields`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub honoured: Vec<String>,
    /// Command sandbox policy actually applied by daemon-side launch
    /// composition. Present on the open reply only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_sandbox: Option<String>,
}

/// What to run when opening a fresh session.
///
/// `Default` exists so callers can spread `..Default::default()` and pick up
/// new optional fields without a construction-site sweep — the three added for
/// agent launch cost exactly that sweep, and there will be more.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OpenSpec {
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: Vec<(String, String)>,
    pub rows: u16,
    pub cols: u16,
    /// Worktree this session belongs to (listing/grouping hint).
    #[serde(default)]
    pub worktree: Option<String>,
    /// Launch a configured agent instead of a raw `argv`.
    ///
    /// With this set the daemon resolves the command, the sandbox and the
    /// environment itself — the same composition an interactive pane gets — so
    /// a caller does not have to know how to build any of it. `argv` is then
    /// ignored and may be empty.
    #[serde(default)]
    pub agent: Option<AgentLaunch>,
    /// Also file an `adopt_session` intent, so a running compositor grafts this
    /// session into a real pane instead of leaving it headless.
    #[serde(default)]
    pub adopt: bool,
    /// The caller already CPU-capped `argv`.
    ///
    /// The compositor does: it wraps via `sandbox::enter_argv` before building
    /// this spec, so the daemon must not wrap a second time. Everyone else
    /// leaves this `false` and gets the cap applied for them.
    #[serde(default)]
    pub already_capped: bool,
    /// Optional compositor correlation token for pane launch telemetry only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_request_id: Option<u64>,
    /// Automation ancestry for sessions opened by a rule. Daemons preserve
    /// this on activity/exit facts so generated sessions cannot re-trigger
    /// their own rule chain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automation_origin: Option<AutomationOrigin>,
    /// Owner-only path for the private fallback env-file used by a pane spawn.
    /// The daemon validates and adopts it before acknowledging the open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_env_file_path: Option<String>,
    /// Run a program the DAEMON chooses instead of a caller-named `argv`.
    ///
    /// `argv` is a bare command resolved on the daemon's `PATH`, which the
    /// caller picks; a program the daemon must run (its own executable) is
    /// therefore not expressible safely as `argv`. With this set `argv` must be
    /// empty, `agent` must be unset, and `env` may carry only the keys in
    /// [`SESSION_PROGRAM_ENV_ALLOWLIST`]. Scope is exactly that of a raw
    /// `sessions.open` (write).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<SessionProgram>,
    /// The session that is opening this one, when the caller runs inside a
    /// session (its `THEGN_SESSION_ID`). Honoured only when it names a live
    /// session; otherwise ignored. It marks the new row
    /// ([`SessionInfo::parent_session`]) and ties its lifetime to an explicit
    /// kill of the parent: `sessions.kill` of a parent also kills the children
    /// it opened, while a parent that merely exits leaves them to the normal
    /// detach/relay-lease rule, exactly as a TUI quitting normally does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session: Option<String>,
    /// The raw `argv` was written by a caller on another machine.
    ///
    /// The server's transport sets this after authentication. It is never
    /// serialised and never read from a request, so no client can set or clear
    /// it. The daemon then takes nothing from the shape of `argv`: it adopts no
    /// file named there and does not accept a wrapper there as its own CPU cap.
    #[serde(skip)]
    pub remote_composed: bool,
}

/// Cached check counts displayed beside a PR queue row.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PrQueueChecks {
    pub passed: u32,
    pub failed: u32,
    pub pending: u32,
    pub total: u32,
}

/// One PR as displayed by the TUI PR queue, enriched from its cached forge
/// status when available. Queue state and waiting reason remain sourced from
/// the same persisted row the TUI reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PrQueueListRow {
    pub key: String,
    pub repo_root: String,
    pub number: u64,
    pub worktree: Option<String>,
    pub title: String,
    pub branch: String,
    pub author: Option<String>,
    pub state: String,
    /// One-based position in the TUI's oldest-first queue order.
    pub position: u32,
    pub checks: Option<PrQueueChecks>,
    pub waiting_reason: Option<String>,
    pub queued_at: i64,
    pub updated_at: i64,
}

/// A repository's PR queue. Disabled or unconfigured queues are an explicit,
/// empty result rather than an error or a guess from persisted rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PrQueueListReply {
    pub configured: bool,
    pub rows: Vec<PrQueueListRow>,
    pub truncated: bool,
}

/// One row offered by the launch-menu picker. `id` is opaque to callers; the
/// daemon resolves it against its current config when a launch is requested.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LaunchCatalogEntry {
    pub id: String,
    pub label: String,
    pub kind: String,
    pub description: String,
    pub launchable: bool,
}

/// The configured launch-menu rows known to the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LaunchCatalogReply {
    pub entries: Vec<LaunchCatalogEntry>,
}

/// Launch one daemon-configured launch-menu row into a registered worktree.
/// The client sends only the catalog id; executable arguments and environment
/// are resolved by the daemon from its own configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LaunchOpenReq {
    pub id: String,
    pub worktree: String,
    pub rows: u16,
    pub cols: u16,
    /// Optional terminal identity; the service accepts only
    /// [`SESSION_PROGRAM_ENV_ALLOWLIST`] keys.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<(String, String)>,
}

/// Sessions opened for a launch-menu entry. Presets can contain multiple
/// commands, so one catalog id may create more than one session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LaunchOpenReply {
    pub sessions: Vec<SessionInfo>,
    /// Preset entries configured with `mode = "split"` should be presented in
    /// one tab with their sessions split; false means one tab per session.
    pub split: bool,
}

/// A program the daemon, not the caller, resolves (see [`OpenSpec::program`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SessionProgram {
    /// The daemon's own executable, started with no arguments: the thegn TUI,
    /// talking to the daemon that hosts it.
    Tui,
}

/// The only environment a caller may set on a [`SessionProgram`] launch:
/// terminal identity. Anything else is refused, not dropped, so a client that
/// believes it set something finds out.
pub const SESSION_PROGRAM_ENV_ALLOWLIST: &[&str] = &[
    "TERM",
    "COLORTERM",
    "LC_CTYPE",
    "TERM_PROGRAM",
    "THEGN_PROBE_MS",
];

/// Largest PTY row count the daemon accepts: an upper bound on any PTY
/// geometry the daemon accepts; the emulator allocates rows x cols cells.
pub const MAX_PTY_ROWS: u16 = 1000;

/// Largest PTY column count the daemon accepts: an upper bound on any PTY
/// geometry the daemon accepts; the emulator allocates rows x cols cells.
pub const MAX_PTY_COLS: u16 = 1000;

/// Launch a configured agent in a worktree.
///
/// The point of this type is that a supervisor should say *what it wants*, not
/// reconstruct how thegn launches things. Given an `[[agents]]` name it gets the
/// worktree's sandbox, the bundle/identity environment, the provider credential
/// directory (`CLAUDE_CONFIG_DIR` and friends), the resource cap, and the
/// `worktrees.agent` binding — all the machinery an interactive pane already
/// goes through, none of which a raw `argv` can reach.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
// Doc links name thegn-core/-svc items this leaf crate cannot see; the
// text is kept verbatim because schemars publishes it in control-v1.json.
#[allow(rustdoc::broken_intra_doc_links)]
pub struct AgentLaunch {
    /// An `[[agents]]` name, or — when no entry is named that — a
    /// provider id from thegn's provider registry (`claude`, `codex`), so a
    /// supervisor need not know the operator's entry names. Anything else is
    /// an error rather than a guess.
    pub agent: String,
    /// Name of one configured backend on the selected agent role. When absent,
    /// the role's first backend with known usage headroom is selected by the
    /// caller; old clients leave this unset and keep the role's primary launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// The task to seed the first turn with. Empty ⇒ launch interactively.
    #[serde(default)]
    pub prompt: String,
    /// Run headlessly (`claude -p …`) rather than as an interactive TUI.
    /// Defaults to headless exactly when a prompt is given.
    #[serde(default)]
    pub headless: Option<bool>,
    /// Record this agent as the worktree's own (`worktrees.agent`), so
    /// resurrection relaunches it and the sidebar attributes its activity.
    #[serde(default)]
    pub bind_worktree: bool,
    /// Resume a prior harness session by id instead of launching cold. The id
    /// is untrusted input (it crosses MCP/HTTP/CLI): it is validated against the
    /// harness's discovered-id shape and refused if it fails, never interpolated
    /// raw. A harness without resume support, or an empty id, launches normally.
    /// See [`thegn_core::harness`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<String>,
    /// Continue the harness's own most recent session in the worktree — the
    /// id-free relaunch form the transport-retry observer uses (THE-86).
    /// Resolved through [`thegn_core::harness::Harness::continue_command`]; a
    /// harness without a continue form refuses, exactly like an unsupported
    /// `resume`. Wire-additive with a `false` default: older clients are
    /// unaffected.
    #[serde(default)]
    pub continue_last: bool,
    /// A `[[pipeline.stages]]` name whose `model` / `env` / `permissions`
    /// overrides are layered over the agent entry for this launch — how one
    /// entry runs a cheap tier for coders and a strong one for reviewers.
    /// Unknown stage ⇒ error. See `thegn_core::agent_task::effective_agent`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    /// Per-launch permission grants over the agent entry's configured grants.
    /// Claude only; by default this can narrow the configured grants, while
    /// `widen_permissions` permits a wider launch-specific set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permissions: Vec<String>,
    /// Allow `permissions` to widen the configured grants for this launch.
    #[serde(default)]
    pub widen_permissions: bool,
    /// Ask the selected harness to create a native child session rather than
    /// resume the source in place. The daemon validates and resolves this
    /// operation through the harness seam.
    #[serde(default)]
    pub fork: bool,
    /// Native session id passed to the harness fork operation. It is kept
    /// separate from `resume` so a fork cannot silently become an in-place
    /// resume when the two launch forms are composed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<String>,
}

/// Intent for creating a new session from a live daemon or recorded harness
/// session. `harness` discriminates the source: absent means `session` is a
/// live daemon id; present means it is a native id discovered from
/// `agent.sessions`. No process recipe, environment, prompt, or transcript
/// data crosses the control boundary.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ForkSpec {
    /// Live daemon id, or native harness id when `harness` is set.
    pub session: String,
    /// Harness id for a recorded native session source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// Configured agent name used to resolve the child launch context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Optional child working-directory override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Optional child worktree override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// Request a bounded plain-text scrollback handoff file.
    #[serde(default)]
    pub scrollback: bool,
    /// Ask a connected compositor to adopt the child.
    #[serde(default)]
    pub adopt: bool,
    /// Adopt the child in a new tab instead of beside the source.
    #[serde(default)]
    pub tab: bool,
}

/// How a client attaches. `Observer` is a read-only view: it needs only read
/// scope, never resizes the PTY, never holds the relay lease open, and its
/// input and resize messages are refused. `Interactive` (write scope) is the
/// compositor/CLI case — last interactive writer wins resizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum AttachKind {
    Interactive,
    Observer,
}

/// A bounded, credential-free preview fetch request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PreviewFetchRequest {
    /// Absolute `http`/`https` URL. The host applies its loopback policy before
    /// connecting and again after every redirect.
    pub url: String,
    /// Optional worktree identity used only to select pane diagnostics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// Include bounded, redacted dev-server pane error lines. This is not a
    /// browser JavaScript-console claim.
    #[serde(default)]
    pub include_console: bool,
}

/// The bounded, JSON-safe result of [`PreviewFetchRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PreviewFetchReply {
    /// Final URL after validated redirects.
    pub url: String,
    /// Origin server HTTP status, preserved as data (including non-2xx).
    pub status: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    /// Lossy UTF-8 rendering of at most `[preview] max_body_bytes` bytes.
    pub body: String,
    pub truncated: bool,
    /// Bounded, redacted error-shaped lines from the associated dev-server pane.
    #[serde(default)]
    pub console_errors: Vec<String>,
    /// `dev-server-pane` when those diagnostics were available, otherwise
    /// `unavailable`.
    pub diagnostics_source: String,
}

/// The payload of an [`EventFrame::Activity`] frame: one session's agent state
/// changed.
///
/// Emitted on **transition only**, never per observation, so a fleet of
/// chattering agents does not flood the feed. `state` is the four-word
/// vocabulary a supervisor actually reasons about (`blocked · working · done ·
/// idle`); `activity` is the underlying FSM state, exposed because the sidebar's
/// dots speak it and a client correlating the two should not have to guess.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
// Doc links name thegn-core/-svc items this leaf crate cannot see; the
// text is kept verbatim because schemars publishes it in control-v1.json.
#[allow(rustdoc::broken_intra_doc_links)]
pub struct SessionActivityEvent {
    pub session: String,
    /// Worktree owning this session, when it is attached to one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// `blocked` | `working` | `done` | `idle`.
    pub state: String,
    /// `none` | `active` | `waiting` | `read`.
    pub activity: String,
    /// Unix ms at which this state was entered.
    pub since_ms: i64,
    /// The output sequence at the transition, so a client can order this
    /// against the `PaneDelta` frames it has applied.
    pub seq: u64,
    /// What the agent said when it raised its hand, for a `blocked` state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Whether the live agent has emitted a harness failure banner that has
    /// not yet been cleared by resumed normal output. Drives the sidebar's
    /// `Failure` tier (with `AttentionReason::AgentFailed`) via the
    /// `AttentionInputs::agent_error_active` input the attention model
    /// already understands.
    ///
    /// `#[serde(default)]` so older clients (v1.0 alpha) can still decode new
    /// frames; the field defaults to `false` for them, which is exactly the
    /// pre-THE-89 behaviour (no error banner ⇒ no error state).
    #[serde(default)]
    pub error_active: bool,
}

/// A condition for the agent-driving `wait` verb: block until a session reaches
/// a state instead of polling it.
///
/// The activity-derived conditions (`Idle`/`Blocked`/`Done`) are the pane
/// daemon's per-session observer of the activity FSM, projected through
/// `thegn_core::attention::pane_agent_state`; `OutputMatches` scans the
/// session's ANSI-stripped scrollback. **A session that has exited resolves
/// every condition** as `exited` with its code rather than hanging or 404ing —
/// nothing ever waits on a corpse (see the daemon's tombstones).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum WaitCondition {
    /// The session's PTY child exited.
    Exited,
    /// The agent went idle after being active (finished a turn).
    Idle,
    /// The agent is blocked waiting on the user (asked for input).
    Blocked,
    /// The agent reported done.
    Done,
    /// The session's output matched this regex.
    OutputMatches { regex: String },
}

/// The result of a `wait`: `matched=false` means the timeout elapsed first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WaitOutcome {
    pub matched: bool,
    /// Which condition fired (or the one waited on, if timed out).
    pub condition: String,
    /// The PTY exit code, when the condition was `Exited`.
    pub exit_code: Option<i32>,
}

/// Where a `split` places the new pane relative to the target session. Mirrors
/// the compositor's `center::Dir`; the wire type lives here so `thegn-svc` does
/// not depend on `thegn-host`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum SplitDir {
    /// New pane to the right (vertical divider).
    #[default]
    Right,
    /// New pane below (horizontal divider).
    Down,
}

/// The `sessions.record` request: what to do with a session's recording. The
/// daemon owns the file, so a start returns the path but the caller never
/// receives contents over the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default, schemars::JsonSchema)]
#[serde(rename_all = "snake_case", tag = "op")]
pub enum RecordSpec {
    /// Begin recording this session's PTY output to a fresh `.cast` file.
    #[default]
    Start,
    /// Stop and finalize the current recording.
    Stop,
    /// Report the recording state without changing it.
    Status,
}

/// The `sessions.record` response: the recording state after the operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RecordStatus {
    /// Whether a recording is currently active.
    pub recording: bool,
    /// The on-disk path of the (active or just-finalized) `.cast` file, if any.
    /// A path is a locator for audit — the contents are never returned.
    pub path: Option<String>,
    /// Bytes written to the cast file so far.
    pub bytes: u64,
    /// Set when the recording stopped because it reached `[recording] max_bytes`
    /// (the file is finalized and valid; the session was unaffected).
    pub capped: bool,
    /// `Some(reason)` when the recording could NOT be finalized cleanly (the
    /// final write or flush failed — a full disk, a quota). The `.cast` at
    /// `path` is short of the session's last output, so a client must report it
    /// as truncated rather than saved. `None` on every healthy path.
    pub truncated: Option<String>,
    /// PTY output bytes dropped under recording overload. Each gap has an `m`
    /// marker in the cast; non-zero means the file is valid but incomplete.
    #[serde(default)]
    pub dropped_bytes: u64,
    /// Admission is closed and the worker has not reported completion; the file is not yet final.
    #[serde(default)]
    pub stopping: bool,
}

/// Wire-safe automation ancestry shared by generated sessions and notes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AutomationOrigin {
    pub root_event_id: String,
    pub rule_id: String,
    pub run_id: String,
}

// --- catalog rows behind the TUI's own actions (native-client lane K) ---------
//
// Request/reply shapes for `git.sync`, `git.diff`, `bindings.*`, `workspaces.*`,
// `worktrees.remove`/`rename`, `sidebar.reorder`, `pool.target_adjust` and
// `notify.mark_*`. Requests refuse unknown fields: a typo must be an error, not
// a silently ignored option on a call that mutates a repository.

/// Which remote operation `git.sync` runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GitSyncOp {
    /// `git push` of the current branch (to its configured upstream).
    Push,
    /// `git pull` of the current branch.
    Pull,
    /// `git fetch` of every remote, pruning deleted branches.
    Fetch,
}

/// `git.sync`: push, pull or fetch a worktree's current branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GitSyncReq {
    /// Absolute path of a registered worktree.
    pub worktree: String,
    /// The operation.
    pub op: GitSyncOp,
}

/// The outcome of a successful `git.sync`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GitSyncReply {
    /// The operation that ran.
    pub op: GitSyncOp,
    /// One line of human detail from git, when it had any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Query for `git.diff`. Without `path` the reply lists the changed files;
/// with it, the reply carries that one file's hunks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GitDiffAgainst {
    /// Compare the worktree with the current index (unstaged changes).
    Index,
    /// Compare the current index with `HEAD` (staged changes).
    Head,
    /// Compare the worktree with the merge-base of the selected base ref.
    Base,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GitDiffQuery {
    /// Absolute path of a registered worktree.
    pub worktree: String,
    /// Base ref used when `against` is `base`. Omitted: the repository's
    /// default branch, preserving the historical TUI diff behavior.
    #[serde(default)]
    pub base: Option<String>,
    /// Which tree to compare with. Omitted preserves the historical base diff.
    #[serde(default)]
    pub against: Option<GitDiffAgainst>,
    /// A path relative to the worktree: return this file's hunks.
    #[serde(default)]
    pub path: Option<String>,
    /// Paging offset: files skipped in a listing, hunks skipped in a file.
    #[serde(default)]
    pub offset: usize,
    /// Most files (listing) or hunks (one file) to return. Capped by the
    /// service; the reply's `next_offset` says where to continue.
    #[serde(default)]
    pub limit: Option<usize>,
}

/// One changed file in a `git.diff` listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GitDiffFile {
    /// New-side path, relative to the worktree.
    pub path: String,
    /// Old-side path when the file was renamed or deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    /// A submodule pointer: its hunks are metadata, not source text.
    #[serde(default)]
    pub is_submodule: bool,
    /// Added lines.
    pub additions: u32,
    /// Deleted lines.
    pub deletions: u32,
    /// Hunks in the file.
    pub hunks: u32,
    /// The file's worktree blob id (`git hash-object`): echo it as
    /// `expected_blob` in `git.discard`, which recomputes it and refuses a file
    /// whose content has since changed. Empty when the file has none (deleted,
    /// a symlink, past the listing's blob cap, a remote worktree), in which
    /// case it cannot be discarded from this listing.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub blob: String,
}

/// Whether a diff line is context, an addition or a deletion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GitDiffLineKind {
    Context,
    Add,
    Del,
    #[serde(other)]
    Unknown,
}

/// One line of a hunk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GitDiffLine {
    pub kind: GitDiffLineKind,
    /// The line without its `+`/`-`/space marker.
    pub text: String,
    /// Old-side line number; absent for an addition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_lineno: Option<u64>,
    /// New-side line number; absent for a deletion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_lineno: Option<u64>,
}

/// One hunk of a file's diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GitDiffHunk {
    /// The `@@ -a,b +c,d @@` header.
    pub header: String,
    pub lines: Vec<GitDiffLine>,
    /// Lines were dropped to keep the reply within its size budget.
    #[serde(default)]
    pub truncated: bool,
}

/// One file's hunks, returned when `git.diff` names a `path`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GitDiffFileBody {
    pub path: String,
    /// The file's worktree blob id; see [`GitDiffFile::blob`].
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub blob: String,
    /// Hunks in the file, whatever this page carries.
    pub total_hunks: usize,
    pub hunks: Vec<GitDiffHunk>,
    /// Pass as `offset` to read the next hunks; absent on the last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
}

/// Reply of `git.diff`. Exactly one of `files` (a listing) and `file` (one
/// file) is populated, by whether the query named a `path`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GitDiffReply {
    pub worktree: String,
    /// SHA-256 fingerprint of the worktree, comparison trees, path and diff text.
    pub diff_id: String,
    /// The selected base ref, or `HEAD` for the head/index modes.
    pub base: String,
    /// The resolved comparison target (`INDEX`, `HEAD`, or a merge-base).
    pub target: String,
    /// Files changed in total, whatever this page carries.
    pub total_files: usize,
    /// The page of changed files (a listing query).
    #[serde(default)]
    pub files: Vec<GitDiffFile>,
    /// Pass as `offset` to read the next files; absent on the last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
    /// The file's hunks (a query that named a `path`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<GitDiffFileBody>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GitStageTarget {
    Unstaged,
    Staged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GitStageHunk {
    pub index: usize,
    /// Inclusive one-based diff-line ranges within this hunk. Omitted selects
    /// the whole hunk.
    #[serde(default)]
    pub lines: Option<Vec<[usize; 2]>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GitStageLinesReq {
    pub worktree: String,
    pub path: String,
    pub target: GitStageTarget,
    pub diff_id: String,
    pub hunks: Vec<GitStageHunk>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GitStageLinesReply {
    pub applied: usize,
    pub diff_id: String,
}

/// `git.unstage`: remove selected paths, or the whole index, from the index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GitUnstageReq {
    /// Absolute path of a registered worktree.
    pub worktree: String,
    /// Paths relative to the worktree. Empty when `all` is true.
    #[serde(default)]
    pub paths: Vec<String>,
    /// Unstage the entire index.
    #[serde(default)]
    pub all: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GitUnstageReply {
    pub unstaged: usize,
}

/// One file the caller reviewed before asking the daemon to discard it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GitDiscardFile {
    /// Path relative to the worktree.
    pub path: String,
    /// Whether this was an untracked file (which will be removed).
    pub untracked: bool,
    /// Blob hash the client observed. The daemon recomputes it before mutation.
    pub expected_blob: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GitDiscardReq {
    /// Absolute path of a registered worktree.
    pub worktree: String,
    pub files: Vec<GitDiscardFile>,
    /// Must be the literal confirmation token `discard`.
    pub confirm: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GitDiscardSkipped {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GitDiscardReply {
    pub discarded: usize,
    pub skipped: Vec<GitDiscardSkipped>,
}

/// A coding-agent account a provider offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AccountChoice {
    pub name: String,
    /// The account's credential home holds a login.
    pub authed: bool,
}

/// One provider's accounts and the one bound for the worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AccountBindings {
    /// Provider id (`claude`, `codex`, …).
    pub provider: String,
    /// The bound account's name; absent when the CLI uses its own default home.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
    pub accounts: Vec<AccountChoice>,
}

/// The configured names of one binding kind and the bound one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct NamedBindings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
    pub names: Vec<String>,
}

/// Query for `bindings.list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BindingsQuery {
    /// Absolute path of a registered worktree.
    pub worktree: String,
    /// Optional provider to verify. When present, `account` is also required.
    /// Omitting both keeps inventory reads passive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Exact configured issue account to verify on the owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

/// What a worktree is bound to, and what it could be bound to
/// (`bindings.list`; also the reply of `bindings.set`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct BindingsReply {
    pub worktree: String,
    pub accounts: Vec<AccountBindings>,
    pub bundles: NamedBindings,
    pub identities: NamedBindings,
    /// Present only when this request explicitly asked the owner to verify a
    /// configured issue-tracker account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<AccountVerification>,
    /// The account and agent access controls this worktree's owners expose
    /// (`connections.act` takes one row back). Empty from an older daemon.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connections: Vec<ConnectionRow>,
}

/// An access control a Connections row can name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionAction {
    Reconnect,
    ReplaceCredential,
    Disconnect,
    Grant,
    Revoke,
    /// What an older peer reads for an action a newer one adds. Never
    /// dispatched: `connections.act` refuses it.
    #[serde(other)]
    Unknown,
}

impl ConnectionAction {
    /// The lower-case phrase shown to a person.
    pub fn label(self) -> &'static str {
        match self {
            Self::Reconnect => "reconnect",
            Self::ReplaceCredential => "replace credential",
            Self::Disconnect => "disconnect",
            Self::Grant => "grant",
            Self::Revoke => "revoke",
            Self::Unknown => "unknown action",
        }
    }
}

/// Who applies a Connections action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionOwnerKind {
    /// The configured provider that holds the account.
    Provider,
    /// The policy owner that decides which agents may use it.
    Policy,
    /// An owner kind this build cannot name; its actions are refused.
    #[serde(other)]
    Unknown,
}

/// Whether one action can be taken on a row, and why not when it cannot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ConnectionActionState {
    pub action: ConnectionAction,
    pub supported: bool,
    /// Why the owner cannot do this here. Present when `supported` is false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// One account or agent-access target and its owner. It never carries a
/// credential value, a URL or a credential path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ConnectionRow {
    pub provider: String,
    pub account: String,
    /// The client that uses the account (`claude`, `linear`, `agents`).
    pub client: String,
    pub owner_kind: ConnectionOwnerKind,
    /// Stable id of the owner that applies this row's actions.
    pub owner: String,
    /// What the row's permission covers (`workspace thegn`, `issue tracker`).
    pub scope: String,
    /// The capabilities inside that scope.
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Every action, supported or explained.
    #[serde(default)]
    pub actions: Vec<ConnectionActionState>,
}

/// `connections.act`: apply one confirmed action to exactly the row the
/// confirmation showed. The daemon rebuilds its inventory and refuses when the
/// identity, owner or scope no longer match. There is no credential field:
/// the owner reads its own store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectionActionReq {
    /// Absolute path of a registered worktree.
    pub worktree: String,
    pub provider: String,
    pub account: String,
    pub client: String,
    pub owner_kind: ConnectionOwnerKind,
    pub owner: String,
    pub scope: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
    pub action: ConnectionAction,
}

impl ConnectionActionReq {
    /// The confirmation for `action` on `row`, as the row was shown.
    pub fn for_row(worktree: &str, row: &ConnectionRow, action: ConnectionAction) -> Self {
        Self {
            worktree: worktree.to_owned(),
            provider: row.provider.clone(),
            account: row.account.clone(),
            client: row.client.clone(),
            owner_kind: row.owner_kind,
            owner: row.owner.clone(),
            scope: row.scope.clone(),
            capabilities: row.capabilities.clone(),
            action,
        }
    }

    /// The selected identity and permission scope, for the confirmation step.
    pub fn summary(&self) -> String {
        let scope = if self.capabilities.is_empty() {
            self.scope.clone()
        } else {
            format!("{} [{}]", self.scope, self.capabilities.join(", "))
        };
        format!(
            "{} {} / {} via {} · {scope}",
            self.action.label(),
            self.provider,
            self.account,
            self.client
        )
    }
}

/// Result of a bounded owner-side check against one configured provider account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AccountVerification {
    pub provider: String,
    pub account: String,
    /// Client implementation which performed the request, for example `linear`.
    pub client: String,
    /// Unix milliseconds when this check completed.
    pub checked_at_ms: i64,
    pub status: AccountVerificationStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AccountVerificationStatus {
    Healthy,
    AuthenticationFailed,
    PermissionDenied,
    NetworkFailure,
    /// Also what an older client reads for a status a newer daemon adds.
    #[serde(other)]
    Unknown,
}

/// Which binding `bindings.set` changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BindingKind {
    Account,
    Bundle,
    Identity,
}

/// `bindings.set`: pin (`name`) or clear (no `name`) a binding. The scope is
/// the worktree's workspace, as in the TUI's pickers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BindingSetReq {
    /// Absolute path of a registered worktree.
    pub worktree: String,
    pub kind: BindingKind,
    /// The provider, for an `account` binding (required there, refused otherwise).
    #[serde(default)]
    pub provider: Option<String>,
    /// The account, bundle or identity to pin. Omitted clears a bundle or
    /// identity; an account cannot be cleared.
    #[serde(default)]
    pub name: Option<String>,
}

/// One registered workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorkspaceInfo {
    /// The repository's main worktree (a plain directory for a non-git workspace).
    pub repo_path: String,
    pub name: String,
    /// `repo` or `dir`.
    pub kind: String,
    /// Unix seconds.
    pub created_at: i64,
    /// Unix seconds of the last activity.
    pub last_active: i64,
}

/// `agents.run`: the Lead starts one lane for an issue. The daemon chooses the
/// path of a new worktree and the command, so no field carries one; any other
/// field is refused. Exactly one of `worktree` and `new_worktree`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentRunReq {
    /// The tracker issue id the lane works on.
    pub issue_id: String,
    /// The registered workspace the issue belongs to.
    pub repo: String,
    /// A `[[pipeline.stages]]` name. Default: the first configured stage.
    #[serde(default)]
    pub stage: Option<String>,
    /// A configured `[[agents]]` name. Default: the stage's agent.
    #[serde(default)]
    pub agent: Option<String>,
    /// Task text added after the stage's own prompt, at most 64 KiB.
    #[serde(default)]
    pub prompt: Option<String>,
    /// The absolute path of a registered worktree to run in.
    #[serde(default)]
    pub worktree: Option<String>,
    /// Create a worktree for the issue and run there.
    #[serde(default)]
    pub new_worktree: bool,
}

/// Reply of `agents.run`: the lane is running.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentRunReply {
    /// Always `running`: the call does not wait for the agent to finish.
    pub status: String,
    pub session_id: String,
    /// The lane's row on the dispatch roster.
    pub dispatch_id: i64,
    pub worktree: String,
    pub branch: String,
    pub stage: String,
}

/// `workspaces.add`: register a repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceAddReq {
    /// A directory on the service host: the repository's main worktree or any
    /// worktree of it. `~` expands; a relative path is refused.
    pub path: String,
}

/// `workspaces.remove`: forget a workspace; its checkouts stay on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceRemoveReq {
    /// The workspace's `repo_path`.
    pub repo: String,
}

/// Reply of `workspaces.remove`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorkspaceRemoveReply {
    pub repo: String,
    /// Sessions of the workspace that were ended.
    pub sessions_killed: usize,
}

/// `worktrees.remove`: close or delete a worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorktreeRemoveReq {
    /// Absolute path of a registered, non-home worktree.
    pub worktree: String,
    /// Delete the checkout from disk. Default: close it and keep the files.
    #[serde(default)]
    pub delete_files: bool,
    /// Delete a checkout that has uncommitted changes, and let a failing
    /// pre-destroy hook not block the removal.
    #[serde(default)]
    pub force: bool,
}

/// Reply of `worktrees.remove`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorktreeRemoveReply {
    pub worktree: String,
    /// The checkout was deleted from disk (otherwise only closed).
    pub deleted_files: bool,
}

/// `worktrees.rename`: rename a worktree's branch and directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorktreeRenameReq {
    /// Absolute path of a registered, non-home worktree.
    pub worktree: String,
    /// The new branch name; made unique among the repository's branches.
    pub to: String,
}

/// Which way a `sidebar.reorder` is meant to move its row. Optional on every
/// request; set by the `move-item-up` / `move-item-down` actions so the action
/// id cannot be used to move the other way. A request that carries it is
/// refused with `bad_request` unless the placement really moves the row that
/// way (and refused when it moves it nowhere).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReorderDirection {
    Up,
    Down,
}

/// `sidebar.reorder`: place one sidebar row in the manual order. The target run
/// is always explicit, so a request never depends on the sidebar's current sort.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SidebarReorderReq {
    /// A worktree, into a folder or the loose list.
    Worktree {
        /// Absolute path of a registered worktree.
        worktree: String,
        /// Land before this worktree (which must be in the target run); absent
        /// lands at the end of the run.
        #[serde(default)]
        before: Option<String>,
        /// The target run: a folder's name in the worktree's repository, or
        /// absent for the loose list.
        #[serde(default)]
        folder: Option<String>,
        /// The direction this placement must move the row, if the caller pins
        /// one (see [`ReorderDirection`]); only within one run, so it cannot
        /// be combined with a change of folder.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        direction: Option<ReorderDirection>,
    },
    /// A folder, among its repository's folders.
    Folder {
        /// The repository's `repo_path`.
        repo: String,
        /// The folder to move.
        folder: String,
        /// Land before this folder; absent lands last.
        #[serde(default)]
        before: Option<String>,
        /// The direction this placement must move the folder, if pinned.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        direction: Option<ReorderDirection>,
    },
    /// A workspace, among all workspaces.
    Workspace {
        /// The workspace's `repo_path`.
        repo: String,
        /// Land before this workspace; absent lands last.
        #[serde(default)]
        before: Option<String>,
        /// The direction this placement must move the workspace, if pinned.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        direction: Option<ReorderDirection>,
    },
}

impl SidebarReorderReq {
    /// The path an authorization check and its audit record name: the worktree,
    /// or the repository for a folder or workspace move. Every transport uses
    /// this one rule, so the audit resource never depends on how a call came in.
    #[must_use]
    pub fn target(&self) -> &str {
        match self {
            Self::Worktree { worktree, .. } => worktree,
            Self::Folder { repo, .. } | Self::Workspace { repo, .. } => repo,
        }
    }
}

/// `pool.target_adjust`: move a provider workspace's warm-spare target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PoolTargetReq {
    /// Absolute path of a registered provider (remote) worktree.
    pub worktree: String,
    /// The signed step; the result is clamped to `0..=8`.
    pub delta: i64,
}

/// Reply of `pool.target_adjust`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PoolTargetReply {
    /// The target now in force, in spare environments.
    pub target: u32,
}

/// `notify.mark_read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NotifyMarkReadReq {
    /// The notification's id, as the inbox lists it.
    pub id: i64,
}

/// `notify.mark_all_read`: clear the inbox. With `worktree` it clears what that
/// worktree's repository inbox shows (the rows tagged with its worktrees, the
/// untagged ones and those of paths no workspace knows); without it, every row.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NotifyMarkAllReadReq {
    /// A registered worktree whose repository scopes the clear.
    #[serde(default)]
    pub worktree: Option<String>,
}

// --- info and PR queue rows (native-client lane V1) ----------------------------
//
// `info.get` (the Info screen's report), `pr_queue.add` and `pr_queue.refresh`.
// The two PR queue requests refuse unknown fields: both reach a forge.

/// `info.get`: which registered workspace or worktree to describe. At least
/// one is required; a daemon has no working directory to default to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InfoQuery {
    /// A registered workspace: its slug, name or absolute repository path.
    #[serde(default)]
    pub workspace: Option<String>,
    /// A registered worktree: its absolute path or its branch.
    #[serde(default)]
    pub worktree: Option<String>,
}

/// The Info report for one target. `report` is the document `thegn info
/// --json` prints (`INFO_SCHEMA` 1: every value carries the layer that set it,
/// or says it was not measured or is unknown). A caller that is not the local
/// admin gets a subset: the facts withheld are named in `redacted`, never
/// silently dropped.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct InfoReply {
    /// The report layout version (`report.schema`).
    pub schema: u32,
    /// The report document.
    pub report: serde_json::Value,
    /// Field keys and section names withheld from this caller.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub redacted: Vec<String>,
}

/// `pr_queue.add`: queue a pull request on a registered worktree's repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PrQueueAddReq {
    /// Absolute path of a registered worktree. Without `pr`, the pull request
    /// open for the branch this worktree is on.
    pub worktree: String,
    /// An explicit pull request number. The worktree is bound to the queue row
    /// only when it is on that pull request's head branch; any other
    /// worktree is refused, never silently left unbound.
    #[serde(default)]
    pub pr: Option<u64>,
}

/// What `pr_queue.add` queued.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PrQueueAddReply {
    /// The repository root the row is filed under.
    pub repo_root: String,
    pub number: u64,
    /// The pull request's head branch.
    pub branch: String,
    /// The pull request's base branch.
    pub base_branch: String,
}

/// `shares.start`: start an ingress share the service supervises.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShareStartReq {
    /// Absolute path of a registered worktree.
    pub worktree: String,
    /// The worktree-local TCP port to expose.
    pub port: u16,
    /// Reach intent: `public`, `team` or `peer`. Omitted uses `[share] provider`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reach: Option<String>,
}

/// Reply of `shares.start`. The share is still coming up: its URL arrives on
/// the `shares` topic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ShareStartReply {
    pub worktree: String,
    pub port: u16,
    /// The provider that was selected (`bore`, `frp`, `tailscale`, `iroh`).
    pub provider: String,
    /// Whether the share is reachable from the public internet.
    pub public: bool,
}

/// `shares.stop`: stop service-supervised shares on a worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShareStopReq {
    /// Absolute path of a registered worktree.
    pub worktree: String,
    /// One port; omitted stops every share on the worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
}

/// Reply of `shares.stop`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ShareStopReply {
    /// Ports whose share is gone and whose record was removed.
    #[serde(default)]
    pub stopped: Vec<u16>,
    /// Ports whose tunnel is still tearing down; the `shares` topic reports
    /// the end.
    #[serde(default)]
    pub stopping: Vec<u16>,
    /// Ports whose tunnel could not be stopped; stop again to retry.
    #[serde(default)]
    pub failed: Vec<u16>,
    /// One line for a status bar.
    #[serde(default)]
    pub message: String,
}

/// `forwards.add`: forward a sandbox port to a host port from the service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ForwardAddReq {
    /// Absolute path of a registered worktree with a running sandbox.
    pub worktree: String,
    /// The port inside the sandbox.
    pub container_port: u16,
}

/// Reply of `forwards.add`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ForwardAddReply {
    pub worktree: String,
    pub container_port: u16,
    /// The host port that was bound.
    pub host_port: u16,
    pub url: String,
    /// Whether the host port differs from the container port.
    pub remapped: bool,
}

/// `forwards.remove`: remove a service-supervised forward.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ForwardRemoveReq {
    /// Absolute path of a registered worktree.
    pub worktree: String,
    pub container_port: u16,
}

/// Reply of `forwards.remove`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ForwardRemoveReply {
    /// Whether a forward was running and was removed.
    pub removed: bool,
}

/// `pr_queue.refresh`: start one refresh pass over a repository's queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PrQueueRefreshReq {
    /// Absolute path of a registered repository or one of its worktrees.
    pub repo: String,
}

/// The outcome of asking for a refresh pass. The pass runs in the daemon after
/// the reply; its result is the queue itself (`pr_queue.list`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PrQueueRefreshReply {
    /// The effective policy for this repository enables the queue. When
    /// `false` nothing ran.
    pub configured: bool,
    /// A pass was started by this call.
    pub started: bool,
    /// A pass for this repository was already running; this call joined it
    /// instead of starting a second.
    pub already_running: bool,
    /// This daemon does not own the PR queue's producer (a terminal UI drives
    /// the queue, or the daemon's headless producers are off): nothing was
    /// started, so the queue is never driven twice at the forge.
    #[serde(default)]
    pub driven_by_ui: bool,
    /// A pass for this repository finished too recently; nothing was started.
    /// Ask again after this many milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorktreeQuery {
    pub worktree: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct StageBody {
    pub worktree: String,
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CommitBody {
    pub worktree: String,
    pub message: String,
    /// Refuse (`failed_precondition`) unless the staged index is this tree, as
    /// `panel:<wt>:git` reported it. Absent commits whatever is staged.
    #[serde(default)]
    pub expected_index_tree: Option<String>,
}

/// POST body for the merge add/clear verbs — scoped to one worktree's repo.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MergeBody {
    pub worktree: String,
}

/// `?repo=/absolute/repository/root` — read the persisted PR queue for one repo.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PrQueueQuery {
    pub repo: String,
}

/// Query params for `issues.list` — a subset of `IssueFilter` a supervisor
/// filters a batch by, plus optional repo context. Statuses is a
/// comma-separated list of the snake_case status ids (`todo,in_progress`), or
/// `open` for backlog, todo, and in-progress issues; `state` aliases `status`.
/// Unknown query parameters and status names are rejected. `repo`, when
/// present, applies that repository's `[issues]` overlay (a filesystem path on
/// the daemon host).
/// `team` selects a Linear team key or ID within the configured team pin;
/// `label` accepts comma-separated Linear label names and matches any supplied
/// name. Cursor continuation is currently unsupported by the daemon route.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IssuesQuery {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub team: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    /// Reserved continuation cursor; nonempty values are currently rejected.
    #[serde(default)]
    pub cursor: Option<String>,
    /// Filesystem path on the daemon host used to apply a repo's `[issues]` overlay.
    #[serde(default)]
    pub repo: Option<String>,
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

/// A worktree's pinned sandbox profile; `profile` is null when nothing is
/// pinned (the configured policy applies).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SandboxProfileReply {
    /// The worktree path the pin belongs to.
    pub worktree: String,
    /// The pinned profile's wire name, or null when inheriting.
    pub profile: Option<String>,
}

/// Query parameters for `ci.logs`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CiLogsQuery {
    #[serde(default)]
    pub worktree: String,
    pub run: String,
    pub job: String,
    pub tail_lines: Option<usize>,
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

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionSearchQuery {
    pub query: String,
    #[serde(default = "default_search_scope")]
    pub scope: String,
    #[serde(default)]
    pub regex: bool,
    pub worktree: Option<String>,
}

fn default_search_scope() -> String {
    "workspace".to_string()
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

#[cfg(test)]
mod program_tests {
    use super::*;

    /// Old clients and daemons never send or know `program`/`parent_session`;
    /// both stay absent on the wire and default on the way in.
    #[test]
    fn worktree_create_reply_only_adds_warnings_to_the_worktree() {
        let worktree = WorktreeInfo {
            id: "w1".into(),
            path: "/w/new".into(),
            branch: "feature-x".into(),
            repo_root: "/r".into(),
            location: String::new(),
            created_at: 9,
        };
        let clean = WorktreeCreateReply {
            worktree: worktree.clone(),
            warnings: Vec::new(),
        };
        // Byte-for-byte the reply that predates `warnings`.
        assert_eq!(
            serde_json::to_string(&clean).unwrap(),
            serde_json::to_string(&worktree).unwrap()
        );

        let kinds = [
            (WorktreeCreateWarningKind::Submodules, "submodules"),
            (WorktreeCreateWarningKind::IssueLink, "issue_link"),
            (WorktreeCreateWarningKind::Folder, "folder"),
            (
                WorktreeCreateWarningKind::PostCreateHook,
                "post_create_hook",
            ),
        ];
        let warned = WorktreeCreateReply {
            worktree: worktree.clone(),
            warnings: kinds.iter().map(|(kind, _)| (*kind).into()).collect(),
        };
        let wire = serde_json::to_value(&warned).unwrap();
        for (index, (kind, name)) in kinds.iter().enumerate() {
            assert_eq!(
                wire["warnings"][index],
                serde_json::json!({ "kind": name, "message": kind.message() })
            );
        }
        // An older client reads the new reply as the worktree it always was.
        assert_eq!(
            serde_json::from_value::<WorktreeInfo>(wire.clone()).unwrap(),
            worktree
        );
        assert_eq!(
            serde_json::from_value::<WorktreeCreateReply>(wire).unwrap(),
            warned
        );
        // This client reads an older daemon's reply, and a newer daemon's kind.
        let mut other = serde_json::to_value(&worktree).unwrap();
        assert_eq!(
            serde_json::from_value::<WorktreeCreateReply>(other.clone()).unwrap(),
            clean
        );
        other["warnings"] = serde_json::json!([{ "kind": "later", "message": "m" }]);
        assert_eq!(
            serde_json::from_value::<WorktreeCreateReply>(other)
                .unwrap()
                .warnings[0]
                .kind,
            WorktreeCreateWarningKind::Unknown
        );
    }

    #[test]
    fn the_new_open_fields_are_additive_on_the_wire() {
        let old: OpenSpec = serde_json::from_str(r#"{"argv":["sh"],"rows":24,"cols":80}"#).unwrap();
        assert_eq!((old.program, old.parent_session), (None, None));
        let json = serde_json::to_value(OpenSpec {
            argv: vec!["sh".into()],
            ..Default::default()
        })
        .unwrap();
        assert!(json.get("program").is_none() && json.get("parent_session").is_none());

        let tui: OpenSpec = serde_json::from_str(
            r#"{"argv":[],"rows":24,"cols":80,"program":"tui","parent_session":"s1"}"#,
        )
        .unwrap();
        assert_eq!(tui.program, Some(SessionProgram::Tui));
        assert_eq!(tui.parent_session.as_deref(), Some("s1"));

        // The provenance marker belongs to the server: a request can neither
        // carry it nor learn of it.
        let claimed: OpenSpec =
            serde_json::from_str(r#"{"argv":["sh"],"rows":24,"cols":80,"remote_composed":true}"#)
                .unwrap();
        assert!(!claimed.remote_composed);
        let marked = serde_json::to_value(OpenSpec {
            remote_composed: true,
            ..Default::default()
        })
        .unwrap();
        assert!(marked.get("remote_composed").is_none());
        assert!(
            serde_json::from_str::<OpenSpec>(r#"{"argv":[],"rows":1,"cols":1,"program":"sh"}"#)
                .is_err(),
            "an unknown program is a decode error, never a guess"
        );
        let info: SessionInfo = serde_json::from_str(
            r#"{"id":"s","worktree":null,"program":"sh","cwd":null,"rows":1,"cols":1,
                "created_at_ms":0,"attached_clients":0,"lease_expires_at":null}"#,
        )
        .unwrap();
        assert_eq!(info.parent_session, None);
    }

    #[test]
    fn the_program_env_allowlist_is_terminal_identity_only() {
        assert_eq!(
            SESSION_PROGRAM_ENV_ALLOWLIST,
            [
                "TERM",
                "COLORTERM",
                "LC_CTYPE",
                "TERM_PROGRAM",
                "THEGN_PROBE_MS"
            ]
        );
    }
}

#[cfg(test)]
mod info_pr_queue_tests {
    use super::*;

    #[test]
    fn info_query_is_all_optional_and_refuses_unknown_fields() {
        let empty: InfoQuery = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, InfoQuery::default());
        let both: InfoQuery =
            serde_json::from_str(r#"{"workspace":"app","worktree":"/repo/wt"}"#).unwrap();
        assert_eq!(both.workspace.as_deref(), Some("app"));
        assert_eq!(both.worktree.as_deref(), Some("/repo/wt"));
        assert!(serde_json::from_str::<InfoQuery>(r#"{"cwd":"/x"}"#).is_err());
    }

    #[test]
    fn info_reply_names_what_it_withheld_and_omits_an_empty_list() {
        let full = serde_json::to_value(InfoReply {
            schema: 1,
            report: serde_json::json!({"schema": 1}),
            redacted: Vec::new(),
        })
        .unwrap();
        assert!(full.get("redacted").is_none(), "nothing withheld: no key");
        let cut = serde_json::to_value(InfoReply {
            schema: 1,
            report: serde_json::json!({"schema": 1}),
            redacted: vec!["settings".into()],
        })
        .unwrap();
        assert_eq!(cut["redacted"], serde_json::json!(["settings"]));
        // An older daemon's reply has no `redacted`: it reads as nothing withheld.
        let old: InfoReply = serde_json::from_str(r#"{"schema":1,"report":{}}"#).unwrap();
        assert!(old.redacted.is_empty());
    }

    #[test]
    fn pr_queue_add_takes_an_optional_number_and_refuses_unknown_fields() {
        let current: PrQueueAddReq = serde_json::from_str(r#"{"worktree":"/repo/wt"}"#).unwrap();
        assert_eq!((current.worktree.as_str(), current.pr), ("/repo/wt", None));
        let numbered: PrQueueAddReq =
            serde_json::from_str(r#"{"worktree":"/repo/wt","pr":42}"#).unwrap();
        assert_eq!(numbered.pr, Some(42));
        assert!(
            serde_json::from_str::<PrQueueAddReq>(r#"{"worktree":"/w","base":"main"}"#).is_err(),
            "an unknown field must not be silently ignored on a forge call"
        );
        assert!(serde_json::from_str::<PrQueueAddReq>(r#"{"pr":1}"#).is_err());
    }

    #[test]
    fn pr_queue_refresh_requires_a_repo_and_refuses_unknown_fields() {
        let req: PrQueueRefreshReq = serde_json::from_str(r#"{"repo":"/repo"}"#).unwrap();
        assert_eq!(req.repo, "/repo");
        assert!(serde_json::from_str::<PrQueueRefreshReq>("{}").is_err());
        assert!(
            serde_json::from_str::<PrQueueRefreshReq>(r#"{"repo":"/r","force":true}"#).is_err()
        );
        let reply = serde_json::to_value(PrQueueRefreshReply {
            configured: true,
            started: false,
            already_running: true,
            driven_by_ui: false,
            retry_after_ms: None,
        })
        .unwrap();
        assert_eq!(
            reply,
            serde_json::json!({"configured": true, "started": false,
                "already_running": true, "driven_by_ui": false})
        );
        // An older daemon's reply has neither gate field: they read as clear.
        let old: PrQueueRefreshReply =
            serde_json::from_str(r#"{"configured":true,"started":true,"already_running":false}"#)
                .unwrap();
        assert!(!old.driven_by_ui && old.retry_after_ms.is_none());
        let cooling = serde_json::to_value(PrQueueRefreshReply {
            configured: true,
            started: false,
            already_running: false,
            driven_by_ui: false,
            retry_after_ms: Some(12_000),
        })
        .unwrap();
        assert_eq!(cooling["retry_after_ms"], 12_000);
    }
}
