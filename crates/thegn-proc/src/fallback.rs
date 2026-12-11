use crate::{
    Capture, Containment, End, GroupState, InputFeed, Leader, LeaderExit, Limits, POLL_INTERVAL,
    Run, StdinHandoff, Stream, StreamConsumer, Which, aggregate_fit,
};
use std::{
    io::{self, Read, Write},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(windows)]
use crate::{OwnedChild, OwnedPipeRequest, OwnedPipes, TreeOwner, TreeStopOutcome, TreeStopState};

#[cfg(windows)]
use std::os::windows::{io::AsRawHandle, process::CommandExt};

#[cfg(all(test, windows))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum SpawnFailurePoint {
    Assignment,
    Resume,
}

#[cfg(all(test, windows))]
thread_local! {
    static SPAWN_FAILURE_POINT: std::cell::Cell<Option<SpawnFailurePoint>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(all(test, windows))]
fn take_spawn_failure(point: SpawnFailurePoint) -> bool {
    SPAWN_FAILURE_POINT.with(|slot| slot.replace(None) == Some(point))
}

#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
        },
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
            QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
        },
        Threading::{CREATE_SUSPENDED, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME},
    },
};

#[cfg(windows)]
struct GroupGuard(HANDLE);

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
        unsafe { TerminateJobObject(self.0, 1) != 0 }
    }

    fn is_empty(&self) -> bool {
        self.active_processes().is_ok_and(|active| active == 0)
    }

    fn active_processes(&self) -> io::Result<u32> {
        let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a correctly-sized writable output buffer.
        if unsafe {
            QueryInformationJobObject(
                self.0,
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
                self.0,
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
}

#[cfg(windows)]
impl TreeOwnerInner {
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
        TreeStopOutcome { state, leader }
    }
}

#[cfg(windows)]
impl Drop for GroupGuard {
    fn drop(&mut self) {
        // SAFETY: this guard uniquely owns the job handle. KILL_ON_JOB_CLOSE
        // terminates any process still in the group.
        unsafe { CloseHandle(self.0) };
    }
}

#[cfg(windows)]
fn spawn_owned(cmd: &mut Command) -> io::Result<(Child, GroupGuard)> {
    // Create and configure the job before spawning; no user code can escape
    // between process creation and assignment because the child starts paused.
    // SAFETY: the handle is either transferred to GroupGuard or closed below.
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return Err(io::Error::last_os_error());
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
        return Err(error);
    }
    cmd.creation_flags(CREATE_SUSPENDED);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => {
            unsafe { CloseHandle(job) };
            return Err(error);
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
        if unsafe { AssignProcessToJobObject(job, child.as_raw_handle() as HANDLE) } == 0 {
            Some(io::Error::last_os_error())
        } else {
            None
        }
    });
    if let Some(error) = assignment_error {
        let _ = child.kill();
        let _ = child.wait();
        unsafe { CloseHandle(job) };
        return Err(error);
    }
    let guard = GroupGuard(job);
    #[cfg(all(test, windows))]
    let resume_result = if take_spawn_failure(SpawnFailurePoint::Resume) {
        Err(io::Error::other("injected initial thread resume failure"))
    } else {
        resume_initial_thread(child.id())
    };
    #[cfg(not(all(test, windows)))]
    let resume_result = resume_initial_thread(child.id());
    if let Err(error) = resume_result {
        guard.terminate();
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    Ok((child, guard))
}

#[cfg(not(windows))]
fn spawn_owned(cmd: &mut Command) -> io::Result<(Child, GroupGuard)> {
    cmd.spawn().map(|child| (child, GroupGuard))
}

#[cfg(windows)]
pub(super) fn spawn_tree(
    cmd: &mut Command,
    requested: OwnedPipeRequest,
) -> io::Result<OwnedChild> {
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
            inner: TreeOwnerInner { child, job },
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
fn resume_initial_thread(pid: u32) -> io::Result<()> {
    // SAFETY: snapshot is an owned kernel handle and is closed on every path.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
    // SAFETY: `entry` has the required size and is writable.
    let mut found = unsafe { Thread32First(snapshot, &mut entry) } != 0;
    let mut thread_id = None;
    while found {
        if entry.th32OwnerProcessID == pid {
            if thread_id.replace(entry.th32ThreadID).is_some() {
                unsafe { CloseHandle(snapshot) };
                return Err(io::Error::other(
                    "suspended process has multiple startup threads",
                ));
            }
        }
        found = unsafe { Thread32Next(snapshot, &mut entry) } != 0;
    }
    unsafe { CloseHandle(snapshot) };
    let thread_id =
        thread_id.ok_or_else(|| io::Error::other("suspended startup thread not found"))?;
    // SAFETY: open and resume the unique startup thread, then close its handle.
    let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, thread_id) };
    if thread.is_null() {
        return Err(io::Error::last_os_error());
    }
    let previous = unsafe { ResumeThread(thread) };
    unsafe { CloseHandle(thread) };
    if previous == u32::MAX {
        Err(io::Error::last_os_error())
    } else if previous != 1 {
        Err(io::Error::other("unexpected startup thread suspend count"))
    } else {
        Ok(())
    }
}

enum Message {
    Bytes(Which, Vec<u8>),
    Eof(Which),
}

fn reader<R: Read + Send + 'static>(mut pipe: R, which: Which, tx: SyncSender<Message>) {
    let mut buf = [0_u8; 8192];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => {
                if tx.send(Message::Eof(which)).is_err() {
                    break;
                }
                break;
            }
            Ok(count) => {
                if tx
                    .send(Message::Bytes(which, buf[..count].to_vec()))
                    .is_err()
                {
                    break;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

fn start_reader<R: Read + Send + 'static>(pipe: Option<R>, which: Which, tx: &SyncSender<Message>) {
    if let Some(pipe) = pipe {
        let sender = tx.clone();
        let result = thread::Builder::new()
            .name("thegn-proc-read".to_owned())
            .spawn(move || reader(pipe, which, sender));
        if let Err(_spawn_error) = result {
            // The pipe closes when its owner is dropped; no reader was created.
        }
    }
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
            capture.bytes.extend_from_slice(bytes);
            if capture.bytes.len() > cap {
                let excess = capture.bytes.len() - cap;
                capture.bytes.drain(..excess);
                capture.truncated = true;
            }
            false
        }
        Stream::Consume => false,
    }
}

fn drain(
    rx: &Receiver<Message>,
    run: &mut Run,
    limits: &Limits,
    consume: &mut dyn FnMut(Which, &[u8]),
) -> Option<Which> {
    loop {
        match rx.try_recv() {
            Ok(Message::Bytes(which, bytes)) => {
                let (capture, stream) = match which {
                    Which::Stdout => (&mut run.stdout, limits.stdout),
                    Which::Stderr => (&mut run.stderr, limits.stderr),
                };
                if matches!(stream, Stream::Consume) {
                    consume(which, &bytes);
                }
                if append(capture, stream, &bytes) {
                    return Some(which);
                }
            }
            Ok(Message::Eof(which)) => match which {
                Which::Stdout => run.stdout.eof = true,
                Which::Stderr => run.stderr.eof = true,
            },
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => return None,
        }
    }
}

/// Whether both piped streams are finished (EOF seen, or never piped).
fn streams_done(run: &Run, limits: &Limits) -> bool {
    (run.stdout.eof || matches!(limits.stdout, Stream::Null))
        && (run.stderr.eof || matches!(limits.stderr, Stream::Null))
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
                    containment: Containment::DirectChildOnly,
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
    let mut feed_error = None;
    let feed_rx = if let Some(input) = input {
        let stdin = child.stdin.take();
        let payload = input.to_vec();
        let (feed_tx, feed_rx) = mpsc::sync_channel(1);
        match stdin {
            Some(mut stdin) => {
                let spawned = thread::Builder::new()
                    .name("thegn-proc-feed".to_owned())
                    .spawn(move || {
                        let result = stdin.write_all(&payload);
                        if feed_tx.send(result).is_err() {
                            // The run ended before it could observe the writer result.
                        }
                        drop(stdin);
                    });
                match spawned {
                    Ok(handle) => drop(handle),
                    Err(_spawn_error) => feed_error = Some(io::ErrorKind::Other),
                }
            }
            None => feed_error = Some(io::ErrorKind::Other),
        }
        Some(feed_rx)
    } else {
        None
    };
    let (tx, rx) = mpsc::sync_channel(16);
    let mut child = Some(child);
    start_reader(
        child.as_mut().and_then(|child| child.stdout.take()),
        Which::Stdout,
        &tx,
    );
    start_reader(
        child.as_mut().and_then(|child| child.stderr.take()),
        Which::Stderr,
        &tx,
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
    // Idle-output clock: starts at spawn, reset by every chunk read before the leader exits.
    let mut last_output = start;
    loop {
        let before = run.stdout.total.saturating_add(run.stderr.total);
        if let Some(which) = drain(&rx, &mut run, limits, consume) {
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
                // for EOF and nothing is signalled.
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
                break;
            }
            if streams_done(&run, limits) && group.is_empty() {
                break;
            }
        } else if cancel.load(Ordering::Acquire) {
            run.end = End::Cancelled;
            break;
        } else if start.elapsed() >= limits.timeout {
            run.end = End::TimedOut;
            break;
        } else if limits
            .idle_output
            .is_some_and(|idle| last_output.elapsed() >= idle)
        {
            run.end = End::TimedOut;
            run.idle_expired = true;
            break;
        } else {
            match child
                .as_mut()
                .expect("child retained until reap")
                .try_wait()
            {
                Ok(Some(exit)) => {
                    status = Some(exit);
                    leader_exit_at = Some(Instant::now());
                    continue;
                }
                Ok(None) => {}
                Err(error) => {
                    run.end = End::Supervise(error);
                    run.group = GroupState::Unknown;
                    break;
                }
            }
        }
        thread::sleep(POLL_INTERVAL);
    }

    if matches!(
        &run.end,
        End::TimedOut | End::Cancelled | End::OutputLimit(_) | End::Supervise(_)
    ) {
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
            thread::sleep(POLL_INTERVAL.min(limits.kill_settle.saturating_sub(settle.elapsed())));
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
    if !matches!(
        run.group,
        GroupState::Unknown | GroupState::Survivors | GroupState::Detached
    ) {
        run.group = if matches!(&run.end, End::LeaderExited) {
            if group.is_empty() {
                GroupState::Drained
            } else {
                GroupState::Terminated
            }
        } else {
            GroupState::Terminated
        };
    }
    let grace = Instant::now();
    while !streams_done(&run, limits) && grace.elapsed() < limits.reader_grace {
        if let Some(which) = drain(&rx, &mut run, limits, consume) {
            run.end = End::OutputLimit(which);
        }
        thread::sleep(POLL_INTERVAL);
    }
    if let Some(which) = drain(&rx, &mut run, limits, consume) {
        run.end = End::OutputLimit(which);
    }
    if limits.leader_exit == LeaderExit::Detach
        && run.leader_exited_first
        && matches!(run.group, GroupState::Drained)
    {
        run.group = detached_group(streams_done(&run, limits));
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
    let feed = if let Some(kind) = feed_error {
        InputFeed {
            written: 0,
            complete: false,
            error: Some(kind),
        }
    } else {
        match feed_rx.map(|rx| rx.try_recv()) {
            Some(Ok(Ok(()))) => InputFeed {
                written: input.map_or(0, |bytes| bytes.len() as u64),
                complete: true,
                error: None,
            },
            Some(Ok(Err(error))) => InputFeed {
                written: 0,
                complete: false,
                error: Some(error.kind()),
            },
            Some(Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected)) | None => {
                InputFeed::default()
            }
        }
    };
    (run, feed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[cfg(windows)]
    fn assert_injected_spawn_failure(point: SpawnFailurePoint) {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("child-ran.txt");
        let command = format!("echo launched>\"{}\"", marker.display());
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/C", command.as_str()]);
        SPAWN_FAILURE_POINT.with(|slot| slot.set(Some(point)));
        let result = crate::spawn_tree(
            &mut cmd,
            OwnedPipeRequest {
                stdout: true,
                ..OwnedPipeRequest::default()
            },
        );
        assert!(result.is_err(), "failed containment must return no owner or pipes");
        assert!(!marker.exists(), "the suspended child must not execute on failure");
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
    fn tree_stop_keeps_job_after_leader_exit_and_closes_held_pipe_boundedly() {
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/C", "echo leader-done& start /B ping -n 30 127.0.0.1"]);
        let mut spawned = crate::spawn_tree(
            &mut cmd,
            OwnedPipeRequest {
                stdout: true,
                ..OwnedPipeRequest::default()
            },
        )
        .unwrap();
        let stdout = spawned.pipes.stdout.as_mut().unwrap();
        let mut leader_line = Vec::new();
        loop {
            let mut byte = [0_u8; 1];
            if stdout.read(&mut byte).unwrap() == 0 {
                break;
            }
            leader_line.push(byte[0]);
            if byte[0] == b'\n' {
                break;
            }
        }
        assert!(String::from_utf8_lossy(&leader_line).contains("leader-done"));
        thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        let outcome = spawned
            .owner
            .stop(Duration::from_millis(100), Duration::from_secs(2));
        assert_eq!(outcome.state, TreeStopState::Terminated);
        assert!(matches!(outcome.leader, crate::Leader::Reaped(_)));
        assert!(started.elapsed() < Duration::from_secs(5));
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
    fn detached_group_reports_detached_only_while_a_pipe_is_held() {
        assert_eq!(detached_group(true), GroupState::Drained);
        assert_eq!(detached_group(false), GroupState::Detached);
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
}
