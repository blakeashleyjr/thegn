//! The SSH job runner: a `SelectedRunner` that builds and tests on a remote
//! builder the host reaches over ssh.
//!
//! A sandboxed agent has no ssh key; thegn, the host, does. The agent asks for
//! a typed recipe and thegn does the rest, in four plain steps:
//!
//! 1. **Transport.** The worktree's snapshot (the exact bytes the job pinned,
//!    see `stage`) becomes one git commit in a private local stage repo, is
//!    `git push --no-verify`ed to a bare repo on the builder, and the builder's
//!    work tree for this project and runner is reset to exactly that commit
//!    (unchanged files keep their timestamps, so cargo stays incremental).
//!    Nothing is rsynced from a dirty tree.
//! 2. **Capacity.** A FIFO queue of files on the builder (`scripts::admit`)
//!    holds at most `max_heavy` jobs running at once, across every thegn
//!    process, so two agents cannot compile at the same time on a small box.
//!    Once admitted, the builder's free RAM, free disk and load are read
//!    (`scripts::gate`) against the configured floors; a builder below a floor
//!    refuses the job with `NotStarted`, and nothing runs locally.
//! 3. **Execution.** The recipe runs detached in its own process group with a
//!    pidfile and a log; thegn polls with short bounded ssh calls, so a dropped
//!    connection loses nothing. When contact is lost for good the job is left
//!    running, and `SshSelectedRunner::attach` (`thegn job attach`) resumes it
//!    from the attempt file kept on this machine.
//! 4. **Receipt.** The exit status and the tail of the log come back; a cancel
//!    or deadline kills the remote process group.
//!
//! Every ssh call goes through [`SshTarget::ssh_base`], so `-J` jump hosts,
//! `-F`, `-i` and ControlMaster sharing behave as for every other thegn ssh
//! call.

mod exec;
pub mod scripts;
mod stage;
#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use thegn_core::config::EnvBuilderConfig;
use thegn_core::remote::{SshTarget, ssh_remote_command};
use thegn_core::util::sh_join;
use thegn_job_spec::MAX_SELECTED_LOG_BYTES;

use crate::selected_job::{
    Digest, ExactCommitSource, Recipe, RunnerRefusal, SelectedCancel, SelectedCompletion,
    SelectedJobResult, SelectedRunner,
};
use crate::sprites::job::{DirSnapshot, SnapshotSource};
use exec::ExecOut;

/// Output buffered from one ssh call (a log tail plus a few header lines).
const EXEC_CAP: usize = 256 * 1024;
/// Consecutive failed polls tolerated before the outcome is called unproven.
const MAX_EXEC_FAILURES: u32 = 5;
/// How long a launched job may stay without a pid before it is called lost.
const START_GRACE: Duration = Duration::from_secs(60);
/// Attempt files with a recorded outcome are deleted after this long (the
/// builder drops finished run directories after three days).
const RECORDED_ATTEMPT_AGE: Duration = Duration::from_secs(7 * 86_400);
/// Attempt files without an outcome are deleted after this long, far past the
/// longest job deadline.
const PENDING_ATTEMPT_AGE: Duration = Duration::from_secs(30 * 86_400);

/// Where this machine keeps SSH attempts, one directory per project.
pub fn attempts_root() -> PathBuf {
    thegn_core::util::xdg_state_home()
        .join("thegn")
        .join("ssh-jobs")
}

/// Intervals and limits. The defaults suit a LAN builder; tests shrink them.
#[derive(Debug, Clone)]
pub struct Timing {
    /// Between status polls of a running job.
    pub poll: Duration,
    /// Between admission polls of a queued job.
    pub queue_poll: Duration,
    /// Limit on one short ssh exec (poll, admit, prepare, clean).
    pub exec_timeout: Duration,
    /// Limit on the launch exec (checkout plus start).
    pub launch_timeout: Duration,
    /// Limit on the git push.
    pub push_timeout: Duration,
    /// Limit on the kill exec (it waits up to ten seconds for a clean stop).
    pub kill_timeout: Duration,
    /// The remote log is rotated when it exceeds this many bytes.
    pub log_cap: u64,
    /// Bytes of log kept when it rotates.
    pub log_keep: u64,
    /// How long polls of a running job may keep failing before thegn gives up
    /// on it (a Wi-Fi blip must not orphan a long build).
    pub lost_contact: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            poll: Duration::from_secs(2),
            queue_poll: Duration::from_secs(2),
            exec_timeout: Duration::from_secs(45),
            launch_timeout: Duration::from_secs(120),
            push_timeout: Duration::from_secs(900),
            kill_timeout: Duration::from_secs(40),
            log_cap: 8 * 1024 * 1024,
            log_keep: 1024 * 1024,
            lost_contact: Duration::from_secs(120),
        }
    }
}

/// What the runner needs to know about one SSH builder and one project.
#[derive(Debug, Clone)]
pub struct SshRunnerSpec {
    /// The `[env.<name>]` this builder comes from.
    pub env: String,
    /// The ledger- and path-safe project key (lowercase alphanumerics, dashes).
    pub project: String,
    /// The builder, including its jump host, config and identity.
    pub target: SshTarget,
    /// Heavy recipes that may run at once on the builder (at least 1).
    pub max_heavy: u32,
    /// The worktree whose snapshot is built.
    pub root: PathBuf,
}

/// Resource floors a builder must meet before an admitted job may start. A
/// zero floor is not checked; all zero (the default) checks nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct BuilderLimits {
    min_free_ram_kib: u64,
    min_free_disk_kib: u64,
    max_load: f64,
}

impl BuilderLimits {
    /// Floors from the `[env.<name>.jobs]` settings: RAM and disk in MiB, load
    /// as a one-minute load average.
    pub fn new(min_free_ram_mib: u64, min_free_disk_mib: u64, max_load: f64) -> Self {
        Self {
            min_free_ram_kib: min_free_ram_mib.saturating_mul(1024),
            min_free_disk_kib: min_free_disk_mib.saturating_mul(1024),
            max_load,
        }
    }

    /// True when at least one floor is set, so the builder must be read.
    pub fn is_active(&self) -> bool {
        self.min_free_ram_kib > 0 || self.min_free_disk_kib > 0 || self.max_load > 0.0
    }

    /// The reason `reading` breaks a floor, or `None` when the job may start.
    /// A figure that could not be read counts as broken under its floor: the
    /// gate fails closed rather than guess.
    pub fn refusal(&self, reading: &GateReading) -> Option<String> {
        if self.min_free_ram_kib > 0 {
            match reading.free_ram_kib {
                None => return Some("free RAM is unknown".to_owned()),
                Some(kib) if kib < self.min_free_ram_kib => {
                    return Some(format!(
                        "free RAM {} MiB is below the {} MiB floor",
                        kib / 1024,
                        self.min_free_ram_kib / 1024
                    ));
                }
                Some(_) => {}
            }
        }
        if self.min_free_disk_kib > 0 {
            match reading.free_disk_kib {
                None => return Some("free disk is unknown".to_owned()),
                Some(kib) if kib < self.min_free_disk_kib => {
                    return Some(format!(
                        "free disk {} MiB is below the {} MiB floor; {}",
                        kib / 1024,
                        self.min_free_disk_kib / 1024,
                        EnvBuilderConfig::DISK_REMEDY
                    ));
                }
                Some(_) => {}
            }
        }
        if self.max_load > 0.0 {
            match reading.load1 {
                None => return Some("the load average is unknown".to_owned()),
                Some(load) if load >= self.max_load => {
                    return Some(format!(
                        "load average {load:.2} is at or above the {:.2} ceiling",
                        self.max_load
                    ));
                }
                Some(_) => {}
            }
        }
        None
    }
}

/// What `scripts::gate` reported. Each figure is `None` when the builder did
/// not print it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GateReading {
    pub free_ram_kib: Option<u64>,
    pub free_disk_kib: Option<u64>,
    pub load1: Option<f64>,
}

/// A KiB figure from the gate probe; an unparseable figure reads as unknown.
fn parse_kib(raw: &str) -> Option<u64> {
    raw.trim().parse().ok()
}

impl GateReading {
    /// Parse the `scripts::gate` reply. An unparseable figure reads as unknown.
    pub fn parse(stdout: &str) -> Self {
        let mut reading = Self::default();
        for line in stdout.lines() {
            let line = line.trim();
            if let Some(kib) = line.strip_prefix("FREE_RAM_KB ") {
                reading.free_ram_kib = parse_kib(kib);
            } else if let Some(kib) = line.strip_prefix("FREE_KB ") {
                reading.free_disk_kib = parse_kib(kib);
            } else if let Some(load) = line.strip_prefix("LOAD1 ") {
                reading.load1 = load.trim().parse::<f64>().ok().filter(|v| v.is_finite());
            }
        }
        reading
    }
}

/// The runner. Cheap to build: it holds no connection.
#[derive(Debug, Clone)]
pub struct SshSelectedRunner {
    alias: String,
    project: String,
    target_key: String,
    target: SshTarget,
    max_heavy: usize,
    root: PathBuf,
    ssh_program: String,
    git_program: String,
    stage_dir: PathBuf,
    attempt_dir: PathBuf,
    timing: Timing,
    limits: BuilderLimits,
    builder_config: Option<EnvBuilderConfig>,
    exact_source: Option<ExactCommitSource>,
}

/// The job-spec alias of an SSH env: `ssh-<env>` with the env name reduced to
/// lowercase alphanumerics and single dashes.
pub fn alias_for_env(env: &str) -> String {
    format!("ssh-{}", slug(env))
}

fn slug(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out.truncate(64);
    out
}

fn safe_word(value: &str, what: &str) -> Result<(), String> {
    if value.is_empty()
        || value.starts_with('-')
        || value
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control() || matches!(ch, '\'' | '"' | '\\'))
    {
        return Err(format!("{what} {value:?} is not usable as an ssh argument"));
    }
    Ok(())
}

static JOB_SEQ: AtomicU64 = AtomicU64::new(0);

/// A job id that sorts by submission time, so queue order is arrival order.
fn new_job_id(now_ms: i64) -> String {
    format!(
        "{:020}-{:x}-{:x}",
        now_ms.max(0),
        std::process::id(),
        JOB_SEQ.fetch_add(1, Ordering::SeqCst)
    )
}

/// The durable identity needed to inspect a remote SSH job after its caller
/// loses the launch, poll, or stop acknowledgement.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SshAttempt {
    attempt_id: String,
    runner: String,
    project: String,
    target: SshTarget,
    target_key: String,
    remote_id: String,
    recipe: Recipe,
    source: Digest,
    outcome: Option<String>,
    /// The job's `--deadline`, so an attach keeps the same limit.
    #[serde(default)]
    deadline_secs: Option<u64>,
    /// When that limit runs out, in Unix milliseconds.
    #[serde(default)]
    deadline_at_ms: Option<i64>,
    /// Why thegn asked the builder to stop the job, saved before asking: the
    /// remote `cancelled` marker alone does not say.
    #[serde(default)]
    stop_reason: Option<StopReason>,
}

/// Why thegn stopped a job's process group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum StopReason {
    Cancel,
    Deadline,
    /// The job ended or never started without an exit status; thegn only
    /// swept up after it.
    Dead,
}

impl StopReason {
    /// The completion a confirmed stop proves, and the receipt note for it.
    fn verdict(self) -> (SelectedCompletion, &'static str) {
        match self {
            Self::Cancel => (SelectedCompletion::Cancelled, ""),
            Self::Deadline => (SelectedCompletion::TimedOut, ""),
            Self::Dead => (
                SelectedCompletion::Indeterminate,
                "thegn: the job ended without an exit status",
            ),
        }
    }
}

/// An attempt id has the shape `new_job_id` gives it; anything else is never
/// turned into a path or a remote argument.
fn is_attempt_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && !id.starts_with('-')
        && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

/// The completion an attempt file's `outcome` records.
fn recorded_completion(outcome: &str) -> Option<SelectedCompletion> {
    match outcome.split_once(':') {
        Some(("exited", code)) => code.parse().ok().map(SelectedCompletion::Exited),
        Some(("signalled", signal)) => signal.parse().ok().map(SelectedCompletion::Signalled),
        None if outcome == "cancelled" => Some(SelectedCompletion::Cancelled),
        None if outcome == "timed-out" => Some(SelectedCompletion::TimedOut),
        _ => None,
    }
}

/// Best-effort removal of old attempt files in one project's directory.
fn prune_attempts(dir: &std::path::Path, now: SystemTime) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let Some(age) = entry
            .metadata()
            .ok()
            .filter(std::fs::Metadata::is_file)
            .and_then(|meta| meta.modified().ok())
            .and_then(|modified| now.duration_since(modified).ok())
        else {
            continue;
        };
        let expired = age >= PENDING_ATTEMPT_AGE
            || (age >= RECORDED_ATTEMPT_AGE
                && std::fs::read(&path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<SshAttempt>(&bytes).ok())
                    .is_some_and(|attempt| attempt.outcome.is_some()));
        if expired && let Err(error) = std::fs::remove_file(&path) {
            tracing::debug!(%error, path = %path.display(), "ssh job: cannot prune an attempt");
        }
    }
}

impl SshSelectedRunner {
    /// Build the runner, refusing a spec whose host, jump host, project or
    /// capacity cannot be used.
    pub fn new(spec: SshRunnerSpec) -> Result<Self, String> {
        safe_word(&spec.target.host, "ssh host")?;
        if let Some(jump) = &spec.target.jump_host {
            safe_word(jump, "ssh jump host")?;
        }
        if spec.project.is_empty()
            || !spec
                .project
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(format!("project key {:?} is not path-safe", spec.project));
        }
        if spec.max_heavy == 0 {
            return Err("max_heavy must be at least 1".to_owned());
        }
        let env_slug = slug(&spec.env);
        if env_slug.is_empty() {
            return Err(format!("env name {:?} has no letter or digit", spec.env));
        }
        Ok(Self {
            alias: alias_for_env(&spec.env),
            target_key: format!("{}-{env_slug}", spec.project),
            stage_dir: thegn_core::util::thegn_dir()
                .join("jobs")
                .join("ssh-stage")
                .join(format!("{}.git", spec.project)),
            attempt_dir: attempts_root().join(&spec.project),
            project: spec.project,
            target: spec.target,
            max_heavy: spec.max_heavy as usize,
            root: spec.root,
            ssh_program: "ssh".to_owned(),
            git_program: "git".to_owned(),
            timing: Timing::default(),
            limits: BuilderLimits::default(),
            builder_config: None,
            exact_source: None,
        })
    }

    /// Rebuild the runner that launched `attempt_id` from its attempt file
    /// under `root` ([`attempts_root`]), with no configuration needed. It is
    /// for [`attach`](Self::attach): it has no worktree to submit.
    pub fn from_attempt(root: &std::path::Path, attempt_id: &str) -> anyhow::Result<Self> {
        if !is_attempt_id(attempt_id) {
            anyhow::bail!("{attempt_id:?} is not an SSH attempt id");
        }
        let unknown = || {
            anyhow::anyhow!(
                "no SSH attempt {attempt_id} on this machine under {}",
                root.display()
            )
        };
        let entries = match std::fs::read_dir(root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(unknown()),
            Err(error) => return Err(error.into()),
        };
        let file = format!("{attempt_id}.json");
        for entry in entries {
            let dir = entry?.path();
            let path = dir.join(&file);
            if !path.is_file() {
                continue;
            }
            let attempt: SshAttempt = serde_json::from_slice(&std::fs::read(&path)?)?;
            if attempt.attempt_id != attempt_id
                || attempt.remote_id != attempt_id
                || dir.file_name() != Some(std::ffi::OsStr::new(&attempt.project))
            {
                anyhow::bail!(
                    "the attempt file {} does not match its name",
                    path.display()
                );
            }
            let env = attempt
                .runner
                .strip_prefix("ssh-")
                .unwrap_or(&attempt.runner)
                .to_owned();
            let mut runner = Self::new(SshRunnerSpec {
                env,
                project: attempt.project,
                target: attempt.target,
                max_heavy: 1,
                root: PathBuf::new(),
            })
            .map_err(|why| anyhow::anyhow!("the attempt's builder cannot be used: {why}"))?;
            runner.target_key = attempt.target_key;
            runner.attempt_dir = dir;
            return Ok(runner);
        }
        Err(unknown())
    }

    /// Resume an attempt from its run files on the builder and return its
    /// receipt and `--deadline` seconds. A recorded outcome is returned as is.
    /// A job still running is followed like a fresh one: a cancel or its
    /// original deadline stops it, and lost contact leaves it running.
    pub fn attach(
        &self,
        attempt_id: &str,
        cancel: &SelectedCancel,
    ) -> anyhow::Result<(SelectedJobResult, u64)> {
        if !is_attempt_id(attempt_id) {
            anyhow::bail!("{attempt_id:?} is not an SSH attempt id");
        }
        let attempt = self.load_attempt(attempt_id)?;
        if attempt.outcome.as_deref() == Some("refused") {
            anyhow::bail!("attempt {attempt_id} never started: the builder refused it");
        }
        let deadline_secs = attempt.deadline_secs.unwrap_or_default();
        let polled = self.poll(attempt_id);
        if let Some(recorded) = attempt.outcome.as_deref().and_then(recorded_completion) {
            let (tail, truncated) = match &polled {
                Some(polled) if polled.state != RunState::Missing => polled.log(),
                _ => (
                    "thegn: the builder's log could not be read\n".to_owned(),
                    false,
                ),
            };
            let result = self.attempt_receipt(
                attempt_id,
                attempt.recipe,
                &attempt.source,
                recorded,
                tail,
                truncated,
            );
            return Ok((result, deadline_secs));
        }
        // The deadline bounds a job that is (or may be) still running; one that
        // already ended reports what happened, however late the attach is.
        let ended = polled
            .as_ref()
            .is_some_and(|p| !matches!(p.state, RunState::Starting | RunState::Running));
        let remaining = match attempt.deadline_at_ms {
            Some(at) if !ended => Duration::from_millis(
                u64::try_from(at.saturating_sub(thegn_core::util::now_ms())).unwrap_or(0),
            ),
            _ => Duration::MAX,
        };
        let (result, stopped) = self.follow(
            attempt.recipe,
            &attempt.source,
            attempt_id,
            remaining,
            cancel,
        );
        if stopped && result.completion != SelectedCompletion::Indeterminate {
            self.clean(attempt_id);
        }
        Ok((result, deadline_secs))
    }

    /// Use other `ssh` and `git` executables (tests point these at scripts).
    #[must_use]
    pub fn with_programs(mut self, ssh: impl Into<String>, git: impl Into<String>) -> Self {
        self.ssh_program = ssh.into();
        self.git_program = git.into();
        self
    }

    #[must_use]
    pub fn with_stage_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.stage_dir = dir.into();
        self
    }

    /// Store attempts under an explicit directory (tests and operators).
    #[must_use]
    pub fn with_attempt_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.attempt_dir = dir.into();
        self
    }

    /// Bind admission and staging to one committed tree instead of the current worktree.
    #[must_use]
    pub fn with_exact_commit_source(mut self, source: ExactCommitSource) -> Self {
        self.exact_source = Some(source);
        self
    }

    #[must_use]
    pub fn with_timing(mut self, timing: Timing) -> Self {
        self.timing = timing;
        self
    }

    /// Set the builder's resource floors, checked once a job is admitted.
    #[must_use]
    pub fn with_limits(mut self, limits: BuilderLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Apply the checked-in SSH builder resource policy.
    #[must_use]
    pub fn with_builder_config(mut self, config: EnvBuilderConfig) -> Self {
        self.builder_config = Some(config);
        self
    }

    /// The runner alias a job spec selects it by.
    pub fn alias(&self) -> &str {
        &self.alias
    }

    pub fn max_heavy(&self) -> usize {
        self.max_heavy
    }

    /// The full local argv of one remote script run: `ssh <base> <host> --
    /// <sh -c script args>`.
    pub fn remote_argv(&self, script: &str, args: &[String]) -> Vec<String> {
        self.script_argv(self.ssh_prefix(), script, args)
    }

    /// [`SshSelectedRunner::remote_argv`] behind another ssh prefix.
    fn script_argv(&self, mut argv: Vec<String>, script: &str, args: &[String]) -> Vec<String> {
        argv.push(self.target.host.clone());
        argv.push("--".to_owned());
        let mut remote = vec![
            "sh".to_owned(),
            "-c".to_owned(),
            script.to_owned(),
            "thegn-ssh-job".to_owned(),
        ];
        remote.extend(args.iter().cloned());
        argv.push(ssh_remote_command(&sh_join(&remote)));
        argv
    }

    fn ssh_prefix(&self) -> Vec<String> {
        let mut argv = self.target.ssh_base(true);
        argv[0] = self.ssh_program.clone();
        argv
    }

    /// The push URL: the builder's bare repo, relative to its home directory.
    pub fn push_url(&self) -> String {
        format!(
            "{}:{}/repos/{}.git",
            self.target.host,
            scripts::REMOTE_DIR,
            self.project
        )
    }

    /// The local argv that pushes `commit` to the builder as the job's ref.
    pub fn push_argv(&self, commit: &str, job: &str) -> Vec<String> {
        vec![
            self.git_program.clone(),
            "--git-dir".to_owned(),
            self.stage_dir.display().to_string(),
            "push".to_owned(),
            "--quiet".to_owned(),
            "--no-verify".to_owned(),
            format!("--receive-pack={}", scripts::receive_pack()),
            self.push_url(),
            format!("{commit}:refs/thegn/jobs/{job}"),
        ]
    }

    /// `GIT_SSH_COMMAND` for the push: the same ssh prefix every call uses.
    pub fn push_ssh_command(&self) -> String {
        sh_join(&self.ssh_prefix())
    }

    fn exec(
        &self,
        script: &str,
        args: &[String],
        timeout: Duration,
    ) -> Result<ExecOut, exec::ExecError> {
        Self::exec_argv(&self.remote_argv(script, args), timeout)
    }

    fn exec_argv(argv: &[String], timeout: Duration) -> Result<ExecOut, exec::ExecError> {
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..]);
        exec::run_bounded(cmd, timeout, EXEC_CAP)
    }

    /// The local argv of [`SshSelectedRunner::health_probe`]. The probe runs
    /// unattended, so it must never expose the local ssh agent to the host. The
    /// last `-a` and `-S` on the command line win over the ssh config, the
    /// target's extra args and every `-o`: no agent forwarding, and a
    /// connection of its own rather than a shared master that may forward.
    fn health_probe_argv(&self) -> Vec<String> {
        let mut prefix = self.ssh_prefix();
        prefix.extend(["-a".to_owned(), "-Snone".to_owned()]);
        self.script_argv(prefix, thegn_core::remote_health::PROBE_SCRIPT, &[])
    }

    /// Probe the builder for `thegn doctor`, judged against the disk floor a
    /// job would be refused under.
    pub fn check(&self) -> CheckReport {
        let report = match self.exec(&scripts::check(), &[], self.timing.exec_timeout) {
            Ok(out) if out.ok() => CheckReport::parse(&out.stdout_text()),
            Ok(out) => CheckReport::unreachable(out.failure()),
            Err(error) => CheckReport::unreachable(error.to_string()),
        };
        CheckReport {
            disk_floor_kb: self.disk_floor_kib(),
            ..report
        }
    }

    /// The strictest configured free-disk floor, KiB (0 = none).
    fn disk_floor_kib(&self) -> u64 {
        let config = self
            .builder_config
            .as_ref()
            .map_or(0, |config| config.min_free_disk_mib.saturating_mul(1024));
        self.limits.min_free_disk_kib.max(config)
    }

    /// Run the read-only health probe
    /// ([`thegn_core::remote_health::PROBE_SCRIPT`]) on the host: its exit code
    /// and stdout, or why ssh gave neither within `deadline`. An `Err` means the
    /// host was not reached (ssh itself exits 255). It never forwards
    /// the ssh agent, whatever the target is set to. Blocking.
    pub fn health_probe(&self, deadline: Duration) -> Result<(i32, String), String> {
        let out = Self::exec_argv(&self.health_probe_argv(), deadline)
            .map_err(|error| error.to_string())?;
        match out.code {
            Some(code) if !out.timed_out && code != 255 => Ok((code, out.stdout_text())),
            _ => Err(out.failure()),
        }
    }

    fn receipt(
        &self,
        recipe: Recipe,
        source: &Digest,
        completion: SelectedCompletion,
        log_tail: String,
        truncated: bool,
    ) -> SelectedJobResult {
        SelectedJobResult {
            attempt_id: None,
            runner: self.alias.clone(),
            recipe,
            source: source.clone(),
            completion,
            log_tail,
            truncated,
        }
    }

    fn attempt_receipt(
        &self,
        attempt_id: &str,
        recipe: Recipe,
        source: &Digest,
        completion: SelectedCompletion,
        log_tail: String,
        truncated: bool,
    ) -> SelectedJobResult {
        let mut result = self.receipt(recipe, source, completion, log_tail, truncated);
        result.attempt_id = Some(attempt_id.to_owned());
        result
    }

    fn save_attempt(&self, attempt: &SshAttempt) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.attempt_dir)?;
        thegn_core::fsperm::ensure_private_dir(&self.attempt_dir)?;
        let mut directory = self.attempt_dir.as_path();
        loop {
            thegn_core::fsperm::sync_parent_dir(directory)?;
            match directory.parent() {
                Some(parent) if parent != directory => directory = parent,
                _ => break,
            }
        }
        let bytes = serde_json::to_vec_pretty(attempt)?;
        // Through the directory handle (THE-523), not a re-resolved path.
        thegn_core::fsperm::open_private_dir(&self.attempt_dir)?
            .write_owner_only_atomic(&format!("{}.json", attempt.attempt_id), &bytes)?;
        Ok(())
    }

    fn load_attempt(&self, attempt_id: &str) -> anyhow::Result<SshAttempt> {
        let path = self.attempt_dir.join(format!("{attempt_id}.json"));
        Ok(serde_json::from_slice(&std::fs::read(path)?)?)
    }

    fn finalize_attempt(&self, job: &str, completion: SelectedCompletion) -> anyhow::Result<()> {
        let outcome = match completion {
            SelectedCompletion::Exited(code) => format!("exited:{code}"),
            SelectedCompletion::Cancelled => "cancelled".to_owned(),
            SelectedCompletion::TimedOut => "timed-out".to_owned(),
            SelectedCompletion::Signalled(signal) => format!("signalled:{signal}"),
            SelectedCompletion::Indeterminate => return Ok(()),
        };
        self.mark_attempt(job, &outcome)
    }

    fn mark_attempt(&self, job: &str, outcome: &str) -> anyhow::Result<()> {
        let mut attempt = self.load_attempt(job)?;
        if attempt.outcome.is_none() {
            attempt.outcome = Some(outcome.to_owned());
            self.save_attempt(&attempt)?;
        }
        Ok(())
    }

    fn push(&self, commit: &str, job: &str) -> Result<(), RunnerRefusal> {
        let argv = self.push_argv(commit, job);
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .env("GIT_SSH_COMMAND", self.push_ssh_command())
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        let out = exec::run_bounded(cmd, self.timing.push_timeout, EXEC_CAP)
            .map_err(|error| not_started(format!("cannot run git push: {error}")))?;
        if out.ok() {
            Ok(())
        } else {
            Err(not_started(format!(
                "cannot push the job's commit to the builder: {}",
                out.failure()
            )))
        }
    }

    fn poll(&self, job: &str) -> Option<Polled> {
        let args = [
            self.project.clone(),
            job.to_owned(),
            self.timing.log_cap.to_string(),
            self.timing.log_keep.to_string(),
            MAX_SELECTED_LOG_BYTES.to_string(),
        ];
        let out = self
            .exec(&scripts::poll(), &args, self.timing.exec_timeout)
            .ok()?;
        out.ok().then(|| Polled::parse(&out.stdout))?
    }

    /// Save why the job is about to be stopped and return the reason that
    /// stands: a job already found dead cannot be cancelled or timed out later.
    fn record_stop(&self, job: &str, reason: StopReason) -> StopReason {
        let saved = self.load_attempt(job).and_then(|mut attempt| {
            if attempt.stop_reason == Some(StopReason::Dead) {
                return Ok(StopReason::Dead);
            }
            attempt.stop_reason = Some(reason);
            self.save_attempt(&attempt)?;
            Ok(reason)
        });
        saved.unwrap_or_else(|error| {
            tracing::error!(%error, job, "ssh job: could not persist the stop reason");
            reason
        })
    }

    fn stop(&self, job: &str) -> bool {
        let args = [self.project.clone(), job.to_owned()];
        match self.exec(&scripts::kill(), &args, self.timing.kill_timeout) {
            Ok(out) if out.ok() => true,
            Ok(out) => {
                tracing::debug!(job, reason = %out.failure(), "ssh job: stop was not confirmed");
                false
            }
            Err(error) => {
                tracing::debug!(%error, job, "ssh job: remote kill did not run");
                false
            }
        }
    }

    fn clean(&self, job: &str) {
        let args = [self.project.clone(), job.to_owned()];
        if let Err(error) = self.exec(&scripts::clean(), &args, self.timing.exec_timeout) {
            tracing::debug!(%error, job, "ssh job: remote clean did not run");
        }
    }

    /// Wait in the FIFO queue until `max_heavy` or fewer jobs are ahead.
    fn wait_admitted(
        &self,
        job: &str,
        wait: Duration,
        cancel: &SelectedCancel,
    ) -> Result<Admission, RunnerRefusal> {
        let started = Instant::now();
        let args = [job.to_owned(), self.max_heavy.to_string()];
        let mut failures = 0;
        loop {
            if cancel.is_cancelled() {
                return Ok(Admission::Cancelled);
            }
            if started.elapsed() >= wait {
                return Err(not_started(format!(
                    "waited {}s in the builder's queue without a free slot (max_heavy = {})",
                    wait.as_secs(),
                    self.max_heavy
                )));
            }
            match self.exec(&scripts::admit(), &args, self.timing.exec_timeout) {
                Ok(out) if out.ok() => {
                    failures = 0;
                    let text = out.stdout_text();
                    if text.lines().any(|line| line.trim() == "ADMIT") {
                        return Ok(Admission::Admitted);
                    }
                    if text.lines().any(|line| line.trim() == "LOST") {
                        return Err(not_started(
                            "the job's queue entry expired while it waited".to_owned(),
                        ));
                    }
                }
                other => {
                    failures += 1;
                    if failures >= MAX_EXEC_FAILURES {
                        let why = match other {
                            Ok(out) => out.failure(),
                            Err(error) => error.to_string(),
                        };
                        return Err(not_started(format!("the builder is unreachable: {why}")));
                    }
                }
            }
            nap(self.timing.queue_poll, cancel);
        }
    }

    /// Read the builder's free RAM, disk and load, and refuse the admitted job
    /// when a configured floor is broken. A failed read refuses too.
    fn check_resources(&self) -> Result<(), RunnerRefusal> {
        let out = self
            .exec(&scripts::gate(), &[], self.timing.exec_timeout)
            .map_err(|error| not_started(format!("cannot run ssh: {error}")))?;
        if !out.ok() {
            return Err(not_started(format!(
                "the builder's resources could not be read: {}",
                out.failure()
            )));
        }
        let reading = GateReading::parse(&out.stdout_text());
        if let Some(why) = self.limits.refusal(&reading) {
            return Err(not_started(format!("the builder refused the job: {why}")));
        }
        if let Some(config) = &self.builder_config {
            let load1_milli = reading.load1.map(|load| (load * 1000.0).round() as u32);
            let sample = thegn_core::host_probe::Headroom {
                cpus: 1,
                mem_total_kb: reading.free_ram_kib.unwrap_or(0),
                mem_available_kb: reading.free_ram_kib.unwrap_or(0),
                load1_milli: load1_milli.unwrap_or(0),
                load1_available: load1_milli.is_some(),
                disk_free_bytes: reading.free_disk_kib.unwrap_or(0).saturating_mul(1024),
                disk_free_available: reading.free_disk_kib.is_some(),
                containers_running: 0,
            };
            if let Some(why) = config.refusal(&sample) {
                return Err(not_started(format!("the builder refused the job: {why}")));
            }
        }
        Ok(())
    }

    /// Follow a launched job to a terminal state.
    fn follow(
        &self,
        recipe: Recipe,
        source: &Digest,
        job: &str,
        deadline: Duration,
        cancel: &SelectedCancel,
    ) -> (SelectedJobResult, bool) {
        let started = Instant::now();
        let mut failures = 0u32;
        let mut failing_since: Option<Instant> = None;
        let mut last: Option<Polled> = None;
        let resume = format!("resume with `thegn job attach {job}`");
        let finish = |completion: SelectedCompletion, polled: Option<&Polled>, note: &str| {
            let (mut tail, truncated) = polled.map_or((String::new(), false), Polled::log);
            if !note.is_empty() {
                if !tail.is_empty() && !tail.ends_with('\n') {
                    tail.push('\n');
                }
                tail.push_str(note);
                tail.push('\n');
            }
            if completion != SelectedCompletion::Indeterminate
                && let Err(error) = self.finalize_attempt(job, completion)
            {
                tracing::error!(%error, job, "ssh job: could not persist terminal receipt");
                return self.attempt_receipt(
                    job,
                    recipe,
                    source,
                    SelectedCompletion::Indeterminate,
                    format!("{tail}thegn: terminal result could not be persisted; {resume}\n"),
                    truncated,
                );
            }
            self.attempt_receipt(job, recipe, source, completion, tail, truncated)
        };
        loop {
            if cancel.is_cancelled() {
                let reason = self.record_stop(job, StopReason::Cancel);
                let stopped = self.stop(job);
                let polled = self.poll(job).or(last);
                if let Some(polled) = polled.as_ref()
                    && polled.state == RunState::Exited
                {
                    if let Some(code) = polled.exit {
                        return (
                            finish(SelectedCompletion::Exited(code), Some(polled), ""),
                            true,
                        );
                    }
                    return (
                        finish(
                            SelectedCompletion::Indeterminate,
                            Some(polled),
                            &format!("thegn: exit status is unproven; {resume}"),
                        ),
                        true,
                    );
                }
                if stopped
                    || polled
                        .as_ref()
                        .is_some_and(|p| p.state == RunState::Cancelled)
                {
                    let (completion, note) = reason.verdict();
                    return (finish(completion, polled.as_ref(), note), true);
                }
                return (
                    finish(
                        SelectedCompletion::Indeterminate,
                        polled.as_ref(),
                        &format!("thegn: cancellation is unconfirmed; {resume}"),
                    ),
                    stopped,
                );
            }
            if started.elapsed() >= deadline {
                let reason = self.record_stop(job, StopReason::Deadline);
                let stopped = self.stop(job);
                let polled = self.poll(job).or(last);
                if let Some(polled) = polled.as_ref()
                    && polled.state == RunState::Exited
                {
                    if let Some(code) = polled.exit {
                        return (
                            finish(SelectedCompletion::Exited(code), Some(polled), ""),
                            true,
                        );
                    }
                    return (
                        finish(
                            SelectedCompletion::Indeterminate,
                            Some(polled),
                            &format!("thegn: exit status is unproven; {resume}"),
                        ),
                        true,
                    );
                }
                if stopped
                    || polled
                        .as_ref()
                        .is_some_and(|p| p.state == RunState::Cancelled)
                {
                    let (completion, note) = reason.verdict();
                    return (finish(completion, polled.as_ref(), note), true);
                }
                return (
                    finish(
                        SelectedCompletion::Indeterminate,
                        polled.as_ref(),
                        &format!("thegn: deadline stop is unconfirmed; {resume}"),
                    ),
                    stopped,
                );
            }
            match self.poll(job) {
                None => {
                    failures += 1;
                    let since = *failing_since.get_or_insert_with(Instant::now);
                    if failures >= MAX_EXEC_FAILURES && since.elapsed() >= self.timing.lost_contact
                    {
                        // Never kill on lost contact: the build survives a
                        // sleep or a network drop, and `attach` picks it up.
                        return (
                            finish(
                                SelectedCompletion::Indeterminate,
                                last.as_ref(),
                                &format!(
                                    "thegn: lost contact with the builder; the job was left \
                                     running; {resume}"
                                ),
                            ),
                            false,
                        );
                    }
                }
                Some(polled) => {
                    failures = 0;
                    failing_since = None;
                    match polled.state {
                        RunState::Exited => {
                            if let Some(code) = polled.exit {
                                return (
                                    finish(SelectedCompletion::Exited(code), Some(&polled), ""),
                                    true,
                                );
                            }
                            return (
                                finish(
                                    SelectedCompletion::Indeterminate,
                                    Some(&polled),
                                    &format!("thegn: exit status is unproven; {resume}"),
                                ),
                                true,
                            );
                        }
                        RunState::Dead => {
                            self.record_stop(job, StopReason::Dead);
                            let stopped = self.stop(job);
                            return (
                                finish(
                                    SelectedCompletion::Indeterminate,
                                    Some(&polled),
                                    "thegn: the builder process ended without an exit status",
                                ),
                                stopped,
                            );
                        }
                        RunState::Missing => {
                            // No stop: there is no pid to kill, and `kill`
                            // would recreate the run directory.
                            return (
                                finish(
                                    SelectedCompletion::Indeterminate,
                                    last.as_ref(),
                                    "thegn: the builder lost the job's run directory",
                                ),
                                false,
                            );
                        }
                        RunState::Cancelled => {
                            let reason = self.load_attempt(job).ok().and_then(|a| a.stop_reason);
                            let (completion, note) = reason.map_or(
                                (
                                    SelectedCompletion::Indeterminate,
                                    "thegn: the job was stopped, but why was not recorded",
                                ),
                                StopReason::verdict,
                            );
                            return (finish(completion, Some(&polled), note), true);
                        }
                        RunState::Starting if started.elapsed() > START_GRACE => {
                            self.record_stop(job, StopReason::Dead);
                            let stopped = self.stop(job);
                            return (
                                finish(
                                    SelectedCompletion::Indeterminate,
                                    Some(&polled),
                                    "thegn: the job never reported a process id",
                                ),
                                stopped,
                            );
                        }
                        RunState::Starting | RunState::Running => {}
                    }
                    last = Some(polled);
                }
            }
            nap(self.timing.poll, cancel);
        }
    }
}

enum Admission {
    Admitted,
    Cancelled,
}

/// What a launch reply proves.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LaunchOutcome {
    Started,
    /// The launcher refused before starting anything.
    Refused(String),
    /// The recipe may or may not have started.
    Unproven,
}

fn launch_outcome(ok: bool, timed_out: bool, stdout: &str) -> LaunchOutcome {
    if ok && stdout.lines().any(|line| line.starts_with("STARTED ")) {
        return LaunchOutcome::Started;
    }
    if timed_out {
        return LaunchOutcome::Unproven;
    }
    // `launch-failed: pid` means the detached start was attempted but no pid
    // appeared in time, so it may still have started.
    match stdout
        .lines()
        .find(|line| line.starts_with("launch-failed: "))
    {
        Some(line) if line.trim_end() != "launch-failed: pid" => {
            LaunchOutcome::Refused(line.trim_end().to_owned())
        }
        _ => LaunchOutcome::Unproven,
    }
}

fn not_started(reason: String) -> RunnerRefusal {
    RunnerRefusal::NotStarted(reason)
}

/// Sleep up to `total`, waking early on a cancel.
fn nap(total: Duration, cancel: &SelectedCancel) {
    let end = Instant::now() + total;
    while !cancel.is_cancelled() {
        let now = Instant::now();
        if now >= end {
            return;
        }
        std::thread::sleep((end - now).min(Duration::from_millis(100)));
    }
}

/// Removes the job's remote leftovers (queue entry, ref, checkout) when the
/// submission ends before the job launched.
struct PendingJob<'a> {
    runner: &'a SshSelectedRunner,
    job: String,
    armed: bool,
}

impl Drop for PendingJob<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.runner.clean(&self.job);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunState {
    Starting,
    Running,
    Exited,
    Cancelled,
    Dead,
    Missing,
}

/// One parsed `scripts::poll` reply.
#[derive(Debug, Clone)]
struct Polled {
    state: RunState,
    exit: Option<i32>,
    size: u64,
    truncated: bool,
    tail: Vec<u8>,
}

impl Polled {
    fn parse(stdout: &[u8]) -> Option<Self> {
        let marker = b"\n---\n";
        let (head, tail) = match stdout.windows(marker.len()).position(|w| w == marker) {
            Some(at) => (&stdout[..at], stdout[at + marker.len()..].to_vec()),
            None => (stdout, Vec::new()),
        };
        let head = String::from_utf8_lossy(head);
        let mut polled = Polled {
            state: RunState::Missing,
            exit: None,
            size: 0,
            truncated: false,
            tail,
        };
        let mut saw_state = false;
        for line in head.lines() {
            let (key, value) = line.split_once(' ').unwrap_or((line, ""));
            match key {
                "STATE" => {
                    saw_state = true;
                    polled.state = match value.trim() {
                        "starting" => RunState::Starting,
                        "running" => RunState::Running,
                        "exited" => RunState::Exited,
                        "cancelled" => RunState::Cancelled,
                        "dead" => RunState::Dead,
                        _ => RunState::Missing,
                    };
                }
                "EXIT" => polled.exit = value.trim().parse().ok(),
                "SIZE" => polled.size = value.trim().parse().unwrap_or(0),
                "TRUNC" => polled.truncated = value.trim() == "1",
                _ => {}
            }
        }
        if !saw_state || (polled.state == RunState::Exited && polled.exit.is_none()) {
            None
        } else {
            Some(polled)
        }
    }

    /// The log tail as text, and whether earlier output is missing from it.
    fn log(&self) -> (String, bool) {
        (
            String::from_utf8_lossy(&self.tail).into_owned(),
            self.truncated || self.size > self.tail.len() as u64,
        )
    }
}

impl SshSelectedRunner {
    /// Submit the operator-owned lane verifier command against this runner's
    /// exact commit. This entry point is separate from `SelectedRunner::submit`
    /// so ordinary selected jobs remain restricted to the stock recipes.
    pub fn submit_verifier(
        &self,
        source: &ExactCommitSource,
        slice: crate::lane_verification::VerifierSlice,
        command: &str,
        tests: crate::lane_verification::TestScope,
        deadline: Duration,
        cancel: &SelectedCancel,
    ) -> Result<SelectedJobResult, RunnerRefusal> {
        if self.exact_source.as_ref().map(ExactCommitSource::commit) != Some(source.commit()) {
            return Err(RunnerRefusal::WrongSource);
        }
        let scope = match tests {
            crate::lane_verification::TestScope::None => "none",
            crate::lane_verification::TestScope::Affected => "affected",
            crate::lane_verification::TestScope::All => "all",
        };
        let slice = match slice {
            crate::lane_verification::VerifierSlice::Lanes => "lanes",
        };
        let argv = vec![
            "env".to_owned(),
            format!("THEGN_JOB_SLICE={slice}"),
            format!("THEGN_TEST_SCOPE={scope}"),
            "sh".to_owned(),
            "-c".to_owned(),
            command.to_owned(),
        ];
        let digest = source
            .capture()
            .and_then(|content| content.digest())
            .map_err(|error| not_started(format!("cannot capture verifier commit: {error:#}")))?;
        self.submit_with_argv(
            &self.alias,
            Recipe::CargoTest,
            &digest,
            deadline,
            cancel,
            &argv,
        )
        .map_err(|refusal| match refusal {
            RunnerRefusal::NotStarted(reason)
                if reason.starts_with("cannot run ssh:")
                    || reason.starts_with("the builder is not ready:") =>
            {
                RunnerRefusal::RunnerUnavailable(reason)
            }
            other => other,
        })
    }

    fn submit_with_argv(
        &self,
        runner_alias: &str,
        recipe: Recipe,
        source: &Digest,
        deadline: Duration,
        cancel: &SelectedCancel,
        command_argv: &[String],
    ) -> Result<SelectedJobResult, RunnerRefusal> {
        if runner_alias != self.alias {
            return Err(RunnerRefusal::WrongRunner);
        }
        let content = match &self.exact_source {
            Some(source) => source.capture(),
            None => DirSnapshot::new(&self.root).capture(),
        }
        .map_err(|error| not_started(format!("cannot snapshot the worktree: {error:#}")))?;
        let observed = content
            .digest()
            .map_err(|error| not_started(format!("cannot digest the worktree: {error:#}")))?;
        if &observed != source {
            return Err(RunnerRefusal::SourceMismatch {
                expected: source.clone(),
                observed,
            });
        }
        let cancelled = |this: &Self| {
            this.receipt(
                recipe,
                source,
                SelectedCompletion::Cancelled,
                String::new(),
                false,
            )
        };
        if cancel.is_cancelled() {
            return Ok(cancelled(self));
        }
        let now_ms = thegn_core::util::now_ms();
        let key: String = source.hash().chars().take(24).collect();
        let commit = stage::stage_commit(
            &self.git_program,
            &self.stage_dir,
            &key,
            &content,
            now_ms / 1000,
        )
        .map_err(|error| not_started(format!("cannot stage the job's commit: {error:#}")))?;
        let job = new_job_id(now_ms);

        let prepared = self
            .exec(
                &scripts::prepare(),
                std::slice::from_ref(&self.project),
                self.timing.exec_timeout,
            )
            .map_err(|error| not_started(format!("cannot run ssh: {error}")))?;
        if !prepared.ok() || !prepared.stdout_text().contains("thegn-ssh-ready") {
            let hint = if prepared.code == Some(255) {
                " (ssh could not connect; check the host, SSH configuration and network with \
                 `thegn doctor`)"
            } else {
                ""
            };
            return Err(not_started(format!(
                "the builder is not ready: {}{hint}",
                prepared.failure()
            )));
        }
        let mut pending = PendingJob {
            runner: self,
            job: job.clone(),
            armed: true,
        };
        self.push(&commit, &job)?;
        let queued = self
            .exec(
                &scripts::enqueue(),
                std::slice::from_ref(&job),
                self.timing.exec_timeout,
            )
            .map_err(|error| not_started(format!("cannot run ssh: {error}")))?;
        if !queued.ok() {
            return Err(not_started(format!(
                "cannot join the builder's queue: {}",
                queued.failure()
            )));
        }
        match self.wait_admitted(&job, deadline, cancel)? {
            Admission::Cancelled => return Ok(cancelled(self)),
            Admission::Admitted => {}
        }
        if self.limits.is_active()
            || self.builder_config.as_ref().is_some_and(|config| {
                config.min_free_ram_mib > 0 || config.min_free_disk_mib > 0 || config.max_load > 0.0
            })
        {
            self.check_resources()?;
        }

        let mut args = vec![
            self.project.clone(),
            job.clone(),
            commit,
            self.target_key.clone(),
        ];
        args.extend_from_slice(command_argv);
        let attempt = SshAttempt {
            attempt_id: job.clone(),
            runner: self.alias.clone(),
            project: self.project.clone(),
            target: self.target.clone(),
            target_key: self.target_key.clone(),
            remote_id: job.clone(),
            recipe,
            source: source.clone(),
            outcome: None,
            stop_reason: None,
            deadline_secs: Some(deadline.as_secs()),
            deadline_at_ms: Some(
                thegn_core::util::now_ms()
                    .saturating_add(i64::try_from(deadline.as_millis()).unwrap_or(i64::MAX)),
            ),
        };
        prune_attempts(&self.attempt_dir, SystemTime::now());
        self.save_attempt(&attempt)
            .map_err(|error| not_started(format!("cannot persist SSH attempt: {error:#}")))?;
        let launched = match self.exec(&scripts::launch(), &args, self.timing.launch_timeout) {
            Ok(launched) => launched,
            Err(exec::ExecError::Spawn(error)) => {
                // ssh never ran, so nothing started on the builder.
                if let Err(persist) = self.mark_attempt(&job, "refused") {
                    pending.armed = false;
                    return Ok(self.attempt_receipt(
                        &job,
                        recipe,
                        source,
                        SelectedCompletion::Indeterminate,
                        format!(
                            "thegn: ssh did not run, so nothing started, but that could not be \
                             recorded ({persist:#})\n"
                        ),
                        false,
                    ));
                }
                return Err(not_started(format!("cannot run ssh: {error}")));
            }
            Err(exec::ExecError::Supervision(error)) => {
                // The job may have started. Leave it, its queue slot and its
                // status files for `attach`.
                pending.armed = false;
                return Ok(self.attempt_receipt(
                    &job,
                    recipe,
                    source,
                    SelectedCompletion::Indeterminate,
                    format!(
                        "thegn: launch supervision failed ({error}); the job may have started; \
                         check it with `thegn job attach {job}`\n"
                    ),
                    false,
                ));
            }
        };
        let text = launched.stdout_text();
        match launch_outcome(launched.ok(), launched.timed_out, &text) {
            LaunchOutcome::Started => {}
            LaunchOutcome::Refused(why) => {
                if let Err(error) = self.mark_attempt(&job, "refused") {
                    pending.armed = false;
                    return Ok(self.attempt_receipt(
                        &job,
                        recipe,
                        source,
                        SelectedCompletion::Indeterminate,
                        format!(
                            "thegn: the builder refused to start the job, but that could not be \
                             recorded ({error:#})\n"
                        ),
                        false,
                    ));
                }
                return Err(not_started(format!(
                    "the builder could not start the job: {why}"
                )));
            }
            LaunchOutcome::Unproven => {
                // The recipe may have started: a lost reply is lost contact,
                // so leave it running for `attach`.
                pending.armed = false;
                let why = if launched.timed_out {
                    "timed out".to_owned()
                } else {
                    launched.failure()
                };
                return Ok(self.attempt_receipt(
                    &job,
                    recipe,
                    source,
                    SelectedCompletion::Indeterminate,
                    format!(
                        "thegn: the launch call failed ({why}); the job may have started; check \
                         it with `thegn job attach {job}`\n"
                    ),
                    false,
                ));
            }
        }
        pending.armed = false;
        let (result, stopped) = self.follow(recipe, source, &job, deadline, cancel);
        // Clean (release the slot and ref) only when the process is confirmed
        // gone and the outcome is proven; an indeterminate attempt keeps its
        // ref and status files for recovery.
        if stopped && result.completion != SelectedCompletion::Indeterminate {
            self.clean(&job);
        }
        Ok(result)
    }
}

impl SelectedRunner for SshSelectedRunner {
    fn exact_commit_identity(&self) -> Option<&str> {
        self.exact_source.as_ref().map(ExactCommitSource::commit)
    }

    fn submit(
        &self,
        runner_alias: &str,
        recipe: Recipe,
        source: &Digest,
        deadline: Duration,
        cancel: &SelectedCancel,
    ) -> Result<SelectedJobResult, RunnerRefusal> {
        let argv = recipe
            .argv()
            .iter()
            .map(|word| (*word).to_owned())
            .collect::<Vec<_>>();
        self.submit_with_argv(runner_alias, recipe, source, deadline, cancel, &argv)
    }
}

/// What `thegn doctor` learns about one SSH builder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckReport {
    pub reachable: bool,
    pub writable: bool,
    pub git: bool,
    pub cargo: bool,
    pub free_kb: Option<u64>,
    /// Idle minutes before a Mac builder sleeps; 0 is never, `None` unknown or
    /// not a Mac.
    pub sleep_min: Option<u64>,
    /// The configured free-disk floor, KiB; 0 when none is set.
    pub disk_floor_kb: u64,
    pub error: Option<String>,
}

impl CheckReport {
    fn unreachable(error: String) -> Self {
        Self {
            error: Some(error),
            ..Self::default()
        }
    }

    /// Parse the `scripts::check` reply.
    pub fn parse(stdout: &str) -> Self {
        let mut report = Self {
            reachable: true,
            ..Self::default()
        };
        for line in stdout.lines() {
            match line.trim() {
                "WRITABLE" => report.writable = true,
                "GIT" => report.git = true,
                "CARGO" => report.cargo = true,
                other => {
                    if let Some(kb) = other.strip_prefix("FREE_KB ") {
                        // An unparseable figure reads as unknown, not as zero.
                        report.free_kb = kb.trim().parse().map(Some).unwrap_or_default();
                    } else if let Some(minutes) = other.strip_prefix("SLEEP_MIN ") {
                        report.sleep_min = minutes.trim().parse().map(Some).unwrap_or_default();
                    }
                }
            }
        }
        report
    }

    /// True when a job can run: reachable, writable, git present, and free
    /// disk at or above the configured floor.
    pub fn healthy(&self) -> bool {
        self.reachable && self.writable && self.git && self.disk_warning().is_none()
    }

    /// Why the builder misses its disk floor; `None` without a floor or when it
    /// is met. An unknown figure misses it, as it does at job admission.
    fn disk_warning(&self) -> Option<String> {
        if self.disk_floor_kb == 0 {
            return None;
        }
        let floor = self.disk_floor_kb / 1024;
        match self.free_kb {
            None => Some(format!(
                "disk NOT CHECKED against the {floor} MiB floor (jobs are refused)"
            )),
            Some(kb) if kb < self.disk_floor_kb => Some(format!(
                "disk LOW: below the {floor} MiB floor (jobs are refused)"
            )),
            Some(_) => None,
        }
    }

    /// The one doctor line for this builder.
    pub fn line(&self, env: &str, host: &str, max_heavy: u32) -> String {
        if !self.reachable {
            return format!(
                "ssh runner {env} ({host}): unreachable: {}",
                self.error.as_deref().unwrap_or("no reply")
            );
        }
        let repo = if self.writable {
            "bare repo writable"
        } else {
            "bare repo NOT writable"
        };
        let free = self.free_kb.map_or_else(
            || "free disk unknown".to_owned(),
            |kb| format!("{:.1} GiB free", kb as f64 / (1024.0 * 1024.0)),
        );
        let mut line =
            format!("ssh runner {env} ({host}): reachable, {repo}, {free}, max_heavy {max_heavy}");
        if let Some(low) = self.disk_warning() {
            line.push_str(", ");
            line.push_str(&low);
        }
        if !self.git {
            line.push_str(", git MISSING");
        }
        if !self.cargo {
            line.push_str(", cargo not on PATH");
        }
        if let Some(minutes) = self.sleep_min.filter(|minutes| *minutes > 0) {
            line.push_str(&format!(
                ", WARNING: system sleep enabled (after {minutes} idle min; `sudo pmset -a sleep 0` disables it)"
            ));
        }
        line
    }
}
