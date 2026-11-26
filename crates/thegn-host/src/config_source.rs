//! Where this process's config came from, so a long-lived process can re-read
//! it per request.
//!
//! The daemon used to snapshot `Config` at start and serve every `sessions.open`
//! from that snapshot: a new `[[agents]]` entry (or a changed `model`/`env`)
//! was invisible until the daemon — and every pane it owns — was restarted.
//! `main` records the CLI's config source here once; the daemon's agent-launch
//! path then loads a fresh layered config for each request (off the runtime
//! threads — it is file + DB I/O) and copies only the launch registry over the
//! boot snapshot: the agent/tool/pipeline registries, the `[env.*]` tables and
//! env selection (`sandbox.default_env`/`sandbox.main_env`), so an `[env.*]`
//! edit reaches the next daemon launch without a restart. Everything else
//! (other `[sandbox]` keys, `[daemon]`, network, resources) remains boot-fixed.

use std::path::PathBuf;
use std::sync::OnceLock;

use thegn_core::config::Config;

struct Source {
    overrides: Vec<String>,
    path: Option<PathBuf>,
}

static SOURCE: OnceLock<Source> = OnceLock::new();

/// Record the CLI's `--set` overrides and `--config` path. First call wins;
/// later calls are ignored (the process has one config source).
pub fn install(overrides: Vec<String>, path: Option<PathBuf>) {
    // best-effort: first call wins by contract; a second install is a no-op
    // (same pattern as the issue-token keyring resolver's `get_or_init`).
    let _ = SOURCE.set(Source { overrides, path }); // best-effort: first-set-wins: later calls are ignored by design
}

/// The `--config` path this process was started with (`None` when none was
/// given or no source was recorded: the default location applies).
pub fn path() -> Option<PathBuf> {
    SOURCE.get().and_then(|src| src.path.clone())
}

/// The `--set` overrides this process was started with (empty when none was
/// recorded). `config validate`/doctor use them so they reproduce exactly
/// what this invocation's admission would see.
pub fn overrides() -> Vec<String> {
    SOURCE
        .get()
        .map(|src| src.overrides.clone())
        .unwrap_or_default()
}

/// The explicit `--config` path this process was started with, if any.
pub fn path() -> Option<PathBuf> {
    SOURCE.get().and_then(|src| src.path.clone())
}

/// `boot` with only its launch registry (agent/tool/pipeline registries, the
/// `[env.*]` tables, `sandbox.default_env`/`sandbox.main_env`) refreshed from a
/// freshly **admitted** generation; see
/// [`thegn_core::pipeline_run::with_fresh_registry`]. The env tables refresh per
/// launch request, with no watcher or timer.
///
/// When this process performed startup admission (every configured verb,
/// including the daemon, does), the refresh re-admits from the frozen process
/// capture through `config_startup::reload` and uses only a generation that
/// is current and healthy. A failed or unauthorizable reload is an `Err`: an
/// agent launch must refuse rather than fall back to a stale boot snapshot
/// (which stays available for display/status only).
///
/// `Ok(None)` only for a process with neither an admitted store nor a legacy
/// source (unit tests), where the caller keeps its snapshot.
/// Blocking I/O: never call on the event loop or a runtime worker.
pub fn fresh(boot: &Config) -> Result<Option<Config>, String> {
    Ok(admitted_now()?.map(|cfg| thegn_core::pipeline_run::with_fresh_registry(boot, &cfg)))
}

/// The whole current, launchable config generation, re-admitted now (the
/// same reload and health rules as [`fresh`], without the registry-only
/// overlay). Callers copy over their boot snapshot only the sections they
/// are meant to follow live.
///
/// `Ok(None)` only for a process with neither an admitted store nor a legacy
/// source (unit tests), or when the legacy tolerant load fails.
/// Blocking I/O: never call on the event loop or a runtime worker.
pub fn admitted_now() -> Result<Option<Config>, String> {
    if crate::config_startup::store().is_some() {
        let store = crate::config_startup::store().ok_or("configuration store is unavailable")?;
        let admitted = latest_after_reload(store, crate::config_startup::reload())?;
        let mut cfg = admitted.config().clone();
        // best-effort: the clamped-feature report is for `main`'s startup
        // status note; a daemon re-load deliberately discards it.
        let _ = crate::channel_state::clamp_and_record(&mut cfg, crate::channel_state::current());
        return Ok(Some(cfg));
    }
    let Some(src) = SOURCE.get() else {
        return Ok(None);
    };
    // Legacy tolerant path: reachable only in a process that never ran
    // startup admission (no production verb), kept for existing tests.
    let Ok(mut cfg) = Config::try_load_layered(
        &thegn_core::config::ProcessEnv,
        &src.overrides,
        src.path.clone(),
    ) else {
        return Ok(None);
    };
    thegn_core::host_config::merge_db_hosts(&mut cfg);
    // best-effort: see above.
    let _ = crate::channel_state::clamp_and_record(&mut cfg, crate::channel_state::current());
    Ok(Some(cfg))
}

fn latest_healthy_snapshot(
    store: &thegn_core::config_admission_store::AdmissionStore,
) -> Result<std::sync::Arc<thegn_core::config_admission::AdmittedConfig>, String> {
    store.current().map_err(|error| error.to_string())
}

fn latest_after_reload(
    store: &thegn_core::config_admission_store::AdmissionStore,
    outcome: crate::config_startup::ReloadOutcome,
) -> Result<std::sync::Arc<thegn_core::config_admission::AdmittedConfig>, String> {
    use crate::config_startup::ReloadOutcome;
    match outcome {
        ReloadOutcome::Published(_) | ReloadOutcome::Superseded | ReloadOutcome::Unavailable => {}
        ReloadOutcome::Failed(error) => return Err(error.to_string()),
        ReloadOutcome::FailedCoalesced => {
            return Err(crate::config_startup::banner().unwrap_or_else(|| {
                "configuration reload failed; the last admitted generation is display-only".into()
            }));
        }
    }
    // Read once after reload: another successful publication may have
    // superseded the reload outcome before this request resumes. `current`
    // returns the latest healthy snapshot with its host layer, or refuses
    // if a reload failure has degraded the store.
    latest_healthy_snapshot(store)
}

#[cfg(test)]
mod tests {
    #[test]
    fn fresh_without_a_source_is_none() {
        // The test binary never installs a source; a process that did not
        // record one keeps its snapshot rather than guessing a path.
        if super::SOURCE.get().is_none() && crate::config_startup::store().is_none() {
            assert!(matches!(
                super::fresh(&thegn_core::config::Config::default()),
                Ok(None)
            ));
        }
    }

    #[test]
    fn the_refresh_overlay_carries_env_tables_but_keeps_boot_sandbox_policy() {
        // The overlay `fresh` applies to an authorized generation: env tables
        // and env selection follow disk, the rest of `[sandbox]` stays fixed.
        let mut boot = thegn_core::config::Config::default();
        boot.sandbox.enabled = false;
        let mut next: thegn_core::config::Config =
            toml::from_str("[env.dev]\nplacement = \"local\"\n").expect("fresh config");
        next.sandbox.enabled = true;
        next.sandbox.default_env = "dev".into();
        let merged = thegn_core::pipeline_run::with_fresh_registry(&boot, &next);
        assert!(merged.env.contains_key("dev"));
        assert_eq!(merged.sandbox.default_env, "dev");
        assert!(!merged.sandbox.enabled);
    }

    #[test]
    fn current_config_uses_latest_publication_after_a_successful_reload() {
        use thegn_core::config::{Config, EnvSource, PathExpansionContext};

        struct EmptyEnv;
        impl EnvSource for EmptyEnv {
            fn get(&self, _key: &str) -> Option<String> {
                None
            }
        }
        use thegn_core::config_admission::{AdmissionInputs, SourceInput, admit};
        use thegn_core::config_admission_store::AdmissionStore;
        use thegn_core::host_definition_snapshot::HostDefinitionsSnapshot;

        fn candidate() -> thegn_core::config_admission::AdmittedConfig {
            let body = "branch_prefix = \"a/\"\n";
            let env = EmptyEnv;
            let hosts = HostDefinitionsSnapshot::empty(thegn_core::db::SCHEMA_VERSION);
            let paths = PathExpansionContext::from_home("/home/test".into());
            admit(AdmissionInputs {
                defaults: Config::default(),
                base: SourceInput::bytes("base", false, body.as_bytes()),
                profile: None,
                env: &env,
                overrides: &[],
                hosts: &hosts,
                paths: &paths,
            })
            .expect("valid candidate")
        }

        let store = AdmissionStore::new();
        let first = store.publish(candidate(), 0).expect("first generation");
        // The request's reload succeeds and publishes N; another request
        // publishes N+1 before this request reads the config for its reply.
        let second = store
            .publish(candidate(), 1)
            .expect("newer concurrent generation");
        let current = super::latest_after_reload(
            &store,
            crate::config_startup::ReloadOutcome::Published(first),
        )
        .expect("healthy current snapshot");
        assert_eq!(
            current.config().branch_prefix,
            second.config().branch_prefix
        );
        assert_eq!(current.revision().generation, 2);
    }
}
