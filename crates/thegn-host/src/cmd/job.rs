//! `thegn job run` — run a typed build/test/lint recipe on the project's explicitly
//! selected runner (`[jobs] runner`, or `--runner <env>`).
//!
//! The recipe is one of a closed set (`cargo-build`, `cargo-test`, `cargo-clippy`,
//! `cargo-nextest`); there is no
//! free-form command. The source is pinned into the spec, and the route
//! (`submit_selected`) refuses any runner
//! that does not return a receipt for exactly that source and recipe. Ctrl-C
//! cancels the job. The process exits with the job's exit code.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use thegn_core::config::Config;
use thegn_core::outln;
use thegn_svc::selected_job::{
    self, ExactCommitSource, Recipe, RunnerRefusal, SelectedCancel, SelectedCompletion,
    SelectedFailure, SelectedJobResult,
};

use crate::selected_runner::{self, AttemptSummary};

/// Default wall clock for a recipe, in seconds (the executors clamp it to their
/// own limit).
pub(crate) const DEFAULT_DEADLINE_SECS: u64 = 1800;
/// The longest `--deadline` accepted (24 hours).
const MAX_DEADLINE_SECS: u64 = 86_400;
const INTERRUPT_POLL: Duration = Duration::from_millis(100);

fn refuse_agent_only_runner(cfg: &Config, env_name: &str) -> Result<()> {
    if let Some(env) = cfg.env.get(env_name)
        && env.placement == thegn_core::config::PlacementMode::AgentOnly
    {
        let refusal = thegn_core::placement::Placement::AgentOnly {
            provider: env.provider.provider.clone(),
            environment: env_name.to_string(),
        }
        .transport_refusal()
        .map(|reason| reason.to_string())
        .unwrap_or_else(|| "agent-only environment does not support shell jobs".to_string());
        bail!("{refusal}");
    }
    Ok(())
}

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// Run a build, test or lint recipe on the project's selected runner, then
    /// print its receipt and exit with the job's exit code.
    Run(RunArgs),
    /// Resume an SSH job that lost contact: follow it on the builder, print its
    /// receipt and exit with the job's exit code. Ctrl-C cancels the job.
    Attach {
        /// The `attempt id` of an SSH receipt.
        #[arg(value_name = "ATTEMPT_ID")]
        attempt_id: String,
    },
    /// Show where this project's build/test recipes run and why, without
    /// dispatching anything.
    Route {
        /// Print one JSON document instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Wrapper entry point: run a qualified `cargo build` / `cargo test` on the
    /// project's runner when it opted in (`route = "auto"`), otherwise run the
    /// real tool untouched. Use `-- cargo <args>`.
    Shim(super::job_shim::ShimArgs),
    /// Write PATH wrappers for the shim and print the shell lines that enable
    /// them.
    ShimInstall(super::job_shim::ShimInstallArgs),
    /// Show which commands of a shell line the automatic route would send to
    /// the runner and which stay local, and why.
    Match(super::job_shim::MatchArgs),
}

/// The closed set of recipes `job run` can submit.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
#[expect(
    clippy::enum_variant_names,
    reason = "variant names are the public `cargo-*` recipe values clap derives"
)]
pub enum RecipeArg {
    /// `cargo build` in the pinned snapshot.
    CargoBuild,
    /// `cargo test` in the pinned snapshot.
    CargoTest,
    /// `cargo clippy` in the pinned snapshot.
    CargoClippy,
    /// `cargo nextest run` in the pinned snapshot.
    CargoNextest,
}

impl RecipeArg {
    pub(crate) fn recipe(self) -> Recipe {
        match self {
            Self::CargoBuild => Recipe::CargoBuild,
            Self::CargoTest => Recipe::CargoTest,
            Self::CargoClippy => Recipe::CargoClippy,
            Self::CargoNextest => Recipe::CargoNextest,
        }
    }
}

#[derive(clap::Args, Clone, Debug)]
pub struct RunArgs {
    /// The env (`[env.<name>]`, provider sprites/vercel or SSH placement) that runs the job.
    /// Defaults to `[jobs] runner`.
    #[arg(long, value_name = "ENV")]
    pub runner: Option<String>,
    /// Longest wall clock for the recipe, in seconds. The runner clamps it to
    /// its own limit.
    #[arg(
        long,
        value_name = "SECS",
        default_value_t = DEFAULT_DEADLINE_SECS,
        value_parser = clap::value_parser!(u64).range(1..=MAX_DEADLINE_SECS)
    )]
    pub deadline: u64,
    /// What to run.
    #[arg(value_enum)]
    pub recipe: RecipeArg,
}

pub fn run(cfg: &Config, action: Action) -> Result<()> {
    match action {
        Action::Run(args) => run_recipe(cfg, &args),
        Action::Attach { attempt_id } => attach(attempt_id),
        Action::Route { json } => route(cfg, json),
        Action::Shim(args) => super::job_shim::shim(cfg, &args),
        Action::ShimInstall(args) => super::job_shim::install(&args),
        Action::Match(args) => super::job_shim::match_line(&args),
    }
}

/// `thegn job attach`: everything needed is in the attempt file, so it works
/// from any directory and after the config changed.
fn attach(attempt_id: String) -> Result<()> {
    refuse_recursion(selected_job::inside_selected_job())?;
    let runner = thegn_svc::ssh_job::SshSelectedRunner::from_attempt(
        &thegn_svc::ssh_job::attempts_root(),
        &attempt_id,
    )?;
    let alias = runner.alias().to_owned();
    thegn_core::msg::info(&format!(
        "attaching to {attempt_id} on {alias}; Ctrl-C cancels the job"
    ));
    let guard = crate::platform::InterruptGuard::install();
    let cancel = SelectedCancel::new();
    let work = {
        let cancel = cancel.clone();
        thegn_core::thread_name::spawn_named("thegn-attach", move || {
            crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
            runner.attach(&attempt_id, &cancel)
        })
    };
    let mut interrupted = false;
    while !work.is_finished() {
        if !interrupted && guard.fired() {
            interrupted = true;
            cancel.cancel();
            thegn_core::msg::warn("interrupt received: cancelling the remote job");
        }
        if guard.count() >= 2 {
            thegn_core::msg::warn(
                "second interrupt: leaving now. The job may still be running; run \
                 `thegn job attach` again to check it",
            );
            std::process::exit(130);
        }
        std::thread::sleep(INTERRUPT_POLL);
    }
    let attached = match work.join() {
        Ok(attached) => attached,
        Err(payload) => std::panic::resume_unwind(payload),
    };
    drop(guard);
    let (result, deadline_secs) = attached?;
    let env_name = alias.strip_prefix("ssh-").unwrap_or(&alias);
    outln!(
        "{}",
        render_receipt(env_name, &alias, deadline_secs, &result, None)
    );
    let code = exit_code(result.completion);
    if code != super::EXIT_OK {
        std::process::exit(code);
    }
    Ok(())
}

/// The effective destination for one project, as the route inspector shows it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct RouteReport {
    project: String,
    /// `sprites`, `vercel`, `ssh`, `unavailable` or `local`.
    destination: String,
    /// The `[env.<name>]` runner; empty when local.
    env: String,
    /// `project`, `global`, `unset` or `refused`.
    source: &'static str,
    reason: String,
    /// `ready`, `local` or `invalid: <why>`. Never resolves a token.
    status: String,
    /// `auto` when the shell shim routes this project's qualified recipes,
    /// else `off`.
    automatic: &'static str,
}

fn route_report(cfg: &Config, repo_root: &std::path::Path, project: &str) -> RouteReport {
    use thegn_core::config::RunnerSource;
    let choice = cfg.repo_job_runner(repo_root);
    let source = match choice.source {
        RunnerSource::Project => "project",
        RunnerSource::Global => "global",
        RunnerSource::Unset => "unset",
        RunnerSource::Refused(_) => "refused",
    };
    let reason = choice.reason();
    let automatic = cfg.repo_job_route(repo_root).as_str();
    if choice.env.is_empty() {
        return RouteReport {
            project: project.to_owned(),
            destination: "local".to_owned(),
            env: String::new(),
            source,
            reason,
            status: "local".to_owned(),
            automatic,
        };
    }
    let selected = cfg.env.get(&choice.env);
    let (destination, status) = if let Some(env) =
        selected.filter(|env| env.placement == thegn_core::config::PlacementMode::Ssh)
    {
        match selected_runner::effective_ssh_target(cfg, &choice.env, env, project) {
            Ok(_) => ("ssh".to_owned(), "ready".to_owned()),
            Err(why) => ("ssh".to_owned(), format!("invalid: {why}")),
        }
    } else {
        let provider = selected.map(|env| env.provider.provider.trim().to_owned());
        match provider.as_deref() {
            None => (
                "unavailable".to_owned(),
                format!("invalid: no [env.{}] is configured", choice.env),
            ),
            Some(p) if matches!(p, "sprites" | "vercel") => (p.to_owned(), "ready".to_owned()),
            Some(p) => (
                p.to_owned(),
                format!(
                    "invalid: [env.{}] must use provider sprites or vercel",
                    choice.env
                ),
            ),
        }
    };
    RouteReport {
        project: project.to_owned(),
        destination,
        env: choice.env,
        source,
        reason,
        status,
        automatic,
    }
}

fn render_route(report: &RouteReport) -> String {
    let env = if report.env.is_empty() {
        String::new()
    } else {
        format!(" (env {})", report.env)
    };
    format!(
        "project: {}\nroute: {}{env}\nreason: {}\nstatus: {}\nautomatic: {}",
        report.project, report.destination, report.reason, report.status, report.automatic
    )
}

/// `thegn job route`: print the effective destination and reason. Read-only:
/// nothing is built, resolved against a secret store, or sent.
fn route(cfg: &Config, json: bool) -> Result<()> {
    let worktree = super::resolve_worktree(None);
    let repo_root = thegn_core::repo::main_worktree(&worktree).ok_or_else(|| {
        anyhow::Error::new(super::NotFound(format!(
            "not a git repository: {}",
            worktree.display()
        )))
    })?;
    let project = selected_runner::project_key(&repo_root)
        .unwrap_or_else(|| thegn_core::repo::repo_name_from_path(&repo_root));
    let report = route_report(cfg, &repo_root, &project);
    if json {
        return super::emit_json(&report);
    }
    outln!("{}", render_route(&report));
    Ok(())
}

/// Refuse to start a selected job from inside one: the launchers set the marker
/// in the recipe's environment, so a recipe that shells back into `thegn job
/// run` cannot fan out.
fn refuse_recursion(inside: bool) -> Result<()> {
    if inside {
        bail!(
            "refusing to run a selected job from inside one ({} is set): a recipe cannot \
             start another remote job",
            selected_job::SELECTED_JOB_ENV
        );
    }
    Ok(())
}

/// The commit an SSH job is bound to when the agent submits it. Resolve the
/// object id once so a ref move cannot change the source during submission.
fn head_commit(worktree: &std::path::Path) -> Result<String> {
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    let cancel = AtomicBool::new(false);
    let policy = thegn_core::git_run::GitPolicy {
        deadline: Duration::from_secs(2),
        stdout_cap: 1024,
        stderr_tail: 1024,
        empty_ok: false,
    };
    let output = thegn_core::git_run::git_run(
        worktree,
        &["rev-parse", "--verify", "HEAD^{commit}"],
        &policy,
        &cancel,
    );
    let bytes = match output {
        thegn_core::git_run::GitOutcome::Ok(bytes) => bytes,
        other => return Err(anyhow!("cannot pin the SSH job's HEAD commit: {other}")),
    };
    let commit = String::from_utf8(bytes)
        .map_err(|error| anyhow!("Git returned a non-UTF-8 commit id: {error}"))?
        .trim()
        .to_owned();
    if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("Git returned an invalid HEAD commit id");
    }
    Ok(commit)
}

/// The env `job run` submits to: a non-blank `--runner`, else the project's
/// effective choice (its binding, or the global key when it has none).
///
/// The choice already folds in the global key, so nothing here falls back to
/// it again. That matters for a refused (ambiguous) project block, which
/// selects no runner: reading `[jobs] runner` afterwards would run the job on
/// the global runner while `thegn job route` reports the project as refused.
fn requested_runner(
    flag: Option<&str>,
    choice: &thegn_core::config::RunnerChoice,
) -> Result<String> {
    if let Some(name) = flag.map(str::trim).filter(|name| !name.is_empty()) {
        return Ok(name.to_owned());
    }
    if let thegn_core::config::RunnerSource::Refused(_) = choice.source {
        bail!(
            "{}. Fix the project block, or name the runner with --runner <env>",
            choice.reason()
        );
    }
    if choice.env.is_empty() {
        return Err(selected_runner::RunnerError::NotSelected.into());
    }
    Ok(choice.env.clone())
}

pub(crate) fn run_recipe(cfg: &Config, args: &RunArgs) -> Result<()> {
    refuse_recursion(selected_job::inside_selected_job())?;
    let worktree = super::resolve_worktree(None);
    let repo_root = thegn_core::repo::main_worktree(&worktree).ok_or_else(|| {
        anyhow::Error::new(super::NotFound(format!(
            "not a git repository: {}",
            worktree.display()
        )))
    })?;
    // `--runner` wins, then this project's binding, then the global key.
    let choice = cfg.repo_job_runner(&repo_root);
    let requested = requested_runner(args.runner.as_deref(), &choice)?;
    let env_name = selected_runner::select_env(cfg, Some(requested.as_str()))?;
    refuse_agent_only_runner(cfg, env_name)?;
    let project = selected_runner::project_key(&repo_root).ok_or_else(|| {
        anyhow!(
            "cannot derive a project name from {}; it needs an ASCII letter or digit",
            repo_root.display()
        )
    })?;
    // The runtime that drives the executor's provider calls. The work thread
    // below blocks on it through `submit`; this thread only watches for Ctrl-C.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("thegn-job-rt")
        .build()
        .map_err(|error| anyhow!("cannot start the job runtime: {error}"))?;
    let ssh_commit = cfg
        .env
        .get(env_name)
        .filter(|env| env.placement == thegn_core::config::PlacementMode::Ssh)
        .map(|_| head_commit(&worktree))
        .transpose()?;
    let runner = Arc::new(if let Some(commit) = &ssh_commit {
        selected_runner::build_for_commit(
            cfg,
            env_name,
            &project,
            &worktree,
            rt.handle().clone(),
            ExactCommitSource::new(&worktree, commit.clone()),
        )?
    } else {
        selected_runner::build(cfg, env_name, &project, &worktree, rt.handle().clone())?
    });
    let alias = runner.alias().to_owned();
    let ssh = ssh_commit.is_some();
    let recipe = args.recipe.recipe();
    let deadline = Duration::from_secs(args.deadline);
    let admission = Duration::from_secs(cfg.jobs.admission_timeout_secs);
    thegn_core::msg::info(&format!(
        "running {} on {alias} (env {env_name}); Ctrl-C cancels",
        selected_job::recipe_name(recipe)
    ));

    let guard = crate::platform::InterruptGuard::install();
    let cancel = SelectedCancel::new();
    let work = {
        let runner = Arc::clone(&runner);
        let cancel = cancel.clone();
        let alias = alias.clone();
        let worktree = worktree.clone();
        thegn_core::thread_name::spawn_named("thegn-job-run", move || {
            crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
            match ssh_commit {
                Some(commit) => selected_job::run_selected_commit(
                    runner.selected(),
                    &alias,
                    recipe,
                    &ExactCommitSource::new(&worktree, commit),
                    deadline,
                    &cancel,
                    admission,
                ),
                None => selected_job::run_selected(
                    runner.selected(),
                    &alias,
                    recipe,
                    &worktree,
                    deadline,
                    &cancel,
                    admission,
                ),
            }
        })
    };
    let started_ms = thegn_core::util::now_ms();
    let mut interrupted = false;
    while !work.is_finished() {
        if !interrupted && guard.fired() {
            interrupted = true;
            cancel.cancel();
            thegn_core::msg::warn("interrupt received: cancelling the remote job");
        }
        if guard.count() >= 2 {
            thegn_core::msg::warn(&second_interrupt_text(ssh, &project));
            std::process::exit(130);
        }
        std::thread::sleep(INTERRUPT_POLL);
    }
    let submitted = match work.join() {
        Ok(submitted) => submitted,
        Err(payload) => std::panic::resume_unwind(payload),
    };
    drop(guard);
    // Local failure before anything was sent (snapshot or spec).
    let outcome = submitted?;
    let summary = outcome
        .as_ref()
        .ok()
        .and_then(|result| runner.latest_attempt(result, started_ms));
    let result = match outcome {
        Ok(result) => result,
        Err(SelectedFailure::Refused(refusal)) => {
            bail!("{}", refusal_text(&refusal, admission))
        }
        Err(SelectedFailure::Unproven(refusal)) => {
            if matches!(refusal, RunnerRefusal::SourceMismatch { .. }) {
                bail!(
                    "the worktree changed while the job was starting, so the runner refused \
                     before dispatch: nothing ran ({refusal}). Run it again"
                )
            }
            bail!(
                "job outcome unproven: {refusal}. The recipe may have run; check the runner's \
                 ledger before retrying"
            )
        }
    };
    outln!(
        "{}",
        render_receipt(env_name, &alias, args.deadline, &result, summary)
    );
    rt.shutdown_timeout(Duration::from_secs(2));
    let code = exit_code(result.completion);
    if code != super::EXIT_OK {
        std::process::exit(code);
    }
    Ok(())
}

/// What a second Ctrl-C leaves behind. SSH jobs have no ledger row to
/// reconcile; only `job attach` picks them up.
fn second_interrupt_text(ssh: bool, project: &str) -> String {
    if ssh {
        let attempts = thegn_svc::ssh_job::attempts_root().join(project);
        format!(
            "second interrupt: leaving now. The job may still be running on the builder; run \
             `thegn job attach <attempt-id>` with the newest file name (without .json) in {}",
            attempts.display()
        )
    } else {
        "second interrupt: leaving now. A remote attempt may still be running; it stops at its \
         deadline, and the next daemon start (or a later `thegn job run`) reconciles its \
         ledger row"
            .to_owned()
    }
}

/// The message for a refusal before dispatch. An unavailable runner names the
/// bound that was waited and the explicit local escape.
pub(crate) fn refusal_text(refusal: &RunnerRefusal, admission: Duration) -> String {
    match refusal {
        RunnerRefusal::RunnerUnavailable(_) => format!(
            "job refused before dispatch, nothing ran: {refusal} (waited {}s for the runner to \
             admit it; `[jobs] admission_timeout_secs` sets the bound). Nothing falls back to a \
             local build; THEGN_JOB_LOCAL=1 runs this command locally on purpose",
            admission.as_secs()
        ),
        RunnerRefusal::NotStarted(_) => format!("job not started: {refusal}"),
        _ => format!("job refused before dispatch, nothing ran: {refusal}"),
    }
}

/// The process exit code for a terminal state: the recipe's own code when it
/// exited non-zero, `130` for a cancel, `124` for a deadline (as `timeout(1)`),
/// `128 + signal` for a signal, and the generic failure code when no terminal
/// state was proven or the code is out of range.
pub(crate) fn exit_code(completion: SelectedCompletion) -> i32 {
    match completion {
        SelectedCompletion::Exited(0) => super::EXIT_OK,
        SelectedCompletion::Exited(code) if (1..=255).contains(&code) => code,
        SelectedCompletion::Exited(_) | SelectedCompletion::Indeterminate => super::EXIT_ERROR,
        SelectedCompletion::Cancelled => 130,
        SelectedCompletion::TimedOut => 124,
        SelectedCompletion::Signalled(signal) => signal.saturating_add(128).clamp(1, 255),
    }
}

fn completion_text(completion: SelectedCompletion, deadline_secs: u64) -> String {
    match completion {
        SelectedCompletion::Exited(code) => format!("exited {code}"),
        SelectedCompletion::Cancelled => "cancelled".to_owned(),
        // An attempt file from before deadlines were saved has none to name.
        SelectedCompletion::TimedOut if deadline_secs == 0 => "timed out".to_owned(),
        SelectedCompletion::TimedOut => format!("timed out (deadline {deadline_secs}s)"),
        SelectedCompletion::Signalled(signal) => format!("killed by signal {signal}"),
        SelectedCompletion::Indeterminate => "indeterminate".to_owned(),
    }
}

fn micros_usd(micros: u64) -> String {
    format!("${:.6}", micros as f64 / 1_000_000.0)
}

fn cost_text(summary: Option<AttemptSummary>) -> String {
    match summary {
        None => "unknown (no ledger row)".to_owned(),
        Some(AttemptSummary {
            spent_micros: Some(spent),
            ..
        }) => format!("~{} (estimate)", micros_usd(spent)),
        Some(AttemptSummary {
            reserved_micros, ..
        }) => format!(
            "not reported (up to {} reserved)",
            micros_usd(reserved_micros)
        ),
    }
}

/// The human receipt. The log tail is remote output, so control characters are
/// made inert before it reaches the terminal.
fn render_receipt(
    env_name: &str,
    alias: &str,
    deadline_secs: u64,
    result: &SelectedJobResult,
    summary: Option<AttemptSummary>,
) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let hash = result.source.hash();
    // Writing to a String cannot fail.
    writeln!(
        out,
        "job: {} on {alias} (env {env_name})",
        selected_job::recipe_name(result.recipe)
    )
    .expect("write to String");
    writeln!(out, "source: {}", &hash[..hash.len().min(12)]).expect("write to String");
    if let Some(summary) = summary {
        writeln!(out, "attempt: {}", summary.attempt).expect("write to String");
    }
    if let Some(attempt_id) = &result.attempt_id {
        writeln!(out, "attempt id: {attempt_id}").expect("write to String");
    }
    writeln!(
        out,
        "completion: {}",
        completion_text(result.completion, deadline_secs)
    )
    .expect("write to String");
    let duration = summary.and_then(|summary| summary.duration_ms).map_or_else(
        || "unknown".to_owned(),
        |ms| format!("{:.1}s", ms as f64 / 1000.0),
    );
    writeln!(out, "duration: {duration}").expect("write to String");
    writeln!(out, "cost: {}", cost_text(summary)).expect("write to String");
    if result.truncated {
        writeln!(
            out,
            "log (incomplete; earlier output was dropped or the stream ended early):"
        )
        .expect("write to String");
        if result.log_tail.is_empty() {
            write!(out, "(empty)").expect("write to String");
        } else {
            write!(
                out,
                "{}",
                thegn_core::ci_log::inert_controls(result.log_tail.trim_end())
            )
            .expect("write to String");
        }
    } else if result.log_tail.is_empty() {
        write!(out, "log: (empty)").expect("write to String");
    } else {
        writeln!(out, "log:").expect("write to String");
        write!(
            out,
            "{}",
            thegn_core::ci_log::inert_controls(result.log_tail.trim_end())
        )
        .expect("write to String");
    }
    out
}

#[cfg(test)]
#[path = "job_tests.rs"]
mod tests;
