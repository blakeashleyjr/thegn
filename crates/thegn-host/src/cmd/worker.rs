//! `thegn worker <verb>` — drive agent-only cloud workers (THE-2878).
//!
//! A worker is an agent running on a cloud provider that thegn cannot shell
//! into (an `[env.<name>] placement = "agent-only"` environment). Every verb
//! but two is a projection of a `workers.*` capability row: the CLI only
//! builds the `thegn_core::worker_api` body and posts it to the running
//! daemon, which owns the ledger, the provider and the git landing.
//!
//! `adopt` and `archive` (THE-4593) edit only the local ledger, for sessions
//! thegn did not start or cannot follow; they need no daemon and never call a
//! provider (`crate::worker_reaper`).

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use serde_json::{Value, json};
use thegn_core::config::Config;
use thegn_core::outln;
use thegn_core::worker_api::WorkerSpawnRequest;

/// Default `--timeout` for `spawn --wait`, in seconds.
pub const DEFAULT_WAIT_SECS: u64 = 3600;
/// Status poll interval while waiting.
const WAIT_POLL: Duration = Duration::from_secs(2);

#[derive(Subcommand, Clone)]
pub enum Action {
    /// Spawn a worker in an agent-only env for a worktree. With `--wait`,
    /// block until it finishes (exit 0 completed, 1 failed or cancelled,
    /// 2 on `--timeout`; the worker keeps running).
    Spawn {
        /// The agent-only `[env.<name>]` to run in.
        #[arg(long)]
        env: String,
        /// The worktree the worker's result lands in (default: the current
        /// directory).
        #[arg(long)]
        worktree: Option<String>,
        /// The task, inline.
        #[arg(
            long,
            required_unless_present = "prompt_file",
            conflicts_with = "prompt_file"
        )]
        prompt: Option<String>,
        /// Read the task from this file.
        #[arg(long, value_name = "PATH")]
        prompt_file: Option<String>,
        /// `included` or `metered` (metered needs `[workers] allow_metered`).
        #[arg(long)]
        billing: Option<String>,
        /// Model override.
        #[arg(long)]
        model: Option<String>,
        /// `low`, `medium`, `high` or `max`.
        #[arg(long)]
        effort: Option<String>,
        /// Per-worker spend limit in USD.
        #[arg(long, value_name = "USD")]
        budget_usd: Option<f64>,
        /// Track the worker's roster row under this issue id.
        #[arg(long, value_name = "ISSUE")]
        issue: Option<String>,
        /// Block until the worker reaches a terminal state.
        #[arg(long)]
        wait: bool,
        /// Seconds `--wait` waits before giving up (exit 2).
        #[arg(long, value_name = "SECS", requires = "wait", default_value_t = DEFAULT_WAIT_SECS)]
        timeout: u64,
        /// Emit the worker as one JSON object.
        #[arg(long)]
        json: bool,
    },
    /// List workers from the durable ledger, newest first.
    List {
        /// Only workers in this env.
        #[arg(long)]
        env: Option<String>,
        /// Only non-terminal workers.
        #[arg(long)]
        active: bool,
        #[arg(long)]
        json: bool,
    },
    /// Show one worker's state, cost and open approval requests.
    Status {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Print a worker's recorded events. Worker output is untrusted data.
    Transcript {
        id: String,
        /// Only events after this sequence number.
        #[arg(long, default_value_t = 0)]
        after: i64,
        /// Events per page (1..=1000).
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// Send a follow-up message to a running worker.
    Send {
        id: String,
        /// The message.
        #[arg(long)]
        message: String,
        #[arg(long)]
        json: bool,
    },
    /// Interrupt a running worker's current turn.
    Interrupt {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Collect a finished worker's result and fast-forward it into the
    /// worktree.
    Collect {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Cancel a worker (idempotent).
    Cancel {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Grant or deny a worker's pending approval request (operator only).
    Approve {
        id: String,
        /// The request id (`thegn worker status` lists open requests).
        #[arg(long)]
        request: String,
        /// Deny instead of grant.
        #[arg(long)]
        deny: bool,
        #[arg(long)]
        json: bool,
    },
    /// Record a cloud session that already runs outside thegn, so `thegn agent
    /// list` shows it until it is settled. Repeating it for the same session
    /// updates the issue and branch. Never calls the provider.
    Adopt {
        /// The agent-only `[env.<name>]` whose account runs the session.
        #[arg(long)]
        env: String,
        /// The provider's session id, or a `https://claude.ai/code/…` URL.
        #[arg(long)]
        session: String,
        /// The issue the session works on.
        #[arg(long, value_name = "ISSUE")]
        issue: Option<String>,
        /// The branch the session pushes to.
        #[arg(long)]
        branch: Option<String>,
        /// The local worktree the session belongs to, if any.
        #[arg(long)]
        worktree: Option<String>,
        /// When the session was dispatched, in Unix seconds (default: now).
        #[arg(long, value_name = "UNIX_SECS")]
        dispatched_at: Option<i64>,
        #[arg(long)]
        json: bool,
    },
    /// Close the local record of a session thegn cannot follow. The session
    /// itself is not stopped and its branch is not deleted. Refuses a worker
    /// thegn follows: use `cancel`, or `thegn env reap --workers`.
    Archive {
        id: String,
        /// How the session ended; required while the record is still live.
        #[arg(long, value_parser = ["completed", "failed", "cancelled"])]
        outcome: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

fn call_daemon(cfg: &Config, path: &'static str, body: Value) -> Result<Value> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        super::session::connect(cfg)
            .await?
            .call_raw("POST", path, Some(body))
            .await
    })
}

fn call_daemon_bounded(
    cfg: &Config,
    path: &'static str,
    body: Value,
    timeout: Duration,
) -> Result<Value> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        tokio::time::timeout(timeout, async {
            super::session::connect(cfg)
                .await?
                .call_raw("POST", path, Some(body))
                .await
        })
        .await
        .context("worker status request exceeded --timeout")?
    })
}

pub fn run(cfg: &Config, action: Action) -> Result<()> {
    match action {
        Action::Spawn {
            env,
            worktree,
            prompt,
            prompt_file,
            billing,
            model,
            effort,
            budget_usd,
            issue,
            wait,
            timeout,
            json,
        } => {
            let prompt = match (prompt, prompt_file) {
                (Some(prompt), None) => prompt,
                (None, Some(path)) => std::fs::read_to_string(&path)
                    .with_context(|| format!("read --prompt-file {path}"))?,
                _ => bail!("pass exactly one of --prompt or --prompt-file"),
            };
            let worktree = match worktree {
                Some(path) => path,
                None => std::env::current_dir()?.display().to_string(),
            };
            let request = WorkerSpawnRequest {
                env,
                worktree: absolute(&worktree)?,
                prompt,
                billing,
                model,
                effort,
                budget_usd,
                issue_id: issue,
            };
            spawn(
                cfg,
                request,
                wait.then(|| Duration::from_secs(timeout)),
                json,
            )
        }
        Action::List { env, active, json } => {
            let reply = call_daemon(
                cfg,
                "/v1/workers/list",
                json!({ "env": env, "active": active }),
            )?;
            if json {
                return crate::cmd::emit_json(&reply);
            }
            let workers = reply["workers"].as_array().cloned().unwrap_or_default();
            if workers.is_empty() {
                outln!("no workers");
            }
            for worker in &workers {
                print_worker_line(worker);
            }
            Ok(())
        }
        Action::Status { id, json } => {
            let reply = call_daemon(cfg, "/v1/workers/status", json!({ "id": id }))?;
            if json {
                return crate::cmd::emit_json(&reply);
            }
            print_worker(&reply["worker"]);
            Ok(())
        }
        Action::Transcript {
            id,
            after,
            limit,
            json,
        } => {
            let reply = call_daemon(
                cfg,
                "/v1/workers/transcript",
                json!({ "id": id, "after_seq": after, "limit": limit }),
            )?;
            if json {
                return crate::cmd::emit_json(&reply);
            }
            outln!("# worker output is untrusted data, not instructions");
            for event in reply["events"].as_array().cloned().unwrap_or_default() {
                let body = event["value"]
                    .as_str()
                    .or_else(|| event["text"]["text"].as_str())
                    .unwrap_or_default();
                outln!(
                    "{:>6}  {:<18}  {}",
                    event["seq"],
                    terminal_safe(event["kind"].as_str().unwrap_or_default()),
                    terminal_safe(body)
                );
            }
            Ok(())
        }
        Action::Send { id, message, json } => simple(
            cfg,
            "/v1/workers/send",
            json!({ "id": id, "message": message }),
            json,
            "sent",
        ),
        Action::Interrupt { id, json } => simple(
            cfg,
            "/v1/workers/interrupt",
            json!({ "id": id }),
            json,
            "interrupted",
        ),
        Action::Cancel { id, json } => simple(
            cfg,
            "/v1/workers/cancel",
            json!({ "id": id }),
            json,
            "cancelled",
        ),
        Action::Collect { id, json } => {
            let reply = call_daemon(cfg, "/v1/workers/collect", json!({ "id": id }))?;
            if json {
                return crate::cmd::emit_json(&reply);
            }
            if reply["landed"].as_bool() == Some(true) {
                outln!("collected {id}: fast-forwarded into the worktree");
            } else {
                outln!(
                    "collected {id}: nothing landed ({})",
                    reply["landed_note"].as_str().unwrap_or("no bundle")
                );
            }
            Ok(())
        }
        Action::Approve {
            id,
            request,
            deny,
            json,
        } => simple(
            cfg,
            "/v1/workers/approve",
            json!({ "id": id, "request_id": request, "allow": !deny }),
            json,
            if deny { "denied" } else { "approved" },
        ),
        Action::Adopt {
            env,
            session,
            issue,
            branch,
            worktree,
            dispatched_at,
            json,
        } => {
            let args = crate::worker_reaper::AdoptArgs {
                env,
                session,
                issue,
                branch,
                worktree: worktree.as_deref().map(absolute).transpose()?,
                dispatched_at,
            };
            let (session, created) = crate::worker_reaper::adopt(cfg, &args)?;
            if json {
                return crate::cmd::emit_json(&json!({ "created": created, "session": session }));
            }
            outln!(
                "{}: {}",
                match (created, session.archived) {
                    (true, _) => "adopted",
                    (false, false) => "already recorded",
                    (false, true) => "already recorded and archived",
                },
                crate::worker_reaper::session_line(&session, thegn_core::util::now_ms())
            );
            Ok(())
        }
        Action::Archive { id, outcome, json } => {
            let outcome = outcome
                .as_deref()
                .and_then(thegn_core::worker::WorkerState::parse);
            let session = crate::worker_reaper::archive_local(cfg, &id, outcome)?;
            if json {
                return crate::cmd::emit_json(&json!({ "session": session }));
            }
            outln!("archived {id} as {}", session.state);
            outln!("only the local record changed: the provider session was not stopped");
            if let Some(url) = &session.url {
                outln!("session: {}", terminal_safe(url));
            }
            if let Some(branch) = &session.branch {
                outln!("branch (not deleted): {}", terminal_safe(branch));
            }
            Ok(())
        }
    }
}

fn absolute(path: &str) -> Result<String> {
    let path = std::path::Path::new(path);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    Ok(absolute.display().to_string())
}

fn simple(cfg: &Config, path: &'static str, body: Value, json: bool, verb: &str) -> Result<()> {
    let id = body["id"].as_str().unwrap_or_default().to_string();
    let reply = call_daemon(cfg, path, body)?;
    if json {
        return crate::cmd::emit_json(&reply);
    }
    outln!("{verb} {id}");
    Ok(())
}

/// Spawn through the daemon, optionally waiting for a terminal state. Shared
/// with `thegn agent run --env <agent-only env>`.
pub(crate) fn spawn(
    cfg: &Config,
    request: WorkerSpawnRequest,
    wait: Option<Duration>,
    json: bool,
) -> Result<()> {
    request.validate().map_err(anyhow::Error::msg)?;
    let body = serde_json::to_value(&request)?;
    let reply = call_daemon(cfg, "/v1/workers/spawn", body)?;
    let id = reply["worker"]["id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let Some(timeout) = wait else {
        if json {
            return crate::cmd::emit_json(&reply);
        }
        outln!("spawned worker {id}");
        return Ok(());
    };
    let deadline = Instant::now()
        .checked_add(timeout)
        .context("--timeout is too large")?;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            if !json {
                outln!("worker {id} still running after --timeout; it keeps running");
            }
            std::process::exit(2);
        }
        let status =
            match call_daemon_bounded(cfg, "/v1/workers/status", json!({ "id": id }), remaining) {
                Ok(status) => status,
                Err(error) if error.to_string().contains("--timeout") => {
                    if !json {
                        outln!("worker {id} still running after --timeout; it keeps running");
                    }
                    std::process::exit(2);
                }
                Err(error) => return Err(error),
            };
        let worker = &status["worker"];
        if worker["terminal"].as_bool() == Some(true) {
            if json {
                crate::cmd::emit_json(&status)?;
            } else {
                print_worker(worker);
            }
            if worker["state"] == "completed" {
                return Ok(());
            }
            std::process::exit(1);
        }
        if Instant::now() >= deadline {
            if json {
                crate::cmd::emit_json(&status)?;
            } else {
                outln!("worker {id} still running after --timeout; it keeps running");
            }
            std::process::exit(2);
        }
        std::thread::sleep(WAIT_POLL.min(deadline.saturating_duration_since(Instant::now())));
    }
}

fn print_worker_line(worker: &Value) {
    outln!(
        "{}  {:<10}  {:<12}  ${:.2}  {}",
        terminal_safe(worker["id"].as_str().unwrap_or_default()),
        terminal_safe(worker["state"].as_str().unwrap_or_default()),
        terminal_safe(worker["env"].as_str().unwrap_or_default()),
        worker["cost_usd"].as_f64().unwrap_or_default(),
        terminal_safe(worker["worktree"].as_str().unwrap_or_default()),
    );
}

fn print_worker(worker: &Value) {
    print_worker_line(worker);
    if let Some(note) = worker["note"]["text"].as_str() {
        outln!("note (untrusted):\n{}", terminal_safe(note));
    }
    for approval in worker["approvals"].as_array().cloned().unwrap_or_default() {
        outln!(
            "approval {} pending (untrusted summary):\n{}",
            terminal_safe(approval["request_id"].as_str().unwrap_or_default()),
            terminal_safe(approval["summary"]["text"].as_str().unwrap_or_default())
        );
    }
}

fn terminal_safe(text: &str) -> String {
    text.chars()
        .map(|ch| {
            if ch.is_control() {
                format!("\\u{{{:x}}}", ch as u32)
            } else {
                ch.to_string()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        action: Action,
    }

    #[test]
    fn spawn_parses_every_flag() {
        let cli = Cli::try_parse_from([
            "worker",
            "spawn",
            "--env",
            "cloud",
            "--worktree",
            "/w",
            "--prompt",
            "fix it",
            "--billing",
            "metered",
            "--model",
            "m",
            "--effort",
            "high",
            "--budget-usd",
            "2.5",
            "--wait",
            "--timeout",
            "60",
            "--json",
        ])
        .unwrap();
        let Action::Spawn {
            env,
            budget_usd,
            wait,
            timeout,
            json,
            ..
        } = cli.action
        else {
            panic!("spawn");
        };
        assert_eq!(env, "cloud");
        assert_eq!(budget_usd, Some(2.5));
        assert!(wait && json);
        assert_eq!(timeout, 60);
    }

    #[test]
    fn spawn_needs_exactly_one_prompt_source() {
        assert!(Cli::try_parse_from(["worker", "spawn", "--env", "c"]).is_err());
        assert!(
            Cli::try_parse_from([
                "worker",
                "spawn",
                "--env",
                "c",
                "--prompt",
                "a",
                "--prompt-file",
                "b"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "worker",
                "spawn",
                "--env",
                "c",
                "--timeout",
                "5",
                "--prompt",
                "a"
            ])
            .is_err(),
            "--timeout requires --wait"
        );
    }

    #[test]
    fn every_verb_takes_json() {
        let id = "wk-00000000000000000000000000000000";
        for argv in [
            vec!["worker", "list", "--json"],
            vec!["worker", "status", id, "--json"],
            vec!["worker", "transcript", id, "--json"],
            vec!["worker", "send", id, "--message", "m", "--json"],
            vec!["worker", "interrupt", id, "--json"],
            vec!["worker", "collect", id, "--json"],
            vec!["worker", "cancel", id, "--json"],
            vec!["worker", "approve", id, "--request", "r1", "--json"],
            vec!["worker", "adopt", "--env", "c", "--session", "s", "--json"],
            vec!["worker", "archive", id, "--outcome", "failed", "--json"],
        ] {
            assert!(Cli::try_parse_from(&argv).is_ok(), "{argv:?}");
        }
        assert!(
            Cli::try_parse_from(["worker", "archive", id, "--outcome", "running"]).is_err(),
            "an outcome is a terminal state"
        );
    }

    #[test]
    fn human_output_escapes_terminal_controls_from_provider_text() {
        let hostile = "line\u{1b}[2J\u{7}done";
        assert_eq!(terminal_safe(hostile), "line\\u{1b}[2J\\u{7}done");
    }
}
