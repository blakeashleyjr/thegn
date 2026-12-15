//! The Alt+W "new workspace" flow's non-loop halves: input classification
//! (path / URL / new-project), clone-by-URL, and the picker/clone request
//! routing. Workspace creation resolves on a blocking worker and seeds/prepares
//! through the DB-writer switch flow. Extracted from `run.rs` (god-file ratchet).

use anyhow::{Context, Result};
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use thegn_core::store::WorkspaceStore;

use crate::chrome::FrameModel;
use crate::menu::{self, MenuOverlay};

const MAX_PROGRESS_SEGMENT: usize = 512;
const CLONE_TOTAL_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const CLONE_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const CLONE_TERMINATE_GRACE: Duration = Duration::from_millis(300);
static CLONE_GENERATION: AtomicU64 = AtomicU64::new(0);
const MAX_CLASSIFICATION_JOBS: usize = 2;
static CLASSIFICATION_JOBS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
/// The running clone's cancel flag. `shutdown_clones` and
/// `next_clone_generation` raise it alongside the generation bump, so the
/// supervised `git clone` is terminated without polling the generation.
static CLONE_CANCEL: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);

struct CloneJob {
    generation: u64,
    url: String,
    dest: std::path::PathBuf,
    cfg: thegn_core::config::Config,
    tx: tokio::sync::mpsc::UnboundedSender<CloneEvent>,
    waker: termwiz::terminal::TerminalWaker,
}

#[derive(Default)]
struct CloneSupervisorState {
    running: bool,
    pending: Option<CloneJob>,
}

static CLONE_SUPERVISOR: OnceLock<Mutex<CloneSupervisorState>> = OnceLock::new();
static CLONE_SUPERVISOR_CHANGED: OnceLock<Condvar> = OnceLock::new();
#[cfg(test)]
static CLONE_GENERATION_TEST_LOCK: Mutex<()> = Mutex::new(());

fn clone_supervisor_state() -> &'static Mutex<CloneSupervisorState> {
    CLONE_SUPERVISOR.get_or_init(|| Mutex::new(CloneSupervisorState::default()))
}

fn clone_supervisor_changed() -> &'static Condvar {
    CLONE_SUPERVISOR_CHANGED.get_or_init(Condvar::new)
}

fn wait_for_clone_supervisor(
    state: &Mutex<CloneSupervisorState>,
    changed: &Condvar,
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    let mut state = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while state.running {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        let (next, result) = changed
            .wait_timeout(state, remaining)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state = next;
        if result.timed_out() && state.running {
            return false;
        }
    }
    true
}

pub(crate) fn shutdown_clones(timeout: Duration) -> bool {
    CLONE_GENERATION.fetch_add(1, Ordering::SeqCst);
    cancel_registered_clone();
    {
        let mut state = clone_supervisor_state()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pending = None;
    }
    wait_for_clone_supervisor(
        clone_supervisor_state(),
        clone_supervisor_changed(),
        timeout,
    )
}

fn next_clone_generation() -> u64 {
    let generation = CLONE_GENERATION
        .fetch_add(1, Ordering::SeqCst)
        .wrapping_add(1);
    cancel_registered_clone();
    generation
}

/// Raise the running clone's cancel flag, if one is registered. Called after
/// every generation bump, so a bump either finds the flag here or happened
/// before `CloneCancelRegistration::register` re-read the generation.
fn cancel_registered_clone() {
    let registered = CLONE_CANCEL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(flag) = registered.as_ref() {
        flag.store(true, Ordering::Release);
    }
}

/// The cancel flag of one clone job, registered in `CLONE_CANCEL` for the
/// job's lifetime and cleared on drop.
struct CloneCancelRegistration {
    flag: Arc<AtomicBool>,
}

impl CloneCancelRegistration {
    fn register(generation: u64) -> Self {
        let flag = Arc::new(AtomicBool::new(false));
        *CLONE_CANCEL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&flag));
        // A bump that landed before the flag was registered could not raise it;
        // the generation it left behind still says the job is stale.
        if !clone_event_is_current(generation, CLONE_GENERATION.load(Ordering::SeqCst)) {
            flag.store(true, Ordering::Release);
        }
        Self { flag }
    }

    fn flag(&self) -> &AtomicBool {
        &self.flag
    }
}

impl Drop for CloneCancelRegistration {
    fn drop(&mut self) {
        let mut registered = CLONE_CANCEL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if registered
            .as_ref()
            .is_some_and(|flag| Arc::ptr_eq(flag, &self.flag))
        {
            *registered = None;
        }
    }
}

fn clone_event_is_current(event_generation: u64, current_generation: u64) -> bool {
    event_generation == current_generation
}

fn send_clone_event_best_effort(
    tx: &tokio::sync::mpsc::UnboundedSender<CloneEvent>,
    event: CloneEvent,
) {
    if tx.send(event).is_err() {
        // The picker/loop may have gone away while the clone was running.
    }
}

fn wake_clone_loop_best_effort(waker: &termwiz::terminal::TerminalWaker) {
    if waker.wake().is_err() {
        // A wake pulse is only a nudge; the loop may already be shutting down.
    }
}

/// Clone bounds: `total` from spawn, and `idle` with no stderr byte read. The
/// idle clock starts at spawn, so a remote that never answers is caught by it
/// too (reported as "no response from remote" until real progress is seen).
#[derive(Clone, Copy)]
struct CloneLimits {
    total: Duration,
    idle: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloneStopReason {
    Cancelled,
    ConnectTimeout,
    IdleTimeout,
    TotalTimeout,
}

impl CloneStopReason {
    fn message(self) -> &'static str {
        match self {
            Self::Cancelled => "git clone cancelled",
            Self::ConnectTimeout => "git clone timed out (no response from remote)",
            Self::IdleTimeout => "git clone timed out (stalled)",
            Self::TotalTimeout => "git clone timed out",
        }
    }
}

/// How a supervised clone run ended, reduced to what picks a stop reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloneEndClass {
    LeaderExited,
    TimedOut,
    Cancelled,
}

/// Pure stop-reason mapping. An idle expiry before any meaningful remote
/// output (the `Cloning into` banner does not count) means the remote never
/// answered; after it, the transfer stalled. A timeout without idle expiry is
/// the total deadline.
fn clone_run_error(
    end: CloneEndClass,
    idle_expired: bool,
    activity_seen: bool,
) -> Option<CloneStopReason> {
    match end {
        CloneEndClass::LeaderExited => None,
        CloneEndClass::Cancelled => Some(CloneStopReason::Cancelled),
        CloneEndClass::TimedOut if idle_expired && !activity_seen => {
            Some(CloneStopReason::ConnectTimeout)
        }
        CloneEndClass::TimedOut if idle_expired => Some(CloneStopReason::IdleTimeout),
        CloneEndClass::TimedOut => Some(CloneStopReason::TotalTimeout),
    }
}

/// Map a finished clone run with `map_probe`'s precedence: spawn, supervise,
/// output limit, cancel/timeout, surviving group (fail closed), then the
/// leader's exit status.
fn map_clone_run(
    run: thegn_proc::Run,
    activity_seen: bool,
    staging: &std::path::Path,
) -> Result<()> {
    use thegn_proc::{End, GroupState, Leader};
    let class = match run.end {
        End::Spawn(error) => {
            return Err(error).with_context(|| format!("git clone into {}", staging.display()));
        }
        End::Supervise(error) => return Err(error).context("supervise git clone"),
        // Consume never ends a run; treated as an error should that change.
        End::OutputLimit(_) => anyhow::bail!("git clone output limit reached"),
        End::Cancelled => CloneEndClass::Cancelled,
        End::TimedOut => CloneEndClass::TimedOut,
        End::LeaderExited => CloneEndClass::LeaderExited,
    };
    if let Some(reason) = clone_run_error(class, run.idle_expired, activity_seen) {
        anyhow::bail!("{}", reason.message());
    }
    if run.group == GroupState::Survivors {
        anyhow::bail!("git clone process group did not exit");
    }
    match run.leader {
        Leader::Reaped(status) if status.success() => Ok(()),
        Leader::Reaped(_) => anyhow::bail!("git clone failed"),
        Leader::ReapFailed(error) => Err(error).context("reap git clone"),
        Leader::Detached | Leader::NotSpawned => anyhow::bail!("git clone was not reaped"),
    }
}

fn clone_group_is_confirmed_reaped(run: &thegn_proc::Run) -> bool {
    matches!(
        run.group,
        thegn_proc::GroupState::Drained | thegn_proc::GroupState::Terminated
    ) && matches!(&run.leader, thegn_proc::Leader::Reaped(_))
}

struct ProgressThrottle {
    min_interval: Duration,
    last_emit: Option<Instant>,
    pending: Option<String>,
}

impl ProgressThrottle {
    fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            last_emit: None,
            pending: None,
        }
    }

    fn offer(&mut self, line: String, now: Instant) -> Option<String> {
        self.pending = Some(line);
        let ready = self
            .last_emit
            .is_none_or(|last| now.duration_since(last) >= self.min_interval);
        if ready {
            self.last_emit = Some(now);
            self.pending.take()
        } else {
            None
        }
    }

    fn flush(&mut self) -> Option<String> {
        self.pending.take()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedWorkspaceUrl {
    clone_url: String,
    canonical_origin: String,
    label: String,
    destination_name: String,
}

pub(crate) fn looks_like_git_url(input: &str) -> bool {
    input.starts_with("http://")
        || input.starts_with("https://")
        || input.starts_with("ssh://")
        || input.starts_with("git://")
        || input.starts_with("git@")
}

fn parse_workspace_url(input: &str) -> Result<ParsedWorkspaceUrl> {
    anyhow::ensure!(input.len() <= 2048, "git URL is too long");
    anyhow::ensure!(
        !input.chars().any(char::is_control) && !input.contains('\\'),
        "git URL contains a control character or platform separator"
    );
    anyhow::ensure!(
        !input.contains(['?', '#']),
        "git URL query and fragment are not supported"
    );
    let raw_path = if input.starts_with("git@") && !input.contains("://") {
        input
            .split_once(':')
            .context("invalid scp-style git URL")?
            .1
    } else {
        input
            .split_once("://")
            .context("unsupported git URL")?
            .1
            .split_once('/')
            .map(|(_, path)| path.split(['?', '#']).next().unwrap_or(""))
            .unwrap_or("")
    };
    let raw_path_lower = raw_path.to_ascii_lowercase();
    anyhow::ensure!(
        !raw_path.starts_with('/')
            && ![
                "%2f", "%5c", "%2e", "%25", "%00", "%01", "%02", "%03", "%04", "%05", "%06", "%07",
                "%08", "%09", "%0a", "%0b", "%0c", "%0d", "%0e", "%0f", "%10", "%11", "%12", "%13",
                "%14", "%15", "%16", "%17", "%18", "%19", "%1a", "%1b", "%1c", "%1d", "%1e", "%1f",
                "%7f"
            ]
            .iter()
            .any(|part| raw_path_lower.contains(part))
            && raw_path.trim_end_matches('/').split('/').all(|part| {
                !part.is_empty()
                    && part != "."
                    && part != ".."
                    && !part.starts_with('/')
                    && !(part.len() == 2
                        && part.as_bytes()[0].is_ascii_alphabetic()
                        && part.ends_with(':'))
            }),
        "ambiguous or unsafe git URL path"
    );
    let (clone_url, canonical_origin, tail) = if input.starts_with("git@") && !input.contains("://")
    {
        let (authority, path) = input.split_once(':').context("invalid scp-style git URL")?;
        let host = authority
            .strip_prefix("git@")
            .context("invalid scp-style git URL")?;
        anyhow::ensure!(
            !host.is_empty()
                && host
                    .chars()
                    .all(|c| { c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') }),
            "invalid git host"
        );
        anyhow::ensure!(!path.starts_with('/'), "ambiguous scp-style git URL path");
        (
            input.to_string(),
            format!(
                "scp://{}/{}",
                host.to_lowercase(),
                path.trim_end_matches('/')
            ),
            path.rsplit('/').next().unwrap_or("").to_owned(),
        )
    } else {
        let parsed = url::Url::parse(input).context("unsupported git URL")?;
        anyhow::ensure!(
            matches!(parsed.scheme(), "http" | "https" | "ssh" | "git"),
            "unsupported git URL scheme"
        );
        anyhow::ensure!(parsed.host_str().is_some(), "git URL has no host");
        anyhow::ensure!(
            parsed.password().is_none(),
            "embedded URL credentials are not supported; use a git credential helper"
        );
        anyhow::ensure!(
            parsed.username().is_empty(),
            "SSH account names are not supported"
        );
        anyhow::ensure!(
            parsed.query().is_none() && parsed.fragment().is_none(),
            "git URL query and fragment are not supported"
        );
        let path = parsed.path().trim_end_matches('/');
        let encoded = path.to_ascii_lowercase();
        anyhow::ensure!(
            !path.is_empty()
                && !["%2f", "%5c", "%2e"]
                    .iter()
                    .any(|part| encoded.contains(part)),
            "ambiguous git URL path"
        );
        let tail = path.rsplit('/').next().unwrap_or("").to_owned();
        let clone_url = parsed.to_string();
        let mut canonical = parsed.clone();
        canonical
            .set_username("")
            .map_err(|_| anyhow::anyhow!("invalid git URL authority"))?;
        canonical.set_path(path);
        (clone_url, canonical.to_string(), tail)
    };
    let repo = tail.strip_suffix(".git").unwrap_or(tail.as_str());
    anyhow::ensure!(
        !repo.is_empty()
            && repo != "."
            && repo != ".."
            && !repo.chars().any(|c| matches!(c, '/' | '\\' | ':'))
            && !repo.starts_with('.')
            && !repo.ends_with('.')
            && repo.len() <= 128,
        "unsafe or overlong repository name in git URL"
    );
    let canonical_origin = canonical_origin.trim_end_matches('/').to_owned();
    let slug: String = repo
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "repo" } else { slug };
    use sha2::Digest;
    let digest = sha2::Sha256::digest(canonical_origin.as_bytes());
    let suffix = digest[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    Ok(ParsedWorkspaceUrl {
        clone_url,
        canonical_origin,
        label: repo.to_string(),
        destination_name: format!("{slug}-{suffix}"),
    })
}

pub(crate) fn configured_origin(
    dest: &std::path::Path,
    remote_name: &str,
) -> Result<Option<String>> {
    let config = std::fs::read_to_string(dest.join(".git/config"))?;
    let remote_section = format!("remote \"{remote_name}\"");
    let mut in_remote = false;
    for line in config.lines() {
        let line = line.trim();
        if line.starts_with('[') && line.ends_with(']') {
            in_remote = line[1..line.len() - 1].trim() == remote_section;
        } else if in_remote
            && let Some((key, value)) = line.split_once('=')
            && key.trim().eq_ignore_ascii_case("url")
        {
            let value = value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|value| value.strip_suffix('"'))
                .unwrap_or(value);
            return Ok(parse_workspace_url(value)
                .ok()
                .map(|parsed| parsed.canonical_origin));
        }
    }
    Ok(None)
}

/// Deadline for the tiny git probes (`config --get`, `rev-parse`).
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
/// Output cap for a probe; a legitimate answer is a few bytes.
const PROBE_OUTPUT_CAP: usize = 4096;

/// Run a tiny git probe with a deadline and a bounded stdout, killing the
/// whole process group on timeout or overflow. Stderr is discarded.
fn run_git_probe(
    command: &mut Command,
    what: &str,
    timeout: Duration,
) -> Result<(ExitStatus, String)> {
    let limits = thegn_proc::Limits {
        stdout: thegn_proc::Stream::HeadOrFail {
            cap: PROBE_OUTPUT_CAP,
        },
        quiesce_after_leader: Some(Duration::ZERO),
        term_grace: Duration::from_millis(200),
        reader_grace: Duration::from_millis(250),
        ..thegn_proc::Limits::silent(timeout)
    };
    map_probe(
        thegn_proc::run(command, &limits, &AtomicBool::new(false)),
        what,
    )
}

/// Pure mapping of a finished probe run, with fixed precedence: spawn,
/// supervise, cancel, timeout, output limit, surviving group, then the
/// leader's exit status.
fn map_probe(run: thegn_proc::Run, what: &str) -> Result<(ExitStatus, String)> {
    use thegn_proc::{End, GroupState, Leader};
    match run.end {
        End::Spawn(error) => return Err(error).context(what.to_string()),
        End::Supervise(error) => {
            return Err(error).with_context(|| format!("supervise {what}"));
        }
        End::Cancelled => anyhow::bail!("{what} cancelled"),
        End::TimedOut => anyhow::bail!("{what} timed out"),
        End::OutputLimit(_) => anyhow::bail!("{what} output too large"),
        End::LeaderExited => {}
    }
    if run.group == GroupState::Survivors {
        anyhow::bail!("{what}: descendants survived termination");
    }
    match run.leader {
        Leader::Reaped(status) => {
            if status.success() && !run.stdout.eof {
                anyhow::bail!("{what} output incomplete: a descendant held the pipe open");
            }
            Ok((
                status,
                String::from_utf8_lossy(&run.stdout.bytes).into_owned(),
            ))
        }
        Leader::ReapFailed(error) => Err(error).with_context(|| format!("reap {what}")),
        Leader::Detached | Leader::NotSpawned => anyhow::bail!("{what} was not reaped"),
    }
}

pub(crate) fn configured_clone_remote_name(dest: &std::path::Path) -> Result<String> {
    if let Some(name) = clone_completion_remote_name(dest) {
        return Ok(name);
    }
    clone_remote_name_with(thegn_core::util::git_cmd(dest))
}

fn clone_remote_name_with(mut command: Command) -> Result<String> {
    command
        .arg("config")
        .arg("--get")
        .arg("clone.defaultRemoteName");
    let (status, output) = run_git_probe(
        &mut command,
        "read configured clone remote name",
        PROBE_TIMEOUT,
    )?;
    if status.success() {
        let name = output.trim();
        anyhow::ensure!(
            !name.is_empty() && !name.contains(['[', ']', '\n', '\r']),
            "configured clone.defaultRemoteName is invalid"
        );
        Ok(name.to_string())
    } else if status.code() == Some(1) {
        Ok("origin".to_string())
    } else {
        anyhow::bail!("could not read clone.defaultRemoteName")
    }
}

fn existing_origin_matches(dest: &std::path::Path, expected: &str) -> bool {
    let git_dir = dest.join(".git");
    let config = git_dir.join("config");
    let head = git_dir.join("HEAD");
    let objects = git_dir.join("objects");
    candidate_git_storage_is_contained(dest)
        && std::fs::symlink_metadata(dest).is_ok_and(|metadata| metadata.file_type().is_dir())
        && std::fs::symlink_metadata(&git_dir).is_ok_and(|metadata| metadata.file_type().is_dir())
        && std::fs::symlink_metadata(&config).is_ok_and(|metadata| metadata.file_type().is_file())
        && std::fs::symlink_metadata(&head).is_ok_and(|metadata| metadata.file_type().is_file())
        && std::fs::symlink_metadata(&objects).is_ok_and(|metadata| metadata.file_type().is_dir())
        && configured_clone_remote_name(dest)
            .and_then(|name| configured_origin(dest, &name))
            .ok()
            .flatten()
            .is_some_and(|origin| origin == expected)
}

fn owned_path(path: &std::path::Path, directory: bool) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| {
        !metadata.file_type().is_symlink()
            && (if directory {
                metadata.file_type().is_dir()
            } else {
                metadata.file_type().is_file()
            })
            && thegn_core::fsperm::owned_by_current_user(&metadata)
    })
}

fn candidate_git_storage_is_contained(dest: &std::path::Path) -> bool {
    let Ok(canonical_dest) = std::fs::canonicalize(dest) else {
        return false;
    };
    let git_dir = dest.join(".git");
    if !owned_path(dest, true)
        || !owned_path(&git_dir, true)
        || !owned_path(&git_dir.join("config"), false)
        || !owned_path(&git_dir.join("HEAD"), false)
        || !owned_path(&git_dir.join("objects"), true)
    {
        return false;
    }
    let Ok(canonical_git) = std::fs::canonicalize(&git_dir) else {
        return false;
    };
    let Ok(canonical_objects) = std::fs::canonicalize(git_dir.join("objects")) else {
        return false;
    };
    let alternates = git_dir.join("objects/info/alternates");
    let alternates_absent = matches!(
        std::fs::symlink_metadata(alternates),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    );
    canonical_git.starts_with(&canonical_dest)
        && canonical_objects.starts_with(&canonical_git)
        && git_objects_path_is_contained(dest, &canonical_git)
        && object_tree_is_owned_and_link_free(&git_dir.join("objects"))
        && alternates_absent
}

fn git_objects_path_is_contained(dest: &std::path::Path, canonical_git: &std::path::Path) -> bool {
    let mut command = thegn_core::util::git_cmd(dest);
    command.args(["rev-parse", "--git-path", "objects"]);
    let Ok((status, output)) = run_git_probe(
        &mut command,
        "verify workspace object store path",
        PROBE_TIMEOUT,
    ) else {
        return false;
    };
    if !status.success() {
        return false;
    }
    let path = std::path::PathBuf::from(output.trim());
    let path = if path.is_absolute() {
        path
    } else {
        dest.join(path)
    };
    std::fs::canonicalize(path).is_ok_and(|objects| objects.starts_with(canonical_git))
}

fn object_tree_is_owned_and_link_free(root: &std::path::Path) -> bool {
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return false;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            let Ok(metadata) = std::fs::symlink_metadata(entry.path()) else {
                return false;
            };
            if metadata.file_type().is_symlink()
                || !thegn_core::fsperm::owned_by_current_user(&metadata)
            {
                return false;
            }
            if metadata.file_type().is_dir() {
                pending.push(entry.path());
            } else if !metadata.file_type().is_file() {
                return false;
            }
        }
    }
    true
}

fn git_top_level_is_candidate(dest: &std::path::Path) -> bool {
    let mut command = thegn_core::util::git_cmd(dest);
    command.args(["rev-parse", "--show-toplevel"]);
    let Ok((status, output)) =
        run_git_probe(&mut command, "verify workspace top-level", PROBE_TIMEOUT)
    else {
        return false;
    };
    status.success()
        && std::fs::canonicalize(output.trim()).ok() == std::fs::canonicalize(dest).ok()
}

/// The picker can cheaply recognize a likely existing clone, but resolution
/// runs on a blocking worker and must check that Git can read it before opening
/// it as a workspace. `fsck` catches interrupted clones that left config and
/// HEAD behind but did not finish writing the referenced objects.
fn verified_existing_origin_matches(dest: &std::path::Path, expected: &str) -> bool {
    if !existing_origin_matches(dest, expected) || !git_top_level_is_candidate(dest) {
        return false;
    }
    let mut head_command = thegn_core::util::git_cmd(dest);
    head_command.args(["rev-parse", "--verify", "HEAD"]);
    let has_head = run_git_probe(
        &mut head_command,
        "verify existing workspace HEAD",
        PROBE_TIMEOUT,
    )
    .is_ok_and(|(status, _)| status.success());
    if !has_head && !clone_completion_marker_matches(dest, expected) {
        return false;
    }
    let mut command = thegn_core::util::git_cmd(dest);
    command.args(["rev-parse", "--is-inside-work-tree"]);
    if !run_git_probe(
        &mut command,
        "verify existing workspace worktree",
        PROBE_TIMEOUT,
    )
    .is_ok_and(|(status, output)| status.success() && output.trim() == "true")
    {
        return false;
    }
    let mut command = thegn_core::util::git_cmd(dest);
    command.args(["fsck", "--connectivity-only", "--no-reflogs"]);
    run_git_probe(
        &mut command,
        "verify existing workspace clone",
        PROBE_TIMEOUT,
    )
    .is_ok_and(|(status, _)| status.success())
}

fn clone_completion_marker_path(dest: &std::path::Path) -> std::path::PathBuf {
    dest.join(".git").join("thegn-clone-complete")
}

fn clone_completion_marker_contents(dest: &std::path::Path) -> Option<(String, String)> {
    use std::io::Read as _;
    let Ok(file) =
        thegn_core::fsperm::open_regular_file_nofollow(&clone_completion_marker_path(dest))
    else {
        return None;
    };
    let Ok(metadata) = file.metadata() else {
        return None;
    };
    if metadata.len() > 256 || !thegn_core::fsperm::owned_by_current_user(&metadata) {
        return None;
    }
    let mut contents = String::new();
    if file.take(4096).read_to_string(&mut contents).is_err() {
        return None;
    }
    let mut lines = contents.lines();
    if lines.next() != Some("thegn-clone-v1") {
        return None;
    }
    let origin = lines.next()?.to_string();
    let generation = lines.next()?;
    let remote_name = lines.next()?.to_string();
    if !generation.is_empty()
        && generation.bytes().all(|byte| byte.is_ascii_digit())
        && !remote_name.is_empty()
        && !remote_name.contains(['[', ']', '\n', '\r'])
        && lines.next().is_none()
    {
        Some((origin, remote_name))
    } else {
        None
    }
}

fn clone_completion_remote_name(dest: &std::path::Path) -> Option<String> {
    clone_completion_marker_contents(dest).map(|(_, remote_name)| remote_name)
}

fn clone_completion_marker_matches(dest: &std::path::Path, expected_origin: &str) -> bool {
    clone_completion_marker_contents(dest).is_some_and(|(origin, _)| origin == expected_origin)
}

fn write_clone_completion_marker_at(
    staging: &thegn_core::fsperm::RootedDir,
    expected_origin: &str,
    generation: u64,
    remote_name: &str,
) -> Result<()> {
    use std::io::Write as _;
    let git_dir = staging
        .open_child_dir(".git")?
        .context("staged clone has no held .git directory")?;
    let mut file = git_dir
        .create_owner_only_exclusive("thegn-clone-complete")
        .context("create clone completion marker")?;
    writeln!(file, "thegn-clone-v1")?;
    writeln!(file, "{expected_origin}")?;
    writeln!(file, "{generation}")?;
    writeln!(file, "{remote_name}")?;
    file.sync_all().context("sync clone completion marker")
}

#[cfg(test)]
fn write_clone_completion_marker(
    staging: &std::path::Path,
    expected_origin: &str,
    generation: u64,
    remote_name: &str,
) -> Result<()> {
    let staging = thegn_core::fsperm::open_rooted_dir(staging)?;
    write_clone_completion_marker_at(&staging, expected_origin, generation, remote_name)
}

fn has_expected_origin_without_head(dest: &std::path::Path, expected: &str) -> bool {
    let git_dir = dest.join(".git");
    let config = git_dir.join("config");
    std::fs::symlink_metadata(dest).is_ok_and(|metadata| metadata.file_type().is_dir())
        && std::fs::symlink_metadata(&git_dir).is_ok_and(|metadata| metadata.file_type().is_dir())
        && std::fs::symlink_metadata(&config).is_ok_and(|metadata| metadata.file_type().is_file())
        && configured_clone_remote_name(dest)
            .and_then(|name| configured_origin(dest, &name))
            .ok()
            .flatten()
            .is_some_and(|origin| origin == expected)
        && !std::fs::symlink_metadata(git_dir.join("HEAD"))
            .is_ok_and(|metadata| metadata.file_type().is_file())
}

fn workspace_repo_display(input: &str) -> String {
    parse_workspace_url(input)
        .map(|parsed| parsed.label)
        .unwrap_or_else(|_| "repository".into())
}

pub(crate) enum WorkspaceResolution {
    Repo {
        root: std::path::PathBuf,
        name: String,
    },
    NotARepo(std::path::PathBuf),
}

/// Where a cloned-by-URL workspace lands (`[ui].workspaces_dir` / repo name);
/// `None` for local-path inputs.
pub(crate) fn workspace_clone_dest(
    input: &str,
    cfg: &thegn_core::config::Config,
) -> Option<std::path::PathBuf> {
    parse_workspace_url(input).ok().map(|parsed| {
        let configured = if cfg.workspaces_dir.trim().is_empty() {
            thegn_core::util::home()
        } else {
            std::path::PathBuf::from(thegn_core::util::expand_tilde(&cfg.workspaces_dir))
        };
        let root = if configured.is_absolute() {
            configured
        } else {
            thegn_core::util::home().join(configured)
        };
        root.join(parsed.destination_name)
    })
}

fn clone_workspace_repo_with_deadline(
    url: &str,
    dest: &std::path::Path,
    generation: u64,
    expected_origin: Option<&str>,
    limits: CloneLimits,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(String),
) -> Result<()> {
    let mut staging = None;
    let mut staging_pin = None;
    let mut parent_pin = None;
    let mut claim = None;
    let mut cleanup_safe = true;
    let mut provenance = None;
    let result = (|| {
        anyhow::ensure!(!cancel.load(Ordering::Acquire), "git clone cancelled");
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create {}", parent.display()))?;
        }
        let parent_path = dest.parent().unwrap_or(std::path::Path::new("."));
        let parent = std::fs::canonicalize(parent_path)
            .with_context(|| format!("canonicalize workspace parent {}", parent_path.display()))?;
        let pin = &*parent_pin.insert(thegn_core::fsperm::open_rooted_dir(&parent).with_context(
            || {
                format!(
                    "pin workspace parent {} (the parent directory must be owned by you)",
                    parent.display()
                )
            },
        )?);
        let dest_name = dest
            .file_name()
            .unwrap_or_else(|| std::ffi::OsStr::new("workspace"))
            .to_str()
            .context("workspace destination name must be valid UTF-8")?;
        let name = dest_name;
        claim = Some(claim_clone_destination_through_pin(
            pin,
            name,
            generation,
            std::process::id(),
            crate::platform::pid_alive,
        )?);
        if let Some(expected) = expected_origin {
            let parsed = parse_workspace_url(url)?;
            anyhow::ensure!(
                parsed.canonical_origin == expected,
                "clone origin changed before transaction claim"
            );
            let db = open_provenance_db().context("clone provenance database is unavailable")?;
            let dest_key = provenance_dest_key(dest).context("clone destination key is invalid")?;
            anyhow::ensure!(
                record_clone_started(&db, &parsed, &dest_key, std::process::id(), &|owner| {
                    crate::platform::pid_alive(i64::from(owner))
                },),
                "workspace clone provenance is owned by another generation"
            );
            provenance = Some((db, dest_key, std::process::id()));
        }
        // Staging names include this clone generation and are created exclusively.
        let staging_nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let staging_name = format!(
            ".{name}.clone-{generation}-{}-{staging_nonce}",
            std::process::id()
        );
        let staging_handle = pin
            .create_child_dir_exclusive(&staging_name)
            .with_context(|| format!("create exclusive staging directory {staging_name}"))?;
        let staging_path = staging_handle.path().to_path_buf();
        staging_pin = Some(staging_handle);
        staging = Some(staging_path.clone());
        let staging_handle = staging_pin
            .as_ref()
            .context("staging directory handle was lost")?;
        anyhow::ensure!(
            clone_transaction_paths_match(pin, &parent, &staging_name, staging_handle)?,
            "workspace parent or staging directory changed before Git started"
        );
        // Via the scrubbed git_cmd so a stray GIT_DIR can't redirect the
        // clone; the staging path is absolute, so the `-C` only sets the working dir.
        let cwd = &parent;
        // `--progress` forces git to emit its transfer counters even though stderr
        // is a pipe, not a TTY; we stream them to the picker's cloning panel.
        let mut command = thegn_core::util::git_cmd(cwd);
        command
            .arg("clone")
            .arg("--progress")
            .arg(url)
            .arg(&staging_path);
        // thegn_proc owns the group: it terminates it on cancel, idle or total
        // expiry, and terminates any pipe-holding helper as soon as git exits.
        let run_limits = thegn_proc::Limits {
            stderr: thegn_proc::Stream::Consume,
            stdout: thegn_proc::Stream::Null,
            idle_output: Some(limits.idle),
            quiesce_after_leader: Some(Duration::ZERO),
            term_grace: CLONE_TERMINATE_GRACE,
            kill_settle: Duration::from_secs(2),
            reader_grace: Duration::from_millis(250),
            ..thegn_proc::Limits::silent(limits.total)
        };
        let mut progress = ProgressLines::default();
        let mut activity_seen = false;
        let run = thegn_proc::run_consuming_streams(
            &mut command,
            &run_limits,
            cancel,
            &mut |which: thegn_proc::Which, bytes: &[u8]| {
                if which == thegn_proc::Which::Stderr {
                    progress.feed(bytes, &mut on_progress, || activity_seen = true);
                }
            },
        );
        cleanup_safe = clone_group_is_confirmed_reaped(&run);
        progress.finish(&mut on_progress);
        map_clone_run(run, activity_seen, &staging_path)?;
        anyhow::ensure!(
            clone_transaction_paths_match(pin, &parent, &staging_name, staging_handle)?,
            "workspace parent or staging directory changed during Git clone"
        );
        let clone_remote_name = validate_staged_clone(&staging_path, expected_origin)?;
        if let Some(expected_origin) = expected_origin {
            let remote_name = clone_remote_name
                .as_deref()
                .context("validated clone has no configured remote name")?;
            write_clone_completion_marker_at(
                staging_handle,
                expected_origin,
                generation,
                remote_name,
            )?;
        }
        promote_staged_clone(pin, &staging_name, name, staging_handle)?;
        staging = None;
        Ok(())
    })();
    if result.is_err()
        && cleanup_safe
        && let Some(staging) = staging
        && let Some(pin) = parent_pin.as_ref()
        && let (Some(staging_name), Some(staging_handle)) = (
            staging.file_name().and_then(|name| name.to_str()),
            staging_pin.as_ref(),
        ) && pin
            .child_is_same_dir(staging_name, staging_handle)
            .unwrap_or(false)
        {
            remove_staging_through_pin(pin, staging_name);
        }
    if let Some((db, dest_key, pid)) = &provenance {
        record_clone_finished(db, dest_key, *pid, result.is_ok());
    }
    drop(claim);
    result
}

fn clone_transaction_paths_match(
    parent: &thegn_core::fsperm::RootedDir,
    parent_path: &std::path::Path,
    staging_name: &str,
    staging: &thegn_core::fsperm::RootedDir,
) -> std::io::Result<bool> {
    Ok(parent.same_dir_as(parent_path)? && parent.child_is_same_dir(staging_name, staging)?)
}

fn validate_staged_clone(
    staging: &std::path::Path,
    expected_origin: Option<&str>,
) -> Result<Option<String>> {
    let head = std::fs::symlink_metadata(staging.join(".git/HEAD"))
        .with_context(|| format!("staged clone has no .git/HEAD: {}", staging.display()))?;
    anyhow::ensure!(
        head.file_type().is_file()
            && candidate_git_storage_is_contained(staging)
            && git_top_level_is_candidate(staging),
        "staged clone .git/HEAD is not a regular file: {}",
        staging.display()
    );
    let mut command = thegn_core::util::git_cmd(staging);
    command.arg("rev-parse").arg("--is-inside-work-tree");
    let (status, output) = run_git_probe(
        &mut command,
        "validate staged clone worktree",
        PROBE_TIMEOUT,
    )?;
    anyhow::ensure!(
        status.success() && output.trim() == "true",
        "staged clone is not a git work tree: {}",
        staging.display()
    );
    let mut command = thegn_core::util::git_cmd(staging);
    command.args(["fsck", "--connectivity-only", "--no-reflogs"]);
    let (status, _) = run_git_probe(&mut command, "verify staged workspace clone", PROBE_TIMEOUT)?;
    anyhow::ensure!(
        status.success(),
        "staged clone has missing or invalid reachable objects: {}",
        staging.display()
    );
    let remote_name = if let Some(expected) = expected_origin {
        let remote_name = configured_clone_remote_name(staging)?;
        anyhow::ensure!(
            configured_origin(staging, &remote_name)?.as_deref() == Some(expected),
            "staged clone origin does not match the requested origin: {}",
            staging.display()
        );
        Some(remote_name)
    } else {
        None
    };
    Ok(remote_name)
}

fn promote_staged_clone(
    pin: &thegn_core::fsperm::RootedDir,
    staging_name: &str,
    dest_name: &str,
    staging_handle: &thegn_core::fsperm::RootedDir,
) -> Result<()> {
    let staging = pin.path().join(staging_name);
    let dest = pin.path().join(dest_name);
    
    (|| {
        anyhow::ensure!(
            clone_transaction_paths_match(pin, pin.path(), staging_name, staging_handle)?,
            "workspace parent or staging directory changed while cloning; not promoted"
        );
        staging_handle
            .set_mode(0o755)
            .with_context(|| format!("restore workspace directory mode {}", staging.display()))?;
        anyhow::ensure!(
            pin.child_is_same_dir(staging_name, staging_handle)?,
            "staging directory changed before promotion"
        );
        match std::fs::symlink_metadata(&dest) {
            Ok(_) => anyhow::bail!(
                "workspace destination appeared while cloning: {}; not replaced",
                dest.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("inspect workspace destination {}", dest.display()));
            }
        }
        match pin.rename_child_noreplace(staging_name, dest_name) {
            Ok(()) => {
                anyhow::ensure!(
                    pin.child_is_same_dir(dest_name, staging_handle)?,
                    "promoted workspace is not the validated staging directory"
                );
                Ok(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                anyhow::bail!(
                    "workspace destination appeared while cloning: {}; not replaced",
                    dest.display()
                );
            }
            Err(error) => {
                Err(error).with_context(|| format!("promote staged clone to {}", dest.display()))
            }
        }
    })()
}

/// Remove staging through the pinned parent: a path-based removal could miss
/// the orphan or hit the wrong tree, and the startup sweep scans the configured
/// path rather than this held directory.
fn remove_staging_through_pin(pin: &thegn_core::fsperm::RootedDir, staging_name: &str) {
    if let Err(error) = pin.remove_child_tree(staging_name) {
        tracing::warn!(
            target: "thegn::workspace",
            %error,
            staging = staging_name,
            "could not remove workspace clone staging from the original parent"
        );
    }
}

/// Staging is retained until recovery can prove that the exact Git process
/// group is gone. A host PID or a name-shaped directory is not that proof.
#[cfg(test)]
fn reclaim_stale_clone_staging(
    _parent: &std::path::Path,
    _name: &str,
    _own_pid: u32,
    _pid_alive: impl Fn(i64) -> bool,
) -> usize {
    0
}

/// Startup cannot infer clone ownership from a staging-looking name.
pub(crate) fn sweep_stale_clone_staging(
    _workspaces_dir: &std::path::Path,
    _own_pid: u32,
    _pid_alive: impl Fn(i64) -> bool,
) -> usize {
    0
}

const CLONE_CLAIM_SUFFIX: &str = ".clone-claim";
const CLONE_CLAIM_READ_LIMIT: u64 = 64;
static CLONE_CLAIM_WRITE_SEQUENCE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

struct CloneClaim {
    pin: thegn_core::fsperm::RootedDir,
    name: String,
    path: std::path::PathBuf,
    token: String,
}

impl Drop for CloneClaim {
    fn drop(&mut self) {
        let contents = self.pin.read_regular(&self.name, CLONE_CLAIM_READ_LIMIT);
        match contents {
            Ok(Some(contents))
                if contents.len() < CLONE_CLAIM_READ_LIMIT as usize
                    && String::from_utf8_lossy(&contents).trim() == self.token.as_str() =>
            {
                if let Err(error) = self.pin.remove_file(&self.name) {
                    tracing::debug!(%error, path = %self.path.display(), "release workspace clone claim");
                }
            }
            Ok(_) => {}
            Err(error) => {
                tracing::debug!(%error, path = %self.path.display(), "release workspace clone claim");
            }
        }
    }
}

fn claim_clone_destination_through_pin(
    parent: &thegn_core::fsperm::RootedDir,
    name: &str,
    generation: u64,
    own_pid: u32,
    pid_alive: impl Fn(i64) -> bool,
) -> Result<CloneClaim> {
    let claim_name = format!(".{name}{CLONE_CLAIM_SUFFIX}");
    let path = parent.path().join(&claim_name);
    let token = format!("{own_pid} {generation}");
    match create_clone_claim_atomically(parent, &claim_name, &token, generation) {
        Ok(()) => Ok(CloneClaim {
            pin: parent.try_clone()?,
            name: claim_name,
            path,
            token,
        }),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let metadata = parent
                .metadata_nofollow(&claim_name)
                .with_context(|| format!("inspect workspace clone claim {}", path.display()))?
                .context("workspace clone claim disappeared while being inspected")?;
            if metadata.file_type().is_symlink()
                || !metadata.file_type().is_file()
                || !thegn_core::fsperm::owned_by_current_user(&metadata)
            {
                anyhow::bail!(
                    "workspace clone claim {} is not a regular file you own; inspect it before retrying",
                    path.display()
                );
            }
            let holder = read_clone_claim(parent, &claim_name).with_context(|| {
                format!("workspace clone claim {} is unreadable or malformed; inspect it before retrying", path.display())
            })?;
            if holder.0 == own_pid || pid_alive(i64::from(holder.0)) {
                anyhow::bail!(
                    "another thegn clone (pid {}) is already cloning into {}; wait for it to finish",
                    holder.0,
                    parent.path().join(name).display()
                );
            }
            anyhow::bail!(
                "workspace clone claim {} belongs to a stopped host; exact clone process-group exit is unconfirmed, so inspect it before retrying",
                path.display()
            );
        }
        Err(error) => {
            Err(error).with_context(|| format!("create workspace clone claim {}", path.display()))
        }
    }
}

#[cfg(test)]
fn claim_clone_destination(
    parent: &std::path::Path,
    name: &str,
    generation: u64,
    own_pid: u32,
    pid_alive: impl Fn(i64) -> bool,
) -> Result<CloneClaim> {
    let pin = thegn_core::fsperm::open_rooted_dir(parent)?;
    claim_clone_destination_through_pin(&pin, name, generation, own_pid, pid_alive)
}

fn create_clone_claim_atomically(
    parent: &thegn_core::fsperm::RootedDir,
    claim_name: &str,
    token: &str,
    generation: u64,
) -> std::io::Result<()> {
    use std::io::Write as _;
    let sequence = CLONE_CLAIM_WRITE_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temp_name = format!(
        ".{claim_name}.write-{}-{generation}-{sequence}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let mut file = parent.create_owner_only_exclusive(&temp_name)?;
    let result = file
        .write_all(format!("{token}\n").as_bytes())
        .and_then(|()| file.sync_all());
    if let Err(error) = result {
        if let Err(remove_error) = parent.remove_file(&temp_name) {
            tracing::debug!(%remove_error, staging = temp_name, "remove incomplete workspace claim temp file");
        }
        return Err(error);
    }
    let result = parent.rename_child_noreplace(&temp_name, claim_name);
    if result.is_err()
        && let Err(error) = parent.remove_file(&temp_name)
    {
        tracing::debug!(%error, staging = temp_name, "remove workspace claim temp file");
    }
    result
}

fn read_clone_claim(parent: &thegn_core::fsperm::RootedDir, name: &str) -> Result<(u32, u64)> {
    let (contents, metadata) = parent
        .read_regular_entry(name, CLONE_CLAIM_READ_LIMIT)?
        .context("clone claim is missing")?;
    anyhow::ensure!(
        thegn_core::fsperm::owned_by_current_user(&metadata),
        "clone claim is not owned by the current user"
    );
    anyhow::ensure!(
        contents.len() < CLONE_CLAIM_READ_LIMIT as usize,
        "clone claim exceeds the read limit"
    );
    let contents = std::str::from_utf8(&contents)?.trim();
    let mut fields = contents.split_whitespace();
    let pid = fields.next().context("missing pid")?;
    let generation = fields.next().context("missing generation")?;
    anyhow::ensure!(
        fields.next().is_none()
            && pid.bytes().all(|byte| byte.is_ascii_digit())
            && generation.bytes().all(|byte| byte.is_ascii_digit()),
        "invalid clone claim token"
    );
    Ok((pid.parse()?, generation.parse()?))
}

#[cfg(test)]
fn remove_partial_clone_dest(dest: &std::path::Path, dest_existed: bool) {
    if dest_existed {
        return;
    }
    match std::fs::symlink_metadata(dest) {
        Ok(metadata) if metadata.file_type().is_dir() => {
            if let Err(error) = std::fs::remove_dir_all(dest) {
                tracing::debug!(%error, path = %dest.display(), "remove partial workspace clone destination");
            }
        }
        Ok(_) | Err(_) => {}
    }
}

/// Push splitter for `git`'s progress stream: `feed` takes stderr chunks as
/// they arrive and calls `on_line` with each finished segment. git rewrites its
/// progress counter in place with a carriage return, so segments break on `\r`
/// *and* `\n` (trimming, dropping empties) rather than by line. A segment is
/// clipped at `MAX_PROGRESS_SEGMENT` bytes. Chunk boundaries never change the
/// result.
#[derive(Default)]
struct ProgressLines {
    buf: Vec<u8>,
    /// A delimiter has been seen, so the leading `Cloning into ` banner is over.
    past_first_segment: bool,
}

/// git's leading banner; not output from the remote.
const CLONE_BANNER: &[u8] = b"Cloning into ";

impl ProgressLines {
    /// Split `bytes`, calling `on_activity` for every byte that is remote
    /// output (anything but the leading banner).
    fn feed(
        &mut self,
        bytes: &[u8],
        mut on_line: impl FnMut(String),
        mut on_activity: impl FnMut(),
    ) {
        for &b in bytes {
            if b == b'\r' || b == b'\n' {
                if !self.past_first_segment
                    && !self.buf.is_empty()
                    && !self.buf.starts_with(CLONE_BANNER)
                {
                    on_activity();
                }
                self.flush(&mut on_line);
                self.past_first_segment = true;
            } else if self.buf.len() < MAX_PROGRESS_SEGMENT {
                self.buf.push(b);
                if self.past_first_segment
                    || (!CLONE_BANNER.starts_with(&self.buf) && !self.buf.starts_with(CLONE_BANNER))
                {
                    on_activity();
                }
            }
        }
    }

    /// Flush a trailing segment that had no terminator.
    fn finish(&mut self, mut on_line: impl FnMut(String)) {
        self.flush(&mut on_line);
    }

    fn flush(&mut self, on_line: &mut impl FnMut(String)) {
        let decoded = String::from_utf8_lossy(&self.buf);
        let clean: String = decoded.chars().filter(|ch| !ch.is_control()).collect();
        let s = thegn_core::ci_log::redact(clean.trim());
        self.buf.clear();
        if !s.is_empty() {
            on_line(s);
        }
    }
}

/// Read a whole progress stream through [`ProgressLines`].
#[cfg(test)]
pub(crate) fn stream_progress_lines<R: std::io::BufRead>(
    mut reader: R,
    mut on_line: impl FnMut(String),
) {
    let mut lines = ProgressLines::default();
    loop {
        let len = match reader.fill_buf() {
            Ok(chunk) if !chunk.is_empty() => {
                lines.feed(chunk, &mut on_line, || {});
                chunk.len()
            }
            Ok(_) | Err(_) => break,
        };
        reader.consume(len);
    }
    lines.finish(&mut on_line);
}

/// Result of a background workspace clone, delivered to the loop's
/// `workspace_clone_rx` drain arm.
pub(crate) struct WorkspaceCloneOutcome {
    pub(crate) generation: u64,
    pub(crate) url: String,
    pub(crate) dest: std::path::PathBuf,
    pub(crate) result: Result<()>,
    pub(crate) initialization_error: Option<String>,
}

/// What the background clone sends over `workspace_clone_rx`: streamed progress
/// lines while it runs, then a terminal `Done`.
pub(crate) enum CloneEvent {
    Planned {
        generation: u64,
        input: String,
        plan: SubmitPlan,
    },
    Progress {
        generation: u64,
        url: String,
        line: String,
    },
    Done(WorkspaceCloneOutcome),
}

/// What a manual new-workspace input resolves to. Pure classification — the
/// loop maps each variant onto the matching flow (off-loop clone, create+
/// switch, or a create-project confirm).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SubmitPlan {
    /// A git URL whose clone dest isn't on disk yet → clone OFF the loop.
    Clone {
        url: String,
        dest: std::path::PathBuf,
    },
    /// An existing local path (or an already-cloned URL dest): repo →
    /// create+switch; non-repo dir → the git-init offer.
    Local(String),
    /// A path that doesn't exist but whose PARENT does — a new project one
    /// level below the present tree → confirm, then mkdir + git init.
    CreateNew {
        leaf: std::path::PathBuf,
    },
    Invalid(String),
}

/// Classify a typed new-workspace input (path / URL / new-project leaf).
pub(crate) fn plan_new_workspace_input(
    input: &str,
    cfg: &thegn_core::config::Config,
) -> SubmitPlan {
    let input = input.trim();
    if input.is_empty() {
        return SubmitPlan::Invalid("no project path or URL given".into());
    }
    if looks_like_git_url(input) {
        let parsed = match parse_workspace_url(input) {
            Ok(parsed) => parsed,
            Err(error) => return SubmitPlan::Invalid(error.to_string()),
        };
        let dest = workspace_clone_dest(input, cfg).expect("validated URL has a clone destination");
        if dest.exists() {
            if verified_existing_origin_matches(&dest, &parsed.canonical_origin) {
                return SubmitPlan::Local(input.to_string());
            }
            if has_expected_origin_without_head(&dest, &parsed.canonical_origin) {
                return SubmitPlan::Invalid(format!(
                    "workspace destination has no verifiable clone completion record: {}; choose it explicitly as a local path or remove it and retry",
                    dest.display()
                ));
            }
            return SubmitPlan::Invalid(format!(
                "workspace destination already exists with a different or unreadable origin: {}",
                dest.display()
            ));
        }
        let legacy = dest
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join(&parsed.label);
        if legacy.exists() {
            if verified_existing_origin_matches(&legacy, &parsed.canonical_origin) {
                return SubmitPlan::Local(input.to_string());
            }
            if has_expected_origin_without_head(&legacy, &parsed.canonical_origin) {
                return SubmitPlan::Invalid(format!(
                    "workspace destination has no verifiable clone completion record: {}; choose it explicitly as a local path or remove it and retry",
                    legacy.display()
                ));
            }
            return SubmitPlan::Invalid(format!(
                "workspace destination already exists with a different or unreadable origin: {}",
                legacy.display()
            ));
        }
        return SubmitPlan::Clone {
            url: parsed.clone_url,
            dest,
        };
    }
    let expanded = thegn_core::util::expand_tilde(input);
    let path = std::path::PathBuf::from(expanded);
    let path = if path.is_absolute() {
        path
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        return SubmitPlan::Invalid("cannot resolve relative path".into());
    };
    if path.is_dir() {
        SubmitPlan::Local(input.to_string())
    } else if !path.exists() && path.parent().is_some_and(|p| p.is_dir()) {
        SubmitPlan::CreateNew { leaf: path }
    } else {
        SubmitPlan::Invalid(format!("path does not exist: {}", path.display()))
    }
}

/// mkdir the leaf (its parent is verified to exist — new projects only nest
/// one level below the present tree) + `git init`. Call only from a blocking
/// worker because the selected parent may be a slow filesystem mount.
pub(crate) fn init_new_project(leaf: &std::path::Path) -> Result<()> {
    anyhow::ensure!(
        leaf.parent().is_some_and(|p| p.is_dir()),
        "parent directory of {} does not exist",
        leaf.display()
    );
    std::fs::create_dir(leaf).with_context(|| format!("create {}", leaf.display()))?;
    #[expect(clippy::disallowed_methods)]
    let status = thegn_core::util::git_cmd(leaf)
        .arg("init")
        // Null stdio: the compositor owns the alt-screen, so git's
        // "Initialized empty Git repository in …" on the inherited stdout would
        // scroll it and drift the render baseline. Only the exit code matters.
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .with_context(|| format!("git init {}", leaf.display()))?;
    anyhow::ensure!(status.success(), "git init failed for {}", leaf.display());
    Ok(())
}

/// Submit a clone to the single blocking supervisor; the loop completes the
/// create+switch in its `workspace_clone_rx` drain arm.
pub(crate) fn spawn_workspace_clone(
    generation: u64,
    url: String,
    dest: std::path::PathBuf,
    cfg: thegn_core::config::Config,
    tx: tokio::sync::mpsc::UnboundedSender<CloneEvent>,
    waker: termwiz::terminal::TerminalWaker,
) {
    let should_start = {
        let mut state = clone_supervisor_state()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pending = Some(CloneJob {
            generation,
            url,
            dest,
            cfg,
            tx,
            waker,
        });
        if state.running {
            false
        } else {
            state.running = true;
            true
        }
    };
    if should_start {
        thegn_core::thread_name::spawn_named("thegn-clone", run_clone_supervisor);
    }
}

fn run_clone_supervisor() {
    loop {
        let job = {
            let mut state = clone_supervisor_state()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match state.pending.take() {
                Some(job) => job,
                None => {
                    state.running = false;
                    clone_supervisor_changed().notify_all();
                    return;
                }
            }
        };
        let generation = job.generation;
        let url = job.url.clone();
        let dest = job.dest.clone();
        let tx = job.tx.clone();
        let waker = job.waker.clone();
        if catch_clone_job(|| run_clone_job(job)).is_err() {
            send_clone_event_best_effort(
                &tx,
                CloneEvent::Done(WorkspaceCloneOutcome {
                    generation,
                    url,
                    dest,
                    result: Err(anyhow::anyhow!("workspace clone job panicked")),
                    initialization_error: None,
                }),
            );
            wake_clone_loop_best_effort(&waker);
        }
    }
}

fn catch_clone_job(run: impl FnOnce()) -> std::thread::Result<()> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
}

fn open_provenance_db() -> Option<thegn_core::db::Db> {
    match thegn_core::db::Db::open() {
        Ok(db) => Some(db),
        Err(error) => {
            tracing::warn!(%error, "workspace clone provenance unavailable");
            None
        }
    }
}

fn provenance_dest_key(dest: &std::path::Path) -> Option<String> {
    let file_name = dest.file_name()?.to_str()?;
    let parent = dest.parent()?;
    if let Err(error) = std::fs::create_dir_all(parent) {
        tracing::warn!(%error, path = %parent.display(), "could not create workspace clone parent for provenance key");
    }
    match std::fs::canonicalize(parent) {
        Ok(parent) => parent.join(file_name).to_str().map(str::to_owned),
        Err(error) => {
            tracing::warn!(%error, path = %parent.display(), "could not canonicalize workspace clone parent for provenance key");
            dest.to_str().map(str::to_owned)
        }
    }
}

fn record_clone_started(
    db: &thegn_core::db::Db,
    parsed: &ParsedWorkspaceUrl,
    dest_key: &str,
    pid: u32,
    owner_alive: &dyn Fn(u32) -> bool,
) -> bool {
    let new = thegn_core::db_clone_provenance::NewCloneProvenance {
        dest: dest_key,
        canonical_origin: &parsed.canonical_origin,
        label: &parsed.label,
        clone_pid: pid,
        thegn_version: env!("CARGO_PKG_VERSION"),
    };
    match db.begin_clone_provenance(&new, owner_alive) {
        Ok(true) => true,
        Ok(false) => {
            tracing::debug!(
                dest = dest_key,
                "another live clone owns the workspace provenance row"
            );
            false
        }
        Err(error) => {
            tracing::warn!(%error, "could not record workspace clone provenance");
            false
        }
    }
}

fn record_clone_finished(db: &thegn_core::db::Db, dest_key: &str, pid: u32, succeeded: bool) {
    let state = if succeeded {
        thegn_core::db_clone_provenance::CloneProvenanceState::Complete
    } else {
        thegn_core::db_clone_provenance::CloneProvenanceState::Abandoned
    };
    match db.finish_clone_provenance(dest_key, pid, state) {
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "could not finish workspace clone provenance"),
    }
}

fn reconcile_clone_provenance(
    db: &thegn_core::db::Db,
    own_pid: u32,
    pid_alive: impl Fn(i64) -> bool,
) -> usize {
    if let Ok(rows) = db.recent_clone_provenance(50) {
        for row in rows {
            if row.state == thegn_core::db_clone_provenance::CloneProvenanceState::Cloning
                && let Some(pid) = row.clone_pid
                && verified_existing_origin_matches(
                    std::path::Path::new(&row.dest),
                    &row.canonical_origin,
                )
                && let Err(error) = db.finish_clone_provenance(
                    &row.dest,
                    pid,
                    thegn_core::db_clone_provenance::CloneProvenanceState::Complete,
                )
            {
                tracing::warn!(%error, dest = row.dest, "could not recover promoted workspace clone provenance");
            }
        }
    }
    match db.abandon_dead_clone_provenance(own_pid, &|pid| pid_alive(i64::from(pid))) {
        Ok(reconciled) => reconciled,
        Err(error) => {
            tracing::warn!(%error, "could not reconcile workspace clone provenance");
            0
        }
    }
}

pub(crate) fn reconcile_clone_provenance_at_startup() -> usize {
    match thegn_core::db::Db::open() {
        Ok(db) => reconcile_clone_provenance(&db, std::process::id(), crate::platform::pid_alive),
        Err(error) => {
            // Best-effort: git is authoritative and the state DB is only a cache.
            tracing::warn!(%error, "could not open the state db to reconcile workspace clone provenance");
            0
        }
    }
}

fn run_clone_job(job: CloneJob) {
    let CloneJob {
        generation,
        url,
        dest,
        cfg,
        tx,
        waker,
    } = job;
    let progress_url = url.clone();
    let reader_url = progress_url.clone();
    let progress_tx = tx.clone();
    let progress_waker = waker.clone();
    let throttle = std::sync::Arc::new(std::sync::Mutex::new(ProgressThrottle::new(
        Duration::from_millis(100),
    )));
    let reader_throttle = throttle.clone();
    let reader_tx = progress_tx.clone();
    let reader_waker = progress_waker.clone();
    let result = parse_workspace_url(&url).and_then(|parsed| {
        let cancel = CloneCancelRegistration::register(generation);
        clone_workspace_repo_with_deadline(
            &url,
            &dest,
            generation,
            Some(&parsed.canonical_origin),
            CloneLimits {
                total: CLONE_TOTAL_TIMEOUT,
                idle: CLONE_IDLE_TIMEOUT,
            },
            cancel.flag(),
            move |line| {
                let pending = reader_throttle
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .offer(line, Instant::now());
                if let Some(line) = pending {
                    send_clone_event_best_effort(
                        &reader_tx,
                        CloneEvent::Progress {
                            generation,
                            url: reader_url.clone(),
                            line,
                        },
                    );
                    wake_clone_loop_best_effort(&reader_waker);
                }
            },
        )
    });
    let pending = throttle
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .flush();
    if let Some(line) = pending {
        // best-effort: send the newest coalesced progress before terminal outcome
        send_clone_event_best_effort(
            &progress_tx,
            CloneEvent::Progress {
                generation,
                url: progress_url.clone(),
                line,
            },
        );
        wake_clone_loop_best_effort(&progress_waker);
    }
    let initialization_error = if result.is_ok()
        && clone_event_is_current(generation, CLONE_GENERATION.load(Ordering::SeqCst))
        && let Err(error) = crate::git_worktree::initialize(&cfg, &dest, &dest, None)
    {
        Some(thegn_core::ci_log::redact(&error.to_string()))
    } else {
        None
    };
    send_clone_event_best_effort(
        &tx,
        CloneEvent::Done(WorkspaceCloneOutcome {
            generation,
            url,
            dest,
            result,
            initialization_error,
        }),
    );
    wake_clone_loop_best_effort(&waker);
}

/// Resolve and classify a workspace input on a blocking worker; this does not
/// access the state database.
pub(crate) fn resolve_workspace_input(
    input: &str,
    cfg: &thegn_core::config::Config,
) -> Result<WorkspaceResolution> {
    let input = input.trim();
    anyhow::ensure!(!input.is_empty(), "no project path or URL given");

    let root = if let Ok(parsed) = parse_workspace_url(input) {
        let dest = workspace_clone_dest(input, cfg).expect("parsed URL has a clone destination");
        let legacy = dest
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join(&parsed.label);
        let dest = if !dest.exists()
            && verified_existing_origin_matches(&legacy, &parsed.canonical_origin)
        {
            legacy
        } else {
            dest
        };
        // URL inputs are cloned OFF the loop before this runs (NewWorkspace
        // handler → spawn_blocking → workspace_clone_rx drain); by the time
        // this is called the clone must already be on disk.
        anyhow::ensure!(
            dest.exists(),
            "clone of {input} not materialized at {} (the clone runs off-loop first)",
            dest.display()
        );
        anyhow::ensure!(
            verified_existing_origin_matches(&dest, &parsed.canonical_origin),
            "clone of {input} is incomplete or its canonical origin does not match at {}",
            dest.display()
        );
        std::fs::canonicalize(&dest).unwrap_or(dest)
    } else {
        let expanded = thegn_core::util::expand_tilde(input);
        let path = std::path::PathBuf::from(expanded);
        let path = if path.is_absolute() {
            path
        } else {
            std::env::current_dir()?.join(path)
        };
        anyhow::ensure!(path.is_dir(), "path does not exist: {}", path.display());
        let canonical = std::fs::canonicalize(&path).unwrap_or(path);
        thegn_core::repo::main_worktree(&canonical).unwrap_or(canonical)
    };

    let name = parse_workspace_url(input)
        .map(|parsed| parsed.label)
        .unwrap_or_else(|_| {
            root.file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "workspace".into())
        });
    if thegn_core::repo::main_worktree(&root).is_none() {
        return Ok(WorkspaceResolution::NotARepo(root));
    }
    Ok(WorkspaceResolution::Repo { root, name })
}

pub(crate) fn seed_workspace_create(
    db: &thegn_core::db::Db,
    root: &std::path::Path,
    name: &str,
    cfg: &thegn_core::config::Config,
) -> Result<crate::workspace_switch_prep::CreateOutcome> {
    let seed_started = Instant::now();
    let root_s = root.to_string_lossy().into_owned();
    db.put_workspace(&root_s, name, "repo")?;
    db.touch_repo(&root_s, name)?;
    let prepared = crate::session::Session::prepare_workspace_switch(&root_s, db, cfg)?;
    // Read the name back after preparing: preparing can rewrite the stored row,
    // and the entry must be exactly what hydration will show a moment later.
    let stored = match db.workspaces() {
        Ok(rows) => rows
            .into_iter()
            .find(|row| row.repo_path == root_s)
            .map(|row| (row.name, row.kind)),
        Err(error) => {
            tracing::debug!(target: "thegn::workspace_switch", %error, "workspace row read failed after create");
            None
        }
    };
    let (stored_name, kind) = stored.unwrap_or_else(|| (name.to_owned(), "repo".to_owned()));
    let display = if stored_name.trim().is_empty() {
        std::path::Path::new(&root_s)
            .file_name()
            .map(|part| part.to_string_lossy().into_owned())
            .unwrap_or_else(|| root_s.clone())
    } else {
        stored_name
    };
    let base = thegn_core::util::slugify(&display);
    let slug = db
        .slug_for_repo_nowait(&root_s, &base)
        .unwrap_or_else(|_| base.clone());
    let sidebar_entry = Some((slug, display, kind, root_s.clone()));
    let seed_ms = seed_started.elapsed().as_millis() as u64;
    tracing::debug!(
        target: "thegn::workspace_switch",
        seed_ms,
        "workspace create seed complete"
    );
    Ok(crate::workspace_switch_prep::CreateOutcome::Repo {
        root: root_s,
        prepared,
        sidebar_entry,
    })
}

/// Apply one `CloneEvent` from the off-loop clone to the picker: stream a
/// progress line, queue the created workspace switch, or park a visible error.
/// Ignores results for a clone the user has since cancelled or moved past.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_clone_event(
    ev: CloneEvent,
    picker: &mut Option<crate::workspace_picker::WorkspacePicker>,
    pending_switch: &mut crate::workspace_switch_prep::PendingSwitch,
    switch_tx: &tokio::sync::mpsc::UnboundedSender<crate::workspace_switch_prep::SwitchResult>,
    clone_tx: &tokio::sync::mpsc::UnboundedSender<CloneEvent>,
    active_menu: &mut Option<MenuOverlay>,
    waker: &termwiz::terminal::TerminalWaker,
    model: &mut FrameModel,
    cfg: &thegn_core::config::Config,
) {
    match ev {
        CloneEvent::Planned {
            generation,
            input,
            plan,
        } => {
            let awaited = clone_event_is_current(
                generation,
                CLONE_GENERATION.load(Ordering::SeqCst),
            ) && picker
                .as_ref()
                .is_some_and(|p| p.checking_input() == Some(input.as_str()));
            if !awaited {
                return;
            }
            match plan {
                SubmitPlan::Clone { url, dest } => {
                    model.status = format!("Cloning {}…", workspace_repo_display(&url));
                    if let Some(p) = picker.as_mut() {
                        p.begin_clone(url.clone());
                    }
                    spawn_workspace_clone(
                        generation,
                        url,
                        dest,
                        cfg.clone(),
                        clone_tx.clone(),
                        waker.clone(),
                    );
                }
                SubmitPlan::Local(path) => {
                    *picker = None;
                    crate::workspace_switch_prep::request_workspace_create(
                        &path,
                        pending_switch,
                        switch_tx,
                        waker,
                        cfg,
                        &mut model.status,
                    );
                }
                SubmitPlan::CreateNew { leaf } => {
                    if model.status == "Checking workspace path…" {
                        model.status.clear();
                    }
                    *picker = None;
                    *active_menu = Some(menu::create_project_menu(
                        leaf.to_string_lossy().into_owned(),
                    ));
                }
                SubmitPlan::Invalid(message) => {
                    if let Some(p) = picker.as_mut() {
                        p.set_error(message);
                    }
                    if model.status == "Checking workspace path…" {
                        model.status.clear();
                    }
                }
            }
        }
        CloneEvent::Progress {
            generation,
            url,
            line,
        } => {
            if clone_event_is_current(generation, CLONE_GENERATION.load(Ordering::SeqCst))
                && let Some(p) = picker.as_mut()
                && p.cloning_url() == Some(url.as_str())
            {
                p.set_clone_progress(line);
            }
        }
        CloneEvent::Done(o) => {
            // Only honor a result the picker is still awaiting — a cancel (or a
            // move to another clone) abandons it rather than yanking the user
            // into a workspace they dismissed.
            let awaited =
                clone_event_is_current(o.generation, CLONE_GENERATION.load(Ordering::SeqCst))
                    && picker
                        .as_ref()
                        .is_some_and(|p| p.cloning_url() == Some(o.url.as_str()));
            if !awaited {
                return;
            }
            match o.result {
                Ok(()) => {
                    *picker = None;
                    let dest = o.dest.to_string_lossy().into_owned();
                    let landed_notice = o.initialization_error.map(|error| {
                        tracing::warn!(%error, "workspace submodules were not initialized");
                        format!("submodules were not initialized: {error}")
                    });
                    crate::workspace_switch_prep::request_workspace_create_with_notice(
                        &dest,
                        landed_notice,
                        pending_switch,
                        switch_tx,
                        waker,
                        cfg,
                        &mut model.status,
                    );
                }
                Err(e) => {
                    if let Some(p) = picker.as_mut() {
                        p.set_error(format!(
                            "clone failed: {}",
                            thegn_core::ci_log::redact(&e.to_string())
                        ));
                    }
                }
            }
        }
    }
}

/// Map a [`crate::workspace_picker::PickerOutcome`] onto the shared workspace
/// flows: cancel, queue a workspace open/create, clone, or offer new-project
/// creation. Owns the picker's lifecycle through a clone or invalid input.
#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_picker_outcome(
    outcome: crate::workspace_picker::PickerOutcome,
    picker: &mut Option<crate::workspace_picker::WorkspacePicker>,
    clone_tx: &tokio::sync::mpsc::UnboundedSender<CloneEvent>,
    waker: &termwiz::terminal::TerminalWaker,
    pending_switch: &mut crate::workspace_switch_prep::PendingSwitch,
    switch_tx: &tokio::sync::mpsc::UnboundedSender<crate::workspace_switch_prep::SwitchResult>,
    model: &mut FrameModel,
    cfg: &thegn_core::config::Config,
) {
    // Opening an existing repo needs the loop waker for its switch request;
    // every other outcome goes through the testable worker path below.
    if let crate::workspace_picker::PickerOutcome::OpenRepo(path) = outcome {
        next_clone_generation();
        *picker = None;
        crate::workspace_switch_prep::request_workspace_create(
            &path,
            pending_switch,
            switch_tx,
            waker,
            cfg,
            &mut model.status,
        );
        return;
    }
    let wake = waker.clone();
    handle_picker_outcome_with(
        outcome,
        picker,
        clone_tx,
        model,
        cfg,
        move || wake_clone_loop_best_effort(&wake),
        |input, cfg| plan_new_workspace_input(&input, &cfg),
    );
}

#[allow(clippy::too_many_arguments)]
fn handle_picker_outcome_with(
    outcome: crate::workspace_picker::PickerOutcome,
    picker: &mut Option<crate::workspace_picker::WorkspacePicker>,
    clone_tx: &tokio::sync::mpsc::UnboundedSender<CloneEvent>,
    model: &mut FrameModel,
    cfg: &thegn_core::config::Config,
    wake_loop: impl FnOnce() + Send + 'static,
    planner: impl FnOnce(String, thegn_core::config::Config) -> SubmitPlan + Send + 'static,
) {
    use crate::workspace_picker::PickerOutcome;
    match outcome {
        PickerOutcome::Pending => {}
        PickerOutcome::Cancel => {
            next_clone_generation();
            *picker = None;
            model.status = "project creation cancelled".into();
        }
        // Handled by `handle_picker_outcome`, which owns the loop waker.
        PickerOutcome::OpenRepo(_) => {}
        PickerOutcome::Manual(input) => {
            let generation = next_clone_generation();
            if let Some(p) = picker.as_mut() {
                p.begin_check(input.clone());
            }
            model.status = "Checking workspace path…".into();
            let permits = CLASSIFICATION_JOBS
                .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(MAX_CLASSIFICATION_JOBS)))
                .clone();
            let permit = match permits.try_acquire_owned() {
                Ok(permit) => permit,
                Err(_) => {
                    if let Some(p) = picker.as_mut() {
                        p.set_error("workspace path checks are busy; try again shortly");
                    }
                    if model.status == "Checking workspace path…" {
                        model.status.clear();
                    }
                    return;
                }
            };
            let tx = clone_tx.clone();
            let plan_cfg = cfg.clone();
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let plan = planner(input.clone(), plan_cfg);
                send_clone_event_best_effort(
                    &tx,
                    CloneEvent::Planned {
                        generation,
                        input,
                        plan,
                    },
                );
                wake_loop();
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("tg-wscreate-{}-{}", std::process::id(), name))
    }

    fn probe_run(
        end: thegn_proc::End,
        group: thegn_proc::GroupState,
        leader: thegn_proc::Leader,
    ) -> thegn_proc::Run {
        thegn_proc::Run {
            end,
            group,
            leader,
            leader_exited_first: true,
            idle_expired: false,
            stdout: thegn_proc::Capture {
                eof: true,
                ..thegn_proc::Capture::default()
            },
            stderr: thegn_proc::Capture::default(),
            containment: thegn_proc::Containment::ProcessGroup,
        }
    }

    fn probe_status(script: &str) -> Option<ExitStatus> {
        let mut command = crate::platform::gate_test_shell(script)?;
        thegn_proc::run(
            &mut command,
            &thegn_proc::Limits::silent(Duration::from_secs(10)),
            &AtomicBool::new(false),
        )
        .exit_status()
    }

    #[test]
    fn map_probe_maps_every_non_exit_end() {
        use thegn_proc::{End, GroupState, Leader, Which};
        let err = |end: End| {
            format!(
                "{:#}",
                map_probe(
                    probe_run(end, GroupState::Unknown, Leader::NotSpawned),
                    "probe"
                )
                .unwrap_err()
            )
        };
        let spawn = err(End::Spawn(std::io::Error::other("nope")));
        assert!(spawn.contains("probe") && spawn.contains("nope"), "{spawn}");
        assert!(err(End::Supervise(std::io::Error::other("wait"))).contains("supervise probe"));
        assert!(err(End::Cancelled).contains("probe cancelled"));
        assert!(err(End::TimedOut).contains("probe timed out"));
        assert!(err(End::OutputLimit(Which::Stdout)).contains("probe output too large"));
        assert!(err(End::OutputLimit(Which::Stderr)).contains("probe output too large"));
    }

    #[test]
    fn map_probe_timeout_beats_survivors() {
        use thegn_proc::{End, GroupState, Leader};
        let run = probe_run(End::TimedOut, GroupState::Survivors, Leader::Detached);
        let text = format!("{:#}", map_probe(run, "probe").unwrap_err());
        assert!(text.contains("timed out"), "{text}");
    }

    #[test]
    fn map_probe_survivors_and_unreaped_are_errors() {
        use thegn_proc::{End, GroupState, Leader};
        if let Some(status) = probe_status("exit 0") {
            let run = probe_run(
                End::LeaderExited,
                GroupState::Survivors,
                Leader::Reaped(status),
            );
            let text = format!("{:#}", map_probe(run, "probe").unwrap_err());
            assert!(text.contains("survived"), "{text}");
        }
        for leader in [
            Leader::Detached,
            Leader::NotSpawned,
            Leader::ReapFailed(std::io::Error::other("reap")),
        ] {
            let run = probe_run(End::LeaderExited, GroupState::Drained, leader);
            assert!(map_probe(run, "probe").is_err());
        }
    }

    #[test]
    fn map_probe_undrained_stdout_after_clean_exit_is_an_error() {
        use thegn_proc::{End, GroupState, Leader};
        let Some(status) = probe_status("exit 0") else {
            return;
        };
        let mut run = probe_run(
            End::LeaderExited,
            GroupState::Drained,
            Leader::Reaped(status),
        );
        run.stdout.eof = false;
        let text = format!("{:#}", map_probe(run, "probe").unwrap_err());
        assert!(text.contains("incomplete"), "{text}");
    }

    #[test]
    fn map_probe_success_and_failure_decode_stdout() {
        use thegn_proc::{End, GroupState, Leader};
        let Some(ok) = probe_status("exit 0") else {
            return;
        };
        let mut run = probe_run(
            End::LeaderExited,
            GroupState::Terminated,
            Leader::Reaped(ok),
        );
        run.stdout.bytes = vec![b'o', b'k', 0xff];
        let (status, text) = map_probe(run, "probe").unwrap();
        assert!(status.success());
        assert_eq!(text, "ok\u{fffd}");
        let Some(one) = probe_status("exit 1") else {
            return;
        };
        let run = probe_run(End::LeaderExited, GroupState::Drained, Leader::Reaped(one));
        let (status, text) = map_probe(run, "probe").unwrap();
        assert_eq!(status.code(), Some(1));
        assert!(text.is_empty());
    }

    #[test]
    fn run_git_probe_kills_a_probe_that_outlives_its_deadline() {
        let Some(mut command) = crate::platform::gate_test_shell("sleep 30") else {
            return;
        };
        let err =
            run_git_probe(&mut command, "slow probe", Duration::from_millis(100)).unwrap_err();
        assert!(
            format!("{err:#}").contains("slow probe timed out"),
            "{err:#}"
        );
    }

    #[test]
    fn run_git_probe_rejects_oversized_output() {
        let Some(mut command) = crate::platform::gate_test_shell("head -c 20000 /dev/zero") else {
            return;
        };
        let err = run_git_probe(&mut command, "big probe", Duration::from_secs(10)).unwrap_err();
        assert!(
            format!("{err:#}").contains("big probe output too large"),
            "{err:#}"
        );
    }

    #[test]
    fn configured_clone_remote_name_reads_config_or_defaults_to_origin() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let output = fixture_git(&repo, &["init", "-q"]);
        assert!(output.status.success());
        let isolated = || {
            let mut command = thegn_core::util::git_cmd(&repo);
            command
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1");
            command
        };
        let name = clone_remote_name_with(isolated()).unwrap();
        assert_eq!(name, "origin");
        let output = fixture_git(&repo, &["config", "clone.defaultRemoteName", "upstream"]);
        assert!(output.status.success());
        assert_eq!(clone_remote_name_with(isolated()).unwrap(), "upstream");
    }

    #[test]
    fn progress_lines_split_on_cr_and_lf() {
        // git rewrites the transfer counter in place with '\r', then ends the
        // final line with '\n'. Each rewrite is a distinct segment; blanks and
        // whitespace are dropped/trimmed.
        let data = b"Cloning into 'x'...\nReceiving objects:  10% (1/10)\r\
Receiving objects: 100% (10/10)\rdone.\n";
        let mut lines = Vec::new();
        stream_progress_lines(std::io::Cursor::new(&data[..]), |l| lines.push(l));
        assert_eq!(
            lines,
            vec![
                "Cloning into 'x'...",
                "Receiving objects:  10% (1/10)",
                "Receiving objects: 100% (10/10)",
                "done.",
            ]
        );
    }

    #[test]
    fn resolve_workspace_input_classifies_without_touching_the_state_db() {
        let state = thegn_core::testenv::IsolatedState::new();
        let scratch = tempfile::tempdir().unwrap();
        let proj = scratch.path().join("proj");
        std::fs::create_dir(&proj).unwrap();
        let initialized = fixture_git(&proj, &["init"]);
        assert!(initialized.status.success());
        let plain = scratch.path().join("plain");
        std::fs::create_dir(&plain).unwrap();

        let resolved = resolve_workspace_input(
            proj.to_str().unwrap(),
            &thegn_core::config::Config::default(),
        )
        .unwrap();
        assert!(matches!(
            resolved,
            WorkspaceResolution::Repo { root, name }
                if root == std::fs::canonicalize(&proj).unwrap() && name == "proj"
        ));
        let resolved = resolve_workspace_input(
            plain.to_str().unwrap(),
            &thegn_core::config::Config::default(),
        )
        .unwrap();
        assert!(matches!(
            resolved,
            WorkspaceResolution::NotARepo(path)
                if path == std::fs::canonicalize(&plain).unwrap()
        ));
        let missing = scratch.path().join("missing");
        let error = resolve_workspace_input(
            missing.to_str().unwrap(),
            &thegn_core::config::Config::default(),
        );
        let error = match error {
            Ok(_) => panic!("missing input should fail resolution"),
            Err(error) => error,
        };
        assert!(format!("{error}").contains("path does not exist"));
        assert!(!state.state_home().join("thegn/thegn.db").exists());
    }

    #[test]
    fn seed_workspace_create_returns_the_db_shaped_entry() {
        let _state = crate::testenv::IsolatedState::new();
        let db = thegn_core::db::Db::open().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let initialized = fixture_git(&repo, &["init"]);
        assert!(initialized.status.success());

        let outcome =
            seed_workspace_create(&db, &repo, "label", &thegn_core::config::Config::default())
                .unwrap();
        let crate::workspace_switch_prep::CreateOutcome::Repo {
            root,
            prepared,
            sidebar_entry,
        } = outcome
        else {
            panic!("initialized git repository should be prepared as a repo")
        };
        assert_eq!(root, repo.to_string_lossy().into_owned());
        assert_eq!(prepared.worktrees[0].kind, crate::session::GroupKind::Home);
        let session = crate::session::Session {
            id: root.clone(),
            worktrees: prepared.worktrees.clone(),
            active: prepared.active,
        };
        let expected = crate::hydrate::workspace_list(&session, Some(&db))
            .into_iter()
            .find(|(_, _, _, repo_path)| repo_path == &root)
            .expect("seeded workspace should be in the hydrated list");
        assert_eq!(sidebar_entry, Some(expected.clone()));
        let slug = expected.0;
        assert_eq!(
            prepared.worktrees[0].name,
            thegn_core::repo::home_tab(&slug)
        );
        assert!(
            db.workspaces()
                .unwrap()
                .iter()
                .any(|row| row.repo_path == root)
        );
    }

    #[test]
    fn clone_banner_does_not_count_as_remote_activity() {
        let mut activity_bytes = 0;
        let mut lines = ProgressLines::default();
        lines.feed(
            b"Cloning into 'x'...\nremote\n",
            |_| {},
            || activity_bytes += 1,
        );
        lines.finish(|_| {});
        assert_eq!(activity_bytes, "remote".len());
    }

    /// Feed `data` in `chunk`-byte pieces; returns the lines and the activity count.
    fn split_progress(data: &[u8], chunk: usize) -> (Vec<String>, usize) {
        let mut lines = Vec::new();
        let mut activity = 0;
        let mut splitter = ProgressLines::default();
        for piece in data.chunks(chunk) {
            splitter.feed(piece, |line| lines.push(line), || activity += 1);
        }
        splitter.finish(|line| lines.push(line));
        (lines, activity)
    }

    #[test]
    fn progress_splitter_banner_only_input_is_not_activity() {
        for chunk in [1, 3, 64] {
            let (lines, activity) = split_progress(b"Cloning into 'widget'...\n", chunk);
            assert_eq!(lines, vec!["Cloning into 'widget'..."]);
            assert_eq!(activity, 0, "chunk size {chunk}");
        }
    }

    #[test]
    fn progress_splitter_cr_segments_are_lines_and_activity() {
        let data =
            b"Cloning into 'x'...\nReceiving objects:  50% (1/2)\rReceiving objects: 100% (2/2)\r";
        let (lines, activity) = split_progress(data, data.len());
        assert_eq!(
            lines,
            vec![
                "Cloning into 'x'...",
                "Receiving objects:  50% (1/2)",
                "Receiving objects: 100% (2/2)",
            ]
        );
        assert!(activity > 0);
    }

    #[test]
    fn progress_splitter_clips_an_oversized_segment() {
        let mut data = vec![b'y'; MAX_PROGRESS_SEGMENT * 3];
        data.extend_from_slice(b"\rnext\n");
        for chunk in [1, 100, data.len()] {
            let (lines, _) = split_progress(&data, chunk);
            assert_eq!(lines.len(), 2, "chunk size {chunk}");
            assert_eq!(lines[0].len(), MAX_PROGRESS_SEGMENT);
            assert_eq!(lines[1], "next");
        }
    }

    #[test]
    fn progress_splitter_is_independent_of_chunking() {
        let data = b"Cloning into 'x'...\nremote: Enumerating objects: 3, done.\n\
remote: Counting objects:  33% (1/3)\rremote: Counting objects: 100% (3/3), done.\n\
Receiving objects: 100% (3/3)\r\n  \n\x1b[31mtail without terminator";
        let whole = split_progress(data, data.len());
        let bytewise = split_progress(data, 1);
        let odd = split_progress(data, 7);
        assert_eq!(whole, bytewise);
        assert_eq!(whole, odd);
        assert!(
            whole
                .0
                .last()
                .is_some_and(|line| line.ends_with("tail without terminator"))
        );
        assert!(whole.1 > 0);
    }

    #[test]
    fn progress_lines_flush_trailing_without_terminator() {
        let mut lines = Vec::new();
        stream_progress_lines(std::io::Cursor::new(b"no newline".as_slice()), |l| {
            lines.push(l)
        });
        assert_eq!(lines, vec!["no newline"]);
    }

    #[test]
    fn progress_lines_cap_delimiter_free_segments() {
        let data = vec![b'x'; 1024 * 1024];
        let mut lines = Vec::new();
        stream_progress_lines(std::io::Cursor::new(data), |line| lines.push(line));
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].len(), MAX_PROGRESS_SEGMENT);
    }

    #[test]
    fn progress_lines_redact_credentials_and_strip_controls() {
        let mut lines = Vec::new();
        stream_progress_lines(
            std::io::Cursor::new(b"https://user:tok@host/x \x1b[31mred\x1b[0m\n".as_slice()),
            |line| lines.push(line),
        );
        assert_eq!(lines.len(), 1);
        assert!(!lines[0].contains("tok"));
        assert!(!lines[0].contains('\u{1b}'));
    }

    #[test]
    fn progress_throttle_coalesces_and_flushes_newest_line() {
        let start = Instant::now();
        let mut throttle = ProgressThrottle::new(Duration::from_millis(100));
        let mut emitted = Vec::new();
        for index in 0..10_000 {
            if let Some(line) = throttle.offer(
                format!("line-{index}"),
                start + Duration::from_micros(index * 100),
            ) {
                emitted.push(line);
            }
        }
        emitted.extend(throttle.flush());
        assert!(emitted.len() <= 11, "emitted {} events", emitted.len());
        assert_eq!(emitted.last().map(String::as_str), Some("line-9999"));
    }

    #[test]
    fn clone_generation_fences_old_events_and_each_begin_is_unique() {
        let _guard = CLONE_GENERATION_TEST_LOCK.lock().unwrap();
        let first = next_clone_generation();
        let second = next_clone_generation();
        assert_ne!(first, second);
        assert!(!clone_event_is_current(first, second));
        assert!(clone_event_is_current(second, second));
    }

    #[test]
    fn clone_shutdown_wait_returns_immediately_when_idle_and_is_bounded_when_running() {
        let idle = Mutex::new(CloneSupervisorState::default());
        let changed = Condvar::new();
        assert!(wait_for_clone_supervisor(
            &idle,
            &changed,
            Duration::from_secs(1)
        ));

        let running = Mutex::new(CloneSupervisorState {
            running: true,
            pending: None,
        });
        let started = Instant::now();
        assert!(!wait_for_clone_supervisor(
            &running,
            &changed,
            Duration::from_millis(20)
        ));
        assert!(started.elapsed() < Duration::from_millis(250));
    }

    #[test]
    fn shutdown_clones_invalidates_the_current_generation() {
        let _guard = CLONE_GENERATION_TEST_LOCK.lock().unwrap();
        let old_generation = CLONE_GENERATION.load(Ordering::SeqCst);
        assert!(clone_event_is_current(
            old_generation,
            CLONE_GENERATION.load(Ordering::SeqCst)
        ));
        assert!(shutdown_clones(Duration::from_millis(20)));
        assert!(!clone_event_is_current(
            old_generation,
            CLONE_GENERATION.load(Ordering::SeqCst)
        ));
    }

    #[test]
    fn clone_supervisor_catches_job_panics() {
        assert!(catch_clone_job(|| panic!("injected clone job panic")).is_err());
    }

    #[test]
    fn clone_run_error_maps_every_end() {
        use CloneEndClass::{Cancelled, LeaderExited, TimedOut};
        assert_eq!(
            clone_run_error(TimedOut, true, false),
            Some(CloneStopReason::ConnectTimeout)
        );
        assert_eq!(
            clone_run_error(TimedOut, true, true),
            Some(CloneStopReason::IdleTimeout)
        );
        assert_eq!(
            clone_run_error(TimedOut, false, false),
            Some(CloneStopReason::TotalTimeout)
        );
        assert_eq!(
            clone_run_error(TimedOut, false, true),
            Some(CloneStopReason::TotalTimeout)
        );
        for (idle, activity) in [(false, false), (true, false), (false, true), (true, true)] {
            assert_eq!(
                clone_run_error(Cancelled, idle, activity),
                Some(CloneStopReason::Cancelled)
            );
            assert_eq!(clone_run_error(LeaderExited, idle, activity), None);
        }
    }

    #[test]
    fn map_clone_run_messages_follow_probe_precedence() {
        use thegn_proc::{End, GroupState, Leader};
        let staging = std::path::Path::new("/staging");
        let (Some(ok), Some(bad)) = (probe_status("exit 0"), probe_status("exit 3")) else {
            return;
        };
        let success = || Leader::Reaped(ok);
        let failure = || Leader::Reaped(bad);
        let message = |run: thegn_proc::Run, activity: bool| {
            map_clone_run(run, activity, staging)
                .map_err(|error| error.to_string())
                .err()
        };

        assert_eq!(
            message(
                probe_run(End::LeaderExited, GroupState::Drained, success()),
                false
            ),
            None
        );
        assert_eq!(
            message(
                probe_run(End::LeaderExited, GroupState::Drained, failure()),
                true
            ),
            Some("git clone failed".to_string())
        );
        assert_eq!(
            message(
                probe_run(End::Cancelled, GroupState::Terminated, failure()),
                true
            ),
            Some("git clone cancelled".to_string())
        );
        let mut idle = probe_run(End::TimedOut, GroupState::Survivors, failure());
        idle.idle_expired = true;
        assert_eq!(
            message(idle, false),
            Some("git clone timed out (no response from remote)".to_string()),
            "a timeout beats surviving members"
        );
        let mut stalled = probe_run(End::TimedOut, GroupState::Terminated, failure());
        stalled.idle_expired = true;
        assert_eq!(
            message(stalled, true),
            Some("git clone timed out (stalled)".to_string())
        );
        assert_eq!(
            message(
                probe_run(End::TimedOut, GroupState::Terminated, failure()),
                true
            ),
            Some("git clone timed out".to_string())
        );
        assert_eq!(
            message(
                probe_run(End::LeaderExited, GroupState::Survivors, success()),
                true
            ),
            Some("git clone process group did not exit".to_string()),
            "surviving members fail closed even after a clean exit"
        );
        assert_eq!(
            message(
                probe_run(End::LeaderExited, GroupState::Drained, Leader::Detached),
                true
            ),
            Some("git clone was not reaped".to_string())
        );
        let spawn = message(
            probe_run(
                End::Spawn(std::io::Error::other("no git")),
                GroupState::Unknown,
                Leader::NotSpawned,
            ),
            false,
        )
        .unwrap();
        assert_eq!(spawn, "git clone into /staging");
        assert!(
            message(
                probe_run(
                    End::OutputLimit(thegn_proc::Which::Stderr),
                    GroupState::Terminated,
                    failure(),
                ),
                true,
            )
            .is_some()
        );
    }

    #[test]
    fn clone_staging_cleanup_requires_a_confirmed_reap_and_empty_group() {
        use thegn_proc::{End, GroupState, Leader};
        let Some(status) = probe_status("exit 0") else {
            return;
        };
        assert!(clone_group_is_confirmed_reaped(&probe_run(
            End::LeaderExited,
            GroupState::Drained,
            Leader::Reaped(status)
        )));

        let Some(status) = probe_status("exit 0") else {
            return;
        };
        assert!(!clone_group_is_confirmed_reaped(&probe_run(
            End::LeaderExited,
            GroupState::Survivors,
            Leader::Reaped(status)
        )));
        assert!(!clone_group_is_confirmed_reaped(&probe_run(
            End::Supervise(std::io::Error::other("group status unknown")),
            GroupState::Unknown,
            Leader::ReapFailed(std::io::Error::other("reap unconfirmed"))
        )));
    }

    #[test]
    fn clone_cancel_registration_is_raised_by_a_generation_bump() {
        let _guard = CLONE_GENERATION_TEST_LOCK.lock().unwrap();
        let current = CLONE_GENERATION.load(Ordering::SeqCst);
        let registration = CloneCancelRegistration::register(current);
        assert!(!registration.flag().load(Ordering::Acquire));
        next_clone_generation();
        assert!(registration.flag().load(Ordering::Acquire));
        drop(registration);
        assert!(
            CLONE_CANCEL
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none()
        );

        let registration = CloneCancelRegistration::register(current);
        assert!(
            registration.flag().load(Ordering::Acquire),
            "a job registering after its generation went stale starts cancelled"
        );
        drop(registration);

        let current = CLONE_GENERATION.load(Ordering::SeqCst);
        let registration = CloneCancelRegistration::register(current);
        assert!(shutdown_clones(Duration::from_millis(20)));
        assert!(registration.flag().load(Ordering::Acquire));
    }

    #[test]
    fn cancelled_clone_reports_cancelled_before_admission() {
        let temp = tempfile::tempdir().unwrap();
        let error = clone_workspace_repo_with_deadline(
            "https://example.invalid/repo.git",
            &temp.path().join("clone"),
            1,
            None,
            CloneLimits {
                total: Duration::from_secs(60),
                idle: Duration::from_secs(1),
            },
            &AtomicBool::new(true),
            |_| {},
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "git clone cancelled");
    }

    #[test]
    fn partial_clone_destination_cleanup_only_removes_new_directories() {
        let temp = tempfile::tempdir().unwrap();
        let created = temp.path().join("created");
        std::fs::create_dir(&created).unwrap();
        std::fs::write(created.join("partial"), b"partial clone").unwrap();
        remove_partial_clone_dest(&created, false);
        assert!(!created.exists());

        let preexisting = temp.path().join("preexisting");
        std::fs::create_dir(&preexisting).unwrap();
        remove_partial_clone_dest(&preexisting, true);
        assert!(preexisting.is_dir());

        let regular_file = temp.path().join("file");
        std::fs::write(&regular_file, b"keep").unwrap();
        remove_partial_clone_dest(&regular_file, false);
        assert!(regular_file.is_file());
    }

    #[test]
    fn hung_clone_deadline_reaps_local_http_process_group() {
        let temp = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop_accept = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let accept_stop = stop_accept.clone();
        let accept_thread = std::thread::spawn(move || {
            crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
            loop {
                match listener.accept() {
                    Ok((stream, _)) => return Some(stream),
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if accept_stop.load(Ordering::Acquire) {
                            return None;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("accept clone connection: {error}"),
                }
            }
        });
        let dest = temp.path().join("clone");
        let url = format!("http://{address}/x.git");
        let (tx, rx) = std::sync::mpsc::channel();
        // Below git's own low-speed abort (a user `http.lowSpeedTime = 10` makes git fail
        // first with "git clone failed"), but wide enough to survive a loaded machine.
        let idle = Duration::from_secs(6);
        let slack = Duration::from_secs(10);
        let started = Instant::now();
        let worker = std::thread::spawn(move || {
            crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
            let result = clone_workspace_repo_with_deadline(
                &url,
                &dest,
                2,
                None,
                CloneLimits {
                    total: Duration::from_secs(60),
                    idle,
                },
                &AtomicBool::new(false),
                |_| {},
            );
            tx.send(result.map_err(|error| error.to_string())).unwrap();
        });
        let result = rx.recv_timeout(Duration::from_secs(60)).unwrap();
        stop_accept.store(true, Ordering::Release);
        let elapsed = started.elapsed();
        worker.join().unwrap();
        let error = result.expect_err("a nonresponsive HTTP peer must time out");
        assert_eq!(error, "git clone timed out (no response from remote)");
        assert!(
            !error.contains("did not exit"),
            "the clone process group must be reaped, got: {error}"
        );
        assert!(
            elapsed < idle + slack,
            "clone process group took {elapsed:?} to reap"
        );
        assert!(!temp.path().join("clone").exists());
        assert_no_clone_staging(temp.path());
        assert!(
            accept_thread.join().unwrap().is_some(),
            "git contacted local peer"
        );
    }

    #[test]
    fn hung_clone_total_deadline_reaps_local_http_process_group() {
        let temp = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop_accept = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let accept_stop = stop_accept.clone();
        let accept_thread = std::thread::spawn(move || {
            crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
            loop {
                match listener.accept() {
                    Ok((stream, _)) => return Some(stream),
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if accept_stop.load(Ordering::Acquire) {
                            return None;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("accept clone connection: {error}"),
                }
            }
        });
        let dest = temp.path().join("clone");
        let url = format!("http://{address}/x.git");
        let (tx, rx) = std::sync::mpsc::channel();
        // Below git's own low-speed abort (see the connect-deadline test above).
        let total = Duration::from_secs(6);
        let slack = Duration::from_secs(10);
        let started = Instant::now();
        let worker = std::thread::spawn(move || {
            crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
            let result = clone_workspace_repo_with_deadline(
                &url,
                &dest,
                3,
                None,
                CloneLimits {
                    total,
                    idle: Duration::from_secs(60),
                },
                &AtomicBool::new(false),
                |_| {},
            );
            tx.send(result.map_err(|error| error.to_string())).unwrap();
        });
        let result = rx.recv_timeout(Duration::from_secs(60)).unwrap();
        stop_accept.store(true, Ordering::Release);
        let elapsed = started.elapsed();
        worker.join().unwrap();
        let error = result.expect_err("a nonresponsive HTTP peer must time out");
        assert_eq!(error, "git clone timed out");
        assert!(
            !error.contains("did not exit"),
            "the clone process group must be reaped, got: {error}"
        );
        assert!(
            elapsed < total + slack,
            "clone process group took {elapsed:?} to reap"
        );
        assert!(!temp.path().join("clone").exists());
        assert_no_clone_staging(temp.path());
        assert!(
            accept_thread.join().unwrap().is_some(),
            "git contacted local peer"
        );
    }

    #[test]
    fn plan_classifies_git_urls_as_clone() {
        let cfg = thegn_core::config::Config::default();
        match plan_new_workspace_input("https://github.com/acme/widget.git", &cfg) {
            SubmitPlan::Clone { url, dest } => {
                assert_eq!(url, "https://github.com/acme/widget.git");
                assert!(
                    dest.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("widget-")
                );
            }
            other => panic!("expected Clone, got {other:?}"),
        }
        // ssh remotes too
        assert!(matches!(
            plan_new_workspace_input("git@github.com:acme/widget.git", &cfg),
            SubmitPlan::Clone { .. }
        ));
        for url in [
            "ssh://blake@host/repo.git",
            "ssh://APKA123@git-codecommit.us-east-1.amazonaws.com/v1/repos/repo",
        ] {
            assert!(
                matches!(
                    plan_new_workspace_input(url, &cfg),
                    SubmitPlan::Clone { .. }
                ),
                "SSH usernames are part of clone transport identity: {url}"
            );
        }
    }

    #[test]
    fn destination_keys_distinguish_same_name_origins_and_reject_unsafe_urls() {
        let cfg = thegn_core::config::Config::default();
        let a = workspace_clone_dest("https://github.com/acme/repo.git", &cfg).unwrap();
        let b = workspace_clone_dest("https://github.com/other/repo.git", &cfg).unwrap();
        assert_ne!(a, b, "owner is part of the canonical origin digest");
        for invalid in [
            "https://github.com/acme/../repo.git",
            "https://github.com/acme/%2e%2e/repo.git",
            "https://user:secret@github.com/acme/repo.git",
            "https://github.com/acme/repo.git?token=secret",
            "https://github.com/acme/repo\\..\\escape.git",
        ] {
            assert!(
                matches!(
                    plan_new_workspace_input(invalid, &cfg),
                    SubmitPlan::Invalid(_)
                ),
                "{invalid}"
            );
        }
    }

    #[test]
    fn parse_workspace_url_rejects_windows_root_control_and_encoded_forms() {
        let mut rejected = vec![
            "https://github.com/acme/C:/repo.git".to_owned(),
            "https://github.com/acme/c:/repo.git".to_owned(),
            "git@github.com:C:/repo.git".to_owned(),
            "ssh://host//server/share/repo.git".to_owned(),
            "https://github.com//acme/repo.git".to_owned(),
            "git@github.com:/abs/repo.git".to_owned(),
            "https://github.com/acme/repo\\x.git".to_owned(),
            "git@github.com:acme\\repo.git".to_owned(),
            "https://github.com/acme/repo.git\n".to_owned(),
            "https://github.com/acme/re\u{7}po.git".to_owned(),
            "https://github.com/acme/repo%0A.git".to_owned(),
            "https://github.com/acme/%5Cx/repo.git".to_owned(),
            "git@github.com:acme/%5Cx/repo.git".to_owned(),
            "https://github.com/acme/%2E%2E/repo.git".to_owned(),
            "https://github.com/acme/%252e/repo.git".to_owned(),
            "https://github.com/acme/repo%00.git".to_owned(),
            "https://github.com/acme/.hidden".to_owned(),
            "https://github.com/acme/repo.".to_owned(),
            "https://github.com/acme/.git".to_owned(),
            "https://github.com/acme/repo.git#frag".to_owned(),
            "git@github.com:acme/repo?token=secret".to_owned(),
            "git@github.com:acme/repo#frag".to_owned(),
            "ftp://host/acme/repo.git".to_owned(),
            "git@:acme/repo.git".to_owned(),
            "git@host@evil:acme/repo.git".to_owned(),
        ];
        rejected.push(format!("https://github.com/{}", "a".repeat(2100)));
        rejected.push(format!("https://github.com/acme/{}", "a".repeat(129)));

        for input in rejected {
            assert!(
                parse_workspace_url(&input).is_err(),
                "unsafe workspace URL was accepted: {input:?}"
            );
        }
    }

    #[test]
    fn parse_workspace_url_keeps_credentials_and_separators_out_of_identity() {
        for input in [
            "https://user:secret@github.com/acme/repo.git",
            "https://user@github.com/acme/repo.git",
        ] {
            let error = match parse_workspace_url(input) {
                Err(error) => error,
                Ok(_) => panic!("credential-bearing URL was accepted: {input}"),
            };
            let error_text = format!("{error:#}");
            assert!(
                !error_text.contains("secret"),
                "credential leaked: {error_text}"
            );
            assert!(
                !error_text.contains("user"),
                "username leaked: {error_text}"
            );
        }

        let accepted = vec![
            "https://github.com/acme/repo.git".to_owned(),
            "git@github.com:acme/repo.git".to_owned(),
            "git://example.org/a/b/c/repo".to_owned(),
            format!("https://github.com/acme/{}", "a".repeat(128)),
        ];
        for input in accepted {
            let parsed = parse_workspace_url(&input).unwrap();
            assert!(
                !parsed.canonical_origin.contains('@'),
                "canonical origin retained credentials: {}",
                parsed.canonical_origin
            );
            assert!(
                parsed
                    .destination_name
                    .chars()
                    .all(|c| c.is_ascii_lowercase()
                        || c.is_ascii_digit()
                        || matches!(c, '_' | '-')),
                "destination name has an unsafe character: {}",
                parsed.destination_name
            );
            assert!(
                !parsed.destination_name.contains('.'),
                "destination name contains a path separator-like dot: {}",
                parsed.destination_name
            );
            let suffix = parsed
                .destination_name
                .rsplit_once('-')
                .map(|(_, suffix)| suffix)
                .unwrap_or("");
            assert_eq!(suffix.len(), 16, "destination suffix is not 16 hex digits");
            assert!(
                suffix
                    .chars()
                    .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)),
                "destination suffix is not lowercase hexadecimal: {suffix}"
            );
            assert!(
                parsed.destination_name.len() <= 128 + 1 + 16,
                "destination name exceeds its bounded shape: {}",
                parsed.destination_name
            );
            let destination = std::path::PathBuf::from("/ws").join(&parsed.destination_name);
            assert_eq!(
                destination.parent(),
                Some(std::path::Path::new("/ws")),
                "destination name escaped the workspace root: {}",
                destination.display()
            );
        }

        assert!(parse_workspace_url("ssh://deploy@host.example/acme/repo.git").is_err());
        let scp = parse_workspace_url("git@github.com:acme/repo.git").unwrap();
        let ssh = parse_workspace_url("ssh://github.com/acme/repo.git").unwrap();
        assert_ne!(scp.canonical_origin, ssh.canonical_origin);
        assert_ne!(scp.destination_name, ssh.destination_name);
        let temp = tempfile::tempdir().unwrap();
        let cfg = thegn_core::config::Config {
            workspaces_dir: temp.path().to_string_lossy().into_owned(),
            ..thegn_core::config::Config::default()
        };
        let scp_dest = workspace_clone_dest("git@github.com:acme/repo.git", &cfg).unwrap();
        let ssh_dest = workspace_clone_dest("ssh://github.com/acme/repo.git", &cfg).unwrap();
        assert_ne!(scp_dest, ssh_dest);
        let scp_repo = committed_fixture_repo(temp.path());
        assert!(
            fixture_git(
                &scp_repo,
                &["remote", "add", "origin", "git@github.com:acme/repo.git"]
            )
            .status
            .success()
        );
        write_clone_completion_marker(&scp_repo, &scp.canonical_origin, 1, "origin").unwrap();
        std::fs::rename(&scp_repo, &scp_dest).unwrap();
        assert!(matches!(
            plan_new_workspace_input("ssh://github.com/acme/repo.git", &cfg),
            SubmitPlan::Clone { .. }
        ));
        for input in [
            "git@github.com:acme/repo?token=secret",
            "git@github.com:acme/repo#secret",
        ] {
            assert!(parse_workspace_url(input).is_err());
            assert_eq!(workspace_repo_display(input), "repository");
            let message =
                match plan_new_workspace_input(input, &thegn_core::config::Config::default()) {
                    SubmitPlan::Invalid(message) => message,
                    other => panic!("unsafe SCP URL was not rejected: {other:?}"),
                };
            assert!(!message.contains("secret"));
        }

        let canonical = parse_workspace_url("https://github.com/acme/repo.git").unwrap();
        for alias in [
            "https://GitHub.com/acme/repo.git/",
            "https://github.com:443/acme/repo.git",
        ] {
            let parsed_alias = parse_workspace_url(alias).unwrap();
            assert_eq!(
                parsed_alias.destination_name, canonical.destination_name,
                "spelling alias changed the destination: {alias}"
            );
        }
        let suffix_variant = parse_workspace_url("https://github.com/acme/repo").unwrap();
        assert_ne!(
            suffix_variant.destination_name, canonical.destination_name,
            "a .git suffix is not proof that two repository paths are aliases"
        );
    }

    #[test]
    fn existing_url_destination_is_reused_only_when_origin_matches() {
        let mut cfg = thegn_core::config::Config::default();
        let root = tmp("existing-url-dest");
        std::fs::remove_dir_all(&root).unwrap_or(());
        std::fs::create_dir_all(&root).unwrap();
        cfg.workspaces_dir = root.to_string_lossy().into_owned();
        let url = "https://github.com/acme/repo.git";
        let dest = workspace_clone_dest(url, &cfg).unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        assert!(fixture_git(&dest, &["init", "-q"]).status.success());
        assert!(
            fixture_git(&dest, &["remote", "add", "origin", url])
                .status
                .success()
        );
        assert!(matches!(
            plan_new_workspace_input(url, &cfg),
            SubmitPlan::Invalid(_)
        ));
        assert!(resolve_workspace_input(url, &cfg).is_err());
        write_clone_completion_marker(
            &dest,
            &parse_workspace_url(url).unwrap().canonical_origin,
            3,
            "origin",
        )
        .unwrap();
        assert!(matches!(
            plan_new_workspace_input(url, &cfg),
            SubmitPlan::Local(ref path) if path == url
        ));
        assert!(resolve_workspace_input(url, &cfg).is_ok());

        std::fs::write(
            dest.join(".git/config"),
            "[remote \"origin\"]\n\turl = https://github.com/other/repo.git\n",
        )
        .unwrap();
        assert!(matches!(
            plan_new_workspace_input(url, &cfg),
            SubmitPlan::Invalid(_)
        ));

        std::fs::remove_dir_all(&dest).unwrap();
        let legacy = root.join("repo");
        std::fs::create_dir_all(&legacy).unwrap();
        assert!(fixture_git(&legacy, &["init", "-q"]).status.success());
        assert!(
            fixture_git(&legacy, &["remote", "add", "origin", url])
                .status
                .success()
        );
        assert!(matches!(
            plan_new_workspace_input(url, &cfg),
            SubmitPlan::Invalid(_)
        ));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn custom_clone_remote_name_is_used_for_url_reuse() {
        let temp = tempfile::tempdir().unwrap();
        let cfg = thegn_core::config::Config {
            workspaces_dir: temp.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        let url = "https://github.com/acme/custom-remote.git";
        let dest = workspace_clone_dest(url, &cfg).unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        assert!(fixture_git(&dest, &["init", "-q"]).status.success());
        assert!(
            fixture_git(&dest, &["config", "user.name", "Test User"])
                .status
                .success()
        );
        assert!(
            fixture_git(&dest, &["config", "user.email", "test@example.invalid"])
                .status
                .success()
        );
        std::fs::write(dest.join("tracked"), b"tracked\n").unwrap();
        assert!(fixture_git(&dest, &["add", "tracked"]).status.success());
        assert!(
            fixture_git(
                &dest,
                &["-c", "commit.gpgsign=false", "commit", "-m", "fixture"]
            )
            .status
            .success()
        );
        assert!(
            fixture_git(&dest, &["config", "clone.defaultRemoteName", "upstream"])
                .status
                .success()
        );
        assert!(
            fixture_git(&dest, &["remote", "add", "upstream", url])
                .status
                .success()
        );
        write_clone_completion_marker(
            &dest,
            &parse_workspace_url(url).unwrap().canonical_origin,
            9,
            "upstream",
        )
        .unwrap();

        assert_eq!(configured_clone_remote_name(&dest).unwrap(), "upstream");
        assert!(matches!(
            plan_new_workspace_input(url, &cfg),
            SubmitPlan::Local(_)
        ));
        assert!(resolve_workspace_input(url, &cfg).is_ok());
    }

    #[test]
    fn existing_url_destination_with_missing_object_database_is_not_reused() {
        let mut cfg = thegn_core::config::Config::default();
        let root = tmp("incomplete-url-dest");
        std::fs::remove_dir_all(&root).unwrap_or(());
        cfg.workspaces_dir = root.to_string_lossy().into_owned();
        let url = "https://github.com/acme/repo.git";
        let dest = workspace_clone_dest(url, &cfg).unwrap();
        std::fs::create_dir_all(dest.join(".git")).unwrap();
        std::fs::write(
            dest.join(".git/config"),
            "[remote \"origin\"]\n\turl = https://github.com/acme/repo.git\n",
        )
        .unwrap();
        std::fs::write(dest.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();

        assert!(matches!(
            plan_new_workspace_input(url, &cfg),
            SubmitPlan::Invalid(_)
        ));
        assert!(resolve_workspace_input(url, &cfg).is_err());
        assert!(dest.join(".git/config").is_file());

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn existing_url_destination_symlink_is_not_reused() {
        use std::os::unix::fs::symlink;

        let mut cfg = thegn_core::config::Config::default();
        let root = tmp("symlinked-url-dest");
        let outside = tmp("symlinked-url-repo");
        std::fs::remove_dir_all(&root).unwrap_or(());
        std::fs::remove_dir_all(&outside).unwrap_or(());
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        assert!(fixture_git(&outside, &["init", "-q"]).status.success());
        assert!(
            fixture_git(
                &outside,
                &[
                    "remote",
                    "add",
                    "origin",
                    "https://github.com/acme/repo.git"
                ]
            )
            .status
            .success()
        );
        cfg.workspaces_dir = root.to_string_lossy().into_owned();

        let url = "https://github.com/acme/repo.git";
        let dest = workspace_clone_dest(url, &cfg).unwrap();
        symlink(&outside, &dest).unwrap();

        assert!(matches!(
            plan_new_workspace_input(url, &cfg),
            SubmitPlan::Invalid(_)
        ));
        assert!(resolve_workspace_input(url, &cfg).is_err());
        assert!(outside.join(".git/HEAD").is_file());

        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn existing_url_destination_with_redirected_git_metadata_is_not_reused() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let temp = tempfile::tempdir().unwrap();
            let cfg = thegn_core::config::Config {
                workspaces_dir: temp.path().to_string_lossy().into_owned(),
                ..thegn_core::config::Config::default()
            };
            let url = "https://github.com/acme/redirected.git";
            let dest = workspace_clone_dest(url, &cfg).unwrap();
            let outside = temp.path().join("outside.git");
            std::fs::create_dir_all(&dest).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            assert!(
                fixture_git(&outside, &["init", "--bare", "-q"])
                    .status
                    .success()
            );
            symlink(&outside, dest.join(".git")).unwrap();

            assert!(matches!(
                plan_new_workspace_input(url, &cfg),
                SubmitPlan::Invalid(_)
            ));
            assert!(resolve_workspace_input(url, &cfg).is_err());
        }
    }

    #[test]
    fn existing_url_destination_with_external_object_alternates_is_not_reused() {
        let temp = tempfile::tempdir().unwrap();
        let cfg = thegn_core::config::Config {
            workspaces_dir: temp.path().to_string_lossy().into_owned(),
            ..thegn_core::config::Config::default()
        };
        let url = "https://github.com/acme/alternate.git";
        let dest = workspace_clone_dest(url, &cfg).unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        assert!(fixture_git(&dest, &["init", "-q"]).status.success());
        assert!(
            fixture_git(&dest, &["config", "user.name", "Test User"])
                .status
                .success()
        );
        assert!(
            fixture_git(&dest, &["config", "user.email", "test@example.invalid"])
                .status
                .success()
        );
        std::fs::write(dest.join("tracked"), b"tracked\n").unwrap();
        assert!(fixture_git(&dest, &["add", "tracked"]).status.success());
        assert!(
            fixture_git(
                &dest,
                &["-c", "commit.gpgsign=false", "commit", "-m", "fixture"]
            )
            .status
            .success()
        );
        assert!(
            fixture_git(&dest, &["remote", "add", "origin", url])
                .status
                .success()
        );
        let external = temp.path().join("external-objects");
        std::fs::create_dir(&external).unwrap();
        let alternates = dest.join(".git/objects/info/alternates");
        std::fs::write(alternates, external.to_string_lossy().as_bytes()).unwrap();

        assert!(matches!(
            plan_new_workspace_input(url, &cfg),
            SubmitPlan::Invalid(_)
        ));
        assert!(resolve_workspace_input(url, &cfg).is_err());
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "run git commands in isolated temporary fixture repositories"
    )]
    fn fixture_git(cwd: &std::path::Path, args: &[&str]) -> std::process::Output {
        let mut command = thegn_core::util::git_cmd(cwd);
        command.args(args).env("GIT_CONFIG_GLOBAL", "/dev/null");
        command.output().unwrap()
    }

    fn committed_fixture_repo(root: &std::path::Path) -> std::path::PathBuf {
        let repo = root.join("source");
        std::fs::create_dir(&repo).unwrap();
        let output = fixture_git(&repo, &["init"]);
        assert!(
            output.status.success(),
            "git init: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let output = fixture_git(&repo, &["config", "user.name", "Test User"]);
        assert!(output.status.success());
        let output = fixture_git(&repo, &["config", "user.email", "test@example.invalid"]);
        assert!(output.status.success());
        std::fs::write(repo.join("tracked.txt"), b"fixture\n").unwrap();
        let output = fixture_git(&repo, &["add", "tracked.txt"]);
        assert!(output.status.success());
        let output = fixture_git(
            &repo,
            &["-c", "commit.gpgsign=false", "commit", "-m", "fixture"],
        );
        assert!(
            output.status.success(),
            "git commit: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        repo
    }

    fn assert_no_clone_staging(parent: &std::path::Path) {
        let entries = std::fs::read_dir(parent).unwrap();
        for entry in entries {
            let name = entry.unwrap().file_name();
            assert!(
                !name.to_string_lossy().contains(".clone-"),
                "staging entry remains: {}",
                name.to_string_lossy()
            );
        }
    }

    #[test]
    fn stale_staging_is_retained_without_exact_process_group_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let stale = temp.path().join(".ws.clone-7-4242");
        std::fs::create_dir(&stale).unwrap();
        std::fs::write(stale.join("partial"), b"clone in progress").unwrap();

        assert_eq!(
            reclaim_stale_clone_staging(temp.path(), "ws", 1, |_| false),
            0
        );
        assert!(stale.join("partial").is_file());
    }

    #[test]
    fn stale_staging_of_a_live_or_own_pid_is_kept() {
        let temp = tempfile::tempdir().unwrap();
        let live = temp.path().join(".ws.clone-7-4242");
        let own = temp.path().join(".ws.clone-8-1");
        for path in [&live, &own] {
            std::fs::create_dir(path).unwrap();
            std::fs::write(path.join("partial"), b"clone in progress").unwrap();
        }

        assert_eq!(
            reclaim_stale_clone_staging(temp.path(), "ws", 1, |pid| pid == 4242),
            0
        );
        assert!(live.join("partial").is_file());
        assert!(own.join("partial").is_file());
    }

    #[test]
    fn stale_staging_reclaim_ignores_other_names() {
        let temp = tempfile::tempdir().unwrap();
        for name in [
            ".other.clone-7-4242",
            ".ws.clone-x-4242",
            ".ws.clone-7-",
            ".ws.clone--4242",
            ".ws.clone-7-4242-extra",
            "ws",
        ] {
            std::fs::create_dir(temp.path().join(name)).unwrap();
        }
        let regular_file = temp.path().join(".ws.clone-9-4242");
        std::fs::write(&regular_file, b"not a directory").unwrap();

        assert_eq!(
            reclaim_stale_clone_staging(temp.path(), "ws", 1, |_| false),
            0
        );
        for name in [
            ".other.clone-7-4242",
            ".ws.clone-x-4242",
            ".ws.clone-7-",
            ".ws.clone--4242",
            ".ws.clone-7-4242-extra",
            "ws",
        ] {
            assert!(temp.path().join(name).is_dir(), "{name} should remain");
        }
        assert!(regular_file.is_file());
    }

    #[test]
    fn startup_sweep_preserves_name_matching_directories_without_generation_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let stale = [".a.clone-7-4242", ".b-c.clone-8-4243", ".d.e.clone-9-4244"];
        for name in stale {
            let path = temp.path().join(name);
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("partial"), b"interrupted clone").unwrap();
        }

        assert_eq!(sweep_stale_clone_staging(temp.path(), 1, |_| false), 0);
        for name in stale {
            assert!(
                temp.path().join(name).join("partial").is_file(),
                "{name} must not be deleted from its name alone"
            );
        }
    }

    #[test]
    fn startup_sweep_keeps_live_own_symlinked_and_non_matching_entries() {
        let temp = tempfile::tempdir().unwrap();
        let live = temp.path().join(".a.clone-7-4242");
        let own = temp.path().join(".a.clone-8-1");
        for path in [&live, &own] {
            std::fs::create_dir(path).unwrap();
            std::fs::write(path.join("partial"), b"clone in progress").unwrap();
        }
        let victim = temp.path().join("victim");
        std::fs::create_dir(&victim).unwrap();
        std::fs::write(victim.join("important"), b"keep").unwrap();
        let link = temp.path().join(".s.clone-7-4244");
        if crate::platform::symlink_file_for_test(&victim, &link).is_err() {
            return;
        }
        let non_matching_dirs = [
            ".clone-7-4245",
            "a.clone-7-4246",
            ".a.clone-x-4242",
            ".a.clone-7-",
            ".a.clone-7-4242-extra",
            "ws",
        ];
        for name in non_matching_dirs {
            std::fs::create_dir(temp.path().join(name)).unwrap();
        }
        let regular_file = temp.path().join(".f.clone-9-4247");
        std::fs::write(&regular_file, b"not a directory").unwrap();

        assert_eq!(
            sweep_stale_clone_staging(temp.path(), 1, |pid| pid == 4242),
            0
        );
        assert!(live.join("partial").is_file());
        assert!(own.join("partial").is_file());
        assert!(victim.join("important").is_file());
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        for name in non_matching_dirs {
            assert!(temp.path().join(name).is_dir(), "{name} should remain");
        }
        assert!(regular_file.is_file());
    }

    #[test]
    fn stale_staging_reclaim_never_follows_a_symlink() {
        let temp = tempfile::tempdir().unwrap();
        let victim = temp.path().join("victim");
        std::fs::create_dir(&victim).unwrap();
        std::fs::write(victim.join("important"), b"keep").unwrap();
        let link = temp.path().join(".ws.clone-7-4242");
        if crate::platform::symlink_file_for_test(&victim, &link).is_err() {
            return;
        }

        assert_eq!(
            reclaim_stale_clone_staging(temp.path(), "ws", 1, |_| false),
            0
        );
        assert!(victim.join("important").is_file());
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn stale_staging_is_not_reclaimed_before_a_new_clone() {
        let temp = tempfile::tempdir().unwrap();
        let source = committed_fixture_repo(temp.path());
        let source_url = source.to_string_lossy().into_owned();
        let stale = temp.path().join(".workspace.clone-3-2147483647");
        std::fs::create_dir(&stale).unwrap();
        std::fs::write(stale.join("partial"), b"interrupted clone").unwrap();
        let dest = temp.path().join("workspace");

        clone_workspace_repo_with_deadline(
            &source_url,
            &dest,
            44,
            None,
            CloneLimits {
                total: Duration::from_secs(60),
                idle: Duration::from_secs(30),
            },
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();

        assert!(dest.join("tracked.txt").is_file());
        assert!(stale.join("partial").is_file());
        let staging_leftovers = std::fs::read_dir(temp.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name())
            .filter(|name| name.to_string_lossy().contains(".clone-"))
            .collect::<Vec<_>>();
        assert_eq!(
            staging_leftovers,
            vec![stale.file_name().unwrap().to_os_string()]
        );
    }

    #[test]
    fn staged_clone_promotes_a_validated_clone_into_dest() {
        let temp = tempfile::tempdir().unwrap();
        let source = committed_fixture_repo(temp.path());
        let source_url = source.to_string_lossy().into_owned();
        let dest = temp.path().join("workspace");
        let normal_dir = temp.path().join("normal-dir");
        std::fs::create_dir(&normal_dir).unwrap();
        clone_workspace_repo_with_deadline(
            &source_url,
            &dest,
            41,
            None,
            CloneLimits {
                total: Duration::from_secs(60),
                idle: Duration::from_secs(30),
            },
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        assert!(dest.join(".git/HEAD").is_file());
        assert_eq!(
            thegn_core::fsperm::mode_bits(&dest).unwrap(),
            thegn_core::fsperm::mode_bits(&normal_dir).unwrap()
        );
        assert_no_clone_staging(temp.path());
    }

    #[test]
    fn staged_clone_failure_leaves_no_dest_and_no_staging() {
        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("workspace");
        let missing = temp.path().join("does-not-exist");
        let result = clone_workspace_repo_with_deadline(
            &missing.to_string_lossy(),
            &dest,
            42,
            None,
            CloneLimits {
                total: Duration::from_secs(60),
                idle: Duration::from_secs(30),
            },
            &AtomicBool::new(false),
            |_| {},
        );
        assert!(result.is_err());
        assert!(!dest.exists());
        assert_no_clone_staging(temp.path());
    }

    #[test]
    fn staged_clone_refuses_when_dest_appears_before_promotion() {
        let temp = tempfile::tempdir().unwrap();
        let staging = temp.path().join("staging");
        let dest = temp.path().join("dest");
        std::fs::create_dir(&staging).unwrap();
        std::fs::write(staging.join("from-stage"), b"staged").unwrap();
        std::fs::create_dir(&dest).unwrap();
        let pin = thegn_core::fsperm::open_rooted_dir(temp.path()).unwrap();
        let staging_handle = pin.open_child_dir("staging").unwrap().unwrap();
        let result = promote_staged_clone(&pin, "staging", "dest", &staging_handle);
        assert!(result.is_err());
        assert!(dest.is_dir());
        assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0);
        assert!(staging.join("from-stage").is_file());
    }

    #[test]
    fn parent_swap_before_git_start_fails_the_pinned_transaction_check() {
        let temp = tempfile::tempdir().unwrap();
        let parent_path = temp.path().join("parent");
        let moved = temp.path().join("moved");
        let outside = temp.path().join("outside");
        std::fs::create_dir(&parent_path).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::create_dir(parent_path.join(".workspace.clone-1-7")).unwrap();
        let parent = thegn_core::fsperm::open_rooted_dir(&parent_path).unwrap();
        let staging = parent
            .open_child_dir(".workspace.clone-1-7")
            .unwrap()
            .unwrap();

        std::fs::rename(&parent_path, &moved).unwrap();
        if let Err(error) = crate::platform::symlink_file_for_test(&outside, &parent_path) {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("create swapped workspace parent: {error}");
        }

        assert!(
            !clone_transaction_paths_match(&parent, &parent_path, ".workspace.clone-1-7", &staging)
                .unwrap()
        );
    }

    #[test]
    fn staging_swap_after_validation_fails_the_pinned_transaction_check() {
        let temp = tempfile::tempdir().unwrap();
        let parent = thegn_core::fsperm::open_rooted_dir(temp.path()).unwrap();
        let stage_name = ".workspace.clone-2-7";
        std::fs::create_dir(temp.path().join(stage_name)).unwrap();
        let validated = parent.open_child_dir(stage_name).unwrap().unwrap();
        std::fs::rename(
            temp.path().join(stage_name),
            temp.path().join("validated-moved"),
        )
        .unwrap();
        std::fs::create_dir(temp.path().join(stage_name)).unwrap();

        assert!(
            !clone_transaction_paths_match(&parent, temp.path(), stage_name, &validated).unwrap()
        );
    }

    #[test]
    fn staged_clone_rejects_a_non_utf8_destination_name() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        // SAFETY: the runtime guard above ensures these bytes use Unix OsStr encoding.
        let name = unsafe { std::ffi::OsStr::from_encoded_bytes_unchecked(b"\xff") };
        let dest = temp.path().join(name);

        let result = clone_workspace_repo_with_deadline(
            "unused-source",
            &dest,
            43,
            None,
            CloneLimits {
                total: Duration::from_secs(60),
                idle: Duration::from_secs(30),
            },
            &AtomicBool::new(false),
            |_| {},
        );

        assert!(matches!(
            result,
            Err(error) if error.to_string().contains("destination name must be valid UTF-8")
        ));
        assert_no_clone_staging(temp.path());
    }

    #[test]
    fn staged_clone_refuses_promotion_when_the_parent_was_swapped() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("ws");
        let elsewhere = temp.path().join("elsewhere");
        let moved = temp.path().join("ws-moved");
        std::fs::create_dir(&parent).unwrap();
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::create_dir(parent.join(".x.clone-1-1")).unwrap();
        std::fs::write(parent.join(".x.clone-1-1/marker"), b"staged").unwrap();
        std::fs::create_dir(elsewhere.join(".x.clone-1-1")).unwrap();
        std::fs::write(elsewhere.join(".x.clone-1-1/marker"), b"other").unwrap();
        let pin = thegn_core::fsperm::open_rooted_dir(&parent).unwrap();

        std::fs::rename(&parent, &moved).unwrap();
        if let Err(error) = crate::platform::symlink_file_for_test(&elsewhere, &parent) {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("create swapped workspace parent symlink: {error}");
        }

        let staging_handle = pin.open_child_dir(".x.clone-1-1").unwrap().unwrap();
        let result = promote_staged_clone(&pin, ".x.clone-1-1", "x", &staging_handle);
        assert!(matches!(
            result,
            Err(error) if error.to_string().contains("parent or staging directory changed")
        ));
        assert!(!elsewhere.join("x").exists());
        assert!(moved.join(".x.clone-1-1").is_dir());
        assert_eq!(
            std::fs::read(elsewhere.join(".x.clone-1-1/marker")).unwrap(),
            b"other"
        );
    }

    #[test]
    fn staged_clone_promotes_through_a_symlinked_workspaces_dir() {
        let temp = tempfile::tempdir().unwrap();
        let source = committed_fixture_repo(temp.path());
        let source_url = source.to_string_lossy().into_owned();
        let real = temp.path().join("real");
        let link = temp.path().join("link");
        std::fs::create_dir(&real).unwrap();
        if let Err(error) = crate::platform::symlink_file_for_test(&real, &link) {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("create symlinked workspaces directory fixture: {error}");
        }
        let dest = link.join("workspace");

        clone_workspace_repo_with_deadline(
            &source_url,
            &dest,
            45,
            None,
            CloneLimits {
                total: Duration::from_secs(60),
                idle: Duration::from_secs(30),
            },
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();

        assert!(real.join("workspace/.git/HEAD").is_file());
    }

    #[test]
    fn staged_clone_validation_rejects_an_origin_mismatch() {
        let temp = tempfile::tempdir().unwrap();
        let source = committed_fixture_repo(temp.path());
        let source_url = source.to_string_lossy().into_owned();
        let staging = temp.path().join("staging");
        let staging_path = staging.to_string_lossy().into_owned();
        let output = fixture_git(
            temp.path(),
            &["clone", "--progress", &source_url, &staging_path],
        );
        assert!(
            output.status.success(),
            "git clone: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let output = fixture_git(&staging, &["config", "clone.defaultRemoteName", "origin"]);
        assert!(output.status.success());
        assert!(validate_staged_clone(&staging, None).is_ok());
        let other_origin = parse_workspace_url("https://github.com/other/repo.git")
            .unwrap()
            .canonical_origin;
        let acme_origin = parse_workspace_url("https://github.com/acme/repo.git")
            .unwrap()
            .canonical_origin;
        let output = fixture_git(
            &staging,
            &[
                "config",
                "remote.origin.url",
                "https://github.com/other/repo.git",
            ],
        );
        assert!(output.status.success());
        assert!(validate_staged_clone(&staging, Some(&other_origin)).is_ok());
        let error = validate_staged_clone(&staging, Some(&acme_origin)).unwrap_err();
        assert!(error.to_string().contains("origin does not match"));
        let output = fixture_git(&staging, &["config", "clone.defaultRemoteName", "upstream"]);
        assert!(output.status.success());
        let output = fixture_git(
            &staging,
            &[
                "config",
                "remote.upstream.url",
                "https://github.com/acme/repo.git",
            ],
        );
        assert!(output.status.success());
        assert!(validate_staged_clone(&staging, Some(&acme_origin)).is_ok());
    }

    #[test]
    fn staged_clone_incomplete_destination_is_not_reused() {
        let temp = tempfile::tempdir().unwrap();
        let cfg = thegn_core::config::Config {
            workspaces_dir: temp.path().to_string_lossy().into_owned(),
            ..thegn_core::config::Config::default()
        };
        let url = "https://github.com/acme/incomplete.git";
        let dest = workspace_clone_dest(url, &cfg).unwrap();
        std::fs::create_dir_all(dest.join(".git")).unwrap();
        std::fs::write(
            dest.join(".git/config"),
            "[remote \"origin\"]\n\turl = https://github.com/acme/incomplete.git\n",
        )
        .unwrap();
        match plan_new_workspace_input(url, &cfg) {
            SubmitPlan::Invalid(message) => {
                assert!(message.contains("no verifiable clone completion record"))
            }
            other => panic!("expected incomplete clone refusal, got {other:?}"),
        }
        std::fs::remove_dir_all(&dest).unwrap();
        let legacy = temp.path().join("incomplete");
        std::fs::create_dir_all(legacy.join(".git")).unwrap();
        std::fs::write(
            legacy.join(".git/config"),
            "[remote \"origin\"]\n\turl = https://github.com/acme/incomplete.git\n",
        )
        .unwrap();
        match plan_new_workspace_input(url, &cfg) {
            SubmitPlan::Invalid(message) => {
                assert!(message.contains("no verifiable clone completion record"))
            }
            other => panic!("expected incomplete legacy clone refusal, got {other:?}"),
        }
    }

    #[test]
    fn plan_classifies_existing_dir_as_local() {
        let cfg = thegn_core::config::Config::default();
        let dir = tmp("local");
        let _ = std::fs::remove_dir_all(&dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.to_string_lossy().into_owned();
        assert_eq!(
            plan_new_workspace_input(&input, &cfg),
            SubmitPlan::Local(input.clone())
        );
        let _ = std::fs::remove_dir_all(&dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn plan_classifies_missing_leaf_with_existing_parent_as_create_new() {
        let cfg = thegn_core::config::Config::default();
        let parent = tmp("createnew");
        let _ = std::fs::remove_dir_all(&parent); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
        std::fs::create_dir_all(&parent).unwrap();
        let leaf = parent.join("fresh-project");
        match plan_new_workspace_input(&leaf.to_string_lossy(), &cfg) {
            SubmitPlan::CreateNew { leaf: got } => assert_eq!(got, leaf),
            other => panic!("expected CreateNew, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&parent); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn plan_rejects_missing_parent_and_empty_input() {
        let cfg = thegn_core::config::Config::default();
        // Two missing levels: new projects may only nest one level below the
        // present tree.
        let leaf = tmp("no-such-parent").join("deeper/leaf");
        assert!(matches!(
            plan_new_workspace_input(&leaf.to_string_lossy(), &cfg),
            SubmitPlan::Invalid(_)
        ));
        assert!(matches!(
            plan_new_workspace_input("   ", &cfg),
            SubmitPlan::Invalid(_)
        ));
    }

    #[test]
    fn relative_workspace_clone_directory_resolves_under_home() {
        let cfg = thegn_core::config::Config {
            workspaces_dir: "code".into(),
            ..thegn_core::config::Config::default()
        };
        let dest = workspace_clone_dest("https://github.com/acme/project.git", &cfg).unwrap();
        assert_eq!(
            dest.parent(),
            Some(thegn_core::util::home().join("code").as_path())
        );
        let cfg = thegn_core::config::Config {
            workspaces_dir: String::new(),
            ..thegn_core::config::Config::default()
        };
        let dest = workspace_clone_dest("https://github.com/acme/project.git", &cfg).unwrap();
        assert_eq!(dest.parent(), Some(thegn_core::util::home().as_path()));
        assert!(dest
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("project-"));
    }

    #[tokio::test]
    async fn manual_submit_returns_while_classification_stalls_and_drops_cancelled_result() {
        use crate::workspace_picker::{PickerOutcome, WorkspacePicker};
        use std::collections::HashSet;
        use std::sync::mpsc;

        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut picker = Some(WorkspacePicker::new(Vec::new(), HashSet::new()));
        let mut model = FrameModel::default();
        let cfg = thegn_core::config::Config::default();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let submit_started = Instant::now();
        handle_picker_outcome_with(
            PickerOutcome::Manual("stalled/path".into()),
            &mut picker,
            &event_tx,
            &mut model,
            &cfg,
            || {},
            move |_, _| {
                started_tx.send(()).unwrap();
                let _ = release_rx.recv_timeout(Duration::from_secs(2));
                SubmitPlan::Invalid("late result".into())
            },
        );
        assert!(
            submit_started.elapsed() < Duration::from_secs(1),
            "manual submit must return while the planner is stalled"
        );
        assert_eq!(model.status, "Checking workspace path…");
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("planner started off-loop");

        handle_picker_outcome_with(
            PickerOutcome::Cancel,
            &mut picker,
            &event_tx,
            &mut model,
            &cfg,
            || {},
            |_, _| SubmitPlan::Invalid("unused".into()),
        );
        assert!(picker.is_none(), "Escape remains available while checking");
        release_tx.send(()).unwrap();
        let delivered = event_rx.recv().await.unwrap();
        let generation = match delivered {
            CloneEvent::Planned { generation, .. } => generation,
            _ => panic!("expected classification result"),
        };
        assert!(!clone_event_is_current(
            generation,
            CLONE_GENERATION.load(Ordering::SeqCst)
        ));
    }

    #[test]
    fn init_new_project_creates_dir_and_git_repo() {
        let parent = tmp("initproj");
        let _ = std::fs::remove_dir_all(&parent); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
        std::fs::create_dir_all(&parent).unwrap();
        let leaf = parent.join("proj");
        init_new_project(&leaf).unwrap();
        assert!(leaf.join(".git").is_dir(), "git init produced a .git dir");
        // A leaf whose parent is missing is refused (and nothing is created).
        let bad = parent.join("missing/two-deep");
        assert!(init_new_project(&bad).is_err());
        assert!(!bad.exists());
        let _ = std::fs::remove_dir_all(&parent); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn clone_claim_refuses_while_a_live_holder_owns_the_destination() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(".ws.clone-claim");
        std::fs::write(&path, "4242 7\n").unwrap();

        let result = claim_clone_destination(temp.path(), "ws", 9, 1, |_| true);

        let error = match result {
            Ok(_) => panic!("a live claim must refuse the clone"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("pid 4242"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "4242 7\n");
    }

    #[test]
    fn clone_claim_does_not_reclaim_a_dead_host_without_group_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(".ws.clone-claim");
        std::fs::write(&path, "4242 7\n").unwrap();

        let result = claim_clone_destination(temp.path(), "ws", 9, 1, |_| false);
        assert!(result.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "4242 7\n");
    }

    #[test]
    fn competing_dead_claim_retries_cannot_move_a_replacement_token() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(".ws.clone-claim");
        std::fs::write(&path, "5151 8\n").unwrap();

        assert!(claim_clone_destination(temp.path(), "ws", 9, 1, |_| false).is_err());
        assert!(claim_clone_destination(temp.path(), "ws", 10, 2, |_| false).is_err());

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "5151 8\n");
        let entries = std::fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(entries, vec![std::ffi::OsString::from(".ws.clone-claim")]);
    }

    #[test]
    fn clone_claim_is_published_only_after_its_complete_token_is_synced() {
        let temp = tempfile::tempdir().unwrap();

        let pin = thegn_core::fsperm::open_rooted_dir(temp.path()).unwrap();
        create_clone_claim_atomically(&pin, ".ws.clone-claim", "4242 7", 7).unwrap();

        assert_eq!(
            read_clone_claim(&pin, ".ws.clone-claim").unwrap(),
            (4242, 7)
        );
        let entries = std::fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(entries, vec![std::ffi::OsString::from(".ws.clone-claim")]);
    }

    #[test]
    fn clone_claim_refuses_the_same_process_second_generation() {
        let temp = tempfile::tempdir().unwrap();
        let claim = claim_clone_destination(temp.path(), "ws", 3, 1, |_| false).unwrap();

        let result = claim_clone_destination(temp.path(), "ws", 4, 1, |_| false);

        assert!(result.is_err());
        assert_eq!(std::fs::read_to_string(&claim.path).unwrap().trim(), "1 3");
        drop(claim);
    }

    #[test]
    fn clone_claim_keeps_malformed_symlinked_and_foreign_token_claims() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(".ws.clone-claim");
        std::fs::write(&path, "garbage").unwrap();
        assert!(claim_clone_destination(temp.path(), "ws", 9, 1, |_| false).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "garbage");

        std::fs::remove_file(&path).unwrap();
        let target = temp.path().join("elsewhere");
        let link = thegn_core::fsperm::create_symlink(&target, &path, false);
        if !thegn_core::testenv::require_or_skip("symlink creation", link.is_ok()) {
            return;
        }
        assert!(claim_clone_destination(temp.path(), "ws", 9, 1, |_| false).is_err());
        assert!(
            std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );

        std::fs::remove_file(&path).unwrap();
        let claim = claim_clone_destination(temp.path(), "ws", 3, 1, |_| false).unwrap();
        std::fs::write(&claim.path, "4242 3\n").unwrap();
        drop(claim);
        assert_eq!(std::fs::read_to_string(path).unwrap(), "4242 3\n");
    }

    #[test]
    fn staged_clone_refuses_while_another_clone_holds_the_claim() {
        let temp = tempfile::tempdir().unwrap();
        let source = committed_fixture_repo(temp.path());
        let source_url = source.to_string_lossy().into_owned();
        let dest = temp.path().join("workspace");
        let claim_path = temp.path().join(".workspace.clone-claim");
        let original = format!("{} 999\n", std::process::id());
        std::fs::write(&claim_path, &original).unwrap();

        let result = clone_workspace_repo_with_deadline(
            &source_url,
            &dest,
            45,
            None,
            CloneLimits {
                total: Duration::from_secs(60),
                idle: Duration::from_secs(30),
            },
            &AtomicBool::new(false),
            |_| {},
        );

        let error = match result {
            Ok(()) => panic!("a live claim must refuse the clone"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("already cloning"));
        assert!(!dest.exists());
        let leftovers = std::fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().contains(".clone-"))
            .collect::<Vec<_>>();
        assert_eq!(
            leftovers,
            vec![std::ffi::OsString::from(".workspace.clone-claim")]
        );
        assert_eq!(std::fs::read_to_string(claim_path).unwrap(), original);
    }

    #[test]
    fn record_clone_started_writes_a_cloning_row_with_the_canonical_origin_only() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        let parsed = parse_workspace_url("https://example.com/o/r.git").unwrap();

        assert!(record_clone_started(
            &db,
            &parsed,
            "/ws/r-abc",
            4242,
            &|_| false
        ));
        let row = db.clone_provenance("/ws/r-abc").unwrap().unwrap();
        assert_eq!(
            row.state,
            thegn_core::db_clone_provenance::CloneProvenanceState::Cloning
        );
        assert_eq!(row.canonical_origin, "https://example.com/o/r.git");
        assert_eq!(row.label, "r");
        assert_eq!(row.clone_pid, Some(4242));
        assert_eq!(row.thegn_version, env!("CARGO_PKG_VERSION"));

        let ssh_db = thegn_core::db::Db::open_memory().unwrap();
        let ssh = parse_workspace_url("ssh://example.com/o/r.git").unwrap();
        assert!(record_clone_started(
            &ssh_db,
            &ssh,
            "/ws/ssh-r",
            4243,
            &|_| false
        ));
        let ssh_row = ssh_db.clone_provenance("/ws/ssh-r").unwrap().unwrap();
        assert_eq!(ssh_row.canonical_origin, "ssh://example.com/o/r.git");
        assert!(!ssh_row.canonical_origin.contains("git@"));
    }

    #[test]
    fn record_clone_started_skips_a_live_foreign_cloner() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        let parsed = parse_workspace_url("https://example.com/o/r.git").unwrap();
        assert!(record_clone_started(&db, &parsed, "/ws/r", 11, &|_| false));

        // The simulated owner callback reports pid 11 alive; pid 22 must not replace its row.
        assert!(!record_clone_started(&db, &parsed, "/ws/r", 22, &|pid| pid == 11));
        record_clone_finished(&db, "/ws/r", 22, false);

        let row = db.clone_provenance("/ws/r").unwrap().unwrap();
        assert_eq!(
            row.state,
            thegn_core::db_clone_provenance::CloneProvenanceState::Cloning
        );
        assert_eq!(row.clone_pid, Some(11));
    }

    #[test]
    fn record_clone_finished_marks_complete_or_abandoned_for_the_owner_only() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        let parsed = parse_workspace_url("https://example.com/o/r.git").unwrap();
        assert!(record_clone_started(
            &db,
            &parsed,
            "/ws/complete",
            5,
            &|_| false
        ));
        record_clone_finished(&db, "/ws/complete", 5, true);
        let complete = db.clone_provenance("/ws/complete").unwrap().unwrap();
        assert_eq!(
            complete.state,
            thegn_core::db_clone_provenance::CloneProvenanceState::Complete
        );
        assert!(complete.validated_at.is_some());

        assert!(record_clone_started(
            &db,
            &parsed,
            "/ws/abandoned",
            5,
            &|_| false
        ));
        record_clone_finished(&db, "/ws/abandoned", 5, false);
        let abandoned = db.clone_provenance("/ws/abandoned").unwrap().unwrap();
        assert_eq!(
            abandoned.state,
            thegn_core::db_clone_provenance::CloneProvenanceState::Abandoned
        );
        assert_eq!(abandoned.validated_at, None);

        assert!(record_clone_started(&db, &parsed, "/ws/owned", 5, &|_| {
            false
        }));
        record_clone_finished(&db, "/ws/owned", 6, false);
        let owned = db.clone_provenance("/ws/owned").unwrap().unwrap();
        assert_eq!(
            owned.state,
            thegn_core::db_clone_provenance::CloneProvenanceState::Cloning
        );
        assert_eq!(owned.clone_pid, Some(5));
    }

    #[test]
    fn provenance_dest_key_canonicalizes_the_parent() {
        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("nested/deeper/ws");
        let key = provenance_dest_key(&dest).unwrap();
        let canonical = std::fs::canonicalize(temp.path().join("nested/deeper")).unwrap();
        assert_eq!(key, canonical.join("ws").to_str().unwrap());
    }

    #[test]
    fn reconcile_clone_provenance_abandons_dead_rows_and_reports_the_count() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        let parsed = parse_workspace_url("https://example.com/o/r.git").unwrap();
        assert!(record_clone_started(&db, &parsed, "/ws/a", 4001, &|_| {
            false
        }));
        assert!(record_clone_started(&db, &parsed, "/ws/b", 4002, &|_| {
            false
        }));

        assert_eq!(reconcile_clone_provenance(&db, 1, |_| false), 2);
        for dest in ["/ws/a", "/ws/b"] {
            assert_eq!(
                db.clone_provenance(dest).unwrap().unwrap().state,
                thegn_core::db_clone_provenance::CloneProvenanceState::Abandoned
            );
        }
        assert_eq!(reconcile_clone_provenance(&db, 1, |_| false), 0);
    }

    #[test]
    fn reconcile_clone_provenance_keeps_a_live_foreign_cloner() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        let parsed = parse_workspace_url("https://example.com/o/r.git").unwrap();
        assert!(record_clone_started(&db, &parsed, "/ws/a", 4001, &|_| {
            false
        }));
        assert!(record_clone_started(&db, &parsed, "/ws/b", 4002, &|_| {
            false
        }));

        assert_eq!(reconcile_clone_provenance(&db, 1, |pid| pid == 4001), 1);
        assert_eq!(
            db.clone_provenance("/ws/a").unwrap().unwrap().state,
            thegn_core::db_clone_provenance::CloneProvenanceState::Cloning
        );
        assert_eq!(
            db.clone_provenance("/ws/b").unwrap().unwrap().state,
            thegn_core::db_clone_provenance::CloneProvenanceState::Abandoned
        );
    }

    #[test]
    fn reconcile_clone_provenance_recovers_a_promoted_destination_before_abandoning() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let dest = committed_fixture_repo(temp.path());
        let url = "https://example.com/team/repo.git";
        assert!(
            fixture_git(&dest, &["remote", "add", "origin", url])
                .status
                .success()
        );
        let parsed = parse_workspace_url(url).unwrap();
        let dest_key = dest.to_string_lossy().into_owned();
        assert!(record_clone_started(&db, &parsed, &dest_key, 5151, &|_| {
            false
        }));

        assert_eq!(reconcile_clone_provenance(&db, 1, |_| false), 0);
        let row = db.clone_provenance(&dest_key).unwrap().unwrap();
        assert_eq!(
            row.state,
            thegn_core::db_clone_provenance::CloneProvenanceState::Complete
        );
    }
}
