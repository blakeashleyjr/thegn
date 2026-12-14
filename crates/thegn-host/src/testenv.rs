//! Shared test-only synchronization for tests that mutate process-global state.
//!
//! Several modules' tests redirect `XDG_STATE_HOME` (via `set_var`) so the DB
//! opens against a throwaway dir. The process environment is global, so two such
//! tests in different modules — e.g. `run`'s sidebar-persistence tests and
//! `agent`'s sandbox tests — will clobber each other's `XDG_STATE_HOME` when the
//! test runner schedules them in parallel, unless they serialize on the *same*
//! lock. A per-module `static ENV_LOCK` does NOT do that (two mutexes, one
//! resource). This single crate-wide lock does.
//!
//! Hold it for the entire span between setting and restoring the env var:
//! `let _env = crate::testenv::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());`
//!
//! Better: use [`EnvVarGuard`], which takes the lock, sets the vars, and
//! **restores their prior values on drop** — even on an early return or panic.
//! A test that sets an env var but forgets to restore it leaks process-global
//! state into every test that runs afterward (this is exactly how a stray
//! `set_var("PATH", "/usr/bin:/bin")` once dropped git out of PATH and broke
//! every later test that shelled out). The guard makes that impossible.

#[cfg(test)]
pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Serialize tests that read or write sidebar state through `db_task`'s
/// process-global writer. The writer's DB connection and queued jobs outlive a
/// test's isolated state root, so the environment lock alone does not protect
/// the complete persist/read-back sequence.
#[cfg(test)]
static SIDEBAR_WRITER_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) struct SidebarWriterTestGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
pub(crate) fn sidebar_writer_test_guard() -> SidebarWriterTestGuard {
    let guard = SidebarWriterTestGuard {
        _lock: SIDEBAR_WRITER_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
    };
    if !guard.reset() {
        tracing::error!(
            target: "thegn::test",
            "timed out preparing the sidebar test DB writer"
        );
    }
    guard
}

#[cfg(test)]
impl SidebarWriterTestGuard {
    pub(crate) fn reset(&self) -> bool {
        crate::db_task::reset_writer_for_test(std::time::Duration::from_secs(10))
    }
}

#[cfg(test)]
impl Drop for SidebarWriterTestGuard {
    fn drop(&mut self) {
        if !self.reset() {
            tracing::error!(
                target: "thegn::test",
                "timed out resetting the sidebar test DB writer"
            );
        }
    }
}

/// RAII guard that serializes on [`ENV_LOCK`], sets one or more process env
/// vars, and restores their previous values (or unsets them) when dropped.
///
/// ```ignore
/// let _env = crate::testenv::EnvVarGuard::set(&[("SHELL", "/bin/sh")]);
/// // ... env mutation is live and exclusive until `_env` drops ...
/// ```
#[cfg(test)]
pub(crate) struct EnvVarGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    restore: Vec<(String, Option<std::ffi::OsString>)>,
}

#[cfg(test)]
impl EnvVarGuard {
    pub(crate) fn set(vars: &[(&str, &str)]) -> Self {
        Self::set_and_unset(vars, &[])
    }

    /// Set `vars` and remove `unset` (absent is not the same as empty for
    /// `var_os` checks) under one lock acquisition.
    pub(crate) fn set_and_unset(vars: &[(&str, &str)], unset: &[&str]) -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ambient_roots = thegn_core::testenv::ambient_state_roots();
        let mut restore = Vec::with_capacity(vars.len());
        for (k, v) in vars {
            restore.push(((*k).to_string(), std::env::var_os(k)));
            // SAFETY: the guard holds ENV_LOCK for its whole lifetime, so no
            // other ENV_LOCK-respecting test reads/writes the env concurrently.
            unsafe { std::env::set_var(k, v) };
        }
        for k in unset {
            restore.push(((*k).to_string(), std::env::var_os(k)));
            // SAFETY: as above.
            unsafe { std::env::remove_var(k) };
        }
        Self {
            _lock: lock,
            restore,
        }
    }
}

#[cfg(test)]
impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        for (k, prev) in self.restore.drain(..) {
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

/// Panic before a test writes into the live or caller-provided state root.
#[cfg(test)]
pub(crate) fn refuse_real_state_write(path: &std::path::Path, what: &str) {
    assert!(
        !thegn_core::testenv::is_real_state_path(
            path,
            &thegn_core::util::home(),
            thegn_core::testenv::ambient_state_roots(),
        ),
        "THE-744: refusing {what} write to real state path {}",
        path.display()
    );
}

/// A private state root with the host crate's own environment guard. Keep this
/// guard separate from core's EnvGuard to preserve the existing lock boundary.
#[cfg(test)]
pub(crate) struct IsolatedState {
    _env: EnvVarGuard,
    temp: tempfile::TempDir,
}

#[cfg(test)]
impl IsolatedState {
    pub(crate) fn new() -> Self {
        Self::build(false, false, &[], &[])
    }

    /// [`with_env`](Self::with_env), additionally removing `unset` from the env.
    pub(crate) fn with_env_unset(extra: &[(&str, &str)], unset: &[&str]) -> Self {
        Self::build(false, false, extra, unset)
    }

    pub(crate) fn with_env(extra: &[(&str, &str)]) -> Self {
        const STATE_KEYS: &[&str] = &[
            "HOME",
            "XDG_STATE_HOME",
            "XDG_CONFIG_HOME",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "THEGN_DIR",
        ];
        assert!(
            extra.iter().all(|(key, _)| !STATE_KEYS.contains(key)),
            "state environment keys come from the isolated root"
        );
        Self::build(false, false, extra, &[])
    }

    pub(crate) fn with_runtime_dir() -> Self {
        Self::build(true, false, &[], &[])
    }

    /// XDG state at `$HOME/.local/state`: the layout the THE-744 guard treats as
    /// the user's real state. Only for tests of that guard.
    pub(crate) fn with_real_home_layout() -> Self {
        Self::build(false, true, &[], &[])
    }

    fn build(
        runtime_dir: bool,
        real_home_layout: bool,
        extra: &[(&str, &str)],
        unset: &[&str],
    ) -> Self {
        let temp = tempfile::tempdir().expect("private isolated state dir");
        thegn_core::fsperm::restrict_dir_to_owner(temp.path())
            .expect("restrict isolated state dir");
        let mut vars = thegn_core::testenv::state_env_all(temp.path());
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
        if !extra
            .iter()
            .any(|(key, _)| *key == thegn_core::util::THEGN_CONFIG_DIR_ENV)
        {
            vars.push((
                thegn_core::util::THEGN_CONFIG_DIR_ENV,
                std::path::PathBuf::new(),
            ));
        }
        if runtime_dir {
            vars.push(("XDG_RUNTIME_DIR", temp.path().to_path_buf()));
        }
        let mut strings: Vec<_> = vars
            .iter()
            .map(|(key, value)| (*key, value.to_str().expect("state path is UTF-8")))
            .collect();
        strings.extend_from_slice(extra);
        let env = EnvVarGuard::set_and_unset(&strings, unset);
        Self { _env: env, temp }
    }

    pub(crate) fn root(&self) -> &std::path::Path {
        self.temp.path()
    }

    pub(crate) fn state_home(&self) -> std::path::PathBuf {
        thegn_core::util::xdg_state_home()
    }

    pub(crate) fn config_home(&self) -> std::path::PathBuf {
        thegn_core::util::xdg_config_home()
    }

    pub(crate) fn thegn_dir(&self) -> std::path::PathBuf {
        self.root().join(".thegn")
    }
}

#[cfg(test)]
mod isolated_state_tests {
    use super::IsolatedState;

    #[test]
    fn isolated_state_accessors_resolve_inside_root() {
        {
            let state = IsolatedState::new();
            assert!(state.root().is_dir());
            assert!(state.state_home().starts_with(state.root()));
            assert!(state.thegn_dir().starts_with(state.root()));
            assert_eq!(state.state_home(), thegn_core::util::xdg_state_home());
            assert_eq!(state.thegn_dir(), thegn_core::util::thegn_dir());
        }

        let runtime = IsolatedState::with_runtime_dir();
        assert_eq!(
            std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
            Some(runtime.root().as_os_str())
        );
    }

    #[test]
    fn isolated_state_with_env_sets_extras_and_restores_them() {
        const EXTRA: &str = "THEGN_TEST_ISOLATED_EXTRA";
        let previous = std::env::var_os(EXTRA);
        {
            let state = IsolatedState::with_env(&[(EXTRA, "isolated-value")]);
            assert_eq!(std::env::var(EXTRA).unwrap(), "isolated-value");
            assert!(state.config_home().starts_with(state.root()));
        }
        assert_eq!(std::env::var_os(EXTRA), previous);

        assert!(std::panic::catch_unwind(|| IsolatedState::with_env(&[("HOME", "x")])).is_err());
    }
}
