//! The slot catalog: `(command path, arg id) → SourceKind`.
//!
//! This is the single source of truth for *which argument takes which values*.
//! Nothing binds a completer on the clap derive — the host walks [`CATALOG`] and
//! decorates the already-built command tree — which is what makes the host's
//! `completion_slots_are_bound_or_pinned` drift test meaningful: a new verb with
//! an uncompletable argument fails a test instead of quietly completing nothing.
//!
//! `command_path` is the space-joined path from the root: `"wt rm"`,
//! `"api call"`, `""` for a root-level argument.

/// Where a slot's values come from. Implemented-or-`reserved` in the repo's
/// seam idiom (`docs/ARCHITECTURE.md` §5): every value a slot can carry is
//  either served today or declared with the reason it is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceKind {
    // --- implemented, DB-derived (read-only state DB) -----------------------
    /// Registered worktree paths.
    Worktree,
    /// Known repositories / workspaces.
    Repo,
    /// Daemon sessions with a live lease.
    Session,
    /// Registered `[host.<name>]` aliases (named hosts recorded in the state DB).
    Host,

    // --- implemented, config-derived ----------------------------------------
    /// `[env.<name>]` execution environments.
    Env,
    /// Process profiles: roots under `<base>/profiles/` plus `[profiles.<name>]`
    /// config tables.
    Profile,
    /// Built-in and valid local user themes.
    Theme,
    /// `[[agents]]` names.
    Agent,
    /// `[[tools]]` names.
    Tool,
    /// Trusted `[[automations.rules]]` names.
    Automation,
    /// `[[plugins]]` ids.
    Plugin,
    /// `[[pipeline.stages]]` names.
    Stage,
    /// `[mcp_servers.<name>]` names.
    McpServer,
    /// `[[inbox.accounts]]` names.
    InboxAccount,
    /// Dotted config keys, as `config get`/`config set`/`--set` take them.
    ConfigKey,

    // --- implemented, in-process --------------------------------------------
    /// Capability ids from [`crate::capability::CATALOG`].
    Capability,
    /// Bindable action ids from [`crate::keymap::BUILTINS`].
    Action,
    /// Embedded skill package names. Configured user packages are discovered by
    /// the host and deliberately not walked on the latency-sensitive TAB path.
    Skill,
    /// Managed Whisper model names from the voice model catalog.
    VoiceModel,

    /// clap already completes this slot from the tree itself — subcommand
    /// names, flags, and `ValueEnum` arguments such as `completions <shell>`.
    /// Declared rather than left unclassified, so "clap has it" is a decision
    /// on the record and not an omission.
    Structural,

    /// Declared, accepted by the catalog, deliberately not served. The payload
    /// names *which* reserved source and carries the reason.
    Reserved(Reserved),
}

/// The reserved value sources, each with the reason it is not served at
/// `<TAB>` time. Same honesty rule as a `config_enum!` reserved `kind`: the
/// slot is on the record with its reason, rather than silently absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Reserved {
    /// Git refs.
    Branch,
    /// Pull requests.
    Pr,
    /// Issues.
    Issue,
    /// Agent-dispatch roster row ids (`agent_dispatches.id`). The roster is
    /// local SQLite, so a real source is implementable; nothing serves it yet.
    DispatchRow,
    /// Cloud-worker roster ids (`workers.id`, `wk-…`). Local SQLite like the
    /// dispatch roster, and reserved for the same reason.
    WorkerRow,
    /// Sidebar folder names (`folders.name`, per workspace). Local SQLite, so a
    /// real source is implementable; nothing serves it yet. Not `Freeform` —
    /// these are enumerable rows, and saying otherwise would be a lie on the
    /// record.
    Folder,
    /// Free-form scalars — a millisecond count, a duration — with no
    /// enumerable source. The engine's default (filenames) is the terminal
    /// answer; declared here so that is a decision on the record.
    Freeform,
}

impl Reserved {
    /// Every reserved source. Walked by the kind-coverage test.
    pub const ALL: &'static [Reserved] = &[
        Reserved::Branch,
        Reserved::Pr,
        Reserved::Issue,
        Reserved::DispatchRow,
        Reserved::WorkerRow,
        Reserved::Folder,
        Reserved::Freeform,
    ];

    /// The stable string id.
    pub fn kind(self) -> &'static str {
        match self {
            Reserved::Branch => "branch",
            Reserved::Pr => "pr",
            Reserved::Issue => "issue",
            Reserved::DispatchRow => "dispatch-row",
            Reserved::WorkerRow => "worker-row",
            Reserved::Folder => "folder",
            Reserved::Freeform => "freeform",
        }
    }

    /// Why it is reserved. Recorded here so a future implementer inherits the
    /// argument rather than re-deriving it.
    pub fn reason(self) -> &'static str {
        match self {
            Reserved::Branch => {
                "git I/O the <TAB> path declines to pay for; revisit once the \
                 git seam can be built without a full config load"
            }
            Reserved::Pr | Reserved::Issue => "network — a <TAB> must never make a forge call",
            Reserved::DispatchRow => {
                "the roster is local SQLite — a real source once the \
                 completion engine can read it without a full config load"
            }
            Reserved::WorkerRow => {
                "the worker roster is local SQLite — a real source once the \
                 completion engine can read it without a full config load, \
                 exactly as for the dispatch roster"
            }
            Reserved::Folder => {
                "folder names are local SQLite, scoped per workspace — a real \
                 source once the completion engine can read the state DB \
                 without a full config load, exactly as for the roster"
            }
            Reserved::Freeform => {
                "no enumerable source — a count or duration; the engine's \
                 default is the terminal answer by design"
            }
        }
    }
}

impl SourceKind {
    /// Every source kind, reserved ones included.
    pub const ALL: &'static [SourceKind] = &[
        SourceKind::Worktree,
        SourceKind::Repo,
        SourceKind::Session,
        SourceKind::Host,
        SourceKind::Env,
        SourceKind::Profile,
        SourceKind::Theme,
        SourceKind::Agent,
        SourceKind::Tool,
        SourceKind::Automation,
        SourceKind::Plugin,
        SourceKind::Stage,
        SourceKind::McpServer,
        SourceKind::InboxAccount,
        SourceKind::ConfigKey,
        SourceKind::Capability,
        SourceKind::Action,
        SourceKind::Skill,
        SourceKind::VoiceModel,
        SourceKind::Structural,
        SourceKind::Reserved(Reserved::Branch),
        SourceKind::Reserved(Reserved::Pr),
        SourceKind::Reserved(Reserved::Issue),
        SourceKind::Reserved(Reserved::DispatchRow),
        SourceKind::Reserved(Reserved::WorkerRow),
        SourceKind::Reserved(Reserved::Folder),
        SourceKind::Reserved(Reserved::Freeform),
    ];

    /// The stable string id, as `thegn doctor` and the drift test print it.
    pub fn kind(self) -> &'static str {
        match self {
            SourceKind::Worktree => "worktree",
            SourceKind::Repo => "repo",
            SourceKind::Session => "session",
            SourceKind::Host => "host",
            SourceKind::Env => "env",
            SourceKind::Profile => "profile",
            SourceKind::Theme => "theme",
            SourceKind::Agent => "agent",
            SourceKind::Tool => "tool",
            SourceKind::Automation => "automation",
            SourceKind::Plugin => "plugin",
            SourceKind::Stage => "stage",
            SourceKind::McpServer => "mcp-server",
            SourceKind::InboxAccount => "inbox-account",
            SourceKind::ConfigKey => "config-key",
            SourceKind::Capability => "capability",
            SourceKind::Action => "action",
            SourceKind::Skill => "skill",
            SourceKind::VoiceModel => "voice-model",
            SourceKind::Structural => "structural",
            SourceKind::Reserved(r) => r.kind(),
        }
    }

    /// Whether this kind produces candidates at `<TAB>` time.
    ///
    /// [`SourceKind::Structural`] is **not** implemented in this sense: clap
    /// serves it from the tree, and this module contributes nothing.
    pub fn is_implemented(self) -> bool {
        !matches!(self, SourceKind::Structural | SourceKind::Reserved(_))
    }

    /// Why the kind is reserved, if it is.
    pub fn reserved_reason(self) -> Option<&'static str> {
        match self {
            SourceKind::Reserved(r) => Some(r.reason()),
            _ => None,
        }
    }

    /// Whether serving this kind reads the state DB.
    pub fn reads_db(self) -> bool {
        matches!(
            self,
            SourceKind::Worktree | SourceKind::Repo | SourceKind::Session | SourceKind::Host
        )
    }

    /// Whether serving this kind needs the layered config loaded.
    pub fn reads_config(self) -> bool {
        matches!(
            self,
            SourceKind::Env
                | SourceKind::Profile
                | SourceKind::Agent
                | SourceKind::Tool
                | SourceKind::Automation
                | SourceKind::Plugin
                | SourceKind::Stage
                | SourceKind::McpServer
                | SourceKind::InboxAccount
                | SourceKind::ConfigKey
        )
    }
}

/// One catalog row: an argument somewhere in the command tree, and where its
/// values come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slot {
    /// Space-joined path from the root (`""` for a root-level argument).
    pub command_path: &'static str,
    /// The clap arg id (the field name, or the explicit `id`/`long`).
    pub arg_id: &'static str,
    pub source: SourceKind,
}

const fn slot(command_path: &'static str, arg_id: &'static str, source: SourceKind) -> Slot {
    Slot {
        command_path,
        arg_id,
        source,
    }
}

/// The catalog. Rows are grouped by source kind, and within a kind sorted by
/// command path, so a new verb lands next to its neighbours.
///
/// Not every implemented kind has a slot yet — `tool`, `plugin` and `action`
/// are served (and tested) but nothing in today's CLI grammar takes one, so
/// they wait for a verb rather than being bound to an approximation.
/// Everything a slot could take and this does not classify is pinned in
/// `test/completion-slot-ratchet.txt`, which only shrinks.
pub const CATALOG: &[Slot] = &[
    // --- worktree ---------------------------------------------------------
    // `worktree` is the `--worktree` flag; `worktree_pos` is the positional
    // twin the shared `WorktreeTarget` flattens in beside it.
    slot("agent run", "worktree", SourceKind::Worktree),
    slot("agent sessions", "worktree", SourceKind::Worktree),
    slot("ci cancel", "worktree", SourceKind::Worktree),
    slot("ci detect", "worktree", SourceKind::Worktree),
    slot("ci logs", "worktree", SourceKind::Worktree),
    slot("ci rerun", "worktree", SourceKind::Worktree),
    slot("ci runs", "worktree", SourceKind::Worktree),
    slot("ci trigger", "worktree", SourceKind::Worktree),
    slot("ci view", "worktree", SourceKind::Worktree),
    slot("clean", "worktree", SourceKind::Worktree),
    slot("diff", "worktree", SourceKind::Worktree),
    slot("disk", "worktree", SourceKind::Worktree),
    slot("info", "worktree", SourceKind::Worktree),
    slot("dispatch put", "worktree_path", SourceKind::Worktree),
    slot("env clear", "worktree", SourceKind::Worktree),
    slot("env clear", "worktree_pos", SourceKind::Worktree),
    slot("env deprovision", "worktree", SourceKind::Worktree),
    slot("env deprovision", "worktree_pos", SourceKind::Worktree),
    slot("env down", "worktree", SourceKind::Worktree),
    slot("env down", "worktree_pos", SourceKind::Worktree),
    slot("env forward", "worktree", SourceKind::Worktree),
    slot("env forward", "worktree_pos", SourceKind::Worktree),
    slot("env image-bake", "worktree", SourceKind::Worktree),
    slot("env image-bake", "worktree_pos", SourceKind::Worktree),
    slot("env pool-fill", "worktree", SourceKind::Worktree),
    slot("env pool-fill", "worktree_pos", SourceKind::Worktree),
    slot("env pool-fill", "size", SourceKind::Structural),
    slot("env provision", "worktree", SourceKind::Worktree),
    slot("env provision", "worktree_pos", SourceKind::Worktree),
    slot("env pull", "worktree", SourceKind::Worktree),
    slot("env pull", "worktree_pos", SourceKind::Worktree),
    slot("env restore", "worktree", SourceKind::Worktree),
    slot("env restore", "worktree_pos", SourceKind::Worktree),
    slot("env set", "worktree", SourceKind::Worktree),
    slot("env set", "worktree_pos", SourceKind::Worktree),
    slot("env show", "worktree", SourceKind::Worktree),
    slot("env show", "worktree_pos", SourceKind::Worktree),
    slot("env status", "worktree", SourceKind::Worktree),
    slot("env status", "worktree_pos", SourceKind::Worktree),
    slot("env snapshot", "worktree", SourceKind::Worktree),
    slot("env snapshot", "worktree_pos", SourceKind::Worktree),
    slot("env snapshots", "worktree", SourceKind::Worktree),
    slot("env snapshots", "worktree_pos", SourceKind::Worktree),
    slot("env up", "worktree", SourceKind::Worktree),
    slot("env up", "worktree_pos", SourceKind::Worktree),
    slot("forward stop", "worktree", SourceKind::Worktree),
    slot("integrate", "from", SourceKind::Worktree),
    slot("integrate", "into", SourceKind::Worktree),
    slot("integrate", "order", SourceKind::Worktree),
    slot("issue comment", "worktree", SourceKind::Worktree),
    slot("issue create", "worktree", SourceKind::Worktree),
    slot("issue list", "worktree", SourceKind::Worktree),
    slot("issue view", "worktree", SourceKind::Worktree),
    slot("land", "worktree", SourceKind::Worktree),
    slot("land", "worktree_pos", SourceKind::Worktree),
    slot("map", "worktree", SourceKind::Worktree),
    slot("merge add", "worktrees", SourceKind::Worktree),
    slot(
        "env create",
        "port",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "env create",
        "jump_host",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "env create",
        "transport",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot("host add", "port", SourceKind::Reserved(Reserved::Freeform)),
    slot(
        "host add",
        "jump_host",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "host add",
        "transport",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "env create",
        "egress",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "env create",
        "project_id",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "env create",
        "team_id",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "env reap",
        "provider",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    // An opaque id copied from an SSH job receipt; nothing serves it on <TAB>.
    slot(
        "job attach",
        "attempt_id",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    // A sprite name as the Sprites API lists it: listing would be a network
    // call on <TAB>, so it stays free text.
    slot(
        "env adopt",
        "name",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "env disown",
        "name",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    // A sprite name as the Sprites API lists it: listing would be a network
    // call on <TAB>, so it stays free text.
    slot(
        "fleet inspect",
        "name",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    // `env status --interval` is a count of seconds: no enumerable source.
    slot(
        "env status",
        "interval",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    // `job run --deadline` is a count of seconds: no enumerable source.
    slot(
        "job run",
        "deadline",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    // The recipe is a clap `ValueEnum` (`cargo-build`, `cargo-test`,
    // `cargo-clippy`, `cargo-nextest`).
    slot("job run", "recipe", SourceKind::Structural),
    // A shell line to classify: free text, nothing to enumerate.
    slot(
        "job match",
        "line",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    // The wrapped command line after `--`: free text.
    slot("job shim", "argv", SourceKind::Reserved(Reserved::Freeform)),
    // A directory path: the engine's filename completion serves it.
    slot("job shim-install", "dir", SourceKind::Structural),
    // Agent lifecycle hook: values come from the agent's own hook runner.
    slot(
        "agent hook",
        "agent",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "agent hook",
        "event",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "agent hook",
        "payload",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    // Detached sprite sessions: server-issued ids and a duration.
    slot(
        "sprite-exec",
        "attach",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "sprite-exec",
        "status",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "sprite-exec",
        "max",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot("merge add", "why", SourceKind::Reserved(Reserved::Freeform)),
    slot("merge history", "worktree", SourceKind::Worktree),
    slot("merge history", "limit", SourceKind::Structural),
    slot("merge land", "worktree", SourceKind::Worktree),
    slot("merge land", "worktree_pos", SourceKind::Worktree),
    slot("merge retry", "worktree", SourceKind::Worktree),
    slot("merge retry", "worktree_pos", SourceKind::Worktree),
    // `merge conflicts --issue` is a free-form heading label. There is no issue
    // provider behind this slot, so do not imply that Tab can discover ids.
    slot(
        "merge conflicts",
        "issue",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    // Reconciliation decisions are deliberately free-form `KEY=TEXT` pairs;
    // filenames are not a safe enumerable source and the prose is user-authored.
    slot(
        "merge conflicts",
        "decision",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    // Hidden in-sandbox bridge flags: seconds and counts, no enumerable source.
    slot(
        "bridge-revtunnel",
        "idle_secs",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "bridge-revtunnel",
        "lifetime_secs",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "bridge-revtunnel",
        "max_connections",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "bridge-revtunnel",
        "port",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "bridge-revtunnel",
        "write_stall_secs",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot("merge rm", "worktree", SourceKind::Worktree),
    slot("merge rm", "worktree_pos", SourceKind::Worktree),
    slot("notify push", "worktree", SourceKind::Worktree),
    slot("placement explain", "worktree", SourceKind::Worktree),
    slot("placement explain", "worktree_pos", SourceKind::Worktree),
    slot("placement plan", "worktree", SourceKind::Worktree),
    slot("placement plan", "worktree_pos", SourceKind::Worktree),
    // `plugin preview` value sources are structural or freeform scalars; paths use clap's filesystem completion.
    slot("plugin preview", "fixture", SourceKind::Structural),
    slot("plugin preview", "replay", SourceKind::Structural),
    slot("plugin preview", "record", SourceKind::Structural),
    slot("plugin preview", "plugin_dir", SourceKind::Structural),
    slot(
        "plugin preview",
        "size",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "plugin preview",
        "wait_ms",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot("pr approve", "worktree", SourceKind::Worktree),
    slot("pr auto-merge", "worktree", SourceKind::Worktree),
    slot("pr comment", "worktree", SourceKind::Worktree),
    slot("pr create", "worktree", SourceKind::Worktree),
    slot("pr diff", "worktree", SourceKind::Worktree),
    slot("pr merge", "worktree", SourceKind::Worktree),
    slot("pr open", "worktree", SourceKind::Worktree),
    slot("pr queue add", "worktree", SourceKind::Worktree),
    slot("pr ready", "worktree", SourceKind::Worktree),
    slot("pr rerun-checks", "worktree", SourceKind::Worktree),
    slot("pr review", "worktree", SourceKind::Worktree),
    slot("pr reviews", "worktree", SourceKind::Worktree),
    slot("pr status", "worktree", SourceKind::Worktree),
    slot("sandbox-argv", "worktree", SourceKind::Worktree),
    slot("sandbox-argv", "worktree_pos", SourceKind::Worktree),
    // Container names are runtime-owned free-form values; a future completer
    // can enumerate the local estate without changing these argument ids.
    slot(
        "sandbox ctl",
        "name",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot("sandbox ctl", "op", SourceKind::Structural),
    slot(
        "sandbox logs",
        "name",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "sandbox logs",
        "tail",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot("wt new", "isolation", SourceKind::Structural),
    slot("wt new", "account", SourceKind::Structural),
    slot("wt new", "batch", SourceKind::Structural),
    slot("sandbox profile show", "worktree", SourceKind::Worktree),
    slot("sandbox profile set", "worktree", SourceKind::Worktree),
    slot("sandbox profile clear", "worktree", SourceKind::Worktree),
    slot("sandbox profile set", "isolation", SourceKind::Structural),
    slot("sandbox profile show", "worktree_pos", SourceKind::Worktree),
    slot("sandbox profile set", "worktree_pos", SourceKind::Worktree),
    slot(
        "sandbox profile clear",
        "worktree_pos",
        SourceKind::Worktree,
    ),
    slot("session open", "worktree", SourceKind::Worktree),
    slot("session open", "track", SourceKind::Structural),
    slot("session open", "account", SourceKind::Structural),
    // A backend name on the chosen agent, and a harness-native session id.
    slot("session open", "backend", SourceKind::Structural),
    slot("session open", "resume", SourceKind::Structural),
    slot("session open", "brief_file", SourceKind::Structural),
    slot(
        "session open",
        "permissions",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot("session open", "vars", SourceKind::Structural),
    slot("agent backends", "agent", SourceKind::Structural),
    // `agent run` (THE-2005): backend, brief, bindings, tracked issue id and
    // timeout are structural; task text itself has no value source.
    slot("agent run", "backend", SourceKind::Structural),
    slot("agent run", "brief_file", SourceKind::Structural),
    slot("agent run", "var", SourceKind::Structural),
    slot("agent run", "track", SourceKind::Structural),
    slot("agent run", "account", SourceKind::Structural),
    slot("agent run", "timeout", SourceKind::Structural),
    slot("fleet lanes add", "brief_file", SourceKind::Structural),
    slot("fleet lanes add", "issue", SourceKind::Structural),
    // THE-3117: `issue handoff` takes a free-form issue key.
    slot("issue handoff", "issue", SourceKind::Structural),
    slot("fleet lanes show", "id", SourceKind::Structural),
    slot("fleet lanes status", "queue", SourceKind::Structural),
    slot("issue tracker close", "account", SourceKind::Structural),
    slot("issue tracker close", "comment", SourceKind::Structural),
    slot("issue tracker close", "id", SourceKind::Structural),
    slot("issue tracker create", "account", SourceKind::Structural),
    slot("issue tracker create", "body_file", SourceKind::Structural),
    slot(
        "issue tracker create",
        "children_file",
        SourceKind::Structural,
    ),
    slot("issue tracker create", "labels", SourceKind::Structural),
    slot("issue tracker create", "parent", SourceKind::Structural),
    slot("issue tracker create", "priority", SourceKind::Structural),
    slot("issue tracker create", "project", SourceKind::Structural),
    slot("issue tracker create", "title", SourceKind::Structural),
    slot("scrub", "paths", SourceKind::Structural),
    slot("stop", "project", SourceKind::Structural),
    slot("stop", "worktree", SourceKind::Worktree),
    slot(
        "fleet lanes add",
        "priority",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "fleet lanes add",
        "queue",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "fleet lanes list",
        "queue",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "agent run",
        "prompt",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    // `agent result`: a dispatch row number and a session id, both free-form.
    slot("agent result", "row", SourceKind::Structural),
    slot("agent result", "session", SourceKind::Structural),
    // `session search`: a free-form query and a clap `value_parser` scope.
    slot("session search", "query", SourceKind::Structural),
    slot("session search", "scope", SourceKind::Structural),
    slot("session fork", "worktree", SourceKind::Worktree),
    slot("session move", "worktree", SourceKind::Worktree),
    slot("share start", "worktree", SourceKind::Worktree),
    slot("share stop", "worktree", SourceKind::Worktree),
    slot("sprite-proxy", "worktree", SourceKind::Worktree),
    // Hidden rotation custody proofs are generated by the host and deliberately
    // have no discoverable value source. Classify them so adding the safety
    // assertions does not silently turn them into filename completions.
    slot(
        "sprite-proxy",
        "expected_account",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "sprite-proxy",
        "expected_instance",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "sprite-proxy",
        "expected_provider",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot("wt claim", "paths", SourceKind::Structural),
    slot("wt clean", "worktree", SourceKind::Worktree),
    slot("wt diff", "worktree", SourceKind::Worktree),
    slot("wt disk", "worktree", SourceKind::Worktree),
    // "Worktree path or branch name" — the source offers both.
    slot("wt folder", "worktree", SourceKind::Worktree),
    slot("wt rm", "target", SourceKind::Worktree),
    slot("wt reopen", "path", SourceKind::Structural),
    // --- repo -------------------------------------------------------------
    slot("autopilot status", "repo", SourceKind::Repo),
    slot("config explain", "repo", SourceKind::Repo),
    slot("open", "repo", SourceKind::Repo),
    slot("info", "workspace", SourceKind::Repo),
    // `program` is the canonical spelling; clap's visible `project` alias
    // resolves to the same command tree, so one canonical path covers both.
    slot("program assign", "repo", SourceKind::Repo),
    slot("repo trust", "path", SourceKind::Repo),
    slot("repo provenance", "path", SourceKind::Repo),
    // `repo forget`: the workspaces to forget, or (`--keep`) the ones to keep.
    slot("repo forget", "paths", SourceKind::Repo),
    slot("repo forget", "keep", SourceKind::Repo),
    // The source database is a filesystem path.
    slot("repo forget", "copy_from", SourceKind::Structural),
    // The hidden legacy top-level alias of `repo trust`.
    slot("repo-trust", "path", SourceKind::Repo),
    slot("wt new", "repo", SourceKind::Repo),
    // Program names are existing DB-backed groups, while `wt new --program`
    // selects one for the cross-repo operation.
    slot(
        "program assign",
        "project",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "program create",
        "name",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "program rename",
        "name",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "program rename",
        "new_name",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "program rm",
        "name",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "wt new",
        "program",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot("zone assign", "repo", SourceKind::Repo),
    // --- session ----------------------------------------------------------
    slot("attach", "session", SourceKind::Session),
    slot("dispatch put", "session", SourceKind::Session),
    slot("events tail", "session", SourceKind::Session),
    // THE-111: `events layout` streams one live session's semantic layout.
    slot("events layout", "session", SourceKind::Session),
    slot("session attach", "session", SourceKind::Session),
    slot("session attach", "session_pos", SourceKind::Session),
    slot("session fork", "session", SourceKind::Session),
    // A native harness id is not enumerable through the daemon session source;
    // recorded rows are selected through `agent.sessions` and the remaining
    // provider-specific value is deliberately free-form.
    slot(
        "session fork",
        "harness",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot("session record", "session", SourceKind::Session),
    slot("session send", "session", SourceKind::Session),
    slot(
        "session send",
        "key",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot("session snapshot", "session", SourceKind::Session),
    slot("session snapshot", "session_pos", SourceKind::Session),
    slot("session split", "session", SourceKind::Session),
    slot("session wait", "session", SourceKind::Session),
    slot("session wait", "session_pos", SourceKind::Session),
    // --- host -------------------------------------------------------------
    // The `hosts` table — hosts thegn has actually registered. NOT the same as
    // `sandbox prune --host`, which takes a `[host.<name>]` config key and is
    // therefore still pinned.
    slot("host drain", "name", SourceKind::Host),
    slot("host probe", "name", SourceKind::Host),
    slot("host provision", "name", SourceKind::Host),
    slot("host rm", "name", SourceKind::Host),
    slot("host rm-cache", "name", SourceKind::Host),
    slot("host status", "name", SourceKind::Host),
    // --- env (`[env.<name>]`) ---------------------------------------------
    // `env create name` is deliberately absent: it names a NEW env, so
    // completing the existing ones would be actively misleading.
    slot("agent run", "env", SourceKind::Env),
    slot("builder admit", "env", SourceKind::Env),
    slot("builder status", "env", SourceKind::Env),
    slot("env adopt", "env", SourceKind::Env),
    slot("env deprovision", "env", SourceKind::Env),
    slot("env rm", "name", SourceKind::Env),
    slot("env set", "name", SourceKind::Env),
    slot("env test", "name", SourceKind::Env),
    slot("fleet list", "env", SourceKind::Env),
    slot("fleet inspect", "env", SourceKind::Env),
    slot("vps-ssh", "provider_env", SourceKind::Env),
    slot(
        "fleet remotes",
        "filter",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "fleet remotes",
        "sort",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "fleet remotes",
        "width",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot("job run", "runner", SourceKind::Env),
    slot("wt new", "env", SourceKind::Env),
    // --- profile (`[profiles.<name>]`) -------------------------------------
    // A `global = true` arg: classified once at the root, and clap propagates
    // the binding into every subcommand with the arg itself.
    slot("", "profile", SourceKind::Profile),
    // `--connect ORIGIN`: a remote daemon URL, typed or pasted; no local source.
    slot("", "connect", SourceKind::Reserved(Reserved::Freeform)),
    slot("session move", "to_profile", SourceKind::Profile),
    // --- agent (`[[agents]]`) ----------------------------------------------
    // Both slots also accept an `[[tools]]` name or a bare provider id; the
    // configured agents are the useful majority and the arg stays free-form.
    slot("agent run", "agent", SourceKind::Agent),
    slot("dispatch put", "agent_name", SourceKind::Agent),
    slot("session open", "agent", SourceKind::Agent),
    slot("session fork", "agent", SourceKind::Agent),
    // --- pipeline stage (`[[pipeline.stages]]` names) ----------------------
    slot("dispatch put", "stage", SourceKind::Stage),
    slot("session open", "stage", SourceKind::Stage),
    // --- automation (`[[automations.rules]]`) -----------------------------
    slot("automations test", "rule", SourceKind::Automation),
    slot("automations rm", "rule", SourceKind::Automation),
    slot("automations runs", "rule", SourceKind::Automation),
    // A cwd is a filesystem path; clap's structural/path completer owns it.
    slot("session fork", "cwd", SourceKind::Structural),
    // --- pipeline run-completion (THE-76) -----------------------------------
    // Roster row ids: local SQLite, so a real source is implementable — but
    // nothing serves them yet (see `Reserved::DispatchRow`).
    slot(
        "dispatch verify",
        "id",
        SourceKind::Reserved(Reserved::DispatchRow),
    ),
    slot(
        "dispatch gate",
        "id",
        SourceKind::Reserved(Reserved::DispatchRow),
    ),
    slot(
        "dispatch commit",
        "id",
        SourceKind::Reserved(Reserved::DispatchRow),
    ),
    // `--msg-file` is a filesystem path (clap's path completer); `--trailer`
    // is a free-form `Key: value` line.
    slot("dispatch commit", "msg_file", SourceKind::Structural),
    slot("dispatch commit", "trailer", SourceKind::Structural),
    slot(
        "dispatch wait",
        "row",
        SourceKind::Reserved(Reserved::DispatchRow),
    ),
    slot(
        "dispatch wait",
        "rows",
        SourceKind::Reserved(Reserved::DispatchRow),
    ),
    slot(
        "session open",
        "parent",
        SourceKind::Reserved(Reserved::DispatchRow),
    ),
    // `--resume-work <row>` targets the same roster (THE-86 chunk 1).
    slot(
        "session open",
        "resume_work",
        SourceKind::Reserved(Reserved::DispatchRow),
    ),
    // --- pipeline supervisor -------------------------------------------------
    // The read-only supervisor verbs narrow by the same two things the roster is
    // keyed on, so they reuse the roster's own reserved sources rather than
    // introducing a third vocabulary for values that already have one.
    slot(
        "supervise plan",
        "issue",
        SourceKind::Reserved(Reserved::Issue),
    ),
    slot(
        "supervise status",
        "issue",
        SourceKind::Reserved(Reserved::Issue),
    ),
    slot(
        "supervise validations",
        "row",
        SourceKind::Reserved(Reserved::DispatchRow),
    ),
    // --all pages the roster (THE-259 slice f).
    slot(
        "supervise plan",
        "limit",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "supervise plan",
        "before",
        SourceKind::Reserved(Reserved::DispatchRow),
    ),
    slot(
        "supervise status",
        "limit",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "supervise status",
        "before",
        SourceKind::Reserved(Reserved::DispatchRow),
    ),
    // `--chunk <path>` records the chunk file a row dispatches under (THE-86
    // chunk 3) — a path under the worktree, like `parent_artifact`, so the
    // engine's filesystem completion is the intended behavior.
    slot("dispatch put", "chunk", SourceKind::Structural),
    slot("dispatch put", "force_reason", SourceKind::Structural),
    slot("session open", "chunk", SourceKind::Structural),
    // --- pipeline slot claim + monitor lease --------------------------------
    // `dispatch claim` takes the same operands as `dispatch put`, so it takes
    // the same sources; `--artifact` is a path under the worktree (structural),
    // which is also why the claim verb does not inherit `put`'s pinned
    // `artifact` debt.
    slot("dispatch claim", "worktree_path", SourceKind::Worktree),
    slot("dispatch claim", "agent_name", SourceKind::Agent),
    slot("dispatch claim", "stage", SourceKind::Stage),
    slot("dispatch claim", "artifact", SourceKind::Structural),
    slot("dispatch claim", "chunk", SourceKind::Structural),
    slot(
        "dispatch claim",
        "parent",
        SourceKind::Reserved(Reserved::DispatchRow),
    ),
    // The override's justification — operator prose, like a report body.
    slot("dispatch claim", "allow_duplicate", SourceKind::Structural),
    slot(
        "dispatch claim",
        "allow_scope_overlap",
        SourceKind::Structural,
    ),
    // Lead lease proof values required by pipeline mutations.
    slot("dispatch claim", "lease", SourceKind::Structural),
    slot("dispatch claim", "owner", SourceKind::Structural),
    slot("dispatch claim", "lease_gen", SourceKind::Structural),
    slot(
        "dispatch claim",
        "why",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot("dispatch put", "lease", SourceKind::Structural),
    slot("dispatch put", "owner", SourceKind::Structural),
    slot("dispatch put", "lease_gen", SourceKind::Structural),
    slot(
        "dispatch put",
        "why",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot("dispatch set-status", "lease", SourceKind::Structural),
    slot("dispatch set-status", "owner", SourceKind::Structural),
    slot("dispatch set-status", "lease_gen", SourceKind::Structural),
    slot("session open", "lease", SourceKind::Structural),
    slot("session open", "owner", SourceKind::Structural),
    slot("session open", "lease_gen", SourceKind::Structural),
    // The lease verbs take an action word, an owner token, a TTL and a lease
    // name: all operator-chosen strings with no enumerable source.
    slot("dispatch lease", "action", SourceKind::Structural),
    slot("dispatch lease", "owner", SourceKind::Structural),
    slot("dispatch lease", "ttl", SourceKind::Structural),
    slot("dispatch lease", "name", SourceKind::Structural),
    // A tracker issue id in roster form (`linear:THE-76`) — network, like
    // every issue argument.
    slot(
        "session open",
        "issue",
        SourceKind::Reserved(Reserved::Issue),
    ),
    // A millisecond count — no enumerable source, on the record.
    slot(
        "dispatch wait",
        "timeout",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    // `dispatch set-status --why` is the reason recorded on a bad outcome. Free
    // prose with nothing to enumerate — `Freeform` rather than `Structural`,
    // because clap cannot complete it from the tree and saying otherwise would
    // record the wrong reason for leaving it unsourced.
    slot(
        "dispatch set-status",
        "why",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    // --- pipeline report/note/status (THE-88) -----------------------------
    // `dispatch report` takes an id (roster row) and free-form text.
    slot(
        "dispatch report",
        "id",
        SourceKind::Reserved(Reserved::DispatchRow),
    ),
    slot("dispatch report", "text", SourceKind::Structural),
    // `dispatch note` takes an id (roster row) and free-form text.
    slot(
        "dispatch note",
        "id",
        SourceKind::Reserved(Reserved::DispatchRow),
    ),
    slot("dispatch note", "text", SourceKind::Structural),
    // `dispatch status` takes an optional row id (roster row) and an epoch-ms
    // since timestamp.
    slot(
        "dispatch status",
        "row",
        SourceKind::Reserved(Reserved::DispatchRow),
    ),
    slot(
        "dispatch status",
        "since",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "dispatch list",
        "limit",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "dispatch list",
        "before",
        SourceKind::Reserved(Reserved::DispatchRow),
    ),
    slot(
        "dispatch status",
        "limit",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "dispatch status",
        "before",
        SourceKind::Reserved(Reserved::DispatchRow),
    ),
    // A path under the parent row's worktree; the engine's filesystem
    // completion is the intended behavior (same shape as `--config`).
    slot("session open", "parent_artifact", SourceKind::Structural),
    // `session close` targets the same lease table as every other session
    // verb — tombstones included, so an exited session still completes.
    slot("session close", "session", SourceKind::Session),
    // --- mcp server (`[mcp_servers.<name>]`) -------------------------------
    slot("mcp install", "name", SourceKind::McpServer),
    // `thegn lead login --mcp <server>`: a `[mcp_servers.<name>]` entry.
    slot("lead login", "mcp", SourceKind::McpServer),
    slot("lead log", "limit", SourceKind::Structural),
    // --- inbox (`[[inbox.accounts]] name`, b163) ----------------------------
    slot("inbox list", "account", SourceKind::InboxAccount),
    slot("inbox test", "account", SourceKind::InboxAccount),
    // The proxy profile is a free-form `[mcp_proxy] profiles` name.
    slot(
        "mcp proxy",
        "profile",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    // --- config key --------------------------------------------------------
    // `--set` takes `KEY=VALUE`; completing the KEY half is still most of the
    // work, and prefix semantics stop as soon as the user types `=`.
    slot("", "overrides", SourceKind::ConfigKey),
    slot("config explain", "key", SourceKind::ConfigKey),
    slot("config get", "key", SourceKind::ConfigKey),
    slot("config set", "key", SourceKind::ConfigKey),
    // --- capability --------------------------------------------------------
    slot("api call", "cap", SourceKind::Capability),
    // The caller's own random token: nothing to enumerate.
    slot(
        "api call",
        "idempotency_key",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "creds show",
        "name",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "creds audit",
        "since",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    // --- embedded skill ---------------------------------------------------
    slot("skills show", "name", SourceKind::Skill),
    // Keep aligned with `thegn_svc::voice_models::MODELS`; core cannot depend
    // on svc, so the source carries the catalog's stable names locally.
    slot("voice model pull", "name", SourceKind::VoiceModel),
    slot("voice model rm", "name", SourceKind::VoiceModel),
    slot("voice setup", "model", SourceKind::VoiceModel),
    // Theme names are the merged built-in/local catalog. The import path is a
    // filesystem value and keeps clap's structural completion behavior.
    slot("theme set", "name", SourceKind::Theme),
    slot("theme import", "name", SourceKind::Theme),
    slot("theme rename", "old", SourceKind::Theme),
    // --- structural (clap completes these from the tree) -------------------
    // `--config <PATH>`: a path, which the engine completes from the filesystem.
    // A `global = true` arg, so it is classified once at the root.
    slot("", "config", SourceKind::Structural),
    slot("", "instance", SourceKind::Structural),
    // `config validate --repo <PATH>`: clap owns filesystem path completion.
    slot("config validate", "repo", SourceKind::Structural),
    slot("completions", "shell", SourceKind::Structural),
    slot("instance env", "instance", SourceKind::Structural),
    slot("instance exec", "instance", SourceKind::Structural),
    slot("instance exec", "command", SourceKind::Structural),
    slot("automations test", "fixture", SourceKind::Structural),
    slot("automations add", "file", SourceKind::Structural),
    slot("events tail", "kinds", SourceKind::Structural),
    slot("views tail", "topics", SourceKind::Structural),
    // View topic names are a small closed registry (`usage`, `weather`, ...);
    // like `views tail --topic` there is no shell-side source for them yet.
    slot("pair new", "allow_topics", SourceKind::Structural),
    slot("pair new", "preset", SourceKind::Structural),
    slot("pair phone", "worktree", SourceKind::Worktree),
    slot("pair phone", "workspace", SourceKind::Repo),
    slot(
        "pair phone",
        "label",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "pair phone",
        "ttl_mins",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "pair phone",
        "endpoint_id",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "pair phone",
        "addresses",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "pair phone",
        "relay_urls",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot("pair phone", "out", SourceKind::Structural),
    slot("voice setup", "kind", SourceKind::Structural),
    slot("skills seed", "worktree", SourceKind::Structural),
    slot("theme import", "file", SourceKind::Structural),
    slot("theme rename", "new", SourceKind::Structural),
    slot("voice setup", "model_path", SourceKind::Structural),
    // The closed adapter IDs are a clap `ValueEnum`, including reserved DAP.
    slot("debug path", "adapter", SourceKind::Structural),
    slot("debug run", "adapter", SourceKind::Structural),
    slot("debug attach", "adapter", SourceKind::Structural),
    slot("pr merge", "method", SourceKind::Structural),
    slot("pr review", "state", SourceKind::Structural),
    slot("pr queue rebind", "pr", SourceKind::Reserved(Reserved::Pr)),
    slot("pr queue rebind", "worktree", SourceKind::Structural),
    // --- reserved ----------------------------------------------------------
    slot("ci runs", "branch", SourceKind::Reserved(Reserved::Branch)),
    slot("diff", "base", SourceKind::Reserved(Reserved::Branch)),
    slot("pr create", "base", SourceKind::Reserved(Reserved::Branch)),
    slot("wt diff", "base", SourceKind::Reserved(Reserved::Branch)),
    slot("wt new", "base", SourceKind::Reserved(Reserved::Branch)),
    slot("wt prune", "target", SourceKind::Reserved(Reserved::Branch)),
    slot(
        "wt prune",
        "merged_into",
        SourceKind::Reserved(Reserved::Branch),
    ),
    slot(
        "wt prune",
        "stale_days",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot("wt folder", "name", SourceKind::Reserved(Reserved::Folder)),
    slot("wt new", "folder", SourceKind::Reserved(Reserved::Folder)),
    slot(
        "automations test",
        "event",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "voice setup",
        "credential",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "voice setup",
        "endpoint",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "voice setup",
        "language",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "automations test",
        "at",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "automations add",
        "json_rule",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "automations runs",
        "limit",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot("pr queue add", "pr", SourceKind::Reserved(Reserved::Pr)),
    slot("pr queue rm", "number", SourceKind::Reserved(Reserved::Pr)),
    slot(
        "dispatch put",
        "issue_id",
        SourceKind::Reserved(Reserved::Issue),
    ),
    slot(
        "dispatch claim",
        "issue_id",
        SourceKind::Reserved(Reserved::Issue),
    ),
    slot(
        "issue comment",
        "number",
        SourceKind::Reserved(Reserved::Issue),
    ),
    slot(
        "issue view",
        "number",
        SourceKind::Reserved(Reserved::Issue),
    ),
    slot(
        "issue tracker get",
        "id",
        SourceKind::Reserved(Reserved::Issue),
    ),
    slot("issue tracker get", "account", SourceKind::Structural),
    slot(
        "issue tracker update",
        "id",
        SourceKind::Reserved(Reserved::Issue),
    ),
    slot("issue tracker update", "account", SourceKind::Structural),
    slot("issue tracker update", "status", SourceKind::Structural),
    slot("issue tracker update", "priority", SourceKind::Structural),
    slot(
        "issue tracker update",
        "title",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "issue tracker comment",
        "id",
        SourceKind::Reserved(Reserved::Issue),
    ),
    slot("issue tracker comment", "account", SourceKind::Structural),
    slot(
        "issue tracker comment",
        "body",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "wt new",
        "from_issue",
        SourceKind::Reserved(Reserved::Issue),
    ),
    slot("release prepare", "bump", SourceKind::Structural),
    slot(
        "release prepare",
        "from",
        SourceKind::Reserved(Reserved::Branch),
    ),
    slot(
        "release prepare",
        "branch",
        SourceKind::Reserved(Reserved::Branch),
    ),
    slot(
        "release prepare",
        "date",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot("release prepare", "lock_from", SourceKind::Structural),
    // --- cloud workers (THE-2878) ------------------------------------------
    slot("worker spawn", "env", SourceKind::Env),
    slot("worker spawn", "worktree", SourceKind::Worktree),
    slot("worker spawn", "prompt", SourceKind::Structural),
    slot("worker spawn", "prompt_file", SourceKind::Structural),
    slot("worker spawn", "billing", SourceKind::Structural),
    slot("worker spawn", "model", SourceKind::Structural),
    slot("worker spawn", "effort", SourceKind::Structural),
    slot(
        "worker spawn",
        "budget_usd",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "worker spawn",
        "issue",
        SourceKind::Reserved(Reserved::Issue),
    ),
    slot(
        "worker spawn",
        "timeout",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot("worker list", "env", SourceKind::Env),
    slot(
        "worker transcript",
        "after",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "worker transcript",
        "limit",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot("worker send", "message", SourceKind::Structural),
    slot("worker approve", "request", SourceKind::Structural),
    slot(
        "worker status",
        "id",
        SourceKind::Reserved(Reserved::WorkerRow),
    ),
    slot(
        "worker transcript",
        "id",
        SourceKind::Reserved(Reserved::WorkerRow),
    ),
    slot(
        "worker send",
        "id",
        SourceKind::Reserved(Reserved::WorkerRow),
    ),
    slot(
        "worker interrupt",
        "id",
        SourceKind::Reserved(Reserved::WorkerRow),
    ),
    slot(
        "worker collect",
        "id",
        SourceKind::Reserved(Reserved::WorkerRow),
    ),
    slot(
        "worker cancel",
        "id",
        SourceKind::Reserved(Reserved::WorkerRow),
    ),
    slot(
        "worker approve",
        "id",
        SourceKind::Reserved(Reserved::WorkerRow),
    ),
    slot("worker adopt", "env", SourceKind::Env),
    slot(
        "worker adopt",
        "session",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "worker adopt",
        "issue",
        SourceKind::Reserved(Reserved::Issue),
    ),
    slot(
        "worker adopt",
        "branch",
        SourceKind::Reserved(Reserved::Branch),
    ),
    slot("worker adopt", "worktree", SourceKind::Worktree),
    slot(
        "worker adopt",
        "dispatched_at",
        SourceKind::Reserved(Reserved::Freeform),
    ),
    slot(
        "worker archive",
        "id",
        SourceKind::Reserved(Reserved::WorkerRow),
    ),
    slot("worker archive", "outcome", SourceKind::Structural),
];

/// The row for `(command_path, arg_id)`, if any.
pub fn lookup(command_path: &str, arg_id: &str) -> Option<&'static Slot> {
    CATALOG
        .iter()
        .find(|s| s.command_path == command_path && s.arg_id == arg_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// The `kind_coverage` shape every other seam's tests use: each variant
    /// round-trips its id, and no id repeats.
    #[test]
    fn every_kind_has_a_unique_id() {
        let mut seen = HashSet::new();
        for k in SourceKind::ALL {
            let id = k.kind();
            assert!(!id.is_empty(), "{k:?} has an empty id");
            assert!(seen.insert(id), "duplicate source kind id: {id}");
        }
        assert_eq!(seen.len(), SourceKind::ALL.len());
    }

    #[test]
    fn reserved_kinds_are_declared_with_a_reason() {
        for r in Reserved::ALL {
            let k = SourceKind::Reserved(*r);
            assert!(!k.is_implemented(), "{k:?} must not read as implemented");
            let reason = k.reserved_reason().expect("reserved kinds carry a reason");
            assert!(reason.len() > 10, "{k:?} needs a real reason");
            assert_eq!(k.kind(), r.kind());
            // A reserved source is served by nothing, so it must claim neither
            // input — this is what keeps a reserved slot free at <TAB> time.
            assert!(!k.reads_db() && !k.reads_config());
        }
        // `Reserved::ALL` and the `SourceKind::ALL` reserved rows agree.
        let in_all = SourceKind::ALL
            .iter()
            .filter(|k| matches!(k, SourceKind::Reserved(_)))
            .count();
        assert_eq!(in_all, Reserved::ALL.len());
    }

    #[test]
    fn structural_is_declared_but_not_served_here() {
        assert!(!SourceKind::Structural.is_implemented());
        assert_eq!(SourceKind::Structural.reserved_reason(), None);
        assert!(!SourceKind::Structural.reads_db());
        assert!(!SourceKind::Structural.reads_config());
    }

    #[test]
    fn implemented_kinds_declare_exactly_one_input_class() {
        // Every implemented kind is DB-derived, config-derived, or in-process —
        // never both of the first two, or the host's lazy loading would pay for
        // an input the slot does not use.
        for k in SourceKind::ALL.iter().filter(|k| k.is_implemented()) {
            assert!(
                !(k.reads_db() && k.reads_config()),
                "{k:?} claims both the DB and the config"
            );
        }
        let in_process: Vec<&'static str> = SourceKind::ALL
            .iter()
            .filter(|k| k.is_implemented() && !k.reads_db() && !k.reads_config())
            .map(|k| k.kind())
            .collect();
        assert_eq!(
            in_process,
            ["theme", "capability", "action", "skill", "voice-model"]
        );
    }

    #[test]
    fn catalog_rows_are_unique_and_well_formed() {
        let mut seen = HashSet::new();
        for s in CATALOG {
            assert!(
                seen.insert((s.command_path, s.arg_id)),
                "duplicate catalog row: {:?} {:?}",
                s.command_path,
                s.arg_id
            );
            assert!(!s.arg_id.is_empty(), "empty arg id in {s:?}");
            assert!(
                !s.command_path.starts_with(' ') && !s.command_path.ends_with(' '),
                "command path must be space-joined, not padded: {s:?}"
            );
        }
    }

    #[test]
    fn lookup_finds_rows_by_path_and_arg() {
        for s in CATALOG {
            assert_eq!(lookup(s.command_path, s.arg_id), Some(s));
        }
        assert_eq!(lookup("no-such-verb", "nope"), None);
    }

    #[test]
    fn agent_run_value_slots_have_their_completion_sources() {
        let source = |arg: &str| lookup("agent run", arg).map(|slot| slot.source);
        assert_eq!(source("agent"), Some(SourceKind::Agent));
        assert_eq!(source("worktree"), Some(SourceKind::Worktree));
        assert_eq!(source("env"), Some(SourceKind::Env));
        for arg in ["brief_file", "var", "track", "timeout"] {
            assert_eq!(source(arg), Some(SourceKind::Structural), "{arg}");
        }
        assert_eq!(
            source("prompt"),
            Some(SourceKind::Reserved(Reserved::Freeform))
        );
    }

    #[test]
    fn agent_result_value_slots_have_their_completion_sources() {
        for arg in ["row", "session"] {
            assert_eq!(
                lookup("agent result", arg).map(|slot| slot.source),
                Some(SourceKind::Structural),
                "{arg}"
            );
        }
        assert_eq!(lookup("agent result", "json"), None);
    }

    #[test]
    fn inbox_account_slots_complete_inbox_account_names() {
        for path in ["inbox list", "inbox test"] {
            assert_eq!(
                lookup(path, "account").map(|slot| slot.source),
                Some(SourceKind::InboxAccount),
                "{path}"
            );
        }
        assert!(SourceKind::InboxAccount.reads_config());
        assert!(!SourceKind::InboxAccount.reads_db());
        assert_eq!(SourceKind::InboxAccount.kind(), "inbox-account");
    }

    #[test]
    fn lead_login_mcp_slot_completes_mcp_server_names() {
        assert_eq!(
            lookup("lead login", "mcp").map(|slot| slot.source),
            Some(SourceKind::McpServer)
        );
    }

    #[test]
    fn merge_history_value_slots_have_their_completion_sources() {
        assert_eq!(
            lookup("merge history", "worktree").map(|slot| slot.source),
            Some(SourceKind::Worktree)
        );
        assert_eq!(
            lookup("merge history", "limit").map(|slot| slot.source),
            Some(SourceKind::Structural)
        );
    }
}
