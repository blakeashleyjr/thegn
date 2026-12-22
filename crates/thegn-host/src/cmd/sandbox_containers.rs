//! CLI access to the local container estate.
//!
//! Listing delegates discovery to the core's bounded runtime seam. Lifecycle
//! and logs commands build argv only after claiming an [`OwnedContainer`], and
//! execute through a bounded process-group runner so a wedged runtime cannot
//! hang the CLI forever.

use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::{Result, bail};
use clap::ValueEnum;
use serde::Serialize;
use thegn_core::sandbox::{self, Backend, ContainerInfo, oci_runtime_prefix};
use thegn_core::sandbox_manage::{ControlOp, OwnedContainer, mgmt_control_argv, mgmt_logs_argv};
use thegn_proc::{End, GroupState, Limits, Stream};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(15);
const LOG_TIMEOUT: Duration = Duration::from_secs(15);
const LOG_OUTPUT_CAP: usize = 256 * 1024;
const MAX_TAIL: u32 = 10_000;

/// The lifecycle verbs exposed by `sandbox ctl`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum Control {
    Stop,
    Start,
    Restart,
}

impl Control {
    fn core(self) -> ControlOp {
        match self {
            Self::Stop => ControlOp::Stop,
            Self::Start => ControlOp::Start,
            Self::Restart => ControlOp::Restart,
        }
    }
}

/// Stable machine-readable row for `sandbox ls --json`. Keep this DTO
/// explicit: [`ContainerInfo`] is an internal model and may gain rendering
/// fields without changing the CLI contract.
#[derive(Debug, Serialize, PartialEq, Eq)]
struct ContainerJson {
    name: String,
    image: String,
    status: String,
    owned: bool,
    backend: String,
    cpu: String,
    mem: String,
    net: String,
    containment: String,
    mounts: String,
}

impl From<&ContainerInfo> for ContainerJson {
    fn from(row: &ContainerInfo) -> Self {
        Self {
            name: row.name.clone(),
            image: row.image.clone(),
            status: row.status.clone(),
            owned: row.ours,
            backend: row.backend.clone(),
            cpu: row.cpu.clone(),
            mem: row.mem.clone(),
            net: row.net.clone(),
            containment: row.containment.clone(),
            mounts: row.mounts.clone(),
        }
    }
}

/// List the running local containers. No runtime is a valid empty result.
pub fn list(json: bool, stats: bool) -> Result<()> {
    let rows = list_with(stats, |with_stats| {
        if with_stats {
            sandbox::running_containers_with_stats()
        } else {
            sandbox::running_containers()
        }
    });
    if json {
        let output: Vec<_> = rows.iter().map(ContainerJson::from).collect();
        super::emit_json(&output)
    } else {
        thegn_core::out!("{}", format_listing(&rows, stats));
        Ok(())
    }
}

/// Control an owned container. The ownership claim happens before the
/// confirmation or any runtime command, so a foreign name is a hard error.
pub fn ctl(op: Control, name: &str, yes: bool) -> Result<()> {
    ctl_with(
        op,
        name,
        yes,
        std::io::IsTerminal::is_terminal(&std::io::stdin()),
        || control_plan(op, name),
        super::confirm,
        |argv| run_argv(argv, CONTROL_TIMEOUT, 0),
    )
}

fn ctl_with(
    op: Control,
    name: &str,
    yes: bool,
    has_tty: bool,
    plan: impl FnOnce() -> Result<Vec<(Backend, Vec<String>)>>,
    confirm: impl FnOnce(&str) -> bool,
    execute: impl FnMut(&[String]) -> CommandResult,
) -> Result<()> {
    if !yes {
        require_confirmation_tty(has_tty)?;
    }
    // Claim ownership and build the argv before asking: a foreign name is a
    // hard error, never a prompt the user can decline into a silent no-op.
    let plans = plan()?;
    if !yes && !confirm(&format!("{} {}?", op.core().label(), name)) {
        thegn_core::outln!("aborted");
        return Ok(());
    }
    execute_plans(
        plans,
        &format!("could not {} {name}", op.core().label()),
        execute,
    )?;
    thegn_core::outln!("{} {}", op.core().label(), name);
    Ok(())
}

/// Without a TTY the prompt would read EOF as "no" and exit 0 having done
/// nothing, so a script that forgot `--yes` would never learn its stop or
/// restart was skipped. Refuse instead, like `sandbox prune`.
fn require_confirmation_tty(has_tty: bool) -> Result<()> {
    if !has_tty {
        return Err(crate::public_refusal(
            "refusing to control a container without a TTY — pass --yes to confirm",
        ));
    }
    Ok(())
}

/// Print a bounded, non-following log tail for an owned container.
pub fn logs(name: &str, tail: u32) -> Result<()> {
    if !(1..=MAX_TAIL).contains(&tail) {
        bail!("--tail must be between 1 and {MAX_TAIL}");
    }
    let plans = logs_plan(name, tail)?;
    let result = execute_plans(plans, &format!("could not read logs for {name}"), |argv| {
        run_argv(argv, LOG_TIMEOUT, LOG_OUTPUT_CAP)
    })?;
    let mut stdout = std::io::stdout().lock();
    if let Err(error) = stdout.write_all(render_log_stream(&result.stdout).as_bytes()) {
        tracing::debug!(%error, "container logs stdout closed");
    }
    if let Err(error) = stdout.flush() {
        tracing::debug!(%error, "container logs stdout flush failed");
    }
    let mut stderr = std::io::stderr().lock();
    if let Err(error) = stderr.write_all(render_log_stream(&result.stderr).as_bytes()) {
        tracing::debug!(%error, "container logs stderr closed");
    }
    Ok(())
}

/// Render container log bytes for the terminal: logs come from an untrusted
/// container process, so neutralise controls, DEL, C1, and bidi/invisible
/// formatting while preserving line breaks and tabs.
fn render_log_stream(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    thegn_core::ci_log::inert_controls(&text).into_owned()
}

/// The core listing seam is deliberately passed in, just like
/// `running_containers_with`: formatter and JSON tests never need an OCI
/// runtime.
fn list_with(
    with_stats: bool,
    discover: impl FnOnce(bool) -> Vec<ContainerInfo>,
) -> Vec<ContainerInfo> {
    let mut rows = discover(with_stats);
    rows.sort_by(|left, right| {
        (!left.ours, left.name.as_str(), left.backend.as_str()).cmp(&(
            !right.ours,
            right.name.as_str(),
            right.backend.as_str(),
        ))
    });
    rows
}

/// Render the human table as a pure string so its layout is regression-tested
/// without capturing process stdout.
fn format_listing(rows: &[ContainerInfo], with_stats: bool) -> String {
    let mut output = String::new();
    if with_stats {
        output.push_str("NAME\tBACKEND\tSTATUS\tIMAGE\tCPU\tMEM\tNET\n");
    } else {
        output.push_str("NAME\tBACKEND\tSTATUS\tIMAGE\n");
    }
    for row in rows {
        if with_stats {
            writeln!(
                output,
                "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                row.name, row.backend, row.status, row.image, row.cpu, row.mem, row.net
            )
            .expect("writing a String cannot fail");
        } else {
            writeln!(
                output,
                "{}\t{}\t{}\t{}",
                row.name, row.backend, row.status, row.image
            )
            .expect("writing a String cannot fail");
        }
    }
    output
}

fn managed_backends() -> [Backend; 3] {
    [Backend::Podman, Backend::PodmanRootful, Backend::Docker]
}

fn control_plan(op: Control, name: &str) -> Result<Vec<(Backend, Vec<String>)>> {
    let Some(owned) = OwnedContainer::claim(name) else {
        bail!("refusing to control foreign container {name}");
    };
    let mut plans = Vec::new();
    for backend in managed_backends() {
        let Some(prefix) = oci_runtime_prefix(backend) else {
            continue;
        };
        let Some(subcommand) = mgmt_control_argv(backend, op.core(), &owned) else {
            continue;
        };
        let mut argv = prefix;
        argv.extend(subcommand);
        plans.push((backend, argv));
    }
    if plans.is_empty() {
        bail!("no local container runtime supports {}", op.core().label());
    }
    Ok(plans)
}

fn logs_plan(name: &str, tail: u32) -> Result<Vec<(Backend, Vec<String>)>> {
    let Some(owned) = OwnedContainer::claim(name) else {
        bail!("refusing to read logs from foreign container {name}");
    };
    let mut plans = Vec::new();
    for backend in managed_backends() {
        let Some(prefix) = oci_runtime_prefix(backend) else {
            continue;
        };
        let Some(subcommand) = mgmt_logs_argv(backend, &owned, tail) else {
            continue;
        };
        let mut argv = prefix;
        argv.extend(subcommand);
        plans.push((backend, argv));
    }
    if plans.is_empty() {
        bail!("no local container runtime supports logs");
    }
    Ok(plans)
}

struct CommandResult {
    success: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    message: String,
}

/// Execute the first backend plan that succeeds. The closure is the process
/// seam: tests can provide a hermetic runner, while production uses the
/// bounded `thegn_proc` implementation below.
fn execute_plans(
    plans: Vec<(Backend, Vec<String>)>,
    label: &str,
    mut execute: impl FnMut(&[String]) -> CommandResult,
) -> Result<CommandResult> {
    let mut errors = Vec::new();
    for (backend, argv) in plans {
        let result = execute(&argv);
        if result.success {
            return Ok(result);
        }
        errors.push(format!("{}: {}", backend.label(), result.message));
    }
    bail!("{label}: {}", errors.join("; "))
}

fn run_argv(argv: &[String], timeout: Duration, output_cap: usize) -> CommandResult {
    let Some((program, args)) = argv.split_first() else {
        return CommandResult {
            success: false,
            stdout: Vec::new(),
            stderr: Vec::new(),
            message: "empty command".into(),
        };
    };
    let mut command = std::process::Command::new(program);
    command.args(args);
    let stream = if output_cap == 0 {
        Stream::Null
    } else {
        Stream::Tail { cap: output_cap }
    };
    let limits = Limits {
        stdout: stream,
        stderr: if output_cap == 0 {
            Stream::Tail { cap: 4096 }
        } else {
            Stream::Tail { cap: output_cap }
        },
        kill_settle: Duration::from_millis(250),
        ..Limits::silent(timeout)
    };
    let run = thegn_proc::run(&mut command, &limits, &AtomicBool::new(false));
    let success = run.success() && run.group == GroupState::Drained;
    let stderr = run.stderr.bytes;
    let message = match run.end {
        End::Spawn(error) => format!("could not start: {error}"),
        End::TimedOut => "timed out".into(),
        _ if success => String::new(),
        _ => {
            let tail = String::from_utf8_lossy(&stderr);
            let tail = tail.trim();
            if tail.is_empty() {
                "runtime command failed".into()
            } else {
                format!("runtime command failed: {tail}")
            }
        }
    };
    CommandResult {
        success,
        stdout: run.stdout.bytes,
        stderr,
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    fn row(name: &str, ours: bool) -> ContainerInfo {
        ContainerInfo {
            name: name.into(),
            image: "alpine:latest".into(),
            status: "Up".into(),
            ours,
            backend: "docker".into(),
            cpu: "1%".into(),
            mem: "2MiB".into(),
            net: "3kB / 4kB".into(),
            containment: "worktree+caches".into(),
            mounts: String::new(),
        }
    }

    #[test]
    fn formatter_sorts_owned_rows_first() {
        let rows = list_with(false, |_| {
            vec![row("foreign", false), row("thegn-wt", true)]
        });
        let rendered = format_listing(&rows, false);
        assert!(rendered.find("thegn-wt").unwrap() < rendered.find("foreign").unwrap());
    }

    #[test]
    fn json_formatter_has_stable_fields_and_stats() {
        let json = ContainerJson::from(&row("thegn-wt", true));
        assert_eq!(json.name, "thegn-wt");
        assert_eq!(json.image, "alpine:latest");
        assert_eq!(json.status, "Up");
        assert!(json.owned);
        assert_eq!(json.backend, "docker");
        assert_eq!(json.cpu, "1%");
        assert_eq!(json.mem, "2MiB");
        assert_eq!(json.net, "3kB / 4kB");
        assert_eq!(json.containment, "worktree+caches");
        assert!(json.mounts.is_empty());
    }

    #[test]
    fn clap_parses_container_commands() {
        assert!(
            crate::Cli::try_parse_from(["thegn", "sandbox", "ls", "--json", "--stats"]).is_ok()
        );
        assert!(
            crate::Cli::try_parse_from(["thegn", "sandbox", "ctl", "restart", "thegn-wt", "--yes"])
                .is_ok()
        );
        assert!(
            crate::Cli::try_parse_from(["thegn", "sandbox", "logs", "thegn-wt", "--tail", "25"])
                .is_ok()
        );
        assert!(
            crate::Cli::try_parse_from(["thegn", "sandbox", "logs", "thegn-wt", "--tail", "0"])
                .is_err()
        );
    }

    #[test]
    fn foreign_container_is_rejected_before_control_argv() {
        let error = control_plan(Control::Stop, "postgres")
            .unwrap_err()
            .to_string();
        assert!(error.contains("foreign container"));
    }

    #[test]
    fn ctl_without_yes_or_tty_is_an_error_not_a_silent_abort() {
        let error = require_confirmation_tty(false).unwrap_err().to_string();
        assert!(error.contains("pass --yes"), "{error}");
        assert!(require_confirmation_tty(true).is_ok());
    }

    #[test]
    fn ctl_claims_ownership_before_prompting() {
        let error = ctl_with(
            Control::Stop,
            "postgres",
            false,
            true,
            || control_plan(Control::Stop, "postgres"),
            |_| -> bool { panic!("foreign name must fail before prompting") },
            |_| -> CommandResult { panic!("foreign name must not invoke a runtime") },
        )
        .unwrap_err();
        assert!(error.to_string().contains("foreign container"), "{error}");
    }

    #[test]
    fn ctl_without_yes_on_non_tty_renders_hint_without_running_runtime() {
        let mut planned = false;
        let mut invoked = false;
        let error = ctl_with(
            Control::Stop,
            "thegn-wt",
            false,
            false,
            || {
                planned = true;
                Ok(vec![(
                    Backend::Podman,
                    vec!["fake-runtime".into(), "stop".into()],
                )])
            },
            |_| panic!("non-TTY refusal must happen before prompting"),
            |_| {
                invoked = true;
                CommandResult {
                    success: true,
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                    message: String::new(),
                }
            },
        )
        .unwrap_err();
        let rendered = crate::user_error_message(&error);
        assert!(rendered.contains("pass --yes"), "{rendered}");
        assert!(!planned);
        assert!(!invoked);
    }

    #[test]
    fn logs_argv_is_bounded_and_non_following() {
        let plans = logs_plan("thegn-wt", 25).unwrap();
        assert!(plans.iter().all(|(_, argv)| !argv.contains(&"-f".into())));
        assert!(plans.iter().all(|(_, argv)| argv.contains(&"25".into())));
    }

    #[test]
    fn logs_neutralize_terminal_controls_and_keep_line_formatting() {
        let rendered = render_log_stream(
            b"ok\r\nline\ttwo\nhostile \x1b]52;c;SGVsbG8=\x07\x1b[31mred\n",
        );
        assert!(!rendered.contains('\u{1b}'), "{rendered:?}");
        assert!(!rendered.contains('\u{7}'), "{rendered:?}");
        assert!(
            rendered.contains("^[]52;c;SGVsbG8=\\u{7}^[[31mred"),
            "{rendered:?}"
        );
        assert!(rendered.contains("ok\r\nline\ttwo\n"), "{rendered:?}");
    }

    #[test]
    fn execution_uses_a_hermetic_runner_seam() {
        let plans = control_plan(Control::Stop, "thegn-wt").unwrap();
        let mut seen = Vec::new();
        let result = execute_plans(plans, "control failed", |argv| {
            seen.push(argv.to_vec());
            CommandResult {
                success: true,
                stdout: Vec::new(),
                stderr: Vec::new(),
                message: String::new(),
            }
        })
        .unwrap();
        assert!(result.success);
        assert_eq!(seen.len(), 1);
    }

    #[test]
    fn failed_control_keeps_bounded_runtime_stderr() {
        let result = run_argv(
            &[
                "sh".into(),
                "-c".into(),
                "printf 'no such container\\n' >&2; exit 1".into(),
            ],
            Duration::from_secs(5),
            0,
        );
        assert!(!result.success);
        assert_eq!(result.stderr, b"no such container\n");
        assert_eq!(result.message, "runtime command failed: no such container");
    }
}
