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
//! Both mutating verbs talk to the daemon the way `thegn automations` does
//! (`automation_executor::client`, the CLI's implicit-admin connection).
//! `status` reads the flag, budgets and lanes from the local DB and asks the
//! daemon only for pending approvals, so it still answers with the daemon
//! down. `log` prints the Lead's recorded control calls, also from the DB.

use anyhow::{Context, Result};
use serde::Serialize;
use thegn_core::automation_budget::{BudgetUsage, Budgets};
use thegn_core::config::Config;
use thegn_core::store::{LeadEventRow, LeadEventStore};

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

fn call_daemon(path: &'static str, body: serde_json::Value) -> Result<serde_json::Value> {
    call_daemon_split(path, body).and_then(|reply| reply)
}

/// Like `call_daemon`, but keeps "no daemon to talk to" (outer `Err`) apart
/// from "the daemon answered with an error" (inner `Err`).
fn call_daemon_split(
    path: &'static str,
    body: serde_json::Value,
) -> Result<Result<serde_json::Value>> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let client = crate::automation_executor::client().await?;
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
    /// The pause flag is set (by the daemon or by the local fallback).
    flag_set: bool,
    /// Session ids the daemon reports killed.
    killed: Vec<String>,
    /// `connection_failed`, `daemon_response`, `outcome_unknown`,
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
            "dispatch roster unreadable; other automation sessions may still be running".to_string(),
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

/// Outcome after a failed halt; `flag_write` is the local fallback's result.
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
        super::EXIT_KILL_SWITCH_INCOMPLETE => {
            Err(anyhow::Error::new(super::KillSwitchIncomplete)
                .context(crate::PublicRefusal(INCOMPLETE_MESSAGE.into())))
        }
        _ => Err(write_error
            .unwrap_or_else(|| anyhow::anyhow!("pause flag not set"))
            .context(crate::PublicRefusal(NOT_SET_MESSAGE.into()))),
    }
}

/// The automations kill switch, behind both `lead pause` and
/// `automations pause`.
pub(crate) fn pause(args: PauseArgs) -> Result<()> {
    let reply = call_daemon_split(
        "/v1/automations/halt",
        serde_json::json!({ "keep_sessions": !args.kill_sessions }),
    );
    let (kind, error) = match reply {
        Ok(Ok(reply)) => {
            if !args.json {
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
    call_daemon("/v1/automations/resume", serde_json::json!({})).context("automations.resume")?;
    thegn_core::outln!("automations resumed");
    thegn_core::outln!("sessions the kill switch stopped are not restarted");
    Ok(())
}

/// One live automation lane row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct LaneView {
    id: i64,
    issue_id: String,
    stage: Option<String>,
    status: String,
    rule: String,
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
}

/// Everything `status` prints. A section that could not be read carries its
/// error instead of a value, so a partial answer never looks like "none".
#[derive(Debug, Clone, PartialEq, Eq)]
struct StatusView {
    lead: Result<thegn_core::view::LeadStatusView, String>,
    paused: Result<bool, String>,
    limits: Budgets,
    usage: Result<BudgetUsage, String>,
    pending_approvals: Result<Vec<PendingView>, String>,
    lanes: Result<Vec<LaneView>, String>,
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
    serde_json::json!({
        "lead": match &v.lead {
            Ok(value) => serde_json::to_value(value).unwrap_or(serde_json::Value::Null),
            Err(error) => serde_json::json!({ "error": error }),
        },
        "paused": part(&v.paused),
        "budget": {
            "max_concurrent_lanes": v.limits.max_concurrent_lanes,
            "max_spawns_per_day": v.limits.max_spawns_per_day,
            "usage": match &v.usage {
                Ok(u) => serde_json::json!({
                    "active_lanes": u.active_lanes,
                    "all_lanes": u.all_lanes,
                    "spawns_24h": u.spawns_24h,
                }),
                Err(e) => serde_json::json!({ "error": e }),
            },
        },
        "pending_approvals": part(&v.pending_approvals),
        "lanes": part(&v.lanes),
    })
}

/// The human `status` text.
fn format_status(v: &StatusView) -> Vec<String> {
    let mut out = Vec::new();
    out.push(match &v.lead {
        Ok(lead) => {
            let mut line = format!("lead: {}", thegn_core::lead_bar::LeadState::from_token(&lead.state).word());
            if lead.tab_sessions > 0 { line.push_str(&format!(" ({} tabs)", lead.tab_sessions)); }
            if lead.headless_running { line.push_str(" headless turn running"); }
            if let Some(last) = &lead.last { line.push_str(&format!(", last: {}", plain_field(last))); }
            line
        }
        Err(error) => format!("lead: unavailable ({})", single_line_field(error)),
    });
    out.push(match &v.paused {
        Ok(true) => "automations: PAUSED (resume with `thegn lead resume`)".into(),
        Ok(false) => "automations: running".into(),
        Err(e) => format!("automations: unknown ({})", single_line_field(e)),
    });
    match &v.usage {
        Ok(u) => {
            out.push(format!(
                "lanes:  {} of {} active ([automations] max_concurrent_lanes)",
                u.active_lanes, v.limits.max_concurrent_lanes
            ));
            out.push(format!(
                "all lanes: {} occupied (every launcher; not budgeted)",
                u.all_lanes
            ));
            out.push(format!(
                "spawns: {} of {} in the last 24 h ([automations] max_spawns_per_day)",
                u.spawns_24h, v.limits.max_spawns_per_day
            ));
        }
        Err(e) => out.push(format!(
            "budget: unreadable ({}); automation spawns are refused",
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
                            !c.is_control()
                                && !thegn_core::pipeline_report::is_format_control(*c)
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
    match &v.lanes {
        Ok(l) if l.is_empty() => out.push("live automation lanes: none".into()),
        Ok(l) => {
            out.push(format!("live automation lanes: {}", l.len()));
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
                out.push(format!(
                    "  #{} {} {} {} rule={} autonomy={}",
                    lane.id,
                    plain_field(&lane.issue_id),
                    stage,
                    plain_field(&lane.status),
                    plain_field(&lane.rule),
                    autonomy
                ));
            }
        }
        Err(e) => out.push(format!(
            "live automation lanes: unavailable ({})",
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
        if let Some(rule) = rule {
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

fn status(cfg: &Config, json: bool) -> Result<()> {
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
    let mut pending_approvals = call_daemon("/v1/approvals/list", serde_json::json!({}))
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
    let view = StatusView {
        lead: daemon_lead_view(cfg),
        paused,
        limits,
        usage,
        pending_approvals,
        lanes,
    };
    if json {
        return super::emit_json(&status_json(&view));
    }
    for line in format_status(&view) {
        thegn_core::outln!("{line}");
    }
    Ok(())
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
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()
        .map_err(|error| error.to_string())?;
    rt.block_on(async {
        let handle = crate::control_handle::open_for_cli(cfg).await
            .map_err(|_| "daemon not running".to_string())?;
        let reply = tokio::time::timeout(std::time::Duration::from_secs(3), handle.view_get(&thegn_core::view::TopicId::Lead))
            .await.map_err(|_| "lead view timed out".to_string())?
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
            lead: Err("daemon not running".into()),
            paused: Ok(true),
            limits: Budgets {
                max_concurrent_lanes: 2,
                max_spawns_per_day: 12,
            },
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
            }]),
            lanes: Ok(vec![LaneView {
                id: 7,
                issue_id: "linear:THE-1".into(),
                stage: Some("code".into()),
                status: "running".into(),
                rule: "nightly".into(),
                autonomy: Some("review".into()),
            }]),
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
        }]);
        v.lanes = Ok(vec![LaneView {
            id: 1,
            issue_id: "linear:THE-\u{202e}1".into(),
            stage: Some("code\u{202e}".into()),
            status: "running\u{202e}".into(),
            rule: "night\u{202e}ly".into(),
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
        assert_eq!(format_status(&v)[0], "lead: working (2 tabs) headless turn running, last: nightly: woke the Lead (running)");
        v.lead = Err("daemon not running".into());
        assert_eq!(format_status(&v)[0], "lead: unavailable (daemon not running)");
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
        assert_eq!(lanes[0].rule, "nightly");
        assert_eq!(lanes[0].autonomy.as_deref(), Some("review"));
    }
}
