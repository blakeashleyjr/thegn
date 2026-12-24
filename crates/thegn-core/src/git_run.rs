//! Typed, bounded Git execution for THE-368 slice a.
//!
//! Git reads and host mutations use the typed executor. Git reads are complete
//! when the leader exits; a helper that keeps a pipe open is quiesced immediately.
//! Calls block, so `git_run` must run off the UI loop.

use std::{
    fmt,
    path::Path,
    process::{Command, ExitStatus},
    sync::atomic::AtomicBool,
    time::Duration,
};

use thegn_proc::{End, Leader, Limits, Stream, Which};

/// Shared stdout and deadline budgets for the common Git command classes.
pub const IDENTITY_STDOUT_CAP: usize = 16 * 1024;
pub const LIST_STDOUT_CAP: usize = 64 * 1024 * 1024;
pub const READ_STDOUT_CAP: usize = 64 * 1024 * 1024;
pub const IDENTITY_DEADLINE: Duration = Duration::from_secs(2);
pub const READ_DEADLINE: Duration = Duration::from_secs(60);

/// THE-225: host-automatic mutating Git never runs repository hooks or fsmonitor.
pub const HOST_MUTATION_FENCE: [&str; 2] = ["-c", "core.hooksPath=/dev/null"];

/// Per-call execution and capture budgets. The defaults in [`GitPolicy::read`]
/// are starting points for callers to override; they are not a global limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GitPolicy {
    pub deadline: Duration,
    pub stdout_cap: usize,
    pub stderr_tail: usize,
    pub empty_ok: bool,
}

impl GitPolicy {
    /// Read-oriented defaults: 64 MiB stdout, a 16 KiB stderr tail, and empty
    /// is a valid answer. Callers may still select a shorter deadline.
    pub const fn read(deadline: Duration) -> Self {
        Self {
            deadline,
            stdout_cap: READ_STDOUT_CAP,
            stderr_tail: 16 * 1024,
            empty_ok: true,
        }
    }
}

/// Result of one bounded Git command.
#[derive(Debug)]
pub enum GitOutcome {
    /// Successful command with non-empty stdout.
    Ok(Vec<u8>),
    /// Successful command with empty stdout, accepted by policy.
    EmptyOk,
    /// Successful command with empty stdout, refused by policy.
    EmptyRefused,
    /// Git exited unsuccessfully; stderr is the bounded tail.
    Exit {
        code: Option<i32>,
        stderr_tail: String,
    },
    Spawn(std::io::Error),
    Supervise(String),
    Timeout,
    Cancelled,
    OutputLimit(Which),
}

impl GitOutcome {
    pub fn is_success(&self) -> bool {
        matches!(self, Self::Ok(_) | Self::EmptyOk)
    }

    /// Decode successful stdout without replacing malformed UTF-8.
    pub fn into_text(self) -> Result<String, GitTextError> {
        match self {
            Self::Ok(bytes) => String::from_utf8(bytes).map_err(|_| GitTextError::InvalidUtf8),
            Self::EmptyOk => Ok(String::new()),
            other => Err(GitTextError::Failed(other)),
        }
    }
}

impl fmt::Display for GitOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ok(bytes) => write!(f, "Git succeeded with {} stdout bytes", bytes.len()),
            Self::EmptyOk => f.write_str("Git succeeded with empty stdout"),
            Self::EmptyRefused => {
                f.write_str("Git succeeded with empty stdout, which is not allowed")
            }
            Self::Exit { code, stderr_tail } => {
                write!(f, "Git exited with status {code:?}: {stderr_tail}")
            }
            Self::Spawn(error) => write!(f, "could not spawn Git: {error}"),
            Self::Supervise(reason) => write!(f, "Git supervision failed: {reason}"),
            Self::Timeout => f.write_str("Git command timed out"),
            Self::Cancelled => f.write_str("Git command was cancelled"),
            Self::OutputLimit(which) => write!(f, "Git exceeded the {which:?} output limit"),
        }
    }
}

/// Text conversion failure, preserving the typed command failure when present.
#[derive(Debug)]
pub enum GitTextError {
    InvalidUtf8,
    Failed(GitOutcome),
}

impl fmt::Display for GitTextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUtf8 => f.write_str("Git output is not valid UTF-8"),
            Self::Failed(outcome) => write!(f, "{outcome}"),
        }
    }
}

impl std::error::Error for GitOutcome {}

impl std::error::Error for GitTextError {}

/// Execute an already-built command with bounded capture and process supervision.
pub fn run_command(cmd: &mut Command, policy: &GitPolicy, cancel: &AtomicBool) -> GitOutcome {
    run_command_with_cleanup_requirement(cmd, policy, cancel, false)
}

/// [`run_command`] with `input` fed to the command's stdin, for Git's batch
/// (`--stdin`) modes. Blocking, with the same bounded capture.
pub fn run_command_with_input(
    cmd: &mut Command,
    policy: &GitPolicy,
    input: &[u8],
    cancel: &AtomicBool,
) -> GitOutcome {
    let (run, _feed) = thegn_proc::run_with_input(cmd, &limits_for(policy), input, cancel);
    outcome_from_run(run, policy)
}

/// Execute with the same bounds as [`run_command`], but report ordinary
/// outcomes only when the process container is drained and the leader reaped.
pub fn run_command_confirmed(
    cmd: &mut Command,
    policy: &GitPolicy,
    cancel: &AtomicBool,
) -> GitOutcome {
    run_command_with_cleanup_requirement(cmd, policy, cancel, true)
}

fn limits_for(policy: &GitPolicy) -> Limits {
    Limits {
        quiesce_after_leader: Some(Duration::ZERO),
        term_grace: Duration::from_millis(200),
        reader_grace: Duration::from_millis(100),
        stdout: Stream::HeadOrFail {
            cap: policy.stdout_cap,
        },
        stderr: Stream::Tail {
            cap: policy.stderr_tail,
        },
        ..Limits::silent(policy.deadline)
    }
}

fn run_command_with_cleanup_requirement(
    cmd: &mut Command,
    policy: &GitPolicy,
    cancel: &AtomicBool,
    require_cleanup: bool,
) -> GitOutcome {
    let limits = limits_for(policy);
    let run = thegn_proc::run(cmd, &limits, cancel);
    let run = match &run.end {
        End::Spawn(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && Path::new(cmd.get_program()).is_absolute()
                && Path::new(cmd.get_program())
                    .file_name()
                    .is_some_and(|name| name == "git") =>
        {
            *cmd = crate::util::with_program(cmd, crate::util::fresh_git_program());
            thegn_proc::run(cmd, &limits, cancel)
        }
        _ => run,
    };
    if require_cleanup {
        outcome_from_confirmed_run(run, policy)
    } else {
        outcome_from_run(run, policy)
    }
}

fn outcome_from_confirmed_run(run: thegn_proc::Run, policy: &GitPolicy) -> GitOutcome {
    if matches!(&run.end, End::Spawn(_)) {
        return outcome_from_run(run, policy);
    }
    let leader_reaped = matches!(&run.leader, Leader::Reaped(_));
    let group_drained = matches!(
        run.group,
        thegn_proc::GroupState::Drained | thegn_proc::GroupState::Terminated
    );
    if run.containment != thegn_proc::Containment::ProcessGroup || !leader_reaped || !group_drained
    {
        return GitOutcome::Supervise(format!(
            "process cleanup unconfirmed (containment: {:?}, leader: {:?}, group: {:?})",
            run.containment, run.leader, run.group
        ));
    }
    outcome_from_run(run, policy)
}

fn outcome_from_run(run: thegn_proc::Run, policy: &GitPolicy) -> GitOutcome {
    match run.end {
        End::Spawn(error) => GitOutcome::Spawn(error),
        End::Supervise(error) => GitOutcome::Supervise(error.to_string()),
        End::TimedOut => GitOutcome::Timeout,
        End::Cancelled => GitOutcome::Cancelled,
        End::OutputLimit(which) => GitOutcome::OutputLimit(which),
        End::LeaderExited => match run.leader {
            Leader::Reaped(status) => {
                outcome_for_status(status, run.stdout.bytes, run.stderr.bytes, policy)
            }
            leader => {
                GitOutcome::Supervise(format!("leader was not synchronously reaped: {leader:?}"))
            }
        },
    }
}

fn outcome_for_status(
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    policy: &GitPolicy,
) -> GitOutcome {
    if status.success() {
        if stdout.is_empty() {
            if policy.empty_ok {
                GitOutcome::EmptyOk
            } else {
                GitOutcome::EmptyRefused
            }
        } else {
            GitOutcome::Ok(stdout)
        }
    } else {
        GitOutcome::Exit {
            code: status.code(),
            stderr_tail: bounded_stderr_tail(&stderr, policy.stderr_tail),
        }
    }
}

fn bounded_stderr_tail(bytes: &[u8], cap: usize) -> String {
    let mut tail = String::from_utf8_lossy(bytes).trim().to_string();
    if tail.len() > cap {
        let mut start = tail.len() - cap;
        while !tail.is_char_boundary(start) {
            start += 1;
        }
        tail.drain(..start);
    }
    tail
}

/// Run Git in `dir` using the core Git environment scrub and spawn counter.
/// This is blocking; call it off the UI loop.
#[track_caller]
pub fn git_run(dir: &Path, args: &[&str], policy: &GitPolicy, cancel: &AtomicBool) -> GitOutcome {
    // `git_cmd_with_args` pins `core.fsmonitor=false` and preserves the
    // subcommand label in the shared spawn ledger.
    let mut cmd = crate::util::git_cmd_with_args(dir, args);
    run_command(&mut cmd, policy, cancel)
}

/// Build a Git command for host-automatic mutations, disabling repository hooks
/// and fsmonitor for this invocation.
pub fn fenced_git_cmd(dir: &Path) -> std::process::Command {
    let mut cmd = crate::util::git_cmd(dir);
    cmd.args(HOST_MUTATION_FENCE);
    cmd
}

/// Run host-automatic mutating Git with repository hooks and fsmonitor fenced.
/// This is blocking; call it off the UI loop.
#[track_caller]
pub fn git_run_fenced(
    dir: &Path,
    args: &[&str],
    policy: &GitPolicy,
    cancel: &AtomicBool,
) -> GitOutcome {
    let all_args: Vec<&str> = HOST_MUTATION_FENCE
        .iter()
        .copied()
        .chain(args.iter().copied())
        .collect();
    let mut cmd = crate::util::git_cmd_with_args(dir, &all_args);
    run_command(&mut cmd, policy, cancel)
}

/// [`git_run_fenced`] for arguments that are not necessarily UTF-8, such as
/// worktree paths: the exact bytes reach Git instead of a lossy copy.
#[track_caller]
pub fn git_run_fenced_os<S: AsRef<std::ffi::OsStr>>(
    dir: &Path,
    args: &[S],
    policy: &GitPolicy,
    cancel: &AtomicBool,
) -> GitOutcome {
    let lossy: Vec<String> = args
        .iter()
        .map(|arg| arg.as_ref().to_string_lossy().into_owned())
        .collect();
    let labels: Vec<&str> = HOST_MUTATION_FENCE
        .iter()
        .copied()
        .chain(lossy.iter().map(String::as_str))
        .collect();
    let mut cmd = crate::util::git_cmd_with_os_args(dir, &labels, &HOST_MUTATION_FENCE, args);
    run_command(&mut cmd, policy, cancel)
}

#[cfg(test)]
mod tests {
    use std::{
        process::Command,
        sync::atomic::AtomicBool,
        time::{Duration, Instant},
    };

    use super::{
        GitOutcome, GitPolicy, GitTextError, HOST_MUTATION_FENCE, IDENTITY_DEADLINE,
        IDENTITY_STDOUT_CAP, LIST_STDOUT_CAP, READ_DEADLINE, READ_STDOUT_CAP, fenced_git_cmd,
        git_run, outcome_from_run, run_command,
    };
    use crate::util;
    use thegn_proc::{Capture, Containment, End, GroupState, Leader, Run, Which};

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = util::git_cmd(dir.path());
        cmd.args(["init", "-q"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        assert!(matches!(
            run_command(&mut cmd, &policy(), &AtomicBool::new(false)),
            GitOutcome::EmptyOk
        ));
        dir
    }

    fn policy() -> GitPolicy {
        GitPolicy::read(Duration::from_secs(10))
    }

    #[test]
    fn shared_git_budget_table_has_identity_list_and_read_limits() {
        assert_eq!(IDENTITY_STDOUT_CAP, 16 * 1024);
        assert_eq!(LIST_STDOUT_CAP, 64 * 1024 * 1024);
        assert_eq!(READ_STDOUT_CAP, 64 * 1024 * 1024);
        assert_eq!(IDENTITY_DEADLINE, Duration::from_secs(2));
        assert_eq!(READ_DEADLINE, Duration::from_secs(60));
        assert_eq!(GitPolicy::read(READ_DEADLINE).stdout_cap, READ_STDOUT_CAP);
    }

    fn git_alias(dir: &std::path::Path, alias: &str, name: &str) -> Command {
        let mut cmd = util::git_cmd(dir);
        cmd.arg("-c")
            .arg(format!("alias.{name}={alias}"))
            .arg(name)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        cmd
    }

    #[test]
    fn empty_success_is_distinct_from_failure() {
        let dir = repo();
        let mut cmd = util::git_cmd(dir.path());
        cmd.args(["status", "--porcelain"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        assert!(matches!(
            run_command(&mut cmd, &policy(), &AtomicBool::new(false)),
            GitOutcome::EmptyOk
        ));

        let strict = GitPolicy {
            empty_ok: false,
            ..policy()
        };
        let mut cmd = util::git_cmd(dir.path());
        cmd.args(["status", "--porcelain"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        assert!(matches!(
            run_command(&mut cmd, &strict, &AtomicBool::new(false)),
            GitOutcome::EmptyRefused
        ));
    }

    #[test]
    fn non_empty_success_keeps_bytes() {
        let dir = repo();
        let mut cmd = util::git_cmd(dir.path());
        cmd.args(["rev-parse", "--git-dir"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        match run_command(&mut cmd, &policy(), &AtomicBool::new(false)) {
            GitOutcome::Ok(bytes) => assert_eq!(String::from_utf8(bytes).unwrap().trim(), ".git"),
            other => panic!("expected non-empty Git success, got {other:?}"),
        }
    }

    #[test]
    fn non_zero_exit_keeps_the_stderr_tail() {
        let dir = repo();
        let mut cmd = git_alias(dir.path(), "!echo boom >&2; exit 3", "boom");
        assert!(
            matches!(run_command(&mut cmd, &policy(), &AtomicBool::new(false)), GitOutcome::Exit { code: Some(3), stderr_tail } if stderr_tail.contains("boom"))
        );
    }

    #[test]
    fn missing_program_is_a_spawn_failure() {
        let mut cmd = Command::new("thegn-no-such-binary-368a");
        assert!(
            matches!(run_command(&mut cmd, &policy(), &AtomicBool::new(false)), GitOutcome::Spawn(error) if error.kind() == std::io::ErrorKind::NotFound)
        );
    }

    #[cfg(unix)]
    #[test]
    fn retries_when_cached_absolute_git_executable_disappears() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("git");
        let mut cmd = Command::new(missing);
        cmd.arg("--version");
        assert!(matches!(
            run_command(&mut cmd, &policy(), &AtomicBool::new(false)),
            GitOutcome::Ok(bytes) if String::from_utf8_lossy(&bytes).starts_with("git version ")
        ));
    }

    #[test]
    fn invalid_utf8_is_reported_not_replaced() {
        let dir = repo();
        let mut cmd = git_alias(dir.path(), "!printf '\\377\\376'", "badutf8");
        let outcome = run_command(&mut cmd, &policy(), &AtomicBool::new(false));
        assert!(matches!(
            &outcome,
            GitOutcome::Ok(bytes) if bytes == &[0xff, 0xfe]
        ));
        assert!(matches!(
            outcome.into_text(),
            Err(GitTextError::InvalidUtf8)
        ));
    }

    #[test]
    fn deadline_ends_a_hung_command() {
        let dir = repo();
        let mut cmd = git_alias(dir.path(), "!sleep 30", "hang");
        let started = Instant::now();
        let short = GitPolicy {
            deadline: Duration::from_millis(300),
            ..policy()
        };
        assert!(matches!(
            run_command(&mut cmd, &short, &AtomicBool::new(false)),
            GitOutcome::Timeout
        ));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn cancel_flag_ends_the_run() {
        let dir = repo();
        let mut cmd = git_alias(dir.path(), "!sleep 30", "hang");
        let started = Instant::now();
        assert!(matches!(
            run_command(&mut cmd, &policy(), &AtomicBool::new(true)),
            GitOutcome::Cancelled
        ));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn stdout_cap_ends_the_run_at_ingestion() {
        let dir = repo();
        let mut cmd = git_alias(dir.path(), "!yes x | head -c 200000", "stdoutbig");
        let limited = GitPolicy {
            stdout_cap: 1024,
            ..policy()
        };
        assert!(matches!(
            run_command(&mut cmd, &limited, &AtomicBool::new(false)),
            GitOutcome::OutputLimit(Which::Stdout)
        ));
    }

    #[test]
    fn stderr_tail_is_capped() {
        let dir = repo();
        let mut cmd = git_alias(
            dir.path(),
            "!yes e | head -c 100000 >&2; exit 1",
            "stderrbig",
        );
        let limited = GitPolicy {
            stderr_tail: 64,
            ..policy()
        };
        assert!(
            matches!(run_command(&mut cmd, &limited, &AtomicBool::new(false)), GitOutcome::Exit { stderr_tail, .. } if stderr_tail.len() <= 64)
        );
    }

    #[test]
    fn pipe_holding_descendant_does_not_block_the_read() {
        let dir = repo();
        let mut cmd = git_alias(dir.path(), "!sleep 30 & echo hi", "pipeholder");
        let started = Instant::now();
        match run_command(&mut cmd, &policy(), &AtomicBool::new(false)) {
            GitOutcome::Ok(bytes) => assert_eq!(String::from_utf8(bytes).unwrap().trim(), "hi"),
            other => panic!("expected success despite pipe holder, got {other:?}"),
        }
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn git_run_records_callsite_and_subcommand() {
        let _g = crate::git_spawn_stats::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::git_spawn_stats::reset_for_test();
        let dir = repo();
        let before = util::core_git_spawn_count();
        // The outcome is irrelevant (the fixture has no commits); only the
        // recorded spawn is under test.
        let site_line = line!() + 1;
        let _outcome = git_run(
            dir.path(),
            &["rev-parse", "HEAD"],
            &policy(),
            &AtomicBool::new(false),
        );
        assert!(util::core_git_spawn_count() > before);
        let window = crate::git_spawn_stats::take_window();
        assert!(window.iter().any(|e| {
            e.0 == format!("git_run.rs:{site_line}") && e.2 == "rev-parse" && e.3 == 1
        }));
    }

    #[test]
    fn git_run_counts_the_spawn() {
        let dir = repo();
        let before = util::core_git_spawn_count();
        let outcome = git_run(
            dir.path(),
            &[
                "-c",
                "status.showUntrackedFiles=no",
                "status",
                "--porcelain",
            ],
            &policy(),
            &AtomicBool::new(false),
        );
        let after = util::core_git_spawn_count();
        assert!(matches!(outcome, GitOutcome::EmptyOk));
        assert!(after > before);
    }

    #[test]
    fn fenced_git_cmd_starts_with_host_mutation_fence() {
        let dir = tempfile::tempdir().unwrap();
        let args = fenced_git_cmd(dir.path())
            .get_args()
            .map(std::ffi::OsStr::to_owned)
            .collect::<Vec<_>>();
        let expected = ["-C", dir.path().to_str().unwrap()]
            .into_iter()
            .chain(["-c", "core.fsmonitor=false"])
            .chain(HOST_MUTATION_FENCE)
            .map(std::ffi::OsString::from)
            .collect::<Vec<_>>();
        assert_eq!(args, expected);
    }

    #[test]
    fn fenced_git_cmd_has_one_fsmonitor_override_and_suppresses_hooks() {
        let dir = repo();
        std::fs::write(
            dir.path().join(".git/config"),
            "[core]\n\tfsmonitor = !printf configured-fsmonitor\n",
        )
        .unwrap();
        let args = fenced_git_cmd(dir.path())
            .get_args()
            .map(std::ffi::OsStr::to_owned)
            .collect::<Vec<_>>();
        assert_eq!(
            args.iter()
                .filter(|arg| arg.as_os_str() == "core.fsmonitor=false")
                .count(),
            1
        );
        let mut cmd = fenced_git_cmd(dir.path());
        cmd.args(["config", "--get", "core.fsmonitor"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        assert!(matches!(
            run_command(&mut cmd, &policy(), &AtomicBool::new(false)),
            GitOutcome::Ok(bytes) if bytes == b"false\n"
        ));
    }

    #[test]
    fn outcomes_report_success_and_preserve_failures_as_text_errors() {
        let success = GitOutcome::Ok(b"data".to_vec());
        assert!(success.is_success());
        assert_eq!(success.into_text().unwrap(), "data");
        assert!(GitOutcome::EmptyOk.is_success());
        assert!(!GitOutcome::EmptyRefused.is_success());
        assert_eq!(GitOutcome::EmptyOk.into_text().unwrap(), "");
        assert!(matches!(
            GitOutcome::Exit { code: Some(2), stderr_tail: "tail".to_owned() }.into_text(),
            Err(GitTextError::Failed(GitOutcome::Exit { stderr_tail, .. })) if stderr_tail == "tail"
        ));
        assert!(
            GitOutcome::Exit {
                code: Some(2),
                stderr_tail: "diagnostic".to_owned()
            }
            .to_string()
            .contains("diagnostic")
        );
        assert!(GitTextError::InvalidUtf8.to_string().contains("UTF-8"));
        assert!(
            GitTextError::Failed(GitOutcome::Exit {
                code: Some(9),
                stderr_tail: "visible diagnostic".to_owned(),
            })
            .to_string()
            .contains("visible diagnostic")
        );
        let display_cases = [
            GitOutcome::Ok(Vec::new()),
            GitOutcome::EmptyOk,
            GitOutcome::EmptyRefused,
            GitOutcome::Spawn(std::io::Error::other("spawn")),
            GitOutcome::Supervise("supervise".to_owned()),
            GitOutcome::Timeout,
            GitOutcome::Cancelled,
            GitOutcome::OutputLimit(Which::Stderr),
        ];
        assert!(
            display_cases
                .iter()
                .all(|outcome| !outcome.to_string().is_empty())
        );
    }

    #[test]
    fn invalid_stderr_remains_bounded_after_utf8_replacement() {
        let tail = super::bounded_stderr_tail(&[0xff; 10], 8);
        assert!(tail.len() <= 8);
        assert!(tail.ends_with('\u{fffd}'));
    }

    #[test]
    fn supervision_failures_are_typed_and_name_the_unreaped_leader() {
        let policy = policy();
        let supervise = Run {
            end: End::Supervise(std::io::Error::other("wait failed")),
            group: GroupState::Unknown,
            leader: Leader::NotSpawned,
            leader_exited_first: false,
            idle_expired: false,
            stdout: Capture::default(),
            stderr: Capture::default(),
            containment: Containment::ProcessGroup,
        };
        assert!(
            matches!(outcome_from_run(supervise, &policy), GitOutcome::Supervise(reason) if reason.contains("wait failed"))
        );

        let unreaped = Run {
            end: End::LeaderExited,
            group: GroupState::Unknown,
            leader: Leader::NotSpawned,
            leader_exited_first: false,
            idle_expired: false,
            stdout: Capture::default(),
            stderr: Capture::default(),
            containment: Containment::ProcessGroup,
        };
        assert!(
            matches!(outcome_from_run(unreaped, &policy), GitOutcome::Supervise(reason) if reason.contains("synchronously reaped"))
        );
    }
}

#[cfg(test)]
#[path = "git_run_fence_tests.rs"]
mod fence_tests;
