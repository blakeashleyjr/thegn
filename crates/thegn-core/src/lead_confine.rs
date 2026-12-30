//! What a Lead-confined caller may ask the daemon to do (THE-2187 follow-up).
//!
//! The Lead runs in a read-only bwrap sandbox and reaches the daemon only with a
//! scoped pairing token. Scopes alone are not enough: `sessions.open` is Write
//! scope and accepts a raw `argv`, so a Lead holding its token could ask the
//! daemon to run anything, unsandboxed, as the user. This module is the single
//! policy for that boundary:
//!
//! - [`rule`] maps every [`Verb`] to Allow / Refuse / AllowIf (an exhaustive
//!   match, so a new verb does not compile until it has a row);
//! - [`check`] applies the verb row to the request's shape at the transport;
//! - [`check_resolved_open`] runs in the daemon once a `sessions.open` has been
//!   resolved, against facts only the daemon has (is the worktree registered,
//!   what sandbox backend did the launch actually enter);
//! - [`check_rule_open_action`] holds Lead-authored automation rules to the
//!   same agent-by-name-only shape;
//! - [`check_agent_run`] decides which `agents.run` fields the Lead may send:
//!   an issue, a registered repo, an optional stage, agent name and prompt, and
//!   either a registered worktree or a request for a new one. The daemon
//!   chooses the path and the command (THE-4051);
//! - `sessions.input` is shape-checked here (plain text and Enter only, see
//!   [`crate::lead_input`]); the daemon then allows it only into a session the
//!   Lead itself opened ([`ConfineRefusal::NotLeadWorker`]).
//!
//! Who is Lead-confined is decided from trusted state only (the pairing row's
//! label, minted by the host, and the listener the request arrived on), never
//! from a request field or `THEGN_CALLER`; see [`is_lead_label`].
//!
//! Pure and platform-neutral.

use std::borrow::Cow;

use crate::control::{TOKEN_ID_HEX, TOKEN_SECRET_HEX, Verb};

/// The pairing label of a bare Lead (`thegn mcp wire --lead`).
pub const LEAD_PAIRING_LABEL: &str = "lead";

/// The pairing-label prefix of a Lead tab (`lead:<group>/<tab>`).
pub const LEAD_PAIRING_PREFIX: &str = "lead:";

/// Every refusal message starts with this, so the transports and the daemon
/// can recognise (and audit) a confinement refusal.
pub const REFUSAL_PREFIX: &str = "lead-confined: ";

/// The largest prompt a Lead-confined `sessions.open` may carry, in bytes.
pub const MAX_LEAD_PROMPT_BYTES: usize = 64 * 1024;

/// The sandbox backend labels (`LaunchSpec::backend`, as reconciled against the
/// launched argv) that put a worker behind a filesystem boundary. Anything
/// else, including `host`, `systemd` (a resource cap, not isolation),
/// `jobobject`, the reserved `wsl`/`appcontainer` kinds, `devcontainer` and
/// any label this list has not heard of, counts as unsandboxed: fail closed.
pub const CONTAINED_BACKENDS: &[&str] = &[
    "bwrap",
    "podman-rootless",
    "podman-rootful",
    "docker",
    "smolmachines",
    "apple",
];

/// Whether a pairing label is one the Lead wiring mints (`lead::mcp`). A
/// non-Lead token minted with such a label is confined too, which is the safe
/// direction; a Lead cannot mint itself a different label (minting needs
/// Admin, and a code redeemed on the Lead listener parks for approval).
pub fn is_lead_label(label: &str) -> bool {
    label == LEAD_PAIRING_LABEL || label.starts_with(LEAD_PAIRING_PREFIX)
}

/// Whether an automation rule id is Lead-authored (`lead:<slug>`), so the
/// session it opens is held to the same rules as a direct Lead call.
pub fn is_lead_rule_id(rule_id: &str) -> bool {
    rule_id.starts_with(crate::automation_authoring::LEAD_RULE_PREFIX)
}

/// Whether a resolved sandbox backend label proves isolation.
pub fn is_contained_backend(label: &str) -> bool {
    CONTAINED_BACKENDS.contains(&label.trim())
}

/// One verb's row in the confinement table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    /// Safe for a Lead-confined caller as-is.
    Allow,
    /// Allowed only when the request's shape passes [`check`].
    AllowIf,
    /// Never for a Lead-confined caller; the reason is user-facing.
    Refuse(&'static str),
}

const NO_LAND: &str = "the Lead lands only through a rule's land step or an owner approval; it cannot enqueue or drain the merge queue";
const ADMIN_ONLY: &str = "operator-only (admin scope); never reachable by the Lead";
const EXEC_ONLY: &str =
    "runs a configured command on the host (exec scope); never reachable by the Lead";
const NO_ATTACH: &str = "an interactive attach can type into the session; the Lead reads screens with sessions.snapshot";
const NO_LAYOUT_WRITE: &str = "rewriting the operator's pane layout is an operator action (write scope); the Lead reads it with layout.read";
const NO_FORK: &str = "a fork can re-run the source session's raw command; the Lead opens a configured agent with sessions.open instead";
const NO_AGENT_DISPATCH: &str = "agent.dispatch tracks its roster row from the MCP process; the Lead starts a lane with agents.run, or opens a configured agent with sessions.open";
const NO_SPLIT: &str = "a split launches a caller-supplied argv or a login shell on the host";
const NO_HOST_UI: &str = "hands a host path to the compositor, which opens it outside any sandbox";
const NO_HOST_GIT: &str =
    "runs git on the host, which executes repository hooks and filters outside any sandbox";
const NO_HOST_WRITE: &str = "writes into a worktree from outside the sandbox";
const NO_RESUME: &str = "only the operator resumes automations (admin scope); the Lead may pause them, never restart them";
const NO_REDEEM: &str = "only the owner's phone answers approvals";
const NO_HALT: &str = "only the operator halts automations";
const NO_REMOTE_PROBE: &str =
    "a health probe runs a command inside a remote sandbox; ask the operator (`thegn env status`)";
const NO_DAEMON_NETWORK: &str = "fetches a URL from the daemon host and can reach its loopback services (exec scope); never reachable by the Lead";

const NO_ACTIONS: &str = "the native action palette dispatches host-UI, git and exec capabilities; the Lead uses the specific verbs it is allowed";
const NO_VIEWS: &str = "view topics carry unredacted pane, notification and share bodies; the Lead reads through events and its own verbs";
const NO_WS_TICKET: &str = "a WebSocket ticket is a browser credential; the Lead holds a bearer token and reads events over its listener";
const NO_LAUNCH_MENU: &str = "the launch menu is the operator's; the Lead opens a configured agent by name with sessions.open";
const NO_FORGE_WRITE: &str =
    "acts on the forge with the operator's credentials, outside any sandbox";
const NO_HOST_WORKTREES: &str =
    "adds, removes or renames workspaces and worktrees on the host, outside any sandbox";
const NO_OPERATOR_UI: &str = "operator UI state (sidebar order, tray read marks); the Lead acknowledges notifications with notifications.ack";
const NO_BINDINGS: &str =
    "account bindings choose which credentials a worktree uses; operator-only";
const NO_POOL: &str = "resizes the remote pool the operator pays for";
const NO_EXPOSURE: &str =
    "changes which worktree ports are reachable from outside; the operator's call";
const NO_INFO: &str = "the Info report describes the effective sandbox, backend and overrides the Lead is confined by; the Lead reads worktrees.list and me";

/// The confinement table: one explicit row per verb. No wildcard arm, so a new
/// [`Verb`] fails to compile until someone decides its row.
pub fn rule(verb: Verb) -> Rule {
    match verb {
        // Observe-only reads. The Lead already has a read-only view of the
        // host; none of these starts a process or writes outside thegn's DB.
        Verb::ListSessions
        | Verb::SearchSessions
        | Verb::FleetList
        | Verb::ListWorktrees
        | Verb::WorktreeSandboxProfile
        | Verb::Snapshot
        | Verb::Events
        | Verb::LeaseStatus
        | Verb::GitStatus
        | Verb::MergeList
        | Verb::CalendarEvents
        | Verb::CalendarClocks
        | Verb::Wait
        | Verb::PrStatus
        | Verb::CiRuns
        | Verb::CiLogs
        | Verb::McpProxyStatus
        | Verb::PluginsStatus
        | Verb::ProjectList
        | Verb::IssuesList
        | Verb::IssuesGet
        | Verb::DispatchesList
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
        | Verb::ModelProxyStatus
        | Verb::ModelProxyStats
        | Verb::AutopilotStatus
        | Verb::OverviewGet
        | Verb::NotificationsList
        | Verb::AutomationsRuns
        | Verb::ApprovalsList
        // b163: producer arming and scrubbed inbox account state.
        | Verb::ProducersStatus
        | Verb::ZonesList
        | Verb::LayoutRead
        | Verb::SessionModel
        | Verb::SubscribeLayout
        // THE-2878: the cloud-worker ledger and recorded (untrusted) events.
        | Verb::WorkersList
        | Verb::WorkersStatus
        | Verb::WorkersTranscript
        | Verb::Me
        // Native-client verbs: read-only, the same data class as the reads
        // above. `hello` is the greeting with the caller's own scopes (`me`);
        // the PR queue is cached forge facts (`pr.status`, `merge.list`);
        // the workspace list is the registry `worktrees.list` already shows.
        | Verb::Hello
        | Verb::PrQueueList
        | Verb::WorkspacesList => Rule::Allow,

        // Data-only writes: thegn's own DB rows, tracker writes, owned
        // container lifecycle, the trusted-config MCP reload. None takes an
        // argv, env, hook or free path.
        Verb::KillSession
        | Verb::RecordSession
        | Verb::NotifyPush
        | Verb::McpProxyReload
        | Verb::ProjectCreate
        | Verb::ProjectRename
        | Verb::ProjectRemove
        | Verb::ProjectAssign
        | Verb::DispatchesSetStatus
        | Verb::DispatchesReport
        | Verb::DispatchesNote
        | Verb::ContainersControl
        | Verb::NotificationsAck
        | Verb::AutomationsPut
        | Verb::AutomationsRm
        | Verb::AutomationsEnable
        | Verb::ApprovalsRequest
        | Verb::MergeClear
        | Verb::FolderAssign
        | Verb::ZoneAssign
        // THE-2197: pausing only stops automations; it takes no arguments.
        | Verb::AutomationsPause => Rule::Allow,

        // Shape-checked. `sessions.input` is further held, in the daemon, to
        // sessions a Lead opened.
        Verb::OpenSession | Verb::DispatchesPut | Verb::SendInput => Rule::AllowIf,
        // b155 (6d): outward tracker writes go through the daemon's
        // `issues_*_confined` path, which needs an owner approval per call.
        // (THE-2222): a profile's env is returned only for the Lead's own
        // profile; the daemon checks the label and the profile.
        Verb::IssuesCreate
        | Verb::IssuesUpdate
        | Verb::IssuesComment
        | Verb::McpProxyProfileEnv => Rule::AllowIf,
        // THE-2878: the daemon's `workers_*_confined` path records the Lead as
        // the owner on spawn and refuses to drive a worker it does not own.
        Verb::WorkersSpawn | Verb::WorkersSend | Verb::WorkersInterrupt | Verb::WorkersCancel => {
            Rule::AllowIf
        }
        // Collection is constrained to an owned worker and registered target
        // worktree by the daemon; this does not grant general host Git.
        Verb::WorkersCollect => Rule::AllowIf,
        // b155 (6a, 6f).
        Verb::ApprovalsRedeem => Rule::Refuse(NO_REDEEM),
        Verb::ApprovalsAnswer => Rule::Refuse(NO_REDEEM),
        Verb::AutomationsHalt => Rule::Refuse(NO_HALT),
        // b155 (THE-2171): landing is never a Lead call. The stage executor
        // enqueues and drains with its own (unconfined) authority after a
        // rule's land step or an owner approval.
        Verb::MergeAdd | Verb::MergeDrain => Rule::Refuse(NO_LAND),

        Verb::ForkSession => Rule::Refuse(NO_FORK),
        // MCP-only, and its roster write happens in the MCP process, outside
        // the daemon's `dispatches.put` confinement.
        Verb::AgentDispatch => Rule::Refuse(NO_AGENT_DISPATCH),
        // THE-4051: the daemon starts the lane itself. It holds the body to
        // `check_agent_run`, charges the automation budget and creates the
        // worktree; the Lead never names a new path or a command.
        Verb::AgentRun => Rule::AllowIf,
        Verb::Split => Rule::Refuse(NO_SPLIT),
        Verb::Attach | Verb::Detach | Verb::Resize => Rule::Refuse(NO_ATTACH),
        // THE-111: applying a layout rewrites the operator's panes, like
        // layout.write, so the Lead is refused it.
        Verb::LayoutWrite | Verb::ApplyLayout => Rule::Refuse(NO_LAYOUT_WRITE),
        Verb::OpenWorktree | Verb::OpenEditor => Rule::Refuse(NO_HOST_UI),
        Verb::GitStage
        | Verb::GitCommit
        | Verb::WorktreeCreate
        // Native-client git panel: all run git on the host (hooks, filters,
        // textconv/external diff drivers) or mutate the index/worktree.
        | Verb::GitDiff
        | Verb::GitUnstage
        | Verb::GitDiscard
        | Verb::GitStageLines
        | Verb::GitSync => Rule::Refuse(NO_HOST_GIT),
        // Native-client verbs (WS tickets, action palette, view streams, CI
        // control, launch menu, workspace and sidebar management, bindings,
        // pool sizing): refused by default; none is needed by the Lead.
        Verb::ActionsList | Verb::ActionsInvoke => Rule::Refuse(NO_ACTIONS),
        Verb::ViewsSubscribe | Verb::ViewsGet => Rule::Refuse(NO_VIEWS),
        Verb::WsTicket => Rule::Refuse(NO_WS_TICKET),
        Verb::LaunchCatalog => Rule::Refuse(NO_LAUNCH_MENU),
        Verb::LaunchOpen => Rule::Refuse(EXEC_ONLY),
        Verb::CiRerun | Verb::CiCancel | Verb::CiTrigger | Verb::PrQueueAdd | Verb::PrQueueRefresh => {
            Rule::Refuse(NO_FORGE_WRITE)
        }
        Verb::InfoGet => Rule::Refuse(NO_INFO),
        Verb::WorkspacesAdd
        | Verb::WorkspacesRemove
        | Verb::WorktreeRemove
        | Verb::WorktreeRename => Rule::Refuse(NO_HOST_WORKTREES),
        Verb::SidebarReorder | Verb::NotifyMarkRead | Verb::NotifyMarkAllRead => {
            Rule::Refuse(NO_OPERATOR_UI)
        }
        Verb::BindingsList | Verb::BindingsSet | Verb::ConnectionsAct => {
            Rule::Refuse(NO_BINDINGS)
        }
        Verb::PoolTargetAdjust => Rule::Refuse(NO_POOL),
        Verb::SharesStart | Verb::SharesStop | Verb::ForwardsAdd | Verb::ForwardsRemove => {
            Rule::Refuse(NO_EXPOSURE)
        }
        Verb::SearchReplace | Verb::SkillsSeed | Verb::ProjectNewFeature => {
            Rule::Refuse(NO_HOST_WRITE)
        }
        Verb::LaunchPreset | Verb::ToolsRun => Rule::Refuse(EXEC_ONLY),
        Verb::PreviewFetch => Rule::Refuse(NO_DAEMON_NETWORK),
        Verb::EnvStatus | Verb::PlacementInspect => Rule::Refuse(NO_REMOTE_PROBE),
        Verb::IssuePairing
        | Verb::WorktreeSandboxProfileSet
        | Verb::ListPairings
        | Verb::RevokePairing
        | Verb::ApprovePairing
        | Verb::ContainersPrune
        | Verb::DoctorBundle
        | Verb::Shutdown
        | Verb::SecretSet
        | Verb::SecretRm
        | Verb::SecretList
        | Verb::SecretMigrate
        | Verb::SecretAudit
        | Verb::SecretSshRotate
        | Verb::MigrateSession
        | Verb::ModelProxyStart
        | Verb::ModelProxyStop
        | Verb::ApprovalsResolve
        | Verb::WorkersApprove => Rule::Refuse(ADMIN_ONLY),
        // THE-2197: a Lead that paused automations can never restart them.
        Verb::AutomationsResume => Rule::Refuse(NO_RESUME),
    }
}

/// The agent half of a `sessions.open` request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AgentShape<'a> {
    /// The `[[agents]]` name (or provider id) asked for.
    pub name: &'a str,
    pub prompt_len: usize,
    pub widen_permissions: bool,
    /// `AgentLaunch::permissions` is non-empty: a launch-specific grant the
    /// Lead does not supply (an entry with no configured grants would accept
    /// the list as its complete allow-list).
    pub permissions_set: bool,
    pub fork: bool,
    pub native_session_id: bool,
    /// `AgentLaunch::resume` is set: resume a named harness session in place.
    pub resume: bool,
    /// `AgentLaunch::continue_last`: continue the harness's latest session.
    pub continue_last: bool,
}

/// The parts of a `sessions.open` request the confinement looks at.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OpenShape<'a> {
    pub argv_len: usize,
    pub env_len: usize,
    pub cwd: Option<&'a str>,
    pub worktree: Option<&'a str>,
    pub agent: Option<AgentShape<'a>>,
    pub already_capped: bool,
    pub automation_origin: bool,
    /// `program` was set: a raw program (the TUI) instead of a named agent.
    pub program_set: bool,
    /// `parent_session` was set: a lineage hint the Lead does not supply.
    pub parent_session_set: bool,
}

/// What a transport knows about a request when it checks confinement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestShape<'a> {
    /// Nothing beyond the verb (every verb but the AllowIf ones).
    Opaque,
    Open(OpenShape<'a>),
    /// `dispatches.put`: whether the row names a session to bind.
    DispatchPut {
        session_id: bool,
    },
    /// `sessions.input`: the exact bytes that would reach the PTY (Enter
    /// already appended), judged by [`crate::lead_input::check`].
    Input {
        bytes: &'a [u8],
    },
    /// The transport routes this request to a daemon path that applies the
    /// verb's condition itself (`issues_*_confined`,
    /// `mcp_proxy.profile_env`, `agents.run`).
    DaemonGated,
}

/// Why a Lead-confined request was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfineRefusal {
    /// The verb's row is Refuse.
    Verb {
        verb: Verb,
        why: &'static str,
    },
    /// An AllowIf verb arrived without a shape the transport could check.
    Unshaped(Verb),
    RawArgv,
    EnvOverride,
    NoAgent,
    NoWorktree,
    CwdOutsideWorktree,
    /// A launch knob the Lead may not set.
    Field(&'static str),
    PromptTooLarge {
        len: usize,
    },
    DispatchSession,
    UnregisteredWorktree(String),
    /// `agents.run` for a repo that is not a registered `repo` workspace.
    UnregisteredRepo(String),
    Unsandboxed {
        worktree: String,
        backend: String,
    },
    AutomationAgent,
    /// `sessions.input` bytes that are not plain text and Enter.
    Input(crate::lead_input::InputRefusal),
    /// `sessions.input` into a session the Lead did not open (or one that is
    /// gone, or no longer the session the Lead opened under that id).
    NotLeadWorker(String),
    /// A worker verb on a cloud worker the Lead did not spawn (THE-2878).
    NotLeadCloudWorker(String),
    /// An `agents.run` field that is missing, malformed or not the Lead's.
    AgentRunField(String),
    /// `agents.run` without exactly one worktree choice.
    AgentRunTarget,
}

fn capability(verb: Verb) -> &'static str {
    crate::capability::for_verb(verb).map_or("this verb", |c| c.id.as_str())
}

impl std::fmt::Display for ConfineRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(REFUSAL_PREFIX)?;
        match self {
            ConfineRefusal::Verb { verb, why } => write!(f, "{}: {why}", capability(*verb)),
            ConfineRefusal::Unshaped(verb) => write!(
                f,
                "{} is only allowed for the Lead over its HTTP listener",
                capability(*verb)
            ),
            ConfineRefusal::RawArgv => f.write_str(
                "sessions.open with a raw argv is refused; name a configured agent instead",
            ),
            ConfineRefusal::EnvOverride => {
                f.write_str("sessions.open with an env override is refused for the Lead")
            }
            ConfineRefusal::NoAgent => {
                f.write_str("the Lead may only open a configured [[agents]] entry by name")
            }
            ConfineRefusal::NoWorktree => {
                f.write_str("the Lead must name the registered worktree the agent runs in")
            }
            ConfineRefusal::CwdOutsideWorktree => {
                f.write_str("cwd must be omitted or equal the worktree for the Lead")
            }
            ConfineRefusal::Field(field) => {
                write!(f, "sessions.open `{field}` is not available to the Lead")
            }
            ConfineRefusal::PromptTooLarge { len } => write!(
                f,
                "prompt is {len} bytes; the Lead's limit is {MAX_LEAD_PROMPT_BYTES}"
            ),
            ConfineRefusal::DispatchSession => f.write_str(
                "dispatches.put may not bind a session for the Lead; the daemon binds rows itself",
            ),
            ConfineRefusal::UnregisteredWorktree(wt) => {
                write!(f, "{wt} is not a worktree registered with thegn")
            }
            ConfineRefusal::UnregisteredRepo(repo) => {
                write!(f, "{repo} is not a repo workspace registered with thegn")
            }
            ConfineRefusal::Unsandboxed { worktree, backend } => write!(
                f,
                "the Lead may only launch sandboxed workers, but {worktree} resolves to sandbox \
                 backend `{backend}`; give that worktree a sandbox ([sandbox] backend, or its \
                 per-worktree sandbox setting) or launch the agent yourself"
            ),
            ConfineRefusal::AutomationAgent => f.write_str(
                "a Lead-authored sessions.open rule must name a configured agent (`then.agent`)",
            ),
            ConfineRefusal::Input(why) => write!(f, "sessions.input: {why}"),
            ConfineRefusal::NotLeadWorker(session) => write!(
                f,
                "sessions.input into {session} is refused: the Lead may only answer a live \
                 worker it opened itself"
            ),
            ConfineRefusal::NotLeadCloudWorker(worker) => write!(
                f,
                "cloud worker {worker} is refused: the Lead may only drive a worker it spawned"
            ),
            ConfineRefusal::AgentRunField(field) => write!(
                f,
                "agents.run `{field}` is missing, invalid or not available to the Lead; send \
                 issue_id, repo, an optional stage, agent and prompt, and a worktree choice (the \
                 daemon chooses the path and command; workers_spawn starts a cloud worker)"
            ),
            ConfineRefusal::AgentRunTarget => f.write_str(
                "agents.run needs exactly one of `worktree` (the absolute path of a registered \
                 worktree) or `new_worktree: true`",
            ),
        }
    }
}

impl std::error::Error for ConfineRefusal {}

/// Check one Lead-confined request at the transport. `Ok` means the transport
/// may dispatch it; an AllowIf `sessions.open` still faces
/// [`check_resolved_open`] in the daemon.
pub fn check(verb: Verb, req: &RequestShape<'_>) -> Result<(), ConfineRefusal> {
    match rule(verb) {
        Rule::Allow => Ok(()),
        Rule::Refuse(why) => Err(ConfineRefusal::Verb { verb, why }),
        Rule::AllowIf => match (verb, req) {
            (Verb::OpenSession, RequestShape::Open(open)) => check_open(open),
            (Verb::DispatchesPut, RequestShape::DispatchPut { session_id }) => {
                if *session_id {
                    Err(ConfineRefusal::DispatchSession)
                } else {
                    Ok(())
                }
            }
            (Verb::SendInput, RequestShape::Input { bytes }) => {
                crate::lead_input::check(bytes).map_err(ConfineRefusal::Input)
            }
            (
                Verb::IssuesCreate
                | Verb::IssuesUpdate
                | Verb::IssuesComment
                | Verb::McpProxyProfileEnv
                | Verb::WorkersSpawn
                | Verb::WorkersSend
                | Verb::WorkersInterrupt
                | Verb::WorkersCancel
                | Verb::AgentRun,
                RequestShape::DaemonGated,
            ) => Ok(()),
            _ => Err(ConfineRefusal::Unshaped(verb)),
        },
    }
}

fn check_open(open: &OpenShape<'_>) -> Result<(), ConfineRefusal> {
    if open.argv_len > 0 {
        return Err(ConfineRefusal::RawArgv);
    }
    if open.env_len > 0 {
        return Err(ConfineRefusal::EnvOverride);
    }
    if open.program_set {
        return Err(ConfineRefusal::Field("program"));
    }
    if open.parent_session_set {
        return Err(ConfineRefusal::Field("parent_session"));
    }
    let Some(agent) = open.agent.filter(|a| !a.name.trim().is_empty()) else {
        return Err(ConfineRefusal::NoAgent);
    };
    if open.already_capped {
        return Err(ConfineRefusal::Field("already_capped"));
    }
    if open.automation_origin {
        return Err(ConfineRefusal::Field("automation_origin"));
    }
    if agent.widen_permissions {
        return Err(ConfineRefusal::Field("widen_permissions"));
    }
    if agent.permissions_set {
        return Err(ConfineRefusal::Field("permissions"));
    }
    if agent.fork {
        return Err(ConfineRefusal::Field("fork"));
    }
    // Refused for the same reason as `fork`, but named as the field the
    // request actually set so the refusal points at it.
    if agent.native_session_id {
        return Err(ConfineRefusal::Field("native_session_id"));
    }
    // An in-place resume reattaches a harness transcript the Lead did not
    // start: a stronger form of what the `fork` refusal blocks (THE-3417).
    if agent.resume {
        return Err(ConfineRefusal::Field("resume"));
    }
    if agent.continue_last {
        return Err(ConfineRefusal::Field("continue_last"));
    }
    if agent.prompt_len > MAX_LEAD_PROMPT_BYTES {
        return Err(ConfineRefusal::PromptTooLarge {
            len: agent.prompt_len,
        });
    }
    let Some(worktree) = open.worktree.filter(|w| !w.trim().is_empty()) else {
        return Err(ConfineRefusal::NoWorktree);
    };
    match open.cwd.filter(|c| !c.is_empty()) {
        Some(cwd) if cwd != worktree => Err(ConfineRefusal::CwdOutsideWorktree),
        _ => Ok(()),
    }
}

/// The daemon's facts about a resolved Lead-confined `sessions.open`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedOpen<'a> {
    pub worktree: &'a str,
    /// The worktree is a row in thegn's registry.
    pub registered: bool,
    /// `LaunchSpec::backend` of the resolved launch (`None` before resolving).
    pub backend: Option<&'a str>,
}

/// The daemon-side half of the `sessions.open` rule: the worktree must be
/// registered, and (once resolved) the launch must have entered a contained
/// sandbox backend. Call it before resolving with `backend: None` to refuse an
/// unregistered path without side effects, then again with the backend.
pub fn check_resolved_open(facts: &ResolvedOpen<'_>) -> Result<(), ConfineRefusal> {
    if !facts.registered {
        return Err(ConfineRefusal::UnregisteredWorktree(
            facts.worktree.to_string(),
        ));
    }
    match facts.backend {
        Some(backend) if !is_contained_backend(backend) => Err(ConfineRefusal::Unsandboxed {
            worktree: facts.worktree.to_string(),
            backend: backend.trim().to_string(),
        }),
        _ => Ok(()),
    }
}

/// A Lead-authored automation rule's `sessions.open` action: a configured agent
/// by name, with a bounded prompt. The action type carries no argv or env
/// field at all; the worktree comes from the triggering event and the daemon
/// re-checks it (registered, sandboxed) when the rule fires.
pub fn check_rule_open_action(
    agent: Option<&str>,
    prompt: Option<&str>,
) -> Result<(), ConfineRefusal> {
    if agent.is_none_or(|a| a.trim().is_empty()) {
        return Err(ConfineRefusal::AutomationAgent);
    }
    let len = prompt.map_or(0, str::len);
    if len > MAX_LEAD_PROMPT_BYTES {
        return Err(ConfineRefusal::PromptTooLarge { len });
    }
    Ok(())
}

/// Where a Lead lane runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeadRunTarget {
    /// An existing worktree, which the daemon must find in its registry.
    Registered(String),
    /// A new worktree the daemon creates for the issue.
    New,
}

/// A Lead's `agents.run` request, reduced to what the daemon may act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeadRun {
    pub issue_id: String,
    pub repo: String,
    pub stage: Option<String>,
    pub agent: Option<String>,
    /// Task text added after the stage's own prompt. Never logged.
    pub prompt: Option<String>,
    pub target: LeadRunTarget,
}

/// Every `agents.run` field a Lead may send.
const AGENT_RUN_KEYS: [&str; 7] = [
    "issue_id",
    "repo",
    "stage",
    "agent",
    "prompt",
    "worktree",
    "new_worktree",
];

/// The daemon-side shape check of a Lead's `agents.run` body. Any other field
/// (`argv`, `cwd`, `path`, `base`, `exec_env`, …) is refused rather than
/// ignored, so the Lead learns that it has no effect. A `null` optional field
/// counts as absent.
pub fn check_agent_run(body: &serde_json::Value) -> Result<LeadRun, ConfineRefusal> {
    let field = |name: &str| ConfineRefusal::AgentRunField(name.to_string());
    let Some(map) = body.as_object() else {
        return Err(field("issue_id"));
    };
    // The smallest unknown key, so the message does not depend on map order.
    if let Some(unknown) = map
        .keys()
        .filter(|key| !AGENT_RUN_KEYS.contains(&key.as_str()))
        .min()
    {
        return Err(field(unknown));
    }
    let optional = |name: &str| match map.get(name) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(value)) if !value.trim().is_empty() => {
            Ok(Some(value.clone()))
        }
        Some(_) => Err(field(name)),
    };
    let issue_id = optional("issue_id")?.ok_or_else(|| field("issue_id"))?;
    let repo = optional("repo")?.ok_or_else(|| field("repo"))?;
    let stage = optional("stage")?;
    let agent = optional("agent")?;
    if let Some(agent) = &agent {
        crate::identity::validate_path_identity_name(agent, "agent name", false)
            .map_err(|_| field("agent"))?;
    }
    let prompt = optional("prompt")?;
    if let Some(prompt) = &prompt
        && prompt.len() > MAX_LEAD_PROMPT_BYTES
    {
        return Err(ConfineRefusal::PromptTooLarge { len: prompt.len() });
    }
    let new_worktree = match map.get("new_worktree") {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Bool(new)) => *new,
        Some(_) => return Err(field("new_worktree")),
    };
    let target = match (optional("worktree")?, new_worktree) {
        (Some(path), false) if std::path::Path::new(&path).is_absolute() => {
            LeadRunTarget::Registered(path)
        }
        (None, true) => LeadRunTarget::New,
        _ => return Err(ConfineRefusal::AgentRunTarget),
    };
    Ok(LeadRun {
        issue_id,
        repo,
        stage,
        agent,
        prompt,
        target,
    })
}

/// What replaces a credential in Lead-visible screen text.
pub const REDACTED_CREDENTIAL: &str = "[redacted credential]";

/// Replace every control token (`tgc1_<id>_<secret>`) and pairing code
/// (`tgp1_<id>_<secret>`) in `text`, in exactly the shape
/// [`crate::control::parse_token`] accepts, with [`REDACTED_CREDENTIAL`].
/// Defense in depth for a Lead-confined `sessions.snapshot`; borrowed when
/// nothing matched.
///
/// The snapshot is a repaint frame, so a token soft-wrapped across rows has
/// the encoder's SGR reset and cursor move between its halves, and a coloured
/// token holds SGR runs (THE-3389). Terminal sequences that print nothing
/// (CSI, OSC, CR, LF) are skipped between token characters; OSC payloads are
/// sanitized independently before the sequences are kept after the marker.
pub fn redact_credentials(text: &str) -> Cow<'_, str> {
    let bytes = text.as_bytes();
    let mut out: Option<String> = None;
    let mut last = 0;
    let mut i = 0;
    while i < bytes.len() {
        if let Some((end, kept)) = credential_at(bytes, i) {
            let o = out.get_or_insert_with(|| String::with_capacity(text.len()));
            // `i`, `last`, `end` and every kept range sit on ASCII bytes, so
            // all are char boundaries.
            o.push_str(&text[last..i]);
            o.push_str(REDACTED_CREDENTIAL);
            for (from, to) in kept {
                // An OSC may carry printable payload text, including a second
                // credential. Redact that payload independently before
                // preserving its terminal sequence.
                let sequence = &text[from..to];
                o.push_str(&redact_credentials(sequence));
            }
            i = end;
            last = i;
        } else {
            i += 1;
        }
    }
    match out {
        None => Cow::Borrowed(text),
        Some(mut o) => {
            o.push_str(&text[last..]);
            Cow::Owned(o)
        }
    }
}

/// The end of a non-printing terminal sequence starting at `i` (CR, LF, a
/// CSI `ESC [ … final`, or an OSC `ESC ] … BEL|ESC \`), or `None`.
fn invisible_seq_end(b: &[u8], i: usize) -> Option<usize> {
    match b.get(i)? {
        b'\r' | b'\n' => Some(i + 1),
        0x1b => match b.get(i + 1)? {
            b'[' => {
                let mut j = i + 2;
                while let Some(&c) = b.get(j) {
                    match c {
                        0x20..=0x3f => j += 1,
                        0x40..=0x7e => return Some(j + 1),
                        _ => return None,
                    }
                }
                None
            }
            b']' => {
                let mut j = i + 2;
                while let Some(&c) = b.get(j) {
                    match c {
                        0x07 => return Some(j + 1),
                        0x1b if b.get(j + 1) == Some(&b'\\') => return Some(j + 2),
                        0x1b => return None,
                        _ => j += 1,
                    }
                }
                None
            }
            _ => None,
        },
        _ => None,
    }
}

/// Match a credential starting exactly at `i`, tolerating invisible terminal
/// sequences between (never before or after) its characters. Returns the end
/// of the match and the skipped sequences' byte ranges.
fn credential_at(b: &[u8], i: usize) -> Option<(usize, Vec<(usize, usize)>)> {
    let lower_hex = |c: u8| c.is_ascii_digit() || (b'a'..=b'f').contains(&c);
    let token_len = 5 + TOKEN_ID_HEX + 1 + TOKEN_SECRET_HEX;
    let id_end = 5 + TOKEN_ID_HEX;
    if b.get(i) != Some(&b't') {
        return None;
    }
    let mut kept = Vec::new();
    let mut j = i;
    for k in 0..token_len {
        if k > 0 {
            while let Some(end) = invisible_seq_end(b, j) {
                kept.push((j, end));
                j = end;
            }
        }
        let c = *b.get(j)?;
        let ok = match k {
            0 => c == b't',
            1 => c == b'g',
            2 => c == b'c' || c == b'p',
            3 => c == b'1',
            4 => c == b'_',
            k if k == id_end => c == b'_',
            _ => lower_hex(c),
        };
        if !ok {
            return None;
        }
        j += 1;
    }
    Some((j, kept))
}

#[cfg(test)]
mod tests {
    use super::{
        AgentShape, CONTAINED_BACKENDS, ConfineRefusal, LeadRun, LeadRunTarget,
        MAX_LEAD_PROMPT_BYTES, OpenShape, REDACTED_CREDENTIAL, REFUSAL_PREFIX, RequestShape,
        ResolvedOpen, Rule, check, check_agent_run, check_resolved_open, check_rule_open_action,
        is_contained_backend, is_lead_label, is_lead_rule_id, redact_credentials, rule,
    };
    use crate::control::{Scope, Verb, required_scope};
    use crate::lead_input::{InputRefusal, MAX_LEAD_INPUT_BYTES};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Kind {
        Allow,
        AllowIf,
        Refuse,
    }
    use Kind::{Allow, AllowIf, Refuse};

    /// The pinned per-verb table. Adding a [`Verb`] fails
    /// `every_verb_has_a_pinned_row` until a row is added here, on purpose:
    /// each new verb needs a deliberate Lead decision.
    const TABLE: &[(Verb, Kind)] = &[
        (Verb::ListSessions, Allow),
        (Verb::SearchSessions, Allow),
        (Verb::FleetList, Allow),
        (Verb::EnvStatus, Refuse),
        (Verb::PlacementInspect, Refuse),
        (Verb::MigrateSession, Refuse),
        (Verb::ListWorktrees, Allow),
        (Verb::OpenSession, AllowIf),
        (Verb::ForkSession, Refuse),
        (Verb::Attach, Refuse),
        (Verb::Detach, Refuse),
        (Verb::SendInput, AllowIf),
        (Verb::Resize, Refuse),
        (Verb::Snapshot, Allow),
        (Verb::KillSession, Allow),
        (Verb::OpenWorktree, Refuse),
        (Verb::OpenEditor, Refuse),
        (Verb::PreviewFetch, Refuse),
        (Verb::Wait, Allow),
        (Verb::Split, Refuse),
        (Verb::LaunchPreset, Refuse),
        (Verb::RecordSession, Allow),
        (Verb::GitStatus, Allow),
        (Verb::GitStage, Refuse),
        (Verb::GitCommit, Refuse),
        (Verb::MergeList, Allow),
        (Verb::MergeAdd, Refuse),
        (Verb::MergeClear, Allow),
        (Verb::CalendarEvents, Allow),
        (Verb::CalendarClocks, Allow),
        (Verb::Events, Allow),
        (Verb::LeaseStatus, Allow),
        (Verb::Me, Allow),
        (Verb::IssuePairing, Refuse),
        (Verb::ListPairings, Refuse),
        (Verb::RevokePairing, Refuse),
        (Verb::ApprovePairing, Refuse),
        (Verb::Shutdown, Refuse),
        (Verb::PrStatus, Allow),
        (Verb::CiRuns, Allow),
        (Verb::CiLogs, Allow),
        (Verb::NotifyPush, Allow),
        (Verb::DoctorBundle, Refuse),
        (Verb::SecretSet, Refuse),
        (Verb::SecretRm, Refuse),
        (Verb::SecretList, Refuse),
        (Verb::SecretMigrate, Refuse),
        (Verb::SecretAudit, Refuse),
        (Verb::SecretSshRotate, Refuse),
        (Verb::McpProxyStatus, Allow),
        (Verb::McpProxyReload, Allow),
        (Verb::PluginsStatus, Allow),
        (Verb::ProjectList, Allow),
        (Verb::ProjectCreate, Allow),
        (Verb::ProjectRename, Allow),
        (Verb::ProjectRemove, Allow),
        (Verb::ProjectAssign, Allow),
        (Verb::ProjectNewFeature, Refuse),
        (Verb::IssuesList, Allow),
        (Verb::IssuesGet, Allow),
        (Verb::IssuesCreate, AllowIf),
        (Verb::IssuesUpdate, AllowIf),
        (Verb::IssuesComment, AllowIf),
        (Verb::DispatchesList, Allow),
        (Verb::DispatchesPut, AllowIf),
        (Verb::AgentDispatch, Refuse),
        (Verb::AgentRun, AllowIf),
        (Verb::DispatchesSetStatus, Allow),
        (Verb::DispatchesVerify, Allow),
        (Verb::DispatchesWait, Allow),
        (Verb::DispatchesReport, Allow),
        (Verb::DispatchesNote, Allow),
        (Verb::DispatchesStatus, Allow),
        (Verb::WorktreeCreate, Refuse),
        (Verb::FolderAssign, Allow),
        (Verb::WorktreeSandboxProfile, Allow),
        (Verb::WorktreeSandboxProfileSet, Refuse),
        (Verb::SearchQuery, Allow),
        (Verb::SearchReplace, Refuse),
        (Verb::HostDiscover, Allow),
        (Verb::ContainersList, Allow),
        (Verb::ContainersControl, Allow),
        (Verb::ContainersPrune, Refuse),
        (Verb::SemanticMap, Allow),
        (Verb::SemanticBlastRadius, Allow),
        (Verb::AgentSessions, Allow),
        (Verb::AgentList, Allow),
        (Verb::AutomationsList, Allow),
        (Verb::AutomationsTest, Allow),
        (Verb::ToolsRun, Refuse),
        (Verb::SkillsList, Allow),
        (Verb::SkillsSeed, Refuse),
        (Verb::ModelProxyStatus, Allow),
        (Verb::ModelProxyStats, Allow),
        (Verb::AutopilotStatus, Allow),
        (Verb::ModelProxyStart, Refuse),
        (Verb::ModelProxyStop, Refuse),
        (Verb::OverviewGet, Allow),
        (Verb::NotificationsList, Allow),
        (Verb::NotificationsAck, Allow),
        (Verb::AutomationsPut, Allow),
        (Verb::AutomationsRm, Allow),
        (Verb::AutomationsEnable, Allow),
        (Verb::AutomationsRuns, Allow),
        (Verb::ApprovalsList, Allow),
        (Verb::ApprovalsRequest, Allow),
        (Verb::ApprovalsResolve, Refuse),
        (Verb::MergeDrain, Refuse),
        (Verb::AutomationsPause, Allow),
        (Verb::AutomationsResume, Refuse),
        (Verb::ApprovalsRedeem, Refuse),
        (Verb::ApprovalsAnswer, Refuse),
        (Verb::AutomationsHalt, Refuse),
        (Verb::McpProxyProfileEnv, AllowIf),
        (Verb::ProducersStatus, Allow),
        (Verb::ZonesList, Allow),
        (Verb::ZoneAssign, Allow),
        (Verb::LayoutRead, Allow),
        (Verb::LayoutWrite, Refuse),
        (Verb::SessionModel, Allow),
        (Verb::ApplyLayout, Refuse),
        (Verb::SubscribeLayout, Allow),
        (Verb::WorkersSpawn, AllowIf),
        (Verb::WorkersList, Allow),
        (Verb::WorkersStatus, Allow),
        (Verb::WorkersTranscript, Allow),
        (Verb::WorkersSend, AllowIf),
        (Verb::WorkersInterrupt, AllowIf),
        (Verb::WorkersCollect, AllowIf),
        (Verb::WorkersCancel, AllowIf),
        (Verb::WorkersApprove, Refuse),
        (Verb::Hello, Allow),
        (Verb::PrQueueList, Allow),
        (Verb::WorkspacesList, Allow),
        (Verb::LaunchCatalog, Refuse),
        (Verb::LaunchOpen, Refuse),
        (Verb::ViewsSubscribe, Refuse),
        (Verb::ViewsGet, Refuse),
        (Verb::ActionsList, Refuse),
        (Verb::ActionsInvoke, Refuse),
        (Verb::WsTicket, Refuse),
        (Verb::CiRerun, Refuse),
        (Verb::CiCancel, Refuse),
        (Verb::CiTrigger, Refuse),
        (Verb::GitSync, Refuse),
        (Verb::GitDiff, Refuse),
        (Verb::GitUnstage, Refuse),
        (Verb::GitDiscard, Refuse),
        (Verb::GitStageLines, Refuse),
        (Verb::BindingsList, Refuse),
        (Verb::BindingsSet, Refuse),
        (Verb::ConnectionsAct, Refuse),
        (Verb::WorkspacesAdd, Refuse),
        (Verb::WorkspacesRemove, Refuse),
        (Verb::WorktreeRemove, Refuse),
        (Verb::WorktreeRename, Refuse),
        (Verb::SidebarReorder, Refuse),
        (Verb::PoolTargetAdjust, Refuse),
        (Verb::NotifyMarkRead, Refuse),
        (Verb::NotifyMarkAllRead, Refuse),
        (Verb::InfoGet, Refuse),
        (Verb::PrQueueAdd, Refuse),
        (Verb::PrQueueRefresh, Refuse),
        (Verb::SharesStart, Refuse),
        (Verb::SharesStop, Refuse),
        (Verb::ForwardsAdd, Refuse),
        (Verb::ForwardsRemove, Refuse),
    ];

    fn kind(r: Rule) -> Kind {
        match r {
            Rule::Allow => Allow,
            Rule::AllowIf => AllowIf,
            Rule::Refuse(_) => Refuse,
        }
    }

    fn good_open() -> OpenShape<'static> {
        OpenShape {
            worktree: Some("/w/feature"),
            agent: Some(AgentShape {
                name: "coder",
                prompt_len: 12,
                ..AgentShape::default()
            }),
            ..OpenShape::default()
        }
    }

    fn open(shape: OpenShape<'_>) -> Result<(), ConfineRefusal> {
        check(Verb::OpenSession, &RequestShape::Open(shape))
    }

    #[test]
    fn every_verb_has_a_pinned_row() {
        assert_eq!(TABLE.len(), Verb::ALL.len(), "TABLE must pin every verb");
        for verb in Verb::ALL {
            let pinned = TABLE
                .iter()
                .find(|(v, _)| v == verb)
                .unwrap_or_else(|| panic!("{verb:?} has no pinned Lead row"));
            assert_eq!(kind(rule(*verb)), pinned.1, "{verb:?}");
        }
    }

    #[test]
    fn admin_and_exec_verbs_are_always_refused() {
        for verb in Verb::ALL {
            if matches!(required_scope(*verb), Scope::Admin | Scope::Exec) {
                assert_eq!(kind(rule(*verb)), Refuse, "{verb:?}");
            }
        }
    }

    #[test]
    fn refused_verbs_refuse_with_the_prefix_and_capability() {
        for verb in Verb::ALL {
            let got = check(*verb, &RequestShape::Opaque);
            match kind(rule(*verb)) {
                Allow => assert!(got.is_ok(), "{verb:?}"),
                AllowIf => assert_eq!(got, Err(ConfineRefusal::Unshaped(*verb))),
                Refuse => {
                    let msg = got.unwrap_err().to_string();
                    assert!(msg.starts_with(REFUSAL_PREFIX), "{msg}");
                }
            }
        }
        let msg = check(Verb::WorktreeSandboxProfileSet, &RequestShape::Opaque)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("worktrees.sandbox_profile_set"), "{msg}");
    }

    fn agent_run_body() -> serde_json::Value {
        serde_json::json!({ "issue_id": "linear:THE-1", "repo": "/r", "new_worktree": true })
    }

    #[test]
    fn agent_run_is_daemon_gated() {
        assert_eq!(check(Verb::AgentRun, &RequestShape::DaemonGated), Ok(()));
        assert_eq!(
            check(Verb::AgentRun, &RequestShape::Opaque),
            Err(ConfineRefusal::Unshaped(Verb::AgentRun))
        );
        // Its MCP-process twin stays refused.
        assert!(check(Verb::AgentDispatch, &RequestShape::DaemonGated).is_err());
    }

    #[test]
    fn agent_run_accepts_an_issue_and_one_worktree_choice() {
        let mut new = agent_run_body();
        new["stage"] = serde_json::Value::Null;
        assert_eq!(
            check_agent_run(&new),
            Ok(LeadRun {
                issue_id: "linear:THE-1".into(),
                repo: "/r".into(),
                stage: None,
                agent: None,
                prompt: None,
                target: LeadRunTarget::New,
            })
        );
        let existing = serde_json::json!({
            "issue_id": "linear:THE-1", "repo": "/r", "worktree": "/w/a",
            "stage": "coder", "agent": "codex"
        });
        let run = check_agent_run(&existing).unwrap();
        assert_eq!(run.target, LeadRunTarget::Registered("/w/a".into()));
        assert_eq!(run.stage.as_deref(), Some("coder"));
        assert_eq!(run.agent.as_deref(), Some("codex"));
    }

    #[test]
    fn agent_run_accepts_a_prompt_up_to_the_leads_limit() {
        let mut body = agent_run_body();
        body["prompt"] = serde_json::json!("p".repeat(MAX_LEAD_PROMPT_BYTES));
        let prompt = check_agent_run(&body).unwrap().prompt.unwrap();
        assert_eq!(prompt.len(), MAX_LEAD_PROMPT_BYTES);
        let len = MAX_LEAD_PROMPT_BYTES + 1;
        body["prompt"] = serde_json::json!("p".repeat(len));
        assert_eq!(
            check_agent_run(&body),
            Err(ConfineRefusal::PromptTooLarge { len })
        );
    }

    #[test]
    fn agent_run_refuses_caller_paths_and_argv() {
        for key in [
            "argv",
            "command",
            "cwd",
            "path",
            "base",
            "env",
            "exec_env",
            "placement",
        ] {
            let mut body = agent_run_body();
            body[key] = serde_json::json!("x");
            let refusal = check_agent_run(&body).unwrap_err();
            assert_eq!(refusal, ConfineRefusal::AgentRunField(key.into()));
            assert!(refusal.to_string().starts_with(REFUSAL_PREFIX), "{refusal}");
        }
        for (key, value) in [
            ("issue_id", serde_json::Value::Null),
            ("repo", serde_json::json!("  ")),
            ("stage", serde_json::json!(3)),
            ("agent", serde_json::json!("../sh")),
            ("prompt", serde_json::json!(" \n")),
            ("new_worktree", serde_json::json!("yes")),
        ] {
            let mut body = agent_run_body();
            body[key] = value;
            assert_eq!(
                check_agent_run(&body),
                Err(ConfineRefusal::AgentRunField(key.into()))
            );
        }
        assert!(check_agent_run(&serde_json::json!([])).is_err());
    }

    #[test]
    fn agent_run_needs_one_target() {
        for mut body in [
            serde_json::json!({}),
            serde_json::json!({ "new_worktree": false }),
            serde_json::json!({ "worktree": "/w/a", "new_worktree": true }),
            serde_json::json!({ "worktree": "relative/path" }),
        ] {
            body["issue_id"] = serde_json::json!("linear:THE-1");
            body["repo"] = serde_json::json!("/r");
            assert_eq!(check_agent_run(&body), Err(ConfineRefusal::AgentRunTarget));
        }
    }

    #[test]
    fn b155_rows_redeem_and_halt_refused_outward_and_profile_env_daemon_gated() {
        for verb in [
            Verb::ApprovalsRedeem,
            Verb::ApprovalsAnswer,
            Verb::AutomationsHalt,
        ] {
            let msg = check(verb, &RequestShape::Opaque).unwrap_err().to_string();
            assert!(msg.starts_with(REFUSAL_PREFIX), "{msg}");
        }
        assert!(
            check(Verb::ApprovalsRedeem, &RequestShape::Opaque)
                .unwrap_err()
                .to_string()
                .contains("phone")
        );
        for verb in [
            Verb::IssuesUpdate,
            Verb::IssuesComment,
            Verb::McpProxyProfileEnv,
        ] {
            assert_eq!(rule(verb), Rule::AllowIf, "{verb:?}");
            assert!(check(verb, &RequestShape::DaemonGated).is_ok(), "{verb:?}");
            assert_eq!(
                check(verb, &RequestShape::Opaque),
                Err(ConfineRefusal::Unshaped(verb))
            );
        }
        // DaemonGated is not a pass for any other verb.
        assert_eq!(
            check(Verb::OpenSession, &RequestShape::DaemonGated),
            Err(ConfineRefusal::Unshaped(Verb::OpenSession))
        );
    }

    #[test]
    fn redact_credentials_replaces_both_token_shapes() {
        let id = "0123abcd";
        let secret = "f".repeat(64);
        let control = format!("tgc1_{id}_{secret}");
        let code = format!("tgp1_{id}_{secret}");
        assert!(crate::control::parse_token(&control).is_some());
        assert!(crate::control::parse_token(&code).is_some());
        let text = format!("token={control}\ncode:{code}{code} end é");
        let got = redact_credentials(&text);
        assert_eq!(
            got,
            format!(
                "token={REDACTED_CREDENTIAL}\ncode:{REDACTED_CREDENTIAL}{REDACTED_CREDENTIAL} end é"
            )
        );
        // Nothing to redact: borrowed, unchanged.
        for clean in [
            "plain text".to_string(),
            format!("tgp1_{id}_{}", "g".repeat(64)),
            format!("tgp1_{}_{secret}", "ABCDEF01"),
            format!("tgc1_{id}_{}", "f".repeat(63)),
            format!("tgx1_{id}_{secret}"),
            "tgc1_".to_string(),
        ] {
            let got = redact_credentials(&clean);
            assert!(matches!(got, std::borrow::Cow::Borrowed(_)), "{clean}");
            assert_eq!(got, clean);
        }
    }

    /// THE-3389: a Lead snapshot is a repaint frame, not plain text. A token
    /// soft-wrapped across rows carries the encoder's reset + cursor move
    /// between its halves, and a coloured token carries SGR runs; both must
    /// still be redacted, keeping the interleaved sequences so the frame's
    /// layout survives.
    #[test]
    fn redact_credentials_sees_through_wraps_and_sgr() {
        use crate::term_snapshot::{ScreenSnapshot, SnapCell, encode_ansi};
        let id = "0123abcd";
        let secret = "e".repeat(64);
        let token = format!("tgc1_{id}_{secret}");

        // The real encoder: `token=` at column 0 of an 80-column pane puts
        // the 78-byte token across the row boundary.
        let line = format!("token={token}");
        let cols = 80u16;
        let rows = 3u16;
        let mut cells = vec![SnapCell::default(); cols as usize * rows as usize];
        for (cell, ch) in cells.iter_mut().zip(line.chars()) {
            cell.text = ch.to_string();
        }
        let snap = ScreenSnapshot {
            rows,
            cols,
            cursor: (0, 0),
            cursor_visible: true,
            alt_screen: false,
            app_cursor: false,
            bracketed_paste: false,
            modify_other_keys: 0,
            mouse: 0,
            sgr_mouse: false,
            utf8_mouse: false,
            focus_reporting: false,
            application_keypad: false,
            alternate_scroll: false,
            kitty_keyboard_flags: 0,
            title: String::new(),
            history_tail: String::new(),
            cells,
            seq: 0,
        };
        let frame = String::from_utf8(encode_ansi(&snap)).unwrap();
        assert!(!frame.contains(&token), "the frame splits the token");
        let got = redact_credentials(&frame);
        assert!(!got.contains(&secret[..8]), "{got:?}");
        assert!(got.contains(REDACTED_CREDENTIAL), "{got:?}");
        // The second row's cursor move survives.
        assert!(got.contains("\x1b[2;1H"), "{got:?}");

        // Hand-built shapes: CR/LF wrap and SGR colouring.
        let (head, tail) = token.split_at(40);
        for (text, keep) in [
            (format!("x{head}\r\n{tail}y"), "\r\n"),
            (
                format!("x\x1b[31m{head}\x1b[0;1m{tail}\x1b[0my"),
                "\x1b[0;1m",
            ),
        ] {
            let got = redact_credentials(&text);
            assert!(!got.contains(&secret[..8]), "{text:?} -> {got:?}");
            assert!(got.starts_with('x') && got.ends_with('y'), "{got:?}");
            assert!(got.contains(REDACTED_CREDENTIAL), "{got:?}");
            assert!(got.contains(keep), "{got:?}");
        }

        // An OSC payload can carry a second complete credential. Sanitizing
        // the wrapped token must not pass the skipped payload through raw.
        let second = format!("tgc1_0123abcd_{}", "f".repeat(64));
        let nested = format!("x{head}\x1b]0;{second}\x07{tail}y");
        let got = redact_credentials(&nested);
        assert_eq!(got.matches(REDACTED_CREDENTIAL).count(), 2, "{got:?}");
        assert!(!got.contains(&secret[..8]), "{got:?}");
        assert!(!got.contains(&"f".repeat(8)), "{got:?}");

        // A broken token stays untouched even with sequences in between.
        let clean = format!("{head}\x1b[0m{}", &tail[1..]);
        assert!(matches!(
            redact_credentials(&clean),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    #[test]
    fn lead_may_pause_automations_but_never_resume_them() {
        // THE-2197: the kill switch is one-way for the Lead.
        assert_eq!(rule(Verb::AutomationsPause), Rule::Allow);
        assert!(check(Verb::AutomationsPause, &RequestShape::Opaque).is_ok());
        assert!(matches!(rule(Verb::AutomationsResume), Rule::Refuse(_)));
        let msg = check(Verb::AutomationsResume, &RequestShape::Opaque)
            .unwrap_err()
            .to_string();
        assert!(msg.starts_with(REFUSAL_PREFIX), "{msg}");
        assert!(
            msg.contains("only the operator resumes automations"),
            "{msg}"
        );
    }

    #[test]
    fn sandbox_profile_set_is_refused() {
        assert!(matches!(
            check(Verb::WorktreeSandboxProfileSet, &RequestShape::Opaque),
            Err(ConfineRefusal::Verb { .. })
        ));
    }

    #[test]
    fn split_fork_and_attach_are_refused() {
        for verb in [
            Verb::Split,
            Verb::ForkSession,
            Verb::Attach,
            Verb::GitCommit,
            Verb::OpenEditor,
        ] {
            assert!(
                matches!(
                    check(verb, &RequestShape::Opaque),
                    Err(ConfineRefusal::Verb { .. })
                ),
                "{verb:?}"
            );
        }
    }

    #[test]
    fn session_input_is_allow_if_plain_text() {
        assert_eq!(rule(Verb::SendInput), Rule::AllowIf);
        assert_eq!(
            check(
                Verb::SendInput,
                &RequestShape::Input {
                    bytes: b"yes, use the second option\r"
                }
            ),
            Ok(())
        );
        assert_eq!(
            check(Verb::SendInput, &RequestShape::Input { bytes: b"\x1b[A" }),
            Err(ConfineRefusal::Input(InputRefusal::Escape))
        );
        assert_eq!(
            check(Verb::SendInput, &RequestShape::Input { bytes: b"\x03" }),
            Err(ConfineRefusal::Input(InputRefusal::Control(3)))
        );
        let big = vec![b'x'; MAX_LEAD_INPUT_BYTES + 1];
        assert!(matches!(
            check(Verb::SendInput, &RequestShape::Input { bytes: &big }),
            Err(ConfineRefusal::Input(InputRefusal::TooLarge { .. }))
        ));
        // gRPC carries no shape: refused, not allowed.
        assert_eq!(
            check(Verb::SendInput, &RequestShape::Opaque),
            Err(ConfineRefusal::Unshaped(Verb::SendInput))
        );
        // An input shape never satisfies another verb.
        assert_eq!(
            check(Verb::OpenSession, &RequestShape::Input { bytes: b"x" }),
            Err(ConfineRefusal::Unshaped(Verb::OpenSession))
        );
    }

    #[test]
    fn a_configured_agent_in_a_worktree_is_allowed() {
        assert_eq!(open(good_open()), Ok(()));
        let same_cwd = OpenShape {
            cwd: Some("/w/feature"),
            ..good_open()
        };
        assert_eq!(open(same_cwd), Ok(()));
        let max_prompt = OpenShape {
            agent: Some(AgentShape {
                name: "coder",
                prompt_len: MAX_LEAD_PROMPT_BYTES,
                ..AgentShape::default()
            }),
            ..good_open()
        };
        assert_eq!(open(max_prompt), Ok(()));
    }

    #[test]
    fn raw_argv_is_refused() {
        let shape = OpenShape {
            argv_len: 1,
            ..good_open()
        };
        assert_eq!(open(shape), Err(ConfineRefusal::RawArgv));
        let bare = OpenShape {
            argv_len: 2,
            agent: None,
            ..OpenShape::default()
        };
        assert_eq!(open(bare), Err(ConfineRefusal::RawArgv));
    }

    #[test]
    fn a_program_or_a_parent_session_is_refused() {
        let program = OpenShape {
            program_set: true,
            ..good_open()
        };
        assert_eq!(open(program), Err(ConfineRefusal::Field("program")));
        let parent = OpenShape {
            parent_session_set: true,
            ..good_open()
        };
        assert_eq!(open(parent), Err(ConfineRefusal::Field("parent_session")));
    }

    #[test]
    fn env_is_refused() {
        let shape = OpenShape {
            env_len: 1,
            ..good_open()
        };
        assert_eq!(open(shape), Err(ConfineRefusal::EnvOverride));
    }

    #[test]
    fn a_missing_or_blank_agent_is_refused() {
        let none = OpenShape {
            agent: None,
            ..good_open()
        };
        assert_eq!(open(none), Err(ConfineRefusal::NoAgent));
        let blank = OpenShape {
            agent: Some(AgentShape {
                name: "  ",
                ..AgentShape::default()
            }),
            ..good_open()
        };
        assert_eq!(open(blank), Err(ConfineRefusal::NoAgent));
    }

    #[test]
    fn launch_knobs_the_lead_may_not_set_are_refused() {
        let capped = OpenShape {
            already_capped: true,
            ..good_open()
        };
        assert_eq!(open(capped), Err(ConfineRefusal::Field("already_capped")));
        let origin = OpenShape {
            automation_origin: true,
            ..good_open()
        };
        assert_eq!(
            open(origin),
            Err(ConfineRefusal::Field("automation_origin"))
        );
        for agent in [
            AgentShape {
                name: "coder",
                widen_permissions: true,
                ..AgentShape::default()
            },
            AgentShape {
                name: "coder",
                permissions_set: true,
                ..AgentShape::default()
            },
            AgentShape {
                name: "coder",
                fork: true,
                ..AgentShape::default()
            },
            AgentShape {
                name: "coder",
                native_session_id: true,
                ..AgentShape::default()
            },
            AgentShape {
                name: "coder",
                resume: true,
                ..AgentShape::default()
            },
            AgentShape {
                name: "coder",
                continue_last: true,
                ..AgentShape::default()
            },
        ] {
            let shape = OpenShape {
                agent: Some(agent),
                ..good_open()
            };
            assert!(matches!(open(shape), Err(ConfineRefusal::Field(_))));
        }
        let big = OpenShape {
            agent: Some(AgentShape {
                name: "coder",
                prompt_len: MAX_LEAD_PROMPT_BYTES + 1,
                ..AgentShape::default()
            }),
            ..good_open()
        };
        assert!(matches!(
            open(big),
            Err(ConfineRefusal::PromptTooLarge { .. })
        ));
    }

    /// Each refused launch knob is named in the refusal as the field the
    /// request set; `native_session_id` used to be reported as `fork`.
    #[test]
    fn refused_launch_knob_names_the_field_that_was_set() {
        let cases: [(AgentShape<'static>, &str); 6] = [
            (
                AgentShape {
                    widen_permissions: true,
                    ..AgentShape::default()
                },
                "widen_permissions",
            ),
            (
                AgentShape {
                    permissions_set: true,
                    ..AgentShape::default()
                },
                "permissions",
            ),
            (
                AgentShape {
                    fork: true,
                    ..AgentShape::default()
                },
                "fork",
            ),
            (
                AgentShape {
                    native_session_id: true,
                    ..AgentShape::default()
                },
                "native_session_id",
            ),
            (
                AgentShape {
                    resume: true,
                    ..AgentShape::default()
                },
                "resume",
            ),
            (
                AgentShape {
                    continue_last: true,
                    ..AgentShape::default()
                },
                "continue_last",
            ),
        ];
        for (agent, field) in cases {
            let shape = OpenShape {
                agent: Some(AgentShape {
                    name: "coder",
                    ..agent
                }),
                ..good_open()
            };
            let got = open(shape);
            assert_eq!(got, Err(ConfineRefusal::Field(field)), "{field}");
            let msg = got.unwrap_err().to_string();
            assert!(msg.contains(&format!("`{field}`")), "{msg}");
        }
    }

    #[test]
    fn worktree_and_cwd_rules() {
        let none = OpenShape {
            worktree: None,
            ..good_open()
        };
        assert_eq!(open(none), Err(ConfineRefusal::NoWorktree));
        let blank = OpenShape {
            worktree: Some(" "),
            ..good_open()
        };
        assert_eq!(open(blank), Err(ConfineRefusal::NoWorktree));
        let elsewhere = OpenShape {
            cwd: Some("/etc"),
            ..good_open()
        };
        assert_eq!(open(elsewhere), Err(ConfineRefusal::CwdOutsideWorktree));
    }

    #[test]
    fn an_unshaped_or_mismatched_allow_if_is_refused() {
        assert_eq!(
            check(
                Verb::OpenSession,
                &RequestShape::DispatchPut { session_id: false }
            ),
            Err(ConfineRefusal::Unshaped(Verb::OpenSession))
        );
        assert_eq!(
            check(Verb::DispatchesPut, &RequestShape::Open(good_open())),
            Err(ConfineRefusal::Unshaped(Verb::DispatchesPut))
        );
    }

    #[test]
    fn dispatch_put_may_not_bind_a_session() {
        assert_eq!(
            check(
                Verb::DispatchesPut,
                &RequestShape::DispatchPut { session_id: false }
            ),
            Ok(())
        );
        assert_eq!(
            check(
                Verb::DispatchesPut,
                &RequestShape::DispatchPut { session_id: true }
            ),
            Err(ConfineRefusal::DispatchSession)
        );
    }

    #[test]
    fn unregistered_worktree_is_refused() {
        let got = check_resolved_open(&ResolvedOpen {
            worktree: "/tmp/x",
            registered: false,
            backend: Some("bwrap"),
        });
        assert_eq!(
            got,
            Err(ConfineRefusal::UnregisteredWorktree("/tmp/x".into()))
        );
        assert!(got.unwrap_err().to_string().contains("/tmp/x"));
    }

    #[test]
    fn an_unsandboxed_resolution_is_refused_naming_the_backend() {
        for backend in ["host", "systemd", "jobobject", "devcontainer", "", "novel"] {
            let got = check_resolved_open(&ResolvedOpen {
                worktree: "/w/feature",
                registered: true,
                backend: Some(backend),
            });
            let err = got.unwrap_err();
            assert!(matches!(err, ConfineRefusal::Unsandboxed { .. }));
            let msg = err.to_string();
            assert!(
                msg.contains("/w/feature") && msg.contains("sandbox"),
                "{msg}"
            );
        }
        for backend in CONTAINED_BACKENDS.iter().copied() {
            assert_eq!(
                check_resolved_open(&ResolvedOpen {
                    worktree: "/w/feature",
                    registered: true,
                    backend: Some(backend),
                }),
                Ok(())
            );
        }
        // The pre-resolution check (no backend yet) only needs registration.
        assert_eq!(
            check_resolved_open(&ResolvedOpen {
                worktree: "/w/feature",
                registered: true,
                backend: None,
            }),
            Ok(())
        );
    }

    #[test]
    fn contained_backends_are_an_allowlist() {
        assert!(is_contained_backend("bwrap"));
        assert!(is_contained_backend(" podman-rootless "));
        assert!(!is_contained_backend("host"));
        assert!(!is_contained_backend("BWRAP"));
    }

    #[test]
    fn lead_labels_and_rule_ids() {
        assert!(is_lead_label("lead"));
        assert!(is_lead_label("lead:g/0"));
        assert!(!is_lead_label("leader"));
        assert!(!is_lead_label("lead-phone"));
        assert!(!is_lead_label("my lead"));
        assert!(!is_lead_label(""));
        assert!(is_lead_rule_id("lead:nightly"));
        assert!(!is_lead_rule_id("nightly"));
    }

    #[test]
    fn automation_rule_open_actions_name_an_agent_with_a_bounded_prompt() {
        assert_eq!(check_rule_open_action(Some("coder"), None), Ok(()));
        assert_eq!(check_rule_open_action(Some("coder"), Some("go")), Ok(()));
        assert_eq!(
            check_rule_open_action(None, Some("go")),
            Err(ConfineRefusal::AutomationAgent)
        );
        assert_eq!(
            check_rule_open_action(Some(" "), None),
            Err(ConfineRefusal::AutomationAgent)
        );
        let big = "x".repeat(MAX_LEAD_PROMPT_BYTES + 1);
        assert!(matches!(
            check_rule_open_action(Some("coder"), Some(&big)),
            Err(ConfineRefusal::PromptTooLarge { .. })
        ));
    }

    #[test]
    fn every_refusal_renders_with_the_prefix() {
        let all = [
            ConfineRefusal::Verb {
                verb: Verb::Split,
                why: "x",
            },
            ConfineRefusal::Unshaped(Verb::OpenSession),
            ConfineRefusal::RawArgv,
            ConfineRefusal::EnvOverride,
            ConfineRefusal::NoAgent,
            ConfineRefusal::NoWorktree,
            ConfineRefusal::CwdOutsideWorktree,
            ConfineRefusal::Field("fork"),
            ConfineRefusal::PromptTooLarge { len: 1 },
            ConfineRefusal::DispatchSession,
            ConfineRefusal::UnregisteredWorktree("/w".into()),
            ConfineRefusal::Unsandboxed {
                worktree: "/w".into(),
                backend: "host".into(),
            },
            ConfineRefusal::AutomationAgent,
            ConfineRefusal::Input(InputRefusal::Escape),
            ConfineRefusal::NotLeadWorker("abc".into()),
        ];
        for refusal in all {
            let msg = refusal.to_string();
            assert!(msg.starts_with(REFUSAL_PREFIX), "{msg}");
            assert!(msg.len() > REFUSAL_PREFIX.len(), "{msg}");
        }
    }
}
