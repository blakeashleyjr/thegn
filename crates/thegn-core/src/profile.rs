//! **Profiles** — the heavyweight, firewall-level work/personal isolation
//! (roadmap group H). A profile is a whole-process boundary: its own state/DB,
//! logs, config overlay, credentials, and (later) sandbox/network policy.
//!
//! The codebase is already env-driven — `util::xdg_state_home`,
//! `util::thegn_dir`, `db::db_path`, `sandbox::resolve`'s `env_passthrough`,
//! and `gh::resolve_token` all read `std::env` on every call. So the firewall is
//! enforced by **rerooting the process environment once, as the first statements
//! in `main`** (before the tokio runtime or any PTY thread) — then every path,
//! sandbox env, and token resolution becomes profile-scoped for free.
//!
//! ## Default stays in place (no whole-user migration)
//!
//! The `default` profile (no `--profile` / `THEGN_PROFILE`, or the literal
//! `"default"`) keeps **today's exact paths** — no reroot, no data migration.
//! Only a *named* profile reroots, into a fresh `<thegn_dir>/profiles/<name>/`
//! tree (its own worktrees dir + `state/` DB/logs). Existing worktrees are never
//! moved (their absolute paths are baked into git gitdir pointers + the DB); a
//! named profile simply starts with its own empty world. This is a deliberate
//! simplification of the design's "migrate default → profiles/default": it
//! delivers the same isolation while eliminating the risky one-time migration of
//! every existing user's live data.

use crate::{fsperm, util};
use std::path::PathBuf;
use std::sync::OnceLock;

/// The resolved active-profile roots, installed once at startup.
#[derive(Debug, Clone)]
pub struct ProfilePaths {
    /// Profile name (`"default"` for the legacy/in-place profile).
    pub name: String,
    /// The profile's `THEGN_DIR` root (legacy `thegn_dir()` for default).
    pub root: PathBuf,
}

/// The bounded, normalized process-profile selector used before profile
/// resolution or reroot side effects.  This is deliberately separate from
/// `Config::profile`, which selects a
/// keybinding profile rather than the process storage root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileSelector {
    /// The safe on-disk selector (`default` for an omitted/default input).
    pub name: String,
}

/// A process-profile selector was not safe to admit.  The variants carry no
/// raw input so callers can expose the typed reason without echoing a secret
/// or an unbounded command-line value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileSelectorError {
    /// The raw selector exceeded the bounded context budget.
    TooLarge,
    /// A nonempty selector contained no ASCII letters or digits after
    /// normalization (for example, `!!!`).
    EmptyNormalized,
}

impl std::fmt::Display for ProfileSelectorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge => f.write_str("profile selector exceeds its bounded length"),
            Self::EmptyNormalized => f.write_str(
                "profile selector contains no letters or numbers; choose a safe profile name or omit it for the default profile",
            ),
        }
    }
}

impl std::error::Error for ProfileSelectorError {}

/// A named profile could not be prepared safely, or its selector was invalid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RerootError {
    /// The requested process-profile selector was not safe to admit.
    Selector(ProfileSelectorError),
    /// A required profile directory could not be created.
    Root { path: PathBuf, error: String },
    /// A profile SSH key is not safe to use.
    Key { path: PathBuf, error: String },
}

impl std::fmt::Display for RerootError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Selector(error) => write!(f, "{error}"),
            Self::Root { path, error } => write!(
                f,
                "could not create profile directory {}: {error}; refusing to start the profile without its isolated roots",
                path.display()
            ),
            Self::Key { path, error } => write!(
                f,
                "profile SSH key {} is not usable: {error}; make it an owner-only regular file (chmod 600) or remove it — refusing to start the profile so git does not run with an unprotected key",
                path.display()
            ),
        }
    }
}

impl std::error::Error for RerootError {}

impl From<ProfileSelectorError> for RerootError {
    fn from(error: ProfileSelectorError) -> Self {
        Self::Selector(error)
    }
}

/// Maximum raw process-profile selector size checked before slugification.
pub const MAX_SELECTOR_BYTES: usize = crate::config_budget::MAX_CONTEXT_BYTES;

impl ProfilePaths {
    /// Whether this is the in-place default profile (no reroot performed).
    pub fn is_default(&self) -> bool {
        self.name == "default"
    }
}

static ACTIVE: OnceLock<ProfilePaths> = OnceLock::new();
static DEFAULT_STATE_HOME: OnceLock<PathBuf> = OnceLock::new();
static CREDENTIAL_SHARES: OnceLock<Vec<String>> = OnceLock::new();

/// Process-environment policy for sandbox/provider passthroughs. The legacy
/// default profile keeps its historical passthrough behavior; named profiles
/// admit only infrastructure names and explicitly shared variables.
#[derive(Debug, Clone)]
pub struct CredentialFirewall {
    named: bool,
    shares: Vec<String>,
}

impl CredentialFirewall {
    /// Build the legacy, unrestricted policy. Used by the default profile.
    #[cfg(test)]
    pub fn inactive() -> Self {
        Self {
            named: false,
            shares: Vec::new(),
        }
    }

    /// Build a named-profile policy with its explicit per-profile shares.
    #[cfg(test)]
    pub fn named(shares: Vec<String>) -> Self {
        Self {
            named: true,
            shares,
        }
    }

    /// Whether this policy applies the named-profile deny-by-default rule.
    pub fn is_named(&self) -> bool {
        self.named
    }

    /// Whether a variable name may be passed to a sandbox/provider.
    pub fn admits(&self, var: &str) -> bool {
        !self.named
            || util::HOST_ENV_ALLOW_EXACT.contains(&var)
            || var.starts_with("LC_")
            || var.starts_with("THEGN_")
            || self.shares.iter().any(|share| share == var)
    }

    /// Return denied variable names, never their values.
    pub fn denied<'a>(&self, names: &'a [String]) -> Vec<&'a str> {
        names
            .iter()
            .filter(|name| !self.admits(name))
            .map(String::as_str)
            .collect()
    }

    /// Current process policy. A missing startup installation fails closed
    /// for a named profile by using an empty share list.
    pub fn active() -> Self {
        if active().is_default() {
            Self {
                named: false,
                shares: Vec::new(),
            }
        } else {
            Self {
                named: true,
                shares: CREDENTIAL_SHARES.get().cloned().unwrap_or_default(),
            }
        }
    }
}

/// Read the existing per-profile sandbox passthrough grant.
pub fn profile_shares(cfg: &crate::config::Config, name: &str) -> Vec<String> {
    cfg.profiles
        .get(name)
        .and_then(|profile| profile.sandbox.env_passthrough.clone())
        .unwrap_or_default()
}

/// Install the profile's explicit passthrough grants once after config load.
/// `OnceLock` preserves the first startup policy if called more than once.
pub fn install_credential_shares(shares: Vec<String>) {
    if CREDENTIAL_SHARES.set(shares).is_err() {
        tracing::debug!(target: "thegn::profile", "credential shares already installed; keeping first policy");
    }
}

/// Normalize a raw selector to a profile name: empty / `"default"` (any case) →
/// `"default"`; otherwise the slugified name (so it is a safe path component).
pub fn normalize_name(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("default") {
        "default".to_string()
    } else {
        util::slugify(t)
    }
}

/// Validate and normalize one process-profile selector before any path,
/// credential, directory, or environment mutation.  Empty/whitespace input
/// and the explicit `default` spelling preserve the legacy default profile;
/// nonempty input that slugifies to nothing is a typed refusal.
pub fn validate_selector(raw: Option<&str>) -> Result<ProfileSelector, ProfileSelectorError> {
    let raw = raw.unwrap_or_default();
    if raw.len() > MAX_SELECTOR_BYTES {
        return Err(ProfileSelectorError::TooLarge);
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
        return Ok(ProfileSelector {
            name: "default".to_owned(),
        });
    }
    let name = util::slugify(trimmed);
    if name.is_empty() {
        return Err(ProfileSelectorError::EmptyNormalized);
    }
    Ok(ProfileSelector { name })
}

/// Resolve CLI-over-environment precedence, then validate the selected raw
/// process-profile selector exactly once through [`validate_selector`].
pub fn resolve_selector(
    cli_profile: Option<&str>,
    env_profile: Option<&str>,
) -> Result<ProfileSelector, ProfileSelectorError> {
    let raw = cli_profile
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or(env_profile);
    validate_selector(raw)
}

/// Longest profile name used for a *newly created* profile root.
///
/// A profile name is pure cost in the control-socket path: a named profile
/// reroots `XDG_STATE_HOME` to `<thegn_dir>/profiles/<name>/state`, and the
/// daemon socket hangs off that. This is a sanity bound, NOT a guarantee — the
/// budget also depends on `$HOME`, so a short name can still overflow on a
/// deeply-nested home. The real safety net is the in-process degradation in
/// `handlers::startup::daemon_active`.
pub const MAX_NEW_PROFILE_NAME: usize = 32;

/// Bound a profile name's length, keeping distinct names distinct.
///
/// Truncating alone would silently collapse two long names onto one directory
/// (and one DB, one credential set) — so the truncation carries a suffix from
/// [`util::short_hash`] of the FULL name, which exists for exactly this
/// "collision-defusing" job. Names within the bound pass through untouched.
pub fn cap_name(name: &str, max: usize) -> String {
    if name.len() <= max {
        return name.to_string();
    }
    // `slugify` output is ASCII, so byte-slicing is char-safe here.
    let keep = max.saturating_sub(CAP_SUFFIX + 1);
    // Drop a dash at the cut: `slugify` collapses `--`, so a capped name with
    // one would not survive re-normalization when a child process reads it
    // back from `THEGN_PROFILE`, and the child would reroot into a different,
    // freshly created profile.
    let head = name[..keep].trim_end_matches('-');
    format!("{head}-{}", util::short_hash(name, CAP_SUFFIX))
}

/// Length of the [`util::short_hash`] suffix [`cap_name`] appends.
const CAP_SUFFIX: usize = 6;

/// The capped name an older thegn created for `name` when the cut fell right
/// after a dash (`head--hash`), or `None` when it equals [`cap_name`]'s.
/// Only used to keep such an already-created profile directory in use.
pub fn legacy_cap_name(name: &str, max: usize) -> Option<String> {
    if name.len() <= max {
        return None;
    }
    let keep = max.saturating_sub(CAP_SUFFIX + 1);
    let legacy = format!("{}-{}", &name[..keep], util::short_hash(name, CAP_SUFFIX));
    (legacy != cap_name(name, max)).then_some(legacy)
}

/// The filesystem root for a named profile under `base` (a pre-reroot
/// `thegn_dir()`), or `None` for the in-place default profile.
pub fn profile_root(base: &std::path::Path, name: &str) -> Option<PathBuf> {
    (name != "default").then(|| base.join("profiles").join(name))
}

/// Resolve the profile selection for a source-capture adapter without changing
/// process state.  The caller is responsible for passing the result from the
/// single-threaded startup adapter when [`reroot`] has already run; this pure
/// fallback is for an adapter that is capturing before reroot.  In either case
/// CLI selection wins over the environment, the default profile keeps the
/// legacy root, and an existing long profile name is never silently capped.
pub fn resolve_for_capture(
    base: &std::path::Path,
    cli_profile: Option<&str>,
    env_profile: Option<&str>,
) -> Result<ProfilePaths, ProfileSelectorError> {
    let requested = resolve_selector(cli_profile, env_profile)?.name;
    let name = on_disk_name(base, &requested);
    let root = profile_root(base, &name).unwrap_or_else(|| base.to_path_buf());
    Ok(ProfilePaths { name, root })
}

/// Resolve an already-created target profile without changing process state.
///
/// Migration is a two-store operation, so it must never call [`reroot`] for the
/// target: doing so would switch the active profile's config and credential
/// environment in the middle of a command. `base` is the pre-reroot thegn
/// directory; callers migrating from the active profile should pass the base
/// returned by [`base_for`].
pub fn resolve_existing_target(
    base: &std::path::Path,
    source_name: &str,
    raw_target: &str,
) -> anyhow::Result<ProfilePaths> {
    validate_selector(Some(source_name))?;
    let requested = validate_selector(Some(raw_target))?.name;
    if requested.is_empty() {
        anyhow::bail!("target profile name must contain at least one letter or number");
    }
    let target_name = on_disk_name(base, &requested);
    // Compare the resolved on-disk roots, not the slugified selectors: a legacy
    // `head--hash` source slugifies to `head-hash`, while the original long
    // target selector resolves back to the same legacy root as the source.
    let source_name = on_disk_name(base, source_name);
    let root = profile_root(base, &target_name).unwrap_or_else(|| base.to_path_buf());
    let source_root = profile_root(base, &source_name).unwrap_or_else(|| base.to_path_buf());
    if source_root == root {
        anyhow::bail!("source and target profiles are the same: {target_name}");
    }
    if !root.exists() {
        anyhow::bail!("target profile does not exist: {requested}");
    }
    Ok(ProfilePaths {
        name: target_name,
        root,
    })
}

/// Return the un-rerooted profile base for an active profile. This is pure path
/// arithmetic and does not inspect config or credentials.
pub fn base_for(paths: &ProfilePaths) -> PathBuf {
    if paths.is_default() {
        paths.root.clone()
    } else {
        paths
            .root
            .parent()
            .and_then(std::path::Path::parent)
            .map(PathBuf::from)
            .unwrap_or_else(|| paths.root.clone())
    }
}

/// Environment names that must not be inherited by a terminal used to switch
/// profiles. The new process will install its own profile identity during
/// reroot; passing the source profile's paths or ambient credentials through
/// the terminal would expose them before that boundary is established.
pub fn switch_env_vars_to_clear<I: IntoIterator<Item = String>>(names: I) -> Vec<String> {
    let names: Vec<String> = names.into_iter().collect();
    let mut clear = scrubbed_credential_vars(names.iter().cloned(), false);
    clear.extend(names.into_iter().filter(|name| {
        let upper = name.to_ascii_uppercase();
        upper.starts_with("GIT_CONFIG_KEY_") || upper.starts_with("GIT_CONFIG_VALUE_")
    }));
    clear.extend(
        [
            "AWS_CONFIG_FILE",
            "AWS_PROFILE",
            "AWS_DEFAULT_PROFILE",
            "AWS_SHARED_CREDENTIALS_FILE",
            "AZURE_CONFIG_DIR",
            "CARGO_HOME",
            "CLOUDSDK_CONFIG",
            "DOCKER_CONFIG",
            "GIT_CONFIG_GLOBAL",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG_SYSTEM",
            "GH_CONFIG_DIR",
            "GNUPGHOME",
            "GIT_SSH",
            "GIT_SSH_COMMAND",
            "KUBECONFIG",
            "SSH_AUTH_SOCK",
            "SSH_AGENT_PID",
            // A profile switch is a new workspace authority as well as a new
            // credential root. Do not let the source session override the
            // target profile's own active-workspace pointer.
            "THEGN_SESSION",
        ]
        .into_iter()
        .map(str::to_string),
    );
    clear.sort();
    clear.dedup();
    clear
}

/// Resolve a target relative to the active profile without rerooting it.
pub fn resolve_active_target(raw_target: &str) -> anyhow::Result<ProfilePaths> {
    let source = active();
    resolve_existing_target(&base_for(&source), &source.name, raw_target)
}

/// The state root that was in effect before a named profile rerooted the
/// process. A cross-profile command uses this to find the legacy default DB;
/// reading the ambient environment later would return the active named
/// profile's state directory instead.
pub fn default_state_home() -> PathBuf {
    DEFAULT_STATE_HOME
        .get()
        .cloned()
        .unwrap_or_else(util::xdg_state_home)
}

/// Resolve the on-disk name for a profile, applying [`cap_name`] only to
/// profiles that do not exist yet.
///
/// Grandfathering is the point: capping unconditionally would repoint an
/// existing long-named profile at a different directory, orphaning its state,
/// DB and credentials with no migration. An already-created profile keeps its
/// name forever; only new ones are bounded.
fn on_disk_name(base: &std::path::Path, name: &str) -> String {
    match profile_root(base, name) {
        Some(root) if !root.exists() => {
            let capped = cap_name(name, MAX_NEW_PROFILE_NAME);
            // A profile an older thegn capped as `head--hash` keeps its root,
            // even if a child that re-normalized the inherited marker already
            // created the new `head-hash` directory: the original full selector
            // must keep the root it selected before this version.
            match legacy_cap_name(name, MAX_NEW_PROFILE_NAME) {
                Some(legacy) if base.join("profiles").join(&legacy).exists() => legacy,
                _ => capped,
            }
        }
        // Already on disk (or the default profile): leave it exactly as-is.
        _ => name.to_string(),
    }
}

/// Resolve the active profile from `--profile` (falling back to
/// `THEGN_PROFILE`) and, for a *named* profile, reroot the process
/// environment so all path/credential/sandbox reads become profile-scoped.
///
/// MUST be called as one of the first statements in `main`, before the tokio
/// runtime or any other thread starts — `std::env::set_var` is `unsafe` and
/// unsound while other threads may read the environment. Idempotent
/// (`OnceLock`): a second call is a no-op.
///
/// # Safety
/// Single-threaded-startup invariant as above (same contract as
/// [`util::scrub_git_env`]).
pub fn reroot(cli_profile: Option<&str>) -> Result<(), RerootError> {
    reroot_with_provisioning(cli_profile, true)
}

/// Resolve and apply profile paths without creating or changing profile directories.
/// Use for commands whose state intent is read-only.
pub fn reroot_read_only(cli_profile: Option<&str>) -> Result<(), RerootError> {
    reroot_with_provisioning(cli_profile, false)
}

fn reroot_with_provisioning(cli_profile: Option<&str>, provision: bool) -> Result<(), RerootError> {
    if ACTIVE.get().is_some() {
        return Ok(());
    }
    // Validate before capturing roots, creating directories, or changing the
    // process environment. A malformed selector must never fall through to
    // the default profile's state and credentials.
    let env_profile = std::env::var("THEGN_PROFILE").ok();
    let selector = resolve_selector(cli_profile, env_profile.as_deref())?;
    // `--profile default` from inside a named profile's pane: the inherited
    // environment still points THEGN_DIR, XDG_STATE_HOME and the credential
    // vars at that profile. Undo the reroot so storage matches the selection.
    let restore = default_restore_env(
        &selector.name,
        env_profile.as_deref(),
        &util::thegn_dir(),
        &|var| std::env::var_os(var),
    );
    for (var, value) in restore {
        unsafe {
            match value {
                Some(value) => std::env::set_var(var, value),
                None => std::env::remove_var(var),
            }
        }
    }
    // A child process (the pane daemon the UI spawns, a pane shell) inherits an
    // environment this function already rewrote. Re-rooting that would nest
    // `profiles/<name>/profiles/<name>` and register a different state scope,
    // so recognise the inherited root and recover the original base instead.
    let current_dir = util::thegn_dir();
    let saved_default_state_home = std::env::var_os(DEFAULT_STATE_HOME_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let current_state_home = util::xdg_state_home();
    let inherited = inherited_reroot_base(
        &current_dir,
        &selector.name,
        env_profile.as_deref(),
        saved_default_state_home.is_some(),
        &current_state_home,
    );
    // The rerooted root this process inherited (same or another profile), used
    // to distinguish an inherited cross-profile switch from a fresh launch.
    let inherited_root = inherited.as_ref().map(|_| current_dir.clone());
    let default_state_home = match (&inherited, saved_default_state_home) {
        (Some(_), Some(prior)) => prior,
        _ => current_state_home,
    };
    // Bound the name for a profile being created here; an existing one keeps
    // whatever it was created as (see `on_disk_name`).
    let base = inherited.unwrap_or_else(|| current_dir.clone());
    let name = on_disk_name(&base, &selector.name);

    let paths = match profile_root(&base, &name) {
        // Named profile: reroot storage + advertise the name to children/config.
        Some(root) => {
            if provision {
                prepare_profile_dirs(&base, &name)?;
            }
            let ssh_key = profile_ssh_key(&root)?;
            let state = root.join("state");
            unsafe {
                std::env::set_var("THEGN_DIR", &root);
                std::env::set_var("XDG_STATE_HOME", &state);
                // An instance-owned state root outranks XDG_STATE_HOME, so a
                // selected instance's profile state must move it too (THE-4034).
                if std::env::var_os(util::THEGN_STATE_DIR_ENV).is_some() {
                    std::env::set_var(util::THEGN_STATE_DIR_ENV, &state);
                }
                // So Config::load_layered picks up the profile overlay and every
                // pane/child shell knows its profile (util::HOST_ENV_ALLOW_PREFIX
                // admits `THEGN_*`).
                std::env::set_var("THEGN_PROFILE", &name);
                std::env::set_var(DEFAULT_STATE_HOME_ENV, &default_state_home);
            }
            // `credential_env` only pins GIT_SSH_COMMAND when this profile has
            // a key, so clear any inherited source-profile command on a
            // confirmed switch when this target has no key.
            let switched_from_inherited_profile = inherited_root.is_some()
                && inherited_base(&current_dir, &selector.name).is_none()
                && env_profile.as_deref().is_some_and(|source| source != name);
            if ssh_key.is_none() && switched_from_inherited_profile {
                unsafe {
                    std::env::remove_var("GIT_SSH_COMMAND");
                }
            }
            apply_credential_env(&root, ssh_key.as_deref());
            ProfilePaths { name, root }
        }
        // Default profile: leave every path exactly as today.
        None => ProfilePaths {
            name,
            root: util::thegn_dir(),
        },
    };
    let _ = DEFAULT_STATE_HOME.set(default_state_home);
    let _ = ACTIVE.set(paths); // best-effort: first-set-wins: the active profile is set once
    Ok(())
}

/// Env var carrying the pre-reroot state home to children, so a re-entrant
/// [`reroot`] keeps [`default_state_home`] pointing at the legacy default root.
const DEFAULT_STATE_HOME_ENV: &str = "THEGN_DEFAULT_STATE_HOME";

/// The environment edits that undo an inherited named-profile reroot when the
/// default profile is selected: `(VAR, Some(value))` to set, `(VAR, None)` to
/// unset. Empty unless `selected` is `default` and `current_dir` is the root of
/// the named profile advertised by the `THEGN_PROFILE` marker.
///
/// `THEGN_DIR` returns to the un-rerooted base, `XDG_STATE_HOME` to the
/// pre-reroot state home carried in `THEGN_DEFAULT_STATE_HOME` (unset when that
/// is missing, so the platform default applies), the profile markers are
/// removed, and each credential var still pinned to the inherited root is
/// unset. A credential var the user pointed elsewhere is left alone.
fn default_restore_env(
    selected: &str,
    marker: Option<&str>,
    current_dir: &std::path::Path,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Vec<(&'static str, Option<std::ffi::OsString>)> {
    if selected != "default" {
        return Vec::new();
    }
    let Some(marker) = marker.filter(|m| !m.is_empty() && *m != "default") else {
        return Vec::new();
    };
    let Some(base) = inherited_base(current_dir, marker) else {
        return Vec::new();
    };
    let state_home = env(DEFAULT_STATE_HOME_ENV).filter(|prior| !prior.is_empty());
    let mut out = vec![
        ("THEGN_DIR", Some(base.into_os_string())),
        ("XDG_STATE_HOME", state_home.clone()),
        ("THEGN_PROFILE", None),
        (DEFAULT_STATE_HOME_ENV, None),
    ];
    if env(util::THEGN_STATE_DIR_ENV).is_some() {
        out.push((util::THEGN_STATE_DIR_ENV, state_home));
    }
    let key = current_dir.join("ssh/id");
    for (var, pinned) in credential_env(current_dir, Some(&key)) {
        let Some(pinned) = pinned else { continue };
        if env(var).is_some_and(|value| value == std::ffi::OsStr::new(&pinned)) {
            out.push((var, None));
        }
    }
    out
}

/// When `dir` is already `<base>/profiles/<name>` for the requested profile
/// (an inherited, already-rerooted `THEGN_DIR`), the un-rerooted `<base>`.
fn inherited_base(dir: &std::path::Path, name: &str) -> Option<PathBuf> {
    if name == "default" {
        return None;
    }
    let profiles = dir.parent()?;
    let named = dir.file_name().and_then(|n| n.to_str())?;
    let is_profiles = profiles.file_name().and_then(|n| n.to_str()) == Some("profiles");
    if !is_profiles || named != name {
        return None;
    }
    profiles.parent().map(PathBuf::from)
}

/// The un-rerooted base for [`reroot`], recognising an inherited root both for
/// the requested profile and — for a *different* named profile — for the one
/// advertised by the inherited `THEGN_PROFILE` marker that [`reroot`] set
/// alongside `THEGN_DIR`. Without the second case `thegn --profile personal`
/// run from a `work` pane nests `profiles/work/profiles/personal`, an empty
/// world instead of the real `personal` profile.
fn inherited_reroot_base(
    dir: &std::path::Path,
    requested: &str,
    env_marker: Option<&str>,
    has_saved_default_state_home: bool,
    current_state_home: &std::path::Path,
) -> Option<PathBuf> {
    inherited_base(dir, requested).or_else(|| {
        if requested == "default" {
            return None;
        }
        if !has_saved_default_state_home || current_state_home != dir.join("state") {
            return None;
        }
        let source = env_marker?;
        if source == requested {
            return None;
        }
        inherited_base(dir, source)
    })
}

/// The profile-scoped credential environment for a named profile's `root`:
/// `(VAR, Some(value))` to set, `(VAR, None)` to unset. This is the
/// credential-firewall half of the profile boundary (H) — git identity, `gh`
/// config, and GnuPG are pinned into the profile tree, and the launching
/// shell's forge **tokens** are unset so neither panes nor sandbox passthrough
/// leak them across profiles (`gh` re-resolves from the profile `GH_CONFIG_DIR`).
///
/// `GIT_SSH_COMMAND` is only pinned when the profile actually ships an SSH key
/// (`ssh/id`) — forcing `IdentitiesOnly=yes` at an absent key would break *all*
/// ssh git ops for the profile. Config-dir vars are safe to inherit into panes
/// (they name a dir, not a secret); the token vars are the ones we drop.
pub fn credential_env(
    root: &std::path::Path,
    ssh_key: Option<&std::path::Path>,
) -> Vec<(&'static str, Option<String>)> {
    let s = |p: PathBuf| Some(p.to_string_lossy().into_owned());
    let mut out = vec![
        ("GIT_CONFIG_GLOBAL", s(root.join("config/git/config"))),
        ("GH_CONFIG_DIR", s(root.join("config/gh"))),
        ("GNUPGHOME", s(root.join("gnupg"))),
        // Drop the launching shell's forge tokens so they can't cross the
        // profile boundary; `gh` resolves the profile token from GH_CONFIG_DIR.
        ("GH_TOKEN", None),
        ("GITHUB_TOKEN", None),
    ];
    if let Some(key) = ssh_key {
        out.push((
            "GIT_SSH_COMMAND",
            Some(format!(
                "ssh -i {} -o IdentitiesOnly=yes",
                util::sh_quote(&key.to_string_lossy())
            )),
        ));
    }
    out
}

/// Resolve and validate the optional profile SSH key before it is inherited by
/// git. Symlinks are followed so users can point at a key in `~/.ssh`.
pub(crate) fn profile_ssh_key(root: &std::path::Path) -> Result<Option<PathBuf>, RerootError> {
    let key = root.join("ssh/id");
    match std::fs::symlink_metadata(&key) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(RerootError::Key {
                path: key,
                error: error.to_string(),
            });
        }
        Ok(_) => {}
    }
    let metadata = std::fs::metadata(&key).map_err(|error| RerootError::Key {
        path: key.clone(),
        error: error.to_string(),
    })?;
    ssh_key_verdict(
        metadata.is_file(),
        fsperm::owned_by_current_user(&metadata),
        fsperm::mode_bits_from_metadata(&metadata),
    )
    .map_err(|error| RerootError::Key {
        path: key.clone(),
        error: error.to_owned(),
    })?;
    Ok(Some(key))
}

fn ssh_key_verdict(is_file: bool, owned: bool, mode: Option<u32>) -> Result<(), &'static str> {
    if !is_file {
        return Err("not a regular file");
    }
    if !owned {
        return Err("owned by another user");
    }
    if mode.is_some_and(|mode| mode & 0o077 != 0) {
        return Err("readable or writable by group or others");
    }
    Ok(())
}

/// Return credential-shaped environment names selected by the THE-444 option
/// B denylist. It mirrors the autonomous-agent `credential_shaped` families
/// minus socket names; this is the decided denylist, not a full firewall.
/// - `_API_KEY`, `_TOKEN`, `_SECRET`, `_PASSWORD`, `_ACCESS_KEY`
/// - `_KEY`, `_AUTH`, `_CREDENTIAL`, `_CREDENTIALS`, `_PASSPHRASE`
/// - Exact names: `GPG_AGENT_INFO`, `GOOGLE_APPLICATION_CREDENTIALS`,
///   `AWS_ACCESS_KEY_ID`, `AWS_SESSION_TOKEN`, `AWS_SECRET_ACCESS_KEY`,
///   `AZURE_CLIENT_SECRET`, `NPM_TOKEN`, `NODE_AUTH_TOKEN`,
///   `CARGO_REGISTRY_TOKEN`, `DOCKER_AUTH_CONFIG`
pub fn scrubbed_credential_vars<I: IntoIterator<Item = String>>(
    names: I,
    profile_has_ssh_key: bool,
) -> Vec<String> {
    names
        .into_iter()
        .filter(|name| {
            let upper = name.to_ascii_uppercase();
            !upper.starts_with("THEGN_")
                && ((upper == "SSH_AUTH_SOCK" && !profile_has_ssh_key)
                    || matches!(
                        upper.as_str(),
                        "GPG_AGENT_INFO"
                            | "GOOGLE_APPLICATION_CREDENTIALS"
                            | "AWS_ACCESS_KEY_ID"
                            | "AWS_SESSION_TOKEN"
                            | "AWS_SECRET_ACCESS_KEY"
                            | "AZURE_CLIENT_SECRET"
                            | "NPM_TOKEN"
                            | "NODE_AUTH_TOKEN"
                            | "CARGO_REGISTRY_TOKEN"
                            | "DOCKER_AUTH_CONFIG"
                    )
                    || [
                        "_API_KEY",
                        "_TOKEN",
                        "_SECRET",
                        "_PASSWORD",
                        "_ACCESS_KEY",
                        "_KEY",
                        "_AUTH",
                        "_CREDENTIAL",
                        "_CREDENTIALS",
                        "_PASSPHRASE",
                    ]
                    .iter()
                    .any(|suffix| upper.ends_with(suffix))
                    || (upper.starts_with("CARGO_REGISTRIES_") && upper.ends_with("_TOKEN")))
        })
        .collect()
}

/// Create every directory a named profile needs before changing process state.
fn prepare_profile_dirs(base: &std::path::Path, name: &str) -> Result<(), RerootError> {
    std::fs::create_dir_all(base).map_err(|error| RerootError::Root {
        path: base.to_path_buf(),
        error: error.to_string(),
    })?;
    let profile = PathBuf::from("profiles").join(name);
    // Each component is finalized to 0700 before it becomes an intermediate;
    // this tightens owned directories created under a permissive umask (order
    // is load-bearing: ensure_private_dir_beneath refuses a group-writable intermediate).
    for rel in [
        PathBuf::from("profiles"),
        profile.clone(),
        profile.join("state"),
        profile.join("config"),
        profile.join("config/git"),
        profile.join("config/gh"),
        profile.join("gnupg"),
    ] {
        if let Err(error) = fsperm::ensure_private_dir_beneath(base, &rel) {
            return Err(RerootError::Root {
                path: base.join(rel),
                error: error.to_string(),
            });
        }
    }
    Ok(())
}

/// Apply profile paths and scrub ambient credentials from the process. Called
/// from [`reroot`] after all profile roots exist (single-threaded startup).
fn apply_credential_env(root: &std::path::Path, ssh_key: Option<&std::path::Path>) {
    for (var, val) in credential_env(root, ssh_key) {
        unsafe {
            match val {
                Some(v) => std::env::set_var(var, v),
                None => {
                    std::env::remove_var(var);
                    crate::secret_env::forget(var);
                }
            }
        }
    }
    // Handed-over credentials cross the profile boundary no more than ambient
    // ones do.
    let names = std::env::vars_os()
        .filter_map(|(name, _)| name.into_string().ok())
        .chain(crate::secret_env::vars().into_iter().map(|(name, _)| name));
    for name in scrubbed_credential_vars(names, ssh_key.is_some()) {
        crate::secret_env::forget(&name);
        unsafe {
            std::env::remove_var(name);
        }
    }
}

/// Path-preserving credential mounts for the active profile (config dirs that
/// exist), mounted read-only so a sandboxed pane sees the profile identity at
/// the same paths its rerooted `GIT_CONFIG_GLOBAL`/`GH_CONFIG_DIR`/`GNUPGHOME`
/// env points at.
/// Empty for the default profile.
pub fn sandbox_cred_mounts() -> Vec<(String, bool)> {
    let p = active();
    if p.is_default() {
        return Vec::new();
    }
    cred_mounts_under(&p.root)
}

fn cred_mounts_under(root: &std::path::Path) -> Vec<(String, bool)> {
    ["config/git", "config/gh", "gnupg"]
        .iter()
        .map(|sub| root.join(sub))
        .filter(|path| path.exists())
        .map(|path| (path.to_string_lossy().into_owned(), true))
        .collect()
}

/// The active profile paths (defaults to the in-place `default` profile when
/// [`reroot`] was never called — e.g. in unit tests).
pub fn active() -> ProfilePaths {
    ACTIVE.get().cloned().unwrap_or_else(|| ProfilePaths {
        name: "default".to_string(),
        root: util::thegn_dir(),
    })
}

/// The active profile name (`"default"` when unset).
pub fn name() -> String {
    active().name
}

// --- per-profile singleton lock --------------------------------------------

/// Holds the profile's advisory singleton lock for the process lifetime. The
/// `flock` is tied to the open fd, so it auto-releases on `Drop` and on process
/// death (incl. SIGKILL) — never a stale lock. An optional field is `None` when
/// its lock could not be taken because of contention or a platform quirk.
#[must_use = "the lock releases as soon as the guard is dropped"]
pub struct SingletonGuard {
    #[allow(dead_code)]
    singleton: Option<std::fs::File>,
    #[allow(dead_code)]
    migration_owner: Option<std::fs::File>,
}

/// Result of the startup singleton check.
pub enum Singleton {
    /// This process owns the profile.
    Acquired(SingletonGuard),
    /// Another process already holds this profile's lock. **Advisory** — the
    /// caller warns but continues (per-profile DBs are separate files and
    /// SQLite WAL handles concurrent access; a hard refusal would break the
    /// nested-thegn dev workflow).
    AlreadyRunning(SingletonGuard),
    /// A session migration owns the profile startup gate. Unlike an ordinary
    /// second compositor, startup must stop here: continuing would let the new
    /// owner recreate source presentation rows after migration cleanup.
    MigrationInProgress,
}

/// Holds every source fence for a session migration. Lock ordering is fixed:
/// profile owner, legacy compositor singleton, then the per-worktree daemon
/// open gate. Keeping this value alive prevents both a compositor startup and
/// a matching daemon session open through source cleanup.
#[must_use = "the migration fences release as soon as the guard is dropped"]
pub struct SessionMigrationGuard {
    #[allow(dead_code)]
    owner: std::fs::File,
    #[allow(dead_code)]
    singleton: std::fs::File,
    #[allow(dead_code)]
    worktree: std::fs::File,
}

/// Short-lived daemon-side guard around a matching session open. Migration
/// takes the same lock for its full lifetime, so either the open completes and
/// becomes visible before migration preflight, or it is refused while cleanup
/// is possible; there is no list-then-open gap.
#[must_use = "the session-open fence releases as soon as the guard is dropped"]
pub struct SessionOpenGuard(#[allow(dead_code)] Option<std::fs::File>);

/// Try to take the exclusive, non-blocking file lock at `path` (`flock` on
/// unix, `LockFileEx` on Windows — std's cross-platform `File::try_lock`).
/// `Ok(Some(file))` = acquired (keep the file to hold it); `Ok(None)` =
/// already held elsewhere. Released on drop AND on process death — never stale.
fn try_lock_nb(path: &std::path::Path) -> std::io::Result<Option<std::fs::File>> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// Shared half of the migration owner lock. Every compositor holds one for its
/// lifetime, including advisory duplicate instances; migration takes the
/// exclusive half, so neither side can pass the other between a probe and use.
fn try_lock_shared_nb(path: &std::path::Path) -> std::io::Result<Option<std::fs::File>> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)?;
    match file.try_lock_shared() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// Probe an existing singleton lock without creating its parent directory or
/// lock file. Dry-run commands use this path so checking the source instance
/// cannot violate their no-write contract.
fn lock_held(path: &std::path::Path) -> std::io::Result<bool> {
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

fn singleton_lock_path_for(root: &std::path::Path) -> std::path::PathBuf {
    let run = root.join("run");
    let _ = std::fs::create_dir_all(&run); // best-effort: dir prep: a later write reports the real failure
    run.join("thegn.lock")
}

fn owner_gate_path_for(root: &std::path::Path) -> std::path::PathBuf {
    root.join("run/session-migration-owner.lock")
}

fn worktree_gate_path_for(root: &std::path::Path, worktree: &str) -> std::path::PathBuf {
    root.join("run").join(format!(
        "session-migration-{}.lock",
        util::short_hash(worktree, 16)
    ))
}

fn acquire_required_lock(path: &std::path::Path, busy: &str) -> anyhow::Result<std::fs::File> {
    match try_lock_nb(path) {
        Ok(Some(file)) => Ok(file),
        Ok(None) => anyhow::bail!("{busy}"),
        Err(error) => Err(error.into()),
    }
}

fn acquire_required_shared_lock(
    path: &std::path::Path,
    busy: &str,
) -> anyhow::Result<std::fs::File> {
    match try_lock_shared_nb(path) {
        Ok(Some(file)) => Ok(file),
        Ok(None) => anyhow::bail!("{busy}"),
        Err(error) => Err(error.into()),
    }
}

fn acquire_singleton_at(root: &std::path::Path) -> Singleton {
    let run = root.join("run");
    let migration_owner = match std::fs::create_dir_all(&run)
        .and_then(|()| try_lock_shared_nb(&owner_gate_path_for(root)))
    {
        Ok(Some(file)) => Some(file),
        Ok(None) => return Singleton::MigrationInProgress,
        // If this process cannot open the owner lock, a migration running with the
        // same identity cannot acquire it either. Preserve the singleton's
        // existing best-effort degradation for unusual permissions.
        Err(_) => None,
    };
    match try_lock_nb(&singleton_lock_path_for(root)) {
        Ok(Some(file)) => {
            // Best-effort pid marker for a future focus path; failure is fine.
            use std::io::Write;
            let _ = file.set_len(0);
            let _ = writeln!(&file, "{}", std::process::id());
            Singleton::Acquired(SingletonGuard {
                singleton: Some(file),
                migration_owner,
            })
        }
        Ok(None) => Singleton::AlreadyRunning(SingletonGuard {
            singleton: None,
            migration_owner,
        }),
        // A permissions quirk must never wedge the user out — degrade to running.
        Err(_) => Singleton::Acquired(SingletonGuard {
            singleton: None,
            migration_owner,
        }),
    }
}

/// Acquire the active profile's advisory singleton lock at
/// `<root>/run/thegn.lock`. One-shot non-blocking (never a poll loop — the
/// 0%-idle contract). Every profile (incl. default) takes the lock so
/// [`instance_running`] can detect a live compositor. Singleton contention
/// remains advisory at the host boundary; migration-gate contention is a hard
/// refusal because the migration owns the source profile exclusively.
pub fn acquire_singleton() -> Singleton {
    acquire_singleton_at(&active().root)
}

/// Acquire the source profile's migration-exclusive fences. The owner gate
/// takes the exclusive half of the lock every compositor holds shared. The
/// legacy singleton also catches a compositor from before this protocol. The
/// worktree gate is the daemon-side fence respected by every matching open.
pub fn acquire_session_migration(
    paths: &ProfilePaths,
    worktree: &str,
) -> anyhow::Result<SessionMigrationGuard> {
    let run = paths.root.join("run");
    std::fs::create_dir_all(&run)?;
    let owner = acquire_required_lock(
        &owner_gate_path_for(&paths.root),
        "the source profile has another interactive instance or migration running",
    )?;
    let singleton = acquire_required_lock(
        &singleton_lock_path_for(&paths.root),
        "the source profile has another interactive instance running",
    )?;
    let worktree = acquire_required_lock(
        &worktree_gate_path_for(&paths.root, worktree),
        "a matching source daemon session is opening; retry the migration",
    )?;
    Ok(SessionMigrationGuard {
        owner,
        singleton,
        worktree,
    })
}

/// Enter the daemon half of the migration protocol for one session open.
/// `None` is an unscoped session and cannot recreate a moved worktree's
/// presentation. Errors fail closed at the daemon boundary.
pub fn acquire_session_open_guard_at(
    root: &std::path::Path,
    worktree: Option<&str>,
) -> anyhow::Result<SessionOpenGuard> {
    let Some(worktree) = worktree.filter(|value| !value.is_empty()) else {
        return Ok(SessionOpenGuard(None));
    };
    let run = root.join("run");
    std::fs::create_dir_all(&run)?;
    let file = acquire_required_shared_lock(
        &worktree_gate_path_for(root, worktree),
        "session open refused: the worktree is being migrated to another profile",
    )?;
    Ok(SessionOpenGuard(Some(file)))
}

/// Is another thegn process holding `paths`' singleton lock (i.e. a live
/// interactive compositor)? Probes the existing profile lock without keeping
/// it. Errors fail closed because even a dry-run migration must not describe a
/// source presentation whose owner can be changing it concurrently. Real
/// migrations use [`acquire_session_migration`] instead and retain its guard.
pub fn instance_running_at(paths: &ProfilePaths) -> bool {
    lock_held(&owner_gate_path_for(&paths.root)).unwrap_or(true)
        || lock_held(&paths.root.join("run/thegn.lock")).unwrap_or(true)
}

/// Best-effort: is another thegn process holding this profile's singleton
/// lock? Dry-run migration uses the same probe in fail-closed mode through
/// [`instance_running_at`].
pub fn instance_running() -> bool {
    instance_running_at(&active())
}

/// Argv to launch a fresh window for `profile` in a new terminal: the
/// configured `terminal` command (or `$TERMINAL`, then a small fallback list)
/// running `<thegn_exe> --profile <name>`. Returns `None` if no terminal
/// emulator can be found. Pure (no spawning) — the caller spawns it.
pub fn launch_window_argv(
    terminal: Option<&str>,
    thegn_exe: &str,
    profile: &str,
) -> Option<Vec<String>> {
    let term = terminal
        .map(str::to_string)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("TERMINAL")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| {
            ["ghostty", "wezterm", "kitty", "alacritty", "foot", "xterm"]
                .into_iter()
                .find(|t| util::have(t))
                .map(str::to_string)
        })?;
    Some(vec![
        term,
        "-e".to_string(),
        thegn_exe.to_string(),
        "--profile".to_string(),
        profile.to_string(),
    ])
}

/// Persistent, user-controlled ordering of profiles in the switcher.
///
/// Profiles have no DB rows (each profile is its own rerooted `thegn.db`), so a
/// cross-profile order cannot live in the DB. It lives in **shared, never-rerooted
/// config** at the real `XDG_CONFIG_HOME` — the one location [`reroot`] leaves
/// untouched, so every profile's process observes one shared order. The switcher
/// arranges the known profiles by this order and appends any not named in it in a
/// stable (caller-sorted) order, so a freshly-created profile never reshuffles the
/// existing ones. The sidecar JSON is a cache (config on disk is truth): writes
/// are best-effort and a missing/malformed file falls back to alphabetical.
pub mod order {
    use crate::util;
    use std::path::PathBuf;

    /// `~/.config/thegn/profiles-order.json` (thegn's config dir: the real,
    /// un-rerooted config home unless `THEGN_CONFIG_DIR` moves it).
    fn order_path() -> PathBuf {
        util::thegn_config_dir().join("profiles-order.json")
    }

    #[derive(serde::Serialize, serde::Deserialize, Default)]
    struct OrderFile {
        #[serde(default)]
        order: Vec<String>,
    }

    /// Read a persisted order from `path`. Empty on missing/unreadable/malformed.
    fn load_from(path: &std::path::Path) -> Vec<String> {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Vec::new();
        };
        serde_json::from_str::<OrderFile>(&raw)
            .map(|f| f.order)
            .unwrap_or_default()
    }

    /// Write `order` to `path`, creating the parent dir.
    ///
    /// Atomic replace: the JSON goes to a unique temporary in the same
    /// directory and is renamed over `path`, so a concurrent reader (or a
    /// second process saving at the same time) sees either the old or the new
    /// complete file, never a truncated one that `load_from` would read as
    /// empty and the next save would then overwrite with the fallback order.
    fn save_to(path: &std::path::Path, order: &[String]) -> std::io::Result<()> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);

        let dir = match path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => std::path::Path::new("."),
        };
        std::fs::create_dir_all(dir)?;
        let doc = OrderFile {
            order: order.to_vec(),
        };
        let json =
            serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{\"order\":[]}".to_string());
        save_atomic(path, json.as_bytes(), || {
            dir.join(format!(
                ".profiles-order.json.{}.{}.tmp",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ))
        })
    }

    fn save_atomic(
        path: &std::path::Path,
        bytes: &[u8],
        mut next_temp: impl FnMut() -> PathBuf,
    ) -> std::io::Result<()> {
        use std::io::Write as _;

        loop {
            let tmp = next_temp();
            let mut file = match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
            {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            };
            let written = file
                .write_all(bytes)
                .and_then(|()| std::fs::rename(&tmp, path));
            if written.is_err() {
                // This path is ours: create_new succeeded above.
                std::fs::remove_file(&tmp).ok();
            }
            return written;
        }
    }

    /// The persisted profile order from the shared config sidecar (empty when
    /// absent — the switcher then falls back to a config seed / alphabetical).
    pub fn load_order() -> Vec<String> {
        load_from(&order_path())
    }

    /// Persist the ENTIRE profile order (not a swap) to the shared config sidecar.
    /// Best-effort — the sidecar is a cache; callers ignore the `Result`.
    pub fn save_order(order: &[String]) -> std::io::Result<()> {
        save_to(&order_path(), order)
    }

    /// Pure: arrange `known` by `order` — every `order` entry that exists in
    /// `known` first (de-duped, in order), then any `known` not named in `order`
    /// appended in their given (caller-sorted) sequence. Unknown/new profiles
    /// never reshuffle the ones the user has arranged.
    pub fn apply_order(known: &[String], order: &[String]) -> Vec<String> {
        let mut out: Vec<String> = Vec::with_capacity(known.len());
        for name in order {
            if known.iter().any(|k| k == name) && !out.iter().any(|o| o == name) {
                out.push(name.clone());
            }
        }
        for name in known {
            if !out.iter().any(|o| o == name) {
                out.push(name.clone());
            }
        }
        out
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn v(xs: &[&str]) -> Vec<String> {
            xs.iter().map(|s| s.to_string()).collect()
        }

        #[test]
        fn apply_order_places_ordered_first_then_appends_rest() {
            assert_eq!(
                apply_order(&v(&["a", "b", "c", "d"]), &v(&["c", "a"])),
                v(&["c", "a", "b", "d"])
            );
        }

        #[test]
        fn apply_order_empty_order_preserves_known() {
            assert_eq!(apply_order(&v(&["a", "b", "c"]), &[]), v(&["a", "b", "c"]));
        }

        #[test]
        fn apply_order_ignores_unknown_names_and_dedups() {
            // "x" is not a known profile ⇒ ignored; "a" repeated ⇒ deduped.
            assert_eq!(
                apply_order(&v(&["a", "b"]), &v(&["x", "a", "a", "b"])),
                v(&["a", "b"])
            );
        }

        #[test]
        fn apply_order_new_profile_appends_without_reshuffling() {
            // "personal"/"school" are ordered; a freshly-added "work" lands last.
            assert_eq!(
                apply_order(
                    &v(&["default", "work", "personal", "school"]),
                    &v(&["personal", "school", "default"])
                ),
                v(&["personal", "school", "default", "work"])
            );
        }

        #[test]
        fn save_then_load_roundtrips() {
            let dir = std::env::temp_dir().join(format!(
                "tg-order-{}-{}",
                std::process::id(),
                crate::util::now()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("profiles-order.json");
            assert!(load_from(&path).is_empty(), "missing file ⇒ empty");
            save_to(&path, &v(&["school", "default", "personal"])).unwrap();
            assert_eq!(load_from(&path), v(&["school", "default", "personal"]));
            std::fs::remove_dir_all(&dir).ok(); // best-effort: test cleanup: scratch removal must never fail the test
        }

        #[test]
        fn save_retries_existing_temp_without_removing_it() {
            let dir = std::env::temp_dir().join(format!(
                "tg-order-collision-{}-{}",
                std::process::id(),
                crate::util::now()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("profiles-order.json");
            let collided = dir.join(".profiles-order.json.shared.0.tmp");
            let retry = dir.join(".profiles-order.json.shared.1.tmp");
            std::fs::write(&collided, b"owned by another writer").unwrap();
            let mut candidates = [collided.clone(), retry].into_iter();
            save_atomic(&path, br#"{"order":["work"]}"#, || {
                candidates.next().expect("two temp names")
            })
            .unwrap();
            assert_eq!(
                std::fs::read(&collided).unwrap(),
                b"owned by another writer"
            );
            assert_eq!(load_from(&path), v(&["work"]));
            std::fs::remove_dir_all(&dir).ok(); // best-effort: test cleanup: scratch removal must never fail the test
        }

        #[cfg(unix)]
        #[test]
        fn save_replaces_by_rename_never_truncating_in_place() {
            let dir = std::env::temp_dir().join(format!(
                "tg-order-atomic-{}-{}",
                std::process::id(),
                crate::util::now()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("profiles-order.json");
            save_to(&path, &v(&["work", "default"])).unwrap();
            // A second name for the original inode: an in-place truncate+write
            // would change what it reads, an atomic rename leaves it intact.
            let witness = dir.join("witness.json");
            std::fs::hard_link(&path, &witness).unwrap();
            save_to(&path, &v(&["default", "work", "school"])).unwrap();
            assert_eq!(load_from(&path), v(&["default", "work", "school"]));
            assert_eq!(
                load_from(&witness),
                v(&["work", "default"]),
                "the previous file must be replaced, not rewritten in place"
            );
            let mut names: Vec<String> = std::fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            assert_eq!(
                names,
                v(&["profiles-order.json", "witness.json"]),
                "no temp left"
            );
            std::fs::remove_dir_all(&dir).ok(); // best-effort: test cleanup: scratch removal must never fail the test
        }

        #[test]
        fn load_malformed_is_empty_not_a_panic() {
            let dir = std::env::temp_dir().join(format!(
                "tg-order-bad-{}-{}",
                std::process::id(),
                crate::util::now()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("profiles-order.json");
            std::fs::write(&path, b"{ not json").unwrap();
            assert!(load_from(&path).is_empty());
            std::fs::remove_dir_all(&dir).ok(); // best-effort: test cleanup: scratch removal must never fail the test
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_maps_empty_and_default_to_default() {
        assert_eq!(normalize_name(""), "default");
        assert_eq!(normalize_name("  "), "default");
        assert_eq!(normalize_name("default"), "default");
        assert_eq!(normalize_name("Default"), "default");
        assert_eq!(normalize_name("work"), "work");
        // Named profiles are slugified into safe path components.
        assert_eq!(normalize_name("Work Laptop!"), "work-laptop");
    }

    #[test]
    fn selector_validator_preserves_default_and_rejects_empty_slug() {
        assert_eq!(validate_selector(None).unwrap().name, "default");
        assert_eq!(validate_selector(Some("  ")).unwrap().name, "default");
        assert_eq!(validate_selector(Some("default")).unwrap().name, "default");
        assert_eq!(
            validate_selector(Some("Work Laptop!")).unwrap().name,
            "work-laptop"
        );
        assert_eq!(
            validate_selector(Some("!!!")),
            Err(ProfileSelectorError::EmptyNormalized)
        );
    }

    #[test]
    fn selector_resolution_keeps_cli_precedence_and_checks_bounds_before_slugifying() {
        assert_eq!(
            resolve_selector(Some("cli"), Some("environment"))
                .unwrap()
                .name,
            "cli"
        );
        assert_eq!(
            resolve_selector(Some("  "), Some("environment"))
                .unwrap()
                .name,
            "environment"
        );
        assert_eq!(
            validate_selector(Some(&"!".repeat(MAX_SELECTOR_BYTES + 1))),
            Err(ProfileSelectorError::TooLarge)
        );
    }

    #[test]
    fn cap_name_bounds_length_without_collapsing_distinct_names() {
        // Inside the bound: untouched.
        assert_eq!(cap_name("work", MAX_NEW_PROFILE_NAME), "work");
        let exact = "a".repeat(MAX_NEW_PROFILE_NAME);
        assert_eq!(cap_name(&exact, MAX_NEW_PROFILE_NAME), exact);

        // Over the bound: capped, and deterministic.
        let long = "client-acme-frontend-migration-squad-two";
        let capped = cap_name(long, MAX_NEW_PROFILE_NAME);
        assert!(capped.len() <= MAX_NEW_PROFILE_NAME, "{capped}");
        assert_eq!(capped, cap_name(long, MAX_NEW_PROFILE_NAME), "stable");

        // The point of the hash suffix: two names sharing a long prefix must
        // NOT collapse onto one directory (one DB, one credential set).
        let sibling = "client-acme-frontend-migration-squad-one";
        assert_ne!(capped, cap_name(sibling, MAX_NEW_PROFILE_NAME));

        // Still a safe path component.
        assert!(
            capped
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-'),
            "{capped}"
        );
    }

    #[test]
    fn on_disk_name_grandfathers_an_existing_long_profile() {
        let base = std::env::temp_dir().join(format!("thegn-prof-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base); // best-effort: test cleanup: scratch removal must never fail the test
        let long = "client-acme-frontend-migration-squad-two";

        // Not yet created ⇒ the new name is capped.
        assert_eq!(
            on_disk_name(&base, long),
            cap_name(long, MAX_NEW_PROFILE_NAME)
        );

        // Already on disk ⇒ used verbatim, so its state is never orphaned.
        std::fs::create_dir_all(base.join("profiles").join(long)).unwrap();
        assert_eq!(on_disk_name(&base, long), long);

        // `default` is never rerooted, so never capped.
        assert_eq!(on_disk_name(&base, "default"), "default");
        let _ = std::fs::remove_dir_all(&base); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn capped_name_survives_renormalization_when_the_cut_follows_a_dash() {
        // Regression: the cut at byte 25 landed right after a dash, so the
        // capped name was `aaa…a--<hash>`. A child process reads it back from
        // `THEGN_PROFILE` through `slugify`, which collapses `--`, and then
        // rerooted into a different, freshly created profile directory.
        let long = format!("{}-{}", "a".repeat(24), "b".repeat(20));
        let capped = cap_name(&long, MAX_NEW_PROFILE_NAME);
        assert!(capped.len() <= MAX_NEW_PROFILE_NAME, "{capped}");
        assert!(!capped.contains("--"), "{capped}");
        assert_eq!(validate_selector(Some(&capped)).unwrap().name, capped);

        let base = std::env::temp_dir().join(format!("thegn-prof-cut-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base); // best-effort: test cleanup: scratch removal must never fail the test
        std::fs::create_dir_all(base.join("profiles").join(&capped)).unwrap();
        let reread = validate_selector(Some(&capped)).unwrap().name;
        assert_eq!(on_disk_name(&base, &reread), capped);
        let _ = std::fs::remove_dir_all(&base); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn on_disk_name_keeps_a_legacy_double_dash_capped_profile() {
        let long = format!("{}-{}", "a".repeat(24), "b".repeat(20));
        let legacy = legacy_cap_name(&long, MAX_NEW_PROFILE_NAME).expect("cut follows a dash");
        assert!(legacy.contains("--"), "{legacy}");
        assert_eq!(
            legacy_cap_name("client-acme-frontend-migration-squad-two", 32),
            None
        );
        assert_eq!(legacy_cap_name("work", 32), None);

        let base = std::env::temp_dir().join(format!("thegn-prof-legacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base); // best-effort: test cleanup: scratch removal must never fail the test
        assert_eq!(
            on_disk_name(&base, &long),
            cap_name(&long, MAX_NEW_PROFILE_NAME)
        );
        std::fs::create_dir_all(base.join("profiles").join(&legacy)).unwrap();
        assert_eq!(on_disk_name(&base, &long), legacy);
        let _ = std::fs::remove_dir_all(&base); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn on_disk_name_keeps_legacy_capped_root_when_both_capped_dirs_exist() {
        let long = format!("{}-{}", "a".repeat(24), "b".repeat(20));
        let capped = cap_name(&long, MAX_NEW_PROFILE_NAME);
        let legacy = legacy_cap_name(&long, MAX_NEW_PROFILE_NAME).expect("cut follows a dash");

        let base = std::env::temp_dir().join(format!("thegn-prof-both-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base); // best-effort: test cleanup: scratch removal must never fail the test
        std::fs::create_dir_all(base.join("profiles").join(&legacy)).unwrap();
        std::fs::create_dir_all(base.join("profiles").join(&capped)).unwrap();
        // The original long selector keeps the legacy root it selected before
        // the cap stopped emitting `--`; the normalized short selector keeps
        // its own directory.
        assert_eq!(on_disk_name(&base, &long), legacy);
        assert_eq!(on_disk_name(&base, &capped), capped);
        let _ = std::fs::remove_dir_all(&base); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn inherited_root_is_recognised_so_reroot_is_idempotent() {
        let base = std::path::Path::new("/home/x/.thegn");
        let root = profile_root(base, "work").unwrap();
        assert_eq!(inherited_base(&root, "work"), Some(base.to_path_buf()));
        // Applying the recovered base again lands on the same root, not a nested one.
        let again = profile_root(&inherited_base(&root, "work").unwrap(), "work").unwrap();
        assert_eq!(again, root);
        // A plain base, another profile, or the default profile is not inherited.
        assert_eq!(inherited_base(base, "work"), None);
        assert_eq!(inherited_base(&root, "other"), None);
        assert_eq!(inherited_base(&root, "default"), None);
    }

    #[test]
    fn default_from_named_pane_restores_base_storage_and_drops_pinned_credentials() {
        let base = std::path::Path::new("/home/x/.thegn");
        let root = profile_root(base, "work").unwrap();
        let mut env: std::collections::HashMap<&str, std::ffi::OsString> =
            std::collections::HashMap::new();
        env.insert(DEFAULT_STATE_HOME_ENV, "/home/x/.local/state".into());
        let key = root.join("ssh/id");
        for (var, value) in credential_env(&root, Some(&key)) {
            if let Some(value) = value {
                env.insert(var, value.into());
            }
        }
        // A user-chosen gh dir that is not the profile's must survive.
        env.insert("GH_CONFIG_DIR", "/elsewhere/gh".into());
        let lookup = |var: &str| env.get(var).cloned();

        let edits = default_restore_env("default", Some("work"), &root, &lookup);
        let get = |var: &str| {
            edits
                .iter()
                .find(|(v, _)| *v == var)
                .map(|(_, x)| x.clone())
        };
        assert_eq!(get("THEGN_DIR"), Some(Some(base.as_os_str().to_owned())));
        assert_eq!(
            get("XDG_STATE_HOME"),
            Some(Some("/home/x/.local/state".into()))
        );
        assert_eq!(get("THEGN_PROFILE"), Some(None));
        assert_eq!(get(DEFAULT_STATE_HOME_ENV), Some(None));
        assert_eq!(get("GIT_CONFIG_GLOBAL"), Some(None));
        assert_eq!(get("GNUPGHOME"), Some(None));
        assert_eq!(get("GIT_SSH_COMMAND"), Some(None));
        assert_eq!(get("GH_CONFIG_DIR"), None, "a non-profile value is kept");

        // Missing pre-reroot state home ⇒ unset, so the platform default applies.
        let bare = |_: &str| None;
        let edits = default_restore_env("default", Some("work"), &root, &bare);
        assert!(edits.contains(&("XDG_STATE_HOME", None)));
        // No instance-owned root inherited ⇒ none is invented.
        assert!(
            !edits
                .iter()
                .any(|(var, _)| *var == util::THEGN_STATE_DIR_ENV)
        );
    }

    #[test]
    fn default_from_named_pane_restores_instance_owned_state_root() {
        let base = std::path::Path::new("/home/x/.thegn-devel/home");
        let root = profile_root(base, "work").unwrap();
        let mut env: std::collections::HashMap<&str, std::ffi::OsString> =
            std::collections::HashMap::new();
        env.insert(DEFAULT_STATE_HOME_ENV, "/home/x/.thegn-devel/state".into());
        env.insert(
            util::THEGN_STATE_DIR_ENV,
            root.join("state").into_os_string(),
        );
        let lookup = |var: &str| env.get(var).cloned();
        let edits = default_restore_env("default", Some("work"), &root, &lookup);
        assert!(edits.contains(&(
            util::THEGN_STATE_DIR_ENV,
            Some("/home/x/.thegn-devel/state".into())
        )));
    }

    #[test]
    fn reroot_default_from_named_pane_applies_restoration_in_fresh_process() {
        const CHILD: &str = "THEGN_PROFILE_REROOT_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            reroot(Some("default")).unwrap();
            let base = PathBuf::from(std::env::var_os("THEGN_PROFILE_REROOT_TEST_BASE").unwrap());
            assert_eq!(active().root, base);
            assert_eq!(default_state_home(), PathBuf::from("/test/default-state"));
            assert_eq!(std::env::var_os("THEGN_DIR"), Some(base.into_os_string()));
            assert_eq!(
                std::env::var_os("XDG_STATE_HOME"),
                Some(PathBuf::from("/test/default-state").into_os_string())
            );
            assert_eq!(std::env::var_os("THEGN_PROFILE"), None);
            assert_eq!(std::env::var_os(DEFAULT_STATE_HOME_ENV), None);
            for var in [
                "GIT_CONFIG_GLOBAL",
                "GH_CONFIG_DIR",
                "GNUPGHOME",
                "GIT_SSH_COMMAND",
            ] {
                assert_eq!(std::env::var_os(var), None, "{var} remains pinned");
            }
            return;
        }

        let base = std::env::temp_dir().join(format!(
            "thegn-reroot-default-{}-{}",
            std::process::id(),
            util::now()
        ));
        let root = profile_root(&base, "work").unwrap();
        let key = root.join("ssh/id");
        let executable = std::env::current_exe().unwrap();
        let mut child = std::process::Command::new(executable);
        child
            .arg("--exact")
            .arg("profile::tests::reroot_default_from_named_pane_applies_restoration_in_fresh_process")
            .arg("--nocapture")
            .env_clear()
            .env(CHILD, "1")
            .env("THEGN_PROFILE_REROOT_TEST_BASE", &base)
            .env("THEGN_DIR", &root)
            .env("XDG_STATE_HOME", root.join("state"))
            .env("THEGN_DEFAULT_STATE_HOME", "/test/default-state")
            .env("THEGN_PROFILE", "work");
        for (var, value) in credential_env(&root, Some(&key)) {
            if let Some(value) = value {
                child.env(var, value);
            }
        }
        let status = child.status().unwrap();
        assert!(status.success(), "fresh-process reroot assertion failed");
        let _ = std::fs::remove_dir_all(&base); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn default_restore_is_a_noop_outside_an_inherited_named_root() {
        let base = std::path::Path::new("/home/x/.thegn");
        let root = profile_root(base, "work").unwrap();
        let env = |_: &str| Some(std::ffi::OsString::from("x"));
        // Plain default launch, a named selection, or a marker that does not
        // match the current root leave the environment alone.
        assert!(default_restore_env("default", None, base, &env).is_empty());
        assert!(default_restore_env("default", Some("default"), base, &env).is_empty());
        assert!(default_restore_env("work", Some("work"), &root, &env).is_empty());
        assert!(default_restore_env("default", Some("other"), &root, &env).is_empty());
        assert!(default_restore_env("default", Some("work"), base, &env).is_empty());
    }

    #[test]

    fn switching_profile_from_an_inherited_root_recovers_the_shared_base() {
        // Regression: `thegn --profile personal` from a `work` pane (which
        // inherits THEGN_DIR=<base>/profiles/work and THEGN_PROFILE=work)
        // used the work root as the base, nesting a fresh empty profile at
        // <base>/profiles/work/profiles/personal.
        let base = std::path::Path::new("/home/x/.thegn");
        let work = profile_root(base, "work").unwrap();
        let recovered =
            inherited_reroot_base(&work, "personal", Some("work"), true, &work.join("state"));
        assert_eq!(recovered.as_deref(), Some(base));
        assert_eq!(
            profile_root(recovered.as_deref().unwrap(), "personal").unwrap(),
            base.join("profiles/personal")
        );
        // A capped on-disk name advertised by the marker is recognised too.
        let capped = cap_name("client-acme-frontend-migration-squad-two", 32);
        let capped_root = profile_root(base, &capped).unwrap();
        assert_eq!(
            inherited_reroot_base(
                &capped_root,
                "client-acme-frontend-migration-squad-two",
                Some(&capped),
                true,
                &capped_root.join("state"),
            )
            .as_deref(),
            Some(base)
        );
        // Same-profile inheritance is unchanged; an unrelated THEGN_DIR whose
        // last components do not match the marker is never stripped.
        assert_eq!(
            inherited_reroot_base(&work, "work", None, false, base).as_deref(),
            Some(base)
        );
        assert_eq!(
            inherited_reroot_base(&work, "personal", Some("other"), true, &work.join("state")),
            None
        );
        assert_eq!(
            inherited_reroot_base(&work, "personal", None, true, &work.join("state")),
            None
        );
        assert_eq!(
            inherited_reroot_base(&work, "personal", Some("work"), false, &work.join("state")),
            None
        );
        assert_eq!(
            inherited_reroot_base(&work, "personal", Some("work"), true, base),
            None
        );
        assert_eq!(
            inherited_reroot_base(base, "personal", Some("work"), true, base),
            None
        );
        // The default target keeps its existing (non-reroot) path.
        assert_eq!(
            inherited_reroot_base(&work, "default", Some("work"), true, &work.join("state")),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn profile_switch_startup_recovers_only_confirmed_inherited_roots_and_clears_ssh() {
        const CHILD_FLAG: &str = "THEGN_PROFILE_REROOT_CHILD";
        const SOURCE_COMMAND: &str = "ssh -i /fixture/work/configured-key -o IdentitiesOnly=yes";

        if let Ok(mode) = std::env::var(CHILD_FLAG) {
            let expected_root = PathBuf::from(std::env::var_os("THEGN_EXPECTED_ROOT").unwrap());
            let expected_default_state =
                PathBuf::from(std::env::var_os("THEGN_EXPECTED_DEFAULT_STATE").unwrap());
            reroot(Some("personal")).unwrap();
            assert_eq!(util::thegn_dir(), expected_root);
            assert_eq!(
                std::env::var_os("XDG_STATE_HOME"),
                Some(expected_root.join("state").into())
            );
            assert_eq!(
                std::env::var_os(DEFAULT_STATE_HOME_ENV),
                Some(expected_default_state.into())
            );
            if mode == "inherited" {
                assert!(std::env::var_os("GIT_SSH_COMMAND").is_none());
            } else {
                assert_eq!(std::env::var("GIT_SSH_COMMAND").unwrap(), SOURCE_COMMAND);
            }
            return;
        }

        let scratch = std::env::temp_dir().join(format!(
            "thegn-profile-startup-{}-{}",
            std::process::id(),
            util::now()
        ));
        let base = scratch.join("app");
        let source_root = base.join("profiles/work");
        let default_state = scratch.join("default-state");
        let executable = std::env::current_exe().unwrap();
        for source_command in [
            credential_env(&source_root, Some(&source_root.join("ssh/id")))
                .into_iter()
                .find_map(|(name, value)| (name == "GIT_SSH_COMMAND").then_some(value).flatten())
                .unwrap(),
            SOURCE_COMMAND.to_owned(),
        ] {
            let status = std::process::Command::new(&executable)
                .args([
                    "--exact",
                    "profile::tests::profile_switch_startup_recovers_only_confirmed_inherited_roots_and_clears_ssh",
                    "--nocapture",
                ])
                .env_clear()
                .env(CHILD_FLAG, "inherited")
                .env("THEGN_DIR", &source_root)
                .env("THEGN_PROFILE", "work")
                .env("XDG_STATE_HOME", source_root.join("state"))
                .env(DEFAULT_STATE_HOME_ENV, &default_state)
                .env("THEGN_EXPECTED_ROOT", base.join("profiles/personal"))
                .env("THEGN_EXPECTED_DEFAULT_STATE", &default_state)
                .env("GIT_SSH_COMMAND", source_command)
                .status()
                .unwrap();
            assert!(status.success());
        }

        // An independently configured app base can look like a profile root.
        // Without both startup markers, preserve it as the base and nest target.
        let configured_base = scratch.join("configured/profiles/work");
        let expected_nested_root = configured_base.join("profiles/personal");
        let status = std::process::Command::new(executable)
            .args([
                "--exact",
                "profile::tests::profile_switch_startup_recovers_only_confirmed_inherited_roots_and_clears_ssh",
                "--nocapture",
            ])
            .env_clear()
            .env(CHILD_FLAG, "independent")
            .env("THEGN_DIR", &configured_base)
            .env("THEGN_PROFILE", "work")
            .env("XDG_STATE_HOME", scratch.join("configured-state"))
            .env("THEGN_EXPECTED_ROOT", &expected_nested_root)
            .env("THEGN_EXPECTED_DEFAULT_STATE", scratch.join("configured-state"))
            .env("GIT_SSH_COMMAND", SOURCE_COMMAND)
            .env_remove(DEFAULT_STATE_HOME_ENV)
            .status()
            .unwrap();
        assert!(status.success());
        let _ = std::fs::remove_dir_all(scratch);
    }

    #[test]
    fn profile_root_none_for_default_named_under_base() {
        let base = std::path::Path::new("/home/x/.thegn");
        assert_eq!(profile_root(base, "default"), None);
        assert_eq!(
            profile_root(base, "work"),
            Some(PathBuf::from("/home/x/.thegn/profiles/work"))
        );
    }

    #[test]
    fn resolves_existing_target_without_rerooting_or_credentials() {
        let base = std::env::temp_dir().join(format!("thegn-move-profile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base); // best-effort: test cleanup: scratch removal must never fail the test
        std::fs::create_dir_all(base.join("profiles/work/state")).unwrap();
        let target = resolve_existing_target(&base, "default", " Work ").unwrap();
        assert_eq!(target.name, "work");
        assert_eq!(target.root, base.join("profiles/work"));
        assert!(resolve_existing_target(&base, "default", "missing").is_err());
        assert!(resolve_existing_target(&base, "default", "default").is_err());
        assert!(resolve_existing_target(&base, "default", "!!!").is_err());
        let _ = std::fs::remove_dir_all(&base); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn resolve_existing_target_rejects_a_legacy_capped_alias_of_the_source() {
        let base =
            std::env::temp_dir().join(format!("thegn-move-legacy-alias-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base); // best-effort: test cleanup: scratch removal must never fail the test
        let long = format!("{}-{}", "a".repeat(24), "b".repeat(20));
        let legacy = legacy_cap_name(&long, MAX_NEW_PROFILE_NAME).expect("cut follows a dash");
        std::fs::create_dir_all(base.join("profiles").join(&legacy)).unwrap();
        // The active legacy name slugifies to `head-hash`, while the full long
        // target selector resolves to the same `head--hash` root as the source.
        assert!(resolve_existing_target(&base, &legacy, &long).is_err());
        let _ = std::fs::remove_dir_all(&base); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn base_for_named_profile_is_parent_of_profiles_directory() {
        let base = PathBuf::from("/tmp/thegn-profile-base");
        let named = ProfilePaths {
            name: "work".into(),
            root: base.join("profiles/work"),
        };
        assert_eq!(base_for(&named), base);
    }

    #[test]
    fn profile_switch_clears_source_credentials_and_identity_paths() {
        let clear = switch_env_vars_to_clear(
            [
                "PATH",
                "GH_TOKEN",
                "AWS_ACCESS_KEY_ID",
                "AWS_CONFIG_FILE",
                "AWS_SHARED_CREDENTIALS_FILE",
                "AWS_PROFILE",
                "AWS_DEFAULT_PROFILE",
                "AZURE_CONFIG_DIR",
                "CARGO_HOME",
                "CLOUDSDK_CONFIG",
                "DOCKER_CONFIG",
                "GIT_CONFIG_GLOBAL",
                "GIT_CONFIG_COUNT",
                "GIT_CONFIG_PARAMETERS",
                "GIT_CONFIG_SYSTEM",
                "GH_CONFIG_DIR",
                "GNUPGHOME",
                "GIT_SSH",
                "GIT_SSH_COMMAND",
                "KUBECONFIG",
                "SSH_AUTH_SOCK",
                "SSH_AGENT_PID",
                "THEGN_SESSION",
                "GIT_CONFIG_KEY_0",
                "GIT_CONFIG_VALUE_0",
            ]
            .into_iter()
            .map(str::to_string),
        );

        for name in [
            "GH_TOKEN",
            "AWS_ACCESS_KEY_ID",
            "AWS_CONFIG_FILE",
            "AWS_SHARED_CREDENTIALS_FILE",
            "AWS_PROFILE",
            "AWS_DEFAULT_PROFILE",
            "AZURE_CONFIG_DIR",
            "CARGO_HOME",
            "CLOUDSDK_CONFIG",
            "DOCKER_CONFIG",
            "GIT_CONFIG_GLOBAL",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG_SYSTEM",
            "GH_CONFIG_DIR",
            "GNUPGHOME",
            "GIT_SSH",
            "GIT_SSH_COMMAND",
            "KUBECONFIG",
            "SSH_AUTH_SOCK",
            "SSH_AGENT_PID",
            "THEGN_SESSION",
            "GIT_CONFIG_KEY_0",
            "GIT_CONFIG_VALUE_0",
        ] {
            assert!(clear.iter().any(|removed| removed == name), "{name}");
        }
        assert!(!clear.iter().any(|removed| removed == "PATH"));
    }

    #[test]
    fn credential_env_pins_config_dirs_and_drops_tokens() {
        let root = std::path::Path::new("/home/x/.thegn/profiles/work");
        let env = credential_env(root, None);
        let find = |k: &str| {
            env.iter()
                .find(|(v, _)| *v == k)
                .map(|(_, val)| val.clone())
        };
        assert_eq!(
            find("GIT_CONFIG_GLOBAL").flatten().as_deref(),
            Some("/home/x/.thegn/profiles/work/config/git/config")
        );
        assert_eq!(
            find("GH_CONFIG_DIR").flatten().as_deref(),
            Some("/home/x/.thegn/profiles/work/config/gh")
        );
        // Forge tokens are explicitly unset (None) so they can't cross profiles.
        assert_eq!(find("GH_TOKEN"), Some(None));
        assert_eq!(find("GITHUB_TOKEN"), Some(None));
        // No ssh/id on this synthetic root ⇒ GIT_SSH_COMMAND is not forced.
        assert!(find("GIT_SSH_COMMAND").is_none());
    }

    #[test]
    fn named_firewall_denies_unshared_credentials() {
        let _env = crate::testenv::EnvGuard::unset(&[
            "ANTHROPIC_API_KEY",
            "SSH_AUTH_SOCK",
            "GPG_AGENT_INFO",
            "GH_TOKEN",
            "FOO_TOKEN",
            "DBUS_SESSION_BUS_ADDRESS",
            "XDG_RUNTIME_DIR",
            "TERM",
            "GIT_CONFIG_GLOBAL",
            "GH_CONFIG_DIR",
            "GIT_SSH_COMMAND",
            "LC_ALL",
            "THEGN_PROFILE",
        ]);
        let firewall = CredentialFirewall::named(Vec::new());
        for denied in [
            "ANTHROPIC_API_KEY",
            "SSH_AUTH_SOCK",
            "GPG_AGENT_INFO",
            "GH_TOKEN",
            "FOO_TOKEN",
            "DBUS_SESSION_BUS_ADDRESS",
            "XDG_RUNTIME_DIR",
        ] {
            assert!(!firewall.admits(denied), "{denied}");
        }
        for admitted in [
            "TERM",
            "GIT_CONFIG_GLOBAL",
            "GH_CONFIG_DIR",
            "GIT_SSH_COMMAND",
            "LC_ALL",
            "THEGN_PROFILE",
        ] {
            assert!(firewall.admits(admitted), "{admitted}");
        }
    }

    #[test]
    fn named_firewall_admits_shared_names_only() {
        let _env = crate::testenv::EnvGuard::unset(&["SSH_AUTH_SOCK", "ANTHROPIC_API_KEY"]);
        let firewall = CredentialFirewall::named(vec!["SSH_AUTH_SOCK".to_owned()]);
        assert!(firewall.admits("SSH_AUTH_SOCK"));
        assert!(!firewall.admits("ANTHROPIC_API_KEY"));
    }

    #[test]
    fn inactive_firewall_admits_everything() {
        let _env = crate::testenv::EnvGuard::unset(&["ARBITRARY_UNKNOWN_NAME"]);
        assert!(CredentialFirewall::inactive().admits("ARBITRARY_UNKNOWN_NAME"));
    }

    #[test]
    fn active_firewall_is_inactive_on_default_profile() {
        let _env = crate::testenv::EnvGuard::unset(&["THEGN_PROFILE"]);
        assert!(!CredentialFirewall::active().is_named());
    }

    #[test]
    fn denied_lists_names_only() {
        let _env = crate::testenv::EnvGuard::unset(&["SECRET_NAME"]);
        let firewall = CredentialFirewall::named(Vec::new());
        let names = vec!["SECRET_NAME".to_owned(), "TERM".to_owned()];
        assert_eq!(firewall.denied(&names), vec!["SECRET_NAME"]);
    }

    #[test]
    fn profile_shares_reads_profile_sandbox_overlay() {
        let _env = crate::testenv::EnvGuard::unset(&["THEGN_PROFILE"]);
        let mut cfg = crate::config::Config::default();
        cfg.profiles.insert(
            "work".to_owned(),
            crate::config::ProfileConfig {
                sandbox: crate::config::SandboxOverlay {
                    env_passthrough: Some(vec!["SSH_AUTH_SOCK".to_owned()]),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        assert_eq!(profile_shares(&cfg, "work"), vec!["SSH_AUTH_SOCK"]);
        assert!(profile_shares(&cfg, "missing").is_empty());
    }

    #[test]
    fn passthrough_env_for_named_profile_drops_ambient_key() {
        let _env = crate::testenv::EnvGuard::set(&[
            ("ANTHROPIC_API_KEY", "ambient-secret"),
            ("TERM", "xterm-test"),
        ]);
        // Listed explicitly so the test does not depend on the default allowlist.
        let mut sandbox = crate::config::SandboxConfig::default();
        sandbox.env_passthrough.push("ANTHROPIC_API_KEY".to_owned());
        let denied = sandbox.passthrough_env_for(&CredentialFirewall::named(Vec::new()));
        assert!(
            denied
                .iter()
                .any(|(key, value)| key == "TERM" && value == "xterm-test")
        );
        assert!(!denied.iter().any(|(key, _)| key == "ANTHROPIC_API_KEY"));
        let shared = sandbox.passthrough_env_for(&CredentialFirewall::named(vec![
            "ANTHROPIC_API_KEY".to_owned(),
        ]));
        assert!(
            shared
                .iter()
                .any(|(key, value)| { key == "ANTHROPIC_API_KEY" && value == "ambient-secret" })
        );
        assert!(
            sandbox
                .passthrough_env_for(&CredentialFirewall::inactive())
                .iter()
                .any(|(key, _)| key == "ANTHROPIC_API_KEY")
        );
    }

    #[test]
    fn credential_env_quotes_ssh_key_path() {
        let _env = crate::testenv::EnvGuard::unset(&["GIT_SSH_COMMAND"]);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile with spaces");
        std::fs::create_dir_all(root.join("ssh")).unwrap();
        std::fs::write(root.join("ssh/id"), "key").unwrap();
        let key = root.join("ssh/id");
        let command = credential_env(&root, Some(&key))
            .into_iter()
            .find(|(name, _)| *name == "GIT_SSH_COMMAND")
            .and_then(|(_, value)| value)
            .unwrap();
        assert!(command.starts_with("ssh -i '") && command.contains("profile with spaces"));
        assert!(command.ends_with(" -o IdentitiesOnly=yes"));
    }

    #[test]
    fn credential_scrub_drops_known_families_and_keeps_infrastructure() {
        let names = [
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_ACCESS_KEY_ID",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "NPM_TOKEN",
            "CARGO_REGISTRIES_CRATES_IO_TOKEN",
            "LINEAR_API_KEY",
            "GH_TOKEN",
            "SSH_AUTH_SOCK",
            "GPG_AGENT_INFO",
            "PATH",
            "HOME",
            "TERM",
            "GIT_CONFIG_GLOBAL",
            "GNUPGHOME",
            "THEGN_PROFILE",
            "THEGN_CONTROL_TOKEN",
            "LC_ALL",
        ];
        assert_eq!(
            scrubbed_credential_vars(names.into_iter().map(str::to_owned), false),
            names[..11]
                .iter()
                .map(|name| (*name).to_owned())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn credential_scrub_keeps_the_ssh_agent_only_with_a_profile_key() {
        let names = vec!["SSH_AUTH_SOCK".to_owned()];
        assert_eq!(scrubbed_credential_vars(names.clone(), false), names);
        assert!(scrubbed_credential_vars(names, true).is_empty());
    }

    #[test]
    fn credential_scrub_covers_every_denylist_family() {
        let cases = [
            ("exact GPG_AGENT_INFO", "GPG_AGENT_INFO"),
            (
                "exact GOOGLE_APPLICATION_CREDENTIALS",
                "GOOGLE_APPLICATION_CREDENTIALS",
            ),
            ("exact AWS_ACCESS_KEY_ID", "AWS_ACCESS_KEY_ID"),
            ("exact AWS_SESSION_TOKEN", "AWS_SESSION_TOKEN"),
            ("exact AWS_SECRET_ACCESS_KEY", "AWS_SECRET_ACCESS_KEY"),
            ("exact AZURE_CLIENT_SECRET", "AZURE_CLIENT_SECRET"),
            ("exact NPM_TOKEN", "NPM_TOKEN"),
            ("exact NODE_AUTH_TOKEN", "NODE_AUTH_TOKEN"),
            ("exact CARGO_REGISTRY_TOKEN", "CARGO_REGISTRY_TOKEN"),
            ("exact DOCKER_AUTH_CONFIG", "DOCKER_AUTH_CONFIG"),
            ("_API_KEY", "ANTHROPIC_API_KEY"),
            ("_TOKEN", "GH_TOKEN"),
            ("_SECRET", "AZURE_SECRET"),
            ("_PASSWORD", "DB_PASSWORD"),
            ("_ACCESS_KEY", "AWS_ACCESS_KEY"),
            ("_KEY", "AWS_SECRET_KEY"),
            ("_KEY", "SSH_PRIVATE_KEY"),
            ("_KEY", "STRIPE_KEY"),
            ("_KEY, lowercase input", "openai_key"),
            ("_AUTH", "NPM_CONFIG__AUTH"),
            ("_CREDENTIAL", "GIT_CREDENTIAL"),
            ("_CREDENTIALS", "GCP_CREDENTIALS"),
            ("_PASSPHRASE", "GPG_PASSPHRASE"),
            (
                "CARGO_REGISTRIES_*_TOKEN",
                "CARGO_REGISTRIES_CRATES_IO_TOKEN",
            ),
        ];

        for (family, name) in cases {
            assert_eq!(
                scrubbed_credential_vars([name.to_owned()], false),
                vec![name.to_owned()],
                "denylist family {family} must scrub {name}"
            );
        }
    }

    #[test]
    fn credential_scrub_never_touches_infrastructure_or_locators() {
        for name in crate::util::HOST_ENV_ALLOW_EXACT {
            assert!(
                scrubbed_credential_vars([(*name).to_owned()], false).is_empty(),
                "host infrastructure name {name} must remain available"
            );
        }

        for name in [
            "LC_ALL",
            "XDG_RUNTIME_DIR",
            "DBUS_SESSION_BUS_ADDRESS",
            "NIX_PATH",
            "THEGN_PROFILE",
            "THEGN_CONTROL_TOKEN",
            "SSH_AGENT_PID",
            "KUBECONFIG",
        ] {
            assert!(
                scrubbed_credential_vars([name.to_owned()], false).is_empty(),
                "infrastructure or locator name {name} must remain available"
            );
        }

        assert!(scrubbed_credential_vars(["SSH_AUTH_SOCK".to_owned()], true).is_empty());
    }

    #[test]
    fn two_profiles_credential_env_never_share_a_root() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        let personal = dir.path().join("personal");

        for (name, value) in credential_env(&work, None) {
            if let Some(value) = value {
                let value_path = std::path::Path::new(&value);
                assert!(
                    value_path.starts_with(&work),
                    "work profile {name} points outside its root: {value}"
                );
                assert!(
                    !value_path.starts_with(&personal),
                    "work profile {name} points into personal root: {value}"
                );
            }
        }

        for (name, value) in credential_env(&personal, None) {
            if let Some(value) = value {
                let value_path = std::path::Path::new(&value);
                assert!(
                    value_path.starts_with(&personal),
                    "personal profile {name} points outside its root: {value}"
                );
                assert!(
                    !value_path.starts_with(&work),
                    "personal profile {name} points into work root: {value}"
                );
            }
        }
    }

    #[test]
    fn prepare_profile_dirs_fails_closed_when_the_root_cannot_be_created() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("blocked");
        std::fs::write(&blocked, "file").unwrap();
        let error = match prepare_profile_dirs(&blocked, "work") {
            Err(error) => error,
            Ok(()) => panic!("profile directories unexpectedly created below a regular file"),
        };
        assert!(matches!(&error, RerootError::Root { path, .. } if path.starts_with(&blocked)));
        assert!(error.to_string().contains("refusing to start"));
    }

    #[test]
    fn prepare_profile_dirs_creates_every_isolated_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles/work");
        prepare_profile_dirs(dir.path(), "work").unwrap();
        for subdir in ["state", "config/git", "config/gh", "gnupg"] {
            assert!(root.join(subdir).is_dir(), "missing {subdir}");
        }
    }

    #[test]
    fn profile_private_dirs_are_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        prepare_profile_dirs(dir.path(), "work").unwrap();
        for path in [
            dir.path().join("profiles"),
            dir.path().join("profiles/work"),
            dir.path().join("profiles/work/state"),
            dir.path().join("profiles/work/config"),
            dir.path().join("profiles/work/config/git"),
            dir.path().join("profiles/work/config/gh"),
            dir.path().join("profiles/work/gnupg"),
        ] {
            if let Some(mode) = fsperm::mode_bits(&path).unwrap() {
                assert_eq!(mode, 0o700, "{} must be owner-only", path.display());
            }
        }
    }

    #[test]
    fn profile_private_dirs_refuse_a_symlinked_component() {
        let dir = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let linked = dir.path().join("profiles/work/gnupg");
        std::fs::create_dir_all(linked.parent().unwrap()).unwrap();
        if let Err(error) = fsperm::create_symlink(target.path(), &linked, true) {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                // This platform does not permit creating the symlink fixture.
                return;
            }
            panic!("could not create symlink fixture: {error}");
        }
        assert!(matches!(
            prepare_profile_dirs(dir.path(), "work"),
            Err(RerootError::Root { .. })
        ));
        assert!(std::fs::read_dir(target.path()).unwrap().next().is_none());
    }

    #[test]
    fn profile_private_ssh_key_verdict_table() {
        for (is_file, owned, mode, expected_ok) in [
            (true, true, Some(0o600), true),
            (true, true, Some(0o400), true),
            (true, true, None, true),
            (true, true, Some(0o640), false),
            (true, true, Some(0o604), false),
            (true, false, Some(0o600), false),
            (false, true, Some(0o600), false),
        ] {
            assert_eq!(
                ssh_key_verdict(is_file, owned, mode).is_ok(),
                expected_ok,
                "file={is_file} owned={owned} mode={mode:?}"
            );
        }
    }

    #[test]
    fn profile_private_ssh_key_absent_regular_and_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        assert_eq!(profile_ssh_key(&root).unwrap(), None);

        let key = root.join("ssh/id");
        std::fs::create_dir_all(key.parent().unwrap()).unwrap();
        std::fs::write(&key, "private key").unwrap();
        fsperm::restrict_to_owner(&key).unwrap();
        assert_eq!(profile_ssh_key(&root).unwrap(), Some(key.clone()));

        std::fs::remove_file(&key).unwrap();
        std::fs::create_dir(&key).unwrap();
        let error = match profile_ssh_key(&root) {
            Err(error @ RerootError::Key { .. }) => error,
            other => panic!("expected typed key refusal, got {other:?}"),
        };
        assert!(error.to_string().contains("chmod 600"));
    }

    #[test]
    fn profile_private_ssh_key_follows_an_owner_only_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        let target = dir.path().join("outside/id");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, "private key").unwrap();
        fsperm::restrict_to_owner(&target).unwrap();
        let key = root.join("ssh/id");
        std::fs::create_dir_all(key.parent().unwrap()).unwrap();
        if let Err(error) = fsperm::create_symlink(&target, &key, false) {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                // This platform does not permit creating the symlink fixture.
                return;
            }
            panic!("could not create symlink fixture: {error}");
        }
        assert_eq!(profile_ssh_key(&root).unwrap(), Some(key));
    }

    #[test]
    fn profile_private_ssh_key_dangling_symlink_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        let target = dir.path().join("missing/id");
        let key = root.join("ssh/id");
        std::fs::create_dir_all(key.parent().unwrap()).unwrap();
        if let Err(error) = fsperm::create_symlink(&target, &key, false) {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                // This platform does not permit creating the symlink fixture.
                return;
            }
            panic!("could not create symlink fixture: {error}");
        }
        assert!(matches!(
            profile_ssh_key(&root),
            Err(RerootError::Key { .. })
        ));
    }

    #[test]
    fn profile_private_credential_env_pins_only_the_verified_key() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("ssh")).unwrap();
        std::fs::write(root.join("ssh/id"), "unverified key").unwrap();
        assert!(
            credential_env(root, None)
                .into_iter()
                .all(|(name, _)| name != "GIT_SSH_COMMAND")
        );
    }

    #[test]
    fn profile_credential_mounts_are_read_only() {
        let dir = tempfile::tempdir().unwrap();
        for subdir in ["config/git", "config/gh", "gnupg"] {
            std::fs::create_dir_all(dir.path().join(subdir)).unwrap();
        }
        let mounts = cred_mounts_under(dir.path());
        assert_eq!(mounts.len(), 3);
        assert!(mounts.iter().all(|(_, ro)| *ro));
    }

    #[test]
    #[cfg(not(windows))]
    fn singleton_flock_is_exclusive_and_nonblocking() {
        let dir =
            std::env::temp_dir().join(format!("tg-lock-{}-{}", std::process::id(), util::now()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("thegn.lock");
        // First acquisition succeeds; while its guard is held, a second
        // non-blocking attempt is refused (no spin, no block).
        let held = try_lock_nb(&path).unwrap();
        assert!(held.is_some(), "first lock acquires");
        assert!(
            try_lock_nb(&path).unwrap().is_none(),
            "second is refused while held"
        );
        drop(held);
        // Released on drop → acquirable again.
        assert!(try_lock_nb(&path).unwrap().is_some(), "lock frees on drop");
        std::fs::remove_dir_all(&dir).ok(); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn singleton_probe_detects_default_and_named_owners() {
        for name in ["default", "work"] {
            let root = std::env::temp_dir().join(format!(
                "tg-profile-probe-{name}-{}-{}",
                std::process::id(),
                util::now()
            ));
            let paths = ProfilePaths {
                name: name.to_string(),
                root: root.clone(),
            };
            let lock_path = singleton_lock_path_for(&root);
            let owner = try_lock_nb(&lock_path).unwrap().unwrap();
            assert!(
                instance_running_at(&paths),
                "{name} owner must block a source migration"
            );
            drop(owner);
            assert!(
                !instance_running_at(&paths),
                "{name} probe must clear when the owner exits"
            );
            let _ = std::fs::remove_dir_all(&root); // best-effort: test cleanup
        }
    }

    #[test]
    fn singleton_probe_fails_closed_when_lock_state_is_unknown() {
        let root = std::env::temp_dir().join(format!(
            "tg-profile-probe-error-{}-{}",
            std::process::id(),
            util::now()
        ));
        std::fs::write(&root, b"not a directory").unwrap();
        let paths = ProfilePaths {
            name: "default".into(),
            root: root.clone(),
        };
        assert!(instance_running_at(&paths));
        let _ = std::fs::remove_file(&root); // best-effort: test cleanup
    }

    #[test]
    fn singleton_probe_does_not_create_a_missing_lock() {
        let root = std::env::temp_dir().join(format!(
            "tg-profile-probe-missing-{}-{}",
            std::process::id(),
            util::now()
        ));
        let paths = ProfilePaths {
            name: "default".into(),
            root: root.clone(),
        };
        assert!(!instance_running_at(&paths));
        assert!(!root.exists());
    }

    #[test]
    fn migration_guard_blocks_late_compositor_and_matching_session_open() {
        let root = std::env::temp_dir().join(format!(
            "tg-profile-migration-fence-{}-{}",
            std::process::id(),
            util::now()
        ));
        let paths = ProfilePaths {
            name: "default".into(),
            root: root.clone(),
        };
        let guard = acquire_session_migration(&paths, "/worktree").unwrap();

        // These attempts model the deterministic race point immediately after
        // migration's initial owner/session listings: both fences remain held.
        assert!(matches!(
            acquire_singleton_at(&root),
            Singleton::MigrationInProgress
        ));
        assert!(
            acquire_session_open_guard_at(&root, Some("/worktree")).is_err(),
            "matching daemon opens must be refused after the initial listing"
        );
        assert!(
            acquire_session_open_guard_at(&root, Some("/other")).is_ok(),
            "unrelated worktrees are not fenced"
        );

        drop(guard);
        assert!(matches!(
            acquire_singleton_at(&root),
            Singleton::Acquired(_)
        ));
        let first_open = acquire_session_open_guard_at(&root, Some("/worktree")).unwrap();
        assert!(
            acquire_session_open_guard_at(&root, Some("/worktree")).is_ok(),
            "ordinary concurrent opens share the daemon-side fence"
        );
        drop(first_open);
        let _ = std::fs::remove_dir_all(&root); // best-effort: test cleanup
    }

    #[test]
    fn existing_compositor_blocks_migration_after_owner_lock_handoff() {
        let root = std::env::temp_dir().join(format!(
            "tg-profile-owner-fence-{}-{}",
            std::process::id(),
            util::now()
        ));
        let paths = ProfilePaths {
            name: "default".into(),
            root: root.clone(),
        };
        let owner = match acquire_singleton_at(&root) {
            Singleton::Acquired(guard) => guard,
            _ => panic!("fresh compositor must acquire the singleton"),
        };
        let error = acquire_session_migration(&paths, "/worktree")
            .err()
            .expect("live compositor must block migration");
        assert!(error.to_string().contains("interactive instance"));
        drop(owner);
        let _ = std::fs::remove_dir_all(&root); // best-effort: test cleanup
    }

    #[test]
    fn advisory_duplicate_keeps_shared_owner_fence_after_first_owner_exits() {
        let root = std::env::temp_dir().join(format!(
            "tg-profile-duplicate-fence-{}-{}",
            std::process::id(),
            util::now()
        ));
        let paths = ProfilePaths {
            name: "default".into(),
            root: root.clone(),
        };
        let first = match acquire_singleton_at(&root) {
            Singleton::Acquired(guard) => guard,
            _ => panic!("first compositor must acquire the singleton"),
        };
        let duplicate = match acquire_singleton_at(&root) {
            Singleton::AlreadyRunning(guard) => guard,
            _ => panic!("duplicate compositor must retain a shared owner fence"),
        };
        drop(first);
        assert!(
            instance_running_at(&paths),
            "dry-run owner probes see the surviving advisory duplicate"
        );
        assert!(
            acquire_session_migration(&paths, "/worktree").is_err(),
            "the surviving advisory duplicate still blocks migration"
        );
        drop(duplicate);
        let _ = std::fs::remove_dir_all(&root); // best-effort: test cleanup
    }

    #[test]
    fn launch_window_argv_builds_terminal_exec() {
        let argv = launch_window_argv(Some("ghostty"), "/usr/bin/thegn", "work").unwrap();
        assert_eq!(
            argv,
            vec!["ghostty", "-e", "/usr/bin/thegn", "--profile", "work"]
        );
    }

    #[test]
    fn active_defaults_when_unset() {
        // In a test process reroot() is never called → default, in-place root.
        let p = active();
        assert!(p.is_default());
        assert_eq!(p.root, util::thegn_dir());
    }
}
