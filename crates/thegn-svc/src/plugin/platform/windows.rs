//! Standard child pipes use synchronous Windows handles. Keep each blocking
//! operation on its own finite, owned thread; never put it in Tokio's pool.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::io::AsRawHandle;
use std::process::{Command, ExitStatus};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;

use tokio::sync::oneshot;
use tokio::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::IO::CancelSynchronousIo;
use windows_sys::Win32::System::Threading::WaitForSingleObject;

use super::Terminated;

pub(crate) fn platform_exit_was_sigint(_status: &ExitStatus) -> bool {
    false
}

pub(crate) fn platform_is_executable_file(_metadata: &std::fs::Metadata) -> bool {
    true
}

pub(crate) fn platform_snapshot_file_is_executable(
    _metadata: &std::fs::Metadata,
    contents: &[u8],
) -> bool {
    // Spawn lookup treats every regular file as runnable; a snapshot bound for
    // a Linux sprite must not mark every file +x (THE-3330).
    super::content_looks_executable(contents)
}

pub(crate) fn platform_executable_trust(_metadata: &std::fs::Metadata) -> Result<(), String> {
    Ok(())
}

pub(crate) fn platform_executable_identity_metadata(
    _metadata: &std::fs::Metadata,
) -> (Option<u32>, Option<u32>) {
    (None, None)
}

pub(crate) fn platform_voice_model_identity_metadata(
    _metadata: &std::fs::Metadata,
) -> (Option<u64>, Option<u64>, Option<i64>, Option<i64>) {
    (None, None, None, None)
}

#[cfg(test)]
pub(crate) fn platform_set_mode_for_test(_path: &std::path::Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
pub(crate) fn platform_non_utf8_path_for_test(
    _parent: &std::path::Path,
) -> Option<std::path::PathBuf> {
    None
}

pub(crate) fn platform_is_transient_accept_resource_error(raw_os_error: Option<i32>) -> bool {
    matches!(raw_os_error, Some(10024) | Some(10055)) // WSAEMFILE, WSAENOBUFS
}

#[cfg(test)]
pub(crate) fn platform_accept_resource_error_for_test() -> io::Error {
    io::Error::from_raw_os_error(10024) // WSAEMFILE
}

type ReadReply = oneshot::Sender<io::Result<Vec<u8>>>;
type WriteReply = oneshot::Sender<io::Result<usize>>;
enum Operation {
    Attach(File),
    Read(ReadReply),
    #[cfg(test)]
    ReadPaused {
        entered: mpsc::Sender<()>,
        resume: mpsc::Receiver<()>,
        reply: ReadReply,
    },
    Write(Vec<u8>, WriteReply),
}

struct Worker {
    tx: Option<mpsc::Sender<Operation>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    attached: bool,
    /// Pipe identity included in cancellation diagnostics so distinct workers
    /// never collapse into one cached error string.
    label: &'static str,
    /// The last cancellation diagnostic survives a held-process retry, so
    /// every replacement receipt can report it once (THE-3330).
    cancel_error: Option<String>,
    /// Test seam: report this OS error from `CancelSynchronousIo`.
    #[cfg(test)]
    cancel_error_override: Option<(i32, Arc<AtomicUsize>)>,
}

fn thread_finished(thread: &JoinHandle<()>) -> io::Result<bool> {
    // Confirm OS thread termination, including TLS destruction, before join.
    // The thread handle remains owned even after its numeric id can be reused.
    match unsafe { WaitForSingleObject(thread.as_raw_handle().cast(), 0) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(io::Error::last_os_error()),
    }
}

impl Worker {
    fn new(name: &'static str, label: &'static str) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let thread = thegn_core::thread_name::try_spawn_named(name, move || {
            let mut file: Option<File> = None;
            while let Ok(operation) = rx.recv() {
                if worker_stop.load(Ordering::Acquire) {
                    break;
                }
                match operation {
                    Operation::Attach(pipe) => file = Some(pipe),
                    Operation::Read(reply) => {
                        let result = file
                            .as_mut()
                            .ok_or_else(|| io::Error::other("pipe unavailable"))
                            .and_then(|pipe| {
                                let mut bytes = vec![0; 8192];
                                pipe.read(&mut bytes).map(|len| {
                                    bytes.truncate(len);
                                    bytes
                                })
                            });
                        // A cancelled owner still retains and joins this worker.
                        drop(reply.send(result));
                    }
                    #[cfg(test)]
                    Operation::ReadPaused {
                        entered,
                        resume,
                        reply,
                    } => {
                        entered.send(()).expect("fixture barrier receiver");
                        resume.recv().expect("fixture barrier release");
                        let mut bytes = vec![0; 8192];
                        let result =
                            file.as_mut()
                                .expect("fixture pipe")
                                .read(&mut bytes)
                                .map(|len| {
                                    bytes.truncate(len);
                                    bytes
                                });
                        drop(reply.send(result));
                    }
                    Operation::Write(bytes, reply) => {
                        let result = file
                            .as_mut()
                            .ok_or_else(|| io::Error::other("pipe unavailable"))
                            .and_then(|pipe| pipe.write(&bytes));
                        drop(reply.send(result));
                    }
                }
            }
        })?;
        Ok(Self {
            tx: Some(tx),
            stop,
            thread: Some(thread),
            attached: false,
            label,
            cancel_error: None,
            #[cfg(test)]
            cancel_error_override: None,
        })
    }

    fn send(&mut self, operation: Operation) -> io::Result<()> {
        let attach = matches!(&operation, Operation::Attach(_));
        self.tx
            .as_ref()
            .ok_or_else(|| io::Error::other("pipe closing"))?
            .send(operation)
            .map_err(|_| io::Error::other("pipe worker closed"))?;
        // Only a delivered pipe makes this worker an owner of blocking I/O; a
        // failed send leaves it idle so final drop still joins it (THE-3330).
        if attach {
            self.attached = true;
        }
        Ok(())
    }

    fn request_close(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.tx = None; // releases a worker waiting for its next command
    }

    fn cancel_and_join_finished(&mut self) -> io::Result<bool> {
        let Some(thread) = self.thread.as_ref() else {
            return Ok(true);
        };
        if thread_finished(thread)? {
            return self
                .thread
                .take()
                .expect("owned thread")
                .join()
                .map(|()| true)
                .map_err(|_| io::Error::other("pipe worker panicked"));
        }
        #[cfg(test)]
        if let Some((code, calls)) = &self.cancel_error_override {
            calls.fetch_add(1, Ordering::Relaxed);
            return Err(io::Error::from_raw_os_error(*code));
        }
        // SAFETY: JoinHandle owns this exact thread until confirmed completion.
        // It is never returned to a pool or reused for another pipe/session.
        if unsafe { CancelSynchronousIo(thread.as_raw_handle().cast()) } == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_NOT_FOUND as i32) {
                return Err(error);
            }
        }
        // ERROR_NOT_FOUND may mean cancellation raced just BEFORE ReadFile.
        // It never means settled; the closing loop retries on this same handle.
        Ok(false)
    }

    fn record_cancel_error(&mut self, errors: &mut Vec<String>, error: io::Error) {
        let label = self.label;
        let diagnostic = self
            .cancel_error
            .get_or_insert_with(|| format!("pipe cancellation: {label}: {error}"))
            .clone();
        if !errors.contains(&diagnostic) {
            errors.push(diagnostic);
        }
    }
}

pub(crate) struct Prepared {
    input: Worker,
    output: Worker,
    error: Worker,
}
impl Prepared {
    pub fn new() -> io::Result<Self> {
        // All fallible thread admission occurs BEFORE any child is created.
        let input = Worker::new("thegn-plg-in", "stdin")?;
        let output = Worker::new("thegn-plg-out", "stdout")?;
        let error = Worker::new("thegn-plg-err", "stderr")?;
        Ok(Self {
            input,
            output,
            error,
        })
    }

    pub fn spawn(mut self, command: Command) -> io::Result<Process> {
        let mut child = tokio::process::Command::from(command).spawn()?;
        let mut errors = Vec::new();
        let stdin = child
            .stdin
            .take()
            .map(|pipe| pipe.into_owned_handle().map(File::from));
        let stdout = child
            .stdout
            .take()
            .map(|pipe| pipe.into_owned_handle().map(File::from));
        let stderr = child
            .stderr
            .take()
            .map(|pipe| pipe.into_owned_handle().map(File::from));
        for (worker, pipe, name) in [
            (&mut self.input, stdin, "stdin"),
            (&mut self.output, stdout, "stdout"),
            (&mut self.error, stderr, "stderr"),
        ] {
            let result = pipe
                .unwrap_or_else(|| Err(io::Error::other("pipe missing")))
                .and_then(|file| worker.send(Operation::Attach(file)));
            if let Err(error) = result {
                errors.push(format!("{name} setup: {error}"));
            }
        }
        Ok(Process {
            leader: Leader {
                child,
                status: None,
            },
            stdin: Some(Input {
                worker: self.input,
                pending: None,
            }),
            stdout: Some(Output {
                worker: self.output,
                pending: None,
            }),
            stderr: Some(Output {
                worker: self.error,
                pending: None,
            }),
            errors,
        })
    }
}

// Pre-spawn failures only leave idle workers; disconnect their receivers and
// join before returning. Once attached to a pipe, settlement is explicitly
// owned by Process, which retains timed-out workers in the supervisor registry.
impl Drop for Worker {
    fn drop(&mut self) {
        self.request_close();
        if let Some(thread) = self.thread.take() {
            if !self.attached || matches!(thread_finished(&thread), Ok(true)) {
                if thread.join().is_err() {
                    tracing::warn!(target: "thegn::plugin", "pipe worker panicked during final release");
                }
            } else {
                // App exit cannot retain custody beyond process death. This is
                // an explicit unresolved outcome, never a successful join.
                tracing::warn!(target: "thegn::plugin", "unsettled pipe thread released at final owner drop");
            }
        }
    }
}

pub(crate) struct Process {
    pub leader: Leader,
    pub stdin: Option<Input>,
    pub stdout: Option<Output>,
    pub stderr: Option<Output>,
    pub errors: Vec<String>,
}

impl Process {
    pub async fn close_stdin(&mut self, deadline: Instant) -> bool {
        if self.stdin.is_none() {
            return true;
        }
        loop {
            let mut settled = false;
            if let Some(input) = &mut self.stdin {
                input.worker.request_close();
                match input.worker.cancel_and_join_finished() {
                    Ok(true) => settled = true,
                    Ok(false) => {}
                    Err(error) => {
                        // Record once per worker; the loop keeps retrying
                        // silently until the shared deadline.
                        input.worker.record_cancel_error(&mut self.errors, error);
                    }
                }
            }
            if settled {
                self.stdin = None;
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep_until((Instant::now() + Duration::from_millis(5)).min(deadline))
                .await;
        }
    }

    pub async fn settle_pipes(&mut self, deadline: Instant) -> bool {
        if let Some(input) = &mut self.stdin {
            input.worker.request_close();
        }
        if let Some(output) = &mut self.stdout {
            output.worker.request_close();
        }
        if let Some(error) = &mut self.stderr {
            error.worker.request_close();
        }
        loop {
            let mut all_done = true;
            for worker in self
                .stdin
                .iter_mut()
                .map(|p| &mut p.worker)
                .chain(self.stdout.iter_mut().map(|p| &mut p.worker))
                .chain(self.stderr.iter_mut().map(|p| &mut p.worker))
            {
                match worker.cancel_and_join_finished() {
                    Ok(done) => all_done &= done,
                    Err(error) => {
                        // Record once per worker; the loop keeps retrying
                        // silently until the shared deadline.
                        worker.record_cancel_error(&mut self.errors, error);
                        all_done = false;
                    }
                }
            }
            if all_done {
                self.stdin = None;
                self.stdout = None;
                self.stderr = None;
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            // Active shutdown only; no resident idle timer or polling.
            tokio::time::sleep_until((Instant::now() + Duration::from_millis(5)).min(deadline))
                .await;
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if self.leader.reaped_status().is_none() {
            if let Err(error) = self.leader.terminate() {
                tracing::error!(target: "thegn::plugin", %error, "final owner drop could not terminate retained process handle");
            } else {
                tracing::warn!(target: "thegn::plugin", "final owner drop requested termination; reaping remains unconfirmed");
            }
        }
        for worker in self
            .stdin
            .iter_mut()
            .map(|pipe| &mut pipe.worker)
            .chain(self.stdout.iter_mut().map(|pipe| &mut pipe.worker))
            .chain(self.stderr.iter_mut().map(|pipe| &mut pipe.worker))
        {
            worker.request_close();
            if let Err(error) = worker.cancel_and_join_finished() {
                tracing::error!(target: "thegn::plugin", %error, "final exact-thread cancellation failed");
            }
        }
        // No blocking joins or claim that a cancellation request settled I/O.
        // Held threads cannot remain in this process after application exit.
    }
}

pub(crate) struct Input {
    worker: Worker,
    pending: Option<oneshot::Receiver<io::Result<usize>>>,
}
impl Input {
    pub async fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.pending.is_none() {
            let (tx, rx) = oneshot::channel();
            self.worker.send(Operation::Write(
                bytes[..bytes.len().min(8192)].to_vec(),
                tx,
            ))?;
            self.pending = Some(rx);
        }
        let result = self.pending.as_mut().expect("pending write").await;
        self.pending = None;
        result.map_err(|_| io::Error::other("pipe worker closed"))?
    }
}

pub(crate) struct Output {
    worker: Worker,
    pending: Option<oneshot::Receiver<io::Result<Vec<u8>>>>,
}
impl Output {
    pub async fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if bytes.len() < 8192 {
            return Err(io::Error::other("read buffer must hold one pipe chunk"));
        }
        if self.pending.is_none() {
            let (tx, rx) = oneshot::channel();
            self.worker.send(Operation::Read(tx))?;
            self.pending = Some(rx);
        }
        let result = self.pending.as_mut().expect("pending read").await;
        self.pending = None;
        let chunk = result.map_err(|_| io::Error::other("pipe worker closed"))??;
        bytes[..chunk.len()].copy_from_slice(&chunk);
        Ok(chunk.len())
    }
}

pub(crate) struct Leader {
    child: tokio::process::Child,
    status: Option<ExitStatus>,
}
impl Leader {
    pub fn reaped_status(&self) -> Option<ExitStatus> {
        self.status
    }
    pub async fn wait_ready(&mut self) -> io::Result<()> {
        if self.status.is_none() {
            self.status = Some(self.child.wait().await?);
        }
        Ok(())
    }
    pub fn terminate(&mut self) -> io::Result<Terminated> {
        // Windows process handles retain identity after exit; no PID lookup.
        if self.status.is_none() {
            self.child.start_kill()?;
        }
        Ok(Terminated::default())
    }
    pub fn reap(&mut self) -> io::Result<ExitStatus> {
        self.status
            .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "leader still running"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    #[test]
    fn resident_windows_failed_attach_send_leaves_worker_idle() {
        let mut worker = Worker::new("thegn-plg-test", "test").unwrap();
        worker.stop.store(true, Ordering::Release);
        let (reply, _receiver) = oneshot::channel();
        worker.send(Operation::Read(reply)).unwrap();
        worker.thread.take().unwrap().join().unwrap();
        let pipe = File::open("NUL").unwrap();
        assert!(worker.send(Operation::Attach(pipe)).is_err());
        assert!(
            !worker.attached,
            "a pipe that never reached the worker marked it attached"
        );
    }

    #[test]
    fn resident_windows_settle_records_a_repeated_cancellation_error_once() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let entered_runtime = runtime.enter();
        let mut command = Command::new("cmd");
        command
            .args(["/C", "set /p fixture="])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut process = Prepared::new().unwrap().spawn(command).unwrap();
        drop(entered_runtime);
        // Park the stdout worker in a blocking read so it cannot finish, then
        // make every cancellation attempt fail with ERROR_ACCESS_DENIED.
        // The barrier proves the worker dequeued the read before the close
        // latch is set, so it cannot exit early and count as settled.
        let (entered_tx, entered_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let (reply, _result) = oneshot::channel();
        let worker = &mut process.stdout.as_mut().unwrap().worker;
        worker
            .send(Operation::ReadPaused {
                entered: entered_tx,
                resume: resume_rx,
                reply,
            })
            .unwrap();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let cancellation_calls = Arc::new(AtomicUsize::new(0));
        worker.cancel_error_override = Some((5, cancellation_calls.clone()));
        let first = runtime.block_on(crate::plugin::session::cleanup_for_test(&mut process));
        assert!(!first.pipes_settled);
        assert!(
            cancellation_calls.load(Ordering::Relaxed) > 1,
            "cancellation override was not retried"
        );
        let second = runtime.block_on(crate::plugin::session::cleanup_for_test(&mut process));
        assert!(!second.pipes_settled);
        for outcome in [&first, &second] {
            let repeats = outcome
                .errors
                .iter()
                .filter(|error| error.starts_with("pipe cancellation:"))
                .count();
            assert_eq!(repeats, 1, "errors: {:?}", outcome.errors);
        }
        assert!(
            first
                .errors
                .iter()
                .any(|error| error.starts_with("pipe cancellation:"))
                && second
                    .errors
                    .iter()
                    .any(|error| error.starts_with("pipe cancellation:")),
            "cancellation diagnostic was not carried into the retry receipt"
        );
        resume_tx.send(()).unwrap();
        process
            .stdout
            .as_mut()
            .unwrap()
            .worker
            .cancel_error_override = None;
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(2), process.leader.wait_ready())
                .await
                .unwrap()
                .unwrap();
            assert!(
                process
                    .settle_pipes(Instant::now() + Duration::from_secs(2))
                    .await
            );
        });
    }

    #[test]
    fn resident_windows_close_stdin_records_a_cancellation_error_once() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let entered_runtime = runtime.enter();
        let mut command = Command::new("cmd");
        command
            .args(["/C", "set /p fixture="])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut process = Prepared::new().unwrap().spawn(command).unwrap();
        drop(entered_runtime);
        // Park the stdin worker so it cannot exit before the close latch is
        // set, then make every cancellation attempt fail with
        // ERROR_ACCESS_DENIED.
        let (entered_tx, entered_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let (reply, _result) = oneshot::channel();
        let cancellation_calls = Arc::new(AtomicUsize::new(0));
        {
            let worker = &mut process.stdin.as_mut().unwrap().worker;
            worker
                .send(Operation::ReadPaused {
                    entered: entered_tx,
                    resume: resume_rx,
                    reply,
                })
                .unwrap();
            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            worker.cancel_error_override = Some((5, cancellation_calls.clone()));
        }
        let settled = runtime.block_on(async {
            tokio::time::pause();
            let settled = process
                .close_stdin(Instant::now() + Duration::from_millis(50))
                .await;
            tokio::time::resume();
            settled
        });
        assert!(!settled);
        assert!(
            cancellation_calls.load(Ordering::Relaxed) > 1,
            "close_stdin returned before retrying cancellation"
        );
        let repeats = process
            .errors
            .iter()
            .filter(|error| error.starts_with("pipe cancellation:"))
            .count();
        assert_eq!(repeats, 1, "errors: {:?}", process.errors);
        resume_tx.send(()).unwrap();
        process.stdin.as_mut().unwrap().worker.cancel_error_override = None;
        process.leader.terminate().unwrap();
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(2), process.leader.wait_ready())
                .await
                .unwrap()
                .unwrap();
            process.leader.reap().unwrap();
            assert!(
                process
                    .settle_pipes(Instant::now() + Duration::from_secs(2))
                    .await
            );
        });
        let repeats = process
            .errors
            .iter()
            .filter(|error| error.starts_with("pipe cancellation:"))
            .count();
        assert_eq!(repeats, 1, "errors: {:?}", process.errors);
    }

    #[test]
    fn resident_windows_cancellation_diagnostics_identify_the_failing_pipe() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let entered_runtime = runtime.enter();
        let mut command = Command::new("cmd");
        command
            .args(["/C", "set /p fixture="])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut process = Prepared::new().unwrap().spawn(command).unwrap();
        drop(entered_runtime);
        // Park both workers, then fail cancellation for each with the same
        // OS error so only the pipe identity keeps their diagnostics distinct.
        let (stdin_entered_tx, stdin_entered_rx) = mpsc::channel();
        let (stdin_resume_tx, stdin_resume_rx) = mpsc::channel();
        let (stdin_reply, _stdin_result) = oneshot::channel();
        let stdin_cancellation_calls = Arc::new(AtomicUsize::new(0));
        {
            let worker = &mut process.stdin.as_mut().unwrap().worker;
            worker
                .send(Operation::ReadPaused {
                    entered: stdin_entered_tx,
                    resume: stdin_resume_rx,
                    reply: stdin_reply,
                })
                .unwrap();
            stdin_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap();
            worker.cancel_error_override = Some((5, stdin_cancellation_calls.clone()));
        }
        let (stdout_entered_tx, stdout_entered_rx) = mpsc::channel();
        let (stdout_resume_tx, stdout_resume_rx) = mpsc::channel();
        let (stdout_reply, _stdout_result) = oneshot::channel();
        let stdout_cancellation_calls = Arc::new(AtomicUsize::new(0));
        {
            let worker = &mut process.stdout.as_mut().unwrap().worker;
            worker
                .send(Operation::ReadPaused {
                    entered: stdout_entered_tx,
                    resume: stdout_resume_rx,
                    reply: stdout_reply,
                })
                .unwrap();
            stdout_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap();
            worker.cancel_error_override = Some((5, stdout_cancellation_calls.clone()));
        }
        let (stdin_settled, pipes_settled) = runtime.block_on(async {
            tokio::time::pause();
            let stdin_settled = process
                .close_stdin(Instant::now() + Duration::from_millis(50))
                .await;
            let pipes_settled = process
                .settle_pipes(Instant::now() + Duration::from_millis(50))
                .await;
            tokio::time::resume();
            (stdin_settled, pipes_settled)
        });
        assert!(!stdin_settled);
        assert!(!pipes_settled);
        assert!(stdin_cancellation_calls.load(Ordering::Relaxed) > 1);
        assert!(stdout_cancellation_calls.load(Ordering::Relaxed) > 1);
        for label in ["stdin", "stdout"] {
            let prefix = format!("pipe cancellation: {label}:");
            let count = process
                .errors
                .iter()
                .filter(|error| error.starts_with(&prefix))
                .count();
            assert_eq!(count, 1, "{label} errors: {:?}", process.errors);
        }

        stdin_resume_tx.send(()).unwrap();
        stdout_resume_tx.send(()).unwrap();
        process.stdin.as_mut().unwrap().worker.cancel_error_override = None;
        process
            .stdout
            .as_mut()
            .unwrap()
            .worker
            .cancel_error_override = None;
        process.leader.terminate().unwrap();
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(2), process.leader.wait_ready())
                .await
                .unwrap()
                .unwrap();
            process.leader.reap().unwrap();
            assert!(
                process
                    .settle_pipes(Instant::now() + Duration::from_secs(2))
                    .await
            );
        });
        for label in ["stdin", "stdout"] {
            let prefix = format!("pipe cancellation: {label}:");
            let count = process
                .errors
                .iter()
                .filter(|error| error.starts_with(&prefix))
                .count();
            assert_eq!(
                count, 1,
                "{label} errors after settlement: {:?}",
                process.errors
            );
        }
    }

    #[test]
    fn resident_windows_cancellation_before_syscall_must_be_repeated() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let entered_runtime = runtime.enter();
        let mut command = Command::new("cmd");
        command
            .args(["/C", "set /p fixture="])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut process = Prepared::new().unwrap().spawn(command).unwrap();
        drop(entered_runtime);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let (reply, _result) = oneshot::channel();
        let worker = &mut process.stdout.as_mut().unwrap().worker;
        worker
            .send(Operation::ReadPaused {
                entered: entered_tx,
                resume: resume_rx,
                reply,
            })
            .unwrap();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        worker.request_close();
        // Worker already passed its latch but has not entered ReadFile. This
        // request may return ERROR_NOT_FOUND, and must never count as settled.
        assert!(!worker.cancel_and_join_finished().unwrap());
        resume_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        runtime.block_on(async {
            loop {
                if worker.cancel_and_join_finished().unwrap() {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "second cancellation never settled exact worker"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        // stdin remains owned/open during that proof; child EOF did not rescue
        // the blocked read. Cleanup only this fixture's retained process handle.
        process.leader.terminate().unwrap();
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(2), process.leader.wait_ready())
                .await
                .unwrap()
                .unwrap();
            process.leader.reap().unwrap();
            assert!(
                process
                    .settle_pipes(Instant::now() + Duration::from_secs(2))
                    .await
            );
        });
    }
}
