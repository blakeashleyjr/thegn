//! Shared test-only synchronization for tests that read or mutate process-global
//! environment state.
//!
//! Some tests read the process environment (`std::env::var`) inside the code
//! under test — e.g. [`crate::sandbox::enter_argv`] omits an env pair from the
//! world-readable `--setenv` argv when its value matches the launcher's own env.
//! Such a test is fragile if it assumes a *clean* ambient environment: running
//! `cargo test` inside a live thegn bwrap sandbox leaks `THEGN_SANDBOX=1`
//! into the runner and flips the outcome. The fix is to control the ambient var
//! explicitly. The process environment is global, so tests that mutate it must
//! serialize on a single crate-wide lock — a per-module `static` would be two
//! mutexes over one resource and would not serialize across modules.
//!
//! [`EnvGuard`] takes the lock, sets or unsets one or more env vars, and
//! **restores their prior values on drop** — even on an early return or panic.
//! A test that mutates an env var but forgets to restore it leaks process-global
//! state into every test that runs afterward; the guard makes that impossible.

use crate::sandbox_backend::HostOs;
use std::path::{Path, PathBuf};

#[cfg(any(test, feature = "test-utils"))]
pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// State roots inherited by this test process before any test mutates its
/// environment. These roots stay protected even when a test changes `HOME` or
/// `XDG_STATE_HOME` to point somewhere else.
#[cfg(any(test, feature = "test-utils"))]
pub fn ambient_state_roots() -> &'static [std::path::PathBuf] {
    static ROOTS: std::sync::OnceLock<Vec<std::path::PathBuf>> = std::sync::OnceLock::new();
    ROOTS.get_or_init(|| {
        ambient_roots_from(
            std::env::var_os("HOME").as_deref(),
            std::env::var_os("XDG_STATE_HOME").as_deref(),
            std::env::var_os("NEXTEST").is_some(),
            &std::env::temp_dir(),
            std::env::var_os(crate::util::THEGN_STATE_DIR_ENV).as_deref(),
        )
    })
}

#[cfg(any(test, feature = "test-utils"))]
fn ambient_roots_from(
    home: Option<&std::ffi::OsStr>,
    state_home: Option<&std::ffi::OsStr>,
    nextest: bool,
    temp: &std::path::Path,
    owned_state: Option<&std::ffi::OsStr>,
) -> Vec<std::path::PathBuf> {
    let mut roots = Vec::new();
    // An instance-owned root (`THEGN_STATE_DIR`) outranks XDG, so it is the live
    // state a test could reach from a selected dev shell (THE-4034).
    if let Some(owned) = owned_state.filter(|value| !value.is_empty()) {
        let owned = std::path::PathBuf::from(owned);
        if !owned.starts_with(temp) {
            roots.push(owned);
        }
    }
    if let Some(home) = home.filter(|value| !value.is_empty()) {
        roots.push(std::path::PathBuf::from(home).join(".local/state"));
    }

    if !nextest && let Some(state_home) = state_home.filter(|value| !value.is_empty()) {
        let state_home = std::path::PathBuf::from(state_home);
        if !state_home.starts_with(temp) {
            roots.push(state_home);
        }
    }
    roots
}

/// Whether a state write would target the current HOME-derived root or one of
/// the roots inherited before test environment mutation began.
#[cfg(any(test, feature = "test-utils"))]
pub fn is_real_state_path(
    path: &std::path::Path,
    dynamic_home: &std::path::Path,
    ambient: &[std::path::PathBuf],
) -> bool {
    path.starts_with(dynamic_home.join(".local/state"))
        || ambient.iter().any(|root| path.starts_with(root))
}

/// RAII guard that serializes on `ENV_LOCK`, mutates one or more process env
/// vars, and restores their previous values (or unsets them) when dropped.
///
/// ```ignore
/// let _env = crate::testenv::EnvGuard::unset(&["THEGN_SANDBOX"]);
/// // ... `THEGN_SANDBOX` is guaranteed absent and exclusive until `_env` drops ...
/// ```
#[cfg(any(test, feature = "test-utils"))]
pub struct EnvGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    restore: Vec<(String, Option<std::ffi::OsString>)>,
}

#[cfg(any(test, feature = "test-utils"))]
impl EnvGuard {
    /// Set each `(key, value)`, snapshotting prior values for restore on drop.
    pub fn set(vars: &[(&str, &str)]) -> Self {
        Self::mutate(vars.iter().map(|(k, v)| ((*k).to_string(), Some(*v))))
    }

    /// Set environment values that may contain non-UTF-8 bytes, snapshotting
    /// prior values for restore on drop. Use for path-resolution regressions.
    pub fn set_os(vars: &[(&str, &std::ffi::OsStr)]) -> Self {
        let ops: Vec<_> = vars
            .iter()
            .map(|(key, value)| ((*key).to_string(), Some((*value).to_os_string())))
            .collect();
        Self::mutate_locked(move || ops)
    }

    /// Put `bin_dir` first on PATH while holding the environment lock before
    /// reading the inherited PATH. `vars` are changed under the same guard.
    pub fn prepend_path_and_set(bin_dir: &Path, vars: &[(&str, &str)]) -> Self {
        let bin_dir = bin_dir.to_path_buf();
        let vars: Vec<_> = vars
            .iter()
            .map(|(key, value)| ((*key).to_string(), Some(std::ffi::OsString::from(*value))))
            .collect();
        Self::mutate_locked(move || {
            let inherited = std::env::var_os("PATH").unwrap_or_default();
            let mut ops = vec![(
                "PATH".to_string(),
                Some(prepended_path(bin_dir, &inherited)),
            )];
            ops.extend(vars);
            ops
        })
    }

    /// Remove each `key` from the environment, snapshotting prior values for
    /// restore on drop.
    pub fn unset(keys: &[&str]) -> Self {
        Self::mutate(keys.iter().map(|k| ((*k).to_string(), None)))
    }

    /// Put a fake `gh` first on `PATH` that answers the authenticated-account
    /// probe with `account` and returns `[]` for everything else, so a test
    /// never reaches the real provider CLI. `bin_dir` must outlive the guard.
    ///
    /// The account is shell-quoted into the script, so any text (quotes
    /// included) round-trips verbatim without relying on utilities from `PATH`.
    /// The new `PATH` is built from the value seen under `ENV_LOCK`.
    pub fn fake_gh_account(bin_dir: &Path, account: &str) -> Self {
        Self::fake_gh_account_with_path_read_hook(bin_dir, account, || {})
    }

    fn fake_gh_account_with_path_read_hook(
        bin_dir: &Path,
        account: &str,
        path_read_hook: impl FnOnce(),
    ) -> Self {
        let gh = bin_dir.join("gh");
        let quoted_account = account.replace('\'', "'\\''");
        let script = format!(
            "#!/bin/sh\n\
             case \" $* \" in *\" api user \"*|*\" api \"*\"/user \"*) printf '%s\\n' '{quoted_account}' ;; \\
             *) printf '[]\\n' ;; esac\n"
        );
        std::fs::write(&gh, script).expect("write fake gh");
        crate::fsperm::make_executable_for_test(&gh).expect("make fake gh executable");
        let bin_dir = bin_dir.to_path_buf();
        Self::mutate_locked(move || {
            path_read_hook();
            let inherited = std::env::var_os("PATH").unwrap_or_default();
            vec![(
                "PATH".to_string(),
                Some(prepended_path(bin_dir, &inherited)),
            )]
        })
    }

    /// Mixed set/unset in one guard (`Some` sets, `None` unsets). Use this
    /// instead of stacking two guards — `ENV_LOCK` is not reentrant.
    pub fn mutate_pairs(vars: &[(&str, Option<&str>)]) -> Self {
        Self::mutate(vars.iter().map(|(k, v)| ((*k).to_string(), *v)))
    }

    fn mutate<'a>(ops: impl Iterator<Item = (String, Option<&'a str>)>) -> Self {
        let ops: Vec<_> = ops
            .map(|(k, v)| (k, v.map(std::ffi::OsString::from)))
            .collect();
        Self::mutate_locked(move || ops)
    }

    /// Take `ENV_LOCK`, then compute and apply the changes. Values derived
    /// from the current environment must be read inside `ops`, or another
    /// test's transient value can be captured before the lock is held.
    fn mutate_locked(ops: impl FnOnce() -> Vec<(String, Option<std::ffi::OsString>)>) -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ambient_roots = ambient_state_roots();
        // Build the guard before the first mutation: `set_var` panics on a
        // malformed key or value, and the unwind must still restore every
        // variable this guard already changed.
        let mut guard = Self {
            _lock: lock,
            restore: Vec::new(),
        };
        for (k, new) in ops() {
            let previous = std::env::var_os(&k);
            // SAFETY: the guard holds ENV_LOCK for its whole lifetime, so no
            // other ENV_LOCK-respecting test reads/writes the env concurrently.
            unsafe {
                match new {
                    Some(v) => std::env::set_var(&k, v),
                    None => std::env::remove_var(&k),
                }
            }
            guard.restore.push((k, previous));
        }
        guard
    }
}

/// `dir` followed by the entries of `inherited`, joined with the platform's
/// separator so non-UTF-8 entries survive. An empty inherited PATH adds no
/// entry: `split_paths("")` yields one empty path, which a shell reads as the
/// current directory.
#[cfg(any(test, feature = "test-utils"))]
fn prepended_path(dir: PathBuf, inherited: &std::ffi::OsStr) -> std::ffi::OsString {
    let rest = (!inherited.is_empty())
        .then(|| std::env::split_paths(inherited))
        .into_iter()
        .flatten();
    std::env::join_paths(std::iter::once(dir).chain(rest))
        .expect("prepended bin dir is a valid PATH entry")
}

#[cfg(any(test, feature = "test-utils"))]
impl Drop for EnvGuard {
    fn drop(&mut self) {
        // Undo in reverse: when a key appears more than once (for example an
        // `IsolatedState::with_env` extra that names a state variable), only
        // its first snapshot holds the pre-guard value, so it must be
        // restored last.
        for (k, prev) in self.restore.drain(..).rev() {
            // SAFETY: ENV_LOCK is still held until this guard finishes dropping.
            unsafe {
                match prev {
                    Some(v) => std::env::set_var(&k, v),
                    None => std::env::remove_var(&k),
                }
            }
        }
    }
}

/// A temporary directory reached through a symlink, for path tests that need
/// the spelling supplied by a caller to differ from the kernel's resolved path.
#[cfg(any(test, feature = "test-utils"))]
pub struct SymlinkedTempDir {
    _temp: tempfile::TempDir,
    link: PathBuf,
    real: PathBuf,
}

#[cfg(any(test, feature = "test-utils"))]
impl SymlinkedTempDir {
    pub fn path(&self) -> &Path {
        &self.link
    }

    pub fn real_path(&self) -> &Path {
        &self.real
    }
}

#[cfg(any(test, feature = "test-utils"))]
pub fn symlinked_tempdir() -> SymlinkedTempDir {
    let temp = tempfile::tempdir().expect("temporary symlink fixture");
    let real = temp.path().join("real");
    std::fs::create_dir(&real).expect("create real fixture directory");
    let link = if cfg!(unix) {
        let link = temp.path().join("link");
        symlink_directory(&real, &link).expect("create symlink fixture");
        Some(link)
    } else {
        None
    };
    let real = std::fs::canonicalize(real).expect("canonicalize fixture directory");
    let link = link.unwrap_or_else(|| real.clone());
    SymlinkedTempDir {
        _temp: temp,
        link,
        real,
    }
}

#[cfg(all(unix, any(test, feature = "test-utils")))]
fn symlink_directory(real: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(real, link)
}

#[cfg(all(not(unix), any(test, feature = "test-utils")))]
fn symlink_directory(_real: &Path, _link: &Path) -> std::io::Result<()> {
    // std has no portable unprivileged directory-symlink API.
    Ok(())
}

/// Create a file symlink for a fixture, returning false where the platform
/// does not provide an unprivileged symlink API.
#[cfg(any(test, feature = "test-utils"))]
pub fn symlink_file(target: &Path, link: &Path) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)?;
        Ok(true)
    }
    #[cfg(not(unix))]
    {
        std::mem::drop((target, link));
        Ok(false)
    }
}

/// Create a symlink from raw target bytes for Unix-only encoding fixtures.
#[cfg(any(test, feature = "test-utils"))]
pub fn symlink_file_target_bytes(target: &[u8], link: &Path) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(target), link)?;
        Ok(true)
    }
    #[cfg(not(unix))]
    {
        std::mem::drop((target, link));
        Ok(false)
    }
}

/// Create a UTF-8-visible symlink whose target directory has a non-UTF-8 name.
#[cfg(any(test, feature = "test-utils"))]
pub fn symlink_non_utf8_dir(parent: &Path, link: &Path) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        let target = parent.join(std::ffi::OsString::from_vec(b"nonutf8-\xff".to_vec()));
        std::fs::create_dir(&target)?;
        std::os::unix::fs::symlink(target, link)?;
        Ok(true)
    }
    #[cfg(not(unix))]
    {
        std::mem::drop((parent, link));
        Ok(false)
    }
}

/// Set the executable bit in a mode fixture, returning false when the host
/// platform has no portable executable-bit operation.
#[cfg(any(test, feature = "test-utils"))]
pub fn set_executable(path: &Path) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(path)?.permissions();
        permissions.set_mode(permissions.mode() | 0o100);
        std::fs::set_permissions(path, permissions)?;
        Ok(true)
    }
    #[cfg(not(unix))]
    {
        std::mem::drop(path.to_path_buf());
        Ok(false)
    }
}

/// A path whose native bytes are not UTF-8, where such paths can exist.
#[cfg(any(test, feature = "test-utils"))]
pub fn path_from_bytes(bytes: &[u8]) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(bytes).ok().map(PathBuf::from)
    }
}

/// Environment pairs that the given OS's home/config/state resolvers read.
#[cfg(any(test, feature = "test-utils"))]
pub fn state_env_for(os: HostOs, root: &Path) -> Vec<(&'static str, PathBuf)> {
    match os {
        HostOs::Windows => vec![
            ("USERPROFILE", root.to_path_buf()),
            ("APPDATA", root.join("AppData").join("Roaming")),
            ("LOCALAPPDATA", root.join("AppData").join("Local")),
            // Empty is ignored by the resolver, so an inherited instance root
            // cannot outrank the isolated one (THE-4034).
            (crate::util::THEGN_STATE_DIR_ENV, PathBuf::new()),
        ],
        // XDG_STATE_HOME deliberately lives OUTSIDE `$HOME/.local/state`: the THE-744
        // guard treats `$HOME/.local/state` as the real state root, so an isolated
        // root there would be refused.
        _ => vec![
            ("HOME", root.to_path_buf()),
            ("XDG_CONFIG_HOME", root.join(".config")),
            ("XDG_STATE_HOME", root.join("state")),
            (crate::util::THEGN_STATE_DIR_ENV, PathBuf::new()),
        ],
    }
}

/// Union of environment pairs needed to isolate either supported resolver arm.
#[cfg(any(test, feature = "test-utils"))]
pub fn state_env_all(root: &Path) -> Vec<(&'static str, PathBuf)> {
    vec![
        ("HOME", root.to_path_buf()),
        ("XDG_CONFIG_HOME", root.join(".config")),
        ("XDG_STATE_HOME", root.join("state")),
        ("USERPROFILE", root.to_path_buf()),
        ("APPDATA", root.join("AppData").join("Roaming")),
        ("LOCALAPPDATA", root.join("AppData").join("Local")),
        (crate::util::THEGN_STATE_DIR_ENV, PathBuf::new()),
    ]
}

/// Git environment pairs for a hermetic child process. The global config path
/// is a writable file under `root`; callers should clear inherited variables
/// before applying it so a stray `GIT_CONFIG` cannot redirect writes elsewhere.
#[cfg(any(test, feature = "test-utils"))]
pub fn git_config_env(root: &Path) -> Vec<(&'static str, PathBuf)> {
    vec![("GIT_CONFIG_GLOBAL", root.join("gitconfig"))]
}

/// Private filesystem roots and environment for a test that writes state.
#[cfg(any(test, feature = "test-utils"))]
pub struct IsolatedState {
    _env: EnvGuard,
    temp: tempfile::TempDir,
}

#[cfg(any(test, feature = "test-utils"))]
impl IsolatedState {
    pub fn new() -> Self {
        Self::build(false, &[])
    }

    /// Like [`IsolatedState::new`], additionally setting `extra` env vars under the same
    /// guard (`ENV_LOCK` is not reentrant, so a second guard would deadlock).
    pub fn with_env(extra: &[(&str, &str)]) -> Self {
        Self::build(false, extra)
    }

    /// Like [`IsolatedState::new`], but with XDG state at `$HOME/.local/state` — the layout the
    /// THE-744 guard treats as the user's real state. Only for tests of that guard.
    pub fn with_real_home_layout() -> Self {
        Self::build(true, &[])
    }

    fn build(real_home_layout: bool, extra: &[(&str, &str)]) -> Self {
        let temp = tempfile::tempdir().expect("private isolated state dir");
        crate::fsperm::restrict_dir_to_owner(temp.path()).expect("restrict isolated state dir");
        let mut vars = state_env_all(temp.path());
        if real_home_layout {
            for (key, value) in &mut vars {
                if *key == "XDG_STATE_HOME" {
                    *value = temp.path().join(".local/state");
                }
            }
        }
        vars.push(("THEGN_DIR", temp.path().join(".thegn")));
        // An empty value is ignored, so the config dir follows the isolated
        // config home even when the ambient shell sets one.
        vars.push((crate::util::THEGN_CONFIG_DIR_ENV, PathBuf::new()));
        let strings: Vec<_> = vars
            .iter()
            .map(|(key, value)| (*key, value.to_str().expect("state path is UTF-8")))
            .collect();
        let mut strings = strings;
        strings.extend(extra.iter().copied());
        let env = EnvGuard::set(&strings);
        Self { _env: env, temp }
    }

    pub fn root(&self) -> &Path {
        self.temp.path()
    }

    pub fn state_home(&self) -> PathBuf {
        let state = crate::util::xdg_state_home();
        debug_assert!(
            state.starts_with(self.root()),
            "state home escaped the isolated root"
        );
        state
    }

    pub fn config_home(&self) -> PathBuf {
        crate::util::xdg_config_home()
    }

    pub fn thegn_dir(&self) -> PathBuf {
        self.root().join(".thegn")
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl Default for IsolatedState {
    fn default() -> Self {
        Self::new()
    }
}

/// Environment variable that makes security-test prerequisites mandatory.
pub const REQUIRE_SECURITY_TESTS_ENV: &str = "THEGN_REQUIRE_SECURITY_TESTS";

/// Outcome of checking whether a security-test prerequisite is available.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipVerdict {
    /// The prerequisite is available and the test should run.
    Run,
    /// The prerequisite is unavailable, but the test may be skipped.
    Unsupported,
    /// The prerequisite is unavailable despite security tests being required.
    MissingRequired,
}

/// Determines the security-test outcome from the required and available flags.
pub fn skip_verdict(required: bool, available: bool) -> SkipVerdict {
    match (required, available) {
        (_, true) => SkipVerdict::Run,
        (true, false) => SkipVerdict::MissingRequired,
        (false, false) => SkipVerdict::Unsupported,
    }
}

/// Runs or skips a security test, writing an unsupported diagnostic to `out`.
///
/// Panics when the prerequisite is unavailable and security tests are required.
pub fn require_or_skip_in(
    required: bool,
    prereq: &str,
    available: bool,
    out: &mut dyn std::io::Write,
) -> bool {
    match skip_verdict(required, available) {
        SkipVerdict::Run => true,
        SkipVerdict::Unsupported => {
            match std::io::Write::write_fmt(out, format_args!("UNSUPPORTED: {prereq}\n")) {
                Ok(()) => false,
                Err(error) => {
                    panic!("could not write security test prerequisite diagnostic: {error}")
                }
            }
        }
        SkipVerdict::MissingRequired => {
            panic!(
                "required security prerequisite missing: {prereq} ({REQUIRE_SECURITY_TESTS_ENV}=1)"
            )
        }
    }
}

/// Runs a security test when its prerequisite is available, or reports a skip.
///
/// Use as `if !require_or_skip("<prerequisite>", <probe>) { return; }` in a
/// security-sensitive test. `just security-e2e` sets the required-test variable.
pub fn require_or_skip(prereq: &str, available: bool) -> bool {
    let required = std::env::var(REQUIRE_SECURITY_TESTS_ENV).as_deref() == Ok("1");
    require_or_skip_in(required, prereq, available, &mut std::io::stderr().lock())
}

/// Environment variable that makes the podman sandbox suites run (and fail when they cannot).
pub const PODMAN_E2E_FORCE_ENV: &str = "PODMAN_E2E_FORCE";

/// Decision for one podman-backed test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PodmanE2eVerdict {
    /// Run the test body.
    Run,
    /// Not forced: skip, printing this reason.
    Skip(&'static str),
    /// Forced but unrunnable: the test must fail with this message.
    Fail(&'static str),
}

/// Pure decision for a podman-backed test.
///
/// `CI` does not matter: without the force the test skips anyway, and with it the caller asked
/// for a real run.
pub fn podman_e2e_verdict(
    forced: bool,
    backend_forced_none: bool,
    have_podman: bool,
) -> PodmanE2eVerdict {
    match (forced, backend_forced_none, have_podman) {
        (false, _, _) => PodmanE2eVerdict::Skip("podman e2e (set PODMAN_E2E_FORCE=1 to run)"),
        (true, true, _) => PodmanE2eVerdict::Fail(
            "PODMAN_E2E_FORCE is set but THEGN_SANDBOX_BACKEND forces the backend to none \
             (nextest sets it; run the podman suites with `just sandbox-e2e-full` / cargo test)",
        ),
        (true, false, false) => {
            PodmanE2eVerdict::Fail("PODMAN_E2E_FORCE is set but podman is not on PATH")
        }
        (true, false, true) => PodmanE2eVerdict::Run,
    }
}

/// Use as `if !podman_e2e_enabled("<test>") { return; }` in a podman-backed test.
///
/// Panics when `PODMAN_E2E_FORCE` is set and the test cannot really run; otherwise skips with
/// an `UNSUPPORTED` line on stderr.
pub fn podman_e2e_enabled(test: &str) -> bool {
    let forced = std::env::var_os(PODMAN_E2E_FORCE_ENV).is_some();
    let backend_none = std::env::var("THEGN_SANDBOX_BACKEND")
        .is_ok_and(|backend| matches!(backend.trim(), "none" | "host"));
    let have_podman = forced && crate::util::have(crate::sandbox::Backend::Podman.binary());
    match podman_e2e_verdict(forced, backend_none, have_podman) {
        PodmanE2eVerdict::Run => true,
        PodmanE2eVerdict::Skip(reason) => require_or_skip_in(
            false,
            &format!("{test}: {reason}"),
            false,
            &mut std::io::stderr().lock(),
        ),
        PodmanE2eVerdict::Fail(message) => panic!("{test}: {message}"),
    }
}

/// Bind a listening Unix-domain socket at `path` for a test that only needs
/// one to exist (a shell `[ -S path ]` probe). The returned guard keeps it
/// bound until dropped. Non-Unix runners get `Unsupported` and skip, so the
/// calling test needs no platform `#[cfg]` of its own.
pub fn bind_unix_socket_for_test(path: &Path) -> std::io::Result<Box<dyn std::any::Any>> {
    #[cfg(unix)]
    {
        Ok(Box::new(std::os::unix::net::UnixListener::bind(path)?))
    }
    #[cfg(not(unix))]
    {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            format!("no Unix socket fixture at {}", path.display()),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        IsolatedState, PodmanE2eVerdict, SkipVerdict, ambient_roots_from, git_config_env,
        is_real_state_path, podman_e2e_verdict, require_or_skip_in, skip_verdict, state_env_for,
        symlinked_tempdir,
    };
    use crate::sandbox_backend::HostOs;
    use std::ffi::OsStr;
    use std::path::{Path, PathBuf};

    #[test]
    fn ambient_roots_include_home_state_only() {
        assert_eq!(
            ambient_roots_from(
                Some(OsStr::new("/home/user")),
                None,
                false,
                Path::new("/tmp"),
                None
            ),
            [PathBuf::from("/home/user/.local/state")]
        );
    }

    #[test]
    fn ambient_roots_include_instance_owned_state_dir_outside_temp() {
        // Even under nextest and with XDG pointing at a scratch dir.
        assert_eq!(
            ambient_roots_from(
                None,
                Some(OsStr::new("/tmp/scratch")),
                true,
                Path::new("/tmp"),
                Some(OsStr::new("/home/user/.thegn-devel/state"))
            ),
            [PathBuf::from("/home/user/.thegn-devel/state")]
        );
        assert!(
            ambient_roots_from(
                None,
                None,
                false,
                Path::new("/tmp"),
                Some(OsStr::new("/tmp/isolated"))
            )
            .is_empty()
        );
    }

    #[test]
    fn ambient_roots_include_inherited_non_temp_xdg_state() {
        assert_eq!(
            ambient_roots_from(
                None,
                Some(OsStr::new("/var/state")),
                false,
                Path::new("/tmp"),
                None
            ),
            [PathBuf::from("/var/state")]
        );
    }

    #[test]
    fn ambient_roots_exclude_xdg_state_under_temp() {
        assert!(
            ambient_roots_from(
                None,
                Some(OsStr::new("/tmp/test-state")),
                false,
                Path::new("/tmp"),
                None
            )
            .is_empty()
        );
    }

    #[test]
    fn ambient_roots_exclude_xdg_state_under_nextest() {
        assert!(
            ambient_roots_from(
                None,
                Some(OsStr::new("/var/state")),
                true,
                Path::new("/tmp"),
                None
            )
            .is_empty()
        );
    }

    #[test]
    fn ambient_xdg_state_path_is_real_even_with_another_home() {
        let path = Path::new("/x/state/thegn/thegn.db");
        let ambient = vec![PathBuf::from("/x/state")];

        assert!(is_real_state_path(path, Path::new("/h"), &ambient));
    }

    #[test]
    fn inherited_state_path_stays_real_after_home_override() {
        let temp = tempfile::tempdir().unwrap();
        crate::fsperm::restrict_dir_to_owner(temp.path()).unwrap();
        let home = temp.path().join("test-home");
        std::fs::create_dir(&home).unwrap();
        let inherited_state = temp.path().join("inherited-state");
        let path = inherited_state.join("thegn/thegn.db");
        let ambient = vec![inherited_state];

        assert!(is_real_state_path(&path, &home, &ambient));
    }

    #[test]
    fn sibling_path_under_temp_root_is_not_real_state() {
        let temp = tempfile::tempdir().unwrap();
        crate::fsperm::restrict_dir_to_owner(temp.path()).unwrap();
        let home = temp.path().join("home");
        let sibling = temp.path().join("sibling/thegn.db");
        let ambient = vec![temp.path().join("state")];

        assert!(!is_real_state_path(&sibling, &home, &ambient));
    }

    #[test]
    fn empty_ambient_roots_allow_paths_outside_dynamic_home_state() {
        let temp = tempfile::tempdir().unwrap();
        crate::fsperm::restrict_dir_to_owner(temp.path()).unwrap();
        let path = temp.path().join("other/thegn.db");

        assert!(!is_real_state_path(&path, Path::new("/h"), &[]));
    }

    #[test]
    fn symlinked_tempdir_exposes_link_and_kernel_paths() {
        let temp = symlinked_tempdir();
        let file = temp.path().join("written-through-link");
        std::fs::write(&file, "fixture").unwrap();
        assert_eq!(
            std::fs::read(temp.real_path().join("written-through-link")).unwrap(),
            b"fixture"
        );
        if cfg!(unix) {
            assert_ne!(temp.path(), temp.real_path());
            assert_eq!(
                std::fs::canonicalize(temp.path()).unwrap(),
                temp.real_path()
            );
            let built = temp.path().join("written-through-link");
            let canonicalized = std::fs::canonicalize(&file).unwrap();
            assert!(!canonicalized.starts_with(temp.path()));
            assert!(!built.starts_with(temp.real_path()));
        } else {
            assert_eq!(temp.path(), temp.real_path());
            assert_eq!(
                std::fs::canonicalize(temp.path()).unwrap(),
                temp.real_path()
            );
        }
    }

    #[test]
    fn state_environment_isolates_every_os_resolver() {
        let root = Path::new("/isolated/state-root");
        for os in [HostOs::Linux, HostOs::MacOs, HostOs::Windows, HostOs::Other] {
            let values: Vec<_> = state_env_for(os, root)
                .into_iter()
                .map(|(key, value)| (key, value.into_os_string()))
                .collect();
            let lookup = |key: &str| {
                values
                    .iter()
                    .find(|(name, _)| *name == key)
                    .map(|(_, value)| value.clone())
            };
            assert!(crate::util::home_for(os, &lookup).starts_with(root));
            assert!(crate::util::xdg_config_home_for(os, &lookup).starts_with(root));
            assert!(crate::util::xdg_state_home_for(os, &lookup).starts_with(root));
        }
    }

    #[test]
    fn isolated_state_sets_all_state_roots() {
        let state = IsolatedState::new();
        assert!(state.state_home().starts_with(state.root()));
        assert!(state.config_home().starts_with(state.root()));
        assert!(state.thegn_dir().starts_with(state.root()));
        // An inherited instance-owned root is blanked, so XDG decides.
        assert!(
            std::env::var_os("THEGN_STATE_DIR")
                .unwrap_or_default()
                .is_empty()
        );
    }

    #[test]
    fn git_config_env_uses_a_writable_file_under_the_fixture_root() {
        let root = Path::new("/tmp/fixture");
        assert_eq!(
            git_config_env(root),
            vec![("GIT_CONFIG_GLOBAL", root.join("gitconfig"))]
        );
    }

    #[test]
    fn env_guard_restores_a_repeated_key_to_its_pre_guard_value() {
        const KEY: &str = "THEGN_TESTENV_REPEATED_KEY";
        // KEY is unique to this test, so it is absent before and after.
        {
            let _env =
                super::EnvGuard::mutate_pairs(&[(KEY, Some("first")), (KEY, Some("second"))]);
            assert_eq!(std::env::var(KEY).as_deref(), Ok("second"));
        }
        assert_eq!(std::env::var_os(KEY), None);
    }

    #[test]
    fn env_guard_restores_earlier_vars_when_a_later_set_panics() {
        const KEY: &str = "THEGN_TESTENV_PANIC_RESTORE";
        let result = std::panic::catch_unwind(|| {
            super::EnvGuard::set(&[(KEY, "leaked"), ("THEGN_TESTENV_BAD_VALUE", "nul\0byte")])
        });
        assert!(result.is_err(), "a NUL in a value must make set_var panic");
        let _lock = super::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(std::env::var_os(KEY), None);
    }

    #[test]
    fn set_os_restores_earlier_vars_when_a_later_set_panics() {
        const KEY: &str = "THEGN_TESTENV_SET_OS_PANIC_RESTORE";
        let result = std::panic::catch_unwind(|| {
            super::EnvGuard::set_os(&[
                (KEY, OsStr::new("leaked")),
                ("THEGN_TESTENV_SET_OS_BAD_VALUE", OsStr::new("nul\0byte")),
            ])
        });
        assert!(result.is_err(), "a NUL in a value must make set_var panic");
        let _lock = super::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(std::env::var_os(KEY), None);
    }

    #[test]
    fn prepend_path_and_set_restores_path_when_a_later_set_panics() {
        let bin = tempfile::tempdir().unwrap();
        let path_before = {
            let _lock = super::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            std::env::var_os("PATH")
        };
        let result = std::panic::catch_unwind(|| {
            super::EnvGuard::prepend_path_and_set(
                bin.path(),
                &[("THEGN_TESTENV_PREPEND_BAD_VALUE", "nul\0byte")],
            )
        });
        assert!(result.is_err(), "a NUL in a value must make set_var panic");
        let _lock = super::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(std::env::var_os("PATH"), path_before);
    }

    #[test]
    fn prepended_path_adds_no_empty_entry_for_an_empty_inherited_path() {
        let dir = PathBuf::from("fixture-bin");
        assert_eq!(
            super::prepended_path(dir.clone(), OsStr::new("")),
            dir.as_os_str()
        );
        let joined = super::prepended_path(dir.clone(), &std::env::join_paths(["a", "b"]).unwrap());
        assert_eq!(
            std::env::split_paths(&joined).collect::<Vec<_>>(),
            [dir, PathBuf::from("a"), PathBuf::from("b")]
        );
    }

    #[cfg(unix)]
    #[test]
    fn prepend_path_and_set_prepends_a_non_utf8_bin_dir_losslessly() {
        use std::os::unix::ffi::OsStrExt;
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join(OsStr::from_bytes(b"bin-\xff"));
        let _env = super::EnvGuard::prepend_path_and_set(&bin, &[]);
        let path = std::env::var_os("PATH").unwrap();
        assert_eq!(std::env::split_paths(&path).next(), Some(bin));
    }

    #[cfg(unix)]
    #[test]
    fn env_guard_restores_earlier_vars_when_a_later_key_is_invalid() {
        const KEY: &str = "THEGN_TESTENV_INVALID_KEY_RESTORE";
        let result = std::panic::catch_unwind(|| {
            super::EnvGuard::set(&[(KEY, "leaked"), ("THEGN_TESTENV_BAD=KEY", "value")])
        });
        assert!(
            result.is_err(),
            "an equals sign in a key must make set_var panic"
        );
        let _lock = super::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(std::env::var_os(KEY), None);
    }

    #[test]
    fn skip_verdict_covers_every_combination() {
        let cases = [
            (false, false, SkipVerdict::Unsupported),
            (false, true, SkipVerdict::Run),
            (true, false, SkipVerdict::MissingRequired),
            (true, true, SkipVerdict::Run),
        ];
        for (required, available, expected) in cases {
            assert_eq!(skip_verdict(required, available), expected);
        }
    }

    #[test]
    fn podman_e2e_not_forced_skips_regardless_of_host() {
        for backend_none in [false, true] {
            for have_podman in [false, true] {
                assert!(matches!(
                    podman_e2e_verdict(false, backend_none, have_podman),
                    PodmanE2eVerdict::Skip(_)
                ));
            }
        }
    }

    #[test]
    fn podman_e2e_forced_with_backend_none_fails() {
        for have_podman in [false, true] {
            match podman_e2e_verdict(true, true, have_podman) {
                PodmanE2eVerdict::Fail(message) => {
                    assert!(message.contains("THEGN_SANDBOX_BACKEND"))
                }
                other => panic!("expected Fail, got {other:?}"),
            }
        }
    }

    #[test]
    fn podman_e2e_forced_without_podman_fails() {
        match podman_e2e_verdict(true, false, false) {
            PodmanE2eVerdict::Fail(message) => assert!(message.contains("podman is not on PATH")),
            other => panic!("expected Fail, got {other:?}"),
        }
    }

    #[test]
    fn podman_e2e_forced_with_podman_runs() {
        assert_eq!(podman_e2e_verdict(true, false, true), PodmanE2eVerdict::Run);
    }

    #[test]
    fn require_or_skip_in_reports_unsupported_and_skips_when_not_required() {
        let mut output = Vec::new();
        assert!(!require_or_skip_in(
            false,
            "fake-prereq",
            false,
            &mut output
        ));
        assert_eq!(output, b"UNSUPPORTED: fake-prereq\n");
    }

    #[test]
    fn require_or_skip_in_runs_silently_when_available() {
        for required in [false, true] {
            let mut output = Vec::new();
            assert!(require_or_skip_in(
                required,
                "fake-prereq",
                true,
                &mut output
            ));
            assert!(output.is_empty());
        }
    }

    #[cfg(unix)]
    #[test]
    fn fake_gh_account_reports_an_account_with_shell_metacharacters_verbatim() {
        let bin = tempfile::tempdir().unwrap();
        let account = "it's'; echo injected; '$(id)";
        let _gh = super::EnvGuard::fake_gh_account(bin.path(), account);
        let output = std::process::Command::new(bin.path().join("gh"))
            .args(["api", "user", "--jq", ".login"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, format!("{account}\n").as_bytes());
        let other = std::process::Command::new(bin.path().join("gh"))
            .args(["pr", "list"])
            .output()
            .unwrap();
        assert_eq!(other.stdout, b"[]\n");
    }

    #[cfg(unix)]
    #[test]
    fn fake_gh_account_works_when_child_path_contains_only_the_fixture_dir() {
        let bin = tempfile::tempdir().unwrap();
        let account = "account with spaces";
        let _gh = super::EnvGuard::fake_gh_account(bin.path(), account);
        let output = std::process::Command::new(bin.path().join("gh"))
            .args(["api", "user", "--jq", ".login"])
            .env("PATH", bin.path())
            .output()
            .unwrap();

        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert_eq!(output.stdout, b"account with spaces\n");
    }

    #[cfg(unix)]
    #[test]
    fn fake_gh_account_prepends_a_non_utf8_bin_dir_losslessly() {
        use std::os::unix::ffi::OsStrExt;
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join(OsStr::from_bytes(b"bin-\xff"));
        std::fs::create_dir(&bin).unwrap();
        let _gh = super::EnvGuard::fake_gh_account(&bin, "41");
        let path = std::env::var_os("PATH").unwrap();
        assert_eq!(std::env::split_paths(&path).next(), Some(bin));
    }

    #[cfg(unix)]
    #[test]
    fn fake_gh_account_reads_path_only_after_taking_the_env_lock() {
        let bin = tempfile::tempdir().unwrap();
        let bin_path = bin.path().to_path_buf();
        let marker = "/transient-path-from-another-test";
        let transient = super::EnvGuard::set(&[("PATH", marker)]);
        let waiter = std::thread::spawn(move || {
            let guard =
                super::EnvGuard::fake_gh_account_with_path_read_hook(&bin_path, "41", || {
                    assert!(super::ENV_LOCK.try_lock().is_err())
                });
            let path = std::env::var_os("PATH").unwrap();
            drop(guard);
            path
        });
        drop(transient);
        let path = waiter.join().unwrap();
        assert!(
            !std::env::split_paths(&path).any(|dir| dir == Path::new(marker)),
            "{path:?}"
        );
    }

    #[test]
    #[should_panic(expected = "required security prerequisite missing: fake-prereq")]
    fn require_or_skip_in_panics_when_required_and_missing() {
        let mut output = Vec::new();
        require_or_skip_in(true, "fake-prereq", false, &mut output);
    }
}
