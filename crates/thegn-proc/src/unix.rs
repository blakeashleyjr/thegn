use crate::{
    BACKOFF_CAP, Capture, Containment, End, GroupState, InputFeed, Leader, LeaderExit, Limits,
    POLL_INTERVAL, Run, StdinHandoff, Stream, StreamConsumer, TreeOwner, TreeStopOutcome,
    TreeStopState, Which, aggregate_fit,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::{OwnedChild, OwnedPipeRequest, OwnedPipes};
#[cfg(not(target_os = "macos"))]
use nix::errno::Errno;
use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use std::{
    fs::File,
    io,
    os::{
        fd::{AsRawFd, FromRawFd, IntoRawFd},
        unix::process::CommandExt,
    },
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

const MAX_OWNER_PHASE: Duration = Duration::from_secs(30);

#[cfg(test)]
thread_local! {
    static OWNER_OBSERVATION_INCOMPLETE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static OWNER_FORCE_GROUP_LIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn owner_deadline(budget: Duration) -> Instant {
    Instant::now() + budget.min(MAX_OWNER_PHASE)
}

#[cfg(target_os = "linux")]
use std::path::{Path, PathBuf};

struct Guard {
    pid: libc::pid_t,
    active: bool,
    generation_bound: bool,
    /// The leader's status once `own_group_live` reaped it early (THE-1996).
    /// From then on its pid no longer pins the pgid, so destructive signals go
    /// through `signal_group`.
    reaped: Option<Leader>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if self.generation_bound && self.reaped.is_none() && !owner_identity_is_pinned(self) {
            // The owner cannot prove this PID still pins its original PGID.
            // Suppress both the group signal and waitpid when identity is lost.
            // A reaped leader never pins it; that case takes the confirmed
            // post-reap path below instead (THE-3793).
            return;
        }
        if self.reaped.is_some() {
            // The leader is already reaped: never waitpid (the pid may be
            // someone else's now) and kill only on a fresh /proc confirmation
            // that the group is still ours.
            if group_confirmed_after_reap(self.pid) {
                send_group_signal(self.pid, Signal::SIGKILL);
            }
            return;
        }
        let pgid = Pid::from_raw(self.pid);
        if let Err(_gone) = killpg(pgid, Signal::SIGKILL) {
            // The group may already be empty while unwinding; still reap the
            // pinned leader below.
        }
        reap_pid(self.pid);
    }
}

impl Guard {
    fn disarm(&mut self) {
        self.active = false;
    }
}

pub(super) struct TreeOwnerInner {
    child: Child,
    guard: Guard,
}

impl TreeOwnerInner {
    fn group_empty(&mut self, liveness: &mut LivenessScan) -> Option<bool> {
        owner_group_empty(&self.guard, liveness)
    }

    fn wait_group_empty(&mut self, deadline: Instant, liveness: &mut LivenessScan) -> Option<bool> {
        let mut backoff = POLL_INTERVAL;
        loop {
            match self.group_empty(liveness) {
                Some(true) => return Some(true),
                None => return None,
                Some(false) => {}
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Some(false);
            }
            std::thread::sleep(backoff.min(remaining));
            backoff = crate::next_backoff(backoff, remaining);
        }
    }

    pub(super) fn stop(mut self, term_grace: Duration, kill_settle: Duration) -> TreeStopOutcome {
        let term_grace = term_grace.min(MAX_OWNER_PHASE);
        let kill_settle = kill_settle.min(MAX_OWNER_PHASE);
        let mut liveness = LivenessScan::default();
        let state = if self.group_empty(&mut liveness) == Some(true) {
            TreeStopState::Drained
        } else {
            let term_empty = if term_grace.is_zero() {
                false
            } else {
                owner_signal_group(&self.guard, Signal::SIGTERM);
                self.wait_group_empty(owner_deadline(term_grace), &mut liveness) == Some(true)
            };
            if term_empty {
                TreeStopState::Terminated
            } else {
                owner_signal_group(&self.guard, Signal::SIGKILL);
                if self.wait_group_empty(owner_deadline(kill_settle), &mut liveness) == Some(true) {
                    TreeStopState::Terminated
                } else {
                    TreeStopState::Unverified
                }
            }
        };
        let leader = owner_reap_after(&mut self.child, &mut self.guard, kill_settle);
        self.guard.disarm();
        TreeStopOutcome { state, leader }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn spawn_tree(
    cmd: &mut Command,
    requested: OwnedPipeRequest,
) -> io::Result<crate::OwnedChild> {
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
    cmd.process_group(0);
    let mut child = cmd.spawn()?;
    let pid = child.id() as libc::pid_t;
    let pipes = OwnedPipes {
        stdin: child.stdin.take(),
        stdout: child.stdout.take(),
        stderr: child.stderr.take(),
    };
    Ok(OwnedChild {
        owner: TreeOwner {
            inner: TreeOwnerInner {
                child,
                guard: Guard {
                    pid,
                    active: true,
                    generation_bound: true,
                    reaped: None,
                },
            },
        },
        pipes,
    })
}

struct Pipes<'a> {
    stdout: Option<File>,
    stderr: Option<File>,
    out_open: bool,
    err_open: bool,
    feed: Feed<'a>,
    /// Consecutive `poll_pipes` failures other than EINTR; reset by a
    /// successful poll. Reading stops only once this reaches
    /// `POLL_ERROR_LIMIT`.
    poll_errors: u32,
    /// The one consumer for every `Stream::Consume` stream; each Accumulator
    /// only flags whether its stream is delivered (two streams cannot each hold
    /// this `&mut`).
    consume: StreamConsumer<'a>,
}

struct Feed<'a> {
    stdin: Option<File>,
    input: &'a [u8],
    pos: usize,
    state: InputFeed,
}

const FEED_PUMP_CAP: usize = 1 << 20;

/// Consecutive non-EINTR `poll` failures (e.g. a transient ENOMEM) tolerated,
/// each followed by a backoff sleep, before the pipes are given up on.
const POLL_ERROR_LIMIT: u32 = 8;

impl Feed<'_> {
    fn pending(&self) -> bool {
        self.stdin.is_some()
    }

    fn pump(&mut self) {
        let mut written_this_call: usize = 0;
        while self.stdin.is_some() {
            if self.pos == self.input.len() {
                self.close();
                self.state.complete = true;
                return;
            }
            if written_this_call >= FEED_PUMP_CAP {
                return;
            }
            let remaining = (self.input.len() - self.pos).min(FEED_PUMP_CAP - written_this_call);
            let fd = self.stdin.as_ref().map_or(-1, AsRawFd::as_raw_fd);
            // SAFETY: stdin is a live owned descriptor and the input slice is
            // valid for remaining bytes.
            let count =
                unsafe { libc::write(fd, self.input[self.pos..].as_ptr().cast(), remaining) };
            if count > 0 {
                let count = count as usize;
                self.pos += count;
                written_this_call += count;
                self.state.written = self.state.written.saturating_add(count as u64);
                continue;
            }
            if count == 0 {
                self.close();
                self.state.error = Some(io::ErrorKind::WriteZero);
                return;
            }
            let error = io::Error::last_os_error();
            match error.kind() {
                io::ErrorKind::Interrupted => {}
                io::ErrorKind::WouldBlock => return,
                kind => {
                    self.close();
                    self.state.error = Some(kind);
                    return;
                }
            }
        }
    }

    fn close(&mut self) {
        self.stdin = None;
    }
}

struct Accumulator {
    capture: Capture,
    stream: Stream,
    which: Which,
    /// This stream is `Stream::Consume`: hand every chunk to the run's
    /// consumer.
    consume: bool,
}

impl Accumulator {
    fn read(
        &mut self,
        fd: libc::c_int,
        consume: &mut dyn FnMut(Which, &[u8]),
    ) -> io::Result<(bool, bool)> {
        let mut buf = [0_u8; 8192];
        let mut drained = 0;
        loop {
            // SAFETY: fd is an owned, nonblocking pipe descriptor and buf is
            // writable for its length.
            let count = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if count == 0 {
                self.capture.eof = true;
                return Ok((false, false));
            }
            if count < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if error.kind() == io::ErrorKind::WouldBlock {
                    return Ok((false, false));
                }
                self.capture.read_error = true;
                return Err(error);
            }
            let bytes = &buf[..count as usize];
            drained += bytes.len();
            self.capture.total = self.capture.total.saturating_add(bytes.len() as u64);
            if self.consume {
                consume(self.which, bytes);
            }
            match self.stream {
                Stream::Null => {}
                Stream::Head { cap } => {
                    let remaining = cap.saturating_sub(self.capture.bytes.len());
                    self.capture
                        .bytes
                        .extend_from_slice(&bytes[..bytes.len().min(remaining)]);
                    if bytes.len() > remaining {
                        self.capture.truncated = true;
                    }
                }
                Stream::HeadOrFail { cap } => {
                    let remaining = cap.saturating_sub(self.capture.bytes.len());
                    self.capture
                        .bytes
                        .extend_from_slice(&bytes[..bytes.len().min(remaining)]);
                    if bytes.len() > remaining {
                        self.capture.truncated = true;
                        return Ok((true, true));
                    }
                }
                Stream::Tail { cap } => {
                    let old_len = self.capture.bytes.len();
                    let total = old_len.saturating_add(bytes.len());
                    if total > cap {
                        self.capture.truncated = true;
                        if bytes.len() >= cap {
                            // The newest chunk alone fills the tail: replace the
                            // buffer instead of growing to the full chunk size
                            // and shifting the old bytes out again.
                            self.capture.bytes.clear();
                            self.capture
                                .bytes
                                .extend_from_slice(&bytes[bytes.len() - cap..]);
                        } else {
                            self.capture.bytes.extend_from_slice(bytes);
                            // Let the buffer grow to 2x cap before trimming so a
                            // long flood pays one memmove per cap bytes instead of
                            // one per read chunk.
                            let len = self.capture.bytes.len();
                            if len > cap.saturating_mul(2) {
                                let excess = len - cap;
                                self.capture.bytes.drain(..excess);
                            }
                        }
                    } else {
                        self.capture.bytes.extend_from_slice(bytes);
                    }
                }
                Stream::Consume => {}
            }
            if drained >= 1024 * 1024 {
                return Ok((true, false));
            }
        }
    }

    fn finish(&mut self) {
        if let Stream::Tail { cap } = self.stream
            && self.capture.bytes.len() > cap
        {
            let excess = self.capture.bytes.len() - cap;
            self.capture.bytes.drain(..excess);
            self.capture.truncated = true;
        }
    }
}

fn set_nonblocking(file: &File) -> io::Result<()> {
    // SAFETY: fcntl operates on the live descriptor owned by file.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: this updates only the status flags on the owned pipe descriptor.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_blocking(file: &File) -> io::Result<()> {
    // SAFETY: fcntl operates on the live descriptor owned by file.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: this updates only the status flags on the owned pipe descriptor.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Detach: a survivor still holds this pipe. Closing the read end would SIGPIPE
/// it on its next write, so a one-shot named thread reads and discards until
/// EOF (the survivor exits or closes it). If the thread cannot be started the
/// pipe is closed, as before.
fn sink_abandoned(file: File) {
    if let Err(_error) = set_blocking(&file) {
        return;
    }
    if let Err(_spawn_error) = std::thread::Builder::new()
        .name("thegn-proc-sink".to_owned())
        .spawn(move || {
            let mut file = file;
            if let Err(_error) = io::copy(&mut file, &mut io::sink()) {
                // The survivor's end failed or closed; dropping the read end is
                // all that is left.
            }
        })
    {
        // Spawn failure drops the closure and with it the pipe: the pre-sink
        // behaviour.
    }
}

fn leader_exited_once(pid: libc::pid_t) -> io::Result<bool> {
    #[cfg(test)]
    if LEADER_EXITED_INTERRUPTS.with(|interrupts| {
        let left = interrupts.get();
        interrupts.set(left.saturating_sub(1));
        left > 0
    }) {
        return Err(io::Error::from_raw_os_error(libc::EINTR));
    }
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    // SAFETY: waitid initializes siginfo on success. WNOWAIT leaves the leader
    // waitable and pins its pid.
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: successful waitid initialized the siginfo structure.
        Ok(unsafe { info.assume_init().si_pid() } != 0)
    }
}

fn leader_exited(pid: libc::pid_t) -> io::Result<bool> {
    loop {
        match leader_exited_once(pid) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

fn waitpid_once(pid: libc::pid_t) -> io::Result<()> {
    #[cfg(test)]
    if WAITPID_INTERRUPTS.with(|interrupts| {
        let left = interrupts.get();
        interrupts.set(left.saturating_sub(1));
        left > 0
    }) {
        return Err(io::Error::from_raw_os_error(libc::EINTR));
    }
    // SAFETY: the caller owns waiting for this pid, and a null status pointer
    // discards the status.
    let result = unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn reap_pid(pid: libc::pid_t) {
    loop {
        match waitpid_once(pid) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            _ => return,
        }
    }
}

#[cfg(target_os = "linux")]
const GLOBAL_SCAN_CACHE: Duration = Duration::from_millis(50);

#[cfg(all(test, target_os = "linux"))]
thread_local! {
    static PROC_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static GLOBAL_PROC_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Fault injection: fail the next `ProcStatReader::read` with this errno.
    static PROC_STAT_ERRNO: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
thread_local! {
    /// Fault injection: make the next pipe setup (`O_NONBLOCK`) fail.
    static FAIL_PIPE_SETUP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Fault injection: fail this many upcoming `poll_pipes` calls with ENOMEM.
    static POLL_FAILURES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Fault injection: interrupt this many upcoming `poll_pipes` calls.
    static POLL_INTERRUPTS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Fault injection: the post-setup-failure group check never observes the
    /// group empty (a member that outlives SIGKILL).
    static SETUP_FORCE_GROUP_LIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Fault injection: drop this many upcoming forced group signals sent
    /// through `signal_group`.
    static MISS_GROUP_SIGKILL: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Fault injection: interrupt this many upcoming waitid probes.
    static LEADER_EXITED_INTERRUPTS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Fault injection: interrupt this many upcoming waitpid calls.
    static WAITPID_INTERRUPTS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Fault injection: make the next detached reaper thread spawn fail.
    static FAIL_REAPER_SPAWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[derive(Debug, Default)]
struct LivenessScan {
    #[cfg(target_os = "linux")]
    global: Option<(PathBuf, libc::pid_t, Instant, bool)>,
    #[cfg(target_os = "linux")]
    owner: Option<(PathBuf, libc::pid_t, Instant, Option<bool>)>,
}

/// Reusable state for process-group liveness observations.
///
/// On Linux, repeated observations of the same group reuse a `/proc` scan for
/// up to 50 ms. A direct observation of a live group leader or a vanished
/// process group is still returned immediately.
#[cfg(target_os = "linux")]
#[derive(Debug, Default)]
pub struct GroupLiveness {
    scan: LivenessScan,
}

#[cfg(target_os = "linux")]
impl GroupLiveness {
    /// Return whether `pgid` currently has a live member.
    ///
    /// On Linux, the fallback `/proc` scan may be reused for up to 50 ms when
    /// the group leader has exited or is a zombie. The group-existence check
    /// remains immediate.
    pub fn group_has_live_members(&mut self, pgid: u32) -> bool {
        self.group_has_live_members_in(Path::new("/proc"), pgid as libc::pid_t)
    }

    fn group_has_live_members_in(&mut self, proc_root: &Path, pid: libc::pid_t) -> bool {
        group_live_with_scan(proc_root, pid, &mut self.scan)
    }
}

#[cfg(target_os = "linux")]
fn proc_read_dir(path: &Path) -> io::Result<std::fs::ReadDir> {
    #[cfg(test)]
    PROC_READS.with(|reads| reads.set(reads.get().saturating_add(1)));
    std::fs::read_dir(path)
}

#[cfg(target_os = "linux")]
fn proc_read(path: &Path) -> io::Result<Vec<u8>> {
    #[cfg(test)]
    PROC_READS.with(|reads| reads.set(reads.get().saturating_add(1)));
    std::fs::read(path)
}

/// Scratch space for one `/proc` walk: a single path buffer and a single stat
/// buffer shared by every `<pid>/stat` read of the scan, so a walk over
/// thousands of processes does not allocate two paths and a `Vec` per process.
#[cfg(target_os = "linux")]
struct ProcStatReader {
    path: PathBuf,
    stat: Vec<u8>,
}

#[cfg(target_os = "linux")]
impl ProcStatReader {
    /// Room for `/<pid>/stat` after the root without regrowing the path.
    const PATH_SLACK: usize = 24;
    /// A stat line is a few hundred bytes; `comm` is capped at 16.
    const STAT_CAPACITY: usize = 512;

    fn new(proc_root: &Path) -> Self {
        let mut path = PathBuf::with_capacity(proc_root.as_os_str().len() + Self::PATH_SLACK);
        path.push(proc_root);
        Self {
            path,
            stat: Vec::with_capacity(Self::STAT_CAPACITY),
        }
    }

    /// Read `<proc_root>/<name>/stat` into the shared buffer. The returned
    /// bytes are valid until the next call.
    fn read(&mut self, name: &std::ffi::OsStr) -> io::Result<&[u8]> {
        #[cfg(test)]
        PROC_READS.with(|reads| reads.set(reads.get().saturating_add(1)));
        #[cfg(test)]
        if let Some(errno) = PROC_STAT_ERRNO.with(std::cell::Cell::take) {
            return Err(io::Error::from_raw_os_error(errno));
        }
        self.path.push(name);
        self.path.push("stat");
        self.stat.clear();
        let read = File::open(&self.path)
            .and_then(|mut file| io::Read::read_to_end(&mut file, &mut self.stat));
        self.path.pop();
        self.path.pop();
        read.map(|_| self.stat.as_slice())
    }
}

/// Whether a `/proc/<pid>/stat` read failed because the process is gone. One
/// that exits before the open gives ENOENT; one reaped between the open and the
/// read gives ESRCH.
#[cfg(target_os = "linux")]
fn proc_entry_vanished(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH))
}

#[cfg(target_os = "linux")]
fn proc_stat_state_pgrp(stat: &[u8]) -> Option<(u8, libc::pid_t)> {
    let rest = stat.rsplit(|byte| *byte == b')').next()?;
    let mut fields = rest
        .split(u8::is_ascii_whitespace)
        .filter(|field| !field.is_empty());
    let state = *fields.next()?.first()?;
    let _ppid = fields.next()?;
    let pgrp = std::str::from_utf8(fields.next()?).ok()?.parse().ok()?;
    Some((state, pgrp))
}

#[cfg(target_os = "linux")]
fn proc_stat_is_live(stat: &[u8]) -> Option<bool> {
    let (state, _) = proc_stat_state_pgrp(stat)?;
    Some(state != b'Z' && state != b'X' && state != b'x')
}

#[cfg(target_os = "linux")]
fn global_group_scan(proc_root: &Path, pid: libc::pid_t) -> bool {
    #[cfg(test)]
    GLOBAL_PROC_SCANS.with(|scans| scans.set(scans.get().saturating_add(1)));
    let Ok(entries) = proc_read_dir(proc_root) else {
        return true;
    };
    let mut reader = ProcStatReader::new(proc_root);
    for entry in entries {
        let Ok(entry) = entry else {
            return true;
        };
        let name = entry.file_name();
        let Some(member) = name
            .to_str()
            .and_then(|name| name.parse::<libc::pid_t>().ok())
        else {
            continue;
        };
        let stat = match reader.read(&name) {
            Ok(stat) => stat,
            Err(error) if proc_entry_vanished(&error) => continue,
            Err(_) => return true,
        };
        let Some((state, pgrp)) = proc_stat_state_pgrp(stat) else {
            return true;
        };
        let live = state != b'Z' && state != b'X' && state != b'x';
        if live && ((member == pid) || pgrp == pid) {
            return true;
        }
    }
    false
}

#[cfg(target_os = "linux")]
fn owner_group_scan(proc_root: &Path, pid: libc::pid_t) -> Option<bool> {
    #[cfg(test)]
    GLOBAL_PROC_SCANS.with(|scans| scans.set(scans.get().saturating_add(1)));
    let entries = proc_read_dir(proc_root).ok()?;
    let mut reader = ProcStatReader::new(proc_root);
    for entry in entries {
        let entry = entry.ok()?;
        let name = entry.file_name();
        if name
            .to_str()
            .is_none_or(|name| name.parse::<libc::pid_t>().is_err())
        {
            continue;
        }
        let stat = match reader.read(&name) {
            Ok(stat) => stat,
            // A vanished process is not a member; any other failure makes the
            // observation incomplete.
            Err(error) if proc_entry_vanished(&error) => continue,
            Err(_) => return None,
        };
        let (state, pgrp) = proc_stat_state_pgrp(stat)?;
        if state != b'Z' && state != b'X' && state != b'x' && pgrp == pid {
            return Some(true);
        }
    }
    Some(false)
}

fn owner_identity_is_pinned(guard: &Guard) -> bool {
    guard.generation_bound && guard.reaped.is_none() && leader_exited(guard.pid).is_ok()
}

#[cfg(target_os = "linux")]
fn owner_group_empty(guard: &Guard, liveness: &mut LivenessScan) -> Option<bool> {
    #[cfg(test)]
    if OWNER_FORCE_GROUP_LIVE.with(std::cell::Cell::get) {
        return Some(false);
    }
    #[cfg(test)]
    if OWNER_OBSERVATION_INCOMPLETE.with(std::cell::Cell::get) {
        return None;
    }
    match leader_exited(guard.pid) {
        Ok(false) => Some(false),
        Err(_) => None,
        Ok(true) => {
            cached_owner_group_scan(Path::new("/proc"), guard.pid, liveness).map(|live| !live)
        }
    }
}

#[cfg(target_os = "macos")]
fn owner_group_empty(guard: &Guard, _liveness: &mut LivenessScan) -> Option<bool> {
    #[cfg(test)]
    if OWNER_FORCE_GROUP_LIVE.with(std::cell::Cell::get) {
        return Some(false);
    }
    #[cfg(test)]
    if OWNER_OBSERVATION_INCOMPLETE.with(std::cell::Cell::get) {
        return None;
    }
    let exited = match leader_exited(guard.pid) {
        Ok(exited) => exited,
        Err(_) => return None,
    };
    Some(!macos_group_has_live_members(
        guard.pid,
        exited.then_some(guard.pid),
    ))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn owner_group_empty(_guard: &Guard, _liveness: &mut LivenessScan) -> Option<bool> {
    None
}

#[cfg(target_os = "linux")]
fn cached_owner_group_scan(
    proc_root: &Path,
    pid: libc::pid_t,
    scan: &mut LivenessScan,
) -> Option<bool> {
    if let Some((root, cached_pid, at, result)) = &scan.owner
        && root == proc_root
        && *cached_pid == pid
        && at.elapsed() <= GLOBAL_SCAN_CACHE
    {
        return *result;
    }
    let result = owner_group_scan(proc_root, pid);
    scan.owner = Some((proc_root.to_path_buf(), pid, Instant::now(), result));
    result
}

#[cfg(target_os = "linux")]
fn cached_global_group_scan(proc_root: &Path, pid: libc::pid_t, scan: &mut LivenessScan) -> bool {
    if let Some((root, cached_pid, at, result)) = &scan.global
        && root == proc_root
        && *cached_pid == pid
        && at.elapsed() <= GLOBAL_SCAN_CACHE
    {
        return *result;
    }
    let result = global_group_scan(proc_root, pid);
    scan.global = Some((proc_root.to_path_buf(), pid, Instant::now(), result));
    result
}

#[cfg(target_os = "linux")]
fn group_live_with_scan(proc_root: &Path, pid: libc::pid_t, scan: &mut LivenessScan) -> bool {
    if !group_exists(pid) {
        return false;
    }
    let leader_stat = proc_read(&proc_root.join(pid.to_string()).join("stat"));
    if let Ok(stat) = &leader_stat
        && proc_stat_is_live(stat).is_some_and(|live| live)
    {
        return true;
    }
    cached_global_group_scan(proc_root, pid, scan)
}

#[cfg(target_os = "linux")]
fn proc_stat_live_in_session_group(
    stat: &[u8],
    pid: libc::pid_t,
    session: libc::pid_t,
) -> Option<bool> {
    let rest = stat.rsplit(|byte| *byte == b')').next()?;
    let mut fields = rest
        .split(u8::is_ascii_whitespace)
        .filter(|field| !field.is_empty());
    let state = *fields.next()?.first()?;
    let _ppid = fields.next()?;
    let pgrp: libc::pid_t = std::str::from_utf8(fields.next()?).ok()?.parse().ok()?;
    let member_session: libc::pid_t = std::str::from_utf8(fields.next()?).ok()?.parse().ok()?;
    Some(
        state != b'Z' && state != b'X' && state != b'x' && pgrp == pid && member_session == session,
    )
}

/// Fresh (uncached) `/proc` walk for a live process in group `pid` and session
/// `session`.
#[cfg(target_os = "linux")]
fn group_confirmed_in(proc_root: &Path, pid: libc::pid_t, session: libc::pid_t) -> bool {
    #[cfg(test)]
    GLOBAL_PROC_SCANS.with(|scans| scans.set(scans.get().saturating_add(1)));
    let Ok(entries) = proc_read_dir(proc_root) else {
        return false;
    };
    let mut reader = ProcStatReader::new(proc_root);
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let numeric = name
            .to_str()
            .is_some_and(|name| name.parse::<libc::pid_t>().is_ok());
        numeric
            && reader
                .read(&name)
                .is_ok_and(|stat| proc_stat_live_in_session_group(stat, pid, session) == Some(true))
    })
}

/// The identity check a destructive signal needs once the leader has been
/// reaped early.
///
/// While the leader is alive or an unreaped zombie its pid pins the pgid, so
/// `killpg` cannot reach a recycled group. After the reap that pin is gone; a
/// post-reap `killpg(pgid, 0)` only answers "keep waiting?". Before
/// SIGTERM/SIGKILL we therefore re-establish, immediately before signalling,
/// that a live process still carries this pgid inside our own session (the
/// spawned group never leaves it: `setsid` would take a member out of the group
/// too). This is the rare survivors path; the common empty-group path never
/// gets here.
#[cfg(target_os = "linux")]
fn group_confirmed_after_reap(pid: libc::pid_t) -> bool {
    // SAFETY: getsid(0) only queries the calling process's own session id.
    let session = unsafe { libc::getsid(0) };
    session >= 0 && group_confirmed_in(Path::new("/proc"), pid, session)
}

/// Non-Linux never reaps the leader early (see `own_group_live`); refuse
/// rather than signal an unpinned pgid should that ever change.
#[cfg(not(target_os = "linux"))]
fn group_confirmed_after_reap(_pid: libc::pid_t) -> bool {
    false
}

#[cfg(target_os = "linux")]
/// Return whether the process group has a live member.
///
/// This handles groups whose leader the caller cannot reap (it is not the
/// caller's child, e.g. a detached survivor group) and run-owned groups after
/// their leader is reaped. A zombie can keep `killpg(pgid, 0)` succeeding, so
/// emptiness needs the global `/proc` walk. This convenience function creates
/// a fresh cache; callers polling repeatedly should retain a [`GroupLiveness`]
/// handle, which reuses fallback scans for up to 50 ms.
pub fn group_has_live_members(pgid: u32) -> bool {
    GroupLiveness::default().group_has_live_members(pgid)
}

#[cfg(all(test, target_os = "linux"))]
fn group_has_live_members_in(proc_root: &Path, pid: libc::pid_t) -> bool {
    GroupLiveness::default().group_has_live_members_in(proc_root, pid)
}

#[cfg(any(
    all(test, not(target_os = "macos")),
    all(not(target_os = "linux"), not(target_os = "macos"))
))]
fn group_live(pid: libc::pid_t) -> bool {
    #[cfg(target_os = "linux")]
    {
        group_has_live_members_in(Path::new("/proc"), pid)
    }
    #[cfg(not(target_os = "linux"))]
    {
        group_exists(pid)
    }
}

#[cfg(all(test, target_os = "macos"))]
fn group_live(pid: libc::pid_t) -> bool {
    // `killpg(pgid, 0)` counts zombie-only groups as live on macOS. Use libproc
    // so process-group cleanup tests distinguish exited descendants from work.
    macos_group_has_live_members(pid, None)
}

#[cfg(not(target_os = "macos"))]
fn group_exists(pid: libc::pid_t) -> bool {
    match killpg(Pid::from_raw(pid), None) {
        Ok(()) => true,
        Err(Errno::ESRCH) => false,
        Err(_) => true,
    }
}

/// macOS `killpg(pgid, 0)` also sees an unreaped zombie leader, so it cannot
/// prove that the group's pipes have drained while we keep that leader pinned
/// for safe group signalling. libproc gives us the member pids and each
/// process's BSD state; a group containing only zombies has no live work left.
/// Any incomplete or denied observation fails closed as live.
#[cfg(target_os = "macos")]
fn macos_group_has_live_members(
    pgid: libc::pid_t,
    pinned_exited_leader: Option<libc::pid_t>,
) -> bool {
    const MAX_GROUP_MEMBERS: usize = 1024;

    let mut pids = [0 as libc::pid_t; MAX_GROUP_MEMBERS];
    // SAFETY: libproc writes no more than the byte length of the owned buffer.
    // Its return value is a PID count; a full buffer may be truncated, so treat
    // that observation as unknown/live rather than claiming the group drained.
    let count = unsafe {
        libc::proc_listpgrppids(
            pgid,
            pids.as_mut_ptr().cast(),
            std::mem::size_of_val(&pids) as libc::c_int,
        )
    };
    if count < 0 || count as usize >= pids.len() {
        return true;
    }

    pids[..count as usize].iter().any(|&pid| {
        if pid <= 0 {
            return true;
        }
        // `waitid(WNOWAIT)` proves this exact owned child has exited while
        // keeping its PID pinned for safe group signalling. libproc can list
        // that zombie but cannot inspect it (`ESRCH`), so it is the only
        // listed member that may be skipped without a state read.
        if pinned_exited_leader == Some(pid) {
            return false;
        }
        // SAFETY: zero is a valid initial value, and libproc is given the exact
        // size of the caller-owned structure.
        let mut info: libc::proc_bsdshortinfo = unsafe { std::mem::zeroed() };
        let want = std::mem::size_of::<libc::proc_bsdshortinfo>() as libc::c_int;
        // SAFETY: `info` is writable for `want` bytes for the duration of call.
        let got = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDT_SHORTBSDINFO,
                0,
                std::ptr::from_mut(&mut info).cast(),
                want,
            )
        };
        if got != want {
            // libproc can return a PID that exited after enumeration. ESRCH
            // means that member is gone; other failures remain live/unknown
            // so an inaccessible process cannot be mistaken for an empty group.
            if got == 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                return false;
            }
            // The member may have raced with exit or may be unobservable.
            // Either way, another bounded poll is safer than proving emptiness.
            true
        } else if info.pbsi_pgid != pgid as u32 {
            // Membership changed between enumeration and inspection; keep the
            // group owned for another bounded observation.
            true
        } else {
            macos_process_status_is_live(info.pbsi_status)
        }
    })
}

#[cfg(target_os = "macos")]
fn macos_process_status_is_live(status: u32) -> bool {
    status != libc::SZOMB
}

#[derive(Clone, Copy)]
struct PhaseDeadline {
    started: Instant,
    span: Duration,
}

impl PhaseDeadline {
    fn from_now(span: Duration) -> Self {
        Self {
            started: Instant::now(),
            span,
        }
    }

    fn expired(self) -> bool {
        self.started.elapsed() >= self.span
    }

    fn remaining(self) -> Duration {
        self.span.saturating_sub(self.started.elapsed())
    }
}

fn wait_leader(child: &mut Child) -> Leader {
    match child.wait() {
        Ok(status) => Leader::Reaped(status),
        Err(error) => Leader::ReapFailed(error),
    }
}

/// Whether the run's own process group still has a live member.
///
/// - Leader alive: the group is live; no `/proc` read.
/// - Linux leader exited: reap it now (its status, or a reap error, is kept in
///   `guard.reaped` and returned by `reap_after` unchanged), then probe at once
///   with `killpg(pgid, 0)`: `ESRCH` proves the group empty and skips the
///   `/proc` walk. Success proves nothing, because zombie-only members (and a
///   leader whose reap failed, which stays pinned as a zombie) keep the probe
///   succeeding, so it falls through to the cached global `/proc` scan, which
///   ignores zombies. Even after a failed reap this path deliberately skips a
///   separate leader-stat check, since the leader has already exited.
/// - Accepted risk: once the group drains, its pgid could in principle be
///   recycled before the next probe. A post-reap probe therefore only answers
///   "keep waiting?"; destructive signals go through `signal_group`, which
///   re-confirms the group first.
/// - Exit probe impossible (`waitid` fails, i.e. the leader is not our waitable
///   child): the same `ESRCH`-then-cached-scan answer applies, with a leader
///   `/proc/<pid>/stat` check first since the leader may still be alive, as for
///   `group_has_live_members`.
///
/// macOS keeps the leader pinned and uses libproc to ignore zombie-only
/// membership; other non-Linux Unix targets keep the leader pinned and use
/// `killpg(pgid, 0)` conservatively.
fn own_group_live(
    guard: &mut Guard,
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] child: &mut Child,
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] liveness: &mut LivenessScan,
) -> bool {
    #[cfg(not(target_os = "linux"))]
    {
        #[cfg(target_os = "macos")]
        {
            match leader_exited(guard.pid) {
                Ok(true) => macos_group_has_live_members(guard.pid, Some(guard.pid)),
                Ok(false) => macos_group_has_live_members(guard.pid, None),
                Err(_error) => true,
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            group_live(guard.pid)
        }
    }
    #[cfg(target_os = "linux")]
    {
        if guard.reaped.is_none() {
            match leader_exited(guard.pid) {
                Ok(false) => return true,
                Ok(true) => guard.reaped = Some(wait_leader(child)),
                Err(_not_waitable) => {
                    return group_live_with_scan(Path::new("/proc"), guard.pid, liveness);
                }
            }
        }
        reaped_group_live(Path::new("/proc"), guard.pid, liveness)
    }
}

#[cfg(target_os = "linux")]
fn reaped_group_live(proc_root: &Path, pid: libc::pid_t, liveness: &mut LivenessScan) -> bool {
    // A failed reap can leave the leader pinned as a zombie; the scan handles
    // that case and ignores zombie-only group membership too. The leader has
    // already exited here, so skip a separate leader-stat probe that would only
    // re-read (or fail to open) /proc/<pid>/stat before scanning the group.
    if !group_exists(pid) {
        return false;
    }
    cached_global_group_scan(proc_root, pid, liveness)
}

fn poll_pipes(pipes: &Pipes<'_>, timeout: Duration) -> io::Result<Option<bool>> {
    #[cfg(test)]
    if POLL_INTERRUPTS.with(|interrupts| {
        let left = interrupts.get();
        interrupts.set(left.saturating_sub(1));
        left > 0
    }) {
        return Ok(None);
    }
    #[cfg(test)]
    if POLL_FAILURES.with(|failures| {
        let left = failures.get();
        failures.set(left.saturating_sub(1));
        left > 0
    }) {
        return Err(io::Error::from_raw_os_error(libc::ENOMEM));
    }
    let mut fds = [
        libc::pollfd {
            fd: pipes
                .stdout
                .as_ref()
                .filter(|_| pipes.out_open)
                .map_or(-1, AsRawFd::as_raw_fd),
            events: libc::POLLIN | libc::POLLHUP,
            revents: 0,
        },
        libc::pollfd {
            fd: pipes
                .feed
                .stdin
                .as_ref()
                .filter(|_| pipes.feed.pending())
                .map_or(-1, AsRawFd::as_raw_fd),
            events: libc::POLLOUT,
            revents: 0,
        },
        libc::pollfd {
            fd: pipes
                .stderr
                .as_ref()
                .filter(|_| pipes.err_open)
                .map_or(-1, AsRawFd::as_raw_fd),
            events: libc::POLLIN | libc::POLLHUP,
            revents: 0,
        },
    ];
    let millis = timeout.as_millis().min(i32::MAX as u128) as i32;
    // SAFETY: fds points to three initialized pollfd records for the duration
    // of poll.
    let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, millis) };
    if result < 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            Ok(None)
        } else {
            Err(error)
        }
    } else {
        Ok(Some(result > 0))
    }
}

fn drain(
    pipes: &mut Pipes<'_>,
    out: &mut Accumulator,
    err: &mut Accumulator,
) -> io::Result<Option<Which>> {
    pipes.feed.pump();
    let mut result = None;
    if pipes.out_open
        && let Some(pipe) = &pipes.stdout
    {
        let (_, overflow) = match out.read(pipe.as_raw_fd(), &mut *pipes.consume) {
            Ok(result) => result,
            // A failed stdout read must not skip this call's stderr read.
            Err(_error) => {
                out.capture.read_error = true;
                pipes.out_open = false;
                (false, false)
            }
        };
        if out.capture.eof {
            pipes.out_open = false;
        }
        if overflow {
            result = Some(Which::Stdout);
        }
    }
    if pipes.err_open
        && let Some(pipe) = &pipes.stderr
    {
        let (_, overflow) = match err.read(pipe.as_raw_fd(), &mut *pipes.consume) {
            Ok(result) => result,
            Err(_error) => {
                err.capture.read_error = true;
                pipes.err_open = false;
                return Ok(result);
            }
        };
        if err.capture.eof {
            pipes.err_open = false;
        }
        if overflow && result.is_none() {
            result = Some(Which::Stderr);
        }
    }
    Ok(result)
}

fn nap(pipes: &mut Pipes<'_>, backoff: Duration) -> io::Result<()> {
    if pipes.out_open || pipes.err_open || pipes.feed.pending() {
        match poll_pipes(pipes, backoff) {
            Ok(Some(_)) => pipes.poll_errors = 0,
            Ok(None) => std::thread::sleep(backoff),
            Err(_error) if pipes.poll_errors.saturating_add(1) < POLL_ERROR_LIMIT => {
                // Possibly transient (ENOMEM): keep the pipes and retry on the
                // next nap rather than stop draining a still-running child.
                pipes.poll_errors = pipes.poll_errors.saturating_add(1);
                std::thread::sleep(backoff);
            }
            Err(error) => {
                pipes.poll_errors = POLL_ERROR_LIMIT;
                let feed_pending = pipes.feed.pending();
                pipes.out_open = false;
                pipes.err_open = false;
                pipes.feed.close();
                if feed_pending {
                    pipes.feed.state.error = Some(error.kind());
                }
                std::thread::sleep(backoff);
            }
        }
    } else {
        std::thread::sleep(backoff);
    }
    Ok(())
}

struct WaitEmpty {
    empty: bool,
    output_limit: Option<Which>,
}

#[allow(clippy::too_many_arguments)]
fn wait_empty(
    guard: &mut Guard,
    child: &mut Child,
    deadline: PhaseDeadline,
    pipes: &mut Pipes<'_>,
    out: &mut Accumulator,
    err: &mut Accumulator,
    backoff: &mut Duration,
    liveness: &mut LivenessScan,
    retry_sigkill: bool,
) -> io::Result<WaitEmpty> {
    let mut output_limit = None;
    loop {
        if !own_group_live(guard, child, liveness) {
            return Ok(WaitEmpty {
                empty: true,
                output_limit,
            });
        }
        if deadline.expired() {
            return Ok(WaitEmpty {
                empty: false,
                output_limit,
            });
        }
        if retry_sigkill {
            signal_group(guard, Signal::SIGKILL);
        }
        let before = out.capture.total.saturating_add(err.capture.total);
        if let Some(which) = drain(pipes, out, err)? {
            output_limit.get_or_insert(which);
        }
        if out.capture.total.saturating_add(err.capture.total) > before {
            *backoff = POLL_INTERVAL;
        }
        let remaining = deadline.remaining();
        nap(pipes, (*backoff).min(remaining))?;
        *backoff = crate::next_backoff(*backoff, remaining);
    }
}

/// Poll the run's group until it is observed empty or `deadline` expires,
/// without draining pipes (used when pipe setup failed, so the pipes may still
/// be blocking). Returns whether the group was observed empty.
fn wait_empty_after_kill(
    guard: &mut Guard,
    child: &mut Child,
    deadline: PhaseDeadline,
    liveness: &mut LivenessScan,
) -> bool {
    let mut backoff = POLL_INTERVAL;
    loop {
        #[cfg(test)]
        let forced_live = SETUP_FORCE_GROUP_LIVE.with(std::cell::Cell::get);
        #[cfg(not(test))]
        let forced_live = false;
        if !forced_live && !own_group_live(guard, child, liveness) {
            return true;
        }
        if deadline.expired() {
            return false;
        }
        let remaining = deadline.remaining();
        std::thread::sleep(backoff.min(remaining));
        backoff = crate::next_backoff(backoff, remaining);
    }
}

fn send_group_signal(pid: libc::pid_t, signal: Signal) {
    if let Err(_gone) = killpg(Pid::from_raw(pid), signal) {
        // ESRCH means the group drained between its liveness check and this
        // best-effort signal.
    }
}

/// Send a destructive signal to the run's group. While the leader is unreaped
/// its pid pins the pgid (the pre-THE-1996 identity guarantee, kept). Once
/// `own_group_live` has reaped it, the signal is sent only after
/// `group_confirmed_after_reap` re-confirms the group, never on the strength
/// of a post-reap `killpg(pgid, 0)` alone.
fn signal_group(guard: &Guard, signal: Signal) {
    #[cfg(test)]
    if matches!(signal, Signal::SIGKILL)
        && MISS_GROUP_SIGKILL.with(|remaining| {
            let left = remaining.get();
            remaining.set(left.saturating_sub(1));
            left > 0
        })
    {
        return;
    }
    if guard.reaped.is_some() && !group_confirmed_after_reap(guard.pid) {
        return;
    }
    send_group_signal(guard.pid, signal);
}

fn owner_signal_group(guard: &Guard, signal: Signal) -> bool {
    // Keep the original child waitable so its PID continues to pin this PGID.
    // If waitid cannot verify that identity, do not signal a possibly reused group.
    if !owner_identity_is_pinned(guard) {
        return false;
    }
    send_group_signal(guard.pid, signal);
    true
}

fn reap_after(
    child: &mut Child,
    guard: &mut Guard,
    kill_settle: Duration,
    signalled: bool,
) -> Leader {
    if let Some(leader) = guard.reaped.take() {
        // Reaped early by `own_group_live`: this is the leader's own status,
        // unchanged.
        return leader;
    }
    let pid = guard.pid;
    if !signalled {
        return match child.try_wait() {
            Ok(Some(status)) => Leader::Reaped(status),
            Ok(None) => detach(child),
            Err(error) => Leader::ReapFailed(error),
        };
    }
    let deadline = PhaseDeadline::from_now(kill_settle);
    loop {
        match leader_exited(pid) {
            Ok(true) => return wait_leader(child),
            Ok(false) if !deadline.expired() => {
                std::thread::sleep(POLL_INTERVAL.min(deadline.remaining()))
            }
            Ok(false) => return detach(child),
            Err(error) => return Leader::ReapFailed(error),
        }
    }
}

fn owner_reap_after(child: &mut Child, guard: &mut Guard, budget: Duration) -> Leader {
    let deadline = owner_deadline(budget);
    loop {
        match leader_exited(guard.pid) {
            Ok(true) => return wait_leader(child),
            Ok(false) if Instant::now() < deadline => std::thread::sleep(
                POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())),
            ),
            Ok(false) => return detach_bounded(child),
            Err(error) => return Leader::ReapFailed(error),
        }
    }
}

fn start_reap_thread(pid: u32) -> io::Result<()> {
    #[cfg(test)]
    if FAIL_REAPER_SPAWN.with(|fail| fail.replace(false)) {
        return Err(io::Error::other("injected reaper spawn failure"));
    }
    std::thread::Builder::new()
        .name("thegn-proc-reap".to_owned())
        .spawn(move || reap_pid(pid as libc::pid_t))
        .map(drop)
}

fn detach_bounded(child: &mut Child) -> Leader {
    detach_bounded_with(child.id(), start_reap_thread)
}

fn detach_bounded_with(pid: u32, start_reaper: impl FnOnce(u32) -> io::Result<()>) -> Leader {
    match start_reaper(pid) {
        Ok(()) => Leader::Detached,
        // Keep cleanup bounded if the fallback reaper cannot be started. The
        // owner returns the spawn error instead of blocking in Child::wait.
        Err(error) => Leader::ReapFailed(error),
    }
}

fn detach(child: &mut Child) -> Leader {
    match start_reap_thread(child.id()) {
        Ok(()) => Leader::Detached,
        // Reaper startup failed, so this thread remains the only owner able to
        // wait for the leader. Blocking here preserves eventual reaping instead
        // of dropping Child and leaving a zombie.
        Err(_spawn_error) => match child.wait() {
            Ok(status) => Leader::Reaped(status),
            Err(error) => Leader::ReapFailed(error),
        },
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
    run_inner(cmd, limits, cancel, consume, None, None).0
}

pub(super) fn run_consuming_streams_with_stdin(
    cmd: &mut Command,
    limits: &Limits,
    cancel: &AtomicBool,
    on_stdin: StdinHandoff<'_>,
    consume: StreamConsumer<'_>,
) -> Run {
    run_inner(cmd, limits, cancel, consume, None, Some(on_stdin)).0
}

pub(super) fn run_with_input(
    cmd: &mut Command,
    limits: &Limits,
    input: &[u8],
    cancel: &AtomicBool,
) -> (Run, InputFeed) {
    run_inner(
        cmd,
        limits,
        cancel,
        &mut |_which: Which, _bytes: &[u8]| {},
        Some(input),
        None,
    )
}

/// `input` (a payload the poll loop feeds) and `handoff` (the caller takes the
/// pipe) are never both set by the public entry points; either one makes stdin
/// a pipe.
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
    cmd.stdout(if matches!(limits.stdout, Stream::Null) {
        Stdio::null()
    } else {
        Stdio::piped()
    });
    cmd.stderr(if matches!(limits.stderr, Stream::Null) {
        Stdio::null()
    } else {
        Stdio::piped()
    });
    cmd.process_group(0);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => {
            return (
                Run {
                    end: End::Spawn(error),
                    group: GroupState::Unknown,
                    leader: Leader::NotSpawned,
                    leader_exited_first: false,
                    stdout: Capture::default(),
                    stderr: Capture::default(),
                    containment: Containment::ProcessGroup,
                    idle_expired: false,
                },
                InputFeed::default(),
            );
        }
    };
    let pid = child.id() as libc::pid_t;
    let mut guard = Guard {
        pid,
        active: true,
        generation_bound: false,
        reaped: None,
    };
    let stdout = child.stdout.take().map(|pipe| {
        let fd = pipe.into_raw_fd();
        // SAFETY: ownership of this raw descriptor is transferred from
        // ChildStdout to File.
        unsafe { File::from_raw_fd(fd) }
    });
    let stderr = child.stderr.take().map(|pipe| {
        let fd = pipe.into_raw_fd();
        // SAFETY: ownership of this raw descriptor is transferred from
        // ChildStderr to File.
        unsafe { File::from_raw_fd(fd) }
    });
    let mut stdin = child.stdin.take();
    if let Some(handoff) = handoff
        && let Some(pipe) = stdin.take()
    {
        // The group exists and the Guard is armed, so a panicking handoff still
        // kills and reaps. The pipe stays blocking: it is the caller's from
        // here on.
        handoff(pipe);
    }
    let stdin = stdin.map(|pipe| {
        let fd = pipe.into_raw_fd();
        // SAFETY: ownership of this raw descriptor is transferred from
        // ChildStdin to File.
        unsafe { File::from_raw_fd(fd) }
    });
    let input_bytes = input.unwrap_or(&[]);
    let mut feed = Feed {
        stdin,
        input: input_bytes,
        pos: 0,
        state: InputFeed::default(),
    };
    if input.is_some() && input_bytes.is_empty() {
        feed.close();
        feed.state.complete = true;
    }
    let mut pipes = Pipes {
        out_open: stdout.is_some(),
        err_open: stderr.is_some(),
        stdout,
        stderr,
        feed,
        poll_errors: 0,
        consume,
    };
    let setup_error = [&pipes.stdout, &pipes.stderr, &pipes.feed.stdin]
        .into_iter()
        .flatten()
        .find_map(|pipe| {
            #[cfg(test)]
            if FAIL_PIPE_SETUP.with(|fail| fail.replace(false)) {
                return Some(io::Error::from_raw_os_error(libc::EBADF));
            }
            set_nonblocking(pipe).err()
        });
    if let Some(error) = setup_error {
        if pipes.feed.pending() {
            pipes.feed.state.error = Some(error.kind());
        }
        pipes.feed.close();
        // The leader is unreaped here, so its pid still pins the pgid.
        send_group_signal(pid, Signal::SIGKILL);
        // `process_group(0)` creates a group in the existing session, so the
        // child can move to another group before pipe setup (a caller's
        // `pre_exec` hook calling setpgid). The group signal can then miss the
        // leader; kill the owned, still-unreaped child directly as well.
        if let Err(_kill_error) = child.kill() {
            // The group signal above is the primary cleanup; the bounded
            // observation and reap below handle the leader.
        }
        // THE-3794: `Terminated` means "observed empty". Observe the group for
        // kill_settle before claiming it (a member in uninterruptible sleep, or
        // one forked during the signal, can outlive the SIGKILL).
        let mut liveness = LivenessScan::default();
        let group = if wait_empty_after_kill(
            &mut guard,
            &mut child,
            PhaseDeadline::from_now(limits.kill_settle),
            &mut liveness,
        ) {
            GroupState::Terminated
        } else {
            GroupState::Survivors
        };
        let leader = reap_after(&mut child, &mut guard, limits.kill_settle, true);
        guard.disarm();
        // The run never started supervising: report the setup failure itself,
        // not a timeout that never happened.
        return (
            Run {
                end: End::Supervise(error),
                group,
                leader,
                leader_exited_first: false,
                stdout: Capture::default(),
                stderr: Capture::default(),
                containment: Containment::ProcessGroup,
                idle_expired: false,
            },
            pipes.feed.state,
        );
    }
    let start = Instant::now();
    let deadline = PhaseDeadline {
        started: start,
        span: limits.timeout,
    };
    let mut out = Accumulator {
        capture: Capture::default(),
        stream: limits.stdout,
        which: Which::Stdout,
        consume: matches!(limits.stdout, Stream::Consume),
    };
    let mut err = Accumulator {
        capture: Capture::default(),
        stream: limits.stderr,
        which: Which::Stderr,
        consume: matches!(limits.stderr, Stream::Consume),
    };
    let mut backoff = POLL_INTERVAL;
    let mut liveness = LivenessScan::default();
    let mut leader_first = false;
    // Idle-output clock: starts at spawn, reset by every chunk read before the
    // leader exits.
    let mut last_output = start;
    let mut idle_expired = false;
    let mut end = loop {
        if cancel.load(Ordering::Acquire) {
            break End::Cancelled;
        }
        match leader_exited(pid) {
            Ok(true) => {
                leader_first = true;
                if limits.leader_exit == LeaderExit::Detach {
                    // Detach: no quiesce window. One last drain (the leader is
                    // still a pinned zombie, so an overflow here can still
                    // terminate the group safely), then the run ends; the
                    // members left are not signalled.
                    break match drain(&mut pipes, &mut out, &mut err) {
                        Ok(Some(which)) => End::OutputLimit(which),
                        Ok(None) | Err(_) => End::LeaderExited,
                    };
                }
                let quiesce_span = limits
                    .quiesce_after_leader
                    .map_or(deadline.remaining(), |span| deadline.remaining().min(span));
                let quiesce = PhaseDeadline::from_now(quiesce_span);
                let quiesce_end = loop {
                    if cancel.load(Ordering::Acquire) {
                        break End::Cancelled;
                    }
                    let before = out.capture.total.saturating_add(err.capture.total);
                    match drain(&mut pipes, &mut out, &mut err) {
                        Ok(Some(which)) => break End::OutputLimit(which),
                        Ok(None) => {}
                        Err(_error) => {}
                    }
                    if !own_group_live(&mut guard, &mut child, &mut liveness) {
                        break End::LeaderExited;
                    }
                    if out.capture.total.saturating_add(err.capture.total) > before {
                        backoff = POLL_INTERVAL;
                    }
                    if quiesce.expired() {
                        break End::LeaderExited;
                    }
                    let remaining = quiesce.remaining();
                    if let Err(_error) = nap(&mut pipes, backoff.min(remaining)) {}
                    backoff = crate::next_backoff(backoff, remaining);
                };
                break quiesce_end;
            }
            Ok(false) => {}
            Err(error) => break End::Supervise(error),
        }
        if deadline.expired() {
            break End::TimedOut;
        }
        let before = out.capture.total.saturating_add(err.capture.total);
        if let Some(which) = drain(&mut pipes, &mut out, &mut err).unwrap_or_default() {
            break End::OutputLimit(which);
        }
        if out.capture.total.saturating_add(err.capture.total) > before {
            backoff = POLL_INTERVAL;
            last_output = Instant::now();
        }
        // Checked after the drain, so output that arrived during the last nap
        // resets the clock before it can expire.
        let idle_deadline = limits
            .idle_output
            .map(|span| span.saturating_sub(last_output.elapsed()));
        if idle_deadline.is_some_and(|remaining| remaining.is_zero()) {
            idle_expired = true;
            break End::TimedOut;
        }
        // The nap wakes for whichever bound comes first; the timeout check
        // above still runs first.
        let remaining =
            idle_deadline.map_or(deadline.remaining(), |idle| deadline.remaining().min(idle));
        if let Err(_error) = nap(&mut pipes, backoff.min(remaining)) {}
        backoff = crate::next_backoff(backoff, remaining);
    };
    pipes.feed.close();
    let mut group = GroupState::Unknown;
    let mut signalled = false;
    if !matches!(end, End::LeaderExited | End::Supervise(_)) {
        signalled = true;
        if limits.term_grace > Duration::ZERO {
            signal_group(&guard, Signal::SIGTERM);
            match wait_empty(
                &mut guard,
                &mut child,
                PhaseDeadline::from_now(limits.term_grace),
                &mut pipes,
                &mut out,
                &mut err,
                &mut backoff,
                &mut liveness,
                false,
            ) {
                Ok(wait) => {
                    if let Some(which) = wait.output_limit {
                        end = End::OutputLimit(which);
                    }
                    if wait.empty {
                        group = GroupState::Terminated;
                    }
                }
                Err(_error) => {}
            }
        }
        if group != GroupState::Terminated {
            signal_group(&guard, Signal::SIGKILL);
            let wait = wait_empty(
                &mut guard,
                &mut child,
                PhaseDeadline::from_now(limits.kill_settle),
                &mut pipes,
                &mut out,
                &mut err,
                &mut backoff,
                &mut liveness,
                true,
            );
            group = match wait {
                Ok(wait) => {
                    if let Some(which) = wait.output_limit {
                        end = End::OutputLimit(which);
                    }
                    if wait.empty {
                        GroupState::Terminated
                    } else {
                        GroupState::Survivors
                    }
                }
                Err(_error) => GroupState::Survivors,
            };
        }
    } else if matches!(&end, End::LeaderExited) {
        let group_is_live = own_group_live(&mut guard, &mut child, &mut liveness);
        group = match (group_is_live, limits.leader_exit) {
            (false, _) => GroupState::Drained,
            // Detach: never signal the members the leader left behind.
            (true, LeaderExit::Detach) => GroupState::Detached,
            (true, LeaderExit::Quiesce) => GroupState::Terminated,
        };
        if group == GroupState::Terminated {
            signalled = true;
            if limits.term_grace > Duration::ZERO {
                signal_group(&guard, Signal::SIGTERM);
                match wait_empty(
                    &mut guard,
                    &mut child,
                    PhaseDeadline::from_now(limits.term_grace),
                    &mut pipes,
                    &mut out,
                    &mut err,
                    &mut backoff,
                    &mut liveness,
                    false,
                ) {
                    Ok(wait) => {
                        if let Some(which) = wait.output_limit {
                            end = End::OutputLimit(which);
                        }
                    }
                    Err(_error) => {}
                }
            }
            signal_group(&guard, Signal::SIGKILL);
            match wait_empty(
                &mut guard,
                &mut child,
                PhaseDeadline::from_now(limits.kill_settle),
                &mut pipes,
                &mut out,
                &mut err,
                &mut backoff,
                &mut liveness,
                true,
            ) {
                Ok(wait) => {
                    if let Some(which) = wait.output_limit {
                        end = End::OutputLimit(which);
                    }
                    group = if wait.empty {
                        GroupState::Terminated
                    } else {
                        GroupState::Survivors
                    };
                }
                Err(_error) => group = GroupState::Survivors,
            }
        }
    }
    let leader = reap_after(
        &mut child,
        &mut guard,
        limits.kill_settle,
        signalled || leader_first,
    );
    // The leader is reaped (or owned by the reap thread) from here on, so the
    // guard has nothing left to pin: its pgid may belong to detached survivors
    // or be recycled. Disarm before the reader-grace drain, so a consumer panic
    // there cannot SIGKILL a detached group or waitpid a reused pid.
    guard.disarm();
    let grace_end = PhaseDeadline::from_now(limits.reader_grace);
    while (pipes.out_open || pipes.err_open) && !grace_end.expired() {
        match drain(&mut pipes, &mut out, &mut err) {
            Ok(Some(which)) => end = End::OutputLimit(which),
            Ok(None) => {}
            Err(_error) => {}
        }
        let remaining = grace_end.remaining();
        if let Err(_error) = nap(&mut pipes, BACKOFF_CAP.min(remaining)) {}
    }
    match drain(&mut pipes, &mut out, &mut err) {
        Ok(Some(which)) => end = End::OutputLimit(which),
        Ok(None) => {}
        Err(_error) => {}
    }
    if group == GroupState::Detached {
        if pipes.out_open
            && let Some(file) = pipes.stdout.take()
        {
            sink_abandoned(file);
        }
        if pipes.err_open
            && let Some(file) = pipes.stderr.take()
        {
            sink_abandoned(file);
        }
    }
    // A reader-grace OutputLimit overrides the end; the flag only ever
    // accompanies TimedOut.
    let idle_expired = idle_expired && matches!(&end, End::TimedOut);
    out.finish();
    err.finish();
    let mut run = Run {
        end,
        group,
        leader,
        leader_exited_first: leader_first,
        stdout: out.capture,
        stderr: err.capture,
        containment: Containment::ProcessGroup,
        idle_expired,
    };
    aggregate_fit(
        &mut run.stdout,
        &mut run.stderr,
        limits.stdout,
        limits.stderr,
        limits.aggregate_tail_cap,
    );
    (run, pipes.feed.state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        io::Write,
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
        process::ChildStdin,
        sync::{Arc, atomic::AtomicBool, mpsc},
        thread,
    };

    use crate::run_consuming;

    struct Scripts(tempfile::TempDir);

    impl Scripts {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
            Self(dir)
        }
        fn write(&self, name: &str, body: &str) -> PathBuf {
            let path = self.0.path().join(name);
            fs::write(&path, body).unwrap();
            path
        }
        fn path(&self) -> &Path {
            self.0.path()
        }
    }

    #[cfg(target_os = "linux")]
    fn fake_proc_stat(pid: libc::pid_t, state: char, pgrp: libc::pid_t) -> String {
        format!("{pid} (fixture with spaces ) {state} 1 {pgrp} 0")
    }

    #[cfg(target_os = "linux")]
    fn fake_proc_process(root: &Path, pid: libc::pid_t, stat: &str, children: &str) {
        fake_proc_process_bytes(root, pid, stat.as_bytes(), children);
    }

    #[cfg(target_os = "linux")]
    fn fake_proc_process_bytes(root: &Path, pid: libc::pid_t, stat: &[u8], children: &str) {
        let task = root
            .join(pid.to_string())
            .join("task")
            .join(pid.to_string());
        fs::create_dir_all(&task).unwrap();
        fs::write(root.join(pid.to_string()).join("stat"), stat).unwrap();
        fs::write(task.join("children"), children).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn owner_proc_scan_does_not_call_an_unreadable_scan_empty() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("unavailable-proc-root");
        assert_eq!(owner_group_scan(&missing, 1234), None);
        assert!(global_group_scan(&missing, 1234));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn group_scans_skip_a_process_reaped_between_open_and_read() {
        let root = tempfile::tempdir().unwrap();
        fake_proc_process(root.path(), 301, &fake_proc_stat(301, 'S', 301), "");
        for errno in [libc::ESRCH, libc::ENOENT] {
            PROC_STAT_ERRNO.with(|next| next.set(Some(errno)));
            assert_eq!(owner_group_scan(root.path(), 1234), Some(false));
            PROC_STAT_ERRNO.with(|next| next.set(Some(errno)));
            assert!(!global_group_scan(root.path(), 1234));
        }
        // Any other read failure still leaves the group unverified.
        PROC_STAT_ERRNO.with(|next| next.set(Some(libc::EIO)));
        assert_eq!(owner_group_scan(root.path(), 1234), None);
        PROC_STAT_ERRNO.with(|next| next.set(Some(libc::EIO)));
        assert!(global_group_scan(root.path(), 1234));
    }

    #[test]
    fn owner_suppresses_signal_when_leader_identity_is_lost() {
        let guard = Guard {
            pid: libc::pid_t::MAX,
            active: true,
            generation_bound: true,
            reaped: None,
        };
        assert!(!owner_signal_group(&guard, Signal::SIGTERM));
        drop(guard);
    }

    #[cfg(target_os = "linux")]
    fn fixture_group_pid() -> libc::pid_t {
        // The real group keeps killpg(pid, 0) successful while all /proc data
        // below is supplied by the fixture.
        // SAFETY: getpgrp takes no arguments, reads no memory and cannot fail.
        unsafe { libc::getpgrp() }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn group_has_live_members_zombies_are_dead_and_esrch_does_not_read_proc() {
        let root = tempfile::tempdir().unwrap();
        let pid = fixture_group_pid();
        fake_proc_process(root.path(), pid, &fake_proc_stat(pid, 'Z', pid), "201");
        fake_proc_process(root.path(), 201, &fake_proc_stat(201, 'Z', pid), "");
        GLOBAL_PROC_SCANS.with(|scans| scans.set(0));
        assert!(!group_has_live_members_in(root.path(), pid));
        GLOBAL_PROC_SCANS.with(|scans| assert_eq!(scans.get(), 1));

        let mut scan = LivenessScan::default();
        assert!(
            !reaped_group_live(root.path(), pid, &mut scan),
            "a zombie-only group is not a live survivor after the leader is reaped"
        );

        PROC_READS.with(|reads| reads.set(0));
        assert!(!group_has_live_members_in(root.path(), libc::pid_t::MAX));
        PROC_READS.with(|reads| assert_eq!(reads.get(), 0));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn group_has_live_members_finds_reparented_member_once_per_scan_window() {
        let root = tempfile::tempdir().unwrap();
        let pid = fixture_group_pid();
        fake_proc_process(root.path(), pid, &fake_proc_stat(pid, 'Z', pid), "");
        fake_proc_process(root.path(), 301, &fake_proc_stat(301, 'S', pid), "");
        GLOBAL_PROC_SCANS.with(|scans| scans.set(0));
        let mut scan = LivenessScan::default();

        assert!(group_live_with_scan(root.path(), pid, &mut scan));
        assert!(group_live_with_scan(root.path(), pid, &mut scan));
        assert!(reaped_group_live(root.path(), pid, &mut scan));
        GLOBAL_PROC_SCANS.with(|scans| assert_eq!(scans.get(), 1));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn proc_stat_reader_reuses_one_path_and_one_stat_buffer_across_a_scan() {
        let root = tempfile::tempdir().unwrap();
        let long = fake_proc_stat(4_000_000, 'S', 4_000_000);
        let short = fake_proc_stat(7, 'Z', 7);
        fake_proc_process(root.path(), 4_000_000, &long, "");
        fake_proc_process(root.path(), 7, &short, "");

        let mut reader = ProcStatReader::new(root.path());
        let path_capacity = reader.path.capacity();
        let stat_buffer = (reader.stat.as_ptr(), reader.stat.capacity());

        let name = std::ffi::OsStr::new("4000000");
        assert_eq!(reader.read(name).unwrap(), long.as_bytes());
        assert_eq!(reader.path, root.path(), "path restored after a read");
        // A shorter stat after a longer one must not keep stale trailing bytes.
        assert_eq!(
            reader.read(std::ffi::OsStr::new("7")).unwrap(),
            short.as_bytes()
        );
        // A vanished process still reports ENOENT and leaves the path reusable.
        let gone = reader.read(std::ffi::OsStr::new("999")).unwrap_err();
        assert_eq!(gone.kind(), io::ErrorKind::NotFound);
        assert_eq!(reader.path, root.path(), "path restored after an error");
        assert_eq!(reader.read(name).unwrap(), long.as_bytes());

        assert_eq!(reader.path.capacity(), path_capacity, "path regrew");
        assert_eq!(
            (reader.stat.as_ptr(), reader.stat.capacity()),
            stat_buffer,
            "stat buffer was reallocated"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn public_group_liveness_reuses_scan_until_cache_expiry() {
        let root = tempfile::tempdir().unwrap();
        let pid = fixture_group_pid();
        fake_proc_process(root.path(), pid, &fake_proc_stat(pid, 'Z', pid), "");
        fake_proc_process(root.path(), 301, &fake_proc_stat(301, 'S', pid), "");
        let mut liveness = GroupLiveness::default();
        GLOBAL_PROC_SCANS.with(|scans| scans.set(0));

        assert!(liveness.group_has_live_members_in(root.path(), pid));
        assert!(liveness.group_has_live_members_in(root.path(), pid));
        GLOBAL_PROC_SCANS.with(|scans| assert_eq!(scans.get(), 1));

        thread::sleep(GLOBAL_SCAN_CACHE + Duration::from_millis(10));
        let zombie_stat = fake_proc_stat(301, 'Z', pid);
        fs::write(root.path().join("301/stat"), zombie_stat.as_bytes()).unwrap();
        assert!(!liveness.group_has_live_members_in(root.path(), pid));
        GLOBAL_PROC_SCANS.with(|scans| assert_eq!(scans.get(), 2));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reaped_group_live_skips_the_redundant_leader_stat_read() {
        let root = tempfile::tempdir().unwrap();
        let pid = fixture_group_pid();
        fake_proc_process(root.path(), pid, &fake_proc_stat(pid, 'Z', pid), "");
        // A live member would end the scan early, at a point that depends on
        // the directory order.
        fake_proc_process(root.path(), 301, &fake_proc_stat(301, 'Z', pid), "");
        PROC_READS.with(|reads| reads.set(0));
        let mut scan = LivenessScan::default();
        assert!(!reaped_group_live(root.path(), pid, &mut scan));
        // One directory listing plus the two fixture stat reads; the reaped
        // leader is not probed separately before the group scan.
        PROC_READS.with(|reads| assert_eq!(reads.get(), 3));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn owner_group_scan_reuses_live_result_within_the_scan_window() {
        let root = tempfile::tempdir().unwrap();
        let pid = fixture_group_pid();
        fake_proc_process(root.path(), 301, &fake_proc_stat(301, 'S', pid), "");
        GLOBAL_PROC_SCANS.with(|scans| scans.set(0));
        let mut scan = LivenessScan::default();
        assert_eq!(
            cached_owner_group_scan(root.path(), pid, &mut scan),
            Some(true)
        );
        assert_eq!(
            cached_owner_group_scan(root.path(), pid, &mut scan),
            Some(true)
        );
        GLOBAL_PROC_SCANS.with(|scans| assert_eq!(scans.get(), 1));
    }

    #[test]
    fn tail_accumulator_bounds_transient_buffer_growth() {
        let (read, mut write) = test_pipe();
        write.write_all(&[7_u8; 512]).unwrap();
        let mut out = Accumulator {
            capture: Capture::default(),
            stream: Stream::Tail { cap: 64 },
            which: Which::Stdout,
            consume: false,
        };
        let mut consume = |_which: Which, _bytes: &[u8]| {};
        assert_eq!(
            out.read(read.as_raw_fd(), &mut consume).unwrap(),
            (false, false)
        );
        assert_eq!(out.capture.bytes, vec![7_u8; 64]);
        assert!(out.capture.truncated);
        assert!(
            out.capture.bytes.capacity() <= 4 * 64,
            "tail buffer grew to {} bytes for a 64-byte cap",
            out.capture.bytes.capacity()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn liveness_stat_parser_accepts_spaces_parentheses_and_rejects_truncated() {
        assert_eq!(
            proc_stat_state_pgrp(b"9 (name with ) spaces) S 1 9 0"),
            Some((b'S', 9))
        );
        assert_eq!(proc_stat_state_pgrp(b"9 (truncated) S"), None);
        assert_eq!(
            proc_stat_state_pgrp(b"9 (non-utf8 \xff name) S 1 9 0"),
            Some((b'S', 9))
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn real_process_group_is_live_then_dead_after_kill() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 5 & wait"]);
        command.process_group(0);
        let mut child = command.spawn().unwrap();
        let pid = child.id() as libc::pid_t;
        assert!(group_live(pid));

        send_group_signal(pid, Signal::SIGKILL);
        child.wait().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while group_live(pid) && Instant::now() < deadline {
            std::thread::sleep(POLL_INTERVAL);
        }
        assert!(!group_live(pid));
    }

    fn command(path: &Path) -> Command {
        let mut cmd = Command::new("sh");
        cmd.arg(path);
        cmd
    }

    fn proc_state_gone_or_zombie(pid: u32) -> io::Result<bool> {
        let stat_path = PathBuf::from(format!("/proc/{pid}/stat"));
        match fs::read_to_string(stat_path) {
            Ok(stat) => {
                let state = stat
                    .rsplit(')')
                    .next()
                    .and_then(|tail| tail.trim_start().chars().next())
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "missing /proc state")
                    })?;
                Ok(matches!(state, 'Z' | 'X' | 'x'))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(error) => Err(error),
        }
    }

    fn limits(timeout: Duration) -> Limits {
        Limits {
            stdout: Stream::Tail { cap: 4096 },
            stderr: Stream::Tail { cap: 4096 },
            quiesce_after_leader: Some(Duration::from_millis(300)),
            term_grace: Duration::from_millis(50),
            kill_settle: Duration::from_millis(500),
            reader_grace: Duration::from_millis(100),
            ..Limits::silent(timeout)
        }
    }

    #[test]
    fn unbounded_durations_do_not_overflow_instant_arithmetic() {
        // This exits without an orphan, so the huge quiesce span cannot depend
        // on an init process reaping a zombie before the test can finish.
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo hi; exit 0"]);
        let started = Instant::now();
        let result = run(
            &mut cmd,
            &Limits {
                stdout: Stream::Tail { cap: 64 },
                quiesce_after_leader: Some(Duration::MAX),
                term_grace: Duration::MAX,
                kill_settle: Duration::MAX,
                reader_grace: Duration::MAX,
                ..Limits::silent(Duration::MAX)
            },
            &AtomicBool::new(false),
        );
        assert!(matches!(&result.end, End::LeaderExited), "{:?}", result.end);
        assert_eq!(result.group, GroupState::Drained);
        assert_eq!(result.stdout.bytes, b"hi\n");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn phase_deadline_preserves_spans_larger_than_instant_addition() {
        let two_hundred_years = Duration::from_secs(200 * 365 * 24 * 60 * 60);
        let long = PhaseDeadline::from_now(two_hundred_years);
        assert!(long.remaining() >= two_hundred_years - Duration::from_secs(1));

        let maximum = PhaseDeadline::from_now(Duration::MAX);
        assert!(maximum.remaining() >= Duration::from_secs(100 * 365 * 24 * 60 * 60));
    }

    #[test]
    fn timeout_term_grace_and_kill_settle_are_bounded() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "trap '' TERM; exec sleep 30"]);
        let started = Instant::now();
        let result = run(
            &mut cmd,
            &Limits {
                term_grace: Duration::from_millis(120),
                kill_settle: Duration::from_millis(500),
                ..limits(Duration::from_millis(60))
            },
            &AtomicBool::new(false),
        );
        assert!(matches!(&result.end, End::TimedOut));
        assert_eq!(result.group, GroupState::Terminated);
        assert!(started.elapsed() >= Duration::from_millis(140));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn reap_after_waits_for_its_configured_settle_span() {
        let mut cmd = Command::new("sleep");
        cmd.arg("30").process_group(0);
        let mut child = cmd.spawn().unwrap();
        let mut guard = Guard {
            pid: child.id() as libc::pid_t,
            active: true,
            reaped: None,
            generation_bound: false,
        };
        let started = Instant::now();
        let leader = reap_after(&mut child, &mut guard, Duration::from_millis(100), true);
        let elapsed = started.elapsed();
        assert!(matches!(leader, Leader::Detached));
        assert!(elapsed >= Duration::from_millis(80));
        assert!(elapsed < Duration::from_secs(2));
        guard.disarm();
        send_group_signal(guard.pid, Signal::SIGKILL);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn timeout_kills_group() {
        let dir = Scripts::new();
        let pid_file = dir.path().join("descendant.pid");
        let script = "trap 'wait \"$child\"; exit 0' TERM\n\
                      sleep 2 & child=$!\n\
                      printf '%s\\n' \"$child\" > \"$1\"\n\
                      wait\n";
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script, "timeout-kills-group"]);
        cmd.arg(&pid_file);
        let result = run(
            &mut cmd,
            &limits(Duration::from_secs(1)),
            &AtomicBool::new(false),
        );
        assert!(matches!(&result.end, End::TimedOut));
        assert_eq!(result.group, GroupState::Terminated);
        assert!(matches!(result.leader, Leader::Reaped(_)));
        let descendant = fs::read_to_string(pid_file)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while matches!(proc_state_gone_or_zombie(descendant), Ok(false))
            && Instant::now() < deadline
        {
            thread::sleep(POLL_INTERVAL);
        }
        assert!(proc_state_gone_or_zombie(descendant).unwrap());
    }

    #[test]
    fn early_leader_exit_with_background_child_is_killed_after_quiesce() {
        let dir = Scripts::new();
        let script = dir.write("quiesce.sh", "sleep 30 & exit 0\n");
        let started = Instant::now();
        let result = run(
            &mut command(&script),
            &limits(Duration::from_secs(3)),
            &AtomicBool::new(false),
        );
        assert!(matches!(&result.end, End::LeaderExited));
        assert_eq!(result.group, GroupState::Terminated);
        assert!(result.success());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    /// A member that blocks until the test creates `release` (bounded by the
    /// test's deadlines).
    #[cfg(target_os = "linux")]
    fn lingering_member_script(
        dir: &Scripts,
        pid_file: &Path,
        release: &Path,
        code: i32,
    ) -> PathBuf {
        dir.write(
            "linger.sh",
            &format!(
                "echo $$ > '{}'\n(while [ ! -e '{}' ]; do sleep 0.02; done) >/dev/null 2>&1 &\nexit {code}\n",
                pid_file.display(),
                release.display()
            ),
        )
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reap_then_live_scan_tracks_a_lingering_member_and_keeps_the_exit_code() {
        let dir = Scripts::new();
        let pid_file = dir.path().join("leader.pid");
        let release = dir.path().join("release");
        let script = lingering_member_script(&dir, &pid_file, &release, 7);
        let mut cmd = command(&script);
        cmd.process_group(0);
        let mut child = cmd.spawn().unwrap();
        let pid = child.id() as libc::pid_t;
        let mut guard = Guard {
            pid,
            active: true,
            generation_bound: false,
            reaped: None,
        };
        let mut liveness = LivenessScan::default();
        GLOBAL_PROC_SCANS.with(|scans| scans.set(0));
        let deadline = Instant::now() + Duration::from_secs(10);
        while guard.reaped.is_none() {
            assert!(
                own_group_live(&mut guard, &mut child, &mut liveness),
                "the lingering member keeps the group live across the reap"
            );
            assert!(Instant::now() < deadline, "the leader was never reaped");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            own_group_live(&mut guard, &mut child, &mut liveness),
            "post-reap probe must report the lingering member"
        );
        fs::write(&release, "").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while own_group_live(&mut guard, &mut child, &mut liveness) {
            assert!(Instant::now() < deadline, "the group never drained");
            thread::sleep(Duration::from_millis(10));
        }
        GLOBAL_PROC_SCANS.with(|scans| {
            assert!(scans.get() > 0, "live-member scan missed the group");
        });
        match guard.reaped.take() {
            Some(Leader::Reaped(status)) => assert_eq!(status.code(), Some(7)),
            other => panic!("leader status lost: {other:?}"),
        }
        guard.disarm();
    }

    /// THE-3793: a generation-bound guard whose leader was already reaped must
    /// still kill confirmed survivors on drop instead of returning early.
    #[cfg(target_os = "linux")]
    #[test]
    fn generation_bound_guard_with_reaped_leader_kills_confirmed_survivors_on_drop() {
        let dir = Scripts::new();
        let pid_file = dir.path().join("member.pid");
        let script = dir.write(
            "survivor.sh",
            &format!(
                "sleep 30 >/dev/null 2>&1 &\necho $! > '{}'\nexit 0\n",
                pid_file.display()
            ),
        );
        let mut cmd = command(&script);
        cmd.process_group(0);
        let mut child = cmd.spawn().unwrap();
        let pid = child.id() as libc::pid_t;
        let mut guard = Guard {
            pid,
            active: true,
            generation_bound: false,
            reaped: None,
        };
        let mut liveness = LivenessScan::default();
        let deadline = Instant::now() + Duration::from_secs(10);
        while guard.reaped.is_none() {
            assert!(
                own_group_live(&mut guard, &mut child, &mut liveness),
                "the background member keeps the group live across the reap"
            );
            assert!(Instant::now() < deadline, "the leader was never reaped");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            own_group_live(&mut guard, &mut child, &mut liveness),
            "post-reap probe must still see the background member"
        );
        let member = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();
        assert!(!proc_state_gone_or_zombie(member).unwrap());
        guard.generation_bound = true;
        drop(guard);
        let deadline = Instant::now() + Duration::from_secs(5);
        while matches!(proc_state_gone_or_zombie(member), Ok(false)) && Instant::now() < deadline {
            thread::sleep(POLL_INTERVAL);
        }
        let killed = proc_state_gone_or_zombie(member).unwrap();
        if !killed {
            send_group_signal(pid, Signal::SIGKILL);
        }
        assert!(killed, "drop must SIGKILL the confirmed post-reap group");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn leader_is_reaped_while_its_group_drains_and_keeps_its_exit_code() {
        let dir = Scripts::new();
        let pid_file = dir.path().join("leader.pid");
        let release = dir.path().join("release");
        let script = lingering_member_script(&dir, &pid_file, &release, 5);
        let configured = Limits {
            quiesce_after_leader: Some(Duration::from_secs(20)),
            ..limits(Duration::from_secs(30))
        };
        let runner =
            thread::spawn(move || run(&mut command(&script), &configured, &AtomicBool::new(false)));
        let deadline = Instant::now() + Duration::from_secs(10);
        let pid = loop {
            if let Ok(value) = fs::read_to_string(&pid_file)
                && let Ok(pid) = value.trim().parse::<u32>()
            {
                break pid;
            }
            assert!(Instant::now() < deadline, "leader pid was not written");
            thread::sleep(Duration::from_millis(10));
        };
        let stat_path = PathBuf::from(format!("/proc/{pid}/stat"));
        while stat_path.exists() {
            assert!(
                Instant::now() < deadline,
                "the exited leader was not reaped while its group lingered"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !runner.is_finished(),
            "the run must keep waiting for the lingering member"
        );
        fs::write(&release, "").unwrap();
        let result = runner.join().unwrap();
        assert!(matches!(&result.end, End::LeaderExited), "{:?}", result.end);
        assert_eq!(result.group, GroupState::Drained);
        assert!(result.leader_exited_first);
        assert!(
            matches!(&result.leader, Leader::Reaped(status) if status.code() == Some(5)),
            "{:?}",
            result.leader
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn empty_group_after_leader_exit_reads_no_proc() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exit 3"]);
        PROC_READS.with(|reads| reads.set(0));
        GLOBAL_PROC_SCANS.with(|scans| scans.set(0));
        let result = run(
            &mut cmd,
            &limits(Duration::from_secs(10)),
            &AtomicBool::new(false),
        );
        assert!(matches!(&result.end, End::LeaderExited), "{:?}", result.end);
        assert_eq!(result.group, GroupState::Drained);
        assert!(
            matches!(&result.leader, Leader::Reaped(status) if status.code() == Some(3)),
            "{:?}",
            result.leader
        );
        PROC_READS.with(|reads| assert_eq!(reads.get(), 0, "empty group read /proc"));
        GLOBAL_PROC_SCANS.with(|scans| assert_eq!(scans.get(), 0, "empty group scanned /proc"));
    }

    #[test]
    fn empty_group_after_leader_exit_is_drained_on_every_unix_target() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exit 3"]);
        let result = run(
            &mut cmd,
            &limits(Duration::from_secs(5)),
            &AtomicBool::new(false),
        );
        assert!(matches!(&result.end, End::LeaderExited), "{:?}", result.end);
        assert_eq!(result.group, GroupState::Drained);
        assert!(matches!(&result.leader, Leader::Reaped(status) if status.code() == Some(3)));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn darwin_group_state_ignores_zombie_leader_but_keeps_live_members() {
        assert!(!macos_process_status_is_live(libc::SZOMB));
        assert!(macos_process_status_is_live(libc::SRUN), "SRUN is live");
        assert!(macos_process_status_is_live(libc::SSLEEP), "SSLEEP is live");
        assert!(
            macos_process_status_is_live(u32::MAX),
            "unknown states fail closed"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn not_our_child_group_falls_back_to_the_proc_scan() {
        let dir = Scripts::new();
        let pid_file = dir.path().join("leader.pid");
        let release = dir.path().join("release");
        let script = lingering_member_script(&dir, &pid_file, &release, 0);
        let mut cmd = command(&script);
        cmd.process_group(0);
        let mut child = cmd.spawn().unwrap();
        let pgid = child.id();
        // The leader is reaped here, outside the supervisor: the lingering
        // member is not our child.
        child.wait().unwrap();
        GLOBAL_PROC_SCANS.with(|scans| scans.set(0));
        let mut liveness = GroupLiveness::default();
        let live = liveness.group_has_live_members(pgid);
        GLOBAL_PROC_SCANS
            .with(|scans| assert!(scans.get() >= 1, "the fallback did not scan /proc"));
        fs::write(&release, "").unwrap();
        assert!(live, "the lingering member must be found by the scan");
        let deadline = Instant::now() + Duration::from_secs(10);
        while liveness.group_has_live_members(pgid) {
            assert!(Instant::now() < deadline, "the group never drained");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn lowercase_x_state_is_dead_in_all_linux_liveness_scans() {
        let root = tempfile::tempdir().unwrap();
        let pid = 400;
        let stat = fake_proc_stat(pid, 'x', pid);
        assert_eq!(proc_stat_is_live(stat.as_bytes()), Some(false));
        fake_proc_process(root.path(), pid, &stat, "");
        assert!(!global_group_scan(root.path(), pid));
        assert_eq!(owner_group_scan(root.path(), pid), Some(false));
        assert!(!group_confirmed_in(root.path(), pid, 0), "dead x member");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn post_reap_confirmation_requires_a_live_member_in_our_session() {
        let root = tempfile::tempdir().unwrap();
        let pid = 400;
        fake_proc_process(root.path(), 401, &fake_proc_stat(401, 'S', pid), "");
        fake_proc_process(root.path(), 402, &fake_proc_stat(402, 'S', 999), "");
        assert!(group_confirmed_in(root.path(), pid, 0));
        assert!(!group_confirmed_in(root.path(), pid, 9), "foreign session");
        assert!(!group_confirmed_in(root.path(), 500, 0), "no member");
        let zombies = tempfile::tempdir().unwrap();
        fake_proc_process(zombies.path(), 401, &fake_proc_stat(401, 'Z', pid), "");
        assert!(!group_confirmed_in(zombies.path(), pid, 0), "zombie member");

        let non_utf8 = tempfile::tempdir().unwrap();
        fake_proc_process_bytes(
            non_utf8.path(),
            401,
            b"401 (member-\xff-name) S 1 400 0",
            "",
        );
        assert!(group_confirmed_in(non_utf8.path(), pid, 0));
    }

    #[test]
    fn group_may_finish_background_work_before_the_deadline() {
        let dir = Scripts::new();
        let marker = dir.path().join("finished");
        let script = dir.write(
            "drained.sh",
            &format!("(sleep 0.3; touch '{}') & exit 0\n", marker.display()),
        );
        let configured = Limits {
            quiesce_after_leader: Some(Duration::from_secs(2)),
            ..limits(Duration::from_secs(4))
        };
        let result = run(&mut command(&script), &configured, &AtomicBool::new(false));
        assert!(matches!(&result.end, End::LeaderExited));
        assert_eq!(result.group, GroupState::Drained);
        assert!(marker.exists());
    }

    #[test]
    fn cancellation_kills_and_reaps() {
        let dir = Scripts::new();
        let script = dir.write("cancel.sh", "sleep 30 & wait\n");
        let cancel = Arc::new(AtomicBool::new(false));
        let child_cancel = Arc::clone(&cancel);
        let runner = thread::spawn(move || {
            run(
                &mut command(&script),
                &limits(Duration::from_secs(10)),
                &child_cancel,
            )
        });
        thread::sleep(Duration::from_millis(100));
        cancel.store(true, Ordering::Release);
        let result = runner.join().unwrap();
        assert!(matches!(&result.end, End::Cancelled));
        assert_eq!(result.group, GroupState::Terminated);
        assert!(matches!(result.leader, Leader::Reaped(_)));
    }

    #[test]
    fn cancel_during_quiesce_is_cancelled_with_leader_exited_first() {
        let dir = Scripts::new();
        let marker = dir.path().join("ready");
        let script = dir.write(
            "cancel-quiesce.sh",
            &format!("sleep 30 & : > '{}'; exit 0\n", marker.display()),
        );
        let cancel = Arc::new(AtomicBool::new(false));
        let child_cancel = Arc::clone(&cancel);
        let runner = thread::spawn(move || {
            let config = Limits {
                quiesce_after_leader: Some(Duration::from_secs(20)),
                ..limits(Duration::from_secs(60))
            };
            run(&mut command(&script), &config, &child_cancel)
        });
        let cancel_started = std::time::Instant::now();
        let ready_deadline = cancel_started + Duration::from_secs(30);
        while !marker.exists() {
            assert!(
                std::time::Instant::now() < ready_deadline,
                "leader never wrote its ready marker"
            );
            thread::sleep(Duration::from_millis(10));
        }
        thread::sleep(Duration::from_millis(500));
        cancel.store(true, Ordering::Release);
        let result = runner.join().unwrap();
        let elapsed = cancel_started.elapsed();
        assert!(
            matches!(&result.end, End::Cancelled),
            "end {:?} after {elapsed:?}",
            result.end
        );
        assert!(
            result.leader_exited_first,
            "leader did not exit first (waited {elapsed:?})"
        );
        assert_eq!(result.group, GroupState::Terminated, "after {elapsed:?}");
    }

    #[test]
    fn head_or_fail_overflow_is_killed() {
        let dir = Scripts::new();
        let script = dir.write("flood.sh", "yes\n");
        let configured = Limits {
            stdout: Stream::HeadOrFail { cap: 1024 },
            ..limits(Duration::from_secs(5))
        };
        let result = run(&mut command(&script), &configured, &AtomicBool::new(false));
        assert!(matches!(&result.end, End::OutputLimit(Which::Stdout)));
        assert_eq!(result.group, GroupState::Terminated);
        assert!(result.stdout.bytes.len() <= 1024);
    }

    #[test]
    fn head_or_fail_overflow_during_term_grace_is_preserved() {
        let dir = Scripts::new();
        let ready = dir.path().join("term-child-ready");
        let script = dir.write(
            "term-overflow.sh",
            &format!(
                "(trap '' TERM; : > '{}'; sleep 0.03; head -c 128 /dev/zero; sleep 30) &\n\
                 while [ ! -e '{}' ]; do :; done\n\
                 exit 0\n",
                ready.display(),
                ready.display()
            ),
        );
        let configured = Limits {
            stdout: Stream::HeadOrFail { cap: 16 },
            stderr: Stream::Null,
            quiesce_after_leader: Some(Duration::ZERO),
            term_grace: Duration::from_millis(300),
            kill_settle: Duration::from_millis(500),
            ..limits(Duration::from_secs(2))
        };
        let started = Instant::now();
        let result = run(&mut command(&script), &configured, &AtomicBool::new(false));
        assert!(
            matches!(&result.end, End::OutputLimit(Which::Stdout)),
            "end {:?}",
            result.end
        );
        assert_eq!(result.stdout.bytes.len(), 16);
        assert!(result.stdout.truncated);
        assert_eq!(result.stdout.total, 128);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn head_burst_keeps_prefix_and_drains_to_leader_exit() {
        let dir = Scripts::new();
        let script = dir.write("head-burst.sh", "head -c 3145728 /dev/zero\n");
        let configured = Limits {
            stdout: Stream::Head { cap: 1024 * 1024 },
            stderr: Stream::Null,
            ..limits(Duration::from_secs(5))
        };
        let result = run(&mut command(&script), &configured, &AtomicBool::new(false));
        assert!(matches!(&result.end, End::LeaderExited));
        assert_eq!(result.stdout.bytes, vec![0; 1024 * 1024]);
        assert!(result.stdout.truncated);
        assert_eq!(result.stdout.total, 3 * 1024 * 1024);
    }

    #[test]
    fn spawn_failure_error_kind() {
        let mut cmd = Command::new("/no/such/thegn-proc-program");
        let result = run(
            &mut cmd,
            &Limits::silent(Duration::from_secs(1)),
            &AtomicBool::new(false),
        );
        assert!(
            matches!(&result.end, End::Spawn(error) if error.kind() == io::ErrorKind::NotFound)
        );
        assert_eq!(result.group, GroupState::Unknown);
    }

    #[test]
    fn signal_exit_mapped() {
        use std::os::unix::process::ExitStatusExt;

        let mut cmd = Command::new("sh");
        cmd.args(["-c", "kill -TERM $$"]);
        let result = run(
            &mut cmd,
            &Limits::silent(Duration::from_secs(2)),
            &AtomicBool::new(false),
        );
        assert!(matches!(&result.end, End::LeaderExited));
        assert!(matches!(
            result.error(),
            Some(crate::ProcError::NonZero(status))
                if status.code().is_none() && status.signal() == Some(libc::SIGTERM)
        ));
    }

    #[test]
    fn output_bound_truncates_and_flags() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "printf 'abcdef'; printf 'uvwxyz' >&2"]);
        let configured = Limits {
            stdout: Stream::Head { cap: 3 },
            stderr: Stream::Head { cap: 3 },
            ..Limits::silent(Duration::from_secs(2))
        };
        let result = run(&mut cmd, &configured, &AtomicBool::new(false));
        assert!(result.success());
        assert_eq!(result.stdout.bytes, b"abc");
        assert_eq!(result.stderr.bytes, b"uvw");
        assert!(result.stdout.truncated);
        assert!(result.stderr.truncated);
        assert_eq!(result.stdout.total, 6);
        assert_eq!(result.stderr.total, 6);
    }

    #[test]
    fn tail_flood_past_cap_does_not_block() {
        let dir = Scripts::new();
        let script = dir.write(
            "tail.sh",
            "head -c 2097152 /dev/zero; head -c 2097152 /dev/zero >&2\n",
        );
        let configured = Limits {
            stdout: Stream::Tail { cap: 32 * 1024 },
            stderr: Stream::Tail { cap: 32 * 1024 },
            aggregate_tail_cap: Some(48 * 1024),
            ..limits(Duration::from_secs(10))
        };
        let result = run(&mut command(&script), &configured, &AtomicBool::new(false));
        assert!(matches!(&result.end, End::LeaderExited));
        assert_eq!(
            result.stdout.bytes.len() + result.stderr.bytes.len(),
            48 * 1024
        );
        assert!(result.stdout.truncated || result.stderr.truncated);
        assert!(result.stdout.total >= 2 * 1024 * 1024);
        assert!(result.stderr.total >= 2 * 1024 * 1024);
    }

    #[test]
    fn zero_reader_grace_drains_large_final_burst_to_eof() {
        let dir = Scripts::new();
        let script = dir.write("burst.sh", "head -c 204800 /dev/zero\n");
        let configured = Limits {
            stdout: Stream::Tail { cap: 1024 * 1024 },
            stderr: Stream::Null,
            reader_grace: Duration::ZERO,
            ..limits(Duration::from_secs(3))
        };
        let result = run(&mut command(&script), &configured, &AtomicBool::new(false));
        assert!(matches!(&result.end, End::LeaderExited));
        assert_eq!(result.stdout.total, 200 * 1024);
        assert_eq!(result.stdout.bytes.len(), 200 * 1024);
        assert!(result.stdout.eof);
    }

    #[test]
    fn term_resistant_descendant_is_killed() {
        if !Path::new("/proc/self/stat").exists() {
            return;
        }
        let dir = Scripts::new();
        let pid_file = dir.path().join("child.pid");
        let script = dir.write(
            "resist.sh",
            &format!(
                "trap '' TERM; sleep 30 & child=$!; echo $child > '{}'; wait\n",
                pid_file.display()
            ),
        );
        let result = run(
            &mut command(&script),
            &limits(Duration::from_millis(250)),
            &AtomicBool::new(false),
        );
        assert_eq!(result.group, GroupState::Terminated);
        let pid: u32 = fs::read_to_string(pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(proc_state_gone_or_zombie(pid).unwrap());
    }

    #[test]
    fn missed_first_sigkill_is_retried_after_timeout() {
        if !Path::new("/proc/self/stat").exists() {
            return;
        }
        let dir = Scripts::new();
        let pid_file = dir.path().join("missed-timeout.pid");
        let script = dir.write(
            "missed-timeout.sh",
            &format!(
                "trap '' TERM; sleep 5 & child=$!; echo $child > '{}'; wait\n",
                pid_file.display()
            ),
        );
        let configured = Limits {
            term_grace: Duration::from_millis(50),
            kill_settle: Duration::from_millis(500),
            ..limits(Duration::from_millis(150))
        };
        MISS_GROUP_SIGKILL.with(|miss| miss.set(1));
        let started = Instant::now();
        let result = run(&mut command(&script), &configured, &AtomicBool::new(false));
        let elapsed = started.elapsed();
        MISS_GROUP_SIGKILL.with(|miss| miss.set(0));
        assert!(matches!(&result.end, End::TimedOut), "{:?}", result.end);
        assert_eq!(result.group, GroupState::Terminated);
        assert!(
            elapsed < Duration::from_secs(2),
            "kept retrying past the settle deadline: {elapsed:?}"
        );
        let pid: u32 = fs::read_to_string(pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(proc_state_gone_or_zombie(pid).unwrap());
    }

    #[test]
    fn missed_first_sigkill_is_retried_after_leader_exit() {
        if !Path::new("/proc/self/stat").exists() {
            return;
        }
        let dir = Scripts::new();
        let pid_file = dir.path().join("missed-leader.pid");
        let script = dir.write(
            "missed-leader.sh",
            &format!(
                "trap '' TERM; sleep 5 & child=$!; echo $child > '{}'; exit 0\n",
                pid_file.display()
            ),
        );
        let configured = Limits {
            quiesce_after_leader: Some(Duration::from_millis(50)),
            term_grace: Duration::from_millis(50),
            kill_settle: Duration::from_millis(500),
            ..limits(Duration::from_secs(2))
        };
        MISS_GROUP_SIGKILL.with(|miss| miss.set(1));
        let started = Instant::now();
        let result = run(&mut command(&script), &configured, &AtomicBool::new(false));
        let elapsed = started.elapsed();
        MISS_GROUP_SIGKILL.with(|miss| miss.set(0));
        assert!(matches!(&result.end, End::LeaderExited), "{:?}", result.end);
        assert!(result.leader_exited_first);
        assert_eq!(result.group, GroupState::Terminated);
        assert!(
            elapsed < Duration::from_secs(2),
            "kept retrying past the settle deadline: {elapsed:?}"
        );
        let pid: u32 = fs::read_to_string(pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(proc_state_gone_or_zombie(pid).unwrap());
    }

    #[test]
    fn escaped_descendant_holding_the_pipe_is_bounded_by_reader_grace() {
        let mut probe = Command::new("setsid");
        probe.arg("true");
        if !run(
            &mut probe,
            &Limits::silent(Duration::from_secs(1)),
            &AtomicBool::new(false),
        )
        .success()
        {
            return;
        }
        let dir = Scripts::new();
        let script = dir.write("escape.sh", "setsid sleep 30 & exit 0\n");
        let configured = Limits {
            stdout: Stream::Tail { cap: 128 },
            stderr: Stream::Null,
            quiesce_after_leader: Some(Duration::from_millis(100)),
            reader_grace: Duration::from_millis(150),
            ..Limits::silent(Duration::from_secs(2))
        };
        let started = Instant::now();
        let result = run(&mut command(&script), &configured, &AtomicBool::new(false));
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(!result.stdout.eof);
    }

    #[test]
    fn timed_out_run_does_not_prevent_the_next() {
        let dir = Scripts::new();
        let slow = dir.write("slow.sh", "sleep 30\n");
        let fast = dir.write("fast.sh", "printf done\n");
        let first = run(
            &mut command(&slow),
            &limits(Duration::from_millis(100)),
            &AtomicBool::new(false),
        );
        assert!(matches!(&first.end, End::TimedOut));
        let second = run(
            &mut command(&fast),
            &limits(Duration::from_secs(2)),
            &AtomicBool::new(false),
        );
        assert!(second.success());
        assert_eq!(second.stdout.bytes, b"done");
    }

    #[test]
    fn next_backoff_doubles_caps_and_never_overshoots() {
        let sequence: Vec<_> = (0..7)
            .scan(POLL_INTERVAL, |current, _| {
                let value = *current;
                *current = crate::next_backoff(*current, BACKOFF_CAP);
                Some(value.as_millis())
            })
            .collect();
        assert_eq!(sequence, vec![10, 20, 40, 80, 160, 250, 250]);
        assert_eq!(
            crate::next_backoff(Duration::from_millis(20), Duration::from_millis(7)),
            Duration::from_millis(7)
        );
    }

    #[test]
    fn aggregate_fit_trims_the_larger_tail_first() {
        let mut stdout = Capture {
            bytes: vec![1; 8],
            ..Capture::default()
        };
        let mut stderr = Capture {
            bytes: vec![2; 4],
            ..Capture::default()
        };
        aggregate_fit(
            &mut stdout,
            &mut stderr,
            Stream::Tail { cap: 8 },
            Stream::Tail { cap: 4 },
            Some(8),
        );
        assert_eq!(stdout.bytes.len(), 4);
        assert_eq!(stderr.bytes.len(), 4);
        assert!(stdout.truncated);
        assert!(!stderr.truncated);
    }

    #[test]
    fn aggregate_fit_preserves_head_and_trims_only_tail() {
        let mut stdout = Capture {
            bytes: vec![1; 8],
            ..Capture::default()
        };
        let mut stderr = Capture {
            bytes: vec![2; 4],
            ..Capture::default()
        };
        aggregate_fit(
            &mut stdout,
            &mut stderr,
            Stream::Head { cap: 8 },
            Stream::Tail { cap: 4 },
            Some(8),
        );
        assert_eq!(stdout.bytes, vec![1; 8]);
        assert!(stderr.bytes.is_empty());
        assert!(stderr.truncated);
        assert!(!stdout.truncated);
    }

    #[test]
    fn limits_silent_defaults() {
        let configured = Limits::silent(Duration::from_secs(4));
        assert_eq!(configured.timeout, Duration::from_secs(4));
        assert_eq!(configured.quiesce_after_leader, None);
        assert_eq!(configured.leader_exit, LeaderExit::Quiesce);
        assert_eq!(configured.term_grace, Duration::ZERO);
        assert_eq!(configured.kill_settle, Duration::from_millis(250));
        assert_eq!(configured.reader_grace, Duration::ZERO);
        assert_eq!(configured.stdout, Stream::Null);
        assert_eq!(configured.stderr, Stream::Null);
        assert_eq!(configured.aggregate_tail_cap, None);
    }

    fn detach_limits(timeout: Duration) -> Limits {
        Limits {
            stdout: Stream::Tail { cap: 4096 },
            stderr: Stream::Tail { cap: 4096 },
            leader_exit: LeaderExit::Detach,
            term_grace: Duration::from_millis(50),
            kill_settle: Duration::from_millis(500),
            reader_grace: Duration::from_millis(200),
            ..Limits::silent(timeout)
        }
    }

    #[test]
    fn detach_leaves_background_member_running_and_returns_promptly() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30 & echo \"started $$\""]);
        let started = Instant::now();
        let run = run(
            &mut cmd,
            &detach_limits(Duration::from_secs(10)),
            &AtomicBool::new(false),
        );
        let elapsed = started.elapsed();
        let text = String::from_utf8_lossy(&run.stdout.bytes).into_owned();
        let pgid: libc::pid_t = text
            .trim()
            .strip_prefix("started ")
            .and_then(|pid| pid.parse().ok())
            .unwrap_or_else(|| panic!("no pid in {text:?}"));
        let survivors = crate::group_has_live_members(pgid as u32);
        // SAFETY: killpg only signals the test's own detached process group.
        let killed = unsafe { libc::killpg(pgid, libc::SIGKILL) };
        assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
        assert!(matches!(&run.end, End::LeaderExited), "{:?}", run.end);
        assert!(
            matches!(&run.leader, Leader::Reaped(status) if status.success()),
            "{:?}",
            run.leader
        );
        assert_eq!(run.group, GroupState::Detached);
        assert!(run.leader_exited_first);
        assert!(run.success());
        assert_eq!(run.error(), None);
        assert!(text.contains("started"), "{text:?}");
        assert!(survivors, "the backgrounded sleep must still be running");
        assert_eq!(
            killed, 0,
            "the detached group must still exist to be killed"
        );
    }

    #[test]
    fn detach_with_no_survivors_reports_drained() {
        let run = run(
            &mut Command::new("true"),
            &detach_limits(Duration::from_secs(10)),
            &AtomicBool::new(false),
        );
        assert!(matches!(&run.end, End::LeaderExited), "{:?}", run.end);
        assert_eq!(run.group, GroupState::Drained);
        assert!(run.success());
        assert!(run.stdout.eof);
    }

    #[test]
    fn detach_survivor_keeps_writing_after_reader_grace() {
        let scripts = Scripts::new();
        let marker = scripts.path().join("alive");
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "(sleep 1; echo late; echo late >&2; : > \"$1\") & echo started",
            "sh",
        ])
        .arg(&marker);
        let run = run(
            &mut cmd,
            &detach_limits(Duration::from_secs(10)),
            &AtomicBool::new(false),
        );
        assert_eq!(run.group, GroupState::Detached);
        let deadline = Instant::now() + Duration::from_secs(20);
        while !marker.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            marker.exists(),
            "the survivor died writing to an abandoned pipe"
        );
    }

    #[test]
    fn detach_still_terminates_on_timeout() {
        let scripts = Scripts::new();
        let script = scripts.write("detach-timeout.sh", "sleep 30\n");
        let started = Instant::now();
        let run = run(
            &mut command(&script),
            &detach_limits(Duration::from_millis(200)),
            &AtomicBool::new(false),
        );
        assert!(matches!(&run.end, End::TimedOut), "{:?}", run.end);
        assert_eq!(run.group, GroupState::Terminated);
        assert!(matches!(run.leader, Leader::Reaped(_)), "{:?}", run.leader);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn detach_still_terminates_on_cancel() {
        let scripts = Scripts::new();
        let script = scripts.write("detach-cancel.sh", "sleep 30 & wait\n");
        let cancel = Arc::new(AtomicBool::new(false));
        let child_cancel = Arc::clone(&cancel);
        let started = Instant::now();
        let runner = thread::spawn(move || {
            run(
                &mut command(&script),
                &detach_limits(Duration::from_secs(10)),
                &child_cancel,
            )
        });
        thread::sleep(Duration::from_millis(100));
        cancel.store(true, Ordering::Release);
        let run = runner.join().unwrap();
        assert!(matches!(&run.end, End::Cancelled), "{:?}", run.end);
        assert_eq!(run.group, GroupState::Terminated);
        assert!(!run.leader_exited_first);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn consume_stream_hands_every_byte_in_order_and_retains_none() {
        let scripts = Scripts::new();
        let script = scripts.write("consume.sh", "yes x | head -c 3000000; printf 'tail\\n'\n");
        let limits = Limits {
            stdout: Stream::Consume,
            stderr: Stream::Null,
            ..Limits::silent(Duration::from_secs(20))
        };
        let (mut total, mut last, mut first_mismatch) = (0_u64, Vec::new(), None);
        let run = run_consuming(
            &mut command(&script),
            &limits,
            &AtomicBool::new(false),
            &mut |bytes: &[u8]| {
                for &byte in bytes {
                    let expected = if total < 3_000_000 {
                        Some(if total.is_multiple_of(2) { b'x' } else { b'\n' })
                    } else {
                        b"tail\n".get((total - 3_000_000) as usize).copied()
                    };
                    if expected != Some(byte) && first_mismatch.is_none() {
                        first_mismatch = Some(total);
                    }
                    total += 1;
                    if last.len() == 5 {
                        last.remove(0);
                    }
                    last.push(byte);
                }
            },
        );
        assert!(run.success());
        assert_eq!(first_mismatch, None, "first mismatched byte index");
        assert_eq!(total, 3_000_005);
        assert_eq!(last, b"tail\n");
        assert!(run.stdout.bytes.is_empty());
        assert_eq!(run.stdout.total, 3_000_005);
        assert!(run.stdout.eof);
    }

    #[test]
    fn consume_stream_keeps_the_deadline_and_kills_the_group() {
        let scripts = Scripts::new();
        let script = scripts.write("consume-timeout.sh", "printf x; sleep 30\n");
        let limits = Limits {
            stdout: Stream::Consume,
            stderr: Stream::Null,
            ..Limits::silent(Duration::from_millis(300))
        };
        let mut seen = Vec::new();
        let started = Instant::now();
        let run = run_consuming(
            &mut command(&script),
            &limits,
            &AtomicBool::new(false),
            &mut |bytes: &[u8]| seen.extend_from_slice(bytes),
        );
        assert!(matches!(run.end, End::TimedOut));
        assert_eq!(seen, b"x");
        assert!(matches!(run.leader, Leader::Reaped(_)));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn plain_run_with_consume_stream_drains_without_retention() {
        let scripts = Scripts::new();
        let script = scripts.write("consume-plain.sh", "head -c 100000 /dev/zero\n");
        let limits = Limits {
            stdout: Stream::Consume,
            stderr: Stream::Null,
            ..Limits::silent(Duration::from_secs(10))
        };
        let run = run(&mut command(&script), &limits, &AtomicBool::new(false));
        assert!(run.success());
        assert!(run.stdout.bytes.is_empty());
        assert_eq!(run.stdout.total, 100_000);
    }

    #[test]
    fn consume_streams_hand_both_streams_every_byte_in_order_and_retain_none() {
        let scripts = Scripts::new();
        let script = scripts.write(
            "consume-both.sh",
            "(i=0; while [ \"$i\" -lt 2000 ]; do printf 'e%04d' \"$i\" >&2; i=$((i+1)); done) &\n\
             yes x | head -c 3000000\nwait\nprintf 'tail\\n'\n",
        );
        let limits = Limits {
            stdout: Stream::Consume,
            stderr: Stream::Consume,
            ..Limits::silent(Duration::from_secs(20))
        };
        let (mut total, mut last, mut first_mismatch) = (0_u64, Vec::new(), None);
        let mut err_seen = Vec::new();
        let run = run_consuming_streams(
            &mut command(&script),
            &limits,
            &AtomicBool::new(false),
            &mut |which: Which, bytes: &[u8]| match which {
                Which::Stdout => {
                    for &byte in bytes {
                        let expected = if total < 3_000_000 {
                            Some(if total.is_multiple_of(2) { b'x' } else { b'\n' })
                        } else {
                            b"tail\n".get((total - 3_000_000) as usize).copied()
                        };
                        if expected != Some(byte) && first_mismatch.is_none() {
                            first_mismatch = Some(total);
                        }
                        total += 1;
                        if last.len() == 5 {
                            last.remove(0);
                        }
                        last.push(byte);
                    }
                }
                Which::Stderr => err_seen.extend_from_slice(bytes),
            },
        );
        let expected_err = (0..2000)
            .map(|index| format!("e{index:04}"))
            .collect::<String>()
            .into_bytes();
        assert!(run.success());
        assert_eq!(first_mismatch, None, "first mismatched stdout byte index");
        assert_eq!(total, 3_000_005);
        assert_eq!(last, b"tail\n");
        assert_eq!(err_seen, expected_err);
        assert!(run.stdout.bytes.is_empty());
        assert!(run.stderr.bytes.is_empty());
        assert_eq!(run.stdout.total, 3_000_005);
        assert_eq!(run.stderr.total, 10_000);
        assert!(run.stdout.eof);
        assert!(run.stderr.eof);
    }

    #[test]
    fn consume_streams_deliver_stderr_while_stdout_head_is_retained() {
        let scripts = Scripts::new();
        let script = scripts.write(
            "consume-stderr-only.sh",
            "head -c 5000 /dev/zero\nprintf 'warn' >&2\n",
        );
        let limits = Limits {
            stdout: Stream::Head { cap: 1000 },
            stderr: Stream::Consume,
            ..Limits::silent(Duration::from_secs(10))
        };
        let (mut stdout_calls, mut err_seen) = (0_usize, Vec::new());
        let run = run_consuming_streams(
            &mut command(&script),
            &limits,
            &AtomicBool::new(false),
            &mut |which: Which, bytes: &[u8]| match which {
                Which::Stdout => stdout_calls += 1,
                Which::Stderr => err_seen.extend_from_slice(bytes),
            },
        );
        assert!(run.success());
        assert_eq!(stdout_calls, 0);
        assert_eq!(err_seen, b"warn");
        assert_eq!(run.stdout.bytes, vec![0_u8; 1000]);
        assert!(run.stdout.truncated);
        assert_eq!(run.stdout.total, 5000);
        assert!(run.stderr.bytes.is_empty());
        assert_eq!(run.stderr.total, 4);
    }

    #[test]
    fn run_consuming_hands_only_stdout_even_with_stderr_consume() {
        let scripts = Scripts::new();
        let script = scripts.write("consume-wrapper.sh", "printf out\nprintf err >&2\n");
        let limits = Limits {
            stdout: Stream::Consume,
            stderr: Stream::Consume,
            ..Limits::silent(Duration::from_secs(10))
        };
        let mut seen = Vec::new();
        let run = run_consuming(
            &mut command(&script),
            &limits,
            &AtomicBool::new(false),
            &mut |bytes: &[u8]| seen.extend_from_slice(bytes),
        );
        assert!(run.success());
        assert_eq!(seen, b"out");
        assert!(run.stderr.bytes.is_empty());
        assert_eq!(run.stderr.total, 3);
        assert!(run.stderr.eof);
    }

    #[test]
    fn stderr_consume_keeps_the_deadline_and_kills_the_group() {
        let scripts = Scripts::new();
        let script = scripts.write("consume-stderr-timeout.sh", "printf x >&2; sleep 30\n");
        let limits = Limits {
            stdout: Stream::Null,
            stderr: Stream::Consume,
            ..Limits::silent(Duration::from_millis(300))
        };
        let mut seen = Vec::new();
        let started = Instant::now();
        let run = run_consuming_streams(
            &mut command(&script),
            &limits,
            &AtomicBool::new(false),
            &mut |which: Which, bytes: &[u8]| {
                if which == Which::Stderr {
                    seen.extend_from_slice(bytes);
                }
            },
        );
        assert!(matches!(run.end, End::TimedOut));
        assert_eq!(seen, b"x");
        assert!(matches!(run.leader, Leader::Reaped(_)));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "macOS libproc keeps listing the killed group's reparented member past the settle window; tracked as a post-141 follow-up"
    )]
    fn stderr_consumer_panic_unwinds_after_killing_and_reaping_the_group() {
        let scripts = Scripts::new();
        let pid_file = scripts.path().join("leader.pid");
        let script = scripts.write(
            "consume-stderr-panic.sh",
            &format!(
                "printf '%s' \"$$\" > '{}'\nprintf boom >&2\nsleep 30\n",
                pid_file.display()
            ),
        );
        let limits = Limits {
            stdout: Stream::Null,
            stderr: Stream::Consume,
            ..Limits::silent(Duration::from_secs(20))
        };
        let started = Instant::now();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_consuming_streams(
                &mut command(&script),
                &limits,
                &AtomicBool::new(false),
                &mut |which: Which, _bytes: &[u8]| {
                    if which == Which::Stderr {
                        panic!("consumer rejects stderr");
                    }
                },
            )
        }));
        assert!(outcome.is_err(), "the consumer panic must propagate");
        assert!(started.elapsed() < Duration::from_secs(5));
        let pid: u32 = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(proc_state_gone_or_zombie(pid).unwrap());
        let settle = Instant::now() + Duration::from_secs(2);
        while group_live(pid as libc::pid_t) && Instant::now() < settle {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !group_live(pid as libc::pid_t),
            "the guard must kill the group"
        );
    }

    #[test]
    fn proc_error_classifies_each_run_end() {
        let scripts = Scripts::new();
        let successful = scripts.write("proc-error-success.sh", "exit 0\n");
        let result = run(
            &mut command(&successful),
            &Limits::silent(Duration::from_secs(2)),
            &AtomicBool::new(false),
        );
        assert_eq!(result.error(), None);
        assert_eq!(result.error().is_none(), result.success());

        let nonzero = scripts.write("proc-error-nonzero.sh", "exit 3\n");
        let result = run(
            &mut command(&nonzero),
            &Limits::silent(Duration::from_secs(2)),
            &AtomicBool::new(false),
        );
        assert!(
            matches!(result.error(), Some(crate::ProcError::NonZero(status)) if status.code() == Some(3))
        );
        assert_eq!(result.error().is_none(), result.success());

        let timeout = scripts.write("proc-error-timeout.sh", "sleep 30 & wait\n");
        let result = run(
            &mut command(&timeout),
            &limits(Duration::from_millis(250)),
            &AtomicBool::new(false),
        );
        assert!(matches!(result.error(), Some(crate::ProcError::TimedOut)));
        assert_eq!(result.error().is_none(), result.success());

        let overflow = scripts.write("proc-error-overflow.sh", "yes\n");
        let output_limits = Limits {
            stdout: Stream::HeadOrFail { cap: 1024 },
            ..Limits::silent(Duration::from_secs(2))
        };
        let result = run(
            &mut command(&overflow),
            &output_limits,
            &AtomicBool::new(false),
        );
        assert!(matches!(
            result.error(),
            Some(crate::ProcError::OutputLimit(Which::Stdout))
        ));
        assert_eq!(result.error().is_none(), result.success());

        let mut missing = Command::new("/no/such/thegn-proc-program");
        let result = run(
            &mut missing,
            &Limits::silent(Duration::from_secs(1)),
            &AtomicBool::new(false),
        );
        assert!(matches!(
            result.error(),
            Some(crate::ProcError::Spawn {
                kind: io::ErrorKind::NotFound,
                ..
            })
        ));
        assert_eq!(result.error().is_none(), result.success());
    }

    #[test]
    fn proc_error_reports_cancellation() {
        let scripts = Scripts::new();
        let script = scripts.write("proc-error-cancel.sh", "sleep 30 & wait\n");
        let cancel = Arc::new(AtomicBool::new(false));
        let child_cancel = Arc::clone(&cancel);
        let runner = thread::spawn(move || {
            run(
                &mut command(&script),
                &limits(Duration::from_secs(10)),
                &child_cancel,
            )
        });
        thread::sleep(Duration::from_millis(100));
        cancel.store(true, Ordering::Release);
        let result = runner.join().unwrap();
        assert_eq!(result.error(), Some(crate::ProcError::Cancelled));
        assert_eq!(result.error().is_none(), result.success());
    }

    #[test]
    fn proc_error_display_names_each_class() {
        assert_eq!(crate::ProcError::TimedOut.to_string(), "timed out");
        assert_eq!(crate::ProcError::Cancelled.to_string(), "cancelled");
        assert_eq!(
            crate::ProcError::OutputLimit(Which::Stderr).to_string(),
            "stderr exceeded its byte cap"
        );
        assert_eq!(
            crate::ProcError::Spawn {
                kind: io::ErrorKind::NotFound,
                message: "boom".into(),
            }
            .to_string(),
            "could not run: boom"
        );
        assert_eq!(
            crate::ProcError::Unreaped.to_string(),
            "was not reaped within the kill budget"
        );
        let scripts = Scripts::new();
        let nonzero = scripts.write("proc-error-display.sh", "exit 3\n");
        let result = run(
            &mut command(&nonzero),
            &Limits::silent(Duration::from_secs(2)),
            &AtomicBool::new(false),
        );
        let Some(crate::ProcError::NonZero(status)) = result.error() else {
            panic!("exit 3 must produce a typed nonzero error");
        };
        assert_eq!(
            crate::ProcError::NonZero(status).to_string(),
            format!("exited with {status}")
        );
    }

    #[test]
    fn input_payload_reaches_the_child_and_closes_stdin() {
        let scripts = Scripts::new();
        let script = scripts.write("input-round-trip.sh", "cat\n");
        let input = b"alpha\nbeta\n";
        let (run, feed) = crate::run_with_input(
            &mut command(&script),
            &limits(Duration::from_secs(5)),
            input,
            &AtomicBool::new(false),
        );
        assert!(run.success());
        assert_eq!(run.stdout.bytes, input);
        assert_eq!(
            feed,
            crate::InputFeed {
                written: 11,
                complete: true,
                error: None,
            }
        );
    }

    #[test]
    fn large_input_feeds_without_deadlock_while_output_drains() {
        let scripts = Scripts::new();
        let script = scripts.write("input-large.sh", "cat\n");
        let input = vec![b'x'; 1 << 20];
        let (run, feed) = crate::run_with_input(
            &mut command(&script),
            &limits(Duration::from_secs(10)),
            &input,
            &AtomicBool::new(false),
        );
        assert!(run.success());
        assert!(feed.complete);
        assert_eq!(feed.written, 1 << 20);
        assert_eq!(run.stdout.total, 1 << 20);
    }

    #[test]
    fn child_that_never_reads_stdin_does_not_block_the_run() {
        let scripts = Scripts::new();
        let script = scripts.write("input-unread.sh", "exit 0\n");
        let input = vec![0_u8; 1 << 20];
        let started = Instant::now();
        let (run, feed) = crate::run_with_input(
            &mut command(&script),
            &limits(Duration::from_secs(10)),
            &input,
            &AtomicBool::new(false),
        );
        assert!(matches!(run.end, End::LeaderExited));
        assert!(!feed.complete);
        assert!(feed.written < (1 << 20));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn stdin_holding_child_still_times_out_and_is_killed() {
        let scripts = Scripts::new();
        let script = scripts.write("input-held.sh", "sleep 30\n");
        let input = vec![0_u8; 1 << 20];
        let (run, feed) = crate::run_with_input(
            &mut command(&script),
            &limits(Duration::from_millis(300)),
            &input,
            &AtomicBool::new(false),
        );
        assert!(matches!(run.end, End::TimedOut));
        assert_eq!(run.group, GroupState::Terminated);
        assert!(matches!(run.leader, Leader::Reaped(_)));
        assert!(!feed.complete);
    }

    /// A release sender, and the holder reporting (released before its 30 s
    /// cap, late write).
    type StdinHolder = (mpsc::Sender<()>, thread::JoinHandle<(bool, io::Result<()>)>);

    /// Moves a handed-off stdin into a thread that holds it until released,
    /// then writes once more and reports that write's result.
    fn hold_stdin(stdin: ChildStdin) -> StdinHolder {
        let (release, released) = mpsc::channel();
        let holder = thread::spawn(move || {
            let mut stdin = stdin;
            let on_time = released.recv_timeout(Duration::from_secs(30)).is_ok();
            let write = stdin.write_all(b"late\n");
            (on_time, write)
        });
        (release, holder)
    }

    #[test]
    fn stdin_handoff_writer_reaches_cat_and_the_run_succeeds() {
        let scripts = Scripts::new();
        let script = scripts.write("handoff-cat.sh", "cat\n");
        let mut writer = None;
        let mut handoffs = 0_u32;
        let mut seen = Vec::new();
        let run = crate::run_consuming_streams_with_stdin(
            &mut command(&script),
            &Limits {
                stdout: Stream::Consume,
                ..limits(Duration::from_secs(5))
            },
            &AtomicBool::new(false),
            &mut |mut stdin: ChildStdin| {
                handoffs = handoffs.saturating_add(1);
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
        assert!(run.success(), "{:?}", run.end);
        assert_eq!(handoffs, 1);
        assert_eq!(seen, b"hello\n");
        assert!(run.stdout.bytes.is_empty(), "Consume retains nothing");
        writer
            .expect("on_stdin was called")
            .join()
            .unwrap()
            .unwrap();
    }

    #[test]
    fn stdin_held_open_by_the_caller_still_times_out_killed_and_reaped() {
        let scripts = Scripts::new();
        // cat never sees EOF while the caller holds stdin, so only the deadline
        // can end it.
        let script = scripts.write("handoff-held.sh", "cat\n");
        let configured = limits(Duration::from_millis(300));
        let bound = configured.timeout
            + configured.term_grace
            + configured.kill_settle * 2
            + configured.reader_grace
            + BACKOFF_CAP;
        let mut held = None;
        let started = Instant::now();
        let run = crate::run_consuming_streams_with_stdin(
            &mut command(&script),
            &configured,
            &AtomicBool::new(false),
            &mut |stdin: ChildStdin| held = Some(hold_stdin(stdin)),
            &mut |_which: Which, _bytes: &[u8]| {},
        );
        let elapsed = started.elapsed();
        assert!(matches!(&run.end, End::TimedOut), "{:?}", run.end);
        assert_eq!(run.error(), Some(crate::ProcError::TimedOut));
        assert_eq!(run.group, GroupState::Terminated);
        assert!(matches!(run.leader, Leader::Reaped(_)));
        assert!(
            elapsed <= bound + Duration::from_secs(3),
            "{elapsed:?} > documented bound {bound:?} + 3s scheduling slack"
        );
        let (release, holder) = held.expect("on_stdin was called");
        release.send(()).unwrap();
        let (on_time, late_write) = holder.join().unwrap();
        assert!(on_time, "the caller still held stdin when the run ended");
        // The group is gone, so the caller's writer sees EPIPE rather than a
        // signal.
        assert_eq!(late_write.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn cancel_while_the_caller_holds_stdin_ends_and_reaps_the_run() {
        let scripts = Scripts::new();
        let script = scripts.write("handoff-cancel.sh", "cat\n");
        let cancel = Arc::new(AtomicBool::new(false));
        let canceller_flag = Arc::clone(&cancel);
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            canceller_flag.store(true, Ordering::Release);
        });
        let mut held = None;
        let started = Instant::now();
        let run = crate::run_consuming_streams_with_stdin(
            &mut command(&script),
            &limits(Duration::from_secs(10)),
            &cancel,
            &mut |stdin: ChildStdin| held = Some(hold_stdin(stdin)),
            &mut |_which: Which, _bytes: &[u8]| {},
        );
        canceller.join().unwrap();
        assert!(matches!(&run.end, End::Cancelled), "{:?}", run.end);
        assert_eq!(run.error(), Some(crate::ProcError::Cancelled));
        assert_eq!(run.group, GroupState::Terminated);
        assert!(matches!(run.leader, Leader::Reaped(_)));
        assert!(started.elapsed() < Duration::from_secs(5));
        let (release, holder) = held.expect("on_stdin was called");
        release.send(()).unwrap();
        let (on_time, _late_write) = holder.join().unwrap();
        assert!(on_time);
    }

    #[test]
    fn child_closing_stdin_early_gives_the_writer_broken_pipe_and_still_succeeds() {
        let scripts = Scripts::new();
        let script = scripts.write("handoff-closed.sh", "exec 0<&-; sleep 0.1\n");
        let mut writer = None;
        let run = crate::run_consuming_streams_with_stdin(
            &mut command(&script),
            &limits(Duration::from_secs(5)),
            &AtomicBool::new(false),
            &mut |mut stdin: ChildStdin| {
                writer = Some(thread::spawn(move || {
                    let chunk = [b'x'; 4096];
                    // Writes succeed into the pipe buffer until the child's
                    // close; a blocked writer is woken with EPIPE once the last
                    // reader is gone.
                    loop {
                        if let Err(error) = stdin.write_all(&chunk) {
                            return error.kind();
                        }
                    }
                }));
            },
            &mut |_which: Which, _bytes: &[u8]| {},
        );
        assert!(run.success(), "{:?}", run.end);
        let kind = writer.expect("on_stdin was called").join().unwrap();
        assert_eq!(kind, io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn stdin_handoff_spawn_failure_skips_the_handoff_and_matches_run() {
        let program = "/no/such/thegn-proc-program";
        let mut called = false;
        let handoff_run = crate::run_consuming_streams_with_stdin(
            &mut Command::new(program),
            &Limits::silent(Duration::from_secs(1)),
            &AtomicBool::new(false),
            &mut |_stdin: ChildStdin| called = true,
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
                kind: io::ErrorKind::NotFound,
                ..
            })
        ));
        assert_eq!(handoff_run.group, GroupState::Unknown);
        assert!(matches!(handoff_run.leader, Leader::NotSpawned));
    }

    #[test]
    fn empty_input_delivers_eof_at_once() {
        let scripts = Scripts::new();
        let script = scripts.write("input-empty.sh", "cat\n");
        let (run, feed) = crate::run_with_input(
            &mut command(&script),
            &limits(Duration::from_secs(5)),
            b"",
            &AtomicBool::new(false),
        );
        assert!(run.success());
        assert!(run.stdout.bytes.is_empty());
        assert_eq!(
            feed,
            crate::InputFeed {
                written: 0,
                complete: true,
                error: None,
            }
        );
    }

    #[test]
    fn plain_run_keeps_stdin_null() {
        // Positive control: this already passes without run_with_input.
        let scripts = Scripts::new();
        let script = scripts.write("input-null.sh", "cat\n");
        let run = run(
            &mut command(&script),
            &limits(Duration::from_secs(5)),
            &AtomicBool::new(false),
        );
        assert!(run.success());
        assert!(run.stdout.bytes.is_empty());
    }

    fn idle_limits(timeout: Duration, idle: Option<Duration>) -> Limits {
        Limits {
            idle_output: idle,
            ..limits(timeout)
        }
    }

    #[test]
    fn idle_output_ends_a_silent_child_long_before_the_timeout() {
        let scripts = Scripts::new();
        let script = scripts.write("idle-silent.sh", "printf x\nsleep 30\n");
        let started = Instant::now();
        let run = run(
            &mut command(&script),
            &idle_limits(Duration::from_secs(20), Some(Duration::from_millis(300))),
            &AtomicBool::new(false),
        );
        assert!(matches!(&run.end, End::TimedOut), "{:?}", run.end);
        assert!(run.idle_expired);
        assert_eq!(run.group, GroupState::Terminated);
        assert!(matches!(run.leader, Leader::Reaped(_)));
        assert_eq!(run.stdout.bytes, b"x");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn idle_output_expires_a_child_with_no_pipes_that_never_writes() {
        let scripts = Scripts::new();
        let script = scripts.write("idle-null.sh", "sleep 30\n");
        let limits = Limits {
            idle_output: Some(Duration::from_millis(300)),
            ..Limits::silent(Duration::from_secs(20))
        };
        let started = Instant::now();
        let run = run(&mut command(&script), &limits, &AtomicBool::new(false));
        assert!(matches!(&run.end, End::TimedOut), "{:?}", run.end);
        assert!(run.idle_expired);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn steady_stdout_resets_the_idle_clock() {
        let scripts = Scripts::new();
        // 20 writes 100 ms apart: about 2 s of output, twice the idle bound.
        let script = scripts.write(
            "idle-steady.sh",
            "i=0\nwhile [ $i -lt 20 ]; do printf x; sleep 0.1; i=$((i+1)); done\n",
        );
        let started = Instant::now();
        let run = run(
            &mut command(&script),
            &idle_limits(Duration::from_secs(20), Some(Duration::from_secs(1))),
            &AtomicBool::new(false),
        );
        assert!(matches!(&run.end, End::LeaderExited), "{:?}", run.end);
        assert!(!run.idle_expired);
        assert!(run.success());
        assert_eq!(run.stdout.total, 20);
        assert!(started.elapsed() > Duration::from_secs(1));
    }

    #[test]
    fn stderr_only_consume_output_resets_the_idle_clock() {
        let scripts = Scripts::new();
        let script = scripts.write(
            "idle-stderr.sh",
            "i=0\nwhile [ $i -lt 20 ]; do printf e >&2; sleep 0.1; i=$((i+1)); done\n",
        );
        let limits = Limits {
            stdout: Stream::Tail { cap: 64 },
            stderr: Stream::Consume,
            idle_output: Some(Duration::from_secs(1)),
            ..Limits::silent(Duration::from_secs(20))
        };
        let mut seen = Vec::new();
        let run = run_consuming_streams(
            &mut command(&script),
            &limits,
            &AtomicBool::new(false),
            &mut |which: Which, bytes: &[u8]| {
                if which == Which::Stderr {
                    seen.extend_from_slice(bytes);
                }
            },
        );
        assert!(matches!(&run.end, End::LeaderExited), "{:?}", run.end);
        assert!(!run.idle_expired);
        assert!(run.success());
        assert_eq!(seen.len(), 20);
        assert_eq!(run.stdout.total, 0);
    }

    #[test]
    fn no_idle_bound_lets_a_quiet_child_finish() {
        let scripts = Scripts::new();
        let script = scripts.write("idle-none.sh", "printf a\nsleep 1\nprintf b\n");
        let run = run(
            &mut command(&script),
            &idle_limits(Duration::from_secs(20), None),
            &AtomicBool::new(false),
        );
        assert!(run.success());
        assert!(!run.idle_expired);
        assert_eq!(run.stdout.bytes, b"ab");
    }

    #[test]
    fn shorter_timeout_wins_over_idle_output() {
        let scripts = Scripts::new();
        let script = scripts.write("idle-timeout.sh", "sleep 30\n");
        let started = Instant::now();
        let run = run(
            &mut command(&script),
            &idle_limits(Duration::from_millis(300), Some(Duration::from_secs(15))),
            &AtomicBool::new(false),
        );
        assert!(matches!(&run.end, End::TimedOut), "{:?}", run.end);
        assert!(!run.idle_expired);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    fn test_pipe() -> (File, File) {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: fds is writable for the two descriptors pipe fills in.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: pipe just returned these two fresh descriptors; each File
        // takes sole ownership of one.
        let (read, write) = unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) };
        for fd in [read.as_raw_fd(), write.as_raw_fd()] {
            // SAFETY: both descriptors are live and F_SETFD takes an integer
            // descriptor flag value.
            assert_eq!(
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
                0
            );
        }
        set_nonblocking(&read).unwrap();
        (read, write)
    }

    fn test_accumulator(which: Which) -> Accumulator {
        Accumulator {
            capture: Capture::default(),
            stream: Stream::Tail { cap: 4096 },
            which,
            consume: false,
        }
    }

    fn test_feed(stdin: Option<File>) -> Feed<'static> {
        Feed {
            stdin,
            input: b"payload",
            pos: 0,
            state: InputFeed::default(),
        }
    }

    /// THE-3319: an error reading stdout used to return before stderr was read
    /// in the same drain call.
    #[test]
    fn drain_reads_stderr_in_the_same_call_after_a_stdout_read_error() {
        let (err_read, mut err_write) = test_pipe();
        err_write.write_all(b"diagnostic").unwrap();
        let mut consume = |_which: Which, _bytes: &[u8]| {};
        let mut pipes = Pipes {
            // read(2) on a directory descriptor fails with EISDIR.
            stdout: Some(File::open("/").unwrap()),
            stderr: Some(err_read),
            out_open: true,
            err_open: true,
            feed: test_feed(None),
            poll_errors: 0,
            consume: &mut consume,
        };
        let mut out = test_accumulator(Which::Stdout);
        let mut err = test_accumulator(Which::Stderr);

        assert!(matches!(drain(&mut pipes, &mut out, &mut err), Ok(None)));

        assert!(!pipes.out_open);
        assert!(out.capture.read_error);
        assert!(pipes.err_open);
        assert_eq!(err.capture.bytes, b"diagnostic");
    }

    /// THE-3319: a failed O_NONBLOCK setup used to be reported as End::TimedOut.
    #[test]
    fn pipe_setup_failure_is_reported_as_supervise_not_timeout() {
        let mut command = Command::new("sleep");
        command.arg("5");
        FAIL_PIPE_SETUP.with(|fail| fail.set(true));
        let started = Instant::now();

        let outcome = run(
            &mut command,
            &limits(Duration::from_secs(10)),
            &AtomicBool::new(false),
        );

        FAIL_PIPE_SETUP.with(|fail| fail.set(false));
        assert!(
            matches!(&outcome.end, End::Supervise(error) if error.raw_os_error() == Some(libc::EBADF)),
            "{:?}",
            outcome.end
        );
        assert_eq!(outcome.group, GroupState::Terminated);
        assert!(matches!(outcome.leader, Leader::Reaped(_)));
        assert!(matches!(
            outcome.error(),
            Some(crate::ProcError::Supervise { .. })
        ));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// THE-3794: the setup-failure path observes the whole group empty (a
    /// background descendant included) before reporting `Terminated`.
    #[test]
    fn pipe_setup_failure_observes_descendants_before_reporting_terminated() {
        let scripts = Scripts::new();
        let script = scripts.write(
            "setup-descendant.sh",
            "sleep 30 &\nprintf '%s\\n' \"$!\" > \"$1\"\nread line\n",
        );
        let pid_file = scripts.path().join("descendant.pid");
        let mut command = command(&script);
        command.arg(&pid_file);
        let mut held_stdin = None;
        FAIL_PIPE_SETUP.with(|fail| fail.set(true));
        let started = Instant::now();

        let outcome = crate::run_consuming_streams_with_stdin(
            &mut command,
            &limits(Duration::from_secs(60)),
            &AtomicBool::new(false),
            &mut |stdin: ChildStdin| {
                // Keep stdin open so the shell stays alive as the leader until
                // the setup failure kills the group.
                held_stdin = Some(stdin);
                let deadline = Instant::now() + Duration::from_secs(5);
                while !fs::read_to_string(&pid_file)
                    .map(|pid| pid.contains('\n'))
                    .unwrap_or(false)
                {
                    assert!(
                        Instant::now() < deadline,
                        "the descendant was not created before the setup failure"
                    );
                    thread::sleep(POLL_INTERVAL);
                }
            },
            &mut |_which: Which, _bytes: &[u8]| {},
        );

        FAIL_PIPE_SETUP.with(|fail| fail.set(false));
        assert!(
            matches!(&outcome.end, End::Supervise(_)),
            "{:?}",
            outcome.end
        );
        assert_eq!(outcome.group, GroupState::Terminated);
        assert!(matches!(outcome.leader, Leader::Reaped(_)));
        assert!(started.elapsed() < Duration::from_secs(10));
        let descendant = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while matches!(proc_state_gone_or_zombie(descendant), Ok(false))
            && Instant::now() < deadline
        {
            thread::sleep(POLL_INTERVAL);
        }
        assert!(proc_state_gone_or_zombie(descendant).unwrap());
        drop(held_stdin);
    }

    /// THE-3794: the group SIGKILL can miss a leader that moved to another
    /// group in the same session (a caller's `pre_exec` can `setpgid`), so the
    /// setup-failure path still has to kill the owned leader directly.
    #[test]
    #[cfg(target_os = "linux")]
    fn pipe_setup_failure_kills_a_leader_that_left_the_original_group() {
        let mut anchor_command = Command::new("sleep");
        anchor_command.arg("30");
        anchor_command.process_group(0);
        let mut anchor = anchor_command.spawn().unwrap();
        let anchor_group = anchor.id() as libc::pid_t;

        let mut command = Command::new("sleep");
        command.arg("5");
        // SAFETY: setpgid runs in the forked child before exec and only moves
        // that child into the test's anchor group.
        unsafe {
            command.pre_exec(move || {
                // SAFETY: setpgid only changes the forked child's own group.
                if libc::setpgid(0, anchor_group) == 0 {
                    Ok(())
                } else {
                    Err(io::Error::last_os_error())
                }
            });
        }
        let limits = Limits {
            kill_settle: Duration::from_millis(200),
            ..limits(Duration::from_secs(10))
        };
        FAIL_PIPE_SETUP.with(|fail| fail.set(true));

        let outcome = run(&mut command, &limits, &AtomicBool::new(false));

        FAIL_PIPE_SETUP.with(|fail| fail.set(false));
        send_group_signal(anchor_group, Signal::SIGKILL);
        if let Err(_error) = anchor.wait() {
            // Reaping the killed anchor is best effort.
        }
        assert!(
            matches!(&outcome.end, End::Supervise(_)),
            "{:?}",
            outcome.end
        );
        assert_eq!(outcome.group, GroupState::Terminated);
        assert!(
            matches!(outcome.leader, Leader::Reaped(_)),
            "{:?}",
            outcome.leader
        );
    }

    /// THE-3794: a group not observed empty within kill_settle after a pipe
    /// setup failure is reported as `Survivors`, not `Terminated`.
    #[test]
    fn pipe_setup_failure_with_unobserved_group_reports_survivors() {
        let mut command = Command::new("sleep");
        command.arg("5");
        let limits = Limits {
            kill_settle: Duration::from_millis(200),
            ..limits(Duration::from_secs(10))
        };
        FAIL_PIPE_SETUP.with(|fail| fail.set(true));
        SETUP_FORCE_GROUP_LIVE.with(|live| live.set(true));
        let started = Instant::now();

        let outcome = run(&mut command, &limits, &AtomicBool::new(false));

        SETUP_FORCE_GROUP_LIVE.with(|live| live.set(false));
        FAIL_PIPE_SETUP.with(|fail| fail.set(false));
        assert!(
            matches!(&outcome.end, End::Supervise(_)),
            "{:?}",
            outcome.end
        );
        assert_eq!(outcome.group, GroupState::Survivors);
        assert!(matches!(outcome.leader, Leader::Reaped(_)));
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_millis(200), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    }

    /// THE-3319: one non-EINTR poll error used to close both pipes and drop
    /// stdin, so a still-running child stopped being drained.
    #[test]
    fn nap_keeps_pipes_open_across_transient_poll_errors() {
        let (out_read, _out_write) = test_pipe();
        let (err_read, _err_write) = test_pipe();
        let (_in_read, in_write) = test_pipe();
        let mut consume = |_which: Which, _bytes: &[u8]| {};
        let mut pipes = Pipes {
            stdout: Some(out_read),
            stderr: Some(err_read),
            out_open: true,
            err_open: true,
            feed: test_feed(Some(in_write)),
            poll_errors: 0,
            consume: &mut consume,
        };

        POLL_FAILURES.with(|failures| failures.set(POLL_ERROR_LIMIT - 1));
        for _ in 1..POLL_ERROR_LIMIT {
            nap(&mut pipes, Duration::from_millis(1)).unwrap();
        }
        assert!(pipes.out_open && pipes.err_open && pipes.feed.pending());
        assert_eq!(pipes.feed.state.error, None);

        // A successful poll resets the streak.
        nap(&mut pipes, Duration::from_millis(1)).unwrap();
        assert_eq!(pipes.poll_errors, 0);

        // EINTR does not reset the streak of failed poll syscalls.
        POLL_FAILURES.with(|failures| failures.set(POLL_ERROR_LIMIT));
        POLL_INTERRUPTS.with(|interrupts| interrupts.set(POLL_ERROR_LIMIT - 1));
        for _ in 0..(POLL_ERROR_LIMIT * 2 - 1) {
            nap(&mut pipes, Duration::from_millis(1)).unwrap();
        }
        POLL_INTERRUPTS.with(|interrupts| interrupts.set(0));
        assert!(!pipes.out_open && !pipes.err_open && !pipes.feed.pending());
        assert_eq!(pipes.poll_errors, POLL_ERROR_LIMIT);

        // Restore open pipes to check the retry limit after a clean reset.
        pipes.out_open = true;
        pipes.err_open = true;
        pipes.feed.stdin = Some(test_pipe().1);
        pipes.feed.pos = 0;
        pipes.feed.state = InputFeed::default();
        pipes.poll_errors = 0;

        // A persistent failure still gives up, bounded by the limit.
        POLL_FAILURES.with(|failures| failures.set(POLL_ERROR_LIMIT));
        for _ in 0..POLL_ERROR_LIMIT {
            nap(&mut pipes, Duration::from_millis(1)).unwrap();
        }
        POLL_FAILURES.with(|failures| failures.set(0));
        assert!(!pipes.out_open && !pipes.err_open && !pipes.feed.pending());
        assert_eq!(pipes.feed.state.error, Some(io::ErrorKind::OutOfMemory));
    }

    #[test]
    fn nap_does_not_mark_complete_input_as_failed() {
        let (out_read, _out_write) = test_pipe();
        let mut consume = |_which: Which, _bytes: &[u8]| {};
        let mut pipes = Pipes {
            stdout: Some(out_read),
            stderr: None,
            out_open: true,
            err_open: false,
            feed: Feed {
                stdin: None,
                input: b"payload",
                pos: 7,
                state: InputFeed {
                    written: 7,
                    complete: true,
                    error: None,
                },
            },
            poll_errors: 0,
            consume: &mut consume,
        };

        POLL_FAILURES.with(|failures| failures.set(POLL_ERROR_LIMIT));
        for _ in 0..POLL_ERROR_LIMIT {
            nap(&mut pipes, Duration::from_millis(1)).unwrap();
        }
        POLL_FAILURES.with(|failures| failures.set(0));
        assert!(pipes.feed.state.complete);
        assert_eq!(pipes.feed.state.error, None);
        assert!(!pipes.out_open);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn spawn_tree_hands_off_requested_live_pipes() {
        use std::io::Read;

        let mut command = Command::new("sh");
        command.args(["-c", "printf ready; read line; printf ':%s' \"$line\""]);
        let mut spawned = spawn_tree(
            &mut command,
            OwnedPipeRequest {
                stdin: true,
                stdout: true,
                stderr: false,
            },
        )
        .unwrap();
        let stdin = spawned.pipes.stdin.take().unwrap();
        let mut stdout = spawned.pipes.stdout.take().unwrap();
        let writer = std::thread::spawn(move || {
            use std::io::Write;
            let mut stdin = stdin;
            stdin.write_all(b"input\n").unwrap();
        });
        let mut output = Vec::new();
        stdout.read_to_end(&mut output).unwrap();
        assert_eq!(output, b"ready:input");
        writer.join().unwrap();
        assert!(leader_exited(spawned.owner.inner.guard.pid).unwrap());
        let result = spawned
            .owner
            .stop(Duration::from_millis(100), Duration::from_secs(1));
        assert_eq!(result.state, TreeStopState::Drained);
        assert!(matches!(result.leader, Leader::Reaped(status) if status.success()));
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn stopping_one_spawn_generation_leaves_another_running() {
        use std::io::Read;

        let mut first_command = Command::new("sh");
        first_command.args(["-c", "sleep 30"]);
        let first = spawn_tree(&mut first_command, OwnedPipeRequest::default()).unwrap();
        let mut second_command = Command::new("sh");
        second_command.args(["-c", "printf ready; read line; printf alive"]);
        let mut second = spawn_tree(
            &mut second_command,
            OwnedPipeRequest {
                stdin: true,
                stdout: true,
                ..OwnedPipeRequest::default()
            },
        )
        .unwrap();

        use std::io::Write;
        let mut ready = [0; 5];
        second
            .pipes
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut ready)
            .unwrap();
        assert_eq!(&ready, b"ready");
        assert!(matches!(
            leader_exited(second.owner.inner.guard.pid),
            Ok(false)
        ));

        let first_result = first.owner.stop(Duration::ZERO, Duration::from_secs(2));
        assert_eq!(first_result.state, TreeStopState::Terminated);
        let mut output = [0; 5];
        second
            .pipes
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"go\n")
            .unwrap();
        second
            .pipes
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut output)
            .unwrap();
        assert_eq!(&output, b"alive");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !leader_exited(second.owner.inner.guard.pid).unwrap() {
            assert!(Instant::now() < deadline, "second leader did not exit");
            std::thread::sleep(POLL_INTERVAL);
        }
        let second_result = second
            .owner
            .stop(Duration::from_millis(100), Duration::from_secs(1));
        assert_eq!(second_result.state, TreeStopState::Drained);
        assert!(matches!(second_result.leader, Leader::Reaped(status) if status.success()));
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn tree_stop_deadline_returns_a_typed_bounded_outcome() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 30"]);
        let spawned = spawn_tree(&mut command, OwnedPipeRequest::default()).unwrap();
        OWNER_FORCE_GROUP_LIVE.with(|forced_live| forced_live.set(true));
        let started = Instant::now();
        let result = spawned
            .owner
            .stop(Duration::from_millis(80), Duration::from_millis(100));
        OWNER_FORCE_GROUP_LIVE.with(|forced_live| forced_live.set(false));
        assert_eq!(result.state, TreeStopState::Unverified);
        assert!(matches!(result.leader, Leader::Reaped(status) if !status.success()));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn tree_stop_reports_unverified_when_observation_is_incomplete() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 30"]);
        let spawned = spawn_tree(&mut command, OwnedPipeRequest::default()).unwrap();
        OWNER_OBSERVATION_INCOMPLETE.with(|incomplete| incomplete.set(true));
        let started = Instant::now();
        let result = spawned
            .owner
            .stop(Duration::from_millis(50), Duration::from_millis(50));
        OWNER_OBSERVATION_INCOMPLETE.with(|incomplete| incomplete.set(false));
        assert_eq!(result.state, TreeStopState::Unverified);
        assert!(matches!(result.leader, Leader::Reaped(_)));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn oversized_owner_budgets_do_not_overflow_deadlines() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 30"]);
        let spawned = spawn_tree(&mut command, OwnedPipeRequest::default()).unwrap();
        let started = Instant::now();
        let result = spawned.owner.stop(Duration::MAX, Duration::MAX);
        assert_eq!(result.state, TreeStopState::Terminated);
        assert!(matches!(result.leader, Leader::Reaped(_)));
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn reaper_start_failure_returns_without_blocking() {
        let mut child = Command::new("sh").args(["-c", "sleep 30"]).spawn().unwrap();
        let started = Instant::now();
        let result = detach_bounded_with(child.id(), |_pid| {
            Err(io::Error::other("forced reaper failure"))
        });
        assert!(
            matches!(result, Leader::ReapFailed(error) if error.to_string() == "forced reaper failure")
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn reap_after_reaps_leader_when_reaper_cannot_start() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 0.2; exit 0"]);
        let mut child = cmd.spawn().unwrap();
        let mut guard = Guard {
            pid: child.id() as libc::pid_t,
            active: true,
            reaped: None,
            generation_bound: false,
        };
        FAIL_REAPER_SPAWN.with(|fail| fail.set(true));
        let started = Instant::now();
        let leader = reap_after(&mut child, &mut guard, Duration::from_millis(10), true);
        FAIL_REAPER_SPAWN.with(|fail| fail.set(false));
        assert!(
            matches!(&leader, Leader::Reaped(status) if status.success()),
            "{leader:?}"
        );
        assert!(started.elapsed() >= Duration::from_millis(100));
        assert!(started.elapsed() < Duration::from_secs(5));
        // SAFETY: the fallback already reaped this child; WNOHANG only checks
        // that a second wait returns ECHILD and cannot block.
        let again = unsafe { libc::waitpid(guard.pid, std::ptr::null_mut(), libc::WNOHANG) };
        assert_eq!(again, -1, "leader was not collected by the fallback");
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
        guard.disarm();
    }

    #[test]
    fn leader_exited_retries_eintr() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exit 0"]);
        let mut child = cmd.spawn().unwrap();
        let pid = child.id() as libc::pid_t;
        LEADER_EXITED_INTERRUPTS.with(|interrupts| interrupts.set(1));
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match leader_exited(pid) {
                Ok(true) => break,
                Ok(false) => {
                    assert!(Instant::now() < deadline, "leader never exited");
                    std::thread::sleep(POLL_INTERVAL);
                }
                Err(error) => panic!("waitid EINTR was not retried: {error}"),
            }
        }
        LEADER_EXITED_INTERRUPTS.with(|interrupts| assert_eq!(interrupts.get(), 0));
        child.wait().unwrap();
    }

    #[test]
    // The raw waitpid below is deliberately the operation under test; Clippy's
    // zombie_processes lint cannot see that `reap_pid` is the actual reaper.
    #[allow(clippy::zombie_processes)]
    fn reap_pid_retries_eintr() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exit 0"]);
        let child = cmd.spawn().unwrap();
        let pid = child.id() as libc::pid_t;
        let deadline = Instant::now() + Duration::from_secs(2);
        while !leader_exited(pid).unwrap() {
            assert!(Instant::now() < deadline, "leader did not exit");
            std::thread::sleep(POLL_INTERVAL);
        }
        WAITPID_INTERRUPTS.with(|interrupts| interrupts.set(1));
        reap_pid(pid);
        WAITPID_INTERRUPTS.with(|interrupts| assert_eq!(interrupts.get(), 0));
        // SAFETY: the child was just reaped by `reap_pid`; WNOHANG only checks
        // that a second wait returns ECHILD and cannot block.
        let again = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
        assert_eq!(again, -1, "child was left unreaped");
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn tree_stop_escalates_against_a_stubborn_descendant() {
        use std::io::Read;
        use std::os::fd::AsRawFd;

        let mut command = Command::new("sh");
        command.args([
            "-c",
            "sh -c 'trap \"\" TERM; echo ready; while :; do sleep 1; done' & wait",
        ]);
        let mut spawned = spawn_tree(
            &mut command,
            OwnedPipeRequest {
                stdout: true,
                ..OwnedPipeRequest::default()
            },
        )
        .unwrap();
        let mut ready = [0; 6];
        spawned
            .pipes
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut ready)
            .unwrap();
        assert_eq!(&ready, b"ready\n");
        let started = Instant::now();
        let result = spawned
            .owner
            .stop(Duration::from_millis(100), Duration::from_secs(2));
        assert_eq!(result.state, TreeStopState::Terminated);
        assert!(matches!(result.leader, Leader::Reaped(_)));
        assert!(started.elapsed() < Duration::from_secs(3));
        let mut stdout = spawned.pipes.stdout.take().unwrap();
        let flags = unsafe { libc::fcntl(stdout.as_raw_fd(), libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(
            unsafe { libc::fcntl(stdout.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0
        );
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut byte = [0; 1];
        loop {
            match stdout.read(&mut byte) {
                Ok(0) => break,
                Ok(_) => panic!("unexpected descendant output"),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "descendant retained its pipe");
                    std::thread::sleep(POLL_INTERVAL);
                }
                Err(error) => panic!("pipe read failed: {error}"),
            }
        }
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn exited_leader_does_not_disown_pipe_holding_descendant() {
        use std::io::Read;
        use std::os::fd::AsRawFd;

        let mut command = Command::new("sh");
        command.args(["-c", "sleep 30 & exit 0"]);
        let mut spawned = spawn_tree(
            &mut command,
            OwnedPipeRequest {
                stdout: true,
                ..OwnedPipeRequest::default()
            },
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !leader_exited(spawned.owner.inner.guard.pid).unwrap() {
            assert!(Instant::now() < deadline, "leader did not exit");
            std::thread::sleep(POLL_INTERVAL);
        }
        let started = Instant::now();
        let result = spawned
            .owner
            .stop(Duration::from_millis(100), Duration::from_secs(2));
        assert_eq!(result.state, TreeStopState::Terminated);
        assert!(matches!(result.leader, Leader::Reaped(status) if status.success()));
        assert!(started.elapsed() < Duration::from_secs(3));
        let mut stdout = spawned.pipes.stdout.take().unwrap();
        let flags = unsafe { libc::fcntl(stdout.as_raw_fd(), libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(
            unsafe { libc::fcntl(stdout.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0
        );
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut byte = [0; 1];
        loop {
            match stdout.read(&mut byte) {
                Ok(0) => break,
                Ok(_) => panic!("unexpected descendant output"),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "pipe did not reach EOF");
                    std::thread::sleep(POLL_INTERVAL);
                }
                Err(error) => panic!("pipe read failed: {error}"),
            }
        }
    }
}
