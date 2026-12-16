//! Non-interactive follow-up transport for an existing Codex Cloud thread.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const STDERR_CAPTURE_LIMIT: usize = 64 * 1024;
const JSONL_RECORD_LIMIT: usize = 64 * 1024;

/// Outcome of one Codex Cloud resume invocation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResumeOutcome {
    /// The CLI emitted a valid `turn.completed` JSONL event and exited successfully.
    Completed,
    /// Codex reported that the Cloud thread is waiting for approval or user input.
    NeedsApprovalOrUserInput,
    /// The Codex process exited due to an observed interrupt signal.
    Interrupted,
    /// The invocation failed, emitted malformed output, or gave no terminal success signal.
    AmbiguousFailure,
}

/// Resume one already-validated Cloud thread and persist its JSONL output for this turn.
///
/// The message is sent on stdin as a separate prompt. The output path must be a new,
/// durable per-turn destination; it is created exclusively and flushed to stable storage
/// before this function returns. `working_directory` must be the trusted Git worktree for
/// the worker. Partial output remains there on every invocation failure.
pub async fn resume(
    thread_uuid: &str,
    message: &str,
    working_directory: &Path,
    output_path: &Path,
) -> Result<ResumeOutcome, String> {
    resume_with(
        std::env::var_os("PATH"),
        working_directory.to_path_buf(),
        thread_uuid,
        message,
        output_path,
    )
    .await
}

async fn resume_with(
    path: Option<std::ffi::OsString>,
    working_directory: PathBuf,
    thread_uuid: &str,
    message: &str,
    output_path: &Path,
) -> Result<ResumeOutcome, String> {
    let executable =
        crate::codex_cloud_probe::resolve_codex_on_path(path.as_deref()).ok_or_else(|| {
            "codex_cloud_spawn_failed: trusted Codex executable not found".to_string()
        })?;
    let thread_uuid = thread_uuid.to_owned();
    let message = message.to_owned();
    let output_path = output_path.to_owned();
    tokio::task::spawn_blocking(move || {
        resume_blocking(
            &executable,
            path.as_deref(),
            &working_directory,
            &thread_uuid,
            &message,
            &output_path,
        )
    })
    .await
    .map_err(|_| "codex_cloud_worker_failed: resume worker stopped".to_string())?
}

fn resume_blocking(
    executable: &Path,
    path: Option<&std::ffi::OsStr>,
    working_directory: &Path,
    thread_uuid: &str,
    message: &str,
    output_path: &Path,
) -> Result<ResumeOutcome, String> {
    let output = thegn_core::fsperm::create_owner_only_exclusive(output_path)
        .map_err(|error| format!("codex_cloud_output_unavailable: {error}"))?;
    let parent = output_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    thegn_core::fsperm::sync_parent_dir(parent)
        .map_err(|error| format!("codex_cloud_output_sync_failed: {error}"))?;

    let mut command = Command::new(executable);
    command
        .args(["exec", "--cloud", "--json", "resume", thread_uuid])
        .current_dir(working_directory)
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

    let stdout_thread = match thegn_core::thread_name::try_spawn_named(
        "thegn-codex-out",
        move || persist_jsonl(stdout, output),
    ) {
        Ok(thread) => thread,
        Err(error) => {
            if let Err(kill_error) = child.kill() {
                tracing::debug!(%kill_error, "unable to kill Codex after stdout reader setup failed");
            }
            if let Err(wait_error) = child.wait() {
                tracing::debug!(%wait_error, "unable to reap Codex after stdout reader setup failed");
            }
            return Err(format!("codex_cloud_output_worker_failed: {error}"));
        }
    };
    let stderr_thread = match thegn_core::thread_name::try_spawn_named(
        "thegn-codex-err",
        move || capture_stderr(stderr),
    ) {
        Ok(thread) => thread,
        Err(error) => {
            if let Err(kill_error) = child.kill() {
                tracing::debug!(%kill_error, "unable to kill Codex after stderr reader setup failed");
            }
            if let Err(wait_error) = child.wait() {
                tracing::debug!(%wait_error, "unable to reap Codex after stderr reader setup failed");
            }
            if let Err(join_error) = stdout_thread.join() {
                tracing::debug!(
                    ?join_error,
                    "Codex stdout reader panicked after stderr setup failed"
                );
            }
            return Err(format!("codex_cloud_stderr_worker_failed: {error}"));
        }
    };

    let input_result = match child.stdin.take() {
        Some(mut stdin) => stdin.write_all(message.as_bytes()),
        None => Err(std::io::Error::other("Codex stdin was not piped")),
    };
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
    if crate::plugin::platform::exit_was_sigint(&status) {
        return Ok(ResumeOutcome::Interrupted);
    }
    let approval_diagnostic =
        format!("Cloud thread {thread_uuid} is waiting for approval or user input.");
    if !status.success() && diagnostic.contains(&approval_diagnostic) {
        return Ok(ResumeOutcome::NeedsApprovalOrUserInput);
    }
    if status.success()
        && input_result.is_ok()
        && !stdout_result.malformed
        && stdout_result.completed
    {
        return Ok(ResumeOutcome::Completed);
    }
    Ok(ResumeOutcome::AmbiguousFailure)
}

struct PersistedOutput {
    completed: bool,
    malformed: bool,
}

fn persist_jsonl(mut source: impl Read, mut destination: File) -> std::io::Result<PersistedOutput> {
    let mut state = PersistedOutput {
        completed: false,
        malformed: false,
    };
    let mut record = Vec::new();
    let mut discarding_record = false;
    let mut buffer = [0; 8192];
    let result = (|| {
        loop {
            let read = source.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            let bytes = &buffer[..read];
            destination.write_all(bytes)?;
            for byte in bytes {
                if *byte == b'\n' {
                    if !discarding_record {
                        parse_record(&record, &mut state);
                    }
                    record.clear();
                    discarding_record = false;
                } else if !discarding_record {
                    if record.len() == JSONL_RECORD_LIMIT {
                        state.malformed = true;
                        record.clear();
                        discarding_record = true;
                    } else {
                        record.push(*byte);
                    }
                }
            }
        }
        if !record.is_empty() && !discarding_record {
            parse_record(&record, &mut state);
        }
        destination.flush()?;
        destination.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        if let Err(error) = destination.flush() {
            tracing::debug!(%error, "failed to flush partial Codex Cloud output");
        }
        if let Err(error) = destination.sync_all() {
            tracing::debug!(%error, "failed to sync partial Codex Cloud output");
        }
    }
    result.map(|()| state)
}

fn parse_record(record: &[u8], state: &mut PersistedOutput) {
    match serde_json::from_slice::<serde_json::Value>(record) {
        Ok(event) if valid_completion(&event) => state.completed = true,
        Ok(_) => {}
        Err(_) => state.malformed = true,
    }
}

fn valid_completion(event: &serde_json::Value) -> bool {
    event.get("type").and_then(serde_json::Value::as_str) == Some("turn.completed")
        && event.get("usage").is_some_and(|usage| {
            [
                "input_tokens",
                "cached_input_tokens",
                "output_tokens",
                "reasoning_output_tokens",
            ]
            .iter()
            .all(|field| {
                usage
                    .get(field)
                    .and_then(serde_json::Value::as_i64)
                    .is_some()
            })
        })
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

#[cfg(test)]
#[path = "../../../test/support/codex_cloud_transport.rs"]
mod tests;
