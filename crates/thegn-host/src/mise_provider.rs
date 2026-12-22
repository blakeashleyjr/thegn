//! Host-side adapter for the generic toolchain activation seam.
//!
//! This is deliberately the only host module that knows the external
//! toolchain executable.  Launches consume a small, identity-stamped cache;
//! resolving a cold cache is always a background operation.  The adapter is
//! therefore safe to call from hydration and launch-spec code without making
//! the event loop wait for a child process.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use termwiz::terminal::TerminalWaker;
use tokio::sync::mpsc::UnboundedSender;

use thegn_core::bundle::ResolvedEnv;
use thegn_core::config::Config;
use thegn_core::config_resolve::GatedRequest;
use thegn_core::devenv::Devshell;
use thegn_core::envplan::EnvRequirements;
use thegn_core::remote::GitLoc;
use thegn_core::repo_trust;
use thegn_core::store::RepoTrustStore;
use thegn_core::toolchain::MiseInject;
use thegn_core::toolchain_activation::{
    ActivationLayer, ActivationPlan, ActivationPolicy, ConfigSetIdentity, DetectedToolchainFiles,
    ProviderAnswer, ProviderContext, ProviderProbe, ProviderState, ToolchainProvider,
    compose_activation, config_set_identity_from_bytes_with_mise_env,
    config_set_identity_with_mise_env, mise_env_request,
};
use thegn_proc::{End, GroupState, Leader, Limits, Stream, Which};

const ORIGIN: &str = "mise";
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(20);
const INSTALL_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_OUTPUT: usize = 1024 * 1024;
const TARGET_DETECT_TIMEOUT: Duration = Duration::from_secs(60);
const MISSING_TOOLS_DIAGNOSTICS_VERSION: u8 = 1;
/// How long a failed missing-tool diagnostics query suppresses retries for the
/// same config identity.
const MISSING_TOOLS_RETRY_DELAY: Duration = Duration::from_secs(300);
const REMOTE_SHIMS_SCRIPT: &str = r#"
case "${MISE_DATA_DIR:-}" in
  /*) data="$MISE_DATA_DIR" ;;
  *) case "${XDG_DATA_HOME:-}" in
       /*) data="$XDG_DATA_HOME/mise" ;;
       *) case "${HOME:-}" in
            /*) data="$HOME/.local/share/mise" ;;
            *) exit 0 ;;
          esac ;;
     esac ;;
esac
d="$data/shims"
[ -d "$d" ] && printf '%s' "$d"
"#;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct CachedActivation {
    identity: ConfigSetIdentity,
    path_entries: Vec<String>,
    env: Vec<(String, String)>,
    #[serde(default)]
    missing_tools: Vec<String>,
    #[serde(default)]
    missing_tools_version: u8,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct CachedRemote {
    key: String,
    #[serde(default)]
    mise_env: Vec<String>,
    /// The probe is name-only output from `DETECT_PROBE_SCRIPT`; it contains
    /// no target file contents or resolved environment values.
    probe: String,
    identity: Option<ConfigSetIdentity>,
    binary: bool,
    shims: Option<String>,
    layer: Option<CachedLayer>,
    #[serde(default)]
    missing_tools: Vec<String>,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct CachedLayer {
    path_entries: Vec<String>,
    env: Vec<(String, String)>,
}

impl CachedLayer {
    fn from_layer(layer: &ActivationLayer) -> Self {
        Self {
            path_entries: layer.path_entries.clone(),
            env: layer.env.clone(),
        }
    }

    fn into_layer(self) -> ActivationLayer {
        ActivationLayer::ready(ORIGIN, self.path_entries, self.env)
    }
}

fn cache_dir() -> PathBuf {
    thegn_core::util::xdg_state_home().join("thegn/mise")
}

fn cache_path(identity: &ConfigSetIdentity) -> PathBuf {
    cache_dir().join(format!("{}.json", identity.hash))
}

fn remote_cache_key(worktree: &str, loc: &GitLoc) -> String {
    let mut hasher = Sha256::new();
    hasher.update(worktree.as_bytes());
    hasher.update([0]);
    match loc {
        GitLoc::Local(path) => {
            hasher.update(b"local\0");
            hasher.update(path.to_string_lossy().as_bytes());
        }
        GitLoc::Remote { ssh, path } => {
            hasher.update(b"ssh\0");
            hasher.update(ssh.host.as_bytes());
            hasher.update([0]);
            hasher.update(ssh.port.to_string().as_bytes());
            hasher.update([0]);
            hasher.update(path.as_bytes());
            hasher.update([0]);
            hasher.update(ssh.ssh_config.as_deref().unwrap_or_default().as_bytes());
            hasher.update([0]);
            hasher.update(ssh.jump_host.as_deref().unwrap_or_default().as_bytes());
            hasher.update([0]);
            hasher.update(ssh.identity.as_deref().unwrap_or_default().as_bytes());
            hasher.update([0]);
            for arg in &ssh.extra_args {
                hasher.update(arg.as_bytes());
                hasher.update([0]);
            }
        }
        GitLoc::Provider {
            control_prefix,
            path,
        } => {
            hasher.update(b"provider\0");
            for arg in control_prefix {
                hasher.update(arg.as_bytes());
                hasher.update([0]);
            }
            hasher.update(path.as_bytes());
        }
    }
    thegn_core::util::hex_lower(hasher.finalize())
}

fn remote_cache_path(worktree: &str, loc: &GitLoc) -> PathBuf {
    cache_dir().join(format!("remote-{}.json", remote_cache_key(worktree, loc)))
}

/// Earliest instant a failed missing-tool query may be retried, per identity.
fn diag_retry_after() -> &'static Mutex<BTreeMap<String, Instant>> {
    static RETRY: OnceLock<Mutex<BTreeMap<String, Instant>>> = OnceLock::new();
    RETRY.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn diag_backoff_active(hash: &str, now: Instant) -> bool {
    diag_retry_after()
        .lock()
        .ok()
        .and_then(|map| map.get(hash).copied())
        .is_some_and(|until| now < until)
}

fn in_flight() -> &'static Mutex<BTreeSet<String>> {
    static KEYS: OnceLock<Mutex<BTreeSet<String>>> = OnceLock::new();
    KEYS.get_or_init(|| Mutex::new(BTreeSet::new()))
}

struct RefreshTarget {
    tx: UnboundedSender<crate::hydrate::RefreshKind>,
    waker: TerminalWaker,
}

fn refresh_target() -> &'static Mutex<Option<RefreshTarget>> {
    static TARGET: OnceLock<Mutex<Option<RefreshTarget>>> = OnceLock::new();
    TARGET.get_or_init(|| Mutex::new(None))
}

/// Install the compositor's existing model-refresh sink. Resolution workers
/// use this same channel as every other off-loop producer; the provider never
/// owns or creates a second event-loop notification path.
pub(crate) fn install_refresh(
    tx: UnboundedSender<crate::hydrate::RefreshKind>,
    waker: TerminalWaker,
) {
    if let Ok(mut target) = refresh_target().lock() {
        *target = Some(RefreshTarget { tx, waker });
    }
}

fn pulse_refresh() {
    if let Ok(target) = refresh_target().lock()
        && let Some(target) = target.as_ref()
    {
        let _ = target.tx.send(crate::hydrate::RefreshKind::Model);
        let _ = target.waker.wake();
    }
}

fn selected_mise_env() -> Result<Vec<String>, String> {
    thegn_core::toolchain_activation::parse_mise_env_selection(
        std::env::var("MISE_ENV").ok().as_deref(),
    )
    .map_err(|_| "MISE_ENV contains an unsupported profile selector".to_string())
}

/// One local detection pass: the worktree's requirements, whether the
/// ambient `MISE_ENV` selector is valid, and the config-set identity (which
/// reads and hashes every declaration file).
struct LocalConfigSet {
    requirements: EnvRequirements,
    mise_env_valid: bool,
    identity: Option<ConfigSetIdentity>,
}

#[cfg(test)]
thread_local! {
    static LOCAL_CONFIG_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CACHE_RECORD_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static SHIMS_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn local_config_set(worktree: &Path) -> LocalConfigSet {
    #[cfg(test)]
    LOCAL_CONFIG_SCANS.with(|scans| scans.set(scans.get() + 1));
    let raw_mise_env = std::env::var("MISE_ENV").ok();
    let mise_env =
        thegn_core::toolchain_activation::parse_mise_env_selection(raw_mise_env.as_deref()).ok();
    let requirements = thegn_core::envplan::detect_with_mise_env(worktree, raw_mise_env.as_deref());
    let identity = mise_env.as_ref().and_then(|mise_env| {
        config_set_identity_with_mise_env(
            &worktree.to_string_lossy(),
            worktree,
            &requirements.toolchain_files,
            mise_env,
        )
    });
    LocalConfigSet {
        requirements,
        mise_env_valid: mise_env.is_some(),
        identity,
    }
}

fn config_set(worktree: &Path) -> (DetectedToolchainFiles, Option<ConfigSetIdentity>) {
    let scan = local_config_set(worktree);
    (scan.requirements.toolchain_files, scan.identity)
}

fn policy(cfg: &Config, approved: bool) -> ActivationPolicy {
    cfg.toolchain.mise.activation_policy(approved)
}

fn approvals_for(db: Option<&thegn_core::db::Db>, repo_root: &Path) -> Vec<String> {
    db.and_then(|db| db.repo_trust_approved(&repo_root.to_string_lossy()).ok())
        .unwrap_or_default()
}

/// The request shown by `repo trust` and the launch-time trust notification.
/// It contains only the config-set digest and relative file names.
pub(crate) fn pending_request(
    cfg: &Config,
    worktree: &Path,
    _repo_root: &Path,
    approved: &[String],
) -> Option<GatedRequest> {
    if !matches!(
        cfg.toolchain.mise.inject,
        MiseInject::Auto | MiseInject::Env
    ) {
        return None;
    }
    let (_, identity) = config_set(worktree);
    pending_for_identity(cfg, identity.as_ref(), approved)
}

/// [`pending_request`] for an identity the caller already scanned, so one
/// launch or hydration reads and hashes the declaration files once.
fn pending_for_identity(
    cfg: &Config,
    identity: Option<&ConfigSetIdentity>,
    approved: &[String],
) -> Option<GatedRequest> {
    if !matches!(
        cfg.toolchain.mise.inject,
        MiseInject::Auto | MiseInject::Env
    ) {
        return None;
    }
    let request = mise_env_request(identity?);
    (!repo_trust::is_approved(&request, approved)).then_some(request)
}

/// Return the target-derived trust request. Runtime callers use the cache-only
/// form so a trust notification cannot block the event loop; the CLI passes
/// `refresh = true` because it is already an off-loop, explicit user action.
pub(crate) fn pending_request_for_target(
    cfg: &Config,
    worktree: &str,
    repo_root: &Path,
    loc: &GitLoc,
    approved: &[String],
    refresh: bool,
) -> Option<GatedRequest> {
    if !matches!(
        cfg.toolchain.mise.inject,
        MiseInject::Auto | MiseInject::Env
    ) {
        return None;
    }
    if !loc.is_remote() {
        return pending_request(cfg, Path::new(worktree), repo_root, approved);
    }
    if refresh {
        let db_approved = approved.to_vec();
        resolve_remote_cache_sync(cfg, worktree, loc, db_approved).ok()?;
    }
    let identity = read_remote_cache(worktree, loc)?.identity;
    let request = mise_env_request(&identity?);
    (!repo_trust::is_approved(&request, approved)).then_some(request)
}

fn resolve_remote_cache_sync(
    cfg: &Config,
    worktree: &str,
    loc: &GitLoc,
    approved: Vec<String>,
) -> Result<(), String> {
    let key = remote_cache_key(worktree, loc);
    let (ok, probe) = target_script(
        loc,
        thegn_core::envplan::DETECT_PROBE_SCRIPT,
        TARGET_DETECT_TIMEOUT,
        64 * 1024,
    )?;
    if !ok {
        return Err("remote toolchain detection failed".into());
    }
    if !thegn_core::envplan::mise_env_probe_is_valid(&probe) {
        return Err("remote MISE_ENV contains an unsupported profile selector".into());
    }
    let mise_env = selected_mise_env()?;
    let requirements = thegn_core::envplan::detect_from_probe(&probe);
    let binary = remote_binary_available(loc);
    let identity = remote_identity(loc, worktree, &requirements.toolchain_files, &mise_env);
    let allowed = approved_identity(identity.as_ref(), &approved);
    let desired = policy(cfg, allowed);
    let layer = if binary && allowed && desired == ActivationPolicy::Environment {
        remote_env(loc).ok()
    } else {
        None
    };
    let missing_tools = if binary {
        target_script(
            loc,
            "mise ls --missing --json",
            Duration::from_secs(5),
            64 * 1024,
        )
        .ok()
        .and_then(|(ok, output)| ok.then(|| parse_missing_tools(&output)))
        .unwrap_or_default()
    } else {
        Vec::new()
    };
    let reason = if !binary {
        Some("toolchain executable is not installed on the target".into())
    } else if identity.is_none() {
        Some("remote toolchain config changed or could not be read".into())
    } else if allowed && desired == ActivationPolicy::Environment && layer.is_none() {
        Some("remote toolchain environment resolver failed".into())
    } else {
        None
    };
    write_remote_cache(
        worktree,
        loc,
        &CachedRemote {
            key,
            mise_env,
            probe,
            identity,
            binary,
            shims: remote_shims_dir(loc).map(|p| p.to_string_lossy().into_owned()),
            layer: layer.as_ref().map(CachedLayer::from_layer),
            missing_tools,
            reason,
        },
    )
}

fn shims_dir() -> Option<PathBuf> {
    #[cfg(test)]
    SHIMS_LOOKUPS.with(|n| n.set(n.get() + 1));
    let shims = shims_candidate(&|key| std::env::var_os(key))?;
    shims.is_dir().then_some(shims)
}

/// The shims directory mise would use. An empty or relative variable is
/// treated as unset (as the XDG spec requires and as the remote `${VAR:-..}`
/// probe does): a relative entry would land on the pane `PATH` and resolve
/// against the pane's working directory, i.e. inside the repository.
fn shims_candidate(env: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    let absolute = |key: &str| {
        env(key)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let data = absolute("MISE_DATA_DIR")
        .or_else(|| absolute("XDG_DATA_HOME").map(|p| p.join("mise")))
        .or_else(|| absolute("HOME").map(|p| p.join(".local/share/mise")))?;
    Some(data.join("shims"))
}

fn executable_available() -> bool {
    thegn_core::util::which_path("mise").is_some()
}

#[derive(Debug)]
enum MiseRunFailure {
    Spawn(String),
    TimedOut,
    OutputLimit,
    DidNotSettle,
    Cancelled,
}

fn classify(run: &thegn_proc::Run) -> Result<(bool, &[u8]), MiseRunFailure> {
    match &run.end {
        End::Spawn(error) => Err(MiseRunFailure::Spawn(error.to_string())),
        End::TimedOut => Err(MiseRunFailure::TimedOut),
        End::OutputLimit(Which::Stdout) => Err(MiseRunFailure::OutputLimit),
        End::LeaderExited => match &run.leader {
            Leader::Reaped(status) if run.group != GroupState::Survivors => {
                Ok((status.success(), &run.stdout.bytes))
            }
            _ => Err(MiseRunFailure::DidNotSettle),
        },
        End::Supervise(_) => Err(MiseRunFailure::DidNotSettle),
        End::OutputLimit(Which::Stderr) => Err(MiseRunFailure::OutputLimit),
        End::Cancelled => Err(MiseRunFailure::Cancelled),
    }
}

fn run_mise_child(
    command: &mut Command,
    timeout: Duration,
    stdout_cap: Option<usize>,
) -> Result<(bool, Vec<u8>), MiseRunFailure> {
    let limits = Limits {
        quiesce_after_leader: Some(Duration::ZERO),
        term_grace: Duration::from_millis(500),
        reader_grace: Duration::from_millis(250),
        stdout: stdout_cap.map_or(Stream::Null, |cap| Stream::HeadOrFail { cap }),
        ..Limits::silent(timeout)
    };
    let run = thegn_proc::run(command, &limits, &AtomicBool::new(false));
    classify(&run).map(|(success, bytes)| (success, bytes.to_vec()))
}

fn mise_failure_message(
    failure: MiseRunFailure,
    start: &str,
    timeout: &str,
    failed: &str,
) -> String {
    match failure {
        MiseRunFailure::Spawn(error) => format!("{start}: {error}"),
        MiseRunFailure::TimedOut => timeout.to_string(),
        MiseRunFailure::OutputLimit => format!("{failed}: output exceeded its bound"),
        MiseRunFailure::DidNotSettle | MiseRunFailure::Cancelled => {
            format!("{failed}: process did not settle")
        }
    }
}

/// Run a target command with a deadline and a bounded stdout capture. This is
/// the common transport for SSH/provider detection and activation.
fn run_target_command(
    mut command: Command,
    timeout: Duration,
    max_output: usize,
) -> Result<(bool, String), String> {
    let (success, bytes) =
        run_mise_child(&mut command, timeout, Some(max_output)).map_err(|e| {
            mise_failure_message(
                e,
                "failed to start target toolchain command",
                "target toolchain command timed out",
                "target toolchain command failed",
            )
        })?;
    let output =
        String::from_utf8(bytes).map_err(|_| "target toolchain command returned invalid UTF-8")?;
    Ok((success, output))
}

fn target_script(
    loc: &GitLoc,
    script: &str,
    timeout: Duration,
    max_output: usize,
) -> Result<(bool, String), String> {
    run_target_command(loc.sh_command(script), timeout, max_output)
}

#[cfg(test)]
fn remote_requirements(loc: &GitLoc) -> Result<EnvRequirements, String> {
    let (ok, output) = target_script(
        loc,
        thegn_core::envplan::DETECT_PROBE_SCRIPT,
        TARGET_DETECT_TIMEOUT,
        64 * 1024,
    )?;
    ok.then(|| thegn_core::envplan::detect_from_probe(&output))
        .ok_or_else(|| "remote toolchain detection failed".into())
}

fn remote_file(loc: &GitLoc, relative: &str) -> Option<Vec<u8>> {
    let quoted = thegn_core::util::sh_quote(relative);
    let script = format!(
        "no_symlink_components() {{ path=\"$1\"; while [ \"$path\" != . ] && [ \"$path\" != / ] && [ -n \"$path\" ]; do [ ! -L \"$path\" ] || return 1; case \"$path\" in */*) path=\"${{path%/*}}\"; [ -n \"$path\" ] || path=.;; *) path=.;; esac; done; }}; if no_symlink_components {quoted} && [ -f {quoted} ] && [ ! -L {quoted} ]; then cat {quoted}; else exit 42; fi"
    );
    let (ok, output) = target_script(loc, &script, TARGET_DETECT_TIMEOUT, MAX_OUTPUT).ok()?;
    ok.then(|| output.into_bytes())
}

/// Derive trust from the files on the remote target, not from a local
/// placeholder worktree. The request remains the normal core `mise.env`
/// request, so local and remote approvals share one canonical identity format.
fn remote_identity(
    loc: &GitLoc,
    worktree_identity: &str,
    detected: &DetectedToolchainFiles,
    mise_env: &[String],
) -> Option<ConfigSetIdentity> {
    let mut contents = detected
        .all_files()
        .into_iter()
        .map(|relative| Some((relative.clone(), remote_file(loc, &relative)?)))
        .collect::<Option<Vec<_>>>()?;
    if let Some(lock) = remote_file(loc, "mise.lock") {
        contents.push(("mise.lock".into(), lock));
    }
    config_set_identity_from_bytes_with_mise_env(worktree_identity, &contents, mise_env)
}

fn approved_identity(identity: Option<&ConfigSetIdentity>, approved: &[String]) -> bool {
    identity
        .map(mise_env_request)
        .is_some_and(|request| repo_trust::is_approved(&request, approved))
}

fn remote_binary_available(loc: &GitLoc) -> bool {
    target_script(
        loc,
        "command -v mise >/dev/null 2>&1",
        Duration::from_secs(5),
        1,
    )
    .is_ok_and(|(ok, _)| ok)
}

fn remote_shims_dir(loc: &GitLoc) -> Option<PathBuf> {
    let (ok, output) =
        target_script(loc, REMOTE_SHIMS_SCRIPT, Duration::from_secs(5), 4096).ok()?;
    ok.then(|| output.trim())
        .filter(|path| !path.is_empty())
        .and_then(|path| absolute_shims_path(PathBuf::from(path)))
}

fn absolute_shims_path(path: PathBuf) -> Option<PathBuf> {
    path.is_absolute().then_some(path)
}

fn remote_env(loc: &GitLoc) -> Result<ActivationLayer, String> {
    selected_mise_env()?;
    let output = r#"
env -i \
  PATH="${PATH:-/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin}" \
  HOME="${HOME:-/root}" USER="${USER:-}" LANG="${LANG:-C}" \
  MISE_DATA_DIR="${MISE_DATA_DIR:-}" XDG_DATA_HOME="${XDG_DATA_HOME:-}" \
  MISE_ENV="${MISE_ENV:-}" mise env -s json
"#;
    let (ok, output) = target_script(loc, output, RESOLVE_TIMEOUT, MAX_OUTPUT)?;
    if !ok {
        return Err("remote toolchain environment resolver failed".into());
    }
    parse_env_output(&output).ok_or_else(|| "invalid remote resolver JSON".into())
}

fn cached_layer(layer: Option<CachedLayer>) -> Option<ActivationLayer> {
    layer.map(CachedLayer::into_layer)
}

fn read_cache_record(identity: &ConfigSetIdentity) -> Option<CachedActivation> {
    #[cfg(test)]
    CACHE_RECORD_READS.with(|n| n.set(n.get() + 1));
    let path = cache_path(identity);
    if !crate::platform::is_owner_only(&path) {
        return None;
    }
    let raw = std::fs::read_to_string(path).ok()?;
    let cached = serde_json::from_str::<CachedActivation>(&raw).ok()?;
    (cached.identity == *identity).then_some(cached)
}

fn missing_tools_diagnostics_stale(cached: &CachedActivation) -> bool {
    cached.missing_tools_version < MISSING_TOOLS_DIAGNOSTICS_VERSION
}

fn read_remote_cache(worktree: &str, loc: &GitLoc) -> Option<CachedRemote> {
    let path = remote_cache_path(worktree, loc);
    if !crate::platform::is_owner_only(&path) {
        return None;
    }
    let raw = std::fs::read_to_string(path).ok()?;
    let cached = serde_json::from_str::<CachedRemote>(&raw).ok()?;
    let mise_env = selected_mise_env().ok()?;
    (cached.key == remote_cache_key(worktree, loc) && cached.mise_env == mise_env).then_some(cached)
}

fn write_remote_cache(worktree: &str, loc: &GitLoc, cached: &CachedRemote) -> Result<(), String> {
    let dir = cache_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    crate::platform::restrict_dir_owner_only(&dir);
    let path = remote_cache_path(worktree, loc);
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec(cached).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, data).map_err(|e| e.to_string())?;
    crate::platform::restrict_file_owner_only(&tmp);
    std::fs::rename(tmp, path).map_err(|e| e.to_string())
}

fn remote_cached_activation(
    cfg: &Config,
    worktree: &str,
    repo_root: &Path,
    loc: &GitLoc,
    db: Option<&thegn_core::db::Db>,
) -> ProviderAnswer {
    let Some(cached) = read_remote_cache(worktree, loc) else {
        return ProviderAnswer::Reserved {
            origin: ORIGIN.into(),
            reason: "remote toolchain state is resolving; using the safe base environment".into(),
        };
    };
    let requirements = thegn_core::envplan::detect_from_probe(&cached.probe);
    if requirements.toolchain_files.is_empty() {
        return ProviderAnswer::Reserved {
            origin: ORIGIN.into(),
            reason: "remote target has no declared toolchain".into(),
        };
    }
    if !cached.binary {
        return ProviderAnswer::Unavailable {
            origin: ORIGIN.into(),
            reason: "toolchain executable is not installed on the target".into(),
        };
    }
    let approved = db
        .map(|db| approvals_for(Some(db), repo_root))
        .unwrap_or_default();
    let allowed = approved_identity(cached.identity.as_ref(), &approved);
    let desired = policy(cfg, allowed);
    let provider = MiseProvider {
        binary: cached.binary,
        shims: cached
            .shims
            .and_then(|path| absolute_shims_path(PathBuf::from(path))),
        cached: (desired == ActivationPolicy::Environment && allowed)
            .then(|| cached_layer(cached.layer.clone()))
            .flatten(),
    };
    provider.activate(&ProviderContext {
        worktree_identity: worktree.into(),
        detected: requirements.toolchain_files,
        policy: desired,
        config_approved: allowed,
    })
}

/// Detect the declarations in the selected OCI/provider target. This keeps
/// target-local facts together with the provider operation and is also used by
/// host provisioning, where the host worktree may only be a placeholder.
pub(crate) fn detect_on_target(
    runner: &thegn_svc::host::OciRunner,
    container: &str,
    target_worktree: &str,
) -> Result<(EnvRequirements, Option<String>), String> {
    let mise_env = selected_mise_env()?;
    let script = format!(
        "cd {} 2>/dev/null && {}",
        thegn_core::util::sh_quote(target_worktree),
        thegn_core::envplan::DETECT_PROBE_SCRIPT
    );
    let (ok, output, _) = runner.exec_in_container(container, &script, TARGET_DETECT_TIMEOUT)?;
    let requirements = ok
        .then(|| thegn_core::envplan::detect_from_probe(&output))
        .ok_or_else(|| "target toolchain detection failed".to_string())?;
    if !thegn_core::envplan::mise_env_probe_is_valid(&output) {
        return Err("target MISE_ENV contains an unsupported profile selector".into());
    }
    let mut contents = requirements
        .toolchain_files
        .all_files()
        .into_iter()
        .map(|relative| {
            Some((
                relative.clone(),
                target_file(runner, container, target_worktree, &relative)?,
            ))
        })
        .collect::<Option<Vec<_>>>();
    if let Some(lock) = target_file(runner, container, target_worktree, "mise.lock")
        && let Some(contents) = &mut contents
    {
        contents.push(("mise.lock".into(), lock));
    }
    let identity = contents.and_then(|contents| {
        thegn_core::toolchain_activation::config_set_identity_from_bytes_with_mise_env(
            target_worktree,
            &contents,
            &mise_env,
        )
    });
    Ok((requirements, identity.map(|identity| identity.hash)))
}

fn target_file(
    runner: &thegn_svc::host::OciRunner,
    container: &str,
    target_worktree: &str,
    relative: &str,
) -> Option<Vec<u8>> {
    let quoted = thegn_core::util::sh_quote(relative);
    let script = format!(
        "cd {} 2>/dev/null && no_symlink_components() {{ path=\"$1\"; while [ \"$path\" != . ] && [ \"$path\" != / ] && [ -n \"$path\" ]; do [ ! -L \"$path\" ] || return 1; case \"$path\" in */*) path=\"${{path%/*}}\"; [ -n \"$path\" ] || path=.;; *) path=.;; esac; done; }}; if no_symlink_components {quoted} && [ -f {quoted} ] && [ ! -L {quoted} ]; then cat {quoted}; else exit 42; fi",
        thegn_core::util::sh_quote(target_worktree),
    );
    let (ok, output, _) = runner
        .exec_in_container(container, &script, TARGET_DETECT_TIMEOUT)
        .ok()?;
    ok.then(|| output.into_bytes())
}

fn target_identity(
    runner: &thegn_svc::host::OciRunner,
    container: &str,
    target_worktree: &str,
    worktree_identity: &str,
    detected: &DetectedToolchainFiles,
    mise_env: &[String],
) -> Option<ConfigSetIdentity> {
    let mut contents = detected
        .all_files()
        .into_iter()
        .map(|relative| {
            Some((
                relative.clone(),
                target_file(runner, container, target_worktree, &relative)?,
            ))
        })
        .collect::<Option<Vec<_>>>()?;
    if let Some(lock) = target_file(runner, container, target_worktree, "mise.lock") {
        contents.push(("mise.lock".into(), lock));
    }
    config_set_identity_from_bytes_with_mise_env(worktree_identity, &contents, mise_env)
}

/// Run the provider-owned install inside the selected target. This is the
/// explicit host-provisioning operation; normal launch activation never calls
/// it. Trust is checked against target-side bytes before any install command.
pub(crate) fn install_on_target(
    cfg: &Config,
    worktree_identity: &str,
    target_worktree: &str,
    repo_root: &Path,
    runner: &thegn_svc::host::OciRunner,
    container: &str,
    requirements: &EnvRequirements,
) -> Result<(), String> {
    if cfg.toolchain.mise.inject == MiseInject::Off {
        return Err("toolchain activation is off ([toolchain.mise] inject = \"off\")".into());
    }
    let mise_env = selected_mise_env()?;
    let Some(identity) = target_identity(
        runner,
        container,
        target_worktree,
        worktree_identity,
        &requirements.toolchain_files,
        &mise_env,
    ) else {
        return Err("target toolchain config changed or could not be read; install refused".into());
    };
    let db = thegn_core::db::Db::open()
        .map_err(|_| "repo trust state is unavailable; install refused".to_string())?;
    let approved = db
        .repo_trust_approved(&repo_root.to_string_lossy())
        .map_err(|_| "repo trust state is unavailable; install refused".to_string())?;
    if !approved_identity(Some(&identity), &approved) {
        return Err("target toolchain config is not approved; review `thegn repo trust`".into());
    }
    let (available, _, _) = runner
        .exec_in_container(
            container,
            "command -v mise >/dev/null 2>&1",
            Duration::from_secs(5),
        )
        .map_err(|_| "toolchain executable is not installed on the target".to_string())?;
    if !available {
        return Err("toolchain executable is not installed on the target".into());
    }
    let script = format!(
        "cd {} 2>/dev/null && env -i PATH=\"${{PATH:-/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin}}\" HOME=\"${{HOME:-/root}}\" USER=\"${{USER:-}}\" LANG=\"${{LANG:-C}}\" MISE_DATA_DIR=\"${{MISE_DATA_DIR:-}}\" XDG_DATA_HOME=\"${{XDG_DATA_HOME:-}}\" MISE_ENV=\"${{MISE_ENV:-}}\" mise install",
        thegn_core::util::sh_quote(target_worktree),
    );
    let (ok, _, _) = runner
        .exec_in_container(container, &script, INSTALL_TIMEOUT)
        .map_err(|e| format!("target toolchain install failed: {e}"))?;
    ok.then_some(())
        .ok_or_else(|| "target toolchain install failed".into())
}

/// Install the active worktree's declared tools after the user has explicitly
/// approved its current config set. This is intentionally the only install
/// entry point: launch activation uses shims/cache and never calls it.
pub(crate) fn install(cfg: &Config, worktree: &Path, repo_root: &Path) -> Result<(), String> {
    if !worktree.is_dir() {
        return Err("active worktree is unavailable".into());
    }
    // The checked resolver requires UTF-8; use the same lossy spelling as
    // the former resolver while keeping DB open/query failures checked.
    let worktree_path = worktree.to_string_lossy();
    match GitLoc::for_worktree_checked(Path::new(worktree_path.as_ref())) {
        Ok(loc) if loc.is_remote() => {
            return Err("selected worktree is remote; install its toolchain there".into());
        }
        Ok(_) => {}
        Err(error) => {
            return Err(format!(
                "cannot read where this worktree lives ({error}); install refused so a remote worktree's toolchain is never installed on this host"
            ));
        }
    }
    if cfg.toolchain.mise.inject == MiseInject::Off {
        return Err("toolchain activation is off ([toolchain.mise] inject = \"off\")".into());
    }
    selected_mise_env()?;
    let (detected, identity) = config_set(worktree);
    if detected.is_empty() {
        return Err("no declared worktree toolchain found".into());
    }
    let Some(identity) = identity else {
        return Err("worktree toolchain config changed; retry install".into());
    };
    let db = thegn_core::db::Db::open()
        .map_err(|_| "repo trust state is unavailable; install refused".to_string())?;
    let approved = db
        .repo_trust_approved(&repo_root.to_string_lossy())
        .map_err(|_| "repo trust state is unavailable; install refused".to_string())?;
    let request = mise_env_request(&identity);
    if !repo_trust::is_approved(&request, &approved) {
        return Err("worktree toolchain config is not approved; review `thegn repo trust`".into());
    }
    if !executable_available() {
        return Err("toolchain executable is not installed".into());
    }

    let mut command = Command::new("mise");
    command
        .arg("install")
        .current_dir(worktree)
        .env_clear()
        .envs(std::env::vars().filter(|(key, _)| {
            matches!(
                key.as_str(),
                "PATH" | "HOME" | "USER" | "LANG" | "MISE_DATA_DIR" | "XDG_DATA_HOME" | "MISE_ENV"
            )
        }));
    let (success, _) = run_mise_child(&mut command, INSTALL_TIMEOUT, None).map_err(|e| {
        mise_failure_message(
            e,
            "failed to start toolchain install",
            "toolchain install timed out",
            "toolchain install failed",
        )
    })?;
    success
        .then_some(())
        .ok_or_else(|| "toolchain install failed".into())
}

/// The launch layer of a successful record; a degraded record has none.
fn ready_layer(cached: CachedActivation) -> Option<ActivationLayer> {
    cached
        .reason
        .is_none()
        .then(|| ActivationLayer::ready(ORIGIN, cached.path_entries, cached.env))
}

fn write_cache(
    identity: &ConfigSetIdentity,
    layer: Option<ActivationLayer>,
    missing_tools: Vec<String>,
    reason: Option<String>,
) -> Result<(), String> {
    let dir = cache_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    crate::platform::restrict_dir_owner_only(&dir);
    let path = cache_path(identity);
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec(&CachedActivation {
        identity: identity.clone(),
        path_entries: layer
            .as_ref()
            .map(|layer| layer.path_entries.clone())
            .unwrap_or_default(),
        env: layer.map(|layer| layer.env).unwrap_or_default(),
        missing_tools,
        missing_tools_version: MISSING_TOOLS_DIAGNOSTICS_VERSION,
        reason,
    })
    .map_err(|e| e.to_string())?;
    std::fs::write(&tmp, data).map_err(|e| e.to_string())?;
    crate::platform::restrict_file_owner_only(&tmp);
    std::fs::rename(tmp, path).map_err(|e| e.to_string())
}

fn safe_env_key(key: &str) -> bool {
    !key.is_empty()
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !matches!(
            key,
            "HOME" | "PWD" | "OLDPWD" | "SHELL" | "USER" | "LOGNAME"
        )
}

/// Parse the machine-readable environment response without retaining shell
/// syntax or command output.  Both current object output and the older
/// `{variables: {KEY: {value: ...}}}` shape are accepted.
fn parse_env_output(raw: &str) -> Option<ActivationLayer> {
    let value = serde_json::from_str::<serde_json::Value>(raw).ok()?;
    let object = value.as_object()?;
    let vars = object
        .get("variables")
        .and_then(serde_json::Value::as_object)
        .unwrap_or(object);
    let mut env = BTreeMap::new();
    let mut paths = Vec::new();
    for (key, value) in vars {
        if key == "_.path" || key == "_" {
            if let Some(path) = value.as_str() {
                paths.extend(std::env::split_paths(path).map(|p| p.to_string_lossy().into_owned()));
            } else if let Some(path) = value.get("value").and_then(|v| v.as_str()) {
                paths.extend(std::env::split_paths(path).map(|p| p.to_string_lossy().into_owned()));
            }
            continue;
        }
        let value = value
            .as_str()
            .or_else(|| value.get("value").and_then(|v| v.as_str()));
        if safe_env_key(key) && key != "PATH" {
            if let Some(value) = value {
                env.insert(key.clone(), value.to_string());
            }
        } else if key == "PATH"
            && let Some(value) = value
        {
            paths.extend(std::env::split_paths(value).map(|p| p.to_string_lossy().into_owned()));
        }
    }
    Some(ActivationLayer::ready(
        ORIGIN,
        paths,
        env.into_iter().collect(),
    ))
}

fn run_env(worktree: &Path) -> Result<String, String> {
    selected_mise_env()?;
    let mut command = Command::new("mise");
    command
        .args(["env", "-s", "json"])
        .current_dir(worktree)
        .env_clear()
        .envs(std::env::vars().filter(|(k, _)| {
            matches!(
                k.as_str(),
                "PATH" | "HOME" | "USER" | "LANG" | "MISE_DATA_DIR" | "XDG_DATA_HOME" | "MISE_ENV"
            )
        }));
    let (success, bytes) = run_mise_child(&mut command, RESOLVE_TIMEOUT, Some(MAX_OUTPUT))
        .map_err(|e| {
            mise_failure_message(
                e,
                "failed to start toolchain resolver",
                "toolchain environment resolution timed out",
                "toolchain environment resolver failed",
            )
        })?;
    if !success {
        return Err("toolchain environment resolver failed".into());
    }
    String::from_utf8(bytes).map_err(|_| "toolchain resolver returned invalid UTF-8".into())
}

/// Run a bounded, non-interactive informational query. This is used only by
/// the CLI doctor path; hydration and launch use `status`/the cache above.
fn run_info(worktree: &Path, args: &[&str], timeout: Duration) -> Result<String, String> {
    let mut command = Command::new("mise");
    command
        .args(args)
        .current_dir(worktree)
        .env_clear()
        .envs(std::env::vars().filter(|(key, _)| {
            matches!(
                key.as_str(),
                "PATH" | "HOME" | "USER" | "LANG" | "MISE_DATA_DIR" | "XDG_DATA_HOME" | "MISE_ENV"
            )
        }));
    let (success, output) =
        run_mise_child(&mut command, timeout, Some(16 * 1024)).map_err(|e| {
            mise_failure_message(
                e,
                "failed to start informational query",
                "informational query timed out",
                "informational query failed",
            )
        })?;
    if !success {
        return Err("informational query failed".into());
    }
    String::from_utf8(output).map_err(|_| "informational query returned invalid UTF-8".into())
}

fn parse_missing_tools(raw: &str) -> Vec<String> {
    let mut names = BTreeSet::new();
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) {
        let mut values = vec![&value];
        while let Some(value) = values.pop() {
            match value {
                serde_json::Value::Array(items) => values.extend(items),
                serde_json::Value::Object(object) => {
                    if missing_entry(object) {
                        for key in ["name", "tool", "plugin"] {
                            if let Some(name) = object.get(key).and_then(|v| v.as_str()) {
                                names.insert(name.to_string());
                            }
                        }
                    }
                    // `mise ls --json` keys each tool's version entries by the
                    // tool name (`{"node": [{"version": .., "installed": false}]}`);
                    // the entries themselves carry no name field.
                    for (tool, entries) in object {
                        if let serde_json::Value::Array(entries) = entries
                            && entries.iter().any(|entry| {
                                entry.as_object().is_some_and(|record| {
                                    missing_entry(record)
                                        && record.get("version").is_some()
                                        && !["name", "tool", "plugin"].iter().any(|key| {
                                            record
                                                .get(*key)
                                                .and_then(|value| value.as_str())
                                                .is_some()
                                        })
                                })
                            })
                        {
                            names.insert(tool.clone());
                        }
                    }
                    values.extend(object.values());
                }
                _ => {}
            }
        }
    }
    names.into_iter().collect()
}

fn missing_entry(object: &serde_json::Map<String, serde_json::Value>) -> bool {
    object.get("installed").and_then(|v| v.as_bool()) == Some(false)
        || object.get("missing").and_then(|v| v.as_bool()) == Some(true)
}

fn resolve_cached(worktree: &Path, identity: &ConfigSetIdentity) {
    let result = run_env(worktree)
        .and_then(|raw| parse_env_output(&raw).ok_or_else(|| "invalid resolver JSON".to_string()))
        .and_then(|layer| {
            let missing_tools = run_info(
                worktree,
                &["ls", "--missing", "--json"],
                Duration::from_secs(5),
            )
            .map(|raw| parse_missing_tools(&raw))
            .unwrap_or_default();
            write_cache(identity, Some(layer), missing_tools, None)
        });
    if let Err(reason) = result {
        let _ = write_cache(identity, None, Vec::new(), Some(reason.clone()));
        tracing::debug!(target: "thegn::toolchain", %reason, "toolchain environment unavailable");
    }
    pulse_refresh();
    if let Ok(mut keys) = in_flight().lock() {
        keys.remove(&identity.hash);
    }
}

fn prewarm(worktree: &Path, identity: &ConfigSetIdentity) {
    let cached = read_cache_record(identity);
    if cached
        .as_ref()
        .is_some_and(|record| record.reason.is_none() && missing_tools_diagnostics_stale(record))
    {
        refresh_missing_tools_off_loop(worktree, identity);
        return;
    }
    // A degraded record is diagnostic state, not a successful cache hit. It
    // must remain retryable so a transient mise/plugin failure does not become
    // permanent for this unchanged config identity.
    if cached
        .as_ref()
        .is_some_and(|record| record.reason.is_none())
        || !executable_available()
    {
        return;
    }
    let Ok(mut keys) = in_flight().lock() else {
        return;
    };
    if !keys.insert(identity.hash.clone()) {
        return;
    }
    let worktree = worktree.to_path_buf();
    let identity = identity.clone();
    let key = identity.hash.clone();
    if thegn_core::thread_name::try_spawn_named("thegn-toolchain", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
        resolve_cached(&worktree, &identity);
    })
    .is_err()
    {
        // A failed worker spawn must not permanently suppress retries for this
        // identity. Resource exhaustion is transient and the next launch can
        // succeed once another worker exits.
        if let Ok(mut keys) = in_flight().lock() {
            keys.remove(&key);
        }
    }
}

fn refresh_missing_tools_off_loop(worktree: &Path, identity: &ConfigSetIdentity) {
    if diag_backoff_active(&identity.hash, Instant::now()) {
        return;
    }
    let Ok(mut keys) = in_flight().lock() else {
        return;
    };
    if !keys.insert(identity.hash.clone()) {
        return;
    }
    let worktree = worktree.to_path_buf();
    let identity = identity.clone();
    let key = identity.hash.clone();
    let thread_key = key.clone();
    if thegn_core::thread_name::try_spawn_named("thegn-mise-diag", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
        if refresh_missing_tools_now(&worktree, &identity) {
            pulse_refresh();
        }
        if let Ok(mut keys) = in_flight().lock() {
            keys.remove(&thread_key);
        }
    })
    .is_err()
    {
        keys.remove(&key);
    }
}

/// Re-query the missing-tool names of a successful record whose diagnostics
/// predate the current format. A failed query leaves the record (and the
/// names it already knows) untouched and suppresses retries for this identity
/// for `MISSING_TOOLS_RETRY_DELAY`, so hydration ticks and launches do not
/// respawn it; a successful query stamps the current version.
fn refresh_missing_tools_now(worktree: &Path, identity: &ConfigSetIdentity) -> bool {
    refresh_missing_tools_with(identity, Instant::now(), || {
        run_info(
            worktree,
            &["ls", "--missing", "--json"],
            Duration::from_secs(5),
        )
    })
}

fn refresh_missing_tools_with(
    identity: &ConfigSetIdentity,
    now: Instant,
    query: impl FnOnce() -> Result<String, String>,
) -> bool {
    if diag_backoff_active(&identity.hash, now) {
        return false;
    }
    let Some(cached) = read_cache_record(identity)
        .filter(|cached| cached.reason.is_none() && missing_tools_diagnostics_stale(cached))
    else {
        return false;
    };
    let raw = match query() {
        Ok(raw) => raw,
        Err(reason) => {
            if let Ok(mut map) = diag_retry_after().lock() {
                map.insert(identity.hash.clone(), now + MISSING_TOOLS_RETRY_DELAY);
            }
            tracing::debug!(target: "thegn::toolchain", %reason, "toolchain diagnostics query failed; will retry later");
            return false;
        }
    };
    if let Ok(mut map) = diag_retry_after().lock() {
        map.remove(&identity.hash);
    }
    let layer = ActivationLayer::ready(ORIGIN, cached.path_entries, cached.env);
    match write_cache(
        identity,
        Some(layer),
        parse_missing_tools(&raw),
        cached.reason,
    ) {
        Ok(()) => true,
        Err(reason) => {
            tracing::debug!(target: "thegn::toolchain", %reason, "toolchain diagnostics cache refresh failed");
            false
        }
    }
}

fn resolve_remote_cache(cfg: &Config, worktree: &str, loc: &GitLoc, approved: Vec<String>) {
    let key = remote_cache_key(worktree, loc);
    let result = target_script(
        loc,
        thegn_core::envplan::DETECT_PROBE_SCRIPT,
        TARGET_DETECT_TIMEOUT,
        64 * 1024,
    )
    .and_then(|(ok, probe)| {
        if !ok {
            return Err("remote toolchain detection failed".into());
        }
        if !thegn_core::envplan::mise_env_probe_is_valid(&probe) {
            return Err("remote MISE_ENV contains an unsupported profile selector".into());
        }
        let mise_env = selected_mise_env()?;
        let requirements = thegn_core::envplan::detect_from_probe(&probe);
        let binary = remote_binary_available(loc);
        let identity = remote_identity(loc, worktree, &requirements.toolchain_files, &mise_env);
        let allowed = approved_identity(identity.as_ref(), &approved);
        let desired = policy(cfg, allowed);
        let layer = if binary && allowed && desired == ActivationPolicy::Environment {
            remote_env(loc).ok()
        } else {
            None
        };
        let missing_tools = if binary {
            target_script(
                loc,
                "mise ls --missing --json",
                Duration::from_secs(5),
                64 * 1024,
            )
            .ok()
            .and_then(|(ok, output)| ok.then(|| parse_missing_tools(&output)))
            .unwrap_or_default()
        } else {
            Vec::new()
        };
        let reason = if !binary {
            Some("toolchain executable is not installed on the target".into())
        } else if identity.is_none() {
            Some("remote toolchain config changed or could not be read".into())
        } else if allowed && desired == ActivationPolicy::Environment && layer.is_none() {
            Some("remote toolchain environment resolver failed".into())
        } else {
            None
        };
        let cached = CachedRemote {
            key: key.clone(),
            mise_env: mise_env.clone(),
            probe,
            identity,
            binary,
            shims: remote_shims_dir(loc).map(|p| p.to_string_lossy().into_owned()),
            layer: layer.as_ref().map(CachedLayer::from_layer),
            missing_tools,
            reason,
        };
        Ok((requirements, cached))
    });
    let result = result.and_then(|(_, cached)| write_remote_cache(worktree, loc, &cached));
    if let Err(reason) = result {
        let cached = CachedRemote {
            key: key.clone(),
            mise_env: Vec::new(),
            probe: String::new(),
            identity: None,
            binary: false,
            shims: None,
            layer: None,
            missing_tools: Vec::new(),
            reason: Some(reason),
        };
        let _ = write_remote_cache(worktree, loc, &cached);
    }
    pulse_refresh();
    if let Ok(mut keys) = in_flight().lock() {
        keys.remove(&format!("remote:{key}"));
    }
}

fn prewarm_remote(
    cfg: &Config,
    worktree: &str,
    repo_root: &Path,
    loc: &GitLoc,
    db: Option<&thegn_core::db::Db>,
) {
    let key = format!("remote:{}", remote_cache_key(worktree, loc));
    if let Ok(mut keys) = in_flight().lock() {
        if !keys.insert(key.clone()) {
            return;
        }
    } else {
        return;
    }
    let cfg = cfg.clone();
    let worktree = worktree.to_string();
    let repo_root = repo_root.to_path_buf();
    let loc = loc.clone();
    let approved = db
        .map(|db| approvals_for(Some(db), repo_root.as_path()))
        .unwrap_or_default();
    if thegn_core::thread_name::try_spawn_named("thegn-tc-remote", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
        resolve_remote_cache(&cfg, &worktree, &loc, approved);
    })
    .is_err()
    {
        // Keep the remote resolver retryable when the OS refuses a new worker.
        if let Ok(mut keys) = in_flight().lock() {
            keys.remove(&key);
        }
    }
}

struct MiseProvider {
    binary: bool,
    shims: Option<PathBuf>,
    cached: Option<ActivationLayer>,
}

impl ToolchainProvider for MiseProvider {
    fn kind(&self) -> &'static str {
        ORIGIN
    }

    fn probe(&self, context: &ProviderContext) -> ProviderProbe {
        if context.detected.is_empty() {
            return ProviderProbe {
                origin: ORIGIN.into(),
                status: ProviderState::Reserved,
                version: None,
                reason: None,
            };
        }
        if !self.binary {
            return ProviderProbe {
                origin: ORIGIN.into(),
                status: ProviderState::Unavailable,
                version: None,
                reason: Some("toolchain executable is not installed".into()),
            };
        }
        ProviderProbe {
            origin: ORIGIN.into(),
            status: ProviderState::Ready,
            version: None,
            reason: None,
        }
    }

    fn activate(&self, context: &ProviderContext) -> ProviderAnswer {
        if context.policy == ActivationPolicy::Off || context.detected.is_empty() {
            return ProviderAnswer::Reserved {
                origin: ORIGIN.into(),
                reason: "no toolchain activation requested".into(),
            };
        }
        if !self.binary {
            return ProviderAnswer::Unavailable {
                origin: ORIGIN.into(),
                reason: "toolchain executable is not installed".into(),
            };
        }
        let mut paths = self
            .shims
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let mut env = Vec::new();
        if context.policy == ActivationPolicy::Environment
            && let Some(layer) = &self.cached
        {
            paths.extend(layer.path_entries.iter().cloned());
            env.extend(layer.env.iter().cloned());
        }
        ProviderAnswer::Ready(ActivationLayer::ready(ORIGIN, paths, env))
    }
}

/// Compose the cache-backed plan used by every launch form. This function does
/// no child-process work; a cold approved environment is scheduled for the
/// next launch and receives shims in the meantime.
pub(crate) fn activation_for_launch(
    cfg: &Config,
    worktree: &str,
    repo_root: &Path,
    loc: &GitLoc,
    bundle: &ResolvedEnv,
    devshell: Option<&Devshell>,
    db: Option<&thegn_core::db::Db>,
) -> ActivationPlan {
    let approved = db
        .map(|db| approvals_for(Some(db), repo_root))
        .unwrap_or_default();
    if loc.is_remote() {
        // Target detection, identity, probes, and approved env resolution are
        // all transport operations. Refresh them off-loop, while this launch
        // consumes only the last validated target record (or a Reserved/safe
        // base answer on a cold cache).
        prewarm_remote(cfg, worktree, repo_root, loc, db);
        let answer = remote_cached_activation(cfg, worktree, repo_root, loc, db);
        return compose_activation(bundle, devshell, &[answer], None);
    }
    // A remote/provider worktree's path is target-local (or may merely be a
    // registry placeholder on this host). Never inspect that host path to
    // derive a mise trust decision; the remote target must provide its own
    // detection/identity through the provider boundary.
    // One scan serves the trust check and the cache key, so the declaration
    // files are read and hashed once per launch.
    let scan = local_config_set(Path::new(worktree));
    let approved = scan.mise_env_valid
        && pending_for_identity(cfg, scan.identity.as_ref(), &approved).is_none();
    let detected = scan.requirements.toolchain_files;
    let identity = scan.identity;
    let desired = policy(cfg, approved);
    let record = identity.as_ref().and_then(read_cache_record);
    let stale_diagnostics = record
        .as_ref()
        .is_some_and(|record| record.reason.is_none() && missing_tools_diagnostics_stale(record));
    let cached = record.and_then(ready_layer);
    if desired == ActivationPolicy::Environment
        && approved
        && let Some(identity) = &identity
        && (cached.is_none() || stale_diagnostics)
    {
        prewarm(Path::new(worktree), identity);
    }
    let provider = MiseProvider {
        binary: executable_available(),
        shims: shims_dir(),
        cached,
    };
    let context = ProviderContext {
        worktree_identity: worktree.to_string(),
        detected,
        policy: desired,
        config_approved: approved,
    };
    let answer = provider.activate(&context);
    compose_activation(bundle, devshell, &[answer], None)
}

/// The host-visible status is presence-only and cache-only. It is suitable for
/// hydration, where probing a child process would violate the frame budget.
pub(crate) fn status(
    cfg: &Config,
    worktree: &Path,
    repo_root: &Path,
    db: Option<&thegn_core::db::Db>,
) -> ToolchainStatus {
    // Resolve the location from the caller's handle: doctor passes a read-only DB (or None when no DB exists)
    // and must never create one, which `GitLoc::for_worktree`'s creating open would do.
    let path = worktree.to_string_lossy();
    let loc = GitLoc::from_db(
        &path,
        db.and_then(|db| {
            thegn_core::store::WorkspaceStore::location_for(db, &path)
                .ok()
                .flatten()
        })
        .as_deref(),
    );
    if loc.is_remote() {
        let Some(cached) = read_remote_cache(&worktree.to_string_lossy(), &loc) else {
            return ToolchainStatus {
                provider: ORIGIN.into(),
                tier: "Reserved".into(),
                inject: cfg.toolchain.mise.inject.as_str().into(),
                state: "remote".into(),
                reason: Some("toolchain state belongs to the remote target".into()),
                trust: "not-applicable".into(),
                ..ToolchainStatus::default()
            };
        };
        let requirements = thegn_core::envplan::detect_from_probe(&cached.probe);
        let approved = db
            .map(|db| approvals_for(Some(db), repo_root))
            .unwrap_or_default();
        let pending = cached
            .identity
            .as_ref()
            .map(mise_env_request)
            .is_some_and(|request| !repo_trust::is_approved(&request, &approved));
        let state = if requirements.toolchain_files.is_empty()
            || cfg.toolchain.mise.inject == MiseInject::Off
        {
            "off"
        } else if !cached.binary {
            "missing-binary"
        } else if pending || cached.identity.is_none() {
            "pending-trust"
        } else if cached.reason.is_some() {
            "degraded"
        } else if !cached.missing_tools.is_empty() {
            "missing-tools"
        } else if cached.layer.is_some() {
            "ready"
        } else {
            "shims"
        };
        return ToolchainStatus {
            provider: ORIGIN.into(),
            tier: format!("{:?}", requirements.tier()),
            inject: cfg.toolchain.mise.inject.as_str().into(),
            state: state.into(),
            files: requirements.toolchain_files.all_files(),
            shims: cached.shims,
            reason: cached.reason,
            version: None,
            trust: if requirements.toolchain_files.is_empty() {
                "not-applicable".into()
            } else if pending || cached.identity.is_none() {
                "pending".into()
            } else {
                "approved".into()
            },
            missing_tools: cached.missing_tools,
        };
    }
    // Hydration calls this every refresh: scan (read + hash) the declaration
    // files once for both the trust check and the cache key.
    let LocalConfigSet {
        requirements,
        mise_env_valid,
        identity,
    } = local_config_set(worktree);
    let approved = db
        .map(|db| approvals_for(Some(db), repo_root))
        .unwrap_or_default();
    let pending =
        !mise_env_valid || pending_for_identity(cfg, identity.as_ref(), &approved).is_some();
    let mode = cfg.toolchain.mise.inject.as_str().to_string();
    let shims = shims_dir();
    let cached = identity.as_ref().and_then(read_cache_record);
    if !pending
        && let Some(identity) = &identity
        && cached.as_ref().is_some_and(|record| {
            record.reason.is_none() && missing_tools_diagnostics_stale(record)
        })
    {
        refresh_missing_tools_off_loop(worktree, identity);
    }
    let state = if requirements.toolchain_files.is_empty()
        || cfg.toolchain.mise.inject == MiseInject::Off
    {
        "off"
    } else if !executable_available() {
        "missing-binary"
    } else if pending {
        "pending-trust"
    } else if shims.is_none() {
        "missing-shims"
    } else if cached.as_ref().is_some_and(|cache| cache.reason.is_some()) {
        "degraded"
    } else if cached
        .as_ref()
        .is_some_and(|cache| !cache.missing_tools.is_empty())
    {
        "missing-tools"
    } else if cached.is_some() {
        "ready"
    } else {
        "shims"
    };
    ToolchainStatus {
        provider: ORIGIN.into(),
        tier: format!("{:?}", requirements.tier()),
        inject: mode,
        state: state.into(),
        files: requirements.toolchain_files.all_files(),
        shims: shims.map(|p| p.display().to_string()),
        reason: cached
            .as_ref()
            .and_then(|cache| cache.reason.clone())
            .or_else(|| {
                matches!(state, "missing-binary" | "missing-shims").then(|| {
                    if state == "missing-shims" {
                        "toolchain shims directory is not available".into()
                    } else {
                        "toolchain executable is not installed".into()
                    }
                })
            }),
        version: None,
        trust: if requirements.toolchain_files.is_empty() {
            "not-applicable".into()
        } else if pending {
            "pending".into()
        } else {
            "approved".into()
        },
        missing_tools: cached.map(|cache| cache.missing_tools).unwrap_or_default(),
    }
}

/// Add informational version/missing-tool facts for the synchronous doctor
/// command. Child output is parsed for names only and is never printed raw.
pub(crate) fn doctor_status(
    cfg: &Config,
    worktree: &Path,
    repo_root: &Path,
    db: Option<&thegn_core::db::Db>,
) -> ToolchainStatus {
    let mut status = status(cfg, worktree, repo_root, db);
    if matches!(status.state.as_str(), "off" | "remote") || !executable_available() {
        return status;
    }
    if let Ok(version) = run_info(worktree, &["--version"], Duration::from_secs(2)) {
        status.version = version
            .lines()
            .next()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string);
    }
    if let Ok(missing) = run_info(
        worktree,
        &["ls", "--missing", "--json"],
        Duration::from_secs(5),
    ) {
        status.missing_tools = parse_missing_tools(&missing);
    }
    status
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ToolchainStatus {
    pub provider: String,
    pub tier: String,
    pub inject: String,
    pub state: String,
    pub files: Vec<String>,
    pub shims: Option<String>,
    pub reason: Option<String>,
    pub version: Option<String>,
    pub trust: String,
    pub missing_tools: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_object_and_filters_shell_state() {
        let layer =
            parse_env_output(r#"{"PATH":"/a:/b","HOME":"bad","RUST_LOG":"info","_.path":"/shim"}"#)
                .unwrap();
        assert_eq!(layer.path_entries, vec!["/a", "/b", "/shim"]);
        assert_eq!(layer.env, vec![("RUST_LOG".into(), "info".into())]);
    }

    #[test]
    fn malformed_environment_is_unavailable_to_cache() {
        assert!(parse_env_output("not json").is_none());
        assert!(parse_env_output("[]").is_none());
    }

    #[test]
    fn trust_request_is_redacted_and_changes_with_approval() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("mise.toml"), "[env]\nTOKEN='secret'\n").unwrap();
        let cfg = Config::default();
        let request = pending_request(&cfg, dir.path(), dir.path(), &[]).unwrap();
        let canonical = request.canonical();
        assert!(canonical.contains("mise.env"));
        assert!(canonical.contains("mise.toml"));
        assert!(!canonical.contains("secret"));
        assert!(pending_request(&cfg, dir.path(), dir.path(), &[canonical]).is_none());
    }

    #[test]
    fn missing_tool_parser_returns_stable_names_only() {
        let tools = parse_missing_tools(
            r#"[{"name":"node","installed":false},{"tool":"python","missing":true},{"name":"ok","installed":true}]"#,
        );
        assert_eq!(tools, vec!["node", "python"]);
    }

    /// Regression: real `mise ls --missing --json` output is a map from tool
    /// name to version entries, and the entries carry no name field.
    #[test]
    fn missing_tool_parser_reads_mise_tool_keyed_output() {
        let tools = parse_missing_tools(
            r#"{
                "node": [{"version": "20.11.0", "requested_version": "20",
                          "install_path": "/data/installs/node/20.11.0",
                          "source": {"type": "mise.toml", "path": "/wt/mise.toml"},
                          "installed": false, "active": true}],
                "python": [{"version": "3.12.1", "install_path": "/p",
                            "installed": true, "active": true}]
            }"#,
        );
        assert_eq!(tools, vec!["node"]);
    }

    #[test]
    fn missing_tool_parser_preserves_names_in_wrapped_records() {
        let tools = parse_missing_tools(r#"{"tools":[{"name":"node","installed":false}]}"#);
        assert_eq!(tools, vec!["node"]);
    }

    #[cfg(unix)]
    #[test]
    #[expect(clippy::disallowed_methods, reason = "test fixture command")]
    fn remote_shim_discovery_rejects_relative_paths() {
        let target = tempfile::tempdir().unwrap();
        let relative_shims = target.path().join("mise/shims");
        let xdg = target.path().join("xdg");
        let xdg_shims = xdg.join("mise/shims");
        std::fs::create_dir_all(&relative_shims).unwrap();
        std::fs::create_dir_all(&xdg_shims).unwrap();
        let output = Command::new("sh")
            .arg("-c")
            .arg(REMOTE_SHIMS_SCRIPT)
            .current_dir(target.path())
            .env_clear()
            .env("MISE_DATA_DIR", "mise")
            .env("XDG_DATA_HOME", &xdg)
            .env("HOME", target.path().join("home"))
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            xdg_shims.to_string_lossy().into_owned()
        );
        assert_eq!(absolute_shims_path(PathBuf::from("mise/shims")), None);
        assert_eq!(
            absolute_shims_path(PathBuf::from("/data/mise/shims")),
            Some(PathBuf::from("/data/mise/shims"))
        );
    }

    #[test]
    fn existing_remote_cache_relative_shims_are_not_activated() {
        let cached_shims = Some("mise/shims".to_string());
        assert_eq!(
            cached_shims.and_then(|path| absolute_shims_path(PathBuf::from(path))),
            None
        );
    }

    #[test]
    fn pre_upgrade_cache_marks_missing_tool_diagnostics_stale() {
        let raw = r#"{"identity":{"hash":"abc","files":["mise.toml"]},"path_entries":["/shim"],"env":[],"missing_tools":[],"reason":null}"#;
        let cached = serde_json::from_str::<CachedActivation>(raw).unwrap();
        assert_eq!(cached.missing_tools_version, 0);
        assert!(missing_tools_diagnostics_stale(&cached));
    }

    /// Regression: an empty or relative data-dir variable must not produce a
    /// relative shims entry that resolves inside the pane's working directory.
    #[test]
    fn shims_candidate_ignores_empty_and_relative_data_dirs() {
        let env = |vars: &'static [(&'static str, &'static str)]| {
            move |key: &str| {
                vars.iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| std::ffi::OsString::from(v))
            }
        };
        let home_only = env(&[
            ("MISE_DATA_DIR", ""),
            ("XDG_DATA_HOME", "rel/data"),
            ("HOME", "/home/build-host-1"),
        ]);
        assert_eq!(
            shims_candidate(&home_only),
            Some(PathBuf::from("/home/build-host-1/.local/share/mise/shims"))
        );
        let xdg = env(&[("MISE_DATA_DIR", "mise"), ("XDG_DATA_HOME", "/data")]);
        assert_eq!(
            shims_candidate(&xdg),
            Some(PathBuf::from("/data/mise/shims"))
        );
        assert_eq!(shims_candidate(&env(&[("HOME", "")])), None);
    }

    #[test]
    fn cache_round_trip_is_identity_stamped() {
        let identity = ConfigSetIdentity {
            hash: "abc".into(),
            files: vec!["mise.toml".into()],
        };
        let layer = ActivationLayer::ready(ORIGIN, vec!["/shim".into()], vec![]);
        let cached = CachedActivation {
            identity: identity.clone(),
            path_entries: layer.path_entries.clone(),
            env: layer.env.clone(),
            missing_tools: Vec::new(),
            missing_tools_version: MISSING_TOOLS_DIAGNOSTICS_VERSION,
            reason: None,
        };
        let raw = serde_json::to_string(&cached).unwrap();
        let restored = serde_json::from_str::<CachedActivation>(&raw).unwrap();
        assert_eq!(restored.identity, identity);
        assert_eq!(restored.path_entries, layer.path_entries);
        assert_eq!(restored.env, layer.env);
    }

    #[test]
    fn target_detection_and_identity_use_target_worktree_bytes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("mise.toml"), "[tools]\nnode='20'\n").unwrap();
        let loc = GitLoc::Local(dir.path().to_path_buf());
        let requirements = remote_requirements(&loc).unwrap();
        assert_eq!(requirements.toolchain_files.all_files(), vec!["mise.toml"]);
        let identity =
            remote_identity(&loc, "host-placeholder", &requirements.toolchain_files, &[])
                .expect("target files should produce an identity");
        assert_eq!(identity.files, vec!["mise.toml"]);
        assert!(!identity.hash.is_empty());
    }

    #[test]
    fn mise_child_timeout_kills_a_pipe_holding_grandchild() {
        use std::time::Instant;

        if !cfg!(target_os = "linux") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("grandchild.pid");
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            "sleep 30 & echo $! > \"$1\"; sleep 30",
            "mise-child-test",
        ]);
        command.arg(&pidfile);
        let started = Instant::now();
        let result = run_target_command(command, Duration::from_millis(300), 64);
        assert!(result.unwrap_err().contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(3));
        let pid = std::fs::read_to_string(pidfile).unwrap();
        let child_stat = Path::new("/proc").join(pid.trim()).join("stat");
        let deadline = Instant::now() + Duration::from_secs(2);
        while let Ok(stat) = std::fs::read_to_string(&child_stat) {
            let state = stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.trim().chars().next());
            if state == Some('Z') {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "grandchild still running: {stat}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn mise_child_over_cap_is_an_error() {
        if !cfg!(unix) {
            return;
        }
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "head -c 4096 /dev/zero"]);
        let result = run_target_command(command, Duration::from_secs(2), 64);
        assert!(result.unwrap_err().contains("exceeded"));
    }

    #[test]
    fn mise_child_reports_status_output_and_spawn_failure() {
        if !cfg!(unix) {
            return;
        }
        let mut successful = Command::new("/bin/sh");
        successful.args(["-c", "printf ok; exit 0"]);
        assert_eq!(
            run_target_command(successful, Duration::from_secs(1), 64).unwrap(),
            (true, "ok".into())
        );

        let mut failed = Command::new("/bin/sh");
        failed.args(["-c", "exit 3"]);
        assert!(
            !run_target_command(failed, Duration::from_secs(1), 64)
                .unwrap()
                .0
        );

        let missing = run_target_command(
            Command::new("/no/such/mise-child"),
            Duration::from_secs(1),
            64,
        );
        assert!(missing.unwrap_err().contains("start"));
    }

    /// Regression: a failed `mise ls --missing` query must keep the cached
    /// names and stay retryable, but not respawn on every hydration tick.
    #[test]
    fn failed_missing_tools_refresh_keeps_cache_and_retries_after_the_delay() {
        let _state = crate::testenv::IsolatedState::new();
        let identity = ConfigSetIdentity {
            hash: "stale-diagnostics".into(),
            files: vec!["mise.toml".into()],
        };
        let layer = ActivationLayer::ready(ORIGIN, vec!["/shim".into()], vec![]);
        write_cache(&identity, Some(layer), vec!["node".into()], None).unwrap();
        let path = cache_path(&identity);
        let mut record =
            serde_json::from_str::<CachedActivation>(&std::fs::read_to_string(&path).unwrap())
                .unwrap();
        record.missing_tools_version = 0;
        std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        assert!(missing_tools_diagnostics_stale(
            &read_cache_record(&identity).unwrap()
        ));

        let now = Instant::now();
        let queries = std::cell::Cell::new(0);
        let fail = || {
            queries.set(queries.get() + 1);
            Err::<String, String>("timed out".into())
        };
        assert!(!refresh_missing_tools_with(&identity, now, fail));
        let kept = read_cache_record(&identity).unwrap();
        assert!(missing_tools_diagnostics_stale(&kept));
        assert_eq!(kept.missing_tools, vec!["node"]);
        assert!(kept.reason.is_none());

        assert!(!refresh_missing_tools_with(&identity, now, fail));
        assert_eq!(queries.get(), 1, "an immediate retry is suppressed");

        let later = now + MISSING_TOOLS_RETRY_DELAY + Duration::from_secs(1);
        assert!(refresh_missing_tools_with(&identity, later, || {
            queries.set(queries.get() + 1);
            Ok(r#"[{"name":"python","installed":false}]"#.to_string())
        }));
        assert_eq!(queries.get(), 2);
        let refreshed = read_cache_record(&identity).unwrap();
        assert!(!missing_tools_diagnostics_stale(&refreshed));
        assert_eq!(refreshed.missing_tools, vec!["python"]);
        assert_eq!(refreshed.path_entries, vec!["/shim"]);
    }

    /// Regression: hydration's status and the launch plan each read and
    /// hashed the declaration files twice (once for the trust check, once
    /// for the cache key).
    #[test]
    fn status_and_launch_scan_the_config_set_once() {
        let _state = crate::testenv::IsolatedState::with_env_unset(&[], &["MISE_ENV"]);
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("mise.toml"), "[tools]\nnode='20'\n").unwrap();
        let cfg = Config::default();
        let scans = || LOCAL_CONFIG_SCANS.with(std::cell::Cell::get);

        let before = scans();
        let status = status(&cfg, dir.path(), dir.path(), None);
        assert_eq!(scans() - before, 1);
        assert_eq!(status.trust, "pending");
        assert_eq!(status.files, vec!["mise.toml"]);

        let worktree = dir.path().to_string_lossy().into_owned();
        let before = scans();
        activation_for_launch(
            &cfg,
            &worktree,
            dir.path(),
            &GitLoc::Local(dir.path().to_path_buf()),
            &ResolvedEnv::default(),
            None,
            None,
        );
        assert_eq!(scans() - before, 1);
    }

    /// Regression: with a cache record present, status and launch each read
    /// the record and look up the shims directory exactly once.
    #[test]
    fn status_and_launch_read_the_record_and_shims_once() {
        let _state = crate::testenv::IsolatedState::with_env_unset(&[], &["MISE_ENV"]);
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("mise.toml"), "[tools]\nnode='20'\n").unwrap();
        let (_, identity) = config_set(dir.path());
        let identity = identity.unwrap();
        let layer = ActivationLayer::ready(ORIGIN, vec!["/shim".into()], vec![]);
        write_cache(&identity, Some(layer), Vec::new(), None).unwrap();
        let cfg = Config::default();
        let reads = || CACHE_RECORD_READS.with(std::cell::Cell::get);
        let shims = || SHIMS_LOOKUPS.with(std::cell::Cell::get);

        let (r0, s0) = (reads(), shims());
        status(&cfg, dir.path(), dir.path(), None);
        assert_eq!(reads() - r0, 1);
        assert_eq!(shims() - s0, 1);

        let worktree = dir.path().to_string_lossy().into_owned();
        let (r0, s0) = (reads(), shims());
        activation_for_launch(
            &cfg,
            &worktree,
            dir.path(),
            &GitLoc::Local(dir.path().to_path_buf()),
            &ResolvedEnv::default(),
            None,
            None,
        );
        assert_eq!(reads() - r0, 1);
        assert_eq!(shims() - s0, 1);
    }

    #[test]
    fn install_refuses_when_the_location_is_unreadable() {
        let state = crate::testenv::IsolatedState::new();
        std::fs::create_dir_all(state.state_home().join("thegn/thegn.db")).unwrap();
        let wt = tempfile::tempdir().unwrap();

        let result = install(&Config::default(), wt.path(), wt.path());

        assert!(
            matches!(result, Err(ref message) if message.contains("cannot read where this worktree lives"))
        );
    }
}
