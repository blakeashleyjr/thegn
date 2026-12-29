//! Off-loop execution of worktree lifecycle hooks.
//!
//! This module is deliberately the only host seam that starts hook processes.
//! Policy and trust decisions live in `thegn_core::hooks`; this file turns a
//! normalized entry into a short-lived, isolated background job.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use thegn_core::hooks::{HookContext, HookSpec};

/// The terminal state of one hook process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookRunState {
    Succeeded,
    Failed,
    TimedOut,
}

/// Captured result for one normalized hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookRunResult {
    pub command: String,
    pub state: HookRunState,
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub log_path: PathBuf,
    /// Failure to persist the diagnostic log is reported separately from the
    /// hook process result so it never masks the primary outcome.
    pub log_error: Option<String>,
}

impl HookRunResult {
    pub fn succeeded(&self) -> bool {
        self.state == HookRunState::Succeeded
    }

    pub fn summary(&self) -> String {
        let primary = match self.state {
            // Do not echo the shell command: it is user/repository supplied
            // data and may contain a literal secret. The detailed result keeps
            // it for internal callers, while notifications stay safe.
            HookRunState::Succeeded => "hook succeeded".to_string(),
            HookRunState::Failed => format!("hook failed (exit {:?})", self.code),
            HookRunState::TimedOut => {
                "hook timed out waiting for the hook process to exit (child wait deadline reached)"
                    .to_string()
            }
        };
        match &self.log_error {
            Some(error) => format!("{primary}; hook log unavailable: {error}"),
            None => primary,
        }
    }

    /// A bounded, line-oriented tail suitable for notifications. Hook output
    /// is untrusted command output, so redact common credential-shaped lines
    /// before putting it in the durable inbox/toast path.
    pub fn failure_tail(&self) -> String {
        failure_tail(&format!("{}\n{}", self.stdout, self.stderr))
    }
}

/// Callers must invoke this from a worker, never from the compositor loop: the
/// CPU wrapper probes the host and the child wait blocks.
#[expect(clippy::disallowed_methods)]
fn run_with_log_root(
    spec: &HookSpec,
    context: &HookContext,
    cwd: &Path,
    log_root: &Path,
) -> HookRunResult {
    let run = HookRunStamp::start();
    let allocation = log_path(log_root, &context.worktree, context.event);
    let (log_path, allocation_error) = match allocation {
        Ok(path) => (path, None),
        Err(error) => (PathBuf::new(), Some(error.to_string())),
    };
    let (mut child, group) = match spawn(spec, context, cwd) {
        Ok(child) => child,
        Err(error) => {
            let stderr = format!("failed to start hook: {error}");
            let log_error = allocation_error.or_else(|| {
                write_log(
                    &log_path,
                    context,
                    &run,
                    HookRunState::Failed,
                    None,
                    Duration::ZERO,
                    HookLogOutput {
                        stdout: "",
                        stderr: &stderr,
                    },
                )
                .err()
                .map(|error| error.to_string())
            });
            return HookRunResult {
                command: spec.command.clone(),
                state: HookRunState::Failed,
                code: None,
                stdout: String::new(),
                stderr,
                log_path,
                log_error,
            };
        }
    };
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_thread = stdout.map(read_pipe);
    let err_thread = stderr.map(read_pipe);
    // Do not construct an absolute Instant from untrusted config: a valid
    // `u64` timeout can exceed the representable range of `Instant` and panic
    // here. Elapsed-time comparison keeps the timeout bounded without an
    // overflow edge.
    let started = Instant::now();
    let timeout = Duration::from_secs(spec.timeout_secs);
    let mut timed_out = false;

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() >= timeout => {
                timed_out = true;
                thegn_core::msg::warn(&format!(
                    "hook child wait timed out after {}s (pid {}; spawn completed; pipe drain not started)",
                    spec.timeout_secs,
                    child.id()
                ));
                group.kill();
                // Reap the direct child after the group termination request.
                break child.wait().ok();
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => {
                // A wait error must not leave the child (or its descendants)
                // running after the lifecycle operation has lost ownership of
                // it. Kill the group and reap the direct child before leaving.
                group.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    // A successful direct shell may leave a background descendant holding one
    // of these pipe writers open. Give both readers one shared, bounded grace
    // period, then snapshot what they captured and let any straggling reader
    // finish detached. Hook completion must not inherit a descendant's lifetime.
    let pipe_deadline = Instant::now() + PIPE_DRAIN_GRACE;
    let stdout = join_pipe(out_thread, pipe_deadline);
    let stderr = join_pipe(err_thread, pipe_deadline);
    let state = if timed_out {
        HookRunState::TimedOut
    } else if status
        .as_ref()
        .is_some_and(std::process::ExitStatus::success)
    {
        HookRunState::Succeeded
    } else {
        HookRunState::Failed
    };
    let code = status.as_ref().and_then(|status| status.code());
    let elapsed = started.elapsed();
    let log_error = allocation_error.or_else(|| {
        write_log(
            &log_path,
            context,
            &run,
            state,
            code,
            elapsed,
            HookLogOutput {
                stdout: &stdout,
                stderr: &stderr,
            },
        )
        .err()
        .map(|error| error.to_string())
    });
    HookRunResult {
        command: spec.command.clone(),
        state,
        code,
        stdout,
        stderr,
        log_path,
        log_error,
    }
}

fn spawn(
    spec: &HookSpec,
    context: &HookContext,
    cwd: &Path,
) -> std::io::Result<(Child, crate::platform::GroupHandle)> {
    // The hook runs in the selected instance. Its login shell may reset PATH
    // and state roots, so the same restoration a pane gets runs after the login
    // files and before the hook command.
    let exports = crate::cmd::instance::current_exports_or_empty();
    let script = if exports.is_empty() {
        spec.command.clone()
    } else {
        format!(
            "{}\n{}",
            thegn_core::instance::reassert_snippet(&exports),
            spec.command
        )
    };
    let argv =
        thegn_core::sandbox_cpucap::wrap_background_argv(vec!["sh".into(), "-lc".into(), script]);
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .envs(hook_base_env(std::env::vars()))
        .envs(exports)
        .envs(context.environment());
    // The platform seam creates a real process group on Unix and assigns the
    // child to a kill-on-close Job Object on Windows. Keeping the handle alive
    // through wait is what makes timeout cleanup cover grandchildren too.
    crate::platform::spawn_grouped(&mut command)
}

/// Build the non-context portion of a hook environment. The general pane
/// allowlist admits `THEGN_*` for internal pane markers, but repository hooks
/// are an untrusted boundary: inherited values must not shadow the five
/// context variables installed below or carry a credential-shaped name.
fn hook_base_env<I>(vars: I) -> Vec<(String, String)>
where
    I: IntoIterator<Item = (String, String)>,
{
    thegn_core::util::filter_host_env(vars, &[])
        .into_iter()
        .filter(|(key, _)| !key.starts_with("THEGN_") && !credential_shaped(key))
        .collect()
}

fn credential_shaped(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    [
        "_TOKEN",
        "_SECRET",
        "_PASSWORD",
        "_PRIVATE_KEY",
        "_API_KEY",
        "_ACCESS_KEY",
        "_AUTH",
        "_CREDENTIAL",
        "_SOCK",
        "_AGENT",
    ]
    .iter()
    .any(|suffix| upper.ends_with(suffix))
}

const MAX_CAPTURE_BYTES: usize = 1024 * 1024;
const PIPE_DRAIN_GRACE: Duration = Duration::from_millis(250);
const PIPE_DRAIN_TIMEOUT_MARKER: &str = "\n[hook output pipe remained open]";

#[derive(Default)]
struct PipeCapture {
    output: Vec<u8>,
    truncated: bool,
}

impl PipeCapture {
    fn push(&mut self, chunk: &[u8]) {
        if self.output.len() < MAX_CAPTURE_BYTES {
            let keep = chunk.len().min(MAX_CAPTURE_BYTES - self.output.len());
            self.output.extend_from_slice(&chunk[..keep]);
            self.truncated |= keep < chunk.len();
        } else {
            self.truncated = true;
        }
    }

    fn text(&self, drain_timed_out: bool) -> String {
        let mut text = String::from_utf8_lossy(&self.output).into_owned();
        if self.truncated {
            text.push_str("\n[hook output truncated]");
        }
        if drain_timed_out {
            text.push_str(PIPE_DRAIN_TIMEOUT_MARKER);
        }
        text
    }
}

struct PipeReader {
    captured: Arc<Mutex<PipeCapture>>,
    finished: std::sync::mpsc::Receiver<()>,
}

fn read_pipe<R: Read + Send + 'static>(mut pipe: R) -> PipeReader {
    let captured = Arc::new(Mutex::new(PipeCapture::default()));
    let worker_capture = Arc::clone(&captured);
    let (finished_tx, finished) = std::sync::mpsc::channel();
    thegn_core::thread_name::spawn_named("thegn-hook-pipe", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Utility); // Utility: keep the user-hook pipe drained.
        let mut chunk = [0_u8; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(count) => {
                    worker_capture
                        .lock()
                        .expect("hook pipe capture mutex poisoned")
                        .push(&chunk[..count]);
                }
                // A signal interrupting the read is not EOF: retry rather than
                // silently dropping the rest of the hook's output.
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        let _ = finished_tx.send(()); // best-effort: the runner may have timed out its drain
    });
    PipeReader { captured, finished }
}

fn join_pipe(pipe: Option<PipeReader>, deadline: Instant) -> String {
    let Some(pipe) = pipe else {
        return String::new();
    };
    let finished = pipe
        .finished
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .is_ok();
    pipe.captured
        .lock()
        .expect("hook pipe capture mutex poisoned")
        .text(!finished)
}

const HOOK_LOG_KEEP_NEWEST: usize = 20;
const HOOK_LOG_MAX_AGE_SECS: u64 = 14 * 86_400;
const HOOK_LOG_MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
const HOOK_LOG_PRUNE_INTERVAL_SECS: i64 = 60 * 60;
const HOOK_LOG_ALLOCATION_ATTEMPTS: usize = 1000;
static LAST_LOG_PRUNE: OnceLock<Mutex<std::collections::HashMap<PathBuf, i64>>> = OnceLock::new();
static LAST_LOG_INDEX: OnceLock<Mutex<std::collections::HashMap<(PathBuf, String), u64>>> =
    OnceLock::new();
static NEXT_RUN_ID_FALLBACK: AtomicU64 = AtomicU64::new(0);

/// Identity of one hook execution, written into its artifact header.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HookRunStamp {
    run_id: String,
    started_unix_ms: u128,
}

struct HookLogOutput<'a> {
    stdout: &'a str,
    stderr: &'a str,
}

impl HookRunStamp {
    fn start() -> Self {
        let started_unix_ms = unix_time_ms();
        let mut bytes = [0_u8; 16];
        let run_id = match getrandom::fill(&mut bytes) {
            Ok(()) => bytes.iter().map(|byte| format!("{byte:02x}")).collect(),
            Err(error) => {
                tracing::debug!(%error, "failed to generate random hook run id; using fallback");
                let nanos = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos();
                let sequence = NEXT_RUN_ID_FALLBACK.fetch_add(1, Ordering::Relaxed);
                format!("p{}-t{nanos}-s{sequence}", std::process::id())
            }
        };
        Self {
            run_id,
            started_unix_ms,
        }
    }
}

fn unix_time_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

pub(crate) fn log_root() -> PathBuf {
    let state_home = thegn_core::util::xdg_state_home();
    #[cfg(test)]
    assert!(
        !thegn_core::testenv::is_real_state_path(
            &state_home,
            &thegn_core::util::home(),
            thegn_core::testenv::ambient_state_roots()
        ),
        "THE-744: hook test resolved the real XDG state home {}",
        state_home.display()
    );
    state_home.join("thegn").join("hooks")
}

/// Prune direct hook-log children on the background disk lane. The hourly
/// throttle ensures idle rounds do not repeatedly enumerate the state tree.
pub(crate) fn prune_logs(root: &Path, now_secs: i64) {
    let mut last_run = LAST_LOG_PRUNE
        .get_or_init(|| Mutex::new(std::collections::HashMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if last_run
        .get(root)
        .is_some_and(|last| now_secs.saturating_sub(*last) < HOOK_LOG_PRUNE_INTERVAL_SECS)
    {
        return;
    }
    last_run.insert(root.to_path_buf(), now_secs);
    drop(last_run);

    prune_logs_with(
        root,
        now_secs,
        HOOK_LOG_KEEP_NEWEST,
        HOOK_LOG_MAX_AGE_SECS,
        HOOK_LOG_MAX_TOTAL_BYTES,
    );
}

fn prune_logs_with(
    root: &Path,
    now_secs: i64,
    keep_newest: usize,
    max_age_secs: u64,
    max_total_bytes: u64,
) {
    // Every operation below is relative to a held directory handle: the root
    // is opened without following a leaf symlink, each slug is opened
    // `O_NOFOLLOW` beneath it, and unlinks are `unlinkat` on the pinned slug.
    // A slug swapped for a symlink is skipped, never followed.
    let root = match thegn_core::fsperm::open_private_dir(root) {
        Ok(root) => root,
        Err(error) => {
            tracing::debug!(%error, "hook log root absent or not private; skipping prune");
            return;
        }
    };
    let mut emptied_candidates = std::collections::BTreeSet::new();
    for slug in slug_names(&root) {
        let Some(slug_dir) = open_slug_dir(&root, &slug) else {
            continue;
        };
        let logs = list_prunable_logs(&slug_dir)
            .into_iter()
            .map(|log| thegn_core::disk_reclaim::HookLog {
                name: log.name,
                mtime_secs: log.mtime_secs,
            })
            .collect::<Vec<_>>();
        let remove = thegn_core::disk_reclaim::plan_hook_log_prune(
            &logs,
            keep_newest,
            max_age_secs,
            now_secs.max(0) as u64,
        );
        for name in remove {
            match slug_dir.remove_file(&name) {
                Ok(true) => {
                    emptied_candidates.insert(slug.clone());
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::debug!(%error, "could not remove expired hook log");
                }
            }
        }
    }

    let retained = collect_direct_logs(&root);
    // Group by slug so each slug is re-opened once through the root handle
    // (never by a joined path) and its fd is closed before the next.
    let mut over_cap = std::collections::BTreeMap::<String, Vec<String>>::new();
    for (slug, name) in plan_total_byte_prune(&retained, max_total_bytes) {
        over_cap.entry(slug).or_default().push(name);
    }
    for (slug, names) in over_cap {
        let Some(slug_dir) = open_slug_dir(&root, &slug) else {
            continue;
        };
        for name in names {
            match slug_dir.remove_file(&name) {
                Ok(true) => {
                    emptied_candidates.insert(slug.clone());
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::debug!(%error, %slug, %name, "could not remove hook log over total byte cap");
                }
            }
        }
    }

    for slug in emptied_candidates {
        // `unlinkat(AT_REMOVEDIR)` only removes an empty directory and never
        // follows a symlink; a non-empty slug reports false.
        if let Err(error) = root.remove_empty_child_dir(&slug) {
            tracing::debug!(%error, %slug, "could not remove empty hook log directory");
        }
    }
}

/// Open one slug directory beneath the pinned root. Missing, symlinked,
/// non-directory or non-private slugs are skipped.
fn open_slug_dir(
    root: &thegn_core::fsperm::PrivateDir,
    slug: &str,
) -> Option<thegn_core::fsperm::PrivateDir> {
    match root.open_child_nofollow(slug) {
        Ok(slug_dir) => slug_dir,
        Err(error) => {
            tracing::debug!(%error, %slug, "skipping hook log directory");
            None
        }
    }
}

/// UTF-8 entry names directly beneath the pinned root. Each is opened
/// separately with [`open_slug_dir`], so only one slug fd is held at a time.
fn slug_names(root: &thegn_core::fsperm::PrivateDir) -> Vec<String> {
    match root.file_names() {
        Ok(names) => names
            .into_iter()
            .filter_map(|name| name.into_string().ok())
            .collect(),
        Err(error) => {
            tracing::debug!(%error, "could not list hook log root");
            Vec::new()
        }
    }
}

/// One prunable log entry read through a pinned slug handle.
struct PrunableLog {
    name: String,
    mtime_secs: u64,
    bytes: u64,
}

/// Direct `.log` children of a pinned slug directory that are regular files
/// with a single link. Symlinks, directories, special files and hard-linked
/// files (another name elsewhere would keep the bytes alive) are skipped.
fn list_prunable_logs(slug_dir: &thegn_core::fsperm::PrivateDir) -> Vec<PrunableLog> {
    let names = match slug_dir.file_names() {
        Ok(names) => names,
        Err(error) => {
            tracing::debug!(%error, "could not list hook log directory");
            return Vec::new();
        }
    };
    let mut logs = Vec::new();
    for name in names {
        let Ok(name) = name.into_string() else {
            continue;
        };
        if Path::new(&name).extension().is_none_or(|ext| ext != "log") {
            continue;
        }
        let meta = match slug_dir.metadata_nofollow(&name) {
            Ok(Some(meta)) => meta,
            Ok(None) => continue,
            Err(error) => {
                tracing::debug!(%error, "could not stat hook log");
                continue;
            }
        };
        if !meta.is_file()
            || meta.file_type().is_symlink()
            || thegn_core::fsperm::extra_hard_links(&meta) > 0
        {
            continue;
        }
        let mtime_secs = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |age| age.as_secs());
        logs.push(PrunableLog {
            name,
            mtime_secs,
            bytes: meta.len(),
        });
    }
    logs
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RetainedHookLog {
    slug: String,
    name: String,
    mtime_secs: u64,
    bytes: u64,
}

fn collect_direct_logs(root: &thegn_core::fsperm::PrivateDir) -> Vec<RetainedHookLog> {
    let mut logs = Vec::new();
    for slug in slug_names(root) {
        let Some(slug_dir) = open_slug_dir(root, &slug) else {
            continue;
        };
        for log in list_prunable_logs(&slug_dir) {
            logs.push(RetainedHookLog {
                slug: slug.clone(),
                name: log.name,
                mtime_secs: log.mtime_secs,
                bytes: log.bytes,
            });
        }
    }
    logs
}

/// Oldest-first `(slug, name)` pairs to remove until the retained total fits
/// `max_total_bytes`. Pure: the caller unlinks through the pinned root.
fn plan_total_byte_prune(logs: &[RetainedHookLog], max_total_bytes: u64) -> Vec<(String, String)> {
    let mut oldest_first = logs.to_vec();
    oldest_first.sort_by(|a, b| {
        a.mtime_secs
            .cmp(&b.mtime_secs)
            .then(a.slug.cmp(&b.slug))
            .then(a.name.cmp(&b.name))
    });
    let mut total_bytes = logs.iter().fold(0u128, |total, log| {
        total.saturating_add(u128::from(log.bytes))
    });
    let mut remove = Vec::new();
    for log in oldest_first {
        if total_bytes <= u128::from(max_total_bytes) {
            break;
        }
        total_bytes = total_bytes.saturating_sub(u128::from(log.bytes));
        remove.push((log.slug, log.name));
    }
    remove
}

fn log_path(
    log_root: &Path,
    worktree: &str,
    event: thegn_core::hooks::HookEvent,
) -> std::io::Result<PathBuf> {
    log_path_with(
        log_root,
        worktree,
        event,
        LAST_LOG_INDEX.get_or_init(|| Mutex::new(std::collections::HashMap::new())),
    )
}

fn log_path_with(
    log_root: &Path,
    worktree: &str,
    event: thegn_core::hooks::HookEvent,
    indices: &Mutex<std::collections::HashMap<(PathBuf, String), u64>>,
) -> std::io::Result<PathBuf> {
    let slug = log_dir_name(worktree)?;
    thegn_core::fsperm::ensure_private_dir(log_root)?;
    let dir = thegn_core::fsperm::ensure_private_dir_beneath(log_root, Path::new(&slug))?;
    let dir_path = log_root.join(&slug);

    let event_name = event.as_str().to_string();
    let key = (dir_path.clone(), event_name.clone());
    let mut indices = indices
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut index = match indices.get(&key).copied() {
        Some(last) => last.checked_add(1),
        None => {
            let mut max_index = 0u64;
            for name in dir.file_names()? {
                if let Some(found) = name
                    .to_str()
                    .and_then(|name| name.strip_prefix(&format!("{event_name}-")))
                    .and_then(|name| name.strip_suffix(".log"))
                    .and_then(|name| name.parse::<u64>().ok())
                {
                    max_index = max_index.max(found);
                }
            }
            max_index.checked_add(1)
        }
    }
    .ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "hook log index space exhausted",
        )
    })?;

    for _ in 0..HOOK_LOG_ALLOCATION_ATTEMPTS {
        let name = format!("{event_name}-{index}.log");
        let path = dir_path.join(&name);
        match dir.create_owner_only_exclusive(&name) {
            Ok(file) => {
                // Keep this reservation even if finalization later fails: reusing a path
                // already returned in a HookRunResult could identify a different run.
                drop(file);
                indices.insert(key, index);
                return Ok(path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                index = index.checked_add(1).ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        "hook log index space exhausted",
                    )
                })?;
            }
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("could not allocate hook log after {HOOK_LOG_ALLOCATION_ATTEMPTS} attempts"),
    ))
}

fn worktree_digest(worktree: &str) -> std::io::Result<String> {
    let digest = thegn_core::identity::digest_parts(
        b"thegn/hook-log-worktree",
        &[thegn_core::identity::BytePart::new(worktree.as_bytes())],
    )
    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error.to_string()))?;
    Ok(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn log_dir_name(worktree: &str) -> std::io::Result<String> {
    let label: String = thegn_core::util::slugify(worktree)
        .chars()
        .take(48)
        .collect();
    let label = if label.is_empty() { "worktree" } else { &label };
    Ok(format!("{label}-{}", worktree_digest(worktree)?))
}

const FAILURE_TAIL_BYTES: usize = 4096;

fn failure_tail(output: &str) -> String {
    if output.len() <= FAILURE_TAIL_BYTES {
        return redact_output(output);
    }
    // Redact whole lines BEFORE cutting the byte tail: a cut inside a long
    // line can drop its credential marker (`API_TOKEN=…`) while keeping the
    // secret value, which a line-wise check on the cut text would then miss.
    let cut = output.len() - FAILURE_TAIL_BYTES;
    let line_start = output.as_bytes()[..cut]
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |newline| newline + 1);
    let redacted = redact_output(&output[line_start..]);
    let mut tail = if redacted.len() > FAILURE_TAIL_BYTES {
        String::from_utf8_lossy(&redacted.as_bytes()[redacted.len() - FAILURE_TAIL_BYTES..])
            .into_owned()
    } else {
        redacted
    };
    if let Some(first_newline) = tail.find('\n') {
        tail.replace_range(..=first_newline, "…\n");
    }
    tail
}

fn write_log(
    path: &Path,
    context: &HookContext,
    run: &HookRunStamp,
    state: HookRunState,
    code: Option<i32>,
    elapsed: Duration,
    output: HookLogOutput<'_>,
) -> std::io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "hook log path has no parent directory",
        )
    })?;
    let anchor = parent.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "hook log parent has no anchor directory",
        )
    })?;
    let directory_name = parent.file_name().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "hook log parent has no directory name",
        )
    })?;
    let directory =
        thegn_core::fsperm::ensure_private_dir_beneath(anchor, Path::new(directory_name))?;
    let finished_unix_ms = unix_time_ms();
    let header = format!(
        "run_id={} event={} state={state:?} code={} started_unix_ms={} finished_unix_ms={finished_unix_ms} elapsed_ms={} worktree_digest={} command=[redacted]",
        run.run_id,
        context.event.as_str(),
        code.map_or_else(|| "none".to_string(), |code| code.to_string()),
        run.started_unix_ms,
        elapsed.as_millis(),
        worktree_digest(&context.worktree)?,
    );
    let line = format!(
        "thegn-hook-run 1\n{header}\nstdout:\n{}\nstderr:\n{}\n",
        redact_output(output.stdout),
        redact_output(output.stderr),
    );
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "hook log path has no UTF-8 file name",
            )
        })?;
    directory.write_owner_only_atomic(name, line.as_bytes())?;
    Ok(())
}

fn redact_output(output: &str) -> String {
    output
        .lines()
        .map(|line| {
            let upper = line.to_ascii_uppercase();
            if [
                "TOKEN",
                "SECRET",
                "PASSWORD",
                "PRIVATE_KEY",
                "API_KEY",
                "ACCESS_KEY",
                "_AUTH",
                "BEARER ",
                "CREDENTIAL",
            ]
            .iter()
            .any(|marker| upper.contains(marker))
            {
                "[redacted hook output]"
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Run a list in declaration order, stopping only when the configured failure
/// policy blocks the selected execution mode. `Skip` runs nothing.
pub fn run_all(
    specs: &[HookSpec],
    context: &HookContext,
    cwd: &Path,
    mode: thegn_core::hooks::HookExecutionMode,
) -> Vec<HookRunResult> {
    if mode == thegn_core::hooks::HookExecutionMode::Skip {
        return Vec::new();
    }
    run_all_with_log_root(specs, context, cwd, mode, &log_root())
}

fn run_all_with_log_root(
    specs: &[HookSpec],
    context: &HookContext,
    cwd: &Path,
    mode: thegn_core::hooks::HookExecutionMode,
    log_root: &Path,
) -> Vec<HookRunResult> {
    let mut results = Vec::with_capacity(specs.len());
    for spec in specs {
        let result = run_with_log_root(spec, context, cwd, log_root);
        let failed = !result.succeeded();
        results.push(result);
        if failed && spec.blocks_failure(mode) {
            break;
        }
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::hooks::{HookEvent, HookFailure, HookScope};

    #[test]
    fn log_root_panics_when_xdg_state_home_is_the_real_default() {
        let _state = crate::testenv::IsolatedState::with_real_home_layout();
        assert!(std::panic::catch_unwind(log_root).is_err());
    }

    fn spec(command: &str, timeout_secs: u64) -> HookSpec {
        HookSpec {
            command: command.into(),
            wait: false,
            timeout_secs,
            on_failure: HookFailure::Warn,
            scope: HookScope::Global,
        }
    }

    fn context() -> HookContext {
        HookContext {
            event: HookEvent::PostCreate,
            repo_root: "/repo".into(),
            worktree: "/worktree".into(),
            branch: "feature".into(),
            workspace: "workspace".into(),
        }
    }

    fn run_isolated(spec: &HookSpec, context: &HookContext, cwd: &Path) -> HookRunResult {
        run_with_log_root(spec, context, cwd, cwd)
    }

    #[test]
    fn command_uses_curated_context_environment() {
        let dir = tempfile::tempdir().unwrap();
        let result = run_isolated(
            &spec("printf '%s' \"$THEGN_EVENT:$THEGN_BRANCH:$GH_TOKEN\"", 2),
            &context(),
            dir.path(),
        );
        assert_eq!(result.state, HookRunState::Succeeded);
        assert_eq!(result.stdout, "post_create:feature:");
    }

    #[test]
    fn hook_runs_in_the_selected_instance_after_its_login_shell() {
        let exports = crate::cmd::instance::current_exports_or_empty();
        let Some((_, instance)) = exports.iter().find(|(key, _)| key == "THEGN_INSTANCE") else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let result = run_isolated(
            &spec(
                "printf '%s|%s' \"$THEGN_INSTANCE\" \"${THEGN_CONTROL_TOKEN-unset}\"",
                2,
            ),
            &context(),
            dir.path(),
        );
        assert_eq!(result.state, HookRunState::Succeeded);
        assert_eq!(result.stdout, format!("{instance}|unset"));
    }

    #[test]
    fn hook_log_uses_injected_root() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let mut context = context();
        context.worktree = format!("/isolated-hook-log-{}", std::process::id());

        let result = run_with_log_root(
            &spec("printf 'logged'", 2),
            &context,
            cwd.path(),
            dir.path(),
        );

        assert!(result.succeeded());
        assert!(result.log_error.is_none());
        assert!(result.log_path.starts_with(dir.path()));
        let contents = std::fs::read_to_string(&result.log_path).unwrap();
        assert!(contents.contains("stdout:\nlogged"));
    }

    #[test]
    fn hook_log_symlink_directory_is_rejected_without_touching_victim() {
        let root = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let victim = root.path().join("victim");
        std::fs::create_dir(&victim).unwrap();
        let worktree = format!("/isolated-hook-symlink-{}", std::process::id());
        let link = root.path().join(log_dir_name(&worktree).unwrap());
        if let Err(error) = thegn_core::fsperm::create_symlink(&victim, &link, true) {
            tracing::debug!(%error, "skipping hook log symlink test");
            return;
        }

        let initial_mode = thegn_core::fsperm::mode_bits(&victim).unwrap();
        let result = run_with_log_root(
            &spec("true", 2),
            &context_with_worktree(worktree),
            cwd.path(),
            root.path(),
        );

        assert!(result.succeeded());
        assert!(result.log_error.is_some());
        assert_eq!(std::fs::read_dir(&victim).unwrap().count(), 0);
        if initial_mode.is_some_and(|mode| mode != 0o700) {
            assert_eq!(
                thegn_core::fsperm::mode_bits(&victim).unwrap(),
                initial_mode
            );
        }
    }

    #[test]
    fn hook_log_path_rejects_symlink_directory() {
        let root = tempfile::tempdir().unwrap();
        let victim = tempfile::tempdir().unwrap();
        let worktree = format!("/isolated-hook-path-symlink-{}", std::process::id());
        let link = root.path().join(log_dir_name(&worktree).unwrap());
        if let Err(error) = thegn_core::fsperm::create_symlink(victim.path(), &link, true) {
            tracing::debug!(%error, "skipping hook log path symlink test");
            return;
        }

        assert!(log_path(root.path(), &worktree, HookEvent::PostCreate).is_err());
    }

    #[test]
    fn hook_log_header_records_exit_code_and_spawn_failure_without_code() {
        let root = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let result = run_with_log_root(&spec("exit 3", 2), &context(), cwd.path(), root.path());
        assert_eq!(result.code, Some(3));
        let contents = std::fs::read_to_string(&result.log_path).unwrap();
        assert!(contents.contains("code=3"));
        assert!(contents.contains("elapsed_ms="));
        assert!(contents.contains(&format!(
            "worktree_digest={}",
            worktree_digest("/worktree").unwrap()
        )));

        let failed_cwd = root.path().join("missing-cwd");
        let spawn_failure =
            run_with_log_root(&spec("true", 2), &context(), &failed_cwd, root.path());
        assert_eq!(spawn_failure.code, None);
        let contents = std::fs::read_to_string(&spawn_failure.log_path).unwrap();
        assert!(contents.contains("code=none"));
        assert!(contents.contains("elapsed_ms=0"));
    }

    fn context_with_worktree(worktree: String) -> HookContext {
        HookContext {
            worktree,
            ..context()
        }
    }

    // Positive control: passes at base; retries paths reserved by another allocator.
    #[test]
    fn hook_log_allocation_retries_files_created_by_another_process() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = format!("/isolated-hook-log-race-{}", std::process::id());
        let first = log_path(dir.path(), &worktree, HookEvent::PostCreate).unwrap();
        assert!(first.ends_with("post_create-1.log"));
        let second_process_path = first.with_file_name("post_create-2.log");
        std::fs::write(&second_process_path, b"other process owns this run").unwrap();

        let next = log_path(dir.path(), &worktree, HookEvent::PostCreate).unwrap();
        assert_ne!(next, second_process_path);
        assert!(next.ends_with("post_create-3.log"));
    }

    // Positive control: passes at base; does not reuse a pruned allocation.
    #[test]
    fn hook_log_allocation_does_not_reuse_pruned_path() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = format!("/isolated-hook-log-prune-{}", std::process::id());
        let first = log_path(dir.path(), &worktree, HookEvent::PostCreate).unwrap();
        std::fs::remove_file(&first).unwrap();

        let next = log_path(dir.path(), &worktree, HookEvent::PostCreate).unwrap();
        assert_ne!(next, first);
        assert!(next.ends_with("post_create-2.log"));
    }

    #[test]
    fn hook_log_allocation_ignores_non_matching_names_when_scanning() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = format!("/isolated-hook-log-scan-{}", std::process::id());
        let slug = dir.path().join(log_dir_name(&worktree).unwrap());
        std::fs::create_dir(&slug).unwrap();
        std::fs::write(slug.join("post_create-not-a-number.log"), b"ignored").unwrap();
        std::fs::write(slug.join("post_create-9.txt"), b"ignored").unwrap();
        std::fs::write(slug.join("other-99.log"), b"ignored").unwrap();

        let path = log_path(dir.path(), &worktree, HookEvent::PostCreate).unwrap();
        assert!(path.ends_with("post_create-1.log"));
    }

    #[test]
    fn hook_log_allocation_rejects_slug_swap_without_touching_victim() {
        let root = tempfile::tempdir().unwrap();
        let worktree = format!("/isolated-hook-log-swap-{}", std::process::id());
        let first = log_path(root.path(), &worktree, HookEvent::PostCreate).unwrap();
        let slug = first.parent().unwrap().to_path_buf();
        let moved = root.path().join("moved-slug");
        std::fs::rename(&slug, &moved).unwrap();
        let victim = root.path().join("victim");
        std::fs::create_dir(&victim).unwrap();
        if let Err(error) = thegn_core::fsperm::create_symlink(&victim, &slug, true) {
            tracing::debug!(%error, "skipping hook log symlink test");
            return;
        }

        assert!(log_path(root.path(), &worktree, HookEvent::PostCreate).is_err());
        assert_eq!(std::fs::read_dir(&victim).unwrap().count(), 0);
        assert!(moved.join("post_create-1.log").exists());
    }

    #[test]
    fn hook_log_finalization_rejects_slug_swap_without_touching_victim() {
        let root = tempfile::tempdir().unwrap();
        let worktree = format!("/isolated-hook-log-finalize-swap-{}", std::process::id());
        let path = log_path(root.path(), &worktree, HookEvent::PostCreate).unwrap();
        let slug = path.parent().unwrap().to_path_buf();
        let moved = root.path().join("moved-slug");
        std::fs::rename(&slug, &moved).unwrap();
        let victim = root.path().join("victim");
        std::fs::create_dir(&victim).unwrap();
        if let Err(error) = thegn_core::fsperm::create_symlink(&victim, &slug, true) {
            tracing::debug!(%error, "skipping hook log symlink test");
            return;
        }

        let error = write_log(
            &path,
            &context(),
            &HookRunStamp::start(),
            HookRunState::Succeeded,
            Some(0),
            Duration::from_millis(1),
            HookLogOutput {
                stdout: "fresh",
                stderr: "",
            },
        )
        .expect_err("finalization must reject the swapped slug symlink");
        assert!(!error.to_string().is_empty());
        assert_eq!(std::fs::read_dir(&victim).unwrap().count(), 0);
        assert!(moved.join("post_create-1.log").exists());
        assert!(
            std::fs::read(moved.join("post_create-1.log"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn hook_log_directory_component_is_bounded_for_deep_worktree_strings() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = "w".repeat(4 * 1024);
        let path = log_path(dir.path(), &worktree, HookEvent::PostCreate).unwrap();
        let component = path.parent().unwrap().file_name().unwrap();
        assert!(component.to_string_lossy().len() <= 255);

        let overlong_worktree = "w".repeat(thegn_core::identity::MAX_IDENTITY_COMPONENT_BYTES + 1);
        assert!(log_path(dir.path(), &overlong_worktree, HookEvent::PostCreate).is_err());
    }

    #[test]
    fn hook_log_reservation_and_directories_are_owner_only() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("hooks");
        std::fs::create_dir(&root).unwrap();
        // Loosen it explicitly so the assertion fails on main under any umask.
        thegn_core::fsperm::set_mode_for_test(&root, 0o755).unwrap();
        let worktree = format!("/isolated-hook-private-{}", std::process::id());
        let path = log_path(&root, &worktree, HookEvent::PostCreate).unwrap();
        // `None` on platforms without mode bits (Windows uses a DACL).
        let private = |path: &Path, want: u32| {
            thegn_core::fsperm::mode_bits(path)
                .unwrap()
                .is_none_or(|mode| mode == want)
        };
        assert!(private(&path, 0o600));
        assert!(private(path.parent().unwrap(), 0o700));
        assert!(private(&root, 0o700));
    }

    // Positive control: passes at base; an owner-only file made by another
    // allocator is skipped, never replaced.
    #[test]
    fn hook_log_reservation_is_not_replaced_when_another_allocator_created_it_private() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = format!("/isolated-hook-private-race-{}", std::process::id());
        let first = log_path(dir.path(), &worktree, HookEvent::PostCreate).unwrap();
        let other = first.with_file_name("post_create-2.log");
        drop(thegn_core::fsperm::create_owner_only_exclusive(&other).unwrap());
        let next = log_path(dir.path(), &worktree, HookEvent::PostCreate).unwrap();
        assert_ne!(next, other);
        assert_ne!(next, first);
        assert!(next.to_string_lossy().ends_with(".log"));
    }

    #[test]
    fn prune_logs_limits_direct_regular_log_files_without_following_links() {
        let dir = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(dir.path()).unwrap();
        let slug = private_slug(dir.path(), "worktree-hash");
        std::fs::create_dir_all(slug.join("nested")).unwrap();
        for index in 0..21 {
            std::fs::write(slug.join(format!("post_create-{index}.log")), b"log").unwrap();
        }
        std::fs::write(slug.join("keep.txt"), b"not a log").unwrap();
        std::fs::write(slug.join("nested/old.log"), b"nested").unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            + 1;
        prune_logs(dir.path(), now);

        let remaining_logs = std::fs::read_dir(&slug)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "log"))
            .count();
        assert_eq!(remaining_logs, 20);
        assert!(slug.join("keep.txt").exists());
        assert!(slug.join("nested/old.log").exists());
    }

    #[test]
    fn prune_logs_applies_total_byte_cap_oldest_first_across_slug_directories() {
        let dir = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(dir.path()).unwrap();
        let alpha = private_slug(dir.path(), "alpha");
        let beta = private_slug(dir.path(), "beta");
        let logs = [
            (alpha.join("a.log"), 100),
            (beta.join("b.log"), 101),
            (alpha.join("c.log"), 102),
            (beta.join("d.log"), 103),
            (alpha.join("e.log"), 104),
            (beta.join("f.log"), 105),
        ];
        for (path, modified_secs) in &logs {
            std::fs::write(path, b"0123456789").unwrap();
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(*modified_secs))
                .unwrap();
        }

        prune_logs_with(dir.path(), 200, 20, 14 * 86_400, 35);

        for (path, modified_secs) in &logs {
            assert_eq!(
                path.exists(),
                *modified_secs >= 103,
                "unexpected retained status for {}",
                path.display()
            );
        }
        let root = thegn_core::fsperm::open_private_dir(dir.path()).unwrap();
        let total_bytes: u64 = collect_direct_logs(&root).iter().map(|log| log.bytes).sum();
        assert!(total_bytes <= 35);
    }

    #[test]
    fn prune_logs_removes_only_slug_directories_emptied_by_this_pass() {
        let dir = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(dir.path()).unwrap();
        let emptied = private_slug(dir.path(), "emptied");
        let already_empty = private_slug(dir.path(), "already-empty");
        std::fs::write(emptied.join("old.log"), b"log").unwrap();

        prune_logs_with(dir.path(), 200, 20, 14 * 86_400, 0);

        assert!(!emptied.exists());
        assert!(already_empty.is_dir());
    }

    #[test]
    fn total_byte_prune_breaks_mtime_ties_by_slug_then_name() {
        let log = |slug: &str, name: &str| RetainedHookLog {
            slug: slug.into(),
            name: name.into(),
            mtime_secs: 10,
            bytes: 10,
        };
        let logs = vec![
            log("beta", "z.log"),
            log("alpha", "b.log"),
            log("alpha", "a.log"),
        ];

        assert_eq!(
            plan_total_byte_prune(&logs, 20),
            vec![("alpha".to_string(), "a.log".to_string())]
        );
    }

    /// A slug directory with owner-only mode, independent of the umask.
    fn private_slug(root: &Path, name: &str) -> PathBuf {
        let slug = root.join(name);
        thegn_core::fsperm::ensure_private_dir(&slug).unwrap();
        slug
    }

    fn set_mtime(path: &Path, secs: u64) {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(secs))
            .unwrap();
    }

    #[test]
    fn prune_logs_does_not_follow_a_slug_swapped_for_a_symlink() {
        let base = tempfile::tempdir().unwrap();
        let root = private_slug(base.path(), "hooks");
        let victim = private_slug(base.path(), "victim");
        std::fs::write(victim.join("x.log"), b"victim bytes").unwrap();
        set_mtime(&victim.join("x.log"), 1);
        let link = root.join("swapped-slug");
        if let Err(error) = thegn_core::fsperm::create_symlink(&victim, &link, true) {
            tracing::debug!(%error, "skipping hook log prune symlink test");
            return;
        }

        // Age cap and a zero total-byte cap both target `x.log` if followed.
        prune_logs_with(&root, 1_000_000, 0, 1, 0);

        assert_eq!(
            std::fs::read(victim.join("x.log")).unwrap(),
            b"victim bytes"
        );
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn prune_logs_is_a_no_op_when_the_root_is_a_symlink() {
        let base = tempfile::tempdir().unwrap();
        let real = private_slug(base.path(), "real");
        let slug = private_slug(&real, "slug");
        std::fs::write(slug.join("old.log"), b"old").unwrap();
        set_mtime(&slug.join("old.log"), 1);
        let link = base.path().join("hooks");
        if let Err(error) = thegn_core::fsperm::create_symlink(&real, &link, true) {
            tracing::debug!(%error, "skipping hook log prune root symlink test");
            return;
        }

        prune_logs_with(&link, 1_000_000, 0, 1, 0);

        assert!(slug.join("old.log").exists());
        assert!(slug.is_dir());
    }

    #[test]
    fn prune_logs_is_a_no_op_when_the_root_is_absent() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("missing");
        prune_logs_with(&root, 1_000_000, 0, 1, 0);
        assert!(!root.exists());
    }

    #[test]
    fn prune_logs_never_removes_a_slug_that_still_has_entries() {
        let dir = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(dir.path()).unwrap();
        let slug = private_slug(dir.path(), "busy");
        std::fs::write(slug.join("old.log"), b"old").unwrap();
        set_mtime(&slug.join("old.log"), 1);
        std::fs::write(slug.join("notes.txt"), b"keep").unwrap();

        prune_logs_with(dir.path(), 1_000_000, 0, 1, 0);

        assert!(!slug.join("old.log").exists());
        assert!(slug.join("notes.txt").exists());
        assert!(slug.is_dir());
    }

    #[test]
    fn prune_logs_skips_hard_linked_logs() {
        if thegn_core::sandbox_backend::host_os() == thegn_core::sandbox_backend::HostOs::Windows {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(dir.path()).unwrap();
        let slug = private_slug(dir.path(), "linked");
        std::fs::write(slug.join("old.log"), b"shared").unwrap();
        set_mtime(&slug.join("old.log"), 1);
        let outside = tempfile::tempdir().unwrap();
        std::fs::hard_link(slug.join("old.log"), outside.path().join("other")).unwrap();
        std::fs::write(slug.join("single.log"), b"single").unwrap();
        set_mtime(&slug.join("single.log"), 1);

        prune_logs_with(dir.path(), 1_000_000, 0, 1, 0);

        assert!(slug.join("old.log").exists());
        assert!(!slug.join("single.log").exists());
        assert!(slug.is_dir());
    }

    #[test]
    fn prune_logs_skips_a_group_writable_slug() {
        if thegn_core::sandbox_backend::host_os() == thegn_core::sandbox_backend::HostOs::Windows {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(dir.path()).unwrap();
        let slug = private_slug(dir.path(), "loose");
        std::fs::write(slug.join("old.log"), b"old").unwrap();
        set_mtime(&slug.join("old.log"), 1);
        thegn_core::fsperm::set_mode_for_test(&slug, 0o777).unwrap();

        prune_logs_with(dir.path(), 1_000_000, 0, 1, 0);

        assert!(slug.join("old.log").exists());
    }

    #[test]
    fn hook_base_env_excludes_inherited_context_and_credentials() {
        let env = hook_base_env([
            ("PATH".into(), "/bin".into()),
            ("THEGN_INBOX_SECRET".into(), "secret".into()),
            ("THEGN_API_KEY".into(), "secret".into()),
            ("GH_TOKEN".into(), "secret".into()),
            ("SSH_AUTH_SOCK".into(), "/tmp/agent.sock".into()),
            ("THEGN_SAFE_MARKER".into(), "must-not-inherit".into()),
        ]);
        assert_eq!(env, vec![("PATH".to_string(), "/bin".to_string())]);
        assert!(credential_shaped("SERVICE_API_KEY"));
        assert!(credential_shaped("OIDC_AUTH"));
    }

    #[test]
    fn timeout_kills_the_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let result = run_isolated(&spec("sleep 2", 1), &context(), dir.path());
        assert_eq!(result.state, HookRunState::TimedOut);
        assert_eq!(
            result.summary(),
            "hook timed out waiting for the hook process to exit (child wait deadline reached)"
        );
    }

    #[test]
    fn pre_create_timeout_reports_child_wait_after_quick_hook_body() {
        let dir = tempfile::tempdir().unwrap();
        let mut context = context();
        context.event = HookEvent::PreCreate;
        let mut hook = spec("printf body-complete; sleep 2 & wait", 1);
        hook.on_failure = HookFailure::Block;

        let results = run_all_with_log_root(
            &[hook],
            &context,
            dir.path(),
            thegn_core::hooks::HookExecutionMode::User,
            dir.path(),
        );

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].state, HookRunState::TimedOut);
        assert!(results[0].stdout.contains("body-complete"));
        assert_eq!(
            results[0].summary(),
            "hook timed out waiting for the hook process to exit (child wait deadline reached)"
        );
    }

    #[test]
    fn maximum_timeout_value_does_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        let result = run_isolated(&spec("true", u64::MAX), &context(), dir.path());
        assert_eq!(result.state, HookRunState::Succeeded);
    }

    #[test]
    fn background_descendant_cannot_hold_hook_completion_open() {
        let dir = tempfile::tempdir().unwrap();
        let result = run_isolated(&spec("sleep 2 &", 5), &context(), dir.path());
        assert_eq!(result.state, HookRunState::Succeeded);
        // The marker is emitted only when the bounded drain wins the race
        // against EOF. Its presence proves completion was reported while the
        // descendant still held the inherited writer, without depending on
        // how quickly this test process is scheduled on a loaded machine.
        assert!(
            result.stdout.contains(PIPE_DRAIN_TIMEOUT_MARKER),
            "expected the bounded drain path, got stdout {:?}",
            result.stdout
        );
    }

    #[test]
    fn blocking_failure_stops_the_remaining_entries() {
        let dir = tempfile::tempdir().unwrap();
        let mut first = spec("exit 7", 2);
        first.on_failure = HookFailure::Block;
        let results = run_all_with_log_root(
            &[first, spec("printf unreachable", 2)],
            &context(),
            dir.path(),
            thegn_core::hooks::HookExecutionMode::User,
            dir.path(),
        );
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].state, HookRunState::Failed);
    }

    #[test]
    fn failure_tail_is_bounded_and_redacts_credential_shaped_output() {
        let result = HookRunResult {
            command: "false".into(),
            state: HookRunState::Failed,
            code: Some(1),
            stdout: format!("{}\nAPI_TOKEN=do-not-show", "x".repeat(5000)),
            stderr: String::new(),
            log_path: PathBuf::new(),
            log_error: None,
        };
        let tail = result.failure_tail();
        assert!(tail.len() <= FAILURE_TAIL_BYTES + 4);
        assert!(!tail.contains("do-not-show"));
        assert!(tail.contains("redacted hook output"));
    }

    #[test]
    fn failure_tail_redacts_a_long_credential_line_cut_before_its_marker() {
        // One line longer than the tail: the byte cut lands after the marker.
        let output = format!("API_TOKEN={}", "s".repeat(FAILURE_TAIL_BYTES + 100));
        let tail = failure_tail(&output);
        assert!(!tail.contains("sss"), "secret value leaked: {tail:.80}");
        assert!(tail.contains("redacted hook output"));

        // A long line whose marker sits before the cut, followed by more lines.
        let output = format!("header\nbearer {}\nafter", "q".repeat(FAILURE_TAIL_BYTES));
        let tail = failure_tail(&output);
        assert!(!tail.contains("qqq"), "secret value leaked: {tail:.80}");
        assert!(tail.ends_with("after"));
    }

    #[test]
    fn pipe_reader_retries_an_interrupted_read() {
        struct Interrupting {
            calls: usize,
        }
        impl Read for Interrupting {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.calls += 1;
                match self.calls {
                    1 => {
                        buf[..5].copy_from_slice(b"first");
                        Ok(5)
                    }
                    2 => Err(std::io::Error::from(std::io::ErrorKind::Interrupted)),
                    3 => {
                        buf[..6].copy_from_slice(b"-after");
                        Ok(6)
                    }
                    _ => Ok(0),
                }
            }
        }
        let reader = read_pipe(Interrupting { calls: 0 });
        let text = join_pipe(Some(reader), Instant::now() + Duration::from_secs(10));
        assert_eq!(text, "first-after");
    }

    #[test]
    fn hook_output_is_capped_while_the_pipe_is_drained() {
        let dir = tempfile::tempdir().unwrap();
        let result = run_isolated(&spec("yes x | head -c 2000000", 2), &context(), dir.path());
        assert_eq!(result.state, HookRunState::Succeeded);
        assert!(result.stdout.len() <= MAX_CAPTURE_BYTES + "\n[hook output truncated]".len());
        assert!(result.stdout.contains("[hook output truncated]"));
    }

    // Positive control: passes at base; only the stamp argument was added.
    #[test]
    fn hook_log_redacts_command_output_and_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hooks").join("post-create.log");
        write_log(
            &path,
            &context(),
            &HookRunStamp::start(),
            HookRunState::Failed,
            Some(3),
            Duration::from_millis(12),
            HookLogOutput {
                stdout: "ACCESS_KEY=do-not-write",
                stderr: "Bearer do-not-write",
            },
        )
        .unwrap();
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(contents.contains("command=[redacted]"));
        assert!(!contents.contains("do-not-write"));
        crate::platform::test_assert_owner_only_permissions(&path, path.parent().unwrap());
    }

    // Positive control: checks publication behavior and leaves no staging file behind.
    #[test]
    fn hook_log_publishes_through_the_held_directory_and_leaves_no_temporary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hooks").join("post-create.log");
        write_log(
            &path,
            &context(),
            &HookRunStamp::start(),
            HookRunState::Succeeded,
            Some(0),
            Duration::from_millis(1),
            HookLogOutput {
                stdout: "completed",
                stderr: "",
            },
        )
        .unwrap();

        assert!(path.is_file());
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
        crate::platform::test_assert_owner_only_permissions(&path, path.parent().unwrap());
    }

    #[test]
    fn hook_log_successful_write_leaves_owner_only_file_in_owner_only_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hooks").join("post-create.log");
        write_log(
            &path,
            &context(),
            &HookRunStamp::start(),
            HookRunState::Succeeded,
            Some(0),
            Duration::from_millis(1),
            HookLogOutput {
                stdout: "completed",
                stderr: "",
            },
        )
        .unwrap();

        assert!(
            thegn_core::fsperm::mode_bits(&path)
                .unwrap()
                .is_none_or(|mode| mode == 0o600)
        );
        assert!(
            thegn_core::fsperm::mode_bits(path.parent().unwrap())
                .unwrap()
                .is_none_or(|mode| mode == 0o700)
        );
    }

    // Positive control: passes at base; only the stamp argument was added.
    #[test]
    fn hook_log_write_failure_is_returned_without_hiding_hook_result() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("not-a-file");
        std::fs::create_dir(&path).unwrap();
        let error = write_log(
            &path,
            &context(),
            &HookRunStamp::start(),
            HookRunState::Failed,
            Some(1),
            Duration::ZERO,
            HookLogOutput {
                stdout: "output",
                stderr: "error",
            },
        )
        .expect_err("a directory cannot be atomically replaced as a hook log");
        assert!(!error.to_string().is_empty());

        let result = HookRunResult {
            command: "false".into(),
            state: HookRunState::Failed,
            code: Some(1),
            stdout: String::new(),
            stderr: String::new(),
            log_path: path,
            log_error: Some(error.to_string()),
        };
        assert!(!result.succeeded());
        assert!(result.summary().contains("hook failed"));
        assert!(result.summary().contains("hook log unavailable"));
    }

    // Positive control: passes at base; only the stamp argument was added.
    #[test]
    fn hook_log_atomic_write_replaces_stale_reserved_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = log_path(dir.path(), "/repo/worktree", HookEvent::PostCreate).unwrap();
        std::fs::write(&path, b"stale").unwrap();

        write_log(
            &path,
            &context(),
            &HookRunStamp::start(),
            HookRunState::Succeeded,
            Some(0),
            Duration::from_millis(1),
            HookLogOutput {
                stdout: "fresh",
                stderr: "",
            },
        )
        .unwrap();

        let contents = std::fs::read_to_string(path).unwrap();
        assert!(!contents.contains("stale"));
        assert!(contents.contains("stdout:\nfresh"));
    }

    // Positive control: passes at base; only the stamp argument was added.
    #[test]
    fn hook_log_atomic_write_does_not_write_through_reserved_hard_link() {
        let dir = tempfile::tempdir().unwrap();
        let path = log_path(dir.path(), "/repo/worktree", HookEvent::PostCreate).unwrap();
        let other = path.with_file_name("other.log");
        std::fs::hard_link(&path, &other).unwrap();

        write_log(
            &path,
            &context(),
            &HookRunStamp::start(),
            HookRunState::Succeeded,
            Some(0),
            Duration::from_millis(1),
            HookLogOutput {
                stdout: "fresh",
                stderr: "",
            },
        )
        .unwrap();

        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("stdout:\nfresh")
        );
        assert!(std::fs::read(&other).unwrap().is_empty());
        crate::platform::test_assert_owner_only_permissions(&path, path.parent().unwrap());
    }

    #[test]
    fn hook_log_header_carries_run_identity_and_wall_times() {
        let root = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let first = run_with_log_root(&spec("true", 2), &context(), cwd.path(), root.path());
        let second = run_with_log_root(&spec("true", 2), &context(), cwd.path(), root.path());
        let first_contents = std::fs::read_to_string(&first.log_path).unwrap();
        let second_contents = std::fs::read_to_string(&second.log_path).unwrap();
        let first_lines = first_contents.lines().collect::<Vec<_>>();
        let second_lines = second_contents.lines().collect::<Vec<_>>();
        assert!(first_lines.len() >= 2, "artifact: {first_contents}");
        assert!(second_lines.len() >= 2, "artifact: {second_contents}");
        assert_eq!(first_lines[0], "thegn-hook-run 1");
        assert_eq!(second_lines[0], "thegn-hook-run 1");
        let first_header = first_lines[1];
        let second_header = second_lines[1];
        fn fields(header: &str) -> std::collections::HashMap<&str, &str> {
            header
                .split_whitespace()
                .filter_map(|field| field.split_once('='))
                .collect::<std::collections::HashMap<_, _>>()
        }
        let first_fields = fields(first_header);
        let second_fields = fields(second_header);
        let first_run_id = first_fields.get("run_id").copied().unwrap_or("");
        let second_run_id = second_fields.get("run_id").copied().unwrap_or("");
        let is_hex_id = |run_id: &str| {
            run_id.len() == 32
                && run_id
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        };
        let is_fallback_id = |run_id: &str| {
            let Some((pid, timestamp)) =
                run_id.strip_prefix('p').and_then(|id| id.split_once("-t"))
            else {
                return false;
            };
            let Some((nanos, sequence)) = timestamp.split_once("-s") else {
                return false;
            };
            pid.parse::<u32>().is_ok()
                && nanos.parse::<u128>().is_ok()
                && sequence.parse::<u64>().is_ok()
                && !sequence.contains('-')
        };
        assert!(
            is_hex_id(first_run_id) || is_fallback_id(first_run_id),
            "invalid run id in header {first_header}"
        );
        let second_run_id_is_valid = is_hex_id(second_run_id) || is_fallback_id(second_run_id);
        assert!(
            second_run_id_is_valid,
            "invalid run id in header {second_header}"
        );
        assert_ne!(
            first_run_id, second_run_id,
            "runs shared an identity: {first_header}; {second_header}"
        );
        for header in [first_header, second_header] {
            let parsed = fields(header);
            let started = parsed
                .get("started_unix_ms")
                .and_then(|value| value.parse::<u128>().ok());
            let finished = parsed
                .get("finished_unix_ms")
                .and_then(|value| value.parse::<u128>().ok());
            assert!(
                started.is_some(),
                "invalid start wall time in header {header}"
            );
            assert!(
                finished.is_some(),
                "invalid finish wall time in header {header}"
            );
            assert!(header.contains("state=Succeeded"), "header: {header}");
        }
    }

    #[test]
    fn hook_log_spawn_failure_header_still_carries_run_identity() {
        let root = tempfile::tempdir().unwrap();
        let failed_cwd = root.path().join("missing-cwd");
        let result = run_with_log_root(&spec("true", 2), &context(), &failed_cwd, root.path());
        let contents = std::fs::read_to_string(result.log_path).unwrap();
        let lines = contents.lines().collect::<Vec<_>>();
        assert_eq!(lines[0], "thegn-hook-run 1");
        let header = lines[1];
        assert!(
            header
                .split_whitespace()
                .any(|field| field.starts_with("run_id=")),
            "header: {header}"
        );
        assert!(
            header
                .split_whitespace()
                .any(|field| field.starts_with("started_unix_ms=")),
            "header: {header}"
        );
        assert!(
            header
                .split_whitespace()
                .any(|field| field.starts_with("finished_unix_ms=")),
            "header: {header}"
        );
        assert!(header.contains("state=Failed"), "header: {header}");
        assert!(header.contains("code=none"), "header: {header}");
    }

    #[test]
    fn hook_log_two_process_allocators_never_share_an_artifact() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = format!("/isolated-hook-log-concurrent-{}", std::process::id());
        // This fails to compile at the base revision because `log_path_with`
        // is the seam this regression adds; its property already follows from
        // the existing `create_new` retry loop.
        // Each allocator models a separate process with its own empty index map.
        // `create_new` resolves same-index races by making the loser retry.
        let first_indices = Mutex::new(std::collections::HashMap::new());
        let second_indices = Mutex::new(std::collections::HashMap::new());
        let barrier = std::sync::Barrier::new(2);
        let (first_paths, second_paths) = std::thread::scope(|scope| {
            let first_barrier = &barrier;
            let first_root = dir.path();
            let first_worktree = worktree.as_str();
            let first_indices_ref = &first_indices;
            let first = scope.spawn(move || {
                first_barrier.wait();
                (0..25)
                    .map(|_| {
                        log_path_with(
                            first_root,
                            first_worktree,
                            HookEvent::PostCreate,
                            first_indices_ref,
                        )
                        .unwrap()
                    })
                    .collect::<Vec<_>>()
            });
            let second_barrier = &barrier;
            let second_root = dir.path();
            let second_worktree = worktree.as_str();
            let second_indices_ref = &second_indices;
            let second = scope.spawn(move || {
                second_barrier.wait();
                (0..25)
                    .map(|_| {
                        log_path_with(
                            second_root,
                            second_worktree,
                            HookEvent::PostCreate,
                            second_indices_ref,
                        )
                        .unwrap()
                    })
                    .collect::<Vec<_>>()
            });
            let first_paths = first.join().unwrap();
            let second_paths = second.join().unwrap();
            (first_paths, second_paths)
        });
        let all_paths = first_paths.iter().chain(&second_paths).collect::<Vec<_>>();
        let unique_paths = all_paths
            .iter()
            .copied()
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(all_paths.len(), 50, "allocated {} paths", all_paths.len());
        assert_eq!(
            unique_paths.len(),
            50,
            "only {} unique paths from {} allocations",
            unique_paths.len(),
            all_paths.len()
        );
        assert!(
            all_paths.iter().all(|path| path.is_file()),
            "{} of {} reserved paths exist",
            all_paths.iter().filter(|path| path.is_file()).count(),
            all_paths.len()
        );
        let paths_owned_by_both = first_paths
            .iter()
            .filter(|path| second_paths.contains(path))
            .count();
        assert_eq!(
            paths_owned_by_both, 0,
            "allocators share {paths_owned_by_both} paths"
        );
    }
}
