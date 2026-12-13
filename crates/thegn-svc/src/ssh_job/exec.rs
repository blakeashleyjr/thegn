//! Bounded subprocess execution for the SSH runner: every transport or Git call
//! has a wall-clock limit, capped output, and process-tree cleanup.

use std::process::Command;
use std::time::Duration;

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

#[derive(Debug)]
pub(super) enum ExecError {
    Spawn(std::io::Error),
    Supervision(std::io::Error),
}

impl std::fmt::Display for ExecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(error) => write!(f, "cannot spawn subprocess: {error}"),
            Self::Supervision(error) => write!(f, "subprocess supervision failed: {error}"),
        }
    }
}

impl std::error::Error for ExecError {}

/// Run `cmd` with stdin closed, killing it after `timeout`, and keep at most
/// `cap` bytes of each output stream.
pub(super) fn run_bounded(
    cmd: Command,
    timeout: Duration,
    cap: usize,
) -> Result<ExecOut, ExecError> {
    run_bounded_input(cmd, None, timeout, cap)
}

pub(super) fn run_bounded_input(
    mut cmd: Command,
    input: Option<Vec<u8>>,
    timeout: Duration,
    cap: usize,
) -> Result<ExecOut, ExecError> {
    use thegn_proc::{End, GroupState, Leader, Limits, Stream};

    let limits = Limits {
        quiesce_after_leader: Some(Duration::from_secs(2)),
        term_grace: Duration::from_millis(100),
        kill_settle: Duration::from_secs(1),
        reader_grace: Duration::from_millis(250),
        stdout: Stream::Head { cap },
        stderr: Stream::Head { cap },
        ..Limits::silent(timeout)
    };
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let run = match input.as_deref() {
        Some(bytes) => thegn_proc::run_with_input(&mut cmd, &limits, bytes, &cancel).0,
        None => thegn_proc::run(&mut cmd, &limits, &cancel),
    };
    match &run.end {
        End::Spawn(error) => {
            return Err(ExecError::Spawn(std::io::Error::new(
                error.kind(),
                error.to_string(),
            )));
        }
        End::Supervise(error) => {
            return Err(ExecError::Supervision(std::io::Error::other(
                error.to_string(),
            )));
        }
        End::TimedOut | End::LeaderExited => {}
        End::Cancelled | End::OutputLimit(_) => {
            return Err(ExecError::Supervision(std::io::Error::other(format!(
                "unexpected subprocess end: {:?}",
                run.end
            ))));
        }
    }
    if run.group == GroupState::Survivors {
        return Err(ExecError::Supervision(std::io::Error::other(
            "subprocess descendants survived termination",
        )));
    }
    let code = match run.leader {
        Leader::Reaped(status) => status.code(),
        Leader::ReapFailed(error) => {
            return Err(ExecError::Supervision(std::io::Error::other(
                error.to_string(),
            )));
        }
        Leader::Detached | Leader::NotSpawned => {
            return Err(ExecError::Supervision(std::io::Error::other(
                "subprocess leader was not reaped",
            )));
        }
    };
    Ok(ExecOut {
        code,
        stdout: run.stdout.bytes,
        stderr: run.stderr.bytes,
        timed_out: matches!(run.end, End::TimedOut),
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn a_transport_descendant_cannot_hold_output_pipes_open() {
        let mut command = Command::new("sh");
        command.args(["-c", "(sleep 30) & exit 0"]);
        let started = Instant::now();
        let output = run_bounded(command, Duration::from_secs(5), 1024).unwrap();
        assert!(output.ok());
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn a_missing_transport_program_is_classified_as_a_spawn_failure() {
        let error = run_bounded(
            Command::new("/path/that/does/not/exist/thegn-ssh"),
            Duration::from_secs(1),
            1024,
        )
        .unwrap_err();
        assert!(matches!(error, ExecError::Spawn(_)));
    }
}
