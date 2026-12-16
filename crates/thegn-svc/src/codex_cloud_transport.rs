//! Non-interactive follow-up transport for an existing Codex Cloud thread.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

const STDERR_CAPTURE_LIMIT: usize = 64 * 1024;

/// Outcome of one Codex Cloud resume invocation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResumeOutcome {
    /// The CLI emitted a valid `turn.completed` JSONL event and exited successfully.
    Completed,
    /// Codex reported that the Cloud thread is waiting for approval or user input.
    NeedsApprovalOrUserInput,
    /// Codex reported an interrupted turn or exited due to an interrupt signal.
    Interrupted,
    /// The invocation failed, emitted malformed output, or gave no terminal success signal.
    AmbiguousFailure,
}

/// Resume one already-validated Cloud thread and persist its JSONL output for this turn.
///
/// The message is sent on stdin as a separate prompt. The output path must be a new,
/// durable per-turn destination; it is created exclusively and flushed to stable storage
/// before this function returns. Partial output remains there on every invocation failure.
pub async fn resume(
    thread_uuid: &str,
    message: &str,
    output_path: &Path,
) -> Result<ResumeOutcome, String> {
    let thread_uuid = thread_uuid.to_owned();
    let message = message.to_owned();
    let output_path = output_path.to_owned();
    tokio::task::spawn_blocking(move || {
        resume_blocking("codex", None, &thread_uuid, &message, &output_path)
    })
    .await
    .map_err(|_| "codex_cloud_worker_failed: resume worker stopped".to_string())?
}

fn resume_blocking(
    executable: &str,
    path: Option<&std::ffi::OsStr>,
    thread_uuid: &str,
    message: &str,
    output_path: &Path,
) -> Result<ResumeOutcome, String> {
    let output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output_path)
        .map_err(|error| format!("codex_cloud_output_unavailable: {error}"))?;

    let mut command = Command::new(executable);
    command
        .args(["exec", "--cloud", "--json", "resume", thread_uuid])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(path) = path {
        command.env("PATH", path);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("codex_cloud_spawn_failed: {error}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "codex_cloud_stdout_unavailable".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "codex_cloud_stderr_unavailable".to_string())?;

    let stdout_thread = std::thread::spawn(move || persist_jsonl(stdout, output));
    let stderr_thread = std::thread::spawn(move || capture_stderr(stderr));

    let input_result = match child.stdin.take() {
        Some(mut stdin) => stdin.write_all(message.as_bytes()),
        None => Err(std::io::Error::other("Codex stdin was not piped")),
    };
    drop(child.stdin.take());
    let status = child
        .wait()
        .map_err(|error| format!("codex_cloud_wait_failed: {error}"))?;

    let stdout_result = stdout_thread
        .join()
        .map_err(|_| "codex_cloud_output_worker_failed".to_string())?
        .map_err(|error| format!("codex_cloud_output_write_failed: {error}"))?;
    let stderr = stderr_thread
        .join()
        .map_err(|_| "codex_cloud_stderr_worker_failed".to_string())?
        .map_err(|error| format!("codex_cloud_stderr_read_failed: {error}"))?;

    let diagnostic = String::from_utf8_lossy(&stderr);
    if diagnostic.contains("is waiting for approval or user input.") {
        return Ok(ResumeOutcome::NeedsApprovalOrUserInput);
    }
    if stdout_result.interrupted || is_interrupted_status(&status) {
        return Ok(ResumeOutcome::Interrupted);
    }
    if status.success() && input_result.is_ok() && !stdout_result.malformed && stdout_result.completed
    {
        return Ok(ResumeOutcome::Completed);
    }
    Ok(ResumeOutcome::AmbiguousFailure)
}

struct PersistedOutput {
    completed: bool,
    interrupted: bool,
    malformed: bool,
}

fn persist_jsonl(mut source: impl Read, mut destination: File) -> std::io::Result<PersistedOutput> {
    let mut reader = BufReader::new(&mut source);
    let mut line = Vec::new();
    let mut state = PersistedOutput {
        completed: false,
        interrupted: false,
        malformed: false,
    };
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        destination.write_all(&line)?;
        let json = serde_json::from_slice::<serde_json::Value>(&line);
        match json {
            Ok(event) => match event.get("type").and_then(serde_json::Value::as_str) {
                Some("turn.completed") => state.completed = true,
                Some("turn.failed") => {
                    let message = event
                        .get("error")
                        .and_then(|error| error.get("message"))
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    state.interrupted |= is_interrupted_message(message);
                }
                _ => {}
            },
            Err(_) => state.malformed = true,
        }
    }
    destination.flush()?;
    destination.sync_all()?;
    Ok(state)
}

fn capture_stderr(mut source: impl Read) -> std::io::Result<Vec<u8>> {
    let mut captured = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let read = source.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        if read >= STDERR_CAPTURE_LIMIT {
            captured.clear();
            captured.extend_from_slice(&buffer[read - STDERR_CAPTURE_LIMIT..read]);
        } else {
            let overflow = captured
                .len()
                .saturating_add(read)
                .saturating_sub(STDERR_CAPTURE_LIMIT);
            if overflow > 0 {
                captured.drain(..overflow);
            }
            captured.extend_from_slice(&buffer[..read]);
        }
    }
    Ok(captured)
}

fn is_interrupted_message(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("interrupted") || message.contains("cancelled") || message.contains("canceled")
}

fn is_interrupted_status(status: &std::process::ExitStatus) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal() == Some(libc::SIGINT) || status.code() == Some(130)
    }
    #[cfg(not(unix))]
    {
        status.code() == Some(130)
    }
}

#[cfg(test)]
#[path = "../../../test/support/codex_cloud_transport.rs"]
mod tests;
