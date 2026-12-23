//! Non-interactive follow-up transport for an existing Codex Cloud thread.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command};
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use thegn_proc::{End, GroupState, Leader, Limits, Stream, Which};

const STDERR_CAPTURE_LIMIT: usize = 64 * 1024;
const JSONL_RECORD_LIMIT: usize = 64 * 1024;
const RESUME_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Outcome of one Codex Cloud resume invocation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResumeOutcome {
    /// The CLI emitted a valid `turn.completed` JSONL event and exited successfully.
    Completed,
    /// Codex reported that the Cloud thread is waiting for approval or user input.
    NeedsApprovalOrUserInput,
    /// The Codex process exited due to an observed interrupt signal.
    Interrupted,
    /// The invocation ran past its deadline; its process group was terminated.
    TimedOut,
    /// The invocation failed, emitted malformed output, or gave no terminal success signal.
    AmbiguousFailure,
}

/// Resume one already-validated Cloud thread and persist its JSONL output for this turn.
///
/// The message is sent on stdin as a separate prompt. The output path must be a new,
/// durable per-turn destination; it is created exclusively and flushed to stable storage
/// before this function returns. `working_directory` must be the trusted Git worktree for
/// the worker. Partial output remains there on every invocation failure. Output from
/// descendants that write after the CLI leader exits may be cut off; that is reported as
/// an ambiguous failure.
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
            RESUME_TIMEOUT,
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
    timeout: Duration,
) -> Result<ResumeOutcome, String> {
    let output = thegn_core::fsperm::create_owner_only_exclusive(output_path)
        .map_err(|error| format!("codex_cloud_output_unavailable: {error}"))?;
    let parent = output_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    thegn_core::fsperm::sync_parent_dir(parent)
        .map_err(|error| format!("codex_cloud_output_sync_failed: {error}"))?;

    resume_into(
        executable,
        path,
        working_directory,
        thread_uuid,
        message,
        output,
        timeout,
    )
}

fn resume_into(
    executable: &Path,
    path: Option<&std::ffi::OsStr>,
    working_directory: &Path,
    thread_uuid: &str,
    message: &str,
    output: File,
    timeout: Duration,
) -> Result<ResumeOutcome, String> {
    let mut command = Command::new(executable);
    command
        .args(["exec", "--cloud", "--json", "resume", thread_uuid])
        .current_dir(working_directory);
    if let Some(path) = path {
        command.env("PATH", path);
    }
    let mut sink = JsonlSink::new(output);
    let mut input_error = None;
    let mut input_thread = None;
    let run = thegn_proc::run_consuming_streams_with_stdin(
        &mut command,
        &Limits {
            stdout: Stream::Consume,
            stderr: Stream::Tail { cap: STDERR_CAPTURE_LIMIT },
            quiesce_after_leader: Some(Duration::ZERO),
            term_grace: Duration::from_millis(500),
            reader_grace: Duration::from_millis(250),
            ..Limits::silent(timeout)
        },
        &AtomicBool::new(false),
        &mut |mut stdin: ChildStdin| {
            let message = message.to_owned();
            match thegn_core::thread_name::try_spawn_named("thegn-codex-in", move || {
                stdin.write_all(message.as_bytes())
            }) {
                Ok(handle) => input_thread = Some(handle),
                Err(error) => input_error = Some(error),
            }
        },
        &mut |which, bytes| {
            if which == Which::Stdout {
                sink.feed(bytes);
            }
        },
    );
    if let Some(handle) = input_thread.filter(|_| run.group != GroupState::Survivors) {
        match handle.join() {
            Ok(Ok(())) => {}
            Ok(Err(error)) => input_error = Some(error),
            Err(_) => input_error = Some(std::io::Error::other("stdin writer panicked")),
        }
    }
    let persisted = sink.finish();
    let diagnostic = String::from_utf8_lossy(&run.stderr.bytes);
    match run.end {
        End::Spawn(error) => return Err(format!("codex_cloud_spawn_failed: {error}")),
        End::Supervise(error) => return Err(format!("codex_cloud_wait_failed: {error}")),
        End::TimedOut => {
            tracing::warn!(?run.group, "Codex Cloud resume timed out");
            return Ok(ResumeOutcome::TimedOut);
        }
        End::Cancelled | End::OutputLimit(_) => return Ok(ResumeOutcome::AmbiguousFailure),
        End::LeaderExited => {}
    }
    if let Some(error) = persisted.write_error {
        return Err(format!("codex_cloud_output_write_failed: {error}"));
    }
    let status = match run.leader {
        Leader::Reaped(status) => status,
        Leader::ReapFailed(error) => return Err(format!("codex_cloud_wait_failed: {error}")),
        Leader::Detached | Leader::NotSpawned => return Ok(ResumeOutcome::AmbiguousFailure),
    };
    if crate::plugin::platform::exit_was_sigint(&status) {
        return Ok(ResumeOutcome::Interrupted);
    }
    let approval_diagnostic = format!("Cloud thread {thread_uuid} is waiting for approval or user input.");
    if !status.success() && diagnostic.contains(&approval_diagnostic) {
        return Ok(ResumeOutcome::NeedsApprovalOrUserInput);
    }
    if status.success()
        && input_error.is_none()
        && run.stdout.eof
        && !persisted.malformed
        && persisted.completed
    {
        return Ok(ResumeOutcome::Completed);
    }
    Ok(ResumeOutcome::AmbiguousFailure)
}

struct PersistedOutput {
    completed: bool,
    malformed: bool,
    write_error: Option<std::io::Error>,
}

struct JsonlSink {
    destination: File,
    state: PersistedOutput,
    record: Vec<u8>,
    discarding_record: bool,
}

impl JsonlSink {
    fn new(destination: File) -> Self {
        Self {
            destination,
            state: PersistedOutput {
                completed: false,
                malformed: false,
                write_error: None,
            },
            record: Vec::new(),
            discarding_record: false,
        }
    }
    fn feed(&mut self, bytes: &[u8]) {
        if self.state.write_error.is_none() {
            if let Err(error) = self.destination.write_all(bytes) {
                tracing::warn!(
                    %error,
                    "Codex Cloud output write failed; draining remaining stdout"
                );
                self.state.write_error = Some(error);
            }
        }
        for byte in bytes {
            if *byte == b'\n' {
                if !self.discarding_record {
                    parse_record(&self.record, &mut self.state);
                }
                self.record.clear();
                self.discarding_record = false;
            } else if !self.discarding_record {
                if self.record.len() == JSONL_RECORD_LIMIT {
                    self.state.malformed = true;
                    self.record.clear();
                    self.discarding_record = true;
                } else {
                    self.record.push(*byte);
                }
            }
        }
    }
    fn finish(mut self) -> PersistedOutput {
        if !self.record.is_empty() && !self.discarding_record {
            parse_record(&self.record, &mut self.state);
        }
        for result in [self.destination.flush(), self.destination.sync_all()] {
            if let Err(error) = result {
                if self.state.write_error.is_none() {
                    self.state.write_error = Some(error);
                }
            }
        }
        self.state
    }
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

#[cfg(test)]
#[path = "../../../test/support/codex_cloud_transport.rs"]
mod tests;
