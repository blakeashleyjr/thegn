//! Docker Compose sandboxes — split out of the (ratchet-capped) `sandbox.rs`.
//!
//! A devcontainer `dockerComposeFile` + `service` needs more than the single
//! file path the legacy `[sandbox] compose` string carried: the file list, the
//! service to attach a pane to, and any extra `runServices`. Rather than grow
//! `SandboxConfig` with new fields (the config god-file is at its ratchet
//! ceiling), we **pack** that structure into the existing `compose: Option<String>`
//! field with control-character separators that never appear in paths, and
//! decode it here. A plain path (no separators) still decodes as a single-file,
//! no-service compose — so pre-existing `[sandbox] compose = "docker-compose.yml"`
//! configs are unchanged.
//!
//! With a `service`, the pane enters the container via `docker compose exec
//! <service>` (no container-name guessing), and `ensure` brings the project up
//! with `up -d <service> <runServices…>`. The argv builders are pure + tested;
//! only the callers run subprocesses.

use crate::placement::Placement;
use crate::sandbox::{Backend, SandboxSpec, oci_prefix, oci_prefix_for};
use crate::sandbox_manage::{OWNED_LABEL, OWNER_LABEL_KEY, owner_identity};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Maximum time allowed for `docker compose up`, including any pull it triggers.
pub(crate) const COMPOSE_UP_TIMEOUT: Duration = Duration::from_secs(150);
/// Maximum time allowed to verify that Compose reports a running service.
pub(crate) const COMPOSE_PS_TIMEOUT: Duration = Duration::from_secs(5);
/// Effective Compose inspection is optional, but must not delay launch for long.
pub(crate) const COMPOSE_CONFIG_TIMEOUT: Duration = Duration::from_secs(15);
const COMPOSE_CONFIG_STDOUT_LIMIT: usize = 1024 * 1024;
const COMPOSE_CONFIG_STDERR_LIMIT: usize = 16 * 1024;
/// Compose's default stop grace exceeds the ordinary five-second control probe.
pub(crate) const COMPOSE_DOWN_TIMEOUT: Duration = Duration::from_secs(30);

/// Build `compose -p <project> down --remove-orphans` for supported engines.
pub(crate) fn down_argv_for(
    backend: Backend,
    oci_host: Option<&str>,
    project: &str,
) -> Option<Vec<String>> {
    if !matches!(
        backend,
        Backend::Docker | Backend::Podman | Backend::PodmanRootful
    ) {
        return None;
    }
    let mut argv = oci_prefix_for(backend, oci_host);
    argv.extend([
        "compose".into(),
        "-p".into(),
        project.into(),
        "down".into(),
        "--remove-orphans".into(),
    ]);
    Some(argv)
}

/// Compose projects add a path-specific suffix to the already path-bound OCI
/// name so service resources remain distinct from containers in other worktrees.
pub(crate) fn hashed_project_name(name: &str, worktree: &Path) -> String {
    let suffix = worktree.to_str().map_or_else(
        || crate::sandbox::worktree_name_token_for_path(worktree),
        |worktree| crate::util::short_hash(worktree, 6),
    );
    format!("{name}-{suffix}")
}

fn adoption_record_path(state_home: &Path, name: &str, worktree: &Path) -> PathBuf {
    state_home
        .join("thegn/compose-projects")
        .join(format!("{}.adopted", hashed_project_name(name, worktree)))
}

fn adoption_record_matches(path: &Path, legacy_name: &str) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => {
            std::fs::read_to_string(path).is_ok_and(|body| body.trim() == legacy_name)
        }
        _ => false,
    }
}

fn adoption_record_exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

pub(crate) fn project_for_in(state_home: &Path, spec: &SandboxSpec) -> String {
    let path = adoption_record_path(state_home, &spec.name, &spec.worktree);
    if adoption_record_matches(&path, &spec.name) {
        spec.name.clone()
    } else {
        hashed_project_name(&spec.name, &spec.worktree)
    }
}

pub(crate) fn project_for(spec: &SandboxSpec) -> String {
    project_for_in(&crate::util::xdg_state_home(), spec)
}

/// True when a Compose working directory belongs to this worktree, using path
/// components so similarly slugified sibling paths cannot adopt one another.
pub(crate) fn legacy_owned_by(stdout: &str, worktree: &Path) -> bool {
    stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .any(|line| {
            let path = Path::new(line);
            path.is_absolute() && path.starts_with(worktree)
        })
}

fn write_adoption_record(state_home: &Path, spec: &SandboxSpec) -> std::io::Result<()> {
    let directory =
        crate::fsperm::ensure_private_dir_beneath(state_home, Path::new("thegn/compose-projects"))?;
    directory.write_owner_only_atomic(
        &format!(
            "{}.adopted",
            hashed_project_name(&spec.name, &spec.worktree)
        ),
        spec.name.as_bytes(),
    )?;
    Ok(())
}

pub(crate) fn resolve_project_with(
    state_home: &Path,
    spec: &SandboxSpec,
    target: &ComposeTarget,
    runner: impl Fn(&[String]) -> Option<(bool, String)>,
) -> String {
    let hashed = hashed_project_name(&spec.name, &spec.worktree);
    let record = adoption_record_path(state_home, &spec.name, &spec.worktree);
    if adoption_record_exists(&record) {
        return if adoption_record_matches(&record, &spec.name) {
            spec.name.clone()
        } else {
            hashed
        };
    }

    let mut ps = crate::sandbox::oci_prefix(spec);
    ps.extend([
        "ps".into(),
        "-a".into(),
        "--filter".into(),
        format!("label=com.docker.compose.project={}", spec.name),
        "--format".into(),
        "{{.Names}}".into(),
    ]);
    let Some((true, names)) = runner(&target.control_argv(&ps)) else {
        tracing::info!(target: "thegn::sandbox", "unable to probe legacy Compose project; using hashed project name");
        return hashed;
    };
    let names = names
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    if names.is_empty() {
        return hashed;
    }
    let mut inspect = crate::sandbox::oci_prefix(spec);
    inspect.extend([
        "inspect".into(),
        "--format".into(),
        "{{index .Config.Labels \"com.docker.compose.project.working_dir\"}}".into(),
    ]);
    inspect.extend(names.into_iter().map(str::to_owned));
    let Some((true, working_dirs)) = runner(&target.control_argv(&inspect)) else {
        tracing::info!(target: "thegn::sandbox", "unable to inspect legacy Compose project; using hashed project name");
        return hashed;
    };
    if legacy_owned_by(&working_dirs, &spec.worktree) {
        match write_adoption_record(state_home, spec) {
            Ok(()) => spec.name.clone(),
            Err(error) => {
                tracing::info!(target: "thegn::sandbox", %error, "unable to record adopted Compose project; using hashed project name");
                hashed
            }
        }
    } else {
        hashed
    }
}

fn probe_project(state_home: &Path, spec: &SandboxSpec, target: &ComposeTarget) -> String {
    use crate::sandbox::proc::{Capture, run_bounded};

    resolve_project_with(state_home, spec, target, |argv| {
        run_bounded(
            argv,
            COMPOSE_PS_TIMEOUT,
            Capture {
                stdout: Some(16 * 1024),
                stderr: Some(4096),
            },
        )
        .into_stdout()
        .ok()
    })
}

#[cfg(test)]
pub(crate) fn teardown_projects_in(state_home: &Path, worktree: &Path) -> Vec<String> {
    let name = crate::sandbox::container_name_for_path(worktree);
    let mut projects = teardown_projects_for(state_home, &name, &[worktree]);
    for project in registered_projects_in(state_home, worktree) {
        if !projects.contains(&project) {
            projects.push(project);
        }
    }
    projects
}

const REGISTERED_PROJECT_RECORD_LIMIT: u64 = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RegisteredProject {
    pub(crate) project: String,
    pub(crate) backend: Backend,
    pub(crate) oci_host: Option<String>,
    file_name: String,
}

fn project_record_prefix(worktree: &Path) -> String {
    format!(
        "profile-projects-{}-",
        crate::util::short_hash(&worktree.to_string_lossy(), 16)
    )
}

fn project_record_name(
    worktree: &Path,
    project: &str,
    backend: Backend,
    oci_host: Option<&str>,
) -> String {
    let route = format!("{}\0{}", backend.label(), oci_host.unwrap_or_default());
    format!(
        "{}{project}-{}.record",
        project_record_prefix(worktree),
        crate::util::short_hash(&route, 16)
    )
}

pub(crate) fn register_project(
    state_home: &Path,
    project: &str,
    worktree: &Path,
    backend: Backend,
    oci_host: Option<&str>,
) -> anyhow::Result<()> {
    let directory =
        crate::fsperm::ensure_private_dir_beneath(state_home, Path::new("thegn/compose-projects"))?;
    let record = serde_json::json!({
        "worktree": worktree.to_string_lossy(),
        "backend": backend.label(),
        "oci_host": oci_host,
    });
    directory.write_owner_only_atomic(
        &project_record_name(worktree, project, backend, oci_host),
        &serde_json::to_vec(&record)?,
    )?;
    Ok(())
}

pub(crate) fn registered_project_records(
    state_home: &Path,
    worktree: &Path,
) -> Vec<RegisteredProject> {
    let Ok(directory) =
        crate::fsperm::ensure_private_dir_beneath(state_home, Path::new("thegn/compose-projects"))
    else {
        return Vec::new();
    };
    let prefix = project_record_prefix(worktree);
    let Ok(entries) = std::fs::read_dir(directory.path()) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let file_name = entry.file_name();
            let file_name = file_name.to_str()?;
            let registered = file_name.strip_prefix(&prefix)?.strip_suffix(".record")?;
            let (project, route_hash) = registered.rsplit_once('-')?;
            if !project.starts_with(crate::sandbox::CONTAINER_PREFIX)
                || !project
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
                || route_hash.len() != 16
                || !route_hash
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
            {
                return None;
            }
            let Ok(Some(bytes)) =
                directory.read_regular(file_name, REGISTERED_PROJECT_RECORD_LIMIT)
            else {
                return None;
            };
            let Ok(record) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
                return None;
            };
            if record.get("worktree")?.as_str()? != worktree.to_string_lossy().as_ref() {
                return None;
            }
            let backend = Backend::parse(record.get("backend")?.as_str()?)?;
            if !matches!(
                backend,
                Backend::Docker | Backend::Podman | Backend::PodmanRootful
            ) {
                return None;
            }
            let oci_host = record
                .get("oci_host")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            if project_record_name(worktree, project, backend, oci_host.as_deref()).as_str()
                != file_name
            {
                return None;
            }
            Some(RegisteredProject {
                project: project.to_owned(),
                backend,
                oci_host,
                file_name: file_name.to_owned(),
            })
        })
        .collect()
}

#[cfg(test)]
fn registered_projects_in(state_home: &Path, worktree: &Path) -> Vec<String> {
    registered_project_records(state_home, worktree)
        .into_iter()
        .map(|record| record.project)
        .collect()
}

pub(crate) fn forget_registered_project_in(state_home: &Path, record: &RegisteredProject) {
    let Ok(directory) =
        crate::fsperm::ensure_private_dir_beneath(state_home, Path::new("thegn/compose-projects"))
    else {
        return;
    };
    if let Err(error) = directory.remove_file(&record.file_name) {
        tracing::debug!(
            target: "thegn::sandbox",
            %error,
            "unable to remove Compose project record"
        );
    }
}

/// Return hashed projects for each worktree, plus an adopted legacy project once.
pub(crate) fn teardown_projects_for(
    state_home: &Path,
    name: &str,
    worktrees: &[&Path],
) -> Vec<String> {
    let mut projects = Vec::new();
    let mut seen_worktrees = Vec::new();
    let mut adopted_legacy = false;
    for worktree in worktrees {
        if seen_worktrees.contains(worktree) {
            continue;
        }
        seen_worktrees.push(*worktree);
        let hashed = hashed_project_name(name, worktree);
        let record = adoption_record_path(state_home, name, worktree);
        adopted_legacy |= adoption_record_matches(&record, name);
        projects.push(hashed);
    }
    if adopted_legacy {
        projects.push(name.to_string());
    }
    projects
}

/// A bounded Compose startup or verification failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ComposeError {
    Unsupported {
        backend: &'static str,
    },
    Spawn,
    Supervise(thegn_proc::ProcError),
    Cancelled(thegn_proc::ProcError),
    Wait(thegn_proc::ProcError),
    Read(thegn_proc::ProcError),
    Timeout,
    Exit {
        code: Option<i32>,
        stderr: String,
        stderr_error: Option<thegn_proc::ProcError>,
    },
    OutputLimit,
    NotRunning,
}

impl fmt::Display for ComposeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported { backend } => {
                write!(f, "Compose is unsupported for backend '{backend}'")
            }
            Self::Spawn => write!(f, "unable to run Compose command"),
            Self::Supervise(error) => write!(f, "unable to supervise Compose command: {error}"),
            Self::Cancelled(error) => write!(f, "Compose command was cancelled: {error}"),
            Self::Wait(error) => write!(f, "unable to wait for Compose command: {error}"),
            Self::Read(error) => write!(f, "unable to read Compose output: {error}"),
            Self::Timeout => write!(f, "Compose command timed out"),
            Self::Exit {
                code,
                stderr,
                stderr_error,
            } => {
                write!(
                    f,
                    "Compose exited with status {code:?}: {:?}",
                    stderr.trim()
                )?;
                if let Some(error) = stderr_error {
                    write!(f, " (stderr capture failed: {error})")?;
                }
                Ok(())
            }
            Self::OutputLimit => write!(f, "Compose output exceeded its size limit"),
            Self::NotRunning => write!(f, "Compose started no running service"),
        }
    }
}

impl std::error::Error for ComposeError {}

fn compose_capture_failure(error: thegn_proc::ProcError) -> ComposeError {
    match error {
        thegn_proc::ProcError::OutputLimit(_) => ComposeError::OutputLimit,
        error @ thegn_proc::ProcError::Cancelled => ComposeError::Cancelled(error),
        error @ thegn_proc::ProcError::Read { .. } => ComposeError::Read(error),
        error => ComposeError::Wait(error),
    }
}

/// Host source in the effective Compose model reaches a path protected by thegn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposeBindRefusal {
    pub service: String,
    pub source: String,
    pub class: String,
}

impl fmt::Display for ComposeBindRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Compose service '{}' binds protected host path '{}' ({}); remove that bind. No per-repo opt-out exists.",
            self.service, self.source, self.class
        )
    }
}

impl std::error::Error for ComposeBindRefusal {}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnsureReport {
    pub compose_unverified: Option<String>,
    /// Full ID of the single running container attested for a service pane.
    /// `None` means the caller must not enter a Compose service by replica index.
    pub compose_container_id: Option<String>,
}

/// Report host-process isolation whenever Compose config could not be checked.
pub fn compose_reported_isolation(
    base: crate::capabilities::IsolationClass,
    report: &EnsureReport,
) -> crate::capabilities::IsolationClass {
    if report.compose_unverified.is_some() {
        crate::capabilities::IsolationClass::HostProcess
    } else {
        base
    }
}

#[derive(Debug, Clone, Default)]
pub struct ComposeGuard {
    pub protected: Vec<PathBuf>,
    classes: Vec<String>,
}

impl ComposeGuard {
    /// Local host paths Compose must not make reachable to a sandbox service.
    pub fn for_host(extra: &[PathBuf]) -> Self {
        Self::for_host_from(
            &crate::util::xdg_state_home(),
            std::env::var_os("HOME"),
            std::env::var_os("XDG_RUNTIME_DIR"),
            extra,
        )
    }

    fn for_host_from(
        state_home: &Path,
        home: Option<std::ffi::OsString>,
        runtime: Option<std::ffi::OsString>,
        extra: &[PathBuf],
    ) -> Self {
        // An empty variable is unset, as in `control_dirs_from`; otherwise
        // `"".join("thegn")` protects a cwd-relative `thegn` instead.
        let non_empty =
            |value: Option<std::ffi::OsString>| value.filter(|v| !v.is_empty()).map(PathBuf::from);
        let home = non_empty(home);
        let runtime = non_empty(runtime);
        let (home, runtime) = (home.as_deref(), runtime.as_deref());
        let mut protected = Vec::new();
        let mut classes = Vec::new();
        {
            let mut add = |path: PathBuf, class: &str| {
                protected.push(path);
                classes.push(class.to_owned());
            };
            for (index, path) in
                crate::sandbox_runtime_escape::thegn_control_paths(state_home, runtime)
                    .into_iter()
                    .enumerate()
            {
                add(
                    path,
                    if index == 0 {
                        "thegn state"
                    } else {
                        "thegn runtime"
                    },
                );
            }
            if let Some(home) = home {
                for path in [
                    ".ssh",
                    ".aws",
                    ".gnupg",
                    ".config/gh",
                    ".kube",
                    ".docker",
                    ".netrc",
                    ".git-credentials",
                ] {
                    add(home.join(path), "credential");
                }
            }
            for path in crate::sandbox_runtime_escape::engine_socket_paths(home, runtime) {
                add(path, "engine socket");
            }
            for path in extra {
                add(path.clone(), "control socket");
            }
        }
        Self { protected, classes }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigParseError(String);

impl fmt::Display for ConfigParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigParseError {}

/// Compose config --format json has resolved inheritance, interpolation and paths.
pub fn protected_binds(
    config_json: &str,
    protected: &[PathBuf],
) -> Result<Option<ComposeBindRefusal>, ConfigParseError> {
    protected_binds_with_classes(config_json, protected, &[])
}

fn protected_binds_with_classes(
    config_json: &str,
    protected: &[PathBuf],
    classes: &[String],
) -> Result<Option<ComposeBindRefusal>, ConfigParseError> {
    let root: serde_json::Value =
        serde_json::from_str(config_json).map_err(|error| ConfigParseError(error.to_string()))?;
    let services = root
        .get("services")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| {
            ConfigParseError("effective Compose config has no services object".into())
        })?;
    let mut refs = Vec::<(String, String)>::new();
    let mut service_refs = Vec::<(String, String)>::new();
    for (service, definition) in services {
        let Some(volumes) = definition
            .get("volumes")
            .and_then(serde_json::Value::as_array)
        else {
            continue;
        };
        for volume in volumes {
            if let Some(volume) = volume.as_object() {
                let kind = volume
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                if kind == "bind"
                    && let Some(source) = volume.get("source").and_then(serde_json::Value::as_str)
                {
                    service_refs.push((service.clone(), source.to_owned()));
                } else if kind == "volume"
                    && let Some(name) = volume.get("source").and_then(serde_json::Value::as_str)
                {
                    refs.push((service.clone(), format!("@volume:{name}")));
                }
            } else if let Some(short) = volume.as_str()
                && let Some(source) = short_mount_source(short)
            {
                service_refs.push((service.clone(), source));
            }
        }
    }
    let top_volumes = root.get("volumes").and_then(serde_json::Value::as_object);
    for (service, source) in refs {
        let Some(name) = source.strip_prefix("@volume:") else {
            continue;
        };
        if let Some(device) = top_volumes
            .and_then(|volumes| volumes.get(name))
            .and_then(|volume| volume.get("driver_opts"))
            .and_then(|opts| opts.get("device"))
            .and_then(serde_json::Value::as_str)
            && top_volumes
                .and_then(|volumes| volumes.get(name))
                .and_then(|volume| volume.get("driver_opts"))
                .and_then(|opts| opts.get("o"))
                .and_then(serde_json::Value::as_str)
                .is_some_and(|options| {
                    options
                        .split(',')
                        .map(str::trim)
                        .any(|option| matches!(option, "bind" | "rbind"))
                })
        {
            service_refs.push((service, device.to_owned()));
        }
    }
    for section in ["secrets", "configs"] {
        let Some(definitions) = root.get(section).and_then(serde_json::Value::as_object) else {
            continue;
        };
        for (name, definition) in definitions {
            let Some(source) = definition.get("file").and_then(serde_json::Value::as_str) else {
                continue;
            };
            for (service, service_def) in services {
                if service_def
                    .get(section)
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|items| {
                        items.iter().any(|item| {
                            item.as_str() == Some(name)
                                || item.get("source").and_then(serde_json::Value::as_str)
                                    == Some(name)
                        })
                    })
                {
                    service_refs.push((service.clone(), source.to_owned()));
                }
            }
        }
    }
    for (service, source) in service_refs {
        let socket_name = Path::new(&source)
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| ["docker.sock", "podman.sock", "containerd.sock"].contains(&name));
        if socket_name {
            return Ok(Some(ComposeBindRefusal {
                service,
                source,
                class: "engine socket".into(),
            }));
        }
        if crate::sandbox_mounts::path_reaches_protected(Path::new(&source), protected) {
            // Classify by the entry the source actually reaches, not by the
            // first classifiable entry in the whole protected list.
            let class = protected
                .iter()
                .position(|entry| {
                    crate::sandbox_mounts::path_reaches_protected(
                        Path::new(&source),
                        std::slice::from_ref(entry),
                    )
                })
                .map(|index| {
                    classes.get(index).cloned().unwrap_or_else(|| {
                        protected_path_class(std::slice::from_ref(&protected[index]))
                    })
                })
                .unwrap_or_else(|| protected_path_class(protected));
            return Ok(Some(ComposeBindRefusal {
                service,
                source,
                class,
            }));
        }
    }
    Ok(None)
}

/// Refuse service environments that restore keys removed by the resolved
/// sandbox policy. `compose config` has already resolved `env_file` and
/// interpolation, so this checks the model that `up` will launch.
fn blocked_environment_refusal(
    config_json: &str,
    blocked: &[String],
) -> Result<Option<(String, String)>, ConfigParseError> {
    if blocked.is_empty() {
        return Ok(None);
    }
    let root: serde_json::Value =
        serde_json::from_str(config_json).map_err(|error| ConfigParseError(error.to_string()))?;
    let services = root
        .get("services")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| {
            ConfigParseError("effective Compose config has no services object".into())
        })?;
    for (service, definition) in services {
        let Some(environment) = definition.get("environment") else {
            continue;
        };
        let keys = if let Some(values) = environment.as_object() {
            values.keys().cloned().collect::<Vec<_>>()
        } else if let Some(values) = environment.as_array() {
            values
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(|entry| {
                    entry
                        .split_once('=')
                        .map_or(entry, |(key, _)| key)
                        .to_owned()
                })
                .collect()
        } else {
            return Err(ConfigParseError(format!(
                "effective Compose service '{service}' has an invalid environment section"
            )));
        };
        if let Some(key) = blocked
            .iter()
            .find(|key| keys.iter().any(|set| set == *key))
        {
            return Ok(Some((service.clone(), key.clone())));
        }
    }
    Ok(None)
}

fn protected_path_class(protected: &[PathBuf]) -> String {
    for path in protected {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        if ["docker.sock", "podman.sock", "containerd.sock"].contains(&name) {
            return "engine socket".into();
        }
        if [
            ".ssh",
            ".aws",
            ".gnupg",
            "gh",
            ".kube",
            ".docker",
            ".netrc",
            ".git-credentials",
        ]
        .contains(&name)
        {
            return "credential".into();
        }
        if path.ends_with("thegn") {
            if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR")
                && path == &PathBuf::from(runtime).join("thegn")
            {
                return "thegn runtime".into();
            }
            return "thegn state".into();
        }
    }
    "control socket".into()
}

fn short_mount_source(short: &str) -> Option<String> {
    let source = short.split(':').next()?;
    (source.starts_with('/')
        || source.starts_with("./")
        || source.starts_with("../")
        || source == "."
        || source == ".."
        || source.starts_with('~'))
    .then(|| source.to_owned())
}

/// Field separator (US) between the file-list, service, and run-services parts.
const FS: char = '\u{1f}';
/// List separator (RS) within the file-list / run-services parts.
const LS: char = '\u{1e}';

/// A decoded compose declaration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ComposeSpec {
    /// One or more compose files (each passed as `-f`).
    pub files: Vec<String>,
    /// The service a pane attaches to (`docker compose exec <service>`). `None`
    /// for the legacy single-file form (attach handled the old way).
    pub service: Option<String>,
    /// Extra services to start alongside `service`.
    pub run_services: Vec<String>,
}

impl ComposeSpec {
    /// Pack into the `compose` string field. A single file with no service
    /// encodes as the bare path (backward-compatible).
    pub fn encode(&self) -> String {
        if self.service.is_none() && self.run_services.is_empty() && self.files.len() <= 1 {
            return self.files.first().cloned().unwrap_or_default();
        }
        format!(
            "{}{FS}{}{FS}{}",
            self.files.join(&LS.to_string()),
            self.service.clone().unwrap_or_default(),
            self.run_services.join(&LS.to_string()),
        )
    }

    /// Decode from the `compose` string field. A string with no field separator
    /// is a legacy single-file path.
    pub fn decode(s: &str) -> ComposeSpec {
        if !s.contains(FS) {
            return ComposeSpec {
                files: vec![s.to_string()],
                service: None,
                run_services: Vec::new(),
            };
        }
        let mut parts = s.splitn(3, FS);
        let files = parts
            .next()
            .unwrap_or("")
            .split(LS)
            .filter(|p| !p.is_empty())
            .map(String::from)
            .collect();
        let service = parts.next().filter(|s| !s.is_empty()).map(String::from);
        let run_services = parts
            .next()
            .unwrap_or("")
            .split(LS)
            .filter(|p| !p.is_empty())
            .map(String::from)
            .collect();
        ComposeSpec {
            files,
            service,
            run_services,
        }
    }

    /// True when a pane should attach through `docker compose exec` (a service
    /// is named).
    pub fn has_service(&self) -> bool {
        self.service.is_some()
    }
}

/// Resolved Compose engine and transport. Exec argv stays unwrapped; pane entry
/// owns interactive wrapping and preflight owns control wrapping.
#[derive(Debug, Clone)]
pub(crate) struct ComposeTarget {
    engine: Vec<String>,
    placement: Placement,
    profiles: Vec<String>,
}

/// Compose backend modes. These modes do not identify a provider, so current
/// capability rows deliberately disable container identity and policy claims.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ComposeVariant {
    Docker,
    PodmanRootless,
    PodmanRootful,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ComposeVariantCapabilities {
    inspect_container_ids: bool,
    attest_runtime_policy: bool,
    enforce_requested_hardening: bool,
}

/// Conservative capabilities for each backend mode. Provider identity and its
/// output contract must be resolved before enabling container or policy claims.
fn compose_variant_capabilities(
    backend: Backend,
) -> Option<(ComposeVariant, ComposeVariantCapabilities)> {
    let capabilities = ComposeVariantCapabilities {
        // Backend mode alone does not identify the external Compose provider.
        // Until provider selection and its listing/inspect contracts are
        // verified, do not use either inspection for identity or policy claims.
        inspect_container_ids: false,
        // The resolved SandboxSpec has no expected container UID, and Compose
        // does not receive a policy projection. No current provider can prove
        // full policy equivalence from the evidence available here.
        attest_runtime_policy: false,
        enforce_requested_hardening: false,
    };
    match backend {
        Backend::Docker => Some((ComposeVariant::Docker, capabilities)),
        Backend::Podman => Some((ComposeVariant::PodmanRootless, capabilities)),
        Backend::PodmanRootful => Some((ComposeVariant::PodmanRootful, capabilities)),
        _ => None,
    }
}

impl ComposeTarget {
    pub(crate) fn for_spec(spec: &SandboxSpec) -> Result<Self, ComposeError> {
        Self::for_spec_with_profiles(
            spec,
            parse_compose_profiles(std::env::var("COMPOSE_PROFILES").ok().as_deref()),
        )
    }

    pub(crate) fn for_spec_with_profiles(
        spec: &SandboxSpec,
        profiles: Vec<String>,
    ) -> Result<Self, ComposeError> {
        if compose_variant_capabilities(spec.backend).is_none() {
            return Err(ComposeError::Unsupported {
                backend: spec.backend.label(),
            });
        }
        let mut engine = oci_prefix(spec);
        engine.push("compose".into());
        Ok(Self {
            engine,
            placement: spec.placement.clone(),
            profiles,
        })
    }

    pub(crate) fn control_argv(&self, argv: &[String]) -> Vec<String> {
        self.placement.control_argv(argv)
    }
}

fn parse_compose_profiles(value: Option<&str>) -> Vec<String> {
    let mut profiles = value
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|profile| !profile.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    profiles.sort_unstable();
    profiles.dedup();
    profiles
}

fn append_profiles(argv: &mut Vec<String>, profiles: &[String]) {
    for profile in profiles {
        argv.push("--profile".into());
        argv.push(profile.clone());
    }
}

/// `<engine> compose -f … -p <project> …<rest>` prefix shared by up/exec.
fn project_prefix(target: &ComposeTarget, project: &str, c: &ComposeSpec) -> Vec<String> {
    let mut v = target.engine.clone();
    for f in &c.files {
        v.push("-f".into());
        v.push(f.clone());
    }
    v.push("-p".into());
    v.push(project.to_string());
    append_profiles(&mut v, &target.profiles);
    v
}

/// `docker compose … config --services`. Pure; used to enumerate services
/// that receive the owner-label override. Enabled profiles are passed
/// explicitly so profile-gated services appear in the launch model.
pub(crate) fn services_argv(target: &ComposeTarget, project: &str, c: &ComposeSpec) -> Vec<String> {
    let mut argv = project_prefix(target, project, c);
    argv.extend(["config".into(), "--services".into()]);
    argv
}

/// `docker compose … config --format json`. This uses the final file list,
/// including the owner-label override, and the same project and engine as up.
#[cfg(test)]
pub(crate) fn config_json_argv(
    target: &ComposeTarget,
    project: &str,
    c: &ComposeSpec,
) -> Vec<String> {
    let mut argv = project_prefix(target, project, c);
    argv.extend(["config".into(), "--format".into(), "json".into()]);
    argv.extend(c.service.iter().cloned());
    argv.extend(c.run_services.iter().cloned());
    argv
}

fn config_json_argv_in_dir(
    target: &ComposeTarget,
    project: &str,
    c: &ComposeSpec,
    project_dir: &Path,
) -> Vec<String> {
    let mut argv = project_prefix(target, project, c);
    argv.extend([
        "--project-directory".into(),
        project_dir.to_string_lossy().into_owned(),
        "config".into(),
        "--format".into(),
        "json".into(),
    ]);
    argv.extend(c.service.iter().cloned());
    argv.extend(c.run_services.iter().cloned());
    argv
}

/// Render deterministic Compose labels for safe service identifiers only.
#[cfg(test)]
pub(crate) fn owner_label_override(services: &[String], owner: &str) -> Option<String> {
    owner_label_override_with_policy(services, owner, None)
}

#[cfg(test)]
pub(crate) fn owner_label_override_with_policy(
    services: &[String],
    owner: &str,
    policy: Option<&str>,
) -> Option<String> {
    owner_label_override_for_worktree(services, owner, policy, None)
}

fn owner_label_override_for_worktree(
    services: &[String],
    owner: &str,
    policy: Option<&str>,
    worktree: Option<&Path>,
) -> Option<String> {
    let (managed_key, managed_value) = OWNED_LABEL.split_once('=')?;
    let mut labelled = serde_json::Map::new();
    let mut services: Vec<_> = services
        .iter()
        .filter(|service| {
            !service.is_empty()
                && service
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        })
        .cloned()
        .collect();
    services.sort_unstable();
    services.dedup();
    for service in services {
        let mut labels = serde_json::Map::new();
        labels.insert(
            managed_key.into(),
            serde_json::Value::String(managed_value.into()),
        );
        labels.insert(
            OWNER_LABEL_KEY.into(),
            serde_json::Value::String(owner.into()),
        );
        if let Some(policy) = policy {
            labels.insert(
                crate::sandbox::POLICY_LABEL.into(),
                serde_json::Value::String(policy.into()),
            );
        }
        if let Some(worktree) = worktree {
            labels.insert(
                crate::sandbox_manage::WORKTREE_LABEL_KEY.into(),
                serde_json::Value::String(crate::sandbox_manage::worktree_label_value(
                    worktree.as_os_str().as_encoded_bytes(),
                )),
            );
            labels.insert(
                crate::sandbox_manage::ROLE_LABEL_KEY.into(),
                serde_json::Value::String(crate::sandbox_manage::MAIN_ROLE.into()),
            );
        }
        labelled.insert(service, serde_json::json!({"labels": labels}));
    }
    (!labelled.is_empty()).then(|| serde_json::json!({"services": labelled}).to_string())
}

/// Add a private owner-label override when bounded service enumeration and
/// the private-file writer both succeed. Failure is fail-safe: Compose remains
/// usable, and GC keeps the resulting unverified containers.
#[cfg(test)]
fn labelled_compose(
    compose: &ComposeSpec,
    services_stdout: Option<&str>,
    owner: &str,
    existing: Option<PathBuf>,
    write: impl FnOnce(&str) -> std::io::Result<PathBuf>,
) -> ComposeSpec {
    labelled_compose_with_policy(compose, services_stdout, owner, existing, None, None, write)
}

fn labelled_compose_with_policy(
    compose: &ComposeSpec,
    services_stdout: Option<&str>,
    owner: &str,
    existing: Option<PathBuf>,
    policy: Option<&str>,
    worktree: Option<&Path>,
    write: impl FnOnce(&str) -> std::io::Result<PathBuf>,
) -> ComposeSpec {
    let with_existing = || {
        if let Some(path) = &existing {
            let mut labelled = compose.clone();
            labelled.files.push(path.to_string_lossy().into_owned());
            labelled
        } else {
            compose.clone()
        }
    };
    let Some(services_stdout) = services_stdout else {
        return with_existing();
    };
    let services = services_stdout
        .lines()
        .map(str::trim)
        .filter(|service| !service.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let Some(body) = owner_label_override_for_worktree(&services, owner, policy, worktree) else {
        return with_existing();
    };
    match write(&body) {
        Ok(path) => {
            let mut labelled = compose.clone();
            labelled.files.push(path.to_string_lossy().into_owned());
            labelled
        }
        Err(error) => {
            tracing::info!(target: "thegn::sandbox", %error, "unable to write Compose owner-label override; reusing existing override when available");
            with_existing()
        }
    }
}

fn enumerate_services(target: &ComposeTarget, argv: &[String]) -> Option<String> {
    use crate::sandbox::proc::{Capture, run_bounded};

    let outcome = run_bounded(
        &target.control_argv(argv),
        COMPOSE_PS_TIMEOUT,
        Capture {
            stdout: Some(16 * 1024),
            stderr: Some(4096),
        },
    );
    match outcome.into_stdout() {
        Ok((true, stdout)) => Some(stdout),
        Ok((false, _)) | Err(_) => {
            tracing::info!(target: "thegn::sandbox", "unable to enumerate Compose services for owner labels");
            None
        }
    }
}

pub(crate) fn sweep_stale_label_files_in(
    anchor: &std::path::Path,
    now: std::time::SystemTime,
    max_age: Duration,
) -> usize {
    let rel = std::path::Path::new("thegn/compose-labels");
    let dir = anchor.join(rel);
    match std::fs::symlink_metadata(&dir) {
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Ok(_) => return 0,
        Err(error) => {
            tracing::debug!(target: "thegn::sandbox", %error, "unable to inspect Compose label directory");
            return 0;
        }
    }
    match crate::fsperm::ensure_private_dir_beneath(anchor, rel) {
        Ok(directory) => directory.remove_stale_files("json", now, max_age),
        Err(error) => {
            tracing::debug!(target: "thegn::sandbox", %error, "unable to pin Compose label directory");
            0
        }
    }
}

pub(crate) fn sweep_stale_adoption_records_in(
    state_home: &Path,
    live_worktrees: &[String],
    now: std::time::SystemTime,
    min_age: Duration,
) -> usize {
    if live_worktrees.is_empty() {
        return 0;
    }

    let rel = Path::new("thegn/compose-projects");
    let dir = state_home.join(rel);
    match std::fs::symlink_metadata(&dir) {
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Ok(_) => return 0,
        Err(error) => {
            tracing::debug!(target: "thegn::sandbox", %error, "unable to inspect Compose adoption directory");
            return 0;
        }
    }
    let _directory = match crate::fsperm::ensure_private_dir_beneath(state_home, rel) {
        Ok(directory) => directory,
        Err(error) => {
            tracing::debug!(target: "thegn::sandbox", %error, "unable to pin Compose adoption directory");
            return 0;
        }
    };

    let live_worktree_tokens = live_worktrees
        .iter()
        .map(|worktree| crate::sandbox::worktree_name_token_for_path(Path::new(worktree)))
        .collect::<Vec<_>>();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::debug!(target: "thegn::sandbox", %error, "unable to enumerate Compose adoption records");
            return 0;
        }
    };
    let mut removed = 0;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::debug!(target: "thegn::sandbox", %error, "unable to inspect Compose adoption entry");
                continue;
            }
        };
        if !entry.file_name().to_string_lossy().ends_with(".adopted") {
            continue;
        }
        let path = entry.path();
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_file() => metadata,
            Ok(_) => continue,
            Err(error) => {
                tracing::debug!(target: "thegn::sandbox", %error, "unable to inspect Compose adoption record");
                continue;
            }
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        let Ok(age) = now.duration_since(modified) else {
            continue;
        };
        if metadata.len() > 4096 || age < min_age {
            continue;
        }
        let body = match std::fs::read_to_string(&path) {
            Ok(body) => body,
            Err(error) => {
                tracing::debug!(target: "thegn::sandbox", %error, "unable to read Compose adoption record");
                continue;
            }
        };
        let body = body.trim();
        if !body.starts_with(crate::sandbox::CONTAINER_PREFIX)
            || !adoption_record_is_stale(body, &live_worktree_tokens)
        {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(error) => {
                tracing::debug!(target: "thegn::sandbox", %error, "unable to remove stale Compose adoption record")
            }
        }
    }
    removed
}

fn adoption_record_is_stale(body: &str, live_worktree_tokens: &[String]) -> bool {
    if !body.starts_with(&format!("{}v2-", crate::sandbox::CONTAINER_PREFIX)) {
        return false;
    }
    let mut parts = body.rsplit('-');
    let Some(final_digest) = parts.next() else {
        return false;
    };
    let live = match final_digest.len() {
        32 => live_worktree_tokens
            .iter()
            .any(|token| final_digest.starts_with(token)),
        28 => parts
            .next()
            .is_some_and(|token| live_worktree_tokens.iter().any(|live| live == token)),
        _ => return false,
    };
    !live
}

fn remote_environment_policy_refusal(blocked_env: &[String]) -> Option<String> {
    (!blocked_env.is_empty()).then(|| {
        format!(
            "Compose environment policy cannot be verified for a remote placement; refusing to launch while blocked environment keys are configured: {}",
            blocked_env.join(", ")
        )
    })
}

/// `docker compose … up -d [service runServices…]`. Pure.
pub(crate) fn up_argv(target: &ComposeTarget, project: &str, c: &ComposeSpec) -> Vec<String> {
    let mut v = project_prefix(target, project, c);
    v.push("up".into());
    v.push("-d".into());
    if let Some(svc) = &c.service {
        v.push(svc.clone());
    }
    v.extend(c.run_services.iter().cloned());
    v
}

/// `docker compose … ps --status running --quiet [service]`. Pure.
pub(crate) fn ps_argv(target: &ComposeTarget, project: &str, c: &ComposeSpec) -> Vec<String> {
    let mut v = project_prefix(target, project, c);
    v.extend([
        "ps".into(),
        "--status".into(),
        "running".into(),
        "--quiet".into(),
    ]);
    if let Some(service) = &c.service {
        v.push(service.clone());
    }
    v
}

/// List every container in a Compose project, including stopped containers.
fn project_containers_argv(target: &ComposeTarget, project: &str, c: &ComposeSpec) -> Vec<String> {
    let mut argv = project_prefix(target, project, c);
    argv.extend(["ps".into(), "--all".into(), "--quiet".into()]);
    argv
}

/// Inspect concrete container ids with the engine prefix (without `compose`).
fn inspect_argv(engine_prefix: &[String], ids: &[String]) -> Vec<String> {
    let mut argv = engine_prefix.to_vec();
    argv.push("inspect".into());
    argv.extend(ids.iter().cloned());
    argv
}

#[cfg(test)]
fn runtime_down_argv(
    target: &ComposeTarget,
    backend: Backend,
    oci_host: Option<&str>,
    project: &str,
) -> Option<Vec<String>> {
    down_argv_for(backend, oci_host, project).map(|argv| target.control_argv(&argv))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposeRuntimeRefusal {
    pub service: String,
    pub container: String,
    pub setting: String,
}

impl fmt::Display for ComposeRuntimeRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Compose service '{}' (container '{}') runs with {}, which can reach thegn's protected host state; the project was stopped. Remove it from the Compose file.",
            self.service, self.container, self.setting
        )
    }
}

impl std::error::Error for ComposeRuntimeRefusal {}

/// Check the engine's inspect JSON against the protected host paths.
fn judge_runtime_inspect(
    json: &str,
    guard: &ComposeGuard,
) -> Result<Option<ComposeRuntimeRefusal>, ConfigParseError> {
    let containers: serde_json::Value =
        serde_json::from_str(json).map_err(|error| ConfigParseError(error.to_string()))?;
    let containers = containers
        .as_array()
        .ok_or_else(|| ConfigParseError("container inspect output is not an array".into()))?;
    for container in containers {
        let object = container
            .as_object()
            .ok_or_else(|| ConfigParseError("container inspect entry is not an object".into()))?;
        let name = object
            .get("Name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("?")
            .trim_start_matches('/');
        let service = object
            .get("Config")
            .and_then(|value| value.get("Labels"))
            .and_then(|value| value.get("com.docker.compose.service"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("?");
        let host = object.get("HostConfig");
        let refusal = if host
            .and_then(|value| value.get("Privileged"))
            .and_then(serde_json::Value::as_bool)
            == Some(true)
        {
            Some("privileged: true".to_owned())
        } else if host
            .and_then(|value| value.get("NetworkMode"))
            .and_then(serde_json::Value::as_str)
            == Some("host")
        {
            Some("network_mode: host".to_owned())
        } else if host
            .and_then(|value| value.get("PidMode"))
            .and_then(serde_json::Value::as_str)
            == Some("host")
        {
            Some("pid: host".to_owned())
        } else {
            host.and_then(|value| value.get("CapAdd"))
                .and_then(serde_json::Value::as_array)
                .and_then(|caps| {
                    caps.iter()
                        .filter_map(serde_json::Value::as_str)
                        .find(|cap| {
                            let normalized = cap.to_ascii_uppercase();
                            matches!(
                                normalized.strip_prefix("CAP_").unwrap_or(&normalized),
                                "ALL"
                                    | "SYS_ADMIN"
                                    | "SYS_MODULE"
                                    | "SYS_RAWIO"
                                    | "SYS_PTRACE"
                                    | "DAC_READ_SEARCH"
                            )
                        })
                })
                .map(|capability| format!("cap_add: {}", capability.to_ascii_uppercase()))
        };
        if let Some(setting) = refusal {
            return Ok(Some(ComposeRuntimeRefusal {
                service: service.to_owned(),
                container: name.to_owned(),
                setting,
            }));
        }
        if let Some(mount) = object
            .get("Mounts")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter(|mount| mount.get("Type").and_then(serde_json::Value::as_str) == Some("bind"))
            .find_map(|mount| {
                let source = mount.get("Source").and_then(serde_json::Value::as_str)?;
                let file = Path::new(source).file_name().and_then(|name| name.to_str());
                let engine_socket = matches!(
                    file,
                    Some("docker.sock" | "podman.sock" | "containerd.sock")
                );
                (engine_socket
                    || crate::sandbox_mounts::path_reaches_protected(
                        Path::new(source),
                        &guard.protected,
                    ))
                .then_some(source)
            })
        {
            return Ok(Some(ComposeRuntimeRefusal {
                service: service.to_owned(),
                container: name.to_owned(),
                setting: format!("a bind of protected path '{mount}'"),
            }));
        }
    }
    Ok(None)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RuntimeAttestation {
    Clean(Vec<String>),
    Refused(ComposeRuntimeRefusal),
    Unverified(String),
}

fn runtime_attestation(
    ps: Option<String>,
    inspect: Option<String>,
    guard: &ComposeGuard,
) -> RuntimeAttestation {
    let Some(ps) = ps else {
        return RuntimeAttestation::Unverified("container listing could not be verified".into());
    };
    let ids = ps.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
    if ids.is_empty() {
        return RuntimeAttestation::Unverified("container listing was empty".into());
    }
    let Some(inspect) = inspect else {
        return RuntimeAttestation::Unverified("container inspect could not be verified".into());
    };
    match judge_runtime_inspect(&inspect, guard) {
        Ok(Some(refusal)) => RuntimeAttestation::Refused(refusal),
        Ok(None) if runtime_inspect_covers_ids(&ids, &inspect) => {
            match serde_json::from_str::<serde_json::Value>(&inspect) {
                Ok(containers) => {
                    let Some(containers) = containers.as_array() else {
                        return RuntimeAttestation::Unverified(
                            "container inspect output is not an array".into(),
                        );
                    };
                    let mut full_ids = Vec::with_capacity(containers.len());
                    for container in containers {
                        let Some(object) = container.as_object() else {
                            return RuntimeAttestation::Unverified(
                                "container inspect entry is not an object".into(),
                            );
                        };
                        if object
                            .get("State")
                            .and_then(|state| state.get("Running"))
                            .and_then(serde_json::Value::as_bool)
                            != Some(true)
                        {
                            return RuntimeAttestation::Unverified(
                                "a listed container is not confirmed running".into(),
                            );
                        }
                        let Some(id) = object.get("Id").and_then(serde_json::Value::as_str) else {
                            return RuntimeAttestation::Unverified(
                                "container inspect omitted a full container ID".into(),
                            );
                        };
                        full_ids.push(id.to_owned());
                    }
                    RuntimeAttestation::Clean(full_ids)
                }
                Err(error) => RuntimeAttestation::Unverified(format!(
                    "container inspect could not be parsed: {error}"
                )),
            }
        }
        Ok(None) => RuntimeAttestation::Unverified(
            "container inspect did not attest every listed container ID".into(),
        ),
        Err(error) => RuntimeAttestation::Unverified(format!(
            "container inspect could not be parsed: {error}"
        )),
    }
}

fn runtime_attestation_for_backend(
    backend: Backend,
    ps: Option<String>,
    inspect: Option<String>,
    guard: &ComposeGuard,
) -> RuntimeAttestation {
    let Some((_, capabilities)) = compose_variant_capabilities(backend) else {
        return RuntimeAttestation::Unverified(
            "unrecognized Compose engine variant; runtime inspection is unsupported".into(),
        );
    };
    if !capabilities.inspect_container_ids || !capabilities.attest_runtime_policy {
        return RuntimeAttestation::Unverified(
            "Compose variant does not support required runtime inspection".into(),
        );
    }
    runtime_attestation(ps, inspect, guard)
}

fn required_inspect_value<'a>(
    object: &'a serde_json::Map<String, serde_json::Value>,
    key: &str,
    group: &str,
) -> Result<&'a serde_json::Value, String> {
    object
        .get(key)
        .ok_or_else(|| format!("runtime inspection omitted {group}.{key}"))
}

/// Compare Docker/Podman inspect evidence with the resolved policy. Values the
/// spec cannot express (currently an exact UID) are deliberately unverified.
fn runtime_policy_matches(
    container: &serde_json::Value,
    spec: &SandboxSpec,
    expected_user: Option<&str>,
) -> Result<(), String> {
    let object = container
        .as_object()
        .ok_or_else(|| "container inspect entry is not an object".to_owned())?;
    let host = object
        .get("HostConfig")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| "runtime inspection omitted HostConfig".to_owned())?;
    let config = object
        .get("Config")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| "runtime inspection omitted Config".to_owned())?;
    let bool_field = |key: &str, expected: bool| -> Result<(), String> {
        let actual = required_inspect_value(host, key, "HostConfig")?
            .as_bool()
            .ok_or_else(|| format!("runtime inspection has malformed HostConfig.{key}"))?;
        if actual == expected {
            Ok(())
        } else {
            Err(format!(
                "runtime HostConfig.{key} does not match the resolved policy"
            ))
        }
    };
    bool_field("ReadonlyRootfs", spec.read_only_root)?;
    bool_field("Privileged", false)?;
    let security = required_inspect_value(host, "SecurityOpt", "HostConfig")?
        .as_array()
        .ok_or_else(|| "runtime inspection has malformed HostConfig.SecurityOpt".to_owned())?;
    let no_new_privileges = security
        .iter()
        .filter_map(serde_json::Value::as_str)
        .any(|option| option == "no-new-privileges:true" || option == "no-new-privileges");
    if no_new_privileges != spec.no_new_privileges {
        return Err("runtime no-new-privileges setting does not match the resolved policy".into());
    }
    let network = required_inspect_value(host, "NetworkMode", "HostConfig")?
        .as_str()
        .ok_or_else(|| "runtime inspection has malformed HostConfig.NetworkMode".to_owned())?;
    let network_matches = match spec.network.resolved() {
        crate::config::Network::None => network == "none",
        crate::config::Network::Host => network == "host",
        crate::config::Network::Nat => network != "none" && network != "host",
        crate::config::Network::Allowlist => false,
    };
    if !network_matches {
        return Err("runtime network mode does not match the resolved policy".into());
    }
    let string_set = |key: &str| -> Result<std::collections::BTreeSet<String>, String> {
        required_inspect_value(host, key, "HostConfig")?
            .as_array()
            .ok_or_else(|| format!("runtime inspection has malformed HostConfig.{key}"))?
            .iter()
            .map(|value| {
                value.as_str().map(str::to_owned).ok_or_else(|| {
                    format!("runtime inspection has malformed HostConfig.{key} entry")
                })
            })
            .collect()
    };
    let normalize_cap = |cap: String| {
        let upper = cap.to_ascii_uppercase();
        upper.strip_prefix("CAP_").unwrap_or(&upper).to_owned()
    };
    let add = string_set("CapAdd")?
        .into_iter()
        .map(normalize_cap)
        .collect::<std::collections::BTreeSet<_>>();
    let drop = string_set("CapDrop")?
        .into_iter()
        .map(normalize_cap)
        .collect::<std::collections::BTreeSet<_>>();
    let expected_add = spec
        .add_capabilities
        .iter()
        .cloned()
        .map(normalize_cap)
        .collect::<std::collections::BTreeSet<_>>();
    let expected_drop = spec
        .drop_capabilities
        .iter()
        .cloned()
        .map(normalize_cap)
        .collect::<std::collections::BTreeSet<_>>();
    if add != expected_add || drop != expected_drop {
        return Err("runtime capabilities do not match the resolved policy".into());
    }
    let pids = required_inspect_value(host, "PidsLimit", "HostConfig")?
        .as_i64()
        .ok_or_else(|| "runtime inspection has malformed HostConfig.PidsLimit".to_owned())?;
    if spec.pids_limit.unwrap_or(0) != pids {
        return Err("runtime PID limit does not match the resolved policy".into());
    }
    let memory = required_inspect_value(host, "Memory", "HostConfig")?
        .as_i64()
        .ok_or_else(|| "runtime inspection has malformed HostConfig.Memory".to_owned())?;
    if let Some(limit) = &spec.limits.memory {
        let expected = crate::sandbox_manage::parse_size_bytes(limit)
            .and_then(|bytes| i64::try_from(bytes).ok())
            .ok_or_else(|| "resolved memory limit has an unsupported format".to_owned())?;
        if memory <= 0 || memory > expected {
            return Err("runtime memory limit is weaker than the resolved policy".into());
        }
    }
    let cpu_quota = required_inspect_value(host, "CpuQuota", "HostConfig")?
        .as_i64()
        .ok_or_else(|| "runtime inspection has malformed HostConfig.CpuQuota".to_owned())?;
    let cpu_period = required_inspect_value(host, "CpuPeriod", "HostConfig")?
        .as_i64()
        .ok_or_else(|| "runtime inspection has malformed HostConfig.CpuPeriod".to_owned())?;
    if let Some(limit) = &spec.limits.cpu {
        let cores = limit
            .parse::<f64>()
            .map_err(|_| "resolved CPU limit has an unsupported format".to_owned())?;
        if !cores.is_finite()
            || cores <= 0.0
            || cpu_quota <= 0
            || cpu_period <= 0
            || (cpu_quota as f64 / cpu_period as f64) > cores
        {
            return Err("runtime CPU limit is weaker than the resolved policy".into());
        }
    }
    let env = required_inspect_value(config, "Env", "Config")?
        .as_array()
        .ok_or_else(|| "runtime inspection has malformed Config.Env".to_owned())?;
    let env = env
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect::<Vec<_>>();
    if spec.env_block.iter().any(|key| {
        env.iter()
            .any(|entry| entry.split_once('=').is_some_and(|(name, _)| name == key))
    }) {
        return Err("runtime environment restores a blocked key".into());
    }
    if spec
        .env
        .iter()
        .any(|(key, value)| !env.iter().any(|entry| *entry == format!("{key}={value}")))
    {
        return Err("runtime environment does not match the resolved policy".into());
    }
    let user = required_inspect_value(config, "User", "Config")?
        .as_str()
        .ok_or_else(|| "runtime inspection has malformed Config.User".to_owned())?;
    let expected_user = expected_user.ok_or_else(|| {
        "resolved sandbox policy does not specify an expected container UID".to_owned()
    })?;
    if user.is_empty() || user != expected_user {
        return Err("runtime UID does not match the resolved policy".into());
    }
    let ports = required_inspect_value(host, "PortBindings", "HostConfig")?
        .as_object()
        .ok_or_else(|| "runtime inspection has malformed HostConfig.PortBindings".to_owned())?;
    if spec.ports.is_empty() && !ports.is_empty() {
        return Err("runtime published ports exceed the resolved policy".into());
    }
    if !spec.ports.is_empty() && ports.is_empty() {
        return Err("runtime published ports are weaker than the resolved policy".into());
    }
    let mounts = object
        .get("Mounts")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "runtime inspection omitted Mounts".to_owned())?;
    if spec.read_only_root {
        let tmpfs = required_inspect_value(host, "Tmpfs", "HostConfig")?
            .as_object()
            .ok_or_else(|| "runtime inspection has malformed HostConfig.Tmpfs".to_owned())?;
        if !tmpfs.contains_key("/tmp") {
            return Err("runtime /tmp is not a private tmpfs".into());
        }
    }
    for required in &spec.mounts {
        let found = mounts.iter().any(|mount| {
            mount.get("Type").and_then(serde_json::Value::as_str) == Some("bind")
                && mount.get("Source").and_then(serde_json::Value::as_str)
                    == Some(required.host.as_str())
                && mount.get("Destination").and_then(serde_json::Value::as_str)
                    == Some(required.dest.as_str())
                && mount.get("RW").and_then(serde_json::Value::as_bool) == Some(!required.ro)
        });
        if !found {
            return Err(format!(
                "runtime mount {} -> {} does not match the resolved policy",
                required.host, required.dest
            ));
        }
    }
    Ok(())
}

fn runtime_inspect_covers_ids(ids: &[String], inspect: &str) -> bool {
    let Ok(containers) = serde_json::from_str::<serde_json::Value>(inspect) else {
        return false;
    };
    let Some(containers) = containers.as_array() else {
        return false;
    };
    if ids.is_empty() || containers.len() != ids.len() {
        return false;
    }
    let inspected_ids = containers
        .iter()
        .filter_map(|container| container.get("Id").and_then(serde_json::Value::as_str))
        .collect::<Vec<_>>();
    if inspected_ids.len() != ids.len() || inspected_ids.iter().any(|id| id.is_empty()) {
        return false;
    }
    let mut matched = vec![false; inspected_ids.len()];
    for listed in ids {
        if listed.is_empty() {
            return false;
        }
        let candidates = inspected_ids
            .iter()
            .enumerate()
            .filter(|(_, inspected)| inspected.starts_with(listed.as_str()))
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let [index] = candidates.as_slice() else {
            return false;
        };
        if matched[*index] {
            return false;
        }
        matched[*index] = true;
    }
    matched.into_iter().all(|was_matched| was_matched)
}

struct ProjectInspection {
    ps: Option<String>,
    ids: Vec<String>,
    inspect: Option<String>,
}

fn recreate_for_policy(ids: &[String], inspect: Option<&str>, expected: &str) -> bool {
    if ids.is_empty() {
        return false;
    }
    let Some(inspect) = inspect else {
        return true;
    };
    if !runtime_inspect_covers_ids(ids, inspect) {
        return true;
    }
    let Ok(containers) = serde_json::from_str::<serde_json::Value>(inspect) else {
        return true;
    };
    let Some(containers) = containers.as_array() else {
        return true;
    };
    if containers.len() != ids.len() {
        return true;
    }
    containers.iter().any(|container| {
        container
            .get("Config")
            .and_then(|config| config.get("Labels"))
            .and_then(|labels| labels.get(crate::sandbox::POLICY_LABEL))
            .and_then(serde_json::Value::as_str)
            != Some(expected)
    })
}

fn runtime_policy_labels_match(ids: &[String], inspect: &str, expected: &str) -> bool {
    if !runtime_inspect_covers_ids(ids, inspect) {
        return false;
    }
    let Ok(containers) = serde_json::from_str::<serde_json::Value>(inspect) else {
        return false;
    };
    let Some(containers) = containers.as_array() else {
        return false;
    };
    containers.iter().all(|container| {
        container
            .get("Config")
            .and_then(|config| config.get("Labels"))
            .and_then(|labels| labels.get(crate::sandbox::POLICY_LABEL))
            .and_then(serde_json::Value::as_str)
            == Some(expected)
    })
}

fn runtime_service_container_id(ids: &[String], inspect: &str, service: &str) -> Option<String> {
    if !runtime_inspect_covers_ids(ids, inspect) {
        return None;
    }
    let containers = serde_json::from_str::<serde_json::Value>(inspect).ok()?;
    let containers = containers.as_array()?;
    let mut matches = containers.iter().filter_map(|container| {
        let is_service = container
            .get("Config")?
            .get("Labels")?
            .get("com.docker.compose.service")?
            .as_str()?
            == service;
        let is_running = container.get("State")?.get("Running")?.as_bool()?;
        let id = container.get("Id")?.as_str()?;
        (is_service && is_running).then(|| id.to_owned())
    });
    let id = matches.next()?;
    matches.next().is_none().then_some(id)
}

fn recreate_for_runtime_policy(ids: &[String], inspect: Option<&str>, spec: &SandboxSpec) -> bool {
    if ids.is_empty() {
        return false;
    }
    let Some(inspect) = inspect else {
        return true;
    };
    if !runtime_inspect_covers_ids(ids, inspect) {
        return true;
    }
    let Ok(containers) = serde_json::from_str::<serde_json::Value>(inspect) else {
        return true;
    };
    let Some(containers) = containers.as_array() else {
        return true;
    };
    containers.iter().any(|container| {
        container
            .get("State")
            .and_then(|state| state.get("Running"))
            .and_then(serde_json::Value::as_bool)
            != Some(true)
            || runtime_policy_matches(container, spec, None).is_err()
    })
}

fn with_force_recreate(mut argv: Vec<String>) -> Vec<String> {
    if let Some(index) = argv
        .windows(2)
        .position(|pair| pair[0] == "up" && pair[1] == "-d")
    {
        argv.insert(index + 2, "--force-recreate".into());
    }
    argv
}

fn inspect_project(
    target: &ComposeTarget,
    compose: &ComposeSpec,
    project: &str,
) -> ProjectInspection {
    use crate::sandbox::proc::{Capture, ProcOutcome, run_bounded};

    let ps = run_bounded(
        &target.control_argv(&project_containers_argv(target, project, compose)),
        COMPOSE_PS_TIMEOUT,
        Capture {
            stdout: Some(64 * 1024),
            stderr: Some(COMPOSE_CONFIG_STDERR_LIMIT),
        },
    );
    let ps_success = matches!(
        &ps,
        ProcOutcome::Exited { status, .. } | ProcOutcome::Read { status, .. }
            if status.success()
    );
    let ps = if ps_success {
        match ps.into_stdout() {
            Ok((true, stdout)) => Some(stdout),
            _ => None,
        }
    } else {
        None
    };
    let ids = match ps.as_deref() {
        Some(output) => output
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>(),
        None => Vec::new(),
    };
    let inspect = if ids.is_empty() {
        None
    } else {
        let prefix = target.engine[..target.engine.len() - 1].to_vec();
        let outcome = run_bounded(
            &target.control_argv(&inspect_argv(&prefix, &ids)),
            COMPOSE_CONFIG_TIMEOUT,
            Capture {
                stdout: Some(COMPOSE_CONFIG_STDOUT_LIMIT),
                stderr: Some(COMPOSE_CONFIG_STDERR_LIMIT),
            },
        );
        let success = matches!(
            &outcome,
            ProcOutcome::Exited { status, .. } | ProcOutcome::Read { status, .. }
                if status.success()
        );
        if success {
            match outcome.into_stdout() {
                Ok((true, stdout)) => Some(stdout),
                _ => None,
            }
        } else {
            None
        }
    };
    ProjectInspection { ps, ids, inspect }
}

fn attest_runtime(
    target: &ComposeTarget,
    compose: &ComposeSpec,
    project: &str,
    guard: &ComposeGuard,
    spec: &SandboxSpec,
    mut report: EnsureReport,
) -> anyhow::Result<EnsureReport> {
    use crate::sandbox::proc::{Capture, ProcOutcome, run_bounded};
    let Some((variant, capabilities)) = compose_variant_capabilities(spec.backend) else {
        if compose_hardening_required(spec) {
            anyhow::bail!("unrecognized Compose engine variant; refusing hardened launch");
        }
        report
            .compose_unverified
            .get_or_insert_with(|| "unrecognized Compose engine variant".into());
        return Ok(report);
    };
    if !capabilities.inspect_container_ids || !capabilities.attest_runtime_policy {
        if compose_hardening_required(spec) {
            anyhow::bail!(
                "{variant:?} Compose runtime inspection is unsupported; refusing hardened launch"
            );
        }
        // Keep an earlier, more specific reason (for example a failed config
        // inspection, which means protected binds were never checked).
        report.compose_unverified.get_or_insert_with(|| {
            format!("{variant:?} Compose runtime inspection is unsupported")
        });
        return Ok(report);
    }
    let inspection = inspect_project(target, compose, project);
    let labels_match = inspection.ids.is_empty()
        || runtime_policy_labels_match(
            &inspection.ids,
            inspection.inspect.as_deref().unwrap_or_default(),
            &crate::sandbox::expected_policy(spec),
        );
    if !labels_match && compose_hardening_required(spec) {
        anyhow::bail!(
            "Compose runtime inspection did not confirm the expected policy label for every listed container; refusing hardened launch"
        );
    }
    if !inspection.ids.is_empty() && !labels_match {
        report.compose_unverified.get_or_insert_with(|| {
            "Compose runtime inspection did not confirm the expected policy label for every listed container".into()
        });
    }
    let policy_mismatch = inspection.inspect.as_deref().and_then(|inspect| {
        let containers = serde_json::from_str::<serde_json::Value>(inspect).ok()?;
        let containers = containers.as_array()?;
        containers
            .iter()
            .find_map(|container| runtime_policy_matches(container, spec, None).err())
    });
    let service_id = spec
        .compose_spec()
        .and_then(|compose| compose.service)
        .and_then(|service| {
            inspection.inspect.as_deref().and_then(|inspect| {
                runtime_service_container_id(&inspection.ids, inspect, &service)
            })
        });
    if compose_hardening_required(spec) {
        if let Some(reason) = policy_mismatch {
            anyhow::bail!(
                "Compose runtime policy is unverified or weaker ({reason}); refusing hardened launch"
            );
        }
    } else if let Some(reason) = policy_mismatch {
        report
            .compose_unverified
            .get_or_insert_with(|| format!("runtime policy could not be confirmed: {reason}"));
    }
    match runtime_attestation_for_backend(spec.backend, inspection.ps, inspection.inspect, guard) {
        RuntimeAttestation::Clean(_) => {
            if compose_hardening_required(spec)
                && spec
                    .compose_spec()
                    .is_some_and(|compose| compose.has_service())
                && service_id.is_none()
            {
                anyhow::bail!(
                    "Compose runtime inspection did not identify exactly one running container for the requested service; refusing hardened launch"
                );
            }
            report.compose_container_id = service_id;
            Ok(report)
        }
        RuntimeAttestation::Unverified(reason) => {
            if compose_hardening_required(spec) {
                anyhow::bail!("Compose runtime inspection {reason}; refusing hardened launch");
            }
            report.compose_container_id = None;
            report
                .compose_unverified
                .get_or_insert_with(|| format!("Compose runtime inspection {reason}"));
            Ok(report)
        }
        RuntimeAttestation::Refused(refusal) => {
            let mut argv = target.engine.clone();
            argv.extend([
                "-p".into(),
                project.to_owned(),
                "down".into(),
                "--remove-orphans".into(),
            ]);
            let argv = target.control_argv(&argv);
            {
                let outcome = run_bounded(
                    &argv,
                    COMPOSE_DOWN_TIMEOUT,
                    Capture {
                        stdout: Some(4096),
                        stderr: Some(COMPOSE_CONFIG_STDERR_LIMIT),
                    },
                );
                if !matches!(
                    outcome,
                    ProcOutcome::Exited { status, .. } | ProcOutcome::Read { status, .. }
                        if status.success()
                ) {
                    tracing::warn!(target: "thegn::sandbox", project, "failed to stop refused Compose project");
                }
            }
            Err(anyhow::Error::new(refusal))
        }
    }
}

/// Compose prefix for a pinned effective config.
fn pinned_prefix(
    target: &ComposeTarget,
    project: &str,
    pinned: &Path,
    project_dir: &Path,
) -> Vec<String> {
    let mut v = target.engine.clone();
    v.extend([
        "-f".into(),
        pinned.to_string_lossy().into_owned(),
        "--project-directory".into(),
        project_dir.to_string_lossy().into_owned(),
        "-p".into(),
        project.to_string(),
    ]);
    append_profiles(&mut v, &target.profiles);
    v
}

/// `docker compose … up -d [service runServices…]` using a pinned config.
fn pinned_up_argv(
    target: &ComposeTarget,
    project: &str,
    c: &ComposeSpec,
    pinned: &Path,
    project_dir: &Path,
) -> Vec<String> {
    let mut v = pinned_prefix(target, project, pinned, project_dir);
    v.extend(["up".into(), "-d".into()]);
    if let Some(svc) = &c.service {
        v.push(svc.clone());
    }
    v.extend(c.run_services.iter().cloned());
    v
}

/// `docker compose … ps --status running --quiet [service]` using a pinned config.
fn pinned_ps_argv(
    target: &ComposeTarget,
    project: &str,
    c: &ComposeSpec,
    pinned: &Path,
    project_dir: &Path,
) -> Vec<String> {
    let mut v = pinned_prefix(target, project, pinned, project_dir);
    v.extend([
        "ps".into(),
        "--status".into(),
        "running".into(),
        "--quiet".into(),
    ]);
    if let Some(service) = &c.service {
        v.push(service.clone());
    }
    v
}

struct PinnedLaunch {
    up: Vec<String>,
    ps: Vec<String>,
    file: Option<PathBuf>,
}

fn compose_project_dir(compose: &ComposeSpec) -> anyhow::Result<PathBuf> {
    let first_file = compose
        .files
        .first()
        .ok_or_else(|| anyhow::anyhow!("Compose config has no source file"))?;
    if first_file.contains("://") {
        anyhow::bail!("remote Compose file references have unverifiable project directories");
    }
    let absolute_file = std::path::absolute(first_file)?;
    absolute_file
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| anyhow::anyhow!("Compose source file has no project directory"))
}

fn compose_hardening_required(spec: &SandboxSpec) -> bool {
    crate::sandbox::compose_policy_refusal(spec).is_some()
}

/// Isolation class available to admission before a Compose launch has produced
/// runtime evidence. Compose semantics remain user controlled, so this is the
/// host-process class until a provider-specific runtime contract is verified.
pub fn compose_admission_isolation(spec: &SandboxSpec) -> crate::capabilities::IsolationClass {
    if spec.compose_spec().is_some() {
        crate::capabilities::IsolationClass::HostProcess
    } else {
        spec.capabilities().isolation
    }
}

fn default_docker_endpoint() -> &'static str {
    if cfg!(windows) {
        "npipe:////./pipe/docker_engine"
    } else {
        "unix:///var/run/docker.sock"
    }
}

/// Read `DOCKER_HOST` as Docker does: any non-empty value, including
/// whitespace-only, is an explicit host override, while a non-Unicode value is
/// an error instead of an unset variable.
fn docker_host_from_var(
    value: Result<String, std::env::VarError>,
) -> anyhow::Result<Option<String>> {
    match value {
        Ok(host) if !host.is_empty() => Ok(Some(host)),
        Ok(_) | Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            anyhow::bail!("DOCKER_HOST is not valid Unicode; refusing to resolve Docker endpoint")
        }
    }
}

fn docker_host_from_env() -> anyhow::Result<Option<String>> {
    docker_host_from_var(std::env::var("DOCKER_HOST"))
}

fn remote_docker_endpoint(spec: &SandboxSpec) -> Option<String> {
    if let Some(host) = spec
        .oci_host
        .as_deref()
        .map(str::trim)
        .filter(|host| !host.is_empty())
        && !(host.starts_with("unix://") || host.starts_with("npipe://"))
    {
        return Some("sandbox.oci_host selects a non-local endpoint".into());
    }
    if spec.backend == Backend::Docker && spec.oci_host.is_none() {
        let host = match docker_host_from_env() {
            Ok(host) => host,
            Err(error) => return Some(error.to_string()),
        };
        if let Some(host) = host {
            let endpoint = host.trim();
            let endpoint = if endpoint.is_empty() {
                default_docker_endpoint()
            } else {
                endpoint
            };
            if !(endpoint.starts_with("unix://") || endpoint.starts_with("npipe://")) {
                return Some("DOCKER_HOST selects a non-local or unverifiable endpoint".into());
            }
        }
    }
    None
}

fn resolve_docker_target(target: &mut ComposeTarget, spec: &SandboxSpec) -> anyhow::Result<()> {
    let host = if spec.backend == Backend::Docker && spec.oci_host.is_none() {
        docker_host_from_env()?
    } else {
        None
    };
    resolve_docker_target_with(
        target,
        spec,
        host,
        std::env::var("DOCKER_CONTEXT").ok(),
        |argv| {
            use crate::sandbox::proc::{Capture, run_bounded};
            run_bounded(
                argv,
                COMPOSE_CONFIG_TIMEOUT,
                Capture {
                    stdout: Some(4096),
                    stderr: Some(4096),
                },
            )
            .into_stdout()
            .ok()
        },
    )
}

fn resolve_docker_target_with(
    target: &mut ComposeTarget,
    spec: &SandboxSpec,
    host: Option<String>,
    context: Option<String>,
    mut run: impl FnMut(&[String]) -> Option<(bool, String)>,
) -> anyhow::Result<()> {
    if spec.backend != Backend::Docker {
        return Ok(());
    }
    if spec.oci_host.is_some() {
        return Ok(());
    }
    let hardening_required = compose_hardening_required(spec);
    // Match the Docker CLI: any non-empty `DOCKER_HOST` selects the default
    // context and wins over `DOCKER_CONTEXT`, and an empty variable is unset.
    // Otherwise Compose would reach a different daemon than plain `docker`
    // commands (teardown, legacy adoption probes) use.
    let explicit_host = host.filter(|host| !host.is_empty());
    let context = context.filter(|context| !context.is_empty());
    let context_name = if explicit_host.is_some() {
        None
    } else if let Some(context) = context {
        Some(context)
    } else {
        let show = run(&["docker".into(), "context".into(), "show".into()]);
        let Some((true, selected)) = show else {
            if hardening_required {
                anyhow::bail!("Docker context could not be resolved before Compose inspection");
            }
            return Ok(());
        };
        let discovered = selected.trim();
        if discovered.is_empty() {
            if hardening_required {
                anyhow::bail!("Docker context resolution returned an empty context name");
            }
            return Ok(());
        }
        Some(discovered.to_owned())
    };
    let endpoint = if let Some(selected) = context_name.as_deref() {
        let argv = vec![
            "docker".into(),
            "context".into(),
            "inspect".into(),
            "--format".into(),
            "{{.Endpoints.docker.Host}}".into(),
            selected.to_owned(),
        ];
        let inspected = run(&argv);
        let Some((true, endpoint)) = inspected else {
            if hardening_required {
                anyhow::bail!(
                    "Docker daemon endpoint could not be resolved before Compose inspection"
                );
            }
            return Ok(());
        };
        endpoint.trim().to_owned()
    } else if let Some(host) = explicit_host.as_deref() {
        let endpoint = host.trim();
        if endpoint.is_empty() {
            default_docker_endpoint().to_owned()
        } else {
            endpoint.to_owned()
        }
    } else {
        if hardening_required {
            anyhow::bail!("Docker daemon endpoint could not be resolved before Compose inspection");
        }
        return Ok(());
    };
    if !(endpoint.starts_with("unix://") || endpoint.starts_with("npipe://")) {
        if hardening_required {
            anyhow::bail!(
                "Compose hardening requires a verifiable local Docker endpoint; resolved {endpoint}"
            );
        }
        if let Some(context) = context_name {
            target.engine.insert(1, "--context".into());
            target.engine.insert(2, context);
        } else {
            target.engine.insert(1, "-H".into());
            target.engine.insert(2, endpoint);
        }
        return Ok(());
    }
    if let Some(context) = context_name {
        target.engine.insert(1, "--context".into());
        target.engine.insert(2, context);
    } else {
        target.engine.insert(1, "-H".into());
        target.engine.insert(2, endpoint);
    }
    Ok(())
}

fn unresolved_launch_inputs(config: &str) -> anyhow::Result<Option<String>> {
    let value: serde_json::Value = serde_json::from_str(config)?;
    if value
        .get("services")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|services| {
            services.values().any(|service| {
                service
                    .get("env_file")
                    .is_some_and(|files| !files.is_null())
            })
        })
    {
        return Ok(Some("service env_file values remain late-bound".into()));
    }
    if value
        .get("secrets")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|secrets| {
            secrets.values().any(|secret| {
                secret
                    .get("environment")
                    .is_some_and(|environment| !environment.is_null())
            })
        })
    {
        return Ok(Some(
            "environment-backed Compose secrets remain late-bound".into(),
        ));
    }
    Ok(None)
}

/// Persist Compose's effective JSON and build the launch commands from it.
/// Compose config JSON doubles literal `$` as `$$`, so parsing the pinned file
/// preserves escaped bind sources and command strings instead of interpolating
/// them again from the shell environment or project `.env`.
fn pin_inspected_config(
    state_home: &Path,
    project: &str,
    target: &ComposeTarget,
    compose: &ComposeSpec,
    project_dir: &Path,
    output: &str,
) -> anyhow::Result<PinnedLaunch> {
    if compose.files.is_empty() {
        anyhow::bail!("Compose config has no source file");
    }
    static PIN_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let directory =
        crate::fsperm::ensure_private_dir_beneath(state_home, Path::new("thegn/compose-labels"))?;
    let pinned = loop {
        let sequence = PIN_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("l{:x}{sequence:x}.pinned.json", std::process::id());
        let mut file = match directory.create_owner_only_exclusive(&name) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        };
        use std::io::Write as _;
        if let Err(error) = file
            .write_all(output.as_bytes())
            .and_then(|()| file.sync_all())
        {
            drop(file);
            if directory.remove_file(&name).is_err() {
                tracing::debug!(name, "unable to remove incomplete pinned Compose config");
            }
            return Err(error.into());
        }
        break directory.path().join(name);
    };
    let up = target.control_argv(&pinned_up_argv(
        target,
        project,
        compose,
        &pinned,
        project_dir,
    ));
    let ps = target.control_argv(&pinned_ps_argv(
        target,
        project,
        compose,
        &pinned,
        project_dir,
    ));
    Ok(PinnedLaunch {
        up,
        ps,
        file: Some(pinned),
    })
}

/// Run Compose startup and confirm at least one intended service is running.
pub(crate) fn run_up_checked(
    up: &[String],
    ps: &[String],
    up_timeout: Duration,
    ps_timeout: Duration,
) -> Result<(), ComposeError> {
    use crate::sandbox::proc::{Capture, ProcOutcome, run_bounded};

    let up_outcome = run_bounded(
        up,
        up_timeout,
        Capture {
            stdout: None,
            stderr: Some(64 * 1024),
        },
    );
    let (up_success, up_code) = match &up_outcome {
        ProcOutcome::Exited { status, .. } | ProcOutcome::Read { status, .. } => {
            (status.success(), status.code())
        }
        ProcOutcome::Timeout(_) => return Err(ComposeError::Timeout),
        ProcOutcome::Cancelled(error) => return Err(ComposeError::Cancelled(error.clone())),
        ProcOutcome::OutputLimit(_) => return Err(ComposeError::OutputLimit),
        ProcOutcome::Spawn(_) => return Err(ComposeError::Spawn),
        ProcOutcome::Supervise(error) => return Err(ComposeError::Supervise(error.clone())),
        ProcOutcome::Wait(error) => return Err(ComposeError::Wait(error.clone())),
    };
    if !up_success {
        let (stderr, stderr_error) = match up_outcome.try_into_stderr() {
            Ok((_, stderr)) => (stderr, None),
            Err(error) => (format!("<stderr capture failed: {error}>"), Some(error)),
        };
        return Err(ComposeError::Exit {
            code: up_code,
            stderr,
            stderr_error,
        });
    }
    if let Err(error) = up_outcome.try_into_stderr() {
        return Err(compose_capture_failure(error));
    }

    let ps_outcome = run_bounded(
        ps,
        ps_timeout,
        Capture {
            stdout: Some(4096),
            stderr: Some(4096),
        },
    );
    let (ps_success, ps_code) = match &ps_outcome {
        ProcOutcome::Exited { status, .. } | ProcOutcome::Read { status, .. } => {
            (status.success(), status.code())
        }
        ProcOutcome::Timeout(_) => return Err(ComposeError::Timeout),
        ProcOutcome::Cancelled(error) => return Err(ComposeError::Cancelled(error.clone())),
        ProcOutcome::OutputLimit(_) => return Err(ComposeError::OutputLimit),
        ProcOutcome::Spawn(_) => return Err(ComposeError::Spawn),
        ProcOutcome::Supervise(error) => return Err(ComposeError::Supervise(error.clone())),
        ProcOutcome::Wait(error) => return Err(ComposeError::Wait(error.clone())),
    };
    if !ps_success {
        let (stderr, stderr_error) = match ps_outcome.try_into_stderr() {
            Ok((_, stderr)) => (stderr, None),
            Err(error) => (format!("<stderr capture failed: {error}>"), Some(error)),
        };
        return Err(ComposeError::Exit {
            code: ps_code,
            stderr,
            stderr_error,
        });
    }
    let (_, running) = ps_outcome
        .try_into_stdout()
        .map_err(compose_capture_failure)?;
    if running.trim().is_empty() {
        return Err(ComposeError::NotRunning);
    }
    Ok(())
}

/// Inspect effective config before starting it. Tool availability failures permit
/// launch with a weaker attestation report; malformed successful output refuses.
fn up_attested(
    config: &[String],
    up: &[String],
    ps: &[String],
    guard: &ComposeGuard,
    blocked_env: Option<&[String]>,
    timeouts: (Duration, Duration, Duration),
    pin: impl FnOnce(&str) -> anyhow::Result<PinnedLaunch>,
) -> anyhow::Result<EnsureReport> {
    use crate::sandbox::proc::{ProcOutcome, run_bounded_stdout_or_fail};

    // Fail at the cap: draining on would report an oversized config from a
    // still-running tool as a timeout, which permits an unverified launch.
    let inspection = run_bounded_stdout_or_fail(
        config,
        timeouts.0,
        COMPOSE_CONFIG_STDOUT_LIMIT,
        COMPOSE_CONFIG_STDERR_LIMIT,
    );
    let status = match &inspection {
        ProcOutcome::Exited { status, .. } => Some((status.success(), status.code())),
        ProcOutcome::Read { status, .. } => Some((status.success(), status.code())),
        ProcOutcome::Timeout(_)
        | ProcOutcome::Cancelled(_)
        | ProcOutcome::OutputLimit(_)
        | ProcOutcome::Spawn(_)
        | ProcOutcome::Supervise(_)
        | ProcOutcome::Wait(_) => None,
    };
    let require_verified = blocked_env.is_some();
    let blocked_env = blocked_env.unwrap_or_default();
    if require_verified && !matches!(status, Some((true, _))) {
        return Err(anyhow::anyhow!(
            "Compose environment policy could not be verified ({}); refusing to launch while blocked environment keys are configured: {}",
            inspection_failure(&inspection),
            blocked_env.join(", ")
        ));
    }
    // Too much output is the repository's doing, not a missing tool: launching
    // here would let an oversized config skip the protected-bind check.
    if let ProcOutcome::OutputLimit(error) = &inspection {
        return Err(anyhow::anyhow!(
            "effective Compose config could not be verified: {error}"
        ));
    }
    let mut inspected_config = None;
    let verified = match status {
        Some((true, _)) => {
            let failure = inspection_failure(&inspection);
            let complete = inspection.stdout_at_eof();
            match inspection.try_into_stdout() {
                // A partial document may parse yet omit a protected bind.
                Ok((true, _)) if !complete => {
                    return Err(anyhow::anyhow!(
                        "effective Compose config could not be verified: {}",
                        thegn_proc::ProcError::Read {
                            which: thegn_proc::Which::Stdout
                        }
                    ));
                }
                Ok((true, output)) => {
                    match protected_binds_with_classes(&output, &guard.protected, &guard.classes) {
                        Ok(Some(refusal)) => return Err(anyhow::Error::new(refusal)),
                        Ok(None) => {}
                        Err(error) => {
                            return Err(anyhow::anyhow!(
                                "effective Compose config could not be verified: {error}"
                            ));
                        }
                    }
                    match blocked_environment_refusal(&output, blocked_env) {
                        Ok(Some((service, key))) => {
                            return Err(anyhow::anyhow!(
                                "Compose service '{service}' sets environment key '{key}' that the sandbox policy blocks; remove it from the Compose environment"
                            ));
                        }
                        Ok(None) => {}
                        Err(error) => {
                            return Err(anyhow::anyhow!(
                                "effective Compose environment could not be verified: {error}"
                            ));
                        }
                    }
                    if require_verified
                        && let Some(reason) =
                            unresolved_launch_inputs(&output).map_err(|error| {
                                anyhow::anyhow!(
                                    "effective Compose config could not be verified: {error}"
                                )
                            })?
                    {
                        return Err(anyhow::anyhow!(
                            "effective Compose launch inputs could not be pinned: {reason}"
                        ));
                    }
                    inspected_config = Some(output);
                    None
                }
                Ok((false, _)) => {
                    return Err(anyhow::anyhow!(
                        "effective Compose config inspection did not succeed: {}",
                        failure
                    ));
                }
                Err(error) => {
                    return Err(anyhow::anyhow!(
                        "effective Compose config could not be verified: {error}"
                    ));
                }
            }
        }
        Some((false, code)) => Some(format!(
            "Compose config exited with status {code:?} ({})",
            inspection_failure(&inspection)
        )),
        None => Some(format!(
            "Compose config inspection failed: {}",
            inspection_failure(&inspection)
        )),
    };
    let (launch_up, launch_ps, pinned_file) =
        match (verified.is_none(), inspected_config.as_deref()) {
            (true, Some(output)) => {
                let pinned = pin(output)?;
                (pinned.up, pinned.ps, pinned.file)
            }
            (true, None) => return Err(anyhow::anyhow!("inspected Compose config missing")),
            (false, _) => (up.to_vec(), ps.to_vec(), None),
        };
    let launch_result = run_up_checked(&launch_up, &launch_ps, timeouts.1, timeouts.2);
    if let Some(path) = pinned_file
        && let Err(error) = std::fs::remove_file(path)
    {
        tracing::debug!(target: "thegn::sandbox", %error, "unable to remove pinned Compose config");
    }
    launch_result?;
    Ok(EnsureReport {
        compose_unverified: verified,
        compose_container_id: None,
    })
}

/// Mark an open-profile launch as unverified without discarding a config
/// inspection failure: that reason says protected binds were never checked.
fn lower_trust_report(report: EnsureReport) -> EnsureReport {
    EnsureReport {
        compose_unverified: Some(report.compose_unverified.unwrap_or_else(|| {
            "open Compose profile uses user supplied policy at lower trust".into()
        })),
        compose_container_id: None,
    }
}

/// Finalize a Compose launch report. Runtime attestation supplies the reason
/// when config inspection succeeded, while a config-inspection failure remains
/// first; the open-profile trust notice is only a fallback.
fn finalize_compose_report(
    target: &ComposeTarget,
    compose: &ComposeSpec,
    project: &str,
    guard: &ComposeGuard,
    spec: &SandboxSpec,
    report: EnsureReport,
) -> anyhow::Result<EnsureReport> {
    let report = attest_runtime(target, compose, project, guard, spec, report)?;
    if compose_hardening_required(spec) {
        Ok(report)
    } else {
        Ok(lower_trust_report(report))
    }
}

fn inspection_failure(outcome: &crate::sandbox::proc::ProcOutcome) -> String {
    use crate::sandbox::proc::ProcOutcome;

    match outcome {
        ProcOutcome::Spawn(error)
        | ProcOutcome::Timeout(error)
        | ProcOutcome::Cancelled(error)
        | ProcOutcome::OutputLimit(error)
        | ProcOutcome::Supervise(error)
        | ProcOutcome::Wait(error) => error.to_string(),
        ProcOutcome::Read { error, .. } => error.to_string(),
        ProcOutcome::Exited { status, .. } if !status.success() => {
            format!("exited with status {:?}", status.code())
        }
        ProcOutcome::Exited { .. } => "captured output could not be verified".into(),
    }
}

/// Start the declared project and verify its requested service is running.
pub(crate) fn up_and_verify(
    spec: &SandboxSpec,
    compose: &ComposeSpec,
    guard: &ComposeGuard,
) -> anyhow::Result<EnsureReport> {
    let mut target = ComposeTarget::for_spec(spec)?;
    let hardening_required = compose_hardening_required(spec);
    if let Some((variant, capabilities)) = compose_variant_capabilities(spec.backend)
        && hardening_required
        && !capabilities.enforce_requested_hardening
    {
        anyhow::bail!(
            "{variant:?} Compose cannot enforce the requested sandbox hardening; refusing launch"
        );
    }
    if hardening_required
        && matches!(&spec.placement, Placement::Local)
        && let Some(reason) = remote_docker_endpoint(spec)
    {
        anyhow::bail!("{reason}; refusing hardened Compose launch");
    }
    if hardening_required && !matches!(&spec.placement, Placement::Local) {
        anyhow::bail!(
            "remote Compose placements cannot verify hardened launch inputs; refusing launch"
        );
    }
    if matches!(&spec.placement, Placement::Local) {
        resolve_docker_target(&mut target, spec)?;
    }
    let project_dir = compose_project_dir(compose)?;
    if hardening_required && project_dir.join(".env").exists() {
        anyhow::bail!(
            "project .env may change between Compose inspection and launch; refusing hardened Compose launch"
        );
    }
    let state_home = crate::util::xdg_state_home();
    let project = probe_project(&state_home, spec, &target);
    if matches!(&spec.placement, Placement::Local) {
        register_project(
            &state_home,
            &project,
            &spec.worktree,
            spec.backend,
            spec.oci_host.as_deref(),
        )?;
    }
    let labelled = if matches!(&spec.placement, Placement::Local) {
        let policy = crate::sandbox::expected_policy(spec);
        let existing_path = state_home
            .join("thegn/compose-labels")
            .join(format!("{project}.json"));
        let existing = match std::fs::symlink_metadata(&existing_path) {
            Ok(metadata) if metadata.file_type().is_file() => Some(existing_path),
            Ok(_) => None,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                tracing::debug!(target: "thegn::sandbox", %error, "unable to inspect existing Compose owner-label override");
                None
            }
        };
        let services = enumerate_services(&target, &services_argv(&target, &project, compose));
        labelled_compose_with_policy(
            compose,
            services.as_deref(),
            &owner_identity(),
            existing,
            Some(&policy),
            Some(&spec.worktree),
            |body| {
                let directory = crate::fsperm::ensure_private_dir_beneath(
                    &state_home,
                    std::path::Path::new("thegn/compose-labels"),
                )?;
                directory.write_owner_only_atomic(&format!("{project}.json"), body.as_bytes())
            },
        )
    } else {
        compose.clone()
    };
    if !matches!(&spec.placement, Placement::Local) {
        // Deferred: remote Compose placements do not receive local policy labels.
        if hardening_required
            && let Some(reason) = remote_environment_policy_refusal(&spec.env_block)
        {
            return Err(anyhow::anyhow!(reason));
        }
        let up = target.control_argv(&up_argv(&target, &project, &labelled));
        let ps = target.control_argv(&ps_argv(&target, &project, &labelled));
        run_up_checked(&up, &ps, COMPOSE_UP_TIMEOUT, COMPOSE_PS_TIMEOUT)?;
        return Ok(EnsureReport {
            compose_unverified: Some(if hardening_required {
                "Compose placement is remote; local protected paths were not checked".into()
            } else {
                "open Compose profile uses user supplied policy at lower trust on a remote placement".into()
            }),
            compose_container_id: None,
        });
    }
    let policy = crate::sandbox::expected_policy(spec);
    let supports_container_inspection = compose_variant_capabilities(spec.backend)
        .is_some_and(|(_, capabilities)| capabilities.inspect_container_ids);
    let pre = if supports_container_inspection {
        inspect_project(&target, &labelled, &project)
    } else {
        ProjectInspection {
            ps: None,
            ids: Vec::new(),
            inspect: None,
        }
    };
    let force = recreate_for_policy(&pre.ids, pre.inspect.as_deref(), &policy)
        || (hardening_required
            && recreate_for_runtime_policy(&pre.ids, pre.inspect.as_deref(), spec));
    if force {
        tracing::info!(target: "thegn::sandbox", project, "Compose services carry a stale sandbox policy; recreating");
    }
    let config = target.control_argv(&config_json_argv_in_dir(
        &target,
        &project,
        &labelled,
        &project_dir,
    ));
    let up = target.control_argv(&up_argv(&target, &project, &labelled));
    let up = if force { with_force_recreate(up) } else { up };
    let ps = target.control_argv(&ps_argv(&target, &project, &labelled));
    let report = up_attested(
        &config,
        &up,
        &ps,
        guard,
        if hardening_required {
            Some(spec.env_block.as_slice())
        } else {
            None
        },
        (
            COMPOSE_CONFIG_TIMEOUT,
            COMPOSE_UP_TIMEOUT,
            COMPOSE_PS_TIMEOUT,
        ),
        |output| {
            pin_inspected_config(
                &state_home,
                &project,
                &target,
                compose,
                &project_dir,
                output,
            )
            .map(|pinned| PinnedLaunch {
                up: if force {
                    with_force_recreate(pinned.up)
                } else {
                    pinned.up
                },
                ..pinned
            })
        },
    )?;
    finalize_compose_report(&target, &labelled, &project, guard, spec, report)
}

/// `docker compose … exec [-it] --index 1 [--workdir wd] <service> /bin/sh -lc <script>`.
/// Pin the replica so pane entry and preflight always enter the same container.
/// Pure. `interactive` toggles `-it` (a pane) vs a one-shot exec.
pub(crate) fn exec_argv(
    target: &ComposeTarget,
    project: &str,
    c: &ComposeSpec,
    workdir: Option<&str>,
    script: &str,
    interactive: bool,
) -> Option<Vec<String>> {
    let service = c.service.as_ref()?;
    let mut v = project_prefix(target, project, c);
    v.push("exec".into());
    if interactive {
        v.push("-it".into());
    }
    v.extend(["--index".into(), "1".into()]);
    if let Some(wd) = workdir {
        v.push("--workdir".into());
        v.push(wd.to_string());
    }
    v.push(service.clone());
    v.extend(["/bin/sh".into(), "-lc".into(), script.to_string()]);
    Some(v)
}

/// Build engine-level exec against the full container ID returned by inspect.
/// A vanished container fails at exec and cannot redirect to another replica.
pub(crate) fn exec_container_argv(
    target: &ComposeTarget,
    container_id: &str,
    workdir: Option<&str>,
    script: &str,
    interactive: bool,
) -> Option<Vec<String>> {
    if container_id.is_empty() || target.engine.last().map(String::as_str) != Some("compose") {
        return None;
    }
    let mut argv = target.engine[..target.engine.len() - 1].to_vec();
    argv.push("exec".into());
    if interactive {
        argv.push("-it".into());
    }
    if let Some(workdir) = workdir {
        argv.push("--workdir".into());
        argv.push(workdir.to_owned());
    }
    argv.push(container_id.to_owned());
    argv.extend(["/bin/sh".into(), "-lc".into(), script.to_owned()]);
    Some(argv)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compose_guard_list_unchanged() {
        let runtime = PathBuf::from("/run/user/42");
        let home = PathBuf::from("/home/u");
        let extra = PathBuf::from("/tmp/extra-control.sock");
        let guard = ComposeGuard::for_host_from(
            Path::new("/state"),
            Some(home.clone().into_os_string()),
            Some(runtime.clone().into_os_string()),
            std::slice::from_ref(&extra),
        );

        let mut expected = vec![
            (PathBuf::from("/state/thegn"), "thegn state"),
            (runtime.join("thegn"), "thegn runtime"),
        ];
        for path in [
            ".ssh",
            ".aws",
            ".gnupg",
            ".config/gh",
            ".kube",
            ".docker",
            ".netrc",
            ".git-credentials",
        ] {
            expected.push((home.join(path), "credential"));
        }
        // Snapshot of the engine-socket entries `for_host` listed inline before
        // they moved to `engine_socket_paths`; do not derive this from it.
        expected.push((home.join(".docker/run/docker.sock"), "engine socket"));
        for path in [
            "/var/run/docker.sock",
            "/run/docker.sock",
            "/run/podman/podman.sock",
            "/run/containerd/containerd.sock",
        ] {
            expected.push((PathBuf::from(path), "engine socket"));
        }
        expected.push((runtime.join("podman/podman.sock"), "engine socket"));
        expected.push((extra, "control socket"));

        assert_eq!(
            guard.protected,
            expected
                .iter()
                .map(|(path, _)| path.clone())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            guard.classes,
            expected
                .iter()
                .map(|(_, class)| (*class).to_owned())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn compose_error_display_covers_every_variant() {
        assert_eq!(
            ComposeError::Unsupported { backend: "apple" }.to_string(),
            "Compose is unsupported for backend 'apple'"
        );
        assert_eq!(
            ComposeError::Spawn.to_string(),
            "unable to run Compose command"
        );
        assert_eq!(
            ComposeError::Supervise(thegn_proc::ProcError::Supervise {
                message: "waitid failed".into(),
            })
            .to_string(),
            "unable to supervise Compose command: could not observe the process: waitid failed"
        );
        assert_eq!(
            ComposeError::Cancelled(thegn_proc::ProcError::Cancelled).to_string(),
            "Compose command was cancelled: cancelled"
        );
        assert_eq!(
            ComposeError::Read(thegn_proc::ProcError::Read {
                which: thegn_proc::Which::Stderr,
            })
            .to_string(),
            "unable to read Compose output: could not read stderr to EOF"
        );
        assert_eq!(
            ComposeError::Timeout.to_string(),
            "Compose command timed out"
        );
        assert_eq!(
            ComposeError::Exit {
                code: Some(2),
                stderr: "  boom  ".into(),
                stderr_error: None,
            }
            .to_string(),
            "Compose exited with status Some(2): \"boom\""
        );
        assert_eq!(
            ComposeError::Exit {
                code: Some(7),
                stderr: "<stderr capture failed: stderr exceeded its byte cap>".into(),
                stderr_error: Some(thegn_proc::ProcError::OutputLimit(
                    thegn_proc::Which::Stderr,
                )),
            }
            .to_string(),
            "Compose exited with status Some(7): \"<stderr capture failed: stderr exceeded its byte cap>\" (stderr capture failed: stderr exceeded its byte cap)"
        );
        assert_eq!(
            ComposeError::OutputLimit.to_string(),
            "Compose output exceeded its size limit"
        );
        assert_eq!(
            ComposeError::NotRunning.to_string(),
            "Compose started no running service"
        );
    }

    #[test]
    fn legacy_single_file_roundtrips_as_bare_path() {
        let c = ComposeSpec {
            files: vec!["docker-compose.yml".into()],
            ..Default::default()
        };
        assert_eq!(c.encode(), "docker-compose.yml");
        assert_eq!(ComposeSpec::decode("docker-compose.yml"), c);
        assert!(!c.has_service());
    }

    #[test]
    fn full_spec_roundtrips() {
        let c = ComposeSpec {
            files: vec!["/a/compose.yml".into(), "/a/override.yml".into()],
            service: Some("app".into()),
            run_services: vec!["db".into(), "redis".into()],
        };
        let enc = c.encode();
        assert_eq!(ComposeSpec::decode(&enc), c);
        assert!(c.has_service());
    }

    #[test]
    fn service_only_no_runservices_roundtrips() {
        let c = ComposeSpec {
            files: vec!["c.yml".into()],
            service: Some("web".into()),
            run_services: vec![],
        };
        assert_eq!(ComposeSpec::decode(&c.encode()), c);
    }

    #[test]
    fn compose_profiles_are_resolved_once_and_deduplicated() {
        assert_eq!(parse_compose_profiles(None), Vec::<String>::new());
        assert_eq!(
            parse_compose_profiles(Some("dev, test,dev")),
            vec!["dev".to_owned(), "test".to_owned()]
        );
    }

    #[test]
    fn unresolved_compose_launch_inputs_are_detected() {
        let env_file = r#"{"services":{"worker":{"env_file":"worker.env"}}}"#;
        assert!(
            unresolved_launch_inputs(env_file)
                .unwrap()
                .is_some_and(|reason| reason.contains("env_file"))
        );
        let secret = r#"{"secrets":{"token":{"environment":"TOKEN"}}}"#;
        assert!(
            unresolved_launch_inputs(secret)
                .unwrap()
                .is_some_and(|reason| reason.contains("secrets"))
        );
        assert_eq!(
            unresolved_launch_inputs(r#"{"services":{"worker":{}}}"#).unwrap(),
            None
        );
    }

    #[test]
    fn docker_context_is_resolved_once_and_remote_hardening_is_refused() {
        let mut spec = SandboxSpec {
            backend: Backend::Docker,
            network: crate::config::Network::Nat,
            ..SandboxSpec::default()
        };
        let mut target = ComposeTarget {
            engine: vec!["docker".into(), "compose".into()],
            placement: Placement::Local,
            profiles: Vec::new(),
        };
        let mut active_context = "workbox";
        resolve_docker_target_with(&mut target, &spec, None, None, |argv| {
            match argv.get(2).map(String::as_str) {
                Some("show") => Some((true, active_context.to_owned())),
                Some("inspect") => {
                    active_context = "other-context";
                    Some((true, "unix:///run/docker.sock".into()))
                }
                _ => None,
            }
        })
        .expect("local endpoint resolves");
        assert_eq!(active_context, "other-context");
        assert!(
            target
                .engine
                .windows(2)
                .any(|args| { args == ["--context", "workbox"] })
        );

        spec.read_only_root = true;
        // THE-250-S3: hardening is only required for a spec that carries a
        // Compose config.
        spec.compose = Some("compose.yml".into());
        let mut remote_target = ComposeTarget {
            engine: vec!["docker".into(), "compose".into()],
            placement: Placement::Local,
            profiles: Vec::new(),
        };
        let refusal = resolve_docker_target_with(
            &mut remote_target,
            &spec,
            Some("tcp://example-host:2376".into()),
            None,
            |_| panic!("explicit DOCKER_HOST needs no context inspection"),
        )
        .expect_err("hardened launch must reject remote Docker daemon");
        assert!(
            refusal
                .to_string()
                .contains("verifiable local Docker endpoint")
        );
    }

    #[test]
    fn explicit_docker_host_wins_over_docker_context_like_the_docker_cli() {
        let spec = SandboxSpec {
            backend: Backend::Docker,
            network: crate::config::Network::Nat,
            ..SandboxSpec::default()
        };
        let mut target = ComposeTarget {
            engine: vec!["docker".into(), "compose".into()],
            placement: Placement::Local,
            profiles: Vec::new(),
        };
        resolve_docker_target_with(
            &mut target,
            &spec,
            Some("unix:///run/user/1000/docker.sock".into()),
            Some("other-daemon".into()),
            |argv| panic!("DOCKER_HOST selects the daemon; no context lookup: {argv:?}"),
        )
        .expect("explicit local DOCKER_HOST resolves");
        assert_eq!(
            target.engine,
            vec![
                "docker",
                "-H",
                "unix:///run/user/1000/docker.sock",
                "compose"
            ],
            "Compose must reach the same daemon as plain docker commands"
        );
    }

    #[test]
    fn whitespace_only_docker_host_wins_over_docker_context_with_default_endpoint() {
        let spec = SandboxSpec {
            backend: Backend::Docker,
            network: crate::config::Network::Nat,
            ..SandboxSpec::default()
        };
        let mut target = ComposeTarget {
            engine: vec!["docker".into(), "compose".into()],
            placement: Placement::Local,
            profiles: Vec::new(),
        };
        resolve_docker_target_with(
            &mut target,
            &spec,
            Some(" ".into()),
            Some("workbox".into()),
            |argv| {
                panic!("whitespace-only DOCKER_HOST selects the default endpoint; no context lookup: {argv:?}")
            },
        )
        .expect("whitespace-only DOCKER_HOST uses Docker's default endpoint");
        let expected_endpoint = if cfg!(windows) {
            "npipe:////./pipe/docker_engine"
        } else {
            "unix:///var/run/docker.sock"
        };
        assert_eq!(
            target.engine,
            vec!["docker", "-H", expected_endpoint, "compose"],
            "Compose must reach the default daemon when DOCKER_HOST is whitespace-only"
        );
    }

    #[test]
    fn non_unicode_docker_host_is_not_treated_as_unset() {
        let error = docker_host_from_var(Err(std::env::VarError::NotUnicode(
            std::ffi::OsString::from("not unicode"),
        )))
        .expect_err("non-Unicode DOCKER_HOST must not silently select a context");
        assert!(error.to_string().contains("not valid Unicode"));
        assert_eq!(
            docker_host_from_var(Ok(String::new())).expect("empty DOCKER_HOST is unset"),
            None
        );
        assert_eq!(
            docker_host_from_var(Err(std::env::VarError::NotPresent))
                .expect("absent DOCKER_HOST is unset"),
            None
        );
        assert_eq!(
            docker_host_from_var(Ok(" ".into())).expect("whitespace DOCKER_HOST is explicit"),
            Some(" ".into())
        );
    }

    #[test]
    fn empty_docker_context_is_treated_as_unset() {
        let spec = SandboxSpec {
            backend: Backend::Docker,
            network: crate::config::Network::Nat,
            ..SandboxSpec::default()
        };
        let mut target = ComposeTarget {
            engine: vec!["docker".into(), "compose".into()],
            placement: Placement::Local,
            profiles: Vec::new(),
        };
        resolve_docker_target_with(
            &mut target,
            &spec,
            None,
            Some(String::new()),
            |argv| match argv.get(2).map(String::as_str) {
                Some("show") => Some((true, "workbox\n".into())),
                Some("inspect") => {
                    assert_eq!(argv.last().map(String::as_str), Some("workbox"));
                    Some((true, "unix:///run/docker.sock".into()))
                }
                _ => None,
            },
        )
        .expect("empty DOCKER_CONTEXT falls back to the active context");
        assert_eq!(
            target.engine,
            vec!["docker", "--context", "workbox", "compose"]
        );
    }

    #[test]
    fn unsupported_runtime_inspection_keeps_an_earlier_unverified_reason() {
        let spec = SandboxSpec {
            backend: Backend::Docker,
            network: crate::config::Network::Nat,
            compose: Some("compose.yml".into()),
            ..SandboxSpec::default()
        };
        assert!(!compose_hardening_required(&spec));
        let target = ComposeTarget {
            engine: vec!["docker".into(), "compose".into()],
            placement: Placement::Local,
            profiles: Vec::new(),
        };
        let compose = ComposeSpec::decode("compose.yml");
        let reason = "Compose config exited with status Some(1) (exited with status Some(1))";
        let report = attest_runtime(
            &target,
            &compose,
            "proj",
            &ComposeGuard::default(),
            &spec,
            EnsureReport {
                compose_unverified: Some(reason.into()),
                compose_container_id: None,
            },
        )
        .expect("open profile launch is reported, not refused");
        assert_eq!(report.compose_unverified.as_deref(), Some(reason));

        let fresh = attest_runtime(
            &target,
            &compose,
            "proj",
            &ComposeGuard::default(),
            &spec,
            EnsureReport::default(),
        )
        .expect("open profile launch is reported, not refused");
        assert_eq!(
            fresh.compose_unverified.as_deref(),
            Some("Docker Compose runtime inspection is unsupported")
        );
    }

    #[test]
    fn lower_trust_report_keeps_a_config_inspection_failure() {
        let reason = "Compose config inspection failed: timed out";
        let report = lower_trust_report(EnsureReport {
            compose_unverified: Some(reason.into()),
            compose_container_id: Some("abc".into()),
        });
        assert_eq!(report.compose_unverified.as_deref(), Some(reason));
        assert_eq!(report.compose_container_id, None);
        assert_eq!(
            lower_trust_report(EnsureReport::default())
                .compose_unverified
                .as_deref(),
            Some("open Compose profile uses user supplied policy at lower trust")
        );
    }

    #[test]
    fn open_profile_final_report_keeps_config_failure_else_uses_runtime_reason() {
        let spec = SandboxSpec {
            backend: Backend::Docker,
            network: crate::config::Network::Nat,
            compose: Some("compose.yml".into()),
            ..SandboxSpec::default()
        };
        assert!(!compose_hardening_required(&spec));
        let target = ComposeTarget {
            engine: vec!["docker".into(), "compose".into()],
            placement: Placement::Local,
            profiles: Vec::new(),
        };
        let compose = ComposeSpec::decode("compose.yml");
        let guard = ComposeGuard::default();
        let successful = finalize_compose_report(
            &target,
            &compose,
            "proj",
            &guard,
            &spec,
            EnsureReport::default(),
        )
        .expect("open profile launch is reported, not refused");
        assert_eq!(
            successful.compose_unverified.as_deref(),
            Some("Docker Compose runtime inspection is unsupported")
        );

        let reason = "Compose config failed: timed out";
        let failed = finalize_compose_report(
            &target,
            &compose,
            "proj",
            &guard,
            &spec,
            EnsureReport {
                compose_unverified: Some(reason.into()),
                compose_container_id: None,
            },
        )
        .expect("open profile launch is reported, not refused");
        assert_eq!(failed.compose_unverified.as_deref(), Some(reason));
    }

    #[test]
    fn up_argv_includes_files_project_and_services() {
        let target = ComposeTarget {
            engine: vec!["docker".into(), "compose".into()],
            placement: Placement::Local,
            profiles: vec!["dev".into()],
        };
        let c = ComposeSpec {
            files: vec!["/a/c.yml".into(), "/a/o.yml".into()],
            service: Some("app".into()),
            run_services: vec!["db".into()],
        };
        assert_eq!(
            up_argv(&target, "proj", &c),
            vec![
                "docker",
                "compose",
                "-f",
                "/a/c.yml",
                "-f",
                "/a/o.yml",
                "-p",
                "proj",
                "--profile",
                "dev",
                "up",
                "-d",
                "app",
                "db",
            ]
        );
    }

    #[test]
    fn owner_label_override_labels_every_service_deterministically() {
        let services = vec!["web".into(), "db-1".into(), "bad/name".into()];
        let body = owner_label_override(&services, "profile.hash").expect("valid services");
        assert_eq!(
            body,
            r#"{"services":{"db-1":{"labels":{"thegn.managed":"true","thegn.owner":"profile.hash"}},"web":{"labels":{"thegn.managed":"true","thegn.owner":"profile.hash"}}}}"#
        );
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("valid JSON");
        assert_eq!(
            parsed["services"]["web"]["labels"][OWNED_LABEL.split_once('=').unwrap().0],
            "true"
        );
        assert_eq!(
            parsed["services"]["web"]["labels"][OWNER_LABEL_KEY],
            "profile.hash"
        );
        assert!(parsed["services"].get("bad/name").is_none());
        assert_eq!(owner_label_override(&["bad/name".into()], "owner"), None);
        assert_eq!(owner_label_override(&[], "owner"), None);
    }

    #[test]
    fn compose_service_labels_bind_worktree_and_main_role() {
        let path = Path::new("/repo/live");
        let body = owner_label_override_for_worktree(
            &["web".into()],
            "owner",
            Some("policy-v1"),
            Some(path),
        )
        .expect("valid service label override");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("valid JSON");
        let labels = &parsed["services"]["web"]["labels"];
        let worktree_label =
            crate::sandbox_manage::worktree_label_value(path.as_os_str().as_encoded_bytes());
        assert_eq!(
            labels[crate::sandbox_manage::WORKTREE_LABEL_KEY].as_str(),
            Some(worktree_label.as_str())
        );
        assert_eq!(
            labels[crate::sandbox_manage::ROLE_LABEL_KEY].as_str(),
            Some(crate::sandbox_manage::MAIN_ROLE)
        );
    }

    #[cfg(unix)]
    #[test]
    fn compose_project_locator_preserves_non_utf8_worktree_identity() {
        use std::os::unix::ffi::OsStringExt;

        let first = PathBuf::from(std::ffi::OsString::from_vec(b"/repo/a\xff".to_vec()));
        let second = PathBuf::from(std::ffi::OsString::from_vec(b"/repo/a\xfe".to_vec()));
        let name = "thegn-v2-repo-0123456789abcdef0123456789abcdef";
        assert_ne!(
            hashed_project_name(name, &first),
            hashed_project_name(name, &second)
        );
    }

    #[test]
    fn services_argv_lists_compose_services() {
        let target = ComposeTarget {
            engine: vec!["docker".into(), "compose".into()],
            placement: Placement::Local,
            profiles: vec!["dev".into()],
        };
        let compose = ComposeSpec {
            files: vec!["base.yml".into(), "dev.yml".into()],
            ..Default::default()
        };
        assert_eq!(
            services_argv(&target, "proj", &compose),
            vec![
                "docker",
                "compose",
                "-f",
                "base.yml",
                "-f",
                "dev.yml",
                "-p",
                "proj",
                "--profile",
                "dev",
                "config",
                "--services"
            ]
        );
    }

    #[test]
    fn config_json_argv_uses_the_project_files_and_effective_json_format() {
        let target = ComposeTarget {
            engine: vec!["docker".into(), "compose".into()],
            placement: Placement::Local,
            profiles: vec!["dev".into()],
        };
        let compose = ComposeSpec {
            files: vec!["base.yml".into(), "labels.json".into()],
            service: Some("web".into()),
            run_services: vec!["db".into()],
        };
        assert_eq!(
            config_json_argv(&target, "proj", &compose),
            vec![
                "docker",
                "compose",
                "-f",
                "base.yml",
                "-f",
                "labels.json",
                "-p",
                "proj",
                "--profile",
                "dev",
                "config",
                "--format",
                "json",
                "web",
                "db"
            ]
        );
    }

    #[test]
    fn up_argv_with_override_puts_label_file_last() {
        let target = ComposeTarget {
            engine: vec!["docker".into(), "compose".into()],
            placement: Placement::Local,
            profiles: Vec::new(),
        };
        let compose = ComposeSpec {
            files: vec!["base.yml".into(), "dev.yml".into()],
            ..Default::default()
        };
        let mut labelled = compose.clone();
        labelled.files.push("/state/proj.json".into());
        let argv = up_argv(&target, "proj", &labelled);
        assert_eq!(
            &argv[..10],
            &[
                "docker",
                "compose",
                "-f",
                "base.yml",
                "-f",
                "dev.yml",
                "-f",
                "/state/proj.json",
                "-p",
                "proj"
            ]
        );
        assert_eq!(argv.last().map(String::as_str), Some("-d"));
    }

    #[test]
    fn labelled_compose_writes_override_and_fails_open_to_unlabelled() {
        let compose = ComposeSpec {
            files: vec!["base.yml".into()],
            ..Default::default()
        };
        let mut written = None;
        let labelled = labelled_compose(&compose, Some("web\ndb\n"), "owner", None, |body| {
            written = Some(body.to_owned());
            Ok(PathBuf::from("/private/proj.json"))
        });
        assert_eq!(labelled.files, vec!["base.yml", "/private/proj.json"]);
        let json: serde_json::Value =
            serde_json::from_str(&written.expect("writer called")).expect("valid JSON");
        assert_eq!(json["services"]["web"]["labels"][OWNER_LABEL_KEY], "owner");

        let unchanged = labelled_compose(&compose, Some("web\n"), "owner", None, |_| {
            Err(std::io::Error::other("write denied"))
        });
        assert_eq!(unchanged, compose);
        let unenumerated = labelled_compose(&compose, None, "owner", None, |_| {
            panic!("writer must not run without service enumeration")
        });
        assert_eq!(unenumerated, compose);
    }

    #[test]
    fn labelled_compose_reuses_existing_override_on_transient_failures() {
        let compose = ComposeSpec {
            files: vec!["base.yml".into()],
            ..Default::default()
        };
        let existing = PathBuf::from("/private/proj.json");
        let expected = ComposeSpec {
            files: vec!["base.yml".into(), "/private/proj.json".into()],
            ..Default::default()
        };

        let unenumerated =
            labelled_compose(&compose, None, "owner", Some(existing.clone()), |_| {
                panic!("writer must not run without service enumeration")
            });
        assert_eq!(unenumerated, expected);

        let write_failed =
            labelled_compose(&compose, Some("web\n"), "owner", Some(existing), |_| {
                Err(std::io::Error::other("transient write failure"))
            });
        assert_eq!(write_failed, expected);
    }

    #[test]
    fn policy_recreate_override_stamps_policy_for_every_service() {
        let services = vec!["web".into(), "db".into()];
        let body = owner_label_override_with_policy(&services, "owner", Some("fp1"))
            .expect("valid services");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("valid JSON");
        for service in ["web", "db"] {
            assert_eq!(
                parsed["services"][service]["labels"][crate::sandbox::POLICY_LABEL],
                "fp1"
            );
            assert_eq!(
                parsed["services"][service]["labels"][OWNER_LABEL_KEY],
                "owner"
            );
        }
        assert_eq!(
            owner_label_override_with_policy(&services, "owner", None),
            owner_label_override(&services, "owner")
        );
    }

    #[test]
    fn policy_recreate_decision_table() {
        let ids = ["one".into()];
        let matching = r#"[{"Id":"one-full","Config":{"Labels":{"thegn.policy":"fp1"}}}]"#;
        let different = r#"[{"Id":"one-full","Config":{"Labels":{"thegn.policy":"fp2"}}}]"#;
        let missing = r#"[{"Id":"one-full","Config":{"Labels":null}}]"#;
        let two_ids = ["one".into(), "two".into()];
        let one_matching_one_missing = r#"[{"Id":"one-full","Config":{"Labels":{"thegn.policy":"fp1"}}},{"Id":"two-full","Config":{"Labels":null}}]"#;
        let cases = [
            (&[][..], None, false),
            (&ids[..], None, true),
            (&ids[..], Some("not json"), true),
            (&ids[..], Some("{}"), true),
            (&ids[..], Some(matching), false),
            (&ids[..], Some(different), true),
            (&ids[..], Some(missing), true),
            (
                &ids[..],
                Some(r#"[{"Id":"one-full","Config":{"Labels":{}}}]"#),
                true,
            ),
            (
                &ids[..],
                Some(r#"[{"Id":"replacement","Config":{"Labels":{"thegn.policy":"fp1"}}}]"#),
                true,
            ),
            (
                &ids[..],
                Some(r#"[{"Config":{"Labels":{"thegn.policy":"fp1"}}}]"#),
                true,
            ),
            (&ids[..], Some("[]"), true),
            (&two_ids[..], Some(one_matching_one_missing), true),
        ];
        for (ids, inspect, expected) in cases {
            assert_eq!(recreate_for_policy(ids, inspect, "fp1"), expected);
        }
    }

    #[test]
    fn runtime_policy_labels_require_the_listed_container_ids() {
        let ids = ["one".to_owned()];
        let cases = [
            (
                r#"[{"Id":"one-full","Config":{"Labels":{"thegn.policy":"fp1"}}}]"#,
                true,
            ),
            (
                r#"[{"Id":"replacement","Config":{"Labels":{"thegn.policy":"fp1"}}}]"#,
                false,
            ),
            (
                r#"[{"Id":"one-full","Config":{"Labels":{"thegn.policy":"fp2"}}}]"#,
                false,
            ),
            (r#"[{"Config":{"Labels":{"thegn.policy":"fp1"}}}]"#, false),
            (r#"[]"#, false),
        ];
        for (inspect, expected) in cases {
            assert_eq!(runtime_policy_labels_match(&ids, inspect, "fp1"), expected);
        }
    }

    #[test]
    fn inspected_service_id_is_required_and_entry_targets_that_full_id() {
        let ids = ["short".to_owned()];
        let inspect = r#"[{"Id":"short-full-id","State":{"Running":true},"Config":{"Labels":{"com.docker.compose.service":"web"}}}]"#;
        assert_eq!(
            runtime_service_container_id(&ids, inspect, "web").as_deref(),
            Some("short-full-id")
        );
        assert_eq!(runtime_service_container_id(&ids, inspect, "db"), None);
        let stopped = inspect.replace(r#""Running":true"#, r#""Running":false"#);
        assert_eq!(runtime_service_container_id(&ids, &stopped, "web"), None);
        let target = ComposeTarget {
            engine: vec!["docker".into(), "compose".into()],
            placement: Placement::Local,
            profiles: Vec::new(),
        };
        assert_eq!(
            exec_container_argv(&target, "short-full-id", Some("/work"), "true", false),
            Some(
                vec![
                    "docker",
                    "exec",
                    "--workdir",
                    "/work",
                    "short-full-id",
                    "/bin/sh",
                    "-lc",
                    "true"
                ]
                .into_iter()
                .map(str::to_owned)
                .collect()
            )
        );
    }

    #[test]
    fn strict_runtime_policy_drift_requires_recreation_and_fresh_evidence() {
        let spec = SandboxSpec {
            read_only_root: true,
            ..SandboxSpec::default()
        };
        let ids = ["old".to_owned()];
        let stopped = r#"[{"Id":"old-full","State":{"Running":false}}]"#;
        assert!(recreate_for_runtime_policy(&ids, Some(stopped), &spec));
        assert!(recreate_for_runtime_policy(&ids, None, &spec));
        let running_but_unattested = r#"[{"Id":"old-full","State":{"Running":true}}]"#;
        assert!(recreate_for_runtime_policy(
            &ids,
            Some(running_but_unattested),
            &spec
        ));
        // `runtime_attestation` only attests IDs and liveness (a running,
        // listed container is Clean there); the policy evidence that strict
        // launches need is `runtime_policy_matches`, which this lacks.
        let running: serde_json::Value = serde_json::from_str(running_but_unattested).unwrap();
        assert!(runtime_policy_matches(&running[0], &spec, None).is_err());
    }

    #[test]
    fn policy_recreate_inserts_flag_after_up_d() {
        let target = ComposeTarget {
            engine: vec!["docker".into(), "compose".into()],
            placement: Placement::Local,
            profiles: Vec::new(),
        };
        let compose = ComposeSpec {
            files: vec!["compose.yml".into()],
            service: Some("web".into()),
            run_services: vec!["db".into()],
        };
        let plain = with_force_recreate(up_argv(&target, "proj", &compose));
        let up_index = plain.iter().position(|arg| arg == "up").expect("up arg");
        assert_eq!(
            plain[up_index..up_index + 5]
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["up", "-d", "--force-recreate", "web", "db"]
        );

        let pinned = with_force_recreate(pinned_up_argv(
            &target,
            "proj",
            &compose,
            Path::new("/private/pinned.yml"),
            Path::new("/private"),
        ));
        let up_index = pinned.iter().position(|arg| arg == "up").expect("up arg");
        assert_eq!(
            pinned[up_index..up_index + 5]
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["up", "-d", "--force-recreate", "web", "db"]
        );

        let without_pair = vec!["docker".into(), "compose".into(), "up".into(), "web".into()];
        assert_eq!(with_force_recreate(without_pair.clone()), without_pair);
    }

    #[test]
    fn plan_gc_removes_labelled_compose_replica_of_dead_worktree() {
        // THE-513 keeps legacy (non-v2) locators for explicit migration, so the
        // removable replica uses the v2 locator form.
        let all = vec!["thegn-v2-dead-db-1".to_string()];
        let mine = all.clone();
        let owned = crate::sandbox_manage::plan_gc(&[], &all, Some(&mine), None);
        assert_eq!(owned.remove, all);
        assert!(owned.unverified.is_empty());

        let unlabelled = crate::sandbox_manage::plan_gc(&[], &all, None, None);
        assert!(unlabelled.remove.is_empty());
        assert_eq!(unlabelled.unverified, all);
    }

    #[test]
    fn stale_label_sweep_removes_old_json_files() {
        let anchor = tempfile::tempdir().expect("private temp anchor");
        let directory = crate::fsperm::ensure_private_dir_beneath(
            anchor.path(),
            std::path::Path::new("thegn/compose-labels"),
        )
        .expect("private label directory");
        let path = directory
            .write_owner_only_atomic("proj.json", b"{}")
            .expect("write label file");
        let removed = sweep_stale_label_files_in(
            anchor.path(),
            std::time::SystemTime::now() + Duration::from_secs(2),
            Duration::from_secs(1),
        );
        assert_eq!(removed, 1);
        assert!(!path.exists());
    }

    #[test]
    fn ps_argv_includes_files_project_and_service() {
        let target = ComposeTarget {
            engine: vec!["docker".into(), "compose".into()],
            placement: Placement::Local,
            profiles: Vec::new(),
        };
        let c = ComposeSpec {
            files: vec!["/a/c.yml".into(), "/a/o.yml".into()],
            service: Some("app".into()),
            run_services: vec!["db".into()],
        };
        assert_eq!(
            ps_argv(&target, "proj", &c),
            vec![
                "docker", "compose", "-f", "/a/c.yml", "-f", "/a/o.yml", "-p", "proj", "ps",
                "--status", "running", "--quiet", "app",
            ]
        );
    }

    #[cfg(unix)]
    fn shell(script: &str) -> Vec<String> {
        vec!["sh".into(), "-c".into(), script.into()]
    }

    #[cfg(unix)]
    #[test]
    fn compose_up_timeout_is_bounded() {
        let started = std::time::Instant::now();
        let result = run_up_checked(
            &shell("sleep 5"),
            &shell("echo abc123"),
            Duration::from_millis(200),
            Duration::from_secs(1),
        );
        assert_eq!(result, Err(ComposeError::Timeout));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[test]
    fn compose_up_reaps_descendant_holding_capture_pipe_by_deadline() {
        let started = std::time::Instant::now();
        let result = run_up_checked(
            &shell("sleep 30 & exit 0"),
            &shell("echo abc123"),
            Duration::from_millis(300),
            Duration::from_secs(1),
        );
        assert!(result.is_ok());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[cfg(unix)]
    #[test]
    fn compose_up_reports_nonzero_status_and_bounded_stderr() {
        let result = run_up_checked(
            &shell("echo boom >&2; exit 3"),
            &shell("echo unused"),
            Duration::from_secs(1),
            Duration::from_secs(1),
        );
        assert_eq!(
            result,
            Err(ComposeError::Exit {
                code: Some(3),
                stderr: "boom\n".into(),
                stderr_error: None,
            })
        );
    }

    #[cfg(unix)]
    #[test]
    fn compose_up_spawn_failure_is_reported() {
        assert_eq!(
            run_up_checked(
                &["/nonexistent/thegn-compose-test".into()],
                &shell("echo x"),
                Duration::from_secs(1),
                Duration::from_secs(1),
            ),
            Err(ComposeError::Spawn)
        );
    }

    fn write_adoption_record(state_home: &Path, file_name: &str, body: &str) -> PathBuf {
        crate::fsperm::ensure_private_dir_beneath(state_home, Path::new("thegn/compose-projects"))
            .expect("private adoption directory")
            .write_owner_only_atomic(file_name, body.as_bytes())
            .expect("write adoption record")
    }

    #[test]
    fn adoption_record_sweep_removes_records_of_vanished_worktrees() {
        let state = crate::testenv::IsolatedState::new();
        let state_home = state.state_home();
        std::fs::create_dir_all(&state_home).expect("isolated state home exists");
        let live_record = write_adoption_record(
            &state_home,
            "live.adopted",
            &crate::sandbox::container_name("/live/wt"),
        );
        let gone_record = write_adoption_record(
            &state_home,
            "gone.adopted",
            &crate::sandbox::container_name("/gone/wt"),
        );
        let now = std::time::SystemTime::now() + Duration::from_secs(7200);

        let removed = sweep_stale_adoption_records_in(
            &state_home,
            &["/live/wt".into()],
            now,
            Duration::from_secs(3600),
        );

        assert_eq!(removed, 1);
        assert!(live_record.exists());
        assert!(!gone_record.exists());
    }

    #[test]
    fn adoption_record_sweep_keeps_named_profile_records_of_live_worktrees() {
        let state = crate::testenv::IsolatedState::new();
        let state_home = state.state_home();
        std::fs::create_dir_all(&state_home).expect("isolated state home exists");
        let record = write_adoption_record(
            &state_home,
            "profile.adopted",
            &crate::sandbox::container_name_with_profile("/live/wt", Some("work")),
        );

        let removed = sweep_stale_adoption_records_in(
            &state_home,
            &["/live/wt".into()],
            std::time::SystemTime::now() + Duration::from_secs(7200),
            Duration::from_secs(3600),
        );

        assert_eq!(removed, 0);
        assert!(record.exists());
    }

    #[test]
    fn adoption_record_sweep_keeps_young_records_and_does_nothing_without_a_registry() {
        let state = crate::testenv::IsolatedState::new();
        let state_home = state.state_home();
        std::fs::create_dir_all(&state_home).expect("isolated state home exists");
        let young_record = write_adoption_record(
            &state_home,
            "young.adopted",
            &crate::sandbox::container_name("/gone/wt"),
        );
        let empty_registry_record = write_adoption_record(
            &state_home,
            "empty-registry.adopted",
            &crate::sandbox::container_name("/gone/other"),
        );
        let min_age = Duration::from_secs(3600);

        let young_removed = sweep_stale_adoption_records_in(
            &state_home,
            &["/live/wt".into()],
            std::time::SystemTime::now(),
            min_age,
        );
        let empty_registry_removed = sweep_stale_adoption_records_in(
            &state_home,
            &[],
            std::time::SystemTime::now() + Duration::from_secs(7200),
            min_age,
        );

        assert_eq!(young_removed, 0);
        assert_eq!(empty_registry_removed, 0);
        assert!(young_record.exists());
        assert!(empty_registry_record.exists());
    }

    #[cfg(unix)]
    #[test]
    fn adoption_record_sweep_skips_symlinks_and_foreign_files() {
        let state = crate::testenv::IsolatedState::new();
        let state_home = state.state_home();
        std::fs::create_dir_all(&state_home).expect("isolated state home exists");
        let symlink_target = state_home.join("outside.adopted");
        std::fs::write(&symlink_target, "thegn-gone").expect("write symlink target");
        let adoption_dir = state_home.join("thegn/compose-projects");
        std::fs::create_dir_all(&adoption_dir).expect("create adoption directory");
        let symlink_record = adoption_dir.join("link.adopted");
        std::os::unix::fs::symlink(&symlink_target, &symlink_record)
            .expect("create adoption symlink");
        let notes = write_adoption_record(&state_home, "notes.txt", "thegn-gone");
        let foreign = write_adoption_record(&state_home, "foreign.adopted", "other-gone");
        let oversized_body = format!("thegn-{}", "x".repeat(4096));
        let oversized = write_adoption_record(&state_home, "oversized.adopted", &oversized_body);

        let removed = sweep_stale_adoption_records_in(
            &state_home,
            &["/live/wt".into()],
            std::time::SystemTime::now() + Duration::from_secs(7200),
            Duration::from_secs(3600),
        );

        assert_eq!(removed, 0);
        assert!(std::fs::symlink_metadata(&symlink_record).is_ok());
        assert_eq!(
            std::fs::read_to_string(&symlink_target).unwrap(),
            "thegn-gone"
        );
        assert!(notes.exists());
        assert!(foreign.exists());
        assert!(oversized.exists());
    }

    #[test]
    fn adoption_record_is_stale_table() {
        let live_tokens = vec![
            crate::sandbox::worktree_name_token_for_path(Path::new("/live/wt")),
            crate::sandbox::worktree_name_token_for_path(Path::new("/other/wt")),
        ];
        let live_default = crate::sandbox::container_name("/live/wt");
        let live_profile = crate::sandbox::container_name_with_profile("/other/wt", Some("work"));
        let gone = crate::sandbox::container_name("/gone/wt");
        for (body, expected) in [
            ("thegn-legacy-live", false),
            (gone.as_str(), true),
            (live_default.as_str(), false),
            (live_profile.as_str(), false),
        ] {
            assert_eq!(
                adoption_record_is_stale(body, &live_tokens),
                expected,
                "{body}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn compose_ps_spawn_failure_is_reported() {
        assert_eq!(
            run_up_checked(
                &shell("true"),
                &["/nonexistent/thegn-compose-test".into()],
                Duration::from_secs(1),
                Duration::from_secs(1),
            ),
            Err(ComposeError::Spawn)
        );
    }

    #[cfg(unix)]
    #[test]
    fn compose_ps_reports_exit_status_and_stderr() {
        assert_eq!(
            run_up_checked(
                &shell("true"),
                &shell("echo ps-failed >&2; exit 2"),
                Duration::from_secs(1),
                Duration::from_secs(1),
            ),
            Err(ComposeError::Exit {
                code: Some(2),
                stderr: "ps-failed\n".into(),
                stderr_error: None,
            })
        );
        assert_eq!(
            run_up_checked(
                &shell("true"),
                &shell("head -c 70000 /dev/zero >&2; exit 9"),
                Duration::from_secs(1),
                Duration::from_secs(1),
            ),
            Err(ComposeError::Exit {
                code: Some(9),
                stderr: format!(
                    "<stderr capture failed: {}>",
                    thegn_proc::ProcError::OutputLimit(thegn_proc::Which::Stderr)
                ),
                stderr_error: Some(thegn_proc::ProcError::OutputLimit(
                    thegn_proc::Which::Stderr,
                )),
            })
        );
    }

    #[cfg(unix)]
    #[test]
    fn compose_up_truncated_stderr_preserves_failure_status() {
        assert_eq!(
            run_up_checked(
                &shell("head -c 70000 /dev/zero >&2; exit 7"),
                &shell("echo unused"),
                Duration::from_secs(1),
                Duration::from_secs(1),
            ),
            Err(ComposeError::Exit {
                code: Some(7),
                stderr: format!(
                    "<stderr capture failed: {}>",
                    thegn_proc::ProcError::OutputLimit(thegn_proc::Which::Stderr)
                ),
                stderr_error: Some(thegn_proc::ProcError::OutputLimit(
                    thegn_proc::Which::Stderr,
                )),
            })
        );
    }

    #[cfg(unix)]
    #[test]
    fn compose_up_requires_running_service_and_rejects_oversized_ps_output() {
        assert_eq!(
            run_up_checked(
                &shell("true"),
                &shell("true"),
                Duration::from_secs(1),
                Duration::from_secs(1),
            ),
            Err(ComposeError::NotRunning)
        );
        assert_eq!(
            run_up_checked(
                &shell("true"),
                &shell("echo abc123"),
                Duration::from_secs(1),
                Duration::from_secs(1),
            ),
            Ok(())
        );
        assert_eq!(
            run_up_checked(
                &shell("true"),
                &shell("head -c 5000 /dev/zero"),
                Duration::from_secs(1),
                Duration::from_secs(1),
            ),
            Err(ComposeError::OutputLimit)
        );
        assert_eq!(
            run_up_checked(
                &shell("head -c 70000 /dev/zero >&2"),
                &shell("echo unused"),
                Duration::from_secs(1),
                Duration::from_secs(1),
            ),
            Err(ComposeError::OutputLimit)
        );
    }

    #[test]
    fn exec_argv_interactive_with_workdir() {
        let target = ComposeTarget {
            engine: vec!["docker".into(), "compose".into()],
            placement: Placement::Local,
            profiles: Vec::new(),
        };
        let c = ComposeSpec {
            files: vec!["/a/c.yml".into()],
            service: Some("app".into()),
            run_services: vec![],
        };
        let argv = exec_argv(&target, "proj", &c, Some("/work"), "exec sh", true).unwrap();
        assert_eq!(
            argv,
            vec![
                "docker",
                "compose",
                "-f",
                "/a/c.yml",
                "-p",
                "proj",
                "exec",
                "-it",
                "--index",
                "1",
                "--workdir",
                "/work",
                "app",
                "/bin/sh",
                "-lc",
                "exec sh",
            ]
        );
    }

    #[test]
    fn exec_argv_none_without_service() {
        let target = ComposeTarget {
            engine: vec!["docker".into(), "compose".into()],
            placement: Placement::Local,
            profiles: Vec::new(),
        };
        let c = ComposeSpec {
            files: vec!["c.yml".into()],
            ..Default::default()
        };
        assert!(exec_argv(&target, "proj", &c, None, "s", true).is_none());
    }

    #[test]
    fn exec_argv_pins_first_replica_for_one_shot_exec() {
        let target = ComposeTarget {
            engine: vec!["docker".into(), "compose".into()],
            placement: Placement::Local,
            profiles: Vec::new(),
        };
        let c = ComposeSpec {
            service: Some("app".into()),
            ..Default::default()
        };
        let argv = exec_argv(&target, "proj", &c, None, "true", false).unwrap();
        let exec = argv.iter().position(|arg| arg == "exec").unwrap();
        let after_exec: Vec<&str> = argv[exec + 1..].iter().map(String::as_str).collect();
        assert_eq!(
            after_exec,
            vec!["--index", "1", "app", "/bin/sh", "-lc", "true"]
        );
    }

    fn protected_json(volume: serde_json::Value) -> String {
        serde_json::json!({"services":{"worker":{"volumes":[volume]}}}).to_string()
    }

    #[test]
    fn effective_compose_binds_refuse_protected_sources_and_accept_worktree_and_named_volume() {
        let root = tempfile::tempdir().expect("private tempdir");
        let state = root.path().join("state/thegn");
        std::fs::create_dir_all(&state).unwrap();
        let protected = vec![state.clone()];
        let check = |json: String| protected_binds(&json, &protected).unwrap();
        let long = protected_json(
            serde_json::json!({"type":"bind","source":state.to_string_lossy().into_owned(),"target":"/x"}),
        );
        assert!(check(long).is_some(), "long bind must be refused");
        let short = serde_json::json!({"services":{"worker":{"volumes":[format!("{}:/secret:ro", state.display())]}}}).to_string();
        assert!(check(short).is_some(), "short bind must be refused");
        let ancestor = protected_json(
            serde_json::json!({"type":"bind","source":root.path().to_string_lossy().into_owned(),"target":"/all"}),
        );
        assert!(check(ancestor).is_some(), "ancestor bind must be refused");

        let volume = serde_json::json!({
            "services":{"worker":{"volumes":[{"type":"volume","source":"hostdata","target":"/x"}]}},
            "volumes":{"hostdata":{"driver":"local","driver_opts":{"type":"none","o":"bind","device":state.to_string_lossy().into_owned()}}}
        }).to_string();
        assert!(check(volume).is_some(), "driver_opts bind must be refused");
        let rbind_volume = serde_json::json!({
            "services":{"worker":{"volumes":[{"type":"volume","source":"hostdata","target":"/x"}]}},
            "volumes":{"hostdata":{"driver":"local","driver_opts":{"type":"none","o":"  rbind , rw ","device":state.to_string_lossy().into_owned()}}}
        }).to_string();
        assert!(
            check(rbind_volume).is_some(),
            "driver_opts rbind must be refused"
        );
        for section in ["secrets", "configs"] {
            let mut config = serde_json::json!({"services":{"worker":{}}});
            config[section] =
                serde_json::json!({"auth":{"file":state.to_string_lossy().into_owned()}});
            config["services"]["worker"][section] = serde_json::json!(["auth"]);
            assert!(
                check(config.to_string()).is_some(),
                "file-backed {section} must be refused"
            );
        }
        assert!(
            check(protected_json(
                serde_json::json!({"type":"bind","source":"/work/tree","target":"/src"})
            ))
            .is_none()
        );
        assert!(
            check(
                serde_json::json!({"services":{"worker":{"volumes":["cache:/cache"]}}}).to_string()
            )
            .is_none()
        );
    }

    #[test]
    fn effective_compose_environment_refuses_keys_blocked_by_sandbox_policy() {
        let blocked = vec!["GIT_DIR".to_owned(), "MASTER_TOKEN".to_owned()];
        for (environment, expected_key) in [
            (serde_json::json!({"GIT_DIR": "/host/repo"}), "GIT_DIR"),
            (
                serde_json::json!(["MASTER_TOKEN=interpolated", "PATH=/usr/bin"]),
                "MASTER_TOKEN",
            ),
            (serde_json::json!(["GIT_DIR"]), "GIT_DIR"),
        ] {
            let config = serde_json::json!({
                "services": {"worker": {"environment": environment}}
            })
            .to_string();
            assert_eq!(
                blocked_environment_refusal(&config, &blocked).unwrap(),
                Some(("worker".into(), expected_key.into()))
            );
        }
        let clear = r#"{"services":{"worker":{"environment":{"PATH":"/usr/bin"}}}}"#;
        assert_eq!(blocked_environment_refusal(clear, &blocked).unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_credentials_and_engine_socket_sources_are_refused() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().expect("private tempdir");
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let credential = root.path().join("credential");
        std::fs::create_dir(&credential).unwrap();
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(&credential, &alias).unwrap();
        let symlink =
            protected_json(serde_json::json!({"type":"bind","source":alias,"target":"/x"}));
        assert!(
            protected_binds(&symlink, std::slice::from_ref(&credential))
                .unwrap()
                .is_some()
        );
        for name in [
            ".ssh",
            ".aws",
            ".gnupg",
            ".config/gh",
            ".kube",
            ".docker",
            ".netrc",
            ".git-credentials",
        ] {
            let path = root.path().join(name);
            let config = protected_json(
                serde_json::json!({"type":"bind","source":path,"target":"/credentials"}),
            );
            assert!(
                protected_binds(&config, &[root.path().join(name)])
                    .unwrap()
                    .is_some(),
                "{name} must be refused"
            );
        }
        for socket in [
            "/somewhere/docker.sock",
            "/somewhere/podman.sock",
            "/somewhere/containerd.sock",
        ] {
            let config = protected_json(
                serde_json::json!({"type":"bind","source":socket,"target":"/run/engine.sock"}),
            );
            assert!(
                protected_binds(&config, &[]).unwrap().is_some(),
                "{socket} must be refused"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn up_attested_refuses_before_up_and_launches_unverified_when_inspection_fails() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().expect("private tempdir");
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let marker = root.path().join("up-ran");
        let config_json = serde_json::json!({"services":{"worker":{"volumes":[{"type":"bind","source":"/protected/state","target":"/state"}]}}}).to_string();
        let config_script = format!("printf '%s' '{}'", config_json.replace('\'', "'\\''"));
        let up_script = format!("touch '{}'", marker.display());
        let ps = shell("printf 'container-id\\n'");
        let guard = ComposeGuard {
            protected: vec![PathBuf::from("/protected/state")],
            classes: vec!["thegn state".into()],
        };
        let result = up_attested(
            &shell(&config_script),
            &shell(&up_script),
            &ps,
            &guard,
            None,
            (
                Duration::from_secs(2),
                Duration::from_secs(2),
                Duration::from_secs(2),
            ),
            |_| Err(anyhow::anyhow!("pin must not run after bind refusal")),
        );
        let refusal = result.unwrap_err();
        let refusal = refusal
            .downcast_ref::<ComposeBindRefusal>()
            .expect("protected bind refusal type");
        assert!(refusal.to_string().contains("thegn state"));
        assert!(!marker.exists(), "up must not run after refusal");
        let failed = up_attested(
            &shell("exit 1"),
            &shell(&up_script),
            &ps,
            &guard,
            None,
            (
                Duration::from_secs(2),
                Duration::from_secs(2),
                Duration::from_secs(2),
            ),
            |_| Err(anyhow::anyhow!("pin must not run when inspection fails")),
        )
        .unwrap();
        assert!(failed.compose_unverified.is_some());
        assert!(marker.exists(), "unavailable inspection permits launch");
        std::fs::remove_file(&marker).unwrap();
        let started = std::time::Instant::now();
        let timed = up_attested(
            &shell("sleep 5"),
            &shell(&up_script),
            &ps,
            &guard,
            None,
            (
                Duration::from_millis(200),
                Duration::from_secs(2),
                Duration::from_secs(2),
            ),
            |_| {
                Err(anyhow::anyhow!(
                    "pin must not run when inspection times out"
                ))
            },
        )
        .unwrap();
        assert!(timed.compose_unverified.is_some());
        assert!(
            timed
                .compose_unverified
                .as_deref()
                .unwrap()
                .contains("timed out"),
            "the unverified reason should preserve the timeout cause"
        );
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[cfg(unix)]
    #[test]
    fn successful_but_unverifiable_config_refuses_before_up() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().expect("private tempdir");
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let marker = root.path().join("up-ran");
        let up_script = format!("touch '{}'", marker.display());
        let ps = shell("printf 'container-id\\n'");
        let guard = ComposeGuard {
            protected: Vec::new(),
            ..Default::default()
        };
        let mut cases = vec![
            ("printf 'not-json'".to_owned(), "could not be verified"),
            (
                "head -c 1048577 /dev/zero".to_owned(),
                "exceeded its byte cap",
            ),
            // Still running at the cap, so the runner ends it (`OutputLimit`).
            (
                "head -c 1048577 /dev/zero; sleep 5".to_owned(),
                "exceeded its byte cap",
            ),
        ];
        if std::process::Command::new("setsid")
            .arg("true")
            .status()
            .is_ok_and(|status| status.success())
        {
            // Exit only once the holder has left the process group; the group
            // kill that follows would otherwise close the pipe and win.
            let ready = root.path().join("holder-ready");
            cases.push((
                format!(
                    "setsid sh -c ': > \"{0}\"; exec sleep 5' & \
                     while [ ! -e '{0}' ]; do sleep 0.01; done; exit 0",
                    ready.display()
                ),
                "could not read stdout to EOF",
            ));
        }
        for (config_script, expected) in cases {
            let error = up_attested(
                &shell(&config_script),
                &shell(&up_script),
                &ps,
                &guard,
                None,
                (
                    Duration::from_secs(2),
                    Duration::from_secs(2),
                    Duration::from_secs(2),
                ),
                |_| Err(anyhow::anyhow!("pin must not run for unverifiable config")),
            )
            .expect_err("successful config output that cannot be checked must refuse");
            assert!(error.to_string().contains(expected), "{error:#}");
            assert!(
                !marker.exists(),
                "up must not run after verification failure"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn blocked_compose_environment_refuses_before_up() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().expect("private tempdir");
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let marker = root.path().join("up-ran");
        let config = r#"{"services":{"worker":{"environment":{"GIT_DIR":"/host/repo"}}}}"#;
        let config_script = format!("printf '%s' '{}'", config.replace('\'', "'\\''"));
        let up_script = format!("touch '{}'", marker.display());
        let guard = ComposeGuard::default();
        let error = up_attested(
            &shell(&config_script),
            &shell(&up_script),
            &shell("printf 'container-id\\n'"),
            &guard,
            Some(&["GIT_DIR".into()]),
            (
                Duration::from_secs(2),
                Duration::from_secs(2),
                Duration::from_secs(2),
            ),
            |_| {
                Err(anyhow::anyhow!(
                    "pin must not run after environment refusal"
                ))
            },
        )
        .expect_err("blocked service environment must refuse before launch");
        assert!(error.to_string().contains("GIT_DIR"), "{error:#}");
        assert!(
            !marker.exists(),
            "up must not run after environment refusal"
        );
        let uninspectable_default = up_attested(
            &shell("exit 1"),
            &shell(&up_script),
            &shell("printf 'container-id\\n'"),
            &guard,
            None,
            (
                Duration::from_secs(2),
                Duration::from_secs(2),
                Duration::from_secs(2),
            ),
            |_| Err(anyhow::anyhow!("pin must not run after inspection failure")),
        )
        .expect("open Compose policy must permit warned launch on inspection failure");
        assert!(uninspectable_default.compose_unverified.is_some());
        assert!(marker.exists(), "launch continues for open Compose policy");
        std::fs::remove_file(&marker).unwrap();

        let uninspectable_explicit = up_attested(
            &shell("exit 1"),
            &shell(&up_script),
            &shell("printf 'container-id\\n'"),
            &guard,
            Some(&["GIT_DIR".into(), "EXPLICIT_SECRET".into()]),
            (
                Duration::from_secs(2),
                Duration::from_secs(2),
                Duration::from_secs(2),
            ),
            |_| Err(anyhow::anyhow!("pin must not run after inspection failure")),
        )
        .expect_err("hardened env policy must refuse if config is unavailable");
        assert!(
            uninspectable_explicit
                .to_string()
                .contains("could not be verified")
        );
        assert!(uninspectable_explicit.to_string().contains("GIT_DIR"));
        assert!(
            uninspectable_explicit
                .to_string()
                .contains("exited with status Some(1)")
        );
        assert!(
            !marker.exists(),
            "up must not run without explicit environment attestation"
        );
    }

    #[test]
    fn remote_blocked_compose_environment_refuses_without_local_inspection() {
        assert_eq!(remote_environment_policy_refusal(&[]), None);
        let refusal = remote_environment_policy_refusal(&["GIT_DIR".into()])
            .expect("remote blocked environment must refuse");
        assert!(refusal.contains("remote placement"));
        assert!(refusal.contains("GIT_DIR"));
    }

    #[test]
    fn unverified_compose_is_reported_as_host_process() {
        let base = crate::capabilities::IsolationClass::SharedKernel;
        assert_eq!(
            compose_reported_isolation(base, &EnsureReport::default()),
            base
        );
        assert_eq!(
            compose_reported_isolation(
                base,
                &EnsureReport {
                    compose_unverified: Some("timeout".into()),
                    ..EnsureReport::default()
                }
            ),
            crate::capabilities::IsolationClass::HostProcess
        );
    }

    #[test]
    fn runtime_inspect_refuses_escape_settings_and_protected_binds() {
        let protected = tempfile::tempdir().expect("protected path tempdir");
        let guard = ComposeGuard {
            protected: vec![protected.path().to_path_buf()],
            classes: Vec::new(),
        };
        for (host, setting) in [
            (r#"{"Privileged":true}"#, "privileged: true"),
            (r#"{"NetworkMode":"host"}"#, "network_mode: host"),
            (r#"{"PidMode":"host"}"#, "pid: host"),
            (r#"{"CapAdd":["CAP_SYS_ADMIN"]}"#, "cap_add: CAP_SYS_ADMIN"),
            (r#"{"CapAdd":["cap_sys_admin"]}"#, "cap_add: CAP_SYS_ADMIN"),
            (r#"{"CapAdd":["sys_module"]}"#, "cap_add: SYS_MODULE"),
        ] {
            let json = format!(
                r#"[{{"Name":"/container-1","Config":{{"Labels":{{"com.docker.compose.service":"app"}}}},"HostConfig":{host}}}]"#
            );
            let refusal = judge_runtime_inspect(&json, &guard)
                .expect("valid inspect JSON")
                .expect("escape setting refused");
            assert_eq!(refusal.service, "app");
            assert_eq!(refusal.container, "container-1");
            assert_eq!(refusal.setting, setting);
        }
        let protected_bind = format!("{}/x", protected.path().display());
        for source in [protected_bind, "/var/run/docker.sock".to_owned()] {
            let source_json = serde_json::to_string(&source).unwrap();
            let json = format!(
                r#"[{{"Name":"/container-1","Config":{{"Labels":{{"com.docker.compose.service":"app"}}}},"Mounts":[{{"Type":"bind","Source":{source_json}}}]}}]"#
            );
            let refusal = judge_runtime_inspect(&json, &guard)
                .expect("valid inspect JSON")
                .expect("protected runtime bind refused");
            assert!(refusal.setting.contains(&source), "{}", refusal.setting);
        }
    }

    #[test]
    fn runtime_inspect_allows_other_caps_null_caps_and_unprotected_binds() {
        let unprotected = tempfile::tempdir().expect("unprotected path tempdir");
        let protected = tempfile::tempdir().expect("protected path tempdir");
        let guard = ComposeGuard {
            protected: vec![protected.path().to_path_buf()],
            classes: Vec::new(),
        };
        for host in [r#"{"CapAdd":["NET_ADMIN"]}"#, r#"{"CapAdd":null}"#] {
            let source_json = serde_json::to_string(&unprotected.path().to_string_lossy()).unwrap();
            let json = format!(
                r#"[{{"Name":"/okay","HostConfig":{host},"Mounts":[{{"Type":"bind","Source":{source_json}}}]}}]"#
            );
            assert_eq!(judge_runtime_inspect(&json, &guard).unwrap(), None);
        }
    }

    #[test]
    fn runtime_policy_comparison_checks_each_supported_group_and_missing_evidence() {
        let spec = SandboxSpec {
            network: crate::config::Network::Nat,
            read_only_root: true,
            no_new_privileges: true,
            pids_limit: Some(128),
            add_capabilities: vec!["NET_BIND_SERVICE".into()],
            drop_capabilities: vec!["ALL".into()],
            env: vec![("APP_MODE".into(), "safe".into())],
            env_block: vec!["BLOCKED".into()],
            limits: crate::sandbox::SandboxLimits {
                memory: Some("512MiB".into()),
                cpu: Some("1".into()),
                ..Default::default()
            },
            mounts: vec![crate::sandbox::Mount {
                host: "/work".into(),
                dest: "/workspace".into(),
                ro: false,
                cache: false,
            }],
            ..SandboxSpec::default()
        };
        let baseline = serde_json::json!({
            "HostConfig": {
                "ReadonlyRootfs": true,
                "Privileged": false,
                "SecurityOpt": ["no-new-privileges:true"],
                "NetworkMode": "project_default",
                "CapAdd": ["NET_BIND_SERVICE"],
                "CapDrop": ["ALL"],
                "PidsLimit": 128,
                "Memory": 536870912,
                "CpuQuota": 100000,
                "CpuPeriod": 100000,
                "PortBindings": {},
                "Tmpfs": {"/tmp": "rw,noexec,nosuid"}
            },
            "Config": {"Env": ["APP_MODE=safe"], "User": "1000"},
            "Mounts": [{"Type":"bind","Source":"/work","Destination":"/workspace","RW":true}]
        });
        assert_eq!(
            runtime_policy_matches(&baseline, &spec, Some("1000")),
            Ok(())
        );
        for group in [
            "root",
            "tmp",
            "network",
            "capabilities",
            "privileged",
            "privilege",
            "pids",
            "memory",
            "cpu",
            "environment",
            "uid",
            "ports",
            "mounts",
        ] {
            let mut mismatch = baseline.clone();
            match group {
                "root" => mismatch["HostConfig"]["ReadonlyRootfs"] = serde_json::json!(false),
                "tmp" => mismatch["HostConfig"]["Tmpfs"] = serde_json::json!({}),
                "network" => mismatch["HostConfig"]["NetworkMode"] = serde_json::json!("host"),
                "capabilities" => mismatch["HostConfig"]["CapDrop"] = serde_json::json!([]),
                "privileged" => mismatch["HostConfig"]["Privileged"] = serde_json::json!(true),
                "privilege" => mismatch["HostConfig"]["SecurityOpt"] = serde_json::json!([]),
                "pids" => mismatch["HostConfig"]["PidsLimit"] = serde_json::json!(0),
                "memory" => mismatch["HostConfig"]["Memory"] = serde_json::json!(1073741824_i64),
                "cpu" => mismatch["HostConfig"]["CpuQuota"] = serde_json::json!(200000),
                "environment" => {
                    mismatch["Config"]["Env"] =
                        serde_json::json!(["APP_MODE=safe", "BLOCKED=secret"])
                }
                "uid" => mismatch["Config"]["User"] = serde_json::json!("1001"),
                "ports" => {
                    mismatch["HostConfig"]["PortBindings"] = serde_json::json!({"80/tcp": []})
                }
                "mounts" => mismatch["Mounts"][0]["RW"] = serde_json::json!(false),
                _ => unreachable!(),
            }
            assert!(
                runtime_policy_matches(&mismatch, &spec, Some("1000")).is_err(),
                "{group}"
            );
        }
        for (group, remove) in [
            ("root", "ReadonlyRootfs"),
            ("tmp", "Tmpfs"),
            ("network", "NetworkMode"),
            ("capabilities", "CapDrop"),
            ("privileged", "Privileged"),
            ("privilege", "SecurityOpt"),
            ("pids", "PidsLimit"),
            ("memory", "Memory"),
            ("cpu", "CpuQuota"),
            ("ports", "PortBindings"),
        ] {
            let mut missing = baseline.clone();
            missing["HostConfig"]
                .as_object_mut()
                .unwrap()
                .remove(remove);
            assert!(
                runtime_policy_matches(&missing, &spec, Some("1000")).is_err(),
                "{group}"
            );
        }
        let mut missing_env = baseline.clone();
        missing_env["Config"].as_object_mut().unwrap().remove("Env");
        assert!(runtime_policy_matches(&missing_env, &spec, Some("1000")).is_err());
        let mut missing_user = baseline.clone();
        missing_user["Config"]
            .as_object_mut()
            .unwrap()
            .remove("User");
        assert!(runtime_policy_matches(&missing_user, &spec, Some("1000")).is_err());
        let mut missing_mounts = baseline;
        missing_mounts.as_object_mut().unwrap().remove("Mounts");
        assert!(runtime_policy_matches(&missing_mounts, &spec, Some("1000")).is_err());
        assert!(runtime_policy_matches(&serde_json::json!({}), &spec, None).is_err());
    }

    #[test]
    fn runtime_attestation_fails_closed_for_missing_or_malformed_inspection() {
        let guard = ComposeGuard::default();
        assert!(matches!(
            runtime_attestation(None, None, &guard),
            RuntimeAttestation::Unverified(_)
        ));
        assert!(matches!(
            runtime_attestation(Some(" \n".into()), None, &guard),
            RuntimeAttestation::Unverified(_)
        ));
        assert!(matches!(
            runtime_attestation(Some("id".into()), Some("not-json".into()), &guard),
            RuntimeAttestation::Unverified(_)
        ));
        assert!(matches!(
            runtime_attestation(Some("id".into()), Some(r#"[{}]"#.into()), &guard),
            RuntimeAttestation::Unverified(_)
        ));
        assert_eq!(
            runtime_attestation(
                Some("container-id".into()),
                Some(r#"[{"Id":"container-id-full","State":{"Running":true}}]"#.into()),
                &guard
            ),
            RuntimeAttestation::Clean(vec!["container-id-full".into()])
        );
        assert!(matches!(
            runtime_attestation(
                Some("container-id".into()),
                Some(r#"[{"Id":"different-container"}]"#.into()),
                &guard
            ),
            RuntimeAttestation::Unverified(_)
        ));
        assert!(matches!(
            runtime_attestation(
                Some("container-id-full".into()),
                Some(r#"[{"Id":"container-id"}]"#.into()),
                &guard
            ),
            RuntimeAttestation::Unverified(_)
        ));
        assert!(matches!(
            runtime_attestation(
                Some("one two".into()),
                Some(r#"[{"Id":"one-full"}]"#.into()),
                &guard
            ),
            RuntimeAttestation::Unverified(_)
        ));
        assert!(matches!(
            runtime_attestation(
                Some("container container-id".into()),
                Some(r#"[{"Id":"container-id-full"},{"Id":"other"}]"#.into()),
                &guard
            ),
            RuntimeAttestation::Unverified(_)
        ));
        assert!(matches!(
            judge_runtime_inspect("{}", &guard),
            Err(ConfigParseError(_))
        ));
        assert!(matches!(
            judge_runtime_inspect(r#"[null]"#, &guard),
            Err(ConfigParseError(_))
        ));
        assert!(matches!(
            runtime_attestation(
                Some("id".into()),
                Some(r#"[{"HostConfig":{"Privileged":true}}]"#.into()),
                &guard
            ),
            RuntimeAttestation::Refused(_)
        ));
    }

    #[test]
    fn compose_backend_modes_do_not_claim_unknown_provider_inspection() {
        let guard = ComposeGuard::default();
        let fixture = r#"[{"Id":"container-full-id","State":{"Running":true}}]"#;
        let matrix = [
            (Backend::Docker, ComposeVariant::Docker),
            (Backend::Podman, ComposeVariant::PodmanRootless),
            (Backend::PodmanRootful, ComposeVariant::PodmanRootful),
        ];
        for (backend, expected_variant) in matrix {
            let (variant, capabilities) = compose_variant_capabilities(backend)
                .expect("supported Compose backend has a capability row");
            assert_eq!(variant, expected_variant);
            assert!(!capabilities.inspect_container_ids);
            assert!(!capabilities.attest_runtime_policy);
            assert!(!capabilities.enforce_requested_hardening);
            assert!(matches!(
                runtime_attestation_for_backend(
                    backend,
                    Some("container".into()),
                    Some(fixture.into()),
                    &guard
                ),
                RuntimeAttestation::Unverified(_)
            ));
            let strict = SandboxSpec {
                read_only_root: true,
                compose: Some("compose.yml".into()),
                backend,
                ..SandboxSpec::default()
            };
            assert!(compose_hardening_required(&strict));
        }
        assert!(compose_variant_capabilities(Backend::Apple).is_none());
        assert!(matches!(
            runtime_attestation_for_backend(
                Backend::Apple,
                Some("container".into()),
                Some(fixture.into()),
                &guard
            ),
            RuntimeAttestation::Unverified(_)
        ));
    }

    #[test]
    fn compose_admission_uses_host_process_class_and_disabled_aggregate_limits_stay_open() {
        let base = SandboxSpec {
            compose: Some("compose.yml".into()),
            ..SandboxSpec::default()
        };
        assert_eq!(
            compose_admission_isolation(&base),
            crate::capabilities::IsolationClass::HostProcess
        );

        let mut disabled = base;
        disabled.limits.cpu_total = Some("off".into());
        disabled.limits.memory_total = Some("off".into());
        disabled.limits.memory_swap_total = Some("off".into());
        assert!(!compose_hardening_required(&disabled));
        assert_eq!(
            compose_admission_isolation(&disabled),
            crate::capabilities::IsolationClass::HostProcess
        );

        let non_compose = SandboxSpec::default();
        assert_eq!(
            compose_admission_isolation(&non_compose),
            non_compose.capabilities().isolation
        );
    }

    #[test]
    fn runtime_attestation_argv_is_exact() {
        let target = ComposeTarget {
            engine: vec!["docker".into(), "compose".into()],
            placement: Placement::Local,
            profiles: Vec::new(),
        };
        let compose = ComposeSpec {
            files: vec!["/a/c.yml".into()],
            service: None,
            run_services: Vec::new(),
        };
        assert_eq!(
            project_containers_argv(&target, "proj", &compose),
            vec![
                "docker", "compose", "-f", "/a/c.yml", "-p", "proj", "ps", "--all", "--quiet"
            ]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
        );
        assert_eq!(
            inspect_argv(&["docker".into()], &["id1".into(), "id2".into()]),
            vec!["docker", "inspect", "id1", "id2"]
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            runtime_down_argv(&target, Backend::Docker, None, "proj").unwrap(),
            vec![
                "docker",
                "compose",
                "-p",
                "proj",
                "down",
                "--remove-orphans"
            ]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
        );
    }

    #[test]
    fn pinned_up_and_ps_argv_use_only_the_pinned_file_and_project_directory() {
        let target = ComposeTarget {
            engine: vec![
                "docker".into(),
                "--context".into(),
                "build-host-1".into(),
                "compose".into(),
            ],
            placement: Placement::Local,
            profiles: vec!["dev".into()],
        };
        let compose = ComposeSpec {
            files: vec!["/a/base.yml".into(), "/a/override.yml".into()],
            service: Some("app".into()),
            run_services: vec!["db".into()],
        };
        let pinned = Path::new("/private/effective.json");
        let project_dir = Path::new("/a");
        let up = pinned_up_argv(&target, "proj", &compose, pinned, project_dir);
        let ps = pinned_ps_argv(&target, "proj", &compose, pinned, project_dir);
        for argv in [&up, &ps] {
            assert_eq!(argv.iter().filter(|arg| arg.as_str() == "-f").count(), 1);
            assert!(
                argv.windows(2)
                    .any(|args| args == ["-f", "/private/effective.json"])
            );
            assert!(
                argv.windows(2)
                    .any(|args| args == ["--project-directory", "/a"])
            );
            assert!(argv.windows(2).any(|args| args == ["-p", "proj"]));
            assert!(argv.windows(2).any(|args| args == ["--profile", "dev"]));
            assert!(
                argv.windows(2)
                    .any(|args| args == ["--context", "build-host-1"])
            );
            assert!(
                !argv
                    .iter()
                    .any(|arg| arg == "/a/base.yml" || arg == "/a/override.yml")
            );
        }
        assert_eq!(up.last().map(String::as_str), Some("db"));
        assert_eq!(ps.last().map(String::as_str), Some("app"));
    }

    #[cfg(unix)]
    #[test]
    fn up_attested_launches_the_inspected_config_not_a_mutated_original() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().expect("private tempdir");
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let original = root.path().join("compose.yml");
        let pinned = root.path().join("effective.json");
        let marker = root.path().join("launched.json");
        let inspected = r#"{"services":{"worker":{}}}"#;
        std::fs::write(&original, "original compose file").unwrap();
        let config_script = format!("printf '%s' '{}'", inspected.replace('\'', "'\\''"));
        let guard = ComposeGuard {
            protected: Vec::new(),
            ..Default::default()
        };
        let pin_original = original.clone();
        let pin_pinned = pinned.clone();
        let pin_marker = marker.clone();
        let report = up_attested(
            &shell(&config_script),
            &shell("false"),
            &shell("false"),
            &guard,
            None,
            (
                Duration::from_secs(2),
                Duration::from_secs(2),
                Duration::from_secs(2),
            ),
            move |config| {
                assert_eq!(config, inspected);
                std::fs::write(&pin_original, "mutated after inspection")?;
                std::fs::write(&pin_pinned, config)?;
                let up = shell(&format!(
                    "cat '{}' > '{}'",
                    pin_pinned.display(),
                    pin_marker.display()
                ));
                let ps = shell("printf 'container-id\\n'");
                Ok(PinnedLaunch {
                    up,
                    ps,
                    file: Some(pin_pinned),
                })
            },
        )
        .expect("pinned effective config launches");
        assert!(report.compose_unverified.is_none());
        assert_eq!(std::fs::read_to_string(marker).unwrap(), inspected);
        assert_eq!(
            std::fs::read_to_string(original).unwrap(),
            "mutated after inspection"
        );
        assert!(!pinned.exists(), "pinned file is removed after startup");
    }

    #[cfg(unix)]
    #[test]
    fn pin_failure_refuses_before_up() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().expect("private tempdir");
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let marker = root.path().join("up-ran");
        let config = r#"{"services":{"worker":{}}}"#;
        let config_script = format!("printf '%s' '{}'", config.replace('\'', "'\\''"));
        let up_script = format!("touch '{}'", marker.display());
        let guard = ComposeGuard {
            protected: Vec::new(),
            ..Default::default()
        };
        let result = up_attested(
            &shell(&config_script),
            &shell(&up_script),
            &shell("printf 'container-id\\n'"),
            &guard,
            None,
            (
                Duration::from_secs(2),
                Duration::from_secs(2),
                Duration::from_secs(2),
            ),
            |_| Err(anyhow::anyhow!("cannot pin inspected Compose model")),
        );
        assert!(result.is_err(), "pin failure must be returned");
        assert!(!marker.exists(), "up must not run after pin failure");
    }

    #[cfg(unix)]
    #[test]
    fn unverified_inspection_still_launches_the_original_files() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().expect("private tempdir");
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let marker = root.path().join("up-ran");
        let up_script = format!("touch '{}'", marker.display());
        let pin_called = std::cell::Cell::new(false);
        let guard = ComposeGuard {
            protected: Vec::new(),
            ..Default::default()
        };
        let report = up_attested(
            &shell("exit 1"),
            &shell(&up_script),
            &shell("printf 'container-id\\n'"),
            &guard,
            None,
            (
                Duration::from_secs(2),
                Duration::from_secs(2),
                Duration::from_secs(2),
            ),
            |_| {
                pin_called.set(true);
                Err(anyhow::anyhow!("pin must not run"))
            },
        )
        .expect("inspection unavailable keeps the owner decision");
        assert!(report.compose_unverified.is_some());
        assert!(marker.exists(), "original up argv must be used");
        assert!(
            !pin_called.get(),
            "pin closure is only used after verified inspection"
        );
    }

    #[cfg(unix)]
    #[test]
    fn pin_inspected_config_writes_owner_only_file_and_uses_compose_source_directory() {
        use std::os::unix::fs::PermissionsExt as _;

        let state = crate::testenv::IsolatedState::new();
        let target = ComposeTarget {
            engine: vec!["docker".into(), "compose".into()],
            placement: Placement::Local,
            profiles: vec!["dev".into()],
        };
        let compose = ComposeSpec {
            files: vec![
                "/workspace/project/compose.yml".into(),
                "override.yml".into(),
            ],
            service: Some("app".into()),
            run_services: vec!["db".into()],
        };
        let output = r#"{"services":{"app":{"environment":{"FROM_HOST":"resolved"},"profiles":["dev"],"volumes":[{"source":"$${X}"}]}}}"#;
        let state_home = state.state_home();
        std::fs::create_dir_all(&state_home).expect("isolated state home exists");
        let project_dir = Path::new("/workspace/project");
        let pinned =
            pin_inspected_config(&state_home, "proj", &target, &compose, project_dir, output)
                .expect("effective config is pinned");
        let file = pinned.file.as_ref().expect("pinned file is returned");
        assert_eq!(std::fs::read_to_string(file).unwrap(), output);
        assert_eq!(
            std::fs::metadata(file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        for argv in [&pinned.up, &pinned.ps] {
            assert!(
                argv.windows(2)
                    .any(|args| args == ["--project-directory", "/workspace/project"])
            );
            assert!(
                argv.windows(2)
                    .any(|args| args == ["-f", file.to_str().unwrap()])
            );
            assert_eq!(argv.iter().filter(|arg| arg.as_str() == "-f").count(), 1);
            assert!(argv.windows(2).any(|args| args == ["--profile", "dev"]));
        }

        let second = pin_inspected_config(
            &state_home,
            "proj",
            &target,
            &compose,
            project_dir,
            "{\"services\":{\"second\":{}}}",
        )
        .expect("concurrent invocation receives a separate pinned file");
        assert_ne!(pinned.file, second.file);
        assert_eq!(std::fs::read_to_string(file).unwrap(), output);
        assert_eq!(
            std::fs::read_to_string(second.file.as_ref().unwrap()).unwrap(),
            "{\"services\":{\"second\":{}}}"
        );

        let empty = ComposeSpec::default();
        let result =
            pin_inspected_config(&state_home, "empty", &target, &empty, project_dir, output);
        match result {
            Err(error) => assert!(error.to_string().contains("no source file")),
            Ok(_) => panic!("missing Compose source file must refuse pinning"),
        }
    }

    // Regression: two concurrent launches of one project shared
    // `<project>.pinned.json`, so the first to finish deleted the file the
    // second had not yet handed to `compose up`.
    #[test]
    fn pin_inspected_config_gives_each_launch_its_own_file() {
        let state = crate::testenv::IsolatedState::new();
        let state_home = state.state_home();
        std::fs::create_dir_all(&state_home).expect("isolated state home exists");
        let target = ComposeTarget {
            engine: vec!["docker".into(), "compose".into()],
            placement: Placement::Local,
            profiles: Vec::new(),
        };
        let compose = ComposeSpec {
            files: vec!["/workspace/project/compose.yml".into()],
            service: Some("app".into()),
            run_services: Vec::new(),
        };
        let project = "p".repeat(243);
        let first = pin_inspected_config(
            &state_home,
            &project,
            &target,
            &compose,
            Path::new("/workspace/project"),
            "{\"a\":1}",
        )
        .expect("first launch pins");
        let second = pin_inspected_config(
            &state_home,
            &project,
            &target,
            &compose,
            Path::new("/workspace/project"),
            "{\"b\":2}",
        )
        .expect("second launch pins");
        let (first, second) = (first.file.unwrap(), second.file.unwrap());
        assert_ne!(first, second);
        std::fs::remove_file(&first).expect("first launch cleans up its own file");
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "{\"b\":2}");
        assert!(
            second
                .file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with(".json"),
            "the stale-label sweep still matches pinned files"
        );
        assert!(second.file_name().unwrap().to_string_lossy().len() <= 255);
    }

    // Regression: an empty `HOME` or `XDG_RUNTIME_DIR` produced cwd-relative
    // protected entries (`thegn`, `.ssh`, `podman/podman.sock`), which
    // `path_reaches_protected` resolves against the process cwd.
    #[test]
    fn compose_guard_treats_empty_home_and_runtime_dir_as_unset() {
        let guard =
            ComposeGuard::for_host_from(Path::new("/state"), Some("".into()), Some("".into()), &[]);
        for unwanted in ["thegn", ".ssh", "podman/podman.sock"] {
            assert!(!guard.protected.contains(&PathBuf::from(unwanted)));
        }
        assert_eq!(guard.protected.len(), guard.classes.len());
        let unset = ComposeGuard::for_host_from(Path::new("/state"), None, None, &[]);
        assert_eq!(guard.protected, unset.protected);
        assert_eq!(guard.classes, unset.classes);

        let set = ComposeGuard::for_host_from(
            Path::new("/state"),
            Some("/home/u".into()),
            Some("/run/user/42".into()),
            &[],
        );
        assert!(set.protected.contains(&PathBuf::from("/run/user/42/thegn")));
        assert!(set.protected.contains(&PathBuf::from("/home/u/.ssh")));
    }

    // Regression: without per-entry classes the refusal named the class of the
    // first classifiable protected entry (`.ssh` → "credential") even when the
    // bind reached a different entry.
    #[test]
    fn protected_binds_classifies_by_the_entry_the_source_reaches() {
        let protected = vec![
            PathBuf::from("/home/u/.ssh"),
            PathBuf::from("/srv/state/thegn"),
        ];
        let json = protected_json(
            serde_json::json!({"type":"bind","source":"/srv/state/thegn/run","target":"/x"}),
        );
        let refusal = protected_binds(&json, &protected)
            .unwrap()
            .expect("state bind is refused");
        assert_eq!(refusal.class, "thegn state");
        let json = protected_json(
            serde_json::json!({"type":"bind","source":"/home/u/.ssh","target":"/x"}),
        );
        assert_eq!(
            protected_binds(&json, &protected).unwrap().unwrap().class,
            "credential"
        );
    }

    #[test]
    fn hashed_project_name_is_path_specific_stable_and_keeps_prefix() {
        let name = "thegn-w-my-repo";
        let first = hashed_project_name(name, Path::new("/w/my.repo"));
        let second = hashed_project_name(name, Path::new("/w/my-repo"));
        assert_ne!(first, second);
        assert_eq!(first, hashed_project_name(name, Path::new("/w/my.repo")));
        assert!(first.starts_with("thegn-"));
        assert!(
            first
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
        );
        assert!(first.rsplit('-').next().unwrap().len() == 6);
        assert!(
            first
                .rsplit('-')
                .next()
                .unwrap()
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        );
    }

    #[test]
    fn legacy_working_directory_uses_component_prefixes() {
        assert!(legacy_owned_by(
            "/w/my.repo/.devcontainer\n",
            Path::new("/w/my.repo")
        ));
        assert!(!legacy_owned_by(
            "/w/my-repo/.devcontainer\n",
            Path::new("/w/my.repo")
        ));
        assert!(!legacy_owned_by("relative/path\n", Path::new("/w/my.repo")));
    }

    #[test]
    fn teardown_projects_for_hashes_every_worktree_path_and_adds_legacy_only_when_adopted() {
        let state_home = tempfile::tempdir().unwrap();
        let name = "thegn-feature";
        let first = Path::new("/host/wt");
        let second = Path::new("/workspace");
        let first_hashed = hashed_project_name(name, first);
        let second_hashed = hashed_project_name(name, second);

        assert_eq!(
            teardown_projects_for(state_home.path(), name, &[first, second, first]),
            vec![first_hashed.clone(), second_hashed.clone()]
        );
        let directory = crate::fsperm::ensure_private_dir_beneath(
            state_home.path(),
            Path::new("thegn/compose-projects"),
        )
        .unwrap();
        directory
            .write_owner_only_atomic(&format!("{second_hashed}.adopted"), name.as_bytes())
            .unwrap();
        assert_eq!(
            teardown_projects_for(state_home.path(), name, &[first, second]),
            vec![first_hashed, second_hashed, name.to_string()]
        );
    }

    #[test]
    fn teardown_projects_in_includes_registered_named_profile_projects() {
        let state_home = tempfile::tempdir().unwrap();
        let worktree = Path::new("/w/my.repo");
        let default_name = crate::sandbox::container_name(&worktree.to_string_lossy());
        let profile_name =
            crate::sandbox::container_name_with_profile(&worktree.to_string_lossy(), Some("work"));
        let project = hashed_project_name(&profile_name, worktree);
        register_project(
            state_home.path(),
            &project,
            worktree,
            Backend::Docker,
            Some("tcp://example-host:2376"),
        )
        .unwrap();

        let projects = teardown_projects_in(state_home.path(), worktree);
        assert!(projects.contains(&project));
        assert!(projects.contains(&hashed_project_name(&default_name, worktree)));
        let records = registered_project_records(state_home.path(), worktree);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].backend, Backend::Docker);
        assert_eq!(
            records[0].oci_host.as_deref(),
            Some("tcp://example-host:2376")
        );
    }

    #[test]
    fn registered_project_record_matches_trailing_space_worktree_exactly() {
        let state_home = tempfile::tempdir().unwrap();
        let worktree = Path::new("/w/my.repo ");
        let project = hashed_project_name("thegn-work", worktree);
        register_project(state_home.path(), &project, worktree, Backend::Podman, None).unwrap();

        let records = registered_project_records(state_home.path(), worktree);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].project, project);
        assert!(registered_project_records(state_home.path(), Path::new("/w/my.repo")).is_empty());
    }

    #[test]
    fn registering_same_project_on_another_daemon_keeps_both_routes() {
        let state_home = tempfile::tempdir().unwrap();
        let worktree = Path::new("/w/my.repo");
        let project = hashed_project_name("thegn-work", worktree);
        register_project(
            state_home.path(),
            &project,
            worktree,
            Backend::Docker,
            Some("tcp://example-host:2376"),
        )
        .unwrap();
        register_project(state_home.path(), &project, worktree, Backend::Podman, None).unwrap();

        let records = registered_project_records(state_home.path(), worktree);
        assert_eq!(records.len(), 2);
        assert!(records.iter().any(|record| {
            record.backend == Backend::Docker
                && record.oci_host.as_deref() == Some("tcp://example-host:2376")
        }));
        assert!(
            records
                .iter()
                .any(|record| { record.backend == Backend::Podman && record.oci_host.is_none() })
        );
    }

    #[cfg(unix)]
    #[test]
    fn redirected_compose_registry_cannot_supply_teardown_targets() {
        let state_home = tempfile::tempdir().unwrap();
        let redirected = tempfile::tempdir().unwrap();
        let worktree = Path::new("/w/my.repo");
        let profile_name =
            crate::sandbox::container_name_with_profile(&worktree.to_string_lossy(), Some("work"));
        let project = hashed_project_name(&profile_name, worktree);
        let filename = project_record_name(
            worktree,
            &project,
            Backend::Docker,
            Some("tcp://example-host:2376"),
        );
        std::fs::write(
            redirected.path().join(filename),
            worktree.to_string_lossy().as_bytes(),
        )
        .unwrap();
        std::fs::create_dir_all(state_home.path().join("thegn")).unwrap();
        std::os::unix::fs::symlink(
            redirected.path(),
            state_home.path().join("thegn/compose-projects"),
        )
        .unwrap();

        let records = registered_project_records(state_home.path(), worktree);
        assert!(records.is_empty());
        let default_name = crate::sandbox::container_name(&worktree.to_string_lossy());
        assert_eq!(
            teardown_projects_in(state_home.path(), worktree),
            vec![hashed_project_name(&default_name, worktree)]
        );
    }
}
