//! Bounded subprocess primitive for the media helpers (`playerctl`, `osascript`,
//! the MediaRemote adapter).
//!
//! Every finite helper runs through [`output`]: a hard total deadline, a byte cap
//! on each of stdout/stderr, its own process group, and deterministic cleanup.
//! The leader is only ever signalled while it is still unreaped (we never
//! `killpg` after `wait`, since the pgid could then belong to someone else), and
//! dropping the future mid-flight kills the group via [`Guard`] plus tokio's
//! `kill_on_drop` reaper. Cleanup failure is surfaced, not swallowed.

use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::time::{Instant, timeout, timeout_at};

use crate::MediaError;
#[cfg(any(target_os = "linux", windows, test))]
use crate::model::MAX_FIELD_BYTES;
#[cfg(any(target_os = "linux", test))]
use crate::model::{MAX_ID_BYTES, is_valid_opaque_id};

/// Append provider text without ever retaining more than the field budget.
/// Returns whether any input bytes were omitted. The returned string always
/// ends on a UTF-8 character boundary.
#[cfg(any(target_os = "linux", windows, test))]
pub(crate) fn push_field(dst: &mut String, value: &str) -> bool {
    push_bounded(dst, value, MAX_FIELD_BYTES)
}

/// Copy one provider display field at the canonical byte limit.
#[cfg(any(target_os = "linux", windows, test))]
pub(crate) fn clip_field(value: &str) -> String {
    let mut clipped = String::with_capacity(value.len().min(MAX_FIELD_BYTES));
    push_field(&mut clipped, value);
    clipped
}

/// Retain an opaque provider identifier only when it is exact and valid.
/// Unlike display fields, identifiers must never be truncated into a collision.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn valid_id(value: &str) -> Option<String> {
    (value.len() <= MAX_ID_BYTES && is_valid_opaque_id(value)).then(|| value.to_owned())
}

/// Append at most `cap` UTF-8 bytes, returning whether `value` did not fit in
/// full. This is shared by protocol decoders so the limit applies while
/// decoding, rather than after a large temporary allocation already exists.
#[cfg(any(target_os = "linux", windows, test))]
pub(crate) fn push_bounded(dst: &mut String, value: &str, cap: usize) -> bool {
    if dst.len() >= cap {
        return !value.is_empty();
    }
    let remaining = cap - dst.len();
    let mut end = value.len().min(remaining);
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    dst.push_str(&value[..end]);
    end < value.len()
}

/// Hard bounds for one helper invocation.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    /// Total wall-clock budget: spawn to exit, output fully drained.
    pub deadline: Duration,
    /// Maximum bytes captured per stream (stdout and stderr each).
    pub max_bytes: usize,
}

impl Limits {
    /// Control and read operations: generous for a slow app, bounded for a wedge.
    pub const OP: Limits = Limits {
        deadline: Duration::from_secs(10),
        max_bytes: 1 << 20,
    };
    /// Availability probes (`playerctl --version`): tiny output, short fuse.
    #[cfg(target_os = "linux")]
    pub const PROBE: Limits = Limits {
        deadline: Duration::from_secs(3),
        max_bytes: 4 << 10,
    };
}

/// How long to wait for a killed tree to be reaped before reporting failure.
const REAP_BOUND: Duration = Duration::from_secs(2);

/// Typed failure of a bounded helper run.
#[derive(Debug)]
pub(crate) enum HelperError {
    Spawn(std::io::Error),
    Timeout(Duration),
    Oversize {
        stream: &'static str,
        cap: usize,
    },
    Io(std::io::Error),
    /// The helper was killed but did not reap within [`REAP_BOUND`].
    Cleanup(String),
}

impl HelperError {
    /// Map onto the backend error vocabulary, naming the helper.
    pub(crate) fn into_media(self, what: &str) -> MediaError {
        match self {
            HelperError::Spawn(e) => MediaError::Unavailable(format!("{what}: {e}")),
            HelperError::Timeout(d) => {
                MediaError::Unavailable(format!("{what}: timed out after {}s", d.as_secs()))
            }
            HelperError::Oversize { stream, cap } => {
                MediaError::Backend(format!("{what}: {stream} exceeded {cap} bytes"))
            }
            HelperError::Io(e) => MediaError::Backend(format!("{what}: {e}")),
            HelperError::Cleanup(m) => MediaError::Backend(format!("{what}: cleanup failed: {m}")),
        }
    }
}

/// Produce useful text for a helper that exited unsuccessfully.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn exit_diagnostic(what: &str, status: Option<i32>, stderr: &[u8]) -> String {
    let stderr = String::from_utf8_lossy(stderr).trim().to_string();
    if stderr.is_empty() {
        match status {
            Some(code) => format!("{what} exited with status {code}"),
            None => format!("{what} terminated without an exit status"),
        }
    } else {
        stderr
    }
}

/// Captured result of a helper that ran to completion.
#[derive(Debug)]
pub(crate) struct Captured {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Owns the child for the duration of a run. If the owning future is dropped
/// before the leader is reaped, the whole group is killed; `kill_on_drop` then
/// reaps the leader in the background.
struct Guard(Child);

impl Guard {
    fn signal_tree(&mut self) {
        if let Some(pid) = self.0.id() {
            crate::platform::kill_group(pid);
        }
        if self.0.start_kill().is_err() {
            // The child already exited; the group kill above covered the rest.
        }
    }

    async fn terminate(&mut self) -> Result<(), HelperError> {
        self.signal_tree();
        match timeout(REAP_BOUND, self.0.wait()).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(HelperError::Cleanup(e.to_string())),
            Err(_) => Err(HelperError::Cleanup("reap timed out".into())),
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.signal_tree();
    }
}

async fn read_capped<R: AsyncRead + Unpin>(
    pipe: Option<R>,
    cap: usize,
    stream: &'static str,
) -> Result<Vec<u8>, HelperError> {
    let Some(mut pipe) = pipe else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = pipe.read(&mut buf).await.map_err(HelperError::Io)?;
        if n == 0 {
            return Ok(out);
        }
        if out.len() + n > cap {
            return Err(HelperError::Oversize { stream, cap });
        }
        out.extend_from_slice(&buf[..n]);
    }
}

/// Run `cmd` to completion under `limits`. stdin is closed; both output pipes
/// are captured up to `limits.max_bytes`. On timeout, oversize, or I/O error the
/// whole process tree is killed and reaped before returning.
pub(crate) async fn output(mut cmd: Command, limits: Limits) -> Result<Captured, HelperError> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    crate::platform::prepare_group(&mut cmd);
    let end = Instant::now() + limits.deadline;
    let mut guard = Guard(cmd.spawn().map_err(HelperError::Spawn)?);
    let out = guard.0.stdout.take();
    let err = guard.0.stderr.take();

    // Drain both pipes, then reap, all inside one deadline. The leader is
    // still unreaped on every failure path below, so killing the group is safe.
    let run = async {
        let (o, e) = tokio::try_join!(
            read_capped(out, limits.max_bytes, "stdout"),
            read_capped(err, limits.max_bytes, "stderr"),
        )?;
        let status = guard.0.wait().await.map_err(HelperError::Io)?;
        Ok::<_, HelperError>(Captured {
            status,
            stdout: o,
            stderr: e,
        })
    };
    let result = match timeout_at(end, run).await {
        Ok(r) => r,
        Err(_) => Err(HelperError::Timeout(limits.deadline)),
    };
    if result.is_err() {
        guard.terminate().await?;
    }
    result
}

#[cfg(test)]
mod tests;
