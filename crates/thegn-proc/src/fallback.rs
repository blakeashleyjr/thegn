use crate::{
    Capture, Containment, End, GroupState, InputFeed, Leader, LeaderExit, Limits, POLL_INTERVAL,
    Run, StdinHandoff, Stream, StreamConsumer, Which, aggregate_fit,
};
use std::{
    io::{self, Read, Write},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(windows)]
use std::os::windows::io::{FromRawHandle, OwnedHandle};

#[cfg(windows)]
use crate::{OwnedChild, OwnedPipeRequest, OwnedPipes, TreeOwner, TreeStopOutcome, TreeStopState};

#[cfg(windows)]
use std::os::windows::{io::AsRawHandle, process::CommandExt};

#[cfg(all(test, windows))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum SpawnFailurePoint {
    Assignment,
    Resume,
    CleanupTermination,
}

#[cfg(all(test, windows))]
thread_local! {
    static SPAWN_FAILURE_POINT: std::cell::Cell<Option<SpawnFailurePoint>> =
        const { std::cell::Cell::new(None) };
    static JOB_ACCOUNTING_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static CLEANUP_WAIT_TIMEOUT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Number of armed owner drops on this thread that wait-confirmed the leader's exit.
    static DROP_REAPED_LEADERS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static PROCESS_RESUME_CALLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(all(test, windows))]
fn take_spawn_failure(point: SpawnFailurePoint) -> bool {
    SPAWN_FAILURE_POINT.with(|slot| {
        if slot.get() == Some(point) {
            slot.set(None);
            true
        } else {
            false
        }
    })
}

/// Test seam run by the supervision loop right after it first observes the leader's exit, before
/// the next drain; tests use it to queue output that the next drain must handle.
#[cfg(test)]
type LeaderExitHook = fn(&SyncSender<Message>);

#[cfg(test)]
thread_local! {
    static AFTER_LEADER_EXIT: std::cell::Cell<Option<LeaderExitHook>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn after_leader_exit_observed(tx: &SyncSender<Message>) {
    if let Some(hook) = AFTER_LEADER_EXIT.with(std::cell::Cell::take) {
        hook(tx);
    }
}

#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::CloseHandle,
    System::{
        IO::CancelIoEx,
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
            QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
        },
        Threading::CREATE_SUSPENDED,
    },
};

#[cfg(windows)]
struct GroupGuard(OwnedHandle);

#[cfg(windows)]
fn assert_send_contract<T: Send>() {}

#[cfg(windows)]
const _: fn() = assert_send_contract::<TreeOwner>;

#[cfg(windows)]
const _: fn() = assert_send_contract::<OwnedChild>;

#[cfg(not(windows))]
struct GroupGuard;

#[cfg(not(windows))]
impl GroupGuard {
    fn terminate(&self) {}
    fn is_empty(&self) -> bool {
        true
    }
    fn detach(&self) -> bool {
        true
    }
}

#[cfg(windows)]
impl GroupGuard {
    fn terminate(&self) -> bool {
        // SAFETY: the job handle remains owned by this guard for the call.
        unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) != 0 }
    }

    fn is_empty(&self) -> bool {
        self.active_processes().is_ok_and(|active| active == 0)
    }

    fn active_processes(&self) -> io::Result<u32> {
        #[cfg(all(test, windows))]
        if JOB_ACCOUNTING_FAILURE.with(std::cell::Cell::get) {
            return Err(io::Error::other("injected Job Object accounting failure"));
        }
        let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a correctly-sized writable output buffer.
        if unsafe {
            QueryInformationJobObject(
                self.0.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        } == 0
        {
            Err(io::Error::last_os_error())
        } else {
            Ok(info.ActiveProcesses)
        }
    }

    fn detach(&self) -> bool {
        let info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: resetting the owned job's limits removes kill-on-close for a
        // deliberate LeaderExit::Detach run.
        unsafe {
            SetInformationJobObject(
                self.0.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) != 0
        }
    }
}

#[cfg(windows)]
const MAX_OWNER_PHASE: Duration = Duration::from_secs(30);

#[cfg(windows)]
fn owner_deadline(budget: Duration) -> Instant {
    Instant::now() + budget.min(MAX_OWNER_PHASE)
}

#[cfg(windows)]
pub(super) struct TreeOwnerInner {
    child: Child,
    job: GroupGuard,
    /// Cleared by `stop`, whose bounded phases already decided the outcome;
    /// while set, drop kills the job and waits for the leader.
    armed: bool,
}

#[cfg(windows)]
impl Drop for TreeOwnerInner {
    fn drop(&mut self) {
        if !self.armed {
            // `stop` already ran its bounded teardown. A leader it reported as
            // `Detached` must not be waited for again here; closing the job
            // handle still requests kill-on-close.
            return;
        }
        // Closing the job handle only requests asynchronous termination, so
        // terminate explicitly and wait for the leader, as the Unix guard does.
        let job_terminated = self.job.terminate();
        // `Child::kill` also succeeds when the leader has already exited.
        let leader_terminated = self.child.kill().is_ok();
        if !job_terminated && !leader_terminated {
            // Neither termination request was accepted: an unbounded wait could
            // hang on a live leader, so leave it to kill-on-close.
            return;
        }
        match self.child.wait() {
            Ok(_status) => {
                #[cfg(test)]
                DROP_REAPED_LEADERS.with(|count| count.set(count.get() + 1));
            }
            Err(_unconfirmed) => {
                // Best effort: drop has no channel to report a failed wait.
            }
        }
    }
}

#[cfg(windows)]
impl TreeOwnerInner {
    #[cfg(test)]
    pub(super) fn leader_exited(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }

    fn wait_job_empty(&self, deadline: Instant) -> io::Result<bool> {
        let mut backoff = crate::POLL_INTERVAL;
        loop {
            if self.job.active_processes()? == 0 {
                return Ok(true);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            thread::sleep(backoff.min(remaining));
            backoff = crate::next_backoff(backoff, remaining);
        }
    }

    fn reap_leader(&mut self, kill_settle: Duration) -> crate::Leader {
        let deadline = owner_deadline(kill_settle);
        let mut backoff = crate::POLL_INTERVAL;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return crate::Leader::Reaped(status),
                Ok(None) => {}
                Err(error) => return crate::Leader::ReapFailed(error),
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return crate::Leader::Detached;
            }
            thread::sleep(backoff.min(remaining));
            backoff = crate::next_backoff(backoff, remaining);
        }
    }

    pub(super) fn stop(mut self, term_grace: Duration, kill_settle: Duration) -> TreeStopOutcome {
        let term_grace = term_grace.min(MAX_OWNER_PHASE);
        let kill_settle = kill_settle.min(MAX_OWNER_PHASE);
        let state = match self.job.active_processes() {
            Ok(0) => TreeStopState::Drained,
            _active => {
                if term_grace > Duration::ZERO
                    && matches!(self.wait_job_empty(owner_deadline(term_grace)), Ok(true))
                {
                    TreeStopState::Drained
                } else {
                    let terminated = self.job.terminate();
                    match self.wait_job_empty(owner_deadline(kill_settle)) {
                        Ok(true) if terminated => TreeStopState::Terminated,
                        Ok(true) => TreeStopState::Drained,
                        _ => TreeStopState::Unverified,
                    }
                }
            }
        };
        let leader = self.reap_leader(kill_settle);
        self.armed = false;
        TreeStopOutcome { state, leader }
    }
}

#[cfg(windows)]
struct SpawnSetupFailure {
    error: io::Error,
    cleanup_complete: bool,
}

#[cfg(windows)]
fn spawn_owned(cmd: &mut Command) -> io::Result<(Child, GroupGuard)> {
    spawn_owned_with_setup(cmd).map_err(|failure| failure.error)
}

#[cfg(windows)]
fn spawn_owned_with_setup(cmd: &mut Command) -> Result<(Child, GroupGuard), SpawnSetupFailure> {
    // Create and configure the job before spawning; no user code can escape
    // between process creation and assignment because the child starts paused.
    // SAFETY: the handle is either transferred to OwnedHandle or closed below.
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return Err(SpawnSetupFailure {
            error: io::Error::last_os_error(),
            cleanup_complete: true,
        });
    }
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: `info` is the documented structure for this information class.
    if unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    } == 0
    {
        let error = io::Error::last_os_error();
        unsafe { CloseHandle(job) };
        return Err(SpawnSetupFailure {
            error,
            cleanup_complete: true,
        });
    }
    cmd.creation_flags(CREATE_SUSPENDED);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => {
            unsafe { CloseHandle(job) };
            return Err(SpawnSetupFailure {
                error,
                cleanup_complete: true,
            });
        }
    };
    // SAFETY: the child is still suspended and its process handle is live.
    #[cfg(all(test, windows))]
    let assignment_error = if take_spawn_failure(SpawnFailurePoint::Assignment) {
        Some(io::Error::other("injected Job Object assignment failure"))
    } else {
        None
    };
    #[cfg(not(all(test, windows)))]
    let assignment_error: Option<io::Error> = None;
    let assignment_error = assignment_error.or_else(|| {
        if unsafe { AssignProcessToJobObject(job, child.as_raw_handle()) } == 0 {
            Some(io::Error::last_os_error())
        } else {
            None
        }
    });
    if let Some(error) = assignment_error {
        let cleanup = terminate_and_reap(&mut child, None);
        let cleanup_complete = cleanup.is_ok();
        unsafe { CloseHandle(job) };
        return Err(SpawnSetupFailure {
            error: cleanup_error(error, cleanup),
            cleanup_complete,
        });
    }
    // SAFETY: `job` is a live, uniquely-owned kernel handle from CreateJobObjectW.
    let guard = GroupGuard(unsafe { OwnedHandle::from_raw_handle(job) });
    #[cfg(all(test, windows))]
    let resume_result = if take_spawn_failure(SpawnFailurePoint::Resume) {
        Err(io::Error::other("injected initial thread resume failure"))
    } else {
        resume_suspended_process(child.as_raw_handle())
    };
    #[cfg(not(all(test, windows)))]
    let resume_result = resume_suspended_process(child.as_raw_handle());
    if let Err(error) = resume_result {
        let terminated = guard.terminate();
        drop(guard);
        let cleanup = terminate_and_reap(&mut child, Some(terminated));
        let cleanup_complete = cleanup.is_ok();
        return Err(SpawnSetupFailure {
            error: cleanup_error(error, cleanup),
            cleanup_complete,
        });
    }
    Ok((child, guard))
}

#[cfg(windows)]
fn terminate_and_reap(child: &mut Child, job_termination: Option<bool>) -> io::Result<()> {
    #[cfg(all(test, windows))]
    let kill_result = if take_spawn_failure(SpawnFailurePoint::CleanupTermination) {
        Err(io::Error::other("injected cleanup termination failure"))
    } else {
        child.kill()
    };
    #[cfg(not(all(test, windows)))]
    let kill_result = child.kill();
    let mut termination_errors = Vec::new();
    if job_termination == Some(false) {
        termination_errors.push("Job Object termination failed".to_owned());
    }
    if let Err(error) = kill_result {
        termination_errors.push(error.to_string());
    }
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        #[cfg(all(test, windows))]
        if CLEANUP_WAIT_TIMEOUT.with(|flag| flag.replace(false)) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "injected cleanup wait timeout",
            ));
        }
        match child.try_wait() {
            Ok(Some(_)) => return Ok(()),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "child exit could not be confirmed during cleanup{}",
                        if termination_errors.is_empty() {
                            String::new()
                        } else {
                            format!(": {}", termination_errors.join("; "))
                        }
                    ),
                ));
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(windows)]
fn cleanup_error(spawn_error: io::Error, cleanup: io::Result<()>) -> io::Error {
    match cleanup {
        Ok(()) => spawn_error,
        Err(cleanup_error) => io::Error::new(
            spawn_error.kind(),
            format!("{spawn_error}; incomplete child cleanup: {cleanup_error}"),
        ),
    }
}

#[cfg(not(windows))]
fn spawn_owned(cmd: &mut Command) -> io::Result<(Child, GroupGuard)> {
    cmd.spawn().map(|child| (child, GroupGuard))
}

#[cfg(windows)]
pub(super) fn spawn_tree(cmd: &mut Command, requested: OwnedPipeRequest) -> io::Result<OwnedChild> {
    cmd.stdin(if requested.stdin {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    cmd.stdout(if requested.stdout {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    cmd.stderr(if requested.stderr {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let (mut child, job) = spawn_owned(cmd)?;
    let pipes = OwnedPipes {
        stdin: child.stdin.take(),
        stdout: child.stdout.take(),
        stderr: child.stderr.take(),
    };
    Ok(OwnedChild {
        owner: TreeOwner {
            inner: TreeOwnerInner {
                child,
                job,
                armed: true,
            },
        },
        pipes,
    })
}

#[cfg(windows)]
pub(super) fn spawn_streaming_tree(
    cmd: &mut Command,
    _deadline: Instant,
) -> Result<OwnedChild, (io::Error, bool)> {
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    let (mut child, job) =
        spawn_owned_with_setup(cmd).map_err(|failure| (failure.error, failure.cleanup_complete))?;
    let pipes = OwnedPipes {
        stdin: child.stdin.take(),
        stdout: child.stdout.take(),
        stderr: child.stderr.take(),
    };
    Ok(OwnedChild {
        owner: TreeOwner {
            inner: TreeOwnerInner {
                child,
                job,
                armed: true,
            },
        },
        pipes,
    })
}

#[cfg(windows)]
fn active_containment() -> Containment {
    Containment::ProcessGroup
}

#[cfg(not(windows))]
fn active_containment() -> Containment {
    Containment::DirectChildOnly
}

#[cfg(windows)]
fn resume_suspended_process(process: std::os::windows::io::RawHandle) -> io::Result<()> {
    #[cfg(all(test, windows))]
    PROCESS_RESUME_CALLS.with(|calls| calls.set(calls.get() + 1));
    // SAFETY: `process` is the live process handle owned by the suspended Child.
    let status = unsafe { NtResumeProcess(process) };
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "NtResumeProcess failed with NTSTATUS 0x{:08X}",
            status as u32
        )))
    }
}

#[cfg(windows)]
#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtResumeProcess(process_handle: std::os::windows::io::RawHandle) -> i32;
}

/// How long to wait for a cancelled stdin feeder to stop before cancelling it again.
const FEED_CANCEL_RETRY: Duration = Duration::from_millis(1);

/// Lock the feeder's "stdin is still open" flag, which no panic can leave half-written.
fn lock_open(open: &Mutex<bool>) -> std::sync::MutexGuard<'_, bool> {
    open.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Write `payload` to `out`, returning how many bytes were accepted even when the write fails.
fn feed_stdin<W: Write>(
    out: &mut W,
    payload: &[u8],
    progress: &AtomicU64,
) -> (u64, io::Result<()>) {
    let mut written = 0_usize;
    while written < payload.len() {
        // Keep each unconfirmed Windows pipe write bounded. Successful chunks are independently
        // visible even if the child closes stdin while the next write is pending.
        let end = written.saturating_add(1024).min(payload.len());
        match out.write(&payload[written..end]) {
            Ok(0) => {
                return (written as u64, Err(io::ErrorKind::WriteZero.into()));
            }
            Ok(count) => {
                written += count;
                progress.store(written as u64, Ordering::Release);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return (written as u64, Err(error)),
        }
    }
    (written as u64, Ok(()))
}

enum Message {
    Bytes(Which, Vec<u8>),
    Eof(Which),
    ReadError(Which),
}

#[derive(Default)]
struct ReaderCompletion {
    stdout_failed: bool,
    stderr_failed: bool,
}

impl ReaderCompletion {
    /// Record that `which` ended without EOF: a read error, or no reader thread to read it.
    fn mark_failed(&mut self, which: Which) {
        match which {
            Which::Stdout => self.stdout_failed = true,
            Which::Stderr => self.stderr_failed = true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DrainOutcome {
    limit: Option<Which>,
    drained: bool,
    /// The bounded batch was full and another pass may be needed immediately.
    busy: bool,
}

/// Read `pipe` into `tx` until EOF. Once the run is over (receiver gone), a reader whose run
/// ended `Detached` keeps reading and discarding until EOF so surviving group members that still
/// hold the pipe do not get a broken pipe; any other run closes the pipe.
fn reader<R: Read + Send + 'static>(
    mut pipe: R,
    which: Which,
    tx: SyncSender<Message>,
    sink: Arc<AtomicBool>,
) {
    const CHUNK: usize = 8192;
    let mut buf = vec![0_u8; CHUNK];
    let mut discarding = false;
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => {
                if tx.send(Message::Eof(which)).is_err() {
                    // The run is over; nothing is left to tell.
                }
                break;
            }
            Ok(count) => {
                if discarding {
                    continue;
                }
                buf.truncate(count);
                if tx.send(Message::Bytes(which, buf)).is_err() {
                    buf = vec![0_u8; CHUNK];
                    if sink.load(Ordering::Acquire) {
                        discarding = true;
                    } else {
                        break;
                    }
                } else {
                    buf = vec![0_u8; CHUNK];
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => {
                drop(tx.send(Message::ReadError(which)));
                break;
            }
        }
    }
}

/// Start a reader thread for `pipe` through `spawn`. Returns `false` when a pipe was given but no
/// reader thread could be created: the pipe is dropped (closed) and no `Eof` or `ReadError` will
/// ever arrive for `which`, so the caller must record the stream as failed.
fn start_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
    which: Which,
    tx: &SyncSender<Message>,
    sink: &Arc<AtomicBool>,
    spawn: &mut dyn FnMut(Box<dyn FnOnce() + Send>) -> io::Result<()>,
) -> bool {
    let Some(pipe) = pipe else {
        return true;
    };
    let sender = tx.clone();
    let sink = Arc::clone(sink);
    spawn(Box::new(move || reader(pipe, which, sender, sink))).is_ok()
}

/// Start the stdout and stderr readers, marking a stream whose reader could not be spawned as
/// failed so stream completion does not wait for a message that can never come.
fn start_readers<O, E>(
    stdout: Option<O>,
    stderr: Option<E>,
    tx: &SyncSender<Message>,
    sink: &Arc<AtomicBool>,
    completion: &mut ReaderCompletion,
    spawn: &mut dyn FnMut(Box<dyn FnOnce() + Send>) -> io::Result<()>,
) where
    O: Read + Send + 'static,
    E: Read + Send + 'static,
{
    if !start_reader(stdout, Which::Stdout, tx, sink, spawn) {
        completion.mark_failed(Which::Stdout);
    }
    if !start_reader(stderr, Which::Stderr, tx, sink, spawn) {
        completion.mark_failed(Which::Stderr);
    }
}

fn spawn_reader_thread(work: Box<dyn FnOnce() + Send>) -> io::Result<()> {
    thread::Builder::new()
        .name("thegn-proc-read".to_owned())
        .spawn(work)
        .map(drop)
}

fn append(capture: &mut Capture, stream: Stream, bytes: &[u8]) -> bool {
    capture.total = capture.total.saturating_add(bytes.len() as u64);
    match stream {
        Stream::Null => false,
        Stream::Head { cap } => {
            let remaining = cap.saturating_sub(capture.bytes.len());
            capture
                .bytes
                .extend_from_slice(&bytes[..bytes.len().min(remaining)]);
            if bytes.len() > remaining {
                capture.truncated = true;
            }
            false
        }
        Stream::HeadOrFail { cap } => {
            let remaining = cap.saturating_sub(capture.bytes.len());
            capture
                .bytes
                .extend_from_slice(&bytes[..bytes.len().min(remaining)]);
            if bytes.len() > remaining {
                capture.truncated = true;
                true
            } else {
                false
            }
        }
        Stream::Tail { cap } => {
            if bytes.len() >= cap {
                if !capture.bytes.is_empty() || bytes.len() > cap {
                    capture.truncated = true;
                }
                capture.bytes.clear();
                capture.bytes.extend_from_slice(&bytes[bytes.len() - cap..]);
            } else {
                capture.bytes.extend_from_slice(bytes);
                if capture.bytes.len() > cap {
                    let excess = capture.bytes.len() - cap;
                    capture.bytes.drain(..excess);
                    capture.truncated = true;
                }
            }
            false
        }
        Stream::Consume => false,
    }
}

/// Messages one `drain` call handles at most; also the reader channel's capacity, so a call that
/// returns with `busy == false` has emptied everything that was queued when it started.
const DRAIN_BATCH: usize = 16;

/// Apply one reader message to the run, returning the stream that overflowed, if any.
fn handle(
    message: Message,
    run: &mut Run,
    completion: &mut ReaderCompletion,
    limits: &Limits,
    consume: &mut dyn FnMut(Which, &[u8]),
) -> Option<Which> {
    match message {
        Message::Bytes(which, bytes) => {
            let (capture, stream) = match which {
                Which::Stdout => (&mut run.stdout, limits.stdout),
                Which::Stderr => (&mut run.stderr, limits.stderr),
            };
            if matches!(stream, Stream::Consume) {
                consume(which, &bytes);
            }
            append(capture, stream, &bytes).then_some(which)
        }
        Message::Eof(which) => {
            match which {
                Which::Stdout => run.stdout.eof = true,
                Which::Stderr => run.stderr.eof = true,
            }
            None
        }
        Message::ReadError(which) => {
            match which {
                Which::Stdout => {
                    completion.stdout_failed = true;
                    run.stdout.read_error = true;
                }
                Which::Stderr => {
                    completion.stderr_failed = true;
                    run.stderr.read_error = true;
                }
            }
            None
        }
    }
}

fn drain(
    rx: &Receiver<Message>,
    run: &mut Run,
    completion: &mut ReaderCompletion,
    limits: &Limits,
    consume: &mut dyn FnMut(Which, &[u8]),
) -> DrainOutcome {
    let mut limit = None;
    let mut drained = false;
    // Process a complete bounded batch even after overflow, then let supervision check deadlines.
    for _ in 0..DRAIN_BATCH {
        match rx.try_recv() {
            Ok(message) => {
                drained = true;
                if let Some(which) = handle(message, run, completion, limits, consume) {
                    if limit.is_none() {
                        limit = Some(which);
                    }
                }
            }
            Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => {
                return DrainOutcome {
                    limit,
                    drained,
                    busy: false,
                };
            }
        }
    }
    DrainOutcome {
        limit,
        drained,
        busy: true,
    }
}

/// How long the final drain may keep waiting on still-open pipes. Pipes held open by known
/// survivors only get `reader_grace`; with nothing left alive the remaining output is finite
/// (pipe buffers plus the channel), so it also gets up to `kill_settle` to reach EOF even when
/// `reader_grace` is zero.
fn final_wait_budget(survivors: bool, limits: &Limits) -> Duration {
    if survivors {
        limits.reader_grace
    } else {
        limits.reader_grace.max(limits.kill_settle)
    }
}

/// Drain the reader channel after supervision ended. Every processed batch is fully consumed,
/// including after a `HeadOrFail` overflow. The wait on an empty channel is bounded by
/// `wait_budget`; finite output is drained to EOF when no process can still hold a pipe.
fn final_drain(
    rx: &Receiver<Message>,
    run: &mut Run,
    completion: &mut ReaderCompletion,
    limits: &Limits,
    consume: &mut dyn FnMut(Which, &[u8]),
    wait_budget: Duration,
    survivors: bool,
) {
    let started = Instant::now();
    let mut cutoff_batch_done = false;
    loop {
        let outcome = drain(rx, run, completion, limits, consume);
        if let Some(which) = outcome.limit {
            run.end = End::OutputLimit(which);
        }
        if outcome.busy {
            if survivors && started.elapsed() >= wait_budget {
                cutoff_batch_done = true;
                break;
            }
            continue;
        }
        if streams_done(run, completion, limits) {
            return;
        }
        let remaining = wait_budget.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            if !survivors {
                match rx.recv() {
                    Ok(message) => {
                        if let Some(which) = handle(message, run, completion, limits, consume) {
                            run.end = End::OutputLimit(which);
                        }
                        continue;
                    }
                    Err(_) => return,
                }
            }
            break;
        }
        match rx.recv_timeout(remaining.min(POLL_INTERVAL)) {
            Ok(message) => {
                if let Some(which) = handle(message, run, completion, limits, consume) {
                    run.end = End::OutputLimit(which);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
    if !cutoff_batch_done {
        let outcome = drain(rx, run, completion, limits, consume);
        if let Some(which) = outcome.limit {
            run.end = End::OutputLimit(which);
        }
    }
}

fn wait_after_drain(outcome: DrainOutcome, mut sleep: impl FnMut(Duration)) {
    if !outcome.drained {
        sleep(POLL_INTERVAL);
    }
}

/// Whether both piped streams reached EOF or a terminal read error, or were never piped.
fn streams_done(run: &Run, completion: &ReaderCompletion, limits: &Limits) -> bool {
    (run.stdout.eof || completion.stdout_failed || matches!(limits.stdout, Stream::Null))
        && (run.stderr.eof || completion.stderr_failed || matches!(limits.stderr, Stream::Null))
}

/// The group state a `LeaderExit::Detach` run reports once the leader exited on its own and the
/// reader grace is over: a pipe still open means something the leader started still holds it.
fn detached_group(streams_done: bool) -> GroupState {
    if streams_done {
        GroupState::Drained
    } else {
        GroupState::Detached
    }
}

fn wait(mut child: Child) -> Leader {
    match child.wait() {
        Ok(status) => Leader::Reaped(status),
        Err(error) => Leader::ReapFailed(error),
    }
}

fn detach(child: Child) -> Leader {
    let owner = Arc::new(Mutex::new(Some(child)));
    let worker_owner = Arc::clone(&owner);
    let spawned = thread::Builder::new()
        .name("thegn-proc-reap".to_owned())
        .spawn(move || {
            if let Ok(mut slot) = worker_owner.lock()
                && let Some(mut child) = slot.take()
            {
                match child.wait() {
                    Ok(_status) => {}
                    Err(_error) => {}
                }
            }
        });
    match spawned {
        Ok(handle) => {
            drop(handle);
            Leader::Detached
        }
        Err(_spawn_error) => {
            let child = match owner.lock() {
                Ok(mut slot) => slot.take(),
                Err(poisoned) => poisoned.into_inner().take(),
            };
            match child {
                Some(child) => wait(child),
                None => Leader::Detached,
            }
        }
    }
}

#[cfg(test)]
pub(super) fn run(cmd: &mut Command, limits: &Limits, cancel: &AtomicBool) -> Run {
    run_consuming_streams(cmd, limits, cancel, &mut |_which: Which, _bytes: &[u8]| {})
}

pub(super) fn run_consuming_streams(
    cmd: &mut Command,
    limits: &Limits,
    cancel: &AtomicBool,
    consume: StreamConsumer<'_>,
) -> Run {
    run_inner_wrapped(cmd, limits, cancel, consume, None, None).0
}

pub(super) fn run_consuming_streams_with_stdin(
    cmd: &mut Command,
    limits: &Limits,
    cancel: &AtomicBool,
    on_stdin: StdinHandoff<'_>,
    consume: StreamConsumer<'_>,
) -> Run {
    run_inner_wrapped(cmd, limits, cancel, consume, None, Some(on_stdin)).0
}

pub(super) fn run_with_input(
    cmd: &mut Command,
    limits: &Limits,
    input: &[u8],
    cancel: &AtomicBool,
) -> (Run, InputFeed) {
    run_inner_wrapped(
        cmd,
        limits,
        cancel,
        &mut |_which: Which, _bytes: &[u8]| {},
        Some(input),
        None,
    )
}

fn run_inner_wrapped(
    cmd: &mut Command,
    limits: &Limits,
    cancel: &AtomicBool,
    consume: StreamConsumer<'_>,
    input: Option<&[u8]>,
    handoff: Option<StdinHandoff<'_>>,
) -> (Run, InputFeed) {
    // Without the Unix Guard, contain consumer panics until the child is drained and reaped.
    let mut panic_payload = None;
    let mut guarded_consume = |which: Which, bytes: &[u8]| {
        if panic_payload.is_none()
            && let Err(payload) =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| consume(which, bytes)))
        {
            panic_payload = Some(payload);
        }
    };
    let result = run_inner(cmd, limits, cancel, &mut guarded_consume, input, handoff);
    if let Some(payload) = panic_payload {
        std::panic::resume_unwind(payload);
    }
    result
}

/// `input` (a payload a feeder thread writes) and `handoff` (the caller takes the pipe) are never
/// both set by the public entry points; either one makes stdin a pipe.
fn run_inner(
    cmd: &mut Command,
    limits: &Limits,
    cancel: &AtomicBool,
    consume: StreamConsumer<'_>,
    input: Option<&[u8]>,
    handoff: Option<StdinHandoff<'_>>,
) -> (Run, InputFeed) {
    cmd.stdin(if input.is_some() || handoff.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    cmd.stdout(match limits.stdout {
        Stream::Null => Stdio::null(),
        _ => Stdio::piped(),
    });
    cmd.stderr(match limits.stderr {
        Stream::Null => Stdio::null(),
        _ => Stdio::piped(),
    });
    let (mut child, group) = match spawn_owned(cmd) {
        Ok(children) => children,
        Err(error) => {
            return (
                Run {
                    end: End::Spawn(error),
                    group: GroupState::Unknown,
                    leader: Leader::NotSpawned,
                    leader_exited_first: false,
                    stdout: Capture::default(),
                    stderr: Capture::default(),
                    containment: active_containment(),
                    idle_expired: false,
                },
                InputFeed::default(),
            );
        }
    };
    if let Some(handoff) = handoff
        && let Some(pipe) = child.stdin.take()
        && let Err(payload) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handoff(pipe)))
    {
        // Without the Unix Guard, kill and reap the direct child before re-raising.
        if let Err(_kill_error) = child.kill() {
            // The child may already have exited; wait still reaps it.
        }
        if let Err(_wait_error) = child.wait() {
            // Nothing left to clean up; the panic is re-raised either way.
        }
        std::panic::resume_unwind(payload);
    }
    thread::scope(|scope| {
        let mut feed_error = None;
        let mut completed_empty_feed = None;
        let mut feed_worker = None;
        let feed_rx = if let Some(input) = input {
            let stdin = child.stdin.take();
            let (feed_tx, feed_rx) = mpsc::sync_channel(1);
            let written = Arc::new(AtomicU64::new(0));
            match stdin {
                Some(stdin) if input.is_empty() => {
                    drop(stdin);
                    completed_empty_feed = Some(InputFeed {
                        written: 0,
                        complete: true,
                        error: None,
                    });
                }
                Some(stdin) => {
                    let worker_written = Arc::clone(&written);
                    let stdin_handle = stdin.as_raw_handle();
                    let stdin_open = Arc::new(Mutex::new(true));
                    let worker_open = Arc::clone(&stdin_open);
                    let spawned = thread::Builder::new()
                        .name("thegn-proc-feed".to_owned())
                        .spawn_scoped(scope, move || {
                            let mut stdin = stdin;
                            let result = feed_stdin(&mut stdin, input, &worker_written);
                            // Close under the lock, so a cancel never names a closed handle.
                            let mut open = lock_open(&worker_open);
                            *open = false;
                            drop(stdin);
                            drop(open);
                            if feed_tx.send(result).is_err() {
                                // The run ended before it could observe the writer result.
                            }
                        });
                    match spawned {
                        Ok(handle) => feed_worker = Some((handle, stdin_handle, stdin_open)),
                        Err(_spawn_error) => feed_error = Some(io::ErrorKind::Other),
                    }
                }
                None => feed_error = Some(io::ErrorKind::Other),
            }
            Some((feed_rx, written))
        } else {
            None
        };
        let (tx, rx) = mpsc::sync_channel(DRAIN_BATCH);
        let sink = Arc::new(AtomicBool::new(false));
        let mut child = Some(child);
        let mut completion = ReaderCompletion::default();
        start_readers(
            child.as_mut().and_then(|child| child.stdout.take()),
            child.as_mut().and_then(|child| child.stderr.take()),
            &tx,
            &sink,
            &mut completion,
            &mut spawn_reader_thread,
        );
        let start = Instant::now();
        let mut run = Run {
            end: End::LeaderExited,
            group: GroupState::Drained,
            leader: Leader::NotSpawned,
            leader_exited_first: false,
            stdout: Capture::default(),
            stderr: Capture::default(),
            containment: active_containment(),
            idle_expired: false,
        };
        let mut status = None;
        let mut leader_exit_at: Option<Instant> = None;
        let mut terminate_remaining = false;
        // Idle-output clock: starts at spawn, reset by every chunk read before the leader exits.
        let mut last_output = start;
        loop {
            let before = run.stdout.total.saturating_add(run.stderr.total);
            let outcome = drain(&rx, &mut run, &mut completion, limits, consume);
            if let Some(which) = outcome.limit {
                run.end = End::OutputLimit(which);
                break;
            }
            if run.stdout.total.saturating_add(run.stderr.total) > before {
                last_output = Instant::now();
            }
            if status.is_some() {
                run.leader_exited_first = true;
                run.end = End::LeaderExited;
                if limits.leader_exit == LeaderExit::Detach {
                    // Detach: the leader's exit ends the run; the reader grace below bounds the wait
                    // for stream completion and nothing is signalled.
                    let detached = group.detach();
                    run.group = if group.is_empty() {
                        GroupState::Drained
                    } else if detached {
                        GroupState::Detached
                    } else {
                        GroupState::Terminated
                    };
                    break;
                }
                if cancel.load(Ordering::Acquire) {
                    run.end = End::Cancelled;
                    break;
                }
                if start.elapsed() >= limits.timeout
                    || limits.quiesce_after_leader.is_some_and(|quiesce| {
                        leader_exit_at.is_some_and(|exited| exited.elapsed() >= quiesce)
                    })
                {
                    if !group.is_empty() {
                        if !limits.term_grace.is_zero() {
                            let grace = Instant::now();
                            while !group.is_empty() && grace.elapsed() < limits.term_grace {
                                let remaining = limits.term_grace.saturating_sub(grace.elapsed());
                                thread::sleep(POLL_INTERVAL.min(remaining));
                            }
                        }
                        if group.is_empty() {
                            run.group = GroupState::Drained;
                        } else {
                            terminate_remaining = true;
                        }
                    }
                    break;
                }
                if streams_done(&run, &completion, limits) && group.is_empty() {
                    break;
                }
            } else if cancel.load(Ordering::Acquire) {
                run.end = End::Cancelled;
                break;
            } else {
                match child
                    .as_mut()
                    .expect("child retained until reap")
                    .try_wait()
                {
                    Ok(Some(exit)) => {
                        status = Some(exit);
                        // Set here, not only in the quiesce branch: the drain at the top of the next
                        // iteration can still end the run with OutputLimit before that branch runs.
                        run.leader_exited_first = true;
                        leader_exit_at = Some(Instant::now());
                        #[cfg(test)]
                        after_leader_exit_observed(&tx);
                        continue;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        run.end = End::Supervise(error);
                        run.group = GroupState::Unknown;
                        break;
                    }
                }
                if start.elapsed() >= limits.timeout {
                    run.end = End::TimedOut;
                    break;
                }
                if limits
                    .idle_output
                    .is_some_and(|idle| last_output.elapsed() >= idle)
                {
                    run.end = End::TimedOut;
                    run.idle_expired = true;
                    break;
                }
            }
            wait_after_drain(outcome, thread::sleep);
        }

        if terminate_remaining
            || matches!(
                &run.end,
                End::TimedOut | End::Cancelled | End::OutputLimit(_) | End::Supervise(_)
            )
        {
            group.terminate();
            let kill_result = child.as_mut().expect("child retained until reap").kill();
            if let Err(error) = kill_result
                && error.kind() != io::ErrorKind::InvalidInput
            {
                run.leader = Leader::ReapFailed(error);
            }
            let settle = Instant::now();
            let mut leader_reaped = false;
            loop {
                // Keep reading while the tree dies so readers are not blocked on a full channel and
                // an overflow that lands during the settle is still reported.
                let drained = drain(&rx, &mut run, &mut completion, limits, consume);
                if let Some(which) = drained.limit {
                    run.end = End::OutputLimit(which);
                }
                match child
                    .as_mut()
                    .expect("child retained until reap")
                    .try_wait()
                {
                    Ok(Some(exit)) => {
                        status = Some(exit);
                        leader_reaped = true;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        run.leader = Leader::ReapFailed(error);
                        run.group = GroupState::Survivors;
                        break;
                    }
                }
                let group_empty = group.is_empty();
                if leader_reaped && group_empty {
                    run.group = GroupState::Terminated;
                    break;
                }
                if settle.elapsed() >= limits.kill_settle {
                    run.group = GroupState::Survivors;
                    break;
                }
                if !drained.busy {
                    thread::sleep(
                        POLL_INTERVAL.min(limits.kill_settle.saturating_sub(settle.elapsed())),
                    );
                }
            }
        }
        if let Some(exit) = status {
            // try_wait already reaped this direct child.
            run.leader = Leader::Reaped(exit);
        } else if let Some(child) = child.take() {
            run.leader = if matches!(run.group, GroupState::Survivors) {
                detach(child)
            } else {
                wait(child)
            };
        }
        if !terminate_remaining
            && !matches!(
                run.group,
                GroupState::Unknown | GroupState::Survivors | GroupState::Detached
            )
        {
            run.group = if matches!(&run.end, End::LeaderExited) {
                if matches!(run.group, GroupState::Terminated) {
                    GroupState::Terminated
                } else if group.is_empty() {
                    GroupState::Drained
                } else {
                    GroupState::Terminated
                }
            } else {
                GroupState::Terminated
            };
        }
        let survivors = !group.is_empty()
            || matches!(
                run.group,
                GroupState::Unknown | GroupState::Survivors | GroupState::Detached
            );
        let wait_budget = final_wait_budget(survivors, limits);
        final_drain(
            &rx,
            &mut run,
            &mut completion,
            limits,
            consume,
            wait_budget,
            survivors,
        );
        if let Some((worker, stdin_handle, stdin_open)) = feed_worker {
            // A surviving descendant can keep the pipe open forever. Cancel the worker's pending
            // write and join it before releasing the borrowed payload or returning. std writes child
            // pipes with overlapped I/O, which `CancelSynchronousIo` does not reach. A cancel that
            // lands between two writes is a no-op, so repeat until the worker has closed the pipe.
            loop {
                let open = lock_open(&stdin_open);
                if !*open || worker.is_finished() {
                    break;
                }
                // SAFETY: the worker closes the handle only under the lock held here.
                unsafe { CancelIoEx(stdin_handle, std::ptr::null()) };
                drop(open);
                thread::sleep(FEED_CANCEL_RETRY);
            }
            if let Err(_panic) = worker.join() {
                feed_error = Some(io::ErrorKind::Other);
            }
        }
        if limits.leader_exit == LeaderExit::Detach
            && run.leader_exited_first
            && matches!(run.group, GroupState::Drained)
        {
            run.group = detached_group(streams_done(&run, &completion, limits));
        }
        if matches!(run.group, GroupState::Detached) {
            // Survivors may still hold open pipes: readers keep draining them into the void.
            sink.store(true, Ordering::Release);
        }
        // A reader-grace OutputLimit overrides the end; the flag only ever accompanies TimedOut.
        run.idle_expired = run.idle_expired && matches!(&run.end, End::TimedOut);
        aggregate_fit(
            &mut run.stdout,
            &mut run.stderr,
            limits.stdout,
            limits.stderr,
            limits.aggregate_tail_cap,
        );
        let feed = if let Some(feed) = completed_empty_feed {
            feed
        } else if let Some(kind) = feed_error {
            InputFeed {
                written: 0,
                complete: false,
                error: Some(kind),
            }
        } else {
            match feed_rx.map(|(rx, progress)| (rx.try_recv(), progress.load(Ordering::Acquire))) {
                Some((Ok((written, Ok(()))), _)) => InputFeed {
                    written,
                    complete: true,
                    error: None,
                },
                Some((Ok((written, Err(error))), _)) => InputFeed {
                    written,
                    complete: false,
                    error: Some(error.kind()),
                },
                Some((
                    Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected),
                    written,
                )) => InputFeed {
                    written,
                    ..InputFeed::default()
                },
                None => InputFeed::default(),
            }
        };
        (run, feed)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[cfg(windows)]
    fn assert_injected_spawn_failure(point: SpawnFailurePoint) {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("child-ran.txt");
        let mut cmd = Command::new("cmd.exe");
        cmd.current_dir(directory.path());
        cmd.args(["/C", "echo launched>child-ran.txt"]);
        SPAWN_FAILURE_POINT.with(|slot| slot.set(Some(point)));
        let result = crate::spawn_tree(
            &mut cmd,
            OwnedPipeRequest {
                stdout: true,
                ..OwnedPipeRequest::default()
            },
        );
        let expected = match point {
            SpawnFailurePoint::Assignment => "injected Job Object assignment failure",
            SpawnFailurePoint::Resume => "injected initial thread resume failure",
            _ => unreachable!("spawn failure helper only accepts setup faults"),
        };
        assert!(
            matches!(result, Err(error) if error.to_string() == expected),
            "spawn should return the injected {expected:?} error"
        );
        assert!(
            !marker.exists(),
            "the suspended child must not execute on failure"
        );
    }

    #[cfg(windows)]
    #[test]
    fn process_resume_path_launches_the_child_without_thread_enumeration() {
        PROCESS_RESUME_CALLS.with(|calls| calls.set(0));
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("child-ran.txt");
        let mut cmd = Command::new("cmd.exe");
        cmd.current_dir(directory.path());
        cmd.args(["/C", "echo launched>child-ran.txt"]);
        let spawned = crate::spawn_tree(&mut cmd, OwnedPipeRequest::default()).unwrap();
        let outcome = spawned
            .owner
            .stop(Duration::from_secs(1), Duration::from_secs(1));
        assert!(matches!(outcome.leader, crate::Leader::Reaped(status) if status.success()));
        assert_eq!(std::fs::read_to_string(marker).unwrap().trim(), "launched");
        assert_eq!(PROCESS_RESUME_CALLS.with(std::cell::Cell::get), 1);
        let snapshot_flag = ["TH32CS_", "SNAPTHREAD"].concat();
        let snapshot_function = ["CreateToolhelp", "32Snapshot"].concat();
        let source = include_str!("fallback.rs");
        assert!(!source.contains(&snapshot_flag));
        assert!(!source.contains(&snapshot_function));
    }

    #[cfg(windows)]
    #[test]
    fn tree_spawn_returns_pipes_for_an_immediate_child() {
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/C", "echo immediate"]);
        let mut spawned = crate::spawn_tree(
            &mut cmd,
            OwnedPipeRequest {
                stdout: true,
                ..OwnedPipeRequest::default()
            },
        )
        .unwrap();
        let mut output = Vec::new();
        spawned
            .pipes
            .stdout
            .take()
            .unwrap()
            .read_to_end(&mut output)
            .unwrap();
        let outcome = spawned
            .owner
            .stop(Duration::from_millis(100), Duration::from_secs(2));
        assert!(String::from_utf8_lossy(&output).contains("immediate"));
        assert_eq!(outcome.state, TreeStopState::Drained);
        assert!(matches!(outcome.leader, crate::Leader::Reaped(_)));
    }

    #[cfg(windows)]
    #[test]
    fn tree_spawn_assignment_failure_never_runs_the_child() {
        assert_injected_spawn_failure(SpawnFailurePoint::Assignment);
    }

    #[cfg(windows)]
    #[test]
    fn tree_spawn_resume_failure_never_runs_the_child() {
        assert_injected_spawn_failure(SpawnFailurePoint::Resume);
    }

    #[cfg(windows)]
    #[test]
    fn tree_spawn_returns_incomplete_cleanup_error_without_owner_or_pipes() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("child-ran.txt");
        let mut cmd = Command::new("cmd.exe");
        cmd.current_dir(directory.path());
        cmd.args(["/C", "echo launched>child-ran.txt"]);
        SPAWN_FAILURE_POINT.with(|slot| slot.set(Some(SpawnFailurePoint::Resume)));
        CLEANUP_WAIT_TIMEOUT.with(|flag| flag.set(true));
        let started = Instant::now();
        let result = crate::spawn_tree(
            &mut cmd,
            OwnedPipeRequest {
                stdout: true,
                ..OwnedPipeRequest::default()
            },
        );
        assert!(
            matches!(result, Err(error) if error.to_string().contains("incomplete child cleanup")
                && error.to_string().contains("injected initial thread resume failure")),
            "cleanup uncertainty must be reported with the spawn failure"
        );
        assert!(!marker.exists());
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[cfg(windows)]
    #[test]
    fn tree_stop_keeps_job_after_leader_exit_and_closes_held_pipe_boundedly() {
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/C", "start /B ping -n 30 127.0.0.1 & echo leader-done"]);
        let mut spawned = crate::spawn_tree(
            &mut cmd,
            OwnedPipeRequest {
                stdout: true,
                ..OwnedPipeRequest::default()
            },
        )
        .unwrap();
        let mut stdout = spawned.pipes.stdout.take().unwrap();
        let (tx, rx) = mpsc::sync_channel(8);
        let reader = thread::spawn(move || {
            let mut buffer = [0_u8; 256];
            loop {
                match stdout.read(&mut buffer) {
                    Ok(0) => {
                        if tx.send(Ok(None)).is_err() {
                            return;
                        }
                        return;
                    }
                    Ok(read) => {
                        if tx.send(Ok(Some(buffer[..read].to_vec()))).is_err() {
                            return;
                        }
                    }
                    Err(error) => {
                        if tx.send(Err(error)).is_err() {
                            return;
                        }
                        return;
                    }
                }
            }
        });
        let setup_deadline = Instant::now() + Duration::from_secs(3);
        let mut leader_output = Vec::new();
        while !String::from_utf8_lossy(&leader_output).contains("leader-done") {
            let remaining = setup_deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "leader output setup timed out");
            match rx
                .recv_timeout(remaining)
                .expect("bounded leader output read")
            {
                Ok(Some(bytes)) => leader_output.extend(bytes),
                Ok(None) => panic!("pipe reached EOF before leader output was observed"),
                Err(error) => panic!("reading leader output failed: {error}"),
            }
        }
        let leader_status = loop {
            if let Some(status) = spawned
                .owner
                .test_leader_exited()
                .expect("observe leader exit")
            {
                break status;
            }
            assert!(
                Instant::now() < setup_deadline,
                "leader exit observation timed out"
            );
            thread::sleep(Duration::from_millis(10));
        };
        assert!(
            leader_status.success(),
            "leader exited unsuccessfully: {leader_status}"
        );
        assert!(
            matches!(
                rx.recv_timeout(Duration::from_millis(100)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ),
            "descendant should keep stdout open after the leader exits"
        );
        let started = Instant::now();
        let outcome = spawned
            .owner
            .stop(Duration::from_millis(100), Duration::from_secs(2));
        assert_eq!(outcome.state, TreeStopState::Terminated);
        assert!(matches!(outcome.leader, crate::Leader::Reaped(status) if status.success()));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(1)),
            Ok(Ok(None))
        ));
        reader
            .join()
            .expect("stdout reader should reach EOF after stop");
    }

    #[cfg(windows)]
    #[test]
    fn tree_stop_reports_unverified_when_job_accounting_fails() {
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/C", "ping -n 30 127.0.0.1 >NUL"]);
        let spawned = crate::spawn_tree(&mut cmd, OwnedPipeRequest::default()).unwrap();
        JOB_ACCOUNTING_FAILURE.with(|failure| failure.set(true));
        let started = Instant::now();
        let outcome = spawned
            .owner
            .stop(Duration::from_millis(50), Duration::from_millis(100));
        JOB_ACCOUNTING_FAILURE.with(|failure| failure.set(false));
        assert_eq!(outcome.state, TreeStopState::Unverified);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[cfg(windows)]
    #[test]
    fn tree_owner_drop_kills_the_job_and_reaps_the_leader() {
        // THE-3881: dropping an owner without `stop` used to close the job
        // handle and return while the leader could still be running.
        let mut cmd = Command::new("ping.exe");
        cmd.args(["-n", "30", "127.0.0.1"]);
        let spawned = crate::spawn_tree(&mut cmd, OwnedPipeRequest::default()).unwrap();
        DROP_REAPED_LEADERS.with(|count| count.set(0));
        let started = Instant::now();
        drop(spawned);
        assert_eq!(
            DROP_REAPED_LEADERS.with(std::cell::Cell::get),
            1,
            "drop must wait-confirm the leader's exit before returning"
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "drop must kill the leader instead of waiting for its natural exit"
        );
    }

    #[cfg(windows)]
    #[test]
    fn tree_stop_disarms_the_drop_wait_after_a_detached_leader() {
        let mut cmd = Command::new("ping.exe");
        cmd.args(["-n", "30", "127.0.0.1"]);
        let spawned = crate::spawn_tree(&mut cmd, OwnedPipeRequest::default()).unwrap();
        DROP_REAPED_LEADERS.with(|count| count.set(0));
        // Failed accounting skips nothing but verification; zero budgets make
        // `stop` give up on the leader at once unless it already exited.
        JOB_ACCOUNTING_FAILURE.with(|failure| failure.set(true));
        let started = Instant::now();
        let outcome = spawned.owner.stop(Duration::ZERO, Duration::ZERO);
        JOB_ACCOUNTING_FAILURE.with(|failure| failure.set(false));
        assert_eq!(outcome.state, TreeStopState::Unverified);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(
            DROP_REAPED_LEADERS.with(std::cell::Cell::get),
            0,
            "stop owns its bounded outcome; the consumed owner must not wait again"
        );
    }

    #[cfg(windows)]
    #[test]
    fn job_object_contains_a_descendant_after_the_leader_exits() {
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/C", "start /B ping -n 30 127.0.0.1 >NUL"]);
        let limits = Limits {
            stdout: Stream::Tail { cap: 64 },
            stderr: Stream::Tail { cap: 64 },
            kill_settle: Duration::from_secs(3),
            ..Limits::silent(Duration::from_millis(500))
        };
        let started = Instant::now();
        let result = run(&mut cmd, &limits, &AtomicBool::new(false));
        assert_eq!(result.containment, Containment::ProcessGroup);
        assert!(matches!(result.end, End::LeaderExited));
        assert_eq!(result.group, GroupState::Terminated);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[cfg(windows)]
    #[test]
    fn leader_exit_quiesce_terminates_remaining_job_members_before_reader_grace() {
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/C", "start /B ping -n 30 127.0.0.1"]);
        let limits = Limits {
            stdout: Stream::Tail { cap: 64 },
            stderr: Stream::Tail { cap: 64 },
            quiesce_after_leader: Some(Duration::ZERO),
            kill_settle: Duration::from_secs(2),
            reader_grace: Duration::from_secs(5),
            ..Limits::silent(Duration::from_secs(10))
        };
        let started = Instant::now();
        let result = run(&mut cmd, &limits, &AtomicBool::new(false));
        assert!(matches!(&result.end, End::LeaderExited), "{:?}", result.end);
        assert_eq!(result.group, GroupState::Terminated);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "quiesce termination must not fall through to reader_grace: {:?}",
            started.elapsed()
        );
    }

    #[cfg(windows)]
    #[test]
    fn wall_clock_timeout_terminates_job_and_reaps_leader() {
        let mut cmd = Command::new("cmd.exe");
        cmd.args([
            "/C",
            "start /B ping -n 30 127.0.0.1 >NUL & ping -n 30 127.0.0.1 >NUL",
        ]);
        let limits = Limits {
            stdout: Stream::Tail { cap: 64 },
            stderr: Stream::Tail { cap: 64 },
            kill_settle: Duration::from_secs(3),
            ..Limits::silent(Duration::from_millis(500))
        };
        let result = run(&mut cmd, &limits, &AtomicBool::new(false));
        assert!(matches!(&result.end, End::TimedOut));
        assert_eq!(result.containment, Containment::ProcessGroup);
        assert_eq!(result.group, GroupState::Terminated);
        assert!(matches!(&result.leader, Leader::Reaped(_)));
    }

    #[cfg(windows)]
    #[test]
    fn run_bounds_stdout_and_stderr_with_distinct_output() {
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/Q", "/C", "echo stdout-marker& echo stderr-marker 1>&2"]);
        let limits = Limits {
            stdout: Stream::Head { cap: 6 },
            stderr: Stream::Head { cap: 6 },
            ..Limits::silent(Duration::from_secs(5))
        };
        let result = run(&mut cmd, &limits, &AtomicBool::new(false));
        assert!(result.success());
        assert_eq!(result.stdout.bytes, b"stdout");
        assert_eq!(result.stderr.bytes, b"stderr");
        assert!(result.stdout.truncated);
        assert!(result.stderr.truncated);
        assert!(result.stdout.total > 6);
        assert!(result.stderr.total > 6);
    }

    #[cfg(windows)]
    #[test]
    fn run_maps_nonzero_numeric_exit_code() {
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/C", "exit /b 7"]);
        let result = run(
            &mut cmd,
            &Limits::silent(Duration::from_secs(5)),
            &AtomicBool::new(false),
        );
        assert!(matches!(&result.end, End::LeaderExited));
        assert!(matches!(
            result.exit_status().and_then(|status| status.code()),
            Some(7)
        ));
        assert!(matches!(
            result.error(),
            Some(crate::ProcError::NonZero(status)) if status.code() == Some(7)
        ));
    }

    #[cfg(windows)]
    #[test]
    fn run_reports_not_found_on_spawn_failure() {
        let result = run(
            &mut Command::new("thegn-proc-no-such-program.exe"),
            &Limits::silent(Duration::from_secs(1)),
            &AtomicBool::new(false),
        );
        assert!(matches!(
            result.error(),
            Some(crate::ProcError::Spawn {
                kind: std::io::ErrorKind::NotFound,
                ..
            })
        ));
        assert_eq!(result.containment, Containment::ProcessGroup);
    }

    #[test]
    fn head_append_keeps_first_bytes_and_drains_without_limiting() {
        let mut capture = Capture::default();
        let first = vec![1; 1024 * 1024];
        let next = vec![2; 2 * 1024 * 1024];
        assert!(!append(
            &mut capture,
            Stream::Head { cap: first.len() },
            &first
        ));
        assert!(!append(
            &mut capture,
            Stream::Head { cap: first.len() },
            &next
        ));
        assert_eq!(capture.bytes, first);
        assert!(capture.truncated);
        assert_eq!(capture.total, 3 * 1024 * 1024);
    }

    #[test]
    fn tail_append_keeps_newest_bytes_without_retaining_oversized_capacity() {
        let mut capture = Capture::default();
        let oversized = vec![b'a'; 1024 * 1024];
        assert!(!append(&mut capture, Stream::Tail { cap: 8 }, &oversized));
        assert_eq!(capture.bytes, b"aaaaaaaa");
        assert!(capture.truncated);
        assert_eq!(capture.total, 1024 * 1024);
        assert!(
            capture.bytes.capacity() <= 32,
            "tail retained {} bytes of capacity",
            capture.bytes.capacity()
        );
        assert!(!append(
            &mut capture,
            Stream::Tail { cap: 8 },
            b"0123456789"
        ));
        assert_eq!(capture.bytes, b"23456789");
        assert!(capture.truncated);
    }

    struct ShortWriter {
        accept: usize,
    }

    impl Write for ShortWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.accept == 0 {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            let count = buf.len().min(self.accept).min(3);
            self.accept -= count;
            Ok(count)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn feed_stdin_reports_bytes_accepted_before_a_broken_pipe() {
        let progress = AtomicU64::new(0);
        let (written, result) =
            feed_stdin(&mut ShortWriter { accept: 7 }, b"0123456789", &progress);
        assert_eq!(written, 7);
        assert_eq!(progress.load(Ordering::Acquire), 7);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        let (written, result) =
            feed_stdin(&mut ShortWriter { accept: 100 }, b"0123456789", &progress);
        assert_eq!(written, 10);
        assert!(result.is_ok());
    }

    struct PendingWriter {
        started: mpsc::SyncSender<()>,
        release: Receiver<()>,
        first: bool,
    }

    impl Write for PendingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.first {
                self.first = false;
                Ok(buf.len().min(1))
            } else {
                self.started.send(()).unwrap();
                self.release.recv().unwrap();
                Ok(buf.len())
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn feeder_progress_is_visible_while_terminal_result_is_pending() {
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let progress = Arc::new(AtomicU64::new(0));
        let worker_progress = Arc::clone(&progress);
        let worker = thread::spawn(move || {
            feed_stdin(
                &mut PendingWriter {
                    started: started_tx,
                    release: release_rx,
                    first: true,
                },
                b"payload",
                &worker_progress,
            )
        });
        started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("first write should complete");
        assert_eq!(progress.load(Ordering::Acquire), 1);
        release_tx.send(()).unwrap();
        assert_eq!(worker.join().unwrap().0, 7);
    }

    #[cfg(windows)]
    #[test]
    fn run_with_empty_input_reports_synchronous_eof_delivery() {
        let mut cmd = Command::new("powershell.exe");
        cmd.args([
            "-NoProfile",
            "-Command",
            "$b = New-Object byte[] 1; [Console]::OpenStandardInput().Read($b, 0, 1) | Out-Null",
        ]);
        let limits = Limits {
            stdout: Stream::Null,
            stderr: Stream::Null,
            ..Limits::silent(Duration::from_secs(5))
        };
        let (run, feed) = run_with_input(&mut cmd, &limits, &[], &AtomicBool::new(false));
        assert!(matches!(run.end, End::LeaderExited));
        assert_eq!(
            feed,
            InputFeed {
                written: 0,
                complete: true,
                error: None,
            }
        );
    }

    #[cfg(windows)]
    #[test]
    fn run_with_input_reports_progress_when_child_reads_a_prefix_then_closes_stdin() {
        let mut cmd = Command::new("powershell.exe");
        cmd.args([
            "-NoProfile",
            "-Command",
            "$b = New-Object byte[] 16; [Console]::OpenStandardInput().Read($b, 0, 16) | Out-Null",
        ]);
        let limits = Limits {
            stdout: Stream::Null,
            stderr: Stream::Null,
            ..Limits::silent(Duration::from_secs(5))
        };
        let payload = vec![b'x'; 8 * 1024 * 1024];
        let (_, feed) = run_with_input(&mut cmd, &limits, &payload, &AtomicBool::new(false));
        assert!(
            feed.written >= 16,
            "child's known prefix was accepted: {feed:?}"
        );
        assert!(feed.written < payload.len() as u64);
        assert!(!feed.complete);
        assert_eq!(feed.error, Some(io::ErrorKind::BrokenPipe));
    }

    #[cfg(windows)]
    #[test]
    fn run_with_input_stops_the_feeder_when_a_survivor_holds_stdin_unread() {
        // The leader exits at once; `ping` inherits stdin, never reads it, and lives ~5 s.
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/C", "start /B ping.exe -n 6 127.0.0.1"]);
        let limits = Limits {
            leader_exit: LeaderExit::Detach,
            reader_grace: Duration::from_millis(100),
            stdout: Stream::Null,
            stderr: Stream::Null,
            ..Limits::silent(Duration::from_secs(20))
        };
        let payload = vec![b'x'; 8 * 1024 * 1024];
        let started = Instant::now();
        let (run, feed) = run_with_input(&mut cmd, &limits, &payload, &AtomicBool::new(false));
        assert!(matches!(run.end, End::LeaderExited));
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "the blocked stdin write must be cancelled: {:?}",
            started.elapsed()
        );
        assert!(!feed.complete);
        assert!(feed.written < payload.len() as u64);
    }

    struct CountingReader {
        left: usize,
        read: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Read for CountingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let count = buf.len().min(self.left).min(100);
            self.left -= count;
            self.read.fetch_add(count, Ordering::SeqCst);
            Ok(count)
        }
    }

    fn run_reader(sink: bool) -> usize {
        let read = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (tx, rx) = mpsc::sync_channel(1);
        drop(rx);
        reader(
            CountingReader {
                left: 10_000,
                read: Arc::clone(&read),
            },
            Which::Stdout,
            tx,
            Arc::new(AtomicBool::new(sink)),
        );
        read.load(Ordering::SeqCst)
    }

    #[test]
    fn detached_reader_keeps_draining_after_the_run_is_over() {
        assert_eq!(run_reader(true), 10_000, "sink must read to EOF");
        assert!(run_reader(false) < 10_000, "other runs close the pipe");
    }

    #[test]
    fn reader_delivers_the_buffer_it_read_into_without_copying() {
        struct RecordingReader {
            chunks: Vec<Vec<u8>>,
            next: usize,
            addresses: Arc<Mutex<Vec<usize>>>,
        }

        impl Read for RecordingReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let Some(chunk) = self.chunks.get(self.next) else {
                    return Ok(0);
                };
                self.next += 1;
                assert!(chunk.len() <= buf.len());
                self.addresses
                    .lock()
                    .unwrap()
                    .push(buf.as_mut_ptr() as usize);
                buf[..chunk.len()].copy_from_slice(chunk);
                Ok(chunk.len())
            }
        }

        let expected: Vec<Vec<u8>> = vec![
            b"first".to_vec(),
            b"second chunk".to_vec(),
            b"third".to_vec(),
        ];
        let addresses = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx) = mpsc::sync_channel(8);
        reader(
            RecordingReader {
                chunks: expected.clone(),
                next: 0,
                addresses: Arc::clone(&addresses),
            },
            Which::Stdout,
            tx,
            Arc::new(AtomicBool::new(false)),
        );

        let mut delivered = Vec::new();
        loop {
            match rx.try_recv().unwrap() {
                Message::Bytes(Which::Stdout, bytes) => delivered.push(bytes),
                Message::Eof(Which::Stdout) => break,
                _ => panic!("unexpected reader message"),
            }
        }
        let addresses = addresses.lock().unwrap();
        assert_eq!(delivered.len(), expected.len());
        assert_eq!(addresses.len(), expected.len());
        for ((bytes, expected), &address) in delivered.iter().zip(&expected).zip(addresses.iter()) {
            assert_eq!(bytes.as_slice(), expected.as_slice());
            assert_eq!(
                bytes.as_ptr() as usize,
                address,
                "delivered chunk must reuse the buffer the reader filled"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn detached_runner_sinks_later_output_from_a_surviving_child() {
        let marker =
            std::env::temp_dir().join(format!("thegn-proc-detach-{}.txt", std::process::id()));
        let mut cmd = Command::new("cmd.exe");
        cmd.env("THEGN_PROC_DETACH_MARKER", &marker);
        cmd.args([
            "/C",
            "start /B powershell.exe -NoProfile -Command \"Start-Sleep -Milliseconds 500; [Console]::Out.Write('x' * 131072); [IO.File]::WriteAllText($env:THEGN_PROC_DETACH_MARKER, 'ok')\"",
        ]);
        let limits = Limits {
            leader_exit: LeaderExit::Detach,
            reader_grace: Duration::from_millis(100),
            stdout: Stream::Tail { cap: 64 },
            stderr: Stream::Tail { cap: 64 },
            ..Limits::silent(Duration::from_secs(3))
        };
        let result = run(&mut cmd, &limits, &AtomicBool::new(false));
        assert!(matches!(result.end, End::LeaderExited));
        assert_eq!(result.group, GroupState::Detached);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !marker.exists() {
            thread::sleep(Duration::from_millis(20));
        }
        let completed = std::fs::read_to_string(&marker).ok();
        let _ = std::fs::remove_file(marker);
        assert_eq!(
            completed.as_deref(),
            Some("ok"),
            "child output write must complete"
        );
    }

    #[test]
    fn detached_group_reports_detached_only_while_a_pipe_is_held() {
        assert_eq!(detached_group(true), GroupState::Drained);
        assert_eq!(detached_group(false), GroupState::Detached);
    }

    #[test]
    fn drain_returns_after_a_bounded_message_batch() {
        let (tx, rx) = mpsc::sync_channel(32);
        for _ in 0..17 {
            tx.send(Message::Bytes(Which::Stdout, vec![b'x'])).unwrap();
        }
        let mut run = Run {
            end: End::LeaderExited,
            group: GroupState::Drained,
            leader: Leader::NotSpawned,
            leader_exited_first: false,
            stdout: Capture::default(),
            stderr: Capture::default(),
            containment: Containment::DirectChildOnly,
            idle_expired: false,
        };
        let limits = Limits {
            stdout: Stream::Consume,
            stderr: Stream::Null,
            ..Limits::silent(Duration::from_secs(1))
        };
        let mut consumed = 0;
        let outcome = drain(
            &rx,
            &mut run,
            &mut ReaderCompletion::default(),
            &limits,
            &mut |_which, _bytes| consumed += 1,
        );
        assert_eq!(outcome.limit, None);
        assert!(outcome.busy);
        assert!(outcome.drained);
        assert_eq!(consumed, DRAIN_BATCH);
        assert!(matches!(
            rx.try_recv(),
            Ok(Message::Bytes(Which::Stdout, _))
        ));
        let outcome = drain(
            &rx,
            &mut run,
            &mut ReaderCompletion::default(),
            &limits,
            &mut |_which, _bytes| consumed += 1,
        );
        assert_eq!(
            outcome,
            DrainOutcome {
                limit: None,
                drained: true,
                busy: false,
            }
        );
    }

    #[test]
    fn drain_reports_overflow_without_losing_batch_progress() {
        let (tx, rx) = mpsc::sync_channel(DRAIN_BATCH);
        for _ in 0..DRAIN_BATCH {
            tx.send(Message::Bytes(Which::Stdout, vec![b'x'])).unwrap();
        }
        let mut run = empty_run();
        let limits = Limits {
            stdout: Stream::HeadOrFail { cap: 0 },
            stderr: Stream::Null,
            ..Limits::silent(Duration::from_secs(1))
        };
        let drained = drain(
            &rx,
            &mut run,
            &mut ReaderCompletion::default(),
            &limits,
            &mut |_which, _bytes| {},
        );
        assert_eq!(
            drained,
            DrainOutcome {
                drained: true,
                limit: Some(Which::Stdout),
                busy: true,
            }
        );
        assert_eq!(run.stdout.total, DRAIN_BATCH as u64);
    }

    fn empty_run() -> Run {
        Run {
            end: End::LeaderExited,
            group: GroupState::Drained,
            leader: Leader::NotSpawned,
            leader_exited_first: false,
            stdout: Capture::default(),
            stderr: Capture::default(),
            containment: Containment::DirectChildOnly,
            idle_expired: false,
        }
    }

    /// Feed `chunks` chunks of `chunk` bytes then EOF through a channel of the runner's capacity,
    /// the way a reader thread backed up behind a full channel does.
    fn backed_up_reader(
        chunks: usize,
        chunk: usize,
    ) -> (Receiver<Message>, thread::JoinHandle<()>) {
        let (tx, rx) = mpsc::sync_channel(DRAIN_BATCH);
        let producer = thread::spawn(move || {
            for _ in 0..chunks {
                if tx
                    .send(Message::Bytes(Which::Stdout, vec![b'x'; chunk]))
                    .is_err()
                {
                    return;
                }
            }
            drop(tx.send(Message::Eof(Which::Stdout)));
        });
        // Let the channel fill so the producer blocks on it, as after a quiesce break.
        thread::sleep(Duration::from_millis(20));
        (rx, producer)
    }

    #[test]
    fn final_wait_budget_waits_for_eof_without_survivors_even_with_zero_reader_grace() {
        let limits = Limits::silent(Duration::from_secs(1));
        assert_eq!(limits.reader_grace, Duration::ZERO);
        assert_eq!(final_wait_budget(false, &limits), limits.kill_settle);
        assert_eq!(final_wait_budget(true, &limits), Duration::ZERO);
        let graceful = Limits {
            reader_grace: Duration::from_secs(2),
            ..limits
        };
        assert_eq!(final_wait_budget(false, &graceful), Duration::from_secs(2));
        assert_eq!(final_wait_budget(true, &graceful), Duration::from_secs(2));
    }

    #[test]
    fn final_drain_reads_past_one_batch_to_eof_with_zero_reader_grace() {
        // 64 chunks of 8 KiB = 512 KiB, more than the old single 16-message final pass took.
        let (rx, producer) = backed_up_reader(64, 8192);
        let mut run = empty_run();
        let mut completion = ReaderCompletion::default();
        let limits = Limits {
            stdout: Stream::Tail { cap: 1 << 20 },
            stderr: Stream::Null,
            ..Limits::silent(Duration::from_secs(1))
        };
        final_drain(
            &rx,
            &mut run,
            &mut completion,
            &limits,
            &mut |_which, _bytes| {},
            Duration::ZERO,
            false,
        );
        // Unblock a producer left behind by a short drain so a regression fails, not hangs.
        drop(rx);
        producer.join().unwrap();
        assert_eq!(run.stdout.total, 64 * 8192, "no output may be dropped");
        assert_eq!(run.stdout.bytes.len(), 64 * 8192);
        assert!(run.stdout.eof, "EOF queued behind the data must be seen");
        assert!(matches!(run.end, End::LeaderExited));
    }

    #[test]
    fn final_drain_reports_a_head_or_fail_overflow_beyond_the_first_batch() {
        let (rx, producer) = backed_up_reader(40, 1024);
        let mut run = empty_run();
        let mut completion = ReaderCompletion::default();
        let limits = Limits {
            stdout: Stream::HeadOrFail { cap: 30 * 1024 },
            stderr: Stream::Null,
            ..Limits::silent(Duration::from_secs(1))
        };
        final_drain(
            &rx,
            &mut run,
            &mut completion,
            &limits,
            &mut |_which, _bytes| {},
            final_wait_budget(false, &limits),
            false,
        );
        // Unblock a producer left behind by a short drain so a regression fails, not hangs.
        drop(rx);
        producer.join().unwrap();
        assert!(matches!(run.end, End::OutputLimit(Which::Stdout)));
        assert_eq!(run.stdout.total, 40 * 1024);
        assert!(run.stdout.eof);
    }

    #[test]
    fn final_drain_bounds_the_wait_for_a_pipe_that_stays_open() {
        let (tx, rx) = mpsc::sync_channel(DRAIN_BATCH);
        tx.send(Message::Bytes(Which::Stdout, vec![b'x'; 4]))
            .unwrap();
        let mut run = empty_run();
        let limits = Limits {
            stdout: Stream::Tail { cap: 64 },
            stderr: Stream::Null,
            ..Limits::silent(Duration::from_secs(1))
        };
        let started = Instant::now();
        final_drain(
            &rx,
            &mut run,
            &mut ReaderCompletion::default(),
            &limits,
            &mut |_which, _bytes| {},
            Duration::from_millis(50),
            true,
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(run.stdout.total, 4);
        assert!(!run.stdout.eof, "the sender is still alive");
        drop(tx);
    }

    #[test]
    fn final_drain_stops_at_its_budget_under_a_producer_that_never_pauses() {
        let (tx, rx) = mpsc::sync_channel(DRAIN_BATCH);
        let stop = Arc::new(AtomicBool::new(false));
        let producer_stop = Arc::clone(&stop);
        let watchdog_stop = Arc::clone(&stop);
        let (watchdog_tx, watchdog_rx) = mpsc::channel();
        let watchdog = thread::spawn(move || {
            if watchdog_rx.recv_timeout(Duration::from_secs(1)).is_err() {
                watchdog_stop.store(true, Ordering::Release);
            }
        });
        let producer = thread::spawn(move || {
            while !producer_stop.load(Ordering::Acquire) {
                if tx.send(Message::Bytes(Which::Stdout, vec![b'x'])).is_err() {
                    return;
                }
            }
        });
        let mut run = empty_run();
        let limits = Limits {
            stdout: Stream::HeadOrFail { cap: 1 },
            stderr: Stream::Null,
            ..Limits::silent(Duration::from_secs(1))
        };
        let started = Instant::now();
        final_drain(
            &rx,
            &mut run,
            &mut ReaderCompletion::default(),
            &limits,
            &mut |_which, _bytes| {},
            Duration::from_millis(50),
            true,
        );
        let elapsed = started.elapsed();
        watchdog_tx.send(()).unwrap();
        watchdog.join().unwrap();
        assert!(elapsed < Duration::from_millis(750));
        stop.store(true, Ordering::Release);
        drop(rx);
        producer.join().unwrap();
        assert!(matches!(run.end, End::OutputLimit(Which::Stdout)));
    }

    #[test]
    fn final_drain_consumes_overflow_batch_and_queued_eof_at_cutoff() {
        let (tx, rx) = mpsc::sync_channel(DRAIN_BATCH);
        for _ in 0..DRAIN_BATCH - 1 {
            tx.send(Message::Bytes(Which::Stdout, vec![b'x'])).unwrap();
        }
        tx.send(Message::Eof(Which::Stdout)).unwrap();
        let mut run = empty_run();
        let limits = Limits {
            stdout: Stream::HeadOrFail { cap: 0 },
            stderr: Stream::Null,
            ..Limits::silent(Duration::from_secs(1))
        };
        final_drain(
            &rx,
            &mut run,
            &mut ReaderCompletion::default(),
            &limits,
            &mut |_which, _bytes| {},
            Duration::ZERO,
            true,
        );
        assert_eq!(run.stdout.total, (DRAIN_BATCH - 1) as u64);
        assert!(
            run.stdout.eof,
            "EOF after an overflow in the cutoff batch must be read"
        );
        assert!(matches!(run.end, End::OutputLimit(Which::Stdout)));
    }

    #[test]
    fn final_drain_accepts_maximum_wait_budget_when_streams_are_done() {
        let (tx, rx) = mpsc::sync_channel(DRAIN_BATCH);
        tx.send(Message::Eof(Which::Stdout)).unwrap();
        tx.send(Message::Eof(Which::Stderr)).unwrap();
        let mut run = empty_run();
        let limits = Limits::silent(Duration::from_secs(1));
        final_drain(
            &rx,
            &mut run,
            &mut ReaderCompletion::default(),
            &limits,
            &mut |_which, _bytes| {},
            Duration::MAX,
            false,
        );
        assert!(run.stdout.eof && run.stderr.eof);
    }

    #[cfg(windows)]
    #[test]
    fn quiesce_zero_run_captures_large_output_to_eof() {
        // 512 KiB then exit: with quiesce Some(ZERO) the runner used to stop after a batch or two.
        let mut cmd = Command::new("powershell.exe");
        cmd.args([
            "-NoProfile",
            "-Command",
            "[Console]::Out.Write('x' * 524288); [Console]::Out.Flush()",
        ]);
        let limits = Limits {
            quiesce_after_leader: Some(Duration::ZERO),
            stdout: Stream::Tail { cap: 1 << 20 },
            stderr: Stream::Tail { cap: 4096 },
            ..Limits::silent(Duration::from_secs(30))
        };
        let result = run(&mut cmd, &limits, &AtomicBool::new(false));
        assert!(matches!(result.end, End::LeaderExited));
        assert!(result.stdout.eof, "stdout EOF must be observed");
        assert_eq!(result.stdout.total, 524_288);
        assert_eq!(result.stdout.bytes.len(), 524_288);
    }

    #[test]
    fn productive_drain_returns_to_supervision_while_empty_drain_waits() {
        let (tx, rx) = mpsc::sync_channel(1);
        tx.send(Message::Bytes(Which::Stdout, vec![b'x'])).unwrap();
        let mut run = Run {
            end: End::LeaderExited,
            group: GroupState::Drained,
            leader: Leader::NotSpawned,
            leader_exited_first: false,
            stdout: Capture::default(),
            stderr: Capture::default(),
            containment: Containment::DirectChildOnly,
            idle_expired: false,
        };
        let limits = Limits {
            stdout: Stream::Consume,
            stderr: Stream::Null,
            ..Limits::silent(Duration::from_secs(1))
        };
        let mut completion = ReaderCompletion::default();
        let mut consume = |_: Which, _: &[u8]| {};

        let outcome = drain(&rx, &mut run, &mut completion, &limits, &mut consume);
        assert!(outcome.drained);
        let mut productive_sleeps = Vec::new();
        wait_after_drain(outcome, |duration| productive_sleeps.push(duration));
        assert!(
            productive_sleeps.is_empty(),
            "a productive batch must return to supervision without sleeping"
        );

        let outcome = drain(&rx, &mut run, &mut completion, &limits, &mut consume);
        assert!(!outcome.drained);
        let mut empty_sleeps = Vec::new();
        wait_after_drain(outcome, |duration| empty_sleeps.push(duration));
        assert_eq!(
            empty_sleeps,
            vec![POLL_INTERVAL],
            "an empty batch must wait for more output"
        );
    }

    #[test]
    fn drain_reports_no_progress_when_the_channel_is_empty() {
        let (_tx, rx) = mpsc::sync_channel(1);
        let mut run = Run {
            end: End::LeaderExited,
            group: GroupState::Drained,
            leader: Leader::NotSpawned,
            leader_exited_first: false,
            stdout: Capture::default(),
            stderr: Capture::default(),
            containment: Containment::DirectChildOnly,
            idle_expired: false,
        };
        let limits = Limits {
            stdout: Stream::Tail { cap: 8 },
            stderr: Stream::Null,
            ..Limits::silent(Duration::from_secs(1))
        };
        let mut consume = |_: Which, _: &[u8]| {};
        let outcome = drain(
            &rx,
            &mut run,
            &mut ReaderCompletion::default(),
            &limits,
            &mut consume,
        );
        assert_eq!(outcome.limit, None);
        assert!(!outcome.drained);
    }

    #[test]
    fn reader_error_finishes_stream_without_marking_eof() {
        struct FailingReader {
            reads: usize,
        }

        impl Read for FailingReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.reads += 1;
                if self.reads == 1 {
                    buf[0] = b'x';
                    Ok(1)
                } else {
                    Err(io::Error::other("injected read failure"))
                }
            }
        }

        let (tx, rx) = mpsc::sync_channel(3);
        reader(
            FailingReader { reads: 0 },
            Which::Stdout,
            tx.clone(),
            Arc::new(AtomicBool::new(false)),
        );

        let limits = Limits {
            stdout: Stream::Tail { cap: 8 },
            stderr: Stream::Tail { cap: 8 },
            ..Limits::silent(Duration::from_secs(1))
        };
        let status = if cfg!(windows) {
            Command::new("cmd").args(["/C", "exit", "0"]).status()
        } else {
            Command::new("true").status()
        }
        .unwrap();
        let mut run = Run {
            end: End::LeaderExited,
            group: GroupState::Drained,
            leader: Leader::Reaped(status),
            leader_exited_first: false,
            stdout: Capture::default(),
            stderr: Capture::default(),
            containment: Containment::DirectChildOnly,
            idle_expired: false,
        };
        let mut completion = ReaderCompletion::default();
        let mut consume = |_: Which, _: &[u8]| {};
        let outcome = drain(&rx, &mut run, &mut completion, &limits, &mut consume);
        assert_eq!(outcome.limit, None);
        assert!(outcome.drained);

        assert_eq!(run.stdout.bytes, b"x");
        assert!(run.stdout.read_error);
        assert_eq!(
            run.error(),
            Some(crate::ProcError::Read {
                which: Which::Stdout
            })
        );
        assert!(!run.stdout.eof);
        assert!(completion.stdout_failed);
        assert!(!streams_done(&run, &completion, &limits));

        assert!(tx.send(Message::Eof(Which::Stderr)).is_ok());
        let outcome = drain(&rx, &mut run, &mut completion, &limits, &mut consume);
        assert_eq!(outcome.limit, None);
        assert!(outcome.drained);
        assert!(streams_done(&run, &completion, &limits));
    }

    #[test]
    fn reader_spawn_failure_marks_the_stream_failed() {
        let limits = Limits {
            stdout: Stream::Tail { cap: 8 },
            stderr: Stream::Tail { cap: 8 },
            ..Limits::silent(Duration::from_secs(1))
        };
        let run = Run {
            end: End::LeaderExited,
            group: GroupState::Drained,
            leader: Leader::NotSpawned,
            leader_exited_first: false,
            stdout: Capture::default(),
            stderr: Capture::default(),
            containment: Containment::DirectChildOnly,
            idle_expired: false,
        };
        let (tx, rx) = mpsc::sync_channel(4);
        let sink = Arc::new(AtomicBool::new(false));
        let mut completion = ReaderCompletion::default();
        // No reader thread can be created for either stream.
        let mut spawn = |_work: Box<dyn FnOnce() + Send>| -> io::Result<()> {
            Err(io::Error::other("no threads"))
        };
        start_readers(
            Some(io::empty()),
            Some(io::empty()),
            &tx,
            &sink,
            &mut completion,
            &mut spawn,
        );

        assert!(completion.stdout_failed);
        assert!(completion.stderr_failed);
        assert!(!run.stdout.eof && !run.stderr.eof);
        assert!(
            rx.try_recv().is_err(),
            "no reader ran, so no message was sent"
        );
        assert!(
            streams_done(&run, &completion, &limits),
            "a stream without a reader must not hold the run open until the timeout"
        );

        // A reader that does start leaves completion to its own Eof or ReadError message.
        let mut completion = ReaderCompletion::default();
        let mut spawn = |work: Box<dyn FnOnce() + Send>| -> io::Result<()> {
            work();
            Ok(())
        };
        start_readers(
            Some(io::empty()),
            None::<io::Empty>,
            &tx,
            &sink,
            &mut completion,
            &mut spawn,
        );
        assert!(!completion.stdout_failed && !completion.stderr_failed);
        assert!(matches!(rx.try_recv(), Ok(Message::Eof(Which::Stdout))));
    }

    #[test]
    fn clean_exit_with_eof_does_not_wait_for_quiesce() {
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/C", "echo done"]);
        let limits = Limits {
            stdout: Stream::Tail { cap: 64 },
            stderr: Stream::Tail { cap: 64 },
            quiesce_after_leader: Some(Duration::from_secs(10)),
            ..Limits::silent(Duration::from_secs(20))
        };
        let started = Instant::now();
        let result = run(&mut cmd, &limits, &AtomicBool::new(false));
        assert!(result.success());
        assert!(result.stdout.eof);
        assert!(result.stderr.eof);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    fn natural_exit_after_elapsed_deadline(idle_output: Option<Duration>) -> Run {
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/C", "exit /b 0"]);
        let limits = Limits {
            idle_output,
            ..Limits::silent(if idle_output.is_some() {
                Duration::from_secs(10)
            } else {
                Duration::from_millis(100)
            })
        };
        let mut on_stdin = |stdin: std::process::ChildStdin| {
            // Hold the supervision loop after spawn until the trivial child has
            // exited and the configured deadline has elapsed.
            thread::sleep(Duration::from_millis(1200));
            drop(stdin);
        };
        let mut consume = |_which: Which, _bytes: &[u8]| {};
        crate::run_consuming_streams_with_stdin(
            &mut cmd,
            &limits,
            &AtomicBool::new(false),
            &mut on_stdin,
            &mut consume,
        )
    }

    #[test]
    fn natural_exit_after_elapsed_timeout_reports_leader_exited() {
        let result = natural_exit_after_elapsed_deadline(None);
        assert!(matches!(result.end, End::LeaderExited), "{:?}", result.end);
        assert!(matches!(
            &result.leader,
            Leader::Reaped(status) if status.success()
        ));
        assert!(result.leader_exited_first);
        assert!(!result.idle_expired);
    }

    #[test]
    fn natural_exit_after_elapsed_idle_reports_leader_exited() {
        let result = natural_exit_after_elapsed_deadline(Some(Duration::from_millis(100)));
        assert!(matches!(result.end, End::LeaderExited), "{:?}", result.end);
        assert!(matches!(
            &result.leader,
            Leader::Reaped(status) if status.success()
        ));
        assert!(result.leader_exited_first);
        assert!(!result.idle_expired);
    }

    #[test]
    fn output_limit_drained_right_after_leader_exit_keeps_leader_exited_first() {
        // THE-3790: the cap trips in the first drain after try_wait observed the exit, before the
        // quiesce branch runs. The hook queues the overflowing chunk at exactly that point.
        fn overflow(tx: &SyncSender<Message>) {
            tx.send(Message::Bytes(Which::Stdout, vec![b'x'; 64]))
                .unwrap();
        }
        AFTER_LEADER_EXIT.with(|slot| slot.set(Some(overflow)));
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/C", "exit 0"]);
        let limits = Limits {
            stdout: Stream::HeadOrFail { cap: 16 },
            stderr: Stream::Tail { cap: 64 },
            quiesce_after_leader: Some(Duration::from_secs(10)),
            ..Limits::silent(Duration::from_secs(20))
        };
        let result = run(&mut cmd, &limits, &AtomicBool::new(false));
        AFTER_LEADER_EXIT.with(|slot| slot.set(None));
        assert!(
            matches!(&result.end, End::OutputLimit(Which::Stdout)),
            "{:?}",
            result.end
        );
        assert!(result.leader_exited_first);
        assert!(matches!(result.leader, Leader::Reaped(status) if status.success()));
    }

    #[test]
    fn silent_child_is_ended_by_idle_output_before_the_timeout() {
        let mut cmd = Command::new("powershell.exe");
        cmd.args([
            "-NoProfile",
            "-Command",
            "Write-Output x; Start-Sleep -Seconds 30",
        ]);
        let limits = Limits {
            stdout: Stream::Tail { cap: 64 },
            stderr: Stream::Tail { cap: 64 },
            kill_settle: Duration::from_secs(2),
            idle_output: Some(Duration::from_secs(3)),
            ..Limits::silent(Duration::from_secs(25))
        };
        let started = Instant::now();
        let result = run(&mut cmd, &limits, &AtomicBool::new(false));
        assert!(matches!(&result.end, End::TimedOut), "{:?}", result.end);
        assert!(result.idle_expired);
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn stdin_handoff_writer_reaches_the_child_and_the_run_succeeds() {
        // findstr echoes every stdin line until EOF, like cat.
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/C", "findstr /R \"^\""]);
        let limits = Limits {
            stdout: Stream::Consume,
            stderr: Stream::Tail { cap: 4096 },
            ..Limits::silent(Duration::from_secs(20))
        };
        let mut writer = None;
        let mut seen = Vec::new();
        let result = crate::run_consuming_streams_with_stdin(
            &mut cmd,
            &limits,
            &AtomicBool::new(false),
            &mut |mut stdin: std::process::ChildStdin| {
                writer = Some(thread::spawn(move || {
                    let written = stdin.write_all(b"hello\n");
                    drop(stdin);
                    written
                }));
            },
            &mut |which: Which, bytes: &[u8]| {
                if which == Which::Stdout {
                    seen.extend_from_slice(bytes);
                }
            },
        );
        assert!(result.success(), "{:?}", result.end);
        assert!(String::from_utf8_lossy(&seen).contains("hello"), "{seen:?}");
        writer
            .expect("on_stdin was called")
            .join()
            .unwrap()
            .unwrap();
    }

    #[test]
    fn stdin_handoff_spawn_failure_skips_the_handoff_and_matches_run() {
        let program = "thegn-proc-no-such-program.exe";
        let mut called = false;
        let handoff_run = crate::run_consuming_streams_with_stdin(
            &mut Command::new(program),
            &Limits::silent(Duration::from_secs(1)),
            &AtomicBool::new(false),
            &mut |_stdin: std::process::ChildStdin| called = true,
            &mut |_which: Which, _bytes: &[u8]| {},
        );
        let plain = run(
            &mut Command::new(program),
            &Limits::silent(Duration::from_secs(1)),
            &AtomicBool::new(false),
        );
        assert!(!called, "on_stdin must not run when spawn fails");
        assert_eq!(handoff_run.error(), plain.error());
        assert!(matches!(
            handoff_run.error(),
            Some(crate::ProcError::Spawn {
                kind: std::io::ErrorKind::NotFound,
                ..
            })
        ));
    }

    #[cfg(windows)]
    #[test]
    fn streaming_tree_spawn_reports_incomplete_setup_cleanup() {
        let directory = tempfile::tempdir().unwrap();
        let mut cmd = Command::new("cmd.exe");
        cmd.current_dir(directory.path());
        cmd.args(["/C", "echo launched>child-ran.txt"]);
        SPAWN_FAILURE_POINT.with(|slot| slot.set(Some(SpawnFailurePoint::Resume)));
        CLEANUP_WAIT_TIMEOUT.with(|flag| flag.set(true));
        let Err((error, complete)) =
            spawn_streaming_tree(&mut cmd, Instant::now() + Duration::from_secs(2))
        else {
            panic!("spawn_streaming_tree unexpectedly succeeded");
        };
        assert!(!complete, "injected cleanup timeout is not confirmed");
        assert!(
            error.to_string().contains("incomplete child cleanup"),
            "{error}"
        );
        assert!(
            error
                .to_string()
                .contains("injected initial thread resume failure"),
            "{error}"
        );
        assert!(!directory.path().join("child-ran.txt").exists());
    }

    #[cfg(windows)]
    #[test]
    fn quiesce_expiry_with_unverifiable_job_reports_survivors() {
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/C", "start /B ping -n 30 127.0.0.1 >NUL"]);
        let limits = Limits {
            quiesce_after_leader: Some(Duration::ZERO),
            kill_settle: Duration::from_millis(100),
            ..Limits::silent(Duration::from_secs(5))
        };
        JOB_ACCOUNTING_FAILURE.with(|failure| failure.set(true));
        let result = run(&mut cmd, &limits, &AtomicBool::new(false));
        JOB_ACCOUNTING_FAILURE.with(|failure| failure.set(false));
        assert!(matches!(result.end, End::LeaderExited));
        assert_eq!(result.group, GroupState::Survivors);
    }

    #[cfg(windows)]
    #[test]
    fn spawn_failure_keeps_backend_containment() {
        let result = run(
            &mut Command::new("thegn-proc-no-such-program.exe"),
            &Limits::silent(Duration::from_secs(1)),
            &AtomicBool::new(false),
        );
        assert!(matches!(result.end, End::Spawn(_)));
        assert_eq!(result.containment, Containment::ProcessGroup);
    }
}
