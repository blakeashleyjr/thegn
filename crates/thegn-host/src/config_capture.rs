//! Frozen process-source capture for the typed configuration admission edge.
//!
//! It captures ambient inputs once, then admits candidates through
//! `thegn_core::config_admission`.  Startup/reload wiring and the live
//! generation store live in `crate::config_startup`.  Filesystem and SQLite
//! reads are blocking: startup runs them before the input/render loop and
//! reload runs them on its watcher thread, never on the loop.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use thegn_core::config::{Config, EnvSource, PathExpansionContext};
use thegn_core::config_admission::{
    self, AdmittedConfig, ConfigAdmissionError, SourceContent, SourceInput,
};
use thegn_core::host_definition_snapshot::HostDefinitionsSnapshot;

const MAX_PATH_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfigFileReadError {
    Unavailable,
    NonRegular,
    Changed,
    TooLarge,
    /// The Linux `O_PATH` reader does not vouch for this filesystem type.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    UnsupportedFilesystem,
    /// Constructed when any production reader observes a final link.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    FinalLinkUnsupported,
    /// Constructed by the unsupported-platform reader only.
    #[allow(dead_code)]
    Unsupported,
}

impl std::fmt::Display for ConfigFileReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unavailable => "configuration source could not be opened or read",
            Self::NonRegular => "configuration source is not a regular file",
            Self::Changed => "configuration source changed during capture",
            Self::TooLarge => "configuration source exceeds its byte limit",
            Self::UnsupportedFilesystem => {
                "configuration source is on a filesystem the opened-file reader does not support"
            }
            Self::FinalLinkUnsupported => {
                "configuration file is a final symlink/reparse point; select a reviewed ordinary private file (copying a managed config stops automatic tracking)"
            }
            Self::Unsupported => "configuration source capture is unsupported on this platform",
        })
    }
}

/// The platform adapter owns the opened-file/no-follow policy.  It returns
/// bytes so invalid UTF-8 remains a typed admission failure instead of being
/// collapsed into a missing source.
pub(crate) trait ConfigSourceReader {
    fn read_bounded(
        &self,
        path: &Path,
        limit: usize,
    ) -> Result<Option<Vec<u8>>, ConfigFileReadError>;
}

/// Test adapter for exercising final-link resolution and retarget detection.
/// Production startup and reload use the platform reader directly and refuse
/// every final symlink, including manager-created links.
#[cfg_attr(all(target_os = "linux", not(test)), allow(dead_code))]
pub(crate) struct FinalLinkResolvingReader<R>(pub(crate) R);

/// Retry a source read once when the adapter observed the file change under
/// it. An editor's write-rename is a routine race, and a second read of a
/// settled file is cheap; a source that keeps changing still refuses.
pub(crate) struct RetryOnChange<R>(pub(crate) R);

impl<R: ConfigSourceReader> ConfigSourceReader for RetryOnChange<R> {
    fn read_bounded(
        &self,
        path: &Path,
        limit: usize,
    ) -> Result<Option<Vec<u8>>, ConfigFileReadError> {
        match self.0.read_bounded(path, limit) {
            Err(ConfigFileReadError::Changed) => self.0.read_bounded(path, limit),
            other => other,
        }
    }
}

impl<R: ConfigSourceReader> ConfigSourceReader for FinalLinkResolvingReader<R> {
    fn read_bounded(
        &self,
        path: &Path,
        limit: usize,
    ) -> Result<Option<Vec<u8>>, ConfigFileReadError> {
        match std::fs::symlink_metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(ConfigFileReadError::Unavailable),
            Ok(metadata) if !metadata.file_type().is_symlink() => {
                return self.0.read_bounded(path, limit);
            }
            Ok(_) => {}
        }
        let target = std::fs::canonicalize(path).map_err(|_| ConfigFileReadError::Unavailable)?;
        checked_path(&target).map_err(|_| ConfigFileReadError::Unavailable)?;
        let Some(bytes) = self.0.read_bounded(&target, limit)? else {
            return Err(ConfigFileReadError::Changed);
        };
        let again = std::fs::canonicalize(path).map_err(|_| ConfigFileReadError::Changed)?;
        if again != target {
            return Err(ConfigFileReadError::Changed);
        }
        Ok(Some(bytes))
    }
}

pub(crate) struct CapturedCliInputs<'a> {
    pub(crate) config: Option<&'a Path>,
    /// Raw CLI selector.  It is resolved with CLI-over-environment precedence
    /// and must not be reread by the capture worker.
    pub(crate) profile: Option<&'a str>,
    /// When the single-threaded startup adapter has already called
    /// `profile::reroot`, pass its frozen result here.  This prevents capture
    /// from deriving a second `profiles/<name>` root from the already-rerooted
    /// `THEGN_DIR`.  `None` is valid only for the pre-reroot/pure-capture
    /// contract; it derives the same profile paths without mutating the
    /// process environment.
    pub(crate) profile_paths: Option<&'a thegn_core::profile::ProfilePaths>,
    pub(crate) overrides: &'a [String],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CaptureInputError {
    CwdUnavailable,
    InvalidPath,
    Bounds,
    InvalidUtf8,
    ProfileBindingMismatch,
    ProfileSelector(thegn_core::profile::ProfileSelectorError),
    UncapturedEnvironmentKey,
}

#[derive(Debug)]
pub(crate) enum CaptureFailure {
    Input(CaptureInputError),
    SourceAt(ConfigFileReadError, PathBuf),
    /// The typed refusal plus, when it can be named, the refused source and
    /// key path (bounded, redacted, never a value).
    Admission(ConfigAdmissionError, Option<String>),
    /// The standalone strict WAL capture route (`load_with`), exercised by
    /// tests; production composes hosts from the migrated store (`Hosts`).
    #[cfg_attr(not(test), allow(dead_code))]
    State(crate::state_host_capture::StateHostReadError),
    /// `worktrees_dir` is the other installed instance's worktree store.
    WorktreeStore(String),
}

/// Why the strict host-definition layer could not be captured from the
/// (migrated) state store. Never replaced by an empty host map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HostStoreFailure {
    /// The admitted `[database]` migration policy could not be installed.
    MigrationPolicy(String),
    /// The state DB was advanced by a newer build.
    NewerSchema { observed: i64, supported: i64 },
    /// A read-only sandbox cannot recover a WAL whose shared-memory index is
    /// absent; host definitions are therefore unavailable for this process.
    ReadOnlyWalWithoutIndex,
    /// A read-only SQLite operation failed while admitting host definitions.
    ReadOnlyStateUnavailable,
    /// The state DB could not be opened or migrated.
    Open(String),
    /// The strict host-table read refused the stored definitions.
    Definitions(thegn_core::host_definition_snapshot::HostDefinitionReadError),
}

impl std::fmt::Display for HostStoreFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MigrationPolicy(detail) => {
                write!(f, "database migration policy refused: {detail}")
            }
            Self::NewerSchema {
                observed,
                supported,
            } => write!(
                f,
                "state database schema v{observed} is newer than this build (v{supported}); run the newer build"
            ),
            Self::ReadOnlyWalWithoutIndex => f.write_str(
                "sandbox restriction: state database has an uncheckpointed WAL without its index; retry through the allowed host or daemon path",
            ),
            Self::ReadOnlyStateUnavailable => f.write_str(
                "read-only state database access failed; check host state access and retry through the configured host or daemon path",
            ),
            Self::Open(detail) => write!(f, "state database could not be opened: {detail}"),
            Self::Definitions(_) => f.write_str("stored host definitions could not be admitted"),
        }
    }
}

/// Bound an operator-facing detail from a DB/policy error before it is kept.
pub(crate) fn bounded_detail(text: &str) -> String {
    const LIMIT: usize = 240;
    let redacted = thegn_core::log_redact::redact_text_line(text);
    if redacted.len() <= LIMIT {
        return redacted;
    }
    let mut end = LIMIT;
    while !redacted.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &redacted[..end])
}

impl std::fmt::Display for CaptureFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Keep parser fragments, environment values and host definitions out
        // of the rendered failure; source paths are included for file errors
        // so an operator can locate the file to repair.
        f.write_str(match self {
            Self::Input(error) => {
                // Typed, value-free category names only.
                return write!(f, "configuration input capture failed: {error:?}");
            }
            Self::SourceAt(error, path) => {
                return write!(f, "configuration source {}: {error}", escaped_path(path));
            }
            Self::Admission(error, Some(detail)) => {
                // The detail validates each source standalone, so on a
                // cross-layer failure it names the layer that looks wrong on
                // its own: a hint, not necessarily the resolved cause.
                return write!(
                    f,
                    "configuration admission failed: {error} (first likely cause: {detail})"
                );
            }
            Self::Admission(error, None) => {
                return write!(f, "configuration admission failed: {error}");
            }
            Self::State(_) => "configuration host-state capture failed",
            Self::WorktreeStore(reason) => return write!(f, "configuration refused: {reason}"),
        })
    }
}

impl std::error::Error for CaptureFailure {}

#[derive(Clone)]
struct CapturedSource {
    path: PathBuf,
    explicit: bool,
    /// Opaque path/selection digest consumed by core identity hashing.
    identity: String,
}

impl std::fmt::Debug for CapturedSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CapturedSource")
            .field("path", &"<redacted>")
            .field("explicit", &self.explicit)
            .field("identity", &"<redacted>")
            .finish()
    }
}

pub(crate) struct ConfigCaptureSeed {
    defaults: Config,
    home: PathBuf,
    state_home: PathBuf,
    paths: PathExpansionContext,
    #[cfg_attr(not(test), allow(dead_code))]
    app_root: PathBuf,
    profile_name: String,
    base: CapturedSource,
    profile: Option<CapturedSource>,
    /// `(shared config, instance overlay)` of a second instance (dev) with no
    /// explicit `--config`; `None` for the stable instance.
    instance_overlay: Option<(PathBuf, PathBuf)>,
    #[cfg_attr(not(test), allow(dead_code))]
    state_db: PathBuf,
    env: FrozenEnv,
    overrides: Vec<String>,
}

impl std::fmt::Debug for ConfigCaptureSeed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfigCaptureSeed")
            .field("app_root", &"<redacted>")
            .field("profile_name", &self.profile_name)
            .field("base", &self.base)
            .field("profile", &self.profile)
            .field("state_db", &"<redacted>")
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub(crate) struct CapturedConfig {
    admitted: AdmittedConfig,
    #[cfg_attr(not(test), allow(dead_code))]
    profile_name: String,
    hosts_unavailable: Option<HostStoreFailure>,
}

// Accessors below are used by the capture tests; production consumes the
// published `AdmittedConfig` via `into_admitted`.
#[cfg_attr(not(test), allow(dead_code))]
impl CapturedConfig {
    pub(crate) fn config(&self) -> &Config {
        self.admitted.config()
    }

    pub(crate) fn profile_name(&self) -> &str {
        &self.profile_name
    }

    pub(crate) fn health(&self) -> thegn_core::config_admission::AdmissionHealth {
        self.admitted.health()
    }

    pub(crate) fn into_admitted(self) -> AdmittedConfig {
        self.admitted
    }

    /// Split into the admitted generation and why its host layer is
    /// unavailable, if it is.
    pub(crate) fn into_parts(self) -> (AdmittedConfig, Option<HostStoreFailure>) {
        (self.admitted, self.hosts_unavailable)
    }
}

struct RawCachingEnv<F> {
    read: F,
    values: RefCell<BTreeMap<String, Option<String>>>,
    bytes: Cell<usize>,
    /// Variables that are set; absent names do not use the entry budget.
    present: Cell<usize>,
    error: Cell<Option<CaptureInputError>>,
}

impl<F: Fn(&str) -> Option<OsString>> RawCachingEnv<F> {
    fn new(read: F) -> Self {
        Self {
            read,
            values: RefCell::new(BTreeMap::new()),
            bytes: Cell::new(0),
            present: Cell::new(0),
            error: Cell::new(None),
        }
    }

    fn raw(&self, key: &str) -> Option<String> {
        if let Some(value) = self.values.borrow().get(key) {
            return value.clone();
        }
        if self.error.get().is_some() {
            return None;
        }
        if key.len() > thegn_core::config_budget::MAX_CONTEXT_BYTES
            || self.present.get() >= thegn_core::config_budget::MAX_ENV_ENTRIES
        {
            self.error.set(Some(CaptureInputError::Bounds));
            return None;
        }
        let raw = (self.read)(key);
        let value = match raw {
            None => None,
            Some(raw) => {
                let size = raw.as_encoded_bytes().len();
                let total = self
                    .bytes
                    .get()
                    .checked_add(key.len())
                    .and_then(|n| n.checked_add(size));
                if size > thegn_core::config_budget::MAX_ENV_VALUE_BYTES
                    || total.is_none_or(|n| n > thegn_core::config_budget::MAX_ENV_BYTES)
                {
                    self.error.set(Some(CaptureInputError::Bounds));
                    return None;
                }
                self.bytes
                    .set(total.expect("checked environment aggregate"));
                self.present.set(self.present.get() + 1);
                match raw.into_string() {
                    Ok(value) => Some(value),
                    Err(_) => {
                        self.error.set(Some(CaptureInputError::InvalidUtf8));
                        None
                    }
                }
            }
        };
        self.values
            .borrow_mut()
            .insert(key.to_owned(), value.clone());
        value
    }
}

impl<F: Fn(&str) -> Option<OsString>> EnvSource for RawCachingEnv<F> {
    fn get(&self, key: &str) -> Option<String> {
        self.raw(key).filter(|value| !value.trim().is_empty())
    }
}

struct FrozenEnv {
    values: BTreeMap<String, Option<String>>,
    missing: Cell<bool>,
}

impl EnvSource for FrozenEnv {
    fn get(&self, key: &str) -> Option<String> {
        match self.values.get(key) {
            // Same contract as `ProcessEnv`: an empty or whitespace-only
            // variable (`THEGN_X=`) is unset, never a supplied value.
            Some(value) => value.clone().filter(|value| !value.trim().is_empty()),
            None => {
                self.missing.set(true);
                None
            }
        }
    }
}

/// The directory relative supplied paths are settled against.
///
/// `current_dir` fails routinely — a shell still sitting in a worktree that
/// was removed — and the cwd is only needed for a RELATIVE supplied path, so
/// an absent cwd falls back to the (absolute) profile root and refuses only
/// when a relative `--config` genuinely needs it.
pub(crate) fn settle_cwd(
    current: Option<PathBuf>,
    config: Option<&Path>,
    app_root: &Path,
) -> Result<PathBuf, CaptureInputError> {
    match current {
        Some(cwd) => Ok(cwd),
        None if config.is_some_and(Path::is_relative) => Err(CaptureInputError::CwdUnavailable),
        None if app_root.is_absolute() => Ok(app_root.to_path_buf()),
        None => Err(CaptureInputError::CwdUnavailable),
    }
}

fn checked_path(path: &Path) -> Result<(), CaptureInputError> {
    if path.as_os_str().as_encoded_bytes().len() > MAX_PATH_BYTES
        || path
            .to_str()
            .is_some_and(|value| value.chars().any(char::is_control))
    {
        Err(CaptureInputError::InvalidPath)
    } else {
        Ok(())
    }
}

fn escaped_path(path: &Path) -> String {
    path.display()
        .to_string()
        .chars()
        .flat_map(char::escape_default)
        .collect()
}

fn settle(cwd: &Path, path: &Path) -> Result<PathBuf, CaptureInputError> {
    checked_path(path)?;
    let settled = if path.is_absolute() {
        path.to_owned()
    } else {
        cwd.join(path)
    };
    checked_path(&settled)?;
    Ok(settled)
}

fn opaque_identity(role: &str, path: &Path, explicit: bool, profile: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"thegn/config-capture/source/v1\0");
    hasher.update(role.as_bytes());
    hasher.update([0]);
    hasher.update([u8::from(explicit)]);
    hasher.update([0]);
    hasher.update(profile.as_bytes());
    hasher.update([0]);
    hasher.update(path.as_os_str().as_encoded_bytes());
    let digest = hasher.finalize();
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(64);
    for byte in digest {
        text.push(char::from(HEX[usize::from(byte >> 4)]));
        text.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    text
}

impl ConfigCaptureSeed {
    pub(crate) fn capture_process(cli: CapturedCliInputs<'_>) -> Result<Self, CaptureFailure> {
        if let Some(path) = cli.config {
            checked_path(path).map_err(CaptureFailure::Input)?;
        }
        // `reroot` is deliberately not called here.  A future single-threaded
        // adapter calls it before this function and its immutable result is
        // used to prevent a second reroot; tests may use the pure fallback in
        // `capture_with` before reroot.
        let active = thegn_core::profile::active();
        let cwd = settle_cwd(std::env::current_dir().ok(), cli.config, &active.root)
            .map_err(CaptureFailure::Input)?;
        let cli = CapturedCliInputs {
            config: cli.config,
            profile: cli.profile,
            profile_paths: Some(&active),
            overrides: cli.overrides,
        };
        Self::capture_with(
            cli,
            cwd,
            |key| thegn_core::secret_env::var_os(key),
            Config::default,
        )
        .map_err(CaptureFailure::Input)
    }

    pub(crate) fn capture_with(
        cli: CapturedCliInputs<'_>,
        cwd: PathBuf,
        read: impl Fn(&str) -> Option<OsString>,
        defaults: impl FnOnce() -> Config,
    ) -> Result<Self, CaptureInputError> {
        if let Some(path) = cli.config {
            checked_path(path)?;
        }
        if cli
            .profile
            .is_some_and(|value| value.len() > thegn_core::config_budget::MAX_CONTEXT_BYTES)
            || cli.profile_paths.is_some_and(|paths| {
                paths.name.len() > thegn_core::config_budget::MAX_CONTEXT_BYTES
            })
        {
            return Err(CaptureInputError::Bounds);
        }
        if !cwd.is_absolute() {
            return Err(CaptureInputError::InvalidPath);
        }
        checked_path(&cwd)?;
        if cli.overrides.len() > thegn_core::config_budget::MAX_CLI_ENTRIES
            || cli
                .overrides
                .iter()
                .any(|value| value.len() > thegn_core::config_budget::MAX_CLI_ENTRY_BYTES)
            || cli
                .overrides
                .iter()
                .try_fold(0usize, |total, value| total.checked_add(value.len()))
                .is_none_or(|total| total > thegn_core::config_budget::MAX_CLI_BYTES)
        {
            return Err(CaptureInputError::Bounds);
        }

        let env = RawCachingEnv::new(read);
        let keys = crate::platform::config_file_capture::native_path_keys();
        let home = settle(
            &cwd,
            Path::new(
                &env.raw(keys.home)
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or_else(|| keys.home_fallback.into()),
            ),
        )?;
        let config_home = settle(
            &cwd,
            &env.raw(keys.config)
                .filter(|value| !value.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(keys.config_fallback)),
        )?;
        let state_home = settle(
            &cwd,
            &env.raw(keys.state)
                .filter(|value| !value.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(keys.state_fallback)),
        )?;
        let app_root = settle(
            &cwd,
            &env.raw("THEGN_DIR")
                .filter(|value| !value.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".thegn")),
        )?;

        // Read before the error check below so a bounds failure surfaces.
        let config_dir_override = env.raw(thegn_core::util::THEGN_CONFIG_DIR_ENV);

        // Populate the exact mapper-requested set once.  The admission call
        // later receives FrozenEnv and can therefore never consult ambient
        // process state a second time.
        let env_profile = env.raw("THEGN_PROFILE");
        let channel = env.raw("THEGN_CHANNEL");
        drop(thegn_core::config::env_overlay(&env));
        // Without this probe the frozen environment has no generic names and
        // admission never sees them.
        drop(thegn_core::env_contract::generic_env_pairs(&env));
        if let Some(error) = env.error.get() {
            return Err(error);
        }
        let base_app_root = app_root.clone();
        // Validate the selected process profile even when a caller supplies a
        // pre-rerooted path. This preserves CLI-over-environment precedence
        // and prevents an invalid raw selector from being hidden by a frozen
        // path identity.
        let selector = thegn_core::profile::resolve_selector(cli.profile, env_profile.as_deref())
            .map_err(CaptureInputError::ProfileSelector)?;
        let resolved_profile = if let Some(paths) = cli.profile_paths {
            // Reject the complete retained root before cloning it into the
            // seed.  This is also the no-double-reroot path.
            checked_path(&paths.root)?;
            paths.clone()
        } else {
            let paths = thegn_core::profile::resolve_for_capture(
                &base_app_root,
                cli.profile,
                env_profile.as_deref(),
            )
            .map_err(CaptureInputError::ProfileSelector)?;
            checked_path(&paths.root)?;
            paths
        };
        let requested_name = selector.name;
        let requested_capped = thegn_core::profile::cap_name(
            &requested_name,
            thegn_core::profile::MAX_NEW_PROFILE_NAME,
        );
        let requested_legacy_capped = thegn_core::profile::legacy_cap_name(
            &requested_name,
            thegn_core::profile::MAX_NEW_PROFILE_NAME,
        );
        // A startup that rerooted into a legacy `head--hash` directory rewrites
        // THEGN_PROFILE with that marker. Normalizing the marker for selector
        // binding collapses `--`, so recognize the legacy identity only when
        // the raw startup marker names the resolved profile itself and its
        // normalized form is the selected short name.
        let resolved_legacy_marker = env_profile.as_deref().is_some_and(|marker| {
            marker == resolved_profile.name.as_str()
                && marker.len() == thegn_core::profile::MAX_NEW_PROFILE_NAME
                && marker.contains("--")
                && thegn_core::util::slugify(marker) == requested_name
        });
        if resolved_profile
            .root
            .as_os_str()
            .as_encoded_bytes()
            .is_empty()
            || !resolved_profile.root.is_absolute()
            || (requested_name == "default" && resolved_profile.name != "default")
            || (requested_name != "default"
                && resolved_profile.name != requested_name
                && resolved_profile.name != requested_capped
                && requested_legacy_capped.as_deref() != Some(resolved_profile.name.as_str())
                && !resolved_legacy_marker)
        {
            return Err(CaptureInputError::ProfileBindingMismatch);
        }
        let profile_name = resolved_profile.name.clone();
        // thegn's own config dir: an absolute `THEGN_CONFIG_DIR` wins, a
        // relative or empty one is ignored (the rule of
        // `thegn_core::util::thegn_config_dir`).
        let thegn_config_dir = config_dir_override
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .unwrap_or_else(|| config_home.join("thegn"));
        let base_path = settle(
            &cwd,
            &cli.config
                .map(Path::to_owned)
                .unwrap_or_else(|| thegn_config_dir.join("config.toml")),
        )?;
        let base = CapturedSource {
            identity: opaque_identity("base", &base_path, cli.config.is_some(), &profile_name),
            path: base_path,
            explicit: cli.config.is_some(),
        };
        let shared_dir = config_home.join("thegn");
        let instance_overlay = if cli.config.is_none() && thegn_config_dir != shared_dir {
            let shared = settle(&cwd, &shared_dir.join("config.toml"))?;
            let overlay = settle(&cwd, &thegn_config_dir.join("overlay.toml"))?;
            Some((shared, overlay))
        } else {
            None
        };
        let profile = if profile_name != "default" {
            let path = thegn_config_dir
                .join("profiles")
                .join(&profile_name)
                .join("config.toml");
            checked_path(&path)?;
            // Nothing creates a profile overlay, so a genuinely absent file is
            // an empty layer (as on the legacy loader). An existing overlay
            // that cannot be read, decoded, parsed or validated stays fatal.
            // The selection itself is still bound into the base identity.
            Some(CapturedSource {
                identity: opaque_identity("profile", &path, false, &profile_name),
                path,
                explicit: false,
            })
        } else {
            None
        };
        let selected_state_home = if profile_name == "default" {
            state_home.clone()
        } else {
            resolved_profile.root.join("state")
        };
        checked_path(&selected_state_home)?;
        let state_db = settle(&cwd, &selected_state_home.join("thegn/thegn.db"))?;

        // Config::default consults ambient roots.  Replace every root it owns
        // with the already-captured values before any caller can mutate them.
        let mut defaults = defaults();
        let worktrees_root = resolved_profile.root.join("worktrees");
        checked_path(&worktrees_root)?;
        defaults.worktrees_dir = worktrees_root
            .to_str()
            .ok_or(CaptureInputError::InvalidUtf8)?
            .to_owned();
        defaults.workspaces_dir = home
            .join("code")
            .to_str()
            .ok_or(CaptureInputError::InvalidUtf8)?
            .to_owned();
        thegn_core::instance::apply_resolved_channel_defaults(
            &mut defaults,
            &home,
            &selected_state_home,
            channel.as_deref(),
        );

        let mut frozen_values = env.values.into_inner();
        if cli.profile.is_some() || env_profile.is_some() || profile_name != "default" {
            // The selector is a captured process input, not an ambient
            // mutation.  Pin it in the frozen mapper view so CLI-over-env
            // selection cannot be undone by config admission's env overlay.
            frozen_values.insert("THEGN_PROFILE".to_owned(), Some(profile_name.clone()));
        }

        Ok(Self {
            defaults,
            state_home: selected_state_home,
            home: home.clone(),
            paths: PathExpansionContext::from_home(home.clone()),
            app_root: resolved_profile.root,
            profile_name,
            base,
            profile,
            instance_overlay,
            state_db,
            env: FrozenEnv {
                values: frozen_values,
                missing: Cell::new(false),
            },
            overrides: cli.overrides.to_vec(),
        })
    }

    /// The selected profile is part of the frozen capture contract.  The
    /// profile file is read once when selected; `Some(None)` means that the
    /// selected file is absent and must become `SourceInput::Absent`, while
    /// `Some(Some(Vec::new()))` is a present empty overlay.
    fn source_input<'a>(source: &'a CapturedSource, content: Option<&'a [u8]>) -> SourceInput<'a> {
        match content {
            Some(content) => SourceInput {
                identity: &source.identity,
                explicit: source.explicit,
                content: SourceContent::Bytes(content),
            },
            None => SourceInput::absent(&source.identity, source.explicit),
        }
    }

    /// Blocking. The state adapter decides whether an absent DB is genuine
    /// absence; all other DB failures remain fatal. Used by the standalone
    /// capture tests; production startup composes hosts through
    /// [`Self::admit_staged`] with the migrated state store instead.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn load_once(&self) -> Result<CapturedConfig, CaptureFailure> {
        self.load_with(&crate::platform::config_file_capture::Reader, || {
            crate::state_host_capture::capture(&self.state_db)
        })
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn load_with(
        &self,
        reader: &dyn ConfigSourceReader,
        capture_state: impl FnOnce() -> Result<
            crate::state_host_capture::StateHostCapture,
            crate::state_host_capture::StateHostReadError,
        >,
    ) -> Result<CapturedConfig, CaptureFailure> {
        self.admit_staged(reader, |_| {
            Ok(HostLayer::Admitted(
                match capture_state().map_err(CaptureFailure::State)? {
                    crate::state_host_capture::StateHostCapture::Absent => {
                        HostDefinitionsSnapshot::empty(thegn_core::db::SCHEMA_VERSION)
                    }
                    crate::state_host_capture::StateHostCapture::Present(snapshot) => snapshot,
                },
            ))
        })
    }

    /// Refuse a config whose worktrees would land in the other installed
    /// instance's store. Only the dev instance reads stable's config file, and
    /// an unreadable one falls back to stable's default store: the owner
    /// markers still protect the worktrees themselves.
    fn refuse_shared_worktree_store(
        &self,
        reader: &dyn ConfigSourceReader,
        cfg: &Config,
    ) -> Result<(), CaptureFailure> {
        let stable = thegn_core::instance::is_dev_state(&self.home, &self.state_home)
            .then(|| thegn_core::instance::layout_path("stable_config"))
            .flatten()
            .map(|dir| self.home.join(dir).join("config.toml"))
            .and_then(|path| {
                reader
                    .read_bounded(&path, thegn_core::config_budget::MAX_SOURCE_BYTES)
                    .ok()?
            })
            .and_then(|bytes| String::from_utf8(bytes).ok());
        thegn_core::instance::refuse_shared_store(
            &self.home,
            &self.state_home,
            &cfg.worktrees_dir,
            stable.as_deref(),
        )
        .map_err(CaptureFailure::WorktreeStore)
    }

    /// The merged shared-config-plus-overlay bytes when this is a second
    /// instance whose `overlay.toml` exists; `None` otherwise. An overlay that
    /// cannot be read or parsed refuses admission (as a bad profile does).
    fn merged_instance_base(
        &self,
        reader: &dyn ConfigSourceReader,
    ) -> Result<Option<Vec<u8>>, CaptureFailure> {
        let Some((shared, overlay)) = &self.instance_overlay else {
            return Ok(None);
        };
        let limit = thegn_core::config_budget::MAX_SOURCE_BYTES;
        let Some(overlay_bytes) = reader
            .read_bounded(overlay, limit)
            .map_err(|error| CaptureFailure::SourceAt(error, overlay.clone()))?
        else {
            return Ok(None);
        };
        let shared_bytes = reader
            .read_bounded(shared, limit)
            .map_err(|error| CaptureFailure::SourceAt(error, shared.clone()))?;
        Config::merge_instance_overlay(shared_bytes.as_deref(), &overlay_bytes)
            .map(Some)
            .map_err(|_| {
                CaptureFailure::Admission(
                    ConfigAdmissionError::ParseInvalid,
                    Some(format!(
                        "{}: instance overlay is not valid TOML",
                        escaped_path(overlay)
                    )),
                )
            })
    }

    /// Two-stage admission over ONE read of each config source:
    ///
    /// 1. every non-DB layer (base, selected profile, frozen env, CLI) is
    ///    admitted once (`admit_layers`), so an invalid trusted layer is
    ///    refused — with a named source/key detail — before the state DB is
    ///    opened, migrated, or read;
    /// 2. `capture_hosts` receives that admitted pre-DB candidate (e.g. to
    ///    install its `[database]` migration policy before the first open,
    ///    which lets a legitimate older schema reach its upgrade) and returns
    ///    either one strict host snapshot or a typed reason the host layer is
    ///    unavailable. The layers are then composed with the hosts — not
    ///    re-admitted. An unavailable host layer yields a host-less
    ///    generation marked `HostsUnavailable`: usable for display,
    ///    diagnostics and recovery, refused by the store for new authority.
    ///
    /// Nothing here installs process-global state; the caller does that only
    /// on success.
    pub(crate) fn admit_staged(
        &self,
        reader: &dyn ConfigSourceReader,
        capture_hosts: impl FnOnce(&Config) -> Result<HostLayer, CaptureFailure>,
    ) -> Result<CapturedConfig, CaptureFailure> {
        let config_load_t0 = std::time::Instant::now();
        self.env.missing.set(false);
        // A second instance with an `overlay.toml` reads the shared config as
        // its base with the overlay merged over it (overlay keys win). Without
        // an overlay file it keeps reading its own full `config.toml`.
        let merged_base = self.merged_instance_base(reader)?;
        let base_label = match (&merged_base, &self.instance_overlay) {
            (Some(_), Some((shared, _))) => shared,
            _ => &self.base.path,
        };
        let base = match merged_base {
            Some(merged) => Some(merged),
            None => reader
                .read_bounded(&self.base.path, thegn_core::config_budget::MAX_SOURCE_BYTES)
                .map_err(|error| CaptureFailure::SourceAt(error, self.base.path.clone()))?,
        };
        let profile = match &self.profile {
            Some(source) => Some(
                reader
                    .read_bounded(&source.path, thegn_core::config_budget::MAX_SOURCE_BYTES)
                    .map_err(|error| CaptureFailure::SourceAt(error, source.path.clone()))?,
            ),
            None => None,
        };
        // An absent implicit base must stay Absent, not become an empty byte
        // source: the core admission health distinguishes first-run defaults.
        let base_input = match base.as_deref() {
            Some(bytes) => SourceInput {
                identity: &self.base.identity,
                explicit: self.base.explicit,
                content: SourceContent::Bytes(bytes),
            },
            None => SourceInput::absent(&self.base.identity, self.base.explicit),
        };
        let profile_content = profile.as_ref().map(|content| content.as_deref());
        let profile_input = match (&self.profile, profile_content) {
            (Some(source), Some(content)) => Some(Self::source_input(source, content)),
            (Some(source), None) => Some(Self::source_input(source, None)),
            (None, None) => None,
            (None, Some(_)) => unreachable!("profile content without a selected profile"),
        };
        let layer_inputs = || config_admission::LayerInputs {
            defaults: self.defaults.clone(),
            base: base_input,
            profile: profile_input,
            env: &self.env,
            overrides: &self.overrides,
            paths: &self.paths,
        };
        let mut layers = config_admission::admit_layers(layer_inputs()).map_err(|error| {
            // Failure path only: replace the logical layer label with the
            // captured path, so the located diagnostic points at the file the
            // operator must edit. Paths are captured before admission and are
            // not used as source identities or logged on a successful load.
            let detail = config_admission::rejection_detail(&layer_inputs()).map(|detail| {
                if let Some(rest) = detail.strip_prefix("config file:") {
                    format!("{}:{rest}", escaped_path(base_label))
                } else if let (Some(profile), Some(rest)) = (
                    self.profile.as_ref(),
                    detail.strip_prefix("profile overlay:"),
                ) {
                    format!("{}:{rest}", escaped_path(&profile.path))
                } else {
                    detail
                }
            });
            CaptureFailure::Admission(error, detail)
        })?;
        if self.env.missing.get() {
            return Err(CaptureFailure::Input(
                CaptureInputError::UncapturedEnvironmentKey,
            ));
        }
        self.refuse_shared_worktree_store(reader, layers.config())?;
        // Canonicalize configured workspace bindings on this capture worker,
        // after pure core admission and before the generation is published.
        layers.capture_workspace_repo_identities();
        crate::perf_timing::early_startup_phase("config_load_validation", config_load_t0.elapsed());
        let (admitted, hosts_unavailable) = match capture_hosts(layers.config())? {
            HostLayer::Admitted(hosts) => (
                layers
                    .with_hosts(&hosts)
                    .map_err(|error| CaptureFailure::Admission(error, None))?,
                None,
            ),
            HostLayer::Unavailable(reason) => {
                let empty = HostDefinitionsSnapshot::empty(thegn_core::db::SCHEMA_VERSION);
                (
                    layers
                        .with_hosts(&empty)
                        .map_err(|error| CaptureFailure::Admission(error, None))?
                        .mark_hosts_unavailable(),
                    Some(reason),
                )
            }
        };
        Ok(CapturedConfig {
            admitted,
            profile_name: self.profile_name.clone(),
            hosts_unavailable,
        })
    }
}

/// The outcome of capturing the host-definition layer.
pub(crate) enum HostLayer {
    Admitted(HostDefinitionsSnapshot),
    /// The host layer could not be captured; the reason is surfaced and the
    /// generation is published host-less and non-authoritative.
    Unavailable(HostStoreFailure),
}

#[cfg(test)]
#[path = "config_capture_tests.rs"]
mod tests;
