//! Control-plane domain model: auth scopes, token/pairing-URL formats, and
//! relay-lease timing math.
//!
//! Everything here is **pure** (no I/O, no clock, no crypto) so the security
//! decisions are exhaustively unit-tested: hashing happens in `thegn-svc`
//! (which has the CSPRNG + hasher), the store persists opaque strings
//! (`thegn_core::store::ControlStore`), and every time-dependent function takes an
//! injected `now_ms`.

use serde::{Deserialize, Serialize};

// --- scopes -----------------------------------------------------------------

/// One capability a control-API token can hold.
///
/// `Git` deliberately does **not** imply `Write` (a phone that can commit must
/// not be able to type into a terminal) and vice versa; `Exec` is a third such
/// independent silo (a client that can trigger pre-declared launches need not be
/// able to type into terminals, and vice versa). All three imply `Read`.
/// `Admin` implies everything. `MergeAdd` is deliberately narrower than the
/// usual implication lattice: it does not imply `Read`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    /// List sessions/worktrees/leases, snapshots, the event feed.
    Read,
    /// Send terminal input, resize/split/record/kill sessions, open worktrees, and
    /// mutate issues, dispatches and notifications. (There is no browser surface in v1.)
    Write,
    /// Stage/commit through the GitBackend seam.
    Git,
    /// Enqueue one registered remote worktree on its owning host. This is a
    /// deliberately single-verb grant used by provisioned environments; it
    /// cannot stage, commit, list queues, or clear queues.
    #[serde(rename = "merge_add")]
    MergeAdd,
    /// Launch a pre-declared `[[presets]]` shape into a workspace
    /// (`open --preset`). Runs configured commands — its own tier so an
    /// `open`/`write` token cannot execute launches, and vice versa.
    Exec,
    /// Pairing management, daemon shutdown.
    Admin,
    /// A scope introduced by a newer daemon. It is never an authorization
    /// grant in this version. Decode-only: left out of the published schemas
    /// (a plugin or client cannot ask for it), so the plugin API wire
    /// snapshot does not move.
    #[serde(other)]
    #[schemars(skip)]
    Unknown,
}

/// Label payload for a provider-injected `route_to_host` return token.
///
/// This is deliberately part of the shared control model because both HTTP and
/// gRPC must enforce the same resource boundary before calling the daemon. The
/// token's scope permits the `merge.add` verb; this binding limits that verb to
/// the one opaque worktree identifier provisioned into the remote environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteToHostTokenBinding {
    pub owner: String,
    pub worktree: String,
}

/// Reserved label prefix for provider-injected route-to-host tokens.
pub const ROUTE_TO_HOST_TOKEN_LABEL_PREFIX: &str = "route-to-host:";

impl RouteToHostTokenBinding {
    pub fn label(&self) -> String {
        format!(
            "{ROUTE_TO_HOST_TOKEN_LABEL_PREFIX}{}",
            serde_json::to_string(self).expect("route-to-host token binding serializes")
        )
    }

    /// `None` means this is not a route-to-host token. A malformed prefixed
    /// label intentionally remains distinguishable from an ordinary token so
    /// it can fail closed at the authorization boundary.
    pub fn parse_label(label: &str) -> Option<Result<Self, serde_json::Error>> {
        label
            .strip_prefix(ROUTE_TO_HOST_TOKEN_LABEL_PREFIX)
            .map(serde_json::from_str)
    }
}

/// Whether an authenticated scope/label pair may use `merge.add` for
/// `worktree`.
///
/// Git and local-admin callers retain their ordinary authority. A token that
/// carries the deliberately narrow `MergeAdd` scope must also carry the
/// reserved provider binding label; generic or malformed labels fail closed.
pub fn route_to_host_token_allows_worktree(scopes: ScopeSet, label: &str, worktree: &str) -> bool {
    match RouteToHostTokenBinding::parse_label(label) {
        // Ordinary Git/Admin callers are not route credentials. In particular,
        // local admin holds the universe (including `MergeAdd`), so testing only
        // for the absence of the narrow bit would incorrectly lock out the
        // daemon's trusted local client. A naked `MergeAdd` grant still fails
        // closed because it has neither broader authority.
        None => scopes.contains(Scope::Git) || scopes.contains(Scope::Admin),
        Some(Ok(binding)) => binding.worktree == worktree,
        Some(Err(_)) => false,
    }
}

impl Scope {
    pub fn as_str(&self) -> &'static str {
        match self {
            Scope::Read => "read",
            Scope::Write => "write",
            Scope::Git => "git",
            Scope::MergeAdd => "merge_add",
            Scope::Exec => "exec",
            Scope::Admin => "admin",
            Scope::Unknown => "unknown",
        }
    }

    fn bit(self) -> u8 {
        match self {
            Scope::Read => 1,
            Scope::Write => 2,
            Scope::Git => 4,
            Scope::MergeAdd => 32,
            Scope::Admin => 8,
            Scope::Unknown => 0,
            Scope::Exec => 16,
        }
    }
}

/// A set of scopes, stored in the DB as csv (`"read,git"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScopeSet(u8);

impl ScopeSet {
    pub fn empty() -> Self {
        ScopeSet(0)
    }

    pub fn of(scopes: &[Scope]) -> Self {
        let mut s = ScopeSet(0);
        for sc in scopes {
            s.insert(*sc);
        }
        s
    }

    pub fn insert(&mut self, scope: Scope) {
        self.0 |= scope.bit();
    }

    pub fn contains(&self, scope: Scope) -> bool {
        self.0 & scope.bit() != 0
    }

    /// Parse the csv storage form. Unknown names are ignored (never an escalation:
    /// dropping a name can only *narrow* the grant), so old builds reading a newer
    /// DB degrade safely.
    pub fn parse(csv: &str) -> ScopeSet {
        let mut s = ScopeSet(0);
        for part in csv.split(',') {
            match part.trim() {
                "read" => s.insert(Scope::Read),
                "write" => s.insert(Scope::Write),
                "git" => s.insert(Scope::Git),
                "merge_add" => s.insert(Scope::MergeAdd),
                "exec" => s.insert(Scope::Exec),
                "admin" => s.insert(Scope::Admin),
                _ => {}
            }
        }
        s
    }

    /// The csv storage form, in canonical order.
    pub fn to_csv(&self) -> String {
        let mut out = Vec::new();
        for sc in [
            Scope::Read,
            Scope::Write,
            Scope::Git,
            Scope::MergeAdd,
            Scope::Exec,
            Scope::Admin,
        ] {
            if self.contains(sc) {
                out.push(sc.as_str());
            }
        }
        out.join(",")
    }

    /// Does this grant satisfy a verb needing `need`? The implication lattice:
    /// `Admin` ⊇ all; `Write` ⊇ `Read`; `Git` ⊇ `Read`; `Exec` ⊇ `Read`; `Git`,
    /// `Write` and `Exec` are mutually independent. `MergeAdd` is a single-verb
    /// capability and grants no read surface.
    pub fn allows(&self, need: Scope) -> bool {
        if need == Scope::Unknown {
            return false;
        }
        if self.contains(Scope::Admin) {
            return true;
        }
        match need {
            Scope::Read => {
                self.0
                    & (Scope::Read.bit()
                        | Scope::Write.bit()
                        | Scope::Git.bit()
                        | Scope::Exec.bit())
                    != 0
            }
            Scope::Write => self.contains(Scope::Write),
            Scope::Git => self.contains(Scope::Git),
            // Existing Git-scoped clients retain merge enqueue access, while a
            // provisioned return token can hold only this narrower grant.
            Scope::MergeAdd => self.contains(Scope::MergeAdd) || self.contains(Scope::Git),
            Scope::Exec => self.contains(Scope::Exec),
            Scope::Admin => false,
            Scope::Unknown => false,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0 == 0
    }

    /// The intersection of two grants — the clamp-only primitive the MCP-serve
    /// ceiling resolution is built from.
    #[must_use]
    pub fn intersect(self, other: ScopeSet) -> ScopeSet {
        ScopeSet(self.0 & other.0)
    }

    /// Every scope, the widest possible grant (the base a config ceiling clamps
    /// down from). `Admin` is inert on the MCP surface — the catalog forbids
    /// admin caps there — but included so the base is the true universe.
    pub fn universe() -> ScopeSet {
        ScopeSet::of(&[
            Scope::Read,
            Scope::Write,
            Scope::Git,
            Scope::MergeAdd,
            Scope::Exec,
            Scope::Admin,
        ])
    }
}

/// Which config level determined the effective MCP-serve scope set — reported at
/// server start and by `thegn doctor` so an operator can see *what* narrowed the
/// grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeClamp {
    /// Nothing configured and no flag: the safe built-in default applies.
    Default,
    /// The global `[mcp.serve] scopes` ceiling.
    Global,
    /// The active profile overlay (`[profiles.<p>.mcp_serve] scopes`).
    Profile,
    /// The workspace overlay (`[workspace.<slug>.mcp_serve] scopes`).
    Workspace,
    /// The `--scopes` invocation flag.
    Flag,
}

impl ScopeClamp {
    pub fn as_str(self) -> &'static str {
        match self {
            ScopeClamp::Default => "default",
            ScopeClamp::Global => "global [mcp.serve]",
            ScopeClamp::Profile => "profile overlay",
            ScopeClamp::Workspace => "workspace overlay",
            ScopeClamp::Flag => "--scopes flag",
        }
    }
}

/// Resolve the scope set `thegn mcp serve` grants, **clamp-only**: the global
/// ceiling, then the profile overlay, then the workspace overlay, then the
/// `--scopes` flag — each `Some` level intersects the running set, so an inner
/// level can only ever narrow the outer one, never widen it.
///
/// Each argument is `Some(set)` when that level is present and `None` when it is
/// absent (an absent level does not participate). A present-but-unparseable
/// level is the caller's `Some(ScopeSet::empty())` — **fail-closed**: it clamps
/// the grant to nothing rather than widening it. When no level is present at all
/// (and no flag), the safe `default_when_unset` applies (today's `read`).
///
/// Returns the effective set and the innermost level that narrowed it — the
/// "clamped by" the operator sees. When levels are present but none narrows
/// (each grants every scope), the outermost present level is reported:
/// [`ScopeClamp::Default`] means only that nothing was configured.
pub fn resolve_serve_scopes(
    global: Option<ScopeSet>,
    profile: Option<ScopeSet>,
    workspace: Option<ScopeSet>,
    flag: Option<ScopeSet>,
    default_when_unset: ScopeSet,
) -> (ScopeSet, ScopeClamp) {
    let levels = [
        (global, ScopeClamp::Global),
        (profile, ScopeClamp::Profile),
        (workspace, ScopeClamp::Workspace),
        (flag, ScopeClamp::Flag),
    ];
    if levels.iter().all(|(s, _)| s.is_none()) {
        return (default_when_unset, ScopeClamp::Default);
    }
    let mut eff = ScopeSet::universe();
    // `None` until a level actually narrows the running set; the outermost
    // present level is the fallback so a configured-but-non-narrowing grant
    // (e.g. all six scopes) is never misreported as the built-in `Default`.
    let mut narrowed_by = None;
    let mut outermost_present = None;
    for (level, which) in levels {
        if let Some(s) = level {
            outermost_present.get_or_insert(which);
            let narrowed = eff.intersect(s);
            if narrowed != eff {
                narrowed_by = Some(which);
            }
            eff = narrowed;
        }
    }
    let clamp = narrowed_by
        .or(outermost_present)
        .expect("at least one level is present here");
    (eff, clamp)
}

/// Every control-API verb, for the verb→scope table. Adapters (HTTP handlers,
/// gRPC methods, CLI) MUST route their scope checks through [`required_scope`]
/// so the policy lives in exactly one tested place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Verb {
    ListSessions,
    /// Search retained terminal output across daemon sessions.
    SearchSessions,
    /// Read the provider-backed fleet inventory and estimate.
    FleetList,
    /// Read one worktree's remote sandbox health (provider state, lifetime,
    /// cost, one read-only probe exec). Read scope; never wakes a sleeping sandbox.
    EnvStatus,
    /// Inspect the fresh placement plan and last recorded decision for a worktree.
    PlacementInspect,
    /// Move one persisted worktree presentation between profile stores. This
    /// is deliberately a CLI-only admin operation, not a daemon route.
    MigrateSession,
    ListWorktrees,
    OpenSession,
    /// Fork a live daemon or recorded harness session into a new process.
    ForkSession,
    Attach,
    Detach,
    SendInput,
    Resize,
    Snapshot,
    LayoutRead,
    LayoutWrite,
    SessionModel,
    ApplyLayout,
    SubscribeLayout,
    KillSession,
    OpenWorktree,
    /// Queue a validated worktree/file target for the owning compositor to
    /// hand off to its locally configured editor.
    OpenEditor,
    /// Fetch one preview URL with the bounded, credential-free host executor.
    PreviewFetch,
    /// Block until a session reaches a state — observes only.
    Wait,
    /// Create a sibling pane/session — a write-side effect like `OpenSession`.
    Split,
    /// Launch a pre-declared `[[presets]]` shape into a workspace
    /// (`open --preset`). Name-only on the wire — argv/env/cwd resolve from the
    /// receiving instance's own config, never the payload.
    LaunchPreset,
    /// Read the daemon's configured launch-menu entries.
    LaunchCatalog,
    /// Launch a daemon-configured launch-menu entry by opaque id.
    LaunchOpen,
    /// Start/stop/query a daemon-side asciicast recording of a session — a
    /// write-side effect (mutates daemon state and the filesystem).
    RecordSession,
    GitStatus,
    GitStage,
    GitCommit,
    MergeList,
    MergeAdd,
    MergeClear,
    /// Read the merged calendar over a date window.
    CalendarEvents,
    /// Read the resolved world clocks.
    CalendarClocks,
    Events,
    /// Follow named, revisioned view topics over `GET /v1/views`.
    ViewsSubscribe,
    /// Read one view topic's current body.
    ViewsGet,
    LeaseStatus,
    Me,
    /// The service's greeting (server label, protocol version, features, the
    /// caller's scopes) as one unary call, so a client can read what a stream's
    /// `Hello` carries without opening a stream.
    Hello,
    /// Read the native action registry with its audited routes.
    ActionsList,
    /// Dispatch one audited native action through its existing capability.
    ActionsInvoke,
    /// Exchange the caller's bearer credential for a single-use, short-lived
    /// WebSocket ticket carrying the same scopes (browser clients cannot set
    /// an `Authorization` header on a WebSocket).
    WsTicket,
    IssuePairing,
    ListPairings,
    RevokePairing,
    ApprovePairing,
    Shutdown,
    /// Read a worktree's cached PR status (the PR panel's header row).
    PrStatus,
    /// Read a repository's persisted PR queue and cached display facts.
    PrQueueList,
    /// Read cached CI run metadata for a worktree.
    CiRuns,
    /// Read bounded, redacted cached CI job logs.
    CiLogs,
    /// Re-run a provider CI run.
    CiRerun,
    /// Cancel a provider CI run.
    CiCancel,
    /// Trigger a provider workflow.
    CiTrigger,
    /// Push a notification into the tray (`thegn notify push` over the API).
    NotifyPush,
    /// Produce a redacted debug support bundle (`thegn doctor bundle`). A
    /// caller-local CLI operator verb, never a remote control or tool route.
    DoctorBundle,
    /// Store a secret value into the broker (keyring/file), returning a ref.
    SecretSet,
    /// Remove a stored secret.
    SecretRm,
    /// List configured secret refs and their backends (names only, no values).
    SecretList,
    /// Migrate plaintext literal secrets out of config into the store.
    SecretMigrate,
    /// Summarize configured secret refs with backend + last probe outcome.
    SecretAudit,
    /// Rotate a managed SSH key across its scope's live instances.
    SecretSshRotate,
    /// Read the mcp-proxy hub's per-upstream state (`thegn mcp status`).
    McpProxyStatus,
    /// Re-read config and reconcile the mcp-proxy hub's upstreams
    /// (`thegn mcp reload`). Write-scoped: a read-only client must not be able
    /// to flip which upstream tools an agent can reach.
    McpProxyReload,
    /// Read the UI process's per-plugin dispatcher, queue and provider-bridge
    /// counters (`plugins.status`).
    PluginsStatus,
    /// List projects (grouping of workspaces) with member counts.
    ProjectList,
    /// Create a project.
    ProjectCreate,
    /// Rename a project.
    ProjectRename,
    /// Delete a project (refused while non-empty unless forced).
    ProjectRemove,
    /// Assign (or unassign) a workspace's project membership.
    ProjectAssign,
    /// Batched cross-repo feature creation: one linked branch name + a worktree
    /// in each of a project's member repos (`thegn wt new --project`).
    ProjectNewFeature,
    // --- agent orchestration (THE-57) ---------------------------------------
    /// List tracker issues (filtered) — observes the board.
    IssuesList,
    /// Read one tracker issue with its detail/comments.
    IssuesGet,
    /// Create a tracker issue with the configured account.
    IssuesCreate,
    /// Apply a patch (status/assignee/…) to a tracker issue — a write into an
    /// external system on the user's credentials.
    IssuesUpdate,
    /// Post a comment on a tracker issue — likewise a credentialed write.
    IssuesComment,
    /// List the durable agent-dispatch roster.
    DispatchesList,
    /// Record a new dispatch on the roster.
    DispatchesPut,
    /// Launch and durably track one configured worker through the native agent path.
    AgentDispatch,
    /// Launch one headless sandboxed worker and record its dispatch row.
    AgentRun,
    /// Advance a dispatch's status on the roster.
    DispatchesSetStatus,
    /// Report whether a roster row's handoff artifact is real — exists in the
    /// worktree and is tracked by git. Observes only.
    DispatchesVerify,
    /// Block until an active roster row's session exits. Observes only.
    DispatchesWait,
    /// File a worker's structured handoff report on a roster row — writes to
    /// the local DB (thegn's own data). CLI-only (local SQLite).
    DispatchesReport,
    /// Append a progress note to a dispatch row's queue — writes to the local
    /// DB. CLI-only.
    DispatchesNote,
    /// Read status digests for roster rows with reports and notes — observes
    /// only. CLI-only.
    DispatchesStatus,
    /// Create a worktree (optionally from an issue) — writes to git + the fs.
    WorktreeCreate,
    /// Assign or clear a worktree's repo-local sidebar folder.
    FolderAssign,
    /// Read a worktree's pinned sandbox profile (read-only).
    WorktreeSandboxProfile,
    /// Pin or clear a worktree's sandbox profile (host-owned; admin only).
    WorktreeSandboxProfileSet,
    /// List configured zones and the selected workspace's current membership.
    ZonesList,
    /// Assign or clear a workspace's zone.
    ZoneAssign,
    /// Run a workspace text/structural search (read-only; `thegn search`).
    SearchQuery,
    /// Apply a workspace search-and-replace through the guarded write path
    /// (`thegn search --replace … --apply`).
    SearchReplace,
    /// Enumerate remote-host candidates from a mesh VPN (`thegn host discover`).
    /// Observes only — reads the local tailnet client, writes nothing.
    HostDiscover,
    /// List thegn's containers across detected backends (owned + foreign, the
    /// foreign ones read-only). Observes only.
    ContainersList,
    /// Lifecycle on an OWNED container: stop/start/restart/logs. Structurally
    /// owned-only (`sandbox_manage`); write-side effect.
    ContainersControl,
    /// Owned-estate cleanup: `sandbox gc` + `sandbox prune`. Destructive and
    /// estate-wide — admin, the same tier as daemon shutdown.
    ContainersPrune,
    /// Render a worktree's ranked, budgeted repo map from the entity index —
    /// observes only (`thegn map`, the `semantic.map` MCP tool).
    SemanticMap,
    /// Read a worktree's blast-radius (changed entities + callers + risk) from
    /// the persisted semantic graph — observes only (`semantic.blast_radius`).
    SemanticBlastRadius,
    /// List discovered coding-agent sessions from each harness's local store —
    /// observes local transcripts only (read), never spends tokens.
    AgentSessions,
    /// The effective launch view of every `[[agents]]`/`[[tools]]` entry and
    /// pipeline stage (harness, model, env keys, permissions) — config-derived
    /// (read), no process is started.
    AgentList,
    /// List trusted global/profile automation rules and recent outcomes.
    AutomationsList,
    /// Purely evaluate one named rule against a supplied event fixture.
    AutomationsTest,
    /// Execute one trusted, configured `[[tools]]` entry by name.
    ToolsRun,
    /// List embedded and configured skill metadata without touching targets.
    SkillsList,
    /// Seed skills into a local worktree through the host adapter.
    SkillsSeed,
    /// Report the model proxy's enabled/listen/reachability status.
    ModelProxyStatus,
    /// Read the model proxy's spend/token/latency stats rollup.
    ModelProxyStats,
    /// Read bounded issue-autopilot run summaries. CLI-only; no remote route.
    AutopilotStatus,
    /// Start (launch) the model proxy daemon.
    ModelProxyStart,
    /// Stop (terminate) the model proxy daemon.
    ModelProxyStop,
    // --- Lead tool surface (THE-2172) ---
    /// One-call cross-workspace overview for the Lead (read).
    OverviewGet,
    /// List notification rows with filters (read).
    NotificationsList,
    /// Acknowledge (mark read) notifications (write).
    NotificationsAck,
    /// Create or replace a Lead-authored automation rule (write).
    AutomationsPut,
    /// Remove a Lead-authored automation rule (write; config rules refuse).
    AutomationsRm,
    /// Enable or disable a Lead-authored automation rule (write).
    AutomationsEnable,
    /// Read an automation rule's recent run history (an audit read).
    AutomationsRuns,
    /// List approval history and pending approval requests (read).
    ApprovalsList,
    /// Ask a human to approve a pipeline stage (write; never grants).
    ApprovalsRequest,
    /// Grant or deny a pending approval — admin only, since no supervisor path
    /// may grant its own approval (`pipeline_approval.rs`).
    ApprovalsResolve,
    /// Start the merge-queue drain for a worktree's repo (merge_add).
    MergeDrain,
    // --- automation kill switch (THE-2197) ---
    /// Pause every automation rule (write; a Lead may stop automations).
    AutomationsPause,
    /// Resume paused automations — admin only, so a Lead that paused can never
    /// restart them; only the operator resumes.
    AutomationsResume,
    // --- b155 Lead spine (THE-2200/2202/2222) ---
    /// Answer an approval from the owner's phone with a single-use push nonce
    /// (write; HTTP + CLI only; refused for a Lead-confined caller).
    ApprovalsRedeem,
    /// Answer a pending approval from a paired device (write; HTTP + CLI only).
    ApprovalsAnswer,
    /// Kill every automation-started and Lead-opened session (admin).
    AutomationsHalt,
    /// Resolve an MCP proxy profile's server env for the Lead (read; the
    /// daemon checks the caller's label and the profile).
    McpProxyProfileEnv,
    /// The daemon's headless producers: arming, leases and per-account inbox
    /// state (read; b163, THE-2214).
    ProducersStatus,
    // --- agent-only cloud workers (THE-2878) ---
    /// Spawn an agent-only cloud worker (write).
    WorkersSpawn,
    /// List the cloud-worker ledger (read).
    WorkersList,
    /// Read one cloud worker's status (read).
    WorkersStatus,
    /// Read one cloud worker's recorded event log (read; untrusted output).
    WorkersTranscript,
    /// Send a follow-up message to a running cloud worker (write).
    WorkersSend,
    /// Interrupt a running cloud worker's current turn (write).
    WorkersInterrupt,
    /// Collect a finished worker's result into its worktree (git).
    WorkersCollect,
    /// Cancel a cloud worker (write).
    WorkersCancel,
    /// Answer a cloud worker's pending approval request (operator only).
    WorkersApprove,
    // --- catalog rows behind the TUI's own actions (native-client lane K) ----
    /// Push, pull or fetch a worktree's current branch (the git panel's
    /// fast-path remote ops).
    GitSync,
    /// Read a worktree's diff against the merge-base with a base ref: a file
    /// list, then one file's hunks on demand.
    GitDiff,
    /// Remove selected worktree paths, or the whole index, from the index.
    GitUnstage,
    /// Discard reviewed worktree files after rechecking their content hashes.
    GitDiscard,
    /// Stage or unstage selected lines against a checked diff fingerprint.
    GitStageLines,
    /// Read the credential/environment bindings (agent account, env bundle,
    /// identity) in effect for a worktree and the choices that exist.
    BindingsList,
    /// Pin or clear a worktree's account, env bundle or identity binding.
    BindingsSet,
    /// Apply one confirmed account or agent-access action (reconnect, replace
    /// credential, disconnect, grant, revoke) through its configured owner.
    ConnectionsAct,
    /// List the registered workspaces (the project switcher's rows).
    WorkspacesList,
    /// Register a git repository as a workspace.
    WorkspacesAdd,
    /// Forget a workspace (its checkouts stay on disk).
    WorkspacesRemove,
    /// Close a worktree (keep its files) or delete it from disk.
    WorktreeRemove,
    /// Rename a worktree's branch and directory.
    WorktreeRename,
    /// Move a worktree, folder or workspace within the sidebar's manual order.
    SidebarReorder,
    /// Adjust a provider workspace's warm-spare pool target.
    PoolTargetAdjust,
    /// Mark one stored notification read.
    NotifyMarkRead,
    /// Mark stored notifications read (one worktree's repo, or all) and clear
    /// raised hands.
    NotifyMarkAllRead,
    // --- info and PR queue rows (native-client lane V1) ----------------------
    /// Read the Info screen's report for a workspace or worktree: identity, git,
    /// sessions, effective sandbox and backend, overrides. A caller that is not
    /// the local admin gets the redacted subset.
    InfoGet,
    /// Queue a pull request on a registered worktree's repository (forge read,
    /// queue row write).
    PrQueueAdd,
    /// Start one refresh pass over a repository's PR queue (talks to the forge;
    /// may request an auto-merge).
    PrQueueRefresh,
    // --- service-owned shares and forwards (THE-3715) -------------------------
    /// Start an ingress share the service supervises, so it stays up after
    /// every client has gone. Exposes a worktree port outside the host.
    SharesStart,
    /// Stop service-supervised shares on a worktree (one port, or all).
    SharesStop,
    /// Bridge a sandbox port to a host port from the service, so the forward
    /// outlives the client that asked for it.
    ForwardsAdd,
    /// Remove a service-supervised port forward.
    ForwardsRemove,
}

impl Verb {
    /// Every verb, for exhaustiveness tests and the capability catalog. Kept
    /// by hand (no `strum` in the workspace); `all_verbs_listed` pins it
    /// against the enum.
    pub const ALL: &'static [Verb] = &[
        Verb::ListSessions,
        Verb::SearchSessions,
        Verb::FleetList,
        Verb::EnvStatus,
        Verb::PlacementInspect,
        Verb::MigrateSession,
        Verb::ListWorktrees,
        Verb::OpenSession,
        Verb::ForkSession,
        Verb::Attach,
        Verb::Detach,
        Verb::SendInput,
        Verb::Resize,
        Verb::Snapshot,
        Verb::LayoutRead,
        Verb::LayoutWrite,
        Verb::SessionModel,
        Verb::ApplyLayout,
        Verb::SubscribeLayout,
        Verb::KillSession,
        Verb::OpenWorktree,
        Verb::OpenEditor,
        Verb::PreviewFetch,
        Verb::Wait,
        Verb::Split,
        Verb::LaunchPreset,
        Verb::LaunchCatalog,
        Verb::LaunchOpen,
        Verb::RecordSession,
        Verb::GitStatus,
        Verb::GitStage,
        Verb::GitCommit,
        Verb::MergeList,
        Verb::MergeAdd,
        Verb::MergeClear,
        Verb::CalendarEvents,
        Verb::CalendarClocks,
        Verb::Events,
        Verb::ViewsSubscribe,
        Verb::ViewsGet,
        Verb::LeaseStatus,
        Verb::Me,
        Verb::Hello,
        Verb::ActionsList,
        Verb::ActionsInvoke,
        Verb::WsTicket,
        Verb::IssuePairing,
        Verb::ListPairings,
        Verb::RevokePairing,
        Verb::ApprovePairing,
        Verb::Shutdown,
        Verb::PrStatus,
        Verb::PrQueueList,
        Verb::CiRuns,
        Verb::CiLogs,
        Verb::CiRerun,
        Verb::CiCancel,
        Verb::CiTrigger,
        Verb::NotifyPush,
        Verb::DoctorBundle,
        Verb::SecretSet,
        Verb::SecretRm,
        Verb::SecretList,
        Verb::SecretMigrate,
        Verb::SecretAudit,
        Verb::SecretSshRotate,
        Verb::McpProxyStatus,
        Verb::McpProxyReload,
        Verb::PluginsStatus,
        Verb::ProjectList,
        Verb::ProjectCreate,
        Verb::ProjectRename,
        Verb::ProjectRemove,
        Verb::ProjectAssign,
        Verb::ProjectNewFeature,
        Verb::IssuesList,
        Verb::IssuesGet,
        Verb::IssuesCreate,
        Verb::IssuesUpdate,
        Verb::IssuesComment,
        Verb::DispatchesList,
        Verb::DispatchesPut,
        Verb::AgentDispatch,
        Verb::AgentRun,
        Verb::DispatchesSetStatus,
        Verb::DispatchesVerify,
        Verb::DispatchesWait,
        Verb::DispatchesReport,
        Verb::DispatchesNote,
        Verb::DispatchesStatus,
        Verb::WorktreeCreate,
        Verb::FolderAssign,
        Verb::WorktreeSandboxProfile,
        Verb::WorktreeSandboxProfileSet,
        Verb::ZonesList,
        Verb::ZoneAssign,
        Verb::SearchQuery,
        Verb::SearchReplace,
        Verb::HostDiscover,
        Verb::ContainersList,
        Verb::ContainersControl,
        Verb::ContainersPrune,
        Verb::SemanticMap,
        Verb::SemanticBlastRadius,
        Verb::AgentSessions,
        Verb::AgentList,
        Verb::AutomationsList,
        Verb::AutomationsTest,
        Verb::ToolsRun,
        Verb::SkillsList,
        Verb::SkillsSeed,
        Verb::ModelProxyStatus,
        Verb::ModelProxyStats,
        Verb::AutopilotStatus,
        Verb::ModelProxyStart,
        Verb::ModelProxyStop,
        Verb::OverviewGet,
        Verb::NotificationsList,
        Verb::NotificationsAck,
        Verb::AutomationsPut,
        Verb::AutomationsRm,
        Verb::AutomationsEnable,
        Verb::AutomationsRuns,
        Verb::ApprovalsList,
        Verb::ApprovalsRequest,
        Verb::ApprovalsResolve,
        Verb::MergeDrain,
        Verb::AutomationsPause,
        Verb::AutomationsResume,
        Verb::ApprovalsRedeem,
        Verb::ApprovalsAnswer,
        Verb::AutomationsHalt,
        Verb::McpProxyProfileEnv,
        Verb::ProducersStatus,
        Verb::WorkersSpawn,
        Verb::WorkersList,
        Verb::WorkersStatus,
        Verb::WorkersTranscript,
        Verb::WorkersSend,
        Verb::WorkersInterrupt,
        Verb::WorkersCollect,
        Verb::WorkersCancel,
        Verb::WorkersApprove,
        Verb::GitSync,
        Verb::GitDiff,
        Verb::GitUnstage,
        Verb::GitDiscard,
        Verb::GitStageLines,
        Verb::BindingsList,
        Verb::BindingsSet,
        Verb::ConnectionsAct,
        Verb::WorkspacesList,
        Verb::WorkspacesAdd,
        Verb::WorkspacesRemove,
        Verb::WorktreeRemove,
        Verb::WorktreeRename,
        Verb::SidebarReorder,
        Verb::PoolTargetAdjust,
        Verb::NotifyMarkRead,
        Verb::NotifyMarkAllRead,
        Verb::InfoGet,
        Verb::PrQueueAdd,
        Verb::PrQueueRefresh,
        Verb::SharesStart,
        Verb::SharesStop,
        Verb::ForwardsAdd,
        Verb::ForwardsRemove,
    ];

    /// Whether this verb produces a *stream* (pane output on attach, the
    /// semantic layout stream, the event feed, or view topics) rather than a
    /// single request/response. Streaming verbs are not dispatchable through
    /// the generic request spine that the MCP and plugin `host.call` surfaces
    /// use — the plugin feed subscription bridges the event stream separately.
    pub fn is_streaming(self) -> bool {
        matches!(
            self,
            Verb::Attach | Verb::Events | Verb::SubscribeLayout | Verb::ViewsSubscribe
        )
    }
}

/// The single verb→scope policy table.
pub fn required_scope(verb: Verb) -> Scope {
    match verb {
        Verb::ListSessions
        | Verb::SearchSessions
        | Verb::FleetList
        | Verb::EnvStatus
        | Verb::PlacementInspect
        | Verb::ListWorktrees
        | Verb::WorktreeSandboxProfile
        | Verb::ZonesList
        | Verb::Snapshot
        | Verb::LayoutRead
        | Verb::SessionModel
        | Verb::SubscribeLayout
        | Verb::Events
        | Verb::ViewsSubscribe
        | Verb::ViewsGet
        | Verb::LeaseStatus
        | Verb::GitStatus
        | Verb::MergeList
        | Verb::CalendarEvents
        | Verb::CalendarClocks
        | Verb::Wait
        | Verb::PrStatus
        | Verb::PrQueueList
        | Verb::CiRuns
        | Verb::CiLogs
        | Verb::McpProxyStatus
        | Verb::PluginsStatus
        | Verb::ProjectList
        | Verb::IssuesList
        | Verb::IssuesGet
        | Verb::DispatchesList
        // `dispatches.verify`/`wait`/`status` (THE-76/THE-88) observe only: verify reads the
        // worktree + roster, wait composes the routed `sessions.wait`,
        // status reads the roster + notes.
        | Verb::DispatchesVerify
        | Verb::DispatchesWait
        | Verb::DispatchesStatus
        | Verb::SearchQuery
        | Verb::HostDiscover
        | Verb::ContainersList
        | Verb::SemanticMap
        | Verb::SemanticBlastRadius
        | Verb::AgentSessions
        | Verb::AgentList
        | Verb::AutomationsList
        | Verb::AutomationsTest
        | Verb::SkillsList
        | Verb::LaunchCatalog
        // Model-proxy status/stats are read-only introspection.
        | Verb::ModelProxyStatus
        | Verb::ModelProxyStats
        | Verb::AutopilotStatus
        // Lead tool surface (THE-2172): the overview, notification and approval
        // listings, and the automation run history (an audit read).
        | Verb::OverviewGet
        | Verb::NotificationsList
        | Verb::AutomationsRuns
        | Verb::ApprovalsList
        // b155 (THE-2222): the daemon returns a profile's env only to the
        // Lead token for its own profile, or to an admin caller.
        | Verb::McpProxyProfileEnv
        // b163: producer arming, leases and scrubbed inbox account state.
        | Verb::ProducersStatus
        // THE-2878: the worker ledger, one row, and its recorded events.
        | Verb::WorkersList
        | Verb::WorkersStatus
        | Verb::WorkersTranscript
        // A diff, the bindings in effect and the workspace list only observe.
        | Verb::GitDiff
        | Verb::BindingsList
        | Verb::WorkspacesList
        // The Info report: the redaction (not the scope) decides what a
        // remote reader sees, see `info_model::redact_for_remote`.
        | Verb::InfoGet
        | Verb::Me
        // The greeting is what every stream sends its reader first.
        | Verb::Hello
        | Verb::ActionsList
        // Minting a ticket grants nothing new: it carries the caller's own
        // scopes, so any token that can read may mint one.
        | Verb::WsTicket => Scope::Read,
        // An interactive attach streams pane output but registers a client
        // that holds the session, types into it and resizes it — a write-side
        // effect. This row is the attach verb's ceiling: an observer attach
        // needs only read, decided by [`required_attach_scope`].
        Verb::OpenSession
        | Verb::ForkSession
        | Verb::Attach
        | Verb::Detach
        | Verb::SendInput
        | Verb::LayoutWrite
        | Verb::ApplyLayout
        | Verb::Resize
        | Verb::KillSession
        | Verb::OpenWorktree
        | Verb::OpenEditor
        | Verb::NotifyPush
        | Verb::McpProxyReload
        | Verb::ProjectCreate
        | Verb::ProjectRename
        | Verb::ProjectRemove
        | Verb::ProjectAssign
        | Verb::ProjectNewFeature
        | Verb::IssuesCreate
        | Verb::IssuesUpdate
        | Verb::IssuesComment
        | Verb::DispatchesPut
        | Verb::AgentDispatch
        | Verb::AgentRun
        | Verb::DispatchesSetStatus
        | Verb::DispatchesReport
        | Verb::DispatchesNote
        | Verb::ContainersControl
        | Verb::Split
        | Verb::RecordSession
        | Verb::SkillsSeed
        // Lead tool surface (THE-2172). A request only asks; granting is Admin.
        | Verb::NotificationsAck
        | Verb::AutomationsPut
        | Verb::AutomationsRm
        | Verb::AutomationsEnable
        | Verb::ApprovalsRequest
        // THE-2197: stopping automations is the safe direction of the kill switch.
        | Verb::AutomationsPause
        // b155 (6a): a phone answer needs the inbox HMAC secret AND the nonce.
        | Verb::ApprovalsRedeem
        | Verb::ApprovalsAnswer
        // Registry, ordering and inbox writes in thegn's own database: the
        // same power `sessions.open`/`sessions.input` already give a write
        // token, and none of them touches a checkout or a remote.
        | Verb::BindingsSet
        | Verb::WorkspacesAdd
        | Verb::WorkspacesRemove
        | Verb::SidebarReorder
        | Verb::PoolTargetAdjust
        | Verb::NotifyMarkRead
        | Verb::NotifyMarkAllRead
        // Stopping a share or a forward only withdraws exposure.
        | Verb::SharesStop
        | Verb::ForwardsRemove
        | Verb::ActionsInvoke
        // THE-2878: driving an agent-only cloud worker.
        | Verb::WorkersSpawn
        | Verb::WorkersSend
        | Verb::WorkersInterrupt
        | Verb::WorkersCancel => Scope::Write,
        // A replacement rewrites tracked and untracked files in a checkout: the
        // same power as `git.discard`, so the same scope, never `write`'s.
        Verb::SearchReplace
        | Verb::GitStage
        | Verb::GitCommit
        | Verb::GitUnstage
        | Verb::GitDiscard
        | Verb::GitStageLines
        | Verb::MergeClear
        | Verb::WorktreeCreate
        | Verb::FolderAssign
        // Mutate a repository or its remote: a network push/pull, a branch and
        // directory rename, removing a checkout.
        | Verb::GitSync
        | Verb::WorktreeRemove
        | Verb::WorktreeRename
        // THE-2878: collecting lands a worker's commits in a worktree.
        | Verb::WorkersCollect => Scope::Git,
        Verb::ZoneAssign => Scope::Git,
        // Queueing a pull request and refreshing the queue reach the forge and
        // can end in an auto-merge request: a repository mutation, so `git`,
        // never `write` and never the worktree-bound `merge_add`.
        Verb::PrQueueAdd | Verb::PrQueueRefresh => Scope::Git,
        // Draining the queue folds already-enqueued branches: the same narrow
        // grant as enqueueing one.
        Verb::MergeAdd | Verb::MergeDrain => Scope::MergeAdd,
        // Executing configured commands is a strictly bigger power than focusing
        // a workspace — its own exec-level scope, never `open`'s / `write`'s.
        Verb::LaunchPreset
        | Verb::LaunchOpen
        | Verb::ToolsRun
        | Verb::CiRerun
        | Verb::CiCancel
        | Verb::CiTrigger
        // Fetching daemon-host loopback URLs can expose services outside the
        // caller's read-only view, so it requires the explicit exec grant.
        | Verb::PreviewFetch => Scope::Exec,
        Verb::IssuePairing
        | Verb::WorktreeSandboxProfileSet
        | Verb::ListPairings
        | Verb::RevokePairing
        | Verb::ApprovePairing
        | Verb::ContainersPrune
        | Verb::DoctorBundle
        | Verb::Shutdown
        // Secret custody is an operator/admin concern — never reachable from a
        // tool-calling agent (Admin scope keeps them off any lower-scoped
        // door).
        | Verb::SecretSet
        | Verb::SecretRm
        | Verb::SecretList
        | Verb::SecretMigrate
        | Verb::SecretAudit
        | Verb::SecretSshRotate
        | Verb::MigrateSession
        // Starting/stopping a spend-capable daemon is an admin action; the
        // Admin scope keeps it off any tool-calling door.
        | Verb::ModelProxyStart
        | Verb::ModelProxyStop
        // Granting an approval is a human act: no supervisor path may grant
        // (`pipeline_approval.rs`), so it stays off every agent door.
        | Verb::ApprovalsResolve
        // THE-2197: restarting automations is the operator's call alone.
        | Verb::AutomationsResume
        // Publishing a worktree port (a public URL, or a host listener into a
        // sandbox) is a change of exposure: the operator's call.
        | Verb::SharesStart
        | Verb::ForwardsAdd
        // b155 (6f): killing sessions is the operator's kill switch.
        | Verb::AutomationsHalt
        // THE-2596: signing an account out and granting or revoking agent
        // access to one are the operator's calls. No agent door may widen its
        // own access, so these stay Admin like secret custody and approvals.
        | Verb::ConnectionsAct => Scope::Admin,
        // THE-2878: operator authorization is checked at the approval
        // boundary; this is a write capability and remains unavailable to MCP.
        Verb::WorkersApprove => Scope::Write,
    }
}

/// Scope an attach needs. An observer never resizes the PTY, never holds the
/// relay lease, and every transport refuses its input and resize, so it needs
/// only [`Scope::Read`]. An interactive attach needs the [`Verb::Attach`] row of
/// [`required_scope`], which stays the catalog's ceiling. Every transport that
/// carries attach MUST route its scope check through this function.
pub fn required_attach_scope(observer: bool) -> Scope {
    if observer {
        Scope::Read
    } else {
        required_scope(Verb::Attach)
    }
}

// --- token formats ----------------------------------------------------------

/// Which credential family a presented string belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    /// `tgc1_…` — a long-lived scoped bearer token (minted by redeeming a code).
    Control,
    /// `tgp1_…` — a single-use pairing code embedded in a pairing URL.
    PairingCode,
}

impl TokenKind {
    fn prefix(self) -> &'static str {
        match self {
            TokenKind::Control => "tgc1",
            TokenKind::PairingCode => "tgp1",
        }
    }
}

/// The two halves of a parsed credential: the public lookup `id` (safe to log,
/// the `pairings.pairing_id` key) and the `secret` whose sha-256 the store holds.
#[derive(Clone, PartialEq, Eq)]
pub struct TokenParts {
    pub id: String,
    pub secret: String,
}

/// Redacts the secret half, like [`PairingUrl`]'s `Debug`: a `{:?}` in a log
/// line, panic message or failed assertion must never print the credential.
impl std::fmt::Debug for TokenParts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenParts")
            .field("id", &self.id)
            .field("secret", &"[REDACTED]")
            .finish()
    }
}

/// Expected hex length of the id half (4 random bytes).
pub const TOKEN_ID_HEX: usize = 8;
/// Expected hex length of the secret half (32 random bytes ⇒ 256-bit entropy —
/// why a fast sha-256 hash, not argon2, is the right stored form).
pub const TOKEN_SECRET_HEX: usize = 64;

fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Format a credential from its raw random halves (caller generates the bytes).
pub fn format_token(kind: TokenKind, id: &str, secret: &str) -> String {
    format!("{}_{}_{}", kind.prefix(), id, secret)
}

/// Parse a presented credential. Returns `None` for anything malformed —
/// callers treat that identically to a failed hash match (one rejection path).
pub fn parse_token(s: &str) -> Option<(TokenKind, TokenParts)> {
    let mut it = s.splitn(3, '_');
    let (prefix, id, secret) = (it.next()?, it.next()?, it.next()?);
    let kind = match prefix {
        "tgc1" => TokenKind::Control,
        "tgp1" => TokenKind::PairingCode,
        _ => return None,
    };
    if !is_lower_hex(id, TOKEN_ID_HEX) || !is_lower_hex(secret, TOKEN_SECRET_HEX) {
        return None;
    }
    Some((
        kind,
        TokenParts {
            id: id.to_string(),
            secret: secret.to_string(),
        },
    ))
}

// --- pairing URL ------------------------------------------------------------

/// Validate a host that will occupy either the authority or a pairing URL's
/// unescaped `host=` field. Keeping this parser deliberately narrower than a
/// general URI host prevents delimiters from becoming new pairing parameters.
pub fn validate_control_host(host: &str) -> Result<(), &'static str> {
    if host.is_empty()
        || host != host.trim()
        || !host.is_ascii()
        || host.chars().any(char::is_whitespace)
        || host
            .chars()
            .any(|ch| matches!(ch, '/' | '?' | '#' | '@' | '&' | '=' | '%'))
    {
        return Err(
            "must contain only a DNS name or IP, without scheme, credentials, port, path, query, fragment, or URL escapes",
        );
    }

    let bracketed = host.starts_with('[') || host.ends_with(']');
    if bracketed {
        let Some(literal) = host
            .strip_prefix('[')
            .and_then(|value| value.strip_suffix(']'))
        else {
            return Err("has mismatched IPv6 brackets");
        };
        return literal
            .parse::<std::net::Ipv6Addr>()
            .map(|_| ())
            .map_err(|_| "contains malformed bracketed IPv6");
    }
    if host.parse::<std::net::IpAddr>().is_ok() {
        return Ok(());
    }
    if host.contains(':') {
        return Err("must not include a port; set the port separately");
    }

    let dns = host.strip_suffix('.').unwrap_or(host);
    if dns.is_empty()
        || dns.len() > 253
        || dns.split('.').any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
    {
        return Err("contains a malformed DNS name");
    }
    Ok(())
}

/// A pairing URL: everything a thin client needs to redeem a code against a
/// `thegn serve` instance. `secure` records whether the client-facing endpoint
/// is HTTPS/WSS/gRPC-TLS; the backend may remain loopback plaintext behind the
/// declared trusted terminator. `fp` is reserved for native certificate
/// pinning; external termination owns normal certificate verification.
#[derive(Clone, PartialEq, Eq)]
pub struct PairingUrl {
    pub host: String,
    pub port: u16,
    /// The full `tgp1_…` pairing code.
    pub code: String,
    pub secure: bool,
    pub fp: Option<String>,
}

impl std::fmt::Debug for PairingUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairingUrl")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("code", &"[REDACTED]")
            .field("secure", &self.secure)
            .field("fp", &self.fp)
            .finish()
    }
}

impl PairingUrl {
    /// The app-scheme form:
    /// `thegn://pair?host=H&port=P&t=tgp1_…[&secure=1][&fp=…]`.
    pub fn encode(&self) -> String {
        let mut s = format!(
            "thegn://pair?host={}&port={}&t={}",
            self.host, self.port, self.code
        );
        if self.secure {
            s.push_str("&secure=1");
        }
        if let Some(fp) = &self.fp {
            s.push_str("&fp=");
            s.push_str(fp);
        }
        s
    }

    /// The web-redeem form. The code rides in the fragment so it never appears
    /// in HTTP access logs; the scheme reflects the resolved public topology.
    pub fn web_form(&self) -> String {
        let scheme = if self.secure { "https" } else { "http" };
        let host = if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        format!("{scheme}://{host}:{}/pair#t={}", self.port, self.code)
    }

    /// Parse the app-scheme form. Hosts are restricted to URL-safe chars by
    /// construction (hostname / IP / tailnet name); anything else fails parse.
    pub fn parse(s: &str) -> Option<PairingUrl> {
        let rest = s.strip_prefix("thegn://pair?")?;
        let mut host = None;
        let mut port = None;
        let mut code = None;
        let mut secure = None;
        let mut fp = None;
        for kv in rest.split('&') {
            let (k, v) = kv.split_once('=')?;
            match k {
                "host" if host.is_none() && !v.is_empty() => host = Some(v.to_string()),
                "port" if port.is_none() => port = Some(v.parse::<u16>().ok()?),
                "t" if code.is_none() => {
                    // Must be a well-formed pairing code, not a control token.
                    let (kind, _) = parse_token(v)?;
                    if kind != TokenKind::PairingCode {
                        return None;
                    }
                    code = Some(v.to_string());
                }
                "secure" if secure.is_none() && v == "1" => secure = Some(true),
                "fp" if fp.is_none() && !v.is_empty() => fp = Some(v.to_string()),
                _ => return None,
            }
        }
        let host = host?;
        validate_control_host(&host).ok()?;
        Some(PairingUrl {
            host,
            port: port?,
            code: code?,
            secure: secure.unwrap_or(false),
            fp,
        })
    }
}

// --- relay-lease math -------------------------------------------------------

/// Expiry instant for a fresh relay lease opened at `now_ms` with the
/// configured grace period.
pub fn relay_expiry(now_ms: i64, grace_ms: i64) -> i64 {
    now_ms.saturating_add(grace_ms.max(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_set_parse_csv_round_trip() {
        for csv in [
            "read",
            "read,write",
            "read,git",
            "merge_add",
            "read,exec",
            "read,write,git,merge_add,exec,admin",
            "",
        ] {
            assert_eq!(ScopeSet::parse(csv).to_csv(), csv);
        }
        // Whitespace and unknown names are tolerated; unknowns only narrow.
        let s = ScopeSet::parse(" read , FUTURE_SCOPE ,git ");
        assert_eq!(s.to_csv(), "read,git");
        assert!(ScopeSet::parse("bogus").is_empty());
    }

    #[test]
    fn merge_add_scope_has_one_wire_spelling() {
        assert_eq!(
            serde_json::to_string(&Scope::MergeAdd).unwrap(),
            r#""merge_add""#
        );
        assert_eq!(
            serde_json::from_str::<Scope>(r#""merge_add""#).unwrap(),
            Scope::MergeAdd
        );
    }

    #[test]
    fn scope_lattice() {
        let read = ScopeSet::of(&[Scope::Read]);
        let write = ScopeSet::of(&[Scope::Write]);
        let git = ScopeSet::of(&[Scope::Git]);
        let merge_add = ScopeSet::of(&[Scope::MergeAdd]);
        let exec = ScopeSet::of(&[Scope::Exec]);
        let admin = ScopeSet::of(&[Scope::Admin]);

        // Read is implied by general-purpose grants. The provisioned
        // route-to-host grant is intentionally one verb and cannot observe.
        for s in [read, write, git, exec, admin] {
            assert!(s.allows(Scope::Read), "{s:?} should allow read");
        }
        assert!(!ScopeSet::empty().allows(Scope::Read));
        assert!(!merge_add.allows(Scope::Read));

        // Write, Git and Exec are independent silos: a git-scoped phone must not
        // be able to type into a terminal, a write token can't commit, and
        // neither can trigger a preset launch.
        assert!(write.allows(Scope::Write) && !write.allows(Scope::Git));
        assert!(git.allows(Scope::Git) && !git.allows(Scope::Write));
        assert!(git.allows(Scope::MergeAdd));
        assert!(merge_add.allows(Scope::MergeAdd));
        assert!(!merge_add.allows(Scope::Git) && !merge_add.allows(Scope::Write));
        assert!(exec.allows(Scope::Exec) && !exec.allows(Scope::Write));
        assert!(!write.allows(Scope::Exec) && !git.allows(Scope::Exec));

        // Admin implies everything; nothing else implies admin.
        for need in [
            Scope::Read,
            Scope::Write,
            Scope::Git,
            Scope::MergeAdd,
            Scope::Exec,
            Scope::Admin,
        ] {
            assert!(admin.allows(need));
        }
        for s in [read, write, git, merge_add, exec] {
            assert!(!s.allows(Scope::Admin));
        }
    }

    #[test]
    fn control_api_scope_table_documents_merge_add_enqueue_and_drain() {
        let row = include_str!("../../../docs/superpowers/specs/control-api.md")
            .lines()
            .find_map(|line| line.strip_prefix("| `merge_add` |"))
            .and_then(|rest| rest.split('|').next())
            .expect("control-api.md documents the merge_add scope")
            .trim();
        for verb in [Verb::MergeAdd, Verb::MergeDrain] {
            assert_eq!(required_scope(verb), Scope::MergeAdd, "{verb:?}");
        }
        assert!(
            row.contains("enqueue") && row.contains("drain"),
            "merge_add scope row must name enqueue and drain: {row}"
        );
        assert!(
            row.contains("route-to-host binding"),
            "merge_add scope row must name the worktree binding for narrow tokens: {row}"
        );
    }

    #[test]
    fn attach_scope_depends_on_the_observer_flag() {
        // An observer is a read-only view; an interactive attach keeps the
        // verb's table row, which is the ceiling the catalog advertises.
        assert_eq!(required_attach_scope(true), Scope::Read);
        assert_eq!(required_attach_scope(false), Scope::Write);
        assert_eq!(required_attach_scope(false), required_scope(Verb::Attach));
        let read = ScopeSet::of(&[Scope::Read]);
        assert!(read.allows(required_attach_scope(true)));
        assert!(!read.allows(required_attach_scope(false)));
    }

    #[test]
    fn verb_scope_table_is_exhaustive_and_least_privilege() {
        use Verb::*;
        let read = [
            ListSessions,
            SearchSessions,
            FleetList,
            EnvStatus,
            PlacementInspect,
            ListWorktrees,
            Snapshot,
            Events,
            ViewsSubscribe,
            ViewsGet,
            LeaseStatus,
            GitStatus,
            MergeList,
            CalendarEvents,
            CalendarClocks,
            Wait,
            Me,
            Hello,
            ActionsList,
            WsTicket,
            PrStatus,
            PrQueueList,
            CiRuns,
            CiLogs,
            McpProxyStatus,
            PluginsStatus,
            ProjectList,
            IssuesList,
            IssuesGet,
            DispatchesList,
            DispatchesVerify,
            DispatchesWait,
            DispatchesStatus,
            WorktreeSandboxProfile,
            ZonesList,
            SearchQuery,
            HostDiscover,
            ContainersList,
            SemanticMap,
            SemanticBlastRadius,
            AgentSessions,
            AgentList,
            AutomationsList,
            AutomationsTest,
            SkillsList,
            LaunchCatalog,
            ModelProxyStatus,
            ModelProxyStats,
            AutopilotStatus,
            // Lead tool surface (THE-2172).
            OverviewGet,
            NotificationsList,
            AutomationsRuns,
            ApprovalsList,
            McpProxyProfileEnv,
            ProducersStatus,
            LayoutRead,
            SessionModel,
            SubscribeLayout,
            WorkersList,
            WorkersStatus,
            WorkersTranscript,
            GitDiff,
            BindingsList,
            WorkspacesList,
            InfoGet,
        ];
        let write = [
            OpenSession,
            ForkSession,
            Attach,
            Detach,
            SendInput,
            Resize,
            KillSession,
            OpenWorktree,
            OpenEditor,
            Split,
            RecordSession,
            NotifyPush,
            McpProxyReload,
            ProjectCreate,
            ProjectRename,
            ProjectRemove,
            ProjectAssign,
            ProjectNewFeature,
            IssuesCreate,
            IssuesUpdate,
            IssuesComment,
            DispatchesPut,
            AgentDispatch,
            AgentRun,
            DispatchesSetStatus,
            DispatchesReport,
            DispatchesNote,
            ContainersControl,
            SkillsSeed,
            // Lead tool surface (THE-2172).
            NotificationsAck,
            AutomationsPut,
            AutomationsRm,
            AutomationsEnable,
            ApprovalsRequest,
            // Automation kill switch (THE-2197): stopping is Write.
            AutomationsPause,
            ApprovalsRedeem,
            ApprovalsAnswer,
            BindingsSet,
            LayoutWrite,
            ApplyLayout,
            WorkersSpawn,
            WorkersSend,
            WorkersInterrupt,
            WorkersCancel,
            WorkersApprove,
            WorkspacesAdd,
            WorkspacesRemove,
            SidebarReorder,
            PoolTargetAdjust,
            NotifyMarkRead,
            NotifyMarkAllRead,
            ActionsInvoke,
            SharesStop,
            ForwardsRemove,
        ];
        let git = [
            SearchReplace,
            GitStage,
            GitCommit,
            GitUnstage,
            GitDiscard,
            GitStageLines,
            MergeClear,
            WorktreeCreate,
            FolderAssign,
            GitSync,
            WorktreeRemove,
            WorktreeRename,
            ZoneAssign,
            WorkersCollect,
            PrQueueAdd,
            PrQueueRefresh,
        ];
        let merge_add = [MergeAdd, MergeDrain];
        let exec = [
            LaunchPreset,
            LaunchOpen,
            ToolsRun,
            CiRerun,
            CiCancel,
            CiTrigger,
            PreviewFetch,
        ];
        let admin = [
            MigrateSession,
            IssuePairing,
            WorktreeSandboxProfileSet,
            ListPairings,
            RevokePairing,
            ApprovePairing,
            Shutdown,
            DoctorBundle,
            // Credential-broker verbs (THE-66) — secret custody is admin-only.
            SecretSet,
            SecretRm,
            SecretList,
            SecretMigrate,
            SecretAudit,
            SecretSshRotate,
            ContainersPrune,
            // Model-proxy lifecycle (THE-58) — start/stop a spend-capable daemon.
            ModelProxyStart,
            ModelProxyStop,
            // Granting a pipeline approval is a human act (THE-2172).
            ApprovalsResolve,
            // Restarting automations is the operator's call (THE-2197).
            AutomationsResume,
            AutomationsHalt,
            // Publishing a worktree port is the operator's call (THE-3715).
            SharesStart,
            ForwardsAdd,
            // Account and agent-access controls are the operator's (THE-2596).
            ConnectionsAct,
        ];
        for v in read {
            assert_eq!(required_scope(v), Scope::Read, "{v:?}");
        }
        for v in write {
            assert_eq!(required_scope(v), Scope::Write, "{v:?}");
        }
        for v in git {
            assert_eq!(required_scope(v), Scope::Git, "{v:?}");
        }
        for v in merge_add {
            assert_eq!(required_scope(v), Scope::MergeAdd, "{v:?}");
        }
        for v in exec {
            assert_eq!(required_scope(v), Scope::Exec, "{v:?}");
        }
        for v in admin {
            assert_eq!(required_scope(v), Scope::Admin, "{v:?}");
        }
        // The spec scenario: a read-only view set requires only Read.
        let read_only = ScopeSet::of(&[Scope::Read]);
        for v in read {
            assert!(read_only.allows(required_scope(v)));
        }
        for v in write
            .iter()
            .chain(&git)
            .chain(&merge_add)
            .chain(&exec)
            .chain(&admin)
        {
            assert!(
                !read_only.allows(required_scope(*v)),
                "{v:?} leaked to read"
            );
        }
        // `Verb::ALL` is hand-maintained: pin it to the five policy groups so a
        // verb added to the enum (and therefore to `required_scope`) cannot be
        // forgotten here.
        let mut grouped: Vec<Verb> = read
            .iter()
            .chain(&write)
            .chain(&git)
            .chain(&merge_add)
            .chain(&exec)
            .chain(&admin)
            .copied()
            .collect();
        let mut all: Vec<Verb> = Verb::ALL.to_vec();
        grouped.sort_by_key(|v| format!("{v:?}"));
        all.sort_by_key(|v| format!("{v:?}"));
        assert_eq!(all, grouped, "Verb::ALL and the policy groups disagree");
        let mut dedup = all.clone();
        dedup.dedup();
        assert_eq!(dedup.len(), all.len(), "Verb::ALL has a duplicate");
    }

    #[test]
    fn unknown_scope_grants_nothing_for_every_required_scope() {
        let unknown_only = ScopeSet::of(&[Scope::Unknown]);
        for verb in Verb::ALL {
            assert!(
                !unknown_only.allows(required_scope(*verb)),
                "Unknown granted {:?} for {verb:?}",
                required_scope(*verb)
            );
        }
    }

    #[test]
    fn required_attach_scope_reads_for_observers_only() {
        // THE-3213: an observer attach is read-only, so a read token suffices;
        // an interactive attach keeps the verb's (write) row.
        assert_eq!(required_attach_scope(true), Scope::Read);
        assert_eq!(required_attach_scope(false), required_scope(Verb::Attach));
        assert_eq!(required_attach_scope(false), Scope::Write);
    }

    #[test]
    fn serve_scopes_default_when_nothing_configured() {
        // No level and no flag → the safe built-in default (read), reported as
        // the Default clamp. This is today's `thegn mcp serve` behaviour.
        let read = ScopeSet::of(&[Scope::Read]);
        let (eff, clamp) = resolve_serve_scopes(None, None, None, None, read);
        assert_eq!(eff.to_csv(), "read");
        assert_eq!(clamp, ScopeClamp::Default);
    }

    #[test]
    fn serve_scopes_flag_alone_narrows_from_universe() {
        // `--scopes write` with no config → write (universe ∩ write), exactly
        // as the flag behaved before config resolution existed.
        let read = ScopeSet::of(&[Scope::Read]);
        let flag = Some(ScopeSet::of(&[Scope::Write]));
        let (eff, clamp) = resolve_serve_scopes(None, None, None, flag, read);
        assert_eq!(eff.to_csv(), "write");
        assert_eq!(clamp, ScopeClamp::Flag);
        // An empty flag (`--scopes none`) fails closed to nothing.
        let (eff, _) = resolve_serve_scopes(None, None, None, Some(ScopeSet::empty()), read);
        assert!(eff.is_empty());
    }

    #[test]
    fn serve_scopes_workspace_overlay_narrows_and_is_reported() {
        // Global grants read+write; workspace lists only read → read, clamped
        // at the workspace overlay (the spec scenario).
        let read = ScopeSet::of(&[Scope::Read]);
        let global = Some(ScopeSet::of(&[Scope::Read, Scope::Write]));
        let workspace = Some(ScopeSet::of(&[Scope::Read]));
        let (eff, clamp) = resolve_serve_scopes(global, None, workspace, None, read);
        assert_eq!(eff.to_csv(), "read");
        assert_eq!(clamp, ScopeClamp::Workspace);
    }

    #[test]
    fn serve_scopes_inner_level_cannot_widen_the_outer() {
        // Global ceiling is read; a workspace overlay listing read+write cannot
        // widen it — the excess write is not honored (the spec scenario).
        let read = ScopeSet::of(&[Scope::Read]);
        let global = Some(ScopeSet::of(&[Scope::Read]));
        let workspace = Some(ScopeSet::of(&[Scope::Read, Scope::Write]));
        let (eff, _clamp) = resolve_serve_scopes(global, None, workspace, None, read);
        assert_eq!(eff.to_csv(), "read", "workspace cannot grant beyond global");
        assert!(!eff.contains(Scope::Write));
    }

    #[test]
    fn serve_scopes_fail_closed_on_unparseable_level() {
        // A present-but-unparseable level is the caller's empty set: it clamps
        // to nothing rather than widening. The widest possible result is the
        // global ceiling — never "everything".
        let read = ScopeSet::of(&[Scope::Read]);
        let global = Some(ScopeSet::of(&[Scope::Read, Scope::Write]));
        let profile = Some(ScopeSet::empty()); // e.g. `scopes = ["bogus"]`
        let (eff, _) = resolve_serve_scopes(global, profile, None, None, read);
        assert!(eff.is_empty(), "an unparseable inner level fails closed");
    }

    #[test]
    fn serve_scopes_full_ladder_intersects() {
        // global rw, profile rw+git, workspace r+w, flag r → the running
        // intersection is read; the flag is the innermost narrower here.
        let read = ScopeSet::of(&[Scope::Read]);
        let (eff, clamp) = resolve_serve_scopes(
            Some(ScopeSet::of(&[Scope::Read, Scope::Write])),
            Some(ScopeSet::of(&[Scope::Read, Scope::Write, Scope::Git])),
            Some(ScopeSet::of(&[Scope::Read, Scope::Write])),
            Some(ScopeSet::of(&[Scope::Read])),
            read,
        );
        assert_eq!(eff.to_csv(), "read");
        assert_eq!(clamp, ScopeClamp::Flag);
    }

    #[test]
    fn serve_scopes_non_narrowing_level_is_not_reported_as_default() {
        // THE-3357: a configured level granting every scope leaves the
        // universe, but the grant came from config, not the built-in `read`
        // default — "clamped by: default" would mislead the operator.
        let read = ScopeSet::of(&[Scope::Read]);
        let all = Some(ScopeSet::universe());
        let (eff, clamp) = resolve_serve_scopes(all, None, None, None, read);
        assert_eq!(eff, ScopeSet::universe());
        assert_eq!(clamp, ScopeClamp::Global);
        let (eff, clamp) = resolve_serve_scopes(None, None, None, all, read);
        assert_eq!(eff, ScopeSet::universe());
        assert_eq!(clamp, ScopeClamp::Flag);
        // Several non-narrowing levels → the outermost present one.
        let (_, clamp) = resolve_serve_scopes(None, all, all, all, read);
        assert_eq!(clamp, ScopeClamp::Profile);
        // A narrowing inner level still wins over the outer fallback.
        let (eff, clamp) =
            resolve_serve_scopes(all, None, Some(ScopeSet::of(&[Scope::Read])), None, read);
        assert_eq!(eff.to_csv(), "read");
        assert_eq!(clamp, ScopeClamp::Workspace);
    }

    #[test]
    fn scope_set_intersect_and_universe() {
        let rw = ScopeSet::of(&[Scope::Read, Scope::Write]);
        let rg = ScopeSet::of(&[Scope::Read, Scope::Git]);
        assert_eq!(rw.intersect(rg).to_csv(), "read");
        assert_eq!(
            ScopeSet::universe().to_csv(),
            "read,write,git,merge_add,exec,admin"
        );
        assert!(ScopeSet::universe().intersect(rw) == rw);
    }

    const ID: &str = "0123abcd";
    const SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn token_format_parse_round_trip() {
        for kind in [TokenKind::Control, TokenKind::PairingCode] {
            let s = format_token(kind, ID, SECRET);
            let (k, parts) = parse_token(&s).unwrap();
            assert_eq!(k, kind);
            assert_eq!(parts.id, ID);
            assert_eq!(parts.secret, SECRET);
        }
        assert!(format_token(TokenKind::Control, ID, SECRET).starts_with("tgc1_"));
        assert!(format_token(TokenKind::PairingCode, ID, SECRET).starts_with("tgp1_"));
    }

    #[test]
    fn token_parts_debug_never_prints_the_secret() {
        let token = format_token(TokenKind::Control, ID, SECRET);
        let parsed = parse_token(&token).unwrap();
        let rendered = format!("{parsed:?}");
        assert!(!rendered.contains(SECRET), "{rendered}");
        assert!(rendered.contains(ID), "the public id half stays visible");
        assert!(rendered.contains("[REDACTED]"));
    }

    #[test]
    fn route_to_host_token_binding_is_exact_and_fails_closed_when_malformed() {
        let binding = RouteToHostTokenBinding {
            owner: "provider/account/sandbox".into(),
            worktree: "/opaque/provider/worktree-a".into(),
        };
        let label = binding.label();
        assert_eq!(
            RouteToHostTokenBinding::parse_label(&label)
                .expect("route label prefix")
                .expect("valid binding JSON"),
            binding
        );
        assert!(RouteToHostTokenBinding::parse_label("operator").is_none());
        assert!(route_to_host_token_allows_worktree(
            ScopeSet::of(&[Scope::MergeAdd]),
            &label,
            "/opaque/provider/worktree-a"
        ));
        assert!(!route_to_host_token_allows_worktree(
            ScopeSet::of(&[Scope::MergeAdd]),
            &label,
            "/opaque/provider/worktree-b"
        ));
        assert!(!route_to_host_token_allows_worktree(
            ScopeSet::of(&[Scope::MergeAdd]),
            "route-to-host:not-json",
            "/opaque/provider/worktree-a"
        ));
        assert!(!route_to_host_token_allows_worktree(
            ScopeSet::of(&[Scope::MergeAdd]),
            "operator",
            "/any/worktree"
        ));
        assert!(route_to_host_token_allows_worktree(
            ScopeSet::of(&[Scope::Git]),
            "operator",
            "/any/worktree"
        ));
        assert!(route_to_host_token_allows_worktree(
            ScopeSet::universe(),
            "local",
            "/any/worktree"
        ));
    }

    #[test]
    fn malformed_tokens_reject() {
        let good = format_token(TokenKind::Control, ID, SECRET);
        assert!(parse_token(&good).is_some());
        for bad in [
            "",
            "tgc1",
            "tgc1__",
            "notaprefix_0123abcd_deadbeef",
            &format!("tgx1_{ID}_{SECRET}"),          // unknown prefix
            &format!("tgc1_{ID}"),                   // missing secret
            &format!("tgc1_short_{SECRET}"),         // id wrong length
            &format!("tgc1_{ID}_{}", &SECRET[..60]), // secret wrong length
            &format!("tgc1_{ID}_{}", SECRET.to_uppercase()), // not lower hex
            &format!("tgc1_{}_{SECRET}", "0123ABCD"),
            &good[..good.len() - 1],
        ] {
            assert!(parse_token(bad).is_none(), "should reject {bad:?}");
        }
    }

    #[test]
    fn pairing_url_round_trip() {
        let code = format_token(TokenKind::PairingCode, ID, SECRET);
        for fp in [None, Some("aabbcc".to_string())] {
            let u = PairingUrl {
                host: "studio.tail1234.ts.net".into(),
                port: 5380,
                code: code.clone(),
                secure: fp.is_some(),
                fp: fp.clone(),
            };
            let parsed = PairingUrl::parse(&u.encode()).unwrap();
            assert_eq!(parsed, u);
        }
        // The web form carries the code in the fragment (never in access logs).
        let u = PairingUrl {
            host: "10.0.0.5".into(),
            port: 80,
            code: code.clone(),
            secure: false,
            fp: None,
        };
        assert_eq!(u.web_form(), format!("http://10.0.0.5:80/pair#t={code}"));
        let secure = PairingUrl {
            secure: true,
            ..u.clone()
        };
        assert_eq!(
            secure.web_form(),
            format!("https://10.0.0.5:80/pair#t={code}")
        );
        assert!(!format!("{secure:?}").contains(&code));
    }

    #[test]
    fn pairing_url_rejects_malformed() {
        let code = format_token(TokenKind::PairingCode, ID, SECRET);
        let control = format_token(TokenKind::Control, ID, SECRET);
        for bad in [
            "".to_string(),
            "https://pair?host=h&port=1&t=x".to_string(),
            format!("thegn://pair?port=1&t={code}"), // no host
            format!("thegn://pair?host=h&t={code}"), // no port
            "thegn://pair?host=h&port=1".to_string(), // no code
            format!("thegn://pair?host=h&port=notaport&t={code}"),
            format!("thegn://pair?host=h&port=1&t={control}"), // control token, not a code
            format!("thegn://pair?host=h&port=1&t={code}&evil=1"), // unknown param
            format!("thegn://pair?host=evil%26secure%3D1&port=1&t={code}"),
            format!("thegn://pair?host=evil=secure&port=1&t={code}"),
            format!("thegn://pair?host=[::1&port=1&t={code}"),
            format!("thegn://pair?host=-bad.example&port=1&t={code}"),
            format!("thegn://pair?host=good&host=evil&port=1&t={code}"),
            format!("thegn://pair?host=good&port=1&t={code}&secure=1&secure=1"),
        ] {
            assert!(PairingUrl::parse(&bad).is_none(), "should reject {bad:?}");
        }
    }

    #[test]
    fn stream_routes_are_marked_streaming() {
        for verb in [
            Verb::Attach,
            Verb::Events,
            Verb::SubscribeLayout,
            Verb::ViewsSubscribe,
        ] {
            assert!(
                verb.is_streaming(),
                "{verb:?} produces a stream and must be refused in-process"
            );
        }
        for verb in [
            Verb::Snapshot,
            Verb::SessionModel,
            Verb::Wait,
            Verb::ListSessions,
        ] {
            assert!(!verb.is_streaming(), "{verb:?} is request/response");
        }
    }

    #[test]
    fn relay_expiry_saturates() {
        assert_eq!(relay_expiry(1_000, 60_000), 61_000);
        assert_eq!(relay_expiry(1_000, -5), 1_000); // negative grace clamps
        assert_eq!(relay_expiry(i64::MAX - 1, 100), i64::MAX);
    }
}
