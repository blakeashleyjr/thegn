//! Dispatch for Containers-tab row actions (the monitor overlay can't reach the
//! session/panes or spawn a subprocess itself, so it hands the loop a
//! [`ContainerRequest`] and this module carries it out).
//!
//! Lifecycle ops (stop/restart/remove) run on a background thread with a bounded
//! wait — never on the event loop — and report their outcome through a process
//! queue the loop drains into the monitor footer (`drain_results`). Shell-in and
//! logs open a pane from structured argv via `open_argv_pane` (no shell
//! string), and synchronous spawn or split failures are reported in the footer.
//!
//! Ownership is re-checked at the seam: the argv is built only from an
//! [`OwnedContainer`] witness, so a
//! request naming a container thegn does not own produces no command at all.

use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crate::actions::open_argv_pane;
use crate::compositor::Rect;
use crate::monitor::{ContainerReqKind, ContainerRequest};
use crate::panes::Panes;
use crate::session::Session;
use termwiz::terminal::TerminalWaker;
use thegn_core::config::Config;
use thegn_core::sandbox::{Backend, oci_runtime_prefix};
use thegn_core::sandbox_manage::{ControlOp, OwnedContainer, mgmt_control_argv};
use thegn_proc::{End, GroupState, Leader, Limits};

/// Bounded wait for a lifecycle subprocess. A wedged runtime must not pin the
/// worker thread forever.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(15);
/// Log tail depth for the logs pane.
const LOG_TAIL: u32 = 500;

/// The outcome of a completed lifecycle op, queued for the loop to surface.
#[derive(Debug, Clone)]
pub struct ActionOutcome {
    pub ok: bool,
    pub message: String,
}

fn results() -> &'static Mutex<Vec<ActionOutcome>> {
    static Q: OnceLock<Mutex<Vec<ActionOutcome>>> = OnceLock::new();
    Q.get_or_init(|| Mutex::new(Vec::new()))
}

/// Drain the completed-action outcomes for the loop to show (empty = nothing).
pub fn drain_results() -> Vec<ActionOutcome> {
    results()
        .lock()
        .map(|mut g| std::mem::take(&mut *g))
        .unwrap_or_default()
}

/// Map a `ContainerInfo.backend` label back to a runtime backend.
fn backend_of(label: &str) -> Option<Backend> {
    match label {
        "docker" => Some(Backend::Docker),
        "podman" => Some(Backend::Podman),
        "podman-rootful" => Some(Backend::PodmanRootful),
        "smolvm" | "smolmachines" | "smol" => Some(Backend::Smol),
        "apple" => Some(Backend::Apple),
        _ => None,
    }
}

/// Carry out a row action. Returns an immediate notice for the monitor footer
/// (the confirmation that the request was accepted); lifecycle results arrive
/// later via [`drain_results`].
/// The result of a dispatch: a footer notice, and whether a pane was opened (so
/// the loop can relayout + focus the center).
pub struct Dispatched {
    pub notice: String,
    pub opened_pane: bool,
}

pub fn dispatch(
    req: ContainerRequest,
    remote: bool,
    cfg: &Config,
    session: &mut Session,
    panes: &mut Panes,
    center: Rect,
    waker: &TerminalWaker,
) -> Dispatched {
    let notice = |s: String| Dispatched {
        notice: s,
        opened_pane: false,
    };
    if remote {
        return notice("remote monitor container actions are not available".into());
    }
    // Structural ownership: a foreign name yields no witness, so nothing runs.
    let Some(owned) = OwnedContainer::claim(&req.name) else {
        return notice(format!("{} is not a thegn-owned container", req.name));
    };
    let Some(backend) = backend_of(&req.backend) else {
        return notice(format!("no management verbs for backend {}", req.backend));
    };
    // OCI backends only (docker/podman) carry management verbs; the prefix is
    // their invocation (`podman`, `sudo -n podman`, `docker`).
    let Some(prefix) = oci_runtime_prefix(backend) else {
        return notice(format!("no management verbs for backend {}", req.backend));
    };

    match req.kind {
        ContainerReqKind::Stop | ContainerReqKind::Restart | ContainerReqKind::Remove => {
            let op = lifecycle_op(&req);
            let Some(sub) = mgmt_control_argv(backend, op, &owned) else {
                return notice(format!("{} does not support {}", req.backend, op.label()));
            };
            let mut argv = prefix;
            argv.extend(sub);
            let label = format!("{} {}", op.label(), owned.name());
            spawn_control(argv, label.clone(), waker.clone());
            notice(format!("{label}…"))
        }
        ContainerReqKind::Logs | ContainerReqKind::Shell => {
            let focused = session
                .active_tab()
                .map(|tab| tab.focused_pane)
                .unwrap_or(0);
            let (verb, argv) = pane_argv(req.kind, prefix, &owned);
            let label = format!("{verb}: {}", owned.name());
            // Structured argv straight to the PTY as defense in depth. The
            // normal UI caller also checks exact name/backend ownership; a
            // synchronous spawn/split failure is reported instead of claiming
            // the monitor opened a pane that never appeared.
            if open_argv_pane(session, panes, focused, &argv, active_cwd(cfg), center) {
                Dispatched {
                    notice: label,
                    opened_pane: true,
                }
            } else {
                notice(format!("{label} could not open a pane"))
            }
        }
    }
}

fn lifecycle_op(req: &ContainerRequest) -> ControlOp {
    match req.kind {
        ContainerReqKind::Stop => ControlOp::Stop,
        ContainerReqKind::Restart => ControlOp::Restart,
        ContainerReqKind::Remove if req.running => ControlOp::RemoveForce,
        ContainerReqKind::Remove => ControlOp::Remove,
        ContainerReqKind::Logs | ContainerReqKind::Shell => unreachable!(),
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::lifecycle_op;
    use crate::monitor::{ContainerReqKind, ContainerRequest};
    use thegn_core::sandbox::Backend;
    use thegn_core::sandbox_manage::{ControlOp, OwnedContainer, mgmt_control_argv};

    #[test]
    fn remove_request_running_state_selects_nonforcing_or_force_argv() {
        let owned = OwnedContainer::claim("thegn-test").unwrap();
        for (running, op, expected) in [
            (false, ControlOp::Remove, vec!["rm", "thegn-test"]),
            (true, ControlOp::RemoveForce, vec!["rm", "-f", "thegn-test"]),
        ] {
            let req = ContainerRequest {
                kind: ContainerReqKind::Remove,
                name: "thegn-test".into(),
                backend: "podman".into(),
                running,
            };
            assert_eq!(lifecycle_op(&req), op);
            assert_eq!(
                mgmt_control_argv(Backend::Podman, lifecycle_op(&req), &owned).unwrap(),
                expected
            );
        }
    }
}

/// The argv for a pane-backed row action (`logs` follow-tail or `shell`-in),
/// with its footer verb. Lifecycle kinds never reach here.
fn pane_argv(
    kind: ContainerReqKind,
    mut argv: Vec<String>,
    owned: &OwnedContainer,
) -> (&'static str, Vec<String>) {
    if matches!(kind, ContainerReqKind::Shell) {
        argv.extend([
            "exec".into(),
            "-it".into(),
            owned.name().to_string(),
            "/bin/sh".into(),
        ]);
        ("shell", argv)
    } else {
        // A follow-tail into a pane (the log viewer path). `-f` on top of the
        // bounded tail so the pane keeps streaming.
        argv.extend([
            "logs".into(),
            "-f".into(),
            "--tail".into(),
            LOG_TAIL.to_string(),
            owned.name().to_string(),
        ]);
        ("logs", argv)
    }
}

/// A pane opened for shell-in/logs starts at the worktrees dir — a neutral,
/// always-present cwd (the command targets a container, not a path).
fn active_cwd(_cfg: &Config) -> Option<&std::path::Path> {
    None
}

/// Run a lifecycle argv on a background thread with a bounded wait, and queue
/// the outcome for the loop.
fn spawn_control(argv: Vec<String>, label: String, waker: TerminalWaker) {
    thegn_core::thread_name::spawn_named("thegn-mon-ctl", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
        let outcome = run_control(&argv, CONTROL_TIMEOUT - Duration::from_millis(250), &label);
        if !outcome.ok {
            tracing::warn!(target: "thegn::sandbox", "container action: {}", outcome.message);
        }
        if let Ok(mut g) = results().lock() {
            g.push(outcome);
        }
        // Wake the loop to drain the queue and (in ~5s) re-list the containers.
        let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
    });
}

fn describe(run: &thegn_proc::Run, label: &str) -> ActionOutcome {
    let message = match &run.end {
        End::Spawn(error) => format!("{label} could not start: {error}"),
        End::TimedOut => format!("{label} timed out"),
        End::LeaderExited if run.group == GroupState::Survivors => {
            format!("{label} did not settle")
        }
        End::LeaderExited if run.success() && run.group != GroupState::Survivors => {
            format!("{label} ✓")
        }
        End::LeaderExited if matches!(&run.leader, Leader::Reaped(_)) => {
            format!("{label} failed")
        }
        _ => format!("{label} did not settle"),
    };
    ActionOutcome {
        ok: run.success() && run.group != GroupState::Survivors,
        message,
    }
}

fn run_control(argv: &[String], timeout: Duration, label: &str) -> ActionOutcome {
    let Some((bin, rest)) = argv.split_first() else {
        return ActionOutcome {
            ok: false,
            message: format!("{label} could not start: empty command"),
        };
    };
    let mut command = std::process::Command::new(bin);
    command.args(rest);
    let limits = Limits {
        kill_settle: Duration::from_millis(250),
        ..Limits::silent(timeout)
    };
    let run = thegn_proc::run(
        &mut command,
        &limits,
        &std::sync::atomic::AtomicBool::new(false),
    );
    describe(&run, label)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn backend_of_maps_smolvm_and_legacy_labels() {
        for label in ["smolvm", "smolmachines", "smol"] {
            assert_eq!(backend_of(label), Some(Backend::Smol), "{label}");
        }
        assert_eq!(backend_of("docker"), Some(Backend::Docker));
        assert_eq!(backend_of("bogus"), None);
    }

    #[test]
    fn pane_actions_build_structured_argv_without_a_shell() {
        let owned = OwnedContainer::claim("thegn-a;touch x").expect("owned prefix");
        let prefix = vec!["sudo".to_string(), "-n".into(), "podman".into()];
        let (verb, shell) = pane_argv(ContainerReqKind::Shell, prefix.clone(), &owned);
        assert_eq!(verb, "shell");
        assert_eq!(
            shell,
            [
                "sudo",
                "-n",
                "podman",
                "exec",
                "-it",
                "thegn-a;touch x",
                "/bin/sh"
            ]
        );
        let (verb, logs) = pane_argv(ContainerReqKind::Logs, prefix, &owned);
        assert_eq!(verb, "logs");
        assert_eq!(
            logs,
            [
                "sudo",
                "-n",
                "podman",
                "logs",
                "-f",
                "--tail",
                "500",
                "thegn-a;touch x"
            ]
        );
    }

    #[test]
    fn pane_dispatch_passes_argv_to_spawn_and_cleans_up_on_split_failure() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let mut session = Session::default();
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let mut panes = Panes::new(tx);
        let spawned = std::sync::Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        for (kind, expected) in [
            (
                ContainerReqKind::Logs,
                ["docker", "logs", "-f", "--tail", "500", "thegn-test"].to_vec(),
            ),
            (
                ContainerReqKind::Shell,
                ["docker", "exec", "-it", "thegn-test", "/bin/sh"].to_vec(),
            ),
        ] {
            let spawned_argv = spawned.clone();
            panes.set_test_argv_spawn(move |panes, argv, _cwd, _center| {
                spawned_argv.lock().unwrap().push(argv.to_vec());
                let id = 7;
                panes.insert_test_pane(id);
                Ok(id)
            });
            let dispatched = dispatch(
                ContainerRequest {
                    kind,
                    name: "thegn-test".into(),
                    backend: "docker".into(),
                    running: true,
                },
                false,
                &Config::default(),
                &mut session,
                &mut panes,
                Rect::full(80, 24),
                &waker,
            );
            assert!(!dispatched.opened_pane, "{kind:?}");
            assert!(
                dispatched.notice.contains("could not open"),
                "{kind:?}: {}",
                dispatched.notice
            );
            let captured = spawned
                .lock()
                .unwrap()
                .last()
                .cloned()
                .expect("pane spawn hook captured argv");
            let actual = captured.iter().map(String::as_str).collect::<Vec<_>>();
            assert_eq!(actual, expected, "{kind:?} argv at pane spawn boundary");
            assert!(panes.table.is_empty(), "split failure removes test pane");
        }
    }

    #[test]
    fn missing_runtime_reports_could_not_start_not_timeout() {
        let result = run_control(
            &["/no/such/runtime".into()],
            Duration::from_secs(1),
            "stop x",
        );
        assert!(!result.ok);
        assert!(result.message.contains("could not start"));
        assert!(!result.message.contains("timed out"));
    }

    #[test]
    fn control_reports_exit_and_timeout_outcomes() {
        if !Path::new("/bin/sh").exists() {
            return;
        }
        let failed = run_control(
            &["/bin/sh".into(), "-c".into(), "exit 2".into()],
            Duration::from_secs(1),
            "stop x",
        );
        assert!(!failed.ok);
        assert!(failed.message.contains("failed"));

        let timed_out = run_control(
            &["/bin/sh".into(), "-c".into(), "sleep 5".into()],
            Duration::from_millis(200),
            "stop x",
        );
        assert!(!timed_out.ok);
        assert!(timed_out.message.contains("timed out"));

        let succeeded = run_control(
            &["/bin/sh".into(), "-c".into(), "exit 0".into()],
            Duration::from_secs(1),
            "stop x",
        );
        assert!(succeeded.ok);
    }

    #[test]
    fn remote_owned_container_rows_cannot_dispatch_any_monitor_action() {
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let mut session = Session::default();
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let mut panes = Panes::new(tx);
        for kind in [
            ContainerReqKind::Stop,
            ContainerReqKind::Restart,
            ContainerReqKind::Remove,
            ContainerReqKind::Logs,
            ContainerReqKind::Shell,
        ] {
            let dispatched = dispatch(
                ContainerRequest {
                    kind,
                    name: "thegn-test".into(),
                    backend: "docker".into(),
                    running: true,
                },
                true,
                &Config::default(),
                &mut session,
                &mut panes,
                Rect::full(80, 24),
                &waker,
            );
            assert!(!dispatched.opened_pane, "{kind:?}");
            assert!(dispatched.notice.contains("remote"), "{kind:?}");
        }
        assert!(session.active_tab().is_none());
    }
}
