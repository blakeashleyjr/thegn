//! Inspect and admit work on configured SSH build environments.

use anyhow::{Result, bail};
use serde::Serialize;
use thegn_core::builder_status::{BuilderState, SNAPSHOT_SCHEMA};
use thegn_core::config::{Config, EnvConfig, PlacementMode};
use thegn_core::host::Reach;
use thegn_core::host_probe::{BuilderSample, Headroom, JobCounts};
use thegn_core::{outln, terminal_text::display_text};
use thegn_svc::host::runner_for;

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// Probe one configured SSH builder and report its live sample.
    Status {
        /// Omit to probe all configured builders.
        env: Option<String>,
        /// Emit one JSON document.
        #[arg(long)]
        json: bool,
    },
    /// Probe every configured SSH builder and report live samples.
    List {
        /// Emit one JSON document.
        #[arg(long)]
        json: bool,
    },
    /// Decide whether a new job should start, wait in the queue, or be refused.
    Admit {
        env: String,
        /// Emit one JSON document.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Serialize)]
struct BuilderRow {
    env: String,
    host: String,
    state: BuilderState,
    heartbeat_age_ms: Option<u64>,
    headroom: Option<Headroom>,
    jobs: Option<JobCounts>,
    reason: Option<String>,
}

#[derive(Debug, Serialize)]
struct BuilderList {
    schema: u32,
    builders: Vec<BuilderRow>,
}

#[derive(Debug, Serialize)]
struct Admission {
    schema: u32,
    env: String,
    host: String,
    decision: &'static str,
    reason: String,
    headroom: Option<Headroom>,
    jobs: Option<JobCounts>,
}

pub fn run(cfg: &Config, action: Action) -> Result<()> {
    match action {
        Action::Status { env, json } => {
            let names = env.map_or_else(|| builder_names(cfg), |name| vec![name]);
            let rows: Vec<_> = names.iter().map(|name| status_row(cfg, name)).collect();
            if json {
                return super::emit_json(&BuilderList {
                    schema: SNAPSHOT_SCHEMA,
                    builders: rows,
                });
            }
            render_rows(&rows);
        }
        Action::List { json } => {
            let names = builder_names(cfg);
            let rows: Vec<_> = names.iter().map(|name| status_row(cfg, name)).collect();
            if json {
                return super::emit_json(&BuilderList {
                    schema: SNAPSHOT_SCHEMA,
                    builders: rows,
                });
            }
            render_rows(&rows);
        }
        Action::Admit { env, json } => {
            let admission = admission(cfg, &env);
            if json {
                return super::emit_json(&admission);
            }
            outln!(
                "{}: {} — {}",
                display_text(&admission.env),
                display_text(admission.decision),
                display_text(&admission.reason)
            );
        }
    }
    Ok(())
}

fn builder_names(cfg: &Config) -> Vec<String> {
    cfg.env
        .iter()
        .filter(|(_, env)| env.builder.is_some())
        .map(|(name, _)| name.clone())
        .collect()
}

fn status_row(cfg: &Config, name: &str) -> BuilderRow {
    let host = cfg
        .env
        .get(name)
        .and_then(|env| cfg.resolve_host_binding(name, env))
        .and_then(|binding| match binding.reach {
            Reach::Ssh(ssh) => Some(ssh.host),
            _ => None,
        })
        .unwrap_or_default();
    match probe(cfg, name) {
        Ok((host, sample)) => BuilderRow {
            env: name.to_owned(),
            host,
            state: BuilderState::Up,
            heartbeat_age_ms: Some(0),
            headroom: Some(sample.headroom),
            jobs: Some(sample.jobs),
            reason: None,
        },
        Err(error) => BuilderRow {
            env: name.to_owned(),
            host,
            state: BuilderState::Unknown,
            heartbeat_age_ms: None,
            headroom: None,
            jobs: None,
            reason: Some(error.to_string()),
        },
    }
}

fn admission(cfg: &Config, name: &str) -> Admission {
    let host = cfg
        .env
        .get(name)
        .and_then(|env| cfg.resolve_host_binding(name, env))
        .and_then(|binding| match binding.reach {
            Reach::Ssh(ssh) => Some(ssh.host),
            _ => None,
        })
        .unwrap_or_default();
    match probe(cfg, name) {
        Err(reason) => Admission {
            schema: SNAPSHOT_SCHEMA,
            env: name.to_owned(),
            host,
            decision: "refuse",
            reason: reason.to_string(),
            headroom: None,
            jobs: None,
        },
        Ok((host, sample)) => {
            let policy_refusal = cfg
                .env
                .get(name)
                .and_then(|env| env.builder.as_ref())
                .and_then(|policy| policy.refusal(&sample.headroom));
            let (decision, reason) = if let Some(reason) = policy_refusal {
                ("refuse", reason)
            } else if sample.jobs.running > 0 || sample.jobs.queued > 0 {
                (
                    "queue",
                    format!(
                        "builder already has {} running and {} queued job(s)",
                        sample.jobs.running, sample.jobs.queued
                    ),
                )
            } else {
                (
                    "admit",
                    "builder is idle and meets its configured floors".into(),
                )
            };
            Admission {
                schema: SNAPSHOT_SCHEMA,
                env: name.to_owned(),
                host,
                decision,
                reason,
                headroom: Some(sample.headroom),
                jobs: Some(sample.jobs),
            }
        }
    }
}

fn probe(cfg: &Config, name: &str) -> Result<(String, BuilderSample)> {
    let env = cfg
        .env
        .get(name)
        .ok_or_else(|| anyhow::anyhow!("no [env.{name}] is configured"))?;
    if env.builder.is_none() {
        bail!("[env.{name}.builder] is not configured");
    }
    if env.placement != PlacementMode::Ssh {
        bail!("[env.{name}.builder] requires placement = \"ssh\"");
    }
    probe_env(cfg, name, env)
}

fn probe_env(cfg: &Config, name: &str, env: &EnvConfig) -> Result<(String, BuilderSample)> {
    let binding = cfg
        .resolve_host_binding(name, env)
        .ok_or_else(|| anyhow::anyhow!("[env.{name}] has no usable SSH host"))?;
    let Reach::Ssh(ssh) = &binding.reach else {
        bail!("[env.{name}.builder] requires an SSH host");
    };
    let mut runner = runner_for(&binding.reach).map_err(anyhow::Error::msg)?;
    runner
        .connect()
        .map_err(|error| anyhow::anyhow!("SSH connect failed: {error}"))?;
    let sample = runner
        .probe_builder_sample()
        .map_err(|error| anyhow::anyhow!("builder probe failed: {error}"))?;
    Ok((ssh.host.clone(), sample))
}

fn render_rows(rows: &[BuilderRow]) {
    if rows.is_empty() {
        outln!("no [env.*.builder] builders configured");
        return;
    }
    for row in rows {
        match &row.reason {
            Some(reason) => outln!(
                "{} ({})  {}  {}",
                display_text(&row.env),
                display_text(&row.host),
                display_text(state_label(row.state)),
                display_text(reason)
            ),
            None => outln!(
                "{} ({})  {}  {} running · {} queued",
                display_text(&row.env),
                display_text(&row.host),
                display_text(state_label(row.state)),
                row.jobs.map(|jobs| jobs.running).unwrap_or_default(),
                row.jobs.map(|jobs| jobs.queued).unwrap_or_default()
            ),
        }
    }
}

fn state_label(state: BuilderState) -> &'static str {
    match state {
        BuilderState::Unknown => "unknown",
        BuilderState::Up => "up",
        BuilderState::Stale => "stale",
        BuilderState::Down => "down",
    }
}
