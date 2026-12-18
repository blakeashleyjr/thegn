//! Host-owned provider seam for the optional `devcontainer` CLI.
//!
//! The core only discovers, parses, classifies, and trust-gates a
//! `devcontainer.json`. This module owns the process boundary: executable
//! discovery, bounded version probing, `up`, and `exec` argv construction.
//! Callers receive an opaque session and never need to know CLI-specific flags.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use sha2::{Digest as Sha2Digest, Sha256};

const CLI_NAME: &str = "devcontainer";
const SUPPORTED_CLI_VERSION: &str = "0.70.0";
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const START_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const MAX_DEVCONTAINER_CONFIG_BYTES: u64 = 1024 * 1024;
const MAX_DEVCONTAINER_REFERENCE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_DEVCONTAINER_CLOSURE_BYTES: u64 = 64 * 1024 * 1024;
static START_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[path = "devcontainer_startup.rs"]
pub(crate) mod startup;

#[derive(Debug)]
pub(crate) struct PreparedStartup {
    command: Command,
    handle: DevcontainerHandle,
}

pub(crate) enum StartupVerification {
    Verified(String),
    Rejected(String),
    CleanupFailed(String),
}

/// A concrete local OCI endpoint that both the devcontainer CLI and later
/// host-side inspection/removal can address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OciEndpoint {
    pub executable: PathBuf,
    pub context: OciEndpointContext,
}

/// Endpoint context carried with the selected executable. This lane supports
/// only the local daemon; remote daemon contexts remain on native OCI startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OciEndpointContext {
    Local,
}

impl OciEndpointContext {
    fn apply_to_command(self, command: &mut Command, endpoint: &OciEndpoint) {
        if self == Self::Local
            && endpoint
                .executable
                .file_name()
                .is_some_and(|name| name == std::ffi::OsStr::new("docker"))
        {
            // Pin Docker CLI calls to its local default context. This also
            // overrides a pane's ambient DOCKER_HOST/DOCKER_CONTEXT values.
            command.env("DOCKER_CONTEXT", "default");
        }
    }

    fn env_for(self, endpoint: &OciEndpoint) -> Vec<(String, String)> {
        if self == Self::Local
            && endpoint
                .executable
                .file_name()
                .is_some_and(|name| name == std::ffi::OsStr::new("docker"))
        {
            vec![("DOCKER_CONTEXT".into(), "default".into())]
        } else {
            Vec::new()
        }
    }
}

/// Borrowed arguments for one provider startup.
pub(crate) struct ProviderStartInput<'a> {
    pub endpoint: &'a OciEndpoint,
    pub workspace_folder: &'a Path,
    pub config_path: &'a Path,
    pub config_identity: &'a thegn_core::devcontainer_select::SelectedIdentity,
    pub config_digest: &'a [u8; 32],
    pub config_content: &'a [u8],
    pub env: &'a [(String, String)],
}

fn resolve_oci_endpoint_with(
    backend_chain: &[String],
    mut which: impl FnMut(&str) -> Option<PathBuf>,
) -> Option<OciEndpoint> {
    let mut selected = None;
    for backend in backend_chain {
        let binary = match backend.as_str() {
            "podman-rootless" => "podman",
            "docker" => "docker",
            // The native resolver tries rootful Podman before Docker. If it is
            // available, this provider cannot preserve its sudo invocation.
            "podman-rootful" | "rootful-podman" => {
                if selected.is_none() && which("podman").is_some() {
                    return None;
                }
                continue;
            }
            _ => {
                // Native selection walks every configured backend in order.
                // If an earlier usable backend is outside the CLI contract,
                // do not skip it and silently choose a later OCI engine.
                if let Some(native) = thegn_core::sandbox::Backend::parse(backend)
                    && !native.binary().is_empty()
                    && which(native.binary()).is_some()
                {
                    return None;
                }
                continue;
            }
        };
        let Some(executable) = which(binary) else {
            continue;
        };
        if selected.is_some() {
            return None;
        }
        selected = Some(OciEndpoint {
            executable,
            context: OciEndpointContext::Local,
        });
    }
    selected
}

pub(crate) fn resolve_oci_endpoint(sb: &thegn_core::config::SandboxConfig) -> Option<OciEndpoint> {
    if !sb.oci_host.trim().is_empty() || !sb.oci_runtime.trim().is_empty() {
        return None;
    }
    resolve_oci_endpoint_with(&sb.backend_chain, |binary| {
        if binary == "docker" && !docker_context_is_default() {
            return None;
        }
        let path = thegn_core::util::which_path(binary).map(PathBuf::from)?;
        let path = path.canonicalize().ok()?;
        if !path.is_file() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if path.metadata().ok()?.permissions().mode() & 0o111 == 0 {
                return None;
            }
        }
        Some(path)
    })
}

fn docker_context_is_default() -> bool {
    if std::env::var_os("DOCKER_HOST").is_some() || std::env::var_os("DOCKER_CONTEXT").is_some() {
        return false;
    }
    let config_dir = std::env::var_os("DOCKER_CONFIG")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".docker")));
    let Some(config_path) = config_dir.map(|dir| dir.join("config.json")) else {
        return true;
    };
    match std::fs::read_to_string(config_path) {
        Ok(contents) => serde_json::from_str::<serde_json::Value>(&contents)
            .ok()
            .and_then(|value| value.get("currentContext")?.as_str().map(str::to_owned))
            .is_none_or(|context| context == "default"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

/// The provider's bounded capability result, suitable for doctor and status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProbeReport {
    pub state: ProbeState,
    pub executable: Option<String>,
    pub version: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeState {
    Ready,
    Unavailable,
    Degraded,
}

/// The transient status shown beside the existing environment token. This is
/// deliberately a value, not persisted state: it is recomputed from the repo
/// file, trust approvals, and the optional provider probe during hydration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DevcontainerStatus {
    pub variant: String,
    pub state: DevcontainerState,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DevcontainerState {
    Off,
    Ambiguous,
    Invalid,
    Pending,
    Ready,
    Degraded,
}

impl DevcontainerStatus {
    pub(crate) fn token(&self) -> String {
        let label = match self.state {
            DevcontainerState::Off => "off",
            DevcontainerState::Ambiguous => "ambiguous",
            DevcontainerState::Invalid => "invalid",
            DevcontainerState::Pending => "pending",
            DevcontainerState::Ready => "ready",
            DevcontainerState::Degraded => "degraded",
        };
        if self.variant.is_empty() {
            format!("dc:[{label}]")
        } else {
            format!("dc:{} [{label}]", self.variant)
        }
    }

    pub(crate) fn state_label(&self) -> &'static str {
        match self.state {
            DevcontainerState::Off => "off",
            DevcontainerState::Ambiguous => "ambiguous",
            DevcontainerState::Invalid => "invalid",
            DevcontainerState::Pending => "pending",
            DevcontainerState::Ready => "ready",
            DevcontainerState::Degraded => "degraded",
        }
    }
}

impl ProbeReport {
    fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            state: ProbeState::Unavailable,
            executable: None,
            version: None,
            reason: Some(reason.into()),
        }
    }

    pub(crate) fn ready(&self) -> bool {
        self.state == ProbeState::Ready
    }
}

/// Whether the optional CLI can preserve the effective thegn sandbox policy.
///
/// `devcontainer up/exec` owns its own container arguments, so it cannot
/// reproduce thegn's hardening profile, network controls, VPN, or isolation
/// floor. Keep the provider branch deliberately narrow: any policy it cannot
/// represent falls through to the native OCI resolver, which is the
/// authoritative path for those settings.
pub(crate) fn can_honor_sandbox(sb: &thegn_core::config::SandboxConfig) -> bool {
    use thegn_core::config::{FileAccess, Network, SandboxBackend, SandboxProfile};

    sb.enabled
        && sb.backend == SandboxBackend::Auto
        && sb.profile == SandboxProfile::Open
        && sb.network.resolved() == Network::Nat
        && sb.network_allow.is_empty()
        && sb.network_block.is_empty()
        && !sb.network_audit
        && !sb.vpn.is_enabled()
        && matches!(
            thegn_core::sandbox_floor::floor_in_force(sb, false),
            thegn_core::config::IsolationFloor::Off
                | thegn_core::config::IsolationFloor::SharedKernel
        )
        // The CLI has no equivalent for thegn's remote daemon or OCI runtime
        // selection. Falling through preserves both the user's endpoint and
        // any stronger userspace/guest-kernel isolation they requested.
        && sb.oci_host.trim().is_empty()
        && sb.oci_runtime.trim().is_empty()
        // The provider always bind-mounts the workspace. It cannot honor a
        // request for unrestricted/custom/empty host-file access.
        && matches!(sb.file_access, FileAccess::Worktree | FileAccess::WorktreePlusCaches)
        // Per-pane ceilings are part of the native sandbox contract and are
        // not represented by the devcontainer CLI.
        && sb.limits.cpu.is_none()
        && sb.limits.memory.is_none()
}

/// Opaque handle returned after `devcontainer up` succeeds.
#[derive(Clone)]
pub(crate) struct DevcontainerHandle {
    executable: PathBuf,
    endpoint: OciEndpoint,
    workspace_folder: PathBuf,
    config_path: PathBuf,
    config_identity: thegn_core::devcontainer_select::SelectedIdentity,
    config_digest: [u8; 32],
    /// Keeps the immutable provider config alive for the lifetime of the
    /// session. It is created beside the original config so relative paths in
    /// Dockerfile/Compose/mount fields retain devcontainer semantics.
    config_snapshot: Arc<tempfile::NamedTempFile>,
    /// Values explicitly admitted by `[sandbox].env_passthrough`. The provider
    /// CLI receives these values for `${localEnv:...}` expansion; all other
    /// host variables are deliberately absent from its environment.
    env: Vec<(String, String)>,
    engine_env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    ownership_label: String,
    container_id: Option<String>,
}

impl std::fmt::Debug for DevcontainerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DevcontainerHandle")
            .field("workspace_folder", &self.workspace_folder)
            .field("config_path", &self.config_path)
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

/// Host implementation seam. The trait is object-safe so a future host-side
/// implementation can replace the CLI without changing launch call sites.
pub(crate) trait DevcontainerProvider: Send + Sync {
    fn probe(&self) -> ProbeReport;
    fn prepare_start(&self, input: ProviderStartInput<'_>) -> anyhow::Result<PreparedStartup>;
    fn verify_start(
        &self,
        _handle: &mut DevcontainerHandle,
        _stdout: &[u8],
        _oversized: bool,
        _failed_up: bool,
    ) -> StartupVerification {
        StartupVerification::CleanupFailed("provider did not verify startup".into())
    }
    fn exec_argv(&self, handle: &DevcontainerHandle, command: &str) -> anyhow::Result<Vec<String>>;
}

/// A started provider session. Its `exec_argv` adapter remains provider-owned;
/// launch code only asks the session for the final argv.
#[derive(Clone)]
pub(crate) struct DevcontainerSession {
    provider: Arc<dyn DevcontainerProvider>,
    handle: DevcontainerHandle,
}

impl std::fmt::Debug for DevcontainerSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DevcontainerSession")
            .field("handle", &self.handle)
            .finish_non_exhaustive()
    }
}

impl DevcontainerSession {
    pub(crate) fn start(
        inputs: startup::StartInputs<'_>,
    ) -> Result<startup::PendingSession, startup::StartFailure> {
        startup::start(inputs)
    }

    pub(crate) fn exec_argv(&self, command: &str) -> anyhow::Result<Vec<String>> {
        self.provider.exec_argv(&self.handle, command)
    }

    fn verify_config(&self) -> anyhow::Result<()> {
        ensure_config_identity(
            &self.handle.workspace_folder,
            &self.handle.config_path,
            &self.handle.config_identity,
        )?;
        ensure_config_contained(
            &self.handle.workspace_folder,
            self.handle.config_snapshot.path(),
        )?;
        verify_config_digest(&self.handle.config_path, &self.handle.config_digest)
    }

    /// Environment additions for the host-side provider `exec` command. The
    /// pane spawn chokepoint supplies its own safe runtime base environment;
    /// these are only the explicitly allowlisted local-env values.
    pub(crate) fn exec_env(&self) -> &[(String, String)] {
        &self.handle.env
    }
}

pub(crate) fn provider() -> Arc<dyn DevcontainerProvider> {
    Arc::new(CliProvider::discover())
}

pub(crate) fn probe() -> ProbeReport {
    provider().probe()
}

#[path = "devcontainer_probe_cache.rs"]
mod probe_cache;

/// Hydration asks only after the shared status classifier establishes demand.
pub(crate) fn cached_probe() -> ProbeReport {
    probe_cache::probe()
}

fn sessions() -> &'static std::sync::Mutex<std::collections::HashMap<String, DevcontainerSession>> {
    static SESSIONS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, DevcontainerSession>>,
    > = std::sync::OnceLock::new();
    SESSIONS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

pub(crate) fn session_for(worktree: &str) -> Option<DevcontainerSession> {
    let session = sessions()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(worktree)
        .cloned()?;
    if let Err(error) = session.verify_config() {
        tracing::warn!(
            target: "thegn::config_trust",
            worktree,
            "devcontainer session invalidated: {error}"
        );
        sessions()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(worktree);
        return None;
    }
    Some(session)
}

#[cfg(all(test, unix))]
pub(crate) fn install_failing_test_session(
    worktree: &str,
    config_path: &Path,
) -> anyhow::Result<()> {
    struct FailingExecProvider;

    impl DevcontainerProvider for FailingExecProvider {
        fn probe(&self) -> ProbeReport {
            ProbeReport::unavailable("test provider")
        }

        fn prepare_start(&self, _input: ProviderStartInput<'_>) -> anyhow::Result<PreparedStartup> {
            anyhow::bail!("test provider cannot start")
        }

        fn exec_argv(
            &self,
            _handle: &DevcontainerHandle,
            _command: &str,
        ) -> anyhow::Result<Vec<String>> {
            anyhow::bail!("fake devcontainer exec failure")
        }
    }

    let content = std::fs::read(config_path)?;
    let digest = config_digest(config_path)?;
    let snapshot = snapshot_config(config_path, &digest, &content)?;
    let handle = DevcontainerHandle {
        executable: "fake-devcontainer".into(),
        endpoint: OciEndpoint {
            executable: "fake-engine".into(),
            context: OciEndpointContext::Local,
        },
        workspace_folder: worktree.into(),
        config_path: config_path.to_path_buf(),
        config_identity: thegn_core::devcontainer_select::capture_selected_identity(
            Path::new(worktree),
            config_path,
        )?,
        config_digest: digest,
        config_snapshot: snapshot,
        env: Vec::new(),
        engine_env: Vec::new(),
        ownership_label: "fixture".into(),
        container_id: Some("0".repeat(64)),
    };
    sessions()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(
            worktree.to_string(),
            DevcontainerSession {
                provider: Arc::new(FailingExecProvider),
                handle,
            },
        );
    Ok(())
}

#[cfg(all(test, unix))]
pub(crate) fn remove_test_session(worktree: &str) {
    sessions()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(worktree);
}

/// Derive the single status decision shared by launch, doctor, and hydration.
/// No process is started here; the caller supplies the already-bounded probe.
pub(crate) fn status_for_selected(
    config: &thegn_core::devcontainer::DevContainer,
    selection: &thegn_core::devcontainer_select::SelectionResult,
    worktree: &Path,
    sandbox: &thegn_core::config::SandboxConfig,
    approvals: &thegn_core::config_resolve::Approvals,
    probe: &ProbeReport,
) -> DevcontainerStatus {
    status_for_selected_with_probe(config, selection, worktree, sandbox, approvals, || {
        probe.clone()
    })
}

fn status_for_selected_with_probe(
    config: &thegn_core::devcontainer::DevContainer,
    selection: &thegn_core::devcontainer_select::SelectionResult,
    worktree: &Path,
    sandbox: &thegn_core::config::SandboxConfig,
    approvals: &thegn_core::config_resolve::Approvals,
    probe: impl FnOnce() -> ProbeReport,
) -> DevcontainerStatus {
    status_for_selected_with_probe_and_endpoint(
        config,
        selection,
        worktree,
        sandbox,
        approvals,
        resolve_oci_endpoint(sandbox).is_some(),
        probe,
    )
}

fn status_for_selected_with_probe_and_endpoint(
    config: &thegn_core::devcontainer::DevContainer,
    selection: &thegn_core::devcontainer_select::SelectionResult,
    worktree: &Path,
    sandbox: &thegn_core::config::SandboxConfig,
    approvals: &thegn_core::config_resolve::Approvals,
    endpoint_available: bool,
    probe: impl FnOnce() -> ProbeReport,
) -> DevcontainerStatus {
    let variant = selection
        .selected
        .as_deref()
        .map(|path| {
            thegn_core::devcontainer_select::relative_path(worktree, path)
                .display()
                .to_string()
        })
        .unwrap_or_default();
    let mut folded = sandbox.clone();
    let allowed = sandbox.env_passthrough.clone();
    let firewall = thegn_core::profile::CredentialFirewall::active();
    let local_env = |key: &str| {
        (allowed.iter().any(|allowed_key| allowed_key == key) && firewall.admits(key))
            .then(|| std::env::var(key).ok())
            .flatten()
    };
    let allow_local_env =
        |key: &str| allowed.iter().any(|allowed_key| allowed_key == key) && firewall.admits(key);
    let workspace_folder = worktree.to_string_lossy().into_owned();
    let ctx = thegn_core::devcontainer::SubstCtx {
        local_workspace_folder: workspace_folder.clone(),
        container_workspace_folder: workspace_folder,
        local_env: &local_env,
        container_env: &|key| config.container_env.get(key).cloned(),
    };
    let outcome = thegn_core::devcontainer_overlay::apply_gated_with_policy(
        config,
        &mut folded,
        &ctx,
        "",
        approvals,
        &allow_local_env,
    );
    let source_present = match &config.source {
        thegn_core::devcontainer::ImageSource::Image(image) => !image.is_empty(),
        thegn_core::devcontainer::ImageSource::Build(_)
        | thegn_core::devcontainer::ImageSource::Compose(_) => true,
    };
    let source_approved = !outcome.pending.iter().any(|request| {
        request.key.starts_with("devcontainer.image")
            || request.key.starts_with("devcontainer.build")
            || request.key.starts_with("devcontainer.compose")
    });
    let inventory = thegn_core::devcontainer::recognized_unapplied(config);
    let user_source_pinned =
        !sandbox.image.is_empty() || sandbox.build.is_some() || sandbox.compose.is_some();
    let provider_eligible = source_present
        && can_honor_sandbox(&folded)
        && endpoint_available
        && !matches!(
            &config.source,
            thegn_core::devcontainer::ImageSource::Compose(_)
        )
        && !user_source_pinned
        && source_approved
        && outcome.substitution.blocked_local_env.is_empty()
        && outcome.raw_cli_mount_eligibility.is_eligible()
        && inventory.refused.is_empty()
        && inventory.reserved.is_empty()
        && inventory.unknown.is_empty()
        // Status does not run `read-configuration`, so it cannot see privilege
        // requests merged from image labels or feature metadata. Until that
        // effective config is checked, retain the native OCI path.
        && !has_unchecked_cli_metadata(config)
        && !outcome.warnings.iter().any(|warning| warning.starts_with("refused:"));
    // Eligibility and every pending request settle before executable discovery.
    // This is the same classifier doctor uses with its already-supplied report.
    let refusal = if !source_present {
        Some((DevcontainerState::Degraded, "no image/build/compose source"))
    } else if !source_approved {
        Some((
            DevcontainerState::Pending,
            "container source awaits trust approval",
        ))
    } else if !outcome.pending.is_empty() {
        Some((
            DevcontainerState::Pending,
            "devcontainer requests await trust approval",
        ))
    } else if !endpoint_available {
        Some((
            DevcontainerState::Degraded,
            "no unambiguous supported OCI endpoint is available for the CLI provider",
        ))
    } else if matches!(
        &config.source,
        thegn_core::devcontainer::ImageSource::Compose(_)
    ) {
        Some((
            DevcontainerState::Degraded,
            "Compose projects use native OCI to keep the engine endpoint consistent",
        ))
    } else if !provider_eligible {
        Some((
            DevcontainerState::Degraded,
            "config contains fields or merged metadata the CLI provider cannot safely apply",
        ))
    } else {
        None
    };
    if let Some((state, reason)) = refusal {
        return DevcontainerStatus {
            variant,
            state,
            reason: Some(reason.into()),
        };
    }
    let probe = probe();
    DevcontainerStatus {
        variant,
        state: if probe.ready() {
            DevcontainerState::Ready
        } else {
            DevcontainerState::Degraded
        },
        reason: probe.reason,
    }
}

fn has_unchecked_cli_metadata(config: &thegn_core::devcontainer::DevContainer) -> bool {
    !config.features.is_empty()
        || match &config.source {
            thegn_core::devcontainer::ImageSource::Image(image) => !image.is_empty(),
            thegn_core::devcontainer::ImageSource::Build(_)
            | thegn_core::devcontainer::ImageSource::Compose(_) => true,
        }
}

/// Discover and classify the repo config for read-only surfaces. Selection
/// errors are status too: users should be able to see why a variant did not
/// become active without starting a provider or applying repo-authored data.
pub(crate) fn status_for_worktree(
    cfg: &thegn_core::config::Config,
    repo_root: &Path,
    worktree: &Path,
    environment: &thegn_core::env::Environment,
    approvals: &thegn_core::config_resolve::Approvals,
    probe: impl FnOnce() -> ProbeReport,
) -> Option<DevcontainerStatus> {
    // An explicitly uncontained local environment is a deliberate execution
    // choice, not a failed devcontainer launch. Hide repo devcontainer status
    // there and, consistently with launch/provisioning, do not solicit approvals
    // for config that cannot affect the pane.
    if !environment.sandbox.enabled
        || (environment.placement.is_local()
            && environment.sandbox.backend == thegn_core::config::SandboxBackend::None)
    {
        return None;
    }
    let sandbox = &environment.sandbox;
    if sandbox.devcontainer == thegn_core::config::DevcontainerMode::Off {
        return Some(DevcontainerStatus {
            variant: String::new(),
            state: DevcontainerState::Off,
            reason: Some("disabled by [sandbox] devcontainer = off".into()),
        });
    }
    let selection = thegn_core::devcontainer_select::select_and_parse(
        worktree,
        Some(&cfg.repo_devcontainer_selector(repo_root)),
    );
    if selection.candidates.is_empty() {
        return None;
    }
    let Some(config) = selection.config.as_ref() else {
        let (state, reason) = match selection.error.as_ref() {
            Some(thegn_core::devcontainer_select::SelectionError::Ambiguous(_)) => (
                DevcontainerState::Ambiguous,
                "multiple devcontainer variants require a selector".to_string(),
            ),
            Some(error) => (DevcontainerState::Invalid, error.to_string()),
            None => (
                DevcontainerState::Invalid,
                "devcontainer config unavailable".into(),
            ),
        };
        return Some(DevcontainerStatus {
            variant: String::new(),
            state,
            reason: Some(reason),
        });
    };
    Some(status_for_selected_with_probe(
        config, &selection, worktree, sandbox, approvals, probe,
    ))
}

struct CliProvider {
    executable: Option<PathBuf>,
}

impl CliProvider {
    fn attribute_container(
        &self,
        handle: &DevcontainerHandle,
        reported_id: Option<&str>,
    ) -> Option<String> {
        let mut list = Command::new(&handle.endpoint.executable);
        list.args(["ps", "-aq", "--filter"])
            .arg(format!("label=thegn.owner={}", handle.ownership_label));
        apply_endpoint_command(handle, &mut list);
        let limits = thegn_proc::Limits {
            stdout: thegn_proc::Stream::HeadOrFail { cap: 16 * 1024 },
            stderr: thegn_proc::Stream::Head { cap: 16 * 1024 },
            ..thegn_proc::Limits::silent(START_TIMEOUT)
        };
        let result = thegn_proc::run(&mut list, &limits, &AtomicBool::new(false));
        if !result.success() || result.error().is_some() || result.stdout.truncated {
            return None;
        }
        let ids: Vec<_> = String::from_utf8(result.stdout.bytes)
            .ok()?
            .lines()
            .map(str::trim)
            .filter(|id| id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .map(str::to_ascii_lowercase)
            .collect();
        if ids.len() != 1 || reported_id.is_some_and(|id| !id.eq_ignore_ascii_case(&ids[0])) {
            return None;
        }
        Some(ids[0].clone())
    }

    fn discover() -> Self {
        Self {
            executable: thegn_core::util::which_pathbuf(CLI_NAME),
        }
    }

    #[cfg(test)]
    fn with_executable(path: impl Into<PathBuf>) -> Self {
        Self {
            executable: Some(path.into()),
        }
    }

    fn executable(&self) -> anyhow::Result<&Path> {
        self.executable
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("`{CLI_NAME}` not found on PATH"))
    }
}

impl DevcontainerProvider for CliProvider {
    fn probe(&self) -> ProbeReport {
        let Some(executable) = self.executable.as_deref() else {
            return ProbeReport::unavailable(format!("`{CLI_NAME}` not found on PATH"));
        };
        let mut command = Command::new(executable);
        command.arg("--version");
        probe_command(executable, command, PROBE_TIMEOUT)
    }

    fn prepare_start(&self, input: ProviderStartInput<'_>) -> anyhow::Result<PreparedStartup> {
        let ProviderStartInput {
            endpoint,
            workspace_folder,
            config_path,
            config_identity,
            config_digest,
            config_content,
            env,
        } = input;
        if endpoint.executable.is_file() {
            let mut engine_probe = Command::new(&endpoint.executable);
            engine_probe.arg("info");
            endpoint
                .context
                .apply_to_command(&mut engine_probe, endpoint);
            let engine_probe = crate::bounded_git_probe::capture_capability(
                engine_probe,
                PROBE_TIMEOUT,
                16 * 1024,
            )?;
            anyhow::ensure!(
                engine_probe.status.success(),
                "selected OCI engine is unavailable; using native OCI fallback"
            );
        }
        let executable = self.executable()?.to_path_buf();
        // Local config checks first, so a stale or swapped config is named as
        // such whatever CLI is installed; the CLI pin still precedes every
        // provider command (preflight and `up`).
        ensure_config_identity(workspace_folder, config_path, config_identity)?;
        let snapshot = snapshot_config(config_path, config_digest, config_content)?;
        let provider_config_path = snapshot.path().to_path_buf();
        // Later provider operations pass these paths through UTF-8 argv, so
        // reject unrepresentable paths before the `up` command can start.
        cli_path_string(&executable)?;
        cli_path_string(workspace_folder)?;
        cli_path_string(&provider_config_path)?;
        let mut version_command = Command::new(&executable);
        version_command.arg("--version");
        let version = probe_command(&executable, version_command, PROBE_TIMEOUT);
        anyhow::ensure!(
            version.ready() && version.version.as_deref() == Some(SUPPORTED_CLI_VERSION),
            "unsupported `{CLI_NAME}` version; expected {SUPPORTED_CLI_VERSION}"
        );
        let provider_env = provider_env(env);
        let invocation_time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let ownership_label = format!(
            "thegn-start-{}-{}-{}",
            std::process::id(),
            invocation_time,
            START_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        preflight_merged_configuration(
            &executable,
            endpoint,
            workspace_folder,
            &provider_config_path,
            &provider_env,
        )?;
        let mut command = Command::new(&executable);
        command
            .args(["up", "--docker-path"])
            .arg(&endpoint.executable)
            .args(["--workspace-folder"])
            .arg(workspace_folder)
            .args(["--config"])
            .arg(&provider_config_path)
            .args(["--id-label"])
            .arg(format!("thegn.owner={ownership_label}"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // The CLI reads the raw repository config and may evaluate
        // `${localEnv:NAME}` itself. Clear the inherited launcher environment
        // before restoring only safe runtime plumbing and the effective
        // sandbox allowlist, so vendor parsing cannot read an arbitrary host
        // secret.
        command.env_clear();
        for (key, value) in &provider_env {
            command.env(key, value);
        }
        endpoint.context.apply_to_command(&mut command, endpoint);
        // Keep the final check adjacent to the child spawn. The earlier check
        // rejects a stale path before any provider setup; this one closes the
        // setup window immediately before the CLI reads the config.
        // The child receives the immutable snapshot, so a repository edit
        // after this check cannot change what the provider parses. Keep the
        // check for the expected stale-session behavior.
        ensure_config_identity(workspace_folder, config_path, config_identity)?;
        verify_config_digest(config_path, config_digest)?;
        Ok(PreparedStartup {
            command,
            handle: DevcontainerHandle {
                executable,
                endpoint: endpoint.clone(),
                workspace_folder: workspace_folder.to_path_buf(),
                config_path: config_path.to_path_buf(),
                config_identity: config_identity.clone(),
                config_digest: *config_digest,
                config_snapshot: snapshot,
                env: env.to_vec(),
                engine_env: {
                    let mut engine_env = provider_env;
                    engine_env.extend(
                        endpoint
                            .context
                            .env_for(endpoint)
                            .into_iter()
                            .map(|(key, value)| (key.into(), value.into())),
                    );
                    engine_env
                },
                ownership_label,
                container_id: None,
            },
        })
    }

    fn verify_start(
        &self,
        handle: &mut DevcontainerHandle,
        stdout: &[u8],
        oversized: bool,
        failed_up: bool,
    ) -> StartupVerification {
        let reported_id = (!oversized)
            .then(|| parse_up_container_id(stdout))
            .flatten();
        let Some(container_id) = self.attribute_container(handle, reported_id.as_deref()) else {
            return StartupVerification::CleanupFailed(
                "could not uniquely attribute a full container ID to this devcontainer invocation"
                    .into(),
            );
        };
        let mut inspect = Command::new(&handle.endpoint.executable);
        inspect.args(["container", "inspect", &container_id]);
        apply_endpoint_command(handle, &mut inspect);
        let inspect_limits = thegn_proc::Limits {
            stdout: thegn_proc::Stream::HeadOrFail { cap: 1024 * 1024 },
            stderr: thegn_proc::Stream::Head { cap: 16 * 1024 },
            ..thegn_proc::Limits::silent(START_TIMEOUT)
        };
        let output = thegn_proc::run(&mut inspect, &inspect_limits, &AtomicBool::new(false));
        if !output.success()
            || output.stdout.truncated
            || !output.stdout.eof
            || output.error().is_some()
        {
            return self.remove_rejected_container(
                handle,
                &container_id,
                "container inspect failed or exceeded its output limit",
            );
        }
        let value: serde_json::Value = match serde_json::from_slice(&output.stdout.bytes) {
            Ok(value) => value,
            Err(_) => {
                return self.remove_rejected_container(
                    handle,
                    &container_id,
                    "container inspect returned invalid JSON",
                );
            }
        };
        let inspected_id = value
            .as_array()
            .filter(|items| items.len() == 1)
            .and_then(|items| items[0].get("Id"))
            .and_then(serde_json::Value::as_str);
        if !inspected_id.is_some_and(|id| id.eq_ignore_ascii_case(&container_id)) {
            return self.remove_rejected_container(
                handle,
                &container_id,
                "container inspect did not identify the created container",
            );
        }
        if failed_up {
            return self.remove_rejected_container(
                handle,
                &container_id,
                "devcontainer up exited unsuccessfully",
            );
        }
        let env_value = |name: &str| {
            handle
                .engine_env
                .iter()
                .find(|(key, _)| key == std::ffi::OsStr::new(name))
                .map(|(_, value)| value.clone())
        };
        let home = env_value("HOME");
        let runtime = env_value("XDG_RUNTIME_DIR");
        let mut sockets = thegn_core::sandbox_runtime_escape::engine_socket_paths(
            home.as_deref().map(Path::new),
            runtime.as_deref().map(Path::new),
        );
        sockets.push(thegn_core::util::xdg_state_home().join("thegn"));
        if let Some(runtime_dir) = runtime {
            sockets.push(PathBuf::from(runtime_dir).join("thegn"));
        }
        let verification =
            match thegn_core::devcontainer_privilege::requests_from_inspect(&value, &sockets) {
                Ok(requests)
                    if thegn_core::devcontainer_privilege::compare(&requests, &[])
                        == thegn_core::devcontainer_privilege::PrivilegeVerdict::Allowed =>
                {
                    StartupVerification::Verified(container_id.clone())
                }
                _ => self.remove_rejected_container(
                    handle,
                    &container_id,
                    "created container requested disallowed privileges",
                ),
            };
        if oversized && matches!(&verification, StartupVerification::Verified(_)) {
            return self.remove_rejected_container(
                handle,
                &container_id,
                "devcontainer up output exceeded 1 MiB",
            );
        }
        if reported_id.is_none() && matches!(&verification, StartupVerification::Verified(_)) {
            return self.remove_rejected_container(
                handle,
                &container_id,
                "devcontainer up output did not report a valid full container ID",
            );
        }
        verification
    }

    fn exec_argv(&self, handle: &DevcontainerHandle, command: &str) -> anyhow::Result<Vec<String>> {
        ensure_config_identity(
            &handle.workspace_folder,
            &handle.config_path,
            &handle.config_identity,
        )?;
        ensure_config_contained(&handle.workspace_folder, handle.config_snapshot.path())?;
        verify_config_digest(&handle.config_path, &handle.config_digest)?;
        // argv is a Vec<String>: a lossy conversion would replace non-UTF-8
        // bytes and point the provider at a different path, so refuse instead.
        // The CLI accepts the command after the workspace/config options. Keep
        // it as one shell command so the core's normalized command semantics
        // and init hooks remain unchanged.
        let id = handle
            .container_id
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("devcontainer session has no verified container ID"))?;
        Ok(vec![
            cli_path_string(&handle.executable)?,
            "exec".into(),
            "--docker-path".into(),
            handle.endpoint.executable.display().to_string(),
            "--workspace-folder".into(),
            cli_path_string(&handle.workspace_folder)?,
            "--config".into(),
            cli_path_string(handle.config_snapshot.path())?,
            "--container-id".into(),
            id.clone(),
            "sh".into(),
            "-lc".into(),
            command.into(),
        ])
    }
}

impl CliProvider {
    fn remove_rejected_container(
        &self,
        handle: &DevcontainerHandle,
        id: &str,
        reason: &str,
    ) -> StartupVerification {
        let mut remove = Command::new(&handle.endpoint.executable);
        remove.args(["rm", "-f", id]);
        apply_endpoint_command(handle, &mut remove);
        let limits = thegn_proc::Limits {
            stdout: thegn_proc::Stream::Head { cap: 16 * 1024 },
            stderr: thegn_proc::Stream::Head { cap: 16 * 1024 },
            ..thegn_proc::Limits::silent(START_TIMEOUT)
        };
        let output = thegn_proc::run(&mut remove, &limits, &AtomicBool::new(false));
        if output.success() {
            StartupVerification::Rejected(reason.into())
        } else {
            StartupVerification::CleanupFailed(format!(
                "{reason}; `rm -f` failed with {}",
                output
                    .error()
                    .map(|error| error.to_string())
                    .unwrap_or_else(|| "unknown process error".into())
            ))
        }
    }
}

fn apply_endpoint_command(handle: &DevcontainerHandle, command: &mut Command) {
    command.env_clear();
    for (key, value) in &handle.engine_env {
        command.env(key, value);
    }
    handle
        .endpoint
        .context
        .apply_to_command(command, &handle.endpoint);
}

fn parse_up_container_id(stdout: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(stdout).ok()?;
    let id = value.get("containerId")?.as_str()?;
    if id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Some(id.to_ascii_lowercase())
    } else {
        None
    }
}

fn cli_path_string(path: &Path) -> anyhow::Result<String> {
    path.to_str().map(str::to_string).ok_or_else(|| {
        anyhow::anyhow!(
            "devcontainer path {} is not valid UTF-8; refusing provider use",
            path.display()
        )
    })
}

fn ensure_config_contained(workspace_folder: &Path, config_path: &Path) -> anyhow::Result<()> {
    thegn_core::devcontainer_select::revalidate_selected(workspace_folder, config_path).map_err(
        |error| {
            anyhow::anyhow!(
                "devcontainer config {} refused provider use ({:?})",
                config_path.display(),
                error.kind()
            )
        },
    )
}

fn ensure_config_identity(
    workspace_folder: &Path,
    config_path: &Path,
    identity: &thegn_core::devcontainer_select::SelectedIdentity,
) -> anyhow::Result<()> {
    thegn_core::devcontainer_select::revalidate_selected_identity(
        workspace_folder,
        config_path,
        identity,
    )
    .map_err(|error| {
        anyhow::anyhow!(
            "devcontainer config identity changed ({:?}): {error}",
            error.kind()
        )
    })
}

/// Hash the selected config and its referenced files for the provider trust
/// boundary. The provider snapshot is kept beside the original so the
/// devcontainer CLI resolves Dockerfile, Compose, and mount paths relative to
/// the same directory.
pub(crate) fn config_digest(path: &Path) -> anyhow::Result<[u8; 32]> {
    let bytes = read_bounded(path, MAX_DEVCONTAINER_CONFIG_BYTES)
        .map_err(|error| anyhow::anyhow!("cannot read {}: {error}", path.display()))?;
    let parent = path.parent().ok_or_else(|| {
        anyhow::anyhow!(
            "devcontainer config has no parent directory: {}",
            path.display()
        )
    })?;
    closure_digest(parent, &bytes)
}

fn closure_digest(config_dir: &Path, config_bytes: &[u8]) -> anyhow::Result<[u8; 32]> {
    const MAX_COMPOSE_REFERENCE_DEPTH: usize = 4;
    const MAX_COMPOSE_REFERENCES: usize = 256;

    anyhow::ensure!(
        config_bytes.len() as u64 <= MAX_DEVCONTAINER_CONFIG_BYTES,
        "devcontainer config exceeds the 1 MiB limit"
    );
    let mut closure_bytes = config_bytes.len() as u64;

    let text = std::str::from_utf8(config_bytes)
        .map_err(|error| anyhow::anyhow!("devcontainer config is not UTF-8: {error}"))?;
    let config = thegn_core::devcontainer::parse(text)
        .map_err(|error| anyhow::anyhow!("cannot parse devcontainer config: {error}"))?;
    let references = thegn_core::devcontainer_overlay::referenced_files(&config, config_dir)
        .map_err(anyhow::Error::msg)?;
    let mut hasher = Sha256::new();
    hasher.update(b"thegn.devcontainer.closure.v1\0");
    hasher.update((config_bytes.len() as u64).to_le_bytes());
    hasher.update(config_bytes);
    // Keep the original digest bytes unchanged when the selected Compose files
    // contain no internal references.
    let mut original_bytes = std::collections::HashMap::new();
    for reference in references {
        let relative = reference.strip_prefix(config_dir).map_err(|error| {
            anyhow::anyhow!(
                "devcontainer reference {} is outside its config directory: {error}",
                reference.display()
            )
        })?;
        let relative = relative.to_str().ok_or_else(|| {
            anyhow::anyhow!(
                "devcontainer reference {} has a non-UTF-8 relative path",
                reference.display()
            )
        })?;
        let bytes = read_closure_reference(&reference, &mut closure_bytes).map_err(|error| {
            anyhow::anyhow!("cannot read devcontainer reference `{relative}`: {error}")
        })?;
        hasher.update(relative.as_bytes());
        hasher.update([0]);
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
        original_bytes.insert(reference, bytes);
    }
    if let thegn_core::devcontainer::ImageSource::Compose(compose) = &config.source {
        let compose_files = compose
            .files
            .iter()
            .map(|name| config_dir.join(name))
            .collect::<Vec<_>>();
        let project_dir = compose_files
            .first()
            .and_then(|path| path.parent())
            .unwrap_or(config_dir)
            .to_path_buf();
        let canonical_config_dir = config_dir.canonicalize().map_err(|error| {
            anyhow::anyhow!(
                "cannot verify devcontainer config directory `{}`: {error}",
                config_dir.display()
            )
        })?;
        let mut pending: std::collections::VecDeque<(PathBuf, usize, PathBuf)> = compose_files
            .into_iter()
            .map(|path| (path, 0, project_dir.clone()))
            .collect();
        let mut visited = std::collections::HashSet::new();
        let mut reference_count = 0_usize;
        while let Some((compose_path, depth, base_dir)) = pending.pop_front() {
            let resolved_compose_path = compose_path.canonicalize().map_err(|error| {
                anyhow::anyhow!(
                    "cannot read devcontainer reference `{}`: {error}",
                    compose_path.display()
                )
            })?;
            if !visited.insert(resolved_compose_path) {
                continue;
            }
            let compose_bytes = if let Some(bytes) = original_bytes.get(&compose_path) {
                bytes.clone()
            } else {
                read_closure_reference(&compose_path, &mut closure_bytes).map_err(|error| {
                    anyhow::anyhow!(
                        "cannot read devcontainer reference `{}`: {error}",
                        compose_path.display()
                    )
                })?
            };
            let compose_text = std::str::from_utf8(&compose_bytes)
                .map_err(|error| anyhow::anyhow!("Compose file is not UTF-8: {error}"))?;
            let references = thegn_core::devcontainer_overlay::compose_file_references(
                config_dir,
                &base_dir,
                compose_text,
            )
            .map_err(anyhow::Error::msg)?;
            for reference in references {
                reference_count += 1;
                anyhow::ensure!(
                    reference_count <= MAX_COMPOSE_REFERENCES,
                    "Compose references exceed the {MAX_COMPOSE_REFERENCES} limit; refusing provider use"
                );
                let relative = {
                    let base_components: Vec<_> = canonical_config_dir.components().collect();
                    let path_components: Vec<_> = reference.path.components().collect();
                    let common = base_components
                        .iter()
                        .zip(&path_components)
                        .take_while(|(left, right)| left == right)
                        .count();
                    let mut relative = PathBuf::new();
                    for _ in common..base_components.len() {
                        relative.push("..");
                    }
                    for component in &path_components[common..] {
                        relative.push(component.as_os_str());
                    }
                    relative
                };
                let relative = relative.to_str().ok_or_else(|| {
                    anyhow::anyhow!(
                        "devcontainer reference {} has a non-UTF-8 relative path",
                        reference.path.display()
                    )
                })?;
                hasher.update(b"compose-ref\0");
                hasher.update([match reference.kind {
                    thegn_core::devcontainer_overlay::ComposeReferenceKind::EnvFile => 0,
                    thegn_core::devcontainer_overlay::ComposeReferenceKind::Dockerfile => 1,
                    thegn_core::devcontainer_overlay::ComposeReferenceKind::ExtendsFile => 2,
                    thegn_core::devcontainer_overlay::ComposeReferenceKind::Include => 3,
                }]);
                hasher.update(relative.as_bytes());
                hasher.update([0]);
                let exists = match std::fs::symlink_metadata(&reference.path) {
                    Ok(_) => {
                        let bytes = read_closure_reference(&reference.path, &mut closure_bytes)
                            .map_err(|error| {
                                anyhow::anyhow!(
                                    "cannot read devcontainer reference `{relative}`: {error}"
                                )
                            })?;
                        hasher.update((bytes.len() as u64).to_le_bytes());
                        hasher.update(&bytes);
                        original_bytes.insert(reference.path.clone(), bytes);
                        true
                    }
                    Err(error)
                        if !reference.required && error.kind() == std::io::ErrorKind::NotFound =>
                    {
                        hasher.update(b"absent\0");
                        false
                    }
                    Err(error) => {
                        return Err(anyhow::anyhow!(
                            "cannot read devcontainer reference `{relative}`: {error}"
                        ));
                    }
                };
                if matches!(
                    reference.kind,
                    thegn_core::devcontainer_overlay::ComposeReferenceKind::ExtendsFile
                        | thegn_core::devcontainer_overlay::ComposeReferenceKind::Include
                ) && exists
                {
                    anyhow::ensure!(
                        depth < MAX_COMPOSE_REFERENCE_DEPTH,
                        "Compose references exceed the {MAX_COMPOSE_REFERENCE_DEPTH} limit; refusing provider use"
                    );
                    let nested_base = reference.path.parent().unwrap_or(config_dir).to_path_buf();
                    pending.push_back((reference.path, depth + 1, nested_base));
                }
            }
        }
    }
    Ok(hasher.finalize().into())
}

fn read_bounded(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    // A plain open of a FIFO blocks until a writer appears. Open without
    // blocking and refuse any nonregular file before reading.
    let file = crate::platform::open_nofollow(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file exceeds size limit or is not a regular file",
        ));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file exceeds size limit",
        ));
    }
    Ok(bytes)
}

fn read_closure_reference(path: &Path, total: &mut u64) -> anyhow::Result<Vec<u8>> {
    let remaining = MAX_DEVCONTAINER_CLOSURE_BYTES.saturating_sub(*total);
    let bytes = read_bounded(path, MAX_DEVCONTAINER_REFERENCE_BYTES.min(remaining))?;
    let next = (*total).saturating_add(bytes.len() as u64);
    *total = next;
    Ok(bytes)
}

fn snapshot_config(
    path: &Path,
    expected: &[u8; 32],
    content: &[u8],
) -> anyhow::Result<Arc<tempfile::NamedTempFile>> {
    let parent = path.parent().ok_or_else(|| {
        anyhow::anyhow!(
            "devcontainer config has no parent directory: {}",
            path.display()
        )
    })?;
    anyhow::ensure!(
        closure_digest(parent, content)? == *expected,
        "parsed devcontainer config content no longer matches its trust digest"
    );
    // Reject an already-observed repository change, but never pass this
    // mutable path to the provider. A later replacement is harmless because
    // the child only receives the snapshot below.
    verify_config_digest(path, expected)?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut file = tempfile::Builder::new()
        .prefix(".thegn-devcontainer-")
        .suffix(".json")
        .tempfile_in(parent)?;
    file.write_all(content)?;
    file.flush()?;
    Ok(Arc::new(file))
}

fn verify_config_digest(path: &Path, expected: &[u8; 32]) -> anyhow::Result<()> {
    let actual = config_digest(path)?;
    anyhow::ensure!(
        actual == *expected,
        "devcontainer config changed after trust approval; refusing provider use"
    );
    Ok(())
}

/// Shared result policy for fresh doctor/launch probes and cached hydration.
/// The capture layer returns the actual exit status and both bounded streams.
fn probe_command(executable: &Path, command: Command, timeout: Duration) -> ProbeReport {
    match crate::bounded_git_probe::capture_capability(command, timeout, 16 * 1024) {
        Ok(output)
            if output.status.success()
                && first_line(&output.stdout)
                    .or_else(|| first_line(&output.stderr))
                    .as_deref()
                    == Some(SUPPORTED_CLI_VERSION) =>
        {
            ProbeReport {
                state: ProbeState::Ready,
                executable: Some(executable.display().to_string()),
                version: first_line(&output.stdout).or_else(|| first_line(&output.stderr)),
                reason: None,
            }
        }
        Ok(output) => ProbeReport {
            state: ProbeState::Degraded,
            executable: Some(executable.display().to_string()),
            version: first_line(&output.stdout).or_else(|| first_line(&output.stderr)),
            reason: Some(format!(
                "`{CLI_NAME} --version` exited with {}",
                output.status
            )),
        },
        Err(error) => ProbeReport {
            state: ProbeState::Degraded,
            executable: Some(executable.display().to_string()),
            version: None,
            reason: Some(format!("bounded version probe failed: {error}")),
        },
    }
}

fn preflight_merged_configuration(
    executable: &Path,
    endpoint: &OciEndpoint,
    workspace_folder: &Path,
    config_path: &Path,
    env: &[(std::ffi::OsString, std::ffi::OsString)],
) -> anyhow::Result<()> {
    let mut command = Command::new(executable);
    command
        .args([
            "read-configuration",
            "--include-merged-configuration",
            "--docker-path",
        ])
        .arg(&endpoint.executable)
        .args(["--workspace-folder"])
        .arg(workspace_folder)
        .args(["--config"])
        .arg(config_path)
        .stdin(Stdio::null());
    command.env_clear();
    for (key, value) in env {
        command.env(key, value);
    }
    endpoint.context.apply_to_command(&mut command, endpoint);
    let limits = thegn_proc::Limits {
        stdout: thegn_proc::Stream::HeadOrFail { cap: 1024 * 1024 },
        stderr: thegn_proc::Stream::Head { cap: 16 * 1024 },
        ..thegn_proc::Limits::silent(START_TIMEOUT)
    };
    let output = thegn_proc::run(&mut command, &limits, &AtomicBool::new(false));
    anyhow::ensure!(
        output.success(),
        "devcontainer merged-configuration preflight failed"
    );
    anyhow::ensure!(
        !output.stdout.truncated,
        "devcontainer merged-configuration output exceeded 1 MiB"
    );
    let merged: serde_json::Value = serde_json::from_slice(&output.stdout.bytes).map_err(|_| {
        anyhow::anyhow!("devcontainer merged-configuration output was invalid JSON")
    })?;
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let mut sockets = thegn_core::sandbox_runtime_escape::engine_socket_paths(
        std::env::var_os("HOME").as_deref().map(Path::new),
        runtime_dir.as_deref(),
    );
    let state_dir = thegn_core::util::xdg_state_home().join("thegn");
    sockets.push(state_dir);
    if let Some(runtime_dir) = runtime_dir {
        sockets.push(runtime_dir.join("thegn"));
    }
    let requests = thegn_core::devcontainer_privilege::requests_from_merged(&merged, &sockets)
        .map_err(|_| {
            anyhow::anyhow!("devcontainer merged configuration was incomplete or invalid")
        })?;
    let requests: Vec<_> = requests
        .into_iter()
        .map(|(request, _origin)| request)
        .collect();
    anyhow::ensure!(
        thegn_core::devcontainer_privilege::compare(&requests, &[])
            == thegn_core::devcontainer_privilege::PrivilegeVerdict::Allowed,
        "devcontainer merged configuration requested disallowed privileges"
    );
    Ok(())
}

fn first_line(bytes: &[u8]) -> Option<String> {
    String::from_utf8_lossy(bytes)
        .lines()
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
}

/// Build the provider process environment from the same safe runtime base as
/// pane processes, then append the effective local-env allowlist. The latter
/// wins if a caller explicitly admits an infrastructure key with a different
/// value.
fn provider_env(allowlisted: &[(String, String)]) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    // Do not use `host_base_env` here: its optional process-wide extras are
    // intended for ordinary panes, while raw devcontainer substitution is
    // constrained specifically by this sandbox's `env_passthrough` list.
    provider_env_from(std::env::vars_os(), allowlisted)
}

fn provider_env_from<I>(
    host_env: I,
    allowlisted: &[(String, String)],
) -> Vec<(std::ffi::OsString, std::ffi::OsString)>
where
    I: IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
{
    let mut env = thegn_core::util::filter_host_env_os(host_env, &[]);
    env.extend(
        allowlisted
            .iter()
            .map(|(key, value)| (key.into(), value.into())),
    );
    env
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    fn endpoint() -> OciEndpoint {
        OciEndpoint {
            executable: "/fake/engine".into(),
            context: OciEndpointContext::Local,
        }
    }

    #[test]
    fn up_container_id_parser_rejects_missing_and_malformed_ids() {
        assert_eq!(
            parse_up_container_id(br#"{"containerId":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}"#),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into())
        );
        assert_eq!(parse_up_container_id(br#"{"remoteUser":"dev"}"#), None);
        assert_eq!(
            parse_up_container_id(br#"{"containerId":"not-an-id"}"#),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn unverifiable_created_id_keeps_startup_held_for_safe_cleanup() {
        let (_dir, handle, provider, _engine) = verification_fixture("#!/bin/sh\nexit 99\n");
        for output in [br#"{}"#.as_slice(), br#"{"containerId":"bad-id"}"#] {
            assert!(matches!(
                provider.verify_start(&mut handle.clone(), output, false, false),
                StartupVerification::CleanupFailed(_)
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn foreign_reported_id_is_never_removed() {
        let owned = "0123456789abcdef".repeat(4);
        let foreign = "fedcba9876543210".repeat(4);
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = ps ]; then echo {owned}; exit 0; fi\nif [ \"$1\" = rm ]; then printf '%s' \"$*\" > \"$0.log\"; exit 0; fi\nexit 1\n"
        );
        let (_dir, mut handle, provider, engine) = verification_fixture(&script);
        let report = format!("{{\"containerId\":\"{foreign}\"}}");
        assert!(matches!(
            provider.verify_start(&mut handle, report.as_bytes(), false, false),
            StartupVerification::CleanupFailed(_)
        ));
        assert!(!engine.with_extension("log").exists());
    }

    #[cfg(unix)]
    fn verification_fixture(
        engine_body: &str,
    ) -> (tempfile::TempDir, DevcontainerHandle, CliProvider, PathBuf) {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let engine = dir.path().join("docker");
        std::fs::write(&engine, engine_body).unwrap();
        std::fs::set_permissions(&engine, std::fs::Permissions::from_mode(0o700)).unwrap();
        let config = dir.path().join("devcontainer.json");
        let content = b"{}";
        std::fs::write(&config, content).unwrap();
        let digest = config_digest(&config).unwrap();
        let snapshot = snapshot_config(&config, &digest, content).unwrap();
        let handle = DevcontainerHandle {
            executable: "/fixtures/devcontainer".into(),
            endpoint: OciEndpoint {
                executable: engine.clone(),
                context: OciEndpointContext::Local,
            },
            workspace_folder: dir.path().into(),
            config_path: config.clone(),
            config_identity: identity(dir.path(), &config),
            config_digest: digest,
            config_snapshot: snapshot,
            env: Vec::new(),
            engine_env: Vec::new(),
            ownership_label: "fixture".into(),
            container_id: Some("0".repeat(64)),
        };
        (
            dir,
            handle,
            CliProvider::with_executable("/fixtures/devcontainer"),
            engine,
        )
    }

    #[cfg(unix)]
    #[test]
    fn created_container_is_inspected_on_the_selected_engine_before_acceptance() {
        let id = "0123456789abcdef".repeat(4);
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = ps ]; then echo {id}; exit 0; fi\nif [ \"$1\" = container ]; then printf '%s' '[{{\"Id\":\"{id}\",\"HostConfig\":{{\"Privileged\":false,\"CapAdd\":[],\"SecurityOpt\":[],\"Devices\":[],\"DeviceRequests\":[],\"DeviceCgroupRules\":[],\"Init\":null,\"PidMode\":\"\",\"IpcMode\":\"private\",\"NetworkMode\":\"bridge\",\"UsernsMode\":\"\",\"UTSMode\":\"\"}},\"Mounts\":[]}}]'; exit 0; fi\nexit 1\n"
        );
        let (dir, mut handle, provider, engine) = verification_fixture(&script);
        let report = format!("{{\"containerId\":\"{id}\"}}");
        assert!(matches!(
            provider.verify_start(&mut handle, report.as_bytes(), false, false),
            StartupVerification::Verified(ref actual) if actual == &id
        ));
        handle.container_id = Some(id.clone());
        let entry = provider.exec_argv(&handle, "true").unwrap();
        assert!(
            entry
                .windows(2)
                .any(|pair| pair[0] == "--container-id" && pair[1] == id)
        );
        assert!(dir.path().exists());
        assert!(engine.exists());
    }

    #[cfg(unix)]
    #[test]
    fn oversized_up_output_removes_attributable_container() {
        let id = "0123456789abcdef".repeat(4);
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = ps ]; then echo {id}; exit 0; fi\nif [ \"$1\" = container ]; then printf '%s' '[{{\"Id\":\"{id}\",\"HostConfig\":{{\"Privileged\":false,\"CapAdd\":[],\"SecurityOpt\":[],\"Devices\":[],\"DeviceRequests\":[],\"DeviceCgroupRules\":[],\"Init\":null,\"PidMode\":\"\",\"IpcMode\":\"private\",\"NetworkMode\":\"bridge\",\"UsernsMode\":\"\",\"UTSMode\":\"\"}},\"Mounts\":[]}}]'; exit 0; fi\nif [ \"$1\" = rm ]; then printf '%s' \"$*\" > \"$0.log\"; exit 0; fi\nexit 1\n"
        );
        let (_dir, mut handle, provider, engine) = verification_fixture(&script);
        let log = engine.with_extension("log");
        let result = provider.verify_start(&mut handle, b"truncated", true, false);
        assert!(matches!(result, StartupVerification::Rejected(_)));
        assert_eq!(std::fs::read_to_string(log).unwrap(), format!("rm -f {id}"));
        assert!(engine.exists());
    }

    #[cfg(unix)]
    #[test]
    fn privilege_mismatch_removes_container_and_reports_cleanup_failure() {
        let id = "0123456789abcdef".repeat(4);
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = ps ]; then echo {id}; exit 0; fi\nif [ \"$1\" = container ]; then printf '%s' '[{{\"Id\":\"{id}\",\"HostConfig\":{{\"Privileged\":true,\"CapAdd\":[],\"SecurityOpt\":[],\"Devices\":[],\"DeviceRequests\":[],\"DeviceCgroupRules\":[],\"Init\":null,\"PidMode\":\"\",\"IpcMode\":\"private\",\"NetworkMode\":\"bridge\",\"UsernsMode\":\"\",\"UTSMode\":\"\"}},\"Mounts\":[]}}]'; exit 0; fi\nif [ \"$1\" = rm ]; then exit 37; fi\nexit 1\n"
        );
        let (_dir, mut handle, provider, _engine) = verification_fixture(&script);
        let report = format!("{{\"containerId\":\"{id}\"}}");
        let result = provider.verify_start(&mut handle, report.as_bytes(), false, false);
        assert!(
            matches!(result, StartupVerification::CleanupFailed(message) if message.contains("rm -f"))
        );
    }

    #[test]
    fn endpoint_resolution_carries_the_selected_engine_and_local_context() {
        let chain = vec!["podman-rootless".into(), "docker".into()];
        let endpoint = resolve_oci_endpoint_with(&chain, |binary| match binary {
            "podman" => Some(PathBuf::from("/fixtures/podman")),
            _ => None,
        })
        .expect("one available supported engine is unambiguous");
        assert_eq!(endpoint.executable, PathBuf::from("/fixtures/podman"));
        assert_eq!(endpoint.context, OciEndpointContext::Local);
    }

    #[cfg(unix)]
    #[test]
    fn cli_probe_requires_the_pinned_version() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("devcontainer");
        std::fs::write(&script, "#!/bin/sh\nprintf '0.71.0\\n'\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut command = Command::new(&script);
        command.arg("--version");
        let report = probe_command(&script, command, PROBE_TIMEOUT);
        assert_eq!(report.state, ProbeState::Degraded);
        assert_eq!(report.version.as_deref(), Some("0.71.0"));
    }

    #[test]
    fn endpoint_resolution_rejects_ambiguous_or_unavailable_engines() {
        let chain = vec!["podman-rootless".into(), "docker".into()];
        assert!(
            resolve_oci_endpoint_with(&chain, |binary| {
                Some(PathBuf::from(format!("/fixtures/{binary}")))
            })
            .is_none()
        );
        assert!(resolve_oci_endpoint_with(&chain, |_| None).is_none());
        let unsupported_chain = vec!["podman-rootful".into(), "docker".into()];
        assert!(
            resolve_oci_endpoint_with(&unsupported_chain, |binary| {
                Some(PathBuf::from(format!("/fixtures/{binary}")))
            })
            .is_none()
        );
    }

    #[test]
    fn endpoint_resolution_skips_absent_rootful_alias_for_docker_only_hosts() {
        let chain = vec![
            "podman-rootless".into(),
            "podman-rootful".into(),
            "docker".into(),
            "apple".into(),
            "bwrap".into(),
        ];
        let endpoint = resolve_oci_endpoint_with(&chain, |binary| {
            (binary == "docker").then(|| PathBuf::from("/fixtures/docker"))
        })
        .expect("absent Podman entries do not reject an available Docker endpoint");
        assert_eq!(endpoint.executable, PathBuf::from("/fixtures/docker"));
    }

    #[test]
    fn endpoint_resolution_declines_an_earlier_usable_unsupported_backend() {
        let chain = vec!["bwrap".into(), "docker".into()];
        assert!(
            resolve_oci_endpoint_with(&chain, |binary| match binary {
                "bwrap" => Some(PathBuf::from("/fixtures/bwrap")),
                "docker" => Some(PathBuf::from("/fixtures/docker")),
                _ => None,
            })
            .is_none()
        );
    }

    #[test]
    fn docker_context_is_bound_for_provider_commands_and_pane_exec() {
        let endpoint = OciEndpoint {
            executable: PathBuf::from("/fixtures/docker"),
            context: OciEndpointContext::Local,
        };
        let mut command = Command::new("/fixtures/devcontainer");
        endpoint.context.apply_to_command(&mut command, &endpoint);
        assert!(command.get_envs().any(|(key, value)| {
            key == std::ffi::OsStr::new("DOCKER_CONTEXT")
                && value.is_some_and(|v| v == std::ffi::OsStr::new("default"))
        }));
        assert_eq!(
            endpoint.context.env_for(&endpoint),
            vec![("DOCKER_CONTEXT".into(), "default".into())]
        );
    }

    #[cfg(unix)]
    #[test]
    fn unavailable_engine_is_refused_before_cli_preparation() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let engine = dir.path().join("docker");
        std::fs::write(&engine, "#!/bin/sh\nexit 42\n").unwrap();
        std::fs::set_permissions(&engine, std::fs::Permissions::from_mode(0o700)).unwrap();
        let config = dir.path().join("devcontainer.json");
        std::fs::write(&config, "{}\n").unwrap();
        let identity = identity(dir.path(), &config);
        let endpoint = OciEndpoint {
            executable: engine,
            context: OciEndpointContext::Local,
        };
        let error = CliProvider::with_executable("/missing/devcontainer")
            .prepare_start(ProviderStartInput {
                endpoint: &endpoint,
                workspace_folder: dir.path(),
                config_path: &config,
                config_identity: &identity,
                config_digest: &[0; 32],
                config_content: b"{}",
                env: &[],
            })
            .expect_err("a stopped daemon must decline CLI startup before up");
        assert!(error.to_string().contains("engine is unavailable"));
    }
    fn identity(
        workspace: &Path,
        config: &Path,
    ) -> thegn_core::devcontainer_select::SelectedIdentity {
        thegn_core::devcontainer_select::capture_selected_identity(workspace, config).unwrap()
    }

    #[test]
    fn cli_exec_argv_keeps_provider_flags_inside_the_seam_for_verified_config() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("devcontainer.json");
        let content = b"{\"image\":\"repo\"}";
        std::fs::write(&config_path, content).unwrap();
        let digest = config_digest(&config_path).unwrap();
        let snapshot = snapshot_config(&config_path, &digest, content).unwrap();
        let provider = CliProvider::with_executable("/bin/devcontainer");
        let handle = DevcontainerHandle {
            executable: "/bin/devcontainer".into(),
            endpoint: endpoint(),
            workspace_folder: dir.path().into(),
            config_path: config_path.clone(),
            config_identity: identity(dir.path(), &config_path),
            config_digest: digest,
            config_snapshot: snapshot,
            env: Vec::new(),
            engine_env: Vec::new(),
            ownership_label: "fixture".into(),
            container_id: Some("0".repeat(64)),
        };
        assert_eq!(
            provider.exec_argv(&handle, "printf ok").unwrap(),
            vec![
                "/bin/devcontainer".into(),
                "exec".into(),
                "--docker-path".into(),
                "/fake/engine".into(),
                "--workspace-folder".into(),
                dir.path().display().to_string(),
                "--config".into(),
                handle.config_snapshot.path().display().to_string(),
                "--container-id".into(),
                "0".repeat(64),
                "sh".into(),
                "-lc".into(),
                "printf ok".into(),
            ]
        );
    }

    #[test]
    fn provider_rejects_config_changed_after_trust() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("devcontainer.json");
        let content = b"{\"image\":\"approved\"}";
        std::fs::write(&config_path, content).unwrap();
        let digest = config_digest(&config_path).unwrap();
        let config_identity = identity(dir.path(), &config_path);
        std::fs::write(&config_path, "{\"image\":\"changed\"}").unwrap();

        let provider = CliProvider::with_executable("/bin/devcontainer");
        let error = provider
            .prepare_start(ProviderStartInput {
                endpoint: &endpoint(),
                workspace_folder: dir.path(),
                config_path: &config_path,
                config_identity: &config_identity,
                config_digest: &digest,
                config_content: content,
                env: &[],
            })
            .expect_err("changed config must not reach the provider");
        assert!(error.to_string().contains("changed after trust approval"));
    }

    #[cfg(unix)]
    #[test]
    fn provider_refuses_non_utf8_snapshot_parent_during_preparation() {
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let config_dir = workspace
            .join(".devcontainer")
            .join(std::ffi::OsStr::from_bytes(b"variant-\xff"));
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("devcontainer.json");
        let content = b"{\"image\":\"approved\"}";
        std::fs::write(&config_path, content).unwrap();
        let digest = config_digest(&config_path).unwrap();
        let config_identity = identity(&workspace, &config_path);

        let error = CliProvider::with_executable("/bin/devcontainer")
            .prepare_start(ProviderStartInput {
                endpoint: &endpoint(),
                workspace_folder: &workspace,
                config_path: &config_path,
                config_identity: &config_identity,
                config_digest: &digest,
                config_content: content,
                env: &[],
            })
            .expect_err("non-UTF-8 snapshot path must be rejected before startup");
        assert!(error.to_string().contains("not valid UTF-8"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn provider_refuses_same_content_config_replacement_after_selection() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join(".devcontainer.json");
        let content = b"{\"image\":\"approved\"}";
        std::fs::write(&config_path, content).unwrap();
        let digest = config_digest(&config_path).unwrap();
        let selection = thegn_core::devcontainer_select::select_and_parse(dir.path(), None);
        let identity = selection.identity.unwrap();
        let retired = dir.path().join(".devcontainer.retired");
        std::fs::rename(&config_path, &retired).unwrap();
        std::fs::write(&config_path, content).unwrap();

        let error = CliProvider::with_executable("/bin/devcontainer")
            .prepare_start(ProviderStartInput {
                endpoint: &endpoint(),
                workspace_folder: dir.path(),
                config_path: &config_path,
                config_identity: &identity,
                config_digest: &digest,
                config_content: content,
                env: &[],
            })
            .expect_err("same-content replacement must not reach provider preparation");
        assert!(error.to_string().contains("identity changed"));
        assert!(!std::fs::read_dir(dir.path()).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".thegn-devcontainer-")
        }));
        std::fs::remove_file(retired).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn provider_refuses_a_config_directory_swapped_outside_the_workspace_before_any_snapshot() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let config_path = ws.join(".devcontainer/devcontainer.json");
        let content = b"{\"image\":\"approved\"}";
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        std::fs::write(&config_path, content).unwrap();
        let digest = config_digest(&config_path).unwrap();
        let config_identity = identity(&ws, &config_path);
        let outside = dir.path().join("outside");
        std::fs::rename(ws.join(".devcontainer"), &outside).unwrap();
        symlink(&outside, ws.join(".devcontainer")).unwrap();

        let error = CliProvider::with_executable("/bin/devcontainer")
            .prepare_start(ProviderStartInput {
                endpoint: &endpoint(),
                workspace_folder: &ws,
                config_path: &config_path,
                config_identity: &config_identity,
                config_digest: &digest,
                config_content: content,
                env: &[],
            })
            .expect_err("a replaced config directory must refuse provider use");
        assert!(error.to_string().contains("InvalidInput"));
        assert!(!std::fs::read_dir(&outside).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".thegn-devcontainer-")
        }));
    }

    #[test]
    fn provider_still_prepares_an_unchanged_config_inside_the_workspace() {
        // Positive control: the same in-workspace layout is accepted at the base.
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let config_path = ws.join(".devcontainer/devcontainer.json");
        let content = b"{\"image\":\"approved\"}";
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        std::fs::write(&config_path, content).unwrap();
        let digest = config_digest(&config_path).unwrap();
        let config_identity = identity(&ws, &config_path);
        // A pinned fake CLI: preparation probes `--version` and runs the
        // merged-configuration preflight before building the `up` command.
        use std::os::unix::fs::PermissionsExt;
        let script = dir.path().join("devcontainer");
        std::fs::write(
            &script,
            "#!/bin/sh\nif [ \"$1\" = --version ]; then printf '0.70.0\\n'; exit 0; fi\nif [ \"$1\" = read-configuration ]; then printf '{\"configuration\":{\"image\":\"approved\"},\"mergedConfiguration\":{\"image\":\"approved\"}}'; exit 0; fi\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();

        let prepared = CliProvider::with_executable(&script).prepare_start(ProviderStartInput {
            endpoint: &endpoint(),
            workspace_folder: &ws,
            config_path: &config_path,
            config_identity: &config_identity,
            config_digest: &digest,
            config_content: content,
            env: &[],
        });
        let prepared = prepared.expect("an unchanged in-workspace config prepares");
        let args: Vec<String> = prepared
            .command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "--docker-path" && pair[1] == "/fake/engine")
        );
    }

    #[test]
    fn provider_rejects_config_changed_before_exec() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("devcontainer.json");
        let content = b"{\"image\":\"approved\"}";
        std::fs::write(&config_path, content).unwrap();
        let digest = config_digest(&config_path).unwrap();
        let snapshot = snapshot_config(&config_path, &digest, content).unwrap();
        let handle = DevcontainerHandle {
            executable: "/bin/devcontainer".into(),
            endpoint: endpoint(),
            workspace_folder: dir.path().into(),
            config_path: config_path.clone(),
            config_identity: identity(dir.path(), &config_path),
            config_digest: digest,
            config_snapshot: snapshot,
            env: Vec::new(),
            engine_env: Vec::new(),
            ownership_label: "fixture".into(),
            container_id: Some("0".repeat(64)),
        };
        std::fs::write(&config_path, "{\"image\":\"changed\"}").unwrap();

        let error = CliProvider::with_executable("/bin/devcontainer")
            .exec_argv(&handle, "printf ok")
            .expect_err("changed config must not produce an exec command");
        assert!(error.to_string().contains("changed after trust approval"));
    }

    #[cfg(unix)]
    #[test]
    fn provider_refuses_exec_after_the_config_directory_is_swapped_outside_the_workspace() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let config_path = ws.join(".devcontainer/devcontainer.json");
        let content = b"{\"image\":\"approved\"}";
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        std::fs::write(&config_path, content).unwrap();
        let digest = config_digest(&config_path).unwrap();
        let snapshot = snapshot_config(&config_path, &digest, content).unwrap();
        let handle = DevcontainerHandle {
            executable: "/bin/devcontainer".into(),
            endpoint: endpoint(),
            workspace_folder: ws.clone(),
            config_path: config_path.clone(),
            config_identity: identity(&ws, &config_path),
            config_digest: digest,
            config_snapshot: snapshot,
            env: Vec::new(),
            engine_env: Vec::new(),
            ownership_label: "fixture".into(),
            container_id: Some("0".repeat(64)),
        };
        let outside = dir.path().join("outside");
        std::fs::rename(ws.join(".devcontainer"), &outside).unwrap();
        symlink(outside, ws.join(".devcontainer")).unwrap();

        let result =
            CliProvider::with_executable("/bin/devcontainer").exec_argv(&handle, "printf ok");
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("InvalidInput"));
    }

    #[cfg(unix)]
    #[test]
    fn provider_refuses_exec_when_the_snapshot_is_replaced_by_a_symlink() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let config_path = ws.join(".devcontainer/devcontainer.json");
        let content = b"{\"image\":\"approved\"}";
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        std::fs::write(&config_path, content).unwrap();
        let digest = config_digest(&config_path).unwrap();
        let snapshot = snapshot_config(&config_path, &digest, content).unwrap();
        let handle = DevcontainerHandle {
            executable: "/bin/devcontainer".into(),
            endpoint: endpoint(),
            workspace_folder: ws.clone(),
            config_path: config_path.clone(),
            config_identity: identity(&ws, &config_path),
            config_digest: digest,
            config_snapshot: snapshot,
            env: Vec::new(),
            engine_env: Vec::new(),
            ownership_label: "fixture".into(),
            container_id: Some("0".repeat(64)),
        };
        let outside = dir.path().join("outside.json");
        std::fs::write(&outside, content).unwrap();
        std::fs::remove_file(handle.config_snapshot.path()).unwrap();
        symlink(outside, handle.config_snapshot.path()).unwrap();

        let result =
            CliProvider::with_executable("/bin/devcontainer").exec_argv(&handle, "printf ok");
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("InvalidInput"));
    }

    #[cfg(unix)]
    #[test]
    fn provider_session_is_invalidated_when_the_config_directory_is_swapped() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let worktree = ws.to_str().unwrap();
        let config_path = ws.join(".devcontainer/devcontainer.json");
        let content = b"{\"image\":\"approved\"}";
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        std::fs::write(&config_path, content).unwrap();
        install_failing_test_session(worktree, &config_path).unwrap();
        assert!(session_for(worktree).is_some());

        let outside = dir.path().join("outside");
        std::fs::rename(ws.join(".devcontainer"), &outside).unwrap();
        symlink(outside, ws.join(".devcontainer")).unwrap();

        assert!(session_for(worktree).is_none());
        remove_test_session(worktree);
    }

    #[cfg(unix)]
    #[test]
    fn provider_up_reads_the_approved_snapshot_after_original_changes() {
        use std::os::unix::fs::PermissionsExt;

        let dir = Arc::new(tempfile::tempdir().unwrap());
        let report = dir.path().join("provider-config");
        let script = dir.path().join("devcontainer");
        let config_path = dir.path().join("devcontainer.json");
        let approved = b"{\"image\":\"approved\"}";
        std::fs::write(&config_path, approved).unwrap();
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nif [ \"$1\" = --version ]; then printf '0.70.0\\n'; exit 0; fi\nif [ \"$1\" = read-configuration ]; then printf '{{\"configuration\":{{\"image\":\"repo\"}},\"mergedConfiguration\":{{\"image\":\"repo\"}}}}'; exit 0; fi\nprintf '{{\"image\":\"changed\"}}' > '{}'\n\
                 while [ $# -gt 1 ]; do [ \"$1\" = --config ] && cat \"$2\" > '{}'; shift; done\n",
                config_path.display(),
                report.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let digest = config_digest(&config_path).unwrap();

        let fixture = startup::tests::OwnedFixture::up(
            dir.clone(),
            script,
            &config_path,
            digest,
            approved,
            &[],
        );
        let handle = fixture.start().unwrap().handle;
        assert_eq!(
            std::fs::read_to_string(report).unwrap(),
            String::from_utf8_lossy(approved)
        );
        assert!(handle.config_snapshot.path().exists());
    }

    #[test]
    fn provider_rejects_unrepresentable_sandbox_policy() {
        let mut sb = thegn_core::config::SandboxConfig::default();
        assert!(!can_honor_sandbox(&sb));

        sb.profile = thegn_core::config::SandboxProfile::Open;
        // The CLI can only honour NAT networking, so name it explicitly.
        sb.network = thegn_core::config::Network::Nat;
        assert!(can_honor_sandbox(&sb));
        sb.isolation_floor = Some(thegn_core::config::IsolationFloor::GuestKernel);
        assert!(!can_honor_sandbox(&sb));
        sb.isolation_floor = None;

        sb.network = thegn_core::config::Network::None;
        assert!(!can_honor_sandbox(&sb));
        sb.network = thegn_core::config::Network::Nat;
        sb.enabled = false;
        assert!(!can_honor_sandbox(&sb));
        sb.enabled = true;
        sb.oci_host = "ssh://builder".into();
        assert!(!can_honor_sandbox(&sb));
        sb.oci_host.clear();
        sb.oci_runtime = "runsc".into();
        assert!(!can_honor_sandbox(&sb));
        sb.oci_runtime.clear();
        sb.network_audit = true;
        assert!(!can_honor_sandbox(&sb));
    }

    #[test]
    fn provider_env_contains_only_runtime_and_explicit_values() {
        let env = provider_env(&[("DC_ALLOWED".into(), "yes".into())]);
        assert_eq!(
            env.iter()
                .find(|(key, _)| key == std::ffi::OsStr::new("DC_ALLOWED"))
                .and_then(|(_, value)| value.to_str()),
            Some("yes")
        );
        assert!(
            !env.iter()
                .any(|(key, _)| key == std::ffi::OsStr::new("DC_NOT_ALLOWLISTED"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn provider_env_preserves_non_utf8_path_and_explicit_allowlist() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let path = std::ffi::OsString::from_vec(b"/tmp/bin-\xff".to_vec());
        let env = provider_env_from(
            [
                ("PATH".into(), path.clone()),
                ("DC_SECRET".into(), "blocked".into()),
            ],
            &[("DC_ALLOWED".into(), "yes".into())],
        );
        assert!(env.iter().any(|(key, value)| {
            key == std::ffi::OsStr::new("PATH")
                && value.as_os_str().as_bytes() == path.as_os_str().as_bytes()
        }));
        assert!(env.iter().any(|(key, value)| {
            key == std::ffi::OsStr::new("DC_ALLOWED") && value == std::ffi::OsStr::new("yes")
        }));
        assert!(
            !env.iter()
                .any(|(key, _)| key == std::ffi::OsStr::new("DC_SECRET"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn provider_up_cannot_observe_a_non_allowlisted_host_variable() {
        use std::os::unix::fs::PermissionsExt;

        let dir = Arc::new(tempfile::tempdir().unwrap());
        let report = dir.path().join("environment");
        let script = dir.path().join("devcontainer");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nif [ \"$1\" = --version ]; then printf '0.70.0\\n'; exit 0; fi\nif [ \"$1\" = read-configuration ]; then printf '{{\"configuration\":{{\"image\":\"repo\"}},\"mergedConfiguration\":{{\"image\":\"repo\"}}}}'; exit 0; fi\n/usr/bin/env > '{}'\n",
                report.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let config_path = dir.path().join("devcontainer.json");
        let content = b"{\"image\":\"repo\"}";
        std::fs::write(&config_path, content).unwrap();
        let config_digest = config_digest(&config_path).unwrap();

        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = ENV_LOCK.lock().unwrap();
        let blocked = "DC_PROVIDER_BLOCKED";
        let previous = std::env::var_os(blocked);
        // SAFETY: the test serializes its process-environment mutation and
        // restores the prior value before releasing the lock.
        unsafe { std::env::set_var(blocked, "must-not-cross") };
        let fixture = startup::tests::OwnedFixture::up(
            dir.clone(),
            script.clone(),
            &config_path,
            config_digest,
            content,
            &[("DC_PROVIDER_ALLOWED".into(), "yes".into())],
        );
        let handle = fixture.start().unwrap().handle;
        // SAFETY: paired with the serialized setup above.
        match previous {
            Some(value) => unsafe { std::env::set_var(blocked, value) },
            None => unsafe { std::env::remove_var(blocked) },
        }

        let body = std::fs::read_to_string(report).unwrap();
        assert!(body.lines().any(|line| line == "DC_PROVIDER_ALLOWED=yes"));
        assert!(
            !body
                .lines()
                .any(|line| line == "DC_PROVIDER_BLOCKED=must-not-cross")
        );
        assert_eq!(
            handle.env,
            vec![("DC_PROVIDER_ALLOWED".into(), "yes".into())]
        );
    }

    #[cfg(unix)]
    #[test]
    fn provider_up_failure_preserves_stderr_for_diagnostics() {
        use std::os::unix::fs::PermissionsExt;

        let dir = Arc::new(tempfile::tempdir().unwrap());
        let script = dir.path().join("devcontainer");
        std::fs::write(
            &script,
            "#!/bin/sh\nif [ \"$1\" = --version ]; then printf '0.70.0\\n'; exit 0; fi\nif [ \"$1\" = read-configuration ]; then printf '{\"configuration\":{\"image\":\"repo\"},\"mergedConfiguration\":{\"image\":\"repo\"}}'; exit 0; fi\nprintf 'provider broke\\n' >&2\nexit 23\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let config_path = dir.path().join("devcontainer.json");
        let content = b"{\"image\":\"repo\"}";
        std::fs::write(&config_path, content).unwrap();
        let config_digest = config_digest(&config_path).unwrap();

        let fixture = startup::tests::OwnedFixture::up(
            dir.clone(),
            script,
            &config_path,
            config_digest,
            content,
            &[],
        );
        let error = fixture
            .start()
            .expect_err("failed provider start must be reported");
        let message = error.to_string();
        assert!(message.contains("failed with"), "{message}");
        assert!(message.contains("provider broke"), "{message}");
    }

    #[test]
    fn closure_digest_changes_when_the_dockerfile_changes() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".devcontainer");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("devcontainer.json");
        std::fs::write(
            &config_path,
            r#"{ "build": { "dockerfile": "Dockerfile" } }"#,
        )
        .unwrap();
        let dockerfile = config_dir.join("Dockerfile");
        std::fs::write(&dockerfile, "FROM scratch\n").unwrap();
        let digest = config_digest(&config_path).unwrap();
        std::fs::write(&dockerfile, "FROM alpine:3\n").unwrap();
        let error = verify_config_digest(&config_path, &digest).unwrap_err();
        assert!(error.to_string().contains("refusing provider use"));
    }

    #[test]
    fn closure_digest_bounds_referenced_file_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".devcontainer");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config = br#"{"build":{"dockerfile":"Dockerfile"}}"#;
        let dockerfile = config_dir.join("Dockerfile");

        std::fs::write(
            &dockerfile,
            vec![b'F'; MAX_DEVCONTAINER_REFERENCE_BYTES as usize],
        )
        .unwrap();
        assert!(closure_digest(&config_dir, config).is_ok());

        std::fs::write(
            &dockerfile,
            vec![b'F'; MAX_DEVCONTAINER_REFERENCE_BYTES as usize + 1],
        )
        .unwrap();
        let error = closure_digest(&config_dir, config).unwrap_err();
        assert!(error.to_string().contains("size limit"), "{error}");
    }

    #[test]
    fn closure_digest_bounds_config_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("devcontainer.json");
        let mut config = br#"{"image":"repo"}"#.to_vec();
        config.resize(MAX_DEVCONTAINER_CONFIG_BYTES as usize, b' ');
        std::fs::write(&config_path, &config).unwrap();
        assert!(config_digest(&config_path).is_ok());

        config.push(b' ');
        std::fs::write(&config_path, config).unwrap();
        let error = config_digest(&config_path).unwrap_err();
        assert!(error.to_string().contains("size limit"), "{error}");
    }

    #[test]
    fn closure_digest_bounds_aggregate_reference_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let reference = dir.path().join("reference");
        std::fs::write(&reference, b"x").unwrap();
        let mut total = MAX_DEVCONTAINER_CLOSURE_BYTES - 1;
        assert_eq!(
            read_closure_reference(&reference, &mut total).unwrap(),
            b"x"
        );
        assert_eq!(total, MAX_DEVCONTAINER_CLOSURE_BYTES);

        let error = read_closure_reference(&reference, &mut total).unwrap_err();
        assert!(error.to_string().contains("size limit"), "{error}");
    }

    #[test]
    fn closure_digest_changes_when_a_compose_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".devcontainer");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("devcontainer.json");
        std::fs::write(
            &config_path,
            r#"{ "dockerComposeFile": ["compose.yml"], "service": "app" }"#,
        )
        .unwrap();
        let compose = config_dir.join("compose.yml");
        std::fs::write(&compose, "services: {}\n").unwrap();
        let digest = config_digest(&config_path).unwrap();
        std::fs::write(&compose, "services:\n  app: {}\n").unwrap();
        let error = verify_config_digest(&config_path, &digest).unwrap_err();
        assert!(error.to_string().contains("refusing provider use"));
    }

    #[test]
    fn closure_digest_refuses_a_missing_or_escaping_reference() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".devcontainer");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("devcontainer.json");
        std::fs::write(
            &config_path,
            r#"{ "build": { "dockerfile": "Dockerfile" } }"#,
        )
        .unwrap();
        let error = config_digest(&config_path).unwrap_err();
        assert!(error.to_string().contains("Dockerfile"));
        assert!(error.to_string().contains("cannot read"));

        std::fs::write(
            &config_path,
            r#"{ "build": { "dockerfile": "../../outside/Dockerfile" } }"#,
        )
        .unwrap();
        let error = config_digest(&config_path).unwrap_err();
        assert!(error.to_string().contains("../../outside/Dockerfile"));
        // Parent traversal is refused outright (THE-520), even before asking
        // whether the target would leave the repository.
        assert!(error.to_string().contains("parent traversal"));
    }

    #[test]
    fn closure_digest_is_stable_for_unchanged_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".devcontainer");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("devcontainer.json");
        std::fs::write(
            &config_path,
            r#"{ "build": { "dockerfile": "Dockerfile" } }"#,
        )
        .unwrap();
        std::fs::write(config_dir.join("Dockerfile"), "FROM scratch\n").unwrap();
        assert_eq!(
            config_digest(&config_path).unwrap(),
            config_digest(&config_path).unwrap()
        );
    }

    #[test]
    fn closure_digest_of_an_image_config_needs_no_references() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("devcontainer.json");
        std::fs::write(&config_path, r#"{ "image": "repo" }"#).unwrap();
        assert!(config_digest(&config_path).is_ok());
    }

    #[test]
    fn closure_digest_changes_when_a_compose_env_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".devcontainer");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("devcontainer.json");
        std::fs::write(
            &config_path,
            r#"{ "dockerComposeFile": ["compose.yml"], "service": "app" }"#,
        )
        .unwrap();
        std::fs::write(
            config_dir.join("compose.yml"),
            "services:\n  app:\n    env_file: .env\n",
        )
        .unwrap();
        std::fs::write(config_dir.join(".env"), "TOKEN=first\n").unwrap();
        let digest = config_digest(&config_path).unwrap();
        std::fs::write(config_dir.join(".env"), "TOKEN=second\n").unwrap();
        let error = verify_config_digest(&config_path, &digest).unwrap_err();
        assert!(error.to_string().contains("refusing provider use"));
    }

    #[test]
    fn closure_digest_uses_first_compose_file_directory_for_later_files() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".devcontainer");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("devcontainer.json");
        std::fs::write(
            &config_path,
            r#"{ "dockerComposeFile": ["app/docker-compose.yml", "docker-compose.yml"], "service": "app" }"#,
        )
        .unwrap();
        // The first file's directory (not the config directory) is the project
        // directory a later file's relative references resolve against. No
        // reference may use parent traversal (THE-520), so the first file sits in
        // a subdirectory instead of above the config directory.
        let project_dir = config_dir.join("app");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::write(project_dir.join("docker-compose.yml"), "services: {}\n").unwrap();
        std::fs::write(
            config_dir.join("docker-compose.yml"),
            "services:\n  app:\n    env_file: .env\n",
        )
        .unwrap();
        let root_env = project_dir.join(".env");
        std::fs::write(&root_env, "TOKEN=first\n").unwrap();
        assert!(!config_dir.join(".env").exists());

        let digest = config_digest(&config_path).unwrap();
        std::fs::write(&root_env, "TOKEN=second\n").unwrap();
        let error = verify_config_digest(&config_path, &digest).unwrap_err();
        assert!(error.to_string().contains("refusing provider use"));
    }

    #[test]
    fn closure_digest_uses_canonical_config_directory_for_compose_paths() {
        let fixture = thegn_core::testenv::symlinked_tempdir();
        if fixture.path() == fixture.real_path() {
            return;
        }
        let real_config_dir = fixture.real_path().join(".devcontainer");
        std::fs::create_dir_all(&real_config_dir).unwrap();
        std::fs::write(
            real_config_dir.join("devcontainer.json"),
            r#"{ "dockerComposeFile": ["compose.yml"], "service": "app" }"#,
        )
        .unwrap();
        std::fs::write(
            real_config_dir.join("compose.yml"),
            "services:\n  app:\n    env_file: .env\n",
        )
        .unwrap();
        std::fs::write(real_config_dir.join(".env"), "TOKEN=value\n").unwrap();

        let real_digest = config_digest(&real_config_dir.join("devcontainer.json")).unwrap();
        let linked_digest =
            config_digest(&fixture.path().join(".devcontainer/devcontainer.json")).unwrap();
        assert_eq!(linked_digest, real_digest);
    }

    #[test]
    fn closure_digest_changes_when_an_extended_compose_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".devcontainer");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("devcontainer.json");
        std::fs::write(
            &config_path,
            r#"{ "dockerComposeFile": ["compose.yml"], "service": "app" }"#,
        )
        .unwrap();
        std::fs::write(
            config_dir.join("compose.yml"),
            "services:\n  app:\n    extends:\n      file: base.yml\n      service: base\n",
        )
        .unwrap();
        std::fs::write(
            config_dir.join("base.yml"),
            "services: {base: {image: one}}\n",
        )
        .unwrap();
        let digest = config_digest(&config_path).unwrap();
        std::fs::write(
            config_dir.join("base.yml"),
            "services: {base: {image: two}}\n",
        )
        .unwrap();
        let error = verify_config_digest(&config_path, &digest).unwrap_err();
        assert!(error.to_string().contains("refusing provider use"));
    }

    #[test]
    fn closure_digest_changes_when_an_included_compose_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".devcontainer");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("devcontainer.json");
        std::fs::write(
            &config_path,
            r#"{ "dockerComposeFile": ["compose.yml"], "service": "app" }"#,
        )
        .unwrap();
        std::fs::write(config_dir.join("compose.yml"), "include: inc.yml\n").unwrap();
        std::fs::write(
            config_dir.join("inc.yml"),
            "services: {app: {image: one}}\n",
        )
        .unwrap();
        let digest = config_digest(&config_path).unwrap();
        std::fs::write(
            config_dir.join("inc.yml"),
            "services: {app: {image: two}}\n",
        )
        .unwrap();
        let error = verify_config_digest(&config_path, &digest).unwrap_err();
        assert!(error.to_string().contains("refusing provider use"));
    }

    #[test]
    fn closure_digest_changes_when_a_compose_build_dockerfile_changes() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".devcontainer");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("devcontainer.json");
        std::fs::write(
            &config_path,
            r#"{ "dockerComposeFile": ["compose.yml"], "service": "app" }"#,
        )
        .unwrap();
        // The build context stays inside the config directory: a `..` context is
        // refused as parent traversal (THE-520).
        std::fs::create_dir_all(config_dir.join("docker")).unwrap();
        std::fs::write(
            config_dir.join("compose.yml"),
            "services:\n  app:\n    build:\n      context: .\n      dockerfile: docker/Dockerfile\n",
        )
        .unwrap();
        let dockerfile = config_dir.join("docker/Dockerfile");
        std::fs::write(&dockerfile, "FROM scratch\n").unwrap();
        let digest = config_digest(&config_path).unwrap();
        std::fs::write(&dockerfile, "FROM alpine:3\n").unwrap();
        let error = verify_config_digest(&config_path, &digest).unwrap_err();
        assert!(error.to_string().contains("refusing provider use"));
    }

    #[test]
    fn closure_digest_refuses_an_escaping_compose_env_file() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".devcontainer");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("devcontainer.json");
        std::fs::write(
            &config_path,
            r#"{ "dockerComposeFile": ["compose.yml"], "service": "app" }"#,
        )
        .unwrap();
        std::fs::write(
            config_dir.join("compose.yml"),
            "services:\n  app:\n    env_file: ../../outside/.env\n",
        )
        .unwrap();
        let error = config_digest(&config_path).unwrap_err().to_string();
        assert!(error.contains("../../outside/.env"), "{error}");
        assert!(error.contains("escapes the repository"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn closure_digest_refuses_a_compose_env_file_symlinked_outside_the_repository() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".devcontainer");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("devcontainer.json");
        std::fs::write(
            &config_path,
            r#"{ "dockerComposeFile": ["compose.yml"], "service": "app" }"#,
        )
        .unwrap();
        std::fs::write(
            config_dir.join("compose.yml"),
            "services:\n  app:\n    env_file: .env\n",
        )
        .unwrap();
        std::fs::write(outside.path().join("outside.env"), "TOKEN=outside\n").unwrap();
        std::os::unix::fs::symlink(outside.path().join("outside.env"), config_dir.join(".env"))
            .unwrap();
        let error = config_digest(&config_path).unwrap_err().to_string();
        assert!(error.contains(".env"), "{error}");
        assert!(
            error.contains("escapes the repository through a symlink"),
            "{error}"
        );
    }

    #[test]
    fn closure_digest_tolerates_a_missing_optional_env_file() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".devcontainer");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("devcontainer.json");
        std::fs::write(
            &config_path,
            r#"{ "dockerComposeFile": ["compose.yml"], "service": "app" }"#,
        )
        .unwrap();
        std::fs::write(
            config_dir.join("compose.yml"),
            "services:\n  app:\n    env_file:\n      - path: optional.env\n        required: false\n",
        )
        .unwrap();
        let first = config_digest(&config_path).unwrap();
        let second = config_digest(&config_path).unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn closure_digest_refuses_compose_include_cycles_beyond_the_depth_bound() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".devcontainer");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("devcontainer.json");
        std::fs::write(
            &config_path,
            r#"{ "dockerComposeFile": ["a.yml"], "service": "app" }"#,
        )
        .unwrap();
        std::fs::write(config_dir.join("a.yml"), "include: b.yml\n").unwrap();
        std::fs::write(config_dir.join("b.yml"), "include: a.yml\n").unwrap();
        assert!(config_digest(&config_path).is_ok());

        for index in 0..6 {
            let next = index + 1;
            let contents = if next < 6 {
                format!("include: {next}.yml\n")
            } else {
                "services: {}\n".to_string()
            };
            std::fs::write(config_dir.join(format!("{index}.yml")), contents).unwrap();
        }
        std::fs::write(
            &config_path,
            r#"{ "dockerComposeFile": ["0.yml"], "service": "app" }"#,
        )
        .unwrap();
        let error = config_digest(&config_path).unwrap_err().to_string();
        assert!(
            error.contains("Compose references exceed the 4 limit"),
            "{error}"
        );
    }

    #[test]
    fn closure_digest_refuses_too_many_compose_references() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".devcontainer");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("devcontainer.json");
        std::fs::write(
            &config_path,
            r#"{ "dockerComposeFile": ["compose.yml"], "service": "app" }"#,
        )
        .unwrap();
        let mut compose = String::from("services:\n  app:\n    env_file:\n");
        for index in 0..257 {
            writeln!(
                compose,
                "      - path: missing-{index}.env\n        required: false"
            )
            .expect("writing to String cannot fail");
        }
        std::fs::write(config_dir.join("compose.yml"), compose).unwrap();
        let error = config_digest(&config_path).unwrap_err().to_string();
        assert!(
            error.contains("Compose references exceed the 256 limit"),
            "{error}"
        );
    }

    #[test]
    fn status_does_not_claim_provider_ready_when_user_pinned_source_wins() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".devcontainer");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("devcontainer.json");
        std::fs::write(&config_path, r#"{"image":"repo-image"}"#).unwrap();
        let selection = thegn_core::devcontainer_select::select_and_parse(dir.path(), None);
        let config = selection.config.as_ref().unwrap();
        let approvals = thegn_core::config_resolve::Approvals::from_canonical(
            thegn_core::devcontainer_overlay::gate_requests(config)
                .into_iter()
                .map(|request| request.canonical()),
        );
        let sandbox = thegn_core::config::SandboxConfig {
            profile: thegn_core::config::SandboxProfile::Open,
            image: "trusted-image".into(),
            ..Default::default()
        };
        let status = status_for_selected(
            config,
            &selection,
            dir.path(),
            &sandbox,
            &approvals,
            &ProbeReport {
                state: ProbeState::Ready,
                executable: Some("devcontainer".into()),
                version: Some("1".into()),
                reason: None,
            },
        );
        assert_eq!(status.state, DevcontainerState::Degraded);
    }

    #[test]
    fn skipped_bind_keeps_raw_cli_ineligible_and_native_fallback_omits_it() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".devcontainer");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("devcontainer.json");
        std::fs::write(
            &config_path,
            r#"{
                "image": "repo",
                "mounts": [{
                    "source": "/workspace/cache",
                    "target": "/cache:ro",
                    "type": "bind"
                }]
            }"#,
        )
        .unwrap();
        let selection = thegn_core::devcontainer_select::select_and_parse(dir.path(), None);
        let config = selection.config.as_ref().unwrap();
        let approvals = thegn_core::config_resolve::Approvals::from_canonical(
            thegn_core::devcontainer_overlay::gate_requests(config)
                .into_iter()
                .map(|request| request.canonical()),
        );
        let sandbox = thegn_core::config::SandboxConfig {
            profile: thegn_core::config::SandboxProfile::Open,
            network: thegn_core::config::Network::Nat,
            ..Default::default()
        };
        let status = status_for_selected(
            config,
            &selection,
            dir.path(),
            &sandbox,
            &approvals,
            &ProbeReport {
                state: ProbeState::Ready,
                executable: Some("devcontainer".into()),
                version: Some("1".into()),
                reason: None,
            },
        );
        assert_eq!(status.state, DevcontainerState::Degraded);

        let allowed = |_: &str| false;
        let local_env = |_: &str| None;
        let container_env = |_: &str| None;
        let worktree = dir.path().to_string_lossy().into_owned();
        let ctx = thegn_core::devcontainer::SubstCtx {
            local_workspace_folder: worktree.clone(),
            container_workspace_folder: worktree.clone(),
            local_env: &local_env,
            container_env: &container_env,
        };
        let mut native = sandbox.clone();
        let outcome = thegn_core::devcontainer_overlay::apply_gated_with_policy(
            config,
            &mut native,
            &ctx,
            &worktree,
            &approvals,
            &allowed,
        );
        assert!(!outcome.raw_cli_mount_eligibility.is_eligible());
        assert_eq!(
            outcome.raw_cli_mount_eligibility.issues,
            vec![thegn_core::devcontainer_overlay::RawCliMountIssue {
                index: 0,
                disposition: thegn_core::devcontainer_overlay::RawCliMountDisposition::Skipped,
            }]
        );
        // Only the sandbox's own mounts remain; the skipped bind is not added.
        assert_eq!(native.mounts, sandbox.mounts);
    }

    #[test]
    fn status_is_hidden_for_an_explicitly_uncontained_local_environment() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".devcontainer.json"), r#"{"image":"repo"}"#).unwrap();
        let sandbox = thegn_core::config::SandboxConfig {
            backend: thegn_core::config::SandboxBackend::None,
            ..Default::default()
        };
        let environment = thegn_core::env::Environment {
            name: "host".into(),
            placement: thegn_core::placement::Placement::Local,
            sandbox,
            data: thegn_core::config::DataMode::InEnv,
            unresolved_selection: false,
        };
        let status = status_for_worktree(
            &thegn_core::config::Config::default(),
            dir.path(),
            dir.path(),
            &environment,
            &thegn_core::config_resolve::Approvals::deny_all(),
            || ProbeReport::unavailable("not installed"),
        );
        assert_eq!(status, None);
    }

    #[test]
    fn lazy_status_refusals_do_not_discover_or_probe_and_keep_status_precedence() {
        use std::cell::Cell;
        use thegn_core::config::{SandboxConfig, SandboxProfile};
        use thegn_core::config_resolve::Approvals;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".devcontainer.json");
        // Approval mode: 0 denies everything, 1 approves only the image,
        // 2 approves the complete exact request set. No request is executed.
        for (body, approval_mode, pinned, strong, expected) in [
            (r#"{}"#, 2, false, false, DevcontainerState::Degraded),
            (
                r#"{"image":"repo"}"#,
                0,
                false,
                false,
                DevcontainerState::Pending,
            ),
            (
                r#"{"image":"repo","postCreateCommand":"must-not-run"}"#,
                1,
                false,
                false,
                DevcontainerState::Pending,
            ),
            (
                r#"{"image":"repo"}"#,
                2,
                true,
                false,
                DevcontainerState::Degraded,
            ),
            (
                r#"{"image":"repo"}"#,
                2,
                false,
                true,
                DevcontainerState::Degraded,
            ),
            (
                r#"{"image":"repo","containerEnv":{"BLOCKED":"${localEnv:THEGN_FIXTURE_SECRET}"}}"#,
                2,
                false,
                false,
                DevcontainerState::Degraded,
            ),
            (
                r#"{"image":"repo","runArgs":["--privileged"]}"#,
                2,
                false,
                false,
                DevcontainerState::Degraded,
            ),
            (
                r#"{"image":"repo","shutdownAction":"none"}"#,
                2,
                false,
                false,
                DevcontainerState::Degraded,
            ),
            (
                r#"{"image":"repo","mysteryFixtureField":true}"#,
                2,
                false,
                false,
                DevcontainerState::Degraded,
            ),
            (
                r#"{"name":"named image","image":"repo"}"#,
                2,
                false,
                false,
                DevcontainerState::Degraded,
            ),
            (
                r#"{"name":"named socket","image":"repo","mounts":[{"source":"/var/run/docker.sock","target":"/run/docker.sock","type":"bind"}]}"#,
                2,
                false,
                false,
                DevcontainerState::Degraded,
            ),
            (
                r#"{"dockerComposeFile":"compose.yml","service":"app"}"#,
                2,
                false,
                false,
                DevcontainerState::Degraded,
            ),
            (
                r#"{"image":"repo"}"#,
                2,
                false,
                false,
                DevcontainerState::Degraded,
            ),
        ] {
            std::fs::write(&path, body).unwrap();
            let selection = thegn_core::devcontainer_select::select_and_parse(dir.path(), None);
            let config = selection.config.as_ref().unwrap();
            let approvals = Approvals::from_canonical(
                thegn_core::devcontainer_overlay::gate_requests(config)
                    .into_iter()
                    .filter(|request| {
                        approval_mode == 2
                            || (approval_mode == 1 && request.key.starts_with("devcontainer.image"))
                    })
                    .map(|request| request.canonical()),
            );
            let sandbox = SandboxConfig {
                profile: if strong {
                    SandboxProfile::default()
                } else {
                    SandboxProfile::Open
                },
                image: if pinned {
                    "trusted-image".into()
                } else {
                    String::new()
                },
                // The CLI can only honour NAT, so the `Ready` row names it.
                network: thegn_core::config::Network::Nat,
                ..Default::default()
            };
            let calls = Cell::new(0);
            let report = ProbeReport {
                state: ProbeState::Ready,
                executable: Some("fixture".into()),
                version: Some("1".into()),
                reason: None,
            };
            let actual = status_for_selected_with_probe_and_endpoint(
                config,
                &selection,
                dir.path(),
                &sandbox,
                &approvals,
                true,
                || {
                    calls.set(calls.get() + 1);
                    report.clone()
                },
            );
            assert_eq!(actual.state, expected, "{body}");
            assert_eq!(
                calls.get(),
                usize::from(expected == DevcontainerState::Ready),
                "{body}"
            );
            assert_eq!(
                actual,
                status_for_selected_with_probe_and_endpoint(
                    config,
                    &selection,
                    dir.path(),
                    &sandbox,
                    &approvals,
                    true,
                    || report.clone(),
                )
            );
        }
    }

    #[test]
    fn absent_off_invalid_and_ambiguous_selection_never_probe() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = thegn_core::config::Config::default();
        cfg.env.clear();
        let mut environment = thegn_core::env::Environment {
            name: "fixture".into(),
            placement: thegn_core::placement::Placement::Local,
            sandbox: thegn_core::config::SandboxConfig {
                profile: thegn_core::config::SandboxProfile::Open,
                ..Default::default()
            },
            data: thegn_core::config::DataMode::InEnv,
            unresolved_selection: false,
        };
        let status = |environment: &thegn_core::env::Environment| {
            status_for_worktree(
                &cfg,
                dir.path(),
                dir.path(),
                environment,
                &thegn_core::config_resolve::Approvals::deny_all(),
                || panic!("ineligible selection must not probe"),
            )
        };
        assert!(status(&environment).is_none());
        environment.sandbox.devcontainer = thegn_core::config::DevcontainerMode::Off;
        assert_eq!(status(&environment).unwrap().state, DevcontainerState::Off);
        environment.sandbox.devcontainer = thegn_core::config::DevcontainerMode::default();
        std::fs::write(dir.path().join(".devcontainer.json"), "{ invalid").unwrap();
        assert_eq!(
            status(&environment).unwrap().state,
            DevcontainerState::Invalid
        );
        std::fs::remove_file(dir.path().join(".devcontainer.json")).unwrap();
        for variant in ["first", "second"] {
            let path = dir.path().join(".devcontainer").join(variant);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("devcontainer.json"), r#"{"image":"fixture"}"#).unwrap();
        }
        assert_eq!(
            status(&environment).unwrap().state,
            DevcontainerState::Ambiguous
        );
        environment.sandbox.enabled = false;
        assert!(status(&environment).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn closure_digest_refuses_a_fifo_reference_without_blocking() {
        // Opening a FIFO for reading blocks until a writer appears; the digest
        // must reject the special file instead of hanging the caller.
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".devcontainer");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("devcontainer.json");
        std::fs::write(&config_path, r#"{ "build": { "dockerfile": "pipe" } }"#).unwrap();
        let fifo = config_dir.join("pipe");
        crate::platform::test_fifo(&fifo).unwrap();

        let (send, receive) = std::sync::mpsc::sync_channel(1);
        let path = config_path.clone();
        let worker = std::thread::spawn(move || {
            send.send(config_digest(&path).map_err(|error| error.to_string()))
                .unwrap();
        });
        let result = receive.recv_timeout(Duration::from_secs(1));
        let rescue = if result.is_err() {
            use std::os::unix::fs::OpenOptionsExt;
            Some(
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&fifo)
                    .unwrap(),
            )
        } else {
            None
        };
        worker.join().unwrap();
        drop(rescue);
        let result = result.expect("config_digest blocked on a FIFO reference");
        let error = result.expect_err("a FIFO reference must be refused");
        assert!(error.contains("pipe"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn exec_argv_refuses_non_utf8_paths_instead_of_mangling_them() {
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join(std::ffi::OsStr::from_bytes(b"ws-\xff"));
        std::fs::create_dir_all(&ws).unwrap();
        let config_path = ws.join(".devcontainer.json");
        let content = b"{\"image\":\"approved\"}";
        std::fs::write(&config_path, content).unwrap();
        let digest = config_digest(&config_path).unwrap();
        let snapshot = snapshot_config(&config_path, &digest, content).unwrap();
        let handle = DevcontainerHandle {
            executable: "/bin/devcontainer".into(),
            endpoint: endpoint(),
            workspace_folder: ws.clone(),
            config_path: config_path.clone(),
            config_identity: identity(&ws, &config_path),
            config_digest: digest,
            config_snapshot: snapshot,
            env: Vec::new(),
            engine_env: Vec::new(),
            ownership_label: "fixture".into(),
            container_id: Some("0".repeat(64)),
        };
        let result =
            CliProvider::with_executable("/bin/devcontainer").exec_argv(&handle, "printf ok");
        // A lossy `display()` would replace the 0xFF byte with U+FFFD and
        // point the provider at a different workspace.
        let error = result.expect_err("a non-UTF-8 workspace must not be mangled into argv");
        assert!(error.to_string().contains("UTF-8"), "{error}");
    }
}
