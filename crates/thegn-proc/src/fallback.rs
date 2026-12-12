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
    time::Instant,
};

#[cfg(windows)]
use std::os::windows::{io::AsRawHandle, process::CommandExt};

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
    fn terminate(&self) {
        // SAFETY: the job handle remains owned by this guard for the call.
        unsafe { TerminateJobObject(self.0, 1) };
    }

    fn is_empty(&self) -> bool {
        let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a correctly-sized writable output buffer.
        unsafe {
            QueryInformationJobObject(
                self.0,
                JobObjectBasicAccountingInformation,
                (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            ) != 0
                && info.ActiveProcesses == 0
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
    if unsafe { AssignProcessToJobObject(job, child.as_raw_handle() as HANDLE) } == 0 {
        let error = io::Error::last_os_error();
        let _ = child.kill();
        let _ = child.wait();
        unsafe { CloseHandle(job) };
        return Err(error);
    }
    let guard = GroupGuard(job);
    if let Err(error) = resume_initial_thread(child.id()) {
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
    let mut buf = [0_u8; 8192];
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
                if !discarding {
                    if tx
                        .send(Message::Bytes(which, buf[..count].to_vec()))
                        .is_err()
                    {
                        if sink.load(Ordering::Acquire) {
                            discarding = true;
                        } else {
                            break;
                        }
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

fn start_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
    which: Which,
    tx: &SyncSender<Message>,
    sink: &Arc<AtomicBool>,
) {
    if let Some(pipe) = pipe {
        let sender = tx.clone();
        let sink = Arc::clone(sink);
        let result = thread::Builder::new()
            .name("thegn-proc-read".to_owned())
            .spawn(move || reader(pipe, which, sender, sink));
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
    // Return to supervision after a bounded batch so a slow consumer cannot starve deadlines.
    for _ in 0..16 {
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
    None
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
        let written = Arc::new(AtomicU64::new(0));
        match stdin {
            Some(mut stdin) => {
                let worker_written = Arc::clone(&written);
                let spawned = thread::Builder::new()
                    .name("thegn-proc-feed".to_owned())
                    .spawn(move || {
                        let result = feed_stdin(&mut stdin, &payload, &worker_written);
                        drop(stdin);
                        if feed_tx.send(result).is_err() {
                            // The run ended before it could observe the writer result.
                        }
                    });
                match spawned {
                    Ok(handle) => drop(handle),
                    Err(_spawn_error) => feed_error = Some(io::ErrorKind::Other),
                }
            }
            None => feed_error = Some(io::ErrorKind::Other),
        }
        Some((feed_rx, written))
    } else {
        None
    };
    let (tx, rx) = mpsc::sync_channel(16);
    let sink = Arc::new(AtomicBool::new(false));
    let mut child = Some(child);
    start_reader(
        child.as_mut().and_then(|child| child.stdout.take()),
        Which::Stdout,
        &tx,
        &sink,
    );
    start_reader(
        child.as_mut().and_then(|child| child.stderr.take()),
        Which::Stderr,
        &tx,
        &sink,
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
    let feed = if let Some(kind) = feed_error {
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
            Some((Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected), written)) => {
                InputFeed {
                    written,
                    ..InputFeed::default()
                }
            }
            None => InputFeed::default(),
        }
    };
    (run, feed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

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
        let (written, result) = feed_stdin(
            &mut ShortWriter { accept: 7 },
            b"0123456789",
            &progress,
        );
        assert_eq!(written, 7);
        assert_eq!(progress.load(Ordering::Acquire), 7);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        let (written, result) = feed_stdin(
            &mut ShortWriter { accept: 100 },
            b"0123456789",
            &progress,
        );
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
        assert!(feed.written >= 16, "child's known prefix was accepted: {feed:?}");
        assert!(feed.written < payload.len() as u64);
        assert!(!feed.complete);
        assert_eq!(feed.error, Some(io::ErrorKind::BrokenPipe));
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

    #[cfg(windows)]
    #[test]
    fn detached_runner_sinks_later_output_from_a_surviving_child() {
        let marker = std::env::temp_dir().join(format!(
            "thegn-proc-detach-{}.txt",
            std::process::id()
        ));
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
            tx.send(Message::Bytes(Which::Stdout, vec![b'x']))
                .unwrap();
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
        assert_eq!(
            drain(&rx, &mut run, &limits, &mut |_which, _bytes| consumed += 1),
            None
        );
        assert_eq!(consumed, 16);
        assert!(matches!(rx.try_recv(), Ok(Message::Bytes(Which::Stdout, _))));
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
