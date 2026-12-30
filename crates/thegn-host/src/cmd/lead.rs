//! `thegn lead pause|resume|status|log|login` (b155 6f): the automations kill
//! switch, plus the Lead's status, log and login.
//!
//! `pause`/`resume` are aliases of `thegn automations pause
//! --kill-sessions`/`resume`: both verbs share the functions here, the one
//! automations kill switch. `pause` posts `automations.halt` (Admin), which
//! sets the pause flag and, unless sessions are kept, kills every
//! automation-started and Lead-opened session, cancels executor validations,
//! and reports what stopped. It exits 0 when the daemon confirmed, 3 when the
//! flag is set but the halt is incomplete or unknown, and 1 when the flag is
//! not set. `resume` posts `automations.resume` (Admin; the Lead cannot);
//! killed sessions are not restarted. `status` prints the flag, budget usage vs limits, pending
//! approvals and live automation lanes.
//!
//! All three act on the selected server: the remote one `THEGN_CONNECT` (or
//! `THEGN_CONTROL_ADDR` with its token) names, else this machine's daemon
//! (THE-4613). With a remote selected nothing is read from or written to the
//! local DB, and an unreachable server is an error. Locally, `status` reads the
//! flag, budgets and lanes from the DB, so it still answers with the daemon
//! down, and `pause` sets the flag itself when the daemon cannot.
//! `log` prints the Lead's recorded control calls, from the local DB.

use anyhow::{Context, Result};
use serde::Serialize;
use thegn_core::automation_budget::{BudgetUsage, Budgets};
use thegn_core::config::Config;
use thegn_core::store::{LeadEventRow, LeadEventStore};
use thegn_core::view::{LeadStatusView, PipelineView, TopicId};
use thegn_svc::control::client::{ControlAddr, ControlClient};

#[derive(Debug, Clone, clap::Subcommand)]
pub enum Action {
    /// Turn on the automations kill switch and kill automation-started
    /// sessions (same switch as `thegn automations pause --kill-sessions`).
    Pause {
        /// Pause only; leave running automation and Lead-opened sessions alone.
        #[arg(long)]
        keep_sessions: bool,
        /// Print JSON `{halted, flag_set, killed, failure?, error?}`.
        #[arg(long)]
        json: bool,
    },
    /// Turn off the automations kill switch (operator only; same as
    /// `thegn automations resume`).
    Resume,
    /// Show the pause flag, budget usage, pending approvals and live lanes.
    Status {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show what the Lead asked the daemon to do, refusals included.
    Log {
        /// Print one JSON object per line.
        #[arg(long)]
        json: bool,
        /// Keep printing new calls until interrupted.
        #[arg(long)]
        follow: bool,
        /// How many past calls to show.
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Log the Lead's agent (or one of its MCP servers) in once, on the host.
    Login {
        /// Log in this `[mcp_servers.<server>]` (a member of the Lead's
        /// `mcp_profile`) instead of the agent.
        #[arg(long, value_name = "SERVER")]
        mcp: Option<String>,
    },
}

pub fn run(cfg: &Config, a: Action) -> Result<()> {
    match a {
        Action::Pause {
            keep_sessions,
            json,
        } => pause(PauseArgs::from_lead(keep_sessions, json)),
        Action::Resume => resume(),
        Action::Status { json } => status(cfg, json),
        Action::Log {
            json,
            follow,
            limit,
        } => log(json, follow, limit),
        Action::Login { mcp } => crate::lead::login::run(cfg, mcp.as_deref()),
    }
}

/// The remote server the environment selects, if any. A selection that cannot
/// be resolved (no token, unknown peer) is an error, never "local".
fn selected_remote() -> Result<Option<ControlAddr>> {
    crate::control_handle::resolve_ambient_connect(None).map_err(|error| {
        let public = crate::PublicRefusal(selection_refusal(&error));
        anyhow::Error::new(error).context(public)
    })
}

/// Why the selection failed, in words safe to print: no raw origin (it can hold
/// credentials), path or lower-level error.
fn selection_refusal(error: &crate::control_handle::SelectError) -> String {
    use crate::control_handle::SelectError;
    match error {
        SelectError::MissingToken => "THEGN_CONNECT selects a remote server but there is no token \
             for it; set THEGN_CONNECT_TOKEN or THEGN_CONNECT_TOKEN_FILE"
            .into(),
        SelectError::TokenFile { .. } => {
            "the token file THEGN_CONNECT_TOKEN_FILE names is missing, empty or unreadable".into()
        }
        SelectError::BadOrigin(_) => "THEGN_CONNECT is not a valid server address; use \
             http://host:port, https://host, host:port or peer:NAME"
            .into(),
        SelectError::BadPeer(_) => "THEGN_CONNECT holds an invalid peer name; use the name given \
             to `thegn pair direct redeem`"
            .into(),
        // Only valid profile names reach these two variants.
        SelectError::Peer { name, .. } => format!(
            "the saved peer {name} cannot be used; pair again with `thegn pair direct redeem {name}`"
        ),
        SelectError::PeerUnsupported(name) => {
            format!("cannot connect to peer {name}: this thegn was built without Iroh support")
        }
        SelectError::NoService => "no thegn service is running".into(),
    }
}

/// The server a verb addressed, for display.
fn server_label(remote: Option<&ControlAddr>) -> String {
    remote.map_or_else(
        || "this machine".to_string(),
        |addr| single_line_field(&crate::daemon::client::addr_label(addr)),
    )
}

fn call_daemon(
    remote: Option<&ControlAddr>,
    path: &'static str,
    body: serde_json::Value,
) -> Result<serde_json::Value> {
    call_daemon_split(remote, path, body).and_then(|reply| reply)
}

/// Like `call_daemon`, but keeps "no daemon to talk to" (outer `Err`) apart
/// from "the daemon answered with an error" (inner `Err`).
fn call_daemon_split(
    remote: Option<&ControlAddr>,
    path: &'static str,
    body: serde_json::Value,
) -> Result<Result<serde_json::Value>> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let client = crate::automation_executor::operator_client(remote).await?;
        Ok(client.call_raw("POST", path, Some(body)).await)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HaltFailureKind {
    ConnectionFailed,
    DaemonResponse,
    OutcomeUnknown,
}

impl HaltFailureKind {
    /// The `failure` value `pause --json` prints.
    fn as_str(self) -> &'static str {
        match self {
            Self::ConnectionFailed => "connection_failed",
            Self::DaemonResponse => "daemon_response",
            Self::OutcomeUnknown => "outcome_unknown",
        }
    }
}

/// Classify the request result without treating client construction as proof
/// that the daemon accepted a connection or answered the halt request.
fn classify_halt_failure(error: &anyhow::Error, before_request: bool) -> HaltFailureKind {
    if before_request {
        return HaltFailureKind::ConnectionFailed;
    }
    if error.chain().any(|cause| {
        cause
            .downcast_ref::<thegn_svc::control::client::ControlRequestError>()
            .is_some()
    }) {
        return HaltFailureKind::DaemonResponse;
    }
    if error.chain().any(|cause| {
        cause
            .downcast_ref::<thegn_svc::control::client::ControlBoundError>()
            .is_some_and(|bound| {
                *bound == thegn_svc::control::client::ControlBoundError::ConnectTimeout
            })
    }) {
        return HaltFailureKind::ConnectionFailed;
    }
    let connect_error = error.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
            matches!(
                io.kind(),
                std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::PermissionDenied
                    | std::io::ErrorKind::AddrNotAvailable
                    | std::io::ErrorKind::ConnectionAborted
            )
        })
    });
    if connect_error {
        HaltFailureKind::ConnectionFailed
    } else {
        HaltFailureKind::OutcomeUnknown
    }
}

/// What `pause` prints after setting the flag itself because
/// `automations.halt` did not succeed.
fn halt_fallback_message(kind: HaltFailureKind, error: &anyhow::Error) -> String {
    let detail = format!("{error:#}");
    let error = single_line_field(&detail);
    match kind {
        HaltFailureKind::ConnectionFailed => format!(
            "automations paused (daemon connection failed: {error}; no sessions were stopped; \
             run again once it is up)"
        ),
        HaltFailureKind::DaemonResponse => format!(
            "automations paused (automations.halt failed: {error}; sessions may still be running, \
             check `thegn lead status` and run again)"
        ),
        HaltFailureKind::OutcomeUnknown => format!(
            "automations paused (automations.halt outcome unknown: {error}; sessions may still be \
             running, check `thegn lead status` and run again)"
        ),
    }
}

/// The error `pause` returns when `automations.halt` did not succeed on a
/// remote server. The local flag is left alone: it would halt nothing there.
fn remote_halt_error(kind: HaltFailureKind, server: &str, error: &anyhow::Error) -> anyhow::Error {
    let detail = format!("{error:#}");
    let error = single_line_field(&detail);
    match kind {
        HaltFailureKind::ConnectionFailed => {
            anyhow::anyhow!("automations on {server} were NOT paused (connection failed: {error})")
        }
        HaltFailureKind::DaemonResponse => anyhow::anyhow!(
            "automations.halt failed on {server}: {error}; automations and sessions there may \
             still be running, check `thegn lead status`"
        ),
        HaltFailureKind::OutcomeUnknown => anyhow::anyhow!(
            "automations.halt outcome on {server} is unknown: {error}; automations and sessions \
             there may still be running, check `thegn lead status`"
        ),
    }
}

/// What the operator reads after a failed remote `pause`: fixed wording and the
/// server label, never the server's error text.
fn remote_halt_refusal(kind: HaltFailureKind, server: &str) -> String {
    match kind {
        HaltFailureKind::ConnectionFailed => format!(
            "automations on {server} were NOT paused: the connection failed. Check the server \
             and run the pause command again."
        ),
        HaltFailureKind::DaemonResponse => format!(
            "{server} refused or could not complete the automations kill switch; automations and \
             sessions there may still be running. Pausing needs an admin token. Check `thegn lead \
             status` and run the pause command again."
        ),
        HaltFailureKind::OutcomeUnknown => format!(
            "{server} did not confirm the automations kill switch; automations and sessions there \
             may still be running. Check `thegn lead status` and run the pause command again."
        ),
    }
}

/// What one kill-switch invocation asked for (both `lead pause` and
/// `automations pause` build this; see `pause`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PauseArgs {
    pub kill_sessions: bool,
    pub json: bool,
}

impl PauseArgs {
    /// `lead pause` kills sessions unless told to keep them.
    pub(crate) fn from_lead(keep_sessions: bool, json: bool) -> Self {
        Self {
            kill_sessions: !keep_sessions,
            json,
        }
    }
}

/// The truthful result of `pause`; `--json` prints it as is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct PauseOutcome {
    /// Everything requested took effect: the daemon set the flag and, when
    /// sessions were to be killed, it could read the roster and every kill
    /// succeeded.
    halted: bool,
    /// The pause flag is known to be set (by the daemon or by the local
    /// fallback). False after a failed remote halt, which cannot confirm it.
    flag_set: bool,
    /// Session ids the daemon reports killed.
    killed: Vec<String>,
    /// `connection_failed` (also when the remote selection could not be
    /// resolved, so nothing was sent), `daemon_response`, `outcome_unknown`,
    /// `kill_failed`, `roster_unreadable` or `flag_write_failed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// The session ids listed under `key` in an `automations.halt` reply.
fn reply_ids<'a>(reply: &'a serde_json::Value, key: &str) -> Vec<&'a str> {
    reply
        .get(key)
        .and_then(serde_json::Value::as_array)
        .map(|ids| ids.iter().filter_map(serde_json::Value::as_str).collect())
        .unwrap_or_default()
}

/// Outcome of a successful `automations.halt` reply.
fn outcome_from_reply(reply: &serde_json::Value, kill_sessions: bool) -> PauseOutcome {
    let unreadable = kill_sessions
        && reply
            .get("lanes_unreadable")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
    let survivors = reply_ids(reply, "kill_failed");
    let mut problems = Vec::new();
    if !survivors.is_empty() {
        problems.push(format!("could not kill sessions: {}", survivors.join(", ")));
    }
    if unreadable {
        problems.push(
            "dispatch roster unreadable; other automation sessions may still be running"
                .to_string(),
        );
    }
    let failure = if survivors.is_empty() {
        unreadable.then_some("roster_unreadable")
    } else {
        Some("kill_failed")
    };
    PauseOutcome {
        halted: failure.is_none(),
        flag_set: true,
        killed: reply_ids(reply, "killed")
            .into_iter()
            .map(str::to_string)
            .collect(),
        failure,
        error: (!problems.is_empty()).then(|| problems.join("; ")),
    }
}

/// Outcome after a failed local halt; `flag_write` is the local fallback's result.
fn outcome_from_failure(
    kind: HaltFailureKind,
    error: &anyhow::Error,
    flag_write: &Result<()>,
) -> PauseOutcome {
    let (failure, error) = match flag_write {
        Ok(()) => (kind.as_str(), format!("{error:#}")),
        Err(write) => (
            "flag_write_failed",
            format!("{error:#}; setting the flag failed: {write:#}"),
        ),
    };
    PauseOutcome {
        halted: false,
        flag_set: flag_write.is_ok(),
        killed: Vec::new(),
        failure: Some(failure),
        error: Some(error),
    }
}

/// Outcome after a failed halt on a remote server, or a selection that could
/// not be resolved. The document prints the outermost message of `error`.
fn remote_failure_outcome(kind: HaltFailureKind, error: &anyhow::Error) -> PauseOutcome {
    PauseOutcome {
        halted: false,
        flag_set: false,
        killed: Vec::new(),
        failure: Some(kind.as_str()),
        error: Some(error.to_string()),
    }
}

/// The process exit code an outcome stands for.
fn pause_exit_code(outcome: &PauseOutcome) -> i32 {
    if outcome.halted {
        super::EXIT_OK
    } else if outcome.flag_set {
        super::EXIT_KILL_SWITCH_INCOMPLETE
    } else {
        super::EXIT_ERROR
    }
}

/// What the operator reads on exit 3.
const INCOMPLETE_MESSAGE: &str = "automations kill switch incomplete: the pause flag is set, but the halt was not confirmed; sessions or validations may still be running. Check `thegn lead status` and run the pause command again.";

/// What the operator reads on exit 1.
const NOT_SET_MESSAGE: &str = "automations kill switch NOT set: automations are NOT paused, because the pause flag could not be written. Check `thegn doctor` and run the pause command again.";

/// Print the `--json` document and turn the outcome into the exit status.
/// `write_error` is why the local flag write failed; it stays in the chain so
/// `main()` still recognises typed state errors.
fn finish_pause(
    outcome: &PauseOutcome,
    json: bool,
    write_error: Option<anyhow::Error>,
) -> Result<()> {
    if json {
        super::emit_json(outcome)?;
    }
    match pause_exit_code(outcome) {
        super::EXIT_OK => Ok(()),
        super::EXIT_KILL_SWITCH_INCOMPLETE => Err(anyhow::Error::new(super::KillSwitchIncomplete)
            .context(crate::PublicRefusal(INCOMPLETE_MESSAGE.into()))),
        _ => Err(write_error
            .unwrap_or_else(|| anyhow::anyhow!("pause flag not set"))
            .context(crate::PublicRefusal(NOT_SET_MESSAGE.into()))),
    }
}

/// The automations kill switch, behind both `lead pause` and
/// `automations pause`.
pub(crate) fn pause(args: PauseArgs) -> Result<()> {
    let remote = match selected_remote() {
        Ok(remote) => remote,
        Err(error) => {
            // Nothing was sent, and falling back to this machine would halt the
            // wrong one.
            let message = format!("automations were NOT paused: {error}");
            let error = error.context(crate::PublicRefusal(message));
            if args.json {
                super::emit_json(&remote_failure_outcome(
                    HaltFailureKind::ConnectionFailed,
                    &error,
                ))?;
            }
            return Err(error);
        }
    };
    let server = server_label(remote.as_ref());
    let reply = call_daemon_split(
        remote.as_ref(),
        "/v1/automations/halt",
        serde_json::json!({ "keep_sessions": !args.kill_sessions }),
    );
    let (kind, error) = match reply {
        Ok(Ok(reply)) => {
            if !args.json {
                thegn_core::outln!("server: {server}");
                for line in format_halt(&reply) {
                    thegn_core::outln!("{line}");
                }
            }
            let outcome = outcome_from_reply(&reply, args.kill_sessions);
            return finish_pause(&outcome, args.json, None);
        }
        Ok(Err(error)) => (classify_halt_failure(&error, false), error),
        Err(error) => (classify_halt_failure(&error, true), error),
    };
    if remote.is_some() {
        let error = remote_halt_error(kind, &server, &error);
        if args.json {
            super::emit_json(&remote_failure_outcome(kind, &error))?;
        }
        let public = crate::PublicRefusal(remote_halt_refusal(kind, &server));
        return Err(error.context(public));
    }
    // Still set the flag so the UI-process runtime and every executor
    // refuse from here on.
    tracing::warn!(
        target: "thegn::automation",
        error = %thegn_core::msg::terminal_safe(&format!("{error:#}")),
        failure = ?kind,
        "automations.halt did not succeed; setting the pause flag directly"
    );
    let flag_write = thegn_core::db::Db::open()
        .and_then(|db| thegn_core::automation_control::set_paused(&db, true));
    if flag_write.is_ok() && !args.json {
        thegn_core::outln!("server: {server}");
        thegn_core::outln!("{}", halt_fallback_message(kind, &error));
    }
    let outcome = outcome_from_failure(kind, &error, &flag_write);
    finish_pause(&outcome, args.json, flag_write.err())
}

/// Remove terminal controls and Unicode format characters from one display
/// field, leaving ordinary text unchanged.
fn plain_field(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() && !thegn_core::pipeline_report::is_format_control(*c))
        .collect()
}

/// Make one embedded error a single terminal-safe line: replace terminal
/// controls and format characters, and remove line breaks/tabs so a remote
/// error cannot forge another status row.
fn single_line_field(s: &str) -> String {
    plain_field(&thegn_core::msg::terminal_safe(s))
}

/// What `pause` prints from the `automations.halt` reply.
fn format_halt(reply: &serde_json::Value) -> Vec<String> {
    let mut out = vec!["automations paused".to_string()];
    let kept = reply
        .get("kept_sessions")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let lanes_unreadable = reply
        .get("lanes_unreadable")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let killed: Vec<String> = reply_ids(reply, "killed")
        .into_iter()
        .map(plain_field)
        .collect();
    let survivors: Vec<String> = reply_ids(reply, "kill_failed")
        .into_iter()
        .map(plain_field)
        .collect();
    if kept {
        out.push(
            "sessions left running; `thegn automations pause --kill-sessions` kills them".into(),
        );
    } else if !killed.is_empty() {
        out.push(format!(
            "killed {} session{}: {}",
            killed.len(),
            if killed.len() == 1 { "" } else { "s" },
            killed.join(", ")
        ));
    } else if survivors.is_empty() {
        out.push(if lanes_unreadable {
            "no identified automation or Lead-opened sessions were running".into()
        } else {
            "no automation or Lead-opened sessions were running".into()
        });
    }
    if !survivors.is_empty() {
        out.push(format!(
            "could not kill {} session{}, still running: {}",
            survivors.len(),
            if survivors.len() == 1 { "" } else { "s" },
            survivors.join(", ")
        ));
    }
    if !kept && lanes_unreadable {
        out.push(
            "dispatch roster unreadable; other automation sessions may still be running".into(),
        );
    }
    let cancelled = reply
        .get("validations_cancelled")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    out.push(format!("cancelled {cancelled} executor validation(s)"));
    if let Some(note) = reply
        .get("headless_lead_turn")
        .and_then(serde_json::Value::as_str)
    {
        out.push(format!("note: {}", plain_field(note)));
    }
    out.push(
        "resume with `thegn automations resume` (or `thegn lead resume`; the Lead cannot resume)"
            .into(),
    );
    out
}

pub(crate) fn resume() -> Result<()> {
    let remote = selected_remote()?;
    let server = server_label(remote.as_ref());
    let reply = call_daemon(
        remote.as_ref(),
        "/v1/automations/resume",
        serde_json::json!({}),
    );
    if let Err(error) = reply {
        if remote.is_none() {
            return Err(error.context(format!("automations.resume on {server}")));
        }
        // Flattened: `main()` reads a typed transport error as this machine's,
        // and a broken pipe as a closed terminal (exit 0).
        let detail = single_line_field(&format!("{error:#}"));
        let public = crate::PublicRefusal(format!(
            "{server} did not confirm the resume; automations there may still be paused. Check \
             that the server is reachable and that the token has the admin scope, then run the \
             resume command again."
        ));
        return Err(
            anyhow::anyhow!("automations.resume failed on {server}: {detail}").context(public),
        );
    }
    thegn_core::outln!("server: {server}");
    thegn_core::outln!("automations resumed");
    thegn_core::outln!("sessions the kill switch stopped are not restarted");
    Ok(())
}

/// One live lane row. A remote server lists every launcher's lanes and does
/// not say which rule started one, so `rule` and `autonomy` are `None` there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct LaneView {
    id: i64,
    issue_id: String,
    stage: Option<String>,
    status: String,
    rule: Option<String>,
    autonomy: Option<String>,
}

/// One pending approval request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
struct PendingView {
    issue_id: String,
    stage: String,
    commit_sha: String,
    #[serde(default)]
    message: String,
    /// The server's own trusted description; empty when unverified.
    #[serde(default, skip_serializing)]
    description: String,
}

/// Everything `status` prints. A section that could not be read carries its
/// error instead of a value, so a partial answer never looks like "none".
#[derive(Debug, Clone, PartialEq, Eq)]
struct StatusView {
    /// The remote server this describes; `None` for this machine.
    server: Option<String>,
    lead: Result<LeadStatusView, String>,
    paused: Result<bool, String>,
    /// `None` when the remote server did not report them.
    limits: Option<Budgets>,
    usage: Result<BudgetUsage, String>,
    pending_approvals: Result<Vec<PendingView>, String>,
    lanes: Result<Vec<LaneView>, String>,
    /// The remote server cut its roster short.
    lanes_truncated: bool,
}

/// The JSON shape of `status --json`: each section is either its value or
/// `{"error": ...}`.
fn status_json(v: &StatusView) -> serde_json::Value {
    fn part<T: Serialize>(r: &Result<T, String>) -> serde_json::Value {
        match r {
            Ok(v) => serde_json::to_value(v).unwrap_or(serde_json::Value::Null),
            Err(e) => serde_json::json!({ "error": e }),
        }
    }
    // A remote server does not report the all-launcher count.
    let all_lanes = |u: &BudgetUsage| v.server.is_none().then_some(u.all_lanes);
    serde_json::json!({
        "server": v.server,
        "lead": match &v.lead {
            Ok(value) => serde_json::to_value(value).unwrap_or(serde_json::Value::Null),
            Err(error) => serde_json::json!({ "error": error }),
        },
        "paused": part(&v.paused),
        "budget": {
            "max_concurrent_lanes": v.limits.map(|l| l.max_concurrent_lanes),
            "max_spawns_per_day": v.limits.map(|l| l.max_spawns_per_day),
            "usage": match &v.usage {
                Ok(u) => serde_json::json!({
                    "active_lanes": u.active_lanes,
                    "all_lanes": all_lanes(u),
                    "spawns_24h": u.spawns_24h,
                }),
                Err(e) => serde_json::json!({ "error": e }),
            },
        },
        "pending_approvals": part(&v.pending_approvals),
        "lanes": part(&v.lanes),
        "lanes_truncated": v.lanes_truncated,
    })
}

/// The human `status` text.
fn format_status(v: &StatusView) -> Vec<String> {
    let mut out = Vec::new();
    out.push(match &v.lead {
        Ok(lead) => {
            let mut line = format!(
                "lead: {}",
                thegn_core::lead_bar::LeadState::from_token(&lead.state).word()
            );
            if lead.tab_sessions > 0 {
                line.push_str(&format!(" ({} tabs)", lead.tab_sessions));
            }
            if lead.headless_running {
                line.push_str(" headless turn running");
            }
            if let Some(last) = &lead.last {
                line.push_str(&format!(", last: {}", plain_field(last)));
            }
            line
        }
        Err(error) => format!("lead: unavailable ({})", single_line_field(error)),
    });
    out.push(match &v.paused {
        Ok(true) => "automations: PAUSED (resume with `thegn lead resume`)".into(),
        Ok(false) => "automations: running".into(),
        Err(e) => format!("automations: unknown ({})", single_line_field(e)),
    });
    let limit = |of: fn(&Budgets) -> u32| {
        v.limits
            .as_ref()
            .map_or_else(|| "?".to_string(), |l| of(l).to_string())
    };
    match &v.usage {
        Ok(u) => {
            out.push(format!(
                "lanes:  {} of {} active ([automations] max_concurrent_lanes)",
                u.active_lanes,
                limit(|l| l.max_concurrent_lanes)
            ));
            if v.server.is_none() {
                out.push(format!(
                    "all lanes: {} occupied (live sessions, every launcher)",
                    u.all_lanes
                ));
            }
            out.push(format!(
                "spawns: {} of {} in the last 24 h ([automations] max_spawns_per_day)",
                u.spawns_24h,
                limit(|l| l.max_spawns_per_day)
            ));
        }
        Err(e) => out.push(format!(
            "budget: unreadable ({}); new lanes are refused",
            single_line_field(e)
        )),
    }
    match &v.pending_approvals {
        Ok(p) if p.is_empty() => out.push("pending approvals: none".into()),
        Ok(p) => {
            out.push(format!("pending approvals: {}", p.len()));
            for a in p {
                let sha: String = plain_field(&a.commit_sha).chars().take(7).collect();
                out.push(format!(
                    "  {} {} {}  {}",
                    plain_field(&a.issue_id),
                    plain_field(&a.stage),
                    sha,
                    a.message
                        .chars()
                        .filter(|c| {
                            !c.is_control() && !thegn_core::pipeline_report::is_format_control(*c)
                        })
                        .take(160)
                        .collect::<String>()
                ));
            }
        }
        Err(e) => out.push(format!(
            "pending approvals: unavailable ({})",
            single_line_field(e)
        )),
    }
    let lanes_title = if v.server.is_some() {
        "live lanes (every launcher)"
    } else {
        "live automation lanes"
    };
    match &v.lanes {
        Ok(l) if l.is_empty() => out.push(format!("{lanes_title}: none")),
        Ok(l) => {
            let cut = if v.lanes_truncated {
                " (list may be incomplete)"
            } else {
                ""
            };
            out.push(format!("{lanes_title}: {}{cut}", l.len()));
            for lane in l {
                let stage = lane
                    .stage
                    .as_deref()
                    .map(plain_field)
                    .unwrap_or_else(|| "-".to_string());
                let autonomy = lane
                    .autonomy
                    .as_deref()
                    .map(plain_field)
                    .unwrap_or_else(|| "-".to_string());
                let rule = lane
                    .rule
                    .as_deref()
                    .map(plain_field)
                    .unwrap_or_else(|| "-".to_string());
                out.push(format!(
                    "  #{} {} {} {} rule={} autonomy={}",
                    lane.id,
                    plain_field(&lane.issue_id),
                    stage,
                    plain_field(&lane.status),
                    rule,
                    autonomy
                ));
            }
        }
        Err(e) => out.push(format!(
            "{lanes_title}: unavailable ({})",
            single_line_field(e)
        )),
    }
    out
}

/// Active dispatch rows that carry an automation rule.
fn live_lanes(db: &thegn_core::db::Db) -> Result<Vec<LaneView>> {
    use thegn_core::store::NotificationStore;
    const ACTIVE: [thegn_core::issue::AgentDispatchStatus; 5] = [
        thegn_core::issue::AgentDispatchStatus::Queued,
        thegn_core::issue::AgentDispatchStatus::Spawning,
        thegn_core::issue::AgentDispatchStatus::Running,
        thegn_core::issue::AgentDispatchStatus::WaitingHuman,
        thegn_core::issue::AgentDispatchStatus::PrOpen,
    ];
    let (rows, truncated) =
        db.list_roster_dispatches_newest_first(&ACTIVE, thegn_core::db::Db::ROSTER_ACTIVE_LIMIT)?;
    if truncated {
        anyhow::bail!(
            "active dispatch roster exceeds the safety limit of {} rows",
            thegn_core::db::Db::ROSTER_ACTIVE_LIMIT
        );
    }
    let mut out = Vec::new();
    for row in rows {
        if !row.occupies_lane() {
            continue;
        }
        let (autonomy, rule) = db.dispatch_automation(row.id)?;
        if rule.is_some() {
            out.push(LaneView {
                id: row.id,
                issue_id: row.issue_id,
                stage: row.stage,
                status: row.status.as_str().to_string(),
                rule,
                autonomy,
            });
        }
    }
    Ok(out)
}

fn pending_from_reply(reply: &serde_json::Value) -> Result<Vec<PendingView>> {
    serde_json::from_value(
        reply
            .get("pending")
            .cloned()
            .unwrap_or_else(|| serde_json::json!([])),
    )
    .context("decode pending approvals")
}

/// Say how to get the grant when the server refused `topic` to this pairing:
/// user-level topics such as `lead` need one whatever the token's scopes.
fn explain_topic_refusal(error: anyhow::Error, topic: &TopicId) -> anyhow::Error {
    use thegn_svc::control::{ControlErrorCode, client::ControlRequestError};
    let refused = error.chain().any(|cause| {
        cause
            .downcast_ref::<ControlRequestError>()
            .is_some_and(|e| e.code() == Some(ControlErrorCode::ForbiddenTopic))
    });
    if !refused {
        return error;
    }
    error.context(crate::PublicRefusal(format!(
        "this pairing may not read the {topic} view; pair again with a code from \
         `thegn pair new --scope admin --allow-topic {topic}` run on that server"
    )))
}

/// One view topic's body from a remote server. A stale body (a persisted one,
/// served because no build finished in time) is an error: it can be of any age.
/// A body that is not stale can still trail a flag write briefly: `halt`,
/// `pause` and `resume` poke the `lead` topic, but its rebuild is asynchronous
/// and paced at one second.
async fn remote_view<T: serde::de::DeserializeOwned>(
    client: &ControlClient,
    topic: &TopicId,
) -> Result<T> {
    let reply = client
        .view_get(topic)
        .await
        .map_err(|error| explain_topic_refusal(error, topic))?;
    if reply.stale {
        return Err(crate::public_refusal(format!(
            "the server could only return an outdated {topic} view; try again"
        )));
    }
    serde_json::from_value(reply.body).with_context(|| format!("invalid {topic} view"))
}

/// The occupied lanes in a remote server's roster, and whether it was cut.
fn remote_lanes(view: PipelineView) -> Result<(Vec<LaneView>, bool)> {
    let truncated = view.truncated;
    let lanes: Vec<LaneView> = view
        .rows
        .into_iter()
        .filter(|row| thegn_core::issue::AgentDispatchStatus::parse(&row.status).holds_slot())
        .map(|row| LaneView {
            id: row.id,
            issue_id: row.issue,
            stage: Some(row.stage),
            status: row.status,
            rule: None,
            autonomy: None,
        })
        .collect();
    // An empty cut list must not read as "no lanes".
    anyhow::ensure!(
        !(truncated && lanes.is_empty()),
        "the server cut its dispatch roster short and listed no live lane"
    );
    Ok((lanes, truncated))
}

/// `status` for a remote server: every section comes from that server. An
/// unreadable Lead view (it holds the pause flag and the budgets) fails the
/// verb; the other sections carry their own errors.
async fn remote_status(client: &ControlClient, server: String) -> Result<StatusView> {
    let lead: LeadStatusView = remote_view(client, &TopicId::Lead).await?;
    let unreported = || {
        lead.error
            .clone()
            .unwrap_or_else(|| "not reported by the server".to_string())
    };
    let (limits, usage) = match (lead.lanes, lead.spawns) {
        (Some(lanes), Some(spawns)) => (
            Some(Budgets {
                max_concurrent_lanes: lanes.limit,
                max_spawns_per_day: spawns.limit,
            }),
            Ok(BudgetUsage {
                active_lanes: lanes.used,
                // Not in the view; the output leaves it out for a remote server.
                all_lanes: 0,
                spawns_24h: spawns.used,
            }),
        ),
        _ => (None, Err(unreported())),
    };
    let paused = lead.paused.ok_or_else(unreported);
    let pending_approvals = client
        .call_raw("POST", "/v1/approvals/list", Some(serde_json::json!({})))
        .await
        .and_then(|reply| pending_from_reply(&reply))
        .map(|mut pending| {
            // Show the server's trusted description, never the requester's
            // (Lead-controlled) free text.
            for p in &mut pending {
                p.message = if p.description.is_empty() {
                    let sha: String = p.commit_sha.chars().take(7).collect();
                    format!("unverified request: {} {} @ {sha}", p.issue_id, p.stage)
                } else {
                    p.description.clone()
                };
            }
            pending
        })
        .map_err(|e| format!("{e:#}"));
    let roster = remote_view::<PipelineView>(client, &TopicId::Pipeline)
        .await
        .and_then(remote_lanes);
    let (lanes, lanes_truncated) = match roster {
        Ok((lanes, truncated)) => (Ok(lanes), truncated),
        Err(e) => (Err(format!("{e:#}")), false),
    };
    Ok(StatusView {
        server: Some(server),
        lead: Ok(lead),
        paused,
        limits,
        usage,
        pending_approvals,
        lanes,
        lanes_truncated,
    })
}

/// What the operator reads after a failed remote `status`: our own refusal text
/// when there is one, else fixed advice, never the server's error text.
fn remote_status_refusal(server: &str, error: &anyhow::Error) -> String {
    match error.downcast_ref::<crate::PublicRefusal>() {
        Some(refusal) => format!("cannot read Lead status from {server}: {refusal}"),
        None => format!(
            "cannot read Lead status from {server}; check that the server is reachable and that \
             its token is still valid, then retry"
        ),
    }
}

fn status(cfg: &Config, json: bool) -> Result<()> {
    let remote = selected_remote()?;
    let server = server_label(remote.as_ref());
    let view = match remote {
        Some(addr) => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            rt.block_on(async {
                let client = crate::automation_executor::operator_client(Some(&addr)).await?;
                remote_status(&client, server.clone()).await
            })
            .map_err(|e| {
                let public = crate::PublicRefusal(remote_status_refusal(&server, &e));
                let detail = single_line_field(&format!("{e:#}"));
                anyhow::anyhow!("cannot read Lead status from {server}: {detail}").context(public)
            })?
        }
        None => local_status(cfg),
    };
    if json {
        return super::emit_json(&status_json(&view));
    }
    thegn_core::outln!("server: {server}");
    for line in format_status(&view) {
        thegn_core::outln!("{line}");
    }
    Ok(())
}

/// `status` for this machine: the DB, plus the local daemon when it is up.
fn local_status(cfg: &Config) -> StatusView {
    use thegn_core::store::{AutomationStore, WorkspaceStore};
    let limits = Budgets::from_config(&cfg.effective_automations());
    let err = |e: anyhow::Error| format!("{e:#}");
    let db = thegn_core::db::Db::open().map_err(err);
    let (paused, usage, lanes) = match &db {
        Ok(db) => (
            db.get_ui_state(
                thegn_core::automation_control::SCOPE,
                thegn_core::automation_control::PAUSED_KEY,
            )
            .map(|v| v.is_some_and(|v| v == "1"))
            .map_err(err),
            db.automation_budget_usage(thegn_core::util::now_ms())
                .map_err(err),
            live_lanes(db).map_err(err),
        ),
        Err(e) => (Err(e.clone()), Err(e.clone()), Err(e.clone())),
    };
    let mut pending_approvals = call_daemon(None, "/v1/approvals/list", serde_json::json!({}))
        .and_then(|reply| pending_from_reply(&reply))
        .map_err(err);
    // Show the trusted description, never the requester's (Lead-controlled)
    // free text.
    if let (Ok(db), Ok(pending)) = (&db, &mut pending_approvals) {
        for p in pending.iter_mut() {
            p.message =
                crate::daemon::approval_effects::describe(db, &p.issue_id, &p.stage, &p.commit_sha);
        }
    }
    StatusView {
        server: None,
        lead: daemon_lead_view(cfg),
        paused,
        limits: Some(limits),
        usage,
        pending_approvals,
        lanes,
        lanes_truncated: false,
    }
}

/// How often `log --follow` looks for new calls, and how many it reads at once.
// mechanism: one small local read per tick; a second is live enough to watch
const FOLLOW_POLL: std::time::Duration = std::time::Duration::from_secs(1);
const FOLLOW_BATCH: usize = 500;

fn log(json: bool, follow: bool, limit: usize) -> Result<()> {
    let db = thegn_core::db::Db::open()?;
    // With `--limit 0` a follow still starts after the newest recorded call.
    let mut seen = db.lead_events(0, 1)?.first().map_or(0, |row| row.id);
    let mut rows = db.lead_events(0, limit)?;
    loop {
        for row in rows.iter().rev() {
            seen = seen.max(row.id);
            if json {
                super::emit_json_record(row)?;
            } else {
                thegn_core::outln!("{}", format_log_line(row));
            }
        }
        if !follow {
            return Ok(());
        }
        std::thread::sleep(FOLLOW_POLL);
        rows = db.lead_events(seen, FOLLOW_BATCH)?;
    }
}

/// One `lead log` text line: local time, Lead tab, what it did, and what it was
/// told when the call was refused or failed.
fn format_log_line(row: &LeadEventRow) -> String {
    use chrono::TimeZone as _;
    let at = chrono::Local
        .timestamp_millis_opt(row.at_ms)
        .single()
        .map_or_else(
            || "-".to_string(),
            |at| at.format("%Y-%m-%d %H:%M:%S").to_string(),
        );
    let mut line = format!(
        "{at}  {}  {}",
        single_line_field(&row.label),
        thegn_core::lead_events::describe(&row.capability, &row.resource, &row.outcome)
    );
    if let Some(refusal) = &row.refusal {
        line.push_str(&format!("  ({})", single_line_field(refusal)));
    }
    line
}

fn daemon_lead_view(cfg: &Config) -> Result<thegn_core::view::LeadStatusView, String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    rt.block_on(async {
        let handle = crate::control_handle::open_for_cli(cfg)
            .await
            .map_err(|_| "daemon not running".to_string())?;
        let reply = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            handle.view_get(&thegn_core::view::TopicId::Lead),
        )
        .await
        .map_err(|_| "lead view timed out".to_string())?
        .map_err(|error| error.to_string())?;
        serde_json::from_value(reply.body).map_err(|error| format!("invalid lead view: {error}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(clap::Parser)]
    struct Cli {
        #[command(subcommand)]
        action: Action,
    }

    fn parse(args: &[&str]) -> Result<Action, clap::Error> {
        use clap::Parser;
        Cli::try_parse_from(std::iter::once("x").chain(args.iter().copied())).map(|c| c.action)
    }

    #[test]
    fn lead_arg_parsing() {
        assert!(matches!(
            parse(&["pause"]).unwrap(),
            Action::Pause {
                keep_sessions: false,
                json: false
            }
        ));
        assert!(matches!(
            parse(&["pause", "--keep-sessions"]).unwrap(),
            Action::Pause {
                keep_sessions: true,
                json: false
            }
        ));
        assert!(matches!(parse(&["resume"]).unwrap(), Action::Resume));
        assert!(matches!(
            parse(&["status"]).unwrap(),
            Action::Status { json: false }
        ));
        assert!(matches!(
            parse(&["status", "--json"]).unwrap(),
            Action::Status { json: true }
        ));
        assert!(matches!(
            parse(&["log"]).unwrap(),
            Action::Log {
                json: false,
                follow: false,
                limit: 50
            }
        ));
        assert!(matches!(
            parse(&["log", "--follow", "--json", "--limit", "5"]).unwrap(),
            Action::Log {
                json: true,
                follow: true,
                limit: 5
            }
        ));
        assert!(matches!(
            parse(&["login"]).unwrap(),
            Action::Login { mcp: None }
        ));
        assert!(matches!(
            parse(&["login", "--mcp", "x"]).unwrap(),
            Action::Login { mcp: Some(ref s) } if s == "x"
        ));
        assert!(parse(&["login", "--mcp"]).is_err());
        assert!(parse(&["login", "--json"]).is_err());
        assert!(parse(&["resume", "--keep-sessions"]).is_err());
        assert!(matches!(
            parse(&["pause", "--json"]).unwrap(),
            Action::Pause {
                keep_sessions: false,
                json: true
            }
        ));
        assert!(parse(&["pause", "--kill-sessions"]).is_err());
        assert!(parse(&[]).is_err());
    }

    #[test]
    fn every_halt_failure_kind_maps_to_its_exit_code() {
        for (kind, name) in [
            (HaltFailureKind::ConnectionFailed, "connection_failed"),
            (HaltFailureKind::DaemonResponse, "daemon_response"),
            (HaltFailureKind::OutcomeUnknown, "outcome_unknown"),
        ] {
            let error = anyhow::anyhow!("halt failed");
            let flagged = outcome_from_failure(kind, &error, &Ok(()));
            assert!(!flagged.halted && flagged.flag_set, "{name}");
            assert_eq!(flagged.failure, Some(name));
            assert_eq!(
                pause_exit_code(&flagged),
                super::super::EXIT_KILL_SWITCH_INCOMPLETE
            );

            let write = Err(anyhow::anyhow!("read-only database"));
            let unset = outcome_from_failure(kind, &error, &write);
            assert!(!unset.halted && !unset.flag_set, "{name}");
            assert_eq!(unset.failure, Some("flag_write_failed"));
            assert!(
                unset
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("halt failed") && e.contains("read-only database"))
            );
            assert_eq!(pause_exit_code(&unset), super::super::EXIT_ERROR);
        }
    }

    #[test]
    fn halt_reply_maps_to_exit_code() {
        let done = outcome_from_reply(&serde_json::json!({ "killed": ["a"] }), true);
        assert!(done.halted && done.flag_set);
        assert_eq!(done.killed, ["a"]);
        assert_eq!(pause_exit_code(&done), super::super::EXIT_OK);

        let reply = serde_json::json!({ "killed": [], "lanes_unreadable": true });
        let partial = outcome_from_reply(&reply, true);
        assert_eq!(partial.failure, Some("roster_unreadable"));
        assert_eq!(
            pause_exit_code(&partial),
            super::super::EXIT_KILL_SWITCH_INCOMPLETE
        );
        // Nothing was to be killed, so an unreadable roster costs nothing.
        let kept = outcome_from_reply(&reply, false);
        assert_eq!(pause_exit_code(&kept), super::super::EXIT_OK);
    }

    #[test]
    fn a_failed_session_kill_is_not_halted() {
        let reply = serde_json::json!({ "killed": ["a"], "kill_failed": ["b", "c"] });
        let outcome = outcome_from_reply(&reply, true);
        assert!(!outcome.halted && outcome.flag_set);
        assert_eq!(outcome.killed, ["a"]);
        assert_eq!(outcome.failure, Some("kill_failed"));
        assert_eq!(
            outcome.error.as_deref(),
            Some("could not kill sessions: b, c")
        );
        assert_eq!(
            pause_exit_code(&outcome),
            super::super::EXIT_KILL_SWITCH_INCOMPLETE
        );
    }

    #[test]
    fn an_incomplete_halt_is_typed_for_exit_3_and_says_so() {
        let outcome = outcome_from_failure(
            HaltFailureKind::ConnectionFailed,
            &anyhow::anyhow!("halt failed"),
            &Ok(()),
        );
        let error = finish_pause(&outcome, false, None).unwrap_err();
        assert!(
            error
                .downcast_ref::<super::super::KillSwitchIncomplete>()
                .is_some()
        );
        assert_eq!(crate::user_error_message(&error), INCOMPLETE_MESSAGE);
    }

    fn finish_with_write_error(write: anyhow::Error) -> anyhow::Error {
        let write = Err(write);
        let outcome = outcome_from_failure(
            HaltFailureKind::ConnectionFailed,
            &anyhow::anyhow!("halt failed"),
            &write,
        );
        finish_pause(&outcome, false, write.err()).unwrap_err()
    }

    #[test]
    fn an_unwritten_flag_says_automations_are_not_paused() {
        let error = finish_with_write_error(anyhow::anyhow!("disk full"));
        assert!(
            error
                .downcast_ref::<super::super::KillSwitchIncomplete>()
                .is_none()
        );
        let message = crate::user_error_message(&error);
        assert!(message.contains("NOT set"), "{message}");
        assert!(!message.contains("disk full"), "{message}");
    }

    #[test]
    fn an_old_daemon_write_failure_is_still_detected() {
        let write = thegn_core::db::MigrationAccessError::OldSchemaInUse {
            database: std::path::PathBuf::from("/nonexistent/thegn.db"),
        };
        let error = finish_with_write_error(write.into());
        assert!(crate::stale_daemon::detect(&error).is_some());
    }

    #[test]
    fn pause_json_schema() {
        let ok = serde_json::to_value(outcome_from_reply(
            &serde_json::json!({ "killed": ["a"] }),
            true,
        ))
        .unwrap();
        assert_eq!(
            ok,
            serde_json::json!({ "halted": true, "flag_set": true, "killed": ["a"] })
        );
        let failed = serde_json::to_value(outcome_from_failure(
            HaltFailureKind::OutcomeUnknown,
            &anyhow::anyhow!("timed out"),
            &Ok(()),
        ))
        .unwrap();
        assert_eq!(
            failed,
            serde_json::json!({
                "halted": false,
                "flag_set": true,
                "killed": [],
                "failure": "outcome_unknown",
                "error": "timed out",
            })
        );
    }

    #[test]
    fn pause_and_resume_help_name_the_automations_verbs() {
        let cmd = <Cli as clap::CommandFactory>::command();
        let about = |name: &str| {
            cmd.find_subcommand(name)
                .unwrap()
                .get_about()
                .unwrap()
                .to_string()
        };
        assert!(about("pause").contains("thegn automations pause"));
        assert!(about("resume").contains("thegn automations resume"));
    }

    #[test]
    fn log_line_reads_in_words_and_cannot_forge_a_row() {
        let mut row = LeadEventRow {
            id: 1,
            at_ms: 1_000,
            pairing_id: "p1".into(),
            label: "lead:g/0".into(),
            capability: "workers.spawn".into(),
            resource: "/w/repo/x".into(),
            outcome: "ok".into(),
            refusal: None,
            args: None,
        };
        let line = format_log_line(&row);
        assert!(line.ends_with("  lead:g/0  opened worker x"), "{line}");

        row.outcome = "lead_confined".into();
        row.refusal = Some("lead-confined: no\nforged row".into());
        let line = format_log_line(&row);
        assert!(
            line.contains("refused: opened worker x  (lead-confined: no"),
            "{line}"
        );
        assert!(!line.contains('\n'), "{line}");
    }

    #[test]
    fn halt_reply_formatting() {
        let lines = format_halt(&serde_json::json!({
            "paused": true,
            "killed": ["s1", "s2"],
            "validations_cancelled": 1,
            "kept_sessions": false,
            "headless_lead_turn": "may still finish",
        }));
        assert_eq!(lines[0], "automations paused");
        assert!(lines.iter().any(|l| l == "killed 2 sessions: s1, s2"));
        assert!(lines.iter().any(|l| l.contains("cancelled 1 executor")));
        assert!(lines.iter().any(|l| l.contains("may still finish")));

        let kept = format_halt(&serde_json::json!({
            "paused": true, "killed": [], "validations_cancelled": 0, "kept_sessions": true,
        }));
        assert!(
            kept.iter()
                .any(|l| l.starts_with("sessions left running;") && l.contains("--kill-sessions"))
        );
        let survived = format_halt(&serde_json::json!({
            "paused": true,
            "killed": [],
            "kill_failed": ["s\u{1b}3"],
            "validations_cancelled": 0,
            "kept_sessions": false,
        }));
        assert!(
            survived
                .iter()
                .any(|l| l == "could not kill 1 session, still running: s3")
        );
        assert!(!survived.iter().any(|l| l.starts_with("no automation")));
        let none = format_halt(&serde_json::json!({
            "paused": true, "killed": [], "validations_cancelled": 0, "kept_sessions": false,
        }));
        assert!(none.iter().any(|l| l.starts_with("no automation")));
        let partial = format_halt(&serde_json::json!({
            "paused": true,
            "killed": [],
            "validations_cancelled": 0,
            "kept_sessions": false,
            "lanes_unreadable": true,
        }));
        assert!(
            partial
                .iter()
                .any(|line| line.contains("dispatch roster unreadable"))
        );
        assert!(
            partial
                .iter()
                .any(|line| line.contains("may still be running"))
        );
    }

    #[test]
    fn halt_failure_classification_matches_request_outcome_and_message() {
        let refused = anyhow::Error::new(thegn_svc::control::client::ControlRequestError::new(
            403,
            "admin scope required",
        ));
        let response_kind = classify_halt_failure(&refused, false);
        assert_eq!(response_kind, HaltFailureKind::DaemonResponse);
        let response = halt_fallback_message(response_kind, &refused);
        assert!(response.contains("automations.halt failed"), "{response}");
        assert!(
            response.contains("sessions may still be running"),
            "{response}"
        );

        let refused_socket = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "connect control endpoint /tmp/build-host-1/daemon.sock\x1b[31m",
        ));
        let connection_kind = classify_halt_failure(&refused_socket, false);
        assert_eq!(connection_kind, HaltFailureKind::ConnectionFailed);
        let connection = halt_fallback_message(connection_kind, &refused_socket);
        assert!(
            connection.contains("daemon connection failed"),
            "{connection}"
        );
        assert!(
            connection.contains("no sessions were stopped"),
            "{connection}"
        );
        assert!(
            connection.contains("/tmp/build-host-1/daemon.sock"),
            "{connection}"
        );
        assert!(!connection.contains('\u{1b}'), "{connection:?}");

        let timeout =
            anyhow::Error::new(thegn_svc::control::client::ControlBoundError::RequestTimeout);
        let unknown_kind = classify_halt_failure(&timeout, false);
        assert_eq!(unknown_kind, HaltFailureKind::OutcomeUnknown);
        let unknown = halt_fallback_message(unknown_kind, &timeout);
        assert!(unknown.contains("outcome unknown"), "{unknown}");
        assert!(
            unknown.contains("sessions may still be running"),
            "{unknown}"
        );

        let before_request = anyhow::anyhow!("no live daemon");
        assert_eq!(
            classify_halt_failure(&before_request, true),
            HaltFailureKind::ConnectionFailed
        );
    }

    fn view() -> StatusView {
        StatusView {
            server: None,
            lead: Err("daemon not running".into()),
            paused: Ok(true),
            limits: Some(Budgets {
                max_concurrent_lanes: 2,
                max_spawns_per_day: 12,
            }),
            usage: Ok(BudgetUsage {
                active_lanes: 1,
                all_lanes: 10,
                spawns_24h: 5,
            }),
            pending_approvals: Ok(vec![PendingView {
                issue_id: "linear:THE-1".into(),
                stage: "review".into(),
                commit_sha: "0123456789abcdef".into(),
                message: "land\nit".into(),
                description: String::new(),
            }]),
            lanes: Ok(vec![LaneView {
                id: 7,
                issue_id: "linear:THE-1".into(),
                stage: Some("code".into()),
                status: "running".into(),
                rule: Some("nightly".into()),
                autonomy: Some("review".into()),
            }]),
            lanes_truncated: false,
        }
    }

    #[test]
    fn status_and_halt_output_neutralize_format_controls() {
        let mut v = view();
        v.pending_approvals = Ok(vec![PendingView {
            issue_id: "linear:THE-1\u{202e}".into(),
            stage: "review".into(),
            commit_sha: "0123456789abcdef".into(),
            message: "land\u{202e}\x1b[31mit".into(),
            description: String::new(),
        }]);
        v.lanes = Ok(vec![LaneView {
            id: 1,
            issue_id: "linear:THE-\u{202e}1".into(),
            stage: Some("code\u{202e}".into()),
            status: "running\u{202e}".into(),
            rule: Some("night\u{202e}ly".into()),
            autonomy: Some("rev\u{202e}iew".into()),
        }]);
        for line in format_status(&v) {
            assert!(
                !line
                    .chars()
                    .any(|c| c.is_control() || thegn_core::pipeline_report::is_format_control(c)),
                "{line:?}"
            );
        }
        let halt = format_halt(&serde_json::json!({
            "paused": true,
            "killed": ["s1\u{202e}\x1b[31m"],
            "validations_cancelled": 0,
            "kept_sessions": false,
            "headless_lead_turn": "may\u{202e}\x1b[31m finish",
        }));
        for line in halt {
            assert!(
                !line
                    .chars()
                    .any(|c| c.is_control() || thegn_core::pipeline_report::is_format_control(c)),
                "{line:?}"
            );
        }

        // Error fields are embedded from daemon/remote text: newlines and tabs
        // must not split a line or forge another status row.
        let hostile_error = "denied\n  #7 linear:THE-1 code running rule=nightly\t\u{202e}\x1b[31m";
        let mut errors = view();
        errors.paused = Err(hostile_error.into());
        errors.usage = Err(hostile_error.into());
        errors.pending_approvals = Err(hostile_error.into());
        errors.lanes = Err(hostile_error.into());
        for line in format_status(&errors) {
            assert!(!line.contains(['\n', '\r', '\t']), "{line:?}");
            assert!(
                !line
                    .chars()
                    .any(|c| c.is_control() || thegn_core::pipeline_report::is_format_control(c)),
                "{line:?}"
            );
            assert!(!line.trim_start().starts_with("#7 "), "{line:?}");
        }
        let refused = anyhow::Error::new(thegn_svc::control::client::ControlRequestError::new(
            403,
            hostile_error,
        ));
        let fallback = halt_fallback_message(classify_halt_failure(&refused, false), &refused);
        assert!(!fallback.contains(['\n', '\r', '\t']), "{fallback:?}");
        assert!(
            !fallback
                .chars()
                .any(|c| c.is_control() || thegn_core::pipeline_report::is_format_control(c)),
            "{fallback:?}"
        );
    }

    #[test]
    fn status_formatting_shows_flag_budgets_approvals_and_lanes() {
        let lines = format_status(&view());
        assert_eq!(lines[0], "lead: unavailable (daemon not running)");
        assert!(lines[1].contains("PAUSED"), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("1 of 2 active")));
        assert!(lines.iter().any(|l| l.contains("all lanes: 10 occupied")));
        assert!(lines.iter().any(|l| l.contains("5 of 12 in the last 24 h")));
        assert!(lines.iter().any(|l| l == "pending approvals: 1"));
        assert!(
            lines
                .iter()
                .any(|l| l.contains("linear:THE-1 review 0123456  landit"))
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("#7 linear:THE-1 code running rule=nightly"))
        );
    }

    #[test]
    fn status_formatting_names_unreadable_sections() {
        let mut v = view();
        v.paused = Ok(false);
        v.usage = Err("db locked".into());
        v.pending_approvals = Err("daemon not running".into());
        v.lanes = Ok(vec![]);
        let lines = format_status(&v);
        assert_eq!(lines[0], "lead: unavailable (daemon not running)");
        assert_eq!(lines[1], "automations: running");
        assert!(
            lines
                .iter()
                .any(|l| l.contains("budget: unreadable (db locked)"))
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("pending approvals: unavailable (daemon not running)"))
        );
        assert!(lines.iter().any(|l| l == "live automation lanes: none"));
    }

    #[test]
    fn status_json_shape() {
        let mut v = view();
        v.pending_approvals = Err("down".into());
        let j = status_json(&v);
        assert_eq!(j["paused"], true);
        assert_eq!(j["lead"]["error"], "daemon not running");
        assert_eq!(j["budget"]["max_concurrent_lanes"], 2);
        assert_eq!(j["budget"]["usage"]["active_lanes"], 1);
        assert_eq!(j["budget"]["usage"]["all_lanes"], 10);
        assert_eq!(j["budget"]["usage"]["spawns_24h"], 5);
        assert_eq!(j["pending_approvals"]["error"], "down");
        assert_eq!(j["lanes"][0]["rule"], "nightly");
    }

    #[test]
    fn status_json_success_lead_has_the_dto_keys() {
        let mut v = view();
        v.lead = Ok(thegn_core::view::LeadStatusView::default());
        let lead = status_json(&v)["lead"].as_object().unwrap().clone();
        let dto = serde_json::to_value(thegn_core::view::LeadStatusView::default()).unwrap();
        let dto_keys: std::collections::BTreeSet<_> = dto.as_object().unwrap().keys().collect();
        let json_keys: std::collections::BTreeSet<_> = lead.keys().collect();
        assert_eq!(json_keys, dto_keys);
    }

    #[test]
    fn status_formatting_shows_the_lead_line() {
        let mut v = view();
        v.lead = Ok(thegn_core::view::LeadStatusView {
            state: "working".into(),
            tab_sessions: 2,
            headless_running: true,
            last: Some("nightly: woke the Lead (running)".into()),
            ..Default::default()
        });
        assert_eq!(
            format_status(&v)[0],
            "lead: working (2 tabs) headless turn running, last: nightly: woke the Lead (running)"
        );
        v.lead = Err("daemon not running".into());
        assert_eq!(
            format_status(&v)[0],
            "lead: unavailable (daemon not running)"
        );
    }

    #[test]
    fn pending_decodes_from_the_approvals_list_reply() {
        let reply = serde_json::json!({
            "approvals": [],
            "pending": [{
                "issue_id": "linear:THE-2", "stage": "s", "commit_sha": "abc",
                "worktree": "/wt", "requested_at": 1, "notification_id": 3, "message": "m",
            }],
        });
        let p = pending_from_reply(&reply).unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].issue_id, "linear:THE-2");
        assert!(
            pending_from_reply(&serde_json::json!({}))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn lanes_list_only_occupied_rows_with_a_rule() {
        use thegn_core::issue::{AgentDispatchStatus, NewDispatch};
        use thegn_core::store::NotificationStore;
        let db = thegn_core::db::Db::open_memory().unwrap();
        assert!(live_lanes(&db).unwrap().is_empty());
        let put = |issue: &str, session: Option<&str>| {
            db.put_agent_dispatch(NewDispatch {
                issue_id: issue,
                worktree_path: "/wt",
                agent_name: "codex",
                stage: None,
                parent_id: None,
                session_id: session,
                artifact_path: None,
                chunk_path: None,
            })
            .unwrap()
        };
        let auto = put("linear:THE-1", Some("session-auto"));
        db.set_dispatch_automation(auto, "review", "nightly")
            .unwrap();
        let _manual = put("linear:THE-2", Some("session-manual"));
        let finished = put("linear:THE-3", None);
        db.set_dispatch_automation(finished, "merge", "nightly")
            .unwrap();
        db.update_dispatch_status(finished, AgentDispatchStatus::Done)
            .unwrap();
        let parked = put("linear:THE-4", Some("session-parked"));
        db.set_dispatch_automation(parked, "review", "nightly")
            .unwrap();
        db.update_dispatch_status(parked, AgentDispatchStatus::WaitingHuman)
            .unwrap();
        let pr_open = put("linear:THE-6", Some("session-pr-open"));
        db.set_dispatch_automation(pr_open, "review", "nightly")
            .unwrap();
        db.update_dispatch_status(pr_open, AgentDispatchStatus::PrOpen)
            .unwrap();
        let exited = put("linear:THE-5", Some("session-exited"));
        db.set_dispatch_automation(exited, "review", "nightly")
            .unwrap();
        db.conn_for_test()
            .execute(
                "UPDATE agent_dispatches SET exit_code=0 WHERE id=?1",
                rusqlite::params![exited],
            )
            .unwrap();
        let lanes = live_lanes(&db).unwrap();
        assert_eq!(lanes.len(), 1, "{lanes:?}");
        assert_eq!(lanes[0].id, auto);
        assert_eq!(lanes[0].rule.as_deref(), Some("nightly"));
        assert_eq!(lanes[0].autonomy.as_deref(), Some("review"));
    }

    /// A thegn server on a loopback port with its own in-memory DB, separate
    /// from the isolated local one.
    struct RemoteServer {
        _rt: tokio::runtime::Runtime,
        _root: tempfile::TempDir,
        svc: std::sync::Arc<crate::daemon::service::DaemonService>,
        origin: String,
    }

    impl RemoteServer {
        /// Start a server and select it in an isolated environment, with an
        /// admin token granted `allow_topics`. The environment is isolated
        /// before the service is built.
        fn start(allow_topics: &[&str]) -> (crate::testenv::IsolatedState, Self) {
            use std::sync::{Arc, Mutex};
            use thegn_core::control::{ScopeSet, TokenKind};
            use thegn_core::store::ControlStore;

            let mut minted = thegn_svc::control::auth::mint(
                TokenKind::Control,
                ScopeSet::parse("admin"),
                "lead remote test",
                None,
                None,
                0,
            );
            minted.row.allow_topics = allow_topics.iter().map(|t| (*t).to_string()).collect();
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let state_guard = crate::testenv::IsolatedState::with_env(&[
                ("THEGN_CONNECT", origin.as_str()),
                ("THEGN_CONNECT_TOKEN", minted.token.as_str()),
            ]);

            let root = tempfile::tempdir().unwrap();
            let svc = crate::daemon::service::DaemonService::new_in_process(
                crate::daemon::in_process::InProcessSeed {
                    config: Arc::new(Config::default()),
                    db: Arc::new(Mutex::new(thegn_core::db::Db::open_memory().unwrap())),
                    socket: root.path().join("ctl").join("c.sock"),
                    profile_root: root.path().join("profile"),
                },
            );
            svc.db.lock().unwrap().put_pairing(&minted.row).unwrap();
            let state = thegn_svc::control::http::ControlState {
                api: svc.clone(),
                store: svc.db.clone() as Arc<Mutex<dyn ControlStore + Send>>,
                shutdown: svc.shutdown.clone(),
                local_admin: false,
                daemon_euid: None,
                require_approval: false,
                server_label: "test thegn".into(),
                cors_origins: Vec::new(),
                event_streams: Default::default(),
                input_idempotency: Default::default(),
                lead_listener: false,
                lead_token_ttl_secs: 0,
                device_token_idle_secs: 0,
                device_token_max_secs: 0,
            };
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            rt.spawn(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                axum::serve(listener, thegn_svc::control::http::router(state))
                    .await
                    .unwrap();
            });
            let server = Self {
                _rt: rt,
                _root: root,
                svc,
                origin,
            };
            (state_guard, server)
        }

        fn paused(&self) -> bool {
            let db = self.svc.db.lock().unwrap();
            thegn_core::automation_control::paused_strict(&*db).unwrap()
        }

        fn status(&self) -> StatusView {
            let addr = selected_remote().unwrap().expect("a remote is selected");
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let client = crate::automation_executor::operator_client(Some(&addr)).await?;
                remote_status(&client, self.origin.clone()).await
            })
            .unwrap()
        }
    }

    fn local_paused() -> bool {
        let db = thegn_core::db::Db::open().unwrap();
        thegn_core::automation_control::paused_strict(&db).unwrap()
    }

    #[test]
    fn pause_resume_and_status_act_on_the_selected_server_only() {
        use thegn_core::store::NotificationStore;
        let (_state, server) = RemoteServer::start(&["lead"]);
        server
            .svc
            .db
            .lock()
            .unwrap()
            .put_agent_dispatch(thegn_core::issue::NewDispatch::new(
                "linear:THE-9",
                "/wt/remote",
                "codex",
            ))
            .unwrap();

        pause(PauseArgs::from_lead(true, false)).unwrap();
        assert!(server.paused(), "the selected server is paused");
        assert!(!local_paused(), "the local flag is untouched");

        let view = server.status();
        assert_eq!(view.paused, Ok(true));
        assert_eq!(
            view.limits,
            Some(Budgets::from_config(
                &Config::default().effective_automations()
            ))
        );
        let lanes = view.lanes.as_ref().unwrap();
        assert_eq!(lanes.len(), 1, "{lanes:?}");
        assert_eq!(lanes[0].issue_id, "linear:THE-9");
        let json = status_json(&view);
        assert_eq!(json["server"], server.origin.as_str());
        assert!(
            json["budget"]["usage"]["all_lanes"].is_null(),
            "an unreported count is not zero"
        );
        status(&Config::default(), true).unwrap();

        // Resume clears the server's flag, not the local one.
        {
            let db = thegn_core::db::Db::open().unwrap();
            thegn_core::automation_control::set_paused(&db, true).unwrap();
        }
        resume().unwrap();
        assert!(!server.paused());
        assert!(local_paused());
    }

    #[test]
    fn status_without_the_lead_topic_grant_says_how_to_get_it() {
        let (_state, server) = RemoteServer::start(&[]);
        pause(PauseArgs::from_lead(true, false)).unwrap();
        assert!(server.paused(), "pause needs only the admin scope");
        let error = status(&Config::default(), false).unwrap_err();
        let error = error
            .downcast_ref::<crate::PublicRefusal>()
            .expect("the terminal shows this error")
            .to_string();
        assert!(error.contains("--allow-topic lead"), "{error}");
        assert!(error.contains(&server.origin), "{error}");
        assert!(!local_paused());
    }

    #[test]
    fn an_unreachable_server_is_an_error_and_never_pauses_this_machine() {
        // Bind then drop, so nothing listens on the port.
        let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = gone.local_addr().unwrap().to_string();
        drop(gone);
        let _state = crate::testenv::IsolatedState::with_env(&[
            ("THEGN_CONNECT", addr.as_str()),
            ("THEGN_CONNECT_TOKEN", "tok"),
        ]);
        let error = pause(PauseArgs::from_lead(false, false))
            .unwrap_err()
            .to_string();
        assert!(error.contains("NOT paused"), "{error}");
        assert!(error.contains(&addr), "{error}");
        for error in [
            resume().unwrap_err(),
            status(&Config::default(), false).unwrap_err(),
        ] {
            let shown = error
                .downcast_ref::<crate::PublicRefusal>()
                .expect("the terminal shows this error")
                .to_string();
            assert!(shown.contains(&addr), "{shown}");
        }
        assert!(!local_paused());
    }

    #[test]
    fn a_selection_without_a_token_does_not_fall_back_to_this_machine() {
        let _state = crate::testenv::IsolatedState::with_env_unset(
            &[("THEGN_CONNECT", "http://127.0.0.1:1")],
            &["THEGN_CONNECT_TOKEN", "THEGN_CONNECT_TOKEN_FILE"],
        );
        assert!(pause(PauseArgs::from_lead(false, false)).is_err());
        assert!(!local_paused());
    }

    #[test]
    fn a_cut_remote_roster_never_reads_as_no_lanes() {
        let cut = PipelineView {
            rows: Vec::new(),
            truncated: true,
        };
        assert!(remote_lanes(cut).is_err());
        let (lanes, truncated) = remote_lanes(PipelineView::default()).unwrap();
        assert!(lanes.is_empty() && !truncated);
    }

    #[test]
    fn a_failed_remote_halt_never_reports_the_flag_as_set() {
        for kind in [
            HaltFailureKind::ConnectionFailed,
            HaltFailureKind::DaemonResponse,
            HaltFailureKind::OutcomeUnknown,
        ] {
            let error = remote_halt_error(kind, "build-host-1:7", &anyhow::anyhow!("down"));
            let outcome = remote_failure_outcome(kind, &error);
            assert_eq!(pause_exit_code(&outcome), super::super::EXIT_ERROR);
            let json = serde_json::to_value(&outcome).unwrap();
            assert_eq!(json["halted"], false);
            assert_eq!(json["flag_set"], false);
            assert_eq!(json["failure"], kind.as_str());
            assert!(
                json["error"].as_str().unwrap().contains("build-host-1:7"),
                "{json}"
            );
        }
    }

    #[test]
    fn public_remote_refusals_name_the_server_but_not_the_raw_error() {
        for (kind, claim) in [
            (HaltFailureKind::ConnectionFailed, "NOT paused"),
            (HaltFailureKind::DaemonResponse, "may still be running"),
            (HaltFailureKind::OutcomeUnknown, "may still be running"),
        ] {
            let text = remote_halt_refusal(kind, "build-host-1:7");
            assert!(text.contains("build-host-1:7"), "{text}");
            assert!(text.contains(claim), "{text}");
        }
        let text = remote_status_refusal("build-host-1:7", &anyhow::anyhow!("SENTINEL"));
        assert!(text.contains("build-host-1:7"), "{text}");
        assert!(!text.contains("SENTINEL"), "{text}");
        let origin = "http://user:SENTINEL@build-host-1".to_string();
        let text = selection_refusal(&crate::control_handle::SelectError::BadOrigin(origin));
        assert!(!text.contains("SENTINEL"), "{text}");
    }

    #[test]
    fn remote_halt_errors_are_one_safe_line() {
        let hostile = anyhow::anyhow!("denied\nautomations paused\x1b[31m");
        for kind in [
            HaltFailureKind::ConnectionFailed,
            HaltFailureKind::DaemonResponse,
            HaltFailureKind::OutcomeUnknown,
        ] {
            let line = remote_halt_error(kind, "build-host-1:7", &hostile).to_string();
            assert!(line.contains("build-host-1:7"), "{line:?}");
            assert!(!line.chars().any(char::is_control), "{line:?}");
        }
    }
}
