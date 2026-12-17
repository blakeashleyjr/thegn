//! Lightweight task/test runner substrate for the native host.
//!
//! This is intentionally small and synchronous-at-the-boundary: callers run the
//! functions from `spawn_blocking`, then deliver the returned value to the event
//! loop over a channel. That keeps command execution off the render/input loop
//! while avoiding a daemon or polling thread.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use thegn_core::config::{Config, LimitsConfig, Task, TaskKind};
use thegn_core::remote::GitLoc;

use crate::panel::{self, TestLocation, TestNode, TestNodeKind, TestState, TestTask};

const MAX_CAPTURE_BYTES: usize = 256 * 1024;
pub(crate) const LIVE_TAIL_BYTES: usize = 16 * 1024;
const LIVE_EMIT_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JobLive {
    pub worktree: String,
    pub name: String,
    pub generation: u64,
    pub tail: String,
}

pub(crate) type JobLiveSink = Arc<dyn Fn(JobLive) + Send + Sync>;

/// Most distinct job names [`JobLiveLatest`] holds between two drains.
pub(crate) const JOB_LIVE_LATEST_CAP: usize = 64;

/// Bounded latest-per-job slot for live job tails (THE-661).
///
/// A live tail is a replaceable snapshot: only the newest one per job matters
/// to the event loop. Producers overwrite the entry for their job name, so the
/// slot never holds more than [`JOB_LIVE_LATEST_CAP`] values no matter how far
/// the loop falls behind. When the map is full, a message for a 65th distinct
/// name is dropped (refused); a refused update is not retried by itself, and
/// the job's next output after a drain is published.
#[derive(Clone, Default)]
pub(crate) struct JobLiveLatest {
    slots: Arc<Mutex<HashMap<String, JobLive>>>,
}

impl JobLiveLatest {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, JobLive>> {
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Store `msg` as its job's latest tail. An older generation never
    /// replaces a newer one. Returns true only when the slot went from empty
    /// to non-empty, the one transition that needs a loop wake: a non-empty
    /// slot already has a wake pending that has not been drained yet.
    pub(crate) fn publish(&self, msg: JobLive) -> bool {
        let mut slots = self.lock();
        let was_empty = slots.is_empty();
        match slots.get_mut(&msg.name) {
            Some(existing) => {
                if msg.generation >= existing.generation {
                    *existing = msg;
                }
            }
            None => {
                if slots.len() >= JOB_LIVE_LATEST_CAP {
                    return false;
                }
                slots.insert(msg.name.clone(), msg);
            }
        }
        was_empty && !slots.is_empty()
    }

    /// Take every pending tail, leaving the slot empty. Sorted by job name so
    /// the apply order is deterministic.
    pub(crate) fn drain(&self) -> Vec<JobLive> {
        let taken = std::mem::take(&mut *self.lock());
        let ordered: std::collections::BTreeMap<String, JobLive> = taken.into_iter().collect();
        ordered.into_values().collect()
    }

    /// A [`JobLiveSink`] that publishes into this slot and calls `wake` only
    /// on the empty to non-empty transition.
    pub(crate) fn sink(&self, wake: impl Fn() + Send + Sync + 'static) -> JobLiveSink {
        let latest = self.clone();
        Arc::new(move |msg| {
            if latest.publish(msg) {
                wake();
            }
        })
    }
}

struct CapRun {
    slot: String,
    generation: u64,
    timeout: Option<Duration>,
    live: Option<JobLiveSink>,
    keep_end: bool,
    label: (String, String),
}

#[derive(Default)]
struct ReaderState {
    capture: Vec<u8>,
    stdout_capture: Vec<u8>,
    produced: usize,
    live_tail: Vec<u8>,
}

impl ReaderState {
    fn push(&mut self, bytes: &[u8], with_live: bool) {
        self.produced = self.produced.saturating_add(bytes.len());
        let remaining = MAX_CAPTURE_BYTES.saturating_sub(self.capture.len());
        self.capture
            .extend_from_slice(&bytes[..bytes.len().min(remaining)]);
        if with_live {
            self.live_tail.extend_from_slice(bytes);
            if self.live_tail.len() > LIVE_TAIL_BYTES {
                let mut start = self.live_tail.len() - LIVE_TAIL_BYTES;
                while start < self.live_tail.len() && self.live_tail[start] & 0xC0 == 0x80 {
                    start += 1;
                }
                if let Some(newline) = self.live_tail[start..].iter().position(|b| *b == b'\n')
                    && start + newline + 1 < self.live_tail.len()
                {
                    start += newline + 1;
                }
                self.live_tail.drain(..start);
            }
        }
    }

    fn push_stdout(&mut self, bytes: &[u8]) {
        let remaining = MAX_CAPTURE_BYTES.saturating_sub(self.stdout_capture.len());
        self.stdout_capture
            .extend_from_slice(&bytes[..bytes.len().min(remaining)]);
    }

    fn tail(&self) -> String {
        let mut tail = String::from_utf8_lossy(&self.live_tail).into_owned();
        if tail.len() > LIVE_TAIL_BYTES {
            let mut start = tail.len() - LIVE_TAIL_BYTES;
            while !tail.is_char_boundary(start) {
                start += 1;
            }
            if let Some(newline) = tail[start..].find('\n')
                && start + newline + 1 < tail.len()
            {
                start += newline + 1;
            }
            tail.drain(..start);
        }
        tail
    }
}

fn head_and_end(head: Vec<u8>, tail: &[u8], produced: usize) -> Vec<u8> {
    if produced <= head.len() {
        return head;
    }

    let missing = produced.saturating_sub(head.len());
    let mut start = tail.len().saturating_sub(missing);
    while start < tail.len() && tail[start] & 0xC0 == 0x80 {
        start += 1;
    }
    let suffix = &tail[start..];
    let omitted = produced
        .saturating_sub(head.len())
        .saturating_sub(suffix.len());
    let marker = format!("\n[output truncated: {omitted} bytes not shown; the end follows]\n");
    let mut text = head;
    text.extend_from_slice(marker.as_bytes());
    text.extend_from_slice(suffix);
    text
}

/// How a capped child gets its CPU/mem ceiling. Resolved once from `PATH`;
/// `wrap_capped` is pure over it so it can be unit-tested deterministically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapBackend {
    /// `systemd-run --user --scope` with `CPUQuota`/`MemoryMax`/`Nice`.
    Systemd,
    /// `nice -n N` (and `ionice -c3` when present) — no hard cgroup cap.
    Nice,
    /// No wrapper available; run bare.
    None,
}

fn on_path(bin: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
        .unwrap_or(false)
}

pub fn detect_cap_backend() -> CapBackend {
    if on_path("systemd-run") {
        CapBackend::Systemd
    } else if on_path("nice") {
        CapBackend::Nice
    } else {
        CapBackend::None
    }
}

fn limits_disabled(limits: &LimitsConfig) -> bool {
    limits.test_cpu_quota.trim().is_empty()
        && limits.test_mem_max.trim().is_empty()
        && limits.test_nice == 0
}

/// Wrap `argv` so an explicit test run is CPU/memory-capped and can't pin the
/// machine. Pure over `backend` for testability. Returns `argv` unchanged when
/// all limits are disabled or no backend is available.
pub fn wrap_capped(argv: &[String], limits: &LimitsConfig, backend: CapBackend) -> Vec<String> {
    if limits_disabled(limits) {
        return argv.to_vec();
    }
    match backend {
        CapBackend::Systemd => {
            let mut v = vec![
                "systemd-run".to_string(),
                "--user".into(),
                "--scope".into(),
                "--quiet".into(),
                "--collect".into(),
            ];
            if !limits.test_cpu_quota.trim().is_empty() {
                v.push("-p".into());
                v.push(format!("CPUQuota={}", limits.test_cpu_quota.trim()));
            }
            if !limits.test_mem_max.trim().is_empty() {
                v.push("-p".into());
                v.push(format!("MemoryMax={}", limits.test_mem_max.trim()));
            }
            if limits.test_nice != 0 {
                v.push("--nice".into());
                v.push(limits.test_nice.to_string());
            }
            v.push("--".into());
            v.extend_from_slice(argv);
            v
        }
        CapBackend::Nice => {
            let mut v = Vec::new();
            if on_path("ionice") {
                v.extend(["ionice".into(), "-c3".into()]);
            }
            if limits.test_nice != 0 {
                v.extend(["nice".into(), "-n".into(), limits.test_nice.to_string()]);
            }
            if v.is_empty() {
                return argv.to_vec();
            }
            v.extend_from_slice(argv);
            v
        }
        CapBackend::None => argv.to_vec(),
    }
}

/// Live child registry for single-flight + real cancellation. Keyed by a logical
/// slot (`"<worktree>:test"`, `"<worktree>:disc"`, or
/// `"<worktree>:job:<name>"`); the value is `(generation, cancel flag)`. The
/// run's `thegn_proc` supervisor polls the flag and terminates its whole
/// process group when it is set. Starting a newer job in the same slot sets the
/// older run's flag so a superseded `cargo test` stops burning CPU promptly.
type Registry = Mutex<HashMap<String, (u64, Arc<AtomicBool>)>>;

fn registry() -> &'static Registry {
    static R: OnceLock<Registry> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Kill whatever is currently registered in `slot` (used when a newer job
/// supersedes an in-flight one). Public for the supersede path in `run.rs`.
pub fn cancel_slot(slot: &str) {
    if let Ok(mut map) = registry().lock()
        && let Some((_, cancel)) = map.remove(slot)
    {
        cancel.store(true, Ordering::Release);
    }
}

/// True if a thegn-spawned test, discovery, or named job is currently registered
/// for `worktree` — the cleanup guard that keeps an auto/manual
/// `clean` from yanking `target/` out from under a build this process started.
/// (An *external* `cargo build` in a pane is covered separately: `clean_target`
/// prefers `cargo clean`, which takes the build lock and serializes.)
pub fn slot_active(worktree: &std::path::Path) -> bool {
    let prefix = format!("{}:", worktree.display());
    let test = format!("{prefix}test");
    let disc = format!("{}:disc", worktree.display());
    registry()
        .lock()
        .map(|m| {
            m.contains_key(&test)
                || m.contains_key(&disc)
                || m.keys()
                    .any(|slot| slot.starts_with(&format!("{prefix}job:")))
        })
        .unwrap_or(false)
}

pub fn test_slot(worktree: &Path) -> String {
    format!("{}:test", worktree.display())
}

/// Whether a job runs with the credential scrub: only the stage executor's
/// validations (their job name carries its slot prefix).
fn scrubs_credentials(job_name: &str) -> bool {
    job_name.starts_with(crate::daemon::stage_executor::SLOT_PREFIX)
}

/// Give a local executor validation the sealed gate's allowlisted environment.
fn scrub_credentials(cmd: &mut Command, job_name: &str, remote: bool) {
    if scrubs_credentials(job_name) && !remote {
        crate::gate_sandbox::scrub_sealed_env(cmd, &[]);
    }
}

pub fn job_slot(worktree: &Path, name: &str) -> String {
    format!("{}:job:{name}", worktree.display())
}

pub(crate) use crate::panel::confirm::TwoPress as RestartArm;

pub fn cancel_job(worktree: &Path, name: &str) {
    let slot = job_slot(worktree, name);
    if let Ok(map) = registry().lock()
        && let Some((generation, cancel)) = map.get(&slot)
    {
        if let Ok(mut stopped) = stopped_runs().lock() {
            stopped.insert((slot.clone(), *generation));
        }
        cancel.store(true, Ordering::Release);
    }
}

fn stopped_runs() -> &'static Mutex<HashSet<(String, u64)>> {
    static S: OnceLock<Mutex<HashSet<(String, u64)>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Outcome of one capped child run.
struct CapOutput {
    exit_code: Option<i32>,
    truncated: bool,
    /// True iff the deadline ended the run (its process group was terminated).
    timed_out: bool,
    /// True iff this exact slot generation was cancelled by the user.
    stopped: bool,
    text: String,
    stdout: String,
}

/// Private `CARGO_TARGET_DIR` for thegn-spawned cargo, so discovery/tests
/// never block on the build-directory lock held by the user's own
/// `cargo`/rust-analyzer. `None` when isolation is disabled.
fn isolated_cargo_target(worktree: &Path, limits: &LimitsConfig) -> Option<PathBuf> {
    limits
        .isolated_target_dir
        .then(|| worktree.join("target").join("thegn"))
}

/// Run `command` in `worktree` under a CPU/mem cap and a single-flight `slot`,
/// capturing bounded combined stdout+stderr. Kills any older job in the slot
/// first. A non-zero `timeout` terminates the process group at the deadline
/// (so a run wedged on a build lock can't hang the panel forever).
fn run_capped(
    command: &str,
    loc: &GitLoc,
    worktree: &Path,
    limits: &LimitsConfig,
    run: CapRun,
) -> CapOutput {
    // `-c`, NOT `-lc`: a login shell re-sources the user's profile on every
    // spawn — pure overhead on a path meant to be cheap, with surprising
    // side effects. Run the command in a plain non-interactive shell.
    let inner = vec![
        thegn_core::util::shell(),
        "-c".to_string(),
        command.to_string(),
    ];
    run_capped_argv(&inner, loc, worktree, limits, run)
}

/// Build the (unspawned) command for a capped job: program + args, the worktree
/// cwd, piped stdio, an isolated `CARGO_TARGET_DIR`, its own process group, and a
/// **scrubbed git environment**.
///
/// The git scrub is the important bit: a user job (a build, a test suite, a
/// script) shelling out to `git` must operate on the worktree via the job's own
/// `-C`/cwd, never on whatever `GIT_DIR`/`GIT_INDEX_FILE` happened to be in the
/// environment. `main()` already scrubs process-wide, so this is defense in
/// depth — but it makes the guarantee local and explicit (mirrors
/// `util::git_cmd`), so running a job through thegn is a safer place to run
/// commands than a raw shell, and stays correct even if some future code sets a
/// `GIT_*` var in-process.
fn build_capped_command(argv: &[String], worktree: &Path, limits: &LimitsConfig) -> Command {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .current_dir(worktree)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for var in thegn_core::util::GIT_ENV_VARS {
        cmd.env_remove(var);
    }
    if let Some(target) = isolated_cargo_target(worktree, limits) {
        cmd.env("CARGO_TARGET_DIR", target);
    }
    cmd
}

/// Build the `Command` for a task's inner argv, routed by the worktree's
/// location. **Local**: `build_capped_command` over the cap-wrapped argv (host
/// cap wrapper + cwd + isolated `CARGO_TARGET_DIR` + git-env scrub + stdio +
/// process group). **Remote** (ssh/provider): run the argv *inside the env* via
/// the control transport (`GitLoc::sh_command`, which `cd`s into the worktree) —
/// the host cap wrapper and host cargo-target don't apply across the transport,
/// and the env enforces its own limits; stdio + process group are applied here.
fn task_command(
    loc: &GitLoc,
    inner: &[String],
    worktree: &Path,
    limits: &LimitsConfig,
    scrubbed_validation: bool,
) -> Command {
    if loc.is_remote() {
        let mut cmd = loc.sh_command(&thegn_core::util::sh_join(inner));
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        return cmd;
    }
    let mut argv = wrap_capped(inner, limits, detect_cap_backend());
    if scrubbed_validation {
        argv = wrap_scope_bus_for_task(
            argv,
            std::env::var("XDG_RUNTIME_DIR").ok().as_deref(),
            std::env::var("DBUS_SESSION_BUS_ADDRESS").ok().as_deref(),
        );
    }
    build_capped_command(&argv, worktree, limits)
}

/// Keep the session bus available to `systemd-run` while removing it from the
/// service environment, which contains the worker-written validation payload.
fn wrap_scope_bus_for_task(
    argv: Vec<String>,
    runtime_dir: Option<&str>,
    bus_address: Option<&str>,
) -> Vec<String> {
    if argv.first().map(String::as_str) != Some("systemd-run") {
        return argv;
    }
    let Some(separator) = argv.iter().position(|word| word == "--") else {
        return argv;
    };
    if runtime_dir.is_none() && bus_address.is_none() {
        return argv;
    }

    let mut wrapped = vec!["env".to_string()];
    if let Some(runtime_dir) = runtime_dir {
        wrapped.push(format!("XDG_RUNTIME_DIR={runtime_dir}"));
    }
    if let Some(bus_address) = bus_address {
        wrapped.push(format!("DBUS_SESSION_BUS_ADDRESS={bus_address}"));
    }
    wrapped.extend(argv[..separator].iter().cloned());
    wrapped.push("--expand-environment=no".into());
    if runtime_dir.is_some() {
        wrapped.push("--unsetenv=XDG_RUNTIME_DIR".into());
    }
    if bus_address.is_some() {
        wrapped.push("--unsetenv=DBUS_SESSION_BUS_ADDRESS".into());
    }
    wrapped.push("--".into());
    wrapped.extend(argv[separator + 1..].iter().cloned());
    wrapped
}

/// Stand-in for "no timeout": `thegn_proc` needs a finite deadline, and a week
/// is effectively none for a task, test or job run.
const TASK_UNBOUNDED_TIMEOUT: Duration = Duration::from_secs(7 * 24 * 3600);

/// Appended to a run's text when signalling its process group did not empty it.
const GROUP_DID_NOT_EXIT: &str = "task process group did not exit";

/// The supervised run's end without its `io::Error` payloads, so the outcome
/// mapping stays a pure, comparable function.
#[derive(Debug, Clone, PartialEq, Eq)]
enum EndClass {
    Exited,
    TimedOut,
    Cancelled,
    OutputLimit,
    Spawn(String),
    Supervise(String),
}

impl EndClass {
    fn of(end: &thegn_proc::End) -> Self {
        match end {
            thegn_proc::End::LeaderExited => Self::Exited,
            thegn_proc::End::TimedOut => Self::TimedOut,
            thegn_proc::End::Cancelled => Self::Cancelled,
            thegn_proc::End::OutputLimit(_) => Self::OutputLimit,
            thegn_proc::End::Spawn(error) => Self::Spawn(error.to_string()),
            thegn_proc::End::Supervise(error) => Self::Supervise(error.to_string()),
        }
    }
}

/// What a supervised run's end means for the task record.
#[derive(Debug, Default, PartialEq, Eq)]
struct CapOutcome {
    /// The deadline ended the run (the group was terminated).
    timed_out: bool,
    /// The whole record text when nothing ran.
    spawn_error: Option<String>,
    /// A line appended to the captured output.
    note: Option<String>,
}

/// Map a run's end and group state to the task record. A cancelled run is
/// reported through `finish_slot` (which knows whether the user stopped this
/// generation); a group the leader left running (`GroupState::Detached`) is the
/// intended outcome for a task that backgrounds a server, never an error.
fn cap_outcome(end: &EndClass, group: thegn_proc::GroupState) -> CapOutcome {
    let mut outcome = CapOutcome {
        timed_out: matches!(end, EndClass::TimedOut),
        ..CapOutcome::default()
    };
    match end {
        EndClass::Spawn(error) => {
            outcome.spawn_error = Some(format!("failed to spawn task: {error}"));
        }
        EndClass::Supervise(error) => {
            outcome.note = Some(format!("lost track of the task process: {error}"));
        }
        EndClass::Exited | EndClass::TimedOut | EndClass::Cancelled | EndClass::OutputLimit => {}
    }
    // Survivors is only ever reported after the group was signalled (timeout,
    // cancel or output limit): fail closed by saying so in the record.
    if group == thegn_proc::GroupState::Survivors {
        outcome.note = Some(GROUP_DID_NOT_EXIT.to_string());
    }
    outcome
}

/// The supervision limits for a task run. Backgrounded children (a dev server a
/// task starts) keep running after the leader exits, as they always have; only
/// the deadline or a cancel terminates the group. Their output is captured for
/// `reader_grace` after the leader exits and discarded after that (the pipes
/// stay drained, so a survivor that keeps logging is not killed by SIGPIPE),
/// so the task completes instead of waiting on output it may never stop
/// producing.
fn task_proc_limits(timeout: Option<Duration>) -> thegn_proc::Limits {
    thegn_proc::Limits {
        stdout: thegn_proc::Stream::Consume,
        stderr: thegn_proc::Stream::Consume,
        leader_exit: thegn_proc::LeaderExit::Detach,
        term_grace: Duration::from_secs(2),
        kill_settle: Duration::from_secs(2),
        reader_grace: Duration::from_millis(500),
        ..thegn_proc::Limits::silent(
            timeout
                .filter(|deadline| !deadline.is_zero())
                .unwrap_or(TASK_UNBOUNDED_TIMEOUT),
        )
    }
}

/// Like [`run_capped`] but runs a prebuilt argv directly (no shell), so callers
/// passing user/pattern data — e.g. the ripgrep source scan — never have to
/// shell-quote. `inner[0]` is the program; the cap wrapper is prepended.
// off-loop: only reached via run_task/discover_tests/run_job, which the loop
// always dispatches on spawn_blocking (spawn_test_run_task / spawn_test_discovery).
fn run_capped_argv(
    inner: &[String],
    loc: &GitLoc,
    worktree: &Path,
    limits: &LimitsConfig,
    run: CapRun,
) -> CapOutput {
    let keep_end = run.keep_end;
    let live = run.live.is_some();
    let with_tail = live || keep_end;

    let scrubbed_validation = scrubs_credentials(&run.label.1) && !loc.is_remote();
    let mut cmd = task_command(loc, inner, worktree, limits, scrubbed_validation);
    // Executor-driven validation runs worker-written code unattended, so local
    // runs get the sealed allowlist. Remote runs keep their transport env
    // because ssh may need its agent socket.
    scrub_credentials(&mut cmd, &run.label.1, loc.is_remote());
    let cancel = Arc::new(AtomicBool::new(false));
    if !register_slot(&run.slot, run.generation, Arc::clone(&cancel)) {
        return CapOutput {
            exit_code: None,
            truncated: false,
            timed_out: false,
            stopped: true,
            text: "superseded by a newer run".into(),
            stdout: String::new(),
        };
    }

    // Retained capture and live tail stay bounded even while every byte is
    // drained (dropping a pipe at the capture limit would SIGPIPE a chatty child).
    let state = Arc::new(Mutex::new(ReaderState::default()));
    let (signal_tx, signal_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let forwarder = run.live.and_then(|sink| {
        let state = state.clone();
        let label = run.label.clone();
        let generation = run.generation;
        match thegn_core::thread_name::try_spawn_named("thegn-job-live", move || {
                crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
                let mut last_emit = Instant::now();
                while signal_rx.recv().is_ok() {
                    let until = last_emit + LIVE_EMIT_INTERVAL;
                    while let Some(delay) = until.checked_duration_since(Instant::now()) {
                        match signal_rx.recv_timeout(delay) {
                            Ok(()) => {}
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
                        }
                    }
                    let tail = state.lock().map(|state| state.tail());
                    if let Ok(tail) = tail {
                        sink(JobLive {
                            worktree: label.0.clone(),
                            name: label.1.clone(),
                            generation,
                            tail,
                        });
                    }
                    last_emit = Instant::now();
                }
            }) {
                Ok(handle) => Some(handle),
                Err(error) => {
                    tracing::debug!(target: "thegn::tasks", %error, "failed to start job live forwarder");
                    None
                }
            }
    });

    // Own process group, reaped to a bounded end: the deadline and a cancel
    // terminate the whole group; a leader that exits on its own leaves anything
    // it backgrounded running.
    let proc_limits = task_proc_limits(run.timeout);
    let result = thegn_proc::run_consuming_streams(
        &mut cmd,
        &proc_limits,
        &cancel,
        &mut |which: thegn_proc::Which, bytes: &[u8]| {
            if let Ok(mut state) = state.lock() {
                state.push(bytes, with_tail);
                if which == thegn_proc::Which::Stdout {
                    state.push_stdout(bytes);
                }
            }
            if live {
                match signal_tx.try_send(()) {
                    Ok(()) | Err(std::sync::mpsc::TrySendError::Full(())) => {}
                    Err(std::sync::mpsc::TrySendError::Disconnected(())) => {}
                }
            }
        },
    );
    // Closing the signal channel retires the forwarder.
    drop(signal_tx);
    if let Some(forwarder) = forwarder
        && let Err(error) = forwarder.join()
    {
        tracing::debug!(target: "thegn::tasks", ?error, "job live forwarder panicked");
    }

    let outcome = cap_outcome(&EndClass::of(&result.end), result.group);
    if result.group == thegn_proc::GroupState::Detached {
        tracing::debug!(target: "thegn::tasks", slot = %run.slot, "task left background processes running");
    }
    if let thegn_proc::Leader::ReapFailed(error) = &result.leader {
        tracing::debug!(target: "thegn::tasks", %error, "child wait failed");
    }
    let stopped = finish_slot(&run.slot, run.generation);
    if let Some(text) = outcome.spawn_error {
        return CapOutput {
            exit_code: None,
            truncated: false,
            timed_out: false,
            stopped,
            text,
            stdout: String::new(),
        };
    }

    let (mut buf, truncated, stdout) = match state.lock() {
        Ok(state) => {
            let capture = state.capture.clone();
            let truncated = state.produced > capture.len();
            let stdout = String::from_utf8_lossy(&state.stdout_capture).into_owned();
            let text = if keep_end && truncated {
                head_and_end(capture, &state.live_tail, state.produced)
            } else {
                capture
            };
            (text, truncated, stdout)
        }
        Err(error) => {
            tracing::debug!(target: "thegn::tasks", %error, "job output state lock poisoned");
            (Vec::new(), false, String::new())
        }
    };
    if let Some(note) = &outcome.note {
        buf.extend_from_slice(format!("\n[{note}]\n").as_bytes());
    }

    CapOutput {
        exit_code: result.exit_status().and_then(|status| status.code()),
        truncated,
        timed_out: outcome.timed_out,
        stopped,
        text: String::from_utf8_lossy(&buf).into_owned(),
        stdout,
    }
}

/// Register a run atomically with superseding the previous generation.
fn register_slot(slot: &str, generation: u64, cancel: Arc<AtomicBool>) -> bool {
    let Ok(mut map) = registry().lock() else {
        cancel.store(true, Ordering::Release);
        return false;
    };
    let mut latest = latest_generations()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if latest
        .get(slot)
        .is_some_and(|current| *current > generation)
    {
        cancel.store(true, Ordering::Release);
        return false;
    }
    if let Some((current, _)) = map.get(slot)
        && *current > generation
    {
        cancel.store(true, Ordering::Release);
        return false;
    }
    if let Some((_, previous)) = map.remove(slot) {
        previous.store(true, Ordering::Release);
    }
    latest.insert(slot.to_string(), generation);
    map.insert(slot.to_string(), (generation, cancel));
    true
}

fn latest_generations() -> &'static Mutex<HashMap<String, u64>> {
    static GENERATIONS: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();
    GENERATIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Consume this run's stop mark while holding the registry lock used to decide
/// whether it may deregister its slot. `cancel_job` takes these locks in the
/// same order, so a cancellation cannot leave a mark behind after this run
/// exits.
fn finish_slot(slot: &str, generation: u64) -> bool {
    if let Ok(mut map) = registry().lock() {
        let owns_slot = map
            .get(slot)
            .map(|(current, _)| *current == generation)
            .unwrap_or(false);
        let marked_stopped = if let Ok(mut marks) = stopped_runs().lock() {
            marks.remove(&(slot.to_string(), generation))
        } else {
            false
        };
        if owns_slot {
            map.remove(slot);
        }
        owns_slot && marked_stopped
    } else {
        false
    }
}

/// Translate a `LimitsConfig` timeout knob (seconds, 0 = disabled) to a
/// `Duration` the run supervisor understands.
fn secs_to_timeout(secs: u64) -> Option<Duration> {
    (secs > 0).then(|| Duration::from_secs(secs))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RunEnd {
    #[default]
    Exited,
    TimedOut {
        secs: u64,
    },
    Stopped,
}

#[derive(Debug, Clone)]
pub struct TaskOutcome {
    pub worktree: String,
    pub generation: u64,
    pub task: TestTask,
    pub exit_code: Option<i32>,
    pub duration_ms: u128,
    pub truncated: bool,
    pub stdout_stderr: String,
    pub stdout: String,
    pub report_nodes: Option<Vec<TestNode>>,
    pub end: RunEnd,
}

pub fn failed_test_run_outcome(
    worktree: PathBuf,
    generation: u64,
    task: TestTask,
    error: impl std::fmt::Display,
) -> TaskOutcome {
    TaskOutcome {
        worktree: worktree.to_string_lossy().into_owned(),
        generation,
        task,
        exit_code: None,
        duration_ms: 0,
        truncated: false,
        stdout_stderr: format!("test run did not complete: {error}"),
        stdout: String::new(),
        report_nodes: None,
        end: RunEnd::Exited,
    }
}

pub fn failed_test_discovery_outcome(
    worktree: PathBuf,
    generation: u64,
    task: TestTask,
    error: impl std::fmt::Display,
) -> DiscoveryOutcome {
    DiscoveryOutcome {
        worktree: worktree.to_string_lossy().into_owned(),
        generation,
        task,
        nodes: Vec::new(),
        error: Some(format!("test discovery did not complete: {error}")),
    }
}

#[derive(Debug, Clone)]
pub struct DiscoveryOutcome {
    pub worktree: String,
    pub generation: u64,
    pub task: TestTask,
    pub nodes: Vec<TestNode>,
    pub error: Option<String>,
}

pub fn configured_test_tasks(cfg: &Config) -> Vec<TestTask> {
    cfg.tasks
        .iter()
        .filter(|t| t.kind == TaskKind::Test)
        .map(test_task_from_config)
        .collect()
}

/// The line the Search Everywhere Tasks mode (`run-task:` key) writes into the
/// focused pane's shell: `command` verbatim (it is a shell command line), each
/// `args` entry as one shell-quoted argv word, prefixed by `cd <cwd> &&` with
/// the cwd shell-quoted so spaces and metacharacters in config can't split or
/// inject commands. Returns `None` if cwd or an argument contains terminal
/// control characters, so the pane never receives them as keystrokes.
pub(crate) fn palette_task_line(t: &Task) -> Option<String> {
    if t.args.iter().any(|arg| arg.chars().any(char::is_control))
        || t.cwd
            .as_deref()
            .is_some_and(|cwd| cwd.chars().any(char::is_control))
    {
        return None;
    }
    let mut cmd = t.command.clone();
    for a in &t.args {
        cmd.push(' ');
        cmd.push_str(&thegn_core::util::sh_quote(a));
    }
    match &t.cwd {
        Some(cwd) if !cwd.is_empty() => {
            Some(format!("cd {} && {cmd}\n", thegn_core::util::sh_quote(cwd)))
        }
        _ => Some(format!("{cmd}\n")),
    }
}

pub fn test_task_from_config(t: &Task) -> TestTask {
    let mut command = t.command.clone();
    if !t.args.is_empty() {
        command.push(' ');
        command.push_str(&t.args.join(" "));
    }
    let matcher = t
        .matcher
        .clone()
        .unwrap_or_else(|| infer_matcher(&t.command));
    let ingestion = ingestion_for_matcher(&matcher);
    TestTask {
        name: t.name.clone(),
        command,
        matcher,
        ingestion,
        report_glob: None,
    }
}

/// Default ingestion mode for a matcher id. Text is the safe baseline; JSON/
/// Report matchers (added in later phases) override this.
fn ingestion_for_matcher(matcher: &str) -> crate::panel::Ingestion {
    use crate::panel::Ingestion;
    match matcher {
        "nextest" | "libtest-json" | "dart" | "flutter" | "deno" | "bun" | "rspec" => {
            Ingestion::Json
        }
        "junit" | "trx" | "nunit" | "gradle" | "maven" | "dotnet" | "sbt" => Ingestion::Report,
        "tap" | "bats" | "prove" | "busted" | "pgtap" => Ingestion::Tap,
        _ => Ingestion::Text,
    }
}

/// Build manifests whose change should invalidate discovery (deps/targets may
/// have shifted). Source-file edits don't appear here — those mark results
/// stale via the fs-watch and are picked up by an explicit refresh/run.
const FINGERPRINT_MANIFESTS: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "go.mod",
    "go.sum",
    "pyproject.toml",
    "pytest.ini",
    "tox.ini",
    "package.json",
    "pubspec.yaml",
    "mix.exs",
    "build.zig",
    "CMakeLists.txt",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "build.sbt",
    "deno.json",
    "deno.jsonc",
    "rebar.config",
    "dune-project",
    "gleam.toml",
    "flake.nix",
    "justfile",
];

/// A cheap, stable fingerprint of the worktree's build manifests (name + size +
/// mtime). Two equal fingerprints mean discovery can be safely reused without
/// re-spawning any subprocess. Reads metadata only — no file contents.
pub fn manifest_fingerprint(worktree: &Path) -> String {
    let mut parts = Vec::new();
    for name in FINGERPRINT_MANIFESTS {
        let Ok(meta) = std::fs::metadata(worktree.join(name)) else {
            continue;
        };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        parts.push(format!("{name}:{}:{mtime}", meta.len()));
    }
    parts.join("|")
}

pub fn detect_test_task(worktree: &Path, cfg: &Config) -> Option<TestTask> {
    configured_test_tasks(cfg)
        .into_iter()
        .next()
        .or_else(|| detect_fallback(worktree))
}

fn detect_fallback(worktree: &Path) -> Option<TestTask> {
    use crate::panel::Ingestion;
    let has = |f: &str| worktree.join(f).exists();

    if has_just_test(worktree) {
        return Some(TestTask::new("just test", "just test", "generic"));
    }
    if has("Cargo.toml") {
        // Prefer nextest (structured JSON + timing) when it's installed.
        if on_path("cargo-nextest") {
            // libtest-json is gated behind an experimental env flag in nextest;
            // the inline assignment is fine because we run via `sh -lc`.
            return Some(
                TestTask::new(
                    "cargo nextest",
                    "NEXTEST_EXPERIMENTAL_LIBTEST_JSON=1 \
                     cargo nextest run --message-format libtest-json",
                    "nextest",
                )
                .with_ingestion(Ingestion::Json),
            );
        }
        return Some(TestTask::new(
            "cargo test",
            "cargo test --workspace",
            "cargo-test",
        ));
    }
    if has("go.mod") {
        return Some(TestTask::new("go test", "go test ./...", "go-test"));
    }
    if has("pyproject.toml") || has("pytest.ini") || has("tox.ini") {
        return Some(TestTask::new("pytest", "pytest", "pytest"));
    }
    if has("pubspec.yaml") {
        let pubspec = std::fs::read_to_string(worktree.join("pubspec.yaml")).unwrap_or_default();
        let is_flutter = pubspec.contains("flutter:") || pubspec.contains("sdk: flutter");
        return Some(if is_flutter {
            TestTask::new("flutter test", "flutter test --reporter json", "flutter")
                .with_ingestion(Ingestion::Json)
        } else {
            TestTask::new("dart test", "dart test --reporter json", "dart")
                .with_ingestion(Ingestion::Json)
        });
    }
    if has("Package.swift") {
        return Some(TestTask::new("swift test", "swift test", "swift"));
    }
    if has("mix.exs") {
        return Some(TestTask::new("mix test", "mix test", "elixir"));
    }
    if has("CMakeLists.txt") {
        // CTest runs the suite; ctest's stdout is a stable per-test text format.
        return Some(TestTask::new("ctest", "ctest --output-on-failure", "ctest"));
    }
    // JVM / .NET: stdout is unusable, but each writes machine report files we
    // parse after the run (JUnit XML / TRX).
    if has("pom.xml") {
        return Some(
            TestTask::new("maven", "mvn -q test", "junit")
                .with_ingestion(Ingestion::Report)
                .with_report_glob("target/surefire-reports/*.xml"),
        );
    }
    if has("build.gradle") || has("build.gradle.kts") {
        return Some(
            TestTask::new("gradle", "gradle test", "junit")
                .with_ingestion(Ingestion::Report)
                .with_report_glob("build/test-results/**/*.xml"),
        );
    }
    if has("build.sbt") {
        return Some(
            TestTask::new("sbt", "sbt test", "junit")
                .with_ingestion(Ingestion::Report)
                .with_report_glob("target/test-reports/*.xml"),
        );
    }
    if has_dotnet_project(worktree) {
        return Some(
            TestTask::new(
                "dotnet test",
                "dotnet test --logger \"trx;LogFileName=tg.trx\"",
                "trx",
            )
            .with_ingestion(Ingestion::Report)
            .with_report_glob("TestResults/*.trx"),
        );
    }
    // Tier C — text scrapers / lighter integrations.
    if has("rebar.config") {
        return Some(TestTask::new("rebar3 eunit", "rebar3 eunit", "erlang"));
    }
    if has("build.zig") {
        return Some(TestTask::new("zig build test", "zig build test", "zig"));
    }
    if has(".rspec") {
        return Some(
            TestTask::new("rspec", "rspec --format json", "rspec").with_ingestion(Ingestion::Json),
        );
    }
    if has("phpunit.xml") || has("phpunit.xml.dist") {
        return Some(
            TestTask::new("phpunit", "phpunit --log-junit target/phpunit.xml", "junit")
                .with_ingestion(Ingestion::Report)
                .with_report_glob("target/phpunit.xml"),
        );
    }
    if has("Gemfile") {
        // No `.rspec` → assume minitest via rake (sparse text; synthetic result).
        return Some(TestTask::new("rake test", "rake test", "ruby"));
    }
    if has("dub.json") || has("dub.sdl") {
        return Some(TestTask::new("dub test", "dub test", "d"));
    }
    // TAP-emitting ecosystems (one parser covers them all).
    if has_test_file_ext(worktree, ".bats") {
        return Some(
            TestTask::new("bats", "bats --formatter tap .", "bats").with_ingestion(Ingestion::Tap),
        );
    }
    if has_test_file_ext(worktree, "_spec.lua") || has(".busted") {
        return Some(
            TestTask::new("busted", "busted -o TAP", "busted").with_ingestion(Ingestion::Tap),
        );
    }
    if has("cpanfile") || has("Makefile.PL") || has("dist.ini") || has_test_file_ext(worktree, ".t")
    {
        // prove -v echoes each test's raw TAP inline (plus a summary we ignore).
        return Some(TestTask::new("prove", "prove -v t/", "prove").with_ingestion(Ingestion::Tap));
    }
    // PowerShell / Pester → NUnit XML report on stdout.
    if has_test_file_ext(worktree, ".Tests.ps1") {
        return Some(
            TestTask::new(
                "pester",
                "pwsh -NoProfile -Command \"Invoke-Pester -CI -Output Minimal\"",
                "nunit",
            )
            .with_ingestion(Ingestion::Report)
            .with_report_glob("testResults.xml"),
        );
    }
    // OCaml / dune and Gleam: sparse text → synthetic result from exit code.
    if has("dune-project") {
        return Some(TestTask::new("dune test", "dune runtest", "ocaml"));
    }
    if has("gleam.toml") {
        return Some(TestTask::new("gleam test", "gleam test", "gleam"));
    }
    if has("deno.json") || has("deno.jsonc") {
        // deno writes a JUnit report to stdout (no file), parsed via the Report
        // path's stdout fallback.
        return Some(
            TestTask::new("deno test", "deno test --reporter junit", "junit")
                .with_ingestion(Ingestion::Report),
        );
    }
    if has("package.json") {
        let pkg = std::fs::read_to_string(worktree.join("package.json")).unwrap_or_default();
        if pkg.contains("vitest") {
            return Some(TestTask::new("vitest", "npm test -- --run", "vitest"));
        }
        if pkg.contains("jest") {
            return Some(TestTask::new("jest", "npm test -- --runInBand", "jest"));
        }
        return Some(TestTask::new("npm test", "npm test", "javascript"));
    }
    // Lowest priority: a pure-Nix repo with no language manifest. A polyglot
    // repo (e.g. Cargo.toml + flake.nix) still uses its language runner above.
    if has("flake.nix") {
        return Some(TestTask::new(
            "flake checks",
            "nix flake check -L",
            "nix-flake",
        ));
    }
    None
}

fn has_dotnet_project(worktree: &Path) -> bool {
    std::fs::read_dir(worktree)
        .map(|entries| {
            entries.flatten().any(|e| {
                e.path()
                    .extension()
                    .and_then(|s| s.to_str())
                    // C#, F#, and VB.NET project/solution files.
                    .map(|ext| matches!(ext, "sln" | "csproj" | "fsproj" | "vbproj"))
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false)
}

/// Whether any file under `worktree` (root + common test dirs) has `ext`.
fn has_test_file_ext(worktree: &Path, ext: &str) -> bool {
    for sub in ["", "test", "tests", "spec", "t"] {
        let dir = if sub.is_empty() {
            worktree.to_path_buf()
        } else {
            worktree.join(sub)
        };
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_file() && p.to_string_lossy().ends_with(ext) {
                    return true;
                }
            }
        }
    }
    false
}

fn has_just_test(worktree: &Path) -> bool {
    for name in ["justfile", "Justfile", ".justfile"] {
        let path = worktree.join(name);
        if let Ok(s) = std::fs::read_to_string(path)
            && s.lines().any(|line| {
                if line.chars().next().is_some_and(|ch| ch.is_whitespace()) {
                    return false;
                }
                let header = line.strip_prefix('@').unwrap_or(line);
                let Some(rest) = header.strip_prefix("test") else {
                    return false;
                };
                if rest.starts_with(':') {
                    return !rest.starts_with(":=");
                }
                if rest.chars().next().is_some_and(char::is_whitespace) {
                    let parameters = rest.trim_start();
                    return !parameters.starts_with("::=") && !parameters.starts_with(":=");
                }
                false
            })
        {
            return true;
        }
    }
    false
}

fn infer_matcher(command: &str) -> String {
    let cmd = command.to_ascii_lowercase();
    if cmd.contains("cargo") {
        "cargo-test"
    } else if cmd.contains("pytest") {
        "pytest"
    } else if cmd.contains("go test") {
        "go-test"
    } else if cmd.contains("vitest") {
        "vitest"
    } else if cmd.contains("jest") {
        "jest"
    } else {
        "generic"
    }
    .into()
}

/// Resolve the worktree placement before running a repository test task.
pub fn run_task_resolved(
    worktree: PathBuf,
    generation: u64,
    task: TestTask,
    limits: &LimitsConfig,
) -> TaskOutcome {
    let loc = match GitLoc::for_worktree_op(&worktree, "test run") {
        Ok(loc) => loc,
        Err(error) => return failed_test_run_outcome(worktree, generation, task, error),
    };
    run_task(worktree, &loc, generation, task, limits)
}

/// Resolve the worktree placement before discovering repository test targets.
pub fn discover_tests_resolved(
    worktree: PathBuf,
    generation: u64,
    task: TestTask,
    limits: &LimitsConfig,
) -> DiscoveryOutcome {
    let loc = match GitLoc::for_worktree_op(&worktree, "test discovery") {
        Ok(loc) => loc,
        Err(error) => return failed_test_discovery_outcome(worktree, generation, task, error),
    };
    discover_tests(worktree, &loc, generation, task, limits)
}

/// Resolve the worktree placement before running a job task.
pub(crate) fn run_job_resolved(
    worktree: PathBuf,
    generation: u64,
    task: TestTask,
    limits: &LimitsConfig,
    live: Option<JobLiveSink>,
) -> TaskOutcome {
    let loc = match GitLoc::for_worktree_op(&worktree, "job run") {
        Ok(loc) => loc,
        Err(error) => return failed_test_run_outcome(worktree, generation, task, error),
    };
    run_job(worktree, &loc, generation, task, limits, live)
}

pub fn run_task(
    worktree: PathBuf,
    loc: &GitLoc,
    generation: u64,
    task: TestTask,
    limits: &LimitsConfig,
) -> TaskOutcome {
    let label = (String::new(), task.name.clone());
    let mut outcome = run_task_in(
        worktree.clone(),
        loc,
        generation,
        task,
        limits,
        CapRun {
            slot: test_slot(&worktree),
            generation,
            timeout: secs_to_timeout(limits.test_timeout_secs),
            live: None,
            keep_end: false,
            label,
        },
    );
    if let RunEnd::TimedOut { secs } = outcome.end {
        outcome.stdout_stderr = format!(
            "test run exceeded {secs}s and was stopped\n{}",
            outcome.stdout_stderr
        );
    }
    outcome
}

pub(crate) fn run_job(
    worktree: PathBuf,
    loc: &GitLoc,
    generation: u64,
    task: TestTask,
    limits: &LimitsConfig,
    live: Option<JobLiveSink>,
) -> TaskOutcome {
    let slot = job_slot(&worktree, &task.name);
    let label = (worktree.to_string_lossy().into_owned(), task.name.clone());
    let mut outcome = run_task_in(
        worktree,
        loc,
        generation,
        task,
        limits,
        CapRun {
            slot,
            generation,
            timeout: secs_to_timeout(limits.test_timeout_secs),
            live,
            keep_end: true,
            label,
        },
    );
    match outcome.end {
        RunEnd::TimedOut { secs } => {
            outcome.stdout_stderr = format!(
                "job exceeded {secs}s ([limits] test_timeout_secs) and was stopped\n{}",
                outcome.stdout_stderr
            );
        }
        RunEnd::Stopped => {
            outcome.stdout_stderr = format!("stopped by user\n{}", outcome.stdout_stderr);
        }
        RunEnd::Exited => {}
    }
    outcome
}

pub(crate) fn job_outcome_is_stale(
    latest_generation: Option<u64>,
    outcome_generation: u64,
) -> bool {
    latest_generation.is_some_and(|latest| outcome_generation < latest)
}

pub(crate) fn apply_job_live(
    runs: &mut HashMap<String, crate::panel::TaskRunRecord>,
    latest: &HashMap<String, u64>,
    active_wt: &str,
    msg: JobLive,
) -> bool {
    if latest.get(&msg.name) != Some(&msg.generation)
        || (!active_wt.is_empty() && active_wt != msg.worktree.as_str())
        || !runs.get(&msg.name).is_some_and(|run| run.running)
    {
        return false;
    }
    let Some(run) = runs.get_mut(&msg.name) else {
        return false;
    };
    if run.output_tail == msg.tail {
        return false;
    }
    run.output_tail = msg.tail;
    true
}

fn run_task_in(
    worktree: PathBuf,
    loc: &GitLoc,
    generation: u64,
    task: TestTask,
    limits: &LimitsConfig,
    run: CapRun,
) -> TaskOutcome {
    let started = Instant::now();
    let started_at = SystemTime::now();
    let out = run_capped(&task.command, loc, &worktree, limits, run);
    let end = if out.timed_out {
        RunEnd::TimedOut {
            secs: limits.test_timeout_secs,
        }
    } else if out.stopped {
        RunEnd::Stopped
    } else {
        RunEnd::Exited
    };
    let exit_code = if out.timed_out {
        Some(124)
    } else {
        out.exit_code
    };
    let report_nodes = report_nodes_for_outcome(&task, &worktree, exit_code, started_at);
    TaskOutcome {
        worktree: worktree.to_string_lossy().into_owned(),
        generation,
        task,
        // A timeout kill is a failure, not a clean exit.
        exit_code,
        duration_ms: started.elapsed().as_millis(),
        truncated: out.truncated,
        stdout_stderr: out.text,
        stdout: out.stdout,
        report_nodes,
        end,
    }
}

/// Report-file results for a finished run, read on the blocking worker so the
/// event loop never touches report files. `None` when the task does not ingest
/// report files; empty when the run has no exit status (it never finished), and
/// otherwise only reports written since the run started.
fn report_nodes_for_outcome(
    task: &TestTask,
    worktree: &Path,
    exit_code: Option<i32>,
    started_at: SystemTime,
) -> Option<Vec<TestNode>> {
    match (&task.ingestion, &task.report_glob) {
        (panel::Ingestion::Report, Some(glob)) => Some(if exit_code.is_none() {
            Vec::new()
        } else {
            crate::testkit::report::parse_glob_since(worktree, glob, started_at)
        }),
        _ => None,
    }
}

pub(crate) fn job_status_line(name: &str, end: RunEnd, exit: i32, elapsed_s: f64) -> String {
    match end {
        RunEnd::Exited if exit == 0 => format!("Task '{name}' done in {elapsed_s:.1}s"),
        RunEnd::Exited => format!("Task '{name}' failed (exit {exit}) in {elapsed_s:.1}s"),
        RunEnd::TimedOut { secs } => format!("Task '{name}' timed out after {secs}s"),
        RunEnd::Stopped => format!("Task '{name}' stopped after {elapsed_s:.1}s"),
    }
}

/// A no-compile source scan for one ecosystem: file globs to search and the
/// regexes that mark a test declaration. The matched name is pulled out by
/// [`extract_test_name`], so a single extractor serves every language.
struct ScanRule {
    globs: &'static [&'static str],
    /// Patterns use POSIX classes (`[[:space:]]`, `[[:alnum:]_]`) so the same
    /// string works for both ripgrep (Rust regex) and the GNU `grep -E`
    /// fallback.
    patterns: &'static [&'static str],
}

/// The ripgrep source-scan ruleset, keyed by matcher. This is the general form
/// of the cargo `metadata` fix: enumerate tests by reading source — no compile,
/// no build lock — for toolchains that would otherwise compile to list (Go,
/// Swift) or that had no discovery at all (JS, Elixir, Zig, Ruby).
fn scan_rule(matcher: &str) -> Option<ScanRule> {
    let rule = match matcher {
        "go-test" => ScanRule {
            globs: &["*_test.go"],
            patterns: &["^[[:space:]]*func[[:space:]]+(Test|Benchmark|Fuzz|Example)[[:alnum:]_]*"],
        },
        "swift" => ScanRule {
            globs: &["*Tests.swift", "*Test.swift"],
            patterns: &["func[[:space:]]+test[[:alnum:]_]*[[:space:]]*\\("],
        },
        "jest" | "vitest" | "javascript" => ScanRule {
            globs: &[
                "*.test.js",
                "*.test.ts",
                "*.test.jsx",
                "*.test.tsx",
                "*.test.mjs",
                "*.spec.js",
                "*.spec.ts",
                "*.spec.jsx",
                "*.spec.tsx",
            ],
            patterns: &["\\b(it|test)[[:space:]]*\\([[:space:]]*[\"'`]"],
        },
        "elixir" => ScanRule {
            globs: &["*_test.exs", "*_test.ex"],
            patterns: &["^[[:space:]]*test[[:space:]]+\""],
        },
        "zig" => ScanRule {
            globs: &["*.zig"],
            patterns: &["^[[:space:]]*test[[:space:]]+\""],
        },
        "ruby" | "rspec" => ScanRule {
            globs: &["*_spec.rb", "*_test.rb"],
            patterns: &[
                "^[[:space:]]*it[[:space:]]+[\"']",
                "^[[:space:]]*def[[:space:]]+test_[[:alnum:]_]*",
            ],
        },
        _ => return None,
    };
    Some(rule)
}

/// Build the argv for a source scan: ripgrep when available (respects
/// `.gitignore`, fast), else a GNU `grep -rnE` fallback. Both emit
/// `path:line:text` so [`parse_scan_output`] is backend-agnostic.
fn build_scan_argv(rule: &ScanRule) -> Vec<String> {
    let mut argv: Vec<String> = Vec::new();
    if on_path("rg") {
        argv.extend(
            [
                "rg",
                "--no-heading",
                "--line-number",
                "--no-messages",
                "--color=never",
            ]
            .map(String::from),
        );
        for g in rule.globs {
            argv.push("-g".into());
            argv.push((*g).into());
        }
        for p in rule.patterns {
            argv.push("-e".into());
            argv.push((*p).into());
        }
        argv.push(".".into());
    } else {
        argv.extend(["grep", "-rnE"].map(String::from));
        for g in rule.globs {
            argv.push(format!("--include={g}"));
        }
        for p in rule.patterns {
            argv.push("-e".into());
            argv.push((*p).into());
        }
        argv.push(".".into());
    }
    argv
}

/// Pull a test name out of one matched source line. Handles both declaration
/// shapes with no per-language config: `<keyword> <ident>` (Go `func`, Python
/// `def`/`class`, Swift `func`, …) and `<keyword> "name"` / `it('name')`
/// (Elixir/Zig `test "…"`, JS `it`/`test`). Tries the identifier form first,
/// then the quoted form.
fn extract_test_name(line: &str) -> Option<String> {
    const KEYWORDS: &[&str] = &["func", "def", "class", "function", "fn", "sub"];
    // `<keyword> <ident>` — the token right after a declaration keyword.
    let toks: Vec<&str> = line
        .split(|c: char| c.is_whitespace() || c == '(')
        .filter(|t| !t.is_empty())
        .collect();
    for (i, t) in toks.iter().enumerate() {
        if KEYWORDS.contains(t)
            && let Some(raw) = toks.get(i + 1)
        {
            let name: String = raw
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if !name.is_empty() {
                return Some(name);
            }
        }
    }
    // `<keyword> "name"` / `it('name')` — the first quoted string on the line.
    let first_quote = ['"', '\'', '`']
        .iter()
        .filter_map(|q| line.find(*q).map(|i| (i, *q)))
        .min_by_key(|(i, _)| *i)?;
    let (start, q) = first_quote;
    let rest = &line[start + 1..];
    let end = rest.find(q)?;
    let name = &rest[..end];
    (!name.is_empty()).then(|| name.to_string())
}

/// Parse `path:line:text` scan output into jumpable placeholder nodes (grouped
/// by file, superseded by a real run).
fn parse_scan_output(text: &str) -> Vec<TestNode> {
    let mut seen = std::collections::BTreeSet::new();
    let mut nodes = Vec::new();
    for line in text.lines() {
        let mut it = line.splitn(3, ':');
        let (Some(path), Some(lineno), Some(rest)) = (it.next(), it.next(), it.next()) else {
            continue;
        };
        let Ok(lineno) = lineno.parse::<usize>() else {
            continue;
        };
        let Some(name) = extract_test_name(rest) else {
            continue;
        };
        let path = path.trim_start_matches("./").to_string();
        let id = format!("{path}::{name}");
        if !seen.insert(id.clone()) {
            continue;
        }
        nodes.push(TestNode {
            id,
            label: name,
            depth: 0,
            kind: TestNodeKind::Test,
            state: TestState::Unknown,
            location: Some(TestLocation {
                path,
                line: lineno,
                column: None,
            }),
            message: None,
            placeholder: true,
        });
    }
    panel::tree_from_flat_tests(nodes)
}

pub fn discover_tests(
    worktree: PathBuf,
    loc: &GitLoc,
    generation: u64,
    task: TestTask,
    limits: &LimitsConfig,
) -> DiscoveryOutcome {
    let wt = worktree.to_string_lossy().into_owned();
    let slot = format!("{}:disc", worktree.display());
    let timeout = secs_to_timeout(limits.discover_timeout_secs);

    // Source-scan ecosystems (no compile, no build lock): grep source for test
    // declarations. Local worktrees scan in-process via fff (no subprocess);
    // remote/provider worktrees keep the rg/grep-over-transport path since their
    // files are not on this host.
    if let Some(rule) = scan_rule(task.matcher.as_str()) {
        if matches!(loc, GitLoc::Local(_)) {
            // ~parity with the old `--max-count`-less scan: cap generously.
            const SCAN_LIMIT: usize = 10_000;
            let text = crate::fff_backend::scan(&worktree, rule.globs, rule.patterns, SCAN_LIMIT);
            return DiscoveryOutcome {
                worktree: wt,
                generation,
                task,
                nodes: parse_scan_output(&text),
                error: None,
            };
        }
        let scanner_argv = build_scan_argv(&rule);
        let argv = if loc.is_remote() {
            let mut argv = vec![
                "sh".to_string(),
                "-c".to_string(),
                format!(
                    "printf '%s\\n' {}; exec \"$@\"",
                    thegn_core::util::sh_quote(REMOTE_SCAN_STARTED.trim())
                ),
                "thegn-remote-scan".to_string(),
            ];
            argv.extend(scanner_argv);
            argv
        } else {
            scanner_argv
        };
        let mut out = run_capped_argv(
            &argv,
            loc,
            &worktree,
            limits,
            CapRun {
                slot: slot.clone(),
                generation,
                timeout,
                live: None,
                keep_end: false,
                label: (wt.clone(), task.name.clone()),
            },
        );
        if out.timed_out {
            return DiscoveryOutcome {
                worktree: wt,
                generation,
                task,
                nodes: Vec::new(),
                error: Some(format!(
                    "test discovery timed out after {}s",
                    limits.discover_timeout_secs
                )),
            };
        }
        let started = !loc.is_remote() || out.text.contains(REMOTE_SCAN_STARTED);
        out.text = out.text.replace(REMOTE_SCAN_STARTED, "");
        let nodes = parse_scan_output(&out.text);
        return scan_discovery_outcome(wt, generation, task, nodes, &out, started);
    }

    // Cargo: enumerate test *targets* from `cargo metadata`. This reads only the
    // manifests — no compile, no build-directory lock — so discovery is instant
    // regardless of build state. Per-test results fill in on the first run.
    let command = if matches!(task.matcher.as_str(), "cargo-test" | "nextest") {
        "cargo metadata --no-deps --format-version 1"
    } else if let Some(c) = discovery_command(&task) {
        c
    } else {
        return DiscoveryOutcome {
            worktree: wt,
            generation,
            task,
            nodes: Vec::new(),
            error: Some("target discovery is not available for this test command".into()),
        };
    };

    let out = run_capped(
        command,
        loc,
        &worktree,
        limits,
        CapRun {
            slot,
            generation,
            timeout,
            live: None,
            keep_end: false,
            label: (wt.clone(), task.name.clone()),
        },
    );
    if out.timed_out {
        return DiscoveryOutcome {
            worktree: wt,
            generation,
            task,
            nodes: Vec::new(),
            error: Some(format!(
                "test discovery timed out after {}s — another build may be holding the cargo lock",
                limits.discover_timeout_secs
            )),
        };
    }
    if out.exit_code == Some(0) {
        let nodes = match task.matcher.as_str() {
            "cargo-test" | "nextest" => parse_cargo_metadata_targets(&out.text),
            "nix-flake" => crate::testkit::json::parse_nix_flake_show(&out.text),
            _ => discovery_output_to_nodes(&task.matcher, &out.text),
        };
        DiscoveryOutcome {
            worktree: wt,
            generation,
            task,
            nodes,
            error: None,
        }
    } else {
        DiscoveryOutcome {
            worktree: wt,
            generation,
            task,
            nodes: Vec::new(),
            error: Some(out.text.trim().chars().take(200).collect()),
        }
    }
}

/// The discovery error for a remote rg/grep source scan that found nothing.
/// Exit 0 (matches) and 1 (no matches) are both clean for rg and grep; no exit
/// code (the scan never spawned, was signalled, or remote setup failed) or 2+
/// (a scanner error such as a missing tool) is shown instead of an empty tree.
/// A scan that still produced nodes keeps them.
const REMOTE_SCAN_STARTED: &str = "__THEGN_REMOTE_SCAN_STARTED__\n";

fn scan_discovery_outcome(
    worktree: String,
    generation: u64,
    task: TestTask,
    nodes: Vec<TestNode>,
    out: &CapOutput,
    started: bool,
) -> DiscoveryOutcome {
    let error = scan_failure(out, nodes.is_empty(), started);
    DiscoveryOutcome {
        worktree,
        generation,
        task,
        nodes,
        error,
    }
}

fn scan_failure(out: &CapOutput, no_nodes: bool, started: bool) -> Option<String> {
    let clean = out.exit_code == Some(0) || (out.exit_code == Some(1) && started);
    (!clean && no_nodes).then(|| {
        let detail: String = out.text.trim().chars().take(200).collect();
        if detail.is_empty() {
            match out.exit_code {
                Some(code) => format!("test source scan failed (exit {code})"),
                None => "test source scan did not complete".to_string(),
            }
        } else {
            detail
        }
    })
}

/// Parse `cargo metadata --no-deps` JSON into one placeholder node per testable
/// target (libs, bins, and integration tests). Granularity is target-level: the
/// individual `#[test]` functions are populated by an actual run. Nodes are
/// grouped by package and carry the target's source file so "open" jumps there.
fn parse_cargo_metadata_targets(json: &str) -> Vec<TestNode> {
    let Ok(root) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    let Some(packages) = root.get("packages").and_then(|p| p.as_array()) else {
        return Vec::new();
    };
    let mut nodes = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for pkg in packages {
        let pkg_name = pkg.get("name").and_then(|n| n.as_str()).unwrap_or("crate");
        let Some(targets) = pkg.get("targets").and_then(|t| t.as_array()) else {
            continue;
        };
        for target in targets {
            // `test: true` marks targets that produce a test binary (lib, bin,
            // and `[[test]]` integration targets); examples/benches are false.
            if !target
                .get("test")
                .and_then(|t| t.as_bool())
                .unwrap_or(false)
            {
                continue;
            }
            let tname = target.get("name").and_then(|n| n.as_str()).unwrap_or("");
            let kind = target
                .get("kind")
                .and_then(|k| k.as_array())
                .and_then(|a| a.first())
                .and_then(|k| k.as_str())
                .unwrap_or("test");
            // Group by package; label distinguishes the target within it.
            let label = if kind == "lib" || tname == pkg_name {
                format!("{kind} tests")
            } else {
                tname.to_string()
            };
            let id = format!("{pkg_name}::{label}");
            if !seen.insert(id.clone()) {
                continue;
            }
            let location = target
                .get("src_path")
                .and_then(|p| p.as_str())
                .map(|p| TestLocation {
                    path: p.to_string(),
                    line: 1,
                    column: None,
                });
            nodes.push(TestNode {
                id,
                label,
                depth: 0,
                kind: TestNodeKind::Test,
                state: TestState::Unknown,
                location,
                message: None,
                placeholder: true,
            });
        }
    }
    panel::tree_from_flat_tests(nodes)
}

fn discovery_command(task: &TestTask) -> Option<&'static str> {
    match task.matcher.as_str() {
        // NB: cargo (`cargo-test`/`nextest`) is handled in `discover_tests` via
        // `cargo metadata`, and the source-scan ecosystems (go, swift, js,
        // elixir, zig, ruby) via `scan_rule` — both no-compile, before here.
        // pytest collection imports modules but neither compiles nor locks.
        "pytest" => Some("pytest --collect-only -q"),
        // `ctest -N` ("show only") prints `Test #N: name` without running.
        "ctest" => Some("ctest -N"),
        // Enumerate flake checks as targets (JSON, parsed specially).
        "nix-flake" => Some("nix flake show --json"),
        _ => None,
    }
}

fn discovery_output_to_nodes(matcher: &str, text: &str) -> Vec<TestNode> {
    let mut seen = std::collections::BTreeSet::new();
    let mut nodes = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let Some(name) = discovery_test_name(matcher, line) else {
            continue;
        };
        if !seen.insert(name.clone()) {
            continue;
        }
        nodes.push(TestNode {
            id: name.clone(),
            label: name,
            depth: 0,
            kind: TestNodeKind::Test,
            state: TestState::Unknown,
            location: None,
            message: None,
            placeholder: false,
        });
    }
    panel::tree_from_flat_tests(nodes)
}

/// Pull one test target name out of a discovery line, or `None` for headers and
/// summaries. Each framework's `--list`/`--collect-only` format differs.
fn discovery_test_name(matcher: &str, line: &str) -> Option<String> {
    match matcher {
        // `cargo test -- --list` prints `path::to::test: test` (and `…: benchmark`),
        // plus `N tests, M benchmarks` summaries and blank lines.
        "cargo-test" | "nextest" => line
            .strip_suffix(": test")
            .or_else(|| line.strip_suffix(": benchmark"))
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty()),
        // `swift test --list-tests` prints `Suite/testMethod` per line.
        "swift" => (line.contains('/') && !line.contains(' ')).then(|| line.to_string()),
        // `ctest -N` prints `  Test #3: suite.name`; ignore the `Total Tests` line.
        "ctest" => line
            .split_once(':')
            .filter(|(head, _)| head.trim_start().starts_with("Test #"))
            .map(|(_, name)| name.trim().to_string())
            .filter(|n| !n.is_empty()),
        // `go test -list` prints one bare test name per line plus `ok …`/`?  …`
        // build/result lines.
        "go-test" => {
            let first = line.split_whitespace().next().unwrap_or("");
            (first.starts_with("Test")
                || first.starts_with("Benchmark")
                || first.starts_with("Example"))
            .then(|| first.to_string())
        }
        // `pytest --collect-only -q` prints `path::Class::test` node ids and a
        // trailing `N tests collected` summary.
        "pytest" => (line.contains("::") && !line.contains(" collected")).then(|| line.to_string()),
        _ => None,
    }
}

pub fn parse_task_outcome(outcome: &TaskOutcome) -> Vec<TestNode> {
    use crate::panel::Ingestion;
    // Structured ingestion is preferred where the runner provides it; text
    // scraping is the fragile fallback. Report files were already read on the
    // blocking worker and are carried on the outcome as parsed nodes.
    if outcome.task.ingestion == Ingestion::Json {
        let nodes = crate::testkit::json::parse(&outcome.task.matcher, &outcome.stdout);
        if !nodes.is_empty() {
            return nodes;
        }
        // Fall through to the synthetic single-node result below on empty JSON
        // (e.g. the runner failed before emitting any events).
    }
    if outcome.task.ingestion == Ingestion::Tap {
        let nodes = crate::testkit::tap::parse(&outcome.stdout);
        if !nodes.is_empty() {
            return nodes;
        }
        // No TAP lines parsed: fall through to the synthetic node.
    }
    if outcome.task.ingestion == Ingestion::Report {
        // File-based report (Maven/Gradle/sbt/.NET/PHP) when a glob is set;
        // otherwise the runner wrote the report to stdout (e.g. deno --reporter
        // junit), so parse the captured output directly.
        let nodes = match (&outcome.task.report_glob, &outcome.report_nodes) {
            (Some(_), Some(nodes)) => nodes.clone(),
            (Some(_), None) => Vec::new(),
            (None, _) => crate::testkit::report::parse_report(&outcome.stdout),
        };
        if !nodes.is_empty() {
            return nodes;
        }
        // No report (build failed before producing one): fall through to the
        // synthetic node so the user still sees the failure.
    }
    let mut nodes = panel::parse_test_output(&outcome.stdout_stderr);
    if nodes.is_empty() {
        let state = if outcome.exit_code == Some(0) {
            TestState::Pass
        } else {
            TestState::Fail
        };
        nodes.push(TestNode {
            id: outcome.task.name.clone(),
            label: outcome.task.name.clone(),
            depth: 0,
            kind: TestNodeKind::Test,
            state,
            location: first_location(&outcome.stdout_stderr),
            message: panel::first_failure_message(&outcome.stdout_stderr),
            placeholder: false,
        });
    }
    panel::tree_from_flat_tests(nodes)
}

fn first_location(output: &str) -> Option<TestLocation> {
    panel::extract_locations(output).into_iter().next()
}

/// A one-line, copyable debug-launch descriptor for the selected test. This is
/// the handoff shape a future DAP client (AQ 525–528) consumes; today it just
/// surfaces the exact command a user could run under a debugger. Pure/testable.
pub fn dap_launch_descriptor(task: &TestTask, target_id: &str) -> String {
    let runner = task.command.split_whitespace().next().unwrap_or("test");
    match task.matcher.as_str() {
        "cargo-test" | "nextest" => {
            format!("debug: cargo test {target_id} (adapter: codelldb)")
        }
        "pytest" => format!("debug: pytest {target_id} (adapter: debugpy)"),
        "go-test" => format!("debug: dlv test -run {target_id} (adapter: delve)"),
        _ => format!("debug: {runner} {target_id} (adapter: tbd)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn private_temp_dir() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("thegn-task-runner-")
            .tempdir()
            .unwrap()
    }

    fn temp_dir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("tg-task-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn executor_validation_jobs_use_the_sealed_environment() {
        let mut validation = Command::new("true");
        validation.env("FOO_API_TOKEN", "sentinel");
        scrub_credentials(&mut validation, "validate:test", false);
        assert!(
            validation
                .get_envs()
                .all(|(key, _)| { key != std::ffi::OsStr::new("FOO_API_TOKEN") })
        );
        let mut user_job = Command::new("true");
        user_job.env("FOO_API_TOKEN", "sentinel");
        scrub_credentials(&mut user_job, "test", false);
        assert!(user_job.get_envs().any(|(key, value)| {
            key == std::ffi::OsStr::new("FOO_API_TOKEN") && value.is_some()
        }));
        let mut remote = Command::new("true");
        remote.env("FOO_API_TOKEN", "sentinel");
        scrub_credentials(&mut remote, "validate:test", true);
        assert!(
            remote.get_envs().any(|(key, value)| {
                key == std::ffi::OsStr::new("FOO_API_TOKEN") && value.is_some()
            }),
            "remote transport keeps its env"
        );
    }

    #[test]
    fn capped_validation_scope_keeps_bus_for_client_and_unsets_payload() {
        let inner = vec![
            "sh".to_string(),
            "-c".to_string(),
            "printf payload".to_string(),
        ];
        let limits = LimitsConfig {
            test_cpu_quota: "150%".into(),
            test_mem_max: "4G".into(),
            ..uncapped()
        };
        let argv = wrap_capped(&inner, &limits, CapBackend::Systemd);
        let argv = wrap_scope_bus_for_task(
            argv,
            Some("/runtime/test"),
            Some("unix:path=/runtime/test/bus"),
        );
        let mut command = Command::new(&argv[0]);
        command.args(&argv[1..]);
        scrub_credentials(&mut command, "validate:test", false);

        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(command.get_program(), "env");
        assert_eq!(
            &args[..3],
            [
                "XDG_RUNTIME_DIR=/runtime/test",
                "DBUS_SESSION_BUS_ADDRESS=unix:path=/runtime/test/bus",
                "systemd-run"
            ]
        );
        let separator = args.iter().position(|arg| arg == "--").unwrap();
        assert!(args[..separator].contains(&"--unsetenv=XDG_RUNTIME_DIR".into()));
        assert!(args[..separator].contains(&"--unsetenv=DBUS_SESSION_BUS_ADDRESS".into()));
        assert_eq!(&args[separator + 1..], &inner);
        assert!(command.get_envs().all(|(key, _)| {
            key != std::ffi::OsStr::new("XDG_RUNTIME_DIR")
                && key != std::ffi::OsStr::new("DBUS_SESSION_BUS_ADDRESS")
        }));
    }

    #[test]
    fn build_capped_command_scrubs_git_env_and_sets_cwd() {
        // A user job must run with a clean git environment so its own git calls
        // (e.g. a test suite) can't be misdirected at thegn's repo by an
        // inherited GIT_DIR/GIT_INDEX_FILE. `env_remove` shows up in get_envs as
        // (key, None). Thread-safe: inspects the Command, never mutates env.
        let wt = temp_dir("capped-cmd");
        let cmd = build_capped_command(
            &["true".to_string()],
            &wt,
            &thegn_core::config::LimitsConfig::default(),
        );
        let removed: std::collections::HashSet<&std::ffi::OsStr> = cmd
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k)
            .collect();
        for var in thegn_core::util::GIT_ENV_VARS {
            assert!(
                removed.contains(std::ffi::OsStr::new(var)),
                "capped job command must scrub {var}"
            );
        }
        assert_eq!(cmd.get_current_dir(), Some(wt.as_path()));
        let _ = std::fs::remove_dir_all(&wt); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    /// Caps fully disabled → runs bare, so e2e is deterministic and doesn't
    /// depend on systemd-run/nice being present in the test sandbox.
    fn uncapped() -> LimitsConfig {
        LimitsConfig {
            test_cpu_quota: String::new(),
            test_mem_max: String::new(),
            test_nice: 0,
            test_max_parallel: 1,
            ..LimitsConfig::default()
        }
    }

    #[test]
    fn task_command_routes_remote_through_env_and_local_directly() {
        let inner = vec!["sh".to_string(), "-c".to_string(), "cargo test".to_string()];
        // Provider loc → the command runs IN the env via the control prefix,
        // cd'd into the worktree (no host cap wrapper).
        let prov = GitLoc::provider(
            vec!["sprite".into(), "exec".into(), "--".into()],
            "/workspace",
        );
        let cmd = task_command(
            &prov,
            &inner,
            std::path::Path::new("/ignored"),
            &uncapped(),
            false,
        );
        assert_eq!(cmd.get_program().to_string_lossy(), "sprite");
        let joined: String = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            joined.contains("cd /workspace &&"),
            "cd into env workdir: {joined}"
        );
        assert!(
            joined.contains("cargo test"),
            "carries the command: {joined}"
        );

        // Local loc → run directly on the host at the worktree cwd (uncapped ⇒
        // the program is the inner argv[0], not a transport).
        let wt = temp_dir("task-cmd-local");
        let local = GitLoc::Local(wt.clone());
        let cmd = task_command(&local, &inner, &wt, &uncapped(), false);
        assert_eq!(cmd.get_program().to_string_lossy(), "sh");
        let _ = std::fs::remove_dir_all(&wt); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn palette_task_line_quotes_cwd_and_args() {
        // Regression (THE-3535): the Tasks-mode palette wrote
        // `cd my dir && cmd` unquoted into the pane's shell.
        let mut task = Task {
            name: "t".into(),
            command: "cargo test".into(),
            args: vec!["--features".into(), "a b".into(), "$(id)".into()],
            cwd: Some("my dir; $(touch pwned)".into()),
            env: Default::default(),
            kind: TaskKind::Custom,
            matcher: None,
            scope: None,
        };
        assert_eq!(
            palette_task_line(&task).as_deref(),
            Some("cd 'my dir; $(touch pwned)' && cargo test --features 'a b' '$(id)'\n")
        );
        task.cwd = Some("bad\ncwd".into());
        assert_eq!(palette_task_line(&task), None);
        task.cwd = None;
        task.args = vec!["bad\u{1b}arg".into()];
        assert_eq!(palette_task_line(&task), None);
        task.cwd = Some(String::new());
        task.args = vec!["plain".into()];
        assert_eq!(
            palette_task_line(&task).as_deref(),
            Some("cargo test plain\n")
        );
        task.cwd = None;
        assert_eq!(
            palette_task_line(&task).as_deref(),
            Some("cargo test plain\n")
        );
    }

    #[test]
    fn configured_test_task_beats_manifest_fallback() {
        let wt = temp_dir("configured");
        std::fs::write(
            wt.join("Cargo.toml"),
            "[package]\nname='x'\nversion='0.1.0'",
        )
        .unwrap();
        let mut cfg = Config::default();
        cfg.tasks.push(Task {
            name: "unit".into(),
            command: "just".into(),
            args: vec!["unit".into()],
            cwd: None,
            env: Default::default(),
            kind: TaskKind::Test,
            matcher: Some("cargo-test".into()),
            scope: None,
        });
        let task = detect_test_task(&wt, &cfg).unwrap();
        assert_eq!(task.name, "unit");
        assert_eq!(task.command, "just unit");
        let _ = std::fs::remove_dir_all(wt); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn detects_tier_a_manifests_with_right_matcher_and_ingestion() {
        use crate::panel::Ingestion;
        let cases: &[(&str, &str, &str, Ingestion)] = &[
            ("pubspec.yaml", "name: x\n", "dart", Ingestion::Json),
            (
                "pubspec.yaml",
                "name: x\ndependencies:\n  flutter:\n    sdk: flutter\n",
                "flutter",
                Ingestion::Json,
            ),
            (
                "Package.swift",
                "// swift-tools-version:5.9\n",
                "swift",
                Ingestion::Text,
            ),
            (
                "mix.exs",
                "defmodule X do\nend\n",
                "elixir",
                Ingestion::Text,
            ),
            ("CMakeLists.txt", "project(x)\n", "ctest", Ingestion::Text),
            ("pom.xml", "<project/>\n", "junit", Ingestion::Report),
            (
                "build.gradle.kts",
                "plugins {}\n",
                "junit",
                Ingestion::Report,
            ),
            ("build.sbt", "name := \"x\"\n", "junit", Ingestion::Report),
            (
                "rebar.config",
                "{erl_opts, []}.\n",
                "erlang",
                Ingestion::Text,
            ),
            (
                "build.zig",
                "pub fn build() void {}\n",
                "zig",
                Ingestion::Text,
            ),
            (
                ".rspec",
                "--require spec_helper\n",
                "rspec",
                Ingestion::Json,
            ),
            ("phpunit.xml", "<phpunit/>\n", "junit", Ingestion::Report),
            ("dub.json", "{\"name\":\"x\"}\n", "d", Ingestion::Text),
            ("deno.json", "{}\n", "junit", Ingestion::Report),
            (
                "dune-project",
                "(lang dune 3.0)\n",
                "ocaml",
                Ingestion::Text,
            ),
            ("gleam.toml", "name = \"x\"\n", "gleam", Ingestion::Text),
        ];
        for (file, body, matcher, ingestion) in cases {
            let wt = temp_dir(&format!("detect-{}-{}", matcher, file.replace('.', "_")));
            std::fs::write(wt.join(file), body).unwrap();
            let task = detect_test_task(&wt, &Config::default()).unwrap();
            assert_eq!(&task.matcher, matcher, "matcher for {file}");
            assert_eq!(task.ingestion, *ingestion, "ingestion for {file}");
            let _ = std::fs::remove_dir_all(wt); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
        }
    }

    #[test]
    fn detects_file_scan_ecosystems_with_tap_where_possible() {
        use crate::panel::Ingestion;
        // (file under a test dir, matcher, ingestion)
        let cases: &[(&str, &str, Ingestion)] = &[
            ("test/calc.bats", "bats", Ingestion::Tap),
            ("spec/calc_spec.lua", "busted", Ingestion::Tap),
            ("t/basic.t", "prove", Ingestion::Tap),
            ("Calc.Tests.ps1", "nunit", Ingestion::Report),
            ("App.fsproj", "trx", Ingestion::Report),
        ];
        for (rel, matcher, ingestion) in cases {
            let wt = temp_dir(&format!("fscan-{matcher}"));
            let p = wt.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "x").unwrap();
            let task = detect_test_task(&wt, &Config::default()).unwrap();
            assert_eq!(&task.matcher, matcher, "matcher for {rel}");
            assert_eq!(task.ingestion, *ingestion, "ingestion for {rel}");
            let _ = std::fs::remove_dir_all(wt); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
        }
    }

    #[test]
    fn flake_nix_is_lowest_priority_and_polyglot_prefers_language() {
        // Pure-nix repo → flake checks.
        let nixonly = temp_dir("nixonly");
        std::fs::write(nixonly.join("flake.nix"), "{ outputs = _: {}; }\n").unwrap();
        assert_eq!(
            detect_test_task(&nixonly, &Config::default())
                .unwrap()
                .matcher,
            "nix-flake"
        );
        let _ = std::fs::remove_dir_all(nixonly); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller

        // Cargo + flake → the language runner wins (cargo/nextest), not nix.
        let poly = temp_dir("polyglot");
        std::fs::write(poly.join("flake.nix"), "{ outputs = _: {}; }\n").unwrap();
        std::fs::write(
            poly.join("Cargo.toml"),
            "[package]\nname='x'\nversion='0.1.0'",
        )
        .unwrap();
        let m = detect_test_task(&poly, &Config::default()).unwrap().matcher;
        assert!(matches!(m.as_str(), "cargo-test" | "nextest"), "got {m}");
        let _ = std::fs::remove_dir_all(poly); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn cargo_manifest_fallback_detects_test_task() {
        let wt = temp_dir("cargo");
        std::fs::write(
            wt.join("Cargo.toml"),
            "[package]\nname='x'\nversion='0.1.0'",
        )
        .unwrap();
        let task = detect_test_task(&wt, &Config::default()).unwrap();
        // nextest is preferred when installed; otherwise plain cargo test.
        assert!(
            matches!(task.matcher.as_str(), "cargo-test" | "nextest"),
            "matcher was {}",
            task.matcher
        );
        assert!(task.command.contains("cargo"));
        let _ = std::fs::remove_dir_all(wt); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn parse_outcome_falls_back_to_command_result() {
        let outcome = TaskOutcome {
            worktree: "/tmp/wt".into(),
            generation: 1,
            task: TestTask::new("unit", "false", "generic"),
            exit_code: Some(1),
            duration_ms: 1,
            truncated: false,
            stdout_stderr: "error at src/lib.rs:7:1".into(),
            stdout: String::new(),
            report_nodes: None,
            end: RunEnd::Exited,
        };
        let nodes = parse_task_outcome(&outcome);
        assert!(nodes.iter().any(|n| n.state == TestState::Fail));
    }

    fn on_path(bin: &str) -> bool {
        std::env::var_os("PATH")
            .map(|p| {
                std::env::split_paths(&p).any(|d| {
                    let f = d.join(bin);
                    f.is_file()
                })
            })
            .unwrap_or(false)
    }

    // test code: fixture setup, never on the event loop.
    #[expect(clippy::disallowed_methods)]
    fn git_init(dir: &Path) {
        // `git -C dir init` with GIT_DIR/GIT_WORK_TREE/etc. scrubbed: a raw
        // `git init <dir>` inheriting a commit hook's GIT_WORK_TREE writes
        // core.worktree into the OUTER repo's shared config (the pollution bug).
        let _ = thegn_core::util::git_cmd(dir) // best-effort: test setup: a failed init fails the asserted git calls below
            .arg("init")
            .arg("-q")
            .output();
    }

    /// End-to-end against a REAL cargo project in a REAL git repo: detect the
    /// task, run the actual `cargo test`, and parse the real output into a
    /// pass + a fail with a jumpable file:line. Skipped if cargo is absent.
    #[test]
    fn e2e_cargo_real_repo_runs_and_parses_pass_and_fail() {
        if !on_path("cargo") {
            return; // cargo unavailable: skip this real-repo e2e
        }
        let wt = temp_dir("e2e-cargo");
        git_init(&wt);
        std::fs::create_dir_all(wt.join("src")).unwrap();
        std::fs::write(
            wt.join("Cargo.toml"),
            "[package]\nname = \"tge2e\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\npath = \"src/lib.rs\"\n",
        )
        .unwrap();
        std::fs::write(
            wt.join("src/lib.rs"),
            "pub fn add(a: i32, b: i32) -> i32 { a + b }\n\n\
             #[cfg(test)]\nmod tests {\n  use super::*;\n\
             #[test] fn passes() { assert_eq!(add(2, 2), 4); }\n\
             #[test] fn fails() { assert_eq!(add(2, 2), 5); }\n}\n",
        )
        .unwrap();

        // Detection picks up the real Cargo.toml (nextest if installed).
        let task = detect_test_task(&wt, &Config::default()).unwrap();
        assert!(matches!(task.matcher.as_str(), "cargo-test" | "nextest"));

        // Run the real test command (single-threaded for stable output).
        //
        // The empty `RUSTC_WRAPPER=`/`CARGO_BUILD_RUSTC_WRAPPER=` make the
        // nested compile hermetic: the dev shell wires `sccache` as the rustc
        // wrapper (both via env and cargo config), which the spawned
        // `cargo test` would otherwise inherit. A flaky/unservable sccache
        // (e.g. the read-only-$HOME sandbox this repo often runs in, where
        // sccache "failed to spawn Command") then kills the compile, so there
        // are no per-test lines to parse — spuriously failing this e2e even
        // though the parser under test is correct. Note: the vars must be set
        // *empty*, not unset — unsetting `RUSTC_WRAPPER` makes cargo fall back
        // to the config's `build.rustc-wrapper` (still sccache); an empty value
        // disables the wrapper outright. This keeps the test about
        // `parse_task_outcome`, not the developer's compiler cache.
        let run_task_spec = TestTask::new(
            "cargo test",
            "env RUSTC_WRAPPER= CARGO_BUILD_RUSTC_WRAPPER= cargo test -- --test-threads=1",
            "cargo-test",
        );
        let outcome = run_task(
            wt.clone(),
            &GitLoc::Local(wt.clone()),
            1,
            run_task_spec,
            &uncapped(),
        );
        let nodes = parse_task_outcome(&outcome);

        assert_eq!(outcome.exit_code, Some(101), "real cargo test should fail");
        assert!(
            nodes
                .iter()
                .any(|n| n.id.contains("passes") && n.state == TestState::Pass),
            "expected a passing test node: {nodes:?}"
        );
        let failed = nodes
            .iter()
            .find(|n| n.id.contains("fails") && n.state == TestState::Fail)
            .expect("expected a failing test node");
        let loc = failed.location.as_ref().expect("failure has a location");
        assert!(loc.path.ends_with("src/lib.rs"), "loc was {loc:?}");

        // Discovery is metadata-based (no compile, no build lock): it lists the
        // crate's testable *targets*, marked as placeholders until a run fills
        // in the per-test results.
        let disc = discover_tests(wt.clone(), &GitLoc::Local(wt.clone()), 2, task, &uncapped());
        assert!(disc.error.is_none(), "discovery error: {:?}", disc.error);
        let target = disc
            .nodes
            .iter()
            .find(|n| n.kind == TestNodeKind::Test)
            .expect("discovery should list at least one test target");
        assert!(target.placeholder, "discovered targets are placeholders");
        assert!(
            target.id.contains("tge2e"),
            "target id should name the package: {}",
            target.id
        );
        assert!(
            target
                .location
                .as_ref()
                .is_some_and(|l| l.path.ends_with("src/lib.rs")),
            "target should point at its source file: {:?}",
            target.location
        );

        let _ = std::fs::remove_dir_all(wt); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    /// End-to-end with a real `just` recipe driving an arbitrary test command:
    /// confirms the generic path runs a real process and reflects its exit code.
    #[test]
    fn e2e_generic_shell_task_runs_real_process() {
        let wt = temp_dir("e2e-generic");
        let task = TestTask::new("echo-pass", "echo '✓ widget::works' && true", "generic");
        let outcome = run_task(wt.clone(), &GitLoc::Local(wt.clone()), 1, task, &uncapped());
        assert_eq!(outcome.exit_code, Some(0));
        let nodes = parse_task_outcome(&outcome);
        assert!(
            nodes.iter().any(|n| n.state == TestState::Pass),
            "generic ✓ line should parse as pass: {nodes:?}"
        );
        let _ = std::fs::remove_dir_all(wt); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    /// End-to-end JSON ingestion against REAL nextest: scaffold a cargo project
    /// with a pass + a fail, run nextest's experimental libtest-json, and confirm
    /// the JSON parser maps results. Skips unless nextest emits that format.
    #[test]
    fn e2e_nextest_json_real_repo() {
        if !on_path("cargo") || !on_path("cargo-nextest") {
            return;
        }
        let wt = temp_dir("e2e-nextest");
        git_init(&wt);
        std::fs::create_dir_all(wt.join("src")).unwrap();
        std::fs::write(
            wt.join("Cargo.toml"),
            "[package]\nname = \"tgjson\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\npath = \"src/lib.rs\"\n",
        )
        .unwrap();
        std::fs::write(
            wt.join("src/lib.rs"),
            "#[cfg(test)]\nmod tests {\n\
             #[test] fn passes() { assert!(true); }\n\
             #[test] fn fails() { assert!(false); }\n}\n",
        )
        .unwrap();

        // Both intentional outcomes must run, even with one nextest worker.
        let task = TestTask::new(
            "cargo nextest",
            "NEXTEST_EXPERIMENTAL_LIBTEST_JSON=1 cargo nextest run --no-fail-fast --message-format libtest-json",
            "nextest",
        )
        .with_ingestion(crate::panel::Ingestion::Json);
        let outcome = run_task(wt.clone(), &GitLoc::Local(wt.clone()), 1, task, &uncapped());

        // Only assert structured results if this nextest version actually emitted
        // libtest-json `"type":"test"` events; otherwise the experimental format
        // isn't supported here and we skip without failing.
        if outcome.stdout_stderr.contains("\"type\": \"test\"")
            || outcome.stdout_stderr.contains("\"type\":\"test\"")
        {
            let nodes = parse_task_outcome(&outcome);
            assert!(
                nodes
                    .iter()
                    .any(|n| n.id.contains("passes") && n.state == TestState::Pass),
                "nextest json should yield a pass node: {nodes:?}"
            );
            assert!(
                nodes
                    .iter()
                    .any(|n| n.id.contains("fails") && n.state == TestState::Fail),
                "nextest json should yield a fail node: {nodes:?}"
            );
        }
        let _ = std::fs::remove_dir_all(wt); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    /// Report-file ingestion through the real dispatcher: a JUnit file on disk
    /// (as Maven/Gradle would write) is parsed when the task's ingestion=Report.
    #[test]
    fn report_ingestion_reads_junit_from_disk() {
        let wt = temp_dir("report");
        let reports = wt.join("target/surefire-reports");
        std::fs::create_dir_all(&reports).unwrap();
        std::fs::write(
            reports.join("TEST-MathTests.xml"),
            r#"<testsuite><testcase name="adds" classname="com.x.M"/>
               <testcase name="broken" classname="com.x.M"><failure>at com.x.M.broken(M.java:9)</failure></testcase>
               </testsuite>"#,
        )
        .unwrap();
        let command = if cfg!(windows) {
            "cmd /C exit 0"
        } else {
            "true"
        };
        let task = TestTask::new("maven", command, "junit")
            .with_ingestion(crate::panel::Ingestion::Report)
            .with_report_glob("target/surefire-reports/*.xml");
        let outcome = TaskOutcome {
            worktree: wt.to_string_lossy().into_owned(),
            generation: 1,
            task,
            exit_code: Some(1),
            duration_ms: 1,
            truncated: false,
            stdout_stderr: String::new(),
            stdout: String::new(),
            report_nodes: Some(crate::testkit::report::parse_glob_since(
                &wt,
                "target/surefire-reports/*.xml",
                SystemTime::UNIX_EPOCH,
            )),
            end: RunEnd::Exited,
        };
        let nodes = parse_task_outcome(&outcome);
        assert!(
            nodes
                .iter()
                .any(|n| n.id == "com.x.M::adds" && n.state == TestState::Pass)
        );
        let f = nodes.iter().find(|n| n.id == "com.x.M::broken").unwrap();
        assert_eq!(f.state, TestState::Fail);
        assert_eq!(f.location.as_ref().unwrap().line, 9);
        let _ = std::fs::remove_dir_all(wt); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn report_ingestion_ignores_reports_older_than_the_run() {
        let wt = temp_dir("stale-report");
        let reports = wt.join("target/surefire-reports");
        std::fs::create_dir_all(&reports).unwrap();
        let stale_report = reports.join("TEST-OldTests.xml");
        std::fs::write(
            &stale_report,
            r#"<testsuite><testcase name="stale" classname="Old"/></testsuite>"#,
        )
        .unwrap();
        std::fs::File::open(stale_report)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))
            .unwrap();
        let started_at = SystemTime::now();
        std::fs::write(
            reports.join("TEST-During.xml"),
            r#"<testsuite><testcase name="fresh" classname="During"/></testsuite>"#,
        )
        .unwrap();
        let task = TestTask::new("maven", "mvn -q test", "junit")
            .with_ingestion(crate::panel::Ingestion::Report)
            .with_report_glob("target/surefire-reports/*.xml");
        let report_nodes = crate::testkit::report::parse_glob_since(
            &wt,
            "target/surefire-reports/*.xml",
            started_at,
        );
        let outcome = TaskOutcome {
            worktree: wt.to_string_lossy().into_owned(),
            generation: 1,
            task,
            exit_code: Some(1),
            duration_ms: 1,
            truncated: false,
            stdout_stderr: "compilation failed".into(),
            stdout: String::new(),
            report_nodes: Some(report_nodes),
            end: RunEnd::Exited,
        };
        let nodes = parse_task_outcome(&outcome);
        assert!(!nodes.iter().any(|node| node.id.contains("OldTests")));
        assert!(nodes.iter().any(|node| node.id == "During::fresh"));
        let _ = std::fs::remove_dir_all(wt); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn report_ingestion_skips_outcomes_without_an_exit_status() {
        let wt = temp_dir("report-no-exit");
        let reports = wt.join("target/surefire-reports");
        std::fs::create_dir_all(&reports).unwrap();
        std::fs::write(
            reports.join("TEST-MathTests.xml"),
            r#"<testsuite><testcase name="works" classname="Math"/></testsuite>"#,
        )
        .unwrap();
        let task = TestTask::new("maven", "mvn test", "junit")
            .with_ingestion(crate::panel::Ingestion::Report)
            .with_report_glob("target/surefire-reports/*.xml");

        assert!(
            report_nodes_for_outcome(&task, &wt, None, SystemTime::UNIX_EPOCH)
                .unwrap()
                .is_empty()
        );
        assert!(
            report_nodes_for_outcome(&task, &wt, Some(1), SystemTime::UNIX_EPOCH)
                .unwrap()
                .iter()
                .any(|node| node.id == "Math::works")
        );

        let _ = std::fs::remove_dir_all(wt); // best-effort test cleanup
    }

    #[test]
    fn dap_descriptor_is_runner_specific() {
        let cargo = TestTask::new("cargo test", "cargo test --workspace", "cargo-test");
        assert!(dap_launch_descriptor(&cargo, "mod::it").contains("cargo test mod::it"));
        let py = TestTask::new("pytest", "pytest", "pytest");
        assert!(dap_launch_descriptor(&py, "t::k").contains("debugpy"));
        let go = TestTask::new("go test", "go test ./...", "go-test");
        assert!(dap_launch_descriptor(&go, "TestX").contains("dlv"));
    }

    // --- Phase 0 resource-discipline tests ---------------------------------

    #[test]
    fn wrap_capped_disabled_is_passthrough() {
        let argv = vec!["sh".into(), "-lc".into(), "true".into()];
        // Even with a systemd backend, all-disabled limits must not wrap.
        let out = wrap_capped(&argv, &uncapped(), CapBackend::Systemd);
        assert_eq!(out, argv);
    }

    #[test]
    fn wrap_capped_systemd_sets_cpu_mem_nice_scope() {
        let argv = vec!["sh".into(), "-lc".into(), "cargo test".into()];
        let limits = LimitsConfig {
            test_cpu_quota: "150%".into(),
            test_mem_max: "4G".into(),
            test_nice: 10,
            ..LimitsConfig::default()
        };
        let out = wrap_capped(&argv, &limits, CapBackend::Systemd);
        assert_eq!(out[0], "systemd-run");
        assert!(out.contains(&"--scope".to_string()));
        assert!(out.contains(&"CPUQuota=150%".to_string()));
        assert!(out.contains(&"MemoryMax=4G".to_string()));
        assert!(out.windows(2).any(|w| w[0] == "--nice" && w[1] == "10"));
        // The real command is preserved after the `--` separator.
        let sep = out.iter().position(|s| s == "--").unwrap();
        assert_eq!(&out[sep + 1..], &argv[..]);
    }

    #[test]
    fn wrap_capped_nice_prefixes_when_no_systemd() {
        let argv = vec!["sh".into(), "-lc".into(), "go test ./...".into()];
        let limits = LimitsConfig {
            test_cpu_quota: String::new(),
            test_mem_max: String::new(),
            test_nice: 5,
            ..LimitsConfig::default()
        };
        let out = wrap_capped(&argv, &limits, CapBackend::Nice);
        let nice = out.iter().position(|s| s == "nice").expect("nice prefix");
        assert_eq!(out[nice + 1], "-n");
        assert_eq!(out[nice + 2], "5");
        assert!(out.ends_with(&argv));
    }

    /// Single-flight + real cancellation: a long run is killed when a newer job
    /// supersedes it (or `cancel_slot` is called), so it stops burning CPU.
    #[test]
    fn run_capped_cancel_kills_the_process_group() {
        let wt = temp_dir("cancel");
        let slot = format!("{}:run", wt.display());
        let slot2 = slot.clone();
        let handle = std::thread::spawn(move || {
            // Sleeps 30s unless its process group is killed.
            run_capped(
                "sleep 30",
                &GitLoc::Local(wt.clone()),
                &wt,
                &uncapped(),
                CapRun {
                    slot: slot2,
                    generation: 1,
                    timeout: None,
                    live: None,
                    keep_end: false,
                    label: (String::new(), String::new()),
                },
            )
        });
        // Wait for the child to register, then supersede it.
        let mut waited = 0;
        while registry().lock().unwrap().get(&slot).is_none() && waited < 100 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            waited += 1;
        }
        cancel_slot(&slot);
        let start = Instant::now();
        let out = handle.join().unwrap();
        assert!(
            start.elapsed().as_secs() < 10,
            "cancelled run should return promptly, not after the full sleep"
        );
        assert!(!out.timed_out, "this run was cancelled, not timed out");
    }

    fn plain_cap_run(slot: String, generation: u64, timeout: Option<Duration>) -> CapRun {
        CapRun {
            slot,
            generation,
            timeout,
            live: None,
            keep_end: false,
            label: (String::new(), String::new()),
        }
    }

    /// A newer run in the same slot cancels the older one through its flag;
    /// the older run's supervisor terminates the group and returns promptly.
    #[test]
    fn superseded_run_returns_within_five_seconds() {
        let dir = private_temp_dir();
        let wt = dir.path().to_path_buf();
        let slot = format!("{}:supersede", wt.display());
        let (wt_thread, slot_thread) = (wt.clone(), slot.clone());
        let old = std::thread::spawn(move || {
            let started = Instant::now();
            let out = run_capped(
                "sleep 30",
                &GitLoc::Local(wt_thread.clone()),
                &wt_thread,
                &uncapped(),
                plain_cap_run(slot_thread, 1, None),
            );
            (out, started.elapsed())
        });
        let mut waited = 0;
        while registry().lock().unwrap().get(&slot).is_none() && waited < 500 {
            std::thread::sleep(Duration::from_millis(20));
            waited += 1;
        }
        assert!(
            registry().lock().unwrap().contains_key(&slot),
            "old run never registered"
        );
        let newer = run_capped(
            "true",
            &GitLoc::Local(wt.clone()),
            &wt,
            &uncapped(),
            plain_cap_run(slot.clone(), 2, None),
        );
        let (old_out, old_elapsed) = old.join().unwrap();
        assert_eq!(newer.exit_code, Some(0));
        assert!(
            old_elapsed < Duration::from_secs(5),
            "superseded run took {old_elapsed:?}"
        );
        assert!(!old_out.timed_out);
        assert!(!old_out.stopped, "a supersede is not a user stop");
        assert_ne!(old_out.exit_code, Some(0));
        assert!(!registry().lock().unwrap().contains_key(&slot));
    }

    /// A task that backgrounds a long-lived child (a dev server) completes as
    /// soon as its shell exits; the child keeps running.
    #[test]
    fn task_background_child_survives_and_task_completes() {
        let dir = private_temp_dir();
        let wt = dir.path().to_path_buf();
        let slot = format!("{}:background", wt.display());
        let argv = vec![
            "sh".to_string(),
            "-c".to_string(),
            "sleep 30 & echo \"started $$\"".to_string(),
        ];
        let started = Instant::now();
        let out = run_capped_argv(
            &argv,
            &GitLoc::Local(wt.clone()),
            &wt,
            &uncapped(),
            plain_cap_run(slot.clone(), 1, None),
        );
        let elapsed = started.elapsed();
        let pgid: Option<i32> = out
            .text
            .lines()
            .find_map(|line| line.trim().strip_prefix("started "))
            .and_then(|pid| pid.parse().ok());
        let survivor = pgid.is_some_and(|pgid| thegn_proc::group_has_live_members(pgid as u32));
        if let Some(pgid) = pgid {
            crate::platform::GroupHandle::from_pid(pgid).kill();
        }
        assert!(elapsed < Duration::from_secs(5), "task took {elapsed:?}");
        assert_eq!(out.exit_code, Some(0), "{}", out.text);
        assert!(out.text.contains("started"), "{}", out.text);
        assert!(!out.timed_out);
        assert!(!out.stopped);
        assert!(pgid.is_some(), "no pgid in {:?}", out.text);
        assert!(survivor, "the backgrounded child must keep running");
        assert!(!registry().lock().unwrap().contains_key(&slot));
    }

    #[test]
    fn cap_outcome_maps_each_end_and_group_state() {
        use thegn_proc::GroupState;
        let clean = CapOutcome::default();
        assert_eq!(cap_outcome(&EndClass::Exited, GroupState::Drained), clean);
        assert_eq!(
            cap_outcome(&EndClass::Exited, GroupState::Detached),
            clean,
            "a detached background child is not an error"
        );
        assert_eq!(
            cap_outcome(&EndClass::TimedOut, GroupState::Terminated),
            CapOutcome {
                timed_out: true,
                ..CapOutcome::default()
            }
        );
        assert_eq!(
            cap_outcome(&EndClass::TimedOut, GroupState::Survivors),
            CapOutcome {
                timed_out: true,
                note: Some(GROUP_DID_NOT_EXIT.to_string()),
                ..CapOutcome::default()
            }
        );
        assert_eq!(
            cap_outcome(&EndClass::Cancelled, GroupState::Terminated),
            clean
        );
        assert_eq!(
            cap_outcome(&EndClass::Cancelled, GroupState::Survivors),
            CapOutcome {
                note: Some(GROUP_DID_NOT_EXIT.to_string()),
                ..CapOutcome::default()
            }
        );
        assert_eq!(
            cap_outcome(&EndClass::OutputLimit, GroupState::Terminated),
            clean
        );
        assert_eq!(
            cap_outcome(&EndClass::Spawn("no such file".into()), GroupState::Unknown),
            CapOutcome {
                spawn_error: Some("failed to spawn task: no such file".to_string()),
                ..CapOutcome::default()
            }
        );
        assert_eq!(
            cap_outcome(&EndClass::Supervise("ECHILD".into()), GroupState::Unknown),
            CapOutcome {
                note: Some("lost track of the task process: ECHILD".to_string()),
                ..CapOutcome::default()
            }
        );
    }

    #[test]
    fn end_class_strips_error_payloads() {
        let error = || std::io::Error::new(std::io::ErrorKind::NotFound, "gone");
        assert_eq!(
            EndClass::of(&thegn_proc::End::LeaderExited),
            EndClass::Exited
        );
        assert_eq!(EndClass::of(&thegn_proc::End::TimedOut), EndClass::TimedOut);
        assert_eq!(
            EndClass::of(&thegn_proc::End::Cancelled),
            EndClass::Cancelled
        );
        assert_eq!(
            EndClass::of(&thegn_proc::End::OutputLimit(thegn_proc::Which::Stderr)),
            EndClass::OutputLimit
        );
        assert_eq!(
            EndClass::of(&thegn_proc::End::Spawn(error())),
            EndClass::Spawn("gone".to_string())
        );
        assert_eq!(
            EndClass::of(&thegn_proc::End::Supervise(error())),
            EndClass::Supervise("gone".to_string())
        );
    }

    #[test]
    fn task_proc_limits_detach_and_default_to_an_effectively_unbounded_deadline() {
        let limits = task_proc_limits(None);
        assert_eq!(limits.timeout, TASK_UNBOUNDED_TIMEOUT);
        assert_eq!(limits.leader_exit, thegn_proc::LeaderExit::Detach);
        assert_eq!(limits.stdout, thegn_proc::Stream::Consume);
        assert_eq!(limits.stderr, thegn_proc::Stream::Consume);
        assert_eq!(limits.reader_grace, Duration::from_millis(500));
        assert_eq!(
            task_proc_limits(Some(Duration::ZERO)).timeout,
            TASK_UNBOUNDED_TIMEOUT
        );
        assert_eq!(
            task_proc_limits(Some(Duration::from_secs(3))).timeout,
            Duration::from_secs(3)
        );
    }

    #[test]
    fn reader_state_push_is_the_same_chunked_or_whole() {
        let mut bytes = Vec::new();
        for line in 0..30000 {
            bytes.extend_from_slice(format!("line {line} é\n").as_bytes());
        }
        for (with_live, stdout) in [(true, true), (true, false), (false, true)] {
            let mut whole = ReaderState::default();
            whole.push(&bytes, with_live);
            if stdout {
                whole.push_stdout(&bytes);
            }
            let mut chunked = ReaderState::default();
            for chunk in bytes.chunks(777) {
                chunked.push(chunk, with_live);
                if stdout {
                    chunked.push_stdout(chunk);
                }
            }
            assert_eq!(chunked.produced, whole.produced);
            assert_eq!(chunked.produced, bytes.len());
            assert_eq!(chunked.capture, whole.capture);
            assert_eq!(chunked.stdout_capture, whole.stdout_capture);
            assert_eq!(chunked.tail(), whole.tail());
            // Only a live reader keeps a tail; a capture-only push leaves it empty.
            if with_live {
                assert!(chunked.tail().ends_with("line 29999 é\n"));
            } else {
                assert!(chunked.tail().is_empty());
            }
        }
    }

    #[test]
    fn stderr_cannot_evict_or_corrupt_structured_stdout() {
        let mut state = ReaderState::default();
        state.push(&vec![b'x'; MAX_CAPTURE_BYTES], false);
        let json = b"{\"type\":\"test\",\"name\":\"kept\",\"event\":\"ok\"}\n";
        for chunk in json.chunks(3) {
            state.push(chunk, false);
            state.push_stdout(chunk);
        }
        assert_eq!(state.capture.len(), MAX_CAPTURE_BYTES);
        assert_eq!(state.stdout_capture, json);
        let parsed =
            crate::testkit::json::parse("nextest", &String::from_utf8_lossy(&state.stdout_capture));
        assert!(
            parsed.iter().any(|node| node.id.contains("kept")),
            "{parsed:?}"
        );
    }

    #[test]
    fn jobs_have_independent_slots_and_tests_never_kill_a_job() {
        let _dir = private_temp_dir();
        let wt = _dir.path().to_path_buf();
        let slow_slot = job_slot(&wt, "slow");
        let other_slot = job_slot(&wt, "other");
        let wt_thread = wt.clone();
        let slow = std::thread::spawn(move || {
            run_job(
                wt_thread.clone(),
                &GitLoc::Local(wt_thread),
                1,
                TestTask::new("slow", "sleep 30", "generic"),
                &uncapped(),
                None,
            )
        });
        let wt_thread = wt.clone();
        let other = std::thread::spawn(move || {
            run_job(
                wt_thread.clone(),
                &GitLoc::Local(wt_thread),
                4,
                TestTask::new("other", "sleep 30", "generic"),
                &uncapped(),
                None,
            )
        });
        let mut waited = 0;
        while {
            let map = registry().lock().unwrap();
            map.get(&slow_slot).is_none() || map.get(&other_slot).is_none()
        } && waited < 100
        {
            std::thread::sleep(Duration::from_millis(20));
            waited += 1;
        }
        let both_registered = {
            let map = registry().lock().unwrap();
            map.contains_key(&slow_slot) && map.contains_key(&other_slot)
        };
        let fast = run_job(
            wt.clone(),
            &GitLoc::Local(wt.clone()),
            2,
            TestTask::new("fast", "true", "generic"),
            &uncapped(),
            None,
        );
        assert_eq!(fast.exit_code, Some(0));
        let test = run_task(
            wt.clone(),
            &GitLoc::Local(wt.clone()),
            3,
            TestTask::new("unit", "true", "generic"),
            &uncapped(),
        );
        assert_eq!(test.exit_code, Some(0));
        let both_survived_starts = {
            let map = registry().lock().unwrap();
            map.contains_key(&slow_slot) && map.contains_key(&other_slot)
        };
        cancel_job(&wt, "slow");
        let started = Instant::now();
        while !slow.is_finished() && started.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let slow_finished = slow.is_finished();
        let slow_outcome = slow.join().unwrap();
        let other_remained_after_stopping_slow =
            registry().lock().unwrap().contains_key(&other_slot);
        cancel_job(&wt, "other");
        let started = Instant::now();
        while !other.is_finished() && started.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let other_finished = other.is_finished();
        let other_outcome = other.join().unwrap();
        assert!(both_registered, "both jobs should occupy separate slots");
        assert!(
            both_survived_starts,
            "tests and other jobs leave slow running"
        );
        assert!(slow_finished, "cancelled job should finish promptly");
        assert!(
            other_remained_after_stopping_slow,
            "stopping slow leaves other running"
        );
        assert!(
            other_finished,
            "the second job should finish after its own cancellation"
        );
        assert_ne!(slow_outcome.exit_code, Some(0));
        assert_ne!(other_outcome.exit_code, Some(0));
    }

    #[test]
    fn slot_active_counts_tests_discovery_and_jobs_only_for_this_worktree() {
        let _dir = private_temp_dir();
        let wt = _dir.path().join("wt");
        let sibling = PathBuf::from(format!("{}c", wt.display()));
        let key = job_slot(&wt, "x");
        registry()
            .lock()
            .unwrap()
            .insert(key.clone(), (1, Arc::new(AtomicBool::new(false))));
        assert!(slot_active(&wt));
        registry().lock().unwrap().remove(&key);
        let sibling_key = job_slot(&sibling, "x");
        registry()
            .lock()
            .unwrap()
            .insert(sibling_key.clone(), (1, Arc::new(AtomicBool::new(false))));
        assert!(!slot_active(&wt));
        registry().lock().unwrap().remove(&sibling_key);
        let key = format!("{}:disc", wt.display());
        registry()
            .lock()
            .unwrap()
            .insert(key.clone(), (1, Arc::new(AtomicBool::new(false))));
        assert!(slot_active(&wt));
        registry().lock().unwrap().remove(&key);
        let key = test_slot(&wt);
        registry()
            .lock()
            .unwrap()
            .insert(key.clone(), (1, Arc::new(AtomicBool::new(false))));
        assert!(slot_active(&wt));
        assert!(!slot_active(&sibling));
        registry().lock().unwrap().remove(&key);
    }

    #[test]
    fn restart_arm_needs_two_presses_on_the_same_task_within_the_window() {
        let t0 = Instant::now();
        let mut arm = RestartArm::default();
        assert!(!arm.confirm("a", t0));
        assert!(arm.confirm("a", t0 + Duration::from_secs(1)));
        assert!(!arm.confirm("a", t0 + Duration::from_secs(2)));
        assert!(!arm.confirm("b", t0 + Duration::from_secs(3)));
        assert!(!arm.confirm("a", t0 + Duration::from_secs(4)));
        assert!(!arm.confirm("a", t0 + Duration::from_secs(8)));
    }

    #[test]
    fn older_job_outcome_is_stale_after_restart() {
        assert!(job_outcome_is_stale(Some(2), 1));
        assert!(!job_outcome_is_stale(Some(2), 2));
        assert!(!job_outcome_is_stale(None, 1));
    }

    #[test]
    fn panicking_test_worker_produces_a_failure_outcome() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let join_error = runtime.block_on(async {
            tokio::spawn(async { panic!("worker panic") })
                .await
                .unwrap_err()
        });
        let outcome = failed_test_run_outcome(
            PathBuf::from("/wt/a"),
            4,
            TestTask::new("unit", "cargo test", "cargo-test"),
            join_error,
        );
        assert_eq!(outcome.exit_code, None);
        assert_eq!(outcome.duration_ms, 0);
        assert!(!outcome.truncated);
        assert!(
            outcome
                .stdout_stderr
                .starts_with("test run did not complete:")
        );
    }

    /// The supervisor kills a run that overruns its deadline and flags it as a
    /// timeout — the no-hang-forever guarantee.
    #[test]
    fn run_capped_timeout_kills_and_flags() {
        let wt = temp_dir("timeout");
        let slot = test_slot(&wt);
        let start = Instant::now();
        let out = run_capped(
            "sleep 30",
            &GitLoc::Local(wt.clone()),
            &wt,
            &uncapped(),
            CapRun {
                slot,
                generation: 1,
                timeout: Some(Duration::from_millis(300)),
                live: None,
                keep_end: false,
                label: (String::new(), String::new()),
            },
        );
        assert!(
            start.elapsed().as_secs() < 10,
            "timed-out run should return at the deadline, not after the full sleep"
        );
        assert!(out.timed_out, "the deadline should mark the run timed out");
        let _ = std::fs::remove_dir_all(wt); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn jobs_inherit_the_test_timeout_limit() {
        let dir = private_temp_dir();
        let wt = dir.path().to_path_buf();
        let limits = LimitsConfig {
            test_timeout_secs: 1,
            ..uncapped()
        };
        let outcome = run_job(
            wt.clone(),
            &GitLoc::Local(wt),
            1,
            TestTask::new("slow", "sleep 2", "generic"),
            &limits,
            None,
        );

        assert_eq!(outcome.exit_code, Some(124));
        assert_eq!(outcome.end, RunEnd::TimedOut { secs: 1 });
        assert!(outcome.stdout_stderr.starts_with("job exceeded 1s"));
    }

    #[test]
    fn live_sink_sees_output_while_the_job_runs() {
        let dir = private_temp_dir();
        let wt = dir.path().to_path_buf();
        let messages = Arc::new(Mutex::new(Vec::<JobLive>::new()));
        let sink_messages = messages.clone();
        let sink: JobLiveSink = Arc::new(move |msg| {
            sink_messages.lock().unwrap().push(msg);
        });
        let run_wt = wt.clone();
        let handle = std::thread::spawn(move || {
            run_job(
                run_wt.clone(),
                &GitLoc::Local(run_wt),
                91,
                TestTask::new("live", "printf 'first\\n'; sleep 5", "generic"),
                &uncapped(),
                Some(sink),
            )
        });
        let mut saw_live = false;
        for _ in 0..200 {
            if messages
                .lock()
                .unwrap()
                .iter()
                .any(|msg| msg.tail.contains("first"))
                && !handle.is_finished()
            {
                saw_live = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_live, "live output should arrive before the job exits");
        cancel_job(&wt, "live");
        assert_eq!(handle.join().unwrap().end, RunEnd::Stopped);
    }

    #[test]
    fn live_sink_flushes_output_that_arrives_during_coalescing_wait() {
        let dir = private_temp_dir();
        let wt = dir.path().to_path_buf();
        let messages = Arc::new(Mutex::new(Vec::<JobLive>::new()));
        let sink_messages = messages.clone();
        let sink: JobLiveSink = Arc::new(move |msg| {
            sink_messages.lock().unwrap().push(msg);
        });
        let run_wt = wt.clone();
        let handle = std::thread::spawn(move || {
            run_job(
                run_wt.clone(),
                &GitLoc::Local(run_wt),
                95,
                TestTask::new(
                    "coalesced",
                    "printf 'a\\n'; sleep 0.02; printf 'b\\n'; sleep 5",
                    "generic",
                ),
                &uncapped(),
                Some(sink),
            )
        });

        let deadline = Instant::now() + Duration::from_secs(1);
        let mut saw_b_while_running = false;
        while Instant::now() < deadline {
            if messages
                .lock()
                .unwrap()
                .iter()
                .any(|msg| msg.tail.contains("b\n"))
                && !handle.is_finished()
            {
                saw_b_while_running = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            saw_b_while_running,
            "the second line should be flushed while the job is still running"
        );
        cancel_job(&wt, "coalesced");
        assert_eq!(handle.join().unwrap().end, RunEnd::Stopped);
    }

    #[test]
    fn live_tail_is_bounded_and_keeps_the_end() {
        let dir = private_temp_dir();
        let wt = dir.path().to_path_buf();
        let messages = Arc::new(Mutex::new(Vec::<JobLive>::new()));
        let sink_messages = messages.clone();
        let sink: JobLiveSink = Arc::new(move |msg| sink_messages.lock().unwrap().push(msg));
        let outcome = run_job(
            wt.clone(),
            &GitLoc::Local(wt),
            92,
            TestTask::new(
                "bounded",
                "head -c 200000 /dev/zero | tr '\\000' x; echo END; sleep 0.2",
                "generic",
            ),
            &uncapped(),
            Some(sink),
        );
        let tails = messages.lock().unwrap();
        assert!(tails.iter().all(|msg| msg.tail.len() <= LIVE_TAIL_BYTES));
        assert!(
            !tails.is_empty(),
            "the emitting job should produce live tails"
        );
        assert!(tails.last().is_some_and(|msg| msg.tail.ends_with("END\n")));
        assert_eq!(outcome.exit_code, Some(0));
    }

    #[test]
    fn head_and_end_returns_head_when_not_truncated() {
        let head = b"complete output".to_vec();
        assert_eq!(
            head_and_end(head.clone(), b"ignored tail", head.len()),
            head
        );
    }

    #[test]
    fn head_and_end_omits_overlap_without_losing_the_end() {
        let head = b"head".to_vec();
        let tail = vec![b'x'; 100];
        let bytes = head_and_end(head.clone(), &tail, head.len() + 10);
        let output = String::from_utf8_lossy(&bytes);
        assert_eq!(
            output,
            "head\n[output truncated: 0 bytes not shown; the end follows]\nxxxxxxxxxx"
        );
    }

    #[test]
    fn head_and_end_starts_suffix_on_utf8_boundary() {
        let head = b"h".to_vec();
        let tail = "x€z".as_bytes();
        let produced = head.len() + 3;
        let output = String::from_utf8(head_and_end(head, tail, produced)).unwrap();
        assert!(output.ends_with('z'));
    }

    #[test]
    fn head_and_end_reports_a_large_gap() {
        let output = String::from_utf8(head_and_end(b"head".to_vec(), b"xy", 20)).unwrap();
        assert!(
            output.starts_with("head\n[output truncated: 14 bytes not shown; the end follows]\n")
        );
        assert!(output.ends_with("xy"));
    }

    #[test]
    fn interleaved_capture_suffix_follows_the_actual_stream_tail() {
        let mut state = ReaderState::default();
        state.push(&vec![b'o'; 200 * 1024], true);
        state.push(&vec![b'e'; 60 * 1024], true);
        state.push(&vec![b'z'; 4 * 1024], true);
        let output = head_and_end(state.capture.clone(), &state.live_tail, state.produced);
        let expected: Vec<u8> = [vec![b'e'; 4 * 1024], vec![b'z'; 4 * 1024]].concat();
        assert!(output.ends_with(&expected));
        assert_eq!(state.capture.len(), MAX_CAPTURE_BYTES);
    }

    #[test]
    fn truncated_job_record_keeps_the_true_end() {
        let dir = private_temp_dir();
        let wt = dir.path().to_path_buf();
        let outcome = run_job(
            wt.clone(),
            &GitLoc::Local(wt),
            96,
            TestTask::new(
                "tail",
                "head -c 400000 /dev/zero | tr '\\000' x; echo TRUE_END",
                "generic",
            ),
            &uncapped(),
            None,
        );

        assert!(outcome.truncated);
        assert!(outcome.stdout_stderr.ends_with("TRUE_END\n"));
        assert!(outcome.stdout_stderr.contains("[output truncated:"));
        assert!(outcome.stdout_stderr.len() <= MAX_CAPTURE_BYTES + LIVE_TAIL_BYTES + 128);
    }

    #[test]
    fn untruncated_job_output_has_no_marker() {
        let dir = private_temp_dir();
        let wt = dir.path().to_path_buf();
        let outcome = run_job(
            wt.clone(),
            &GitLoc::Local(wt),
            97,
            TestTask::new("small", "echo hi", "generic"),
            &uncapped(),
            None,
        );
        assert_eq!(outcome.stdout_stderr, "hi\n");
    }

    #[test]
    fn truncated_test_run_text_stays_head_only() {
        let dir = private_temp_dir();
        let wt = dir.path().to_path_buf();
        let outcome = run_task(
            wt.clone(),
            &GitLoc::Local(wt),
            98,
            TestTask::new(
                "test-output",
                "head -c 400000 /dev/zero | tr '\\000' x; echo TRUE_END",
                "generic",
            ),
            &uncapped(),
        );
        assert!(outcome.truncated);
        assert!(!outcome.stdout_stderr.contains("[output truncated:"));
        assert!(!outcome.stdout_stderr.ends_with("TRUE_END\n"));
    }

    #[test]
    fn chatty_job_past_the_capture_cap_is_not_killed() {
        let dir = private_temp_dir();
        let wt = dir.path().to_path_buf();
        let outcome = run_job(
            wt.clone(),
            &GitLoc::Local(wt),
            93,
            TestTask::new("chatty", "head -c 400000 /dev/zero; echo ok", "generic"),
            &uncapped(),
            None,
        );
        assert_eq!(outcome.exit_code, Some(0));
        assert!(outcome.truncated);
    }

    #[test]
    fn live_sink_coalesces_bursts() {
        let dir = private_temp_dir();
        let wt = dir.path().to_path_buf();
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sink_count = count.clone();
        let sink: JobLiveSink = Arc::new(move |_| {
            sink_count.fetch_add(1, Ordering::Relaxed);
        });
        let started = Instant::now();
        let outcome = run_job(
            wt.clone(),
            &GitLoc::Local(wt),
            94,
            TestTask::new("burst", "seq 1 20000; sleep 0.3", "generic"),
            &uncapped(),
            Some(sink),
        );
        let elapsed_ms = started.elapsed().as_millis();
        let emits = count.load(Ordering::Relaxed);
        assert_eq!(outcome.exit_code, Some(0));
        assert!(emits >= 1, "a non-silent job should emit live output");
        assert!(
            emits as u128 <= elapsed_ms / 100 + 2,
            "{emits} emits in {elapsed_ms}ms"
        );
    }

    #[test]
    fn apply_job_live_fences_generation_worktree_and_finished_runs() {
        let msg = |generation, worktree: &str, tail: &str| JobLive {
            worktree: worktree.into(),
            name: "build".into(),
            generation,
            tail: tail.into(),
        };
        let latest = HashMap::from([("build".to_string(), 7)]);
        for (generation, worktree, running, tail, expected) in [
            (6, "/a", true, "old", false),
            (7, "/b", true, "old", false),
            (7, "/a", false, "old", false),
            (7, "/a", true, "same", false),
            (7, "/a", true, "old", true),
        ] {
            let mut runs = HashMap::from([(
                "build".to_string(),
                crate::panel::TaskRunRecord {
                    running,
                    output_tail: tail.into(),
                    ..Default::default()
                },
            )]);
            let changed =
                apply_job_live(&mut runs, &latest, "/a", msg(generation, worktree, "same"));
            assert_eq!(changed, expected);
            assert_eq!(
                runs["build"].output_tail,
                if expected { "same" } else { tail }
            );
        }
    }

    fn live(name: &str, generation: u64, tail: &str) -> JobLive {
        JobLive {
            worktree: "/a".into(),
            name: name.into(),
            generation,
            tail: tail.into(),
        }
    }

    #[test]
    fn job_live_latest_publish_replaces_per_name() {
        let latest = JobLiveLatest::default();
        latest.publish(live("build", 1, "one"));
        latest.publish(live("build", 1, "two"));
        latest.publish(live("test", 1, "t"));
        let drained = latest.drain();
        assert_eq!(drained, vec![live("build", 1, "two"), live("test", 1, "t")]);
    }

    #[test]
    fn job_live_latest_older_generation_never_replaces_newer() {
        let latest = JobLiveLatest::default();
        latest.publish(live("build", 5, "new"));
        latest.publish(live("build", 4, "old"));
        assert_eq!(latest.drain(), vec![live("build", 5, "new")]);
        latest.publish(live("build", 4, "old"));
        latest.publish(live("build", 6, "newer"));
        assert_eq!(latest.drain(), vec![live("build", 6, "newer")]);
    }

    #[test]
    fn job_live_latest_wakes_only_on_empty_to_non_empty() {
        let latest = JobLiveLatest::default();
        assert!(latest.publish(live("build", 1, "a")));
        assert!(!latest.publish(live("build", 1, "b")));
        assert!(!latest.publish(live("test", 1, "c")));
        assert_eq!(latest.drain().len(), 2);
        assert!(latest.publish(live("build", 2, "d")));

        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = wakes.clone();
        let latest = JobLiveLatest::default();
        let sink = latest.sink(move || {
            counted.fetch_add(1, Ordering::SeqCst);
        });
        sink(live("build", 1, "a"));
        sink(live("build", 1, "b"));
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        assert_eq!(latest.drain(), vec![live("build", 1, "b")]);
        sink(live("build", 1, "c"));
        assert_eq!(wakes.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn job_live_latest_refuses_name_past_cap() {
        let latest = JobLiveLatest::default();
        for i in 0..JOB_LIVE_LATEST_CAP {
            latest.publish(live(&format!("job{i:02}"), 1, "x"));
        }
        assert!(!latest.publish(live("overflow", 1, "x")));
        // An existing name still updates while full.
        latest.publish(live("job00", 2, "y"));
        let drained = latest.drain();
        assert_eq!(drained.len(), JOB_LIVE_LATEST_CAP);
        assert!(drained.iter().all(|msg| msg.name != "overflow"));
        assert!(drained.contains(&live("job00", 2, "y")));
        // After the drain the refused name is accepted again.
        assert!(latest.publish(live("overflow", 1, "x")));
    }

    #[test]
    fn job_live_latest_drain_empties() {
        let latest = JobLiveLatest::default();
        latest.publish(live("build", 1, "a"));
        assert_eq!(latest.drain().len(), 1);
        assert!(latest.drain().is_empty());
    }

    #[test]
    fn job_live_latest_concurrent_publish_keeps_newest_generation() {
        let latest = JobLiveLatest::default();
        let handles: Vec<_> = [1u64..=500, 501u64..=1000]
            .into_iter()
            .map(|range| {
                let latest = latest.clone();
                std::thread::spawn(move || {
                    for generation in range {
                        latest.publish(live("build", generation, &generation.to_string()));
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(latest.drain(), vec![live("build", 1000, "1000")]);
    }

    #[test]
    fn job_live_latest_pipeline_with_apply_job_live_gates_stale_and_worktree() {
        let latest = JobLiveLatest::default();
        let generations = HashMap::from([("build".to_string(), 7), ("test".to_string(), 3)]);
        let mut runs: HashMap<String, crate::panel::TaskRunRecord> = ["build", "test"]
            .into_iter()
            .map(|name| {
                (
                    name.to_string(),
                    crate::panel::TaskRunRecord {
                        running: true,
                        ..Default::default()
                    },
                )
            })
            .collect();
        latest.publish(live("build", 6, "stale"));
        let mut other_wt = live("test", 3, "elsewhere");
        other_wt.worktree = "/b".into();
        latest.publish(other_wt);
        let changed: Vec<bool> = latest
            .drain()
            .into_iter()
            .map(|msg| apply_job_live(&mut runs, &generations, "/a", msg))
            .collect();
        assert_eq!(changed, vec![false, false]);
        assert_eq!(runs["build"].output_tail, "");
        assert_eq!(runs["test"].output_tail, "");

        latest.publish(live("build", 7, "fresh"));
        let changed: Vec<bool> = latest
            .drain()
            .into_iter()
            .map(|msg| apply_job_live(&mut runs, &generations, "/a", msg))
            .collect();
        assert_eq!(changed, vec![true]);
        assert_eq!(runs["build"].output_tail, "fresh");
    }

    #[test]
    fn test_run_timeout_keeps_test_run_prefix() {
        let dir = private_temp_dir();
        let wt = dir.path().to_path_buf();
        let limits = LimitsConfig {
            test_timeout_secs: 1,
            ..uncapped()
        };
        let outcome = run_task(
            wt.clone(),
            &GitLoc::Local(wt),
            2,
            TestTask::new("slow", "sleep 2", "generic"),
            &limits,
        );
        assert_eq!(outcome.end, RunEnd::TimedOut { secs: 1 });
        assert!(outcome.stdout_stderr.starts_with("test run exceeded 1s"));
    }

    #[test]
    fn stopped_job_reports_stopped_not_failed() {
        let dir = private_temp_dir();
        let wt = dir.path().to_path_buf();
        let wt2 = wt.clone();
        let handle = std::thread::spawn(move || {
            run_job(
                wt2.clone(),
                &GitLoc::Local(wt2),
                71,
                TestTask::new("slow", "sleep 30", "generic"),
                &uncapped(),
                None,
            )
        });
        for _ in 0..100 {
            if slot_active(&wt) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            slot_active(&wt),
            "job should register before it is cancelled"
        );
        cancel_job(&wt, "slow");
        let outcome = handle.join().unwrap();
        assert_eq!(outcome.end, RunEnd::Stopped);
        assert!(outcome.stdout_stderr.starts_with("stopped by user"));
        assert!(!slot_active(&wt), "cancelled job should be reaped");
        assert!(
            !stopped_runs()
                .lock()
                .unwrap()
                .contains(&(job_slot(&wt, "slow"), 71))
        );
    }

    #[test]
    fn superseded_run_is_not_marked_stopped() {
        let dir = private_temp_dir();
        let wt = dir.path().to_path_buf();
        let wt2 = wt.clone();
        let slot = job_slot(&wt, "slow");
        let slot2 = slot.clone();
        let handle = std::thread::spawn(move || {
            run_job(
                wt2.clone(),
                &GitLoc::Local(wt2),
                72,
                TestTask::new("slow", "sleep 30", "generic"),
                &uncapped(),
                None,
            )
        });
        for _ in 0..100 {
            if slot_active(&wt) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(slot_active(&wt), "job should register before supersede");
        cancel_slot(&slot);
        let outcome = handle.join().unwrap();
        assert_eq!(outcome.end, RunEnd::Exited);
        assert!(!stopped_runs().lock().unwrap().contains(&(slot2, 72)));
    }

    #[test]
    fn finishing_superseded_generation_clears_its_stop_mark_without_stopping_newer_run() {
        let dir = private_temp_dir();
        let slot = job_slot(dir.path(), "slow");
        registry()
            .lock()
            .unwrap()
            .insert(slot.clone(), (73, Arc::new(AtomicBool::new(false))));
        stopped_runs().lock().unwrap().insert((slot.clone(), 72));

        assert!(!finish_slot(&slot, 72));
        assert!(registry().lock().unwrap().contains_key(&slot));
        assert!(!stopped_runs().lock().unwrap().contains(&(slot.clone(), 72)));

        registry().lock().unwrap().remove(&slot);
    }

    #[test]
    fn job_status_line_formats_each_end_kind() {
        let cases = [
            (RunEnd::Exited, 0, "Task 'build' done in 1.2s"),
            (RunEnd::Exited, 2, "Task 'build' failed (exit 2) in 1.2s"),
            (
                RunEnd::TimedOut { secs: 1800 },
                124,
                "Task 'build' timed out after 1800s",
            ),
            (RunEnd::Stopped, -1, "Task 'build' stopped after 1.2s"),
        ];
        for (end, exit, expected) in cases {
            assert_eq!(job_status_line("build", end, exit, 1.2), expected);
        }
    }

    /// Metadata-based cargo discovery parses targets without compiling.
    #[test]
    fn cargo_metadata_targets_parse_to_placeholders() {
        let json = r#"{
            "packages": [
                {"name": "demo", "targets": [
                    {"name": "demo", "kind": ["lib"], "test": true, "src_path": "/r/src/lib.rs"},
                    {"name": "it", "kind": ["test"], "test": true, "src_path": "/r/tests/it.rs"},
                    {"name": "ex", "kind": ["example"], "test": false, "src_path": "/r/examples/ex.rs"}
                ]}
            ]
        }"#;
        let nodes = parse_cargo_metadata_targets(json);
        let tests: Vec<_> = nodes
            .iter()
            .filter(|n| n.kind == TestNodeKind::Test)
            .collect();
        assert_eq!(
            tests.len(),
            2,
            "lib + integration, not the example: {tests:?}"
        );
        assert!(tests.iter().all(|n| n.placeholder));
        assert!(tests.iter().any(|n| n.id == "demo::lib tests"));
        assert!(tests.iter().any(|n| n.id == "demo::it"));
    }

    #[test]
    fn extract_test_name_handles_every_declaration_shape() {
        // <keyword> <ident>
        assert_eq!(
            extract_test_name("func TestAdd(t *testing.T) {").as_deref(),
            Some("TestAdd")
        );
        assert_eq!(
            extract_test_name("    func testParsesJson() throws {").as_deref(),
            Some("testParsesJson")
        );
        assert_eq!(
            extract_test_name("    def test_widget_renders(self):").as_deref(),
            Some("test_widget_renders")
        );
        assert_eq!(
            extract_test_name("class TestMath:").as_deref(),
            Some("TestMath")
        );
        // <keyword> "name" / it('name')
        assert_eq!(
            extract_test_name("  test \"adds two numbers\" do").as_deref(),
            Some("adds two numbers")
        );
        assert_eq!(
            extract_test_name("  it('renders the header', () => {").as_deref(),
            Some("renders the header")
        );
        assert_eq!(
            extract_test_name("test(`templated name`, async () => {").as_deref(),
            Some("templated name")
        );
        // Non-test lines yield nothing.
        assert_eq!(extract_test_name("let x = 3;"), None);
    }

    #[test]
    fn parse_scan_output_builds_jumpable_placeholders_grouped_by_file() {
        let out = "./pkg/math_test.go:12:func TestAdd(t *testing.T) {\n\
                   ./pkg/math_test.go:20:func TestSub(t *testing.T) {\n\
                   not-a-match-line\n";
        let nodes = parse_scan_output(out);
        let tests: Vec<_> = nodes
            .iter()
            .filter(|n| n.kind == TestNodeKind::Test)
            .collect();
        assert_eq!(tests.len(), 2, "two go tests: {tests:?}");
        assert!(tests.iter().all(|n| n.placeholder));
        let add = tests.iter().find(|n| n.label == "TestAdd").unwrap();
        assert_eq!(add.id, "pkg/math_test.go::TestAdd");
        let loc = add.location.as_ref().expect("jumpable location");
        assert_eq!((loc.path.as_str(), loc.line), ("pkg/math_test.go", 12));
    }

    /// End-to-end source-scan discovery against a REAL Go module: no `go`
    /// invocation, no compile — just an in-process fff grep over `*_test.go`.
    /// Verifies the generalized (cargo-metadata-style) instant discovery on
    /// another toolchain. No `rg`/`grep` binary needed (local `GitLoc` → fff).
    #[test]
    fn e2e_go_scan_discovers_without_compiling() {
        let wt = temp_dir("e2e-go-scan");
        std::fs::write(wt.join("go.mod"), "module demo\n\ngo 1.21\n").unwrap();
        std::fs::write(
            wt.join("math_test.go"),
            "package demo\n\nimport \"testing\"\n\n\
             func TestAdd(t *testing.T) { if 2+2 != 4 { t.Fail() } }\n\
             func TestSub(t *testing.T) {}\n\
             func helper() {}\n",
        )
        .unwrap();

        let task = detect_test_task(&wt, &Config::default()).unwrap();
        assert_eq!(task.matcher, "go-test");
        let disc = discover_tests(wt.clone(), &GitLoc::Local(wt.clone()), 1, task, &uncapped());
        assert!(disc.error.is_none(), "discovery error: {:?}", disc.error);
        let labels: Vec<&str> = disc
            .nodes
            .iter()
            .filter(|n| n.kind == TestNodeKind::Test)
            .map(|n| n.label.as_str())
            .collect();
        assert!(
            labels.contains(&"TestAdd") && labels.contains(&"TestSub"),
            "scan should find both test funcs (not the helper): {labels:?}"
        );
        assert!(
            !labels.contains(&"helper"),
            "non-test funcs excluded: {labels:?}"
        );
        let _ = std::fs::remove_dir_all(wt); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn run_task_resolved_refuses_when_the_location_is_unreadable() {
        let state = crate::testenv::IsolatedState::new();
        std::fs::create_dir_all(state.state_home().join("thegn/thegn.db")).unwrap();
        let wt = private_temp_dir();
        let task = TestTask::new("marker", "touch ran.marker", "generic");
        let outcome = run_task_resolved(wt.path().to_path_buf(), 1, task, &uncapped());
        assert_eq!(outcome.exit_code, None);
        assert!(outcome.stdout_stderr.contains("test run refused"));
        assert!(!wt.path().join("ran.marker").exists());
    }

    #[test]
    fn run_job_resolved_refuses_when_the_location_is_unreadable() {
        let state = crate::testenv::IsolatedState::new();
        std::fs::create_dir_all(state.state_home().join("thegn/thegn.db")).unwrap();
        let wt = private_temp_dir();
        let task = TestTask::new("marker", "touch ran.marker", "generic");
        let outcome = run_job_resolved(wt.path().to_path_buf(), 1, task, &uncapped(), None);
        assert_eq!(outcome.exit_code, None);
        assert!(outcome.stdout_stderr.contains("job run refused"));
        assert!(!wt.path().join("ran.marker").exists());
    }

    #[test]
    fn discover_tests_resolved_refuses_when_the_location_is_unreadable() {
        let state = crate::testenv::IsolatedState::new();
        std::fs::create_dir_all(state.state_home().join("thegn/thegn.db")).unwrap();
        let wt = private_temp_dir();
        let task = TestTask::new("marker", "touch ran.marker", "generic");
        let outcome = discover_tests_resolved(wt.path().to_path_buf(), 1, task, &uncapped());
        assert!(
            outcome
                .error
                .as_deref()
                .is_some_and(|error| error.contains("test discovery refused"))
        );
        assert!(outcome.nodes.is_empty());
    }
}

// ── Task auto-discovery ───────────────────────────────────────────────────────

/// Merge configured tasks (win by name) with auto-discovered tasks (fill gaps).
/// The final list is: all configured tasks first, then discovered tasks whose
/// names (case-insensitive) don't collide with any configured task.
pub fn merge_tasks(configured: Vec<Task>, discovered: Vec<Task>) -> Vec<Task> {
    let configured_names: std::collections::HashSet<String> = configured
        .iter()
        .map(|t| t.name.to_ascii_lowercase())
        .collect();
    let mut out = configured;
    for t in discovered {
        if !configured_names.contains(&t.name.to_ascii_lowercase()) {
            out.push(t);
        }
    }
    out
}

/// Infer `TaskKind` from a command string. Pure; no subprocess.
fn infer_kind(command: &str) -> TaskKind {
    let c = command.to_ascii_lowercase();
    if c.contains("test") || c.contains("spec") || c.contains("check --") {
        TaskKind::Test
    } else if c.contains("build") || c.contains("compile") || c.contains("make ") || c == "make" {
        TaskKind::Build
    } else if c.contains("lint")
        || c.contains("fmt")
        || c.contains("format")
        || c.contains("clippy")
        || c.contains("check")
    {
        TaskKind::Lint
    } else if c.contains("dev")
        || c.contains("serve")
        || c.contains("start")
        || c.contains("watch")
        || c.starts_with("run ")
        || c == "run"
    {
        TaskKind::Run
    } else {
        TaskKind::Custom
    }
}

fn make_task(name: impl Into<String>, command: impl Into<String>, kind: TaskKind) -> Task {
    Task {
        name: name.into(),
        command: command.into(),
        args: Vec::new(),
        cwd: None,
        env: Default::default(),
        kind,
        matcher: None,
        scope: None,
    }
}

fn discover_justfile(worktree: &Path) -> Vec<Task> {
    for name in &["justfile", "Justfile", ".justfile"] {
        let Ok(text) = std::fs::read_to_string(worktree.join(name)) else {
            continue;
        };
        let mut tasks = Vec::new();
        for line in text.lines() {
            // Recipe headers start in column 0; indented lines are recipe
            // bodies (`    echo "a: b"` is not a recipe named `echo`).
            if line.starts_with([' ', '\t']) {
                continue;
            }
            // `@name:` is a quiet recipe, still a recipe.
            let trimmed = line.trim().trim_start_matches('@');
            // Recipe header: starts with an identifier immediately followed by ':' or ' '
            // (not a comment, not an attribute, not an assignment, alias,
            // export or setting, all of which use `:=`).
            if trimmed.starts_with('#')
                || trimmed.starts_with('[')
                || has_unquoted_assignment_operator(trimmed)
                || !trimmed.contains(':')
            {
                continue;
            }
            let recipe = trimmed.split([':', ' ', '(']).next().unwrap_or("");
            if recipe.is_empty()
                || recipe.starts_with('_')
                || recipe
                    .chars()
                    .next()
                    .map(|c| c.is_ascii_digit())
                    .unwrap_or(false)
            {
                continue;
            }
            // Skip variables (UPPER_SNAKE or key := value)
            if recipe.chars().all(|c| c.is_ascii_uppercase() || c == '_') {
                continue;
            }
            let cmd = format!("just {recipe}");
            let kind = infer_kind(recipe);
            tasks.push(make_task(recipe.to_string(), cmd, kind));
        }
        return tasks;
    }
    Vec::new()
}

fn has_unquoted_assignment_operator(line: &str) -> bool {
    let mut quote = None;
    let mut escaped = false;
    for (index, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && quote.is_some() {
            escaped = true;
            continue;
        }
        if let Some(active) = quote {
            if ch == active {
                quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            '#' => break,
            ':' if line[index + ch.len_utf8()..].starts_with('=') => return true,
            _ => {}
        }
    }
    false
}

fn discover_makefile(worktree: &Path) -> Vec<Task> {
    let Ok(text) = std::fs::read_to_string(worktree.join("Makefile")) else {
        return Vec::new();
    };
    let mut phony: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(".PHONY:") {
            for t in rest.split_whitespace() {
                phony.insert(t);
            }
        }
    }
    let mut tasks = Vec::new();
    for line in text.lines() {
        // Target lines: "targetname:" not indented and not a variable assignment.
        if line.starts_with('\t') || line.starts_with(' ') || line.starts_with('#') {
            continue;
        }
        let Some(colon_pos) = line.find(':') else {
            continue;
        };
        let target = line[..colon_pos].trim();
        if target.is_empty()
            || target.starts_with('.')
            || target.contains('$')
            || target.contains('/')
        {
            continue;
        }
        // Include explicit .PHONY targets and common well-known targets.
        let well_known = matches!(
            target,
            "all" | "build" | "test" | "clean" | "install" | "run" | "fmt" | "lint" | "check"
        );
        if phony.contains(target) || well_known {
            let cmd = format!("make {target}");
            let kind = infer_kind(target);
            tasks.push(make_task(target.to_string(), cmd, kind));
        }
    }
    tasks
}

fn discover_package_json(worktree: &Path) -> Vec<Task> {
    let Ok(mut text) = std::fs::read_to_string(worktree.join("package.json")) else {
        return Vec::new();
    };
    if let Some(stripped) = text.strip_prefix('\u{feff}') {
        text = stripped.to_string();
    }
    // A real JSON parse: the top-level "scripts" object only (not a "scripts"
    // string elsewhere), with escaped quotes and braces inside commands intact.
    // serde_json's `preserve_order` keeps the manifest's script order.
    let Ok(root) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    let Some(scripts) = root.get("scripts").and_then(|s| s.as_object()) else {
        return Vec::new();
    };
    let mut tasks = Vec::new();
    for (name, command) in scripts {
        if !command.is_string() || name.is_empty() || name.starts_with('_') {
            continue;
        }
        let cmd = format!("npm run -- {}", thegn_core::util::sh_quote(name));
        let kind = infer_kind(name);
        tasks.push(make_task(name.clone(), cmd, kind));
    }
    tasks
}

fn discover_cargo_toml(worktree: &Path) -> Vec<Task> {
    if std::fs::read_to_string(worktree.join("Cargo.toml")).is_err() {
        return Vec::new();
    }
    let mut tasks = vec![
        make_task("cargo build", "cargo build", TaskKind::Build),
        make_task("cargo test", "cargo test --workspace", TaskKind::Test),
        make_task("cargo clippy", "cargo clippy --workspace", TaskKind::Lint),
        make_task("cargo fmt", "cargo fmt --all", TaskKind::Lint),
        make_task("cargo check", "cargo check --workspace", TaskKind::Lint),
    ];
    // Cargo aliases belong to .cargo/config.toml or the legacy .cargo/config.
    let alias_text = [".cargo/config", ".cargo/config.toml"]
        .into_iter()
        .find_map(|name| std::fs::read_to_string(worktree.join(name)).ok())
        .unwrap_or_default();
    // `toml::Value: FromStr` parses a single value, not a document.
    let aliases = toml::from_str::<toml::Table>(&alias_text)
        .ok()
        .and_then(|value| value.get("alias").and_then(toml::Value::as_table).cloned())
        .unwrap_or_default();
    for (name, value) in aliases {
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            continue;
        }
        let cmd = format!("cargo {name}");
        let kind = infer_kind(&value.to_string());
        tasks.push(make_task(format!("cargo {name}"), cmd, kind));
    }
    tasks
}

fn discover_go_mod(worktree: &Path) -> Vec<Task> {
    if !worktree.join("go.mod").exists() {
        return Vec::new();
    }
    vec![
        make_task("go build", "go build ./...", TaskKind::Build),
        make_task("go test", "go test ./...", TaskKind::Test),
        make_task("go vet", "go vet ./...", TaskKind::Lint),
        make_task("gofmt", "gofmt -w .", TaskKind::Lint),
    ]
}

fn discover_pyproject(worktree: &Path) -> Vec<Task> {
    let pyproject = std::fs::read_to_string(worktree.join("pyproject.toml")).unwrap_or_default();
    let tox_ini = std::fs::read_to_string(worktree.join("tox.ini")).unwrap_or_default();
    if pyproject.is_empty() && tox_ini.is_empty() {
        return Vec::new();
    }
    let mut tasks = Vec::new();
    // taskipy tasks: [tool.taskipy.tasks] or just [tasks]
    let mut in_taskipy = false;
    for line in pyproject.lines() {
        let trimmed = line.trim();
        if trimmed == "[tool.taskipy.tasks]" || trimmed == "[tasks]" {
            in_taskipy = true;
            continue;
        }
        if trimmed.starts_with('[') {
            in_taskipy = false;
        }
        if in_taskipy && let Some(eq) = trimmed.find('=') {
            let name = trimmed[..eq].trim().trim_matches('"');
            if !name.is_empty() {
                let cmd = format!("task {name}");
                let kind = infer_kind(name);
                tasks.push(make_task(name.to_string(), cmd, kind));
            }
        }
    }
    // tox uses tox.ini when present; otherwise it reads pyproject.toml.
    // Taskipy discovery above remains independent and pyproject-only.
    let mut tox_envs = HashSet::new();
    let tox_config = if worktree.join("tox.ini").is_file() {
        tox_ini.clone()
    } else {
        legacy_tox_config(&pyproject).unwrap_or_default()
    };
    for line in tox_config.lines() {
        let trimmed = line.trim();
        if let Some(env_name) = trimmed
            .strip_prefix("[testenv:")
            .and_then(|rest| rest.strip_suffix(']'))
            && !env_name.is_empty()
            && !env_name.contains(']')
            && tox_envs.insert(env_name.to_string())
        {
            tasks.push(make_task(
                format!("tox:{env_name}"),
                format!("tox -e {}", thegn_core::util::sh_quote(env_name)),
                infer_kind(env_name),
            ));
        }
    }
    tasks
}

fn legacy_tox_config(pyproject: &str) -> Option<String> {
    toml::from_str::<toml::Value>(pyproject)
        .ok()?
        .get("tool")?
        .get("tox")?
        .get("legacy_tox_ini")?
        .as_str()
        .map(str::to_owned)
}

fn discover_docker_compose(worktree: &Path) -> Vec<Task> {
    let text = [
        "docker-compose.yml",
        "docker-compose.yaml",
        "compose.yml",
        "compose.yaml",
    ]
    .iter()
    .find_map(|f| std::fs::read_to_string(worktree.join(f)).ok())
    .unwrap_or_default();
    if text.is_empty() {
        return Vec::new();
    }
    let mut tasks = Vec::new();
    let mut in_services = false;
    for line in text.lines() {
        if line.trim() == "services:" {
            in_services = true;
            continue;
        }
        if in_services {
            // Service names are at exactly 2 spaces of indentation
            if line.starts_with("  ") && !line.starts_with("   ") {
                let svc = line.trim().trim_end_matches(':');
                if !svc.is_empty() && !svc.starts_with('#') {
                    tasks.push(make_task(
                        format!("compose:{svc}"),
                        format!("docker compose up {svc}"),
                        TaskKind::Run,
                    ));
                }
            }
            // Stop at the next top-level section
            if !line.starts_with(' ') && line.contains(':') {
                in_services = false;
            }
        }
    }
    tasks
}

fn discover_procfile(worktree: &Path) -> Vec<Task> {
    let Ok(text) = std::fs::read_to_string(worktree.join("Procfile")) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let (name, _cmd) = line.split_once(':')?;
            let name = name.trim();
            if name.is_empty() || name.starts_with('#') {
                return None;
            }
            Some(make_task(
                name.to_string(),
                format!("foreman start {name}"),
                TaskKind::Run,
            ))
        })
        .collect()
}

/// Auto-discover tasks from well-known manifests in `worktree`. Does NOT run
/// any subprocesses — reads manifest files only. Results are merged with
/// configured tasks by the caller via [`merge_tasks`].
pub fn discover_all_tasks(worktree: &Path) -> Vec<Task> {
    let mut tasks = Vec::new();
    tasks.extend(discover_justfile(worktree));
    tasks.extend(discover_makefile(worktree));
    tasks.extend(discover_package_json(worktree));
    tasks.extend(discover_cargo_toml(worktree));
    tasks.extend(discover_go_mod(worktree));
    tasks.extend(discover_pyproject(worktree));
    tasks.extend(discover_docker_compose(worktree));
    tasks.extend(discover_procfile(worktree));
    tasks
}

// ── Diagnostic extraction ─────────────────────────────────────────────────────

/// Severity level for a compiler/linter/test diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DiagSeverity {
    Error = 0,
    Warning = 1,
    Info = 2,
    Hint = 3,
}

/// One structured diagnostic extracted from task output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedDiag {
    pub file: String,
    pub line: u64,
    pub col: Option<u64>,
    pub severity: DiagSeverity,
    pub message: String,
    pub source: String,
    pub code: Option<String>,
}

fn diag_severity(word: &str) -> Option<DiagSeverity> {
    match word.to_ascii_lowercase().as_str() {
        "error" | "err" => Some(DiagSeverity::Error),
        "warning" | "warn" => Some(DiagSeverity::Warning),
        "note" | "info" | "help" => Some(DiagSeverity::Info),
        "hint" => Some(DiagSeverity::Hint),
        _ => None,
    }
}

/// Extract structured diagnostics from GCC/clang, rustc, Go, and Python/pytest
/// task output. Results are capped at 500 and deduplicated by (file, line,
/// message).
pub fn extract_diagnostics(output: &str, source: &str) -> Vec<ExtractedDiag> {
    let mut out: Vec<ExtractedDiag> = Vec::new();
    let mut seen: std::collections::HashSet<(String, u64, String)> =
        std::collections::HashSet::new();

    let mut pending_rustc = None;
    for line in output.lines() {
        if out.len() >= 500 {
            break;
        }
        if let Some(header) = parse_rustc_header(line) {
            pending_rustc = Some(header);
            continue;
        }
        if line.trim_start().starts_with("--> ") {
            if let Some((severity_word, message, code)) = pending_rustc.take()
                && let Some(mut diagnostic) =
                    parse_rustc_location(line, severity_word, &message, source)
            {
                diagnostic.code = code;
                let key = (
                    diagnostic.file.clone(),
                    diagnostic.line,
                    diagnostic.message.clone(),
                );
                if seen.insert(key) {
                    out.push(diagnostic);
                }
            }
            continue;
        }
        // GCC/clang: file:line:col: severity: message
        // Also handles: file:line: severity: message (no col)
        if let Some(d) = parse_gcc_line(line, source) {
            pending_rustc = None;
            let key = (d.file.clone(), d.line, d.message.clone());
            if seen.insert(key) {
                out.push(d);
            }
            continue;
        }
        if let Some(diagnostic) = parse_go_line(line, source) {
            pending_rustc = None;
            let key = (
                diagnostic.file.clone(),
                diagnostic.line,
                diagnostic.message.clone(),
            );
            if seen.insert(key) {
                out.push(diagnostic);
            }
            continue;
        }
        // Python/pytest: "FAILED path/test.py::TestClass::test_name"
        if let Some(d) = parse_pytest_line(line, source) {
            pending_rustc = None;
            let key = (d.file.clone(), d.line, d.message.clone());
            if seen.insert(key) {
                out.push(d);
            }
        }
    }

    out.sort_by_key(|d| d.severity as u8);
    out
}

fn parse_rustc_header(line: &str) -> Option<(&'static str, String, Option<String>)> {
    let header = line.trim();
    let (severity, rest) = if let Some(rest) = header.strip_prefix("error") {
        ("error", rest)
    } else {
        let rest = header.strip_prefix("warning")?;
        ("warning", rest)
    };
    let rest = rest.strip_prefix('[').map_or(rest, |with_code| {
        with_code.split_once(']').map_or(rest, |(_, suffix)| suffix)
    });
    let rest = rest.strip_prefix(": ")?;
    let code = header
        .strip_prefix("error[")
        .or_else(|| header.strip_prefix("warning["))
        .and_then(|value| value.split_once(']'))
        .map(|(code, _)| code.to_string());
    Some((severity, rest.to_string(), code))
}

fn parse_rustc_location(
    line: &str,
    severity_word: &str,
    message: &str,
    source: &str,
) -> Option<ExtractedDiag> {
    let location = line.trim().strip_prefix("--> ")?;
    parse_gcc_line(&format!("{location}: {severity_word}: {message}"), source)
}

fn parse_go_line(line: &str, source: &str) -> Option<ExtractedDiag> {
    let line = line.trim();
    let (location, message) = line.split_once(": ")?;
    let message = message.trim();
    let (line_and_path, col) = location.rsplit_once(':')?;
    let col = col.parse::<u64>().ok()?;
    let (file, line_no) = line_and_path.rsplit_once(':')?;
    let line_no = line_no.parse::<u64>().ok()?;
    if file.is_empty()
        || message.is_empty()
        || file.contains("://")
        || !(file.contains('/') || file.contains('\\') || file.rsplit_once('.').is_some())
    {
        return None;
    }
    Some(ExtractedDiag {
        file: file.to_string(),
        line: line_no,
        col: Some(col),
        severity: DiagSeverity::Error,
        message: message.to_string(),
        source: source.to_string(),
        code: None,
    })
}

fn parse_gcc_line(line: &str, source: &str) -> Option<ExtractedDiag> {
    // Pattern: <path>:<line>[:<col>]: <severity>: <message>
    // The path segment must not start with whitespace and must not be a URL.
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    // Split on ": " to find severity keyword.
    let mut parts = line.splitn(3, ": ");
    let location = parts.next()?;
    let severity_word = parts.next()?;
    let message = parts.next().unwrap_or("").trim();

    let severity = diag_severity(severity_word)?;

    // Parse location: path:line[:col]
    let loc_parts: Vec<&str> = location.rsplitn(3, ':').collect();
    // loc_parts is reversed: [col_or_line, line_or_path, path...]
    let (file, line_no, col) = match loc_parts.len() {
        3 => {
            // path:line:col
            let col: u64 = loc_parts[0].parse().ok()?;
            let ln: u64 = loc_parts[1].parse().ok()?;
            let path = &location[..location.len() - loc_parts[0].len() - loc_parts[1].len() - 2];
            (path, ln, Some(col))
        }
        2 => {
            // path:line
            let ln: u64 = loc_parts[0].parse().ok()?;
            let path = &location[..location.len() - loc_parts[0].len() - 1];
            (path, ln, None)
        }
        _ => return None,
    };

    if file.is_empty() || file.contains("://") || file.starts_with("    ") {
        return None;
    }
    // Reject paths that don't look like file paths (contain spaces but no slash).
    if file.contains(' ') && !file.contains('/') && !file.contains('\\') {
        return None;
    }

    Some(ExtractedDiag {
        file: file.to_string(),
        line: line_no,
        col,
        severity,
        message: message.to_string(),
        source: source.to_string(),
        code: None,
    })
}

fn parse_pytest_line(line: &str, source: &str) -> Option<ExtractedDiag> {
    let line = line.trim();
    // "FAILED tests/test_foo.py::TestClass::test_name - AssertionError"
    if let Some(rest) = line.strip_prefix("FAILED ") {
        let (path_part, msg) = rest.split_once(" - ").unwrap_or((rest, "test failed"));
        let file = path_part.split("::").next().unwrap_or(path_part);
        return Some(ExtractedDiag {
            file: file.to_string(),
            line: 1,
            col: None,
            severity: DiagSeverity::Error,
            message: msg.to_string(),
            source: source.to_string(),
            code: None,
        });
    }
    // "ERROR tests/test_foo.py::TestClass::test_name"
    // "ERROR tests/test_foo.py - ModuleNotFoundError: ..." (collection error)
    if let Some(rest) = line.strip_prefix("ERROR ") {
        let node_boundary = rest.find("::");
        let (path_part, msg) = match rest.find(" - ") {
            Some(reason_boundary)
                if node_boundary.is_none_or(|node_boundary| reason_boundary > node_boundary) =>
            {
                (
                    &rest[..reason_boundary],
                    &rest[reason_boundary + " - ".len()..],
                )
            }
            _ => (rest, "test error"),
        };
        let file = path_part.split("::").next().unwrap_or(path_part).trim();
        return Some(ExtractedDiag {
            file: file.to_string(),
            line: 1,
            col: None,
            severity: DiagSeverity::Error,
            message: msg.to_string(),
            source: source.to_string(),
            code: None,
        });
    }
    None
}

#[cfg(test)]
mod discovery_tests {
    use super::*;

    fn temp_dir2(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("tg-disc-{tag}"));
        let _ = std::fs::remove_dir_all(&d); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn merge_tasks_configured_wins() {
        let configured = vec![make_task("test", "my test runner", TaskKind::Test)];
        let discovered = vec![
            make_task("test", "cargo test", TaskKind::Test),
            make_task("build", "cargo build", TaskKind::Build),
        ];
        let merged = merge_tasks(configured, discovered);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].command, "my test runner");
        assert_eq!(merged[1].name, "build");
    }

    #[test]
    fn discover_justfile_recipes() {
        let dir = temp_dir2("just");
        std::fs::write(
            dir.join("Justfile"),
            "build:\n    cargo build\n\ntest:\n    cargo test\n\n_hidden:\n    echo hidden\n",
        )
        .unwrap();
        let tasks = discover_justfile(&dir);
        let names: Vec<&str> = tasks.iter().map(|t| t.name.as_str()).collect();
        assert!(names.contains(&"build"), "{names:?}");
        assert!(names.contains(&"test"), "{names:?}");
        assert!(
            !names.contains(&"_hidden"),
            "hidden recipes excluded: {names:?}"
        );
        let _ = std::fs::remove_dir_all(dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn discover_justfile_ignores_bodies_and_assignments() {
        let dir = temp_dir2("just-bodies");
        std::fs::write(
            dir.join("justfile"),
            "set shell := [\"bash\", \"-c\"]\n\
             alias t := test\n\
             export FOO := \"x\"\n\
             target_dir := \"target\"\n\
             [group('dev')]\n\
             build:\n    echo \"step: one\"\n    curl http://build-host-1:8080/x\n\n\
             special tag='a:=b':\n    echo special\n\n\
             @quiet arg=\"a\":\n    echo quiet\n\n\
             test *args:\n\tcargo test {{args}}\n",
        )
        .unwrap();
        let names: Vec<String> = discover_justfile(&dir)
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(names, ["build", "special", "quiet", "test"], "{names:?}");
        let _ = std::fs::remove_dir_all(dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn discover_package_json_escaped_quotes_and_braces() {
        let dir = temp_dir2("npm-escaped");
        std::fs::write(
            dir.join("package.json"),
            r#"{"files":["scripts"],"config":{"a":"b"},"scripts":{"lint":"eslint \"src/**\"","env":"echo ${HOME}","test":"jest","weird":1}}"#,
        )
        .unwrap();
        let names: Vec<String> = discover_package_json(&dir)
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(names, ["lint", "env", "test"], "{names:?}");
        let _ = std::fs::remove_dir_all(dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn discover_package_json_preserves_escaped_script_name_as_one_argument() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"scripts":{"lint\u0020docs":"eslint ."}}"#,
        )
        .unwrap();
        let tasks = discover_package_json(dir.path());
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].name, "lint docs");
        assert_eq!(tasks[0].command, "npm run -- 'lint docs'");
    }

    #[test]
    fn discover_package_json_accepts_utf8_bom() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            "\u{feff}{\"scripts\":{\"test\":\"jest\"}}",
        )
        .unwrap();
        let tasks = discover_package_json(dir.path());
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].name, "test");
    }

    #[test]
    fn discover_pyproject_reads_tox_ini_alongside_pyproject() {
        let dir = temp_dir2("py-tox");
        std::fs::write(
            dir.join("pyproject.toml"),
            "[project]\nname = \"demo\"\n\n[tool.taskipy.tasks]\nfmt = \"black .\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("tox.ini"),
            "[tox]\nenvlist = py311\n\n[testenv:lint]\ncommands = ruff .\n",
        )
        .unwrap();
        let names: Vec<String> = discover_pyproject(&dir)
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(names, ["fmt", "tox:lint"], "{names:?}");
        let _ = std::fs::remove_dir_all(dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn discover_pyproject_uses_tox_ini_in_preference_to_legacy_pyproject() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pyproject.toml"),
            "[tool.taskipy.tasks]\nfmt = \"black .\"\n\n[tool.tox]\n\
             legacy_tox_ini = \"\"\"\n[testenv:types]\ncommands = mypy .\n\"\"\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("tox.ini"),
            "[testenv:lint]\ncommands = ruff .\n\n[testenv:broken] trailing text\n",
        )
        .unwrap();
        let tasks = discover_pyproject(dir.path());
        let names: Vec<String> = tasks.iter().map(|task| task.name.clone()).collect();
        assert_eq!(names, ["fmt", "tox:lint"], "{names:?}");
        assert_eq!(tasks[1].command, "tox -e lint");
    }

    #[test]
    fn extract_diagnostics_pytest_collection_error_file() {
        let output = "ERROR tests/test_baz.py - ModuleNotFoundError: No module named 'x'\n";
        let diags = extract_diagnostics(output, "pytest");
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0].file, "tests/test_baz.py");
        assert_eq!(diags[0].message, "ModuleNotFoundError: No module named 'x'");

        let node_id = extract_diagnostics(
            "ERROR tests/unit - slow/test_api.py::test_setup\n",
            "pytest",
        );
        assert_eq!(node_id.len(), 1, "{node_id:?}");
        assert_eq!(node_id[0].file, "tests/unit - slow/test_api.py");
        assert_eq!(node_id[0].message, "test error");
    }

    fn scan_out(exit_code: Option<i32>, text: &str) -> CapOutput {
        CapOutput {
            exit_code,
            truncated: false,
            timed_out: false,
            stopped: false,
            text: text.to_string(),
            stdout: text.to_string(),
        }
    }

    #[test]
    fn remote_scan_failure_is_reported() {
        // Clean: matches, or rg/grep's "no matches" exit 1.
        assert_eq!(scan_failure(&scan_out(Some(0), ""), true, true), None);
        assert_eq!(scan_failure(&scan_out(Some(1), ""), true, true), None);
        // A spawn failure or a missing remote tool is not an empty tree.
        assert_eq!(
            scan_failure(
                &scan_out(None, "failed to spawn task: No such file"),
                true,
                false
            )
            .as_deref(),
            Some("failed to spawn task: No such file")
        );
        assert_eq!(
            scan_failure(&scan_out(Some(127), ""), true, false).as_deref(),
            Some("test source scan failed (exit 127)")
        );
        // Partial errors that still found tests keep the tests.
        assert_eq!(
            scan_failure(&scan_out(Some(2), "a.go:1:func TestA"), false, true),
            None
        );
    }

    #[test]
    fn remote_scan_discovery_outcome_distinguishes_setup_failure_from_no_matches() {
        let task = TestTask::new("go test", "go test ./...", "go-test");
        let setup_failure = scan_discovery_outcome(
            "worktree".into(),
            1,
            task.clone(),
            Vec::new(),
            &scan_out(Some(1), "cd: worktree: No such file or directory"),
            false,
        );
        assert!(setup_failure.error.is_some());

        let no_matches = scan_discovery_outcome(
            "worktree".into(),
            1,
            task,
            Vec::new(),
            &scan_out(Some(1), ""),
            true,
        );
        assert_eq!(no_matches.error, None);
    }

    #[test]
    fn discover_package_json_scripts() {
        let dir = temp_dir2("npm");
        std::fs::write(
            dir.join("package.json"),
            r#"{"name":"demo","scripts":{"build":"tsc","test":"jest","lint":"eslint ."}}"#,
        )
        .unwrap();
        let tasks = discover_package_json(&dir);
        let names: Vec<&str> = tasks.iter().map(|t| t.name.as_str()).collect();
        assert!(names.contains(&"build"), "{names:?}");
        assert!(names.contains(&"test"), "{names:?}");
        assert!(names.contains(&"lint"), "{names:?}");
        let _ = std::fs::remove_dir_all(dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn discover_cargo_toml_canonical_tasks() {
        let dir = temp_dir2("cargo");
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname=\"demo\"\n").unwrap();
        let tasks = discover_cargo_toml(&dir);
        let names: Vec<&str> = tasks.iter().map(|t| t.name.as_str()).collect();
        assert!(names.contains(&"cargo build"), "{names:?}");
        assert!(names.contains(&"cargo test"), "{names:?}");
        assert!(names.contains(&"cargo clippy"), "{names:?}");
        let _ = std::fs::remove_dir_all(dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn discover_cargo_aliases_from_config_not_manifest() {
        let dir = temp_dir2("cargo-alias");
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname=\"demo\"\n[alias]\nwrong = \"test\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.join(".cargo")).unwrap();
        std::fs::write(
            dir.join(".cargo/config.toml"),
            "[alias] # Cargo permits comments on table headers\nci = \"test --workspace\"\n\"bad;touch-PWNED\" = \"test\"\n",
        )
        .unwrap();
        let tasks = discover_cargo_toml(&dir);
        let names: Vec<&str> = tasks.iter().map(|task| task.name.as_str()).collect();
        assert!(names.contains(&"cargo ci"), "{names:?}");
        assert!(!names.contains(&"cargo wrong"), "{names:?}");
        assert!(
            !names.iter().any(|name| name.contains("PWNED")),
            "{names:?}"
        );
        assert_eq!(
            tasks
                .iter()
                .find(|task| task.name == "cargo ci")
                .unwrap()
                .command,
            "cargo ci"
        );
        let _ = std::fs::remove_dir_all(dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn discover_cargo_aliases_prefers_legacy_config_when_both_exist() {
        let dir = temp_dir2("cargo-alias-precedence");
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname=\"demo\"\n").unwrap();
        std::fs::create_dir_all(dir.join(".cargo")).unwrap();
        std::fs::write(dir.join(".cargo/config"), "[alias]\nlegacy = \"test\"\n").unwrap();
        std::fs::write(
            dir.join(".cargo/config.toml"),
            "[alias]\nmodern = \"check\"\n",
        )
        .unwrap();
        let tasks = discover_cargo_toml(&dir);
        let names: Vec<&str> = tasks.iter().map(|task| task.name.as_str()).collect();
        assert!(names.contains(&"cargo legacy"), "{names:?}");
        assert!(!names.contains(&"cargo modern"), "{names:?}");
        let _ = std::fs::remove_dir_all(dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn has_just_test_accepts_parameterized_and_quiet_headers() {
        let dir = temp_dir2("just-test-header");
        std::fs::write(dir.join("justfile"), "@test filter='':\n    echo ok\n").unwrap();
        assert!(has_just_test(&dir));
        std::fs::write(dir.join("justfile"), "test:=value\n").unwrap();
        assert!(!has_just_test(&dir));
        std::fs::write(dir.join("justfile"), "test := \"value\"\n").unwrap();
        assert!(!has_just_test(&dir));
        std::fs::write(dir.join("justfile"), "test:build\n").unwrap();
        assert!(has_just_test(&dir));
        std::fs::write(dir.join("justfile"), "@test:\n    echo ok\n").unwrap();
        assert!(has_just_test(&dir));
        std::fs::write(dir.join("justfile"), "    test:\n").unwrap();
        assert!(!has_just_test(&dir));
        let _ = std::fs::remove_dir_all(dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn older_generation_cannot_replace_newer_registered_slot() {
        let slot = "test-generation-race";
        let newer_cancel = Arc::new(AtomicBool::new(false));
        assert!(register_slot(slot, 2, Arc::clone(&newer_cancel)));
        let older_cancel = Arc::new(AtomicBool::new(false));
        assert!(!register_slot(slot, 1, Arc::clone(&older_cancel)));
        assert!(older_cancel.load(Ordering::Acquire));
        assert!(!newer_cancel.load(Ordering::Acquire));
        assert_eq!(
            registry().lock().unwrap().get(slot).map(|entry| entry.0),
            Some(2)
        );
        cancel_slot(slot);
    }

    #[test]
    fn older_pending_start_is_rejected_after_newer_run_finishes() {
        let dir = super::tests::private_temp_dir();
        let slot = test_slot(dir.path());
        let newer_cancel = Arc::new(AtomicBool::new(false));
        assert!(register_slot(&slot, 2, Arc::clone(&newer_cancel)));
        assert!(!finish_slot(&slot, 2));
        assert!(!registry().lock().unwrap().contains_key(&slot));
        assert!(!slot_active(dir.path()));
        let older_cancel = Arc::new(AtomicBool::new(false));
        assert!(!register_slot(&slot, 1, Arc::clone(&older_cancel)));
        assert!(older_cancel.load(Ordering::Acquire));
        assert!(!slot_active(dir.path()));
    }

    #[test]
    fn extract_diagnostics_gcc_style() {
        let output = "src/main.rs:10:5: error: unused variable `x`\n\
                      src/lib.rs:20:3: warning: deprecated function\n\
                      not a diagnostic line\n";
        let diags = extract_diagnostics(output, "cargo");
        assert_eq!(diags.len(), 2, "{diags:?}");
        assert_eq!(diags[0].severity, DiagSeverity::Error);
        assert_eq!(diags[0].file, "src/main.rs");
        assert_eq!(diags[0].line, 10);
        assert_eq!(diags[1].severity, DiagSeverity::Warning);
    }

    #[test]
    fn extract_diagnostics_rustc_and_go_styles() {
        let output = "error[E0308]: mismatched types\n\
                      --> src/main.rs:4:5\n\
                      warning: unused variable\n\
                       --> src/lib.rs:8:3\n\
                      ./x.go:10:2: undefined: y\n";
        let diagnostics = extract_diagnostics(output, "compiler");
        assert_eq!(diagnostics.len(), 3, "{diagnostics:?}");
        let rust = diagnostics
            .iter()
            .find(|diag| diag.file == "src/main.rs")
            .unwrap();
        assert_eq!(rust.code.as_deref(), Some("E0308"));
        assert_eq!(rust.message, "mismatched types");
        assert!(diagnostics.iter().any(|diag| diag.file == "./x.go"
            && diag.line == 10
            && diag.col == Some(2)
            && diag.message == "undefined: y"));
    }

    #[test]
    fn locationless_rustc_warning_does_not_borrow_the_next_error_location() {
        let output = "warning: cargo metadata warning\n\
                      error[E0308]: mismatched types\n\
                       --> src/main.rs:4:5\n";
        let diagnostics = extract_diagnostics(output, "cargo");
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].file, "src/main.rs");
        assert_eq!(diagnostics[0].severity, DiagSeverity::Error);
        assert_eq!(diagnostics[0].message, "mismatched types");
    }

    #[test]
    fn extract_diagnostics_preserves_go_message_colons_and_rejects_timestamps() {
        let output = "./x.go:10:2: undefined: y\nC:\\src\\x.go:11:4: undefined: z: detail\n12:34:56: starting\n";
        let diagnostics = extract_diagnostics(output, "compiler");
        assert_eq!(diagnostics.len(), 2, "{diagnostics:?}");
        assert!(diagnostics.iter().any(|diag| {
            diag.file == "./x.go"
                && diag.line == 10
                && diag.col == Some(2)
                && diag.message == "undefined: y"
        }));
        assert!(diagnostics.iter().any(|diag| {
            diag.file == "C:\\src\\x.go"
                && diag.line == 11
                && diag.col == Some(4)
                && diag.message == "undefined: z: detail"
        }));
    }

    #[test]
    fn extract_diagnostics_pytest_style() {
        let output = "FAILED tests/test_foo.py::TestBar::test_something - AssertionError: 1 != 2\n\
                      ERROR tests/test_baz.py::TestQux::test_other\n";
        let diags = extract_diagnostics(output, "pytest");
        assert_eq!(diags.len(), 2, "{diags:?}");
        assert!(diags.iter().all(|d| d.severity == DiagSeverity::Error));
        assert!(
            diags.iter().any(|d| d.file == "tests/test_foo.py"),
            "{diags:?}"
        );
    }

    #[test]
    fn extract_diagnostics_deduplicates() {
        let line = "src/main.rs:5:1: error: duplicate symbol\n";
        let output = line.repeat(5);
        let diags = extract_diagnostics(&output, "cargo");
        assert_eq!(diags.len(), 1, "should deduplicate: {diags:?}");
    }

    #[test]
    fn slot_active_reflects_registry() {
        let wt = temp_dir2("slot");
        assert!(!slot_active(&wt), "no slot registered yet");
        let slot = test_slot(&wt);
        registry()
            .lock()
            .unwrap()
            .insert(slot.clone(), (1, Arc::new(AtomicBool::new(false))));
        assert!(slot_active(&wt), "active while a test slot is registered");
        registry().lock().unwrap().remove(&slot);
        assert!(!slot_active(&wt), "inactive after the slot clears");
        let _ = std::fs::remove_dir_all(wt); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn discover_makefile_phony_targets() {
        let dir = temp_dir2("make");
        std::fs::write(
            dir.join("Makefile"),
            ".PHONY: build test clean\nbuild:\n\tcargo build\ntest:\n\tcargo test\nclean:\n\trm -rf target\n",
        ).unwrap();
        let tasks = discover_makefile(&dir);
        let names: Vec<&str> = tasks.iter().map(|t| t.name.as_str()).collect();
        assert!(names.contains(&"build"), "{names:?}");
        assert!(names.contains(&"test"), "{names:?}");
        assert!(names.contains(&"clean"), "{names:?}");
        let _ = std::fs::remove_dir_all(dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }
}
