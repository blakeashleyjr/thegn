//! Bounded process-group supervision and output capture: spawn a command in its
//! own process group, feed its stdin, capture stdout and stderr up to a byte
//! budget, and kill the whole group on timeout or cancellation.
// Every public type implements Debug (Rust API Guidelines C-DEBUG).
#![warn(missing_debug_implementations)]
pub use std::process::ExitStatus;
use std::{
    io::{self, Read},
    process::{ChildStderr, ChildStdin, ChildStdout, Command},
    sync::atomic::AtomicBool,
    thread::JoinHandle,
    time::{Duration, Instant},
};

#[cfg(not(unix))]
mod fallback;
#[cfg(test)]
mod platform_ratchet_tests;
#[cfg(unix)]
mod unix;

/// Selects which standard pipes are transferred to the caller by [`spawn_tree`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OwnedPipeRequest {
    pub stdin: bool,
    pub stdout: bool,
    pub stderr: bool,
}

/// Standard pipes requested when a child tree is spawned.
#[derive(Debug)]
pub struct OwnedPipes {
    pub stdin: Option<ChildStdin>,
    pub stdout: Option<ChildStdout>,
    pub stderr: Option<ChildStderr>,
}

/// Result of stopping an owned process tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeStopState {
    /// Every member of the spawned process container was observed to have exited
    /// before a signal was needed.
    Drained,
    /// Every member of the spawned process container was observed to have exited
    /// after termination was requested.
    Terminated,
    /// The spawned process container could not be verified empty within the supplied phase budgets.
    Unverified,
}

/// Typed result from stopping a process tree. `Unverified` means callers must
/// treat descendants as potentially live.
#[derive(Debug)]
pub struct TreeStopOutcome {
    pub state: TreeStopState,
    pub leader: Leader,
}

/// Owns one successfully contained child generation. Dropping it best-effort
/// kills its process container and reaps its leader, and may block. Call
/// [`TreeOwner::stop`] to observe a typed result from bounded teardown phases.
pub struct TreeOwner {
    #[cfg(unix)]
    inner: unix::TreeOwnerInner,
    #[cfg(windows)]
    inner: fallback::TreeOwnerInner,
    #[cfg(not(any(unix, windows)))]
    _private: (),
}

impl std::fmt::Debug for TreeOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TreeOwner").finish_non_exhaustive()
    }
}

impl TreeOwner {
    #[cfg(all(test, windows))]
    pub(crate) fn test_leader_exited(&mut self) -> io::Result<Option<ExitStatus>> {
        self.inner.leader_exited()
    }

    /// Allow natural exit for at most `term_grace`, then terminate the process
    /// container for at most `kill_settle`. Unix sends SIGTERM during the grace
    /// phase; Windows waits for natural exit during that phase. Leader reaping
    /// gets a separate `kill_settle` bound.
    /// Each supplied phase is capped at 30 seconds. The owner is consumed to
    /// prevent stale-generation signals from later calls. Outcomes describe
    /// members of the spawned process container; descendants that leave it are
    /// outside the guarantee even if they retain a pipe.
    pub fn stop(self, term_grace: Duration, kill_settle: Duration) -> TreeStopOutcome {
        #[cfg(unix)]
        {
            self.inner.stop(term_grace, kill_settle)
        }
        #[cfg(windows)]
        {
            self.inner.stop(term_grace, kill_settle)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _owner = self;
            let _budgets = (term_grace, kill_settle);
            TreeStopOutcome {
                state: TreeStopState::Unverified,
                leader: Leader::NotSpawned,
            }
        }
    }
}

/// A contained child with its requested pipes and generation-bound owner.
#[derive(Debug)]
pub struct OwnedChild {
    pub owner: TreeOwner,
    pub pipes: OwnedPipes,
}

/// A contained child whose stdout and stderr reader threads both started.
#[derive(Debug)]
pub struct StreamingChild {
    pub owner: TreeOwner,
    pub stdout_reader: JoinHandle<()>,
    pub stderr_reader: JoinHandle<()>,
}

/// Exposes at most [`STREAMING_READER_BYTE_LIMIT`] bytes to a reader starter,
/// then drains and discards the rest until EOF.
#[derive(Debug)]
pub struct BoundedOutputReader<R> {
    inner: R,
    remaining: usize,
}

/// Maximum retained output exposed to either streaming reader.
pub const STREAMING_READER_BYTE_LIMIT: usize = 1024 * 1024;

impl<R: Read> Read for BoundedOutputReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            let mut discard = [0_u8; 8192];
            loop {
                match self.inner.read(&mut discard) {
                    Ok(0) => return Ok(0),
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error),
                }
            }
        }
        let limit = buffer.len().min(self.remaining);
        let count = self.inner.read(&mut buffer[..limit])?;
        self.remaining -= count;
        Ok(count)
    }
}

/// Which startup stage failed while creating a streaming child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamingStartStage {
    Spawn,
    Cancelled,
    StdoutReader,
    StderrReader,
}

/// Whether Windows containment setup cleanup confirmed termination and reaping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupCleanupState {
    Complete,
    Incomplete,
}

/// Startup error and the result of cleaning up any process and readers already started.
#[derive(Debug)]
pub struct StreamingStartError {
    pub stage: StreamingStartStage,
    pub startup_error: io::Error,
    /// `None` means no process was successfully spawned. `Unverified` means
    /// process-tree cleanup did not complete within the startup deadline.
    pub cleanup: Option<TreeStopOutcome>,
    pub setup_cleanup: Option<SetupCleanupState>,
    pub stdout_reader_joined: bool,
    pub stderr_reader_joined: bool,
}

impl std::fmt::Display for StreamingStartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "streaming child startup failed at {:?}: {}",
            self.stage, self.startup_error
        )?;
        if let Some(cleanup) = &self.cleanup {
            write!(f, "; process cleanup: {:?}", cleanup.state)?;
        }
        if !self.stdout_reader_joined || !self.stderr_reader_joined {
            write!(f, "; reader cleanup incomplete")?;
        }
        Ok(())
    }
}

impl std::error::Error for StreamingStartError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.startup_error)
    }
}

/// Start a contained child and its two output readers before returning ownership.
/// Reader starters receive readers that expose at most one MiB and then drain
/// and discard output. On any later startup failure, the process
/// tree is stopped and started readers are joined within the remaining
/// `startup_timeout` where possible.
pub fn spawn_streaming_tree<StartOut, StartErr>(
    cmd: &mut Command,
    cancel: &AtomicBool,
    startup_timeout: Duration,
    start_stdout: StartOut,
    start_stderr: StartErr,
) -> Result<StreamingChild, StreamingStartError>
where
    StartOut: FnOnce(BoundedOutputReader<ChildStdout>) -> io::Result<JoinHandle<()>>,
    StartErr: FnOnce(BoundedOutputReader<ChildStderr>) -> io::Result<JoinHandle<()>>,
{
    let deadline = Instant::now() + startup_timeout.min(Duration::from_secs(60));
    if cancel.load(std::sync::atomic::Ordering::Acquire) {
        return Err(streaming_start_error(
            StreamingStartStage::Cancelled,
            io::Error::new(io::ErrorKind::Interrupted, "startup cancelled"),
            None,
            None,
            None,
            deadline,
        ));
    }
    let mut spawned = spawn_streaming_spawn(cmd, deadline).map_err(|failure| {
        let mut start_error = streaming_start_error(
            StreamingStartStage::Spawn,
            failure.startup_error,
            None,
            None,
            None,
            deadline,
        );
        start_error.setup_cleanup = failure.cleanup;
        start_error
    })?;

    if Instant::now() >= deadline {
        return Err(streaming_start_error(
            StreamingStartStage::Spawn,
            io::Error::new(
                io::ErrorKind::TimedOut,
                "streaming startup deadline elapsed",
            ),
            Some(spawned.owner),
            None,
            None,
            deadline,
        ));
    }

    if cancel.load(std::sync::atomic::Ordering::Acquire) {
        return Err(streaming_start_error(
            StreamingStartStage::Cancelled,
            io::Error::new(io::ErrorKind::Interrupted, "startup cancelled"),
            Some(spawned.owner),
            None,
            None,
            deadline,
        ));
    }
    let stdout = match spawned.pipes.stdout.take() {
        Some(stdout) => stdout,
        None => {
            return Err(streaming_start_error(
                StreamingStartStage::StdoutReader,
                io::Error::other("stdout pipe was not created"),
                Some(spawned.owner),
                None,
                None,
                deadline,
            ));
        }
    };
    let stdout_reader = match start_stdout(BoundedOutputReader {
        inner: stdout,
        remaining: STREAMING_READER_BYTE_LIMIT,
    }) {
        Ok(reader) => reader,
        Err(error) => {
            return Err(streaming_start_error(
                StreamingStartStage::StdoutReader,
                error,
                Some(spawned.owner),
                None,
                None,
                deadline,
            ));
        }
    };
    if Instant::now() >= deadline {
        return Err(streaming_start_error(
            StreamingStartStage::StdoutReader,
            io::Error::new(
                io::ErrorKind::TimedOut,
                "streaming startup deadline elapsed",
            ),
            Some(spawned.owner),
            Some(stdout_reader),
            None,
            deadline,
        ));
    }
    if cancel.load(std::sync::atomic::Ordering::Acquire) {
        return Err(streaming_start_error(
            StreamingStartStage::Cancelled,
            io::Error::new(io::ErrorKind::Interrupted, "startup cancelled"),
            Some(spawned.owner),
            Some(stdout_reader),
            None,
            deadline,
        ));
    }
    let stderr = match spawned.pipes.stderr.take() {
        Some(stderr) => stderr,
        None => {
            return Err(streaming_start_error(
                StreamingStartStage::StderrReader,
                io::Error::other("stderr pipe was not created"),
                Some(spawned.owner),
                Some(stdout_reader),
                None,
                deadline,
            ));
        }
    };
    let stderr_reader = match start_stderr(BoundedOutputReader {
        inner: stderr,
        remaining: STREAMING_READER_BYTE_LIMIT,
    }) {
        Ok(reader) => reader,
        Err(error) => {
            return Err(streaming_start_error(
                StreamingStartStage::StderrReader,
                error,
                Some(spawned.owner),
                Some(stdout_reader),
                None,
                deadline,
            ));
        }
    };
    if Instant::now() >= deadline {
        return Err(streaming_start_error(
            StreamingStartStage::StderrReader,
            io::Error::new(
                io::ErrorKind::TimedOut,
                "streaming startup deadline elapsed",
            ),
            Some(spawned.owner),
            Some(stdout_reader),
            Some(stderr_reader),
            deadline,
        ));
    }
    if cancel.load(std::sync::atomic::Ordering::Acquire) {
        return Err(streaming_start_error(
            StreamingStartStage::Cancelled,
            io::Error::new(io::ErrorKind::Interrupted, "startup cancelled"),
            Some(spawned.owner),
            Some(stdout_reader),
            Some(stderr_reader),
            deadline,
        ));
    }
    Ok(StreamingChild {
        owner: spawned.owner,
        stdout_reader,
        stderr_reader,
    })
}

fn streaming_start_error(
    stage: StreamingStartStage,
    startup_error: io::Error,
    owner: Option<TreeOwner>,
    stdout_reader: Option<JoinHandle<()>>,
    stderr_reader: Option<JoinHandle<()>>,
    deadline: Instant,
) -> StreamingStartError {
    let remaining = deadline.saturating_duration_since(Instant::now());
    let kill_settle = streaming_cleanup_kill_settle(remaining);
    let cleanup = owner.map(|owner| owner.stop(Duration::ZERO, kill_settle));
    let stdout_reader_joined = join_reader_until(stdout_reader, deadline);
    let stderr_reader_joined = join_reader_until(stderr_reader, deadline);
    StreamingStartError {
        stage,
        startup_error,
        cleanup,
        setup_cleanup: None,
        stdout_reader_joined,
        stderr_reader_joined,
    }
}

/// Number of independent `kill_settle`-bounded phases in `TreeOwner::stop`
/// when `term_grace` is zero: waiting for the container to empty after the
/// kill, then reaping the leader.
const TREE_STOP_KILL_SETTLE_PHASES: u32 = 2;

/// Per-phase `kill_settle` for startup cleanup. Process-tree cleanup may use
/// at most half of the remaining startup budget in total, summed across every
/// bounded stop phase, so started readers keep the other half to join.
fn streaming_cleanup_kill_settle(remaining: Duration) -> Duration {
    remaining / (2 * TREE_STOP_KILL_SETTLE_PHASES)
}

/// How long a reader whose body has returned may take to be joined, even past
/// the caller's deadline.
const FINISHED_READER_GRACE: Duration = Duration::from_millis(250);

fn join_reader_until(reader: Option<JoinHandle<()>>, deadline: Instant) -> bool {
    join_reader_until_with(reader, deadline, || {})
}

fn join_reader_until_with<F>(
    reader: Option<JoinHandle<()>>,
    deadline: Instant,
    before_receive: F,
) -> bool
where
    F: FnOnce(),
{
    let Some(reader) = reader else {
        return true;
    };
    // `is_finished` turns true before the thread's TLS destructors run, so even
    // a finished reader is joined by the reaper: a destructor that blocks must
    // not hold this caller. It gets a short grace, because a reader that is
    // done counts as joined although the deadline has passed.
    let finished = reader.is_finished();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    if std::thread::Builder::new()
        .name("thegn-reader-reaper".to_owned())
        .spawn(move || {
            // The receiver may have given up waiting; nothing to report then.
            let _sent = done_tx.send(reader.join().is_ok());
        })
        .is_err()
    {
        return false;
    }
    before_receive();
    let mut remaining = deadline.saturating_duration_since(Instant::now());
    if finished {
        remaining = remaining.max(FINISHED_READER_GRACE);
    }
    done_rx.recv_timeout(remaining).unwrap_or(false)
}

#[cfg(test)]
mod join_reader_tests {
    use super::{join_reader_until, join_reader_until_with};
    use std::{
        cell::RefCell,
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    struct BlockingDrop {
        entered: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
    }

    impl Drop for BlockingDrop {
        fn drop(&mut self) {
            if self.entered.send(()).is_err() {
                return;
            }
            // Returns on a message or once the sender is dropped.
            self.release.iter().next();
        }
    }

    thread_local! {
        static BLOCKING_DROP: RefCell<Option<BlockingDrop>> = const { RefCell::new(None) };
    }

    #[test]
    fn cleanup_reports_unjoined_reader_when_a_tls_destructor_blocks() {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let reader = thread::spawn(move || {
            BLOCKING_DROP.with(|slot| {
                *slot.borrow_mut() = Some(BlockingDrop {
                    entered: entered_tx,
                    release: release_rx,
                });
            });
        });
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader thread reached its TLS destructor");
        let (done_tx, done_rx) = mpsc::channel();
        let cleanup = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_millis(100);
            let joined = join_reader_until(Some(reader), deadline);
            if done_tx.send(joined).is_err() {
                return joined;
            }
            joined
        });
        let started = Instant::now();
        let result = done_rx.recv_timeout(Duration::from_secs(2));
        let elapsed = started.elapsed();
        // Always release the TLS destructor before asserting so a blocking join cannot hang the suite.
        drop(release_tx);
        assert!(
            cleanup.join().is_ok(),
            "cleanup thread should return after the destructor is released"
        );
        match result {
            Ok(false) if elapsed < Duration::from_secs(1) => {}
            Ok(joined) => panic!(
                "cleanup should report an unjoined reader within its budget, got {joined} after {elapsed:?}"
            ),
            Err(error) => panic!("cleanup blocked past the destructor release wait: {error}"),
        }
    }

    #[test]
    fn cleanup_starts_the_reaper_while_the_reader_is_still_running() {
        let (reader_started_tx, reader_started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let reader = thread::spawn(move || {
            if reader_started_tx.send(()).is_err() {
                return;
            }
            release_rx.iter().next();
        });
        reader_started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader thread started");
        let (wait_tx, wait_rx) = mpsc::channel();
        let cleanup = thread::spawn(move || {
            join_reader_until_with(
                Some(reader),
                Instant::now() + Duration::from_secs(5),
                move || {
                    wait_tx.send(()).expect("the test outlives the wait hook");
                },
            )
        });
        let wait_started = wait_rx.recv_timeout(Duration::from_secs(1));
        // Always release the reader even if the wait did not start while it was blocked.
        drop(release_tx);
        let joined = cleanup.join().expect("cleanup thread should not panic");
        assert!(
            wait_started.is_ok(),
            "reader completion must wait for the reaper before the reader finishes"
        );
        assert!(joined, "released reader should be reported joined");
    }

    #[test]
    fn cleanup_recomputes_the_deadline_before_waiting_for_the_reaper() {
        let (reader_started_tx, reader_started_rx) = mpsc::channel();
        let (reader_release_tx, reader_release_rx) = mpsc::channel::<()>();
        let reader = thread::spawn(move || {
            if reader_started_tx.send(()).is_err() {
                return;
            }
            reader_release_rx.iter().next();
        });
        reader_started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader thread started");
        let (wait_tx, wait_rx) = mpsc::channel();
        let (wait_release_tx, wait_release_rx) = mpsc::channel::<()>();
        let (cleanup_tx, cleanup_rx) = mpsc::channel();
        let deadline = Instant::now() + Duration::from_millis(200);
        let cleanup = thread::spawn(move || {
            let joined = join_reader_until_with(Some(reader), deadline, move || {
                if wait_tx.send(()).is_err() {
                    return;
                }
                wait_release_rx.iter().next();
            });
            cleanup_tx.send(joined).expect("the test outlives cleanup");
        });
        wait_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("wait hook ran");
        let now = Instant::now();
        if deadline > now {
            thread::sleep(deadline - now + Duration::from_millis(20));
        }
        let released = Instant::now();
        drop(wait_release_tx);
        let result = cleanup_rx.recv_timeout(Duration::from_millis(100));
        let waited = released.elapsed();
        // Always release the reader so a regression waiting on it cannot hang the suite.
        drop(reader_release_tx);
        assert!(
            cleanup.join().is_ok(),
            "cleanup thread should return after the reader is released"
        );
        match result {
            Ok(false) => {}
            Ok(true) => panic!("expired cleanup must report the reader unjoined"),
            Err(error) => panic!(
                "cleanup waited past its absolute deadline after the controlled delay: {error} after {waited:?}"
            ),
        }
    }

    #[test]
    fn join_reader_until_reports_a_finished_reader_past_the_deadline() {
        let handle = thread::Builder::new()
            .name("thegn-finished-rd".to_owned())
            .spawn(|| {})
            .expect("finished reader thread starts");
        while !handle.is_finished() {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(super::join_reader_until(Some(handle), Instant::now()));
    }
}

struct StreamingSpawnFailure {
    startup_error: io::Error,
    cleanup: Option<SetupCleanupState>,
}

#[cfg(windows)]
fn spawn_streaming_spawn(
    cmd: &mut Command,
    deadline: Instant,
) -> Result<OwnedChild, StreamingSpawnFailure> {
    fallback::spawn_streaming_tree(cmd, deadline).map_err(|(startup_error, complete)| {
        StreamingSpawnFailure {
            startup_error,
            cleanup: Some(if complete {
                SetupCleanupState::Complete
            } else {
                SetupCleanupState::Incomplete
            }),
        }
    })
}

#[cfg(not(windows))]
fn spawn_streaming_spawn(
    cmd: &mut Command,
    _deadline: Instant,
) -> Result<OwnedChild, StreamingSpawnFailure> {
    spawn_tree(
        cmd,
        OwnedPipeRequest {
            stdout: true,
            stderr: true,
            ..OwnedPipeRequest::default()
        },
    )
    .map_err(|startup_error| StreamingSpawnFailure {
        startup_error,
        cleanup: None,
    })
}

#[cfg(all(test, unix))]
mod streaming_start_tests {
    use super::{StreamingStartStage, TreeStopState, spawn_streaming_tree};
    use std::{
        io::{self, Read},
        process::Command,
        sync::atomic::AtomicBool,
        thread,
        time::{Duration, Instant},
    };

    fn consume_stdout(
        reader: super::BoundedOutputReader<std::process::ChildStdout>,
    ) -> thread::JoinHandle<()> {
        thread::Builder::new()
            .name("thegn-out-rd".to_owned())
            .spawn(move || {
                let mut reader = reader;
                let mut sink = io::sink();
                assert!(io::copy(&mut reader, &mut sink).is_ok());
            })
            .expect("stdout reader thread starts")
    }

    fn consume_stderr(
        reader: super::BoundedOutputReader<std::process::ChildStderr>,
    ) -> thread::JoinHandle<()> {
        thread::Builder::new()
            .name("thegn-err-rd".to_owned())
            .spawn(move || {
                let mut reader = reader;
                let mut bytes = Vec::new();
                assert!(reader.read_to_end(&mut bytes).is_ok());
            })
            .expect("stderr reader thread starts")
    }

    fn startup_error(
        result: Result<super::StreamingChild, super::StreamingStartError>,
    ) -> super::StreamingStartError {
        match result {
            Err(error) => error,
            Ok(_) => panic!("streaming startup unexpectedly succeeded"),
        }
    }

    fn long_lived_command() -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 30 & wait"]);
        command
    }

    #[test]
    fn streaming_cleanup_stop_budget_leaves_half_for_reader_joins() {
        for remaining in [
            Duration::ZERO,
            Duration::from_nanos(3),
            Duration::from_millis(1),
            Duration::from_millis(999),
            Duration::from_secs(60),
        ] {
            let kill_settle = super::streaming_cleanup_kill_settle(remaining);
            let worst_case_stop = kill_settle * super::TREE_STOP_KILL_SETTLE_PHASES;
            assert!(
                worst_case_stop <= remaining / 2,
                "stop may use {worst_case_stop:?} of {remaining:?}, starving reader joins"
            );
        }
        assert_eq!(
            super::streaming_cleanup_kill_settle(Duration::from_secs(8)),
            Duration::from_secs(2)
        );
    }

    #[test]
    fn streaming_start_reports_spawn_failure_without_readers() {
        let mut command = Command::new("thegn-missing-streaming-test-command");
        let error = startup_error(spawn_streaming_tree(
            &mut command,
            &AtomicBool::new(false),
            Duration::from_secs(1),
            |reader| {
                drop(reader);
                unreachable!()
            },
            |reader| {
                drop(reader);
                unreachable!()
            },
        ));
        assert_eq!(error.stage, StreamingStartStage::Spawn);
        assert!(error.cleanup.is_none());
    }

    #[test]
    fn streaming_start_cleans_up_when_first_reader_fails() {
        let mut command = long_lived_command();
        let error = startup_error(spawn_streaming_tree(
            &mut command,
            &AtomicBool::new(false),
            Duration::from_secs(2),
            |reader| {
                drop(reader);
                Err(io::Error::other("injected stdout reader startup failure"))
            },
            |reader| Ok(consume_stderr(reader)),
        ));
        assert_eq!(error.stage, StreamingStartStage::StdoutReader);
        assert!(
            error
                .startup_error
                .to_string()
                .contains("injected stdout reader startup failure")
        );
        assert_eq!(error.cleanup.unwrap().state, TreeStopState::Terminated);
    }

    #[test]
    fn streaming_start_joins_first_reader_when_second_reader_fails() {
        let mut command = long_lived_command();
        let error = startup_error(spawn_streaming_tree(
            &mut command,
            &AtomicBool::new(false),
            Duration::from_secs(2),
            |reader| Ok(consume_stdout(reader)),
            |reader| {
                drop(reader);
                Err(io::Error::other("injected stderr reader startup failure"))
            },
        ));
        assert_eq!(error.stage, StreamingStartStage::StderrReader);
        assert!(
            error
                .startup_error
                .to_string()
                .contains("injected stderr reader startup failure")
        );
        assert_eq!(error.cleanup.unwrap().state, TreeStopState::Terminated);
        assert!(error.stdout_reader_joined);
    }

    #[test]
    fn streaming_start_cancellation_cleans_up_pipe_holding_descendant() {
        let cancel = AtomicBool::new(false);
        let mut command = long_lived_command();
        let error = startup_error(spawn_streaming_tree(
            &mut command,
            &cancel,
            Duration::from_secs(2),
            |reader| {
                let handle = consume_stdout(reader);
                cancel.store(true, std::sync::atomic::Ordering::Release);
                Ok(handle)
            },
            |reader| Ok(consume_stderr(reader)),
        ));
        assert_eq!(error.stage, StreamingStartStage::Cancelled);
        assert_eq!(error.cleanup.unwrap().state, TreeStopState::Terminated);
        assert!(error.stdout_reader_joined);
        assert!(error.stderr_reader_joined);
    }

    #[test]
    fn join_reader_until_reports_a_finished_reader_past_the_deadline() {
        let handle = thread::Builder::new()
            .name("thegn-finished-rd".to_owned())
            .spawn(|| {})
            .expect("finished reader thread starts");
        while !handle.is_finished() {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(super::join_reader_until(Some(handle), Instant::now()));
    }
}

/// Spawn a child in a verified process container and transfer ownership of
/// the requested standard pipes. Unix uses a fresh process group; Windows
/// uses a Job Object. Other backends return `io::ErrorKind::Unsupported`.
///
/// As with the synchronous runner, call lifecycle operations from a worker
/// thread rather than the host event loop.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn spawn_tree(cmd: &mut Command, pipes: OwnedPipeRequest) -> io::Result<OwnedChild> {
    unix::spawn_tree(cmd, pipes)
}

#[cfg(windows)]
pub fn spawn_tree(cmd: &mut Command, pipes: OwnedPipeRequest) -> io::Result<OwnedChild> {
    fallback::spawn_tree(cmd, pipes)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn spawn_tree(_cmd: &mut Command, _pipes: OwnedPipeRequest) -> io::Result<OwnedChild> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "verified process-tree ownership is unsupported on this platform",
    ))
}

#[cfg(target_os = "linux")]
pub use unix::{GroupLiveness, group_has_live_members};

#[cfg(not(target_os = "linux"))]
/// Return whether the process group has a live member.
///
/// Platforms without the Linux `/proc` liveness probe conservatively report
/// that the group is live.
pub fn group_has_live_members(_pgid: u32) -> bool {
    true
}

#[cfg(not(target_os = "linux"))]
/// Reusable process-group liveness observer.
///
/// Platforms without the Linux `/proc` liveness probe conservatively report
/// that the group is live.
#[derive(Debug, Default)]
pub struct GroupLiveness;

#[cfg(not(target_os = "linux"))]
impl GroupLiveness {
    /// Return whether `pgid` has a live member.
    pub fn group_has_live_members(&mut self, pgid: u32) -> bool {
        group_has_live_members(pgid)
    }
}

/// First drain/supervise poll interval; doubles up to BACKOFF_CAP.
pub const POLL_INTERVAL: Duration = Duration::from_millis(10);
/// Ceiling of the supervise/drain backoff (Linux fallback scans reuse a 50 ms window).
pub const BACKOFF_CAP: Duration = Duration::from_millis(250);
/// Doubles `current`, never above BACKOFF_CAP, never above `remaining`.
pub fn next_backoff(current: Duration, remaining: Duration) -> Duration {
    current.saturating_mul(2).min(BACKOFF_CAP).min(remaining)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    /// `Stdio::null()`; never read.
    Null,
    /// Piped and drained to EOF for the whole run; keep only the first `cap` bytes. Never ends the run.
    Head { cap: usize },
    /// Piped; keep the FIRST bytes. More than `cap` bytes ends the run: End::OutputLimit, group terminated.
    HeadOrFail { cap: usize },
    /// Piped and drained to EOF for the whole run; keep only the newest `cap` bytes. Never ends the run.
    Tail { cap: usize },
    /// Piped and drained to EOF for the whole run; every byte of this stream is handed, in order,
    /// to the consumer passed to [`run_consuming_streams`] (or, for stdout only,
    /// [`run_consuming`]) on the calling thread. Nothing is retained (`Capture::bytes` stays
    /// empty, `total` counts every byte). Never ends the run. Under [`run_consuming`] stderr
    /// drains and drops.
    Consume,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Which {
    Stdout,
    Stderr,
}

/// What happens to the rest of the process group when the leader exits on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LeaderExit {
    /// Wait out `Limits::quiesce_after_leader` (or the timeout) for the other members, then
    /// terminate whoever is left.
    #[default]
    Quiesce,
    /// When the leader exits on its own, the group is not signalled. The leader is reaped,
    /// still-open pipes get `reader_grace`; after it their output is read and discarded until
    /// EOF by a `thegn-proc-sink` thread, so survivors can keep writing, and `group` is
    /// [`GroupState::Detached`] if members remain ([`GroupState::Drained`] if none). Timeout,
    /// cancel and output-limit ends seen while the leader runs still terminate the group (fail
    /// closed). `quiesce_after_leader` is ignored.
    Detach,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    /// Execution deadline measured from spawn. A leader still running at it => End::TimedOut.
    pub timeout: Duration,
    /// After the leader exits (left unreaped): how long other group members may keep running before
    /// the group is terminated. None = until `timeout`; Some(Duration::ZERO) = terminate at once.
    pub quiesce_after_leader: Option<Duration>,
    /// Quiesce (default) or leave the remaining group members running; see [`LeaderExit`].
    pub leader_exit: LeaderExit,
    /// SIGTERM -> SIGKILL grace when terminating. Duration::ZERO = SIGKILL straight away.
    pub term_grace: Duration,
    /// After SIGKILL: bound for the group to empty, and (separately) for the leader to become reapable.
    pub kill_settle: Duration,
    /// After group settlement: how long still-open pipes may run to EOF before they are closed.
    pub reader_grace: Duration,
    pub stdout: Stream,
    pub stderr: Stream,
    /// Cap across both Tail streams (older bytes of the larger tail trimmed first). None = no aggregate cap.
    pub aggregate_tail_cap: Option<usize>,
    /// After this long with no byte read on any piped stream (Head/HeadOrFail/Tail/Consume),
    /// terminate the group as for `timeout` (End::TimedOut with `Run::idle_expired`). The clock
    /// starts at spawn (a child that never writes expires after this span), resets on every chunk
    /// read, and stops once the leader exits (the quiesce/reader-grace phases keep their own
    /// bounds). None = no idle bound.
    pub idle_output: Option<Duration>,
}
impl Limits {
    /// No pipes: timeout = `timeout`, quiesce None, leader_exit Quiesce, term_grace ZERO, kill_settle 250 ms,
    /// reader_grace ZERO, stdout/stderr Null, aggregate None, idle_output None. Callers adjust with
    /// `Limits { field: v, ..Limits::silent(t) }` (never assign fields after construction).
    pub fn silent(timeout: Duration) -> Self {
        Self {
            timeout,
            quiesce_after_leader: None,
            leader_exit: LeaderExit::Quiesce,
            term_grace: Duration::ZERO,
            kill_settle: Duration::from_millis(250),
            reader_grace: Duration::ZERO,
            stdout: Stream::Null,
            stderr: Stream::Null,
            aggregate_tail_cap: None,
            idle_output: None,
        }
    }
}

/// Why supervision stopped.
#[derive(Debug)]
pub enum End {
    /// The leader exited on its own (status in `Run::leader`).
    LeaderExited,
    TimedOut,
    /// The cancel flag was seen (before the leader exited, or during the post-exit quiesce).
    Cancelled,
    OutputLimit(Which),
    /// `Command::spawn` failed; nothing ran. Callers read `.kind()` (e.g. NotFound).
    Spawn(io::Error),
    /// Observing the leader (waitid) failed: the pgid is no longer pinned, so the group was NOT
    /// signalled (`GroupState::Unknown`). A failed pipe setup before supervision began also uses
    /// this variant after attempting to kill the group and reap the leader; cleanup may fail.
    Supervise(io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupState {
    /// Every member exited on its own; no signal was sent.
    Drained,
    /// Terminated (TERM and/or KILL) and observed empty within term_grace / kill_settle.
    Terminated,
    /// Members outlived SIGKILL + kill_settle (uninterruptible sleep, or not observable).
    Survivors,
    /// Not observed and not signalled (End::Spawn, or End::Supervise after a failed waitid).
    Unknown,
    /// The leader exited and other members were deliberately left running; not signalled
    /// ([`LeaderExit::Detach`]).
    Detached,
}

#[derive(Debug)]
pub enum Leader {
    Reaped(ExitStatus),
    ReapFailed(io::Error),
    /// Not reapable within the leader-reap budget after termination. Unix hands
    /// it to the `thegn-proc-reap` thread. Windows releases the process handles;
    /// the OS reclaims the process when it exits.
    Detached,
    NotSpawned,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capture {
    /// Head (Head/HeadOrFail) or tail (Tail) bytes; empty for Null and Consume.
    pub bytes: Vec<u8>,
    /// Every byte read, retained or not.
    pub total: u64,
    /// Some bytes were dropped (Head, Tail trimming, aggregate fit) or the HeadOrFail cap was exceeded.
    pub truncated: bool,
    /// A pipe read returned an error. This is distinct from `eof == false`, which can also mean
    /// reader grace elapsed or a detached descendant still held the pipe.
    pub read_error: bool,
    /// The pipe reached EOF (false: it failed to read, was closed after reader_grace, was held by
    /// a detached descendant, or was Null). Use `read_error` to identify an actual read failure.
    pub eof: bool,
}

fn aggregate_fit(
    stdout: &mut Capture,
    stderr: &mut Capture,
    stdout_stream: Stream,
    stderr_stream: Stream,
    cap: Option<usize>,
) {
    let Some(cap) = cap else { return };
    let stdout_tail = matches!(stdout_stream, Stream::Tail { .. });
    let stderr_tail = matches!(stderr_stream, Stream::Tail { .. });
    while stdout.bytes.len() + stderr.bytes.len() > cap && (stdout_tail || stderr_tail) {
        let trim_stdout = match (
            stdout_tail && !stdout.bytes.is_empty(),
            stderr_tail && !stderr.bytes.is_empty(),
        ) {
            (true, true) => stdout.bytes.len() > stderr.bytes.len(),
            (true, false) => true,
            (false, true) => false,
            (false, false) => break,
        };
        if trim_stdout {
            let excess = (stdout.bytes.len() + stderr.bytes.len() - cap).min(stdout.bytes.len());
            stdout.bytes.drain(..excess);
            stdout.truncated = true;
        } else {
            let excess = (stdout.bytes.len() + stderr.bytes.len() - cap).min(stderr.bytes.len());
            stderr.bytes.drain(..excess);
            stderr.truncated = true;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Containment {
    /// Own process container (Unix process group or Windows Job Object). The supervisor proves
    /// emptiness using platform process state while retaining a safe container identity for
    /// signalling; Linux uses reap-then-probe plus a `/proc` fallback, while macOS excludes
    /// zombie-only members through libproc.
    ProcessGroup,
    /// Direct child only (non-unix platforms without a native process container).
    DirectChildOnly,
}

#[derive(Debug)]
pub struct Run {
    pub end: End,
    pub group: GroupState,
    pub leader: Leader,
    /// True when the leader exited on its own before any signal (also when End::Cancelled /
    /// OutputLimit came during the quiesce window afterwards).
    pub leader_exited_first: bool,
    pub stdout: Capture,
    pub stderr: Capture,
    pub containment: Containment,
    /// True when the run ended because `Limits::idle_output` elapsed; `end` is then End::TimedOut.
    pub idle_expired: bool,
}
impl Run {
    /// End::LeaderExited and Leader::Reaped(s) with s.success().
    pub fn success(&self) -> bool {
        matches!(&self.end, End::LeaderExited)
            && matches!(&self.leader, Leader::Reaped(status) if status.success())
    }
    /// The reaped leader status, if any.
    pub fn exit_status(&self) -> Option<ExitStatus> {
        match &self.leader {
            Leader::Reaped(status) => Some(*status),
            _ => None,
        }
    }

    /// The typed failure, if this run did not succeed.
    ///
    /// Invariant: `error().is_none() == success()`.
    pub fn error(&self) -> Option<ProcError> {
        match (&self.end, &self.leader) {
            (End::Spawn(error), _) => Some(ProcError::Spawn {
                kind: error.kind(),
                message: error.to_string(),
            }),
            (End::Supervise(error), _) => Some(ProcError::Supervise {
                message: error.to_string(),
            }),
            (End::TimedOut, _) => Some(ProcError::TimedOut),
            (End::Cancelled, _) => Some(ProcError::Cancelled),
            (End::OutputLimit(which), _) => Some(ProcError::OutputLimit(*which)),
            (End::LeaderExited, Leader::Reaped(status)) if !status.success() => {
                Some(ProcError::NonZero(*status))
            }
            (End::LeaderExited, Leader::Reaped(_)) if self.stdout.read_error => {
                Some(ProcError::Read {
                    which: Which::Stdout,
                })
            }
            (End::LeaderExited, Leader::Reaped(_)) if self.stderr.read_error => {
                Some(ProcError::Read {
                    which: Which::Stderr,
                })
            }
            (End::LeaderExited, Leader::Reaped(_)) => None,
            (End::LeaderExited, Leader::ReapFailed(error)) => Some(ProcError::Reap {
                message: error.to_string(),
            }),
            (End::LeaderExited, Leader::Detached | Leader::NotSpawned) => Some(ProcError::Unreaped),
        }
    }
}

/// A typed failure from a bounded subprocess run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcError {
    Spawn {
        kind: io::ErrorKind,
        message: String,
    },
    TimedOut,
    Cancelled,
    OutputLimit(Which),
    Read {
        which: Which,
    },
    Supervise {
        message: String,
    },
    NonZero(ExitStatus),
    Reap {
        message: String,
    },
    Unreaped,
}

impl std::fmt::Display for ProcError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn { message, .. } => write!(formatter, "could not run: {message}"),
            Self::TimedOut => formatter.write_str("timed out"),
            Self::Cancelled => formatter.write_str("cancelled"),
            Self::OutputLimit(Which::Stdout) => formatter.write_str("stdout exceeded its byte cap"),
            Self::OutputLimit(Which::Stderr) => formatter.write_str("stderr exceeded its byte cap"),
            Self::Read {
                which: Which::Stdout,
            } => formatter.write_str("could not read stdout to EOF"),
            Self::Read {
                which: Which::Stderr,
            } => formatter.write_str("could not read stderr to EOF"),
            Self::Supervise { message } => {
                write!(formatter, "could not observe the process: {message}")
            }
            Self::NonZero(status) => write!(formatter, "exited with {status}"),
            Self::Reap { message } => write!(formatter, "could not reap: {message}"),
            Self::Unreaped => formatter.write_str("was not reaped within the kill budget"),
        }
    }
}

impl std::error::Error for ProcError {}

/// Spawn `cmd` and run it to a bounded, fully reaped end. Overrides stdin (always null; use
/// [`run_with_input`] for a payload) and stdout/stderr (per `limits`); everything else (args, env,
/// cwd) is the caller's. Unix: own
/// process group (`process_group(0)`). Blocking: call it from a worker thread, never the UI loop.
/// Wall time <= timeout + term_grace + 2 * kill_settle + reader_grace + one BACKOFF_CAP.
pub fn run(cmd: &mut Command, limits: &Limits, cancel: &AtomicBool) -> Run {
    run_consuming(cmd, limits, cancel, &mut |_bytes: &[u8]| {})
}

/// Spawn `cmd` and run it to a bounded, fully reaped end, passing each stdout chunk to `consume`
/// on the calling thread. Overrides stdin (always null; use [`run_with_input`] for a payload) and
/// stdout/stderr (per `limits`); everything else (args, env, cwd) is the caller's. Blocking: call
/// it from a worker thread, never the UI loop. Wall time <= timeout + term_grace + 2 * kill_settle
/// + reader_grace + one BACKOFF_CAP.
pub fn run_consuming(
    cmd: &mut Command,
    limits: &Limits,
    cancel: &AtomicBool,
    consume: &mut dyn FnMut(&[u8]),
) -> Run {
    run_consuming_streams(cmd, limits, cancel, &mut |which: Which, bytes: &[u8]| {
        if which == Which::Stdout {
            consume(bytes);
        }
    })
}

/// A consumer of [`Stream::Consume`] bytes, told which stream each chunk came from.
pub type StreamConsumer<'a> = &'a mut dyn FnMut(Which, &[u8]);

/// Like [`run_consuming`], but every [`Stream::Consume`] stream (stdout, stderr or both) hands
/// its bytes to `consume(which, bytes)` on the calling thread, in order within each stream.
/// Overrides stdin (always null; use [`run_with_input`] for a payload) and stdout/stderr (per
/// `limits`); everything else (args, env, cwd) is the caller's. Blocking: call it from a worker
/// thread, never the UI loop. Wall time <= timeout + term_grace + 2 * kill_settle + reader_grace
/// + one BACKOFF_CAP.
pub fn run_consuming_streams(
    cmd: &mut Command,
    limits: &Limits,
    cancel: &AtomicBool,
    consume: StreamConsumer<'_>,
) -> Run {
    #[cfg(unix)]
    {
        unix::run_consuming_streams(cmd, limits, cancel, consume)
    }
    #[cfg(not(unix))]
    {
        fallback::run_consuming_streams(cmd, limits, cancel, consume)
    }
}

/// Receives a run's live stdin pipe once, right after spawn. See
/// [`run_consuming_streams_with_stdin`].
pub type StdinHandoff<'a> = &'a mut dyn FnMut(ChildStdin);

/// Like [`run_consuming_streams`], but stdin is a pipe handed to the caller instead of null.
///
/// Right after a successful spawn (Unix: with the process group already set up) the runner calls
/// `on_stdin(stdin)` exactly once on the calling thread and keeps no handle of its own. On spawn
/// failure `on_stdin` is never called and the run ends exactly as [`run`] would. The runner then
/// supervises exactly like [`run_consuming_streams`]: same limits, cancel, kill escalation, reap
/// and wall-time bound (timeout + term_grace + 2 * kill_settle + reader_grace + one BACKOFF_CAP).
///
/// The caller owns stdin and its lifetime. `on_stdin` must return promptly (move the pipe into a
/// writer thread, or write a payload small enough for the pipe buffer): output is only drained
/// once it returns. The runner never waits for stdin to close, so holding it open past the run is
/// harmless. A writer must expect `BrokenPipe` (EPIPE) once the child closes stdin or the group is
/// signalled; this relies on SIGPIPE being ignored, which Rust's std main does.
pub fn run_consuming_streams_with_stdin(
    cmd: &mut Command,
    limits: &Limits,
    cancel: &AtomicBool,
    on_stdin: StdinHandoff<'_>,
    consume: StreamConsumer<'_>,
) -> Run {
    #[cfg(unix)]
    {
        unix::run_consuming_streams_with_stdin(cmd, limits, cancel, on_stdin, consume)
    }
    #[cfg(not(unix))]
    {
        fallback::run_consuming_streams_with_stdin(cmd, limits, cancel, on_stdin, consume)
    }
}

/// What a stdin payload passed to [`run_with_input`] achieved.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InputFeed {
    /// Bytes the child's stdin pipe accepted.
    pub written: u64,
    /// Every byte was written and stdin was closed (the child saw EOF).
    pub complete: bool,
    /// Why feeding stopped early (BrokenPipe: the child closed stdin). None when complete, or when
    /// the run ended first.
    pub error: Option<io::ErrorKind>,
}

/// Like [`run`], but stdin is a pipe fed with `input` and closed once it is written (an empty `input`
/// closes it at once). Unix: written non-blocking from the same poll(2) supervision loop (no extra
/// thread); stdin is closed before the group is signalled, so a child that never reads cannot hold
/// the run past `limits`. Relies on SIGPIPE being ignored (Rust's std main does this), so a closed
/// pipe is an EPIPE error, not a signal.
pub fn run_with_input(
    cmd: &mut Command,
    limits: &Limits,
    input: &[u8],
    cancel: &AtomicBool,
) -> (Run, InputFeed) {
    #[cfg(unix)]
    {
        unix::run_with_input(cmd, limits, input, cancel)
    }
    #[cfg(not(unix))]
    {
        fallback::run_with_input(cmd, limits, input, cancel)
    }
}
