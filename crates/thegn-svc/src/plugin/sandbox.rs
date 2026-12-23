//! OS containment for plugins that do not opt into `trusted_native`
//! (THE-536C).
//!
//! On Linux every such plugin process runs under bwrap through the Lead's
//! mount plan ([`thegn_core::lead_sandbox`]): the host root is read-only,
//! `$HOME`, thegn's own dirs, the agent harness homes and the runtime and
//! control dirs are hidden behind empty tmpfs mounts, and only the plugin's
//! own directory (read-only), its private state directory (writable) and the
//! paths its `fs:` capabilities name are bound back. The network namespace is
//! private unless the plugin declares `network:any`. The plugin runs in its
//! own PID namespace and session and dies with its launcher, so every child it
//! starts stays inside the sandbox and no host process is reachable.
//!
//! macOS uses a generated Seatbelt (`sandbox-exec`) profile with the same
//! declared-path and network contract. A trusted-native plugin keeps today's
//! unsandboxed launch.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::RwLock;

use thegn_core::lead_sandbox::{self, LeadMountPlan};
use thegn_core::seatbelt_sbpl::{
    Action as SbplAction, Filter as SbplFilter, IpHost, Op as SbplOp, Profile as SbplProfile,
    Rule as SbplRule, render,
};

use super::{LoadedPlugin, PLUGIN_STATE_DIR_ENV, SpecProblem};

/// Capability kind naming a host path the plugin may see:
/// `fs:/abs/path` (read-only) or `fs:rw:/abs/path` (read-write).
pub const FS_CAPABILITY: &str = "fs";
/// Capability kind for network access. Only `network:any` is enforceable:
/// the sandbox can allow or deny the network, not filter destinations.
pub const NETWORK_CAPABILITY: &str = "network";
/// The one enforceable `network:` target.
pub const NETWORK_ANY: &str = "any";
/// Capability kind for host process authority, which the sandbox never grants.
pub const PROCESS_CAPABILITY: &str = "process";
const FS_WRITABLE_PREFIX: &str = "rw:";
/// Capability kinds the host enforces at the protocol (which surfaces,
/// control verbs and host calls a plugin may use, and hidden-tab work); they
/// need nothing from the OS sandbox. Any other kind is refused for a
/// sandboxed plugin, because the sandbox cannot tell what it would allow.
pub const PROTOCOL_CAPABILITIES: &[&str] = &["surface", "control", "host", "background"];

/// The `containment` label of a sandboxed plugin.
pub const CONTAINMENT_BWRAP: &str = "bwrap";
/// The macOS Seatbelt launcher.
pub const SANDBOX_EXEC_PATH: &str = "/usr/bin/sandbox-exec";
/// The `containment` label of a macOS sandboxed plugin.
pub const CONTAINMENT_SANDBOX_EXEC: &str = "sandbox-exec";
/// The `containment` label of an unsandboxed (trusted-native or refused)
/// plugin.
pub const CONTAINMENT_NONE: &str = "none";

/// One host path an `fs:` capability exposes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsGrant {
    pub path: PathBuf,
    pub writable: bool,
}

/// What a plugin's capabilities ask of the sandbox.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SandboxNeeds {
    pub fs: Vec<FsGrant>,
    pub network: bool,
}

/// The plugin sandbox backend on this host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backend {
    /// bwrap is installed and can create namespaces; the absolute binary.
    Bwrap(PathBuf),
    /// macOS Seatbelt launcher; the profile is generated for each plugin.
    SandboxExec(PathBuf),
    /// No usable backend; names the missing piece.
    Missing(String),
}

impl Backend {
    pub fn is_available(&self) -> bool {
        matches!(self, Self::Bwrap(_) | Self::SandboxExec(_))
    }
}

/// Probe the plugin sandbox backend: bwrap on Linux (the same memoized probe
/// the worktree and Lead sandboxes use) or sandbox-exec on macOS.
pub fn detect_backend() -> Backend {
    if cfg!(target_os = "linux") {
        if lead_sandbox::bwrap_available()
            && let Some(path) = thegn_core::util::which_path("bwrap")
        {
            return Backend::Bwrap(PathBuf::from(path));
        }
        return Backend::Missing(
            "bwrap (bubblewrap) is not installed or cannot create namespaces on this host"
                .to_string(),
        );
    }
    if cfg!(target_os = "macos") {
        // The SIP-protected system binary, never a `PATH` lookup: a
        // look-alike earlier on `PATH` would run every plugin unconfined.
        let path = Path::new(SANDBOX_EXEC_PATH);
        return if path.is_file() {
            Backend::SandboxExec(path.to_path_buf())
        } else {
            Backend::Missing(format!("{SANDBOX_EXEC_PATH} is not present"))
        };
    }
    Backend::Missing("this platform has no plugin sandbox backend".to_string())
}

/// Parse one `fs:` capability target.
pub fn parse_fs_target(target: &str) -> Result<FsGrant, String> {
    let (writable, raw) = match target.strip_prefix(FS_WRITABLE_PREFIX) {
        Some(rest) => (true, rest),
        None => (false, target),
    };
    let path = Path::new(raw);
    // `Path::components()` normalizes away interior `.` components, so inspect
    // the spelling too. Parent components remain rejected by the check below.
    let has_dot_component = raw
        .split(|c| c == '/' || (cfg!(windows) && c == '\\'))
        .any(|component| component == "." || component == "..");
    let normal = path.is_absolute()
        && path.components().count() > 1
        && !has_dot_component
        && path
            .components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)));
    if !normal {
        return Err(format!(
            "capability fs:{target} must name an absolute path other than / without . or .. \
             components (prefix rw: for write access)"
        ));
    }
    Ok(FsGrant {
        path: path.to_path_buf(),
        writable,
    })
}

/// What `plugin`'s capabilities ask of the sandbox, or why the sandbox cannot
/// enforce one of them (a per-destination `network:` grant, a `process:`
/// grant, or a kind outside [`PROTOCOL_CAPABILITIES`]).
pub fn sandbox_needs(plugin: &LoadedPlugin) -> Result<SandboxNeeds, String> {
    let mut needs = SandboxNeeds::default();
    for cap in &plugin.spec.manifest.capabilities {
        match cap.kind() {
            FS_CAPABILITY => needs.fs.push(parse_fs_target(cap.target())?),
            NETWORK_CAPABILITY if cap.target() == NETWORK_ANY => needs.network = true,
            NETWORK_CAPABILITY => {
                return Err(format!(
                    "capability {cap} names a network destination, but the plugin sandbox can \
                     only allow or deny all network access (declare network:{NETWORK_ANY})"
                ));
            }
            PROCESS_CAPABILITY => {
                return Err(format!(
                    "capability {cap} asks for host process authority, but the plugin sandbox \
                     keeps every child process inside it"
                ));
            }
            kind if PROTOCOL_CAPABILITIES.contains(&kind) => {}
            _ => {
                return Err(format!(
                    "the plugin sandbox does not know how to enforce capability {cap}"
                ));
            }
        }
    }
    Ok(needs)
}

/// Why a non-trusted, enabled plugin cannot be sandboxed on this host, or
/// `None` when it can.
pub fn unenforceable(plugin: &LoadedPlugin, backend: &Backend) -> Option<String> {
    if let Backend::Missing(why) = backend {
        return Some(format!("the plugin sandbox is unavailable: {why}"));
    }
    sandbox_needs(plugin).err()
}

/// The host paths a plugin mount plan is built from.
#[derive(Debug, Clone, Default)]
pub struct SandboxHost {
    /// `$HOME`: hidden; only the plugin's own paths and `fs:` grants come back.
    pub home: PathBuf,
    /// Runtime and control-socket dirs: hidden, and nothing beneath them is
    /// ever re-exposed.
    pub control: Vec<PathBuf>,
    /// thegn's own config, state, data and cache dirs and the agent harness
    /// homes: hidden; an `fs:` grant may neither reach into nor contain them.
    pub private: Vec<PathBuf>,
    /// Sockets hidden behind `/dev/null`.
    pub masked_files: Vec<PathBuf>,
}

/// Control-socket dirs the host publishes (the daemon socket may be
/// configured outside `$HOME` and the runtime dir).
static PUBLISHED_CONTROL_DIRS: RwLock<Vec<PathBuf>> = RwLock::new(Vec::new());

/// Record the daemon control-socket dirs every later plugin sandbox hides.
pub fn publish_control_dirs(dirs: Vec<PathBuf>) {
    match PUBLISHED_CONTROL_DIRS.write() {
        Ok(mut guard) => *guard = dirs,
        Err(poisoned) => *poisoned.into_inner() = dirs,
    }
}

fn published_control_dirs() -> Vec<PathBuf> {
    match PUBLISHED_CONTROL_DIRS.read() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

fn xdg_dir(var: &str, home: &Path, fallback: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(fallback))
}

impl SandboxHost {
    /// Resolve from this process's environment.
    pub fn current() -> Self {
        let home = thegn_core::util::home();
        let state = thegn_core::util::xdg_state_home();
        let data = xdg_dir("XDG_DATA_HOME", &home, ".local/share");
        let cache = xdg_dir("XDG_CACHE_HOME", &home, ".cache");
        let mut private =
            lead_sandbox::state_masks(&state, &data, &cache, &home, &thegn_core::util::thegn_dir());
        private.push(thegn_core::util::thegn_config_dir());
        let mut control = published_control_dirs();
        if let Some(run) = std::env::var_os("XDG_RUNTIME_DIR").filter(|r| !r.is_empty()) {
            control.push(PathBuf::from(run));
        }
        // The daemon's short runtime-dir candidate, even when
        // `$XDG_RUNTIME_DIR` is unset.
        if cfg!(target_os = "linux")
            && let Ok(meta) = std::fs::metadata("/proc/self")
            && let (Some(uid), _) = super::platform::executable_identity_metadata(&meta)
        {
            control.push(PathBuf::from(format!("/run/user/{uid}")));
        }
        let mut masked_files: Vec<PathBuf> = lead_sandbox::HOST_SOCKETS
            .iter()
            .map(PathBuf::from)
            .collect();
        masked_files.extend(lead_sandbox::state_masked_files(&home));
        Self {
            home,
            control,
            private,
            masked_files,
        }
    }
}

/// The resolved launch of one plugin process.
#[derive(Clone)]
pub struct PluginLaunch {
    pub argv: Vec<String>,
    /// The outer process environment; sandboxed manifest values are applied
    /// only after the sandbox boundary starts.
    pub env: BTreeMap<String, String>,
    pub cwd: Option<PathBuf>,
    /// [`CONTAINMENT_BWRAP`], [`CONTAINMENT_SANDBOX_EXEC`] or [`CONTAINMENT_NONE`].
    pub containment: &'static str,
}

impl std::fmt::Debug for PluginLaunch {
    /// Env values may be resolved secrets: only the keys are shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginLaunch")
            .field("argv", &self.argv)
            .field("env_keys", &self.env.keys().collect::<Vec<_>>())
            .field("cwd", &self.cwd)
            .field("containment", &self.containment)
            .finish()
    }
}

/// Canonicalize an existing path; `None` when it does not exist.
fn existing(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok()
}

/// Resolve the directory entry for `path`, even when its final component is
/// missing or is itself a symlink. The deepest existing parent is canonicalized
/// so missing components below a symlinked parent are checked at their target.
fn protected_entry_path(path: &Path) -> Option<PathBuf> {
    let mut parent = path.parent()?;
    loop {
        if let Some(resolved_parent) = existing(parent) {
            let suffix = path.strip_prefix(parent).ok()?;
            return Some(resolved_parent.join(suffix));
        }
        parent = parent.parent()?;
    }
}

/// Resolve the existing part of a path and append any missing components.
/// This keeps configured masked paths comparable when a socket is created
/// after the sandbox starts, while resolving aliases in existing parents.
fn existing_parent_path(path: &Path) -> Option<PathBuf> {
    let mut missing = Vec::new();
    let mut ancestor = path;
    loop {
        if let Some(mut resolved) = existing(ancestor) {
            for component in missing.iter().rev() {
                resolved.push(component);
            }
            return Some(resolved);
        }
        missing.push(ancestor.file_name()?.to_os_string());
        ancestor = ancestor.parent()?;
    }
}

fn existing_dirs(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = paths
        .iter()
        .filter(|p| p.is_absolute() && p.is_dir())
        .filter_map(|p| existing(p.as_path()))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// `a` and `b` are the same path or one contains the other.
fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

struct HiddenRoot {
    path: PathBuf,
    config_exemption: bool,
}

/// The paths to bind for `given`: its canonical target and, when it differs
/// and lies under one of the sandbox's tmpfs mounts (`tmpfs_roots`), the path
/// as configured, so a symlinked `$HOME` or profile path still resolves
/// inside, where bwrap creates the mount point in the tmpfs. bwrap refuses
/// to mount onto a symlink, so a configured path elsewhere (a host symlink on
/// the read-only root) is never a bind target; it resolves to the canonical
/// bind there.
fn bind_paths(given: &Path, canonical: PathBuf, tmpfs_roots: &[PathBuf]) -> Vec<PathBuf> {
    let under_tmpfs = tmpfs_roots.iter().any(|root| given.starts_with(root));
    let mut out = vec![canonical];
    if given.is_absolute() && given != out[0] && under_tmpfs {
        out.push(given.to_path_buf());
    }
    out
}

/// Build the bwrap mount plan for one plugin. `own` are the plugin's own
/// paths (its directory or cwd and its program), bound read-only; `state_dir`
/// is its private writable directory; `chdir` is where it starts. Every
/// candidate bind destination is checked against the canonical and configured
/// spellings of hidden paths.
pub fn mount_plan(
    host: &SandboxHost,
    needs: &SandboxNeeds,
    own: &[PathBuf],
    state_dir: &Path,
    chdir: &Path,
) -> Result<LeadMountPlan, String> {
    mount_plan_with_plugin_dir(host, needs, own, &[], state_dir, chdir, None)
}

fn mount_plan_with_plugin_dir(
    host: &SandboxHost,
    needs: &SandboxNeeds,
    own: &[PathBuf],
    checked_own: &[PathBuf],
    state_dir: &Path,
    chdir: &Path,
    plugin_dir: Option<&Path>,
) -> Result<LeadMountPlan, String> {
    mount_plan_with_plugin_dir_and_config_and_checks(
        host,
        needs,
        own,
        checked_own,
        state_dir,
        chdir,
        plugin_dir,
        &thegn_core::util::thegn_config_dir(),
    )
}

#[cfg(test)]
fn mount_plan_with_plugin_dir_and_config(
    host: &SandboxHost,
    needs: &SandboxNeeds,
    own: &[PathBuf],
    state_dir: &Path,
    chdir: &Path,
    plugin_dir: Option<&Path>,
    configured_config_dir: &Path,
) -> Result<LeadMountPlan, String> {
    mount_plan_with_plugin_dir_and_config_and_checks(
        host,
        needs,
        own,
        &[],
        state_dir,
        chdir,
        plugin_dir,
        configured_config_dir,
    )
}

#[allow(clippy::too_many_arguments)]
fn mount_plan_with_plugin_dir_and_config_and_checks(
    host: &SandboxHost,
    needs: &SandboxNeeds,
    own: &[PathBuf],
    checked_own: &[PathBuf],
    state_dir: &Path,
    chdir: &Path,
    plugin_dir: Option<&Path>,
    configured_config_dir: &Path,
) -> Result<LeadMountPlan, String> {
    let home = match existing(&host.home) {
        Some(home) if home.parent().is_some() => home,
        _ => {
            return Err(format!(
                "the plugin sandbox cannot locate a home directory to hide ({})",
                host.home.display()
            ));
        }
    };
    let control = existing_dirs(&host.control);
    let private = existing_dirs(&host.private);
    let masked_files: Vec<PathBuf> = host
        .masked_files
        .iter()
        .flat_map(|configured| {
            let mut spellings = Vec::new();
            if configured.is_absolute() {
                spellings.push(configured.clone());
            }
            if let Some(entry) = protected_entry_path(configured) {
                spellings.push(entry);
            }
            if let Some(resolved) = existing_parent_path(configured) {
                spellings.push(resolved);
            }
            if let Some(target) = existing(configured) {
                spellings.push(target);
            }
            spellings
        })
        .collect();
    let mut tmpfs_roots = vec![PathBuf::from("/tmp"), host.home.clone(), home.clone()];
    tmpfs_roots.extend(host.control.iter().chain(&host.private).cloned());
    tmpfs_roots.extend(control.iter().chain(&private).cloned());

    // Directory plugins are stored directly below the otherwise-private
    // config/plugins dir. A redirected plugins root must not grant an
    // exception elsewhere in the private config tree.
    let config_dir = existing(configured_config_dir);
    let plugin_root = config_dir.as_ref().and_then(|config| {
        existing(&config.join("plugins")).filter(|root| {
            root.parent() == Some(config.as_path())
                && root.file_name().is_some_and(|name| {
                    name == std::ffi::OsStr::new("plugins")
                })
        })
    });
    let plugin_dir = plugin_dir
        .and_then(existing)
        .filter(|dir| {
            plugin_root
                .as_ref()
                .is_some_and(|root| dir.parent() == Some(root.as_path()))
        });
    let is_config_root = |configured: &Path| -> bool {
        let Some(config) = config_dir.as_ref() else {
            return false;
        };
        configured == configured_config_dir
            || existing(configured).as_ref() == Some(config)
            || protected_entry_path(configured).as_ref() == Some(config)
    };
    let mut hidden_roots: Vec<HiddenRoot> = Vec::new();
    for path in &control {
        hidden_roots.push(HiddenRoot {
            path: path.clone(),
            config_exemption: false,
        });
    }
    for path in &private {
        hidden_roots.push(HiddenRoot {
            path: path.clone(),
            config_exemption: config_dir.as_ref().is_some_and(|config| path == config),
        });
    }
    for configured in host.control.iter().filter(|path| path.is_absolute()) {
        let mut spellings = vec![configured.clone()];
        if let Some(entry) = protected_entry_path(configured) {
            spellings.push(entry);
        }
        if let Some(target) = existing(configured) {
            spellings.push(target);
        }
        for path in spellings {
            hidden_roots.push(HiddenRoot {
                path,
                config_exemption: false,
            });
        }
    }
    for configured in host.private.iter().filter(|path| path.is_absolute()) {
        let config_exemption = is_config_root(configured);
        let mut spellings = vec![configured.clone()];
        if let Some(entry) = protected_entry_path(configured) {
            spellings.push(entry);
        }
        if let Some(target) = existing(configured) {
            spellings.push(target);
        }
        for path in spellings {
            hidden_roots.push(HiddenRoot {
                path,
                config_exemption,
            });
        }
    }

    let checked_destinations = |given: &Path| -> Result<Vec<PathBuf>, String> {
        let Some(path) = existing(given) else {
            return Err(format!("plugin path {} does not exist", given.display()));
        };
        let destinations = bind_paths(given, path, &tmpfs_roots);
        let inside_plugin_dir = |dest: &Path| -> bool {
            plugin_dir.as_ref().is_some_and(|dir| {
                existing(dest).is_some_and(|target| target.starts_with(dir))
            })
        };
        let hidden = hidden_roots
            .iter()
            .find(|root| {
                destinations.iter().any(|dest| {
                    overlaps(dest, &root.path)
                        && !(root.config_exemption && inside_plugin_dir(dest))
                })
            })
            .map(|root| root.path.as_path())
            .or_else(|| {
                masked_files
                    .iter()
                    .find(|masked| {
                        destinations
                            .iter()
                            .any(|dest| overlaps(dest, masked))
                    })
                    .map(PathBuf::as_path)
            })
            .or_else(|| {
                destinations
                    .iter()
                    .any(|dest| home.starts_with(dest))
                    .then_some(home.as_path())
            });
        if let Some(hidden) = hidden {
            return Err(format!(
                "plugin path {} would expose {}, which the plugin sandbox hides",
                given.display(),
                hidden.display()
            ));
        }
        Ok(destinations)
    };
    let mut readable: Vec<PathBuf> = Vec::new();
    for given in own {
        readable.extend(checked_destinations(given)?);
    }
    for given in checked_own {
        checked_destinations(given)?;
    }
    let Some(state) = existing(state_dir) else {
        return Err(format!(
            "plugin state directory {} does not exist",
            state_dir.display()
        ));
    };
    let mut writable = bind_paths(state_dir, state, &tmpfs_roots);
    for grant in &needs.fs {
        let Some(path) = existing(&grant.path) else {
            return Err(format!(
                "capability fs: path {} does not exist",
                grant.path.display()
            ));
        };
        let hidden = hidden_roots
            .iter()
            .find(|root| overlaps(&path, &root.path) || overlaps(&grant.path, &root.path))
            .map(|root| root.path.as_path())
            .or_else(|| home.starts_with(&path).then_some(home.as_path()))
            .or_else(|| {
                masked_files
                    .iter()
                    .find(|masked| overlaps(&path, masked) || overlaps(&grant.path, masked))
                    .map(PathBuf::as_path)
            });
        if let Some(hidden) = hidden {
            return Err(format!(
                "capability fs: path {} would expose {}, which the plugin sandbox always hides",
                grant.path.display(),
                hidden.display()
            ));
        }
        let paths = bind_paths(&grant.path, path, &tmpfs_roots);
        if grant.writable {
            writable.extend(paths);
        } else {
            readable.extend(paths);
        }
    }
    readable.sort();
    readable.dedup();
    writable.sort();
    writable.dedup();
    let mut state_masked = vec![home];
    state_masked.extend(private);
    Ok(LeadMountPlan {
        writable,
        masked: control,
        state_masked,
        masked_files: host
            .masked_files
            .iter()
            .filter(|p| std::fs::symlink_metadata(p).is_ok_and(|m| !m.is_dir()))
            .cloned()
            .collect(),
        readable,
        file_binds: Vec::new(),
        chdir: chdir.to_path_buf(),
        // `--new-session` puts the plugin outside the launcher's process
        // group, so the host's group kill reaches only bwrap; dying with it
        // takes the whole PID namespace down. The parent death signal is
        // keyed to the forking thread: one-shots fork on a thread that waits
        // for the run, residents on the plugin host's scheduler or respawn
        // worker, which live until the host stops.
        die_with_parent: true,
        sandbox_ids: None,
        unset_env: Vec::new(),
        set_env: Vec::new(),
        isolate_net: !needs.network,
        new_session: true,
    })
}

/// The bwrap argv for `plan`, launched through the probed absolute binary.
pub fn wrap_argv(
    bwrap: &Path,
    plan: &LeadMountPlan,
    inner: &[String],
) -> Result<Vec<String>, String> {
    let mut argv = lead_sandbox::bwrap_argv(plan, inner)?;
    argv[0] = bwrap.display().to_string();
    Ok(argv)
}

/// Read-only, executable system paths of a macOS plugin sandbox: what a
/// process needs to start (libraries, the dyld cache, cryptexes) and the
/// SIP-protected system and package-manager binaries a script plugin runs.
/// The Linux sandbox shows the whole host read-only; macOS shows only these,
/// none of which holds user data. `/System/Volumes` as a whole is never
/// listed: the writable Data volume, user homes included, lives under it.
pub const SANDBOX_EXEC_SYSTEM_PATHS: &[&str] = &[
    "/bin",
    "/sbin",
    "/usr/bin",
    "/usr/sbin",
    "/usr/lib",
    "/usr/libexec",
    "/usr/share",
    "/usr/local",
    "/opt/homebrew",
    "/nix/store",
    "/System/Library",
    "/System/Cryptexes/OS",
    "/System/Volumes/Preboot/Cryptexes/OS",
    "/private/var/db/dyld",
];

/// Generate the Seatbelt (`sandbox-exec`) profile of one plugin from its
/// already-validated mount plan paths: `readable` (its own paths and `fs:`
/// grants) may be read and executed, `writable` (its state directory and
/// `fs:rw:` grants) also written; everything else outside
/// [`SANDBOX_EXEC_SYSTEM_PATHS`] is denied, and so is the network unless
/// `network`.
///
/// Pure, so the profile policy is tested on every build platform.
pub fn sandbox_exec_profile(
    readable: &[PathBuf],
    writable: &[PathBuf],
    network: bool,
) -> Result<String, String> {
    // Seatbelt matches the symlink-resolved path (`/var` is `/private/var`
    // on macOS), so every grant also lists its canonical form.
    let with_canonical = |paths: &[PathBuf]| -> Vec<PathBuf> {
        paths
            .iter()
            .flat_map(|path| [Some(path.clone()), path.canonicalize().ok()])
            .flatten()
            .collect()
    };
    let readable = with_canonical(readable);
    let writable = with_canonical(writable);
    let mut granted: Vec<PathBuf> = SANDBOX_EXEC_SYSTEM_PATHS
        .iter()
        .map(PathBuf::from)
        .chain(readable)
        .chain(writable.iter().cloned())
        .collect();
    granted.sort();
    granted.dedup();
    let mut writable = writable;
    writable.sort();
    writable.dedup();
    let mut profile = SbplProfile::default();
    let mut push_rule = |ops: Vec<SbplOp>, filters: Vec<SbplFilter>| {
        profile.rules.push(SbplRule {
            action: SbplAction::Allow,
            ops,
            filters,
            tagged: false,
        });
    };
    push_rule(vec![SbplOp::ProcessFork], Vec::new());
    push_rule(vec![SbplOp::Signal], vec![SbplFilter::TargetSameSandbox]);
    push_rule(
        vec![SbplOp::ProcessInfoAll],
        vec![SbplFilter::TargetSameSandbox],
    );
    push_rule(vec![SbplOp::SysctlRead], Vec::new());
    push_rule(
        vec![SbplOp::FileReadAll, SbplOp::FileWriteData],
        ["/dev/null", "/dev/zero"]
            .into_iter()
            .map(|path| SbplFilter::Literal(path.to_owned()))
            .collect(),
    );
    push_rule(
        vec![SbplOp::FileReadAll],
        ["/", "/dev/random", "/dev/urandom", "/private/var/select/sh"]
            .into_iter()
            .map(|path| SbplFilter::Literal(path.to_owned()))
            .collect(),
    );
    push_rule(
        vec![
            SbplOp::FileReadAll,
            SbplOp::FileMapExecutable,
            SbplOp::ProcessExec,
        ],
        granted
            .iter()
            .map(|path| {
                path.to_str()
                    .map(|s| SbplFilter::Subpath(s.to_owned()))
                    .ok_or_else(|| {
                        format!("plugin sandbox path is not valid UTF-8: {}", path.display())
                    })
            })
            .collect::<Result<Vec<_>, _>>()?,
    );
    if !writable.is_empty() {
        push_rule(
            vec![SbplOp::FileWriteAll],
            writable
                .iter()
                .map(|path| {
                    path.to_str()
                        .map(|s| SbplFilter::Subpath(s.to_owned()))
                        .ok_or_else(|| {
                            format!("plugin sandbox path is not valid UTF-8: {}", path.display())
                        })
                })
                .collect::<Result<Vec<_>, _>>()?,
        );
    }
    if network {
        push_rule(
            vec![SbplOp::NetworkOutbound],
            vec![SbplFilter::RemoteIp(IpHost::Any)],
        );
        push_rule(
            vec![SbplOp::NetworkInbound],
            vec![SbplFilter::LocalIp(IpHost::Any)],
        );
        push_rule(
            vec![SbplOp::NetworkBind],
            vec![SbplFilter::LocalIp(IpHost::Any)],
        );
        push_rule(vec![SbplOp::SystemSocket], Vec::new());
        push_rule(
            vec![SbplOp::NetworkOutbound],
            vec![SbplFilter::Literal(
                "/private/var/run/mDNSResponder".to_owned(),
            )],
        );
        push_rule(
            vec![SbplOp::MachLookup],
            vec![SbplFilter::GlobalName("com.apple.dnssd.service".to_owned())],
        );
    }
    render(&profile).map_err(|error| error.to_string())
}

/// The `sandbox-exec` argv: the profile inline and the plugin program by
/// absolute path (`program`, when it resolved), so the launcher never has to
/// search `PATH` from inside the sandbox.
fn sandbox_exec_argv(
    executable: &Path,
    profile: &str,
    program: Option<&Path>,
    env: &BTreeMap<String, String>,
    inner: &[String],
) -> Vec<String> {
    let mut argv = vec![
        executable.display().to_string(),
        "-p".to_string(),
        profile.to_string(),
    ];
    argv.extend(inner_env_command(
        env,
        program.map_or_else(
            || inner.first().cloned(),
            |path| Some(path.display().to_string()),
        ),
        inner.get(1..).unwrap_or_default(),
    ));
    argv
}

/// Start a small shell inside the sandbox to apply manifest values after
/// containment. Values are passed as positional data and exported without
/// shell evaluation; the command path and arguments follow a separate marker.
fn inner_env_command(
    env: &BTreeMap<String, String>,
    program: Option<String>,
    args: &[String],
) -> Vec<String> {
    let mut command = vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        concat!(
            "count=$1; shift; while [ \"$count\" -gt 0 ]; do export \"$1\"; ",
            "shift; count=$((count - 1)); done; shift; exec \"$@\""
        )
        .to_string(),
        "plugin-env".to_string(),
        env.len().to_string(),
    ];
    command.extend(env.iter().map(|(key, value)| format!("{key}={value}")));
    command.push("--".to_string());
    if let Some(program) = program {
        command.push(program);
        command.extend(args.iter().cloned());
    }
    command
}

/// The plugin program as an absolute path: as given when it contains a `/`
/// (relative to the effective cwd), otherwise resolved on `PATH`.
fn resolve_program(plugin: &LoadedPlugin, cwd: Option<&Path>) -> Option<PathBuf> {
    let program = plugin.spec.command.first()?;
    let candidate = PathBuf::from(program);
    if program.contains('/') {
        if candidate.is_absolute() {
            Some(candidate)
        } else {
            cwd.map(|cwd| {
                let base = if cwd.is_absolute() {
                    cwd.to_path_buf()
                } else {
                    std::path::absolute(cwd).unwrap_or_else(|_| cwd.to_path_buf())
                };
                base.join(candidate)
            })
        }
    } else {
        thegn_core::util::which_path(program).map(PathBuf::from)
    }
}

/// The plugin's own paths: its directory, an absolute effective cwd, and its
/// program when that is a path or resolves on `PATH`.
fn own_paths(plugin: &LoadedPlugin, cwd: Option<&Path>) -> Vec<PathBuf> {
    let mut own = Vec::new();
    if let Some(dir) = &plugin.dir {
        own.push(dir.clone());
    }
    if let Some(cwd) = cwd.filter(|cwd| cwd.is_absolute()) {
        own.push(cwd.to_path_buf());
    }
    if let Some(path) = resolve_program(plugin, cwd) {
        own.push(path);
    }
    own
}

/// Resolve the plugin's effective cwd against the host working directory for
/// bwrap's mount plan, sandbox-exec's launch cwd and relative-cwd checks.
/// Relative paths follow the loader's command check and unsandboxed spawn;
/// bwrap callers canonicalize existing directories for the mount plan.
fn absolute_cwd(plugin: &LoadedPlugin) -> Option<PathBuf> {
    let cwd = plugin.effective_cwd()?;
    if cwd.is_absolute() {
        return Some(cwd);
    }
    std::path::absolute(&cwd).ok().or(Some(cwd))
}

/// Resolve a plugin's launch: its environment and private state directory
/// ([`super::resolve_launch_env`]) and, unless it is `trusted_native`, the
/// sandboxed argv. Refuses (never falls back to an unsandboxed launch) when
/// the backend is missing or a capability cannot be enforced.
pub fn resolve_launch(
    plugin: &LoadedPlugin,
    state_anchor: &Path,
) -> Result<PluginLaunch, SpecProblem> {
    resolve_launch_in(
        plugin,
        state_anchor,
        &detect_backend(),
        &SandboxHost::current(),
    )
}

/// [`resolve_launch`] with the backend and host paths injected.
pub fn resolve_launch_in(
    plugin: &LoadedPlugin,
    state_anchor: &Path,
    backend: &Backend,
    host: &SandboxHost,
) -> Result<PluginLaunch, SpecProblem> {
    if let Some(problem) = super::loader::directory_cwd_problem(plugin) {
        return Err(SpecProblem {
            plugin: plugin.spec.manifest.id.as_str().to_string(),
            problem: format!("refused: {problem}; plugin not started"),
            rejection_kind: None,
        });
    }
    let env = super::resolve_launch_env(plugin, state_anchor)?;
    let cwd = plugin.effective_cwd();
    if plugin.spec.trusted_native {
        return Ok(PluginLaunch {
            argv: plugin.spec.command.clone(),
            env,
            cwd,
            containment: CONTAINMENT_NONE,
        });
    }
    let bwrap_cwd = if matches!(backend, Backend::Bwrap(_)) {
        absolute_cwd(plugin).map(|cwd| std::fs::canonicalize(&cwd).unwrap_or(cwd))
    } else {
        None
    };
    let resolved_cwd = bwrap_cwd.as_ref().or(cwd.as_ref());
    let refuse = |why: String| SpecProblem {
        plugin: plugin.spec.manifest.id.as_str().to_string(),
        problem: format!(
            "refused: {why}; plugin not started (set trusted_native = true in its [[plugins]] \
             entry to run it unsandboxed with your full user authority)"
        ),
        rejection_kind: None,
    };
    if let Some(dir) = &cwd
        && !dir.is_dir()
    {
        return Err(refuse(format!(
            "working directory {} does not exist",
            dir.display()
        )));
    }
    let launcher = match backend {
        Backend::Bwrap(path) | Backend::SandboxExec(path) => path,
        Backend::Missing(why) => {
            return Err(refuse(format!("the plugin sandbox is unavailable: {why}")));
        }
    };
    let needs = sandbox_needs(plugin).map_err(refuse)?;
    let state_dir = env
        .get(PLUGIN_STATE_DIR_ENV)
        .map(PathBuf::from)
        .ok_or_else(|| refuse("the plugin state directory was not resolved".to_string()))?;
    let chdir = resolved_cwd
        .cloned()
        .filter(|dir| dir.is_absolute() && dir.is_dir())
        .unwrap_or_else(|| state_dir.clone());
    let checked_own: Vec<PathBuf> = if matches!(backend, Backend::SandboxExec(_))
        && cwd.as_ref().is_some_and(|cwd| cwd.is_relative())
    {
        absolute_cwd(plugin).into_iter().collect()
    } else {
        Vec::new()
    };
    let mut plan = mount_plan_with_plugin_dir(
        host,
        &needs,
        &own_paths(plugin, resolved_cwd.map(PathBuf::as_path)),
        &checked_own,
        &state_dir,
        &chdir,
        plugin.dir.as_deref(),
    )
    .map_err(refuse)?;
    // These names are deliberately removed from plugin environments by the
    // spawn sites. Do not let a manifest reintroduce them inside the sandbox.
    let mut scrubbed = thegn_core::util::GIT_ENV_VARS.to_vec();
    scrubbed.push("SSH_AUTH_SOCK");
    plan.unset_env = scrubbed.iter().map(|name| (*name).to_string()).collect();
    let inner_env: BTreeMap<String, String> = env
        .iter()
        .filter(|(key, _)| !scrubbed.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let inner = inner_env_command(
        &inner_env,
        plugin.spec.command.first().cloned(),
        &plugin.spec.command[1..],
    );
    let (argv, containment) = match backend {
        Backend::Bwrap(_) => (
            wrap_argv(launcher, &plan, &inner).map_err(refuse)?,
            CONTAINMENT_BWRAP,
        ),
        Backend::SandboxExec(_) => (
            sandbox_exec_argv(
                launcher,
                &sandbox_exec_profile(&plan.readable, &plan.writable, needs.network)
                    .map_err(refuse)?,
                resolve_program(plugin, cwd.as_deref()).as_deref(),
                &inner_env,
                &plugin.spec.command,
            ),
            CONTAINMENT_SANDBOX_EXEC,
        ),
        Backend::Missing(_) => unreachable!("missing backend returned above"),
    };
    let launch_cwd = if matches!(backend, Backend::SandboxExec(_)) {
        absolute_cwd(plugin).or(Some(chdir))
    } else {
        bwrap_cwd
    };
    Ok(PluginLaunch {
        argv,
        // Manifest variables belong to the inner process. Applying them to
        // bwrap or sandbox-exec would let loader variables affect the host
        // launcher before containment starts.
        env: BTreeMap::new(),
        cwd: launch_cwd,
        containment,
    })
}

#[cfg(test)]
#[path = "sandbox_tests.rs"]
mod tests;
