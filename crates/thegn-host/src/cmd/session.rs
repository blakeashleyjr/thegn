//! `thegn session …` — drive a *running* pane daemon from the CLI: list its
//! sessions, send terminal input, dump screen snapshots, stream an attach,
//! and inspect relay leases. Every verb is a thin control-API client;
//! with no daemon running they degrade to a clear message (exit 1), never a
//! crash — the spec's "No daemon present" scenario.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use anyhow::{Context, Result};
use base64::Engine as _;
use std::path::Path;
use thegn_core::agent_task::template_vars;
use thegn_core::config::Config;
use thegn_core::db::{Db, LeadProof, ResumeDispatchConflict};
use thegn_core::issue::{AgentDispatchStatus, DispatchRunPublishOutcome, NewDispatch};
use thegn_core::outln;
use thegn_core::pipeline_report::{display_cell, json_terminal_safe};
use thegn_core::pipeline_resume;
use thegn_core::pipeline_run;
use thegn_core::remote::GitLoc;
use thegn_core::secret_env;
use thegn_core::store::NotificationStore;
use thegn_svc::control::client::{AttachControl, ControlAddr, ControlClient};
// NOTE: stage `permissions` ride the daemon's launch command (the harness's
// command-scoped grant, over the *effective* list — THE-440); the dispatch
// only carries the stage name through `AgentLaunch.stage` and refuses, before
// any roster row exists, a grant the harness cannot take (`policy_admission`).

#[path = "session_keys.rs"]
pub(crate) mod keys;

#[derive(clap::Subcommand, Clone)]
#[expect(
    clippy::large_enum_variant,
    reason = "clap subcommand parsed once per process; boxing the Open fields buys nothing"
)]
pub enum SessionAction {
    /// Move one persisted worktree presentation and dispatch ledger to an
    /// existing profile. This is deliberately a host operation: it crosses
    /// two profile databases and is not a daemon control verb.
    Move {
        /// Exact stored worktree path to migrate.
        worktree: String,
        /// Existing target profile name.
        #[arg(long)]
        to_profile: String,
        /// Kill live source daemon sessions after listing them, before import.
        #[arg(long)]
        kill: bool,
        /// Print the complete migration plan without killing or writing.
        #[arg(long)]
        dry_run: bool,
        /// Emit one redacted audit JSON document instead of human text.
        #[arg(long)]
        json: bool,
        /// Also carry content history (scrollback, pane relaunch commands,
        /// dispatch reports and notes) unchanged. Off by default.
        #[arg(long)]
        include_history: bool,
    },
    /// List the daemon's sessions — including recently exited ones (the
    /// daemon's tombstones), each marked with a liveness token.
    List {
        /// Emit JSON instead of the human table.
        #[arg(long)]
        json: bool,
        /// Only sessions that have not exited — skip the daemon's tombstones,
        /// so a supervisor polling a fleet never has to re-filter.
        #[arg(long)]
        live: bool,
    },
    /// Search bounded terminal history retained by the daemon.
    Search {
        /// Text or regular expression to find.
        query: String,
        /// Search this worktree (the current directory) or the whole workspace.
        #[arg(long, value_parser = ["worktree", "workspace"], default_value = "workspace")]
        scope: String,
        /// Interpret query as a regular expression.
        #[arg(long)]
        regex: bool,
        /// Emit one JSON object with `hits` and `truncated`.
        #[arg(long)]
        json: bool,
    },
    /// Open a session running a configured agent, into a worktree — the
    /// headless door onto the daemon's `sessions.open` + `AgentLaunch`
    /// composition (same sandbox/credentials/cap as a TUI launch). Prints the
    /// new session id (THE-57).
    Open {
        /// An `[[agents]]` name, or a provider id (`claude`,
        /// `codex`) when no entry is named that. Required without `--stage`
        /// or `--resume-work`; with `--stage` it defaults to the stage's
        /// configured `agent` — an explicit `--agent` still wins, so a Lead
        /// retrying a stage on a different harness does not have to edit
        /// config. (`--resume-work` always uses the row's recorded agent.)
        #[arg(long, required_unless_present_any = ["stage", "resume_work"])]
        agent: Option<String>,
        /// The worktree to launch into (path). The agent runs here. Not
        /// needed with `--resume-work` — the row's own worktree is the
        /// record.
        #[arg(long, required_unless_present = "resume_work")]
        worktree: Option<String>,
        /// The task to seed the first turn with. Empty ⇒ launch interactively.
        #[arg(long, default_value = "")]
        prompt: String,
        /// Read the plain-open prompt from this file. The file is a template
        /// only when at least one `--vars` binding is supplied.
        #[arg(long, conflicts_with_all = ["prompt", "issue", "resume_work"])]
        brief_file: Option<String>,
        /// Bind `KEY=VALUE` in `--brief-file` (repeatable).
        #[arg(
            long,
            value_name = "KEY=VALUE",
            requires = "brief_file",
            conflicts_with_all = ["prompt", "issue", "resume_work"]
        )]
        vars: Vec<String>,
        /// Run headlessly (`claude -p …`). Defaults to headless exactly when a
        /// prompt is given.
        #[arg(long)]
        headless: bool,
        /// Record this agent as the worktree's own (`worktrees.agent`), so
        /// resurrection relaunches it and the sidebar attributes its activity.
        #[arg(long)]
        bind: bool,
        /// Ask a running compositor to graft this session into a real pane,
        /// instead of leaving it headless — how a CLI-dispatched agent becomes
        /// something you can watch and type into. A nudge, not a dependency:
        /// granted immediately when the worktree is open in the running
        /// compositor; otherwise the session attaches on its own the moment
        /// that worktree is opened. The session opens either way.
        #[arg(long)]
        adopt: bool,
        /// Track this plain session in the dispatch roster using the supplied
        /// issue id (`linear:THE-1976`). Requires `--worktree`; reserves the
        /// row before opening the session, then publishes the session id onto
        /// it after the open.
        #[arg(
            long,
            requires = "worktree",
            conflicts_with_all = ["issue", "resume_work"]
        )]
        track: Option<String>,
        /// Qualify the tracked roster identity with this configured tracker
        /// account.
        #[arg(long, requires = "track")]
        account: Option<String>,
        /// A `[[pipeline.stages]]` name, with two behaviors. With `--issue`,
        /// the full dispatch: render the stage's prompt template, open the
        /// session headless and write the roster row, in one call — an
        /// explicit `--prompt` is refused (the template owns the task), and a
        /// mistyped stage name is refused offline. Without `--issue`, a plain
        /// open whose launch layers the stage's `model` / `env` /
        /// `permissions` over the agent entry (the stage's overrides; the
        /// agent entry stays the base). Explicit `--agent` wins in both.
        #[arg(long)]
        stage: Option<String>,
        /// Comma-separated per-launch grants. These may narrow the resolved
        /// agent/stage grants; use `--widen-permissions` to widen them.
        #[arg(long, value_delimiter = ',', conflicts_with_all = ["issue", "resume_work"])]
        permissions: Vec<String>,
        /// Permit `--permissions` to widen the configured grants.
        #[arg(
            long,
            requires = "permissions",
            conflicts_with_all = ["issue", "resume_work"]
        )]
        widen_permissions: bool,
        /// Tracker issue id in roster form (`linear:THE-76`). With `--stage`
        /// it dispatches the stage instead of a plain open: it names the
        /// roster row, the artifact directory, and the `{issue_*}` bindings
        /// of the stage's prompt.
        #[arg(long, requires = "stage")]
        issue: Option<String>,
        /// The roster row this one was chunked out of (see `dispatch list`).
        /// Dispatch only (`--stage --issue`).
        #[arg(long, requires = "stage")]
        parent: Option<i64>,
        /// Override the parent's handoff artifact for {parent_artifact}.
        /// Dispatch only (`--stage --issue`).
        #[arg(long, requires = "stage")]
        parent_artifact: Option<String>,
        /// The chunk file this dispatch runs under
        /// (`.thegn/pipeline/<ISSUE>/code/chunk-N.md`), whose `files:`
        /// frontmatter is the row's scope. Dispatch only (`--stage --issue`).
        /// Before the roster row is written, thegn reads it (and every active
        /// sibling's, from each sibling's own worktree) and refuses a scope
        /// collision with an active sibling or an unmet `after:` — the
        /// refusal names the paths and row ids. The explicit override is
        /// `dispatch put --chunk … --force`.
        #[arg(long, requires = "stage", conflicts_with = "resume_work")]
        chunk: Option<String>,
        /// The Lead lease this stage dispatch is made under. Requires `--owner`
        /// and `--lease-gen`.
        #[arg(long, value_name = "NAME", requires_all = ["owner", "lease_gen"])]
        lease: Option<String>,
        /// The owner id holding `--lease`.
        #[arg(long, value_name = "ID", requires = "lease")]
        owner: Option<String>,
        /// Required with `--lease`; use the generation printed by `dispatch lease acquire`.
        #[arg(long, value_name = "GEN", requires = "lease", value_parser = clap::value_parser!(i64).range(1..))]
        lease_gen: Option<i64>,
        /// Resume an eligible unfinished pipeline roster row (THE-86): an
        /// unstamped spawning/running row is refused because its worker may
        /// still be live; otherwise the source is reconciled and the fresh
        /// finisher atomically claims the stage's duplicate/capacity gate.
        /// Its stage prompt is rendered against the new finisher row's exact
        /// id/artifact bindings and asks the worker to FINISH the stage —
        /// write and commit that handoff artifact — rather than restart it.
        /// The source row is the record: its
        /// stage, issue, worktree and agent are reused, the new row is
        /// parented on it, and any failure after the insert marks the new row
        /// `failed`.
        /// Conflicts with every flag that would contradict the row
        /// (`--bind`/`--adopt`/`--json` still shape the new session).
        #[arg(
            long,
            conflicts_with_all = [
                "stage",
                "agent",
                "issue",
                "prompt",
                "parent",
                "parent_artifact",
                "worktree",
            ]
        )]
        resume_work: Option<i64>,
        /// Resume exactly this harness-native conversation (the id a park note
        /// names after a daemon restart) instead of starting a new one. The
        /// worktree must still use the env the conversation ran in.
        #[arg(
            long,
            value_name = "NATIVE_ID",
            conflicts_with_all = ["issue", "resume_work"]
        )]
        resume: Option<String>,
        /// Pin a named backend configured on `--agent`.
        #[arg(
            long,
            requires = "agent",
            conflicts_with_all = ["stage", "issue", "resume_work"]
        )]
        backend: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Fork a live daemon or recorded native harness session into a new
    /// process. A harness id selects a native session from agent sessions.
    Fork {
        /// Live daemon id, or native id when --harness is present.
        session: String,
        /// Harness id for a recorded native session.
        #[arg(long)]
        harness: Option<String>,
        /// Configured agent name for the child launch context.
        #[arg(long)]
        agent: Option<String>,
        /// Child working-directory override (an absolute path).
        #[arg(long)]
        cwd: Option<String>,
        /// Child worktree override.
        #[arg(long)]
        worktree: Option<String>,
        /// Include a bounded plain-text history handoff.
        #[arg(long)]
        scrollback: bool,
        /// Create a new worktree first, then fork into it.
        #[arg(long, conflicts_with = "worktree")]
        fork_worktree: bool,
        /// Adopt the child in a new tab.
        #[arg(long)]
        tab: bool,
        #[arg(long)]
        json: bool,
    },
    /// Close a session: terminate its PTY child (the daemon keeps a tombstone,
    /// so `session list` still shows how it ended and `session wait` still
    /// answers). The dedicated verb for what `thegn api call sessions.kill`
    /// reaches generically — without the `--params '{"s":…}'` foot-gun.
    Close {
        /// Target session id (see `session list`).
        session: String,
        /// Emit `{"session":…,"closed":true}` instead of a human line.
        #[arg(long)]
        json: bool,
    },
    /// Send input to a session's terminal (runs it with `--enter`).
    Send {
        /// Target session id (see `session list`).
        #[arg(long)]
        session: String,
        /// The text to type (omit with --key).
        #[arg(required_unless_present = "key")]
        text: Option<String>,
        /// A named key (repeatable): up, esc, enter, tab, f5, ctrl+c, alt+x, shift+tab…
        #[arg(long = "key", value_name = "KEY", conflicts_with = "text")]
        key: Vec<String>,
        /// Paste the text (bracketed when the pane enabled bracketed paste).
        #[arg(long, requires = "text", conflicts_with = "key")]
        paste: bool,
        /// Append a carriage return (send-and-run).
        #[arg(long)]
        enter: bool,
    },
    /// Dump a session's current screen.
    Snapshot {
        /// Target session id (see `session list`).
        #[arg(long, conflicts_with = "session_pos")]
        session: Option<String>,
        /// Target session id (see `session list`).
        #[arg(
            value_name = "SESSION",
            id = "session_pos",
            required_unless_present = "session"
        )]
        session_pos: Option<String>,
        /// Emit JSON (geometry + base64 ANSI) instead of raw screen text.
        #[arg(long)]
        json: bool,
        /// Plain text: the screen rendered to rows of text (no escape
        /// sequences, trailing blanks trimmed) — what an agent or a grep
        /// wants. Combined with --json, adds a `text` field.
        #[arg(long)]
        text: bool,
    },
    /// Stream a session's live output to stdout (Ctrl-C detaches; the
    /// session keeps running).
    Attach {
        /// Target session id (see `session list`).
        #[arg(long, conflicts_with = "session_pos")]
        session: Option<String>,
        /// Target session id (see `session list`).
        #[arg(
            value_name = "SESSION",
            id = "session_pos",
            required_unless_present = "session"
        )]
        session_pos: Option<String>,
    },
    /// Block until a session reaches a state (agent-driving `wait`). Exit 0 on
    /// match, 2 on timeout, 1 if no daemon.
    Wait {
        /// Target session id (see `session list`).
        #[arg(long, conflicts_with = "session_pos")]
        session: Option<String>,
        /// Target session id (see `session list`).
        #[arg(
            value_name = "SESSION",
            id = "session_pos",
            required_unless_present = "session"
        )]
        session_pos: Option<String>,
        /// Condition: `exited` | `idle` | `blocked` | `done` | `match:<regex>` | `screen:<regex>` | `stable:<ms>`.
        #[arg(long, default_value = "exited")]
        until: String,
        /// Milliseconds before giving up (exit 2). Omit to wait forever.
        #[arg(long)]
        timeout: Option<i64>,
        #[arg(long)]
        json: bool,
    },
    /// Split a session: open a sibling pane (a shell, or the given program).
    Split {
        #[arg(long)]
        session: String,
        /// Placement relative to the target: `right` | `down`.
        #[arg(long, default_value = "right")]
        dir: String,
        /// Program + args for the new pane (defaults to a login shell).
        #[arg(trailing_var_arg = true)]
        argv: Vec<String>,
    },
    /// Record a session's output as an asciicast `.cast` file (server-side;
    /// keeps recording while detached). `--stop` finalizes; with neither it
    /// reports status. The path is printed — the file itself never crosses the
    /// API.
    Record {
        /// Target session id (see `session list`).
        session: String,
        /// Stop and finalize the current recording.
        #[arg(long)]
        stop: bool,
        /// Report status without changing the recording.
        #[arg(long)]
        status: bool,
        /// Emit JSON instead of a human line.
        #[arg(long)]
        json: bool,
    },
    /// Show relay leases (detached sessions kept warm, and until when).
    Leases {
        #[arg(long)]
        json: bool,
    },
}

/// Render one session as the human-table line shared by `session list` and
/// `thegn attach` (no-arg listing).
///
/// The liveness token sits immediately after the id so a supervisor can grep a
/// fixed column: `live`, or `exited(<code>)` — `exited(?)` when the child could
/// not be reaped — with `,done` appended when the final state is `done`
/// (`exited(0,done)`). Any other final state rides as a trailing `last:<state>`
/// field, so the token grammar stays `live | exited(<code>|?)[,done]`. The wire
/// has carried this data all along (`SessionInfo::exited_at_ms`); printing it is
/// what makes the listing truthful about a worker that already finished.
///
/// Exit code 75 (`crate::sprite_bridge::EXIT_REMOTE_LOST`) additionally gains a
/// trailing `cause:remote-exec-lost` field (same grammar as `last:<state>`): the
/// remote exec stream was lost and not reattached, usually because the remote
/// process did not survive (e.g. the sprite suspended). It is keyed on the code
/// alone, regardless of placement — a local child exiting 75 (`EX_TEMPFAIL`)
/// reads the same — and JSON gains `"cause": "remote-exec-lost"` only then
/// (see [`exit_cause`]).
pub(crate) fn session_line(s: &thegn_svc::control::SessionInfo) -> String {
    session_line_at(s, unix_now_secs())
}

/// Compact age: `5s`, `3m`, `2h`, `1d` (floor; negative skew clamps to `0s`).
pub(crate) fn format_age(secs: i64) -> String {
    let n = secs.max(0);
    match n {
        0..=59 => format!("{n}s"),
        60..=3599 => format!("{}m", n / 60),
        3600..=86399 => format!("{}h", n / 3600),
        _ => format!("{}d", n / 86400),
    }
}

fn unix_now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// [`session_line`] with an injected clock. A trailing `output:<age>` field is
/// appended only when the daemon reported `last_output_unix_secs` (named
/// `output:` because `last:<state>` already means the final agent state).
pub(crate) fn session_line_at(s: &thegn_svc::control::SessionInfo, now: i64) -> String {
    let output = s
        .last_output_unix_secs
        .map(|at| format!("  output:{}", format_age(now.saturating_sub(at))))
        .unwrap_or_default();
    let cause = exit_cause(s)
        .map(|c| format!("  cause:{c}"))
        .unwrap_or_default();
    let mut last = String::new();
    let state = match s.exited_at_ms {
        None => "live".to_string(),
        Some(_) => {
            let code = s
                .exit_code
                .map_or_else(|| "?".to_string(), |c| c.to_string());
            match s.final_state.as_deref() {
                Some("done") => format!("exited({code},done)"),
                Some(w) if !w.is_empty() => {
                    last = format!("  last:{}", display_cell(w));
                    format!("exited({code})")
                }
                _ => format!("exited({code})"),
            }
        }
    };
    let lease = s
        .lease_expires_at
        .map(|at| format!("  lease→{at}"))
        .unwrap_or_default();
    let lineage = s
        .forked_from
        .as_deref()
        .map(|source| format!("  ← forked from {}", display_cell(source)))
        .unwrap_or_default();
    format!(
        "{}  {}  {}x{}  {} client(s)  {}{}{}{}{}{}{}",
        display_cell(&s.id),
        state,
        s.cols,
        s.rows,
        s.attached_clients,
        display_cell(&s.program),
        s.worktree
            .as_deref()
            .map(|w| format!("  [{}]", display_cell(w)))
            .unwrap_or_default(),
        lease,
        lineage,
        last,
        cause,
        output
    )
}

/// The `cause:` of an exited session, if its exit code carries one: code 75
/// (`crate::sprite_bridge::EXIT_REMOTE_LOST`) ⇒ `remote-exec-lost`, regardless
/// of placement. `None` while live or for any other code.
pub(crate) fn exit_cause(s: &thegn_svc::control::SessionInfo) -> Option<&'static str> {
    (s.exited_at_ms.is_some() && s.exit_code == Some(crate::sprite_bridge::EXIT_REMOTE_LOST))
        .then_some("remote-exec-lost")
}

/// `session list --json`: each `SessionInfo` as-is, plus `"cause"` only on the
/// rows [`exit_cause`] classifies.
fn sessions_json(sessions: &[thegn_svc::control::SessionInfo]) -> Result<serde_json::Value> {
    let mut rows = Vec::with_capacity(sessions.len());
    for s in sessions {
        let mut value = serde_json::to_value(s)?;
        if let (Some(cause), Some(obj)) = (exit_cause(s), value.as_object_mut()) {
            obj.insert("cause".into(), serde_json::Value::from(cause));
        }
        rows.push(value);
    }
    Ok(serde_json::Value::Array(rows))
}

/// Serde's pretty output uses raw newlines only for structural line breaks;
/// string contents are escaped. Sanitizing the complete JSON document keeps
/// that structural whitespace and the parsed value intact while keeping
/// terminal control and format characters out of the terminal (THE-507).
fn terminal_safe_pretty_json<T: serde::Serialize>(value: &T) -> serde_json::Result<String> {
    let pretty = serde_json::to_string_pretty(value)?;
    let safe = json_terminal_safe(&pretty);
    if let std::borrow::Cow::Owned(escaped) = safe {
        return Ok(escaped);
    }
    Ok(pretty)
}

/// Parse a `--until`/`condition` string into a `WaitCondition` JSON value.
/// `match:<rx>` waits on an output regex; the bare words map to the named
/// conditions. Shared with the MCP `sessions_wait` tool (`cmd::mcp`) so the
/// mini-grammar has exactly one implementation.
pub(crate) fn parse_wait_condition(s: &str) -> Result<serde_json::Value> {
    let v = match s {
        "exited" => serde_json::json!({ "kind": "exited" }),
        "idle" => serde_json::json!({ "kind": "idle" }),
        "blocked" => serde_json::json!({ "kind": "blocked" }),
        "done" => serde_json::json!({ "kind": "done" }),
        other => match other.strip_prefix("match:") {
            Some(rx) => serde_json::json!({ "kind": "output_matches", "regex": rx }),
            None => anyhow::bail!(
                "unknown wait condition '{other}' \
                 (expected exited|idle|blocked|done|match:<regex>|screen:<regex>|stable:<ms>)"
            ),
        },
    };
    Ok(v)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| thegn_core::time_policy::saturating_i64(d.as_millis()))
        .unwrap_or(0)
}

/// Discover the local daemon (registry first, configured socket as fallback)
/// and verify it answers. `Err` carries the user-facing no-daemon message.
/// Shared with `thegn attach` (`cmd::attach`), the local interactive client.
pub(crate) async fn connect(cfg: &Config) -> Result<ControlClient> {
    connect_with_identity(cfg).await.map(|(client, _)| client)
}

pub(crate) async fn connect_with_identity(
    cfg: &Config,
) -> Result<(ControlClient, Option<serde_json::Value>)> {
    // An env-provided address (the Lead's `thegn mcp serve`, THE-2188) is used
    // as-is: no discovery, and never a fallback to the implicit-admin unix
    // socket — the scoped bearer token is the whole grant.
    if let Some(addr) = env_control_addr(&|k| secret_env::var(k)) {
        let client = ControlClient::new(addr);
        if client.health().await.is_err() {
            return Err(control_addr_unreachable(client.addr()));
        }
        return Ok((client, None));
    }
    let scopes = crate::daemon::scope_aliases();
    let addr = Db::open()
        .ok()
        .and_then(|db| {
            scopes
                .iter()
                .find_map(|scope| thegn_svc::control::client::discover(&db, scope, now_ms()))
        })
        .unwrap_or_else(|| ControlAddr::Unix(crate::daemon::socket_path(&cfg.daemon)));
    crate::daemon::client::verify_local_daemon_with_identity(ControlClient::new(addr), &scopes)
        .await
}

/// Start the pane daemon, or find the live one, and verify it. The reason a
/// start failed goes to stderr on one terminal-safe line; the returned error
/// carries only fixed wording.
pub(crate) async fn start_daemon(cfg: &Config) -> Result<ControlClient> {
    match crate::daemon::client::ensure_daemon(&cfg.daemon).await {
        Ok(client) => {
            crate::daemon::client::verify_local_daemon(client, &crate::daemon::scope_aliases())
                .await
        }
        Err(error) => {
            let reason = format!("{error:#}");
            thegn_core::msg::warn(&thegn_core::terminal_text::display_text(&reason));
            Err(crate::public_refusal(
                "the pane daemon could not be started; check `thegn daemon status`",
            ))
        }
    }
}

/// Why `connect_or_start` must not start a daemon, or `None` when it may. From
/// inside a sandbox an unreachable socket says nothing about the host's daemon,
/// and a daemon spawned there would be confined with it.
fn start_blocked(enabled: bool, opted_out: bool, in_sandbox: bool) -> Option<String> {
    let hint = crate::daemon::client::START_HINT;
    if in_sandbox {
        Some("a sandbox cannot start the host's daemon; run this on the host".to_string())
    } else if !enabled {
        Some(format!(
            "`[daemon] enabled` is false; set it to true, or {hint}"
        ))
    } else if opted_out {
        Some(format!("THEGN_NO_DAEMON is set; unset it, or {hint}"))
    } else {
        None
    }
}

/// `connect`, starting the daemon when none is running. Only a plain
/// "no daemon" answer leads to a start: a foreign, wrong-channel or explicitly
/// addressed daemon keeps its own error. `ensure_daemon` then refuses to spawn
/// unless its scan proves nothing is listening.
pub(crate) async fn connect_or_start(cfg: &Config) -> Result<ControlClient> {
    let error = match connect(cfg).await {
        Ok(client) => return Ok(client),
        Err(error) => error,
    };
    if !crate::daemon::client::is_no_daemon_error(&error) {
        return Err(error);
    }
    if let Some(reason) = start_blocked(
        cfg.daemon.enabled,
        std::env::var_os("THEGN_NO_DAEMON").is_some(),
        std::env::var_os("THEGN_SANDBOX").is_some(),
    ) {
        return Err(crate::public_refusal(format!(
            "no thegn pane daemon is running, and this command did not start one: {reason}"
        )));
    }
    let client = start_daemon(cfg).await?;
    thegn_core::msg::info("no pane daemon was running; started one");
    Ok(client)
}

/// MCP uses the same daemon discovery contract without opening the state DB
/// for writing. In a read-only sandbox, failed read-only discovery still falls
/// back to the configured daemon socket.
pub(crate) async fn connect_read_only(cfg: &Config) -> Result<ControlClient> {
    let scopes = crate::daemon::scope_aliases();
    let (addr, explicit_control_addr) = match env_control_addr(&|k| secret_env::var(k)) {
        Some(addr) => (addr, true),
        None => {
            let addr = Db::open_read_only_current()
                .ok()
                .flatten()
                .and_then(|db| {
                    scopes.iter().find_map(|scope| {
                        thegn_svc::control::client::discover(&db, scope, now_ms())
                    })
                })
                .unwrap_or_else(|| ControlAddr::Unix(crate::daemon::socket_path(&cfg.daemon)));
            (addr, false)
        }
    };
    connect_routed(addr, scopes, explicit_control_addr).await
}

/// Resolve daemon routing on the caller's thread before dispatching async work.
/// This keeps the SQLite handle out of `Send` worker closures.
pub(crate) fn route_in(cfg: &Config, db: &Db) -> (ControlAddr, Vec<String>, bool) {
    if let Some(addr) = env_control_addr(&|k| secret_env::var(k)) {
        return (addr, Vec::new(), true);
    }
    let scopes = crate::daemon::scope_aliases();
    let addr = scopes
        .iter()
        .find_map(|scope| thegn_svc::control::client::discover(db, scope, now_ms()))
        .unwrap_or_else(|| ControlAddr::Unix(crate::daemon::socket_path(&cfg.daemon)));
    (addr, scopes, false)
}

pub(crate) async fn connect_routed(
    addr: ControlAddr,
    scopes: Vec<String>,
    explicit_control_addr: bool,
) -> Result<ControlClient> {
    let client = ControlClient::new(addr);
    if explicit_control_addr {
        if client.health().await.is_err() {
            return Err(control_addr_unreachable(client.addr()));
        }
        return Ok(client);
    }
    crate::daemon::client::verify_local_daemon(client, &scopes).await
}

/// `THEGN_CONTROL_ADDR` + `THEGN_CONTROL_TOKEN`, both set and non-empty, name a
/// bearer-token TCP control address that takes precedence over discovery.
/// Either one alone is ignored (a lone `THEGN_CONTROL_TOKEN` is the sprite
/// `route_to_host` pair's half, which `merge add` reads with its URL).
pub(crate) fn env_control_addr(get: &dyn Fn(&str) -> Option<String>) -> Option<ControlAddr> {
    let nonempty = |k: &str| get(k).filter(|v| !v.trim().is_empty());
    let addr = nonempty("THEGN_CONTROL_ADDR")?;
    let token = nonempty("THEGN_CONTROL_TOKEN")?;
    Some(ControlAddr::Tcp { addr, token })
}

/// The display label of the daemon at `addr` when it is not provably the one
/// serving this process's state directory; `None` for this host's own daemon.
///
/// A TCP address is ours only when it is the Lead listener our daemon
/// published. Loopback alone proves nothing: it is also what an SSH tunnel to
/// another host looks like.
pub(crate) fn remote_daemon_label(addr: &ControlAddr) -> Option<String> {
    match addr {
        ControlAddr::Unix(_) => None,
        ControlAddr::Tcp { addr, .. } => {
            let published =
                crate::lead::mcp::read_published_addr(&thegn_core::util::xdg_state_home()).ok();
            let given = addr.trim().parse::<std::net::SocketAddr>().ok();
            let own = given.is_some() && given == published;
            (!own).then(|| display_cell(addr))
        }
        _ => Some("the selected address".to_string()),
    }
}

/// `remote_daemon_label` for the `THEGN_CONTROL_ADDR` selection, if any.
pub(crate) fn env_remote_daemon() -> Option<String> {
    env_control_addr(&|k| std::env::var(k).ok())
        .as_ref()
        .and_then(remote_daemon_label)
}

/// Refuse `flags` on a run opened on the remote daemon `remote`: they act on
/// this host's state directory, which that daemon never reads. A dispatch row
/// id minted here could even name an unrelated row there.
pub(crate) fn remote_daemon_refusal(flags: &[&str], remote: &str) -> anyhow::Error {
    let flags = flags.join(", ");
    crate::public_refusal(format!(
        "{flags} cannot be used with the remote daemon at {remote}: it would act on this host's thegn state, not that daemon's. Run the command on the daemon's host, or drop {flags}"
    ))
}

/// Refuse `--track` when `client` reaches a remote daemon.
fn refuse_remote_track(client: &ControlClient, track: Option<&str>) -> Result<()> {
    if track.is_some()
        && let Some(remote) = remote_daemon_label(client.addr())
    {
        return Err(remote_daemon_refusal(&["--track"], &remote));
    }
    Ok(())
}

/// The error for an explicit control address that does not answer. Only our
/// own published listener is described as the Lead's. `cmd::mcp` recognises
/// both texts by their shared prefix.
fn control_addr_unreachable(addr: &ControlAddr) -> anyhow::Error {
    crate::public_refusal(match remote_daemon_label(addr) {
        None => "THEGN_CONTROL_ADDR is set but the daemon's Lead listener is unreachable (restart the daemon, then reopen the Lead)".to_string(),
        Some(remote) => format!(
            "THEGN_CONTROL_ADDR is set but the daemon at {remote} is unreachable (check the address, any tunnel to it, and that the daemon is running)"
        ),
    })
}

/// Explicit scoped peer selected for this compositor process. The credential
/// remains in memory and is never added to child pane arguments or env.
///
/// This is the one remote selection the compositor resolved at startup
/// (`--connect`, `THEGN_CONNECT`, or the `THEGN_CONTROL_ADDR` alias; see
/// `control_handle::install_connect_selection`), the same one its view stream
/// uses. A process that installed none reads the alias from the environment.
pub(crate) fn selected_control_addr() -> Option<ControlAddr> {
    crate::control_handle::installed_connect_selection()
        .unwrap_or_else(|| env_control_addr(&|key| secret_env::var(key)))
}

/// Run a session verb. Exit-code semantics: daemon absent ⇒ 1 with the clear
/// message above (`--json` verbs emit `{"error":"no_daemon"}` on stdout).
pub fn run(cfg: &Config, action: SessionAction) -> Result<()> {
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(run_async(cfg, action))
}

fn closed_session_age(closed_at_ms: u64, now_ms: u64) -> String {
    let age_secs = now_ms.saturating_sub(closed_at_ms) / 1_000;
    if age_secs < 60 {
        "just now".to_string()
    } else if age_secs < 3_600 {
        format!("{}m ago", age_secs / 60)
    } else if age_secs < 86_400 {
        format!("{}h ago", age_secs / 3_600)
    } else {
        format!("{}d ago", age_secs / 86_400)
    }
}

/// One `session search` hit as a human line. Every field is daemon-supplied
/// and the matched line is captured terminal output, so each passes through
/// [`display_cell`]: a searched line must not replay its escape sequences
/// into the caller's terminal (THE-507).
fn search_hit_line(hit: &thegn_svc::control::SessionSearchHit, now_ms: u64) -> String {
    let where_from = display_cell(hit.worktree.as_deref().unwrap_or("workspace"));
    let when = match hit.closed_at_ms {
        Some(closed_at) => format!("closed {}", closed_session_age(closed_at, now_ms)),
        None => hit
            .captured_at_ms
            .map_or_else(|| "unknown".to_string(), |millis| millis.to_string()),
    };
    format!(
        "{} · session {} · pane {} · {} · {}",
        where_from,
        display_cell(&hit.session_id),
        display_cell(&hit.pane),
        when,
        display_cell(&hit.line)
    )
}

/// The worktree `session search --scope worktree` filters on: the worktree
/// the caller is in, resolved like every other worktree-scoped verb
/// (`resolve_worktree`) — so a search from a subdirectory still names the
/// worktree root the daemon records sessions under, not the subdirectory.
fn search_scope_worktree(
    env_wt: Option<String>,
    cwd: std::io::Result<std::path::PathBuf>,
) -> Result<String> {
    let resolved = match cwd {
        Ok(cwd) => super::resolve_worktree_from(None, env_wt, &cwd),
        Err(err) => match env_wt
            .map(std::path::PathBuf::from)
            .filter(|path| path.exists())
        {
            Some(worktree) => worktree,
            None => return Err(err.into()),
        },
    };
    Ok(resolved.to_string_lossy().into_owned())
}

/// Resolve a plain open's prompt and scrub it when the brief hook is active.
/// An inactive hook cannot change the prompt and skips worktree resolution
/// (which may run a git probe). An active hook stays on the scrubbing path
/// even for an empty prompt, preserving its privacy-policy validation.
fn resolve_open_prompt(
    cfg: &Config,
    prompt: &str,
    brief_file: Option<&str>,
    vars: &[String],
    resolve_worktree: impl FnOnce() -> std::path::PathBuf,
) -> Result<String> {
    let rendered = crate::cmd::session_brief::resolve_brief(prompt, brief_file, vars)?;
    if !cfg
        .privacy
        .hooks
        .iter()
        .any(|configured| configured == "brief")
    {
        return Ok(rendered);
    }
    let worktree = resolve_worktree();
    crate::cmd::scrub::scrub_outgoing(cfg, &worktree, "brief", &rendered)
}

/// Resolve a plain-open brief before preflight and connect, using the worktree
/// the session will actually run in (including an explicit `--worktree`).
fn resolve_action_open_prompt(cfg: &Config, action: &SessionAction) -> Result<Option<String>> {
    let SessionAction::Open {
        prompt,
        brief_file,
        vars,
        worktree,
        ..
    } = action
    else {
        return Ok(None);
    };
    Ok(Some(resolve_open_prompt(
        cfg,
        prompt,
        brief_file.as_deref(),
        vars,
        || crate::cmd::resolve_worktree(worktree.clone()),
    )?))
}
async fn run_async(cfg: &Config, action: SessionAction) -> Result<()> {
    let json_mode = matches!(
        &action,
        SessionAction::Move { json: true, .. }
            | SessionAction::List { json: true, .. }
            | SessionAction::Search { json: true, .. }
            | SessionAction::Open { json: true, .. }
            | SessionAction::Fork { json: true, .. }
            | SessionAction::Close { json: true, .. }
            | SessionAction::Snapshot { json: true, .. }
            | SessionAction::Wait { json: true, .. }
            | SessionAction::Record { json: true, .. }
            | SessionAction::Leases { json: true }
    );
    // `session open`'s offline refusals run before `connect`: all are caller
    // mistakes answerable without a daemon (the smoke suite checks them
    // daemon-free) — see `open_preflight`. `--resume-work` carries its own
    // offline row checks (unknown row, non-pipeline row, unknown stage) in
    // `resume_preflight`, the same pre-`connect` slot.
    let resolved_open_prompt = resolve_action_open_prompt(cfg, &action)?;
    match &action {
        SessionAction::Move { .. } => {
            // Migration is dispatched before `connect`: a cold source daemon
            // is a supported case, and the target is never loaded in-process.
            return crate::cmd::session_move::run(cfg, action).await;
        }
        SessionAction::Open {
            resume_work: None, ..
        } => open_action_preflight(cfg, &action, resolved_open_prompt.as_deref())?,
        SessionAction::Open {
            resume_work: Some(row_id),
            ..
        } => {
            let db = Db::open()?;
            resume_preflight(cfg, &db, *row_id)?;
        }
        SessionAction::Fork { cwd: Some(cwd), .. } => {
            crate::cmd::session_fork::refuse_relative_cwd(cwd)?;
        }
        _ => {}
    }
    let client = match connect(cfg).await {
        Ok(c) => c,
        Err(e) => {
            if json_mode {
                outln!("{}", serde_json::json!({ "error": "no_daemon" }));
            }
            return Err(e);
        }
    };
    match action {
        SessionAction::Move { .. } => unreachable!("session move was dispatched before connect"),
        SessionAction::List { json, live } => {
            let mut sessions = client.sessions().await?;
            if live {
                // The daemon lists tombstones too (recently exited sessions,
                // still readable); `--live` keeps only sessions that have not
                // exited, in both human and JSON mode.
                sessions.retain(|s| s.exited_at_ms.is_none());
            }
            if json {
                outln!("{}", terminal_safe_pretty_json(&sessions_json(&sessions)?)?);
            } else if sessions.is_empty() {
                outln!("no live sessions");
            } else {
                for s in &sessions {
                    outln!("{}", session_line(s));
                }
            }
        }
        SessionAction::Search {
            query,
            scope,
            regex,
            json,
        } => {
            let worktree = if scope == "worktree" {
                // best-effort: optional input: the variable may legitimately be unset
                let env_wt = std::env::var("THEGN_WORKTREE").ok();
                Some(search_scope_worktree(env_wt, std::env::current_dir())?)
            } else {
                None
            };
            let reply = client
                .search_sessions(&query, &scope, worktree.as_deref(), regex)
                .await?;
            if json {
                super::emit_json(&reply)?;
            } else {
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis()
                    .min(u128::from(u64::MAX)) as u64;
                for hit in &reply.hits {
                    outln!("{}", search_hit_line(hit, now_ms));
                }
                if reply.truncated {
                    outln!("results truncated (output limit reached)");
                }
            }
        }
        SessionAction::Open {
            agent,
            worktree,
            prompt: _,
            brief_file: _,
            vars: _,
            headless,
            bind,
            adopt,
            stage,
            issue,
            parent,
            parent_artifact,
            chunk,
            lease,
            owner,
            lease_gen,
            track,
            account,
            permissions,
            widen_permissions,
            resume_work: resume_row,
            resume,
            backend,
            json,
        } => {
            if let Some(raw_agent) = agent.as_deref() {
                thegn_core::identity::validate_path_identity_name(raw_agent, "agent name", false)
                    .map_err(anyhow::Error::new)?;
                thegn_core::identity::validate_path_identity_name(
                    raw_agent.trim(),
                    "agent name",
                    false,
                )
                .map_err(anyhow::Error::new)?;
            }
            if lease.is_some() && resume_row.is_none() && (stage.is_none() || issue.is_none()) {
                anyhow::bail!(
                    "--lease applies to a stage dispatch (--stage --issue) or --resume-work"
                );
            }
            let resume_proof = match (lease.as_deref(), owner.as_deref(), lease_gen) {
                (Some(name), Some(owner), Some(generation)) => LeadProof::Fenced {
                    name,
                    owner,
                    generation,
                },
                (Some(name), Some(owner), None) => LeadProof::Lease { name, owner },
                _ => LeadProof::Unbound,
            };
            // Before provisioning, so a refused open has no side effects.
            refuse_remote_track(&client, track.as_deref())?;
            // A headless open (`--headless`, a prompted open — headless by the
            // daemon's default — or a stage dispatch, always headless) onto an
            // unprovisioned provider worktree: provision it here first. Only the
            // TUI loading screen provisions on open, so without this the
            // daemon's attach gate refuses every retry.
            let prompted = resolved_open_prompt
                .as_deref()
                .is_some_and(|prompt| !prompt.trim().is_empty());
            if resume_row.is_none()
                && (headless || prompted || (stage.is_some() && issue.is_some()))
            {
                let wt = crate::cmd::resolve_worktree(worktree.clone())
                    .to_string_lossy()
                    .into_owned();
                crate::cmd::env::provision_for_headless_open(cfg, wt).await?;
            }
            if let Some(row_id) = resume_row {
                // The resume-of-a-failed-row composition (THE-86): the
                // offline row checks already ran pre-`connect`; this renders
                // the finisher prompt and opens the fresh dispatch.
                // `--bind`/`--adopt`/`--json` shape the new session exactly
                // as they shape a fresh one.
                resume_work(cfg, &client, row_id, bind, adopt, json, resume_proof).await?;
            } else if let (Some(stage_name), Some(issue_id)) = (stage.as_deref(), issue.as_deref())
            {
                // The one-call stage dispatch (THE-76): the whole
                // render → open → roster composition in `open_stage`.
                // `--agent` is optional here (the stage's configured agent is
                // the default); the prompt comes from the stage's template,
                // so an explicit `--prompt` is refused in `open_preflight`.
                open_stage(
                    cfg,
                    &client,
                    StageDispatch {
                        stage: stage_name,
                        issue: issue_id,
                        parent,
                        parent_artifact: parent_artifact.as_deref(),
                        chunk: chunk.as_deref(),
                        lease: lease.as_deref(),
                        owner: owner.as_deref(),
                        lease_gen,
                        agent: agent.as_deref(),
                        // clap requires --worktree unless --resume-work (and
                        // the two conflict), so this is always Some here.
                        worktree: required_open_worktree(worktree.as_deref())?,
                        bind,
                        adopt,
                        json,
                    },
                )
                .await?;
            } else {
                // A plain open (THE-57) — the body is `open_plain`, shared with
                // `thegn agent run` (THE-2005).
                let launch_prompt = required_resolved_prompt(resolved_open_prompt)?;
                let tracked_issue =
                    crate::cmd::session_track::qualify_track_account(track, account);
                let (info, tracked_row) = open_plain(
                    cfg,
                    &client,
                    PlainOpen {
                        agent,
                        backend,
                        resume,
                        stage,
                        worktree,
                        prompt: launch_prompt,
                        headless,
                        bind,
                        adopt,
                        track: tracked_issue.as_deref(),
                        supersede: false,
                        permissions,
                        widen_permissions,
                    },
                )
                .await?;
                if json {
                    if let Some(row) = tracked_row {
                        let mut value = serde_json::to_value(&info)?;
                        session_info_object(&mut value)?
                            .insert("row".into(), serde_json::json!(row));
                        outln!("{}", terminal_safe_pretty_json(&value)?);
                    } else {
                        outln!("{}", terminal_safe_pretty_json(&info)?);
                    }
                } else {
                    outln!("{}", display_cell(&info.id));
                    if let Some(row) = tracked_row {
                        outln!("dispatch {row} tracked");
                    }
                }
            }
        }
        SessionAction::Fork {
            session,
            harness,
            agent,
            cwd,
            worktree,
            scrollback,
            fork_worktree,
            tab,
            json,
        } => {
            crate::cmd::session_fork::run(
                &client,
                session,
                harness,
                agent,
                cwd,
                worktree,
                scrollback,
                fork_worktree,
                tab,
                json,
            )
            .await?;
        }
        SessionAction::Close { session, json } => {
            client.kill(&session).await?;
            if json {
                super::emit_json(&serde_json::json!({ "session": session, "closed": true }))?;
            } else {
                outln!("closed {}", display_cell(&session));
            }
        }
        SessionAction::Send {
            session,
            text,
            key,
            paste,
            enter,
        } => {
            let bytes = if !key.is_empty() {
                anyhow::ensure!(
                    key.len() <= keys::MAX_KEYS,
                    "too many keys (maximum is {})",
                    keys::MAX_KEYS
                );
                let (_, rows, cols, ansi) = client.snapshot(&session).await?;
                let modes = keys::screen_modes(rows, cols, &ansi);
                let parsed = key
                    .iter()
                    .map(|spec| keys::parse_key(spec))
                    .collect::<Result<Vec<_>>>()?;
                keys::encode_keys(&parsed, modes.app_cursor)?
            } else {
                let text = text
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("text is required unless --key is present"))?;
                if paste {
                    let (_, rows, cols, ansi) = client.snapshot(&session).await?;
                    let modes = keys::screen_modes(rows, cols, &ansi);
                    keys::paste_bytes(text, modes.bracketed_paste)?
                } else {
                    text.as_bytes().to_vec()
                }
            };
            client.send_input(&session, &bytes, enter).await?;
            outln!(
                "sent {} byte(s) to {}",
                bytes.len() + usize::from(enter),
                display_cell(&session)
            );
        }
        SessionAction::Snapshot {
            session,
            session_pos,
            json,
            text,
        } => {
            let session = session_target(session, session_pos)?;
            let (seq, rows, cols, ansi) = client.snapshot(&session).await?;
            // The wire carries the screen as an ANSI repaint; render it back
            // to plain rows through the same emulator the panes use.
            let plain = text.then(|| snapshot_text(rows, cols, &ansi));
            if json {
                let modes = keys::screen_modes(rows, cols, &ansi);
                let mut doc = serde_json::json!({
                    "session": session, "seq": seq, "rows": rows, "cols": cols,
                    "ansi_b64": base64::engine::general_purpose::STANDARD.encode(&ansi),
                    "cursor": { "row": modes.cursor_row, "col": modes.cursor_col },
                    "alt_screen": modes.alt_screen,
                    "app_cursor": modes.app_cursor,
                    "bracketed_paste": modes.bracketed_paste,
                    "mouse": modes.mouse,
                    "sgr_mouse": modes.sgr_mouse,
                    "title": modes.title,
                });
                if let Some(t) = plain {
                    doc["text"] = serde_json::Value::String(t);
                }
                super::emit_json(&doc)?;
            } else if let Some(t) = plain {
                outln!("{t}");
            } else {
                // Raw ANSI to stdout: piping into a terminal repaints the
                // screen; piping into a file keeps the escape stream.
                use std::io::Write;
                std::io::stdout().write_all(&ansi)?;
                std::io::stdout().flush()?;
            }
        }
        SessionAction::Attach {
            session,
            session_pos,
        } => {
            let session = session_target(session, session_pos)?;
            let client_id = format!("cli-{}", std::process::id());
            let mut stream = client.attach(&session, &client_id, 0, 0, true).await?;
            // Observer stream: snapshot then deltas, raw to stdout. Ctrl-C
            // (SIGINT) ends the process; the daemon prunes the subscriber and
            // the session lives on (that's the point).
            use std::io::Write;
            let mut out = std::io::stdout();
            let mut saw_exit = false;
            while let Some(frame) = stream.frames.recv().await {
                use thegn_core::control_wire::EventFrame;
                match frame {
                    EventFrame::PaneSnapshot { bytes, .. }
                    | EventFrame::PaneDelta { bytes, .. } => {
                        out.write_all(&bytes)?;
                        out.flush()?;
                    }
                    EventFrame::SessionExit { code, .. } => {
                        saw_exit = true;
                        let _ = stream.control.send(AttachControl::Close).await; // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
                        outln!(
                            "\n[session exited: {}]",
                            code.map_or("?".into(), |c| c.to_string())
                        );
                        break;
                    }
                    _ => {}
                }
            }
            if !saw_exit {
                let listed = client.sessions().await?;
                match attach_end_verdict(listed.iter().find(|info| info.id == session)) {
                    AttachEnd::Exited(code) => {
                        outln!(
                            "\n[session exited: {}]",
                            code.map_or("?".into(), |c| c.to_string())
                        );
                        return Ok(());
                    }
                    AttachEnd::StillRunning => anyhow::bail!(
                        "attach stream for {} ended while the session is still running (the daemon dropped this observer)",
                        display_cell(&session)
                    ),
                    AttachEnd::Gone => anyhow::bail!(
                        "session {} is gone: this daemon does not know it (it may have restarted)",
                        display_cell(&session)
                    ),
                }
            }
        }
        SessionAction::Wait {
            session,
            session_pos,
            until,
            timeout,
            json,
        } => {
            let session = session_target(session, session_pos)?;
            let outcome = if let Some(wait) = keys::parse_screen_wait(&until)? {
                keys::wait_screen(&client, &session, &wait, timeout).await?
            } else {
                let condition = parse_wait_condition(&until)?;
                client.wait(&session, condition, timeout).await?
            };
            let matched = outcome
                .get("matched")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if json {
                outln!("{}", terminal_safe_pretty_json(&outcome)?);
            } else if matched {
                let what = outcome
                    .get("condition")
                    .and_then(|c| c.as_str())
                    .unwrap_or("condition");
                let code = outcome
                    .get("exit_code")
                    .and_then(|c| c.as_i64())
                    .map(|c| format!(" (exit {c})"))
                    .unwrap_or_default();
                outln!("{} on {}{code}", display_cell(what), display_cell(&session));
            } else {
                outln!("timeout waiting on {}", display_cell(&session));
            }
            if !matched {
                std::process::exit(crate::cmd::EXIT_RETRYABLE);
            }
        }
        SessionAction::Split { session, dir, argv } => {
            let info = client.split(&session, &dir, &argv).await?;
            outln!(
                "opened {} ({}x{})",
                display_cell(&info.id),
                info.cols,
                info.rows
            );
        }
        SessionAction::Record {
            session,
            stop,
            status,
            json,
        } => {
            let op = if stop {
                "stop"
            } else if status {
                "status"
            } else {
                "start"
            };
            let st = client.record(&session, op).await?;
            if json {
                outln!("{}", terminal_safe_pretty_json(&st)?);
            } else {
                let where_ = display_cell(st.path.as_deref().unwrap_or("(no file)"));
                if let Some(reason) = &st.truncated {
                    // Never report a truncated recording as saved: the file is
                    // short of the session's last output.
                    outln!("recording TRUNCATED → {where_} ({})", display_cell(reason));
                } else if st.stopping {
                    if st.dropped_bytes > 0 {
                        outln!(
                            "recording stopping → {where_} (finalizing; run status again; {} bytes dropped in gaps; see cast markers)",
                            st.dropped_bytes
                        );
                    } else {
                        outln!("recording stopping → {where_} (finalizing; run status again)");
                    }
                } else if st.recording {
                    if st.dropped_bytes > 0 {
                        outln!(
                            "recording {} → {where_} ({} bytes; {} bytes dropped in gaps; see cast markers)",
                            display_cell(&session),
                            st.bytes,
                            st.dropped_bytes
                        );
                    } else {
                        outln!(
                            "recording {} → {where_} ({} bytes)",
                            display_cell(&session),
                            st.bytes
                        );
                    }
                } else if st.capped {
                    if st.dropped_bytes > 0 {
                        outln!(
                            "recording stopped at size cap → {where_} ({} bytes dropped in gaps; see cast markers)",
                            st.dropped_bytes
                        );
                    } else {
                        outln!("recording stopped at size cap → {where_}");
                    }
                } else if st.dropped_bytes > 0 {
                    outln!(
                        "recording saved → {where_} ({} bytes dropped in gaps; see cast markers)",
                        st.dropped_bytes
                    );
                } else {
                    outln!(
                        "not recording{}",
                        st.path
                            .map(|p| format!(" (last: {})", display_cell(&p)))
                            .unwrap_or_default()
                    );
                }
            }
        }
        SessionAction::Leases { json } => {
            let v = client.leases().await?;
            if json {
                outln!("{}", terminal_safe_pretty_json(&v)?);
            } else {
                let leases = v
                    .get("leases")
                    .and_then(|l| l.as_array())
                    .cloned()
                    .unwrap_or_default();
                if leases.is_empty() {
                    outln!("no leases");
                }
                for l in leases {
                    outln!(
                        "{}  {}  expires_at={}",
                        display_cell(l.get("session").and_then(|s| s.as_str()).unwrap_or("?")),
                        display_cell(l.get("kind").and_then(|s| s.as_str()).unwrap_or("?")),
                        l.get("expires_at")
                            .map(|e| e.to_string())
                            .unwrap_or_else(|| "-".into()),
                    );
                }
            }
        }
    }
    Ok(())
}

/// The parsed `session open --stage` invocation, ready to dispatch. A struct
/// rather than an eleven-argument call — same reason `NewDispatch` exists.
struct StageDispatch<'a> {
    stage: &'a str,
    issue: &'a str,
    parent: Option<i64>,
    parent_artifact: Option<&'a str>,
    /// The chunk file this dispatch runs under (the scope gate reads it
    /// before the insert; the row records the path).
    chunk: Option<&'a str>,
    lease: Option<&'a str>,
    owner: Option<&'a str>,
    lease_gen: Option<i64>,
    /// Explicit `--agent`, overriding the stage's configured one.
    agent: Option<&'a str>,
    worktree: &'a str,
    bind: bool,
    adopt: bool,
    json: bool,
}

/// The tracker facts a stage prompt may reference live in
/// `crate::stage_prompt` — moved verbatim (THE-86 chunk 2) so the daemon's
/// transport-retry relaunch renders identically to this dispatch path.
use crate::stage_prompt::{IssueFacts, stage_task_vars};

/// Step 1 of the stage dispatch: resolve a stage by name, listing what IS
/// configured on a miss. Called from `open_preflight` (before `connect`, so a
/// config typo is answerable without a daemon) and again in `open_stage`, so
/// the message lives in exactly one place.
fn stage_or_bail<'a>(
    cfg: &'a Config,
    name: &str,
) -> Result<&'a thegn_core::config_pipeline::PipelineStage> {
    cfg.pipeline.stage(name).ok_or_else(|| {
        let name = display_cell(name);
        let names = cfg.pipeline.stage_names();
        let message = if names.is_empty() {
            format!("no [[pipeline.stages]] named '{name}' — no stages are configured")
        } else {
            format!(
                "no [[pipeline.stages]] named '{name}' — configured stages: {}",
                names.join(", ")
            )
        };
        crate::public_refusal(message)
    })
}

/// Admit a stage launch's effective permission policy before anything is
/// claimed or spawned (THE-440). The grant must be expressible as the
/// harness's command-scoped mechanism; otherwise the dispatch is held with an
/// actionable error — no roster row, no process, no task failure recorded.
/// The daemon re-derives the same command from the same config, so this is
/// an early, row-free refusal, not a second source of truth.
///
/// An agent/stage that does not resolve at all is left to the daemon's launch
/// (which fails the row exactly as before); only the policy is admitted here.
pub(crate) fn policy_admission(cfg: &Config, agent: &str, stage: &str) -> Result<()> {
    let Ok(eff) = thegn_core::agent_task::effective_agent(cfg, agent, Some(stage)) else {
        return Ok(());
    };
    eff.permission_args()
        .map(drop)
        .map_err(|why| anyhow::anyhow!("stage `{stage}` (agent `{agent}`) not dispatched: {why}"))
}

/// The inputs of one plain (non-stage-dispatch, non-resume) open — the
/// `session open` fields `open_plain` consumes, as a struct so the call stays
/// readable (and clippy's `too_many_arguments` stays quiet).
pub(crate) struct PlainOpen<'a> {
    /// `--agent`; `None` defaults to `stage`'s configured agent.
    pub agent: Option<String>,
    /// A configured backend on `agent`, for callers such as `agent run`.
    pub backend: Option<String>,
    /// `--resume`: continue this harness-native conversation.
    pub resume: Option<String>,
    /// `--stage` without `--issue`: layers the stage's model/env/permissions.
    pub stage: Option<String>,
    /// `--worktree` (resolved to an absolute path here).
    pub worktree: Option<String>,
    /// The final launch prompt (a `--brief-file` brief already rendered).
    pub prompt: String,
    /// Force headless; `false` leaves the daemon default (headless exactly
    /// when a prompt is given).
    pub headless: bool,
    pub bind: bool,
    pub adopt: bool,
    /// `--track <issue>`: write a dispatch row for the opened session.
    pub track: Option<&'a str>,
    /// `agent run --supersede`: abandon the issue's active row (even a live
    /// one) when reserving the tracked row.
    pub supersede: bool,
    pub permissions: Vec<String>,
    pub widen_permissions: bool,
}

/// Publish the daemon session identity on a tracked reservation. Publishing
/// can fail if the row was moved concurrently, no longer accepts a session, or
/// was already bound to another run; the opened process then has no roster
/// owner, so tear down only the session this open created and fail only the
/// still-owned run (fenced on its session id and launch generation). Any
/// concurrent verdict or competing session binding is preserved, and the
/// refusal reports the row, validated session id, and actual teardown outcome.
async fn publish_tracked_open(
    db: &Db,
    client: &ControlClient,
    row_id: i64,
    session_id: &str,
) -> Result<()> {
    let published = crate::cmd::session_track::publish_reserved(db, row_id, session_id);
    let mut diagnostic = match published {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };
    tracing::warn!(
        row_id,
        session = %session_id,
        error = %format!("{diagnostic:#}"),
        "tracked session publication failed"
    );
    let teardown_ok = match client.kill(session_id).await {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(
                row_id,
                session = %session_id,
                error = %format!("{error:#}"),
                "tracked session teardown failed after publication refusal"
            );
            diagnostic = diagnostic.context(format!("session teardown failed: {error:#}"));
            false
        }
    };
    let note = if teardown_ok {
        "tracked session publish failed; launch was torn down"
    } else {
        "tracked session publish failed; launch teardown failed"
    };
    let reservation = match fail_owned_tracked_reservation(db, row_id, session_id, note) {
        Ok(true) => "the reservation was closed failed",
        Ok(false) => "the concurrent reservation state was preserved",
        Err(error) => {
            tracing::warn!(
                row_id,
                error = %format!("{error:#}"),
                "tracked reservation reconciliation failed after publication refusal"
            );
            diagnostic =
                diagnostic.context(format!("reservation reconciliation failed: {error:#}"));
            "the reservation state could not be reconciled"
        }
    };
    let public = tracked_publish_message(row_id, session_id, teardown_ok, reservation);
    Err(diagnostic.context(crate::PublicRefusal(public)))
}

/// Fail a tracked reservation only while it is still ours: an unbound run or
/// the exact run that bound this open's session id. A competing binding or a
/// concurrent verdict is left untouched.
fn fail_owned_tracked_reservation(
    db: &Db,
    row_id: i64,
    session_id: &str,
    note: &str,
) -> Result<bool> {
    let Some(run) = db.dispatch_run_ref(row_id)? else {
        return Ok(false);
    };
    if !run.session_id.is_empty() && run.session_id != session_id {
        return Ok(false);
    }
    for expected in [AgentDispatchStatus::Queued, AgentDispatchStatus::Spawning] {
        if db.compare_and_set_dispatch_status_run(
            &run,
            expected,
            AgentDispatchStatus::Failed,
            Some(note),
        )? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A daemon-minted session id is named publicly only when it is plainly
/// terminal-safe and bounded.
fn safe_daemon_session_name(session: &str) -> Option<&str> {
    (!session.is_empty()
        && session.len() <= 128
        && session
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':')))
    .then_some(session)
}

fn tracked_publish_message(
    row_id: i64,
    session_id: &str,
    teardown_ok: bool,
    reservation: &str,
) -> String {
    let who = match safe_daemon_session_name(session_id) {
        Some(session) => format!("session {session}"),
        None => "the new session".to_string(),
    };
    let teardown = if teardown_ok {
        format!("{who} was stopped")
    } else {
        format!(
            "teardown failed and {who} may still be running: inspect dispatch {row_id} and stop it"
        )
    };
    format!("dispatch {row_id} tracked publish failed: {teardown}; {reservation}")
}

/// Open the replacement session of an `agent run` quota retry. The caller has
/// reserved `row`, so the daemon binds the replacement session to that row.
/// Return the daemon identity before any roster confirmation so the caller can
/// publish or stop it if later work fails.
#[allow(dead_code)]
pub(crate) async fn open_retry(
    cfg: &Config,
    client: &ControlClient,
    open: PlainOpen<'_>,
    row: Option<i64>,
) -> Result<thegn_svc::control::SessionInfo> {
    let (mut spec, ..) = plain_open_spec(cfg, client, open)?;
    if let Some(row) = row {
        spec.env.push((
            thegn_core::issue::DISPATCH_ROW_ENV.to_owned(),
            row.to_string(),
        ));
    }
    client.open(&spec).await
}

/// A plain open (THE-57) — optionally with a stage layered over the agent:
/// `--stage` without `--issue` applies that stage's `model`/`env`/
/// `permissions` (THE-83) and defaults the agent to the stage's configured
/// one. A promptless open stays an interactive launch. Returns the opened
/// session and, with `track`, the dispatch row written for it. With `track`,
/// an atomic dispatch reservation is written before opening the session and
/// the daemon session id is published before the roster is checked. Shared
/// by `session open` and `agent run` (THE-2005); prints nothing beyond the
/// private-/tmp warning, so each caller owns its output shape.
pub(crate) async fn open_plain(
    cfg: &Config,
    client: &ControlClient,
    open: PlainOpen<'_>,
) -> Result<(thegn_svc::control::SessionInfo, Option<i64>)> {
    let (mut spec, wt, agent, track, supersede) = plain_open_spec(cfg, client, open)?;
    // Claim the issue before spawning. The database transaction makes a
    // concurrent same-issue launch observe this reservation and refuse. Keep
    // this connection through the open, publication and any compensation so a
    // reopen failure can never strand the opened session.
    let tracked = match track {
        Some(track_issue) => {
            let db = Db::open()?;
            let admission =
                crate::cmd::session_track::reserve_track(&db, track_issue, &wt, &agent, supersede)?;
            for old in &admission.superseded {
                thegn_core::msg::warn(&format!(
                    "superseded dispatch {old}; its worker session (if any) was not stopped (`session close` it yourself)"
                ));
            }
            Some((db, admission.id))
        }
        None => None,
    };
    if let Some((_, row_id)) = &tracked {
        // The daemon owns the session and must publish its epoch in the same
        // write as the session binding. The CLI's follow-up only advances the
        // already-bound reservation to running.
        spec.env.push((
            thegn_core::issue::DISPATCH_ROW_ENV.to_owned(),
            row_id.to_string(),
        ));
    }
    // THE-4063: a tracked launch draws on the same lane budget as automation
    // and the Lead. A refusal closes the reservation before anything opens.
    let budget_run = match &tracked {
        Some((db, row_id)) => crate::cmd::session_track::admit_track(
            db,
            thegn_core::automation_budget::Budgets::from_config(&cfg.effective_automations()),
            *row_id,
            thegn_core::util::now_ms(),
        )?,
        None => None,
    };
    let opened = client.open(&spec).await;
    if let (Some((db, _)), Some(run)) = (&tracked, budget_run) {
        crate::cmd::session_track::finish_track_run(db, run, opened.as_ref().err());
    }
    let info = match opened {
        Ok(info) => info,
        Err(error) => {
            if let Some((db, row_id)) = &tracked {
                match crate::cmd::session_track::fail_reservation(
                    db,
                    *row_id,
                    "daemon refused to open the reserved tracked session",
                ) {
                    Ok(()) => return Err(error),
                    Err(cleanup) => {
                        return Err(error.context(format!(
                            "tracked session reservation {row_id} could not be failed after open error: {cleanup:#}"
                        )));
                    }
                }
            }
            return Err(error);
        }
    };
    if let Some((db, row_id)) = &tracked {
        publish_tracked_open(db, client, *row_id, &info.id).await?;
    }
    // Preserve the daemon's returned identity before consulting its roster.
    // Native opens can briefly be absent from that snapshot; for tracked runs
    // the durable dispatch row prevents a retry from opening duplicate work.
    confirm_opened(client, &info.id).await?;
    Ok((info, tracked.map(|(_, row_id)| row_id)))
}

/// Open a plain session with no dispatch tracking and return the daemon's
/// identity for it *before* the roster confirmation ([`confirm_opened`]), so a
/// caller that publishes the identity itself (`agent run`'s quota retry) can do
/// so as soon as the daemon has it, and still owns the session if the
/// confirmation then fails. `open.track` is ignored.
pub(crate) async fn open_plain_unconfirmed(
    cfg: &Config,
    client: &ControlClient,
    open: PlainOpen<'_>,
) -> Result<thegn_svc::control::SessionInfo> {
    let (spec, ..) = plain_open_spec(cfg, client, open)?;
    client.open(&spec).await
}

/// The daemon `OpenSpec` of a plain open, plus the resolved worktree path, the
/// resolved agent and the `track` issue the caller may reserve.
fn plain_open_spec<'a>(
    cfg: &Config,
    client: &ControlClient,
    open: PlainOpen<'a>,
) -> Result<(
    thegn_svc::control::OpenSpec,
    String,
    String,
    Option<&'a str>,
    bool,
)> {
    use thegn_svc::control::{AgentLaunch, OpenSpec};
    let PlainOpen {
        agent,
        backend,
        resume,
        stage,
        worktree,
        prompt: launch_prompt,
        headless,
        bind,
        adopt,
        track,
        supersede,
        permissions,
        widen_permissions,
    } = open;
    // Every caller's backstop: a row reserved below lives in this host's DB, so
    // its id must never reach another daemon.
    refuse_remote_track(client, track)?;
    let agent = resolve_open_agent(cfg, agent, stage.as_deref())?;
    // Resolve the worktree to an absolute path (the agent launches
    // here; the daemon resolves the sandbox/env from it).
    let wt = crate::cmd::resolve_worktree(worktree)
        .to_string_lossy()
        .into_owned();
    // The launch prompt is final here (a --brief-file brief is already
    // read and rendered), so the private-/tmp warning sees what the
    // agent will see (THE-1979).
    crate::cmd::session_tmp_warn::warn_if_private_tmp(cfg, &wt, &launch_prompt);
    let spec = OpenSpec {
        automation_origin: None,
        secret_env_file_path: None,
        program: None,
        parent_session: None,
        remote_composed: false,
        argv: Vec::new(),
        cwd: None,
        env: Vec::new(),
        rows: 24,
        cols: 80,
        worktree: Some(wt.clone()),
        agent: Some(AgentLaunch {
            agent: agent.clone(),
            backend,
            prompt: launch_prompt,
            // A plain `--headless` forces headless; absent leaves the
            // default (headless exactly when a prompt was given).
            headless: headless.then_some(true),
            bind_worktree: bind,
            resume,
            // A fresh launch never continues a dead session.
            continue_last: false,
            // `--stage` without `--issue` layers the stage's
            // model/env/permissions over the agent; None on a
            // plain open.
            stage,
            permissions,
            widen_permissions,
            fork: false,
            native_session_id: None,
        }),
        // Default false: a fan-out that spawns eight agents should not
        // yank eight panes into the user's session unasked. `--adopt`
        // is the opt-in the pipeline skill always passes.
        adopt,
        already_capped: false,
        pane_request_id: None,
    };
    Ok((spec, wt, agent, track, supersede))
}

/// The `session open` refusals that are answerable before `connect` — both are
/// caller mistakes, not daemon problems:
///
/// - `--stage` names a stage that does not exist (step 1 of the dispatch);
/// - explicit `--headless` with a blank prompt would launch an agent that
///   blocks on stdin forever. (A plain open with no prompt stays an
///   interactive launch — a real and correct use. A *stage's* rendered prompt
///   is refused in `open_stage`, where the roster row exists and can be
///   marked `failed`.)
///
/// `--resume-work` runs its own offline row checks in this same pre-`connect`
/// slot — `resume_preflight`: unknown row, non-pipeline row, unknown stage —
/// so its refusals are answerable without a daemon either.
pub(crate) fn open_preflight(
    cfg: &Config,
    stage: Option<&str>,
    issue: Option<&str>,
    track: Option<&str>,
    worktree: Option<&str>,
    prompt: &str,
    headless: bool,
) -> Result<()> {
    if issue.is_some() && worktree.is_none() {
        return Err(missing_open_worktree_error());
    }
    if let Some(track_issue) = track {
        if issue.is_some() {
            return Err(crate::public_refusal(
                "--track is only available without --issue",
            ));
        }
        let Some(worktree) = worktree else {
            return Err(crate::public_refusal("--track requires --worktree"));
        };
        super::dispatch::dispatch_identity(track_issue, worktree)?;
    }
    if let Some(name) = stage {
        stage_or_bail(cfg, name)?;
    }
    if issue.is_some() {
        // Dispatch: the stage's template owns the task. An explicit --prompt
        // would be silently ignored, so it is refused — a caller mistake,
        // answerable offline.
        if !prompt.trim().is_empty() {
            return Err(crate::public_refusal(
                "--prompt is refused with a --stage dispatch: the stage's prompt template owns the task",
            ));
        }
    } else if headless && prompt.trim().is_empty() {
        return Err(crate::public_refusal(
            "--headless with an empty prompt would launch an agent that blocks \
             on stdin — give --prompt or drop --headless",
        ));
    }
    Ok(())
}

/// `--parent`, `--parent-artifact` and `--chunk` are dispatch-only
/// (`--stage --issue`): without `--issue` the open is a plain launch that
/// writes no parented row and never runs the chunk scope gate, so the flag
/// would be silently dropped. Refused before connecting to the daemon.
fn dispatch_only_flags_preflight(
    issue: bool,
    parent: bool,
    parent_artifact: bool,
    chunk: bool,
) -> Result<()> {
    if issue {
        return Ok(());
    }
    let named: Vec<&str> = [
        (parent, "--parent"),
        (parent_artifact, "--parent-artifact"),
        (chunk, "--chunk"),
    ]
    .into_iter()
    .filter_map(|(set, flag)| set.then_some(flag))
    .collect();
    if named.is_empty() {
        return Ok(());
    }
    Err(crate::public_refusal(format!(
        "{} applies only to a stage dispatch (--stage --issue)",
        named.join(", ")
    )))
}

fn open_action_preflight(
    cfg: &Config,
    action: &SessionAction,
    resolved_prompt: Option<&str>,
) -> Result<()> {
    let SessionAction::Open {
        stage,
        issue,
        prompt,
        headless,
        track,
        worktree,
        parent,
        parent_artifact,
        chunk,
        resume_work: None,
        ..
    } = action
    else {
        return Ok(());
    };
    dispatch_only_flags_preflight(
        issue.is_some(),
        parent.is_some(),
        parent_artifact.is_some(),
        chunk.is_some(),
    )?;
    open_preflight(
        cfg,
        stage.as_deref(),
        issue.as_deref(),
        track.as_deref(),
        worktree.as_deref(),
        resolved_prompt.unwrap_or(prompt),
        *headless,
    )
}

// `stage_task_vars` (the nine `agent_task::STAGE_VARS` for one stage
// dispatch) lives in `crate::stage_prompt` (moved verbatim, THE-86 chunk
// 2) — re-imported above so every use site here is unchanged.

/// The tracker facts a stage prompt may reference — the factored
/// `template_vars`/`needs_tracker` block, so the two render paths (a fresh
/// `--stage --issue` dispatch and a `--resume-work` finisher) read the
/// tracker through one implementation.
async fn gather_issue_facts(
    client: &ControlClient,
    stage: &thegn_core::config_pipeline::PipelineStage,
    issue_id: &str,
    repo: Option<&str>,
    want_snapshot: bool,
) -> Result<(IssueFacts, Option<String>)> {
    // The roster, artifact and snapshot all key on the canonical spelling
    // (`LINEAR:THE-1 ` is `linear:THE-1`); the tracker lookup and the
    // `issue.json` reference must name the same issue the row does.
    let canonical =
        thegn_core::pipeline_identity::canonical_issue_id(issue_id).map_err(anyhow::Error::new)?;
    let issue_id = canonical.as_str();
    let referenced = template_vars(&stage.prompt)
        .map_err(|e| anyhow::anyhow!("stage '{}' prompt template is invalid: {e}", stage.name))?;
    let needs_tracker = ["issue_title", "issue_body", "issue_url"]
        .iter()
        .any(|v| referenced.iter().any(|r| r == v));
    if !needs_tracker && !want_snapshot {
        return resolve_lookup(issue_id, false, false, Err(String::new()));
    }
    let res = client
        .issue_get(issue_id, repo)
        .await
        .map(|d| d.issue)
        .map_err(|e| e.to_string());
    resolve_lookup(issue_id, needs_tracker, want_snapshot, res)
}

/// Pure decision over a tracker lookup. A failed fetch refuses only when the
/// stage prompt reads issue fields; otherwise the snapshot degrades to the
/// reference plus `"fetched": false` and an error kind.
fn resolve_lookup(
    issue_id: &str,
    needs_tracker: bool,
    want_snapshot: bool,
    res: std::result::Result<thegn_core::issue::Issue, String>,
) -> Result<(IssueFacts, Option<String>)> {
    let number = pipeline_run::issue_key(issue_id);
    match res {
        Ok(issue) => {
            let snap = want_snapshot.then(|| thegn_core::issue_snapshot::render(&issue));
            let thegn_core::issue::Issue {
                title, body, url, ..
            } = issue;
            let facts = IssueFacts {
                number,
                title,
                body: body.unwrap_or_default(),
                url,
            };
            Ok((facts, snap))
        }
        Err(e) if needs_tracker => Err(anyhow::anyhow!(
            "cannot fetch {issue_id} from the tracker (unavailable, offline, or \
             provider none): {e}"
        )),
        Err(e) => {
            let snap = want_snapshot.then(|| {
                thegn_core::issue_snapshot::render_unfetched(
                    issue_id,
                    thegn_core::issue_snapshot::error_kind(&e),
                )
            });
            let facts = IssueFacts {
                number,
                title: String::new(),
                body: String::new(),
                url: String::new(),
            };
            Ok((facts, snap))
        }
    }
}

/// A fully validated issue snapshot staged in a random temp file beside its
/// destination. Publication is a directory-relative rename through the pinned
/// maintenance directory, and cleanup uses the same held handle, so a path
/// swap after preparation cannot move or delete anything outside the checkout.
struct PreparedIssueSnapshot {
    root: thegn_core::fsperm::RootedDir,
    thegn: thegn_core::fsperm::RootedDir,
    dir: thegn_core::fsperm::RootedDir,
    name: Option<String>,
    dest: String,
    path: std::path::PathBuf,
}

impl PreparedIssueSnapshot {
    fn verify_pinned(&self, action: &str) -> Result<()> {
        for pin in [&self.root, &self.thegn, &self.dir] {
            let same = pin.same_dir_as(pin.path()).map_err(|error| {
                anyhow::anyhow!(
                    "cannot verify {} while {} the issue snapshot: {error}",
                    pin.path().display(),
                    action
                )
            })?;
            if !same {
                anyhow::bail!(
                    "refusing to write the issue snapshot: {} changed before {}",
                    pin.path().display(),
                    action
                );
            }
        }
        Ok(())
    }

    fn persist(mut self) -> Result<()> {
        self.verify_pinned("publishing")?;
        let name = self
            .name
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("issue snapshot was already published"))?;
        self.dir.rename_child(name, &self.dest).map_err(|error| {
            anyhow::anyhow!(
                "cannot write issue snapshot {}: {error}",
                self.path.display()
            )
        })?;
        self.name = None;
        Ok(())
    }
}

impl Drop for PreparedIssueSnapshot {
    fn drop(&mut self) {
        if let Some(name) = self.name.take()
            && let Err(error) = self.dir.remove_child_tree(&name)
        {
            tracing::debug!(
                path = %self.path.display(),
                %error,
                "could not remove staged issue snapshot temp"
            );
        }
    }
}

fn snapshot_dir_pin(
    parent: &thegn_core::fsperm::RootedDir,
    name: &str,
    path: &Path,
) -> Result<thegn_core::fsperm::RootedDir> {
    parent
        .open_child_dir(name)
        .map_err(|error| {
            anyhow::anyhow!(
                "cannot open {} for the issue snapshot: {error}",
                path.display()
            )
        })?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "refusing to write the issue snapshot: {} disappeared",
                path.display()
            )
        })
}

/// Stage the fetched issue snapshot for `<worktree>/.thegn/maintenance/issue.json`
/// without replacing the destination yet. Refuses a symlinked `.thegn` or
/// `.thegn/maintenance`, and rejects a destination that is not a regular file,
/// before any roster row is claimed.
fn prepare_issue_snapshot(worktree: &Path, text: &str) -> Result<PreparedIssueSnapshot> {
    let path = thegn_core::issue_snapshot::path_for(worktree);
    let dir = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("issue snapshot path has no parent"))?;
    for part in [worktree.join(".thegn"), dir.to_path_buf()] {
        match std::fs::symlink_metadata(&part) {
            Ok(meta) if meta.file_type().is_symlink() => {
                anyhow::bail!(
                    "refusing to write the issue snapshot: {} is a symlink",
                    part.display()
                );
            }
            Ok(meta) if !meta.is_dir() => {
                anyhow::bail!(
                    "refusing to write the issue snapshot: {} is not a directory",
                    part.display()
                );
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&part).map_err(|e| {
                    anyhow::anyhow!(
                        "cannot create {} for the issue snapshot: {e}",
                        part.display()
                    )
                })?;
            }
            Err(e) => anyhow::bail!("cannot inspect {}: {e}", part.display()),
        }
    }
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            anyhow::bail!(
                "refusing to write the issue snapshot: {} is a symlink",
                path.display()
            );
        }
        Ok(meta) if !meta.is_file() => {
            anyhow::bail!(
                "refusing to write the issue snapshot: {} is not a regular file",
                path.display()
            );
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => anyhow::bail!("cannot inspect {}: {e}", path.display()),
    }
    let root = thegn_core::fsperm::open_rooted_dir_for_publication(worktree).map_err(|error| {
        anyhow::anyhow!(
            "cannot open {} for the issue snapshot: {error}",
            worktree.display()
        )
    })?;
    let thegn = snapshot_dir_pin(&root, ".thegn", &worktree.join(".thegn"))?;
    let dir_pin = snapshot_dir_pin(&thegn, "maintenance", dir)?;
    let root_canon = std::fs::canonicalize(worktree)
        .map_err(|e| anyhow::anyhow!("cannot canonicalize {}: {e}", worktree.display()))?;
    let canon_dir = std::fs::canonicalize(dir)
        .map_err(|e| anyhow::anyhow!("cannot canonicalize {}: {e}", dir.display()))?;
    if !canon_dir.starts_with(&root_canon) {
        anyhow::bail!(
            "refusing to write the issue snapshot: {} resolves outside the worktree",
            dir.display()
        );
    }
    // Random O_EXCL temp name (never a predictable, plantable path).
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|e| {
        anyhow::anyhow!(
            "cannot create issue snapshot temp in {}: {e}",
            dir.display()
        )
    })?;
    {
        use std::io::Write as _;
        tmp.write_all(text.as_bytes())
            .and_then(|()| tmp.flush())
            .map_err(|e| anyhow::anyhow!("cannot write issue snapshot {}: {e}", path.display()))?;
    }
    let dest = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow::anyhow!("issue snapshot path has no file name"))?
        .to_string();
    // Re-verify AFTER the temp exists: a swap of any directory between the
    // checks above and now must not let the write escape the worktree.
    for part in [worktree.join(".thegn"), dir.to_path_buf()] {
        match std::fs::symlink_metadata(&part) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
            _ => anyhow::bail!(
                "refusing to write the issue snapshot: {} changed during the write",
                part.display()
            ),
        }
    }
    let root_after = std::fs::canonicalize(worktree)
        .map_err(|e| anyhow::anyhow!("cannot canonicalize {}: {e}", worktree.display()))?;
    let dir_after = std::fs::canonicalize(dir)
        .map_err(|e| anyhow::anyhow!("cannot canonicalize {}: {e}", dir.display()))?;
    if root_after != root_canon || dir_after != canon_dir || !dir_after.starts_with(&root_canon) {
        anyhow::bail!(
            "refusing to write the issue snapshot: {} changed during the write",
            dir.display()
        );
    }
    let name = tmp
        .path()
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow::anyhow!("issue snapshot temp path has no file name"))?
        .to_string();
    let (file, kept_path) = tmp.keep().map_err(|error| {
        anyhow::anyhow!(
            "cannot stage issue snapshot {}: {}",
            path.display(),
            error.error
        )
    })?;
    drop(file);
    if kept_path.file_name().and_then(|name| name.to_str()) != Some(name.as_str()) {
        if let Err(error) = dir_pin.remove_child_tree(&name) {
            tracing::debug!(
                path = %path.display(),
                %error,
                "could not remove mismatched issue snapshot temp"
            );
        }
        anyhow::bail!("issue snapshot temp path changed while staging");
    }
    let prepared = PreparedIssueSnapshot {
        root,
        thegn,
        dir: dir_pin,
        name: Some(name),
        dest,
        path,
    };
    prepared.verify_pinned("staging")?;
    Ok(prepared)
}

/// Write the fetched issue to `<worktree>/.thegn/maintenance/issue.json`
/// (always overwriting, atomically) so a worker can never read a stale
/// snapshot. Refuses a symlinked `.thegn` or `.thegn/maintenance`.
#[cfg(test)]
fn write_issue_snapshot(worktree: &Path, text: &str) -> Result<()> {
    prepare_issue_snapshot(worktree, text)?.persist()
}

/// The live branch a worktree is on. Empty is acceptable (detached, unborn,
/// or unavailable HEAD); the creation-time registry branch is never context.
/// Factored out of `open_stage` so `--resume-work` resolves identically.
fn resolve_branch(wt: &str) -> String {
    crate::worktree_snapshot::current_branch(Path::new(wt)).unwrap_or_default()
}

/// The roster's canonical spelling of a stage dispatch issue id, resolved the
/// same way admission will store it (existing rows plus the parent row). The
/// snapshot, launch and row must all name the same admitted issue.
fn admitted_stage_issue_id(db: &Db, issue: &str, parent: Option<i64>) -> Result<String> {
    let mut existing = db.pipeline_issue_spellings()?;
    if let Some(parent_id) = parent
        && let Some(parent_row) = db.get_dispatch(parent_id)?
    {
        existing.push(parent_row.issue_id);
    }
    thegn_core::pipeline_identity::admission_issue_id(issue, &existing).map_err(anyhow::Error::new)
}

#[allow(clippy::too_many_arguments)]
fn persist_stage_launch_intent(
    db: &Db,
    cfg: &Config,
    row_id: i64,
    worktree: &str,
    agent_name: &str,
    stage_name: &str,
    issuer: &str,
    reserved_launch_id: Option<&str>,
) -> Result<thegn_core::db::StageLaunchIntent> {
    let config_digest =
        thegn_core::pipeline_launch_digest::stage_launch_digest(cfg, agent_name, stage_name)
            .map_err(anyhow::Error::msg)?;
    let launch_id = match reserved_launch_id {
        Some(launch_id) => launch_id.to_string(),
        None => crate::daemon::stage_launch::mint_launch_id()
            .ok_or_else(|| anyhow::anyhow!("no entropy for a stage launch id"))?,
    };
    let run = db
        .dispatch_run_ref(row_id)?
        .ok_or_else(|| anyhow::anyhow!("dispatch {row_id} disappeared before launch"))?;
    db.claim_stage_launch_intent(
        &thegn_core::db::StageLaunchIntent {
            dispatch_id: row_id,
            launch_id,
            run_gen: run.run_gen,
            worktree_path: worktree.to_string(),
            stage: stage_name.to_string(),
            config_digest,
            issuer: issuer.to_string(),
        },
        agent_name,
    )
}

fn stage_launch_issuer(
    automation_origin: Option<&thegn_svc::control::AutomationOrigin>,
    proof: LeadProof<'_>,
) -> Result<String> {
    let authority = if let Some(origin) = automation_origin {
        serde_json::to_string(&(
            "automation",
            &origin.root_event_id,
            &origin.rule_id,
            &origin.run_id,
        ))?
    } else {
        match proof {
            LeadProof::Fenced {
                name,
                owner,
                generation,
            } => serde_json::to_string(&("lead-fenced", name, owner, generation))?,
            LeadProof::Lease { name, owner } => {
                serde_json::to_string(&("lead-lease", name, owner))?
            }
            LeadProof::Admin { why } => serde_json::to_string(&("admin", why))?,
            LeadProof::Unbound => "interactive".to_string(),
        }
    };
    Ok(authority)
}

fn stage_dispatch_env(
    cfg: &Config,
    agent_name: &str,
    stage_name: &str,
    row_id: i64,
    run_gen: i64,
    launch_id: &str,
    config_digest: &str,
) -> Result<Vec<(String, String)>> {
    let current_digest =
        thegn_core::pipeline_launch_digest::stage_launch_digest(cfg, agent_name, stage_name)
            .map_err(anyhow::Error::msg)?;
    if current_digest != config_digest {
        anyhow::bail!("stage launch config changed after its intent was persisted");
    }
    Ok(vec![
        (
            thegn_core::issue::DISPATCH_ROW_ENV.into(),
            row_id.to_string(),
        ),
        (
            crate::daemon::stage_launch::STAGE_LAUNCH_ENV.into(),
            launch_id.to_string(),
        ),
        (
            crate::daemon::stage_launch::STAGE_RUN_GEN_ENV.into(),
            run_gen.to_string(),
        ),
        (
            thegn_core::pipeline_launch_digest::STAGE_CONFIG_DIGEST_ENV.into(),
            config_digest.to_string(),
        ),
    ])
}

/// The `--stage` dispatch: the Lead's hand-rolled loop, performed in one call
/// (design §3 item 3). The order of operations is deliberate — the roster row
/// goes in **before** the session opens (D5: a crash between the two leaves a
/// visible `queued` row, re-drivable, instead of a live agent nobody has a
/// record of), and everything after the insert leaves the row `failed`, never
/// stuck `queued`, on the way out.
///
/// The stage's `model` / `env` / `permissions` are NOT applied here: the
/// dispatch carries the stage name through `AgentLaunch.stage`, so the daemon
/// resolves the effective agent exactly as a TUI launch does (`command_for`
/// layers the stage over the entry and appends the effective allow-list as the
/// harness's command-scoped grant). The dispatch only ADMITS the policy
/// ([`policy_admission`]) before the roster row is claimed, so an
/// unattestable grant is a pre-launch hold, never a failed task.
///
/// The work itself is [`open_stage_dispatch`] (shared with the automation
/// `pipeline.start` action, THE-2193); this wrapper owns only the output: the
/// `--json` refusal payload and the success lines.
async fn open_stage(cfg: &Config, client: &ControlClient, d: StageDispatch<'_>) -> Result<()> {
    let json = d.json;
    let request = StageOpenRequest {
        stage: d.stage,
        issue: d.issue,
        worktree: d.worktree,
        agent: d.agent,
        automation_origin: None,
        parent: d.parent,
        parent_artifact: d.parent_artifact,
        chunk: d.chunk,
        lease: d.lease,
        owner: d.owner,
        lease_gen: d.lease_gen,
        bind: d.bind,
        adopt: d.adopt,
        launch_id: None,
        task: None,
    };
    let opened = match open_stage_dispatch(cfg, client, request).await {
        Ok(opened) => opened,
        Err(error) => return Err(stage_refusal_output(error, json)?),
    };
    // 13. Print.
    if json {
        super::emit_json(&serde_json::json!({
            "row": opened.row_id,
            "session": opened.session,
            "stage": opened.stage,
            "artifact": opened.artifact,
            "issue": opened.issue,
            "worktree": opened.worktree,
            "branch": opened.branch,
        }))?;
    } else {
        outln!(
            "dispatch {} → session {} (stage {})",
            opened.row_id,
            display_cell(&opened.session),
            display_cell(&opened.stage)
        );
        outln!(
            "artifact {} (branch {})",
            display_cell(&opened.artifact),
            display_cell(&opened.branch)
        );
    }
    Ok(())
}

/// The inputs of one stage dispatch ([`open_stage_dispatch`]). `session open
/// --stage --issue` fills every field; the automation `pipeline.start` action
/// uses [`StageOpenRequest::fresh`] (no parent, no lease, no chunk) plus an
/// `automation_origin`.
pub(crate) struct StageOpenRequest<'a> {
    pub stage: &'a str,
    pub issue: &'a str,
    pub worktree: &'a str,
    /// Explicit agent, overriding the stage's configured one.
    pub agent: Option<&'a str>,
    /// Set on the launch's `OpenSpec` so the session carries its automation
    /// ancestry (loop suppression, audit).
    pub automation_origin: Option<thegn_svc::control::AutomationOrigin>,
    pub parent: Option<i64>,
    pub parent_artifact: Option<&'a str>,
    pub chunk: Option<&'a str>,
    pub lease: Option<&'a str>,
    pub owner: Option<&'a str>,
    pub lease_gen: Option<i64>,
    pub bind: bool,
    pub adopt: bool,
    /// A registry slot reserved before the executor inserts its child row.
    pub launch_id: Option<&'a str>,
    /// Extra text for this launch, added after the rendered stage prompt. It
    /// is not recorded, so a relaunch of the row renders without it.
    pub task: Option<&'a str>,
}

impl<'a> StageOpenRequest<'a> {
    /// A first-stage dispatch with no parent, chunk, lease, explicit agent,
    /// bind or adopt: the shape an automation starts a pipeline with.
    pub(crate) fn fresh(stage: &'a str, issue: &'a str, worktree: &'a str) -> Self {
        Self {
            stage,
            issue,
            worktree,
            agent: None,
            automation_origin: None,
            parent: None,
            parent_artifact: None,
            chunk: None,
            lease: None,
            owner: None,
            lease_gen: None,
            bind: false,
            adopt: false,
            launch_id: None,
            task: None,
        }
    }
}

/// What a successful stage dispatch opened. `row_id` + `session` are the
/// identity; the rest is what `session open --json` prints.
#[derive(Debug, Clone)]
pub(crate) struct StageOpened {
    pub row_id: i64,
    pub session: String,
    pub stage: String,
    pub artifact: String,
    pub issue: String,
    pub worktree: String,
    pub branch: String,
}

/// An admission refusal from [`open_stage_dispatch`]: no session was opened
/// and the claim left no row. `payload` is exactly the object `session open
/// --json` prints for it; `retryable` maps to [`crate::cmd::Retryable`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StageRefused {
    pub payload: serde_json::Value,
    pub message: String,
    pub retryable: bool,
}

impl std::fmt::Display for StageRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for StageRefused {}

impl StageRefused {
    /// The roster claim refused (duplicate / budget / lease).
    fn claim(reason: &str) -> Self {
        Self {
            payload: serde_json::json!({
                "granted": false,
                "reason": reason,
            }),
            message: format!(
                "stage dispatch refused: {reason}\n(override with `thegn dispatch claim … \
                 --allow-duplicate <reason>` if this really is separate work)"
            ),
            retryable: true,
        }
    }

    /// The chunk scope gate refused.
    fn scope(reason: String) -> Self {
        Self {
            payload: serde_json::json!({"granted": false, "reason": reason, "retryable": false}),
            message: reason,
            retryable: false,
        }
    }

    /// The scope snapshot moved under admission.
    fn snapshot(row: i64, path: &str) -> Self {
        let message = format!("scope snapshot changed at row {row} ({path}); retry admission");
        Self {
            payload: serde_json::json!({"granted": false, "reason": message.clone(), "retryable": true}),
            message,
            retryable: true,
        }
    }

    /// The CLI error this refusal surfaces as.
    fn into_cli_error(self) -> anyhow::Error {
        if self.retryable {
            anyhow::Error::new(crate::cmd::Retryable(anyhow::anyhow!(self.message)))
        } else {
            anyhow::anyhow!(self.message)
        }
    }
}

/// `open_stage`'s error mapping: an admission refusal prints its `--json`
/// payload (with `json`) and becomes the CLI error it always was; any other
/// error passes through untouched.
fn stage_refusal_output(error: anyhow::Error, json: bool) -> Result<anyhow::Error> {
    let refused = match error.downcast::<StageRefused>() {
        Ok(refused) => refused,
        Err(other) => return Ok(other),
    };
    if json {
        super::emit_json(&refused.payload)?;
    }
    Ok(refused.into_cli_error())
}

/// The stage dispatch itself — claim, artifact, render, open, publish, with
/// every failure after the claim closing the row `failed`. Prints nothing:
/// an admission refusal is returned as a [`StageRefused`] error so each caller
/// owns its output.
pub(crate) async fn open_stage_dispatch(
    cfg: &Config,
    client: &ControlClient,
    d: StageOpenRequest<'_>,
) -> Result<StageOpened> {
    use thegn_svc::control::{AgentLaunch, OpenSpec};

    // 1. The stage lookup (also done in `open_preflight`, before `connect`).
    let stage = stage_or_bail(cfg, d.stage)?;
    // 2. Canonical local worktree root — the agent launches here.
    let (issue, wt) = super::dispatch::dispatch_identity(d.issue, d.worktree)?;
    let db = Db::open()?;
    let issue = admitted_stage_issue_id(&db, &issue, d.parent)?;
    // 3. Branch from live Git HEAD. Empty is acceptable for detached,
    //    unborn, or unavailable HEAD.
    let branch = resolve_branch(&wt);
    // 4. Issue facts. The tracker is always consulted here (`want_snapshot`):
    //    the fetched issue is also snapshotted to
    //    `.thegn/maintenance/issue.json` before launch. `{issue_number}` is
    //    local (the id with its provider prefix stripped); a failed lookup
    //    propagates only when the stage prompt reads issue fields (a silently
    //    empty body is how a worker implements nothing); otherwise the
    //    snapshot records `"fetched": false` so no stale file survives.
    let (facts, snap) = gather_issue_facts(client, stage, &issue, Some(&wt), true).await?;
    let snap = snap.ok_or_else(|| anyhow::anyhow!("issue snapshot was not produced"))?;
    let prepared_snapshot = prepare_issue_snapshot(Path::new(&wt), &snap)?;
    // 5. Chunk scope is prepared before the DB lock by shared admission.
    // Session open deliberately has no scope override.
    // 6b. Insert the roster row BEFORE opening the session (D5).
    let agent_name = d
        .agent
        .map(str::to_string)
        .unwrap_or_else(|| stage.agent.clone());
    // 6a. Permission-policy admission, BEFORE the claim: a grant the harness
    //     cannot take command-scoped leaves no row and spawns nothing.
    policy_admission(cfg, &agent_name, &stage.name)?;
    // Route the insert through the atomic claim rather than a bare append.
    // This is the path a Lead actually dispatches on, so it is the one that
    // must not race: `dispatch list` -> judgment -> insert is a
    // read-modify-write two monitors (or one monitor and its own restart) can
    // interleave, and counting live sessions instead of rows is what let 33
    // issues run against a budget of 9 on 2026-08-29.
    //
    // A closed row frees its slot, so re-dispatching a stage after reconciling
    // the previous attempt is unaffected — only rows still occupying a slot
    // refuse. The deliberate-duplicate escape hatch lives on `dispatch claim
    // --allow-duplicate <reason>`, which records the justification.
    let proof = match (d.lease, d.owner, d.lease_gen) {
        (Some(name), Some(owner), Some(generation)) => LeadProof::Fenced {
            name,
            owner,
            generation,
        },
        (Some(name), Some(owner), None) => LeadProof::Lease { name, owner },
        _ => LeadProof::Unbound,
    };
    let outcome = super::dispatch::claim_admitted_with_refresh_led(
        &db,
        NewDispatch {
            issue_id: &issue,
            worktree_path: &wt,
            agent_name: &agent_name,
            stage: Some(&stage.name),
            parent_id: d.parent,
            session_id: None,
            artifact_path: None,
            chunk_path: d.chunk,
        },
        stage.concurrency,
        None,
        &wt,
        &issue,
        d.chunk,
        None,
        proof,
    )?;
    let row_id = match outcome {
        Ok(id) => id,
        Err(thegn_core::db::DispatchAdmissionDecision::Claim(decision)) => {
            let reason = decision.reason();
            return Err(anyhow::Error::new(StageRefused::claim(reason.as_str())));
        }
        Err(thegn_core::db::DispatchAdmissionDecision::ScopeRefused(reason)) => {
            return Err(anyhow::Error::new(StageRefused::scope(reason)));
        }
        Err(thegn_core::db::DispatchAdmissionDecision::RetryScopeSnapshot { row, path }) => {
            return Err(anyhow::Error::new(StageRefused::snapshot(row, &path)));
        }
    };
    // 7. Read the artifact identity admission stamped in the same transaction
    // as this row. Any missing identity closes the reservation.
    let handoff = (|| -> Result<(String, String, String)> {
        let row = db
            .get_dispatch(row_id)?
            .ok_or_else(|| anyhow::anyhow!("dispatch {row_id} disappeared after claim"))?;
        let artifact = row
            .artifact_path
            .ok_or_else(|| anyhow::anyhow!("stage artifact path was not stamped"))?;
        let parent_artifact = match d.parent {
            Some(parent_id) => db
                .get_dispatch(parent_id)?
                .ok_or_else(|| {
                    anyhow::anyhow!("parent dispatch {parent_id} disappeared after claim")
                })?
                .artifact_path
                .unwrap_or_default(),
            None => String::new(),
        };
        Ok((row.issue_id, artifact, parent_artifact))
    })();
    let (admitted_issue, artifact, parent_artifact) = match handoff {
        Ok(handoff) => handoff,
        Err(error) => {
            return match fail_reserved_row(&db, row_id, "stage artifact path was not stamped") {
                Ok(_) => Err(error),
                Err(close_error) => Err(error.context(format!(
                    "dispatch {row_id} failed; row reconciliation failed: {close_error:#}"
                ))),
            };
        }
    };
    // Admission recomputes the issue spelling under its write lock. If another
    // claimant inserted an alias while the snapshot was prepared, close the
    // reservation instead of persisting facts under the stale spelling.
    if admitted_issue != issue {
        tracing::warn!(
            row_id,
            prepared = %issue,
            admitted = %admitted_issue,
            "stage admission changed the issue spelling after snapshot preparation"
        );
        let closed =
            match fail_reserved_row(&db, row_id, "admission changed the prepared issue spelling") {
                Ok(_) => true,
                Err(close_error) => {
                    tracing::warn!(
                        row_id,
                        error = %format!("{close_error:#}"),
                        "stage reservation reconciliation failed after issue spelling change"
                    );
                    false
                }
            };
        return Err(stage_issue_spelling_refusal(row_id, closed));
    }
    // Publish the staged snapshot only now that the row is admitted; a
    // refused claim leaves the active worker's snapshot untouched.
    if let Err(error) = prepared_snapshot.persist() {
        return Err(handle_issue_snapshot_publication_failure(
            &db, row_id, &error,
        ));
    }
    // 8–11. Render, refuse an empty prompt, open. Any failure from here on
    //    must leave the row `failed`: a row stuck `queued` reads as "not yet
    //    driven", and the Lead would re-drive it forever.
    let parent_artifact = d
        .parent_artifact
        .map(str::to_string)
        .unwrap_or(parent_artifact);
    let opened = async {
        // Keep the daemon's configured-agent refusal and the row-closing
        // behavior for an unknown override. This is deliberately after claim:
        // resolution failures belong to the named failed roster row.
        crate::daemon::agent_open::ensure_configured_agent(cfg, &agent_name)?;
        let issuer = stage_launch_issuer(d.automation_origin.as_ref(), proof)?;
        let intent = persist_stage_launch_intent(
            &db,
            cfg,
            row_id,
            &wt,
            &agent_name,
            &stage.name,
            &issuer,
            d.launch_id,
        )?;
        let env = stage_dispatch_env(
            cfg,
            &agent_name,
            &stage.name,
            row_id,
            intent.run_gen,
            &intent.launch_id,
            &intent.config_digest,
        )?;
        let vars = stage_task_vars(
            &facts,
            &branch,
            &wt,
            &stage.name,
            &artifact,
            &parent_artifact,
            row_id,
        );
        let prompt =
            crate::stage_prompt::render_stage_with_task(&stage.name, &stage.prompt, &vars, d.task)
                .map_err(|error| stage_prompt_refusal(row_id, &stage.name, &error))?;
        let spec = OpenSpec {
            automation_origin: d.automation_origin.clone(),
            program: None,
            parent_session: None,
            remote_composed: false,
            argv: Vec::new(),
            cwd: None,
            env,
            rows: 24,
            cols: 80,
            worktree: Some(wt.clone()),
            agent: Some(AgentLaunch {
                agent: agent_name,
                backend: None,
                prompt,
                // A stage dispatch is always headless — an interactive
                // worker is a pane that sits there forever.
                headless: Some(true),
                bind_worktree: d.bind,
                resume: None,
                // A stage dispatch opens a fresh session, never a continue.
                continue_last: false,
                // The stage name rides along: the daemon layers the stage's
                // `model`/`env`/`permissions` over the resolved agent and
                // seeds the effective allow-list (THE-83's launch path).
                stage: Some(stage.name.clone()),
                permissions: Vec::new(),
                widen_permissions: false,
                fork: false,
                native_session_id: None,
            }),
            adopt: d.adopt,
            already_capped: false,
            pane_request_id: None,
            secret_env_file_path: None,
        };
        let info = crate::daemon::stage_launch::open_with_reconcile(|| client.open(&spec)).await?;
        confirm_opened(client, &info.id).await?;
        anyhow::Ok(info)
    }
    .await;
    match opened {
        Ok(info) => {
            // 12. Publish session + artifact + `running` in one DB write. If
            // that fails after the daemon opened the process, compensate by
            // killing the process and closing the visible row as failed.
            publish_opened_dispatch(&db, client, row_id, &info.id, &artifact).await?;
            // 13. The caller prints.
            Ok(StageOpened {
                row_id,
                session: info.id,
                stage: stage.name.clone(),
                artifact,
                issue,
                worktree: wt,
                branch,
            })
        }
        Err(e) => Err(reconcile_failed_stage_open(&db, client, row_id, e).await),
    }
}

/// The safe refusal for a stage prompt that could not be rendered (for example
/// a template that renders empty). Names the dispatch row and a validated stage
/// name, and uses only a bounded typed reason: raw template diagnostics (which
/// can contain an arbitrary placeholder name) stay in the log, never in the
/// public refusal or the row-closing note.
fn stage_prompt_refusal(
    row_id: i64,
    stage: &str,
    error: &crate::stage_prompt::StagePromptError,
) -> anyhow::Error {
    tracing::warn!(row_id, stage = %stage, error = %error, "stage prompt could not be rendered");
    let stage_label = if thegn_core::config_pipeline::stage_name_problem(stage).is_none() {
        format!(" {stage}")
    } else {
        String::new()
    };
    crate::public_refusal(format!(
        "dispatch {row_id} stage{stage_label} prompt could not be rendered: {}",
        error.public_reason()
    ))
}

/// Handle a late issue-snapshot publication failure after the reservation was
/// admitted: close that reservation and return a bounded public refusal naming
/// it, while the filesystem error stays in diagnostics.
fn handle_issue_snapshot_publication_failure(
    db: &Db,
    row_id: i64,
    error: &anyhow::Error,
) -> anyhow::Error {
    tracing::warn!(
        row_id,
        error = %format!("{error:#}"),
        "issue snapshot could not be published after admission"
    );
    let closed = match fail_reserved_row(db, row_id, "issue snapshot could not be published") {
        Ok(_) => true,
        Err(close_error) => {
            tracing::warn!(
                row_id,
                error = %format!("{close_error:#}"),
                "stage reservation reconciliation failed after snapshot publication failure"
            );
            false
        }
    };
    let reservation = if closed {
        "the reservation was closed failed"
    } else {
        "the reservation could not be closed; inspect the row status"
    };
    crate::public_refusal(format!(
        "dispatch {row_id} issue snapshot could not be published after admission; {reservation}"
    ))
}

fn stage_issue_spelling_refusal(row_id: i64, closed: bool) -> anyhow::Error {
    let reservation = if closed {
        "the reservation was closed failed"
    } else {
        "the reservation could not be closed; inspect the row status"
    };
    crate::public_refusal(format!(
        "dispatch {row_id} admission changed the issue spelling after the snapshot was prepared; \
         {reservation}; retry the dispatch"
    ))
}

/// Close the reserved row of a stage dispatch whose open failed, tear down any
/// session the daemon bound to it, and build the caller's error. If teardown
/// cannot be confirmed, the public refusal reports that its state may be
/// unknown (THE-3309).
async fn reconcile_failed_stage_open(
    db: &Db,
    client: &ControlClient,
    row_id: i64,
    e: anyhow::Error,
) -> anyhow::Error {
    let session = match fail_reserved_row(db, row_id, &format!("open failed: {e}")) {
        Ok(session) => session,
        Err(error) => {
            return e.context(format!(
                "dispatch {row_id} failed; row reconciliation failed: {error:#}"
            ));
        }
    };
    let Some(session) = session else {
        return match e.downcast::<crate::PublicRefusal>() {
            Ok(refusal) => anyhow::Error::new(refusal),
            Err(_) => stage_open_public_refusal(row_id),
        };
    };
    match client.kill(&session).await {
        Ok(()) => stage_open_public_refusal(row_id),
        Err(_) => {
            tracing::warn!(
                row_id,
                session = %session,
                "stage dispatch open failed and teardown of its bound session failed; \
                 the worker may still be running under a failed row"
            );
            stage_open_teardown_failed_refusal(row_id, &session)
        }
    }
}

/// Close an ambiguous reservation before looking for a daemon-side session.
/// A bind that won before this CAS is visible in the reread; a bind arriving
/// after it will be rejected by the daemon. A concurrent verdict wins intact.
fn fail_reserved_row(db: &Db, row_id: i64, note: &str) -> Result<Option<String>> {
    let mut changed = false;
    for expected in [AgentDispatchStatus::Queued, AgentDispatchStatus::Spawning] {
        if db.compare_and_set_dispatch_status(
            row_id,
            expected,
            AgentDispatchStatus::Failed,
            Some(note),
        )? {
            changed = true;
            break;
        }
    }
    if !changed {
        return Ok(None);
    }
    Ok(db.get_dispatch(row_id)?.and_then(|row| row.session_id))
}

/// Fail a finisher reservation whose prompt could not be rendered. Keep a
/// concurrent verdict intact and record why this reservation was closed.
fn close_unrendered_finisher(db: &Db, row_id: i64) -> Result<()> {
    fail_reserved_row(db, row_id, "finisher prompt render failed").map(|_| ())
}

/// Publish an already-opened daemon session on its roster row. The daemon and
/// SQLite cannot share one transaction, so every missing/stale/error outcome is
/// compensated immediately by killing the new session. A concurrent roster
/// verdict is preserved; an otherwise-owned queued/spawning row is failed
/// best-effort. Cleanup failures are included in the returned error.
async fn publish_opened_dispatch(
    db: &Db,
    client: &ControlClient,
    row_id: i64,
    session_id: &str,
    artifact: &str,
) -> Result<()> {
    let (publish_detail, reconcile_owned_row) =
        match db.publish_dispatch_run(row_id, session_id, artifact) {
            Ok(DispatchRunPublishOutcome::Published) => return Ok(()),
            Ok(DispatchRunPublishOutcome::Missing) => {
                ("the reserved roster row disappeared".to_string(), false)
            }
            Ok(DispatchRunPublishOutcome::StateChanged { status }) => (
                format!(
                    "the roster row moved to {} while the session was opening",
                    status.as_str()
                ),
                false,
            ),
            Err(error) => (format!("the roster publication failed: {error:#}"), true),
        };
    let kill = client.kill(session_id).await;
    let row_detail = if reconcile_owned_row {
        let note = if kill.is_ok() {
            "session opened but its roster identity could not be published; launch was torn down"
        } else {
            "session opened but its roster identity could not be published; launch teardown failed"
        };
        let mut result: Result<bool> = Ok(false);
        for expected in [AgentDispatchStatus::Queued, AgentDispatchStatus::Spawning] {
            match db.compare_and_set_dispatch_status(
                row_id,
                expected,
                AgentDispatchStatus::Failed,
                Some(note),
            ) {
                Ok(true) => {
                    result = Ok(true);
                    break;
                }
                Ok(false) => {}
                Err(error) => {
                    result = Err(error);
                    break;
                }
            }
        }
        match result {
            Ok(true) => "reserved row marked failed".to_string(),
            Ok(false) => "reserved row changed concurrently and was preserved".to_string(),
            Err(error) => format!("row reconciliation failed: {error:#}"),
        }
    } else {
        "newer roster state preserved".to_string()
    };
    let kill_detail = match kill {
        Ok(()) => "session teardown succeeded".to_string(),
        Err(error) => format!("session teardown failed: {error:#}"),
    };
    anyhow::bail!(
        "dispatch {row_id} opened session {session_id} but could not publish its roster identity: \
         {publish_detail}; {kill_detail}; {row_detail}"
    )
}

/// The row checks `--resume-work` answers offline, before any daemon contact
/// (the smoke suite checks them daemon-free): the row must exist — same
/// wording `dispatch set-status` uses — and must be a pipeline row, because a
/// plain dispatch has no stage to re-render, so there is nothing to resume.
/// Pure over the fetched row so the wording is testable without a client;
/// returns the stage name to resume.
fn resume_row_checks(row_id: i64, row: Option<&thegn_core::issue::AgentDispatch>) -> Result<&str> {
    let row = row.ok_or_else(|| missing_dispatch_error(row_id))?;
    // A finished or retired verdict is not a resume point: the Lead already
    // closed the stage (done/merged/landed) or retired it (superseded, keep,
    // abandoned), and
    // re-driving it would spawn a second worker over closed work. `failed` —
    // the resume feature's whole point — and eligible parked/exited states
    // stay resumable after their source row is reconciled deliberately.
    if matches!(
        row.status,
        AgentDispatchStatus::Done
            | AgentDispatchStatus::Merged
            | AgentDispatchStatus::Landed
            | AgentDispatchStatus::Superseded
            | AgentDispatchStatus::Abandoned
            | AgentDispatchStatus::Keep
    ) {
        anyhow::bail!(
            "dispatch {row_id} is {} — a finished or retired verdict is not a resume \
             point; --resume-work re-drives a failed or parked row",
            row.status.as_str()
        );
    }
    if matches!(
        row.status,
        AgentDispatchStatus::Spawning | AgentDispatchStatus::Running
    ) && row.exit_code.is_none()
        && row.exited_at_ms.is_none()
    {
        anyhow::bail!(
            "dispatch {row_id} is {} with no exit stamp — its worker may still be live; wait for \
             its exit or close it deliberately before --resume-work",
            row.status.as_str()
        );
    }
    if row.status == AgentDispatchStatus::Unknown {
        anyhow::bail!(
            "dispatch {row_id} has an unknown status — reconcile the roster row before --resume-work"
        );
    }
    row.stage
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "dispatch {row_id} is not a pipeline row (no stage) — \
                 --resume-work resumes a --stage dispatch"
            )
        })
}

/// `--resume-work`'s offline refusals, run in the same pre-`connect` slot as
/// [`open_preflight`]: row lookup, pipeline-row check, stage existence. A
/// caller mistake here is answerable from the local roster and config alone —
/// never a daemon error.
fn resume_preflight(cfg: &Config, db: &Db, row_id: i64) -> Result<()> {
    let row = db.get_dispatch(row_id)?;
    let stage_name = resume_row_checks(row_id, row.as_ref())
        .map_err(|error| crate::public_refusal(error.to_string()))?;
    stage_or_bail(cfg, stage_name)?;
    Ok(())
}

/// Reconcile one eligible source row and atomically admit its finisher. Kept
/// separate from the daemon open so capacity/de-dup behavior is testable with
/// an in-memory roster and no process.
fn claim_resume_dispatch(
    db: &Db,
    row: &thegn_core::issue::AgentDispatch,
    stage: &thegn_core::config_pipeline::PipelineStage,
    worktree: &str,
    agent_name: &str,
    json: bool,
    proof: LeadProof<'_>,
) -> Result<i64> {
    let claim = match db.claim_resume_dispatch_led(
        row.id,
        row.status,
        NewDispatch {
            issue_id: &row.issue_id,
            worktree_path: worktree,
            agent_name,
            stage: row.stage.as_deref(),
            parent_id: Some(row.id),
            session_id: None,
            artifact_path: None,
            chunk_path: row.chunk_path.as_deref(),
        },
        stage.concurrency,
        proof,
    ) {
        Ok(claim) => claim,
        Err(error) => {
            // Only the typed lost-verdict race is retryable. Other DB errors
            // retain the normal fatal exit code rather than being mistaken for
            // contention.
            if resume_claim_is_conflict(&error) {
                if json {
                    super::emit_json(&resume_conflict_payload())?;
                }
                return Err(anyhow::Error::new(crate::cmd::Retryable(error)));
            }
            return Err(error);
        }
    };
    match claim {
        Ok(id) => Ok(id),
        Err(decision) => {
            let reason = decision.reason();
            if json {
                super::emit_json(&serde_json::json!({
                    "granted": false,
                    "reason": reason.as_str(),
                }))?;
            }
            Err(anyhow::Error::new(crate::cmd::Retryable(anyhow::anyhow!(
                "resume dispatch refused; row {} was left unchanged: {reason}",
                row.id
            ))))
        }
    }
}

fn resume_claim_is_conflict(error: &anyhow::Error) -> bool {
    error.downcast_ref::<ResumeDispatchConflict>().is_some()
}

fn resume_conflict_payload() -> serde_json::Value {
    serde_json::json!({
        "granted": false,
        "reason": "source_changed",
    })
}

/// All inputs needed to render a resume worker's final prompt. Keeping the
/// binding assembly here makes the identity invariant testable: `{artifact}`
/// and `{row}` always name the new finisher row, while the source
/// attempt's artifact is recovery context and the new row's parent artifact.
struct ResumePromptInput<'a> {
    stage: &'a thegn_core::config_pipeline::PipelineStage,
    facts: &'a IssueFacts,
    branch: &'a str,
    worktree: &'a str,
    target_artifact: &'a str,
    source_artifact: &'a str,
    row_id: i64,
    source_artifact_exists: bool,
    source_artifact_tracked: bool,
    source_row_id: i64,
    source_exit_code: Option<i64>,
    git_status: &'a str,
    diff_stat: &'a str,
}

fn render_resume_prompt(input: &ResumePromptInput<'_>) -> Result<String> {
    let vars = stage_task_vars(
        input.facts,
        input.branch,
        input.worktree,
        &input.stage.name,
        input.target_artifact,
        input.source_artifact,
        input.row_id,
    );
    let stage_prompt =
        crate::stage_prompt::render_stage(&input.stage.name, &input.stage.prompt, &vars)?;
    Ok(pipeline_resume::finisher_prompt(
        &pipeline_resume::FinisherInput {
            stage_name: &input.stage.name,
            row_id: input.source_row_id,
            exit_code: input.source_exit_code,
            stage_prompt: &stage_prompt,
            artifact: input.source_artifact,
            target_artifact: input.target_artifact,
            artifact_exists: input.source_artifact_exists,
            artifact_tracked: input.source_artifact_tracked,
            git_status: input.git_status,
            diff_stat: input.diff_stat,
        },
    ))
}

fn git_text(worktree: &Path, args: &[&str]) -> Result<String> {
    GitLoc::Local(worktree.to_path_buf())
        .git_text(args)
        .map_err(|error| anyhow::anyhow!("git {}: {error}", args.join(" ")))
}

/// The `--resume-work` composition (THE-86): turn an eligible failed, parked,
/// queued, or positively exited pipeline row into a fresh finisher dispatch.
/// An unstamped `spawning`/`running` row is refused because its worker may
/// still be live. An exit-0 row with no committed artifact remains eligible:
/// that is precisely the "session exit ≠ done" failure the done gate catches.
/// A row the Lead already closed (`done` / `merged` / `abandoned`) is refused
/// because a finished or retired verdict is not a resume point
/// (`resume_row_checks`).
///
/// The row is the record: its stage, issue, worktree and agent are reused
/// verbatim (which harness a retry should run on is config's business, or a
/// later chunk's flag — the roster already says who ran the stage). Order of
/// operations mirrors [`open_stage`] (D5): the roster row goes in BEFORE the
/// session opens, and every failure after the insert leaves the new row
/// `failed`, never stuck `queued`.
async fn resume_work(
    cfg: &Config,
    client: &ControlClient,
    row_id: i64,
    bind: bool,
    adopt: bool,
    json: bool,
    proof: LeadProof<'_>,
) -> Result<()> {
    use thegn_svc::control::{AgentLaunch, OpenSpec};
    let db = Db::open()?;
    // 1. The row. The offline `resume_preflight` has already refused a miss
    //    without a daemon; re-read here so the whole composition works from
    //    one consistent snapshot.
    let fetched = db.get_dispatch(row_id)?;
    let row = fetched.ok_or_else(|| missing_dispatch_error(row_id))?;
    let stage_name = resume_row_checks(row_id, Some(&row))?.to_string();
    let stage = stage_or_bail(cfg, &stage_name)?;
    // 2. The row's agent is the record (clap conflicts an explicit --agent
    //    with --resume-work).
    let agent_name = row.agent_name.clone();
    // 3. Worktree + branch, resolved exactly as a fresh dispatch resolves
    //    them.
    let wt = crate::cmd::resolve_worktree(Some(row.worktree_path.clone()))
        .to_string_lossy()
        .into_owned();
    let branch = resolve_branch(&wt);
    // 4. Gather facts from the source attempt before claiming the finisher.
    let (facts, _) = gather_issue_facts(client, stage, &row.issue_id, Some(&wt), false).await?;
    // 5. Finisher facts: source artifact state and bounded-at-render git facts.
    let source_vf = crate::cmd::dispatch::verify_facts(&row);
    let git_status = git_text(Path::new(&wt), &["status", "--porcelain"])
        .context("reading git status for resume")?;
    let diff_stat =
        git_text(Path::new(&wt), &["diff", "--stat"]).context("reading git diff for resume")?;
    // 6. Reconcile the source before competing for a fresh slot. Failed rows
    //    are already terminal/free; queued, parked, and positively exited rows
    //    are deliberately closed as superseded. A compare-and-set preserves a
    //    newer supervisor verdict that lands between preflight and this point.
    // The finisher is a new dispatch, so it must use the same atomic admission
    // policy as `session open --stage`: capacity and equivalent active work are
    // checked inside BEGIN IMMEDIATE with the insert. If another monitor takes
    // the freed slot first, this attempt is safely refused rather than
    // oversubscribing the stage.
    policy_admission(cfg, &agent_name, &stage.name)?;
    let new_row = claim_resume_dispatch(&db, &row, stage, &wt, &agent_name, json, proof)?;
    let artifact = match db.get_dispatch(new_row).and_then(|row| {
        row.and_then(|dispatch| dispatch.artifact_path)
            .ok_or_else(|| anyhow::anyhow!("stage artifact path was not stamped"))
    }) {
        Ok(artifact) => artifact,
        Err(error) => {
            return match close_unrendered_finisher(&db, new_row) {
                Ok(()) => Err(error),
                Err(close_error) => Err(error.context(format!(
                    "finisher dispatch {new_row} could not be closed: {close_error:#}"
                ))),
            };
        }
    };
    // 6b. Only now is the finisher's row-derived identity known. Render its
    // stage prompt with the NEW row id/artifact and the source artifact as its
    // parent handoff. If rendering fails, close the reservation rather than
    // leaving a queued row which a monitor would try forever.
    let prompt = match render_resume_prompt(&ResumePromptInput {
        stage,
        facts: &facts,
        branch: &branch,
        worktree: &wt,
        target_artifact: &artifact,
        source_artifact: source_vf.artifact.as_deref().unwrap_or(""),
        row_id: new_row,
        source_artifact_exists: source_vf.exists,
        source_artifact_tracked: source_vf.tracked,
        source_row_id: row.id,
        source_exit_code: row.exit_code,
        git_status: &git_status,
        diff_stat: &diff_stat,
    }) {
        Ok(prompt) => prompt,
        Err(error) => {
            if let Err(close_error) = close_unrendered_finisher(&db, new_row) {
                tracing::warn!(
                    target: "thegn::dispatch",
                    row = new_row,
                    %close_error,
                    "failed to close finisher reservation after prompt render failure"
                );
            }
            return Err(error).with_context(|| format!("dispatch {new_row} failed"));
        }
    };
    // 7. Open — the same headless, stage-layered launch a fresh dispatch
    //    builds, seeded with the finisher prompt instead of the bare task.
    let opened = async {
        let issuer = stage_launch_issuer(None, proof)?;
        let intent = persist_stage_launch_intent(
            &db,
            cfg,
            new_row,
            &wt,
            &agent_name,
            &stage.name,
            &issuer,
            None,
        )?;
        let env = stage_dispatch_env(
            cfg,
            &agent_name,
            &stage.name,
            new_row,
            intent.run_gen,
            &intent.launch_id,
            &intent.config_digest,
        )?;
        let spec = OpenSpec {
            automation_origin: None,
            program: None,
            parent_session: None,
            remote_composed: false,
            argv: Vec::new(),
            cwd: None,
            env,
            rows: 24,
            cols: 80,
            worktree: Some(wt.clone()),
            agent: Some(AgentLaunch {
                agent: agent_name,
                backend: None,
                prompt,
                // A resume is always headless — an interactive worker is a
                // pane that sits there forever, same as a fresh dispatch.
                headless: Some(true),
                bind_worktree: bind,
                resume: None,
                // A resume opens a NEW session seeded with the finisher
                // prompt — the harness-native `--continue` form is the
                // daemon retry path's mechanism, not this one.
                continue_last: false,
                // The stage name rides along: the daemon layers the stage's
                // `model`/`env`/`permissions` over the resolved agent exactly
                // as for a fresh dispatch.
                stage: Some(stage.name.clone()),
                permissions: Vec::new(),
                widen_permissions: false,
                fork: false,
                native_session_id: None,
            }),
            adopt,
            already_capped: false,
            pane_request_id: None,
            secret_env_file_path: None,
        };
        let info = crate::daemon::stage_launch::open_with_reconcile(|| client.open(&spec)).await?;
        confirm_opened(client, &info.id).await?;
        anyhow::Ok(info)
    }
    .await;
    match opened {
        Ok(info) => {
            publish_opened_dispatch(&db, client, new_row, &info.id, &artifact).await?;
            if json {
                super::emit_json(&serde_json::json!({
                    "row": new_row,
                    "session": info.id,
                    "stage": stage.name,
                    "artifact": artifact,
                    "issue": row.issue_id,
                    "worktree": wt,
                    "resumed_from": row_id,
                }))?;
            } else {
                outln!(
                    "dispatch {new_row} → session {} (stage {}, resume of {row_id})",
                    display_cell(&info.id),
                    display_cell(&stage.name)
                );
            }
            Ok(())
        }
        Err(e) => {
            let (reconciled, row_error) =
                match fail_reserved_row(&db, new_row, &format!("open failed: {e}")) {
                    Ok(session) => {
                        let teardown = match session {
                            Some(session) => match client.kill(&session).await {
                                Ok(()) => format!("; bound session {session} torn down"),
                                Err(kill) => format!(
                                    "; teardown of bound session {session} failed: {kill:#}"
                                ),
                            },
                            None => String::new(),
                        };
                        (teardown, None)
                    }
                    Err(error) => (String::new(), Some(error)),
                };
            match row_error {
                Some(error) => Err(e).with_context(|| {
                    format!("dispatch {new_row} failed; row reconciliation failed: {error:#}")
                }),
                None => Err(e).with_context(|| format!("dispatch {new_row} failed{reconciled}")),
            }
        }
    }
}

fn required_open_worktree(worktree: Option<&str>) -> Result<&str> {
    worktree.ok_or_else(missing_open_worktree_error)
}

pub(crate) fn missing_open_worktree_error() -> anyhow::Error {
    anyhow::Error::new(SessionRequestError::MissingOpenWorktree)
}

pub(crate) fn is_public_request_error(error: &anyhow::Error) -> bool {
    error.downcast_ref::<SessionRequestError>().is_some()
}

pub(crate) fn valid_control_request_id(id: &str) -> bool {
    let Some((timestamp, sequence)) = id.split_once('-') else {
        return false;
    };
    !timestamp.is_empty()
        && !sequence.is_empty()
        && id.len() <= 64
        && timestamp.bytes().all(|byte| byte.is_ascii_hexdigit())
        && sequence.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) fn configured_tool_refusal(
    error: &thegn_svc::control::client::ControlRequestError,
) -> Option<String> {
    if error.code() != Some(thegn_svc::control::ControlErrorCode::BadRequest) {
        return None;
    }
    let prefix = "invalid argument: `";
    let suffix = "` is configured as a tool; `--agent` accepts configured agents or provider ids";
    let name = error.message().strip_prefix(prefix)?.strip_suffix(suffix)?;
    if name.is_empty()
        || name.len() > 128
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return None;
    }
    Some(format!(
        "`{name}` is configured as a tool; `--agent` accepts configured agents or provider ids"
    ))
}

/// The fixed local-launch refusal, when that is exactly what the daemon sent.
pub(crate) fn no_local_backend_refusal(
    error: &thegn_svc::control::client::ControlRequestError,
) -> Option<String> {
    let refusal = crate::agent::NO_LOCAL_BACKEND_REFUSAL;
    (error.code() == Some(thegn_svc::control::ControlErrorCode::FailedPrecondition)
        && error.message().strip_prefix("failed precondition: ") == Some(refusal))
    .then(|| refusal.to_string())
}

pub(crate) fn stage_open_public_refusal(row_id: i64) -> anyhow::Error {
    crate::public_refusal(format!(
        "dispatch {row_id} session open did not complete; inspect the row status and daemon configuration"
    ))
}

/// The stage-open refusal when the bound session could not be torn down. The
/// session id is daemon-minted; it is named only when it is plainly
/// terminal-safe, otherwise the clause stays generic.
pub(crate) fn stage_open_teardown_failed_refusal(row_id: i64, session: &str) -> anyhow::Error {
    let who = match safe_daemon_session_name(session) {
        Some(session) => format!("bound session {session}"),
        None => "its bound session".to_string(),
    };
    crate::public_refusal(format!(
        "dispatch {row_id} session open did not complete and teardown failed for {who}; \
         it may still be running: inspect the row status and stop the session"
    ))
}

fn missing_dispatch_error(row_id: i64) -> anyhow::Error {
    anyhow::Error::new(SessionRequestError::MissingDispatch(row_id))
}

fn required_resolved_prompt(prompt: Option<String>) -> Result<String> {
    prompt.ok_or_else(|| anyhow::Error::new(SessionRequestError::PromptNotResolved))
}

fn resolve_open_agent(cfg: &Config, agent: Option<String>, stage: Option<&str>) -> Result<String> {
    match agent {
        Some(agent) => Ok(agent),
        None => {
            let name = stage
                .ok_or_else(|| anyhow::Error::new(SessionRequestError::MissingAgentAndStage))?;
            Ok(stage_or_bail(cfg, name)?.agent.clone())
        }
    }
}

fn session_info_object(
    value: &mut serde_json::Value,
) -> Result<&mut serde_json::Map<String, serde_json::Value>> {
    value
        .as_object_mut()
        .ok_or_else(|| anyhow::Error::new(SessionRequestError::SessionInfoNotObject))
}

#[derive(Debug, PartialEq, Eq)]
enum SessionRequestError {
    MissingOpenWorktree,
    PromptNotResolved,
    MissingAgentAndStage,
    SessionInfoNotObject,
    MissingDispatch(i64),
}

impl std::fmt::Display for SessionRequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingOpenWorktree => f.write_str("session open requires --worktree"),
            Self::PromptNotResolved => f.write_str("session open prompt was not resolved"),
            Self::MissingAgentAndStage => {
                f.write_str("session open requires --agent unless --stage is provided")
            }
            Self::SessionInfoNotObject => f.write_str("session info JSON must be an object"),
            Self::MissingDispatch(row_id) => write!(f, "no dispatch with id {row_id}"),
        }
    }
}

impl std::error::Error for SessionRequestError {}

/// Refuse an id the daemon does not list (live or tombstone).
pub(crate) async fn confirm_opened(client: &ControlClient, id: &str) -> Result<()> {
    if client.sessions().await?.iter().any(|info| info.id == id) {
        return Ok(());
    }
    anyhow::bail!(
        "the daemon returned session {} but does not list it; nothing to attach to (run `thegn session list`)",
        display_cell(id)
    )
}

#[derive(Debug, PartialEq, Eq)]
enum AttachEnd {
    Exited(Option<i32>),
    StillRunning,
    Gone,
}

/// Pure: what a frame stream that ended WITHOUT SessionExit means.
fn attach_end_verdict(listed: Option<&thegn_svc::control::SessionInfo>) -> AttachEnd {
    match listed {
        Some(info) if info.exited_at_ms.is_some() => AttachEnd::Exited(info.exit_code),
        Some(_) => AttachEnd::StillRunning,
        None => AttachEnd::Gone,
    }
}

/// Render an ANSI screen repaint to plain rows: feed it to a fresh emulator
/// of the session's geometry and copy the whole pane out, row by row.
pub(crate) fn snapshot_text(rows: u16, cols: u16, ansi: &[u8]) -> String {
    use crate::emulator::PaneEmulator;
    let mut emu = crate::emulator::AlacrittyEmulator::new(rows.max(1), cols.max(1), 0);
    emu.advance(ansi);
    crate::copymode::screen_rows(&emu)
}

fn session_target(flag: Option<String>, pos: Option<String>) -> Result<String> {
    match (flag, pos) {
        (Some(_), Some(_)) => anyhow::bail!("give only one session id (positional or --session)"),
        (Some(session), None) | (None, Some(session)) => Ok(session),
        (None, None) => anyhow::bail!("give a session id (positional or --session)"),
    }
}

#[cfg(test)]
mod attach_end_tests {
    use super::{AttachEnd, attach_end_verdict};
    use thegn_svc::control::SessionInfo;

    fn session(exited_at_ms: Option<i64>, exit_code: Option<i32>) -> SessionInfo {
        serde_json::from_value(serde_json::json!({
            "id": "session-1",
            "worktree": null,
            "program": "sh",
            "cwd": null,
            "rows": 24,
            "cols": 80,
            "created_at_ms": 1,
            "attached_clients": 0,
            "error_active": false,
            "lease_expires_at": null,
            "pid": null,
            "exited_at_ms": exited_at_ms,
            "exit_code": exit_code,
            "final_state": null,
            "recording": null,
            "forked_from": null,
            "last_output_unix_secs": null,
            "honoured": [],
        }))
        .expect("session wire shape")
    }

    #[test]
    fn attach_end_verdict_table() {
        let cases = [
            (None, AttachEnd::Gone),
            (Some(session(None, None)), AttachEnd::StillRunning),
            (Some(session(Some(2), Some(3))), AttachEnd::Exited(Some(3))),
            (Some(session(Some(2), None)), AttachEnd::Exited(None)),
        ];

        for (listed, expected) in cases {
            assert_eq!(attach_end_verdict(listed.as_ref()), expected);
        }
    }
}

#[cfg(test)]
mod session_target_tests {
    use super::{SessionAction, session_target};
    use clap::Parser;

    fn parse(args: &[&str]) -> Result<SessionAction, clap::Error> {
        crate::Cli::try_parse_from(args).map(|cli| match cli.command {
            Some(crate::Command::Session { action }) => action,
            _ => panic!("expected a session command"),
        })
    }

    #[test]
    fn session_target_accepts_flag_only() {
        assert_eq!(session_target(Some("abc".into()), None).unwrap(), "abc");
    }

    #[test]
    fn session_target_accepts_positional_only() {
        assert_eq!(session_target(None, Some("abc".into())).unwrap(), "abc");
    }

    #[test]
    fn session_target_rejects_neither_with_actionable_error() {
        let error = session_target(None, None).unwrap_err().to_string();
        assert!(error.contains("give a session id (positional or --session)"));
    }

    #[test]
    fn session_target_rejects_both() {
        assert!(session_target(Some("abc".into()), Some("def".into())).is_err());
    }

    #[test]
    fn snapshot_accepts_positional_session() {
        let action = parse(&["thegn", "session", "snapshot", "abc"]).unwrap();
        match action {
            SessionAction::Snapshot {
                session,
                session_pos,
                ..
            } => {
                assert_eq!(session, None);
                assert_eq!(session_pos.as_deref(), Some("abc"));
            }
            _ => panic!("expected snapshot"),
        }
    }

    #[test]
    fn snapshot_accepts_flag_session() {
        let action = parse(&["thegn", "session", "snapshot", "--session", "abc"]).unwrap();
        match action {
            SessionAction::Snapshot {
                session,
                session_pos,
                ..
            } => {
                assert_eq!(session.as_deref(), Some("abc"));
                assert_eq!(session_pos, None);
            }
            _ => panic!("expected snapshot"),
        }
    }

    #[test]
    fn wait_accepts_positional_session_before_until() {
        let action = parse(&["thegn", "session", "wait", "abc", "--until", "idle"]).unwrap();
        match action {
            SessionAction::Wait {
                session_pos, until, ..
            } => {
                assert_eq!(session_pos.as_deref(), Some("abc"));
                assert_eq!(until, "idle");
            }
            _ => panic!("expected wait"),
        }
    }

    #[test]
    fn wait_accepts_positional_session_after_options() {
        let action = parse(&[
            "thegn",
            "session",
            "wait",
            "--until",
            "idle",
            "--timeout",
            "42",
            "abc",
        ])
        .unwrap();
        match action {
            SessionAction::Wait {
                session_pos,
                until,
                timeout,
                ..
            } => {
                assert_eq!(session_pos.as_deref(), Some("abc"));
                assert_eq!(until, "idle");
                assert_eq!(timeout, Some(42));
            }
            _ => panic!("expected wait"),
        }
    }

    #[test]
    fn attach_accepts_positional_session() {
        let action = parse(&["thegn", "session", "attach", "abc"]).unwrap();
        match action {
            SessionAction::Attach {
                session,
                session_pos,
            } => {
                assert_eq!(session, None);
                assert_eq!(session_pos.as_deref(), Some("abc"));
            }
            _ => panic!("expected attach"),
        }
    }

    #[test]
    fn snapshot_requires_a_session() {
        assert!(parse(&["thegn", "session", "snapshot"]).is_err());
    }

    #[test]
    fn snapshot_rejects_both_session_forms() {
        assert!(parse(&["thegn", "session", "snapshot", "abc", "--session", "def",]).is_err());
    }

    #[test]
    fn snapshot_help_shows_the_positional_session() {
        let Err(error) = parse(&["thegn", "session", "snapshot", "--help"]) else {
            panic!("--help must not parse as a command");
        };
        assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
        assert!(
            error
                .to_string()
                .contains("Usage: thegn session snapshot [OPTIONS] [SESSION]")
        );
    }

    #[test]
    fn send_accepts_repeatable_keys() {
        let action = parse(&[
            "thegn",
            "session",
            "send",
            "--session",
            "s",
            "--key",
            "up",
            "--key",
            "ctrl+c",
        ])
        .unwrap();
        match action {
            SessionAction::Send {
                text, key, paste, ..
            } => {
                assert_eq!(text, None);
                assert_eq!(key, vec!["up".to_string(), "ctrl+c".to_string()]);
                assert!(!paste);
            }
            _ => panic!("expected send"),
        }
    }

    #[test]
    fn send_requires_text_or_key() {
        assert!(parse(&["thegn", "session", "send", "--session", "s"]).is_err());
    }

    #[test]
    fn send_paste_requires_text() {
        assert!(
            parse(&[
                "thegn",
                "session",
                "send",
                "--session",
                "s",
                "--key",
                "up",
                "--paste",
            ])
            .is_err()
        );
    }
}

#[cfg(test)]
mod snapshot_text_tests {
    use super::snapshot_text;

    #[test]
    fn ansi_repaint_renders_to_plain_rows() {
        // Two rows, a colored word, and a cursor move: only the text survives.
        let ansi = b"\x1b[H\x1b[2Jhello \x1b[31mred\x1b[0m\r\n\x1b[3;1Hthird";
        let t = snapshot_text(4, 20, ansi);
        let rows: Vec<&str> = t.lines().collect();
        assert_eq!(rows[0], "hello red");
        assert_eq!(rows[1], "");
        assert_eq!(rows[2], "third");
        assert!(!t.contains('\x1b'));
    }
}

#[cfg(test)]
mod session_line_tests {
    use super::{exit_cause, format_age, session_line, session_line_at, sessions_json};
    use thegn_svc::control::SessionInfo;

    /// The liveness token is the line's **second column** (immediately after
    /// the id), so a supervisor can grep a fixed column.
    fn token(line: &str) -> &str {
        line.split("  ").nth(1).expect("a second column")
    }

    fn info(
        exited_at_ms: Option<i64>,
        exit_code: Option<i32>,
        final_state: Option<&str>,
    ) -> SessionInfo {
        SessionInfo {
            id: "sess-1".into(),
            exited_at_ms,
            exit_code,
            final_state: final_state.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn age_formatter_table() {
        for (secs, want) in [
            (-5, "0s"),
            (0, "0s"),
            (5, "5s"),
            (59, "59s"),
            (60, "1m"),
            (179, "2m"),
            (3599, "59m"),
            (3600, "1h"),
            (7300, "2h"),
            (86399, "23h"),
            (86400, "1d"),
            (200_000, "2d"),
        ] {
            assert_eq!(format_age(secs), want, "{secs}");
        }
    }

    #[test]
    fn output_age_is_appended_only_when_present() {
        let mut i = info(None, None, None);
        let bare = session_line_at(&i, 1000);
        assert!(!bare.contains("output:"));
        i.last_output_unix_secs = Some(988);
        assert_eq!(session_line_at(&i, 1000), format!("{bare}  output:12s"));
        let mut done = info(Some(1), Some(0), Some("done"));
        done.last_output_unix_secs = Some(0);
        assert!(session_line_at(&done, 7200).ends_with("  output:2h"));
    }

    #[test]
    fn json_carries_last_output_only_when_present() {
        let mut i = info(None, None, None);
        let v = sessions_json(std::slice::from_ref(&i)).unwrap();
        assert!(v[0].get("last_output_unix_secs").is_none());
        i.last_output_unix_secs = Some(42);
        let v = sessions_json(&[i]).unwrap();
        assert_eq!(v[0]["last_output_unix_secs"], 42);
    }

    #[test]
    fn a_live_session_prints_live() {
        assert_eq!(token(&session_line(&info(None, None, None))), "live");
    }

    #[test]
    fn an_exited_session_prints_its_code() {
        assert_eq!(
            token(&session_line(&info(Some(1), Some(0), None))),
            "exited(0)"
        );
        assert_eq!(
            token(&session_line(&info(Some(1), Some(7), None))),
            "exited(7)"
        );
    }

    #[test]
    fn an_unreapable_exit_prints_a_question_mark() {
        // A killed or unreapable child carries no exit code (the daemon's
        // tombstone leaves it `None`).
        assert_eq!(
            token(&session_line(&info(Some(1), None, None))),
            "exited(?)"
        );
    }

    #[test]
    fn the_final_state_word_is_suffixed_when_present() {
        assert_eq!(
            token(&session_line(&info(Some(1), Some(0), Some("done")))),
            "exited(0,done)"
        );
    }

    #[test]
    fn other_final_states_ride_as_a_trailing_last_field() {
        let line = session_line(&info(Some(1), Some(0), Some("idle")));
        assert_eq!(token(&line), "exited(0)");
        assert!(line.ends_with("  last:idle"), "{line}");
        let line = session_line(&info(Some(1), None, Some("blocked")));
        assert_eq!(token(&line), "exited(?)");
        assert!(line.ends_with("  last:blocked"), "{line}");
        // done and empty never produce a `last:` field.
        assert!(!session_line(&info(Some(1), Some(0), Some("done"))).contains("last:"));
        assert!(!session_line(&info(Some(1), Some(0), Some(""))).contains("last:"));
        assert!(!session_line(&info(None, None, Some("idle"))).contains("last:"));
    }

    #[test]
    fn exit_75_gains_a_remote_exec_lost_cause_field() {
        let lost = info(Some(1), Some(75), None);
        let line = session_line(&lost);
        assert_eq!(token(&line), "exited(75)");
        assert!(line.ends_with("  cause:remote-exec-lost"), "{line}");
        assert_eq!(exit_cause(&lost), Some("remote-exec-lost"));
        // Rides after a `last:` field, never inside the token.
        let line = session_line(&info(Some(1), Some(75), Some("working")));
        assert_eq!(token(&line), "exited(75)");
        assert!(
            line.ends_with("  last:working  cause:remote-exec-lost"),
            "{line}"
        );
        // Code 1 and a clean `done` exit carry no cause.
        let line = session_line(&info(Some(1), Some(1), None));
        assert_eq!(token(&line), "exited(1)");
        assert!(!line.contains("cause:"), "{line}");
        let line = session_line(&info(Some(1), Some(0), Some("done")));
        assert_eq!(token(&line), "exited(0,done)");
        assert!(!line.contains("cause:"), "{line}");
        // A live session never has a cause.
        assert_eq!(exit_cause(&info(None, Some(75), None)), None);
    }

    #[test]
    fn session_list_json_adds_cause_only_when_it_applies() {
        let rows = sessions_json(&[
            info(Some(1), Some(75), None),
            info(Some(1), Some(1), None),
            info(Some(1), Some(0), Some("done")),
        ])
        .unwrap();
        assert_eq!(rows[0]["cause"], "remote-exec-lost");
        assert_eq!(rows[0]["exit_code"], 75);
        assert!(rows[1].get("cause").is_none());
        assert!(rows[2].get("cause").is_none());
    }

    #[test]
    fn hostile_daemon_fields_render_as_one_safe_line() {
        let info = SessionInfo {
            id: "sess\x1b[2J".into(),
            program: "sh\u{9b}31m\u{202e}".into(),
            worktree: Some("/w\x1b]52;c;ZXZpbA==\x07".into()),
            exited_at_ms: Some(1),
            exit_code: Some(0),
            final_state: Some("done\u{2028}".into()),
            forked_from: Some("src\u{200b}".into()),
            ..Default::default()
        };
        let line = session_line(&info);
        assert!(
            !line
                .chars()
                .any(|c| { c.is_control() || thegn_core::pipeline_report::is_format_control(c) })
        );
        assert!(line.contains('\u{fffd}'));
        assert_eq!(token(&line), "exited(0)");
        assert!(line.ends_with("  last:done\u{fffd}"));
    }
}

#[cfg(test)]
mod open_stage_tests {
    use super::{
        IssueFacts, SessionAction, SessionRequestError, git_text, open_action_preflight,
        open_preflight, persist_stage_launch_intent, policy_admission, required_open_worktree,
        required_resolved_prompt, resolve_open_agent, session_info_object, stage_or_bail,
        stage_task_vars,
    };
    use clap::Parser as _;
    use thegn_core::agent_task::render_prompt;
    use thegn_core::config::Config;
    use thegn_core::config_pipeline::PipelineStage;
    use thegn_core::db::Db;
    use thegn_core::issue::NewDispatch;
    use thegn_core::store::NotificationStore as _;

    fn cfg_with_stage() -> Config {
        let mut cfg = Config::default();
        cfg.pipeline.stages.push(PipelineStage {
            name: "code".into(),
            agent: "claude".into(),
            prompt: "implement {issue_number}".into(),
            ..Default::default()
        });
        cfg
    }

    #[test]
    fn resume_git_fact_probe_reports_a_git_failure() {
        let dir = tempfile::tempdir().unwrap();
        let error = git_text(dir.path(), &["status", "--porcelain"])
            .unwrap_err()
            .to_string();
        assert!(error.contains("git status --porcelain"), "{error}");
        assert!(error.contains("Git"), "{error}");
    }

    #[test]
    fn plain_open_spec_carries_launch_permissions() {
        let cli = crate::Cli::try_parse_from([
            "thegn",
            "session",
            "open",
            "--agent",
            "worker",
            "--worktree",
            "/tmp/worktree",
            "--permissions",
            "Read,Bash(git *)",
            "--widen-permissions",
        ])
        .expect("plain-open permission flags parse");
        let Some(crate::Command::Session { action }) = cli.command else {
            panic!("expected session command");
        };
        let SessionAction::Open {
            permissions,
            widen_permissions,
            issue,
            stage,
            ..
        } = action
        else {
            panic!("expected session open");
        };
        assert_eq!(
            permissions,
            vec!["Read".to_string(), "Bash(git *)".to_string()]
        );
        assert!(widen_permissions);
        assert!(issue.is_none());
        assert!(stage.is_none());
    }

    /// THE-4640: the command a restart puts in a park note parses.
    #[test]
    fn session_open_accepts_the_resume_command_of_a_park_note() {
        let base = [
            "thegn",
            "session",
            "open",
            "--agent",
            "worker",
            "--worktree",
            "/tmp/worktree",
            "--resume",
            "native-1",
            "--prompt",
            "continue",
        ];
        let cli = crate::Cli::try_parse_from(base.into_iter().chain(["--backend", "claude-a"]))
            .expect("resume with a backend parses");
        let Some(crate::Command::Session { action }) = cli.command else {
            panic!("expected session command");
        };
        let SessionAction::Open {
            resume, backend, ..
        } = action
        else {
            panic!("expected session open");
        };
        assert_eq!(resume.as_deref(), Some("native-1"));
        assert_eq!(backend.as_deref(), Some("claude-a"));
        assert!(crate::Cli::try_parse_from(base.into_iter().chain(["--stage", "code"])).is_ok());
    }

    #[test]
    fn session_open_accepts_account_qualified_tracking() {
        let cli = crate::Cli::try_parse_from([
            "thegn",
            "session",
            "open",
            "--agent",
            "worker",
            "--worktree",
            "/tmp/worktree",
            "--track",
            "linear:THE-1",
            "--account",
            "a",
        ])
        .expect("account-qualified track flags parse");
        let Some(crate::Command::Session { action }) = cli.command else {
            panic!("expected session command");
        };
        let SessionAction::Open { track, account, .. } = action else {
            panic!("expected session open");
        };
        assert_eq!(track.as_deref(), Some("linear:THE-1"));
        assert_eq!(account.as_deref(), Some("a"));
    }

    /// THE-440: a stage whose effective allow-list the harness cannot grant
    /// command-scoped is held before the roster claim, with an actionable
    /// message; a grantable list and an empty list are admitted.
    #[test]
    fn stage_policy_admission_holds_an_unattestable_grant() {
        let mut cfg = cfg_with_stage();
        cfg.pipeline.stages[0].permissions = vec!["Read".into(), "Bash(git *)".into()];
        policy_admission(&cfg, "claude", "code").expect("claude grants command-scoped");
        cfg.pipeline.stages.push(PipelineStage {
            name: "fanout".into(),
            agent: "claude".into(),
            harness: Some("pi".into()),
            permissions: vec!["Read".into()],
            prompt: "x".into(),
            ..Default::default()
        });
        let err = policy_admission(&cfg, "claude", "fanout").expect_err("pi cannot take it");
        let msg = format!("{err:#}");
        assert!(msg.contains("not dispatched"), "{msg}");
        assert!(msg.contains("permission policy hold"), "{msg}");
        assert!(msg.contains("fanout"), "{msg}");
        // No permissions at all ⇒ nothing to admit, on any harness.
        cfg.pipeline.stages[1].permissions.clear();
        policy_admission(&cfg, "claude", "fanout").expect("empty list");
        // An unresolvable agent is left to the launch path (unchanged).
        policy_admission(&cfg, "ghost", "code").expect("not a policy question");
    }

    #[test]
    fn a_mistyped_stage_name_lists_what_is_configured() {
        let err = stage_or_bail(&cfg_with_stage(), "nosuchstage").expect_err("must refuse");
        let msg = err.to_string();
        assert!(msg.contains("nosuchstage"), "names the typo: {msg}");
        assert!(msg.contains("code"), "lists the configured stages: {msg}");
    }

    #[test]
    fn an_unknown_hostile_stage_name_is_safe_to_print() {
        let err = stage_or_bail(&cfg_with_stage(), "x\x1b]0;pwn\x07\r\n").expect_err("must refuse");
        let msg = err.to_string();
        assert!(
            !msg.chars()
                .any(|ch| matches!(ch, '\x1b' | '\x07' | '\r' | '\n')),
            "{msg:?}"
        );
        assert!(
            msg.contains('\u{fffd}'),
            "hostile name should be visibly replaced: {msg:?}"
        );
    }

    #[test]
    fn an_empty_pipeline_says_so_instead_of_an_empty_list() {
        let err = stage_or_bail(&Config::default(), "code").expect_err("must refuse");
        assert!(
            err.to_string().contains("no stages are configured"),
            "got {err}"
        );
    }

    #[test]
    fn missing_open_worktree_returns_an_error() {
        let err = required_open_worktree(None).expect_err("missing CLI value must be refused");
        assert!(err.to_string().contains("requires --worktree"));
        assert_eq!(
            err.downcast_ref::<SessionRequestError>(),
            Some(&SessionRequestError::MissingOpenWorktree)
        );
    }

    #[test]
    fn malformed_stage_open_is_refused_by_offline_preflight_before_connect_or_provisioning() {
        let action = SessionAction::Open {
            agent: None,
            worktree: None,
            prompt: String::new(),
            brief_file: None,
            vars: Vec::new(),
            headless: true,
            bind: false,
            adopt: false,
            track: None,
            account: None,
            stage: Some("code".into()),
            permissions: Vec::new(),
            widen_permissions: false,
            issue: Some("linear:THE-3002".into()),
            parent: None,
            parent_artifact: None,
            chunk: None,
            lease: None,
            owner: None,
            lease_gen: None,
            resume_work: None,
            resume: None,
            backend: None,
            json: false,
        };
        let err = open_action_preflight(&cfg_with_stage(), &action, Some(""))
            .expect_err("missing dispatch worktree must fail offline");
        assert_eq!(
            err.downcast_ref::<SessionRequestError>(),
            Some(&SessionRequestError::MissingOpenWorktree)
        );
        assert_eq!(err.to_string(), "session open requires --worktree");
    }

    #[test]
    fn missing_resolved_prompt_returns_an_error() {
        let err = required_resolved_prompt(None).expect_err("missing prompt must be refused");
        assert!(err.to_string().contains("prompt was not resolved"));
        assert_eq!(
            err.downcast_ref::<SessionRequestError>(),
            Some(&SessionRequestError::PromptNotResolved)
        );
    }

    #[test]
    fn a_missing_or_unknown_stage_does_not_panic_when_resolving_agent() {
        let no_stage = resolve_open_agent(&Config::default(), None, None)
            .expect_err("missing agent and stage must be refused");
        assert!(no_stage.to_string().contains("requires --agent"));
        assert_eq!(
            no_stage.downcast_ref::<SessionRequestError>(),
            Some(&SessionRequestError::MissingAgentAndStage)
        );

        let unknown_stage = resolve_open_agent(&Config::default(), None, Some("x\u{1b}bad"))
            .expect_err("unknown hostile stage must be refused");
        let message = unknown_stage.to_string();
        assert!(message.contains("no stages are configured"));
        assert!(
            !message.contains('\x1b'),
            "hostile stage leaked an escape: {message:?}"
        );
    }

    #[test]
    fn a_non_object_session_json_value_returns_an_error() {
        let mut value = serde_json::Value::Null;
        let err = session_info_object(&mut value).expect_err("wrong JSON shape must be refused");
        assert!(err.to_string().contains("must be an object"));
        assert_eq!(
            err.downcast_ref::<SessionRequestError>(),
            Some(&SessionRequestError::SessionInfoNotObject)
        );
    }

    #[test]
    fn the_stage_lookup_is_answerable_before_connect() {
        // The offline-refusal contract: a config typo is not a daemon problem,
        // so the preflight must refuse without reaching `connect`.
        let err = open_preflight(
            &cfg_with_stage(),
            Some("nosuchstage"),
            None,
            None,
            None,
            "",
            false,
        )
        .expect_err("must refuse");
        assert!(err.to_string().contains("nosuchstage"), "got {err}");
    }

    #[test]
    fn headless_with_a_blank_prompt_is_refused() {
        let err = open_preflight(&cfg_with_stage(), None, None, None, None, "   ", true)
            .expect_err("must refuse");
        assert!(err.to_string().contains("empty prompt"), "got {err}");
    }

    #[test]
    fn a_promptless_open_stays_a_legal_interactive_launch() {
        // The real and correct use `--headless` must not break.
        open_preflight(&cfg_with_stage(), None, None, None, None, "", false)
            .expect("interactive launch");
    }

    #[test]
    fn a_dispatch_does_not_fire_the_headless_check() {
        // A stage's *rendered* prompt is checked in `open_stage`, where the
        // row can be marked `failed` — not here. (`--stage` WITHOUT `--issue`
        // is a plain overlay open and still gets the check above.)
        open_preflight(
            &cfg_with_stage(),
            Some("code"),
            Some("linear:X"),
            None,
            Some("/tmp/stage-dispatch"),
            "",
            true,
        )
        .expect("stage dispatch is headless by construction");
    }

    #[test]
    fn a_dispatch_refuses_an_explicit_prompt() {
        // The template owns the task; --prompt would be silently ignored.
        let err = open_preflight(
            &cfg_with_stage(),
            Some("code"),
            Some("linear:X"),
            None,
            Some("/tmp/stage-dispatch"),
            "hand-written task",
            false,
        )
        .expect_err("must refuse");
        assert!(
            err.to_string().contains("template owns the task"),
            "got {err}"
        );
    }

    #[test]
    fn track_refuses_an_invalid_issue_before_connect() {
        let err = open_preflight(
            &cfg_with_stage(),
            None,
            None,
            Some("linear:THE 1976"),
            Some("/tmp/worktree"),
            "",
            false,
        )
        .expect_err("invalid tracked issue must be refused");
        assert!(err.to_string().contains("invalid pipeline issue id"));
    }

    #[test]
    fn track_refuses_stage_and_issue_combinations_offline() {
        let err = open_preflight(
            &cfg_with_stage(),
            Some("code"),
            Some("linear:THE-1976"),
            Some("linear:THE-1976"),
            Some("/tmp/worktree"),
            "",
            false,
        )
        .expect_err("tracked stage dispatch must be refused");
        assert!(err.to_string().contains("without --issue"));
    }

    #[test]
    fn track_allows_a_stage_overlay_but_refuses_a_non_root_worktree_offline() {
        let dir = tempfile::tempdir().expect("temporary repository");
        assert!(thegn_core::util::git_ok(dir.path(), &["init", "-q"]));
        open_preflight(
            &cfg_with_stage(),
            Some("code"),
            None,
            Some("linear:THE-1976"),
            dir.path().to_str(),
            "",
            false,
        )
        .expect("track may layer a stage over a plain open");

        let nested = dir.path().join("nested");
        std::fs::create_dir(&nested).expect("nested path");
        let err = open_preflight(
            &cfg_with_stage(),
            Some("code"),
            None,
            Some("linear:THE-1976"),
            nested.to_str(),
            "",
            false,
        )
        .expect_err("track must refuse a non-root worktree before connect");
        assert!(err.to_string().contains("needs the root"), "got {err}");
    }

    #[test]
    fn an_issue_body_full_of_braces_survives_the_render() {
        // The literal-brace property (chunk 1 pins the engine; this pins the
        // dispatch's var assembly end-to-end over it): a GraphQL-shaped issue
        // body renders verbatim, braces intact — never re-parsed, so a body
        // cannot inject a placeholder.
        let facts = IssueFacts {
            number: "THE-76".into(),
            title: "pipeline v2".into(),
            body: "the query is { issues { nodes { name } } } and {literal} too".into(),
            url: "https://example.test/THE-76".into(),
        };
        let vars = stage_task_vars(
            &facts,
            "tg/the-76",
            "/wt",
            "code",
            ".thegn/pipeline/THE-76/code/1.md",
            "",
            1,
        );
        let out = render_prompt("work {issue_number}: {issue_body}", &vars).expect("renders");
        assert_eq!(
            out,
            "work THE-76: the query is { issues { nodes { name } } } and {literal} too"
        );
    }

    #[test]
    fn stage_dispatch_env_carries_row_launch_id_and_digest() {
        let cfg = cfg_with_stage();
        let db = Db::open_memory().expect("memory DB");
        let row_id = db
            .put_agent_dispatch(NewDispatch {
                stage: Some("code"),
                ..NewDispatch::new("linear:THE-272", "/wt/launch", "claude")
            })
            .expect("persist queued stage row");
        let intent = persist_stage_launch_intent(
            &db,
            &cfg,
            row_id,
            "/wt/launch",
            "claude",
            "code",
            "interactive",
            None,
        )
        .expect("persist stage launch intent");
        let digest =
            thegn_core::pipeline_launch_digest::stage_launch_digest(&cfg, "claude", "code")
                .expect("digest");
        assert_eq!(intent.config_digest, digest);
        let env = super::stage_dispatch_env(
            &cfg,
            "claude",
            "code",
            intent.dispatch_id,
            intent.run_gen,
            &intent.launch_id,
            &intent.config_digest,
        )
        .expect("dispatch env");
        assert_eq!(env.len(), 4);
        assert!(env.iter().any(|(key, value)| {
            key == thegn_core::issue::DISPATCH_ROW_ENV && value == &intent.dispatch_id.to_string()
        }));
        let spec = thegn_svc::control::OpenSpec {
            env: env.clone(),
            ..Default::default()
        };
        assert!(matches!(
            crate::daemon::stage_launch::launch_id_of(&spec),
            Some(Ok(ref id)) if id == &intent.launch_id
        ));
        let reserved = super::stage_dispatch_env(
            &cfg,
            "claude",
            "code",
            42,
            intent.run_gen,
            "reserved-id",
            &intent.config_digest,
        )
        .expect("reserved launch id");
        assert!(reserved.iter().any(|(key, value)| {
            key == crate::daemon::stage_launch::STAGE_LAUNCH_ENV && value == "reserved-id"
        }));
        assert!(env.iter().any(|(key, value)| {
            key == crate::daemon::stage_launch::STAGE_RUN_GEN_ENV
                && value == &intent.run_gen.to_string()
        }));
        let digest = env
            .iter()
            .find(|(key, _)| key == thegn_core::pipeline_launch_digest::STAGE_CONFIG_DIGEST_ENV)
            .map(|(_, value)| value.as_str());
        let expected =
            thegn_core::pipeline_launch_digest::stage_launch_digest(&cfg, "claude", "code")
                .expect("expected digest");
        assert_eq!(digest, Some(expected.as_str()));
    }

    #[test]
    fn stage_dispatch_env_refuses_an_unknown_stage() {
        let cfg = cfg_with_stage();
        let error = super::stage_dispatch_env(
            &cfg,
            "claude",
            "missing",
            42,
            0,
            "0123456789abcdef0123456789abcdef",
            "digest",
        )
        .expect_err("unknown stage refuses");
        assert!(
            error
                .to_string()
                .contains("unknown pipeline stage `missing`")
        );
    }
}

#[cfg(test)]
mod resume_work_tests {
    use super::{
        IssueFacts, ResumePromptInput, SessionRequestError, claim_resume_dispatch,
        render_resume_prompt, resume_claim_is_conflict, resume_conflict_payload, resume_row_checks,
    };
    use thegn_core::config_pipeline::PipelineStage;
    use thegn_core::db::{Db, LeadLeaseConflict, LeadProof, ResumeDispatchConflict};
    use thegn_core::issue::{AgentDispatch, AgentDispatchStatus};
    use thegn_core::store::NotificationStore;

    fn row(stage: Option<&str>) -> AgentDispatch {
        AgentDispatch {
            id: 7,
            issue_id: "linear:X".into(),
            worktree_path: "/wt/a".into(),
            agent_name: "claude".into(),
            dispatched_at_ms: 0,
            status: AgentDispatchStatus::Failed,
            stage: stage.map(str::to_string),
            parent_id: None,
            session_id: None,
            artifact_path: None,
            note: None,
            chunk_path: None,
            report: None,
            exit_code: None,
            exited_at_ms: None,
        }
    }

    #[test]
    fn a_missing_row_is_refused_with_the_set_status_wording() {
        let err = resume_row_checks(7, None).unwrap_err();
        assert_eq!(err.to_string(), "no dispatch with id 7");
        assert_eq!(
            err.downcast_ref::<SessionRequestError>(),
            Some(&SessionRequestError::MissingDispatch(7))
        );
    }

    #[test]
    fn a_plain_row_without_a_stage_is_refused_as_not_a_pipeline_row() {
        let err = resume_row_checks(7, Some(&row(None))).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("dispatch 7 is not a pipeline row"), "{msg}");
        assert!(
            msg.contains("--resume-work resumes a --stage dispatch"),
            "{msg}"
        );
    }

    #[test]
    fn a_blank_stage_counts_as_no_stage() {
        let err = resume_row_checks(7, Some(&row(Some("   ")))).unwrap_err();
        assert!(err.to_string().contains("is not a pipeline row"));
    }

    #[test]
    fn a_pipeline_row_yields_its_stage_name() {
        assert_eq!(
            resume_row_checks(7, Some(&row(Some("code")))).unwrap(),
            "code"
        );
    }

    #[test]
    fn a_done_row_is_refused_as_a_closed_verdict() {
        let mut r = row(Some("code"));
        r.status = AgentDispatchStatus::Done;
        let err = resume_row_checks(7, Some(&r)).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("dispatch 7 is done"), "{msg}");
        assert!(msg.contains("not a resume point"), "{msg}");
    }

    #[test]
    fn lane_terminal_rows_are_refused_too() {
        for status in [
            AgentDispatchStatus::Merged,
            AgentDispatchStatus::Landed,
            AgentDispatchStatus::Superseded,
            AgentDispatchStatus::Abandoned,
            AgentDispatchStatus::Keep,
        ] {
            let mut r = row(Some("code"));
            r.status = status;
            let msg = resume_row_checks(7, Some(&r)).unwrap_err().to_string();
            assert!(msg.contains(status.as_str()), "{msg}");
        }
    }

    #[test]
    fn a_failed_row_still_resumes_and_so_does_a_parked_one() {
        // `failed` is the resume feature's whole point; waiting_human is the
        // human re-driving a parked row. Neither may be refused.
        for status in [
            AgentDispatchStatus::Failed,
            AgentDispatchStatus::WaitingHuman,
        ] {
            let mut r = row(Some("code"));
            r.status = status;
            assert_eq!(
                resume_row_checks(7, Some(&r)).unwrap(),
                "code",
                "{} must stay resumable",
                status.as_str()
            );
        }
    }

    #[test]
    fn an_unstamped_spawning_or_running_row_cannot_spawn_a_second_worker() {
        for status in [AgentDispatchStatus::Spawning, AgentDispatchStatus::Running] {
            let mut r = row(Some("code"));
            r.status = status;
            let msg = resume_row_checks(7, Some(&r)).unwrap_err().to_string();
            assert!(msg.contains("may still be live"), "{msg}");
            assert!(msg.contains("no exit stamp"), "{msg}");
        }
    }

    #[test]
    fn a_positively_exited_running_row_is_eligible_for_a_finisher() {
        let mut r = row(Some("code"));
        r.status = AgentDispatchStatus::Running;
        r.exited_at_ms = Some(123);
        assert_eq!(resume_row_checks(7, Some(&r)).unwrap(), "code");
    }

    #[test]
    fn a_finisher_prompt_targets_its_new_row_not_the_source_attempt() {
        let stage = PipelineStage {
            name: "code".into(),
            prompt: "write {artifact}; report {row}; previous {parent_artifact}".into(),
            ..Default::default()
        };
        let facts = IssueFacts {
            number: "THE-121".into(),
            title: String::new(),
            body: String::new(),
            url: String::new(),
        };
        let prompt = render_resume_prompt(&ResumePromptInput {
            stage: &stage,
            facts: &facts,
            branch: "tg/the-121",
            worktree: "/wt/121",
            target_artifact: ".thegn/pipeline/THE-121/code/9.md",
            source_artifact: ".thegn/pipeline/THE-121/code/7.md",
            row_id: 9,
            source_artifact_exists: true,
            source_artifact_tracked: true,
            source_row_id: 7,
            source_exit_code: Some(1),
            git_status: "",
            diff_stat: "",
        })
        .unwrap();
        assert!(prompt.contains(
            "write .thegn/pipeline/THE-121/code/9.md; report 9; previous .thegn/pipeline/THE-121/code/7.md"
        ));
        assert!(prompt.contains(
            "This finisher's required handoff artifact is `.thegn/pipeline/THE-121/code/9.md`"
        ));
        assert!(prompt.contains(
            "Leave the handoff artifact at `.thegn/pipeline/THE-121/code/9.md` committed"
        ));
        assert!(!prompt.contains(
            "Leave the handoff artifact at `.thegn/pipeline/THE-121/code/7.md` committed"
        ));
        assert!(
            prompt.contains("\"source_row_id\":{\"provenance\":\"pipeline roster\",\"value\":7}")
        );
        assert!(prompt.contains(
            "\"exit_class\":{\"provenance\":\"pipeline roster exit_code\",\"value\":\"nonzero\"}"
        ));
    }

    #[test]
    fn a_parked_source_is_reconciled_before_its_finisher_claims_the_slot() {
        let db = Db::open_memory().unwrap();
        let source = db
            .put_agent_dispatch(thegn_core::issue::NewDispatch {
                stage: Some("code"),
                chunk_path: Some("chunk-1.md"),
                ..thegn_core::issue::NewDispatch::new("linear:THE-121", "/wt/121", "claude")
            })
            .unwrap();
        db.update_dispatch_status(source, AgentDispatchStatus::WaitingHuman)
            .unwrap();
        let source_row = db.get_dispatch(source).unwrap().unwrap();
        let stage = PipelineStage {
            name: "code".into(),
            concurrency: 1,
            ..Default::default()
        };

        let finisher = claim_resume_dispatch(
            &db,
            &source_row,
            &stage,
            "/wt/121",
            "claude",
            false,
            LeadProof::Unbound,
        )
        .expect("reconciled source frees its slot");
        let source_after = db.get_dispatch(source).unwrap().unwrap();
        let finisher = db.get_dispatch(finisher).unwrap().unwrap();
        assert_eq!(source_after.status, AgentDispatchStatus::Failed);
        assert_eq!(finisher.status, AgentDispatchStatus::Queued);
        assert_eq!(finisher.parent_id, Some(source));
        assert_eq!(finisher.chunk_path.as_deref(), Some("chunk-1.md"));
    }

    #[test]
    fn a_capacity_refusal_rolls_back_source_reconciliation() {
        let db = Db::open_memory().unwrap();
        let source = db
            .put_agent_dispatch(thegn_core::issue::NewDispatch {
                stage: Some("code"),
                ..thegn_core::issue::NewDispatch::new("linear:THE-121", "/wt/121", "claude")
            })
            .unwrap();
        db.update_dispatch_status(source, AgentDispatchStatus::WaitingHuman)
            .unwrap();
        db.put_agent_dispatch(thegn_core::issue::NewDispatch {
            stage: Some("code"),
            artifact_path: Some("other.md"),
            ..thegn_core::issue::NewDispatch::new("linear:OTHER", "/wt/other", "claude")
        })
        .unwrap();
        let source_row = db.get_dispatch(source).unwrap().unwrap();
        let stage = PipelineStage {
            name: "code".into(),
            concurrency: 1,
            ..Default::default()
        };

        let error = claim_resume_dispatch(
            &db,
            &source_row,
            &stage,
            "/wt/121",
            "claude",
            false,
            LeadProof::Unbound,
        )
        .unwrap_err();
        assert!(
            error.downcast_ref::<crate::cmd::Retryable>().is_some(),
            "capacity refusal must be retryable: {error:#}"
        );
        let error = error.to_string();
        assert!(error.contains("at capacity"), "{error}");
        assert!(error.contains("left unchanged"), "{error}");
        assert_eq!(db.list_dispatches().unwrap().len(), 2);
        assert_eq!(
            db.get_dispatch(source).unwrap().unwrap().status,
            AgentDispatchStatus::WaitingHuman
        );
        assert!(db.dispatch_notes(source, None, 0).unwrap().is_empty());
    }

    #[test]
    fn a_noncontention_database_error_remains_fatal() {
        let error = anyhow::anyhow!("database is locked");
        assert!(
            !resume_claim_is_conflict(&error),
            "ordinary database failures must retain the fatal exit classification"
        );
        let conflict = anyhow::Error::new(ResumeDispatchConflict::SourceStatusChanged {
            source_id: 7,
            expected: AgentDispatchStatus::WaitingHuman,
            actual: AgentDispatchStatus::Done,
        });
        assert!(resume_claim_is_conflict(&conflict));
    }

    #[test]
    fn a_source_verdict_conflict_has_one_safe_json_refusal_reason() {
        assert_eq!(
            resume_conflict_payload(),
            serde_json::json!({
                "granted": false,
                "reason": "source_changed",
            })
        );
    }

    #[test]
    fn a_concurrent_source_verdict_is_preserved_without_a_finisher() {
        let db = Db::open_memory().unwrap();
        let source = db
            .put_agent_dispatch(thegn_core::issue::NewDispatch {
                stage: Some("code"),
                ..thegn_core::issue::NewDispatch::new("linear:THE-121", "/wt/121", "claude")
            })
            .unwrap();
        db.update_dispatch_status(source, AgentDispatchStatus::WaitingHuman)
            .unwrap();
        let stale_source = db.get_dispatch(source).unwrap().unwrap();
        db.update_dispatch_status(source, AgentDispatchStatus::Done)
            .unwrap();
        let stage = PipelineStage {
            name: "code".into(),
            concurrency: 2,
            ..Default::default()
        };

        let error = claim_resume_dispatch(
            &db,
            &stale_source,
            &stage,
            "/wt/121",
            "claude",
            false,
            LeadProof::Unbound,
        )
        .unwrap_err();
        assert!(
            error.downcast_ref::<crate::cmd::Retryable>().is_some(),
            "concurrent verdict refusal must be retryable: {error:#}"
        );
        let error = error.to_string();
        assert!(
            error.contains("changed from waiting_human to done"),
            "{error}"
        );
        assert!(error.contains("newer verdict was preserved"), "{error}");
        assert_eq!(db.list_dispatches().unwrap().len(), 1);
        assert_eq!(
            db.get_dispatch(source).unwrap().unwrap().status,
            AgentDispatchStatus::Done
        );
    }

    #[test]
    fn resume_claim_lead_lease_conflict_is_not_retryable() {
        let db = Db::open_memory().unwrap();
        let lease = "repo:linear:X";
        db.acquire_pipeline_lease(lease, "lead-a", 300)
            .unwrap()
            .unwrap();
        let source = db
            .claim_dispatch_admitted_led(
                thegn_core::issue::NewDispatch::new("linear:X", "/wt/a", "claude"),
                2,
                None,
                None,
                None,
                LeadProof::Lease {
                    name: lease,
                    owner: "lead-a",
                },
            )
            .unwrap()
            .unwrap();
        db.update_dispatch_status(source, AgentDispatchStatus::Failed)
            .unwrap();
        let source_row = db.get_dispatch(source).unwrap().unwrap();
        let stage = PipelineStage {
            name: "code".into(),
            concurrency: 2,
            ..Default::default()
        };

        let error = claim_resume_dispatch(
            &db,
            &source_row,
            &stage,
            "/wt/a",
            "claude",
            false,
            LeadProof::Unbound,
        )
        .unwrap_err();
        assert!(error.downcast_ref::<LeadLeaseConflict>().is_some());
        assert!(error.downcast_ref::<crate::cmd::Retryable>().is_none());
        assert!(!resume_claim_is_conflict(&error));
        assert_eq!(db.list_dispatches().unwrap().len(), 1);
        assert_eq!(
            db.get_dispatch(source).unwrap().unwrap().status,
            AgentDispatchStatus::Failed
        );
    }

    #[test]
    fn lease_gen_session_open_requires_a_lease() {
        use clap::Parser as _;

        assert!(
            crate::Cli::try_parse_from([
                "thegn",
                "session",
                "open",
                "--stage",
                "code",
                "--issue",
                "linear:X",
                "--worktree",
                "/w",
                "--lease",
                "l",
                "--owner",
                "o",
                "--lease-gen",
                "2",
            ])
            .is_ok()
        );
        assert!(
            crate::Cli::try_parse_from([
                "thegn",
                "session",
                "open",
                "--stage",
                "code",
                "--issue",
                "linear:X",
                "--worktree",
                "/w",
                "--lease-gen",
                "2",
            ])
            .is_err()
        );
        assert!(
            crate::Cli::try_parse_from([
                "thegn",
                "session",
                "open",
                "--resume-work",
                "5",
                "--lease",
                "l",
                "--owner",
                "o",
                "--lease-gen",
                "2",
            ])
            .is_ok()
        );
    }
}

/// Every host capability the `thegn` CLI drives **through the control
/// API** (`ControlClient`), by catalog id: the dedicated verbs below plus
/// everything `thegn api call` reaches generically (every non-streaming row
/// of the `API_CALLS` route table — a newly routed verb becomes CLI-callable
/// with no CLI change). DB-direct verbs (`thegn open`, `thegn wt list`)
/// remain excused in `SURFACE_GAPS` only where no route exists.
pub fn cli_control_caps() -> Vec<&'static str> {
    let mut v: Vec<&'static str> = thegn_svc::control::routes::API_CALLS
        .iter()
        .filter(|(_, method, _)| *method != "WS")
        .map(|(cap, _, _)| *cap)
        .collect();
    // Streaming caps driven by dedicated verbs, not the generic client.
    v.push("sessions.attach"); // thegn attach / session attach
    v.push("events.subscribe"); // thegn events tail
    v.push("session.subscribe_layout"); // semantic layout stream
    v.push("views.subscribe"); // thegn views tail
    v.push("launch.preset"); // thegn open --preset (intents mailbox, not a route)
    // Local operator verbs driven by a dedicated `thegn` subcommand (not the
    // generic control client): the debug bundle reads local files directly.
    v.push("doctor.bundle"); // thegn doctor bundle
    v.push("agent.list"); // thegn agent list (config-derived, no daemon)
    v.push("skills.seed"); // thegn skills seed (local, marker-aware filesystem adapter)
    // Secret-broker verbs (THE-66): implemented as local `thegn secret …`
    // subcommands (they touch local custody, not the daemon), so they cover the
    // CLI surface directly rather than via a control route.
    v.extend([
        "secret.set",
        "secret.rm",
        "secret.list",
        "secret.migrate",
        "secret.audit",
        "secret.ssh.rotate",
    ]);
    // Program verbs (THE-33): local `thegn program …` / `thegn wt new --program`
    // subcommands touching the per-profile DB + git, covering the CLI surface
    // directly rather than via a control route. The deprecated `project`
    // spelling is accepted by the same command implementation.
    v.extend([
        "program.list",
        "program.create",
        "program.rename",
        "program.rm",
        "program.assign",
        "program.new_feature",
    ]);
    // CLI-local reads that resolve through the catalog but not the control
    // socket (no HTTP route): `thegn host discover` shells out to the local
    // tailscale client rather than the daemon.
    v.push("host.discover");
    // Container-estate operations are local CLI verbs (`thegn sandbox ls/ctl/
    // logs/gc/prune`), not routed control calls — declare the CLI surface's
    // coverage of them here.
    v.extend(["containers.list", "containers.control", "containers.prune"]);
    // DB-direct read verb (no control-API route): `thegn map` reads the entity
    // index straight from the state DB. The MCP projection is the catalog's
    // other claimed surface for `semantic.map`.
    v.push("semantic.map"); // thegn map
    // Model-proxy verbs (THE-58): local `thegn proxy …` subcommands touching the
    // daemon/local DB, not a control route, so they cover the CLI surface here.
    v.extend([
        "model_proxy.status",
        "model_proxy.stats",
        "model_proxy.start",
        "model_proxy.stop",
    ]);
    // Cross-profile migration is a local, admin-scoped CLI operation rather
    // than a control route, but it is still a catalog-owned CLI surface.
    v.push("sessions.migrate");
    // Pipeline run-completion verbs (THE-76/THE-88). `verify` and `status`
    // remain local, while `wait` composes the routed `sessions.wait`. Report
    // and note also appear in `API_CALLS`; the final dedup keeps this explicit
    // CLI list harmless and documents the dedicated subcommands.
    v.extend([
        "dispatches.verify",
        "dispatches.wait",
        "dispatches.report",
        "dispatches.note",
        "dispatches.status",
        "autopilot.status",
    ]);
    v.sort_unstable();
    v.dedup();
    v
}

#[cfg(test)]
mod search_cli_tests {
    use super::closed_session_age;

    #[test]
    fn closed_session_age_is_human_readable_and_handles_future_times() {
        assert_eq!(closed_session_age(1_000, 7_201_000), "2h ago");
        assert_eq!(closed_session_age(2_000, 1_000), "just now");
    }

    #[test]
    fn search_json_shape_has_bounded_hits_and_truncation_flag() {
        let value = serde_json::to_value(thegn_svc::control::SessionSearchReply {
            hits: vec![thegn_svc::control::SessionSearchHit {
                session_id: "s1".into(),
                worktree: Some("/wt/one".into()),
                pane: "s1".into(),
                line: "matched output".into(),
                captured_at_ms: Some(42),
                closed_at_ms: None,
            }],
            truncated: true,
        })
        .unwrap();
        assert_eq!(value["truncated"], true);
        assert_eq!(value["hits"][0]["session_id"], "s1");
        assert_eq!(value["hits"][0]["worktree"], "/wt/one");
        assert_eq!(value["hits"][0]["pane"], "s1");
        assert_eq!(value["hits"][0]["line"], "matched output");
        assert_eq!(value["hits"][0]["captured_at_ms"], 42);
    }
}

#[cfg(test)]
mod catalog_tests {
    use clap::Parser as _;
    use thegn_core::capability::{Surface, coverage_problems};

    #[test]
    fn cli_control_verbs_cover_catalog() {
        let problems = coverage_problems(Surface::Cli, &super::cli_control_caps());
        assert!(problems.is_empty(), "{}", problems.join("\n"));
    }

    #[test]
    fn removed_browser_subcommand_is_not_advertised_by_clap() {
        assert!(
            crate::Cli::try_parse_from(["thegn", "session", "browse", "http://localhost:3000/",])
                .is_err()
        );
    }
}

#[cfg(test)]
mod fail_reserved_row_tests {
    use super::{close_unrendered_finisher, fail_reserved_row, reconcile_failed_stage_open};
    use thegn_core::db::Db;
    use thegn_core::issue::{AgentDispatchStatus, NewDispatch};
    use thegn_core::store::NotificationStore;

    fn staged_row(db: &Db) -> i64 {
        db.put_agent_dispatch(NewDispatch {
            stage: Some("code"),
            ..NewDispatch::new("linear:THE-272", "/wt/272", "claude")
        })
        .expect("insert staged row")
    }

    #[test]
    fn failed_reservation_returns_a_previously_bound_session() {
        let db = Db::open_memory().expect("memory db");
        let row = staged_row(&db);
        assert!(db.bind_dispatch_session(row, "s1").expect("bind session"));

        assert_eq!(
            fail_reserved_row(&db, row, "open response lost").expect("reconcile row"),
            Some("s1".into())
        );
        assert_eq!(
            db.get_dispatch(row).expect("read row").unwrap().status,
            AgentDispatchStatus::Failed
        );
    }

    /// Serve `replies` HTTP responses with `status`, returning each request line.
    async fn scripted_daemon(
        status: &'static str,
        replies: usize,
    ) -> (
        thegn_svc::control::client::ControlClient,
        tokio::task::JoinHandle<Vec<String>>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut lines = Vec::new();
            for _ in 0..replies {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let mut chunk = [0; 1024];
                    let n = stream.read(&mut chunk).await.unwrap();
                    assert!(n > 0, "client closed before sending request");
                    request.extend_from_slice(&chunk[..n]);
                }
                let body = r#"{"error":"kill refused"}"#;
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
                lines.push(
                    String::from_utf8_lossy(&request)
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_string(),
                );
            }
            lines
        });
        let client = thegn_svc::control::client::ControlClient::new(
            thegn_svc::control::client::ControlAddr::HttpOrigin {
                origin: format!("http://{addr}"),
                token: "test-token".into(),
            },
        );
        (client, server)
    }

    /// THE-3309: a failed teardown of the session bound to a failed stage
    /// open must reach the caller, not be dropped behind the generic refusal.
    #[tokio::test]
    async fn failed_open_reports_a_failed_teardown_of_the_bound_session() {
        let db = Db::open_memory().expect("memory db");
        let row = staged_row(&db);
        assert!(
            db.bind_dispatch_session(row, "s-bound")
                .expect("bind session")
        );
        let (client, server) = scripted_daemon("500 Internal Server Error", 1).await;

        let error =
            reconcile_failed_stage_open(&db, &client, row, anyhow::anyhow!("open lost")).await;

        let refusal = error
            .downcast_ref::<crate::PublicRefusal>()
            .expect("stays a public refusal")
            .to_string();
        assert!(
            refusal.contains("teardown failed for bound session s-bound"),
            "{refusal}"
        );
        assert!(!refusal.contains("kill refused"), "{refusal}");
        assert_eq!(
            db.get_dispatch(row).expect("read row").unwrap().status,
            AgentDispatchStatus::Failed
        );
        let lines = server.await.unwrap();
        assert!(
            lines[0].starts_with("DELETE /v1/sessions/s-bound "),
            "{lines:?}"
        );
    }

    #[tokio::test]
    async fn failed_open_with_a_clean_teardown_keeps_the_generic_refusal() {
        let db = Db::open_memory().expect("memory db");
        let row = staged_row(&db);
        assert!(
            db.bind_dispatch_session(row, "s-bound")
                .expect("bind session")
        );
        let (client, server) = scripted_daemon("200 OK", 1).await;

        let error =
            reconcile_failed_stage_open(&db, &client, row, anyhow::anyhow!("open lost")).await;

        assert_eq!(
            error.to_string(),
            super::stage_open_public_refusal(row).to_string()
        );
        server.await.unwrap();
    }

    #[test]
    fn teardown_refusal_omits_an_unsafe_session_id() {
        let refusal = super::stage_open_teardown_failed_refusal(7, "s\x1b[2Jx").to_string();
        assert!(refusal.contains("its bound session"), "{refusal}");
        assert!(!refusal.contains('\x1b'), "{refusal}");
    }

    #[test]
    fn concurrent_terminal_verdict_is_preserved_without_returning_session() {
        let db = Db::open_memory().expect("memory db");
        let row = staged_row(&db);
        assert!(db.bind_dispatch_session(row, "s1").expect("bind session"));
        db.update_dispatch_status(row, AgentDispatchStatus::Done)
            .expect("close row");

        assert_eq!(
            fail_reserved_row(&db, row, "open response lost").unwrap(),
            None
        );
        assert_eq!(
            db.get_dispatch(row).expect("read row").unwrap().status,
            AgentDispatchStatus::Done
        );
    }

    #[test]
    fn failed_unbound_reservation_has_no_session_to_tear_down() {
        let db = Db::open_memory().expect("memory db");
        let row = staged_row(&db);

        assert_eq!(
            fail_reserved_row(&db, row, "open response lost").unwrap(),
            None
        );
        assert_eq!(
            db.get_dispatch(row).expect("read row").unwrap().status,
            AgentDispatchStatus::Failed
        );
    }

    #[test]
    fn unrenderable_finisher_does_not_overwrite_a_concurrent_abandonment() {
        let db = Db::open_memory().expect("memory db");
        let row = staged_row(&db);
        db.set_dispatch_status_checked(
            row,
            AgentDispatchStatus::Queued,
            AgentDispatchStatus::Abandoned,
            None,
        )
        .expect("concurrent abandonment");

        close_unrendered_finisher(&db, row).expect("close finisher");

        assert_eq!(
            db.get_dispatch(row).expect("read row").unwrap().status,
            AgentDispatchStatus::Abandoned
        );
    }

    #[test]
    fn unrenderable_queued_finisher_fails_with_reason_note() {
        let db = Db::open_memory().expect("memory db");
        let row = staged_row(&db);

        close_unrendered_finisher(&db, row).expect("close finisher");

        assert_eq!(
            db.get_dispatch(row).expect("read row").unwrap().status,
            AgentDispatchStatus::Failed
        );
        let notes = db.dispatch_notes(row, None, 0).expect("read notes");
        assert!(
            notes
                .iter()
                .any(|note| { note.text == "finisher prompt render failed" })
        );
    }

    #[tokio::test]
    async fn tracked_open_publish_failure_tears_down_the_opened_session() {
        let db = Db::open_memory().expect("memory db");
        let row = staged_row(&db);
        db.update_dispatch_status(row, AgentDispatchStatus::Abandoned)
            .expect("simulate a concurrent verdict");
        let (client, server) = scripted_daemon("200 OK", 1).await;

        let error = super::publish_tracked_open(&db, &client, row, "s-orphan")
            .await
            .expect_err("publication against a retired row must fail");

        let message = crate::user_error_message(&error);
        assert!(message.contains(&format!("dispatch {row}")), "{message}");
        assert!(message.contains("s-orphan"), "{message}");
        assert!(message.contains("was stopped"), "{message}");
        assert!(
            !message.contains("tracked dispatch reservation"),
            "{message}"
        );
        let lines = server.await.unwrap();
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].starts_with("DELETE /v1/sessions/s-orphan "),
            "{lines:?}"
        );
        assert_eq!(
            db.get_dispatch(row).expect("read row").unwrap().status,
            AgentDispatchStatus::Abandoned
        );
    }

    #[tokio::test]
    async fn tracked_open_failed_teardown_reports_safe_refusal_without_daemon_body() {
        let db = Db::open_memory().expect("memory db");
        let row = staged_row(&db);
        db.update_dispatch_status(row, AgentDispatchStatus::Abandoned)
            .expect("simulate a concurrent verdict");
        let (client, server) = scripted_daemon("500 Internal Server Error", 1).await;

        let error = super::publish_tracked_open(&db, &client, row, "s-orphan")
            .await
            .expect_err("publication against a retired row must fail");

        let message = crate::user_error_message(&error);
        assert!(message.contains(&format!("dispatch {row}")), "{message}");
        assert!(message.contains("s-orphan"), "{message}");
        assert!(message.contains("may still be running"), "{message}");
        assert!(message.contains("stop it"), "{message}");
        assert!(!message.contains("kill refused"), "{message}");
        assert_eq!(
            db.get_dispatch(row).expect("read row").unwrap().status,
            AgentDispatchStatus::Abandoned
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn tracked_publish_failure_preserves_a_competing_session_binding() {
        let db = Db::open_memory().expect("memory db");
        let row = db
            .put_agent_dispatch(NewDispatch::new("linear:THE-78", "/wt/78", "claude"))
            .expect("insert plain row");
        db.set_dispatch_status_checked(
            row,
            AgentDispatchStatus::Queued,
            AgentDispatchStatus::Spawning,
            None,
        )
        .expect("reserve spawning row");
        assert!(
            db.bind_dispatch_session(row, "s-competing")
                .expect("bind competing session")
        );
        let before = db
            .dispatch_run_ref(row)
            .expect("read run")
            .expect("run exists");
        let (client, server) = scripted_daemon("200 OK", 1).await;

        let error = super::publish_tracked_open(&db, &client, row, "s-ours")
            .await
            .expect_err("publication must refuse a competing binding");

        assert!(error.downcast_ref::<crate::PublicRefusal>().is_some());
        let row_now = db.get_dispatch(row).expect("read row").unwrap();
        assert_eq!(row_now.status, AgentDispatchStatus::Spawning);
        assert_eq!(row_now.session_id.as_deref(), Some("s-competing"));
        let after = db
            .dispatch_run_ref(row)
            .expect("read run")
            .expect("run exists");
        assert_eq!(after.session_id, "s-competing");
        assert_eq!(after.run_gen, before.run_gen);
        let lines = server.await.unwrap();
        assert!(
            lines[0].starts_with("DELETE /v1/sessions/s-ours "),
            "{lines:?}"
        );
    }
}

#[cfg(test)]
mod terminal_safe_output_tests {
    use super::terminal_safe_pretty_json;

    #[test]
    fn pretty_json_escapes_terminal_unsafe_characters_and_round_trips() {
        let value = serde_json::json!({
            "program": "sh\u{9b}31m",
            "worktree": "/w\u{202e}t",
            "nested": { "note": "a\u{7f}b\u{2028}c\u{e0041}d" },
            "ok": "é 界 😀",
        });
        let rendered = terminal_safe_pretty_json(&value).unwrap();
        assert!(!rendered.chars().any(|c| {
            (c.is_control() && c != '\n') || thegn_core::pipeline_report::is_format_control(c)
        }));
        assert!(rendered.contains('\n'));
        assert!(rendered.contains("\\u009b"));
        assert!(rendered.contains("\\u202e"));
        assert!(rendered.contains("\\u007f"));
        assert!(rendered.contains("\\u2028"));
        assert!(rendered.contains("\\udb40\\udc41"));
        assert!(rendered.contains("é 界 😀"));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&rendered).unwrap(),
            value
        );
    }

    #[test]
    fn pretty_json_of_a_clean_document_is_byte_identical() {
        // Positive control: the pretty field layout remains byte-identical for clean JSON.
        let value = serde_json::json!({ "id": "abc123", "program": "sh é 界 😀" });
        assert_eq!(
            terminal_safe_pretty_json(&value).unwrap(),
            serde_json::to_string_pretty(&value).unwrap()
        );
    }

    #[test]
    fn pretty_json_clean_path_allocates_no_more_than_serde_pretty() {
        let value = serde_json::json!({
            "id": "abc123",
            "program": "sh",
            "nested": { "rows": ["one", "two"], "ok": true },
        });
        let warmup = serde_json::to_string_pretty(&value).unwrap();
        assert!(
            warmup.lines().count() > 1,
            "fixture must exercise pretty layout"
        );
        let (baseline, base) =
            crate::proc_workload_alloc::measure(|| serde_json::to_string_pretty(&value).unwrap());
        let (rendered, counts) =
            crate::proc_workload_alloc::measure(|| terminal_safe_pretty_json(&value).unwrap());
        assert_eq!(rendered, baseline);
        assert_eq!(counts.allocation_calls, base.allocation_calls);
        assert_eq!(counts.realloc_calls, base.realloc_calls);
        assert_eq!(counts.requested_bytes, base.requested_bytes);
    }
}

#[cfg(test)]
mod issue_snapshot_tests {
    use super::{resolve_lookup, write_issue_snapshot};
    use thegn_core::issue::{Issue, IssuePriority, IssueStatus};

    fn issue(title: &str) -> Issue {
        Issue {
            id: "linear:THE-1".into(),
            number: "THE-1".into(),
            provider: "linear".into(),
            title: title.into(),
            body: Some("b".into()),
            status: IssueStatus::Todo,
            priority: IssuePriority::Low,
            assignees: vec![],
            labels: vec![],
            url: "u".into(),
            integration_urls: vec![],
            branch_hint: None,
            updated_at_ms: 0,
            project_ids: vec![],
            blocked_by: vec![],
            due_at_ms: None,
            account: None,
        }
    }

    #[test]
    fn snapshot_overwrites_stale_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = thegn_core::issue_snapshot::path_for(dir.path());
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "stale").unwrap();
        write_issue_snapshot(
            dir.path(),
            &thegn_core::issue_snapshot::render(&issue("fresh")),
        )
        .unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("fresh") && !text.contains("stale"));
    }

    #[test]
    fn snapshot_ignores_planted_predictable_temp_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let victim = elsewhere.path().join("victim");
        std::fs::write(&victim, "keep").unwrap();
        let p = thegn_core::issue_snapshot::path_for(dir.path());
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let planted = p
            .parent()
            .unwrap()
            .join(format!(".issue.json.tmp{}", std::process::id()));
        crate::platform::symlink_file(&victim, &planted).unwrap();
        write_issue_snapshot(
            dir.path(),
            &thegn_core::issue_snapshot::render(&issue("fresh")),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
        assert!(std::fs::read_to_string(&p).unwrap().contains("fresh"));
    }

    #[test]
    fn snapshot_creates_missing_dirs() {
        let dir = tempfile::tempdir().unwrap();
        write_issue_snapshot(dir.path(), &thegn_core::issue_snapshot::render(&issue("t"))).unwrap();
        assert!(thegn_core::issue_snapshot::path_for(dir.path()).is_file());
    }

    #[test]
    fn snapshot_refuses_symlinked_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        crate::platform::symlink_file(elsewhere.path(), &dir.path().join(".thegn")).unwrap();
        let err =
            write_issue_snapshot(dir.path(), &thegn_core::issue_snapshot::render(&issue("t")))
                .unwrap_err();
        assert!(err.to_string().contains("symlink"));
        assert!(
            std::fs::read_dir(elsewhere.path())
                .unwrap()
                .next()
                .is_none()
        );

        let dir2 = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir2.path().join(".thegn")).unwrap();
        crate::platform::symlink_file(elsewhere.path(), &dir2.path().join(".thegn/maintenance"))
            .unwrap();
        let err = write_issue_snapshot(
            dir2.path(),
            &thegn_core::issue_snapshot::render(&issue("t")),
        )
        .unwrap_err();
        assert!(err.to_string().contains("symlink"));
        assert!(
            std::fs::read_dir(elsewhere.path())
                .unwrap()
                .next()
                .is_none()
        );
    }

    #[test]
    fn lookup_failure_without_issue_fields_degrades() {
        let (facts, snap) = resolve_lookup(
            "linear:THE-1",
            false,
            true,
            Err("no issue provider configured".into()),
        )
        .unwrap();
        assert!(facts.title.is_empty() && facts.body.is_empty());
        let v: serde_json::Value = serde_json::from_str(&snap.unwrap()).unwrap();
        assert_eq!(v["fetched"], false);
        assert_eq!(v["error_kind"], "provider_none");
        assert!(v.get("title").is_none());
    }

    #[test]
    fn lookup_failure_with_issue_fields_refuses() {
        let Err(err) = resolve_lookup("linear:THE-1", true, true, Err("boom".into())) else {
            panic!("expected a refusal")
        };
        assert!(err.to_string().contains("cannot fetch linear:THE-1"));
    }

    #[test]
    fn lookup_success_renders_issue() {
        let (facts, snap) = resolve_lookup("linear:THE-1", false, true, Ok(issue("hi"))).unwrap();
        assert_eq!(facts.title, "hi");
        assert_eq!(facts.body, "b");
        assert_eq!(facts.url, "u");
        assert!(snap.unwrap().contains("\"title\": \"hi\""));
        let (_, none) = resolve_lookup("linear:THE-1", false, false, Ok(issue("hi"))).unwrap();
        assert!(none.is_none());
    }

    #[test]
    fn lookup_success_moves_issue_fields_without_cloning() {
        let owned = issue("hi");
        let title_ptr = owned.title.as_ptr();
        let body_ptr = owned.body.as_deref().expect("fixture body").as_ptr();
        let url_ptr = owned.url.as_ptr();
        let (facts, _) = resolve_lookup("linear:THE-1", false, false, Ok(owned)).unwrap();
        assert_eq!(facts.title.as_ptr(), title_ptr);
        assert_eq!(facts.body.as_ptr(), body_ptr);
        assert_eq!(facts.url.as_ptr(), url_ptr);
    }
}

#[cfg(test)]
mod start_blocked_tests {
    use super::{connect_or_start, start_blocked};

    #[test]
    fn a_daemon_start_is_blocked_with_the_reason_and_the_way_out() {
        assert_eq!(start_blocked(true, false, false), None);
        let disabled = start_blocked(false, false, false).unwrap();
        assert!(
            disabled.contains("`[daemon] enabled` is false"),
            "{disabled}"
        );
        assert!(disabled.contains("`thegn daemon start`"), "{disabled}");
        let opted_out = start_blocked(true, true, false).unwrap();
        assert!(opted_out.contains("THEGN_NO_DAEMON"), "{opted_out}");
        // Inside a sandbox the host's daemon may be alive, whatever config says.
        let sandboxed = start_blocked(true, false, true).unwrap();
        assert!(sandboxed.contains("on the host"), "{sandboxed}");
    }

    /// Goes through the real no-daemon answer, so a reworded message that
    /// `is_no_daemon_error` no longer recognizes fails here.
    #[test]
    fn a_disabled_daemon_is_refused_with_the_reason() {
        // Empty values mean "none", so a run inside a thegn pane or sandbox does
        // not reach a live service.
        let _state = crate::testenv::IsolatedState::with_env(&[
            ("THEGN_CONTROL_SOCKET", ""),
            ("THEGN_CONTROL_ADDR", ""),
        ]);
        let mut cfg = thegn_core::config::Config::default();
        cfg.daemon.enabled = false;
        let result = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(connect_or_start(&cfg));
        let Err(error) = result else {
            panic!("a disabled daemon must not be started");
        };
        let message = error.to_string();
        assert!(message.contains("did not start one"), "{message}");
    }
}

#[cfg(test)]
mod env_control_addr_tests {
    use super::{control_addr_unreachable, env_control_addr, remote_daemon_label};
    use thegn_svc::control::client::ControlAddr;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| (*v).to_string())
        }
    }

    #[test]
    fn both_vars_select_a_tcp_bearer_address() {
        let get = env(&[
            ("THEGN_CONTROL_ADDR", "127.0.0.1:4242"),
            ("THEGN_CONTROL_TOKEN", "tgc_x"),
        ]);
        match env_control_addr(&get) {
            Some(ControlAddr::Tcp { addr, token }) => {
                assert_eq!(addr, "127.0.0.1:4242");
                assert_eq!(token, "tgc_x");
            }
            other => panic!("expected Tcp, got {other:?}"),
        }
    }

    #[test]
    fn either_var_alone_or_empty_falls_through_to_discovery() {
        assert!(env_control_addr(&env(&[("THEGN_CONTROL_ADDR", "127.0.0.1:1")])).is_none());
        assert!(env_control_addr(&env(&[("THEGN_CONTROL_TOKEN", "t")])).is_none());
        assert!(
            env_control_addr(&env(&[
                ("THEGN_CONTROL_ADDR", " "),
                ("THEGN_CONTROL_TOKEN", "t"),
            ]))
            .is_none()
        );
        assert!(env_control_addr(&env(&[])).is_none());
    }

    /// Only the published Lead listener is this host's daemon; any other
    /// address, another loopback port included, is remote and named as such.
    #[test]
    fn only_the_published_listener_is_the_local_daemon() {
        let _state = crate::testenv::IsolatedState::new();
        let tcp = |addr: &str| ControlAddr::Tcp {
            addr: addr.to_string(),
            token: "t".into(),
        };
        let own = tcp("127.0.0.1:4242");
        assert!(remote_daemon_label(&own).is_some(), "nothing published yet");
        crate::lead::mcp::write_control_addr(
            &thegn_core::util::xdg_state_home(),
            "127.0.0.1:4242".parse().unwrap(),
        )
        .unwrap();
        assert_eq!(remote_daemon_label(&own), None);
        assert_eq!(
            remote_daemon_label(&ControlAddr::Unix("/run/thegn.sock".into())),
            None
        );
        for remote in ["127.0.0.1:4243", "example-host:4242"] {
            assert_eq!(remote_daemon_label(&tcp(remote)).as_deref(), Some(remote));
            let error = control_addr_unreachable(&tcp(remote)).to_string();
            assert!(error.contains(remote), "{error}");
            assert!(!error.contains("Lead"), "{error}");
        }
        let error = control_addr_unreachable(&own).to_string();
        assert!(error.contains("Lead listener is unreachable"), "{error}");
    }
}

#[cfg(test)]
mod stage_refusal_tests {
    use super::*;

    /// The `--json` refusal payloads `open_stage` printed before the
    /// `open_stage_dispatch` extraction, byte for byte.
    #[test]
    fn refusal_payloads_match_the_pre_extraction_output() {
        let claim = StageRefused::claim("row 4 already covers this");
        assert_eq!(
            serde_json::to_string(&claim.payload).unwrap(),
            r#"{"granted":false,"reason":"row 4 already covers this"}"#
        );
        assert!(claim.retryable);
        assert!(
            claim
                .message
                .starts_with("stage dispatch refused: row 4 already covers this\n")
        );
        assert!(claim.message.contains("--allow-duplicate <reason>"));

        let scope = StageRefused::scope("chunk escapes the lane".into());
        assert_eq!(
            serde_json::to_string(&scope.payload).unwrap(),
            r#"{"granted":false,"reason":"chunk escapes the lane","retryable":false}"#
        );
        assert_eq!(scope.message, "chunk escapes the lane");
        assert!(!scope.retryable);

        let snap = StageRefused::snapshot(7, "a/b.md");
        assert_eq!(
            serde_json::to_string(&snap.payload).unwrap(),
            r#"{"granted":false,"reason":"scope snapshot changed at row 7 (a/b.md); retry admission","retryable":true}"#
        );
        assert!(snap.retryable);
    }

    #[test]
    fn refusals_map_to_the_same_cli_errors() {
        let retry = stage_refusal_output(
            anyhow::Error::new(StageRefused::claim("budget full")),
            false,
        )
        .unwrap();
        assert!(retry.downcast_ref::<crate::cmd::Retryable>().is_some());
        assert!(
            retry
                .to_string()
                .starts_with("stage dispatch refused: budget full")
        );

        let hard = stage_refusal_output(
            anyhow::Error::new(StageRefused::scope("out of scope".into())),
            false,
        )
        .unwrap();
        assert!(hard.downcast_ref::<crate::cmd::Retryable>().is_none());
        assert!(hard.downcast_ref::<StageRefused>().is_none());
        assert_eq!(hard.to_string(), "out of scope");

        let snap =
            stage_refusal_output(anyhow::Error::new(StageRefused::snapshot(3, "c.md")), false)
                .unwrap();
        assert!(snap.downcast_ref::<crate::cmd::Retryable>().is_some());
    }

    #[test]
    fn non_refusal_errors_pass_through_untouched() {
        let other = stage_refusal_output(anyhow::anyhow!("open failed: boom"), true).unwrap();
        assert_eq!(other.to_string(), "open failed: boom");
        assert!(other.downcast_ref::<crate::cmd::Retryable>().is_none());
    }

    #[test]
    fn fresh_request_carries_no_parent_lease_or_origin() {
        let r = StageOpenRequest::fresh("implement", "linear:THE-1", "/wt");
        assert_eq!(
            (r.stage, r.issue, r.worktree),
            ("implement", "linear:THE-1", "/wt")
        );
        assert!(r.agent.is_none() && r.automation_origin.is_none());
        assert!(r.parent.is_none() && r.parent_artifact.is_none() && r.chunk.is_none());
        assert!(r.lease.is_none() && r.owner.is_none() && r.lease_gen.is_none());
        assert!(!r.bind && !r.adopt && r.task.is_none());
    }
}

#[cfg(test)]
mod unwrap_ratchet_tests {
    fn production_call_count(source: &str) -> usize {
        let lexical = thegn_core::test_support::ratchet::code_only(source);
        let mut production = lexical.into_bytes();
        let mut index = 0;
        while index < production.len() {
            if let Some(end) = literal_end(&production, index) {
                production[index..end].fill(b' ');
                index = end;
            } else {
                index += 1;
            }
        }
        let source = production.clone();
        let mut search_from = 0;
        while let Some(relative) = source[search_from..]
            .windows(b"#[cfg(test)]".len())
            .position(|window| window == b"#[cfg(test)]")
        {
            let attr_end = search_from + relative + b"#[cfg(test)]".len();
            let Some(item_end) = test_item_end(&source, attr_end) else {
                search_from = attr_end;
                continue;
            };
            production[search_from + relative..item_end].fill(b' ');
            search_from = item_end;
        }
        let production = String::from_utf8_lossy(&production);
        let normalized = production.split_whitespace().collect::<String>();
        [".unwrap(", ".expect(", "::unwrap(", "::expect("]
            .iter()
            .map(|needle| normalized.matches(needle).count())
            .sum()
    }

    fn test_item_end(source: &[u8], mut index: usize) -> Option<usize> {
        let mut item_start = None;
        while index < source.len() {
            if let Some(end) = literal_end(source, index) {
                index = end;
                continue;
            }
            match source[index] {
                b'{' => {
                    item_start = Some(index);
                    break;
                }
                b';' => return Some(index + 1),
                _ => index += 1,
            }
        }
        let mut depth = 0usize;
        let mut index = item_start?;
        while index < source.len() {
            if let Some(end) = literal_end(source, index) {
                index = end;
                continue;
            }
            match source[index] {
                b'{' => depth += 1,
                b'}' => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        return Some(index + 1);
                    }
                }
                _ => {}
            }
            index += 1;
        }
        None
    }

    fn literal_end(source: &[u8], index: usize) -> Option<usize> {
        let mut quote = index;
        if source.get(index) == Some(&b'\'') {
            quote += 1;
            if source.get(quote) == Some(&b'\\') {
                quote += 1;
                if source.get(quote) == Some(&b'u') && source.get(quote + 1) == Some(&b'{') {
                    quote = source[quote + 2..].iter().position(|byte| *byte == b'}')? + quote + 3;
                } else {
                    quote += 1;
                }
            } else {
                let first = std::str::from_utf8(source.get(quote..)?)
                    .ok()?
                    .chars()
                    .next()?;
                quote += first.len_utf8();
            }
            return (source.get(quote) == Some(&b'\'')).then_some(quote + 1);
        }
        if source.get(index) == Some(&b'r') {
            quote += 1;
            while source.get(quote) == Some(&b'#') {
                quote += 1;
            }
            if source.get(quote) != Some(&b'"') {
                return None;
            }
            let hashes = quote - index - 1;
            let tail = &source[quote + 1..];
            return tail
                .windows(hashes + 1)
                .position(|window| {
                    window[0] == b'"' && window[1..].iter().all(|byte| *byte == b'#')
                })
                .map(|end| quote + 1 + end + hashes + 1);
        }
        if source.get(index) == Some(&b'b') && source.get(index + 1) == Some(&b'"') {
            quote += 1;
        }
        if source.get(quote) != Some(&b'"') {
            return None;
        }
        quote += 1;
        while quote < source.len() {
            if source[quote] == b'\\' {
                quote = (quote + 2).min(source.len());
            } else if source[quote] == b'"' {
                return Some(quote + 1);
            } else {
                quote += 1;
            }
        }
        None
    }

    #[test]
    fn session_request_path_has_no_production_unwrap_or_expect() {
        let count = production_call_count(include_str!("session.rs"));
        assert_eq!(
            count, 0,
            "production session request path unwrap/expect count across all production items"
        );
    }

    #[test]
    fn request_module_panic_allowlists_only_shrink() {
        // Baseline counts before THE-3002: service 13, dispatch 4, forge native 2.
        // The invariant-only sites retained in these modules remain explicit ceilings.
        let cases = [
            ("daemon/service.rs", include_str!("../daemon/service.rs"), 4),
            (
                "daemon/service/sessions.rs",
                include_str!("../daemon/service/sessions.rs"),
                1,
            ),
            (
                "daemon/service/worktrees.rs",
                include_str!("../daemon/service/worktrees.rs"),
                1,
            ),
            (
                "daemon/service/issues.rs",
                include_str!("../daemon/service/issues.rs"),
                0,
            ),
            (
                "daemon/service/dispatch.rs",
                include_str!("../daemon/service/dispatch.rs"),
                0,
            ),
            (
                "daemon/service/automations.rs",
                include_str!("../daemon/service/automations.rs"),
                0,
            ),
            (
                "daemon/service/ci.rs",
                include_str!("../daemon/service/ci.rs"),
                0,
            ),
            (
                "daemon/service/git.rs",
                include_str!("../daemon/service/git.rs"),
                0,
            ),
            ("cmd/dispatch.rs", include_str!("dispatch.rs"), 1),
            (
                "svc/forge/native.rs",
                include_str!("../../../thegn-svc/src/forge/native.rs"),
                1,
            ),
        ];
        for (module, source, ceiling) in cases {
            let count = production_call_count(source);
            assert!(
                count <= ceiling,
                "production unwrap/expect count in {module}: {count}, allowlist ceiling {ceiling}"
            );
        }
    }

    #[test]
    fn production_call_ratchet_scans_past_test_only_items() {
        let source = "#[cfg(test)]\nfn helper() { value.expect(\"test\"); }\n\
            fn production() { value.expect(\"production\"); }";
        assert_eq!(production_call_count(source), 1);
    }
}

#[cfg(test)]
mod hunt_host_36_tests {
    use super::{
        SessionAction, dispatch_only_flags_preflight, gather_issue_facts, open_action_preflight,
        search_hit_line, search_scope_worktree,
    };
    use thegn_core::config::Config;
    use thegn_core::config_pipeline::PipelineStage;
    use thegn_svc::control::SessionSearchHit;
    use thegn_svc::control::client::{ControlAddr, ControlClient};

    #[test]
    fn search_hit_line_escapes_terminal_control_from_history() {
        let hit = SessionSearchHit {
            session_id: "s\u{1b}]0;id\u{7}".into(),
            worktree: Some("/wt/\u{1b}[2Jone".into()),
            pane: "p\u{202e}".into(),
            line: "build \u{1b}]52;c;cHduZWQ=\u{7} ok \u{1b}[31mred".into(),
            captured_at_ms: Some(42),
            closed_at_ms: None,
        };
        let line = search_hit_line(&hit, 1_000);
        assert!(!line.contains('\u{1b}'), "{line:?}");
        assert!(!line.contains('\u{7}'), "{line:?}");
        assert!(!line.contains('\u{202e}'), "{line:?}");
        assert!(line.contains("build"), "{line:?}");
        assert!(line.contains(" · 42 · "), "{line:?}");
    }

    #[test]
    fn search_hit_line_reports_close_age_for_tombstone_hits() {
        let hit = SessionSearchHit {
            session_id: "s1".into(),
            worktree: None,
            pane: "s1".into(),
            line: "done".into(),
            captured_at_ms: None,
            closed_at_ms: Some(1_000),
        };
        assert_eq!(
            search_hit_line(&hit, 7_201_000),
            "workspace · session s1 · pane s1 · closed 2h ago · done"
        );
    }

    #[test]
    fn worktree_search_scope_from_a_subdirectory_names_the_worktree_root() {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("wt");
        std::fs::create_dir_all(&repo).unwrap();
        // Test fixture: a one-shot synchronous `git init`, no event loop.
        #[expect(clippy::disallowed_methods)]
        let out = thegn_core::util::git_cmd(&repo)
            .args(["-c", "commit.gpgsign=false", "init", "-q"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let sub = repo.join("src").join("deep");
        std::fs::create_dir_all(&sub).unwrap();
        let scope = search_scope_worktree(None, Ok(sub)).unwrap();
        assert_eq!(
            std::path::Path::new(&scope).canonicalize().unwrap(),
            repo.canonicalize().unwrap()
        );
    }

    #[test]
    fn worktree_search_scope_prefers_nested_checkout_over_env_worktree() {
        let t = tempfile::tempdir().unwrap();
        let outer = t.path().join("outer");
        std::fs::create_dir_all(&outer).unwrap();
        #[expect(clippy::disallowed_methods)]
        let out = thegn_core::util::git_cmd(&outer)
            .args(["-c", "commit.gpgsign=false", "init", "-q"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let inner = outer.join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        #[expect(clippy::disallowed_methods)]
        let out = thegn_core::util::git_cmd(&inner)
            .args(["-c", "commit.gpgsign=false", "init", "-q"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let env_wt = outer.to_string_lossy().into_owned();
        let inner_hit = inner.join("session");
        let outer_hit = outer.join("session");
        let scope = search_scope_worktree(Some(env_wt), Ok(inner.clone())).unwrap();
        let resolved_root = std::path::Path::new(&scope).canonicalize().unwrap();
        assert_eq!(resolved_root, inner.canonicalize().unwrap());
        // Match the daemon's starts_with scope predicate: the inner checkout
        // is included, while a session in the enclosing checkout is excluded.
        assert!(inner_hit.starts_with(&resolved_root));
        assert!(!outer_hit.starts_with(&resolved_root));
    }

    #[test]
    fn worktree_search_scope_preserves_current_dir_error() {
        let err =
            search_scope_worktree(None, Err(std::io::Error::other("cwd unavailable"))).unwrap_err();
        assert!(err.to_string().contains("cwd unavailable"), "{err}");
    }

    #[test]
    fn dispatch_only_flags_without_issue_are_refused() {
        let err = dispatch_only_flags_preflight(false, false, false, true).unwrap_err();
        assert_eq!(
            err.to_string(),
            "--chunk applies only to a stage dispatch (--stage --issue)"
        );
        let err = dispatch_only_flags_preflight(false, true, true, false).unwrap_err();
        assert!(err.to_string().starts_with("--parent, --parent-artifact "));
        dispatch_only_flags_preflight(true, true, true, true).unwrap();
        dispatch_only_flags_preflight(false, false, false, false).unwrap();
    }

    #[test]
    fn plain_stage_open_with_chunk_is_refused_offline() {
        let mut cfg = Config::default();
        cfg.pipeline.stages.push(PipelineStage {
            name: "code".into(),
            agent: "claude".into(),
            prompt: "implement {issue_number}".into(),
            ..Default::default()
        });
        let action = SessionAction::Open {
            agent: None,
            worktree: Some("/tmp/build-host-1-wt".into()),
            prompt: String::new(),
            brief_file: None,
            vars: Vec::new(),
            headless: false,
            bind: false,
            adopt: false,
            track: Some("linear:THE-1".into()),
            account: None,
            stage: Some("code".into()),
            permissions: Vec::new(),
            widen_permissions: false,
            issue: None,
            parent: None,
            parent_artifact: None,
            chunk: Some(".thegn/pipeline/THE-1/code/chunk-1.md".into()),
            lease: None,
            owner: None,
            lease_gen: None,
            resume_work: None,
            resume: None,
            backend: None,
            json: false,
        };
        let err = open_action_preflight(&cfg, &action, Some(""))
            .expect_err("--chunk without --issue would skip the scope gate");
        assert!(err.to_string().contains("--chunk"), "{err}");
    }

    #[tokio::test]
    async fn issue_snapshot_names_the_canonical_issue_id() {
        let dir = tempfile::tempdir().unwrap();
        // No daemon listens here: the tracker lookup fails, and the stage
        // prompt reads no issue field, so the unfetched snapshot is written.
        let client = ControlClient::new(ControlAddr::Unix(dir.path().join("absent.sock")));
        let stage = PipelineStage {
            name: "code".into(),
            agent: "claude".into(),
            prompt: "implement {issue_number}".into(),
            ..Default::default()
        };
        let (facts, snap) = gather_issue_facts(&client, &stage, " LINEAR:THE-9 ", None, true)
            .await
            .unwrap();
        let snap: serde_json::Value = serde_json::from_str(&snap.unwrap()).unwrap();
        assert_eq!(snap["id"], "linear:THE-9");
        assert_eq!(snap["fetched"], false);
        assert_eq!(facts.number, "THE-9");
    }
}

#[cfg(test)]
mod hunt2_host_36_tests {
    use super::{
        PlainOpen, SessionAction, StageOpenRequest, StageRefused, admitted_stage_issue_id,
        open_plain, open_stage_dispatch, prepare_issue_snapshot, resolve_action_open_prompt,
    };
    use thegn_core::config::Config;
    use thegn_core::config_pipeline::PipelineStage;
    use thegn_core::db::Db;
    use thegn_core::issue::{AgentDispatchStatus, IssueDetail, NewDispatch};
    use thegn_core::store::NotificationStore as _;
    use thegn_svc::control::SessionInfo;
    use thegn_svc::control::client::{ControlAddr, ControlClient};

    async fn read_http_request(stream: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut request = Vec::new();
        let header_end = loop {
            let mut chunk = [0u8; 1024];
            let n = stream.read(&mut chunk).await.unwrap();
            assert!(n > 0, "client closed before sending request");
            request.extend_from_slice(&chunk[..n]);
            if let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                break end + 4;
            }
        };
        let content_length = String::from_utf8_lossy(&request[..header_end])
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while request.len() < header_end + content_length {
            let mut chunk = [0u8; 1024];
            let n = stream.read(&mut chunk).await.unwrap();
            assert!(n > 0, "client closed before sending request body");
            request.extend_from_slice(&chunk[..n]);
        }
        String::from_utf8_lossy(&request).into_owned()
    }

    async fn write_http_response(stream: &mut tokio::net::TcpStream, status: &str, body: &str) {
        use tokio::io::AsyncWriteExt;
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
    }

    fn git_worktree() -> (tempfile::TempDir, String) {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("wt");
        std::fs::create_dir_all(&repo).unwrap();
        // Test fixture: a one-shot synchronous `git init`, no event loop.
        #[expect(clippy::disallowed_methods)]
        let out = thegn_core::util::git_cmd(&repo)
            .args(["-c", "commit.gpgsign=false", "init", "-q"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let wt = std::fs::canonicalize(&repo)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        (t, wt)
    }

    fn code_stage_cfg(prompt: &str) -> Config {
        let mut cfg = Config::default();
        cfg.pipeline.stages.push(PipelineStage {
            name: "code".into(),
            agent: "claude".into(),
            prompt: prompt.into(),
            ..Default::default()
        });
        cfg
    }

    /// Serve issue GETs with a default issue and record any session-open
    /// attempt instead of hanging, so render-failure tests can prove the
    /// daemon was never asked to open a worker.
    async fn recording_stage_daemon(listener: tokio::net::TcpListener) -> Vec<String> {
        let issue_body = serde_json::to_string(&IssueDetail::default()).unwrap();
        let session_body = serde_json::to_string(&SessionInfo {
            id: "s-unexpected".into(),
            ..Default::default()
        })
        .unwrap();
        let mut lines = Vec::new();
        loop {
            let accepted =
                tokio::time::timeout(std::time::Duration::from_millis(300), listener.accept())
                    .await;
            let Ok(Ok((mut stream, _))) = accepted else {
                break;
            };
            let request = read_http_request(&mut stream).await;
            let request_line = request.lines().next().unwrap_or_default().to_string();
            let body = if request_line.starts_with("GET /v1/issues/") {
                issue_body.as_str()
            } else {
                session_body.as_str()
            };
            write_http_response(&mut stream, "200 OK", body).await;
            lines.push(request_line);
        }
        lines
    }

    #[test]
    fn admitted_stage_issue_uses_the_stored_alias_spelling() {
        let db = Db::open_memory().unwrap();
        db.put_agent_dispatch(NewDispatch {
            stage: Some("code"),
            ..NewDispatch::new("linear:THE-9", "/wt/alias", "claude")
        })
        .unwrap();

        assert_eq!(
            admitted_stage_issue_id(&db, "linear:the-9", None).unwrap(),
            "linear:THE-9"
        );
    }

    #[test]
    fn prepared_issue_snapshot_does_not_replace_until_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let path = thegn_core::issue_snapshot::path_for(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "active").unwrap();

        let prepared = prepare_issue_snapshot(dir.path(), "fresh").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "active");

        prepared.persist().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "fresh");
    }

    #[test]
    fn dropping_prepared_issue_snapshot_removes_staged_file() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("wt");
        std::fs::create_dir_all(&worktree).unwrap();
        let maintenance = worktree.join(".thegn/maintenance");

        let prepared = prepare_issue_snapshot(&worktree, "fresh").unwrap();
        assert_eq!(std::fs::read_dir(&maintenance).unwrap().count(), 1);

        drop(prepared);

        assert_eq!(std::fs::read_dir(&maintenance).unwrap().count(), 0);
    }

    #[test]
    fn prepared_issue_snapshot_refuses_when_directory_is_swapped_for_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("wt");
        std::fs::create_dir_all(&worktree).unwrap();
        let prepared = prepare_issue_snapshot(&worktree, "fresh").unwrap();
        let maintenance = worktree.join(".thegn/maintenance");
        let moved = dir.path().join("moved-maintenance");
        std::fs::rename(&maintenance, &moved).unwrap();
        std::fs::write(moved.join("issue.json"), "outside").unwrap();
        crate::platform::symlink_dir_for_test(&moved, &maintenance).unwrap();

        let error = prepared.persist().unwrap_err();

        assert!(
            error.to_string().contains("changed before publishing"),
            "{error}"
        );
        assert_eq!(
            std::fs::read_to_string(moved.join("issue.json")).unwrap(),
            "outside"
        );
        assert_eq!(std::fs::read_dir(&moved).unwrap().count(), 1);
    }

    #[test]
    fn late_snapshot_publication_failure_returns_safe_refusal_and_closes_row() {
        let db = Db::open_memory().unwrap();
        let row = db
            .put_agent_dispatch(NewDispatch {
                stage: Some("code"),
                ..NewDispatch::new("linear:THE-1", "/wt/1", "claude")
            })
            .unwrap();
        db.set_dispatch_status_checked(
            row,
            AgentDispatchStatus::Queued,
            AgentDispatchStatus::Spawning,
            None,
        )
        .unwrap();

        let error = super::handle_issue_snapshot_publication_failure(
            &db,
            row,
            &anyhow::anyhow!("private filesystem detail"),
        );

        let message = crate::user_error_message(&error);
        assert!(message.contains(&format!("dispatch {row}")), "{message}");
        assert!(
            message.contains("issue snapshot could not be published"),
            "{message}"
        );
        assert!(!message.contains("private filesystem detail"), "{message}");
        assert_eq!(
            db.get_dispatch(row).unwrap().unwrap().status,
            AgentDispatchStatus::Failed
        );
    }

    #[tokio::test]
    async fn existing_issue_snapshot_directory_is_refused_before_claim() {
        let _state = crate::testenv::IsolatedState::new();
        let (temp, wt) = git_worktree();
        let snapshot = thegn_core::issue_snapshot::path_for(std::path::Path::new(&wt));
        std::fs::create_dir_all(&snapshot).unwrap();
        let cfg = code_stage_cfg("implement {issue_number}");
        let client = ControlClient::new(ControlAddr::Unix(temp.path().join("absent.sock")));

        let error = open_stage_dispatch(
            &cfg,
            &client,
            StageOpenRequest::fresh("code", "linear:THE-1", &wt),
        )
        .await
        .expect_err("an issue.json directory must refuse before admission");

        assert!(
            error.to_string().contains("not a regular file"),
            "{error:#}"
        );
        let db = Db::open().unwrap();
        assert!(db.list_dispatches().unwrap().is_empty());
    }

    #[tokio::test]
    async fn refused_stage_claim_leaves_the_active_issue_snapshot_untouched() {
        let _state = crate::testenv::IsolatedState::new();
        let (temp, wt) = git_worktree();
        let snapshot = thegn_core::issue_snapshot::path_for(std::path::Path::new(&wt));
        std::fs::create_dir_all(snapshot.parent().unwrap()).unwrap();
        std::fs::write(&snapshot, "active-worker-task").unwrap();
        let db = Db::open().unwrap();
        db.put_agent_dispatch(NewDispatch {
            stage: Some("code"),
            ..NewDispatch::new("linear:THE-1", &wt, "claude")
        })
        .unwrap();
        drop(db);
        let cfg = code_stage_cfg("implement {issue_number}");
        let client = ControlClient::new(ControlAddr::Unix(temp.path().join("absent.sock")));

        let error = open_stage_dispatch(
            &cfg,
            &client,
            StageOpenRequest::fresh("code", "linear:THE-1", &wt),
        )
        .await
        .expect_err("a duplicate active dispatch must be refused");

        assert!(error.downcast_ref::<StageRefused>().is_some(), "{error:#}");
        assert_eq!(
            std::fs::read_to_string(&snapshot).unwrap(),
            "active-worker-task"
        );
    }

    #[tokio::test]
    async fn alias_inserted_between_resolution_and_admission_refuses_without_snapshot_or_launch() {
        let _state = crate::testenv::IsolatedState::new();
        let (_temp, wt) = git_worktree();
        let snapshot = thegn_core::issue_snapshot::path_for(std::path::Path::new(&wt));
        std::fs::create_dir_all(snapshot.parent().unwrap()).unwrap();
        std::fs::write(&snapshot, "prepared-before-alias").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut lines = Vec::new();
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut stream).await;
            lines.push(request.lines().next().unwrap_or_default().to_string());
            let db = Db::open().unwrap();
            let alias = db
                .put_agent_dispatch(NewDispatch::new("linear:THE-9", "/wt/alias", "claude"))
                .unwrap();
            db.update_dispatch_status(alias, AgentDispatchStatus::Done)
                .unwrap();
            drop(db);
            let body = serde_json::to_string(&IssueDetail::default()).unwrap();
            write_http_response(&mut stream, "200 OK", &body).await;
            lines
        });
        let client = ControlClient::new(ControlAddr::HttpOrigin {
            origin: format!("http://{addr}"),
            token: "test-token".into(),
        });
        let cfg = code_stage_cfg("implement {issue_number}");

        let error = open_stage_dispatch(
            &cfg,
            &client,
            StageOpenRequest::fresh("code", "linear:the-9", &wt),
        )
        .await
        .expect_err("alias admission must not persist the stale snapshot");

        let message = crate::user_error_message(&error);
        assert!(
            message.contains("admission changed the issue spelling"),
            "{message}"
        );
        assert_eq!(
            std::fs::read_to_string(&snapshot).unwrap(),
            "prepared-before-alias"
        );
        let db = Db::open().unwrap();
        let rows = db.list_dispatches().unwrap();
        let admitted = rows
            .iter()
            .find(|row| row.worktree_path == wt)
            .expect("admitted row");
        assert_eq!(admitted.issue_id, "linear:THE-9");
        assert_eq!(admitted.status, AgentDispatchStatus::Failed);
        let lines = server.await.unwrap();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("GET /v1/issues/"), "{lines:?}");
    }

    #[tokio::test]
    async fn stage_open_empty_prompt_refuses_safely_and_fails_row_without_daemon_open() {
        let _state = crate::testenv::IsolatedState::new();
        let (_temp, wt) = git_worktree();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(recording_stage_daemon(listener));
        let client = ControlClient::new(ControlAddr::HttpOrigin {
            origin: format!("http://{addr}"),
            token: "test-token".into(),
        });
        let cfg = code_stage_cfg("   ");

        let error = open_stage_dispatch(
            &cfg,
            &client,
            StageOpenRequest::fresh("code", "linear:THE-1", &wt),
        )
        .await
        .expect_err("an empty rendered prompt must refuse");

        let message = crate::user_error_message(&error);
        assert!(
            error.downcast_ref::<crate::PublicRefusal>().is_some(),
            "{error:#}"
        );
        assert!(message.contains("stage code"), "{message}");
        assert!(message.contains("could not be rendered"), "{message}");
        assert!(message.contains("rendered an empty prompt"), "{message}");
        let db = Db::open().unwrap();
        let rows = db.list_dispatches().unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert!(
            message.contains(&format!("dispatch {}", row.id)),
            "{message}"
        );
        assert_eq!(row.status, AgentDispatchStatus::Failed);
        let notes = db.dispatch_notes(row.id, None, 0).unwrap();
        assert!(
            notes.iter().any(|note| {
                note.text.contains("could not be rendered") && note.text.len() < 4096
            }),
            "{notes:?}"
        );
        let lines = server.await.unwrap();
        assert!(
            !lines
                .iter()
                .any(|line| line.starts_with("POST /v1/sessions")),
            "render failure must not ask the daemon to open a session: {lines:?}"
        );
    }

    #[tokio::test]
    async fn stage_open_invalid_template_keeps_raw_diagnostics_out_of_refusal_and_note() {
        let _state = crate::testenv::IsolatedState::new();
        let (_temp, wt) = git_worktree();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(recording_stage_daemon(listener));
        let client = ControlClient::new(ControlAddr::HttpOrigin {
            origin: format!("http://{addr}"),
            token: "test-token".into(),
        });
        let hostile = format!("{{{}}}", "A".repeat(5_000));
        let cfg = code_stage_cfg(&hostile);

        let error = open_stage_dispatch(
            &cfg,
            &client,
            StageOpenRequest::fresh("code", "linear:THE-1", &wt),
        )
        .await
        .expect_err("an invalid template must refuse");

        let message = crate::user_error_message(&error);
        assert!(message.contains("could not be rendered"), "{message}");
        assert!(message.len() < 300, "{}: {message}", message.len());
        assert!(!message.contains("AAAA"), "{message}");
        let db = Db::open().unwrap();
        let rows = db.list_dispatches().unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.status, AgentDispatchStatus::Failed);
        let notes = db.dispatch_notes(row.id, None, 0).unwrap();
        assert!(
            notes
                .iter()
                .all(|note| { note.text.len() < 4096 && !note.text.contains("AAAA") }),
            "{notes:?}"
        );
        assert!(
            notes
                .iter()
                .any(|note| note.text.contains("could not be rendered")),
            "{notes:?}"
        );
        let lines = server.await.unwrap();
        assert!(
            !lines
                .iter()
                .any(|line| line.starts_with("POST /v1/sessions")),
            "render failure must not ask the daemon to open a session: {lines:?}"
        );
    }

    #[test]
    fn brief_scrub_uses_the_explicit_worktree_root() {
        let target = tempfile::tempdir().unwrap();
        let target_path = target.path().join("wt").to_string_lossy().into_owned();
        let cfg = Config {
            worktrees_dir: "/nonexistent-worktrees-dir".into(),
            ..Default::default()
        };
        let action = SessionAction::Open {
            agent: Some("claude".into()),
            worktree: Some(target_path.clone()),
            prompt: format!("edit {target_path}/src/lib.rs"),
            brief_file: None,
            vars: Vec::new(),
            headless: false,
            bind: false,
            adopt: false,
            track: None,
            account: None,
            stage: None,
            permissions: Vec::new(),
            widen_permissions: false,
            issue: None,
            parent: None,
            parent_artifact: None,
            chunk: None,
            lease: None,
            owner: None,
            lease_gen: None,
            resume_work: None,
            resume: None,
            backend: None,
            json: false,
        };

        let rendered = resolve_action_open_prompt(&cfg, &action).unwrap().unwrap();

        assert_eq!(rendered, "edit <worktree>/src/lib.rs");
    }

    #[tokio::test]
    async fn tracked_open_path_tears_down_when_state_reopen_would_fail() {
        let _state = crate::testenv::IsolatedState::new();
        let (_temp, wt) = git_worktree();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // The address is this state dir's own daemon, so tracking is allowed.
        crate::lead::mcp::write_control_addr(&thegn_core::util::xdg_state_home(), addr).unwrap();
        let server = tokio::spawn(async move {
            let mut lines = Vec::new();
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut stream).await;
            lines.push(request.lines().next().unwrap_or_default().to_string());
            let db = Db::open().unwrap();
            let rows = db.list_dispatches().unwrap();
            let row = rows
                .iter()
                .find(|row| row.issue_id == "linear:THE-77")
                .expect("reserved row");
            db.update_dispatch_status(row.id, AgentDispatchStatus::Abandoned)
                .unwrap();
            drop(db);
            // Break any post-open `Db::open()` while the reservation's own
            // connection is still alive, the exact exit that used to skip
            // teardown.
            let db_path = thegn_core::db::state_db_path();
            std::fs::remove_file(&db_path).unwrap();
            std::fs::create_dir(&db_path).unwrap();
            let info = SessionInfo {
                id: "s-orphan".into(),
                ..Default::default()
            };
            let body = serde_json::to_string(&info).unwrap();
            write_http_response(&mut stream, "200 OK", &body).await;
            let kill =
                tokio::time::timeout(std::time::Duration::from_secs(2), listener.accept()).await;
            if let Ok(Ok((mut stream, _))) = kill {
                let request = read_http_request(&mut stream).await;
                lines.push(request.lines().next().unwrap_or_default().to_string());
                write_http_response(&mut stream, "200 OK", "{}").await;
            }
            lines
        });
        let client = ControlClient::new(ControlAddr::Tcp {
            addr: addr.to_string(),
            token: "test-token".into(),
        });
        let cfg = Config::default();

        let error = open_plain(
            &cfg,
            &client,
            PlainOpen {
                agent: Some("claude".into()),
                backend: None,
                resume: None,
                stage: None,
                worktree: Some(wt),
                prompt: "do the work".into(),
                headless: true,
                bind: false,
                adopt: false,
                track: Some("linear:THE-77"),
                supersede: false,
                permissions: Vec::new(),
                widen_permissions: false,
            },
        )
        .await
        .expect_err("an abandoned reservation must refuse publication");

        let message = crate::user_error_message(&error);
        assert!(message.contains("s-orphan"), "{message}");
        assert!(message.contains("was stopped"), "{message}");
        let lines = server.await.unwrap();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].starts_with("POST /v1/sessions "), "{lines:?}");
        assert!(
            lines[1].starts_with("DELETE /v1/sessions/s-orphan "),
            "{lines:?}"
        );
    }
}

#[cfg(test)]
mod perf_host_36_tests {
    use super::resolve_open_prompt;
    use thegn_core::config::Config;

    #[test]
    fn disabled_brief_hook_skips_worktree_resolution() {
        let mut cfg = Config::default();
        cfg.privacy.hooks.clear();
        let mut resolved = false;
        let prompt = resolve_open_prompt(&cfg, "hello", None, &[], || {
            resolved = true;
            std::path::PathBuf::from("/wt/never")
        })
        .unwrap();
        assert_eq!(prompt, "hello");
        assert!(!resolved);
    }

    #[test]
    fn empty_prompt_with_active_hook_still_refuses_invalid_effective_policy() {
        let _state = crate::testenv::IsolatedState::with_env(&[("USER", "fixture-user")]);
        let mut cfg = Config::default();
        cfg.privacy.hooks = vec!["brief".into()];
        cfg.worktrees_dir = "/private/worktrees".into();
        cfg.privacy.replacements = vec![thegn_core::privacy_scrub::Replacement {
            from: "secret".into(),
            to: "/private/worktrees".into(),
        }];
        let mut resolved = false;
        let err = resolve_open_prompt(&cfg, "", None, &[], || {
            resolved = true;
            std::path::PathBuf::from("/wt/never")
        })
        .expect_err("effective privacy rules must be validated even for an empty prompt");
        assert!(resolved);
        assert!(
            err.to_string()
                .contains("privacy replacement output contains a configured private pattern"),
            "unexpected refusal: {err}"
        );
    }

    #[test]
    fn active_brief_hook_resolves_worktree_and_scrubs() {
        let _state = crate::testenv::IsolatedState::with_env(&[("USER", "fixture-user")]);
        let mut cfg = Config::default();
        cfg.privacy.hooks = vec!["brief".into()];
        cfg.privacy.replacements = vec![thegn_core::privacy_scrub::Replacement {
            from: "secret".into(),
            to: "public".into(),
        }];
        let mut resolved = false;
        let prompt = resolve_open_prompt(&cfg, "say secret", None, &[], || {
            resolved = true;
            std::path::PathBuf::from("/wt/never")
        })
        .unwrap();
        assert!(resolved);
        assert_eq!(prompt, "say public");
    }
}
