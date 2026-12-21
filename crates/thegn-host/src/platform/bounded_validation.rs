//! Bounded, fully reaped execution of one unattended validation command (the
//! pipeline stage executor's sandboxed `validate` step).
//!
//! The bounded group runner (`agent_run::bounded`) is unix-only: it owns a real
//! process group, kills it on timeout or cancel and reaps it. Off unix there is
//! no equivalent supervision, so validation refuses rather than run unbounded
//! on the host. The caller (`daemon/stage_executor.rs`) stays platform-free and
//! maps the portable `ValidationEnd` to its own result.

use std::process::Command;
use std::sync::atomic::AtomicBool;

/// Whether this platform can run an unattended validation at all. When
/// `false`, callers refuse before building a sandbox entry.
pub(crate) const SUPPORTED: bool = cfg!(unix);

/// How a bounded validation run ended, without platform types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ValidationEnd {
    /// The leader exited; `None` when it died to a signal.
    Exited(Option<i32>),
    /// The configured deadline elapsed and the group was stopped.
    TimedOut,
    /// The run was cancelled (halt).
    Cancelled,
    /// The run could not be supervised (spawn, reap, a group that would not
    /// settle, or no bounded runner on this platform), already worded.
    Failed(String),
}

/// One finished validation run: its end and the retained stdout + stderr.
#[derive(Debug)]
pub(crate) struct ValidationRun {
    pub(crate) end: ValidationEnd,
    /// Retained stdout + stderr. When either stream was trimmed to its
    /// retained tail, the text starts with an `[earlier output truncated]`
    /// line so the report never reads as the command's whole output.
    pub(crate) text: String,
    /// Whether either stream was trimmed, retained separately because report
    /// digests select only a subset of the captured lines.
    pub(crate) truncated: bool,
}

/// Run `cmd` in its own process group to a bounded, fully reaped end.
/// `timeout_secs = 0` gets the agent ceiling, never "unbounded".
#[cfg(unix)]
pub(crate) fn run(cmd: &mut Command, timeout_secs: u64, cancel: &AtomicBool) -> ValidationRun {
    use crate::agent_run::bounded;
    let run = bounded::run_bounded(cmd, bounded::effective_timeout(timeout_secs), cancel);
    let mut text = String::new();
    let truncated = run.stdout.truncated || run.stderr.truncated;
    if truncated {
        text.push_str("[earlier output truncated]\n");
    }
    text.push_str(&join_output(&run.stdout.bytes, &run.stderr.bytes));
    ValidationRun {
        end: end_of(&run.outcome),
        text,
        truncated,
    }
}

/// Stdout then stderr, lossily decoded. A stdout tail with no trailing newline
/// gets one, so its last line and stderr's first never fuse into one line
/// (`ok 3 testserror: …`) in the report a reviewer reads.
#[cfg(unix)]
fn join_output(stdout: &[u8], stderr: &[u8]) -> String {
    let mut text = String::from_utf8_lossy(stdout).into_owned();
    if !text.is_empty() && !stderr.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&String::from_utf8_lossy(stderr));
    text
}

/// No bounded group runner off unix: refuse, never run on the host.
#[cfg(not(unix))]
pub(crate) fn run(_cmd: &mut Command, _timeout_secs: u64, _cancel: &AtomicBool) -> ValidationRun {
    ValidationRun {
        end: ValidationEnd::Failed("unsupported on this platform".to_owned()),
        text: String::new(),
        truncated: false,
    }
}

#[cfg(unix)]
fn end_of(outcome: &crate::agent_run::bounded::AgentRunOutcome) -> ValidationEnd {
    use crate::agent_run::bounded::AgentRunOutcome;
    match outcome {
        AgentRunOutcome::Exited(status) => ValidationEnd::Exited(status.code()),
        AgentRunOutcome::TimedOut => ValidationEnd::TimedOut,
        AgentRunOutcome::Cancelled => ValidationEnd::Cancelled,
        AgentRunOutcome::Spawn(error) => {
            ValidationEnd::Failed(format!("the validation sandbox failed to spawn: {error}"))
        }
        AgentRunOutcome::Reap(error) => {
            ValidationEnd::Failed(format!("the validation run could not be reaped: {error}"))
        }
        AgentRunOutcome::Unsettled => {
            ValidationEnd::Failed("the validation run left an unsettled process group".to_owned())
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::{ValidationEnd, end_of, join_output, run};
    use crate::agent_run::bounded::AgentRunOutcome;
    use std::os::unix::process::ExitStatusExt;
    use std::process::Command;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn run_keeps_unterminated_stdout_separate_from_stderr() {
        let cancel = AtomicBool::new(false);
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "printf 'out tail'; printf 'err line\\n' >&2"]);

        let result = run(&mut cmd, 5, &cancel);

        assert_eq!(result.end, ValidationEnd::Exited(Some(0)));
        assert_eq!(result.text, "out tail\nerr line\n");
    }

    #[test]
    fn stdout_and_stderr_never_fuse_into_one_line() {
        assert_eq!(
            join_output(b"ok 3 tests", b"error: boom\n"),
            "ok 3 tests\nerror: boom\n"
        );
        // Already newline-terminated, or one side empty: nothing is added.
        assert_eq!(join_output(b"ok\n", b"err"), "ok\nerr");
        assert_eq!(join_output(b"ok", b""), "ok");
        assert_eq!(join_output(b"", b"err"), "err");
    }

    #[test]
    fn bounded_outcomes_map_to_portable_ends() {
        let exited =
            |code: i32| AgentRunOutcome::Exited(std::process::ExitStatus::from_raw(code << 8));
        assert_eq!(end_of(&exited(0)), ValidationEnd::Exited(Some(0)));
        assert_eq!(end_of(&exited(125)), ValidationEnd::Exited(Some(125)));
        assert_eq!(
            end_of(&AgentRunOutcome::Exited(
                std::process::ExitStatus::from_raw(9)
            )),
            ValidationEnd::Exited(None),
            "a signal death has no exit code"
        );
        assert_eq!(end_of(&AgentRunOutcome::TimedOut), ValidationEnd::TimedOut);
        assert_eq!(
            end_of(&AgentRunOutcome::Cancelled),
            ValidationEnd::Cancelled
        );
        assert!(matches!(
            end_of(&AgentRunOutcome::Unsettled),
            ValidationEnd::Failed(_)
        ));
        assert!(matches!(
            end_of(&AgentRunOutcome::Spawn(std::io::Error::other("x"))),
            ValidationEnd::Failed(why) if why.contains("spawn")
        ));
    }

    #[test]
    fn noisy_output_says_its_head_was_dropped() {
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let mut cmd = std::process::Command::new("sh");
        cmd.args([
            "-c",
            "head -c 200000 /dev/zero | tr '\\0' x; echo; echo final-line",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
        let run = super::run(&mut cmd, 60, &cancel);
        assert_eq!(run.end, ValidationEnd::Exited(Some(0)));
        assert!(
            run.text.starts_with("[earlier output truncated]\n"),
            "a trimmed tail must say so: {:?}",
            &run.text[..run.text.len().min(80)]
        );
        assert!(run.text.trim_end().ends_with("final-line"));
    }

    #[test]
    fn short_output_carries_no_truncation_marker() {
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "echo out; echo err >&2"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let run = super::run(&mut cmd, 60, &cancel);
        assert_eq!(run.text, "out\nerr\n");
    }
}
