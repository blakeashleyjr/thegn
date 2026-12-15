//! Bounded subprocess execution for the SSH runner: every ssh or git call has
//! a wall-clock limit and a cap on the output it can buffer.

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// What a bounded command did.
#[derive(Debug)]
pub(super) struct ExecOut {
    /// The exit code; `None` when it was killed at the limit or by a signal.
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
}

impl ExecOut {
    pub(super) fn ok(&self) -> bool {
        self.code == Some(0) && !self.timed_out
    }

    pub(super) fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    /// One line saying why the command failed, for an error message.
    pub(super) fn failure(&self) -> String {
        if self.timed_out {
            return "timed out".to_owned();
        }
        let stderr = String::from_utf8_lossy(&self.stderr);
        let line = stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("")
            .trim();
        match (self.code, line.is_empty()) {
            (Some(code), true) => format!("exit status {code}"),
            (Some(code), false) => format!("exit status {code}: {line}"),
            (None, _) => "terminated by a signal".to_owned(),
        }
    }
}

/// Read to the end, keeping at most `cap` bytes (the rest is drained so the
/// writer never blocks on a full pipe).
fn read_capped(mut reader: impl Read, cap: usize) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) | Err(_) => return kept,
            Ok(n) => {
                let room = cap.saturating_sub(kept.len());
                kept.extend_from_slice(&chunk[..n.min(room)]);
            }
        }
    }
}

/// How long to wait for the output readers after the child is gone. A
/// ControlMaster that daemonized from this call can keep the pipes open.
const READER_GRACE: Duration = Duration::from_secs(2);

/// Run `cmd` with stdin closed, killing it after `timeout`, and keep at most
/// `cap` bytes of each output stream.
pub(super) fn run_bounded(
    mut cmd: Command,
    timeout: Duration,
    cap: usize,
) -> std::io::Result<ExecOut> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let (out_tx, out_rx) = mpsc::channel();
    let (err_tx, err_rx) = mpsc::channel();
    if let Some(stdout) = child.stdout.take() {
        thegn_core::thread_name::spawn_named("thegn-ssh-out", move || {
            if let Err(error) = out_tx.send(read_capped(stdout, cap)) {
                tracing::debug!(%error, "SSH stdout reader finished after its receiver closed");
            }
        });
    }
    if let Some(stderr) = child.stderr.take() {
        thegn_core::thread_name::spawn_named("thegn-ssh-err", move || {
            if let Err(error) = err_tx.send(read_capped(stderr, cap)) {
                tracing::debug!(%error, "SSH stderr reader finished after its receiver closed");
            }
        });
    }
    let started = Instant::now();
    let mut timed_out = false;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() >= timeout {
            timed_out = true;
            if let Err(error) = child.kill()
                && error.kind() != std::io::ErrorKind::InvalidInput
            {
                return Err(error);
            }
            break child.wait()?;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    Ok(ExecOut {
        code: status.code(),
        stdout: out_rx.recv_timeout(READER_GRACE).unwrap_or_default(),
        stderr: err_rx.recv_timeout(READER_GRACE).unwrap_or_default(),
        timed_out,
    })
}
