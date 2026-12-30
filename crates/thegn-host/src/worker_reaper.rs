//! Agent-only worker reaper (THE-2881), on the hydration cadence beside the
//! sandbox reapers, and the `thegn env reap --workers` command that previews or
//! applies the same pass.
//!
//! A pass archives a finished worker only when it is bound to no registered
//! worktree, holds no uncollected result, and has been idle for
//! `[workers] idle_archive_after_secs` (`thegn_svc::worker::reap` owns the
//! table). It never cancels, never deletes a ledger row, and never touches a
//! provider worker the ledger does not record: `--unrecorded` only lists them.
//!
//! - `tick` returns before any I/O when no agent-only env is configured, when
//!   idle archiving is off, or when the channel builds no worker provider.
//! - An unreadable worktree registry skips the pass: without it, "unbound"
//!   cannot be proven.
//! - The pass runs on its own named thread and holds the process-shared
//!   `workers` reaper lease, so a CLI `--apply` and the tick never race.
//!
//! It also owns the local ledger operations for sessions no provider adapter
//! can follow (THE-4593): `cloud_sessions` (the `thegn agent list` section),
//! `adopt` and `archive_local` (`thegn worker adopt|archive`). None of them
//! calls a provider.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use thegn_core::config::{Config, EnvProviderKind, PlacementMode};
use thegn_core::db_workers::{AdoptCloudWorker, CloudWorkerRow};
use thegn_core::outln;
use thegn_core::store::WorkspaceStore as _;
use thegn_core::worker::{BillingClass, WorkerCaps, WorkerState};
use thegn_svc::worker::reap::{ReapDecision, ReapOutcome, ReapPlanRow};
use thegn_svc::worker::{WorkerLedger, WorkerProvider, WorkerRuntime};

const KIND: &str = "workers";

static PASSES_STARTED: AtomicUsize = AtomicUsize::new(0);

/// One configured agent-only environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkerEnv {
    pub name: String,
    pub provider: String,
    /// The ledger's account scope (the credential ref name, or `default`).
    pub account: String,
}

/// Every `placement = "agent-only"` env with a provider, sorted by name.
pub(crate) fn agent_only_envs(cfg: &Config) -> Vec<WorkerEnv> {
    let mut envs: Vec<WorkerEnv> = cfg
        .env
        .iter()
        .filter(|(_, env)| env.placement == PlacementMode::AgentOnly)
        .filter(|(_, env)| !env.provider.provider.trim().is_empty())
        .map(|(name, env)| {
            let key = env.provider.api_key_env.trim();
            WorkerEnv {
                name: name.clone(),
                provider: env.provider.provider.trim().to_string(),
                account: if key.is_empty() { "default" } else { key }.to_string(),
            }
        })
        .collect();
    envs.sort_by(|a, b| a.name.cmp(&b.name));
    envs
}

/// The env's runtime over `ledger`, or `None` when this channel builds no
/// provider of that name.
pub(crate) fn runtime_for(env: &WorkerEnv, ledger: WorkerLedger) -> Option<WorkerRuntime> {
    let provider: Arc<dyn WorkerProvider> =
        crate::provider_factory::worker_provider_for(&env.provider)?;
    Some(WorkerRuntime::new_scoped(
        ledger,
        provider,
        env.name.clone(),
        env.account.clone(),
    ))
}

/// Registered worktree paths. A worker bound to one of these is never archived.
fn registered_worktrees(db: &thegn_core::db::Db) -> Result<HashSet<String>> {
    Ok(db
        .worktrees()?
        .into_iter()
        .map(|row| row.worktree)
        .collect())
}

/// Reaper tick interval from `[lifecycle] reaper_interval_secs` (floored).
/// Workers have no stale-create concept, so `stale_create_secs` is not read here.
pub(crate) fn tick_interval(cfg: &Config) -> Duration {
    cfg.lifecycle.reaper_interval()
}

/// Throttled entry from the hydration thread. Returns whether a pass started.
pub fn tick(cfg: &Config) -> bool {
    let envs = agent_only_envs(cfg);
    if envs.is_empty() {
        return false;
    }
    let idle = cfg.workers.idle_archive_after_secs;
    if idle == 0 {
        return false;
    }
    static GATE: crate::reaper_policy::ReaperGate =
        crate::reaper_policy::ReaperGate::new("worker_reaper");
    let Some(token) = GATE.try_begin(tick_interval(cfg)) else {
        if let Some(elapsed) =
            GATE.stalled_for(Instant::now(), crate::reaper_policy::STALL_WARN_AFTER)
        {
            let minutes = elapsed.as_secs() / 60;
            tracing::warn!(target: "thegn::worker", "worker reaper pass has run for {minutes} min; a provider call may be hung; no new pass starts until it ends");
        }
        return false;
    };
    let started = crate::reaper_policy::spawn_pass(token, "thegn-wk-reap", move || {
        run_pass(&envs, idle);
    });
    if started {
        PASSES_STARTED.fetch_add(1, Ordering::Relaxed);
    } else {
        tracing::warn!(target: "thegn::worker", "worker reaper thread could not start");
    }
    started
}

fn run_pass(envs: &[WorkerEnv], idle: u64) {
    let _lease = match crate::reaper_policy::try_reaper_lease(KIND) {
        Ok(Some(lease)) => lease,
        Ok(None) => {
            tracing::debug!(target: "thegn::worker", "another thegn process is reaping workers");
            return;
        }
        Err(reason) => {
            tracing::warn!(target: "thegn::worker", %reason, "worker reaper skipped; nothing archived");
            return;
        }
    };
    let db = match thegn_core::db::Db::open() {
        Ok(db) => db,
        Err(error) => {
            tracing::warn!(target: "thegn::worker", %error, "worker reaper skipped: state database unreadable; nothing archived");
            return;
        }
    };
    let ledger = WorkerLedger::new(db);
    for env in envs {
        let Some(runtime) = runtime_for(env, ledger.clone()) else {
            continue;
        };
        let now = thegn_core::util::now_ms();
        let result = crate::agent::block_on_provider(|| async {
            let registered = ledger.read(registered_worktrees).await?;
            let plan = runtime.reap_plan(&registered, idle, now).await?;
            let registered = ledger.read(registered_worktrees).await?;
            Ok(runtime.reap_apply(&plan, &registered, idle, now).await)
        });
        match result {
            Ok(outcomes) => {
                let archived = outcomes.iter().filter(|o| o.archived).count();
                let failed = outcomes.len() - archived;
                if !outcomes.is_empty() {
                    tracing::info!(target: "thegn::worker", environment = %env.name, provider = %env.provider, archived, failed, "worker reaper pass");
                }
            }
            Err(error) => {
                tracing::warn!(target: "thegn::worker", environment = %env.name, %error, "worker reaper pass failed; nothing archived");
            }
        }
    }
}

/// One env in the `env reap --workers` report.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct EnvReport {
    pub env: String,
    pub provider: String,
    /// `None` when the env's provider is available on this channel.
    pub unavailable: Option<String>,
    pub plan: Vec<ReapPlanRow>,
    /// Provider references with no ledger row (`--unrecorded`; never touched).
    pub unrecorded: Option<Vec<String>>,
    /// Why the listing failed, when `--unrecorded` could not list.
    pub unrecorded_error: Option<String>,
    pub outcomes: Vec<ReapOutcome>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Report {
    pub idle_archive_after_secs: u64,
    pub apply: bool,
    pub envs: Vec<EnvReport>,
    pub refused: Option<String>,
}

impl Report {
    fn failed(&self) -> usize {
        self.envs
            .iter()
            .flat_map(|env| &env.outcomes)
            .filter(|outcome| !outcome.archived)
            .count()
    }
}

/// `thegn env reap --workers [--unrecorded] [--apply] [--yes] [--json]`.
pub(crate) fn run_cli(
    cfg: &Config,
    apply: bool,
    yes: bool,
    json: bool,
    unrecorded: bool,
    ask: &mut (dyn FnMut(&str) -> Option<String> + Send),
) -> Result<()> {
    let envs = agent_only_envs(cfg);
    if envs.is_empty() {
        bail!(
            "no [env.<name>] with placement = \"agent-only\" is configured (see `thegn env list`)"
        );
    }
    let _lease = if apply {
        match crate::reaper_policy::try_reaper_lease(KIND) {
            Ok(Some(lease)) => Some(lease),
            Ok(None) => bail!("another thegn process is reaping workers; retry shortly"),
            Err(reason) => bail!("env reap --workers: {reason}"),
        }
    } else {
        None
    };
    let db = if apply {
        thegn_core::db::Db::open()?
    } else {
        thegn_core::db::Db::open_read_only_current()?.unwrap_or(thegn_core::db::Db::open_memory()?)
    };
    let registered = registered_worktrees(&db)?;
    let ledger = WorkerLedger::new(db);
    let mut build = |env: &WorkerEnv, ledger| runtime_for(env, ledger);
    let report = crate::agent::block_on_provider(|| {
        reap_envs(
            &envs,
            &ledger,
            &registered,
            Opts {
                idle: cfg.workers.idle_archive_after_secs,
                apply,
                yes,
                unrecorded,
                now_ms: thegn_core::util::now_ms(),
            },
            &mut build,
            ask,
        )
    })?;
    if json {
        crate::cmd::emit_json(&report)?;
    } else {
        outln!("{}", render(&report));
    }
    if let Some(refused) = &report.refused {
        bail!("{refused}");
    }
    let failed = report.failed();
    if failed > 0 {
        bail!("{failed} worker archive(s) failed");
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
struct Opts {
    idle: u64,
    apply: bool,
    yes: bool,
    unrecorded: bool,
    now_ms: i64,
}

type Build<'a> = &'a mut (dyn FnMut(&WorkerEnv, WorkerLedger) -> Option<WorkerRuntime> + Send);

/// The command's testable core: no stdout, no tty, no config.
async fn reap_envs(
    envs: &[WorkerEnv],
    ledger: &WorkerLedger,
    registered: &HashSet<String>,
    opts: Opts,
    build: Build<'_>,
    ask: &mut (dyn FnMut(&str) -> Option<String> + Send),
) -> Result<Report> {
    let mut report = Report {
        idle_archive_after_secs: opts.idle,
        apply: opts.apply,
        envs: Vec::new(),
        refused: None,
    };
    let mut runtimes = Vec::new();
    for env in envs {
        let mut entry = EnvReport {
            env: env.name.clone(),
            provider: env.provider.clone(),
            unavailable: None,
            plan: Vec::new(),
            unrecorded: None,
            unrecorded_error: None,
            outcomes: Vec::new(),
        };
        let Some(runtime) = build(env, ledger.clone()) else {
            entry.unavailable = Some(format!(
                "worker provider {:?} is not available on this release channel",
                env.provider
            ));
            report.envs.push(entry);
            runtimes.push(None);
            continue;
        };
        entry.plan = runtime
            .reap_plan(registered, opts.idle, opts.now_ms)
            .await?;
        if opts.unrecorded {
            match tokio::time::timeout(Duration::from_secs(30), runtime.unrecorded()).await {
                Ok(Ok(refs)) => entry.unrecorded = Some(refs.into_iter().map(|r| r.0).collect()),
                Ok(Err(error)) => {
                    entry.unrecorded_error =
                        Some(format!("{}: {}", error.stable_code(), error.safe_summary()));
                }
                Err(_) => entry.unrecorded_error = Some("timeout: provider call timed out".into()),
            }
        }
        report.envs.push(entry);
        runtimes.push(Some(runtime));
    }
    if !opts.apply {
        return Ok(report);
    }
    let targets: usize = report
        .envs
        .iter()
        .flat_map(|env| &env.plan)
        .filter(|row| row.decision == ReapDecision::Archive)
        .count();
    if targets == 0 {
        return Ok(report);
    }
    if !opts.yes {
        match ask(&format!("type yes to archive {targets} worker(s)")) {
            None => {
                report.refused = Some(
                    "env reap --workers --apply: refusing without a TTY; pass --yes to confirm"
                        .into(),
                );
                return Ok(report);
            }
            Some(answer) if answer.trim() == "yes" => {}
            Some(_) => {
                report.refused = Some("env reap --workers --apply: aborted (not confirmed)".into());
                return Ok(report);
            }
        }
    }
    for (entry, runtime) in report.envs.iter_mut().zip(&runtimes) {
        if let Some(runtime) = runtime {
            let registered = ledger
                .read(registered_worktrees)
                .await
                .context("worktree registry unreadable; refusing worker archives")?;
            entry.outcomes = runtime
                .reap_apply(&entry.plan, &registered, opts.idle, opts.now_ms)
                .await;
        }
    }
    Ok(report)
}

fn render(report: &Report) -> String {
    let mut out = Vec::new();
    if report.idle_archive_after_secs == 0 {
        out.push("idle archiving is off ([workers] idle_archive_after_secs = 0)".to_string());
    }
    for env in &report.envs {
        out.push(format!("{} ({})", env.env, env.provider));
        if let Some(reason) = &env.unavailable {
            out.push(format!("  skipped: {reason}"));
            continue;
        }
        if env.plan.is_empty() {
            out.push("  no recorded workers".into());
        }
        for row in &env.plan {
            let action = match row.decision {
                ReapDecision::Archive if report.apply => "archive".to_string(),
                ReapDecision::Archive => "would archive".to_string(),
                ReapDecision::Keep(reason) => format!("keep ({})", reason.as_str()),
            };
            out.push(format!("  {}  {:<10} {action}", row.id, row.state));
        }
        for outcome in &env.outcomes {
            match &outcome.error {
                None => out.push(format!("  archived {}", outcome.id)),
                Some(error) => out.push(format!("  FAILED {}: {error}", outcome.id)),
            }
        }
        match (&env.unrecorded, &env.unrecorded_error) {
            (Some(refs), _) if refs.is_empty() => {
                out.push("  unrecorded: none".into());
            }
            (Some(refs), _) => {
                out.push(format!(
                    "  unrecorded ({}; never touched): {}",
                    refs.len(),
                    refs.iter()
                        .map(|reference| crate::merge_sweep::safe_display(reference))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            (None, Some(error)) => out.push(format!("  unrecorded: listing failed ({error})")),
            (None, None) => {}
        }
    }
    if !report.apply
        && report
            .envs
            .iter()
            .flat_map(|env| &env.plan)
            .any(|row| row.decision == ReapDecision::Archive)
    {
        out.push("dry run; pass --apply to archive".into());
    }
    out.join("\n")
}

/// One recorded cloud session, as `thegn agent list` and `thegn worker
/// adopt|archive` show it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct CloudSession {
    pub id: String,
    /// The provider's session id; `None` until its create call returned.
    pub session: Option<String>,
    /// Where a person opens (and can stop) the session, when known.
    pub url: Option<String>,
    pub env: String,
    pub provider: String,
    pub issue: Option<String>,
    pub branch: Option<String>,
    pub worktree: Option<String>,
    pub state: &'static str,
    /// `orphaned`, `stale` or `uncollected`; `None` when nothing is needed.
    pub attention: Option<&'static str>,
    pub archived: bool,
    pub dispatched_ms: i64,
}

/// Whether a provider of this name reports worker state in this build.
fn reads_state(provider: &str) -> bool {
    crate::provider_factory::worker_provider_for(provider).is_some_and(|provider| {
        let caps = provider.caps();
        caps.contains(WorkerCaps::STATUS) || caps.contains(WorkerCaps::EVENTS)
    })
}

/// Whether the daemon can follow `row` to a terminal state: its env is still
/// configured with the same provider and account, and that provider reports
/// state.
fn followed(envs: &[WorkerEnv], row: &CloudWorkerRow, reads: &dyn Fn(&str) -> bool) -> bool {
    envs.iter().any(|env| {
        env.name == row.env && env.provider == row.provider && env.account == row.provider_account
    }) && reads(&row.provider)
}

fn session_view(row: CloudWorkerRow, issue: String, followed: bool, now_ms: i64) -> CloudSession {
    let some = |text: String| (!text.is_empty()).then_some(text);
    CloudSession {
        attention: row
            .attention(followed, now_ms)
            .map(|attention| attention.as_str()),
        url: row
            .provider_ref
            .as_deref()
            .filter(|_| EnvProviderKind::of(&row.provider) == EnvProviderKind::ClaudeCloud)
            .map(|session| format!("{CLAUDE_SESSION_URL}{session}")),
        id: row.id,
        session: row.provider_ref,
        env: row.env,
        provider: row.provider,
        issue: some(issue),
        branch: row.branch,
        worktree: some(row.worktree),
        state: row.state.as_str(),
        archived: row.archived,
        dispatched_ms: row.created_ms,
    }
}

/// Recorded sessions that still run or need a person, oldest first.
pub(crate) fn cloud_sessions(cfg: &Config) -> Result<Vec<CloudSession>> {
    let Some(db) = thegn_core::db::Db::open_read_only_current()? else {
        return Ok(Vec::new());
    };
    let now = thegn_core::util::now_ms();
    sessions_in(&db, &agent_only_envs(cfg), &reads_state, now)
}

fn sessions_in(
    db: &thegn_core::db::Db,
    envs: &[WorkerEnv],
    reads: &dyn Fn(&str) -> bool,
    now_ms: i64,
) -> Result<Vec<CloudSession>> {
    Ok(db
        .cloud_workers_with_issue()?
        .into_iter()
        .filter_map(|(row, issue)| {
            let live = row.is_live();
            let followed = followed(envs, &row, reads);
            let view = session_view(row, issue, followed, now_ms);
            (live || view.attention.is_some()).then_some(view)
        })
        .collect())
}

/// One session as a line of text.
pub(crate) fn session_line(session: &CloudSession, now_ms: i64) -> String {
    let show = |text: Option<&String>| {
        text.map_or_else(
            || "-".to_string(),
            |text| crate::merge_sweep::safe_display(text),
        )
    };
    let state = match session.attention {
        Some(attention) => format!("{} ({attention})", session.state),
        None => session.state.to_string(),
    };
    format!(
        "{}  {state}  {}  {}  {}  {}  dispatched {} ago",
        crate::merge_sweep::safe_display(&session.id),
        show(session.issue.as_ref()),
        show(session.branch.as_ref()),
        crate::merge_sweep::safe_display(&session.env),
        show(session.url.as_ref().or(session.session.as_ref())),
        thegn_core::usage::fmt_age_ago(session.dispatched_ms / 1000, now_ms / 1000),
    )
}

const CLAUDE_SESSION_URL: &str = "https://claude.ai/code/";

/// The provider's session id from what a person pasted: an id, or for Claude
/// Cloud the session's `claude.ai/code/…` URL.
fn session_id(provider: &str, raw: &str) -> Result<String> {
    let mut id = raw.trim();
    let claude = EnvProviderKind::of(provider) == EnvProviderKind::ClaudeCloud;
    if claude && let Some(path) = id.strip_prefix(CLAUDE_SESSION_URL) {
        id = path
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .trim_end_matches('/');
    }
    let plain = |text: &str| {
        !text.is_empty()
            && text.len() <= 256
            && text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
    };
    if !plain(id) {
        bail!("--session must be the provider's session id (letters, digits, `_`, `-`, `.`, `:`)");
    }
    if claude
        && !["session_", "cse_"]
            .iter()
            .any(|prefix| id.strip_prefix(prefix).is_some_and(|rest| !rest.is_empty()))
    {
        bail!("a Claude Cloud session id starts with `session_` or `cse_` (or paste its URL)");
    }
    Ok(id.to_string())
}

/// What `thegn worker adopt` was given.
#[derive(Debug, Clone, Default)]
pub(crate) struct AdoptArgs {
    pub env: String,
    pub session: String,
    pub issue: Option<String>,
    pub branch: Option<String>,
    /// Absolute path, when the session belongs to a local worktree.
    pub worktree: Option<String>,
    /// Unix seconds; now when omitted.
    pub dispatched_at: Option<i64>,
}

/// Record a session that already runs at its provider. The boolean is false
/// when the ledger already had it.
pub(crate) fn adopt(cfg: &Config, args: &AdoptArgs) -> Result<(CloudSession, bool)> {
    let envs = agent_only_envs(cfg);
    let db = thegn_core::db::Db::open()?;
    adopt_in(&db, &envs, args, &reads_state, thegn_core::util::now_ms())
}

fn adopt_in(
    db: &thegn_core::db::Db,
    envs: &[WorkerEnv],
    args: &AdoptArgs,
    reads: &dyn Fn(&str) -> bool,
    now_ms: i64,
) -> Result<(CloudSession, bool)> {
    let name = args.env.trim();
    let Some(env) = envs.iter().find(|env| env.name == name) else {
        bail!("no [env.{name}] with placement = \"agent-only\" is configured");
    };
    let session = session_id(&env.provider, &args.session)?;
    let issue = args
        .issue
        .as_deref()
        .map(thegn_core::pipeline_identity::canonical_issue_id)
        .transpose()
        .context("--issue is not an issue id")?;
    if let Some(branch) = &args.branch
        && !thegn_core::project::is_valid_branch_name(branch)
    {
        bail!("--branch is not a valid Git branch name");
    }
    let dispatched_ms = match args.dispatched_at {
        None => now_ms,
        Some(secs) if secs > 0 && secs <= now_ms / 1000 => secs * 1000,
        Some(_) => bail!("--dispatched-at must be Unix seconds, not in the future"),
    };
    let id = thegn_svc::worker::new_worker_id()?;
    let (row, created) = db.cloud_worker_adopt(&AdoptCloudWorker {
        id: &id,
        env: &env.name,
        provider: &env.provider,
        provider_account: &env.account,
        provider_ref: &session,
        worktree: args.worktree.as_deref().unwrap_or_default(),
        branch: args.branch.as_deref(),
        issue_id: issue.as_deref(),
        billing: EnvProviderKind::of(&env.provider)
            .worker_billing()
            .unwrap_or(BillingClass::Metered),
        dispatched_ms,
    })?;
    let followed = followed(envs, &row, reads);
    let issue = issue_of(db, &row, issue)?;
    Ok((session_view(row, issue, followed, now_ms), created))
}

/// The row's roster issue; `given` when the listing no longer has the row.
fn issue_of(
    db: &thegn_core::db::Db,
    row: &CloudWorkerRow,
    given: Option<String>,
) -> Result<String> {
    Ok(db
        .cloud_workers_with_issue()?
        .into_iter()
        .find_map(|(listed, issue)| (listed.id == row.id).then_some(issue))
        .or(given)
        .unwrap_or_default())
}

/// Close the ledger record of a session thegn cannot follow. Refuses a row the
/// daemon follows: cancelling or reaping that one goes through its provider.
pub(crate) fn archive_local(
    cfg: &Config,
    id: &str,
    outcome: Option<WorkerState>,
) -> Result<CloudSession> {
    thegn_core::worker_api::validate_id(id).map_err(anyhow::Error::msg)?;
    let envs = agent_only_envs(cfg);
    let db = thegn_core::db::Db::open()?;
    archive_in(
        &db,
        &envs,
        id,
        outcome,
        &reads_state,
        thegn_core::util::now_ms(),
    )
}

fn archive_in(
    db: &thegn_core::db::Db,
    envs: &[WorkerEnv],
    id: &str,
    outcome: Option<WorkerState>,
    reads: &dyn Fn(&str) -> bool,
    now_ms: i64,
) -> Result<CloudSession> {
    let issue = db
        .cloud_workers_with_issue()?
        .into_iter()
        .find_map(|(row, issue)| (row.id == id).then_some(issue))
        .unwrap_or_default();
    let row = db.cloud_worker_close_local(
        id,
        outcome,
        "archived by hand; the provider was not asked",
        |row| {
            if followed(envs, row, reads) {
                bail!(
                    "thegn follows this worker through its provider; use `thegn worker cancel \
                     {id}` to stop it, or `thegn env reap --workers --apply` once it is finished"
                );
            }
            Ok(())
        },
    )?;
    Ok(session_view(row, issue, false, now_ms))
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::config::EnvConfig;
    use thegn_core::worker::WorkerSpec;
    use thegn_svc::worker::fake::FAKE_PROVIDER;

    fn agent_env(provider: &str) -> EnvConfig {
        let mut env = EnvConfig {
            placement: PlacementMode::AgentOnly,
            ..EnvConfig::default()
        };
        env.provider.provider = provider.into();
        env
    }

    #[test]
    fn tick_returns_early_without_an_agent_only_env() {
        let before = PASSES_STARTED.load(Ordering::Relaxed);
        assert!(!tick(&Config::default()));
        let mut cfg = Config::default();
        let mut provider_env = agent_env("sprites");
        provider_env.placement = PlacementMode::Provider;
        cfg.env.insert("sandbox".into(), provider_env);
        assert!(!tick(&cfg));
        // An agent-only env with idle archiving off starts nothing either.
        cfg.env.insert("w".into(), agent_env(FAKE_PROVIDER));
        cfg.workers.idle_archive_after_secs = 0;
        assert!(!tick(&cfg));
        assert_eq!(PASSES_STARTED.load(Ordering::Relaxed), before);
    }

    #[test]
    fn agent_only_envs_are_scoped_by_credential_ref() {
        let mut cfg = Config::default();
        let mut keyed = agent_env("fake-worker");
        keyed.provider.api_key_env = " WORKER_KEY ".into();
        cfg.env.insert("b".into(), keyed);
        cfg.env.insert("a".into(), agent_env(" fake-worker "));
        cfg.env.insert("blank".into(), agent_env(""));
        let envs = agent_only_envs(&cfg);
        assert_eq!(
            envs,
            [
                WorkerEnv {
                    name: "a".into(),
                    provider: "fake-worker".into(),
                    account: "default".into(),
                },
                WorkerEnv {
                    name: "b".into(),
                    provider: "fake-worker".into(),
                    account: "WORKER_KEY".into(),
                },
            ]
        );
    }

    fn claude_env() -> WorkerEnv {
        WorkerEnv {
            name: "cloud".into(),
            provider: "claude-cloud".into(),
            account: "default".into(),
        }
    }

    fn adopt_args(session: &str) -> AdoptArgs {
        AdoptArgs {
            env: "cloud".into(),
            session: session.into(),
            issue: Some("linear:THE-1".into()),
            branch: Some("thegn/worker/one".into()),
            worktree: None,
            dispatched_at: Some(5),
        }
    }

    #[test]
    fn an_adopted_session_without_a_state_api_lists_as_orphaned_until_archived() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        let envs = [claude_env()];
        let blind = |_: &str| false;
        let now = 3_600_000;
        let (session, created) =
            adopt_in(&db, &envs, &adopt_args("session_1"), &blind, now).unwrap();
        assert!(created);
        assert_eq!(session.dispatched_ms, 5_000);
        assert_eq!(session.issue.as_deref(), Some("linear:THE-1"));

        // The URL of the same session is the same record.
        let by_url = adopt_args("https://claude.ai/code/session_1?from=cli");
        let (again, created) = adopt_in(&db, &envs, &by_url, &blind, now).unwrap();
        assert!(!created);
        assert_eq!(again.id, session.id);

        let listed = sessions_in(&db, &envs, &blind, now).unwrap();
        assert_eq!(listed.as_slice(), std::slice::from_ref(&session));
        assert_eq!(listed[0].attention, Some("orphaned"));
        let line = session_line(&listed[0], now);
        for part in [
            "running (orphaned)",
            "linear:THE-1",
            "thegn/worker/one",
            "https://claude.ai/code/session_1",
        ] {
            assert!(line.contains(part), "{line}");
        }

        // A live record needs the outcome a person saw.
        assert!(archive_in(&db, &envs, &session.id, None, &blind, now).is_err());
        let done = Some(WorkerState::Completed);
        let closed = archive_in(&db, &envs, &session.id, done, &blind, now).unwrap();
        assert!(closed.archived);
        assert_eq!(closed.state, "completed");
        assert_eq!(closed.branch.as_deref(), Some("thegn/worker/one"));
        assert!(sessions_in(&db, &envs, &blind, now).unwrap().is_empty());
    }

    #[test]
    fn a_followed_session_is_not_orphaned_and_refuses_a_local_archive() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        let envs = [claude_env()];
        let sees = |_: &str| true;
        let now = thegn_core::util::now_ms();
        let (session, _) = adopt_in(&db, &envs, &adopt_args("cse_1"), &sees, now).unwrap();
        assert_eq!(session.attention, None);
        let failed = Some(WorkerState::Failed);
        let error = archive_in(&db, &envs, &session.id, failed, &sees, now).unwrap_err();
        assert!(error.to_string().contains("worker cancel"), "{error}");
        // Its env was removed from the config: nothing follows it any more.
        let listed = sessions_in(&db, &[], &sees, now).unwrap();
        assert_eq!(listed[0].attention, Some("orphaned"));
        assert!(archive_in(&db, &[], &session.id, failed, &sees, now).is_ok());
    }

    #[test]
    fn adopt_refuses_unknown_envs_and_malformed_input() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        let envs = [claude_env()];
        let good = adopt_args("session_1");
        for bad in [
            AdoptArgs {
                env: "other".into(),
                ..good.clone()
            },
            AdoptArgs {
                session: "wk-1".into(),
                ..good.clone()
            },
            AdoptArgs {
                session: "session_".into(),
                ..good.clone()
            },
            AdoptArgs {
                session: "session_1\u{1b}[2J".into(),
                ..good.clone()
            },
            AdoptArgs {
                issue: Some("two words".into()),
                ..good.clone()
            },
            AdoptArgs {
                branch: Some("bad..name".into()),
                ..good.clone()
            },
            AdoptArgs {
                dispatched_at: Some(i64::MAX),
                ..good.clone()
            },
        ] {
            let blind = |_: &str| false;
            let result = adopt_in(&db, &envs, &bad, &blind, 3_600_000);
            assert!(result.is_err(), "{bad:?}");
        }
        assert!(db.cloud_workers(None).unwrap().is_empty());
    }

    fn spec() -> WorkerSpec {
        WorkerSpec {
            env: "w".into(),
            prompt: "go".into(),
            model: None,
            effort: None,
            budget_usd: None,
            bundle_ref: None,
            output_branch: None,
            billing: BillingClass::Included,
            max_turns: None,
            timeout_secs: None,
        }
    }

    /// A finished, collected worker on `worktree`, driven by the fake.
    async fn finished(rt: &WorkerRuntime, worktree: &str) -> String {
        let id = rt.spawn("w", spec(), worktree, "abc", "i").await.unwrap();
        for _ in 0..8 {
            rt.poll_once(&id).await.unwrap();
        }
        rt.collect(&id).await.unwrap();
        id
    }

    fn fixture() -> (
        WorkerEnv,
        WorkerLedger,
        impl FnMut(&WorkerEnv, WorkerLedger) -> Option<WorkerRuntime>,
    ) {
        let env = WorkerEnv {
            name: "w".into(),
            provider: FAKE_PROVIDER.into(),
            account: "default".into(),
        };
        let provider = thegn_svc::worker::provider_for(FAKE_PROVIDER, true).unwrap();
        let build = move |env: &WorkerEnv, ledger: WorkerLedger| {
            Some(WorkerRuntime::new_scoped(
                ledger,
                Arc::clone(&provider),
                env.name.clone(),
                env.account.clone(),
            ))
        };
        (env, WorkerLedger::in_memory().unwrap(), build)
    }

    #[tokio::test]
    async fn cli_core_previews_then_archives_only_with_confirmation() {
        let (env, ledger, mut build) = fixture();
        let rt = build(&env, ledger.clone()).unwrap();
        let idle_id = finished(&rt, "/wt/gone").await;
        let bound_id = finished(&rt, "/wt/bound").await;
        let registered: HashSet<String> = ["/wt/bound".to_string()].into_iter().collect();
        let opts = Opts {
            idle: 60,
            apply: false,
            yes: false,
            unrecorded: true,
            now_ms: thegn_core::util::now_ms() + 120_000,
        };
        let envs = [env];
        let mut never = |_: &str| -> Option<String> { panic!("dry run must not prompt") };
        let preview = reap_envs(&envs, &ledger, &registered, opts, &mut build, &mut never)
            .await
            .unwrap();
        assert_eq!(preview.envs[0].plan.len(), 2);
        assert_eq!(
            preview.envs[0]
                .plan
                .iter()
                .find(|row| row.id == idle_id)
                .unwrap()
                .decision,
            ReapDecision::Archive
        );
        assert_eq!(preview.envs[0].unrecorded.as_deref(), Some(&[][..]));
        let text = render(&preview);
        assert!(text.contains("would archive"), "{text}");
        assert!(
            text.contains("keep (bound to a registered worktree)"),
            "{text}"
        );
        assert!(!ledger.get(&idle_id).await.unwrap().unwrap().archived);

        // No tty and no --yes: refused, nothing archived.
        let apply = Opts {
            apply: true,
            unrecorded: false,
            ..opts
        };
        let mut no_tty = |_: &str| None;
        let refused = reap_envs(&envs, &ledger, &registered, apply, &mut build, &mut no_tty)
            .await
            .unwrap();
        assert!(refused.refused.is_some());
        assert!(!ledger.get(&idle_id).await.unwrap().unwrap().archived);

        let mut typed = |_: &str| Some("yes\n".to_string());
        let applied = reap_envs(&envs, &ledger, &registered, apply, &mut build, &mut typed)
            .await
            .unwrap();
        assert_eq!(applied.failed(), 0);
        assert!(ledger.get(&idle_id).await.unwrap().unwrap().archived);
        assert!(!ledger.get(&bound_id).await.unwrap().unwrap().archived);
    }

    #[tokio::test]
    async fn cli_core_reports_an_unavailable_provider_without_failing() {
        let (env, ledger, _) = fixture();
        let mut none = |_: &WorkerEnv, _: WorkerLedger| None;
        let mut never = |_: &str| -> Option<String> { panic!("nothing to confirm") };
        let report = reap_envs(
            &[env],
            &ledger,
            &HashSet::new(),
            Opts {
                idle: 60,
                apply: true,
                yes: false,
                unrecorded: true,
                now_ms: 0,
            },
            &mut none,
            &mut never,
        )
        .await
        .unwrap();
        assert!(report.envs[0].unavailable.is_some());
        assert_eq!(report.failed(), 0);
    }
}
