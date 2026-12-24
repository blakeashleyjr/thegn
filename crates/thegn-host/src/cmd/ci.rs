//! `thegn ci <action>` — cross-provider CI/CD inspection (AV group).
//!
//! The non-interactive surface over [`thegn_svc::ci`]: run history, job/step
//! drilldown, logs (with jump-to-failure), and the Phase-B mutations
//! (rerun/trigger/cancel). Mirrors `cmd::pr`, but the provider methods are async
//! (HTTP/CLI), so each verb spins a current-thread tokio runtime and blocks on a
//! single future — no concurrency, just a bridge from the sync clap dispatch.
//!
//! `runs --branch <current branch>` also warms the `ci_runs_cache` the native
//! host paints from; other branches and the all-branch listing never overwrite it.

use anyhow::{Result, bail};
use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use thegn_core::ci::{self, CiJob, CiRun, CiState, RerunScope};
use thegn_core::ci_log::inert_controls;
use thegn_core::config::Config;
use thegn_core::config_ci::MAX_CI_RUNS;
use thegn_core::db::Db;
use thegn_core::remote::GitLoc;
use thegn_core::store::CacheStore;
use thegn_core::{msg, outln};
use thegn_svc::ci::{CiClient, provider_for, provider_for_cancellable};

use crate::cmd::resolve_worktree;

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// Recent runs (newest first); `--branch` to filter, `--limit` to cap.
    Runs {
        #[command(flatten)]
        target: super::target::WorktreeFlag,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        limit: Option<usize>,
        /// Emit one JSON array instead of the human summary.
        #[arg(long)]
        json: bool,
    },
    /// One run's jobs and steps.
    View {
        run_id: String,
        #[command(flatten)]
        target: super::target::WorktreeFlag,
    },
    /// A job's cached log ("why did it fail") with a jump-to-failure marker.
    #[command(alias = "log")]
    Logs {
        /// The run id (needed by providers whose job ids aren't global).
        run_id: String,
        /// The job id.
        job_id: String,
        #[command(flatten)]
        target: super::target::WorktreeFlag,
        /// Emit one JSON object instead of human-readable log text.
        #[arg(long)]
        json: bool,
    },
    /// Re-run a run: every job by default, `--failed` for only the failed jobs, `--failed-or-canceled` for a retry of failed and canceled jobs (GitLab).
    Rerun {
        run_id: String,
        #[command(flatten)]
        target: super::target::WorktreeFlag,
        #[arg(long)]
        failed: bool,
        #[arg(long, conflicts_with = "failed")]
        failed_or_canceled: bool,
    },
    /// Trigger a workflow with `-i key=value` inputs (workflow_dispatch).
    Trigger {
        workflow: String,
        #[command(flatten)]
        target: super::target::WorktreeFlag,
        #[arg(short = 'i', long = "input", value_name = "KEY=VALUE")]
        input: Vec<String>,
    },
    /// Cancel an in-flight run.
    Cancel {
        run_id: String,
        #[command(flatten)]
        target: super::target::WorktreeFlag,
    },
    /// Show which CI systems the worktree is configured for + the active provider.
    Detect {
        #[command(flatten)]
        target: super::target::WorktreeFlag,
    },
}

pub fn run(cfg: &Config, action: Action) -> Result<()> {
    match action {
        Action::Runs {
            target,
            branch,
            limit,
            json,
        } => runs(cfg, target.worktree, branch, limit, json),
        Action::View { run_id, target } => view(cfg, target.worktree, &run_id),
        Action::Logs {
            run_id,
            job_id,
            target,
            json,
        } => log(cfg, target.worktree, &run_id, &job_id, json),
        Action::Rerun {
            run_id,
            target,
            failed,
            failed_or_canceled,
        } => rerun(cfg, target.worktree, &run_id, failed, failed_or_canceled),
        Action::Trigger {
            workflow,
            target,
            input,
        } => trigger(cfg, target.worktree, &workflow, input),
        Action::Cancel { run_id, target } => cancel(cfg, target.worktree, &run_id),
        Action::Detect { target } => detect(cfg, target.worktree),
    }
}

/// Run a single provider future to completion on a throwaway current-thread
/// runtime (the verb is otherwise synchronous).
/// Resolve the worktree + its CI provider. An unresolved provider is a hard
/// error (returned `Err`), not a silent no-op: main() propagates it so the
/// process exits non-zero — mutation verbs (trigger/rerun/cancel) must never
/// report success to a script/CI when nothing was actually done.
fn client(cfg: &Config, worktree: Option<String>) -> Result<(GitLoc, CiClient)> {
    let loc = GitLoc::for_worktree(&resolve_worktree(worktree));
    match provider_for(&loc, &cfg.ci) {
        Some(c) => Ok((loc, c)),
        None => bail!("no CI provider for this worktree (set [ci] provider, or check the remote)"),
    }
}

fn cancellable_client(
    cfg: &Config,
    worktree: Option<String>,
    cancel: Arc<AtomicBool>,
    verb: &str,
) -> Result<(GitLoc, CiClient)> {
    let loc =
        GitLoc::for_worktree_op(&resolve_worktree(worktree), verb).map_err(anyhow::Error::msg)?;
    match provider_for_cancellable(&loc, &cfg.ci, cancel) {
        Some(c) => Ok((loc, c)),
        None => bail!("no CI provider for this worktree (set [ci] provider, or check the remote)"),
    }
}

/// How often the waiting thread re-checks the interrupt flag. A signal handler
/// can only set an atomic, so that half stays a poll; completion does not.
const INTERRUPT_POLL: Duration = Duration::from_millis(25);

fn run_interruptible<T: Send + 'static>(
    cancel: &Arc<AtomicBool>,
    fired: impl Fn() -> bool,
    op: impl FnOnce() -> T + Send + 'static,
) -> (T, bool) {
    run_interruptible_every(INTERRUPT_POLL, cancel, fired, op)
}

/// `run_interruptible` with the interrupt re-check interval supplied. The
/// worker wakes the waiter the moment it returns (or unwinds), so `poll` bounds
/// only how late an interrupt is noticed, never how late completion is.
fn run_interruptible_every<T: Send + 'static>(
    poll: Duration,
    cancel: &Arc<AtomicBool>,
    fired: impl Fn() -> bool,
    op: impl FnOnce() -> T + Send + 'static,
) -> (T, bool) {
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let handle = thegn_core::thread_name::spawn_named("thegn-ci-mutate", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Interactive);
        // Dropped when `op` returns or panics: that disconnect is the wake-up.
        let _done = done_tx;
        op()
    });
    let mut interrupted = false;
    // Check before blocking: an interrupt recorded before the wait still wins
    // even if the worker completes before the first poll.
    if fired() {
        cancel.store(true, Ordering::SeqCst);
        interrupted = true;
    }
    while matches!(
        done_rx.recv_timeout(poll),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    ) {
        if !interrupted && fired() {
            cancel.store(true, Ordering::SeqCst);
            interrupted = true;
        }
    }
    // Completion can race with an interrupt during the final wait.
    if !interrupted && fired() {
        cancel.store(true, Ordering::SeqCst);
        interrupted = true;
    }
    match handle.join() {
        Ok(value) => (value, interrupted),
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

fn interrupted_message(verb: &str) -> String {
    format!(
        "ci {verb} interrupted: the provider command was stopped; the {verb} may or may not have reached the provider (check `thegn ci runs`)"
    )
}

fn validate_id_at_cli(value: &str) -> Result<()> {
    thegn_svc::ci::validate_ci_id(value)
        .map(|_| ())
        .map_err(|error| anyhow::anyhow!(inert_controls(&error.to_string()).into_owned()))
}

fn glyph(s: CiState) -> &'static str {
    match s {
        CiState::Pass => "✓",
        CiState::Fail => "✗",
        CiState::Running => "●",
        CiState::Pending => "○",
        CiState::Cancelled => "⊘",
        CiState::Skipped => "–",
    }
}

fn dur(start: Option<&str>, finish: Option<&str>) -> String {
    match ci::duration_secs(start, finish, thegn_core::util::now()) {
        Some(s) if s < 60 => format!("{s}s"),
        Some(s) if s < 3600 => format!("{}m{:02}s", s / 60, s % 60),
        Some(s) => format!("{}h{:02}m", s / 3600, (s % 3600) / 60),
        None => "—".into(),
    }
}

fn shared_cache_branch<'a>(requested: Option<&'a str>, current: Option<&str>) -> Option<&'a str> {
    requested.filter(|branch| current == Some(*branch))
}

const NO_CI_PROVIDER_MESSAGE: &str =
    "no CI provider for this worktree (set [ci] provider, or check the remote)";

/// The `ci_runs_cache` envelope for the rows just fetched, with the rows handed
/// back for printing. The envelope owns its rows, so it takes the list by
/// value and returns it instead of cloning up to `MAX_CI_RUNS` runs.
fn run_cache_json(
    runs: Vec<CiRun>,
    discarded_rows: usize,
    context: Option<&str>,
) -> (String, Vec<CiRun>) {
    let cache = thegn_core::ci::CiRunCache {
        runs,
        discarded_rows,
        context: context.unwrap_or_default().to_string(),
    };
    let json = serde_json::to_string(&cache).unwrap_or_default();
    (json, cache.runs)
}

/// Warm the cache the native panel reads from the same fetch; best-effort.
fn warm_shared_cache(
    wt: &std::path::Path,
    cache_branch: &str,
    runs: Vec<CiRun>,
    discarded_rows: usize,
    context: Option<&str>,
) -> Vec<CiRun> {
    let Ok(db) = Db::open() else {
        return runs;
    };
    let (json, runs) = run_cache_json(runs, discarded_rows, context);
    if let Err(error) =
        crate::ci_refresh::put_ci_cache_write_through(&db, wt, cache_branch, &json, context)
    {
        tracing::debug!(target: "thegn::ci", %error, "could not update cached CI runs");
    }
    runs
}

fn no_provider_json() -> serde_json::Value {
    serde_json::json!({
        "error": NO_CI_PROVIDER_MESSAGE,
        "reason": crate::ci_refresh::NO_PROVIDER_REASON
    })
}

fn runs(
    cfg: &Config,
    worktree: Option<String>,
    branch: Option<String>,
    limit: Option<usize>,
    json_out: bool,
) -> Result<()> {
    if let Some(branch) = branch.as_deref() {
        thegn_svc::ci::validate_branch_ref(branch)
            .map_err(|error| anyhow::anyhow!(inert_controls(&error.to_string()).into_owned()))?;
    }
    if let Some(limit) = limit
        && (limit == 0 || limit > MAX_CI_RUNS)
    {
        bail!("--limit must be between 1 and {MAX_CI_RUNS}");
    }
    // `runs` is a READ verb: unlike the mutation verbs, listing when no CI
    // provider resolves is graceful degradation, not an error — emit a typed
    // JSON object / a friendly note and exit 0.
    let wt = resolve_worktree(worktree);
    let loc = GitLoc::for_worktree(&wt);
    let Some((client, context)) = thegn_svc::ci::provider_and_context_for(&loc, &cfg.ci) else {
        if json_out {
            return super::emit_json(&no_provider_json());
        }
        outln!("{NO_CI_PROVIDER_MESSAGE}");
        return Ok(());
    };
    let limit = limit.unwrap_or(cfg.ci.max_runs.min(MAX_CI_RUNS));
    let branch_q = branch.as_deref();
    let current_branch = if branch_q.is_some() {
        crate::worktree_snapshot::current_branch(&wt)
    } else {
        None
    };
    let cache_branch = shared_cache_branch(branch_q, current_branch.as_deref());
    match client.runs(&loc, branch_q, limit) {
        Ok(result) => {
            let mut runs = result.runs;
            if result.discarded_rows > 0 {
                msg::warn(&format!(
                    "CI provider omitted {} malformed run row(s)",
                    result.discarded_rows
                ));
            }
            if json_out {
                if result.discarded_rows > 0 {
                    return super::emit_json(&serde_json::json!({
                        "error": "incomplete CI run list",
                        "discarded_rows": result.discarded_rows
                    }));
                }
                // Still warm the cache the native panel reads — same fetch.
                if let Some(cache_branch) = cache_branch {
                    runs = warm_shared_cache(
                        &wt,
                        cache_branch,
                        runs,
                        result.discarded_rows,
                        context.as_deref(),
                    );
                }
                return super::emit_json(&runs);
            }
            // Warm the cache the native panel reads, including an empty
            // complete fetch so a stale row is replaced.
            if result.discarded_rows == 0
                && let Some(cache_branch) = cache_branch
            {
                runs = warm_shared_cache(
                    &wt,
                    cache_branch,
                    runs,
                    result.discarded_rows,
                    context.as_deref(),
                );
            }
            if runs.is_empty() {
                outln!("no CI runs found");
                return Ok(());
            }
            for r in &runs {
                outln!("{}", format_run_row(r));
            }
        }
        // A fetch failure degrades gracefully — the "never crashes, always a
        // readable state" contract. Under --json, stdout must stay valid JSON,
        // so emit an empty array and send the reason to stderr (exit 0); human
        // mode prints a note. The finding this fixes was a NON-JSON string on
        // stdout under --json, not a missing non-zero exit.
        Err(e) if json_out => {
            msg::warn(&format!(
                "ci: {}",
                thegn_core::terminal_text::display_text(&e.to_string())
            ));
            return super::emit_json(&serde_json::json!({ "error": e.to_string() }));
        }
        Err(e) => outln!(
            "ci: {}",
            thegn_core::terminal_text::display_text(&e.to_string())
        ),
    }
    Ok(())
}

fn detail_warnings(detail: &thegn_svc::ci::CiRunDetail) -> Vec<String> {
    crate::ci_refresh::ci_detail_warnings(detail)
}

fn log_json(
    entry: &thegn_core::ci_log::CiLogEntry,
    source: &str,
    warnings: &[String],
) -> serde_json::Value {
    serde_json::json!({
        "worktree": entry.worktree,
        "run_id": entry.run_id,
        "job_id": entry.job_id,
        "logs": [entry],
        "source": source,
        "fetched_at": entry.fetched_at,
        "truncated": entry.truncated,
        "redacted": entry.redacted,
        "redaction_changed": entry.redaction_changed,
        "warnings": warnings,
    })
}

fn view(cfg: &Config, worktree: Option<String>, run_id: &str) -> Result<()> {
    validate_id_at_cli(run_id)?;
    let (loc, client) = client(cfg, worktree)?;
    match client.run_detail(&loc, run_id) {
        Ok(detail) => {
            for warning in detail_warnings(&detail) {
                msg::warn(&thegn_core::terminal_text::display_text(&warning));
            }
            print_run_detail(&detail.run);
        }
        Err(e) => outln!(
            "ci: {}",
            thegn_core::terminal_text::display_text(&e.to_string())
        ),
    }
    Ok(())
}

fn print_run_detail(run: &CiRun) {
    outln!(
        "{} {} #{}  [{}]  {}",
        glyph(run.state),
        thegn_core::terminal_text::display_text(&run.name),
        run.run_number.unwrap_or(0),
        thegn_core::terminal_text::display_text(&run.status_raw),
        dur(run.started_at.as_deref(), run.finished_at.as_deref())
    );
    if !run.title.is_empty() {
        outln!("  {}", thegn_core::terminal_text::display_text(&run.title));
    }
    if !run.url.is_empty() {
        outln!("  {}", thegn_core::terminal_text::display_text(&run.url));
    }
    for j in &run.jobs {
        print_job(j);
    }
}

fn print_job(j: &CiJob) {
    outln!(
        "  {} {} {:>7}  {}",
        glyph(j.state),
        thegn_core::pipeline_report::display_fit(&j.name, 24),
        dur(j.started_at.as_deref(), j.finished_at.as_deref()),
        thegn_core::terminal_text::display_text(&j.id),
    );
    for s in &j.steps {
        outln!(
            "      {} {}",
            glyph(s.state),
            thegn_core::terminal_text::display_text(&s.name)
        );
    }
}

fn log(
    cfg: &Config,
    worktree: Option<String>,
    run_id: &str,
    job_id: &str,
    json_out: bool,
) -> Result<()> {
    validate_id_at_cli(run_id)?;
    validate_id_at_cli(job_id)?;
    let wt = resolve_worktree(worktree);
    let key = GitLoc::worktree_cache_key(&wt);
    let loc = GitLoc::for_worktree(&wt);
    let (provider, context) = match thegn_svc::ci::provider_and_context_for(&loc, &cfg.ci) {
        Some(value) => value,
        None => {
            let error = anyhow::anyhow!(NO_CI_PROVIDER_MESSAGE);
            if json_out {
                msg::warn(&format!(
                    "ci: {}",
                    thegn_core::terminal_text::display_text(&error.to_string())
                ));
                return super::emit_json(&serde_json::json!({ "error": error.to_string() }));
            }
            return Err(anyhow::anyhow!(
                inert_controls(&error.to_string()).into_owned()
            ));
        }
    };
    let detail = provider
        .run_detail(&loc, run_id)
        .map_err(|error| error.to_string());
    let identity = crate::ci_refresh::log_fill_identity(&detail, run_id, job_id);
    let cached = (cfg.ci.log_cache_runs > 0 && identity.resolved)
        .then(|| {
            Db::open().ok().and_then(|db| {
                db.get_ci_log_for_attempt(&key, run_id, job_id, identity.attempt)
                    .ok()
                    .flatten()
            })
        })
        .flatten();
    let cached = cached.filter(|entry| {
        crate::ci_refresh::served_log_cache_hit(entry, run_id, job_id, context.as_deref())
    });
    let entry = if let Some(mut entry) = cached {
        // Cache rows have already been redacted and bounded. Re-apply the
        // configured policy so a later config change cannot widen a response.
        let (text, truncated) = thegn_core::ci_log::served_window(
            &entry.text,
            None,
            cfg.ci.log_tail_lines,
            cfg.ci.log_max_bytes,
        );
        entry.text = text;
        entry.redacted = true;
        entry.truncated |= truncated;
        Some((entry, "cache", Vec::new()))
    } else {
        None
    };
    let entry = match entry {
        Some(entry) => entry,
        None => {
            for warning in &identity.warnings {
                msg::warn(&thegn_core::terminal_text::display_text(warning));
            }
            let raw = match provider.logs(&loc, run_id, job_id) {
                Ok(raw) => raw,
                Err(error) if json_out => {
                    msg::warn(&format!(
                        "ci: {}",
                        thegn_core::terminal_text::display_text(&error.to_string())
                    ));
                    return super::emit_json(&serde_json::json!({ "error": error.to_string() }));
                }
                Err(error) => {
                    return Err(anyhow::anyhow!(
                        "ci: {}",
                        inert_controls(&error.to_string())
                    ));
                }
            };
            let mut entry = thegn_core::ci_log::CiLogEntry::new(
                key.clone(),
                run_id,
                job_id,
                identity.job_name,
                &raw.text,
                cfg.ci
                    .log_tail_lines
                    .min(thegn_core::ci_log::HARD_MAX_LOG_LINES),
                cfg.ci
                    .log_max_bytes
                    .min(thegn_core::ci_log::HARD_MAX_LOG_BYTES),
                thegn_core::util::now(),
            );
            entry.truncated |= raw.truncated;
            entry.head_sha = identity.head_sha;
            entry.attempt = identity.attempt;
            entry.context = context.unwrap_or_default();
            if cfg.ci.log_cache_runs > 0
                && identity.resolved
                && thegn_core::ci_log::cacheable_log_entry(&entry)
                && let Ok(db) = Db::open()
            {
                let _ = db.put_ci_log(&entry);
            }
            (entry, "provider", identity.warnings)
        }
    };
    let (entry, source, warnings) = entry;
    if json_out {
        return super::emit_json(&log_json(&entry, source, &warnings));
    }
    outln!(
        "{}",
        render_log_output(&entry.text, entry.truncated, cfg.ci.log_tail_lines)
    );
    Ok(())
}

fn rerun_scope(
    caps: &ci::CiCaps,
    failed: bool,
    failed_or_canceled: bool,
) -> Result<RerunScope, &'static str> {
    let scope = if failed_or_canceled {
        RerunScope::FailedOrCanceled
    } else if failed {
        RerunScope::Failed
    } else {
        RerunScope::All
    };
    if caps.supports(scope) {
        return Ok(scope);
    }
    Err(match scope {
        RerunScope::All if caps.supports(RerunScope::FailedOrCanceled) => {
            "this provider can't re-run every job — its retry re-runs failed and canceled jobs: use --failed-or-canceled"
        }
        RerunScope::Failed if caps.supports(RerunScope::FailedOrCanceled) => {
            "this provider can't re-run only failed jobs — its retry includes canceled jobs: use --failed-or-canceled"
        }
        RerunScope::FailedOrCanceled => {
            "this provider can't retry failed and canceled jobs together — use --failed or omit the flag for a full rerun"
        }
        _ => "this provider can't re-run runs",
    })
}

fn rerun(
    cfg: &Config,
    worktree: Option<String>,
    run_id: &str,
    failed: bool,
    failed_or_canceled: bool,
) -> Result<()> {
    validate_id_at_cli(run_id)?;
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let (loc, client) = cancellable_client(cfg, worktree, Arc::clone(&cancel_flag), "ci rerun")?;
    let scope = match rerun_scope(&client.caps(), failed, failed_or_canceled) {
        Ok(scope) => scope,
        Err(message) => msg::die(message),
    };
    let guard = crate::platform::InterruptGuard::install();
    let run_id = run_id.to_string();
    let (result, interrupted) = run_interruptible(
        &cancel_flag,
        || guard.fired(),
        move || client.rerun(&loc, &run_id, scope),
    );
    drop(guard);
    if interrupted {
        msg::die(&interrupted_message("rerun"));
    }
    match result {
        Ok(()) => msg::info(match scope {
            RerunScope::All => "re-running",
            RerunScope::Failed => "re-running failed jobs",
            RerunScope::FailedOrCanceled => "retrying failed and canceled jobs",
        }),
        Err(e) => msg::die(&format!(
            "ci rerun failed: {}",
            inert_controls(&e.to_string())
        )),
    }
    Ok(())
}

fn trigger(
    cfg: &Config,
    worktree: Option<String>,
    workflow: &str,
    input: Vec<String>,
) -> Result<()> {
    thegn_svc::ci::validate_workflow_selector(workflow)
        .map_err(|error| anyhow::anyhow!(inert_controls(&error.to_string()).into_owned()))?;
    let inputs = thegn_svc::ci::parse_trigger_inputs(&input)
        .map_err(|error| anyhow::anyhow!(inert_controls(&error.to_string()).into_owned()))?;
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let (loc, client) = cancellable_client(cfg, worktree, Arc::clone(&cancel_flag), "ci trigger")?;
    if !client.caps().trigger {
        msg::die("this provider can't trigger workflows");
    }
    let guard = crate::platform::InterruptGuard::install();
    let workflow_owned = workflow.to_string();
    let (result, interrupted) = run_interruptible(
        &cancel_flag,
        || guard.fired(),
        move || client.trigger(&loc, &workflow_owned, &inputs),
    );
    drop(guard);
    if interrupted {
        msg::die(&interrupted_message("trigger"));
    }
    match result {
        Ok(()) => msg::info(&format!("triggered {}", inert_controls(workflow))),
        Err(e) => msg::die(&format!(
            "ci trigger failed: {}",
            inert_controls(&e.to_string())
        )),
    }
    Ok(())
}

fn cancel(cfg: &Config, worktree: Option<String>, run_id: &str) -> Result<()> {
    validate_id_at_cli(run_id)?;
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let (loc, client) = cancellable_client(cfg, worktree, Arc::clone(&cancel_flag), "ci cancel")?;
    if !client.caps().cancel {
        msg::die("this provider can't cancel runs");
    }
    let guard = crate::platform::InterruptGuard::install();
    let run_id = run_id.to_string();
    let (result, interrupted) = run_interruptible(
        &cancel_flag,
        || guard.fired(),
        move || client.cancel(&loc, &run_id),
    );
    drop(guard);
    if interrupted {
        msg::die(&interrupted_message("cancel"));
    }
    match result {
        Ok(()) => msg::info("cancelled"),
        Err(e) => msg::die(&format!(
            "ci cancel failed: {}",
            inert_controls(&e.to_string())
        )),
    }
    Ok(())
}

fn detect(cfg: &Config, worktree: Option<String>) -> Result<()> {
    let loc = GitLoc::for_worktree(&resolve_worktree(worktree));
    let detected = ci::detect_ci_configs(std::path::Path::new(&loc.path()));
    if detected.is_empty() {
        outln!("no CI config files detected in this worktree");
    } else {
        outln!("detected CI configs:");
        for line in detect_lines(&detected) {
            outln!("{line}");
        }
    }
    match thegn_svc::ci::resolve_system(&loc, &cfg.ci) {
        Some(sys) => outln!("active provider: {}", sys.label()),
        None => outln!("active provider: none"),
    }
    Ok(())
}

fn detect_lines(detected: &[ci::CiConfig]) -> Vec<String> {
    detected
        .iter()
        .map(|c| {
            thegn_core::terminal_text::display_text(&format!(
                "  {:<16} {}",
                c.system.label(),
                c.files.join(", ")
            ))
            .into_owned()
        })
        .collect()
}

fn render_log_output(text: &str, truncated: bool, tail_lines: usize) -> String {
    let sanitized = inert_controls(text);
    let mut output = String::with_capacity(sanitized.len() + 128);
    if truncated {
        if thegn_core::ci_log::is_failure_window(text) {
            writeln!(
                output,
                "… (showing a window around the first failure, at most {tail_lines} lines)"
            )
            .expect("writing to String cannot fail");
        } else {
            writeln!(output, "… (showing last {tail_lines} lines)")
                .expect("writing to String cannot fail");
        }
    }
    // Scan the borrowed text: building a `CiLog` to ask this copied the whole
    // log (up to `HARD_MAX_LOG_BYTES`) for one line number.
    if let Some(line) = text.lines().position(ci::line_is_failure) {
        writeln!(output, ">> first failure at line {}", line + 1)
            .expect("writing to String cannot fail");
    }
    output.push_str(&sanitized);
    output
}

fn format_run_row(run: &CiRun) -> String {
    format!(
        "{} {} {} {} {:>7}  {}  {}",
        glyph(run.state),
        thegn_core::pipeline_report::display_fit(&run.name, 22),
        thegn_core::pipeline_report::display_fit(&run.branch, 10),
        thegn_core::pipeline_report::display_fit(&run.event, 8),
        dur(run.started_at.as_deref(), run.finished_at.as_deref()),
        thegn_core::terminal_text::display_text(&run.id),
        thegn_core::pipeline_report::display_fit(&run.title, 40),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn ci_run_row_sanitizes_separators_and_keeps_display_cell_widths() {
        let run = ci::CiRun {
            name: "wide 界\trow\r\nnext".to_string(),
            branch: "e\u{301}feat\u{202e}".to_string(),
            event: "push\u{00ad}".to_string(),
            title: "title\u{2028}界".to_string(),
            ..Default::default()
        };
        let line = format_run_row(&run);
        assert!(!line.contains('\n'));
        assert!(!line.contains('\r'));
        assert!(!line.contains('\u{202e}'));
        let columns = line.split(' ').collect::<Vec<_>>();
        assert!(columns.join(" ").contains("\u{FFFD}"));
        assert_eq!(
            thegn_core::ui_text::text_cells(&thegn_core::pipeline_report::display_fit(
                &run.name, 22
            )),
            22
        );
        assert_eq!(
            thegn_core::ui_text::text_cells(&thegn_core::pipeline_report::display_fit(
                &run.branch,
                10
            )),
            10
        );
    }

    #[test]
    fn runs_json_without_provider_is_a_typed_error_object() {
        let output = no_provider_json();
        assert!(output.is_object());
        assert_eq!(output["reason"], "no-provider");
        assert!(
            output["error"]
                .as_str()
                .is_some_and(|message| !message.is_empty())
        );
    }

    #[test]
    fn runs_json_valid_empty_list_stays_an_array() {
        let empty_list = serde_json::to_value(Vec::<CiRun>::new()).unwrap();
        assert_eq!(empty_list, serde_json::json!([]));
        assert_ne!(empty_list, no_provider_json());
    }

    #[test]
    fn runs_warms_the_shared_cache_only_for_the_current_branch() {
        assert_eq!(shared_cache_branch(Some("b"), Some("a")), None);
        assert_eq!(shared_cache_branch(Some("a"), Some("a")), Some("a"));
        assert_eq!(shared_cache_branch(None, Some("a")), None);
        assert_eq!(shared_cache_branch(Some("a"), None), None);
    }

    #[test]
    fn detected_repository_names_are_inert_in_human_output() {
        let detected = [ci::CiConfig {
            system: thegn_core::ci::CiSystem::GithubActions,
            files: vec![
                ".github/workflows/\u{1b}]52;c;SGVsbG8=\u{7}".into(),
                "\u{1b}[2Jworkflow.yml\u{009d}title".into(),
            ],
        }];
        let output = detect_lines(&detected).join("\n");
        assert!(!output.contains('\u{1b}'));
        assert!(!output.contains('\u{009d}'));
        assert!(output.contains("workflow.yml"));
    }

    #[test]
    fn human_log_output_bytes_make_terminal_controls_inert() {
        let hostile = concat!(
            "ordinary failure\n",
            "\u{1b}]52;c;SGVsbG8=\u{7}\n",
            "\u{1b}[2J\n",
            "\u{1b}_APC payload\u{1b}\\\n",
            "\u{1b}P DCS payload\u{1b}\\\n",
            "\u{009d}C1 OSC\u{009c}\n",
            "split control starts\u{1b}\n[2J remains text\n",
        );
        let bytes = render_log_output(hostile, true, 20).into_bytes();
        assert!(!bytes.contains(&0x1b));
        let rendered = String::from_utf8(bytes).unwrap();
        assert!(
            !rendered
                .chars()
                .any(|c| ('\u{0080}'..='\u{009f}').contains(&c))
        );
        assert!(rendered.contains("ordinary failure\n"));
        assert!(rendered.contains("^["));
        assert!(rendered.contains("\\u{7}"));
        assert!(rendered.contains("split control starts^[\n[2J remains text"));
    }

    #[test]
    fn human_log_output_labels_tails_and_failure_windows() {
        let tail = render_log_output("ordinary tail\n", true, 20);
        assert!(tail.starts_with("… (showing last 20 lines)\n"));

        let window = render_log_output(
            "... earlier log lines omitted ...\nerror: boom\n... later log lines omitted ...\n",
            true,
            20,
        );
        assert!(
            window.starts_with("… (showing a window around the first failure, at most 20 lines)\n")
        );
    }

    #[test]
    fn cli_rejects_bad_ci_targets_before_cache_or_provider_access() {
        let config = Config::default();
        let log_result = log(
            &config,
            Some("/path/that/need-not-exist".into()),
            "--help",
            "1",
            true,
        );
        assert!(log_result.unwrap_err().to_string().contains("--help"));
        let bad_job = log(
            &config,
            Some("/path/that/need-not-exist".into()),
            "1",
            "1e5",
            true,
        );
        assert!(bad_job.unwrap_err().to_string().contains("1e5"));

        let bad_ref = runs(
            &config,
            Some("/path/that/need-not-exist".into()),
            Some("bad ref".into()),
            None,
            true,
        );
        assert!(bad_ref.unwrap_err().to_string().contains("bad ref"));

        let rerun_result = rerun(&config, None, "01", false, false);
        assert!(rerun_result.unwrap_err().to_string().contains("01"));

        let cancel_result = cancel(&config, None, "--help");
        assert!(cancel_result.unwrap_err().to_string().contains("--help"));

        let trigger_result = trigger(&config, None, "--help", Vec::new());
        assert!(trigger_result.unwrap_err().to_string().contains("--help"));
    }

    #[test]
    fn detail_warnings_name_an_incomplete_job_list() {
        let incomplete = thegn_svc::ci::CiRunDetail {
            run: CiRun {
                jobs: vec![CiJob::default(), CiJob::default()],
                ..CiRun::default()
            },
            discarded_jobs: 0,
            incomplete: Some(thegn_svc::ci::CiDetailIncomplete::PageBudget { pages: 50 }),
        };
        let warnings = detail_warnings(&incomplete);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("incomplete"));
        assert!(warnings[0].contains("2 job(s)"));

        let malformed = thegn_svc::ci::CiRunDetail {
            run: CiRun::default(),
            discarded_jobs: 1,
            incomplete: None,
        };
        let warnings = detail_warnings(&malformed);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("malformed job row"));

        let clean = thegn_svc::ci::CiRunDetail {
            run: CiRun::default(),
            discarded_jobs: 0,
            incomplete: None,
        };
        assert!(detail_warnings(&clean).is_empty());
    }

    #[test]
    fn rerun_scope_cli_refuses_unsupported_scopes_with_guidance() {
        let gitlab = ci::CiCaps {
            rerun: true,
            rerun_failed_or_canceled: true,
            ..ci::CiCaps::default()
        };
        let refused_all = rerun_scope(&gitlab, false, false);
        assert!(matches!(refused_all, Err(message) if message.contains("--failed-or-canceled")));
        assert_eq!(
            rerun_scope(&gitlab, false, true),
            Ok(RerunScope::FailedOrCanceled)
        );

        let github = ci::CiCaps {
            rerun: true,
            rerun_all: true,
            rerun_failed: true,
            ..ci::CiCaps::default()
        };
        assert_eq!(rerun_scope(&github, false, false), Ok(RerunScope::All));
        assert_eq!(rerun_scope(&github, true, false), Ok(RerunScope::Failed));
    }

    #[test]
    fn trigger_inputs_cli_refuses_malformed_entries_before_provider_access() {
        let result = trigger(
            &Config::default(),
            Some("/path/that/need-not-exist".into()),
            "ci.yml",
            vec!["novalue".into()],
        );
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("invalid workflow input")
        );
    }

    #[test]
    fn interrupt_cancels_the_running_mutation_and_reports_it() {
        let cancel = Arc::new(AtomicBool::new(false));
        let fired_calls = AtomicUsize::new(0);
        let cancel_op = Arc::clone(&cancel);
        let result = run_interruptible(
            &cancel,
            || fired_calls.fetch_add(1, Ordering::SeqCst) + 1 == 3,
            move || {
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while std::time::Instant::now() < deadline {
                    if cancel_op.load(Ordering::SeqCst) {
                        return true;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                false
            },
        );

        assert_eq!(result, (true, true));
        assert!(cancel.load(Ordering::SeqCst));
    }

    #[test]
    fn uninterrupted_mutation_returns_its_value() {
        let cancel = Arc::new(AtomicBool::new(false));
        let result = run_interruptible(&cancel, || false, || 7);

        assert_eq!(result, (7, false));
        assert!(!cancel.load(Ordering::SeqCst));
    }

    #[test]
    fn finished_mutation_does_not_wait_out_the_interrupt_poll() {
        let cancel = Arc::new(AtomicBool::new(false));
        let started = std::time::Instant::now();
        let result = run_interruptible_every(
            Duration::from_secs(5),
            &cancel,
            || false,
            || {
                // Long enough that the waiter is already blocked.
                std::thread::sleep(Duration::from_millis(50));
                7
            },
        );

        assert_eq!(result, (7, false));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "completion must wake the waiter, not the next poll: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn interrupt_recorded_before_the_wait_is_reported_with_a_fast_worker() {
        let cancel = Arc::new(AtomicBool::new(false));
        let result = run_interruptible(&cancel, || true, || 7);

        assert_eq!(result, (7, true));
        assert!(cancel.load(Ordering::SeqCst));
    }

    #[test]
    fn interrupt_arriving_during_the_final_wait_is_reported() {
        let cancel = Arc::new(AtomicBool::new(false));
        let checks = AtomicUsize::new(0);
        let result = run_interruptible_every(
            Duration::from_secs(5),
            &cancel,
            || checks.fetch_add(1, Ordering::SeqCst) > 0,
            || {
                std::thread::sleep(Duration::from_millis(20));
                7
            },
        );

        assert_eq!(result, (7, true));
        assert!(cancel.load(Ordering::SeqCst));
        assert_eq!(checks.load(Ordering::SeqCst), 2);
    }

    #[test]
    #[should_panic(expected = "ci mutation boom")]
    fn panicking_mutation_wakes_the_waiter_and_propagates() {
        let cancel = Arc::new(AtomicBool::new(false));
        let _: ((), bool) = run_interruptible_every(
            Duration::from_secs(5),
            &cancel,
            || false,
            || panic!("ci mutation boom"),
        );
    }

    #[test]
    fn run_cache_json_hands_back_the_rows_it_serialized() {
        let runs = vec![
            CiRun {
                id: "11".into(),
                name: "build".into(),
                ..Default::default()
            },
            CiRun {
                id: "12".into(),
                name: "test".into(),
                ..Default::default()
            },
        ];
        let (json, returned) = run_cache_json(runs.clone(), 0, Some("github:example.test/o/r"));
        assert_eq!(returned, runs);
        let cache = ci::decode_run_cache(&json).expect("cache envelope decodes");
        assert_eq!(cache.runs, runs);
        assert_eq!(cache.discarded_rows, 0);
        assert_eq!(cache.context, "github:example.test/o/r");

        let (json, _) = run_cache_json(Vec::new(), 0, None);
        assert_eq!(ci::decode_run_cache(&json).unwrap().context, "");

        let payload = "x".repeat(8 * 1024);
        let large_runs = || {
            (0..8)
                .map(|index| CiRun {
                    id: format!("{index}-{payload}"),
                    name: payload.clone(),
                    title: payload.clone(),
                    event: payload.clone(),
                    branch: payload.clone(),
                    sha: payload.clone(),
                    status_raw: payload.clone(),
                    url: payload.clone(),
                    started_at: Some(payload.clone()),
                    finished_at: Some(payload.clone()),
                    ..Default::default()
                })
                .collect::<Vec<_>>()
        };
        let context = "github:example.test/o/r";
        let baseline_cache = thegn_core::ci::CiRunCache {
            runs: large_runs(),
            discarded_rows: 0,
            context: context.to_string(),
        };
        let (baseline_json, baseline) = crate::proc_workload_alloc::measure(|| {
            serde_json::to_string(&baseline_cache).expect("baseline cache serializes")
        });
        drop(baseline_cache);
        // Build the input outside the measured scope, as for the baseline.
        let runs = large_runs();
        let ((json, returned), actual) =
            crate::proc_workload_alloc::measure(|| run_cache_json(runs, 0, Some(context)));
        assert_eq!(returned, large_runs());
        assert_eq!(json, baseline_json);
        assert!(
            actual.requested_bytes < baseline.requested_bytes + 16 * 1024,
            "run_cache_json must not deep-clone the run list: baseline={} actual={}",
            baseline.requested_bytes,
            actual.requested_bytes
        );
    }

    #[test]
    fn human_log_output_marks_the_first_failure_line() {
        let text = "setup ok\nstill ok\nerror: boom\nerror: later\n";
        let rendered = render_log_output(text, false, 20);
        assert!(
            rendered.starts_with(">> first failure at line 3\n"),
            "{rendered:?}"
        );
        let expected = ci::CiLog {
            text: text.to_string(),
            truncated: false,
        }
        .first_failure_line();
        assert_eq!(expected, Some(2));
        assert!(rendered.ends_with(text));
        assert!(!render_log_output("all good\n", false, 20).contains("first failure"));

        let mut large = String::from("##[error] boom\n");
        while large.len() < 256 * 1024 {
            large.push_str("ordinary log output without markers\n");
        }
        let (rendered, counts) =
            crate::proc_workload_alloc::measure(|| render_log_output(&large, false, 20));
        assert!(rendered.starts_with(">> first failure at line 1\n"));
        assert!(rendered.ends_with(&large));
        // The sanitizer allocates one buffer of text.len() and the returned
        // output allocates text.len() + 128; a restored throwaway CiLog would
        // add another text.len().
        let budget = (large.len() * 2 + 1024) as u64;
        assert!(
            counts.requested_bytes <= budget,
            "render_log_output must not copy the log text: {} bytes > {budget} ({counts:?})",
            counts.requested_bytes
        );
    }

    #[test]
    fn log_json_embeds_the_entry_once_with_its_text() {
        let entry = thegn_core::ci_log::CiLogEntry {
            run_id: "1".into(),
            job_id: "2".into(),
            text: "line one\nline two\n".into(),
            truncated: true,
            ..Default::default()
        };
        let value = log_json(&entry, "cache", &[]);
        assert_eq!(value["logs"].as_array().map(Vec::len), Some(1));
        assert_eq!(value["logs"][0], serde_json::to_value(&entry).unwrap());
        assert_eq!(value["truncated"], true);

        let large_entry = thegn_core::ci_log::CiLogEntry {
            run_id: "1".into(),
            job_id: "2".into(),
            text: "line one\n".repeat(32 * 1024),
            truncated: true,
            ..Default::default()
        };
        let (value, counts) =
            crate::proc_workload_alloc::measure(|| log_json(&large_entry, "cache", &[]));
        assert_eq!(
            value["logs"][0]["text"].as_str(),
            Some(large_entry.text.as_str())
        );
        assert_eq!(value["truncated"], true);
        // The serialized Value owns one copy of the text; a restored
        // `entry.clone()` would allocate a second full copy.
        let budget = (large_entry.text.len() + 32 * 1024) as u64;
        assert!(
            counts.requested_bytes <= budget,
            "log_json must not clone the entry text: {} bytes > {budget} ({counts:?})",
            counts.requested_bytes
        );
    }

    #[test]
    fn interrupted_message_does_not_claim_success() {
        let message = interrupted_message("cancel");

        assert!(message.contains("interrupted"));
        assert!(message.contains("may or may not"));
        assert!(!message.contains("cancelled\n"));
        assert!(!message.contains("done"));
    }

    #[test]
    fn cancellable_client_refuses_when_the_location_is_unreadable() {
        let state = crate::testenv::IsolatedState::new();
        std::fs::create_dir_all(state.state_home().join("thegn/thegn.db")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let result = cancellable_client(
            &Config::default(),
            Some(dir.path().display().to_string()),
            Arc::new(AtomicBool::new(false)),
            "ci cancel",
        );
        assert!(matches!(result, Err(error) if format!("{error:#}").contains("ci cancel refused")));
    }

    #[test]
    fn log_json_carries_fill_warnings() {
        let entry = thegn_core::ci_log::CiLogEntry::default();

        assert_eq!(
            log_json(&entry, "provider", &["w".into()])["warnings"],
            serde_json::json!(["w"])
        );
        assert_eq!(
            log_json(&entry, "cache", &[])["warnings"],
            serde_json::json!([])
        );
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test-only: runs git init/remote in a temp repo, never on the event loop"
    )]
    fn runs_human_empty_result_refreshes_current_branch_cache() {
        let gh_bin = tempfile::tempdir().unwrap();
        let gh = gh_bin.path().join("gh");
        std::fs::write(&gh, "#!/bin/sh\nexit 1\n").unwrap();
        thegn_core::fsperm::make_executable_for_test(&gh).unwrap();
        let path = format!(
            "{}:{}",
            gh_bin.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let _state = thegn_core::testenv::IsolatedState::with_env(&[("PATH", &path)]);

        let worktree = tempfile::tempdir().unwrap();
        for args in [
            &["init", "-q", "-b", "feature"][..],
            &["remote", "add", "origin", "https://github.com/o/b.git"][..],
            // An unborn HEAD has no current branch, so the cache needs a commit.
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ][..],
        ] {
            let status = thegn_core::util::git_cmd(worktree.path())
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .status()
                .unwrap();
            assert!(status.success());
        }
        let script = r#"#!/bin/sh
case " $* " in
  *" api user "*) printf '41\n' ;;
  *) printf '[]\n' ;;
esac
"#;
        std::fs::write(&gh, script).unwrap();
        thegn_core::fsperm::make_executable_for_test(&gh).unwrap();

        runs(
            &Config::default(),
            Some(worktree.path().display().to_string()),
            Some("feature".into()),
            None,
            false,
        )
        .unwrap();

        let key = GitLoc::worktree_cache_key(worktree.path());
        let db = Db::open().unwrap();
        use thegn_core::store::CacheStore;
        let (json, branch, _) = db
            .get_ci_cache_entry(&key)
            .unwrap()
            .expect("empty run list refreshes the cache");
        assert_eq!(branch, "feature");
        let cache: thegn_core::ci::CiRunCache = serde_json::from_str(&json).unwrap();
        assert!(cache.runs.is_empty());
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test-only: runs git init/remote in a temp repo, never on the event loop"
    )]
    fn log_miss_writes_and_reads_each_observed_attempt() {
        let gh_bin = tempfile::tempdir().unwrap();
        let gh = gh_bin.path().join("gh");
        std::fs::write(&gh, "#!/bin/sh\nexit 1\n").unwrap();
        thegn_core::fsperm::make_executable_for_test(&gh).unwrap();
        let path = format!(
            "{}:{}",
            gh_bin.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let _state = thegn_core::testenv::IsolatedState::with_env(&[("PATH", &path)]);

        let worktree = tempfile::tempdir().unwrap();
        for args in [
            &["init", "-q", "-b", "feature"][..],
            &["remote", "add", "origin", "https://github.com/o/b.git"][..],
        ] {
            let status = thegn_core::util::git_cmd(worktree.path())
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .status()
                .unwrap();
            assert!(status.success());
        }

        let attempt_file = gh_bin.path().join("attempt");
        std::fs::write(&attempt_file, "1").unwrap();
        let script = format!(
            r#"#!/bin/sh
case " $* " in
  *" api user "*) printf '41\n' ;;
  *"run view --json"*) attempt=$(cat '{}'); printf '%s\n' "{{\"databaseId\":1,\"name\":\"build\",\"status\":\"completed\",\"conclusion\":\"failure\",\"headSha\":\"known-head\",\"attempt\":$attempt,\"jobs\":[{{\"databaseId\":2,\"name\":\"job\",\"status\":\"completed\",\"conclusion\":\"failure\",\"steps\":[]}}]}}" ;;
  *"run view --job"*) attempt=$(cat '{}'); printf 'attempt-%s-log\n' "$attempt" ;;
  *) printf '[]\n' ;;
esac
"#,
            attempt_file.display(),
            attempt_file.display(),
        );
        std::fs::write(&gh, script).unwrap();
        thegn_core::fsperm::make_executable_for_test(&gh).unwrap();

        let cfg = Config {
            ci: thegn_core::config_ci::CiConfig {
                log_cache_runs: 4,
                ..Default::default()
            },
            ..Default::default()
        };
        let key = GitLoc::worktree_cache_key(worktree.path());
        for (attempt, expected) in [(1_u64, "attempt-1-log\n"), (2, "attempt-2-log\n")] {
            std::fs::write(&attempt_file, attempt.to_string()).unwrap();
            log(
                &cfg,
                Some(worktree.path().display().to_string()),
                "1",
                "2",
                true,
            )
            .unwrap();
            let db = Db::open().unwrap();
            use thegn_core::store::CacheStore;
            let cached = db
                .get_ci_log_for_attempt(&key, "1", "2", Some(attempt))
                .unwrap()
                .unwrap();
            assert_eq!(cached.attempt, Some(attempt));
            assert_eq!(cached.text, expected);
        }
    }
}
