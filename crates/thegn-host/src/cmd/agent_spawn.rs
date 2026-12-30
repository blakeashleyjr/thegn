//! `thegn agent run` — spawn a headless agent into a worktree in one command
//! (THE-2005): resolve the brief, run the `session open` offline refusals,
//! open through the same plain-open path (`session::open_plain`), optionally
//! track a dispatch row, and with `--wait` observe the session until it exits
//! (or a timeout), printing the ANSI-stripped tail of its output.
//!
//! The I/O lives in thin async fns; everything decidable without a daemon —
//! the ANSI stripper, the bounded tail ring, the line cap and the exit-code
//! mapping — is a pure fn with unit tests.

use anyhow::Result;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use thegn_core::config::{Config, EnvProviderKind};
use thegn_core::db::Db;
use thegn_core::issue::{AgentDispatchStatus, DispatchRunRef};
use thegn_core::pipeline_report::display_cell;
use thegn_core::store::NotificationStore;
use thegn_core::store::WorkspaceStore;
use thegn_core::{msg, outln};
use thegn_svc::control::client::{AttachControl, ControlAddr, ControlClient};

use crate::platform::ProcessIdentity;

/// Bytes of session output `--wait` keeps (a ring: the oldest bytes drop).
pub(crate) const TAIL_BYTES: usize = 256 * 1024;
/// Non-blank lines of the stripped tail that are printed / returned.
pub(crate) const TAIL_LINES: usize = 200;
/// `--timeout` default, seconds.
pub(crate) const DEFAULT_TIMEOUT_SECS: u64 = 3600;
/// Cadence for the optional `--wait` progress notice.
pub(crate) const PROGRESS_EVERY: Duration = Duration::from_secs(60);

/// Parsed `agent run` flags (the clap variant's fields, moved in).
pub(crate) struct RunArgs {
    pub agent: String,
    pub backend: Option<String>,
    pub worktree: String,
    pub env: Option<String>,
    pub brief_file: Option<String>,
    pub prompt: Option<String>,
    pub vars: Vec<String>,
    pub track: Option<String>,
    /// `--supersede`: abandon the issue's active dispatch row (even a live
    /// one) when tracking the new run.
    pub supersede: bool,
    pub wait: bool,
    /// `--pull`: fetch sandbox commits back after the observed exit.
    pub pull: bool,
    /// `--keep-running`: Fly/machine0 machines are not stopped after the
    /// observed exit.
    pub keep_running: bool,
    pub timeout_secs: u64,
    pub json: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ModelCredentialsRequired {
    agent: String,
    env: String,
    /// Whether `model_credentials = "upload"` would log this agent in on this
    /// provider (Vercel uploads only claude and codex logins).
    upload_supported: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SshAgentExecutableMissing {
    pub(crate) program: String,
    pub(crate) env: String,
}

impl std::fmt::Display for SshAgentExecutableMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "agent run: {} not found on SSH environment {}; install it on the remote host and retry",
            self.program, self.env
        )
    }
}

impl std::error::Error for SshAgentExecutableMissing {}

impl std::fmt::Display for ModelCredentialsRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { agent, env, .. } = self;
        write!(
            f,
            "agent run: {agent} credentials are not forwarded to remote env {env}; the headless \
             agent would start logged out. "
        )?;
        if self.upload_supported {
            write!(
                f,
                "Set model_credentials = \"upload\" in [env.{env}.provider] to forward them \
                 (security: agent login files and model API keys become available in the remote \
                 sandbox)"
            )?;
            // `login_homes` takes claude and codex only.
            if thegn_core::vercel::creds::login_files(agent).is_some() {
                write!(
                    f,
                    "; set login_homes.{agent} = \"/path/to/dedicated/home\" alongside upload to \
                     use a dedicated account"
                )?;
            }
        } else {
            f.write_str(
                "This provider's model_credentials = \"upload\" carries only claude and codex \
                 logins",
            )?;
        }
        f.write_str(
            ". Or supply a model API key through the env of an active [bundle.<name>] (security: \
             the key becomes available in the remote sandbox), or set model_credentials = \
             \"none\" explicitly to launch without credentials",
        )
    }
}

impl std::error::Error for ModelCredentialsRequired {}

impl ModelCredentialsRequired {
    fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "error": "model_credentials_required",
            "message": self.to_string(),
        })
    }
}

/// The registered harness for a harness id or the `claude-code` alias.
fn login_harness(agent: &str) -> Option<&'static dyn thegn_core::harness::Harness> {
    thegn_core::harness::harness(match agent.trim() {
        "claude-code" => "claude",
        id => id,
    })
}

/// Whether `harness` gets a login or model key from `provider`'s effective
/// model grant. A remembered `Forward` answer counts for Sprites only: no other
/// provider reads it.
fn model_login_granted(
    harness: &str,
    provider: &thegn_core::config::EnvProviderConfig,
    consent: Option<thegn_core::model_credential_consent::Consent>,
) -> bool {
    use thegn_core::config::ModelCredentials;
    let kind = EnvProviderKind::of(&provider.provider);
    let explicit = provider.model_credentials_is_explicit();
    let mode = if kind == EnvProviderKind::Sprites
        && !explicit
        && consent == Some(thegn_core::model_credential_consent::Consent::Forward)
    {
        ModelCredentials::Upload
    } else {
        provider.model_credentials
    };
    if kind == EnvProviderKind::Vercel {
        // `model_grant` is empty for Vercel: `vercel-exec` uploads the login
        // itself when the session opens.
        return mode == ModelCredentials::Upload
            && thegn_core::vercel::creds::login_files(harness).is_some();
    }
    let grant = thegn_core::provider_credentials::model_grant(kind, mode, explicit);
    grant.login_files || grant.env_keys
}

/// Refuse a headless launch of `agent` (a harness id) into a provider env whose
/// effective model grant leaves it logged out. An explicit
/// `model_credentials = "none"` is the user's choice and is never refused; an
/// unregistered harness is not known to need a login. `consent` is the
/// project's remembered answer
/// ([`thegn_core::model_credential_consent::load`]).
fn model_credentials_required(
    env: &str,
    agent: &str,
    provider: &thegn_core::config::EnvProviderConfig,
    consent: Option<thegn_core::model_credential_consent::Consent>,
) -> Option<ModelCredentialsRequired> {
    let harness = login_harness(agent).filter(|harness| harness.needs_login())?;
    let explicit_none = provider.model_credentials_is_explicit()
        && provider.model_credentials == thegn_core::config::ModelCredentials::None;
    if explicit_none || model_login_granted(harness.id(), provider, consent) {
        return None;
    }
    Some(ModelCredentialsRequired {
        agent: harness.id().to_string(),
        env: env.to_string(),
        upload_supported: EnvProviderKind::of(&provider.provider) != EnvProviderKind::Vercel
            || thegn_core::vercel::creds::login_files(harness.id()).is_some(),
    })
}

/// The harness an `agent run` launch starts: the selected backend's harness
/// for a role with backends, otherwise the agent name itself.
fn run_harness(cfg: &Config, agent: &str, backend: Option<&str>) -> String {
    backend
        .and_then(|name| {
            cfg.agents
                .iter()
                .find(|entry| entry.name == agent)?
                .backends
                .iter()
                .find(|candidate| candidate.name == name)
        })
        .map(|candidate| candidate.harness.clone())
        .or_else(|| {
            thegn_core::agent_task::effective_agent_with(cfg, agent, None, &[], false)
                .ok()
                .map(|effective| effective.harness)
        })
        .unwrap_or_else(|| agent.to_string())
}

/// Decide whether a selected quota retry may open. A failed environment or
/// consent check is a skipped retry, preserving the first session's result.
async fn quota_retry_gate<F>(
    current_backend: &str,
    next_backend: String,
    current_harness: &str,
    status: WaitStatus,
    output: &str,
    pinned: bool,
    check: F,
) -> Option<String>
where
    F: std::future::Future<Output = Result<Option<ModelCredentialsRequired>>>,
{
    let quota_exit = matches!(status, WaitStatus::Exited(Some(code)) if code != 0)
        && thegn_core::agent_error::is_quota_error(current_harness, output);
    if !quota_exit || pinned {
        return None;
    }
    match check.await {
        Ok(Some(error)) => {
            thegn_core::msg::warn(&format!(
                "agent run: quota limit on backend {current_backend}; not retrying on {next_backend}: {error}"
            ));
            None
        }
        Ok(None) => Some(next_backend),
        Err(error) => {
            tracing::warn!(%error, %current_backend, %next_backend, "agent run: credential check failed; skipping quota retry");
            None
        }
    }
}

/// What the CLI preflights say about a quota-retry backend.
#[derive(Debug, PartialEq, Eq)]
enum RetryCli {
    Ready,
    /// The provider probe missed the CLI. It runs without the launch
    /// environment or sandbox init script, so this never blocks the retry.
    Warn(String),
    /// The SSH host does not have the CLI.
    Refuse(String),
}

/// Open a quota retry: wait for the credential gate, then preflight the CLI of
/// the backend it cleared. A refusal preserves the first session's result.
async fn retry_cli_gate(
    current_backend: &str,
    credential_gate: impl std::future::Future<Output = Option<String>>,
    preflight: impl FnOnce(&str) -> RetryCli + Send + 'static,
) -> Option<String> {
    let next_backend = credential_gate.await?;
    let candidate = next_backend.clone();
    let outcome = tokio::task::spawn_blocking(move || preflight(&candidate))
        .await
        .unwrap_or(RetryCli::Ready);
    match outcome {
        RetryCli::Ready => Some(next_backend),
        RetryCli::Warn(warning) => {
            thegn_core::msg::warn(&warning);
            Some(next_backend)
        }
        RetryCli::Refuse(reason) => {
            thegn_core::msg::warn(&format!(
                "agent run: quota limit on backend {current_backend}; not retrying on {next_backend}: {reason}"
            ));
            None
        }
    }
}

/// The per-project model-credential answer remembered for `wt`'s project and
/// `provider`. A failed read is logged and treated as no answer, so the
/// refusal stands (fail closed).
fn remembered_consent(
    db: &Db,
    wt: &str,
    provider: &str,
) -> Option<thegn_core::model_credential_consent::Consent> {
    let project = repo_root_of(db, wt).to_string_lossy().into_owned();
    match thegn_core::model_credential_consent::load(db, &project, provider) {
        Ok(consent) => consent,
        Err(error) => {
            tracing::warn!(%error, "model credential consent read failed; refusing");
            None
        }
    }
}

/// Whether an active env bundle hands `harness` a model key. Bundle env is
/// exported inside a remote sandbox whatever `model_credentials` says, unlike
/// `[[agents]].env` and the model proxy, which stay on the host. A
/// `[secrets.resolvers]` value counts as supplied without running the resolver.
fn bundle_supplies_login(cfg: &Config, db: &Db, wt: &str, harness: &str) -> bool {
    let Some(harness) = login_harness(harness) else {
        return false;
    };
    let slug = crate::agent::repo_slug(db, &repo_root_of(db, wt));
    let composed = thegn_core::bundle::compose(cfg, db, wt, slug.as_deref(), None);
    let resolver_backed = |value: &str| {
        value
            .trim()
            .split_once(':')
            .is_some_and(|(scheme, _)| cfg.secrets.resolvers.contains_key(scheme))
    };
    composed
        .overrides
        .iter()
        .any(|(key, _)| harness.accepts_login_env(key))
        || composed
            .authorized
            .iter()
            .filter_map(|name| cfg.bundle.get(name))
            .flat_map(|bundle| bundle.env.iter())
            .any(|(key, value)| harness.accepts_login_env(key) && resolver_backed(value))
}

/// The logged-out refusal for launching `harness` into `wt`, after consulting
/// the project's remembered answer and the active env bundles. Blocking (DB
/// reads): call off the async runtime.
fn credential_refusal_blocking(
    cfg: &Config,
    wt: &str,
    harness: &str,
) -> Result<Option<ModelCredentialsRequired>> {
    let Some((env_name, _)) = crate::provision_gate::provider_target(cfg, wt)? else {
        return Ok(None);
    };
    let Some(env_cfg) = cfg.env.get(&env_name) else {
        return Ok(None);
    };
    let provider = &env_cfg.provider;
    let Some(refusal) = model_credentials_required(&env_name, harness, provider, None) else {
        return Ok(None);
    };
    let db = match Db::open() {
        Ok(db) => db,
        Err(error) => {
            tracing::warn!(%error, "model credential consent read failed; refusing");
            return Ok(Some(refusal));
        }
    };
    let consent = remembered_consent(&db, wt, &provider.provider);
    if model_credentials_required(&env_name, harness, provider, consent).is_none()
        || bundle_supplies_login(cfg, &db, wt, harness)
    {
        return Ok(None);
    }
    Ok(Some(refusal))
}

async fn credential_refusal(
    cfg: &Config,
    wt: &str,
    harness: String,
) -> Result<Option<ModelCredentialsRequired>> {
    let (cfg, wt) = (cfg.clone(), wt.to_string());
    tokio::task::spawn_blocking(move || credential_refusal_blocking(&cfg, &wt, &harness))
        .await
        .map_err(|e| anyhow::anyhow!("agent run credential check task failed: {e}"))?
}

/// The absolute `--wait` deadline when the clock can represent it.
/// Overflowing timeouts use elapsed-duration checks at progress wakeups.
fn wait_deadline(now: tokio::time::Instant, timeout: Duration) -> Option<tokio::time::Instant> {
    now.checked_add(timeout)
}

fn wait_timed_out(elapsed: Duration, timeout: Duration) -> bool {
    elapsed >= timeout
}

/// How a `--wait` ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WaitStatus {
    /// The session exited; `None` when the daemon could not reap a code.
    Exited(Option<i32>),
    /// The timeout elapsed first; the session was left running.
    Timeout,
    /// Contact with the session was lost and its fate is unknown: the daemon
    /// could not be reached, refused the caller or does not list the session,
    /// which may still be running.
    Unreachable,
    /// The process that hosted the session is gone, and the session with it:
    /// the agent did not finish.
    DaemonLost,
}

impl WaitStatus {
    fn label(self) -> &'static str {
        match self {
            WaitStatus::Exited(_) => "exited",
            WaitStatus::Timeout => "timeout",
            WaitStatus::Unreachable => "unreachable",
            WaitStatus::DaemonLost => "daemon_lost",
        }
    }

    /// The session may still be running, so its machine is stopped later.
    fn may_still_run(self) -> bool {
        matches!(self, WaitStatus::Timeout | WaitStatus::Unreachable)
    }

    pub(crate) fn exit_code(self) -> Option<i32> {
        match self {
            WaitStatus::Exited(code) => code,
            WaitStatus::Timeout | WaitStatus::Unreachable | WaitStatus::DaemonLost => None,
        }
    }
}

/// The process exit code for a `--wait` outcome: 0 on a clean exit, 1 on any
/// other (or unknown) exit code, `EXIT_RETRYABLE` when no exit was observed
/// (timeout, unreachable daemon, lost daemon).
pub(crate) fn process_exit_code(status: WaitStatus) -> i32 {
    match status {
        WaitStatus::Exited(Some(0)) => crate::cmd::EXIT_OK,
        WaitStatus::Exited(_) => crate::cmd::EXIT_ERROR,
        WaitStatus::Timeout | WaitStatus::Unreachable | WaitStatus::DaemonLost => {
            crate::cmd::EXIT_RETRYABLE
        }
    }
}

/// The refusal line when the SSH pane refused to start (THE-3121). The remote
/// launch script prints a line starting with [`PANE_REFUSED_PREFIX`] and exits
/// [`PANE_REFUSED_EXIT`], but the transport can lose that exit code and report
/// 0, so the output tail decides. Only an exit counts (a timed-out session is
/// still running), and the refusal must be the last line of output apart from
/// ssh's own `Connection to … closed.` notices, so an agent that merely prints
/// the text mid-run is not mistaken for a refused pane.
///
/// [`PANE_REFUSED_PREFIX`]: thegn_core::placement::PANE_REFUSED_PREFIX
/// [`PANE_REFUSED_EXIT`]: thegn_core::placement::PANE_REFUSED_EXIT
fn pane_refusal(status: WaitStatus, launch_output: &str, ssh_launch: bool) -> Option<String> {
    if !ssh_launch || !matches!(status, WaitStatus::Exited(_)) {
        return None;
    }
    let is_ssh_close_notice = |line: &str| {
        (line.starts_with("Connection to ") || line.starts_with("Shared connection to "))
            && line.ends_with(" closed.")
    };
    let lines: Vec<String> = launch_output
        .lines()
        .map(|line| line.trim().to_string())
        .collect();
    let refusal_index = lines
        .iter()
        .position(|line| line.starts_with(thegn_core::placement::PANE_REFUSED_PREFIX))?;
    // The launch warning is emitted before the remote command starts. Any
    // subsequent non-close output means the agent ran and owns that text.
    if lines[refusal_index + 1..]
        .iter()
        .any(|line| !line.is_empty() && !is_ssh_close_notice(line))
    {
        return None;
    }
    Some(lines[refusal_index].clone())
}

/// Pull the chronological history prefix out of a warm ANSI repaint snapshot.
/// The cursor-positioned screen rows are presentation data, not logical lines.
fn snapshot_history(bytes: &[u8]) -> Option<&[u8]> {
    let repaint = b"\x1b[2J\x1b[H";
    let end = bytes
        .windows(repaint.len())
        .position(|window| window == repaint)?;
    Some(&bytes[..end])
}

/// Refusal evidence comes from retained launch history when available. The
/// displayed tail still uses the full repaint, but classification sees rows
/// before the snapshot's clear-and-home sequence in their original order.
pub(crate) fn refusal_evidence(raw: &[u8]) -> String {
    snapshot_history(raw).map_or_else(|| strip_ansi(raw), strip_ansi)
}

/// The `--wait` outcome to report, and the refusal line when the pane refused
/// (`pane_refusal`).
pub(crate) fn pane_refused_outcome(
    status: WaitStatus,
    launch_output: &str,
    ssh_launch: bool,
) -> (WaitStatus, Option<String>) {
    let Some(refusal) = pane_refusal(status, launch_output, ssh_launch) else {
        return (status, None);
    };
    let status = match status {
        WaitStatus::Exited(Some(code)) if code != 0 => status,
        _ => WaitStatus::Exited(Some(thegn_core::placement::PANE_REFUSED_EXIT)),
    };
    (status, Some(refusal))
}

/// A byte ring holding at most `cap` of the most recent bytes.
pub(crate) struct TailRing {
    buf: VecDeque<u8>,
    cap: usize,
}

impl TailRing {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            buf: VecDeque::with_capacity(cap.min(64 * 1024)),
            cap,
        }
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) {
        if self.cap == 0 {
            return;
        }
        if bytes.len() >= self.cap {
            self.buf.clear();
            self.buf.extend(&bytes[bytes.len() - self.cap..]);
            return;
        }
        let overflow = (self.buf.len() + bytes.len()).saturating_sub(self.cap);
        self.buf.drain(..overflow);
        self.buf.extend(bytes);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.buf.len()
    }

    pub(crate) fn bytes(&self) -> Vec<u8> {
        self.buf.iter().copied().collect()
    }
}

#[derive(Clone, Copy)]
enum Strip {
    Text,
    Esc,
    EscIntermediate,
    Csi,
    /// OSC / DCS / SOS / PM / APC payload, ended by BEL or ST (`ESC \`).
    Str,
    StrEsc,
}

/// Strip terminal control from raw PTY output: CSI sequences, OSC/DCS-style
/// strings (BEL- or ST-terminated), other two-byte escapes, and C0/C1
/// controls other than `\n` and `\t`. `\r\n` becomes `\n`; a lone `\r`
/// returns to the start of the line, so the text after it replaces the line
/// (how a spinner or progress bar reads once settled). Unicode format
/// characters (bidi overrides and the like) are dropped too. Valid UTF-8 is
/// kept intact; invalid bytes become U+FFFD.
pub(crate) fn strip_ansi(bytes: &[u8]) -> String {
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut line_start = 0usize;
    let mut pending_cr = false;
    let mut st = Strip::Text;
    for &b in bytes {
        if pending_cr {
            pending_cr = false;
            if b == b'\n' {
                out.push(b'\n');
                line_start = out.len();
                continue;
            }
            if b != b'\r' {
                out.truncate(line_start);
            }
        }
        st = match st {
            Strip::Text => match b {
                0x1b => Strip::Esc,
                b'\r' => {
                    pending_cr = true;
                    Strip::Text
                }
                b'\n' => {
                    out.push(b'\n');
                    line_start = out.len();
                    Strip::Text
                }
                b'\t' => {
                    out.push(b'\t');
                    Strip::Text
                }
                0x00..=0x1f | 0x7f => Strip::Text,
                _ => {
                    out.push(b);
                    Strip::Text
                }
            },
            Strip::Esc => match b {
                b'[' => Strip::Csi,
                b']' | b'P' | b'X' | b'^' | b'_' => Strip::Str,
                0x20..=0x2f => Strip::EscIntermediate,
                0x1b => Strip::Esc,
                _ => Strip::Text,
            },
            Strip::EscIntermediate => match b {
                0x20..=0x2f => Strip::EscIntermediate,
                0x1b => Strip::Esc,
                _ => Strip::Text,
            },
            Strip::Csi => match b {
                0x40..=0x7e => Strip::Text,
                0x1b => Strip::Esc,
                _ => Strip::Csi,
            },
            Strip::Str => match b {
                0x07 => Strip::Text,
                0x1b => Strip::StrEsc,
                _ => Strip::Str,
            },
            Strip::StrEsc => match b {
                b'\\' => Strip::Text,
                0x1b => Strip::StrEsc,
                _ => Strip::Str,
            },
        };
    }
    String::from_utf8_lossy(&out)
        .chars()
        .filter(|&c| {
            (c == '\n' || c == '\t' || !c.is_control())
                && !thegn_core::pipeline_report::is_format_control(c)
        })
        .collect()
}

/// The last `max_lines` non-blank lines of `text` (trailing whitespace
/// trimmed), joined with `\n`.
pub(crate) fn tail_lines(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

/// The printed tail of a captured ring: stripped, then line-capped.
pub(crate) fn output_tail(raw: &[u8]) -> String {
    tail_lines(&strip_ansi(raw), TAIL_LINES)
}

const CODEX_BWRAP_BOOTSTRAP_DIAGNOSTIC: &str =
    "bwrap: Unexpected capabilities but not setuid, old file caps config?";
const CODEX_BWRAP_WARNING: &str = concat!(
    "a Codex command failed to start because bubblewrap could not initialize its sandbox; ",
    "task output may be incomplete even if the harness exited 0",
);

/// Report the recorded Codex bubblewrap bootstrap failure only when it came
/// from a failed command event, not from agent prose or successful output.
pub(crate) fn sandbox_launch_warning(harness: &str, tail: &str) -> Option<&'static str> {
    if harness != "codex" {
        return None;
    }
    tail.lines().find_map(|line| {
        let event: serde_json::Value = serde_json::from_str(line).ok()?;
        if event["type"] != "item.completed" {
            return None;
        }
        let item = &event["item"];
        if item["type"] != "command_execution"
            || item["exit_code"].as_i64().is_none_or(|code| code == 0)
            || !item["aggregated_output"]
                .as_str()
                .is_some_and(|output| output.contains(CODEX_BWRAP_BOOTSTRAP_DIAGNOSTIC))
        {
            return None;
        }
        Some(CODEX_BWRAP_WARNING)
    })
}

fn sandbox_warning_line(warning: &str) -> String {
    format!("[agent run: warning: {warning}]")
}

fn add_sandbox_warning(result: &mut serde_json::Value, warning: Option<&str>) {
    if let (Some(warning), Some(object)) = (warning, result.as_object_mut()) {
        object.insert("sandbox_warning".to_string(), serde_json::json!(warning));
    }
}

fn project_wait_result_warning(
    status: WaitStatus,
    harness: &str,
    raw: &[u8],
    result: &mut serde_json::Value,
) -> (Option<String>, i32) {
    let warning = if matches!(status, WaitStatus::Exited(_)) {
        sandbox_launch_warning(harness, &output_tail(raw))
    } else {
        None
    };
    add_sandbox_warning(result, warning);
    (warning.map(sandbox_warning_line), process_exit_code(status))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CliCheck {
    Present,
    Missing,
    Unknown(String),
}

fn safe_bare_word(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if value.len() > 64 || !(first.is_ascii_alphanumeric() || matches!(first, '.' | '_' | '+')) {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-'))
}

/// The configured agent's executable when it is safe to use in `command -v`.
/// Kept alongside `effective_agent_program`, which also handles backend pins.
#[cfg(test)]
pub(crate) fn agent_program(cfg: &Config, agent: &str) -> Option<String> {
    if agent.is_empty() || agent == "__shell__" {
        return None;
    }
    let command = cfg.agent_command(agent)?;
    if command.trim().is_empty() {
        return None;
    }
    let program = crate::pane::agent_program_name(command, agent);
    safe_bare_word(&program).then_some(program)
}

pub(crate) fn cli_check_argv(program: &str) -> Vec<String> {
    vec![
        "/bin/sh".to_string(),
        "-lc".to_string(),
        format!(
            "{}command -v {} >/dev/null 2>&1",
            thegn_core::remote::REMOTE_PATH_PRELUDE,
            thegn_core::util::sh_quote(program)
        ),
    ]
}

fn sanitize(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect()
}

pub(crate) fn cli_check_outcome(res: anyhow::Result<(i32, String)>) -> CliCheck {
    match res {
        Ok((0, _)) => CliCheck::Present,
        Ok((1 | 127, _)) => CliCheck::Missing,
        Ok((code, _)) => CliCheck::Unknown(format!("exit {code}")),
        Err(error) => CliCheck::Unknown(sanitize(&format!("{error:#}"))),
    }
}

pub(crate) fn cli_missing_warning(program: &str, sandbox: &str, env: &str, wt: &str) -> String {
    format!(
        "agent run: `{}` is not on PATH in sandbox {} (env {}); the run will likely exit 127. Add it to [sandbox.home] agents (or tools) for env {}, then run `thegn env up --worktree {}`",
        sanitize(program),
        sanitize(sandbox),
        sanitize(env),
        sanitize(env),
        sanitize(wt),
    )
}

fn ssh_cli_preflight_error(
    program: &str,
    env: &str,
    probe: thegn_core::placement::RuntimeProbe,
) -> Option<SshAgentExecutableMissing> {
    (probe == thegn_core::placement::RuntimeProbe::Absent).then(|| SshAgentExecutableMissing {
        program: sanitize(program),
        env: sanitize(env),
    })
}

/// The executable an `agent run` launch starts, following the selected
/// backend's harness, when it is safe to use in `command -v`.
fn effective_agent_program(cfg: &Config, agent: &str, backend: Option<&str>) -> Option<String> {
    if agent.is_empty() || agent == "__shell__" {
        return None;
    }
    let command = if let Some(backend_name) = backend {
        let role = cfg.agents.iter().find(|role| role.name == agent)?;
        let backend = role
            .backends
            .iter()
            .find(|item| item.name == backend_name)?;
        thegn_core::harness::harness(&backend.harness)?
            .interactive_command()
            .to_string()
    } else {
        thegn_core::agent_task::effective_agent(cfg, agent, None)
            .ok()?
            .command
    };
    // A blank command names no program; do not probe the role name instead.
    if command.trim().is_empty() {
        return None;
    }
    let program = crate::pane::agent_program_name(&command, agent);
    safe_bare_word(&program).then_some(program)
}

fn ssh_agent_cli_preflight_blocking(
    cfg: &Config,
    wt: &str,
    agent: &str,
    backend: Option<&str>,
) -> Option<SshAgentExecutableMissing> {
    let program = effective_agent_program(cfg, agent, backend)?;
    let db = Db::open().ok()?;
    let repo_root = repo_root_of(&db, wt);
    let repo = repo_root.to_string_lossy();
    let selected = db.effective_env_selection(wt, &repo).ok()?;
    let location = thegn_core::remote::GitLoc::from_db(wt, db.location_for(wt).ok()?.as_deref());
    let env = cfg.resolve_env(&repo_root, &location, Path::new(wt), &selected);
    if env.unresolved_selection {
        return None;
    }
    let thegn_core::placement::Placement::Ssh(_) = &env.placement else {
        return None;
    };
    if thegn_core::projection::for_environment(&env).is_some() {
        return None;
    }
    ssh_cli_preflight_error(&program, &env.name, env.placement.probe_runtime(&program))
}

fn emit_wait_failure(json: bool, error: &anyhow::Error) -> Result<i32> {
    if json {
        crate::cmd::emit_json(&wait_failure_json(error))?;
        Ok(crate::cmd::EXIT_ERROR)
    } else {
        Err(anyhow::anyhow!("{}", sanitize(&format!("{error:#}"))))
    }
}

fn wait_failure_json(error: &anyhow::Error) -> serde_json::Value {
    serde_json::json!({
        "error": "agent_run_failed",
        "message": sanitize(&format!("{error:#}")),
    })
}

fn agent_cli_preflight_blocking(
    cfg: &Config,
    wt: &str,
    agent: &str,
    backend: Option<&str>,
) -> Option<String> {
    agent_cli_preflight_with(
        cfg,
        wt,
        agent,
        backend,
        || crate::provision_gate::provider_target(cfg, wt),
        |env, sandbox, argv| provider_probe(cfg, env, sandbox, argv),
    )
}

/// Run a preflight probe in a provider sandbox; `None` when no provider can.
fn provider_probe(
    cfg: &Config,
    env: &str,
    sandbox: &str,
    argv: &[String],
) -> Option<Result<(i32, String)>> {
    let envc = cfg.env.get(env)?;
    let provider = crate::agent::provider_for_named(&envc.provider, sandbox)?;
    Some(crate::agent::block_on_provider(|| async {
        provider
            .run_exec_within(sandbox, argv, None, &[], Duration::from_secs(60))
            .await
    }))
}

/// Both CLI preflights for a quota-retry backend, with their outside effects
/// injected: `ssh` is the SSH preflight for a backend, and `target` and `exec`
/// are those of `agent_cli_preflight_with`.
fn retry_cli_preflight_with(
    cfg: &Config,
    wt: &str,
    agent: &str,
    backend: &str,
    ssh: impl FnOnce(&str) -> Option<SshAgentExecutableMissing>,
    target: impl FnOnce() -> Result<Option<(String, String)>>,
    exec: impl FnOnce(&str, &str, &[String]) -> Option<Result<(i32, String)>>,
) -> RetryCli {
    if let Some(error) = ssh(backend) {
        return RetryCli::Refuse(error.to_string());
    }
    match agent_cli_preflight_with(cfg, wt, agent, Some(backend), target, exec) {
        Some(warning) => RetryCli::Warn(warning),
        None => RetryCli::Ready,
    }
}

/// The provider preflight with its two outside effects injected: `target`
/// resolves the worktree's `(env, sandbox)`, and `exec` runs the probe argv
/// there (`None` when no provider can run it).
fn agent_cli_preflight_with(
    cfg: &Config,
    wt: &str,
    agent: &str,
    backend: Option<&str>,
    target: impl FnOnce() -> Result<Option<(String, String)>>,
    exec: impl FnOnce(&str, &str, &[String]) -> Option<Result<(i32, String)>>,
) -> Option<String> {
    let program = effective_agent_program(cfg, agent, backend)?;
    let (env, sandbox) = match target() {
        Ok(Some(target)) => target,
        Ok(None) => return None,
        Err(error) => {
            tracing::debug!(
                worktree = %wt,
                error = %format!("{error:#}"),
                "agent run CLI preflight target resolution failed"
            );
            return None;
        }
    };
    let result = exec(&env, &sandbox, &cli_check_argv(&program))?;
    match cli_check_outcome(result) {
        CliCheck::Missing => Some(cli_missing_warning(&program, &sandbox, &env, wt)),
        CliCheck::Unknown(reason) => {
            tracing::debug!(
                worktree = %wt,
                sandbox = %sandbox,
                error = %reason,
                "agent run CLI preflight was inconclusive"
            );
            None
        }
        CliCheck::Present => None,
    }
}

pub(crate) fn exit_hint(code: Option<i32>) -> Option<&'static str> {
    match code {
        Some(crate::sprite_bridge::EXIT_REMOTE_LOST) => Some(
            "the remote exec stream was lost and could not be reattached (the sandbox may have suspended); thegn session list shows cause:remote-exec-lost",
        ),
        Some(127) => Some(
            "command not found; on a provider env the agent CLI is missing in the sandbox (thegn doctor, Remote live readiness)",
        ),
        _ => None,
    }
}

fn provider_sandbox_summary(info: &thegn_svc::control::SessionInfo) -> Option<String> {
    info.provider_sandbox.clone()
}

pub(crate) fn progress_line(session: &str, elapsed: Duration, tail: &[u8]) -> String {
    let last = output_tail(tail)
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(|line| line.chars().take(80).collect::<String>())
        .unwrap_or_else(|| "(none yet)".to_string());
    format!(
        "agent run: session {} still running ({}m{:02}s); last output: {} (thegn session attach {} to watch)",
        display_cell(session),
        elapsed.as_secs() / 60,
        elapsed.as_secs() % 60,
        last,
        display_cell(session),
    )
}

/// The env every `agent run` onto an unbound worktree is pinned to.
pub(crate) const PIPELINE_ENV: &str = "pipeline";

/// What `agent run` does with the worktree's env selection before the open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EnvChoice {
    /// Pin the worktree to this env (a DB worktree selection, like `env set`).
    Pin(String),
    /// The worktree (or its workspace/repo) already selects an env: keep it.
    Keep,
    /// No selection and no `[env.pipeline]`: the default resolution applies.
    KeepNoPipeline,
}

/// Decide the env pin. `has_selection`: a DB worktree/workspace env, a repo
/// overlay `env = "…"`, or a stored provider location binds the worktree
/// (`[sandbox] default_env` does not).
/// Pure.
pub(crate) fn env_choice(
    explicit: Option<&str>,
    has_selection: bool,
    pipeline_defined: bool,
) -> EnvChoice {
    match explicit {
        Some(name) => EnvChoice::Pin(name.to_string()),
        None if has_selection => EnvChoice::Keep,
        None if pipeline_defined => EnvChoice::Pin(PIPELINE_ENV.to_string()),
        None => EnvChoice::KeepNoPipeline,
    }
}

fn local_fallback_env(cfg: &Config, failed_env: &str) -> Option<String> {
    let failed = cfg.env.get(failed_env)?;
    if failed.agent_failover != Some(thegn_core::config::AgentFailover::Local)
        || failed.placement == thegn_core::config::PlacementMode::Local
    {
        return None;
    }
    let mut locals: Vec<&str> = cfg
        .env
        .iter()
        .filter(|(name, env)| {
            name.as_str() != failed_env && env.placement == thegn_core::config::PlacementMode::Local
        })
        .map(|(name, _)| name.as_str())
        .collect();
    locals.sort_by_key(|name| match *name {
        "default" => 0,
        "local" => 1,
        _ => 2,
    });
    locals.first().map(|name| (*name).to_string()).or_else(|| {
        cfg.env
            .get("default")
            .is_none_or(|env| env.placement == thegn_core::config::PlacementMode::Local)
            .then(|| "default".to_string())
    })
}

fn fallback_json(fallback: Option<&(String, String, String)>) -> serde_json::Value {
    match fallback {
        Some((from, to, reason)) => serde_json::json!({
            "from": from,
            "to": to,
            "reason": reason,
        }),
        None => serde_json::Value::Null,
    }
}

async fn pin_local_fallback(cfg: &Config, wt: &str, env: &str) -> Result<Option<String>> {
    let (cfg_for_pin, wt_for_pin, env_for_pin) = (cfg.clone(), wt.to_string(), env.to_string());
    tokio::task::spawn_blocking(move || {
        pin_env_blocking(&cfg_for_pin, &wt_for_pin, Some(&env_for_pin))
    })
    .await
    .map_err(|e| anyhow::anyhow!("agent run local fallback pin task failed: {e}"))?
}

async fn resolved_env_for_run(cfg: &Config, wt: &str) -> Result<String> {
    let (cfg, wt) = (cfg.clone(), wt.to_string());
    tokio::task::spawn_blocking(move || {
        let db = Db::open()?;
        let repo_root = repo_root_of(&db, &wt);
        let repo = repo_root.to_string_lossy();
        let selected = db.effective_env_checked(&wt, &repo)?;
        let loc = thegn_core::remote::GitLoc::for_worktree(Path::new(&wt));
        let env = cfg.resolve_env(
            &repo_root,
            &loc,
            Path::new(&wt),
            &thegn_core::sandbox_pin::EnvSelection {
                name: selected,
                profile: None,
            },
        );
        Ok::<_, anyhow::Error>(env.name)
    })
    .await
    .map_err(|e| anyhow::anyhow!("agent run env resolution task failed: {e}"))?
}

/// The repo root a worktree's workspace/overlay selection is keyed by.
fn repo_root_of(db: &Db, wt: &str) -> PathBuf {
    db.repo_root_for(wt)
        .ok()
        .flatten()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| thegn_core::repo::main_worktree(Path::new(wt)))
        .unwrap_or_else(|| PathBuf::from(wt))
}

/// Apply the `agent run` env pin to `wt` in the real DB. Blocking (the
/// stable-daemon probe builds its own runtime): call off the async runtime.
fn pin_env_blocking(cfg: &Config, wt: &str, explicit: Option<&str>) -> Result<Option<String>> {
    let db = Db::open()?;
    let repo_root = repo_root_of(&db, wt);
    pin_env_for_run(cfg, &db, wt, &repo_root, explicit)
}

/// Pin `wt`'s env for `agent run` per `env_choice`. Returns the env pinned
/// by this run (`None` when the existing resolution is kept). Notes go to
/// stderr; stdout belongs to `--json`. Never calls `cmd::env::set` (it prints
/// to stdout and reconciles provider locations): a worktree carrying a
/// provider location is refused instead of re-pinned under it.
pub(crate) fn pin_env_for_run(
    cfg: &Config,
    db: &Db,
    wt: &str,
    repo_root: &Path,
    explicit: Option<&str>,
) -> Result<Option<String>> {
    if let Some(raw) = explicit {
        thegn_core::identity::validate_path_identity_name(raw, "execution env name", false)
            .map_err(anyhow::Error::new)?;
    }
    let explicit = match explicit.map(str::trim) {
        Some("") => anyhow::bail!("--env needs an env name"),
        other => other,
    };
    if let Some(effective) = explicit {
        thegn_core::identity::validate_path_identity_name(effective, "execution env name", false)
            .map_err(anyhow::Error::new)?;
    }
    let repo_s = repo_root.to_string_lossy();
    let selected = db.effective_env_selection(wt, &repo_s)?.name;
    let provider_bound =
        crate::provider_git::is_provider_location(wt, db.location_for(wt)?.as_deref());
    let has_selection =
        selected.is_some() || provider_bound || !cfg.repo_env_name(repo_root).is_empty();
    match env_choice(explicit, has_selection, cfg.env.contains_key(PIPELINE_ENV)) {
        EnvChoice::Keep => Ok(None),
        EnvChoice::KeepNoPipeline => {
            msg::info(&format!(
                "agent run: [env.{PIPELINE_ENV}] is not defined, so {wt} keeps its default env resolution"
            ));
            Ok(None)
        }
        EnvChoice::Pin(name) => {
            if name != "default" && !cfg.env.contains_key(&name) {
                msg::warn(&format!(
                    "environment {name} is not defined under [env.{name}]; it will resolve to the default until you add it"
                ));
            }
            crate::cmd::wt::refuse_dev_env_on_stable_daemon(cfg, Some(&name))?;
            if provider_bound && selected.as_deref() != Some(name.as_str()) {
                anyhow::bail!(
                    "{wt} carries a provider location and agent run would pin it to env {name}; \
                     run `thegn env set {name} --worktree {wt}` first"
                );
            }
            db.set_worktree_env(wt, &name)?;
            msg::info(&format!("agent run: worktree {wt} → env {name}"));
            Ok(Some(name))
        }
    }
}

/// Run `thegn agent run`.
pub(crate) fn run(cfg: &Config, args: RunArgs) -> Result<()> {
    let rt = tokio::runtime::Runtime::new()?;
    let code = rt.block_on(run_async(cfg, args))?;
    if code != crate::cmd::EXIT_OK {
        std::process::exit(code);
    }
    Ok(())
}

async fn run_async(cfg: &Config, args: RunArgs) -> Result<i32> {
    let RunArgs {
        agent,
        backend,
        worktree,
        env,
        brief_file,
        prompt,
        vars,
        track,
        supersede,
        wait,
        pull,
        keep_running,
        timeout_secs,
        json,
    } = args;
    thegn_core::identity::validate_path_identity_name(&agent, "agent name", false)
        .map_err(anyhow::Error::new)?;
    let effective_agent = agent.trim();
    thegn_core::identity::validate_path_identity_name(effective_agent, "agent name", false)
        .map_err(anyhow::Error::new)?;
    // Offline refusals first (no daemon needed): the brief, an empty task,
    // and `session open`'s own preflight (the `--track` identity check).
    let prompt = crate::cmd::session_brief::resolve_brief(
        prompt.as_deref().unwrap_or(""),
        brief_file.as_deref(),
        &vars,
    )?;
    if prompt.trim().is_empty() {
        anyhow::bail!("agent run needs a task: give a non-empty --prompt or --brief-file");
    }
    // A remote daemon has its own dispatch rows, env selections and sandboxes,
    // so the steps that use this host's copies are refused or skipped for it.
    let remote = crate::cmd::session::env_remote_daemon();
    if let Some(remote) = remote.as_deref() {
        let flags = remote_refused_flags(track.is_some(), env.is_some(), pull);
        if !flags.is_empty() {
            let refusal = crate::cmd::session::remote_daemon_refusal(&flags, remote);
            if json {
                crate::cmd::emit_json(&remote_refusal_json(&refusal))?;
            }
            return Err(refusal);
        }
        msg::info(&format!(
            "agent run: using the remote daemon at {remote}; it selects the environment, and this host provisions and stops nothing"
        ));
    }
    // The machine to stop is looked up in this host's state, too.
    let keep_running = keep_running || remote.is_some();
    let pinned_backend = backend.clone();
    let mut backend = {
        let (cfg, agent) = (cfg.clone(), agent.clone());
        tokio::task::spawn_blocking(move || {
            super::agent::choose_backend(&cfg, &agent, backend.as_deref())
        })
        .await
        .map_err(|e| anyhow::anyhow!("agent backend selection task failed: {e}"))??
    };
    crate::cmd::session::open_preflight(
        cfg,
        None,
        None,
        track.as_deref(),
        Some(&worktree),
        &prompt,
        true,
    )?;
    // A headless open onto an unprovisioned provider worktree: provision it
    // first, exactly as `session open` does for a prompted open.
    let wt = crate::cmd::resolve_worktree(Some(worktree.clone()))
        .to_string_lossy()
        .into_owned();
    // Pin the env before provisioning, so provisioning and the open both see
    // it. Off the runtime: the stable-daemon probe blocks on its own runtime.
    let pin_result = if remote.is_some() {
        Ok(None)
    } else {
        let cfg = cfg.clone();
        let wt = wt.clone();
        tokio::task::spawn_blocking(move || pin_env_blocking(&cfg, &wt, env.as_deref()))
            .await
            .map_err(|e| anyhow::anyhow!("agent run env pin task failed: {e}"))
            .and_then(|result| result)
    };
    let mut pinned = match pin_result {
        Ok(pinned) => pinned,
        Err(error) if json => return emit_wait_failure(true, &error),
        Err(error) => return Err(error),
    };
    if remote.is_none()
        && let Some(error) =
            credential_refusal(cfg, &wt, run_harness(cfg, &agent, backend.as_deref())).await?
    {
        if json {
            crate::cmd::emit_json(&error.json())?;
        }
        return Err(error.into());
    }
    let client = match crate::cmd::session::connect_or_start(cfg).await {
        Ok(c) => c,
        Err(e) => {
            if json {
                crate::cmd::emit_json(&serde_json::json!({ "error": "no_daemon" }))?;
            }
            return Err(e);
        }
    };
    let selected_env = match pinned.clone() {
        Some(env) => env,
        // Not known here: the remote daemon resolves it.
        None if remote.is_some() => String::new(),
        None => match resolved_env_for_run(cfg, &wt).await {
            Ok(env) => env,
            Err(error) => return emit_wait_failure(json, &error),
        },
    };
    let mut fallback_notice: Option<(String, String, String)> = None;
    let provisioned = if remote.is_some() {
        Ok(crate::cmd::env::HeadlessProvision::None)
    } else {
        crate::cmd::env::provision_for_headless_open(cfg, wt.clone()).await
    };
    let provision = match provisioned {
        Ok(provision) => provision,
        Err(error) => {
            let failed_env = selected_env.clone();
            let Some(local_env) = local_fallback_env(cfg, &failed_env) else {
                if json {
                    crate::cmd::emit_json(&serde_json::json!({
                        "error": "environment_unavailable",
                        "message": "The environment could not start; check its configuration and retry.",
                        "fallback": null,
                    }))?;
                }
                return Err(error);
            };
            let reason = "the selected environment could not start".to_string();
            pinned = match pin_local_fallback(cfg, &wt, &local_env).await {
                Ok(pinned) => pinned,
                Err(pin_error) => {
                    if json {
                        crate::cmd::emit_json(&serde_json::json!({
                            "error": "local_fallback_refused",
                            "message": "The local fallback could not be selected; check the environment configuration and retry.",
                            "fallback": null,
                        }))?;
                    }
                    return Err(pin_error);
                }
            };
            let notice = format!(
                "agent run: remote env {failed_env} could not start ({reason}); falling back to local env {local_env} inside its configured sandbox"
            );
            msg::warn(&notice);
            fallback_notice = Some((failed_env, local_env, reason));
            match crate::cmd::env::provision_for_headless_open(cfg, wt.clone()).await {
                Ok(provision) => provision,
                Err(local_error) => {
                    if json {
                        crate::cmd::emit_json(&serde_json::json!({
                            "error": "local_fallback_unavailable",
                            "message": "The local environment could not start; check its configuration and retry.",
                            "fallback": fallback_json(fallback_notice.as_ref()),
                        }))?;
                    }
                    return Err(local_error);
                }
            }
        }
    };
    let ssh_cli_error = if remote.is_some() {
        None
    } else {
        let (cfg, wt, agent) = (cfg.clone(), wt.clone(), agent.clone());
        let backend = backend.clone();
        tokio::task::spawn_blocking(move || {
            ssh_agent_cli_preflight_blocking(&cfg, &wt, &agent, backend.as_deref())
        })
        .await
        .unwrap_or(None)
    };
    if let Some(error) = ssh_cli_error {
        let message = error.to_string();
        if json {
            crate::cmd::emit_json(&serde_json::json!({
                "error": "agent_executable_missing",
                "message": message,
            }))?;
            return Ok(crate::cmd::EXIT_ERROR);
        }
        return Err(error.into());
    }
    let warn = if remote.is_some() {
        None
    } else {
        let (cfg, wt, agent) = (cfg.clone(), wt.clone(), agent.clone());
        let backend = backend.clone();
        tokio::task::spawn_blocking(move || {
            agent_cli_preflight_blocking(&cfg, &wt, &agent, backend.as_deref())
        })
        .await
        .unwrap_or(None)
    };
    if let Some(w) = warn {
        thegn_core::msg::warn(&w);
    }
    let launch_env = pinned.as_deref().unwrap_or(&selected_env);
    let ssh_launch = cfg
        .env
        .get(launch_env)
        .is_some_and(|env| env.placement == thegn_core::config::PlacementMode::Ssh);
    let started = Instant::now();
    let open = crate::cmd::session::open_plain(
        cfg,
        &client,
        crate::cmd::session::PlainOpen {
            agent: Some(agent.clone()),
            backend: backend.clone(),
            resume: None,
            stage: None,
            worktree: Some(worktree.clone()),
            prompt: prompt.clone(),
            headless: true,
            bind: true,
            adopt: false,
            track: track.as_deref(),
            supersede,
            permissions: Vec::new(),
            widen_permissions: false,
        },
    )
    .await;
    let (mut info, row) = match open {
        Ok(opened) => opened,
        Err(error) => {
            if json {
                if let Some(refusal) = tracked_run_refusal_json(&error) {
                    crate::cmd::emit_json(&refusal)?;
                } else {
                    crate::cmd::emit_json(&serde_json::json!({
                        "error": "agent_open_failed",
                        "message": "The agent session could not be opened; check the agent and worktree configuration, then retry.",
                        "fallback": fallback_json(fallback_notice.as_ref()),
                    }))?;
                }
            }
            return Err(error);
        }
    };
    let mut dispatch_run = match row {
        Some(row) => Db::open()?.dispatch_run_ref(row)?,
        None => None,
    };
    let mut provider_sandbox = provider_sandbox_summary(&info);
    if let Some((from, to, reason)) = fallback_notice.as_ref() {
        let note = format!("fell back from {from} to local env {to}: {reason}");
        let worktree_for_notice = wt.clone();
        let source = format!("agent-env-fallback:{}", info.id);
        let recorded = tokio::task::spawn_blocking(move || {
            let db = Db::open()?;
            if let Some(row) = row {
                db.append_dispatch_note(row, &note)?;
            }
            db.put_notification("automation", &source, &note, &worktree_for_notice)?;
            Ok::<_, anyhow::Error>(())
        })
        .await;
        match recorded {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "could not record agent env fallback"),
            Err(error) => tracing::warn!(%error, "agent env fallback record task failed"),
        }
    }
    if !wait {
        if json {
            crate::cmd::emit_json(&serde_json::json!({
                "session": info.id,
                "row": row,
                "dispatch_run": dispatch_run.as_ref().map(|run| serde_json::json!({
                    "row": run.id,
                    "issue": run.issue_id,
                    "session": run.session_id,
                    "run_generation": run.run_gen,
                })),
                "env": pinned,
                "provision": provision.as_str(),
                "backend": backend,
                "fallback": fallback_json(fallback_notice.as_ref()),
                "provider_sandbox": provider_sandbox,
            }))?;
        } else {
            outln!("{}", display_cell(&info.id));
            if let Some(backend) = backend.as_deref() {
                outln!("backend {backend}");
            }
            if let Some(summary) = provider_sandbox.as_deref() {
                outln!("provider sandbox: {summary}");
            }
            if let Some(row) = row {
                outln!("dispatch {row} tracked");
            }
        }
        return Ok(crate::cmd::EXIT_OK);
    }
    let mut tracked_session = info.id.clone();
    let mut observed = observe_until_exit(
        &client,
        daemon_owner(&client).await,
        &info.id,
        Duration::from_secs(timeout_secs),
        std::io::IsTerminal::is_terminal(&std::io::stderr()),
        ReattachPolicy::DEFAULT,
    )
    .await;
    // A quota response is the only failure that triggers an automatic retry.
    // Retry at most once and only on a distinct backend with known headroom;
    // an unknown snapshot may select the initial launch but cannot justify a
    // quota failover. Operator pins are authoritative and never switched.
    if let (Some(current), Some(role)) = (
        backend.as_deref(),
        cfg.agents.iter().find(|entry| entry.name == agent),
    ) {
        let harness = role
            .backends
            .iter()
            .find(|candidate| candidate.name == current)
            .map(|candidate| candidate.harness.as_str());
        let quota_hit = matches!(observed.status, WaitStatus::Exited(Some(code)) if code != 0)
            && harness.is_some_and(|harness| {
                thegn_core::agent_error::is_quota_error(harness, &output_tail(&observed.output))
            });
        let current_harness = harness.unwrap_or_default();
        if quota_hit {
            let (cfg_for_cooldown, agent_for_cooldown) = (cfg.clone(), agent.clone());
            let current_backend = current.to_string();
            let cooldown = tokio::task::spawn_blocking(move || {
                super::agent::remember_quota_reset(
                    &cfg_for_cooldown,
                    &agent_for_cooldown,
                    &current_backend,
                )
            })
            .await
            .map_err(|e| anyhow::anyhow!("agent quota cooldown task failed: {e}"))?;
            if let Err(error) = cooldown {
                tracing::warn!(%error, "could not persist agent backend quota cooldown");
            }
        }
        if quota_hit && pinned_backend.is_none() {
            let attempted = vec![current.to_string()];
            let (cfg_for_select, agent_for_select) = (cfg.clone(), agent.clone());
            let next = tokio::task::spawn_blocking(move || {
                super::agent::choose_backend_for_retry_excluding(
                    &cfg_for_select,
                    &agent_for_select,
                    &attempted,
                )
            })
            .await
            .map_err(|e| anyhow::anyhow!("agent failover selection task failed: {e}"))??;
            // The retry may start a different harness (pi → claude): check
            // whether its credentials will be available, then preflight its
            // CLI before retrying. Remote daemons own their credentials and
            // skip this host-local refusal check.
            let next = match next {
                Some(next_backend) => {
                    let next_harness = run_harness(cfg, &agent, Some(&next_backend));
                    let (probe_cfg, probe_wt, probe_agent) =
                        (cfg.clone(), wt.clone(), agent.clone());
                    retry_cli_gate(
                        current,
                        quota_retry_gate(
                            current,
                            next_backend.clone(),
                            current_harness,
                            observed.status,
                            &output_tail(&observed.output),
                            pinned_backend.is_some(),
                            async {
                                if remote.is_some() {
                                    Ok(None)
                                } else {
                                    credential_refusal(cfg, &wt, next_harness).await
                                }
                            },
                        ),
                        move |candidate| {
                            retry_cli_preflight_with(
                                &probe_cfg,
                                &probe_wt,
                                &probe_agent,
                                candidate,
                                |backend| {
                                    ssh_agent_cli_preflight_blocking(
                                        &probe_cfg,
                                        &probe_wt,
                                        &probe_agent,
                                        Some(backend),
                                    )
                                },
                                || crate::provision_gate::provider_target(&probe_cfg, &probe_wt),
                                |env, sandbox, argv| provider_probe(&probe_cfg, env, sandbox, argv),
                            )
                        },
                    )
                    .await
                }
                None => None,
            };
            // A tracked row must follow the retry (THE-4115): reserve it before
            // the open, fenced on the first run, so neither the reaper nor the
            // close below reads the retry through the first session's exit.
            let next = match (next, row) {
                (Some(next_backend), Some(row)) => {
                    let first = tracked_session.clone();
                    match with_blocking_db(move |db| reserve_quota_retry(db, row, &first)).await {
                        Ok(Some(run)) => Some((next_backend, Some(run))),
                        Ok(None) => {
                            thegn_core::msg::warn(&format!(
                                "agent run: dispatch {row} has a newer verdict; not retrying on {next_backend}"
                            ));
                            None
                        }
                        Err(error) => {
                            tracing::warn!(%error, row, "could not reserve the dispatch row; skipping the quota retry");
                            None
                        }
                    }
                }
                (next, _) => next.map(|next_backend| (next_backend, None)),
            };
            if let Some((next_backend, reserved)) = next {
                thegn_core::msg::info(&format!(
                    "agent run: quota limit on backend {current}; retrying once on {next_backend}"
                ));
                let mut launcher = ClientRetryLauncher {
                    cfg,
                    client: &client,
                    open: Some(crate::cmd::session::PlainOpen {
                        agent: Some(agent.clone()),
                        backend: Some(next_backend.clone()),
                        resume: None,
                        stage: None,
                        worktree: Some(worktree),
                        prompt,
                        headless: true,
                        bind: true,
                        adopt: false,
                        track: None,
                        supersede: false,
                        permissions: Vec::new(),
                        widen_permissions: false,
                    }),
                };
                let retry = match start_quota_retry(&mut launcher, reserved, &next_backend).await {
                    Ok(retry) => retry,
                    Err(error) => return emit_wait_failure(json, &error),
                };
                tracked_session = retry.tracked_session;
                if retry.dispatch_run.is_some() {
                    dispatch_run = retry.dispatch_run;
                }
                let retry_info = retry.info;
                info = retry_info;
                backend = Some(next_backend);
                provider_sandbox = provider_sandbox_summary(&info);
                observed = observe_until_exit(
                    &client,
                    daemon_owner(&client).await,
                    &info.id,
                    Duration::from_secs(timeout_secs),
                    std::io::IsTerminal::is_terminal(&std::io::stderr()),
                    ReattachPolicy::DEFAULT,
                )
                .await;
            }
        }
    }
    let Observation {
        status,
        output: raw,
        cause,
    } = observed;
    let owner_lost = status == WaitStatus::DaemonLost;
    // The daemon may have recorded the exit before contact was lost: a known
    // exit code beats any verdict about the daemon.
    let status = match (row, status) {
        (Some(row), WaitStatus::Unreachable | WaitStatus::DaemonLost) => {
            let session = info.id.clone();
            let recorded = tokio::task::spawn_blocking(move || {
                recorded_exit_code(&Db::open()?, row, &session)
            })
            .await
            .map_err(|e| anyhow::anyhow!("agent run exit lookup task failed: {e}"))
            .and_then(|r| r);
            match recorded {
                Ok(Some(code)) => WaitStatus::Exited(Some(code)),
                Ok(None) => status,
                Err(error) => {
                    tracing::warn!(%error, "could not read the recorded agent exit");
                    status
                }
            }
        }
        _ => status,
    };
    let duration_ms = thegn_core::time_policy::saturating_i64(started.elapsed().as_millis());
    let tail = output_tail(&raw);
    let harness = run_harness(cfg, &agent, backend.as_deref());
    // A refused pane never ran the agent: report it as a failed run even when
    // the transport lost the refusal's exit code (THE-3121).
    let launch_output = refusal_evidence(&raw);
    let (status, pane_refused) = pane_refused_outcome(status, &launch_output, ssh_launch);
    let hint = exit_hint(status.exit_code());
    if let (Some(row), Some(backend)) = (row, backend.as_deref()) {
        // Dispatch status and lane history already surface progress notes; use
        // that durable channel to retain the backend that ultimately ran.
        let backend = backend.to_string();
        let db_result = tokio::task::spawn_blocking(move || {
            let db = Db::open()?;
            db.append_dispatch_note(row, &format!("backend selected: {backend}"))?;
            Ok::<_, anyhow::Error>(())
        })
        .await;
        match db_result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, "could not record agent backend attribution");
            }
            Err(error) => {
                tracing::warn!(%error, "could not record agent backend attribution");
            }
        }
    }
    // A tracked `--wait` owns its row's verdict (THE-2681): once the agent
    // actually exited, close the row here — `done` on exit 0, `failed` for
    // any other exit — instead of leaving it `running` for a supervisor that
    // never comes (the transport-retry observer skips exits someone is
    // watching, and `--wait` is watching). A lost daemon took the session with
    // it, so that row closes `failed` too: left `running`, it would refuse the
    // retry. A timed-out or unreachable run leaves the row alone, exactly like
    // the session. A close failure never changes the agent's exit code.
    let row_close = match (row, status) {
        (Some(row), WaitStatus::Exited(_) | WaitStatus::DaemonLost) => {
            let session = tracked_session.clone();
            let res = tokio::task::spawn_blocking(move || {
                let db = Db::open()?;
                match status {
                    WaitStatus::Exited(code) => close_tracked_row(&db, row, &session, code),
                    _ => close_lost_row(&db, row, &session),
                }
            })
            .await
            .map_err(|e| anyhow::anyhow!("agent run dispatch close task failed: {e}"))
            .and_then(|r| r);
            Some(close_result(res))
        }
        _ => None,
    };
    // `--pull`: only once the session is over (a timed-out session is still
    // running); a failure never changes the agent's exit code.
    let pull_outcome = if pull && !status.may_still_run() {
        let cfg = cfg.clone();
        let wt = wt.clone();
        let res = tokio::task::spawn_blocking(move || {
            crate::provider_git::pull_back_if_provider(&cfg, &wt)
        })
        .await
        .map_err(|e| anyhow::anyhow!("agent run pull task failed: {e}"))
        .and_then(|r| r);
        Some(pull_result(res.map(|r| r.map(|rep| rep.summary()))))
    } else {
        None
    };
    // Fly / machine0: a started machine bills until stopped, so once the run
    // has exited (and after a completed `--pull`) park it, unless
    // `--keep-running` or another live session still uses the worktree. A
    // failed pull leaves the safety pull to `stop_after_run` (and refuses the
    // stop if it still fails). A failure never changes the agent's exit code.
    let pull_completed = pull_completed_for_stop(pull_outcome.as_ref());
    let stop_outcome = if !status.may_still_run() && !keep_running {
        stop_after_run(cfg, &client, &wt, &info.id, pull_completed, owner_lost).await
    } else {
        None
    };
    // A timed-out run leaves the session (and its machine) running, and an
    // unreachable one may: record a durable stop for when that session exits
    // (THE-4128). Never changes the agent's exit code.
    let stop_after_exit = if status.may_still_run() && !keep_running {
        record_stop_after_exit(cfg, &client, &wt, &info.id).await
    } else {
        None
    };
    let mut obj = serde_json::json!({
        "session": info.id,
        "row": row,
        "dispatch_run": dispatch_run.as_ref().map(|run| serde_json::json!({
            "row": run.id,
            "issue": run.issue_id,
            "session": run.session_id,
            "run_generation": run.run_gen,
        })),
        "env": pinned,
        "provision": provision.as_str(),
        "status": status.label(),
        "exit_code": status.exit_code(),
        "output_tail": tail,
        "duration_ms": duration_ms,
        "backend": backend,
        "fallback": fallback_json(fallback_notice.as_ref()),
        "provider_sandbox": provider_sandbox,
    });
    if let (Some(hint), Some(map)) = (hint, obj.as_object_mut()) {
        map.insert("exit_hint".to_string(), serde_json::json!(hint));
    }
    add_pane_refusal_json(&mut obj, pane_refused.as_deref());
    let lost = wait_lost_message(status, &info.id, cause.as_deref());
    add_wait_lost_json(&mut obj, status, lost.as_deref());
    if let (Some(p), Some(map)) = (&pull_outcome, obj.as_object_mut()) {
        map.insert("pull".to_string(), p.json());
    }
    if let (Some(s), Some(map)) = (&stop_outcome, obj.as_object_mut()) {
        map.insert("stopped".to_string(), s.json());
    }
    if let (Some(c), Some(map)) = (&row_close, obj.as_object_mut()) {
        map.insert("row_close".to_string(), c.json());
    }
    if let (Some(s), Some(map)) = (&stop_after_exit, obj.as_object_mut()) {
        let v = match s {
            StopAfterExit::Recorded => serde_json::json!({ "recorded": true }),
            StopAfterExit::Stopped(o) => {
                serde_json::json!({ "recorded": true, "stopped": o.json() })
            }
            StopAfterExit::Failed(e) => serde_json::json!({ "recorded": false, "error": e }),
        };
        map.insert("stop_after_exit".to_string(), v);
    }
    let (human_warning, process_code) =
        project_wait_result_warning(status, &harness, &raw, &mut obj);
    if json {
        crate::cmd::emit_json(&obj)?;
    } else {
        if !tail.is_empty() {
            outln!("{tail}");
        }
        let id = display_cell(&info.id);
        match status {
            WaitStatus::Exited(code) => outln!(
                "[agent run: session {id} exited {}]",
                code.map_or_else(|| "?".to_string(), |c| c.to_string())
            ),
            WaitStatus::Timeout => outln!(
                "[agent run: timed out after {timeout_secs}s; session {id} is still running — \
                 `thegn session wait {id}` or `thegn session close {id}`]"
            ),
            WaitStatus::Unreachable | WaitStatus::DaemonLost => {
                if let Some(lost) = &lost {
                    outln!("[agent run: {lost}]");
                }
            }
        }
        match &stop_after_exit {
            Some(StopAfterExit::Recorded) => outln!(
                "[agent run: the machine is stopped once session {id} exits (it bills while started)]"
            ),
            Some(StopAfterExit::Stopped(o)) => outln!("{}", o.line()),
            Some(StopAfterExit::Failed(e)) => outln!(
                "[agent run: could not record the stop for session {id}: {e}; stop it with \
                 `thegn env down --stop --worktree {wt}`]"
            ),
            None => {}
        }
        if let Some(hint) = hint {
            outln!("[agent run: hint: {hint}]");
        }
        if let Some(warning) = human_warning {
            outln!("{warning}");
        }
        if pane_refused.is_some() {
            outln!("[agent run: the pane refused to start, so the agent did not run]");
        }
        if let Some(backend) = backend.as_deref() {
            outln!("[agent run: backend {backend}]");
        }
        if let Some(summary) = provider_sandbox.as_deref() {
            outln!("[agent run: provider sandbox: {summary}]");
        }
        if let Some(row) = row {
            outln!("dispatch {row} tracked");
            if let Some(c) = &row_close {
                outln!("{}", c.line(row));
            }
        }
        if let Some(p) = &pull_outcome {
            outln!("{}", p.line());
        }
        if let Some(s) = &stop_outcome {
            outln!("{}", s.line());
        }
    }
    Ok(process_code)
}

/// The given `agent run` flags that act on this host's state directory, so
/// they cannot apply to a run on a remote daemon.
fn remote_refused_flags(track: bool, env: bool, pull: bool) -> Vec<&'static str> {
    [(track, "--track"), (env, "--env"), (pull, "--pull")]
        .into_iter()
        .filter_map(|(given, flag)| given.then_some(flag))
        .collect()
}

fn remote_refusal_json(refusal: &anyhow::Error) -> serde_json::Value {
    serde_json::json!({
        "status": "refused",
        "refused": {
            "reason": "remote_daemon",
            "message": refusal.to_string(),
        },
    })
}

fn add_pane_refusal_json(obj: &mut serde_json::Value, refusal: Option<&str>) {
    if let (Some(refusal), Some(map)) = (refusal, obj.as_object_mut()) {
        map.insert("error".to_string(), serde_json::json!("pane_refused"));
        map.insert("message".to_string(), serde_json::json!(refusal));
    }
}

/// What to tell the caller when the wait ended without an exit or a plain
/// timeout. `None` for every other outcome.
fn wait_lost_message(status: WaitStatus, session: &str, cause: Option<&str>) -> Option<String> {
    let id = display_cell(session);
    let head = match status {
        WaitStatus::DaemonLost => {
            format!("the pane daemon was lost and session {id} with it; the agent did not finish")
        }
        WaitStatus::Unreachable => format!(
            "contact with session {id} was lost; it may still be running — \
             `thegn session wait {id}` once the pane daemon answers again"
        ),
        WaitStatus::Exited(_) | WaitStatus::Timeout => return None,
    };
    Some(match cause {
        Some(cause) => format!("{head} ({})", sanitize(cause)),
        None => head,
    })
}

fn add_wait_lost_json(obj: &mut serde_json::Value, status: WaitStatus, message: Option<&str>) {
    let error = match status {
        WaitStatus::DaemonLost => "daemon_lost",
        WaitStatus::Unreachable => "daemon_unreachable",
        WaitStatus::Exited(_) | WaitStatus::Timeout => return,
    };
    if let (Some(message), Some(map)) = (message, obj.as_object_mut()) {
        map.insert("error".to_string(), serde_json::json!(error));
        map.insert("message".to_string(), serde_json::json!(message));
    }
}

fn tracked_run_refusal_json(error: &anyhow::Error) -> Option<serde_json::Value> {
    let duplicate = error.downcast_ref::<crate::cmd::session_track::ActiveDispatchDuplicate>()?;
    Some(serde_json::json!({
        "status": "refused",
        "refused": {
            "reason": "active_dispatch",
            "message": duplicate.to_string(),
        },
    }))
}

/// What `--pull` did after the agent exited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PullOutcome {
    pub ok: bool,
    /// The pull summary (`fast-forwarded …`, `up to date`, or a note that
    /// there was nothing to pull); `None` on failure.
    pub reference: Option<String>,
    pub error: Option<String>,
}

impl PullOutcome {
    /// `{"ok":bool,"ref":…,"error":…}`.
    pub(crate) fn json(&self) -> serde_json::Value {
        serde_json::json!({ "ok": self.ok, "ref": self.reference, "error": self.error })
    }

    /// The single line printed in text mode.
    pub(crate) fn line(&self) -> String {
        match (&self.error, &self.reference) {
            (Some(e), _) => format!("[agent run: pull failed: {e}]"),
            (None, Some(r)) => format!("[agent run: pull: {r}]"),
            (None, None) => "[agent run: pull: nothing to pull]".to_string(),
        }
    }
}

/// Fold a pull result (`Ok(None)` = not provider-bound) into a `PullOutcome`.
pub(crate) fn pull_result(res: Result<Option<String>>) -> PullOutcome {
    match res {
        Ok(Some(summary)) => PullOutcome {
            ok: true,
            reference: Some(summary),
            error: None,
        },
        Ok(None) => PullOutcome {
            ok: true,
            reference: None,
            error: None,
        },
        Err(e) => PullOutcome {
            ok: false,
            reference: None,
            error: Some(format!("{e:#}")),
        },
    }
}

/// Whether the run's `--pull` already completed successfully, so the pre-stop
/// pull can be skipped. A missing or failed pull means the stop must pull
/// first (or refuse to park the sandbox).
fn pull_completed_for_stop(pull_outcome: Option<&PullOutcome>) -> bool {
    pull_outcome.is_some_and(|outcome| outcome.ok)
}

/// Whether `env down --stop` can park this kind: mirrors
/// `cmd::env::provider_has_stop` (fly stop, machine0 suspend, vercel
/// stop-session); every other kind's `Provider::suspend` is a no-op.
fn kind_has_stop(kind: EnvProviderKind) -> bool {
    matches!(
        kind,
        EnvProviderKind::Fly | EnvProviderKind::Machine0 | EnvProviderKind::Vercel
    )
}

/// Pure: whether `agent run --wait` stops the worktree's sandbox after the
/// observed exit. Only a kind with a stop that does not self-suspend (Fly,
/// machine0; never Sprites or Vercel), only once the session `exited`, never
/// with `--keep-running`, and never while `other_live` sessions still use the
/// worktree.
pub(crate) fn should_stop_after_run(
    kind: EnvProviderKind,
    keep_running: bool,
    other_live: usize,
    exited: bool,
) -> bool {
    exited && !keep_running && other_live == 0 && kind_has_stop(kind) && !kind.self_suspends()
}

/// Pure: live (not tombstoned) daemon sessions bound to `wt`, other than the
/// run's own `own` session.
pub(crate) fn other_live_sessions(
    sessions: &[thegn_svc::control::SessionInfo],
    wt: &str,
    own: &str,
) -> usize {
    let norm = |p: &str| p.trim_end_matches('/').to_string();
    let wt = norm(wt);
    sessions
        .iter()
        .filter(|s| s.id != own && s.exited_at_ms.is_none())
        .filter(|s| s.worktree.as_deref().is_some_and(|w| norm(w) == wt))
        .count()
}

/// What the post-run stop did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StopOutcome {
    pub ok: bool,
    pub name: String,
    pub error: Option<String>,
}

impl StopOutcome {
    /// `{"ok":bool,"name":…,"error":…}`.
    pub(crate) fn json(&self) -> serde_json::Value {
        serde_json::json!({ "ok": self.ok, "name": self.name, "error": self.error })
    }

    /// The single line printed in text mode.
    pub(crate) fn line(&self) -> String {
        match &self.error {
            None => format!(
                "[agent run: stopped {} (it bills while started)]",
                self.name
            ),
            Some(e) => format!("[agent run: could not stop {}: {e}]", self.name),
        }
    }
}

/// What closing a tracked run's dispatch row after its observed exit
/// decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrackedClose {
    /// The row moved to this terminal status (`done` on exit 0, `failed`
    /// otherwise).
    Closed(AgentDispatchStatus),
    /// A newer verdict owns the row — its session was republished (a
    /// transport-retry relaunch) or its status moved (a human's `dispatch
    /// finish/fail/abandon`) — so the close matched nothing, and the row now
    /// reads this status.
    Kept(AgentDispatchStatus),
}

/// The terminal status a tracked run's observed exit closes its row with:
/// `done` only when the agent exited 0, `failed` for any other exit — the
/// same line `process_exit_code` draws for the process itself.
pub(crate) fn tracked_exit_status(code: Option<i32>) -> AgentDispatchStatus {
    if code == Some(0) {
        AgentDispatchStatus::Done
    } else {
        AgentDispatchStatus::Failed
    }
}

/// The roster note recorded with the close: what the run observed.
fn tracked_exit_note(code: Option<i32>) -> String {
    match code {
        Some(code) => format!("agent run --wait: session exited {code}"),
        None => "agent run --wait: session exit code was not reaped".into(),
    }
}

/// Close a tracked run's dispatch row after the run observed its session
/// exit, fenced on the run recorded at the open: a row whose session was
/// republished (a transport-retry relaunch) or whose status moved (a
/// human's `dispatch finish/fail/abandon`) matches nothing and is preserved.
/// `Kept` carries the row's current status so the report can say what won.
/// Blocking (roster read/write): call from `spawn_blocking`, or pass an
/// isolated `Db` in tests.
pub(crate) fn close_tracked_row(
    db: &Db,
    row: i64,
    session: &str,
    code: Option<i32>,
) -> Result<TrackedClose> {
    close_row_as(
        db,
        row,
        session,
        WaitStatus::Exited(code),
        tracked_exit_status(code),
        &tracked_exit_note(code),
    )
}

/// Close a tracked run's row as `failed` because its daemon was lost, under
/// the same fence as [`close_tracked_row`]. Blocking.
fn close_lost_row(db: &Db, row: i64, session: &str) -> Result<TrackedClose> {
    close_row_as(
        db,
        row,
        session,
        WaitStatus::DaemonLost,
        AgentDispatchStatus::Failed,
        "agent run --wait: the pane daemon was lost before the agent finished",
    )
}

fn close_row_as(
    db: &Db,
    row: i64,
    session: &str,
    status: WaitStatus,
    target: AgentDispatchStatus,
    note: &str,
) -> Result<TrackedClose> {
    let run = db
        .dispatch_run_ref(row)?
        .ok_or_else(|| anyhow::anyhow!("no dispatch with id {row}"))?;
    if run.session_id.as_str() != session {
        return Ok(TrackedClose::Kept(kept_status(db, row)?));
    }
    let closed = db.compare_and_set_dispatch_status_run(
        &run,
        AgentDispatchStatus::Running,
        target,
        Some(note),
    )?;
    Ok(if closed {
        // Persist the exit this run observed against the exact run it closed,
        // so `agent result --row` can still recover it once the daemon's
        // tombstone is gone (a fast retry may have exited before anything
        // else stamped it). The stamp is fenced on session and generation: a
        // replacement published since matches nothing and keeps its own
        // evidence. The row is already closed, so a stamp failure only costs
        // that recovery and never the verdict.
        if let WaitStatus::Exited(code) = status
            && let Err(error) = db.stamp_dispatch_exit(&run, code.map(i64::from))
        {
            tracing::warn!(%error, row, "could not persist the observed exit on the closed dispatch row");
        }
        TrackedClose::Closed(target)
    } else {
        TrackedClose::Kept(kept_status(db, row)?)
    })
}

/// Reserve a tracked row for an `agent run --wait` quota retry, fenced on the
/// first run (THE-4115): `running` → `spawning`, with the dead session and its
/// exit evidence cleared and the next `run_gen` taken in the same write. The
/// reaper's running pass skips `spawning` rows, `dispatch wait --row` and
/// `agent result --row` find no session to follow, and the daemon holds an
/// exit that races the publication back instead of attributing it to the dead
/// run. Returns the reservation's run reference — the only fence the
/// publication (`Db::publish_dispatch_reserved_run`) and `settle_quota_retry`
/// accept. `None` when the row is missing, was
/// republished to another session, or its status moved (a newer verdict).
/// Blocking.
pub(crate) fn reserve_quota_retry(
    db: &Db,
    row: i64,
    first_session: &str,
) -> Result<Option<DispatchRunRef>> {
    let Some(run) = db.dispatch_run_ref(row)? else {
        return Ok(None);
    };
    if run.session_id.as_str() != first_session {
        return Ok(None);
    }
    db.reserve_dispatch_run_for_retry(
        &run,
        "agent run --wait: quota limit; retrying on another backend",
    )
}

/// Settle a reservation whose retry never ran: `spawning` → `failed`, fenced
/// on the reserved run. Blocking.
pub(crate) fn settle_quota_retry(db: &Db, run: &DispatchRunRef, note: &str) -> Result<bool> {
    db.compare_and_set_dispatch_status_run(
        run,
        AgentDispatchStatus::Spawning,
        AgentDispatchStatus::Failed,
        Some(note),
    )
}

/// [`settle_quota_retry`] off the async task, best effort: the caller is
/// already reporting the failure that stopped the retry.
async fn release_quota_retry(run: DispatchRunRef, note: String) {
    let row = run.id;
    if let Err(error) = with_blocking_db(move |db| settle_quota_retry(db, &run, &note)).await {
        tracing::warn!(%error, row, "could not settle the dispatch row after a failed quota retry");
    }
}

/// The three daemon interactions of a quota retry's open, behind a seam so the
/// reserve → open → publish orchestration can be driven without a daemon.
trait QuotaRetryLauncher {
    /// Open the replacement session; returns the daemon's identity for it.
    async fn open(&mut self) -> Result<thegn_svc::control::SessionInfo>;
    /// Confirm the daemon lists the opened session.
    async fn confirm(&mut self, session: &str) -> Result<()>;
    /// Stop a session this retry opened but could not publish.
    async fn kill(&mut self, session: &str) -> Result<()>;
}

/// The daemon-backed launcher `agent run` uses.
struct ClientRetryLauncher<'a> {
    cfg: &'a Config,
    client: &'a ControlClient,
    open: Option<crate::cmd::session::PlainOpen<'static>>,
}

impl QuotaRetryLauncher for ClientRetryLauncher<'_> {
    async fn open(&mut self) -> Result<thegn_svc::control::SessionInfo> {
        let open = self
            .open
            .take()
            .ok_or_else(|| anyhow::anyhow!("the quota retry was already opened"))?;
        crate::cmd::session::open_plain_unconfirmed(self.cfg, self.client, open).await
    }

    async fn confirm(&mut self, session: &str) -> Result<()> {
        crate::cmd::session::confirm_opened(self.client, session).await
    }

    async fn kill(&mut self, session: &str) -> Result<()> {
        self.client.kill(session).await
    }
}

/// A started quota retry: the replacement session and, for a tracked row, the
/// exact run published for it.
struct QuotaRetryRun {
    info: thegn_svc::control::SessionInfo,
    /// The session the row's close follows (the replacement, never the dead
    /// first session).
    tracked_session: String,
    /// The published run, as returned by the publication itself; `None` for
    /// an untracked run.
    dispatch_run: Option<DispatchRunRef>,
}

/// Open the quota retry's replacement session and publish it on the reserved
/// row the moment the daemon returns its identity, before the roster
/// confirmation. A failed open settles the reservation; a publication that
/// loses (the reservation moved, or the write failed) stops the replacement
/// and reports what the teardown actually did, leaving the session id on the
/// row's notes when the teardown fails so it can be recovered. A confirmation
/// failure after a successful publication keeps the tracked identity and
/// names the session in the error.
async fn start_quota_retry<L: QuotaRetryLauncher>(
    launcher: &mut L,
    reserved: Option<DispatchRunRef>,
    next_backend: &str,
) -> Result<QuotaRetryRun> {
    let info = match launcher.open().await {
        Ok(info) => info,
        Err(error) => {
            if let Some(run) = reserved {
                let note =
                    format!("agent run --wait: quota retry on {next_backend} could not start");
                release_quota_retry(run, note).await;
            }
            return Err(error);
        }
    };
    let mut dispatch_run = None;
    if let Some(reserved) = reserved {
        let (fence, session) = (reserved.clone(), info.id.clone());
        let published =
            with_blocking_db(move |db| db.publish_dispatch_reserved_run(&fence, &session)).await;
        match published {
            Ok(Some(run)) => dispatch_run = Some(run),
            lost => return Err(abandon_quota_retry(launcher, &reserved, &info.id, lost).await),
        }
    }
    launcher.confirm(&info.id).await?;
    Ok(QuotaRetryRun {
        tracked_session: info.id.clone(),
        info,
        dispatch_run,
    })
}

/// The publication lost: stop the replacement session, record the outcome on
/// the row and build the error naming what happened to the session.
async fn abandon_quota_retry<L: QuotaRetryLauncher>(
    launcher: &mut L,
    reserved: &DispatchRunRef,
    session: &str,
    lost: Result<Option<DispatchRunRef>>,
) -> anyhow::Error {
    let row = reserved.id;
    let shown = display_cell(session);
    let teardown = match launcher.kill(session).await {
        Ok(()) => format!("the retry session {shown} was stopped"),
        Err(error) => {
            tracing::warn!(%error, session = %shown, "could not stop the unpublished quota retry session");
            format!(
                "stopping the retry session {shown} failed ({error:#}); it may still be running: \
                 stop it with `thegn session close {shown}`"
            )
        }
    };
    let note = format!("agent run --wait: quota retry session could not be published; {teardown}");
    let (fence, text) = (reserved.clone(), note);
    let recorded = with_blocking_db(move |db| {
        // A reservation we still own is closed failed; a row that moved keeps
        // its own state and only gains the note.
        if !settle_quota_retry(db, &fence, &text)? {
            db.append_dispatch_note(fence.id, &text)?;
        }
        Ok(())
    })
    .await;
    if let Err(error) = recorded {
        tracing::warn!(%error, row, "could not record the abandoned quota retry on the dispatch row");
    }
    match lost {
        Err(error) => error.context(format!(
            "dispatch {row} could not be published to the quota retry session; {teardown}"
        )),
        Ok(_) => {
            anyhow::anyhow!("dispatch {row} changed while the quota retry was opening; {teardown}")
        }
    }
}

/// Run `f` against the state database on the blocking pool.
async fn with_blocking_db<T: Send + 'static>(
    f: impl FnOnce(&Db) -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(move || f(&Db::open()?))
        .await
        .map_err(|e| anyhow::anyhow!("agent run dispatch task failed: {e}"))?
}

/// The status a preserved row reads now (best effort — `Unknown` when it
/// vanished between the refused close and this read).
fn kept_status(db: &Db, row: i64) -> Result<AgentDispatchStatus> {
    Ok(db
        .get_dispatch(row)?
        .map(|row| row.status)
        .unwrap_or(AgentDispatchStatus::Unknown))
}

/// What closing a tracked run's dispatch row after the observed exit did, as
/// reported to the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RowCloseOutcome {
    /// The terminal status written (`done`/`failed`); `None` when this run
    /// did not close the row.
    pub status: Option<&'static str>,
    /// Why the row was left alone, when it was (a newer verdict, or a
    /// database failure).
    pub note: Option<String>,
}

impl RowCloseOutcome {
    /// `{"status":…,"note":…}`.
    pub(crate) fn json(&self) -> serde_json::Value {
        serde_json::json!({ "status": self.status, "note": self.note })
    }

    /// The single line printed in text mode.
    pub(crate) fn line(&self, row: i64) -> String {
        match (&self.status, &self.note) {
            (Some(status), _) => format!("dispatch {row} {status}"),
            (None, Some(note)) => format!("[agent run: dispatch {row} left untouched: {note}]"),
            (None, None) => format!("[agent run: dispatch {row} left untouched]"),
        }
    }
}

/// Fold a close result into the reported outcome: `Closed` reports the
/// terminal status written, `Kept` reports what newer verdict owns the row,
/// and an error reports the failure. None of it changes the agent's exit
/// code.
pub(crate) fn close_result(res: Result<TrackedClose>) -> RowCloseOutcome {
    match res {
        Ok(TrackedClose::Closed(status)) => RowCloseOutcome {
            status: Some(status.as_str()),
            note: None,
        },
        Ok(TrackedClose::Kept(status)) => RowCloseOutcome {
            status: None,
            note: Some(format!(
                "a newer verdict owns the row (it now reads {})",
                status.as_str()
            )),
        },
        Err(e) => RowCloseOutcome {
            status: None,
            note: Some(format!("{e:#}")),
        },
    }
}

/// The sandbox a post-run stop would park.
pub(crate) struct StopTarget {
    pub(crate) kind: EnvProviderKind,
    provider: thegn_core::config::EnvProviderConfig,
    name: String,
}

/// Resolve the worktree's effective provider env and bound sandbox name, as
/// the explicit park does. `None` when the worktree is not remote, the env is
/// not a provider env, or the binding is unreadable. Blocking (DB reads): call
/// it from `spawn_blocking`; the `Db` handle never crosses an await.
pub(crate) fn stop_target_blocking(cfg: &Config, wt: &str) -> Option<StopTarget> {
    use std::path::Path;
    let loc = thegn_core::remote::GitLoc::for_worktree(Path::new(wt));
    if !loc.is_remote() {
        return None;
    }
    let (repo_root, selected) = {
        let db = Db::open().ok()?;
        let repo_root = db
            .repo_root_for(wt)
            .ok()
            .flatten()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| thegn_core::repo::main_worktree(Path::new(wt)))
            .unwrap_or_else(|| PathBuf::from(wt));
        let selected = match db.effective_env_checked(wt, &repo_root.to_string_lossy()) {
            Ok(selected) => selected,
            Err(error) => {
                tracing::debug!(worktree = %wt, error = %format!("{error:#}"), "agent run stop skipped: environment selection unreadable");
                return None;
            }
        };
        (repo_root, selected)
    };
    let env = cfg.resolve_env(
        &repo_root,
        &loc,
        Path::new(wt),
        &thegn_core::sandbox_pin::EnvSelection {
            name: selected,
            profile: None,
        },
    );
    let thegn_core::placement::Placement::Provider(p) = &env.placement else {
        return None;
    };
    let provider = cfg.env.get(&env.name)?.provider.clone();
    let name = match crate::provider_factory::sandbox_id_for(wt, &p.id) {
        Ok(name) if !name.trim().is_empty() => name,
        Ok(_) => return None,
        Err(error) => {
            tracing::debug!(worktree = %wt, error = %format!("{error:#}"), "agent run stop skipped: sandbox binding unreadable");
            return None;
        }
    };
    Some(StopTarget {
        kind: EnvProviderKind::of(provider.provider.trim()),
        provider,
        name,
    })
}

/// Pull back (unless `pulled`), then park the target sandbox and drop its
/// machine0 bridge. Blocking: provider calls run on their own runtime thread,
/// so call it from `spawn_blocking`, never on the async loop.
pub(crate) fn park_target_blocking(
    cfg: &Config,
    wt: &str,
    target: StopTarget,
    pulled: bool,
) -> Result<()> {
    let StopTarget { provider, name, .. } = target;
    if !pulled {
        crate::provider_git::pull_back_if_provider(cfg, wt)
            .map_err(|e| anyhow::anyhow!("left running: the pull before the stop failed: {e:#}"))?;
    }
    let Some(api) = crate::provider_factory::provider_for_named(&provider, &name) else {
        anyhow::bail!(
            "provider {} is not configured (token unset?)",
            provider.provider
        );
    };
    crate::agent::block_on_provider(|| async { api.suspend(&name).await })?;
    crate::machine0_bridge::clear(&name);
    Ok(())
}

/// What a timed-out run did about the stop.
enum StopAfterExit {
    /// The intent is recorded; the daemon's session-exit hook stops the machine.
    Recorded,
    /// The session had already exited by the time the intent was written.
    Stopped(StopOutcome),
    /// The intent could not be recorded.
    Failed(String),
}

/// `ui_state` scope holding the durable "stop once this session exits" intent
/// (THE-4128): key = normalized worktree, value = the timed-out session id.
/// An intent whose session exits while another session is still live is left
/// unclaimed until the next timeout overwrites it; that is expected.
pub(crate) const STOP_AFTER_EXIT_SCOPE: &str = "agent_run_stop_after_exit";

/// The intent key for a worktree (same normalization as `other_live_sessions`).
pub(crate) fn stop_intent_key(wt: &str) -> String {
    wt.trim_end_matches('/').to_string()
}

/// Pure: whether a timed-out `agent run --wait` records a stop for when its
/// session exits, i.e. exactly when `should_stop_after_run` would hold had it
/// exited. Other live sessions are judged at exit time, not here.
pub(crate) fn should_record_stop_after_exit(
    kind: EnvProviderKind,
    keep_running: bool,
    status: WaitStatus,
) -> bool {
    matches!(status, WaitStatus::Timeout) && should_stop_after_run(kind, keep_running, 0, true)
}

/// Claim the recorded intent for `session` by compare-and-delete: true exactly
/// once, and only when the intent was recorded for that same session.
pub(crate) fn claim_stop_after_exit(db: &Db, worktree: &str, session: &str) -> Result<bool> {
    db.del_ui_state_if(STOP_AFTER_EXIT_SCOPE, &stop_intent_key(worktree), session)
}

/// After a timeout: record the stop intent for the still-running session. If
/// the session exited before the write landed (the exit hook already ran),
/// claim it back and stop now. `None` when no stop applies.
async fn record_stop_after_exit(
    cfg: &Config,
    client: &ControlClient,
    wt: &str,
    own: &str,
) -> Option<StopAfterExit> {
    let recorded = {
        let cfg = cfg.clone();
        let wt = wt.to_string();
        let own = own.to_string();
        tokio::task::spawn_blocking(move || -> Result<bool> {
            let Some(target) = stop_target_blocking(&cfg, &wt) else {
                return Ok(false);
            };
            if !should_record_stop_after_exit(target.kind, false, WaitStatus::Timeout) {
                return Ok(false);
            }
            Db::open()?.set_ui_state(STOP_AFTER_EXIT_SCOPE, &stop_intent_key(&wt), &own)?;
            Ok(true)
        })
        .await
        .map_err(|e| anyhow::anyhow!("agent run stop-intent task failed: {e}"))
        .and_then(|r| r)
    };
    match recorded {
        Ok(false) => return None,
        Ok(true) => {}
        Err(e) => return Some(StopAfterExit::Failed(format!("{e:#}"))),
    }
    // The session may have exited between the timeout and the write. One that is
    // not listed may still run, so only a recorded exit counts.
    let gone = client.sessions().await.is_ok_and(|sessions| {
        sessions
            .iter()
            .any(|s| s.id == own && s.exited_at_ms.is_some())
    });
    if !gone {
        return Some(StopAfterExit::Recorded);
    }
    let claimed = {
        let wt = wt.to_string();
        let own = own.to_string();
        tokio::task::spawn_blocking(move || claim_stop_after_exit(&Db::open()?, &wt, &own))
            .await
            .map_err(|e| anyhow::anyhow!("agent run stop-intent task failed: {e}"))
            .and_then(|r| r)
    };
    match claimed {
        Ok(true) => stop_after_run(cfg, client, wt, own, false, false)
            .await
            .map(StopAfterExit::Stopped),
        // Another consumer (the exit hook) already took it.
        Ok(false) => Some(StopAfterExit::Recorded),
        Err(e) => Some(StopAfterExit::Failed(format!("{e:#}"))),
    }
}

/// After an observed exit: park a Fly / machine0 sandbox that no other live
/// session uses. `None` when no stop applies. Provider calls run in
/// `spawn_blocking`, never on the async loop.
///
/// `owner_lost`: the process that hosted the run's session is known to be gone.
/// Only then does a missing listener mean that no session is left, and only
/// then can `own` itself still count as live, on a successor that has it again.
async fn stop_after_run(
    cfg: &Config,
    client: &ControlClient,
    wt: &str,
    own: &str,
    pulled: bool,
    owner_lost: bool,
) -> Option<StopOutcome> {
    let target = {
        let cfg = cfg.clone();
        let wt = wt.to_string();
        tokio::task::spawn_blocking(move || stop_target_blocking(&cfg, &wt))
            .await
            .ok()
            .flatten()?
    };
    if !should_stop_after_run(target.kind, false, 0, true) {
        return None;
    }
    let other_live = match client.sessions().await {
        Ok(sessions) => other_live_sessions(&sessions, wt, if owner_lost { "" } else { own }),
        Err(e) if owner_lost && shows_no_listener(client, &e) => 0,
        Err(e) => {
            return Some(StopOutcome {
                ok: false,
                name: target.name,
                error: Some(format!("session list failed, left running: {e:#}")),
            });
        }
    };
    if !should_stop_after_run(target.kind, false, other_live, true) {
        return None;
    }
    let name = target.name.clone();
    let cfg_owned = cfg.clone();
    let wt_owned = wt.to_string();
    let res = tokio::task::spawn_blocking(move || {
        park_target_blocking(&cfg_owned, &wt_owned, target, pulled)
    })
    .await
    .map_err(|e| anyhow::anyhow!("agent run stop task failed: {e}"))
    .and_then(|r| r);
    Some(stop_result(name, res))
}

/// Fold a stop result into a `StopOutcome`.
pub(crate) fn stop_result(name: String, res: Result<()>) -> StopOutcome {
    match res {
        Ok(()) => StopOutcome {
            ok: true,
            name,
            error: None,
        },
        Err(e) => StopOutcome {
            ok: false,
            name,
            error: Some(format!("{e:#}")),
        },
    }
}

/// Exit code of `agent result` while the session is still running.
pub(crate) const EXIT_RESULT_RUNNING: i32 = crate::cmd::EXIT_NOT_FOUND;
/// How long `agent result` waits for the first output frame.
const RESULT_TAIL_WAIT: Duration = Duration::from_secs(2);
/// Briefly recheck a missing session: concurrent native launches can publish
/// their dispatch row before the daemon's session roster reflects the session.
const RESULT_STATUS_WAIT: Duration = Duration::from_secs(2);
const RESULT_STATUS_POLL: Duration = Duration::from_millis(100);

/// Parsed `agent result` flags.
pub(crate) struct ResultArgs {
    pub row: Option<i64>,
    pub session: Option<String>,
    pub json: bool,
}

/// A session's state as `agent result` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResultStatus {
    Running,
    Exited(Option<i32>),
    Unknown,
}

impl ResultStatus {
    fn label(self) -> &'static str {
        match self {
            ResultStatus::Running => "running",
            ResultStatus::Exited(_) => "exited",
            ResultStatus::Unknown => "unknown",
        }
    }

    fn exit_code(self) -> Option<i32> {
        match self {
            ResultStatus::Exited(code) => code,
            _ => None,
        }
    }
}

/// Pure: the session id a `--row` names, from the dispatch table.
#[cfg(test)]
pub(crate) fn resolve_row_session(db: &Db, row: i64) -> Result<String> {
    let dispatch = db
        .get_dispatch(row)?
        .ok_or_else(|| anyhow::anyhow!("no dispatch row {row}"))?;
    dispatch
        .session_id
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("dispatch {row} has no session"))
}

/// Pure: classify `session` against the daemon's listing (which keeps
/// tombstones for exited sessions).
pub(crate) fn status_from_sessions(
    sessions: &[thegn_svc::control::SessionInfo],
    session: &str,
) -> ResultStatus {
    match sessions.iter().find(|s| s.id == session) {
        None => ResultStatus::Unknown,
        Some(s) if s.exited_at_ms.is_some() => ResultStatus::Exited(s.exit_code),
        Some(_) => ResultStatus::Running,
    }
}

/// Resolve a session against one daemon's roster, retrying only transient
/// absence. The same client/profile and session id are used for every read;
/// an unresolved session remains unknown rather than being treated as exited.
async fn result_status_with<F, Fut>(
    session: &str,
    mut list_sessions: F,
    wait: Duration,
    poll: Duration,
) -> Result<ResultStatus>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Vec<thegn_svc::control::SessionInfo>>>,
{
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let sessions = match tokio::time::timeout_at(deadline, list_sessions()).await {
            Ok(Ok(sessions)) => sessions,
            Ok(Err(error)) => return Err(crate::cmd::Retryable(error).into()),
            Err(_) => {
                return Err(crate::cmd::Retryable(anyhow::anyhow!(
                    "agent result timed out while reading the daemon session roster"
                ))
                .into());
            }
        };
        let status = status_from_sessions(&sessions, session);
        if status != ResultStatus::Unknown {
            return Ok(status);
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Ok(ResultStatus::Unknown);
        }
        tokio::time::sleep(poll.min(deadline - now)).await;
    }
}

async fn result_status(client: &ControlClient, session: &str) -> Result<ResultStatus> {
    result_status_with(
        session,
        || client.sessions(),
        RESULT_STATUS_WAIT,
        RESULT_STATUS_POLL,
    )
    .await
}

/// Pure: the process exit code for an `agent result` status.
pub(crate) fn result_exit_code(status: ResultStatus) -> i32 {
    match status {
        ResultStatus::Exited(code) => process_exit_code(WaitStatus::Exited(code)),
        ResultStatus::Running => EXIT_RESULT_RUNNING,
        ResultStatus::Unknown => crate::cmd::EXIT_RETRYABLE,
    }
}

/// Pure: the `--json` object.
pub(crate) fn result_json(
    row: Option<i64>,
    session: &str,
    status: ResultStatus,
    tail: Option<&str>,
    tail_note: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "row": row,
        "session": session,
        "status": status.label(),
        "exit_code": status.exit_code(),
        "output_tail": tail,
        "tail_note": tail_note,
    })
}

pub(crate) fn result(cfg: &Config, args: ResultArgs) -> Result<()> {
    let rt = tokio::runtime::Runtime::new()?;
    let code = rt.block_on(result_async(cfg, args))?;
    if code != crate::cmd::EXIT_OK {
        std::process::exit(code);
    }
    Ok(())
}

/// One attach, the first output frame within `RESULT_TAIL_WAIT`, detach.
/// Never waits for exit. `Err` carries the `tail_note`.
async fn first_output(client: &ControlClient, session: &str) -> Result<Vec<u8>, String> {
    use thegn_core::control_wire::EventFrame;
    let client_id = format!("agent-result-{}", std::process::id());
    let mut stream = client
        .attach(session, &client_id, 0, 0, true)
        .await
        .map_err(|e| format!("attach failed: {e}"))?;
    let got = tokio::time::timeout(RESULT_TAIL_WAIT, async {
        while let Some(frame) = stream.frames.recv().await {
            if let EventFrame::PaneSnapshot { bytes, .. } | EventFrame::PaneDelta { bytes, .. } =
                frame
            {
                return Some(bytes);
            }
        }
        None
    })
    .await;
    detach(&stream.control).await;
    match got {
        Ok(Some(bytes)) => Ok(bytes.to_vec()),
        Ok(None) => Err("the session sent no output frame".to_string()),
        Err(_) => Err("no output frame within 2s".to_string()),
    }
}

/// The session and run `agent result --row` follows: whatever the row
/// currently names. A row with no session (a reservation whose launch is still
/// opening) has nothing to follow yet. Blocking (roster read).
fn row_result_target(db: &Db, row: i64) -> Result<(String, DispatchRunRef)> {
    let run = db
        .dispatch_run_ref(row)?
        .ok_or_else(|| anyhow::anyhow!("no dispatch row {row}"))?;
    if run.session_id.is_empty() {
        anyhow::bail!("dispatch {row} has no session");
    }
    Ok((run.session_id.clone(), run))
}

/// Fold the tracked row's durable evidence into a roster `status`: while the
/// row still names `run` and `session`, its exit stamp outranks the roster
/// (the daemon's tombstone may be gone). `None` evidence when the row moved to
/// another run. Blocking (roster read).
fn dispatch_run_evidence(
    db: &Db,
    run: &DispatchRunRef,
    session: &str,
    status: ResultStatus,
) -> Result<(ResultStatus, Option<serde_json::Value>)> {
    let current_run = db.dispatch_run_ref(run.id)?;
    let dispatch = db.get_dispatch(run.id)?;
    if current_run.as_ref() != Some(run)
        || !dispatch
            .as_ref()
            .is_some_and(|dispatch| dispatch.session_id.as_deref() == Some(session))
    {
        return Ok((status, None));
    }
    let mut status = status;
    if let Some(dispatch) = dispatch.as_ref()
        && dispatch.exited_at_ms.is_some()
    {
        status = ResultStatus::Exited(dispatch.exit_code.and_then(|code| i32::try_from(code).ok()));
    }
    Ok((
        status,
        Some(serde_json::json!({
            "row": run.id,
            "issue": run.issue_id,
            "session": run.session_id,
            "run_generation": run.run_gen,
            "status": dispatch.as_ref().map(|row| row.status.as_str()),
            "exit_code": dispatch.as_ref().and_then(|row| row.exit_code),
            "exited_at_ms": dispatch.as_ref().and_then(|row| row.exited_at_ms),
        })),
    ))
}

async fn result_async(cfg: &Config, args: ResultArgs) -> Result<i32> {
    let ResultArgs { row, session, json } = args;
    let db = Db::open()?;
    let (session, tracked_run) = match (row, session) {
        (Some(row), _) => {
            let (session, run) = row_result_target(&db, row)?;
            (session, Some(run))
        }
        (None, Some(session)) => {
            let matching = db
                .list_dispatches()?
                .into_iter()
                .filter(|dispatch| dispatch.session_id.as_deref() == Some(session.as_str()))
                .map(|dispatch| dispatch.id)
                .collect::<Vec<_>>();
            let run = if matching.len() == 1 {
                db.dispatch_run_ref(matching[0])?
            } else {
                None
            };
            (session, run)
        }
        (None, None) => anyhow::bail!("agent result needs --row or --session"),
    };
    let client = match crate::cmd::session::connect(cfg).await {
        Ok(c) => c,
        Err(e) => {
            if json {
                crate::cmd::emit_json(&serde_json::json!({ "error": "no_daemon" }))?;
            }
            return Err(crate::cmd::Retryable(e).into());
        }
    };
    let (mut status, mut lookup_note) = match result_status(&client, &session).await {
        Ok(status) => (status, None),
        Err(error) => (
            ResultStatus::Unknown,
            Some(format!("daemon roster lookup failed: {error:#}")),
        ),
    };
    let dispatch_evidence = match tracked_run.as_ref() {
        Some(run) => {
            let (resolved, evidence) = dispatch_run_evidence(&db, run, &session, status)?;
            status = resolved;
            evidence
        }
        None => None,
    };
    let (tail, tail_note) = if status == ResultStatus::Unknown {
        (
            None,
            Some(
                lookup_note
                    .take()
                    .unwrap_or_else(|| format!("session {session} is not known to the daemon")),
            ),
        )
    } else {
        match first_output(&client, &session).await {
            Ok(raw) => (Some(output_tail(&raw)), None),
            Err(note) => (None, Some(note)),
        }
    };
    if json {
        let mut result = result_json(row, &session, status, tail.as_deref(), tail_note.as_deref());
        if let (Some(evidence), Some(object)) = (dispatch_evidence, result.as_object_mut()) {
            object.insert("dispatch_evidence".to_string(), evidence);
        }
        crate::cmd::emit_json(&result)?;
    } else {
        if let Some(tail) = tail.as_deref().filter(|t| !t.is_empty()) {
            outln!("{tail}");
        }
        if let Some(note) = &tail_note {
            outln!("[agent result: {}]", display_cell(note));
        }
        let code = status
            .exit_code()
            .map_or_else(String::new, |c| format!(" {c}"));
        outln!(
            "[agent result: session {} {}{code}]",
            display_cell(&session),
            status.label()
        );
    }
    Ok(result_exit_code(status))
}

/// Detach the observer. Best-effort: a closed channel means the stream already
/// ended, which is what detaching asks for.
async fn detach(control: &tokio::sync::mpsc::Sender<AttachControl>) {
    if control.send(AttachControl::Close).await.is_err() {
        tracing::debug!("agent run: attach stream already closed");
    }
}

/// How a `--wait` ended and what it saw.
struct Observation {
    status: WaitStatus,
    /// The bounded raw output.
    output: Vec<u8>,
    /// The last failure, when the daemon was lost or unreachable.
    cause: Option<String>,
}

impl Observation {
    fn new(status: WaitStatus, output: Vec<u8>) -> Self {
        Self {
            status,
            output,
            cause: None,
        }
    }
}

/// Timing of the reattach after a lost stream.
#[derive(Clone, Copy)]
struct ReattachPolicy {
    /// First retry delay; doubles up to `max`.
    first: Duration,
    max: Duration,
    /// How long the session must stay missing before the wait gives up on it.
    grace: Duration,
}

impl ReattachPolicy {
    const DEFAULT: Self = Self {
        first: Duration::from_millis(250),
        max: Duration::from_secs(5),
        grace: Duration::from_secs(10),
    };
}

/// What the daemon says about a session whose stream was lost.
enum SessionProbe {
    Exited(Observation),
    Live,
    /// No daemon listens, or the one that `answered` does not list the session.
    /// Neither says why: a listing hides sessions outside a device's policy and
    /// forgets old exits, and a socket path can vanish under a live daemon.
    Missing {
        cause: String,
        answered: bool,
    },
    /// Nothing can be concluded; worth another try.
    Unreachable(String),
    /// The daemon refused this caller; retrying cannot help.
    Refused(String),
}

/// The process whose death takes the sessions behind `client` with it. `None`
/// for a remote address, whose daemon cannot be proven dead from here.
async fn daemon_owner(client: &ControlClient) -> Option<ProcessIdentity> {
    match client.addr() {
        ControlAddr::Unix(path) => ProcessIdentity::of_unix_listener(path).await,
        _ => None,
    }
}

/// Whether `error` shows that nothing listens at the client's address. Only a
/// local socket can: a refused remote address may be a dropped tunnel.
fn shows_no_listener(client: &ControlClient, error: &anyhow::Error) -> bool {
    matches!(client.addr(), ControlAddr::Unix(_))
        && crate::daemon::client::proves_no_listener(error)
}

/// Ask the daemon about `session`, giving up at `until`. An exit code the
/// listing reports is kept even when the final screen cannot be read in time.
async fn probe_session(
    client: &ControlClient,
    session: &str,
    output: Vec<u8>,
    until: tokio::time::Instant,
) -> SessionProbe {
    let sessions = match tokio::time::timeout_at(until, client.sessions()).await {
        Ok(Ok(sessions)) => sessions,
        Ok(Err(error)) => {
            let cause = format!("{error:#}");
            let refused = error
                .downcast_ref::<thegn_svc::control::client::ControlRequestError>()
                .is_some_and(|e| matches!(e.status(), 401 | 403));
            return if refused {
                SessionProbe::Refused(cause)
            } else if shows_no_listener(client, &error) {
                SessionProbe::Missing {
                    cause,
                    answered: false,
                }
            } else {
                SessionProbe::Unreachable(cause)
            };
        }
        Err(_) => return SessionProbe::Unreachable("the session listing timed out".to_string()),
    };
    if let Some((status, output)) =
        recover_exited_session(client, &sessions, session, output, until).await
    {
        return SessionProbe::Exited(Observation::new(status, output));
    }
    if sessions.iter().any(|candidate| candidate.id == session) {
        SessionProbe::Live
    } else {
        SessionProbe::Missing {
            cause: "the daemon does not list the session".to_string(),
            answered: true,
        }
    }
}

/// How one attached stream ended.
enum StreamOutcome {
    Exited(Option<i32>),
    Timeout,
    Lost,
}

/// Observe `session` (an observer attach: never resizes, never types) until
/// it exits or `timeout` elapses, keeping the last `TAIL_BYTES` of output.
/// On timeout the observer detaches and the session keeps running.
///
/// A lost stream is reattached with bounded backoff until the same deadline.
/// Before each reattach the daemon's listing, which keeps tombstones, is asked
/// how the session is doing, so an exit during the gap is still reported.
///
/// `owner` is the process hosting the session (see `daemon_owner`). The daemon
/// counts as lost only when that process is gone and the session stayed missing
/// for the whole grace period; every other gap ends as `Unreachable`.
async fn observe_until_exit(
    client: &ControlClient,
    owner: Option<ProcessIdentity>,
    session: &str,
    timeout: Duration,
    progress: bool,
    policy: ReattachPolicy,
) -> Observation {
    let observed = tokio::time::Instant::now();
    let deadline = wait_deadline(observed, timeout);
    // An unrepresentable deadline still bounds each step, so elapsed time is
    // re-checked.
    let step_end = || deadline.unwrap_or_else(|| tokio::time::Instant::now() + PROGRESS_EVERY);
    let mut ring = TailRing::new(TAIL_BYTES);
    let client_id = format!("agent-run-{}", std::process::id());
    let mut backoff = policy.first;
    let mut warned = false;
    loop {
        let attached = tokio::time::Instant::now();
        let attach = client.attach(session, &client_id, 0, 0, true);
        match tokio::time::timeout_at(step_end(), attach).await {
            Ok(Ok(mut stream)) => {
                let outcome =
                    follow_stream(&mut stream, session, observed, timeout, progress, &mut ring)
                        .await;
                detach(&stream.control).await;
                match outcome {
                    StreamOutcome::Exited(code) => {
                        return Observation::new(WaitStatus::Exited(code), ring.bytes());
                    }
                    StreamOutcome::Timeout => {
                        return Observation::new(WaitStatus::Timeout, ring.bytes());
                    }
                    StreamOutcome::Lost => {}
                }
                // A stream that held resets the backoff; a flapping one does not.
                if attached.elapsed() >= policy.max {
                    backoff = policy.first;
                }
            }
            Ok(Err(error)) => {
                // Once: the session listing still tells how the run ends.
                if !std::mem::replace(&mut warned, true) {
                    msg::warn(&format!(
                        "agent run: could not attach to session {}: {}",
                        display_cell(session),
                        sanitize(&format!("{error:#}"))
                    ));
                }
            }
            Err(_) => {}
        }
        if progress && !wait_timed_out(observed.elapsed(), timeout) {
            msg::info(&format!(
                "agent run: no stream to session {}; reattaching",
                display_cell(session)
            ));
        }
        let mut missing_since: Option<tokio::time::Instant> = None;
        loop {
            // What to report if the deadline passes before the next answer.
            // Never `DaemonLost`: a sample inside the grace proves nothing.
            let mut pending = Observation::new(WaitStatus::Unreachable, Vec::new());
            let mut live = false;
            match probe_session(client, session, ring.bytes(), step_end()).await {
                SessionProbe::Exited(observation) => return observation,
                SessionProbe::Live => {
                    live = true;
                    pending.status = WaitStatus::Timeout;
                }
                SessionProbe::Missing { cause, answered } => {
                    pending.cause = Some(cause);
                    let now = tokio::time::Instant::now();
                    let since = *missing_since.get_or_insert(now);
                    if now.duration_since(since) >= policy.grace {
                        let lost = owner.is_some_and(ProcessIdentity::is_gone);
                        if lost {
                            pending.status = WaitStatus::DaemonLost;
                        }
                        // A daemon that keeps answering without the session has
                        // nothing more to tell; a missing listener may return.
                        if lost || answered {
                            pending.output = ring.bytes();
                            return pending;
                        }
                    }
                }
                SessionProbe::Unreachable(cause) => {
                    missing_since = None;
                    pending.cause = Some(cause);
                }
                SessionProbe::Refused(cause) => {
                    pending.cause = Some(cause);
                    pending.output = ring.bytes();
                    return pending;
                }
            }
            if !wait_timed_out(observed.elapsed(), timeout) {
                let wake = tokio::time::Instant::now() + backoff;
                tokio::time::sleep_until(deadline.map_or(wake, |d| d.min(wake))).await;
                backoff = (backoff * 2).min(policy.max);
            }
            if wait_timed_out(observed.elapsed(), timeout) {
                pending.output = ring.bytes();
                return pending;
            }
            if live {
                break;
            }
        }
    }
}

/// The exit code the daemon recorded on the tracked `row` for `session`. `None`
/// when there is none: a successor stamps a dead daemon's runs without a code.
/// Blocking (roster read).
fn recorded_exit_code(db: &Db, row: i64, session: &str) -> Result<Option<i32>> {
    Ok(db
        .get_dispatch(row)?
        .filter(|dispatch| dispatch.session_id.as_deref() == Some(session))
        .and_then(|dispatch| dispatch.exit_code)
        .and_then(|code| i32::try_from(code).ok()))
}

/// Read one attached stream until the session exits, the wait times out or
/// the stream is lost.
async fn follow_stream(
    stream: &mut thegn_svc::control::client::AttachStream,
    session: &str,
    observed: tokio::time::Instant,
    timeout: Duration,
    progress: bool,
    ring: &mut TailRing,
) -> StreamOutcome {
    use thegn_core::control_wire::EventFrame;
    let deadline = wait_deadline(observed, timeout);
    let mut next_note = tokio::time::Instant::now() + PROGRESS_EVERY;
    let mut first = true;
    loop {
        let wait_until = deadline.map_or(next_note, |deadline| deadline.min(next_note));
        match tokio::time::timeout_at(wait_until, stream.frames.recv()).await {
            Err(_) => {
                if wait_timed_out(observed.elapsed(), timeout) {
                    return StreamOutcome::Timeout;
                }
                if progress {
                    msg::info(&progress_line(session, observed.elapsed(), &ring.bytes()));
                }
                next_note += PROGRESS_EVERY;
            }
            Ok(None) => return StreamOutcome::Lost,
            Ok(Some(frame)) => match frame {
                EventFrame::PaneSnapshot { bytes, .. } | EventFrame::PaneDelta { bytes, .. } => {
                    // The attach snapshot carries the history, including
                    // output missed while detached: it replaces the ring
                    // instead of repeating what an earlier stream delivered.
                    if first && !bytes.is_empty() {
                        *ring = TailRing::new(TAIL_BYTES);
                    }
                    first = false;
                    ring.push(&bytes);
                }
                EventFrame::SessionExit { code, .. } => return StreamOutcome::Exited(code),
                _ => {}
            },
        }
    }
}

/// Recover a session that exited while no observer was attached. Tombstones
/// keep the final screen, so read its snapshot as well as the recorded status;
/// one that fails or has not arrived by `until` leaves `fallback_output`.
async fn recover_exited_session(
    client: &ControlClient,
    sessions: &[thegn_svc::control::SessionInfo],
    session: &str,
    fallback_output: Vec<u8>,
    until: tokio::time::Instant,
) -> Option<(WaitStatus, Vec<u8>)> {
    if !sessions
        .iter()
        .any(|candidate| candidate.id == session && candidate.exited_at_ms.is_some())
    {
        return None;
    }
    let output = match tokio::time::timeout_at(until, client.snapshot(session)).await {
        Ok(Ok((_, _, _, bytes))) => bytes,
        Ok(Err(error)) => {
            tracing::debug!(%error, session, "could not read exited agent session snapshot");
            fallback_output
        }
        Err(_) => {
            tracing::debug!(session, "exited agent session snapshot timed out");
            fallback_output
        }
    };
    exited_session_observation(sessions, session, output)
}

fn exited_session_observation(
    sessions: &[thegn_svc::control::SessionInfo],
    session: &str,
    output: Vec<u8>,
) -> Option<(WaitStatus, Vec<u8>)> {
    let exited = sessions
        .iter()
        .find(|candidate| candidate.id == session && candidate.exited_at_ms.is_some())?;
    Some((WaitStatus::Exited(exited.exit_code), output))
}

#[cfg(test)]
mod tests {
    use super::{
        CliCheck, DEFAULT_TIMEOUT_SECS, EnvChoice, PIPELINE_ENV, PROGRESS_EVERY,
        QuotaRetryLauncher, ReattachPolicy, ResultStatus, RetryCli, STOP_AFTER_EXIT_SCOPE,
        StopAfterExit, TAIL_BYTES, TAIL_LINES, TailRing, TrackedClose, WaitStatus,
        add_pane_refusal_json, add_wait_lost_json, agent_cli_preflight_with, agent_program,
        claim_stop_after_exit, cli_check_argv, cli_check_outcome, cli_missing_warning,
        close_lost_row, close_result, close_tracked_row, credential_refusal,
        credential_refusal_blocking, dispatch_run_evidence, effective_agent_program,
        emit_wait_failure, env_choice, exit_hint, exited_session_observation, fallback_json,
        local_fallback_env, model_credentials_required, observe_until_exit, other_live_sessions,
        output_tail, pane_refused_outcome, pin_env_for_run, process_exit_code, progress_line,
        project_wait_result_warning, provider_sandbox_summary, pull_completed_for_stop,
        pull_result, quota_retry_gate, record_stop_after_exit, recorded_exit_code,
        refusal_evidence, remembered_consent, reserve_quota_retry, retry_cli_gate,
        retry_cli_preflight_with, row_result_target, run_harness, sandbox_launch_warning,
        settle_quota_retry, should_record_stop_after_exit, should_stop_after_run,
        ssh_cli_preflight_error, start_quota_retry, status_from_sessions, stop_after_run,
        stop_intent_key, stop_result, strip_ansi, tail_lines, tracked_exit_status, wait_deadline,
        wait_failure_json, wait_lost_message,
    };
    use crate::platform::ProcessIdentity;
    use std::time::Duration;
    use thegn_core::config::Config;
    use thegn_core::config::EnvProviderKind;
    use thegn_core::config::{EnvProviderConfig, ModelCredentials};
    use thegn_core::db::Db;
    use thegn_core::issue::AgentDispatchStatus;
    use thegn_core::store::WorkspaceStore;
    use thegn_core::testenv::IsolatedState;
    use thegn_svc::control::client::{ControlAddr, ControlClient};

    #[test]
    fn agent_run_unset_sprites_credentials_refuse_with_typed_json_error() {
        let provider = EnvProviderConfig {
            api_version: None,
            provider: "sprites".into(),
            ..EnvProviderConfig::default()
        };
        let error = model_credentials_required("remote", "claude", &provider, None)
            .expect("unset Sprites credentials must refuse headless Claude runs");
        let json = error.json();
        assert_eq!(json["error"], "model_credentials_required");
        assert!(
            json["message"]
                .as_str()
                .expect("typed refusal message")
                .contains("model_credentials = \"upload\"")
        );
        assert!(
            json["message"]
                .as_str()
                .expect("typed refusal message")
                .contains("login_homes.claude")
        );
        assert!(
            json["message"]
                .as_str()
                .expect("typed refusal message")
                .contains("security:")
        );
    }

    #[test]
    fn provider_sandbox_summary_uses_the_opened_session_policy() {
        let initial = thegn_svc::control::SessionInfo {
            provider_sandbox: Some(
                "provider VM boundary owns command isolation; Codex command sandbox disabled"
                    .into(),
            ),
            ..Default::default()
        };
        assert!(provider_sandbox_summary(&initial).is_some());

        // Daemon-side launch-time fallback returns a session with the local
        // configured sandbox, so it carries no provider takeover summary.
        let fallback = thegn_svc::control::SessionInfo::default();
        assert!(provider_sandbox_summary(&fallback).is_none());

        // A quota retry on a Claude backend reports the retry session's actual
        // policy, even when the first Codex session used the provider boundary.
        let retry = thegn_svc::control::SessionInfo::default();
        assert!(provider_sandbox_summary(&retry).is_none());
    }

    #[test]
    fn agent_run_credentials_refusal_preserves_explicit_and_other_choices() {
        let mut provider = EnvProviderConfig {
            api_version: None,
            provider: "sprites".into(),
            ..EnvProviderConfig::default()
        };
        provider.model_credentials = ModelCredentials::None;
        provider.mark_model_credentials_explicit();
        assert!(model_credentials_required("remote", "claude", &provider, None).is_none());
        provider.model_credentials = ModelCredentials::Upload;
        assert!(model_credentials_required("remote", "claude", &provider, None).is_none());
        provider.provider = "ssh".into();
        provider.model_credentials = ModelCredentials::None;
        assert!(model_credentials_required("remote", "claude", &provider, None).is_none());
        provider.provider = "sprites".into();
        provider.model_credentials_explicit = false;
        assert!(model_credentials_required("remote", "pi", &provider, None).is_some());
    }

    // THE-4639: provider kind x harness x mode x consent. `Some(upload)` is a
    // refusal, carrying whether the message may suggest `upload`.
    #[test]
    fn logged_out_refusal_table() {
        use thegn_core::model_credential_consent::Consent;
        const FORWARD: Option<Consent> = Some(Consent::Forward);
        const NEVER: Option<Consent> = Some(Consent::Never);
        // The mode column: `None` is an omitted key, the others are explicit.
        const UPLOAD: Option<ModelCredentials> = Some(ModelCredentials::Upload);
        const NONE: Option<ModelCredentials> = Some(ModelCredentials::None);
        for (kind, harness, mode, consent, want) in [
            ("vercel", "claude", None, None, Some(true)),
            ("vercel", "claude-code", None, None, Some(true)),
            ("vercel", "codex", None, None, Some(true)),
            ("vercel", "pi", None, None, Some(false)),
            // Vercel never reads the remembered answer, so it lifts nothing.
            ("vercel", "claude", None, FORWARD, Some(true)),
            ("vercel", "claude", NONE, None, None),
            ("vercel", "pi", NONE, None, None),
            ("vercel", "claude", UPLOAD, None, None),
            ("vercel", "codex", UPLOAD, None, None),
            // The Vercel upload carries only claude and codex logins.
            ("vercel", "pi", UPLOAD, None, Some(false)),
            ("sprites", "claude", None, None, Some(true)),
            ("sprites", "pi", None, None, Some(true)),
            ("sprites", "aider", None, None, Some(true)),
            ("sprites", "pi", None, NEVER, Some(true)),
            ("sprites", "pi", None, FORWARD, None),
            ("sprites", "pi", NONE, None, None),
            ("sprites", "pi", UPLOAD, None, None),
            // An omitted key forwards logins on every other provider.
            ("fly", "claude", None, None, None),
            ("fly", "claude", NONE, None, None),
            ("machine0", "pi", None, None, None),
            ("custom", "codex", None, None, None),
            // A harness thegn does not know is not known to need a login.
            ("vercel", "my-script", None, None, None),
        ] {
            let mut provider = EnvProviderConfig {
                provider: kind.into(),
                ..EnvProviderConfig::default()
            };
            if let Some(mode) = mode {
                provider.model_credentials = mode;
                provider.mark_model_credentials_explicit();
            }
            let refusal = model_credentials_required("remote", harness, &provider, consent);
            assert_eq!(
                refusal.as_ref().map(|refusal| refusal.upload_supported),
                want,
                "{kind} {harness} {mode:?} {consent:?}"
            );
            let Some(refusal) = refusal else { continue };
            let message = refusal.to_string();
            assert_eq!(
                message.contains("Set model_credentials = \"upload\""),
                refusal.upload_supported,
                "{message}"
            );
            assert_eq!(
                message.contains("login_homes"),
                matches!(refusal.agent.as_str(), "claude" | "codex"),
                "{message}"
            );
        }
    }

    // THE-4639: a model key from an active bundle reaches the sandbox, so it
    // lifts the refusal, but only for a harness that can use that key.
    #[test]
    fn active_bundle_key_lifts_the_vercel_refusal() {
        use thegn_core::bundle::{Bind, set_active};
        let state = IsolatedState::new();
        let (wt, _root) = worktree_fixture(&state);
        let cfg: Config = toml::from_str(concat!(
            "[env.vc]\nplacement = \"provider\"\n[env.vc.provider]\nprovider = \"vercel\"\n\n",
            "[bundle.literal.env]\nANTHROPIC_API_KEY = \"synthetic-key\"\n\n",
            "[bundle.resolved.env]\nOPENAI_API_KEY = \"vault:model/key\"\n\n",
            "[secrets.resolvers]\nvault = \"exit 3\"\n",
        ))
        .expect("config parses");
        let db = Db::open().expect("db");
        db.set_worktree_env(&wt, "vc").expect("bind env");
        let refused = |harness: &str| {
            credential_refusal_blocking(&cfg, &wt, harness)
                .expect("check")
                .is_some()
        };
        assert!(refused("claude"), "no key route: refused");
        set_active(&db, Bind::Worktree, &wt, None, "literal").expect("bind bundle");
        assert!(!refused("claude"));
        assert!(!refused("pi"), "pi can use any provider key");
        assert!(refused("codex"), "an Anthropic key does not log codex in");
        set_active(&db, Bind::Worktree, &wt, None, "resolved").expect("bind bundle");
        assert!(!refused("codex"), "a resolver-backed key counts unresolved");
        assert!(refused("claude"));
    }

    #[test]
    fn duplicate_track_error_maps_to_one_refusal_json_document() {
        let state = IsolatedState::new();
        let worktree_path = state.root().join("tracked-repo");
        std::fs::create_dir_all(&worktree_path).expect("create tracked repo");
        assert!(thegn_core::util::git_ok(&worktree_path, &["init", "-q"]));
        let worktree = worktree_path.to_string_lossy().into_owned();
        let db = Db::open_memory().expect("test database");
        crate::cmd::session_track::insert_and_start(
            &db,
            "linear:THE-3069",
            &worktree,
            "worker",
            "active-session",
        )
        .expect("insert existing active row");

        let error =
            crate::cmd::session_track::refuse_duplicate_track(&db, "linear:THE-3069", &worktree)
                .expect_err("duplicate is rejected by admission");
        let error = error
            .context("tracked session opened but dispatch tracking failed; session was killed");
        let refusal = super::tracked_run_refusal_json(&error).expect("typed refusal maps to JSON");
        let document = super::super::serialize_terminal_json(&refusal).expect("serialize JSON");
        let parsed: serde_json::Value = serde_json::from_str(&document).expect("one JSON document");
        assert_eq!(parsed["status"], "refused");
        assert_eq!(parsed["refused"]["reason"], "active_dispatch");
        assert_eq!(document.lines().count(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn agent_run_command_reports_active_dispatch_refusal_from_open_admission() {
        use thegn_core::config::DaemonConfig;

        let state = IsolatedState::new();
        let worktree_path = state.root().join("command-tracked-repo");
        std::fs::create_dir_all(&worktree_path).expect("create tracked repo");
        assert!(thegn_core::util::git_ok(&worktree_path, &["init", "-q"]));
        let worktree = worktree_path.to_string_lossy().into_owned();
        let socket = state.root().join("agent-run-control.sock");
        let app = axum::Router::new()
            .route(
                "/health",
                axum::routing::get(|| async { axum::Json(serde_json::json!({"ok": true})) }),
            )
            .route(
                "/daemon/scope",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"scope": crate::daemon::scope_key()}))
                }),
            );
        let listener = thegn_svc::ipc::IpcListener::Unix(
            tokio::net::UnixListener::bind(&socket).expect("bind fake control daemon"),
        );
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<thegn_svc::ipc::IpcConnectInfo>(),
            )
            .await
            .expect("serve fake control daemon");
        });
        let cfg = Config {
            daemon: DaemonConfig {
                socket: socket.to_string_lossy().into_owned(),
                ..DaemonConfig::default()
            },
            ..Config::default()
        };
        let db = Db::open().expect("isolated state database");
        crate::cmd::session_track::insert_and_start(
            &db,
            "linear:THE-3069",
            &worktree,
            "worker",
            "already-active-session",
        )
        .expect("insert active tracked row");

        let error = super::run_async(
            &cfg,
            super::RunArgs {
                agent: "worker".into(),
                backend: None,
                worktree,
                env: None,
                brief_file: None,
                prompt: Some("task".into()),
                vars: Vec::new(),
                track: Some("linear:THE-3069".into()),
                supersede: false,
                wait: false,
                pull: false,
                keep_running: false,
                timeout_secs: 30,
                json: true,
            },
        )
        .await
        .expect_err("agent run refuses an active dispatch");
        assert!(
            error
                .downcast_ref::<crate::cmd::session_track::ActiveDispatchDuplicate>()
                .is_some()
        );
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    fn remote_run_args(worktree: &str) -> super::RunArgs {
        super::RunArgs {
            agent: "worker".into(),
            backend: None,
            worktree: worktree.into(),
            env: None,
            brief_file: None,
            prompt: Some("task".into()),
            vars: Vec::new(),
            track: None,
            supersede: false,
            wait: false,
            pull: false,
            keep_running: false,
            timeout_secs: 30,
            json: true,
        }
    }

    /// Two state dirs that each hold dispatch row 1 for a different issue: a
    /// tracked run against the remote daemon is refused before it connects, and
    /// neither row changes.
    #[tokio::test]
    async fn remote_tracked_run_is_refused_and_both_row_ones_are_unchanged() {
        use thegn_core::store::NotificationStore;
        let state = IsolatedState::with_env(&[
            ("THEGN_CONTROL_ADDR", "127.0.0.1:1"),
            ("THEGN_CONTROL_TOKEN", "test-token"),
        ]);
        let worktree_path = state.root().join("remote-tracked-repo");
        std::fs::create_dir_all(&worktree_path).expect("create repo");
        assert!(thegn_core::util::git_ok(&worktree_path, &["init", "-q"]));
        let worktree = worktree_path.to_string_lossy().into_owned();
        let client_db = Db::open().expect("client database");
        let server_db =
            Db::open_at(&state.root().join("server").join("thegn.db")).expect("server database");
        for (db, issue) in [(&client_db, "linear:THE-1"), (&server_db, "linear:THE-2")] {
            let row =
                crate::cmd::session_track::reserve_track(db, issue, &worktree, "worker", false)
                    .expect("reserve row");
            assert_eq!(row.id, 1);
        }
        let client_before = client_db.list_dispatches().expect("client rows");
        let server_before = server_db.list_dispatches().expect("server rows");

        let mut args = remote_run_args(&worktree);
        args.track = Some("linear:THE-3".into());
        let error = super::run_async(&Config::default(), args)
            .await
            .expect_err("a remote tracked run is refused");
        assert!(
            error.to_string().starts_with("--track cannot be used"),
            "{error:#}"
        );
        assert_eq!(
            super::remote_refusal_json(&error)["refused"]["reason"],
            "remote_daemon"
        );
        assert_eq!(
            client_db.list_dispatches().expect("client rows"),
            client_before
        );
        assert_eq!(
            server_db.list_dispatches().expect("server rows"),
            server_before
        );

        let mut args = remote_run_args(&worktree);
        args.env = Some("host".into());
        args.wait = true;
        args.pull = true;
        let error = super::run_async(&cfg_with_envs(), args)
            .await
            .expect_err("remote --env and --pull are refused");
        assert!(
            error
                .to_string()
                .starts_with("--env, --pull cannot be used"),
            "{error:#}"
        );
        assert_eq!(client_db.worktree_env(&worktree).expect("read env"), None);
    }

    /// A plain remote run opens the session, carries no dispatch row id, and
    /// leaves this host's env selection alone.
    #[tokio::test]
    async fn plain_remote_run_sends_no_dispatch_row_and_pins_no_env() {
        use thegn_core::store::NotificationStore;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake remote daemon");
        let addr = listener.local_addr().expect("address").to_string();
        let (opened, mut specs) = tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
        let session = || {
            serde_json::to_value(thegn_svc::control::SessionInfo {
                id: "remote-session".into(),
                ..Default::default()
            })
            .expect("session json")
        };
        let app = axum::Router::new()
            .route(
                "/health",
                axum::routing::get(|| async { axum::Json(serde_json::json!({"ok": true})) }),
            )
            .route(
                "/v1/sessions",
                axum::routing::get(move || async move {
                    axum::Json(serde_json::json!({"sessions": [session()]}))
                })
                .post(
                    move |axum::Json(spec): axum::Json<serde_json::Value>| async move {
                        opened.send(spec).expect("record the open");
                        axum::Json(session())
                    },
                ),
            );
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve fake remote daemon");
        });
        let state = IsolatedState::with_env(&[
            ("THEGN_CONTROL_ADDR", addr.as_str()),
            ("THEGN_CONTROL_TOKEN", "test-token"),
        ]);
        let (wt, _root) = worktree_fixture(&state);

        // `[env.pipeline]` is defined, so a local run would pin it.
        let code = super::run_async(&cfg_with_envs(), remote_run_args(&wt))
            .await
            .expect("a plain remote run opens");
        assert_eq!(code, crate::cmd::EXIT_OK);
        let spec = specs.try_recv().expect("one open request");
        assert_eq!(spec["env"], serde_json::json!([]));
        let db = Db::open().expect("client database");
        assert_eq!(db.worktree_env(&wt).expect("read env"), None);
        assert!(db.list_dispatches().expect("rows").is_empty());
        server.abort();
    }

    #[test]
    fn env_choice_table() {
        let pin = |n: &str| EnvChoice::Pin(n.to_string());
        // (explicit, has_selection, pipeline_defined) -> choice
        let cases = [
            (Some("host"), false, false, pin("host")),
            (Some("host"), false, true, pin("host")),
            (Some("host"), true, false, pin("host")),
            (Some("host"), true, true, pin("host")),
            (None, true, true, EnvChoice::Keep),
            (None, true, false, EnvChoice::Keep),
            (None, false, true, pin(PIPELINE_ENV)),
            (None, false, false, EnvChoice::KeepNoPipeline),
        ];
        for (explicit, has_selection, pipeline_defined, want) in cases {
            assert_eq!(
                env_choice(explicit, has_selection, pipeline_defined),
                want,
                "{explicit:?} {has_selection} {pipeline_defined}"
            );
        }
        assert_eq!(PIPELINE_ENV, "pipeline");
    }

    #[test]
    fn local_fallback_requires_remote_opt_in_and_selects_local_env() {
        let cfg: Config = toml::from_str(
            "[env.remote]\nplacement = \"ssh\"\nagent_failover = \"local\"\n\
             [env.local]\nplacement = \"local\"\n[env.default]\nplacement = \"local\"\n",
        )
        .expect("config parses");
        assert_eq!(
            local_fallback_env(&cfg, "remote").as_deref(),
            Some("default")
        );
        assert_eq!(local_fallback_env(&cfg, "local"), None);
        let remote_default: Config = toml::from_str(
            "[env.remote]\nplacement = \"ssh\"\nagent_failover = \"local\"\n\
                             [env.default]\nplacement = \"provider\"\n",
        )
        .expect("config parses");
        assert_eq!(local_fallback_env(&remote_default, "remote"), None);
        let no_opt_in: Config = toml::from_str(
            "[env.remote]\nplacement = \"ssh\"\n[env.local]\nplacement = \"local\"\n",
        )
        .expect("config parses");
        assert_eq!(no_opt_in.env["remote"].agent_failover, None);
        assert_eq!(local_fallback_env(&no_opt_in, "remote"), None);
        assert_eq!(fallback_json(None), serde_json::Value::Null);
        assert_eq!(
            fallback_json(Some(&(
                "remote".into(),
                "local".into(),
                "unreachable".into()
            ))),
            serde_json::json!({
                "from": "remote",
                "to": "local",
                "reason": "unreachable",
            })
        );
    }

    // THE-3396: a remembered per-project "forward" answer uploads the
    // credentials, so it must lift the refusal; "never" (or no answer) keeps it.
    #[test]
    fn agent_run_remembered_forward_lifts_sprites_refusal() {
        use thegn_core::model_credential_consent::Consent;
        let provider = EnvProviderConfig {
            api_version: None,
            provider: "sprites".into(),
            ..EnvProviderConfig::default()
        };
        assert!(
            model_credentials_required("remote", "claude", &provider, Some(Consent::Forward))
                .is_none()
        );
        assert!(
            model_credentials_required("remote", "claude", &provider, Some(Consent::Never))
                .is_some()
        );
        assert!(model_credentials_required("remote", "claude", &provider, None).is_some());
    }

    fn sprites_cfg() -> Config {
        toml::from_str(concat!(
            "[env.spr]\nplacement = \"provider\"\n[env.spr.provider]\nprovider = \"sprites\"\n\n",
            "[[agents]]\nname = \"coder\"\ncommand = \"pi\"\n\n",
            "[[agents.backends]]\nname = \"pi-main\"\nharness = \"pi\"\n\n",
            "[[agents.backends]]\nname = \"claude-main\"\nharness = \"claude\"\n",
        ))
        .expect("config parses")
    }

    // THE-3396: `agent run` read only config, so a project that answered
    // "forward and remember" in the TUI was still refused. The stored answer
    // for the worktree's project must lift the refusal end to end.
    #[test]
    fn agent_run_credential_refusal_consults_registered_project_consent() {
        use thegn_core::model_credential_consent::{self as consent, Consent};
        let state = IsolatedState::new();
        let (wt, root) = worktree_fixture(&state);
        let cfg = sprites_cfg();
        let db = Db::open().expect("db");
        let root_s = root.to_string_lossy().into_owned();
        db.put_worktree("wt", &root_s, &wt, "branch", None, None)
            .expect("register worktree under project root");
        db.set_worktree_env(&wt, "spr").expect("bind env");
        let refusal = credential_refusal_blocking(&cfg, &wt, "claude").expect("check");
        assert_eq!(
            refusal.map(|e| e.env),
            Some("spr".to_string()),
            "unset Sprites credentials with no answer refuse"
        );
        consent::remember(&db, &root_s, "sprites", Consent::Never).expect("remember");
        assert!(
            credential_refusal_blocking(&cfg, &wt, "claude")
                .expect("check")
                .is_some(),
            "a remembered never keeps the refusal"
        );
        consent::remember(&db, &root_s, "sprites", Consent::Forward).expect("remember");
        assert_eq!(
            remembered_consent(&db, &wt, "sprites"),
            Some(Consent::Forward)
        );
        assert!(
            credential_refusal_blocking(&cfg, &wt, "claude")
                .expect("check")
                .is_none(),
            "a remembered forward lifts the refusal"
        );
        let other_wt = state.root().join("other-wt");
        std::fs::create_dir_all(&other_wt).expect("other project directory");
        let other_wt = other_wt.to_string_lossy().into_owned();
        db.set_worktree_env(&other_wt, "spr")
            .expect("bind other project");
        assert!(
            credential_refusal_blocking(&cfg, &other_wt, "claude")
                .expect("check other project")
                .is_some(),
            "consent for one project does not lift another project's refusal"
        );
    }

    // THE-3396: the quota retry opened its new backend without the Sprites
    // refusal. The check keys on the backend's harness.
    #[tokio::test]
    async fn agent_run_retry_gate_refuses_next_harness_and_skips_check_errors() {
        let state = IsolatedState::new();
        let (wt, _root) = worktree_fixture(&state);
        let cfg = sprites_cfg();
        let db = Db::open().expect("db");
        db.set_worktree_env(&wt, "spr").expect("bind env");
        assert_eq!(run_harness(&cfg, "coder", Some("pi-main")), "pi");
        assert_eq!(run_harness(&cfg, "coder", Some("claude-main")), "claude");
        // No backend: the agent's own command decides the harness.
        assert_eq!(run_harness(&cfg, "coder", None), "pi");
        let alias_cfg: Config = toml::from_str(
            "[[agents]]\nname = \"reviewer\"\ncommand = \"claude\"\nharness = \"claude\"\n",
        )
        .expect("alias config parses");
        assert_eq!(run_harness(&alias_cfg, "reviewer", None), "claude");
        let initial = run_harness(&cfg, "coder", Some("pi-main"));
        assert!(
            credential_refusal_blocking(&cfg, &wt, &initial)
                .expect("check")
                .is_some_and(|refusal| refusal.agent == "pi"),
            "pi needs a login too"
        );
        let retry = run_harness(&cfg, "coder", Some("claude-main"));
        let initial_status = WaitStatus::Exited(Some(17));
        let retry = quota_retry_gate(
            "pi-main",
            "claude-main".into(),
            "pi",
            WaitStatus::Exited(Some(17)),
            "provider error: insufficient_quota",
            false,
            credential_refusal(&cfg, &wt, retry),
        )
        .await;
        assert!(
            retry.is_none(),
            "a refusal must stop before opening the next session"
        );
        assert_eq!(initial_status, WaitStatus::Exited(Some(17)));

        let failed_retry = quota_retry_gate(
            "pi-main",
            "claude-main".into(),
            "pi",
            WaitStatus::Exited(Some(17)),
            "provider error: insufficient_quota",
            false,
            async { Err(anyhow::anyhow!("effective environment unavailable")) },
        )
        .await;
        assert!(
            failed_retry.is_none(),
            "a check error skips retry instead of escaping"
        );
        assert_eq!(initial_status, WaitStatus::Exited(Some(17)));
    }

    fn cfg_with_envs() -> Config {
        toml::from_str(
            "[env.pipeline]\nplacement = \"local\"\n\n[env.host]\nplacement = \"local\"\n",
        )
        .expect("config parses")
    }

    /// A worktree dir (no repo overlay) and its repo root, both real paths.
    fn worktree_fixture(state: &IsolatedState) -> (String, std::path::PathBuf) {
        let root = state.root().join("repo");
        let wt = state.root().join("wt");
        std::fs::create_dir_all(&root).expect("repo dir");
        std::fs::create_dir_all(&wt).expect("wt dir");
        (wt.to_string_lossy().into_owned(), root)
    }

    #[test]
    fn pin_env_pins_an_unbound_worktree_to_pipeline() {
        let state = IsolatedState::new();
        let (wt, root) = worktree_fixture(&state);
        let db = Db::open_memory().expect("db");
        let pinned = pin_env_for_run(&cfg_with_envs(), &db, &wt, &root, None).expect("pin");
        assert_eq!(pinned.as_deref(), Some("pipeline"));
        assert_eq!(
            db.worktree_env(&wt).expect("read").as_deref(),
            Some("pipeline")
        );
    }

    #[test]
    fn pin_env_explicit_env_wins_over_an_existing_selection() {
        let state = IsolatedState::new();
        let (wt, root) = worktree_fixture(&state);
        let db = Db::open_memory().expect("db");
        db.set_worktree_env(&wt, "pipeline").expect("bind");
        let pinned = pin_env_for_run(&cfg_with_envs(), &db, &wt, &root, Some("host")).expect("pin");
        assert_eq!(pinned.as_deref(), Some("host"));
        assert_eq!(db.worktree_env(&wt).expect("read").as_deref(), Some("host"));
    }

    #[test]
    fn agent_run_resolves_stable_host_pinned_ssh_target_after_env_pin() {
        use thegn_core::channel::Channel;
        use thegn_core::placement::Placement;

        let state = IsolatedState::new();
        let (wt, root) = worktree_fixture(&state);
        let db = Db::open_memory().expect("db");
        let mut cfg: Config = toml::from_str(
            "[env.box]\nplacement = \"ssh\"\nhost = \"builder\"\n\n[host.builder]\nreach = \"ssh\"\n\n[host.builder.ssh]\nhost = \"build@builder.invalid\"\ntransport = \"ssh\"\n",
        )
        .expect("config parses");
        cfg.clamp_to_channel(Channel::Stable);

        let pinned = pin_env_for_run(&cfg, &db, &wt, &root, Some("box"))
            .expect("agent run pins selected env");
        assert_eq!(pinned.as_deref(), Some("box"));
        let selection = db
            .effective_env_selection(&wt, &root.to_string_lossy())
            .expect("read env selection written by agent run");
        let resolved = cfg.resolve_env(
            &root,
            &thegn_core::remote::GitLoc::Local(root.clone()),
            std::path::Path::new(&wt),
            &selection,
        );
        assert!(
            matches!(resolved.placement, Placement::Ssh(ref ssh) if ssh.host == "build@builder.invalid")
        );
    }

    #[test]
    fn pin_env_leaves_a_bound_worktree_untouched() {
        let state = IsolatedState::new();
        let (wt, root) = worktree_fixture(&state);
        let db = Db::open_memory().expect("db");
        db.set_worktree_env(&wt, "host").expect("bind");
        assert_eq!(
            pin_env_for_run(&cfg_with_envs(), &db, &wt, &root, None).expect("keep"),
            None
        );
        assert_eq!(db.worktree_env(&wt).expect("read").as_deref(), Some("host"));
        // A workspace-level selection binds it too.
        let wt2_path = state.root().join("wt2");
        std::fs::create_dir_all(&wt2_path).expect("wt2 dir");
        let wt2 = wt2_path.to_string_lossy().into_owned();
        db.put_workspace(&root.to_string_lossy(), "repo", "repo")
            .expect("workspace");
        db.set_workspace_env(&root.to_string_lossy(), "host")
            .expect("bind workspace");
        assert_eq!(
            pin_env_for_run(&cfg_with_envs(), &db, &wt2, &root, None).expect("keep"),
            None
        );
        assert_eq!(db.worktree_env(&wt2).expect("read"), None);
    }

    #[test]
    fn pin_env_without_a_pipeline_env_keeps_the_default() {
        let state = IsolatedState::new();
        let (wt, root) = worktree_fixture(&state);
        let db = Db::open_memory().expect("db");
        assert_eq!(
            pin_env_for_run(&Config::default(), &db, &wt, &root, None).expect("keep"),
            None
        );
        assert_eq!(db.worktree_env(&wt).expect("read"), None);
    }

    #[test]
    fn pin_env_refuses_an_empty_name_and_a_stale_provider_location() {
        let state = IsolatedState::new();
        let (wt, root) = worktree_fixture(&state);
        let db = Db::open_memory().expect("db");
        assert!(pin_env_for_run(&cfg_with_envs(), &db, &wt, &root, Some("  ")).is_err());
        db.put_worktree("tab", &root.to_string_lossy(), &wt, "feat", None, None)
            .expect("row");
        db.set_worktree_location(
            &wt,
            r#"{"control_prefix":["sprite","exec"],"path":"/workspace"}"#,
        )
        .expect("location");
        let err =
            pin_env_for_run(&cfg_with_envs(), &db, &wt, &root, Some("host")).expect_err("refused");
        assert!(format!("{err:#}").contains("thegn env set"), "{err:#}");
        assert_eq!(db.worktree_env(&wt).expect("read"), None, "no pin written");
        assert_eq!(
            pin_env_for_run(&cfg_with_envs(), &db, &wt, &root, None).expect("keep"),
            None
        );
        assert_eq!(
            db.worktree_env(&wt).expect("read"),
            None,
            "implicit pin skips a provider-bound worktree"
        );
    }

    #[test]
    fn pin_env_rejects_raw_unsafe_selection_even_if_configured() {
        let state = IsolatedState::new();
        let (wt, root) = worktree_fixture(&state);
        let db = Db::open_memory().expect("db");
        let mut cfg = Config::default();
        cfg.env.insert("../build".into(), Default::default());
        cfg.env.insert("-evil".into(), Default::default());
        let error = pin_env_for_run(&cfg, &db, &wt, &root, Some("../build"))
            .expect_err("unsafe configured selection");
        assert!(error.to_string().contains("execution env name"));
        let error = pin_env_for_run(&cfg, &db, &wt, &root, Some(" -evil"))
            .expect_err("trimmed option-like configured selection");
        assert!(error.to_string().contains("execution env name"));
        assert_eq!(db.worktree_env(&wt).expect("read selection"), None);
    }

    #[test]
    fn strip_ansi_table() {
        let cases: &[(&[u8], &str)] = &[
            (b"plain text\n", "plain text\n"),
            (b"\x1b[1;31mred\x1b[0m done", "red done"),
            (b"\x1b[?1049h\x1b[2J\x1b[Hscreen", "screen"),
            (b"\x1b]0;window title\x07after", "after"),
            (b"\x1b]8;;https://x.example\x1b\\link\x1b]8;;\x1b\\", "link"),
            (b"\x1bPdcs payload\x1b\\ok", "ok"),
            (b"\x1b(Bcharset", "charset"),
            (b"\x1b7saved\x1b8", "saved"),
            (b"line one\r\nline two\r\n", "line one\nline two\n"),
            (b"progress 10%\rprogress 100%\n", "progress 100%\n"),
            (b"spin\r\x1b[Kdone\n", "done\n"),
            (b"bell\x07 back\x08space", "bell backspace"),
            (b"tab\tkept", "tab\tkept"),
            (
                "caf\u{e9} \u{2014} \u{1f600}\n".as_bytes(),
                "caf\u{e9} \u{2014} \u{1f600}\n",
            ),
            (
                "\x1b[32m\u{65e5}\u{672c}\x1b[0m".as_bytes(),
                "\u{65e5}\u{672c}",
            ),
            ("bidi\u{202e}x".as_bytes(), "bidix"),
            ("c1\u{9b}31m".as_bytes(), "c131m"),
            (b"trailing cr\r", "trailing cr"),
        ];
        for (input, want) in cases {
            assert_eq!(&strip_ansi(input), want, "input {input:?}");
        }
    }

    #[test]
    fn strip_ansi_invalid_utf8_is_replaced_not_dropped() {
        assert_eq!(strip_ansi(b"a\xffb"), "a\u{fffd}b");
    }

    #[test]
    fn failed_codex_bwrap_command_warns_in_human_and_json_without_changing_exit() {
        const DIAGNOSTIC: &str =
            "bwrap: Unexpected capabilities but not setuid, old file caps config?";
        let failed_command = serde_json::json!({
            "type": "item.completed",
            "item": {
                "type": "command_execution",
                "aggregated_output": DIAGNOSTIC,
                "exit_code": 1,
                "status": "failed",
            },
        })
        .to_string()
        .into_bytes();
        let observation = (WaitStatus::Exited(Some(0)), failed_command);
        let mut json = serde_json::json!({
            "status": observation.0.label(),
            "exit_code": observation.0.exit_code(),
        });
        let (human, process_code) =
            project_wait_result_warning(observation.0, "codex", &observation.1, &mut json);
        let warning = json["sandbox_warning"]
            .as_str()
            .expect("failed Codex command with the recorded diagnostic warns");
        assert!(warning.contains("bubblewrap"));
        assert!(warning.contains("even if the harness exited 0"));
        let human = human.expect("human wait result includes the warning");
        assert!(human.contains("warning:"));
        assert!(human.contains(warning));
        assert_eq!(
            json["exit_code"],
            serde_json::json!(observation.0.exit_code())
        );
        assert_eq!(process_code, process_exit_code(observation.0));
        assert_eq!(process_code, 0);

        let successful_command = serde_json::json!({
            "type": "item.completed",
            "item": {
                "type": "command_execution",
                "aggregated_output": DIAGNOSTIC,
                "exit_code": 0,
                "status": "completed",
            },
        })
        .to_string();
        let generic_bwrap = serde_json::json!({
            "type": "item.completed",
            "item": {
                "type": "command_execution",
                "aggregated_output": "bwrap failed",
                "exit_code": 1,
                "status": "failed",
            },
        })
        .to_string();
        let quoted_prose = serde_json::json!({
            "type": "item.completed",
            "item": {
                "type": "agent_message",
                "text": format!("The error was: {DIAGNOSTIC}"),
            },
        })
        .to_string();
        let unrelated_failure = serde_json::json!({
            "type": "item.completed",
            "item": {
                "type": "command_execution",
                "aggregated_output": "permission denied",
                "exit_code": 1,
                "status": "failed",
            },
        })
        .to_string();
        for (harness, output) in [
            ("codex", successful_command.as_str()),
            ("codex", generic_bwrap.as_str()),
            ("codex", quoted_prose.as_str()),
            ("codex", unrelated_failure.as_str()),
            (
                "claude",
                std::str::from_utf8(&observation.1).expect("utf-8 fixture"),
            ),
        ] {
            assert_eq!(sandbox_launch_warning(harness, output), None);
        }
    }

    #[test]
    fn tail_ring_is_bounded_and_keeps_the_newest_bytes() {
        let mut ring = TailRing::new(8);
        ring.push(b"abc");
        ring.push(b"defgh");
        assert_eq!(ring.bytes(), b"abcdefgh");
        ring.push(b"ij");
        assert_eq!(ring.len(), 8);
        assert_eq!(ring.bytes(), b"cdefghij");
        ring.push(b"0123456789");
        assert_eq!(ring.bytes(), b"23456789");
        let mut big = TailRing::new(TAIL_BYTES);
        for _ in 0..40 {
            big.push(&[b'x'; 10_000]);
        }
        assert_eq!(big.len(), TAIL_BYTES);
        let mut zero = TailRing::new(0);
        zero.push(b"anything");
        assert_eq!(zero.len(), 0);
    }

    #[test]
    fn tail_lines_caps_and_skips_blank_lines() {
        let text: String = (1..=250).map(|i| format!("line {i}\n\n   \n")).collect();
        let tail = tail_lines(&text, TAIL_LINES);
        let lines: Vec<&str> = tail.lines().collect();
        assert_eq!(lines.len(), TAIL_LINES);
        assert_eq!(lines.first().copied(), Some("line 51"));
        assert_eq!(lines.last().copied(), Some("line 250"));
        assert_eq!(tail_lines("a  \n\nb\t\n", 5), "a\nb");
        assert_eq!(tail_lines("", 5), "");
    }

    #[test]
    fn output_tail_strips_then_caps() {
        let raw = b"\x1b[1mstart\x1b[0m\r\n\r\n\x1b]0;t\x07end\r\n";
        assert_eq!(output_tail(raw), "start\nend");
    }

    #[test]
    fn agent_run_credentials_refusal_uses_the_role_harness() {
        let cfg: Config = toml::from_str(
            r#"
                [[agents]]
                name = "reviewer"
                command = "claude --model sonnet"

                [[agents]]
                name = "fixer"
                command = "pi"

                [[agents.backends]]
                name = "alt"
                harness = "codex"
            "#,
        )
        .expect("config parses");
        let provider = EnvProviderConfig {
            provider: "sprites".into(),
            ..EnvProviderConfig::default()
        };
        let reviewer = model_credentials_required(
            "remote",
            &run_harness(&cfg, "reviewer", None),
            &provider,
            None,
        )
        .expect("a role whose command is claude is a Claude run");
        assert!(reviewer.to_string().contains("login_homes.claude"));
        assert!(
            model_credentials_required(
                "remote",
                &run_harness(&cfg, "fixer", Some("alt")),
                &provider,
                None
            )
            .is_some(),
            "the selected backend's harness decides"
        );
        assert!(
            model_credentials_required(
                "remote",
                &run_harness(&cfg, "fixer", None),
                &provider,
                None
            )
            .is_some_and(|refusal| refusal.agent == "pi"),
            "without a backend the role's own command decides"
        );
        assert_eq!(run_harness(&cfg, "claude", None), "claude");
    }

    #[test]
    fn quota_retry_with_no_remaining_backend_is_a_normal_empty_selection() {
        let cfg: Config = toml::from_str(
            r#"
                [[agents]]
                name = "worker"
                command = "pi"

                [[agents.backends]]
                name = "only"
                harness = "pi"
            "#,
        )
        .expect("config parses");
        let attempted = ["only".to_string()];
        let retry =
            super::super::agent::choose_backend_for_retry_excluding(&cfg, "worker", &attempted)
                .expect("no candidate is not a selection failure");
        assert_eq!(retry, None);
    }

    #[test]
    fn wait_deadline_is_optional_when_the_clock_cannot_represent_it() {
        let now = tokio::time::Instant::now();
        assert_eq!(
            wait_deadline(now, Duration::from_secs(5)),
            Some(now + Duration::from_secs(5))
        );
        assert_eq!(wait_deadline(now, Duration::from_secs(u64::MAX)), None);
    }

    #[test]
    fn overflowed_wait_deadline_uses_elapsed_duration_for_timeout_decision() {
        let timeout = Duration::from_secs(u64::MAX);
        assert!(!super::wait_timed_out(
            timeout - Duration::from_secs(1),
            timeout
        ));
        assert!(super::wait_timed_out(timeout, timeout));
    }

    #[test]
    fn effective_agent_program_accepts_bare_words_only() {
        let cfg: Config = toml::from_str(
            r#"
                [[agents]]
                name = "claude"
                command = "claude --model sonnet"

                [[agents]]
                name = "path"
                command = "$HOME/x"
            "#,
        )
        .expect("config parses");
        assert_eq!(
            effective_agent_program(&cfg, "claude", None),
            Some("claude".into())
        );
        assert_eq!(
            effective_agent_program(&cfg, "path", None),
            Some("path".into())
        );
        assert_eq!(effective_agent_program(&cfg, "__shell__", None), None);

        let mut blank_cfg = cfg.clone();
        blank_cfg.agents[0].command = "  ".into();
        assert_eq!(effective_agent_program(&blank_cfg, "claude", None), None);

        let mut unsafe_cfg = cfg.clone();
        unsafe_cfg.agents[0].command = "-x".into();
        assert_eq!(effective_agent_program(&unsafe_cfg, "claude", None), None);
    }

    #[test]
    fn agent_program_accepts_bare_words_only() {
        let cfg: Config = toml::from_str(
            r#"
                [[agents]]
                name = "claude"
                command = "claude --model sonnet"

                [[agents]]
                name = "path"
                command = "$HOME/x"
            "#,
        )
        .expect("config parses");
        assert_eq!(agent_program(&cfg, "claude"), Some("claude".into()));
        assert_eq!(agent_program(&cfg, "path"), Some("path".into()));
        assert_eq!(agent_program(&cfg, "__shell__"), None);

        let mut unsafe_cfg = cfg;
        unsafe_cfg.agents[0].command = "-x".into();
        assert_eq!(agent_program(&unsafe_cfg, "claude"), None);
    }

    #[test]
    fn provider_preflight_probes_selected_backend_harness() {
        let cfg: Config = toml::from_str(
            "[[agents]]\nname = 'worker'\ncommand = 'pi'\n\
             [[agents.backends]]\nname = 'claude-seat'\nharness = 'claude'\n",
        )
        .expect("config parses");
        for (backend, program) in [(Some("claude-seat"), "claude"), (None, "pi")] {
            let mut probed = None;
            let warning = agent_cli_preflight_with(
                &cfg,
                "/tmp/wt",
                "worker",
                backend,
                || Ok(Some(("cloud".into(), "sandbox-1".into()))),
                |_, _, argv| {
                    probed = Some(argv.to_vec());
                    Some(Ok((127, String::new())))
                },
            )
            .expect("a missing CLI warns");
            assert_eq!(probed, Some(cli_check_argv(program)), "{backend:?}");
            assert!(warning.contains(&format!("`{program}`")), "{warning}");
        }
    }

    #[tokio::test]
    async fn quota_retry_preflights_the_next_backend_after_the_credential_gate() {
        use std::sync::{Arc, Mutex};
        use thegn_core::placement::RuntimeProbe;

        let cfg: Config = toml::from_str(
            "[[agents]]\nname = 'worker'\ncommand = 'pi'\n\
             [[agents.backends]]\nname = 'pi-seat'\nharness = 'pi'\n\
             [[agents.backends]]\nname = 'claude-seat'\nharness = 'claude'\n",
        )
        .expect("config parses");
        // (SSH probe answer, provider exit code, warns, retry opens)
        for (ssh_probe, code, warns, opens) in [
            (RuntimeProbe::Present, 0, false, true),
            (RuntimeProbe::Present, 127, true, true),
            (RuntimeProbe::Present, 2, false, true),
            (RuntimeProbe::Absent, 0, false, false),
        ] {
            let steps = Arc::new(Mutex::new(Vec::<String>::new()));
            let outcome = Arc::new(Mutex::new(None));
            let (gate_steps, probe_steps) = (steps.clone(), steps.clone());
            let (probe_outcome, cfg) = (outcome.clone(), cfg.clone());
            let next = retry_cli_gate(
                "pi-seat",
                async move {
                    gate_steps.lock().unwrap().push("credentials".into());
                    Some("claude-seat".to_string())
                },
                move |candidate| {
                    let result = retry_cli_preflight_with(
                        &cfg,
                        "/tmp/wt",
                        "worker",
                        candidate,
                        |backend| {
                            probe_steps.lock().unwrap().push(format!("ssh {backend}"));
                            ssh_cli_preflight_error("claude", "devvm-arm", ssh_probe)
                        },
                        || Ok(Some(("cloud".into(), "sandbox-1".into()))),
                        |_, _, argv| {
                            probe_steps.lock().unwrap().push(argv[2].clone());
                            Some(Ok((code, String::new())))
                        },
                    );
                    let seen = (
                        matches!(result, RetryCli::Warn(_)),
                        matches!(result, RetryCli::Refuse(_)),
                    );
                    *probe_outcome.lock().unwrap() = Some(seen);
                    result
                },
            )
            .await;

            assert_eq!(next, opens.then(|| "claude-seat".to_string()));
            assert_eq!(*outcome.lock().unwrap(), Some((warns, !opens)));
            let mut expected = vec!["credentials".to_string(), "ssh claude-seat".into()];
            if opens {
                expected.push(cli_check_argv("claude")[2].clone());
            }
            assert_eq!(*steps.lock().unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn quota_retry_refused_by_the_credential_gate_is_not_preflighted() {
        let next = retry_cli_gate("pi-seat", async { None }, |_| {
            panic!("preflight ran without a cleared backend")
        })
        .await;
        assert_eq!(next, None);
    }

    #[test]
    fn cli_check_argv_quotes_the_program() {
        let argv = cli_check_argv("a'b");
        assert_eq!(argv[0], "/bin/sh");
        assert_eq!(argv[1], "-lc");
        assert_eq!(
            argv[2],
            format!(
                "{}command -v 'a'\\''b' >/dev/null 2>&1",
                thegn_core::remote::REMOTE_PATH_PRELUDE
            )
        );
        assert!(argv[2].starts_with(thegn_core::remote::REMOTE_PATH_PRELUDE));
        assert!(argv[2].find(thegn_core::remote::REMOTE_PATH_PRELUDE) < argv[2].find("command -v"));
    }

    #[test]
    fn cli_check_outcome_table() {
        let cases: [(anyhow::Result<(i32, String)>, CliCheck); 4] = [
            (Ok((0, String::new())), CliCheck::Present),
            (Ok((1, String::new())), CliCheck::Missing),
            (Ok((127, String::new())), CliCheck::Missing),
            (Ok((2, String::new())), CliCheck::Unknown("exit 2".into())),
        ];
        for (result, expected) in cases {
            assert_eq!(cli_check_outcome(result), expected);
        }
        assert_eq!(
            cli_check_outcome(Err(anyhow::anyhow!("bad\nnetwork"))),
            CliCheck::Unknown("badnetwork".into())
        );
    }

    #[test]
    fn missing_ssh_agent_cli_refuses_but_unreachable_host_is_not_called_missing() {
        use thegn_core::placement::RuntimeProbe;

        let missing = ssh_cli_preflight_error("codex", "devvm-arm", RuntimeProbe::Absent)
            .expect("an absent remote agent CLI must refuse the launch");
        assert!(
            missing
                .to_string()
                .contains("codex not found on SSH environment devvm-arm")
        );
        assert_eq!(
            ssh_cli_preflight_error("codex", "devvm-arm", RuntimeProbe::Present),
            None
        );
        assert_eq!(
            ssh_cli_preflight_error("codex", "devvm-arm", RuntimeProbe::Unreachable),
            None
        );
    }

    #[test]
    fn ssh_preflight_uses_selected_backend_and_bare_harness_command() {
        let cfg: Config = toml::from_str(
            "[[agents]]\nname = 'worker'\ncommand = 'codex'\n\
             [[agents.backends]]\nname = 'claude-seat'\nharness = 'claude'\n",
        )
        .expect("config parses");
        assert_eq!(
            effective_agent_program(&cfg, "worker", None).as_deref(),
            Some("codex")
        );
        assert_eq!(
            effective_agent_program(&cfg, "worker", Some("claude-seat")).as_deref(),
            Some("claude")
        );
        assert_eq!(
            effective_agent_program(&Config::default(), "codex", None).as_deref(),
            Some("codex")
        );
    }

    #[test]
    fn waited_json_command_failures_have_one_result_error_object() {
        let error = anyhow::anyhow!("attach stream failed");
        let value = wait_failure_json(&error);
        assert_eq!(value["error"], "agent_run_failed");
        assert_eq!(value["message"], "attach stream failed");
        assert_eq!(
            emit_wait_failure(false, &error).unwrap_err().to_string(),
            "attach stream failed"
        );
    }

    #[test]
    fn cli_missing_warning_names_the_fix_and_strips_controls() {
        let warning = cli_missing_warning("claude", "sandbox\n1", "env\tname", "/tmp/wt\r");
        assert!(!warning.chars().any(char::is_control), "{warning:?}");
        assert!(warning.contains("claude"));
        assert!(warning.contains("[sandbox.home] agents (or tools)"));
        assert!(warning.contains("thegn env up --worktree /tmp/wt"));
    }

    #[test]
    fn exit_hint_table() {
        assert!(exit_hint(Some(75)).is_some());
        assert!(exit_hint(Some(127)).is_some());
        assert_eq!(exit_hint(Some(0)), None);
        assert_eq!(exit_hint(None), None);
    }

    #[test]
    fn progress_line_shows_elapsed_and_last_line() {
        let long = "x".repeat(100);
        let line = progress_line(
            "sess-1",
            Duration::from_secs(65),
            format!("\x1b[31m{long}\x1b[0m\n").as_bytes(),
        );
        assert!(line.contains("1m05s"), "{line}");
        assert!(!line.contains('\x1b'), "{line}");
        assert!(line.contains(&"x".repeat(80)), "{line}");
        assert!(!line.contains(&"x".repeat(81)), "{line}");
        assert!(progress_line("sess-1", PROGRESS_EVERY, b"\n  \t\n").contains("(none yet)"));
    }

    #[test]
    fn exit_code_mapping() {
        assert_eq!(process_exit_code(WaitStatus::Exited(Some(0))), 0);
        assert_eq!(process_exit_code(WaitStatus::Exited(Some(1))), 1);
        assert_eq!(process_exit_code(WaitStatus::Exited(Some(137))), 1);
        assert_eq!(process_exit_code(WaitStatus::Exited(Some(-1))), 1);
        assert_eq!(process_exit_code(WaitStatus::Exited(None)), 1);
        assert_eq!(
            process_exit_code(WaitStatus::Timeout),
            crate::cmd::EXIT_RETRYABLE
        );
        assert_eq!(WaitStatus::Timeout.label(), "timeout");
        assert_eq!(WaitStatus::Exited(Some(3)).label(), "exited");
        assert_eq!(WaitStatus::Exited(Some(3)).exit_code(), Some(3));
        assert_eq!(WaitStatus::Timeout.exit_code(), None);
        assert_eq!(DEFAULT_TIMEOUT_SECS, 3600);
    }

    /// THE-3121: a pane that refused to start is a failed run, even when the
    /// transport reported a clean (or no) exit code. The refusal must be from
    /// an SSH launch and precede any output owned by the agent.
    #[test]
    fn refused_pane_is_a_failed_run() {
        use super::pane_refused_outcome;
        use thegn_core::placement::{PANE_REFUSED_EXIT, dtach_missing_warning};
        let raw = format!(
            "\x1b[0m{}\r\nConnection to build-host-1 closed.\r\n",
            dtach_missing_warning()
        );
        let tail = output_tail(raw.as_bytes());
        // The reported bug: the transport said exit 0. A lost code is the same.
        for observed in [Some(0), None] {
            let (status, refusal) = pane_refused_outcome(WaitStatus::Exited(observed), &tail, true);
            assert_eq!(refusal.as_deref(), Some(dtach_missing_warning()));
            assert_eq!(status.exit_code(), Some(PANE_REFUSED_EXIT));
            assert_eq!(process_exit_code(status), crate::cmd::EXIT_ERROR);
            assert_eq!(
                super::tracked_exit_status(status.exit_code()),
                AgentDispatchStatus::Failed
            );
        }
        // A code the transport did carry is kept.
        let (status, refusal) = pane_refused_outcome(WaitStatus::Exited(Some(255)), &tail, true);
        assert_eq!((status.exit_code(), refusal.is_some()), (Some(255), true));
        // A timed-out session is still running, so it is not a refusal.
        assert_eq!(
            pane_refused_outcome(WaitStatus::Timeout, &tail, true),
            (WaitStatus::Timeout, None)
        );
        // An agent that printed the text mid-run and went on is not a refusal.
        for tail in [
            format!("{}\nall done", dtach_missing_warning()),
            "hello".into(),
        ] {
            assert_eq!(
                pane_refused_outcome(WaitStatus::Exited(Some(0)), &tail, true),
                (WaitStatus::Exited(Some(0)), None)
            );
        }
        let (local_status, local_refusal) =
            pane_refused_outcome(WaitStatus::Exited(Some(0)), dtach_missing_warning(), false);
        assert_eq!(local_status, WaitStatus::Exited(Some(0)));
        assert_eq!(local_refusal, None);
        let (refusal_status, refusal) =
            pane_refused_outcome(WaitStatus::Exited(Some(0)), &tail, true);
        let mut json = serde_json::json!({
            "status": refusal_status.label(),
            "exit_code": refusal_status.exit_code(),
        });
        add_pane_refusal_json(&mut json, refusal.as_deref());
        assert_eq!(process_exit_code(refusal_status), crate::cmd::EXIT_ERROR);
        assert_eq!(json["exit_code"], PANE_REFUSED_EXIT);
        assert_eq!(json["error"], "pane_refused");
        assert_eq!(json["message"], dtach_missing_warning());
    }

    #[test]
    fn already_exited_pane_wait_result_is_failed_json() {
        use thegn_core::placement::{PANE_REFUSED_EXIT, dtach_missing_warning};
        use thegn_core::term_snapshot::{ScreenSnapshot, SnapCell, encode_ansi};

        let rows = [
            "SSH login banner",
            "thegn: refusing to start this ssh pane: no usable",
            "dtach on this host. Install dtach",
            "Connection to build-host-1 closed.",
        ];
        let mut cells = vec![SnapCell::default(); rows.len() * 80];
        for (row, text) in rows.iter().enumerate() {
            for (col, ch) in text.chars().enumerate() {
                cells[row * 80 + col].text = ch.to_string();
            }
        }
        let snapshot = ScreenSnapshot {
            rows: rows.len() as u16,
            cols: 80,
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
            history_tail: format!(
                "SSH login banner\n{}\nConnection to build-host-1 closed.",
                dtach_missing_warning()
            ),
            cells,
            seq: 1,
        };
        let encoded = encode_ansi(&snapshot);
        let exited_session = thegn_svc::control::SessionInfo {
            id: "already-exited".into(),
            exited_at_ms: Some(1),
            exit_code: Some(0),
            ..Default::default()
        };
        let sessions = vec![exited_session];
        let (status, raw) = exited_session_observation(&sessions, "already-exited", encoded)
            .expect("an already-exited session is recovered from its tombstone");
        let evidence = refusal_evidence(&raw);
        let (status, refusal) = pane_refused_outcome(status, &evidence, true);
        let mut json = serde_json::json!({
            "status": status.label(),
            "exit_code": status.exit_code(),
        });
        add_pane_refusal_json(&mut json, refusal.as_deref());
        assert_eq!(process_exit_code(status), crate::cmd::EXIT_ERROR);
        assert_eq!(json["exit_code"], PANE_REFUSED_EXIT);
        assert_eq!(json["error"], "pane_refused");
        assert_eq!(json["message"], dtach_missing_warning());
        assert_eq!(refusal.as_deref(), Some(dtach_missing_warning()));
    }

    #[test]
    fn successful_ssh_agent_output_ending_in_refusal_text_stays_successful() {
        use thegn_core::placement::dtach_missing_warning;

        // The cli spec makes a refusal that is the last line of output a
        // failed run even at exit 0; an agent that quotes the text inside its
        // own line has not refused, even when that line ends its output.
        let warning = dtach_missing_warning();
        let quoted = format!("Agent completed successfully.\nquoted: {warning}");
        let (status, refusal) = pane_refused_outcome(WaitStatus::Exited(Some(0)), &quoted, true);
        assert_eq!(status, WaitStatus::Exited(Some(0)));
        assert_eq!(refusal, None);
    }

    fn parse(args: &[&str]) -> Result<crate::cmd::agent::Action, clap::Error> {
        use clap::Parser as _;
        crate::Cli::try_parse_from(args).map(|cli| match cli.command {
            Some(crate::Command::Agent { action }) => action,
            _ => panic!("expected an agent command"),
        })
    }

    #[test]
    fn agent_run_parses_with_defaults() {
        let action = parse(&[
            "thegn",
            "agent",
            "run",
            "--agent",
            "codex",
            "--worktree",
            "/tmp/wt",
            "--prompt",
            "fix it",
        ])
        .expect("parse");
        let crate::cmd::agent::Action::Run {
            agent,
            worktree,
            env,
            brief_file,
            prompt,
            var,
            track,
            wait,
            timeout,
            json,
            ..
        } = action
        else {
            panic!("expected agent run");
        };
        assert_eq!(agent.as_deref(), Some("codex"));
        assert_eq!(worktree, "/tmp/wt");
        assert_eq!(env, None);
        assert_eq!(brief_file, None);
        assert_eq!(prompt.as_deref(), Some("fix it"));
        assert!(var.is_empty());
        assert_eq!(track, None);
        assert!(!wait && !json);
        assert_eq!(timeout, DEFAULT_TIMEOUT_SECS);
    }

    #[test]
    fn agent_run_accepts_a_named_backend_pin() {
        let action = parse(&[
            "thegn",
            "agent",
            "run",
            "--agent",
            "pipeline-coder",
            "--backend",
            "codex-pro",
            "--worktree",
            "/tmp/wt",
            "--prompt",
            "fix it",
        ])
        .expect("parse");
        let crate::cmd::agent::Action::Run { agent, backend, .. } = action else {
            panic!("expected agent run");
        };
        assert_eq!(agent.as_deref(), Some("pipeline-coder"));
        assert_eq!(backend.as_deref(), Some("codex-pro"));
    }

    #[test]
    fn agent_run_parses_brief_vars_track_wait() {
        let action = parse(&[
            "thegn",
            "agent",
            "run",
            "--agent",
            "claude",
            "--worktree",
            "wt",
            "--brief-file",
            "brief.md",
            "--var",
            "a=1",
            "--var",
            "b=2",
            "--track",
            "linear:THE-2005",
            "--wait",
            "--timeout",
            "60",
            "--json",
        ])
        .expect("parse");
        let crate::cmd::agent::Action::Run {
            brief_file,
            var,
            track,
            wait,
            timeout,
            json,
            ..
        } = action
        else {
            panic!("expected agent run");
        };
        assert_eq!(brief_file.as_deref(), Some("brief.md"));
        assert_eq!(var, ["a=1", "b=2"]);
        assert_eq!(track.as_deref(), Some("linear:THE-2005"));
        assert!(wait && json);
        assert_eq!(timeout, 60);
    }

    #[test]
    fn agent_run_parses_env() {
        let action = parse(&[
            "thegn",
            "agent",
            "run",
            "--env",
            "x",
            "--prompt",
            "p",
            "--agent",
            "a",
            "--worktree",
            "w",
        ])
        .expect("parse");
        let crate::cmd::agent::Action::Run { env, .. } = action else {
            panic!("expected agent run");
        };
        assert_eq!(env.as_deref(), Some("x"));
    }

    #[test]
    fn agent_run_refuses_bad_flag_combinations() {
        let base = ["thegn", "agent", "run", "--agent", "a", "--worktree", "w"];
        let with = |extra: &[&str]| {
            let mut args = base.to_vec();
            args.extend_from_slice(extra);
            parse(&args).is_err()
        };
        // Exactly one task source.
        assert!(with(&[]), "a task is required");
        assert!(with(&["--prompt", "p", "--brief-file", "f"]));
        // Bindings only render a brief file; a timeout only bounds a wait.
        assert!(with(&["--prompt", "p", "--var", "k=v"]));
        assert!(with(&["--prompt", "p", "--timeout", "5"]));
        // Both identity flags are required.
        assert!(parse(&["thegn", "agent", "run", "--worktree", "w", "--prompt", "p"]).is_err());
        assert!(parse(&["thegn", "agent", "run", "--agent", "a", "--prompt", "p"]).is_err());
    }

    #[test]
    fn agent_run_help_names_the_contract() {
        let mut cmd = <crate::Cli as clap::CommandFactory>::command();
        let run = cmd
            .find_subcommand_mut("agent")
            .and_then(|agent| agent.find_subcommand_mut("run"))
            .expect("agent run subcommand");
        // Whitespace-normalised: clap wraps long help at the terminal width.
        let help = run
            .render_long_help()
            .to_string()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        for needle in [
            "--agent",
            "--worktree",
            "--brief-file",
            "--prompt",
            "--var",
            "--track",
            "--wait",
            "--timeout",
            "--json",
            "--env",
            "[default: 3600]",
            "left running",
        ] {
            assert!(help.contains(needle), "help lacks {needle}:\n{help}");
        }
    }

    /// `session open`'s plain branch and `agent run` share one open path.
    #[test]
    fn session_open_and_agent_run_share_open_plain() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/cmd");
        let session = std::fs::read_to_string(src.join("session.rs")).expect("read session.rs");
        let spawn = std::fs::read_to_string(src.join("agent_spawn.rs")).expect("read");
        let arm = session
            .split("SessionAction::Open {\n            agent,")
            .nth(1)
            .and_then(|rest| rest.split("SessionAction::Fork {").next())
            .expect("session open arm");
        assert!(
            arm.contains("open_plain("),
            "session open arm must call open_plain"
        );
        assert!(
            !arm.contains("OpenSpec {"),
            "the plain open spec lives in open_plain only"
        );
        assert!(spawn.contains("session::open_plain("));
    }

    #[test]
    fn result_row_resolution_table() {
        use thegn_core::issue::NewDispatch;
        use thegn_core::store::NotificationStore;
        let _state = IsolatedState::new();
        let db = Db::open_memory().expect("db");
        let err = super::resolve_row_session(&db, 99).unwrap_err().to_string();
        assert_eq!(err, "no dispatch row 99");
        let bare = db
            .put_agent_dispatch(NewDispatch::new("THE-1", "/wt/a", "coder"))
            .expect("row");
        let err = super::resolve_row_session(&db, bare)
            .unwrap_err()
            .to_string();
        assert_eq!(err, format!("dispatch {bare} has no session"));
        let mut new = NewDispatch::new("THE-2", "/wt/b", "coder");
        new.session_id = Some("sess-1");
        let ok = db.put_agent_dispatch(new).expect("row");
        assert_eq!(super::resolve_row_session(&db, ok).expect("ok"), "sess-1");
    }

    #[test]
    fn result_status_mapping() {
        use super::{ResultStatus, status_from_sessions};
        use thegn_svc::control::SessionInfo;
        let live = SessionInfo {
            id: "a".into(),
            ..Default::default()
        };
        let done = SessionInfo {
            id: "b".into(),
            exited_at_ms: Some(5),
            exit_code: Some(7),
            ..Default::default()
        };
        let reaped = SessionInfo {
            id: "c".into(),
            exited_at_ms: Some(5),
            ..Default::default()
        };
        let all = [live, done, reaped];
        assert_eq!(status_from_sessions(&all, "a"), ResultStatus::Running);
        assert_eq!(
            status_from_sessions(&all, "b"),
            ResultStatus::Exited(Some(7))
        );
        assert_eq!(status_from_sessions(&all, "c"), ResultStatus::Exited(None));
        assert_eq!(status_from_sessions(&all, "z"), ResultStatus::Unknown);
    }

    #[tokio::test]
    async fn result_status_retries_a_transient_roster_gap_on_the_same_lookup() {
        use super::{ResultStatus, result_status_with};
        use std::time::Duration;
        use thegn_svc::control::SessionInfo;

        let mut reads = 0;
        let status = result_status_with(
            "session-a",
            || {
                reads += 1;
                std::future::ready(Ok(if reads == 1 {
                    Vec::new()
                } else {
                    vec![SessionInfo {
                        id: "session-a".into(),
                        ..Default::default()
                    }]
                }))
            },
            Duration::from_millis(50),
            Duration::from_millis(1),
        )
        .await
        .expect("roster read");

        assert_eq!(status, ResultStatus::Running);
        assert_eq!(reads, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn result_status_retries_a_transient_roster_gap_to_terminal_exit() {
        use super::{ResultStatus, result_status_with};
        use std::time::Duration;
        use thegn_svc::control::SessionInfo;

        let mut reads = 0;
        let status = result_status_with(
            "session-a",
            || {
                reads += 1;
                std::future::ready(Ok(if reads == 1 {
                    Vec::new()
                } else {
                    vec![SessionInfo {
                        id: "session-a".into(),
                        exited_at_ms: Some(5),
                        exit_code: Some(0),
                        ..Default::default()
                    }]
                }))
            },
            Duration::from_millis(50),
            Duration::from_millis(1),
        )
        .await
        .expect("roster read");

        assert_eq!(status, ResultStatus::Exited(Some(0)));
        assert_eq!(reads, 2);
    }

    #[tokio::test]
    async fn result_status_keeps_persistently_absent_session_unknown() {
        use super::{ResultStatus, result_status_with};
        use std::time::Duration;

        let mut reads = 0;
        let status = result_status_with(
            "missing-session",
            || {
                reads += 1;
                std::future::ready(Ok(Vec::new()))
            },
            Duration::from_millis(10),
            Duration::from_millis(1),
        )
        .await
        .expect("roster read");

        assert_eq!(status, ResultStatus::Unknown);
        assert!(reads > 1, "the roster must be retried before unknown");
    }

    #[tokio::test]
    async fn result_status_reports_roster_failure_as_retryable_lookup_error() {
        use super::result_status_with;
        use std::time::Duration;

        let error = result_status_with(
            "session-a",
            || std::future::ready(Err(anyhow::anyhow!("fixture roster failure"))),
            Duration::from_millis(50),
            Duration::from_millis(1),
        )
        .await
        .expect_err("a failed roster read is not evidence of absence");

        assert!(error.downcast_ref::<crate::cmd::Retryable>().is_some());
        assert!(error.to_string().contains("fixture roster failure"));
    }

    #[tokio::test]
    async fn result_status_does_not_turn_an_incomplete_roster_read_into_unknown() {
        use super::result_status_with;
        use std::future::pending;
        use std::time::Duration;

        let error = result_status_with(
            "session-a",
            pending,
            Duration::from_millis(10),
            Duration::from_millis(1),
        )
        .await
        .expect_err("a timed out roster read is not evidence of absence");

        assert!(error.downcast_ref::<crate::cmd::Retryable>().is_some());
        assert!(error.to_string().contains("timed out while reading"));
    }

    #[test]
    fn result_json_shape_and_exit_codes() {
        use super::{ResultStatus, result_exit_code, result_json};
        let v = result_json(
            Some(4),
            "s",
            ResultStatus::Exited(Some(0)),
            Some("hi"),
            None,
        );
        assert_eq!(
            v,
            serde_json::json!({
                "row": 4, "session": "s", "status": "exited", "exit_code": 0,
                "output_tail": "hi", "tail_note": null
            })
        );
        let v = result_json(None, "s", ResultStatus::Unknown, None, Some("n"));
        assert_eq!(v["status"], "unknown");
        assert!(v["output_tail"].is_null() && v["row"].is_null());
        assert_eq!(result_exit_code(ResultStatus::Exited(Some(0))), 0);
        assert_eq!(result_exit_code(ResultStatus::Exited(Some(2))), 1);
        assert_eq!(result_exit_code(ResultStatus::Exited(None)), 1);
        assert_eq!(result_exit_code(ResultStatus::Running), 3);
        assert_eq!(result_exit_code(ResultStatus::Unknown), 2);
    }

    #[test]
    fn agent_result_parse_matrix() {
        use crate::cmd::agent::Action;
        assert!(parse(&["thegn", "agent", "result"]).is_err());
        assert!(parse(&["thegn", "agent", "result", "--row", "1", "--session", "s"]).is_err());
        assert!(parse(&["thegn", "agent", "result", "--json"]).is_err());
        match parse(&["thegn", "agent", "result", "--row", "7", "--json"]).expect("row") {
            Action::Result { row, session, json } => {
                assert_eq!((row, session, json), (Some(7), None, true));
            }
            _ => panic!("expected agent result"),
        }
        match parse(&["thegn", "agent", "result", "--session", "abc"]).expect("session") {
            Action::Result { row, session, json } => {
                assert_eq!((row, session.as_deref(), json), (None, Some("abc"), false));
            }
            _ => panic!("expected agent result"),
        }
    }

    #[test]
    fn pull_requires_wait_and_parses() {
        let base = [
            "thegn",
            "agent",
            "run",
            "--agent",
            "codex",
            "--worktree",
            "/w",
            "--prompt",
            "x",
        ];
        let mut bad = base.to_vec();
        bad.push("--pull");
        assert!(
            parse(&bad).is_err(),
            "--pull without --wait must be refused"
        );
        let mut ok = base.to_vec();
        ok.extend(["--wait", "--pull"]);
        match parse(&ok).expect("parse") {
            crate::cmd::agent::Action::Run { pull, wait, .. } => assert!(pull && wait),
            _ => panic!("expected agent run"),
        }
    }

    #[test]
    fn pull_outcome_json_shape_and_line() {
        let ok = pull_result(Ok(Some("up to date".into())));
        assert_eq!(
            ok.json(),
            serde_json::json!({"ok": true, "ref": "up to date", "error": null})
        );
        assert_eq!(ok.line(), "[agent run: pull: up to date]");
        let none = pull_result(Ok(None));
        assert!(none.ok && none.reference.is_none());
        let bad = pull_result(Err(anyhow::anyhow!("boom")));
        assert_eq!(
            bad.json(),
            serde_json::json!({"ok": false, "ref": null, "error": "boom"})
        );
        assert_eq!(bad.line(), "[agent run: pull failed: boom]");
    }

    #[test]
    fn stop_skips_its_safety_pull_only_after_a_successful_pull() {
        assert!(!pull_completed_for_stop(None));
        let failed = pull_result(Err(anyhow::anyhow!("boom")));
        assert!(
            !pull_completed_for_stop(Some(&failed)),
            "a failed --pull must not let the stop skip its safety pull"
        );
        let nothing = pull_result(Ok(None));
        assert!(pull_completed_for_stop(Some(&nothing)));
        let ok = pull_result(Ok(Some("up to date".into())));
        assert!(pull_completed_for_stop(Some(&ok)));
    }

    /// THE-4128: which kinds record a stop-after-exit intent on timeout.
    #[test]
    fn should_record_stop_after_exit_table() {
        for kind in [EnvProviderKind::Fly, EnvProviderKind::Machine0] {
            assert!(should_record_stop_after_exit(
                kind,
                false,
                WaitStatus::Timeout
            ));
            assert!(!should_record_stop_after_exit(
                kind,
                true,
                WaitStatus::Timeout
            ));
            assert!(!should_record_stop_after_exit(
                kind,
                false,
                WaitStatus::Exited(Some(0))
            ));
        }
        for kind in [EnvProviderKind::Sprites, EnvProviderKind::Vercel] {
            assert!(!should_record_stop_after_exit(
                kind,
                false,
                WaitStatus::Timeout
            ));
        }
    }

    #[test]
    fn stop_intent_claim_is_once_and_session_scoped() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open().expect("open db");
        db.set_ui_state(STOP_AFTER_EXIT_SCOPE, "/wt/a", "s1")
            .expect("record");
        assert!(!claim_stop_after_exit(&db, "/wt/a/", "s2").expect("other session"));
        assert!(
            db.get_ui_state(STOP_AFTER_EXIT_SCOPE, "/wt/a")
                .expect("get")
                .is_some()
        );
        assert!(claim_stop_after_exit(&db, "/wt/a", "s1").expect("claim"));
        assert!(
            db.get_ui_state(STOP_AFTER_EXIT_SCOPE, "/wt/a")
                .expect("get")
                .is_none()
        );
        assert!(!claim_stop_after_exit(&db, "/wt/a", "s1").expect("second claim"));
    }

    /// b162 D5: which kinds `agent run --wait` stops after the exit.
    #[test]
    fn should_stop_after_run_table() {
        use EnvProviderKind as K;
        // (kind, keep_running, other_live, exited) -> stop
        let cases = [
            (K::Fly, false, 0, true, true),
            (K::Machine0, false, 0, true, true),
            // Self-suspending kinds are never touched.
            (K::Sprites, false, 0, true, false),
            (K::Vercel, false, 0, true, false),
            // No stop at all.
            (K::Hetzner, false, 0, true, false),
            (K::DigitalOcean, false, 0, true, false),
            (K::Daytona, false, 0, true, false),
            (K::Custom, false, 0, true, false),
            // Another live session on the worktree keeps it started.
            (K::Fly, false, 1, true, false),
            (K::Machine0, false, 3, true, false),
            // --keep-running.
            (K::Fly, true, 0, true, false),
            (K::Machine0, true, 0, true, false),
            // A timeout (not exited) leaves it running.
            (K::Fly, false, 0, false, false),
        ];
        for (kind, keep, other, exited, want) in cases {
            assert_eq!(
                should_stop_after_run(kind, keep, other, exited),
                want,
                "{kind:?} keep={keep} other={other} exited={exited}"
            );
        }
    }

    #[test]
    fn other_live_sessions_counts_only_live_peers_on_the_worktree() {
        let mk = |id: &str, wt: Option<&str>, exited: bool| thegn_svc::control::SessionInfo {
            id: id.to_string(),
            worktree: wt.map(str::to_string),
            exited_at_ms: exited.then_some(1),
            ..Default::default()
        };
        let sessions = vec![
            mk("own", Some("/wt/a"), false),
            mk("peer", Some("/wt/a/"), false),
            mk("dead", Some("/wt/a"), true),
            mk("elsewhere", Some("/wt/b"), false),
            mk("unbound", None, false),
        ];
        assert_eq!(other_live_sessions(&sessions, "/wt/a", "own"), 1);
        assert_eq!(other_live_sessions(&sessions[..1], "/wt/a", "own"), 0);
        assert_eq!(other_live_sessions(&sessions, "/wt/b", "own"), 1);
        // After a lost daemon the waited session gets no exemption: listed
        // live again, it keeps its machine.
        assert_eq!(other_live_sessions(&sessions[..1], "/wt/a", ""), 1);
    }

    #[test]
    fn stop_outcome_json_shape_and_line() {
        let ok = stop_result("fly-wt-1".into(), Ok(()));
        assert_eq!(
            ok.json(),
            serde_json::json!({"ok": true, "name": "fly-wt-1", "error": null})
        );
        assert_eq!(
            ok.line(),
            "[agent run: stopped fly-wt-1 (it bills while started)]"
        );
        let bad = stop_result("m0-wt".into(), Err(anyhow::anyhow!("boom")));
        assert_eq!(
            bad.json(),
            serde_json::json!({"ok": false, "name": "m0-wt", "error": "boom"})
        );
        assert_eq!(bad.line(), "[agent run: could not stop m0-wt: boom]");
    }

    /// A queued-then-running dispatch row bound to `session`, as
    /// `session_track::insert_and_start` would have written it.
    fn running_tracked_row(db: &Db, session: &str) -> i64 {
        use thegn_core::issue::NewDispatch;
        use thegn_core::store::NotificationStore;
        let mut new = NewDispatch::new("linear:THE-2681", "/wt/a", "coder");
        new.session_id = Some(session);
        let row = db.put_agent_dispatch(new).expect("row");
        db.set_dispatch_status_checked(
            row,
            AgentDispatchStatus::Queued,
            AgentDispatchStatus::Running,
            None,
        )
        .expect("publish");
        row
    }

    #[test]
    fn tracked_exit_status_matches_the_process_exit_line() {
        assert_eq!(tracked_exit_status(Some(0)), AgentDispatchStatus::Done);
        assert_eq!(tracked_exit_status(Some(1)), AgentDispatchStatus::Failed);
        assert_eq!(tracked_exit_status(Some(130)), AgentDispatchStatus::Failed);
        assert_eq!(
            tracked_exit_status(None),
            AgentDispatchStatus::Failed,
            "an unreaped exit is not a success"
        );
    }

    #[test]
    fn close_tracked_row_closes_a_clean_exit_as_done() {
        use thegn_core::store::NotificationStore;
        let _state = IsolatedState::new();
        let db = Db::open_memory().expect("db");
        let row = running_tracked_row(&db, "session-1");
        assert_eq!(
            close_tracked_row(&db, row, "session-1", Some(0)).expect("close"),
            TrackedClose::Closed(AgentDispatchStatus::Done)
        );
        let read = db.get_dispatch(row).expect("read").expect("row exists");
        assert_eq!(read.status, AgentDispatchStatus::Done);
        assert_eq!(
            db.dispatch_notes(row, None, 0)
                .expect("notes")
                .last()
                .expect("close note")
                .text,
            "agent run --wait: session exited 0"
        );
        // THE-2681's repro: the closed row no longer blocks the next
        // tracked open of the same issue.
        let (active, truncated) = db
            .list_dispatches_with_status(
                &[
                    AgentDispatchStatus::Queued,
                    AgentDispatchStatus::Spawning,
                    AgentDispatchStatus::Running,
                    AgentDispatchStatus::WaitingHuman,
                    AgentDispatchStatus::PrOpen,
                ],
                50,
            )
            .expect("active roster");
        assert!(!truncated);
        assert!(active.is_empty());
    }

    #[test]
    fn close_tracked_row_closes_a_nonzero_exit_as_failed() {
        use thegn_core::store::NotificationStore;
        let _state = IsolatedState::new();
        let db = Db::open_memory().expect("db");
        let row = running_tracked_row(&db, "session-1");
        assert_eq!(
            close_tracked_row(&db, row, "session-1", Some(3)).expect("close"),
            TrackedClose::Closed(AgentDispatchStatus::Failed)
        );
        let read = db.get_dispatch(row).expect("read").expect("row exists");
        assert_eq!(read.exit_code, Some(3));
        assert_eq!(read.status, AgentDispatchStatus::Failed);
        assert_eq!(
            db.dispatch_notes(row, None, 0)
                .expect("notes")
                .last()
                .expect("close note")
                .text,
            "agent run --wait: session exited 3"
        );
    }

    #[test]
    fn close_tracked_row_keeps_a_parked_row() {
        use thegn_core::store::NotificationStore;
        let _state = IsolatedState::new();
        let db = Db::open_memory().expect("db");
        let row = running_tracked_row(&db, "session-1");
        db.set_dispatch_status_checked(
            row,
            AgentDispatchStatus::Running,
            AgentDispatchStatus::WaitingHuman,
            Some("parked: transport failure"),
        )
        .expect("park");
        assert_eq!(
            close_tracked_row(&db, row, "session-1", Some(0)).expect("close"),
            TrackedClose::Kept(AgentDispatchStatus::WaitingHuman)
        );
        let read = db.get_dispatch(row).expect("read").expect("row exists");
        assert_eq!(read.status, AgentDispatchStatus::WaitingHuman);
    }

    #[test]
    fn close_tracked_row_keeps_a_row_published_to_another_session() {
        use thegn_core::store::NotificationStore;
        let _state = IsolatedState::new();
        let db = Db::open_memory().expect("db");
        let row = running_tracked_row(&db, "session-2");
        assert_eq!(
            close_tracked_row(&db, row, "session-1", Some(0)).expect("close"),
            TrackedClose::Kept(AgentDispatchStatus::Running)
        );
        let read = db.get_dispatch(row).expect("read").expect("row exists");
        assert_eq!(read.status, AgentDispatchStatus::Running);
    }

    /// A daemon-free [`QuotaRetryLauncher`]: while its open is "in flight" it
    /// performs the row lookups an observer would, so a test sees what the row
    /// advertises during the replacement open.
    struct FakeRetryLauncher {
        row: i64,
        session: &'static str,
        open_fails: bool,
        confirm_fails: bool,
        kill_fails: bool,
        during_open: Option<Box<dyn FnOnce()>>,
        killed: Vec<String>,
        pending_checked: bool,
    }

    impl FakeRetryLauncher {
        fn new(row: i64, session: &'static str) -> Self {
            Self {
                row,
                session,
                open_fails: false,
                confirm_fails: false,
                kill_fails: false,
                during_open: None,
                killed: Vec::new(),
                pending_checked: false,
            }
        }
    }

    impl QuotaRetryLauncher for FakeRetryLauncher {
        async fn open(&mut self) -> anyhow::Result<thegn_svc::control::SessionInfo> {
            use thegn_core::pipeline_run::{WaitSelectError, wait_candidates};
            use thegn_core::store::NotificationStore;
            let db = Db::open()?;
            let pending = row_result_target(&db, self.row)
                .expect_err("a reserved row has no session to follow");
            assert_eq!(
                format!("{pending:#}"),
                format!("dispatch {} has no session", self.row)
            );
            let rows = db.list_dispatches()?;
            match wait_candidates(&rows, Some(self.row)) {
                Err(error) => assert_eq!(error, WaitSelectError::NoSession(self.row)),
                Ok(_) => panic!("a reserved row must not be a wait target"),
            }
            self.pending_checked = true;
            if let Some(hook) = self.during_open.take() {
                hook();
            }
            if self.open_fails {
                anyhow::bail!("daemon refused the open");
            }
            Ok(thegn_svc::control::SessionInfo {
                id: self.session.to_string(),
                ..Default::default()
            })
        }

        async fn confirm(&mut self, session: &str) -> anyhow::Result<()> {
            if self.confirm_fails {
                anyhow::bail!("the daemon does not list session {session}");
            }
            Ok(())
        }

        async fn kill(&mut self, session: &str) -> anyhow::Result<()> {
            self.killed.push(session.to_string());
            if self.kill_fails {
                anyhow::bail!("daemon unreachable");
            }
            Ok(())
        }
    }

    /// An isolated state db with a running tracked row bound to `session-1`
    /// whose exit the daemon already stamped as a quota failure (exit 1).
    fn quota_exited_row() -> (Db, i64, thegn_core::issue::DispatchRunRef) {
        use thegn_core::issue::ExitStamp;
        let db = Db::open().expect("db");
        let row = running_tracked_row(&db, "session-1");
        let first = db.dispatch_run_ref(row).expect("run").expect("row");
        assert_eq!(
            db.stamp_dispatch_exit(&first, Some(1)).expect("stamp"),
            ExitStamp::Stamped
        );
        (db, row, first)
    }

    /// What `agent result --row` reports for `row` when the daemon only still
    /// lists the first session's tombstone.
    fn row_result(db: &Db, row: i64) -> (String, ResultStatus, Option<serde_json::Value>) {
        let tombstone = thegn_svc::control::SessionInfo {
            id: "session-1".to_string(),
            exited_at_ms: Some(1),
            exit_code: Some(1),
            ..Default::default()
        };
        let (session, run) = row_result_target(db, row).expect("row target");
        let roster = status_from_sessions(&[tombstone], &session);
        let (status, evidence) =
            dispatch_run_evidence(db, &run, &session, roster).expect("row evidence");
        (session, status, evidence)
    }

    #[tokio::test]
    async fn quota_retry_rebinds_the_tracked_row_to_the_retry_session() {
        use thegn_core::store::NotificationStore;
        let _state = IsolatedState::new();
        let (db, row, first) = quota_exited_row();
        let reserved = reserve_quota_retry(&db, row, "session-1")
            .expect("reserve")
            .expect("the first run still owns the row");
        let held = db.get_dispatch(row).expect("read").expect("row");
        assert_eq!(held.status, AgentDispatchStatus::Spawning);
        assert!(
            held.session_id.is_none(),
            "the dead session is not advertised"
        );
        assert_eq!((held.exit_code, held.exited_at_ms), (None, None));

        let mut launcher = FakeRetryLauncher::new(row, "session-2");
        let retry = start_quota_retry(&mut launcher, Some(reserved), "backend-b")
            .await
            .expect("retry");
        assert!(launcher.pending_checked, "the row was inspected mid-open");
        assert!(launcher.killed.is_empty());

        // The row, the JSON identities and the close all name the retry run.
        let published = retry.dispatch_run.clone().expect("published run");
        assert_eq!(retry.info.id, "session-2");
        assert_eq!(retry.tracked_session, "session-2");
        assert_eq!(published.session_id, "session-2");
        assert_eq!(published.run_gen, first.run_gen + 2);
        assert_eq!(
            db.dispatch_run_ref(row).expect("run"),
            Some(published.clone()),
            "the returned run is the row's run"
        );
        let running = db.get_dispatch(row).expect("read").expect("row");
        assert_eq!(running.status, AgentDispatchStatus::Running);
        assert!(
            running.artifact_path.is_none(),
            "a plain row keeps its NULL artifact path"
        );

        assert_eq!(
            close_tracked_row(&db, row, "session-1", Some(1)).expect("stale close"),
            TrackedClose::Kept(AgentDispatchStatus::Running),
            "the dead first session cannot close the row"
        );
        assert_eq!(
            close_tracked_row(&db, row, &retry.tracked_session, Some(0)).expect("close"),
            TrackedClose::Closed(AgentDispatchStatus::Done)
        );

        // `agent result --row` follows the retry and reports its exit.
        let (session, status, evidence) = row_result(&db, row);
        assert_eq!(session, "session-2");
        assert_eq!(status, ResultStatus::Exited(Some(0)));
        let evidence = evidence.expect("the row still names the retry run");
        assert_eq!(evidence["session"], "session-2");
        assert_eq!(evidence["run_generation"], published.run_gen);
        assert_eq!(evidence["status"], "done");
    }

    #[tokio::test]
    async fn quota_retry_exit_is_persisted_against_the_retry_run() {
        use thegn_core::store::NotificationStore;
        let _state = IsolatedState::new();
        let (db, row, _first) = quota_exited_row();
        let reserved = reserve_quota_retry(&db, row, "session-1")
            .expect("reserve")
            .expect("reserved");
        let mut launcher = FakeRetryLauncher::new(row, "session-2");
        let retry = start_quota_retry(&mut launcher, Some(reserved), "backend-b")
            .await
            .expect("retry");
        // The old exit stamp did not survive into the replacement run.
        let fresh = db.get_dispatch(row).expect("read").expect("row");
        assert_eq!((fresh.exit_code, fresh.exited_at_ms), (None, None));

        // The retry exited before anything stamped it, and its tombstone is
        // gone: the close is the only durable record of the exit.
        assert_eq!(
            close_tracked_row(&db, row, &retry.tracked_session, Some(7)).expect("close"),
            TrackedClose::Closed(AgentDispatchStatus::Failed)
        );
        let closed = db.get_dispatch(row).expect("read").expect("row");
        assert_eq!(closed.exit_code, Some(7));
        assert!(closed.exited_at_ms.is_some());
        let (session, status, _) = row_result(&db, row);
        assert_eq!(session, "session-2");
        assert_eq!(status, ResultStatus::Exited(Some(7)));
    }

    #[test]
    fn a_stale_quota_retry_publication_cannot_overwrite_a_newer_reservation() {
        use thegn_core::store::NotificationStore;
        let _state = IsolatedState::new();
        let db = Db::open_memory().expect("db");
        let row = running_tracked_row(&db, "session-1");
        let stale = reserve_quota_retry(&db, row, "session-1")
            .expect("reserve")
            .expect("reserved");
        // A supervisor publishes another run on the reservation, and a second
        // quota retry reserves that run again while the first open is pending.
        let other = db
            .publish_dispatch_reserved_run(&stale, "session-x")
            .expect("publish")
            .expect("the reservation was still ours");
        assert_eq!(other.session_id, "session-x");
        let newer = reserve_quota_retry(&db, row, "session-x")
            .expect("reserve")
            .expect("second reservation");

        assert!(
            db.publish_dispatch_reserved_run(&stale, "session-2")
                .expect("publish")
                .is_none(),
            "the stale open lost its reservation"
        );
        let held = db.get_dispatch(row).expect("read").expect("row");
        assert_eq!(held.status, AgentDispatchStatus::Spawning);
        assert!(held.session_id.is_none());
        assert_eq!(db.dispatch_run_ref(row).expect("run"), Some(newer.clone()));

        let published = db
            .publish_dispatch_reserved_run(&newer, "session-3")
            .expect("publish")
            .expect("the newer reservation publishes");
        assert_eq!(published.session_id, "session-3");
    }

    #[tokio::test]
    async fn quota_retry_open_failure_settles_the_reservation() {
        use thegn_core::store::NotificationStore;
        let _state = IsolatedState::new();
        let (db, row, _first) = quota_exited_row();
        let reserved = reserve_quota_retry(&db, row, "session-1")
            .expect("reserve")
            .expect("reserved");
        let mut launcher = FakeRetryLauncher::new(row, "session-2");
        launcher.open_fails = true;
        let error = start_quota_retry(&mut launcher, Some(reserved), "backend-b")
            .await
            .map(|_| ())
            .expect_err("the open failed");
        assert!(format!("{error:#}").contains("daemon refused the open"));
        let read = db.get_dispatch(row).expect("read").expect("row");
        assert_eq!(read.status, AgentDispatchStatus::Failed);
    }

    #[tokio::test]
    async fn quota_retry_publication_loss_stops_the_replacement_and_says_so() {
        use thegn_core::store::NotificationStore;
        let _state = IsolatedState::new();
        let (db, row, _first) = quota_exited_row();
        let reserved = reserve_quota_retry(&db, row, "session-1")
            .expect("reserve")
            .expect("reserved");
        let mut launcher = FakeRetryLauncher::new(row, "session-2");
        launcher.during_open = Some(Box::new(move || {
            let db = Db::open().expect("db");
            db.set_dispatch_status_checked(
                row,
                AgentDispatchStatus::Spawning,
                AgentDispatchStatus::Failed,
                None,
            )
            .expect("human verdict");
        }));
        let error = start_quota_retry(&mut launcher, Some(reserved), "backend-b")
            .await
            .map(|_| ())
            .expect_err("the publication lost");
        let message = format!("{error:#}");
        assert!(message.contains("changed while the quota retry was opening"));
        assert!(message.contains("session-2 was stopped"), "{message}");
        assert_eq!(launcher.killed, vec!["session-2".to_string()]);
        let read = db.get_dispatch(row).expect("read").expect("row");
        assert_eq!(read.status, AgentDispatchStatus::Failed, "the verdict wins");
        assert!(read.session_id.as_deref().is_none_or(str::is_empty));
    }

    #[tokio::test]
    async fn quota_retry_reports_a_failed_teardown_and_keeps_the_session_id() {
        let _state = IsolatedState::new();
        let (db, row, _first) = quota_exited_row();
        let reserved = reserve_quota_retry(&db, row, "session-1")
            .expect("reserve")
            .expect("reserved");
        let mut launcher = FakeRetryLauncher::new(row, "session-2");
        launcher.kill_fails = true;
        launcher.during_open = Some(Box::new(move || {
            let db = Db::open().expect("db");
            db.set_dispatch_status_checked(
                row,
                AgentDispatchStatus::Spawning,
                AgentDispatchStatus::Failed,
                None,
            )
            .expect("human verdict");
        }));
        let error = start_quota_retry(&mut launcher, Some(reserved), "backend-b")
            .await
            .map(|_| ())
            .expect_err("the publication lost");
        let message = format!("{error:#}");
        assert!(message.contains("failed"), "{message}");
        assert!(message.contains("may still be running"), "{message}");
        assert!(!message.contains("was stopped"), "{message}");
        let note = db
            .dispatch_notes(row, None, 0)
            .expect("notes")
            .last()
            .expect("recovery note")
            .text
            .clone();
        assert!(note.contains("session-2"), "{note}");
        assert!(note.contains("may still be running"), "{note}");
    }

    #[tokio::test]
    async fn quota_retry_confirmation_failure_keeps_the_published_identity() {
        use thegn_core::store::NotificationStore;
        let _state = IsolatedState::new();
        let (db, row, _first) = quota_exited_row();
        let reserved = reserve_quota_retry(&db, row, "session-1")
            .expect("reserve")
            .expect("reserved");
        let mut launcher = FakeRetryLauncher::new(row, "session-2");
        launcher.confirm_fails = true;
        let error = start_quota_retry(&mut launcher, Some(reserved), "backend-b")
            .await
            .map(|_| ())
            .expect_err("the confirmation failed");
        assert!(format!("{error:#}").contains("session-2"));
        let run = db.dispatch_run_ref(row).expect("run").expect("row");
        assert_eq!(run.session_id, "session-2", "the opened session is tracked");
        let read = db.get_dispatch(row).expect("read").expect("row");
        assert_eq!(read.status, AgentDispatchStatus::Running);
        assert!(launcher.killed.is_empty());
    }

    #[test]
    fn quota_retry_reservation_refuses_a_newer_verdict() {
        use thegn_core::store::NotificationStore;
        let _state = IsolatedState::new();
        let db = Db::open_memory().expect("db");
        let row = running_tracked_row(&db, "session-2");
        let status = || db.get_dispatch(row).expect("read").expect("row").status;

        assert!(
            reserve_quota_retry(&db, row, "session-1")
                .expect("reserve")
                .is_none(),
            "the row was republished to another session"
        );
        assert_eq!(status(), AgentDispatchStatus::Running);

        db.set_dispatch_status_checked(
            row,
            AgentDispatchStatus::Running,
            AgentDispatchStatus::WaitingHuman,
            Some("parked: transport failure"),
        )
        .expect("park");
        assert!(
            reserve_quota_retry(&db, row, "session-2")
                .expect("reserve")
                .is_none(),
            "the row was parked"
        );
        assert_eq!(status(), AgentDispatchStatus::WaitingHuman);

        assert!(
            reserve_quota_retry(&db, 99, "session-1")
                .expect("reserve")
                .is_none(),
            "the row does not exist"
        );
    }

    #[test]
    fn quota_retry_settles_an_unopened_reservation_as_failed() {
        use thegn_core::store::NotificationStore;
        let _state = IsolatedState::new();
        let db = Db::open_memory().expect("db");
        let row = running_tracked_row(&db, "session-1");
        let run = reserve_quota_retry(&db, row, "session-1")
            .expect("reserve")
            .expect("reserved");
        assert!(settle_quota_retry(&db, &run, "could not start").expect("settle"));
        let read = db.get_dispatch(row).expect("read").expect("row exists");
        assert_eq!(read.status, AgentDispatchStatus::Failed);
        assert!(
            db.publish_dispatch_reserved_run(&run, "session-2")
                .expect("publish")
                .is_none()
        );
    }

    #[test]
    fn quota_retry_publish_loses_to_a_concurrent_verdict() {
        use thegn_core::store::NotificationStore;
        let _state = IsolatedState::new();
        let db = Db::open_memory().expect("db");
        let row = running_tracked_row(&db, "session-1");
        let reserved = reserve_quota_retry(&db, row, "session-1")
            .expect("reserve")
            .expect("reserved");
        db.set_dispatch_status_checked(
            row,
            AgentDispatchStatus::Spawning,
            AgentDispatchStatus::Failed,
            None,
        )
        .expect("human verdict");
        assert!(
            db.publish_dispatch_reserved_run(&reserved, "session-2")
                .expect("publish")
                .is_none()
        );
        let read = db.get_dispatch(row).expect("read").expect("row exists");
        assert_eq!(read.status, AgentDispatchStatus::Failed);
        assert!(read.session_id.as_deref().is_none_or(str::is_empty));
    }

    #[test]
    fn close_tracked_row_names_a_missing_row() {
        let _state = IsolatedState::new();
        let db = Db::open_memory().expect("db");
        let error = close_tracked_row(&db, 99, "session-1", Some(0))
            .expect_err("a row that does not exist is an error, not a silent no-op");
        assert!(format!("{error:#}").contains("no dispatch with id 99"));
    }

    #[test]
    fn close_result_folds_each_close_outcome() {
        let closed = close_result(Ok(TrackedClose::Closed(AgentDispatchStatus::Done)));
        assert_eq!(closed.status, Some("done"));
        assert_eq!(closed.note, None);
        assert_eq!(closed.line(759), "dispatch 759 done");
        assert_eq!(
            closed.json(),
            serde_json::json!({"status": "done", "note": null})
        );

        let kept = close_result(Ok(TrackedClose::Kept(AgentDispatchStatus::WaitingHuman)));
        assert_eq!(kept.status, None);
        let note = kept.note.as_deref().expect("kept note");
        assert!(note.contains("waiting_human"), "note says what won: {note}");
        assert!(
            kept.line(759)
                .starts_with("[agent run: dispatch 759 left untouched:")
        );

        let failed = close_result(Err(anyhow::anyhow!("database locked")));
        assert_eq!(failed.status, None);
        assert_eq!(failed.note.as_deref(), Some("database locked"));
        assert_eq!(
            failed.line(759),
            "[agent run: dispatch 759 left untouched: database locked]"
        );
    }

    /// What the fake daemon does with an attach.
    #[derive(Clone, Copy)]
    enum FakeAttach {
        /// Greets, sends a snapshot and drops the stream.
        Drop,
        /// Greets, sends a snapshot and the session's exit code.
        Exit(i32),
        /// Refuses the upgrade.
        Refuse,
    }

    /// One listing of the fake daemon; `None` hangs.
    type FakeRoster = Option<Vec<thegn_svc::control::SessionInfo>>;

    /// A TCP control server serving only the roster and the attach stream; a
    /// snapshot request hangs. `attaches[n]` scripts the n-th attach (the last
    /// one repeats) and `roster(n)` answers the n-th listing. Dropping the task
    /// drops the server.
    async fn fake_daemon(
        attaches: Vec<FakeAttach>,
        roster: impl Fn(usize) -> FakeRoster + Send + Sync + 'static,
    ) -> (
        thegn_svc::control::client::ControlClient,
        tokio::task::JoinHandle<()>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use axum::extract::ws::{Message, WebSocketUpgrade};
        use axum::response::IntoResponse as _;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use thegn_core::control_wire::{EventFrame, Hello, PROTO_VERSION};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake daemon");
        let addr = listener.local_addr().expect("fake daemon address");
        let attached = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&attached);
        let listed = AtomicUsize::new(0);
        let roster = Arc::new(move || roster(listed.fetch_add(1, Ordering::SeqCst)));
        let attaches = Arc::new(attaches);
        let app = axum::Router::new()
            .route(
                "/v1/sessions",
                axum::routing::get(move || {
                    let sessions = roster();
                    async move {
                        if sessions.is_none() {
                            std::future::pending::<()>().await;
                        }
                        axum::Json(serde_json::json!({ "sessions": sessions }))
                    }
                }),
            )
            .route(
                "/v1/sessions/{session}/snapshot",
                axum::routing::get(std::future::pending::<axum::http::StatusCode>),
            )
            .route(
                "/v1/sessions/{session}/attach",
                axum::routing::get(move |upgrade: WebSocketUpgrade| {
                    let n = seen.fetch_add(1, Ordering::SeqCst);
                    let step = attaches[n.min(attaches.len() - 1)];
                    async move {
                        if matches!(step, FakeAttach::Refuse) {
                            return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
                        }
                        upgrade.on_upgrade(move |mut socket| async move {
                            let mut frames = vec![
                                EventFrame::Hello(Hello {
                                    proto: PROTO_VERSION,
                                    proto_min: PROTO_VERSION,
                                    proto_max: PROTO_VERSION,
                                    server: "fake daemon".into(),
                                    features: Vec::new(),
                                    scopes: Vec::new(),
                                    limits: Box::default(),
                                }),
                                EventFrame::PaneSnapshot {
                                    session: "s1".into(),
                                    seq: 0,
                                    cols: 80,
                                    rows: 24,
                                    bytes: format!("attach {n}\r\n").into_bytes(),
                                },
                            ];
                            if let FakeAttach::Exit(code) = step {
                                frames.push(EventFrame::SessionExit {
                                    session: "s1".into(),
                                    code: Some(code),
                                });
                            }
                            for frame in frames {
                                if socket
                                    .send(Message::Binary(frame.encode().into()))
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                        })
                    }
                }),
            );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve fake daemon");
        });
        let client = thegn_svc::control::client::ControlClient::new(
            thegn_svc::control::client::ControlAddr::Tcp {
                addr: addr.to_string(),
                token: "fixture".into(),
            },
        );
        (client, server, attached)
    }

    fn roster_session(exit: Option<i32>) -> thegn_svc::control::SessionInfo {
        thegn_svc::control::SessionInfo {
            id: "s1".into(),
            exited_at_ms: exit.map(|_| 1),
            exit_code: exit,
            ..Default::default()
        }
    }

    const FAST_REATTACH: ReattachPolicy = ReattachPolicy {
        first: Duration::from_millis(10),
        max: Duration::from_millis(40),
        grace: Duration::from_millis(200),
    };

    /// No pid is ever this large.
    const DEAD_OWNER: ProcessIdentity = ProcessIdentity {
        pid: 0x7fff_ffff,
        start_ticks: None,
    };

    fn live_owner() -> ProcessIdentity {
        ProcessIdentity {
            pid: std::process::id(),
            start_ticks: None,
        }
    }

    /// A client of a local socket nobody listens on.
    fn missing_socket(dir: &std::path::Path) -> ControlClient {
        ControlClient::new(ControlAddr::Unix(dir.join("missing.sock")))
    }

    /// Wait for "s1" with the fast policy.
    async fn observe_s1(
        client: &ControlClient,
        owner: Option<ProcessIdentity>,
        timeout: Duration,
    ) -> super::Observation {
        observe_until_exit(client, owner, "s1", timeout, false, FAST_REATTACH).await
    }

    // THE-4635: any stream end used to leave the wait loop for good.
    #[tokio::test]
    async fn wait_reattaches_after_a_dropped_stream_and_returns_the_real_exit_code() {
        let (client, server, attached) =
            fake_daemon(vec![FakeAttach::Drop, FakeAttach::Exit(7)], |_| {
                Some(vec![roster_session(None)])
            })
            .await;
        let seen = observe_s1(&client, None, Duration::from_secs(30)).await;
        server.abort();
        assert_eq!(seen.status, WaitStatus::Exited(Some(7)));
        assert_eq!(seen.cause, None);
        assert_eq!(attached.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(
            output_tail(&seen.output),
            "attach 1",
            "the reattach snapshot replaces the output instead of repeating it"
        );
    }

    #[tokio::test]
    async fn an_exit_while_detached_is_kept_when_its_snapshot_stalls() {
        let (client, server, _) = fake_daemon(vec![FakeAttach::Drop, FakeAttach::Refuse], |n| {
            Some(vec![roster_session((n > 1).then_some(3))])
        })
        .await;
        let seen = observe_s1(&client, None, Duration::from_secs(2)).await;
        server.abort();
        assert_eq!(seen.status, WaitStatus::Exited(Some(3)));
        assert_eq!(output_tail(&seen.output), "attach 0", "the buffered tail");
    }

    #[tokio::test]
    async fn wait_with_a_live_session_and_no_stream_is_a_plain_timeout() {
        let (client, server, _) = fake_daemon(vec![FakeAttach::Refuse], |_| {
            Some(vec![roster_session(None)])
        })
        .await;
        let seen = observe_s1(&client, None, Duration::from_millis(300)).await;
        server.abort();
        assert_eq!(seen.status, WaitStatus::Timeout);
    }

    // A listing can hide a live session, so only the owner's death is a loss.
    #[tokio::test]
    async fn an_unlisted_session_is_daemon_lost_only_if_its_owner_died() {
        for (owner, expected) in [
            (Some(DEAD_OWNER), WaitStatus::DaemonLost),
            (Some(live_owner()), WaitStatus::Unreachable),
            (None, WaitStatus::Unreachable),
        ] {
            let (client, server, _) =
                fake_daemon(vec![FakeAttach::Drop], |_| Some(Vec::new())).await;
            let started = std::time::Instant::now();
            let seen = observe_s1(&client, owner, Duration::from_secs(60)).await;
            server.abort();
            assert_eq!(seen.status, expected, "{owner:?}");
            assert!(started.elapsed() >= FAST_REATTACH.grace);
            assert!(started.elapsed() < Duration::from_secs(60));
            assert_eq!(process_exit_code(seen.status), crate::cmd::EXIT_RETRYABLE);
        }
    }

    #[tokio::test]
    async fn wait_survives_a_roster_gap_shorter_than_the_grace() {
        let (client, server, _) = fake_daemon(vec![FakeAttach::Drop, FakeAttach::Exit(0)], |n| {
            Some(if n == 0 {
                Vec::new()
            } else {
                vec![roster_session(None)]
            })
        })
        .await;
        let seen = observe_s1(&client, Some(DEAD_OWNER), Duration::from_secs(30)).await;
        server.abort();
        assert_eq!(seen.status, WaitStatus::Exited(Some(0)));
    }

    #[tokio::test]
    async fn a_missing_listener_is_daemon_lost_only_if_the_owner_died() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = missing_socket(dir.path());
        let seen = observe_s1(&local, Some(DEAD_OWNER), Duration::from_secs(60)).await;
        assert_eq!(seen.status, WaitStatus::DaemonLost);
        assert!(seen.cause.is_some());

        // A socket path can vanish under a live daemon, and a refused remote
        // address may be a dropped tunnel: keep trying until the deadline, and
        // never claim that the agent died.
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("reserve port");
            listener.local_addr().expect("address").port()
        };
        let remote = ControlClient::new(ControlAddr::Tcp {
            addr: format!("127.0.0.1:{port}"),
            token: "fixture".into(),
        });
        let timeout = FAST_REATTACH.grace * 3;
        let alive = Some(live_owner());
        for (client, owner) in [(&local, alive), (&local, None), (&remote, None)] {
            let started = std::time::Instant::now();
            let seen = observe_s1(client, owner, timeout).await;
            assert_eq!(seen.status, WaitStatus::Unreachable, "{owner:?}");
            assert!(started.elapsed() >= timeout, "retried until the deadline");
            assert!(seen.cause.is_some());
            assert_eq!(process_exit_code(seen.status), crate::cmd::EXIT_RETRYABLE);
        }
    }

    // However long the outage, a confirmed loss never becomes an unknown exit.
    #[tokio::test(start_paused = true)]
    async fn a_confirmed_loss_stays_daemon_lost_after_the_tombstone_ttl() {
        let ttl = Duration::from_millis(
            u64::try_from(crate::daemon::tombstone::TOMBSTONE_TTL_MS).expect("positive ttl"),
        );
        let dir = tempfile::tempdir().expect("tempdir");
        let policy = ReattachPolicy {
            grace: ttl * 2,
            ..ReattachPolicy::DEFAULT
        };
        let client = missing_socket(dir.path());
        let started = tokio::time::Instant::now();
        let seen =
            observe_until_exit(&client, Some(DEAD_OWNER), "s1", ttl * 10, false, policy).await;
        assert_eq!(seen.status, WaitStatus::DaemonLost);
        assert!(started.elapsed() > ttl);
        assert_eq!(process_exit_code(seen.status), crate::cmd::EXIT_RETRYABLE);
    }

    #[tokio::test]
    async fn a_deadline_inside_the_grace_is_inconclusive() {
        // First missed just before the deadline.
        let dir = tempfile::tempdir().expect("tempdir");
        let client = missing_socket(dir.path());
        let seen = observe_s1(&client, Some(DEAD_OWNER), FAST_REATTACH.grace / 4).await;
        assert_eq!(seen.status, WaitStatus::Unreachable);
        assert!(seen.cause.is_some());

        // Missed once, then the listing stalls until the deadline.
        let (client, server, _) =
            fake_daemon(vec![FakeAttach::Drop], |n| (n == 0).then(Vec::new)).await;
        let seen = observe_s1(&client, Some(DEAD_OWNER), FAST_REATTACH.grace * 3).await;
        server.abort();
        assert_eq!(seen.status, WaitStatus::Unreachable);
        assert_eq!(process_exit_code(seen.status), crate::cmd::EXIT_RETRYABLE);
    }

    #[test]
    fn a_recorded_exit_code_counts_only_for_the_waited_session() {
        let db = Db::open_memory().expect("db");
        let row = running_tracked_row(&db, "s1");
        assert_eq!(recorded_exit_code(&db, row, "s1").expect("read"), None);
        let run = db
            .dispatch_run_ref(row)
            .expect("read run")
            .expect("run exists");
        db.stamp_dispatch_exit(&run, Some(7)).expect("stamp exit");
        assert_eq!(recorded_exit_code(&db, row, "s1").expect("read"), Some(7));
        assert_eq!(recorded_exit_code(&db, row, "other").expect("read"), None);
    }

    #[test]
    fn lost_waits_name_the_error_and_session() {
        let mut obj = serde_json::json!({ "session": "s1", "row": 4 });
        let message = wait_lost_message(WaitStatus::DaemonLost, "s1", Some("refused\x1b[2J"))
            .expect("message");
        assert!(message.contains("s1") && message.contains("did not finish"));
        assert!(!message.contains("may still be running"));
        assert!(!message.contains('\x1b'));
        add_wait_lost_json(&mut obj, WaitStatus::DaemonLost, Some(&message));
        assert_eq!(obj["error"], "daemon_lost");
        assert_eq!(obj["session"], "s1");
        assert_eq!(obj["row"], 4);

        let message = wait_lost_message(WaitStatus::Unreachable, "s1", None).expect("message");
        assert!(message.contains("may still be running"));
        add_wait_lost_json(&mut obj, WaitStatus::Unreachable, Some(&message));
        assert_eq!(obj["error"], "daemon_unreachable");

        for status in [WaitStatus::Timeout, WaitStatus::Exited(Some(1))] {
            assert_eq!(wait_lost_message(status, "s1", None), None);
            let mut obj = serde_json::json!({});
            add_wait_lost_json(&mut obj, status, None);
            assert_eq!(obj, serde_json::json!({}));
        }
    }

    #[test]
    fn a_lost_daemon_closes_the_tracked_row_so_a_retry_is_admitted() {
        use thegn_core::store::NotificationStore;
        let db = Db::open_memory().expect("db");
        let row = running_tracked_row(&db, "s1");
        assert_eq!(
            close_lost_row(&db, row, "other").expect("fenced close"),
            TrackedClose::Kept(AgentDispatchStatus::Running),
            "a republished session keeps its row"
        );
        assert_eq!(
            close_lost_row(&db, row, "s1").expect("close"),
            TrackedClose::Closed(AgentDispatchStatus::Failed)
        );
        let read = db.get_dispatch(row).expect("read").expect("row exists");
        assert_eq!(read.exited_at_ms, None);
    }

    /// A registered worktree whose environment is a Fly machine.
    fn fly_worktree(state: &IsolatedState) -> (Config, String) {
        let (wt, root) = worktree_fixture(state);
        let cfg: Config = toml::from_str(
            "[env.vm]\nplacement = \"provider\"\n[env.vm.provider]\nprovider = \"fly\"\n",
        )
        .expect("config parses");
        let db = Db::open().expect("db");
        db.put_worktree(
            "wt",
            &root.to_string_lossy(),
            &wt,
            "branch",
            Some(&thegn_core::remote::GitLoc::provider_db_string(
                &["fly".into()],
                "/workspace",
            )),
            None,
        )
        .expect("register worktree");
        db.set_worktree_env(&wt, "vm").expect("bind env");
        (cfg, wt)
    }

    // No listener is no proof that no session is left: a live daemon's socket
    // path can vanish. Parking the machine then would kill its sessions.
    #[tokio::test]
    async fn an_unconfirmed_owner_loss_leaves_the_machine_running() {
        let state = IsolatedState::new();
        let (cfg, wt) = fly_worktree(&state);
        let client = missing_socket(state.root());
        let outcome = stop_after_run(&cfg, &client, &wt, "s1", true, false)
            .await
            .expect("a refused stop is reported");
        assert!(!outcome.ok);
        let error = outcome.error.expect("reason");
        assert!(error.contains("left running"), "{error}");
    }

    #[tokio::test]
    async fn an_unreachable_daemon_still_leaves_the_stop_intent() {
        let state = IsolatedState::new();
        let (cfg, wt) = fly_worktree(&state);
        let client = missing_socket(state.root());
        let outcome = record_stop_after_exit(&cfg, &client, &wt, "s1").await;
        assert!(matches!(outcome, Some(StopAfterExit::Recorded)));
        assert_eq!(
            Db::open()
                .expect("db")
                .get_ui_state(STOP_AFTER_EXIT_SCOPE, &stop_intent_key(&wt))
                .expect("intent"),
            Some("s1".to_string())
        );
    }
}
