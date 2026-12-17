//! Preflight exec probe for OCI sandboxes — split out of the (ratchet-capped)
//! `sandbox.rs`.
//!
//! Podman/Docker are a two-step model: [`sandbox::ensure`](crate::sandbox::ensure)
//! creates and verifies a keep-alive container, then the interactive pane runs
//! `podman exec -it … /bin/sh -lc <shell>` into it. `ensure` proves the container
//! reached `RUNNING`, but it does **not** prove the *exec* path works — on some
//! hosts the container runs yet `exec` fails (e.g. a broken `--userns keep-id`
//! crun combination, an image without `/bin/sh`, a workdir the mount didn't
//! provide). When that happens the pane exits inside the fast-crash window and
//! silently disappears, the real error lost with it.
//!
//! [`preflight_exec`] closes that gap: after `ensure` succeeds we run the *same*
//! exec path with a trivial `true`, capturing stderr. The caller
//! (the host's `agent::prepare_sandbox_env`) turns a failure into a legible error — a hard
//! block for an explicit backend, or a visible fall-through to the next chain
//! entry (bwrap) for `auto`. Bwrap and `none` are no-ops (single-command
//! backends with nothing to exec into).

use crate::config::FileAccess;
use crate::sandbox::{PROBE_TIMEOUT, SandboxSpec, oci_prefix};

pub(crate) type PreflightRunner =
    dyn Fn(&[String]) -> Result<(bool, String), thegn_proc::ProcError>;

/// The exec argv the preflight probe runs. It mirrors the OCI arm of
/// `backend_enter_argv` exactly — same `oci_prefix` (so it targets the right
/// local/remote daemon), same `--workdir <worktree>` gated on file access, same
/// `<name> /bin/sh -lc <body>` shape — with two deliberate differences: the body
/// is a cheap probe (`true`, with optional mount sentinels) and there is no `-it`
/// (a capture probe has no controlling TTY). Wrapped through
/// the placement so a remote OCI target is probed on its own host.
#[cfg(test)]
pub(crate) fn preflight_exec_argv(spec: &SandboxSpec) -> Result<Vec<String>, String> {
    // Seam: the only fs touch. `mount_sentinels` is pure over `host_exists`, and
    // returns nothing when it cannot prove a failure — in which case the body is
    // the literal `true` this probe used before.
    let sentinels =
        crate::sandbox_mountcheck::mount_sentinels(spec, &|p| std::path::Path::new(p).exists());
    preflight_exec_argv_with(
        spec,
        &crate::sandbox_mountcheck::preflight_probe_body(&sentinels),
    )
}

/// [`preflight_exec_argv`] with the probe body chosen by the caller — the pure
/// half, so the argv shape is unit-tested without touching the filesystem.
#[cfg(test)]
pub(crate) fn preflight_exec_argv_with(
    spec: &SandboxSpec,
    body: &str,
) -> Result<Vec<String>, String> {
    preflight_exec_argv_with_container(spec, None, body)
}

pub(crate) fn preflight_exec_argv_with_container(
    spec: &SandboxSpec,
    container_id: Option<&str>,
    body: &str,
) -> Result<Vec<String>, String> {
    if let Some(compose) = spec
        .compose_spec()
        .filter(|compose| spec.backend.is_oci() && compose.has_service())
    {
        let workdir = (spec.file_access != FileAccess::None)
            .then(|| spec.worktree.to_string_lossy().into_owned());
        let target = crate::sandbox_compose::ComposeTarget::for_spec(spec)
            .map_err(|error| error.to_string())?;
        let argv = match container_id {
            Some(id) => crate::sandbox_compose::exec_container_argv(
                &target,
                id,
                workdir.as_deref(),
                body,
                false,
            ),
            None => crate::sandbox_compose::exec_argv(
                &target,
                &crate::sandbox_compose::project_for(spec),
                &compose,
                workdir.as_deref(),
                body,
                false,
            ),
        }
        .ok_or_else(|| "Compose service is missing".to_string())?;
        return Ok(spec.placement.control_argv(&argv));
    }
    let mut v = oci_prefix(spec);
    v.push("exec".into());
    // Match the pane: only pass --workdir when the worktree is actually mounted.
    if spec.file_access != FileAccess::None {
        v.push("--workdir".into());
        v.push(spec.worktree.to_string_lossy().into_owned());
    }
    v.push(spec.name.clone());
    v.extend(["/bin/sh".into(), "-lc".into(), body.to_string()]);
    Ok(spec.placement.control_argv(&v))
}

/// Verify the pane's exec path works before we spawn the (doomed) pane.
///
/// `Ok(())` when the exec probe succeeds — the real pane will too.
/// `Err(reason)` carries container/runtime stderr (trimmed) or the typed cause
/// of a spawn, timeout, output-limit, supervision, wait, or read failure. No-op
/// (`Ok`) for non-OCI backends, which have no container to exec into.
///
/// Subprocess seam (`cov_ignore`, like the rest of the sandbox runtime); the pure
/// argv builder above is unit-tested.
pub fn preflight_exec(spec: &SandboxSpec) -> Result<(), String> {
    preflight_exec_with_container(spec, None)
}

pub fn preflight_exec_with_container(
    spec: &SandboxSpec,
    container_id: Option<&str>,
) -> Result<(), String> {
    let sentinels = crate::sandbox_mountcheck::mount_sentinels(spec, &|path| {
        std::path::Path::new(path).exists()
    });
    let body = crate::sandbox_mountcheck::preflight_probe_body(&sentinels);
    preflight_exec_with_container_runner(
        spec,
        container_id,
        &|argv| output_stderr_with_timeout(argv, PROBE_TIMEOUT),
        &body,
    )
}

/// [`preflight_exec`] with an injected executor, allowing route and failure
/// behavior to be tested without a live container engine.
#[cfg(test)]
pub(crate) fn preflight_exec_with(spec: &SandboxSpec, run: &PreflightRunner) -> Result<(), String> {
    let sentinels = crate::sandbox_mountcheck::mount_sentinels(spec, &|path| {
        std::path::Path::new(path).exists()
    });
    let body = crate::sandbox_mountcheck::preflight_probe_body(&sentinels);
    preflight_exec_with_container_runner(spec, None, run, &body)
}

fn preflight_exec_with_container_runner(
    spec: &SandboxSpec,
    container_id: Option<&str>,
    run: &PreflightRunner,
    body: &str,
) -> Result<(), String> {
    if !spec.backend.is_oci() {
        return Ok(());
    }
    let argv = preflight_exec_argv_with_container(spec, container_id, body)?;
    match run(&argv) {
        Ok((true, _)) => Ok(()),
        Ok((false, stderr)) => {
            // A verified mount failure is its own class, with its own remedy.
            if let Some(missing) = crate::sandbox_mountcheck::parse_missing_sentinel(&stderr) {
                // MUST remove the container. Its binds were fixed at create, and
                // `sandbox::container_status` compares our own mount request to
                // the runtime's echo of it — so it will call this container
                // healthy forever. Leave it and the user widens the VM share,
                // relaunches, and lands in the SAME empty directory.
                let probe = crate::sandbox_mountcheck::MountProbe {
                    backend: spec.backend,
                    os: crate::sandbox_backend::host_os(),
                    file_access: spec.file_access,
                    // Canonicalized: on macOS `/tmp` and `/var` are symlinks into
                    // `/private`, which is what the VM actually shares, so the
                    // raw path yields the wrong share root in the remedy.
                    worktree: &canonical_worktree(spec),
                    missing,
                };
                let failure = crate::sandbox_mountcheck::mount_failure(&probe, &|b| {
                    crate::util::which_path(b).is_some()
                });
                if !spec
                    .compose_spec()
                    .is_some_and(|compose| compose.has_service())
                {
                    crate::sandbox::remove_container_best_effort(spec);
                }
                return Err(failure.one_line());
            }
            let msg = stderr.trim();
            if spec
                .compose_spec()
                .is_some_and(|compose| compose.has_service())
                && let Some(reason) = compose_exec_failure(msg)
            {
                return Err(reason);
            }
            Err(if msg.is_empty() {
                format!("exec probe failed for container '{}'", spec.name)
            } else {
                // Cap the surfaced text; a runtime can be verbose.
                format!(
                    "exec probe failed: {}",
                    msg.chars().take(400).collect::<String>()
                )
            })
        }
        Err(thegn_proc::ProcError::TimedOut) => Err(format!(
            "exec probe timed out after {}s for container '{}'",
            PROBE_TIMEOUT.as_secs(),
            spec.name
        )),
        Err(thegn_proc::ProcError::OutputLimit(_)) => Err(format!(
            "exec probe output exceeded its size limit for container '{}'",
            spec.name
        )),
        Err(error) => Err(format!(
            "exec probe could not run for container '{}': {error}",
            spec.name
        )),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ComposeExecFailure {
    ServiceNotFound,
    NoRunningContainer,
    ReplicaNotRunning,
}

impl ComposeExecFailure {
    fn message(self) -> &'static str {
        match self {
            Self::ServiceNotFound => "Compose preflight failed: service was not found",
            Self::NoRunningContainer => {
                "Compose preflight failed: service has no running container"
            }
            Self::ReplicaNotRunning => {
                "Compose preflight failed: replica 1 of the service is not running (thegn enters replica 1 of a scaled service; start the service or bring replica 1 back, e.g. `docker compose up -d <service>`)"
            }
        }
    }
}

fn classify_compose_exec_failure(stderr: &str) -> Option<ComposeExecFailure> {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("no such service") || lower.contains("no service found") {
        Some(ComposeExecFailure::ServiceNotFound)
    } else if lower.contains("is not running container #")
        || lower.contains("no such container")
        || lower.contains("no container with name or id")
    {
        Some(ComposeExecFailure::ReplicaNotRunning)
    } else if lower.contains("is not running")
        || lower.contains("no container found for")
        || lower.contains("service has no container")
    {
        Some(ComposeExecFailure::NoRunningContainer)
    } else {
        None
    }
}

fn compose_exec_failure(stderr: &str) -> Option<String> {
    classify_compose_exec_failure(stderr).map(|failure| failure.message().to_string())
}

/// Like `sandbox::output_with_timeout` but captures **stderr** (where a container
/// runtime writes its failure text) instead of stdout. Returns `(success, stderr)`
/// or a typed process error on spawn, timeout, output-limit, supervision, wait,
/// or read failure. The shared runner drains pipes while supervising; the probe
/// body may include mount checks and is not always just `true`.
fn output_stderr_with_timeout(
    argv: &[String],
    timeout: std::time::Duration,
) -> Result<(bool, String), thegn_proc::ProcError> {
    crate::sandbox::proc::run_bounded(
        argv,
        timeout,
        crate::sandbox::proc::Capture {
            stdout: None,
            stderr: Some(256 * 1024),
        },
    )
    .try_into_stderr()
}

/// The worktree path with symlinks resolved, for the remedy's share-root guess.
/// Falls back to the raw path when it cannot be resolved — a wrong-but-present
/// root is better than no remedy.
pub(crate) fn canonical_worktree(spec: &SandboxSpec) -> String {
    std::fs::canonicalize(&spec.worktree)
        .unwrap_or_else(|_| spec.worktree.clone())
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::{Backend, Mount};
    use std::path::PathBuf;

    /// Minimal local spec builder (sandbox.rs's own `spec()` helper is private to
    /// its test module, and sandbox.rs is at the file-size hard cap so we can't
    /// export a shared one — replicate the few fields we exercise here).
    fn base_spec(backend: Backend) -> SandboxSpec {
        SandboxSpec {
            backend,
            image: Some("img:latest".into()),
            worktree: PathBuf::from("/wt/feat"),
            mounts: vec![Mount {
                host: "/wt/feat".into(),
                dest: "/wt/feat".into(),
                ro: false,
                cache: false,
            }],
            file_access: FileAccess::Worktree,
            name: "thegn-repo-feat".into(),
            ..SandboxSpec::default()
        }
    }

    #[test]
    fn argv_matches_pane_exec_path() {
        let mut s = base_spec(Backend::Podman);
        s.worktree = std::path::PathBuf::from("/wt/feat");
        s.name = "thegn-repo-feat".into();
        let argv = preflight_exec_argv(&s).unwrap();
        // Same shape as the pane exec, but `true` and no `-it`.
        assert_eq!(argv[0], "podman");
        assert!(argv.contains(&"exec".to_string()));
        assert!(
            !argv.contains(&"-it".to_string()),
            "probe must not request a TTY"
        );
        assert!(argv.contains(&"--workdir".to_string()));
        assert!(argv.contains(&"/wt/feat".to_string()));
        assert!(argv.contains(&"thegn-repo-feat".to_string()));
        // `true` is the trailing command.
        assert_eq!(argv.last().map(String::as_str), Some("true"));
        let sh = argv.iter().position(|a| a == "/bin/sh").unwrap();
        assert_eq!(argv[sh + 1], "-lc");
        assert_eq!(argv[sh + 2], "true");
    }

    #[test]
    fn file_access_none_drops_workdir() {
        let mut s = base_spec(Backend::Podman);
        s.file_access = FileAccess::None;
        let argv = preflight_exec_argv(&s).unwrap();
        assert!(
            !argv.contains(&"--workdir".to_string()),
            "no worktree mount ⇒ no --workdir"
        );
        assert_eq!(argv.last().map(String::as_str), Some("true"));
    }

    #[test]
    fn targets_remote_daemon_connection() {
        let mut s = base_spec(Backend::Podman);
        s.oci_host = Some("ci-box".into());
        let argv = preflight_exec_argv(&s).unwrap();
        // oci_prefix injects the connection flag right after the binary.
        assert!(argv.contains(&"--connection".to_string()));
        assert!(argv.contains(&"ci-box".to_string()));
    }

    #[test]
    fn preflight_noop_for_non_oci_backends() {
        // No subprocess is spawned for bwrap/none — safe in the gated suite.
        assert_eq!(preflight_exec(&base_spec(Backend::Bwrap)), Ok(()));
        assert_eq!(preflight_exec(&base_spec(Backend::None)), Ok(()));
    }

    #[test]
    fn compose_preflight_routes_to_service_and_non_oci_never_routes_to_compose() {
        let compose = crate::sandbox_compose::ComposeSpec {
            files: vec!["compose.yml".into()],
            service: Some("worker".into()),
            run_services: Vec::new(),
        };
        let mut spec = base_spec(Backend::Docker);
        spec.compose = Some(compose.encode());
        let routed = preflight_exec_argv_with(&spec, "true").unwrap();
        let workdir = spec.worktree.to_string_lossy().into_owned();
        let pane_path = crate::sandbox_compose::exec_argv(
            &crate::sandbox_compose::ComposeTarget::for_spec(&spec).unwrap(),
            &crate::sandbox_compose::project_for(&spec),
            &compose,
            Some(&workdir),
            "true",
            false,
        )
        .unwrap();
        assert_eq!(routed, spec.placement.control_argv(&pane_path));
        let exec = routed.iter().position(|arg| arg == "exec").unwrap();
        assert!(routed[exec + 1..].iter().any(|arg| arg == "worker"));
        assert!(!routed.contains(&"-it".into()));

        spec.backend = Backend::Bwrap;
        let bwrap = preflight_exec_argv_with(&spec, "true").unwrap();
        assert_eq!(bwrap.first().map(String::as_str), Some("bwrap"));
        assert!(!bwrap.iter().any(|arg| arg == "compose"));
    }

    #[test]
    fn compose_preflight_pins_first_replica() {
        let compose = crate::sandbox_compose::ComposeSpec {
            files: vec!["compose.yml".into()],
            service: Some("worker".into()),
            run_services: Vec::new(),
        };
        let mut spec = base_spec(Backend::Docker);
        spec.compose = Some(compose.encode());
        let argv = preflight_exec_argv_with(&spec, "true").unwrap();
        let exec = argv.iter().position(|arg| arg == "exec").unwrap();
        assert_eq!(&argv[exec + 1..exec + 3], ["--index", "1"]);
        let service = argv.iter().position(|arg| arg == "worker").unwrap();
        assert!(service > exec + 2);
    }

    #[test]
    fn compose_preflight_runner_targets_service_not_container_name() {
        let compose = crate::sandbox_compose::ComposeSpec {
            files: vec!["compose.yml".into()],
            service: Some("app".into()),
            run_services: Vec::new(),
        };
        let mut spec = base_spec(Backend::Docker);
        spec.name = "thegn-x".into();
        spec.compose = Some(compose.encode());
        let observed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let runner_observed = std::sync::Arc::clone(&observed);
        let result = preflight_exec_with(&spec, &move |argv| {
            *runner_observed.lock().unwrap() = argv.to_vec();
            Ok((true, String::new()))
        });
        assert_eq!(result, Ok(()));
        let observed = observed.lock().unwrap();
        let exec = observed.iter().position(|arg| arg == "exec").unwrap();
        assert_eq!(observed[exec - 2].as_str(), "-p");
        let project = crate::sandbox_compose::project_for(&spec);
        assert_eq!(observed[exec - 1], project);
        assert_ne!(observed[exec - 1], spec.name);
        let after_exec = &observed[exec + 1..];
        assert!(!after_exec.iter().any(|arg| arg == "thegn-x"));
        assert_eq!(&after_exec[..2], ["--index", "1"]);
        let after_index = &after_exec[2..];
        let service_index = if after_index.first().is_some_and(|arg| arg == "--workdir") {
            2
        } else {
            0
        };
        assert_eq!(
            after_index.get(service_index).map(String::as_str),
            Some("app")
        );
    }

    #[test]
    fn unsupported_compose_preflight_refuses_before_runner() {
        let compose = crate::sandbox_compose::ComposeSpec {
            files: vec!["compose.yml".into()],
            service: Some("app".into()),
            run_services: Vec::new(),
        };
        let mut spec = base_spec(Backend::Apple);
        spec.compose = Some(compose.encode());
        let called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let runner_called = std::sync::Arc::clone(&called);
        let result = preflight_exec_with(&spec, &move |_| {
            runner_called.store(true, std::sync::atomic::Ordering::Relaxed);
            Ok((true, String::new()))
        });
        assert!(
            result
                .unwrap_err()
                .contains("unsupported for backend 'apple'")
        );
        assert!(!called.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn compose_service_failures_are_classified() {
        assert_eq!(
            compose_exec_failure("no such service: api"),
            Some("Compose preflight failed: service was not found".into())
        );
        assert_eq!(
            compose_exec_failure("service \"api\" is not running"),
            Some("Compose preflight failed: service has no running container".into())
        );
        assert_eq!(compose_exec_failure("permission denied"), None);

        let stderr = "no service found: api";
        assert_eq!(
            classify_compose_exec_failure(stderr),
            Some(ComposeExecFailure::ServiceNotFound),
            "producer output should retain the service-not-found classification: {stderr}"
        );
        assert_eq!(
            classify_compose_exec_failure("no such service: api"),
            Some(ComposeExecFailure::ServiceNotFound),
            "the alternate service-not-found producer output should have a typed classification"
        );
        for stderr in [
            "service \"api\" is not running",
            "no container found for service api",
            "service has no container",
        ] {
            assert_eq!(
                classify_compose_exec_failure(stderr),
                Some(ComposeExecFailure::NoRunningContainer),
                "producer output should retain the no-running-container classification: {stderr}"
            );
        }
    }

    #[test]
    fn compose_replica_one_missing_is_its_own_outcome() {
        for stderr in [
            "service \"app\" is not running container #1",
            "Error: no container with name or ID \"proj_app_1\" found: no such container",
            "Error: No such container: proj-app-1",
        ] {
            assert_eq!(
                classify_compose_exec_failure(stderr),
                Some(ComposeExecFailure::ReplicaNotRunning),
                "missing replica 1 producer output should have its own outcome: {stderr}"
            );
        }
        assert!(
            ComposeExecFailure::ReplicaNotRunning
                .message()
                .contains("replica 1")
        );
    }

    #[test]
    fn compose_preflight_surfaces_the_replica_outcome_through_the_runner() {
        let compose = crate::sandbox_compose::ComposeSpec {
            files: vec!["compose.yml".into()],
            service: Some("app".into()),
            run_services: Vec::new(),
        };
        let mut spec = base_spec(Backend::Docker);
        spec.name = "thegn-x".into();
        spec.compose = Some(compose.encode());
        let result = preflight_exec_with(&spec, &|_argv| {
            Ok((
                false,
                "service \"app\" is not running container #1\n".into(),
            ))
        });

        assert!(result.unwrap_err().contains("replica 1"));
    }

    #[test]
    fn preflight_output_limit_remains_a_fail_closed_refusal() {
        let mut spec = base_spec(Backend::Docker);
        spec.name = "thegn-x".into();
        let result = preflight_exec_with(&spec, &|_argv| {
            Err(thegn_proc::ProcError::OutputLimit(
                thegn_proc::Which::Stderr,
            ))
        });

        assert!(
            result
                .unwrap_err()
                .contains("output exceeded its size limit")
        );
    }
}
