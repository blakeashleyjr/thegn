//! Process configuration admission: the one place a thegn process turns its
//! config sources into an authority-bearing [`AdmittedConfig`] generation.
//!
//! Startup (`admit_process`) captures the process inputs once (selected
//! config path, profile roots, the environment keys the mapper reads, CLI
//! `--set` overrides), admits every non-DB layer strictly, only then installs
//! the admitted `[database]` migration policy and opens the state store (so a
//! legitimate older schema is upgraded, but never before the trusted layers
//! were proven valid). Explicitly read-only commands instead capture hosts
//! through the current read-only DB view without installing that policy. The
//! final candidate is then published as generation 1 in the
//! process [`AdmissionStore`]. Only after publication are the admitted
//! runtime effects installed. A trusted-layer failure is a typed hard error
//! naming the source and key: there is no fallback to defaults. The one
//! first-run default is an absent *implicit* config file. A host layer that
//! cannot be captured (newer schema, refused migration, bad stored row) is
//! not a refusal: the generation is published host-less and
//! non-authoritative, with a persistent banner, so recovery stays possible.
//!
//! Reload (`reload`) reuses the frozen process capture — environment and CLI
//! overrides are process inputs and do not change under a running process —
//! re-reads the files and host definitions, and publishes by compare-and-swap
//! against the generation it observed when it began. A failed reload keeps
//! the prior generation for display and marks the store degraded, which makes
//! [`AdmissionStore::authorize`] refuse every revision until a reload
//! succeeds; repeated identical failures coalesce.
//!
//! Blocking file/SQLite work: call from startup before the input/render loop
//! or from an off-loop thread, never from a loop handler.

use std::sync::{Arc, Condvar, Mutex, OnceLock};

use thegn_core::config_admission::{AdmissionHealth, AdmittedConfig};
use thegn_core::config_admission_store::{AdmissionStore, FailureReport, StoreHealth};

use crate::config_capture::{
    CaptureFailure, CapturedCliInputs, CapturedConfig, ConfigCaptureSeed, HostLayer,
    HostStoreFailure, bounded_detail,
};

/// Operator-facing notes that outlive a single status line.
#[derive(Default)]
struct Notes {
    /// The last reload failure, until a reload publishes again.
    reload_failure: Option<String>,
    /// Why the current generation has no host layer, if it has none.
    hosts_unavailable: Option<String>,
    /// Recovery advice for `hosts_unavailable`, derived from the typed failure
    /// before it is flattened to text.
    hosts_recovery: Option<&'static str>,
    /// Set once a reload changed `[database]`, which only takes effect on
    /// restart (the migration policy is process-lifetime).
    database_restart: bool,
}

/// One process's frozen capture plus its live generation store.
pub(crate) struct ProcessAdmission {
    seed: Mutex<ConfigCaptureSeed>,
    reload: Mutex<ReloadFlight>,
    reload_changed: Condvar,
    actor: thegn_core::db::MigrationActor,
    store: AdmissionStore,
    /// The `[database]` policy installed at startup (process-lifetime).
    startup_database: thegn_core::config::DatabaseConfig,
    notes: Mutex<Notes>,
}

#[derive(Default)]
struct ReloadFlight {
    sequence: u64,
    active: bool,
    pending: bool,
    waiters: usize,
    completed: Option<(u64, FlightResult)>,
}

#[derive(Clone)]
enum FlightResult {
    Published(Arc<AdmittedConfig>),
    Superseded,
    Unavailable,
    Failed,
}

/// `install_policy` is true exactly once per process: at startup.
type Admit<'a> = dyn Fn(
        &ConfigCaptureSeed,
        thegn_core::db::MigrationActor,
        bool,
    ) -> Result<CapturedConfig, CaptureFailure>
    + 'a;

/// Outcome of one reload attempt.
pub(crate) enum ReloadOutcome {
    Published(Arc<AdmittedConfig>),
    /// The first report of a failure (worth one diagnostic).
    Failed(CaptureFailure),
    /// A repeat of the failure already reported; stay quiet.
    FailedCoalesced,
    /// Another publication won the compare-and-swap; the store holds a newer
    /// generation (use [`display`]).
    Superseded,
    /// No startup admission happened in this process.
    Unavailable,
}

fn fingerprint(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

impl ProcessAdmission {
    /// Admit once and publish generation 1. Runtime effects are installed by
    /// the caller only after this returns `Ok`.
    fn admit_initial(
        seed: ConfigCaptureSeed,
        actor: thegn_core::db::MigrationActor,
        admit: &Admit<'_>,
    ) -> Result<(Self, Arc<AdmittedConfig>), CaptureFailure> {
        let (admitted, hosts_unavailable) = admit(&seed, actor, true)?.into_parts();
        let process = Self {
            seed: Mutex::new(seed),
            reload: Mutex::new(ReloadFlight::default()),
            reload_changed: Condvar::new(),
            actor,
            store: AdmissionStore::new(),
            startup_database: admitted.config().database.clone(),
            notes: Mutex::new(Notes {
                hosts_recovery: hosts_unavailable.as_ref().and_then(host_store_recovery),
                hosts_unavailable: hosts_unavailable.map(|reason| reason.to_string()),
                ..Notes::default()
            }),
        };
        let published = process
            .store
            .publish(admitted, 0)
            .expect("a fresh store accepts generation 1");
        Ok((process, published))
    }

    fn notes(&self) -> std::sync::MutexGuard<'_, Notes> {
        self.notes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn reload_with(&self, admit: &Admit<'_>) -> ReloadOutcome {
        let (sequence, owner) = {
            let mut flight = self
                .reload
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if flight.active {
                let Some(target) = flight.sequence.checked_add(1) else {
                    return ReloadOutcome::Unavailable;
                };
                let Some(waiters) = flight.waiters.checked_add(1) else {
                    return ReloadOutcome::Unavailable;
                };
                flight.pending = true;
                flight.waiters = waiters;
                while flight.active && flight.sequence < target {
                    flight = self
                        .reload_changed
                        .wait(flight)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                flight.waiters -= 1;
                if !flight.active
                    && flight.pending
                    && flight.sequence.checked_add(1) == Some(target)
                {
                    flight.pending = false;
                    flight.active = true;
                    flight.sequence = target;
                    (target, true)
                } else if flight.sequence == target && flight.active {
                    (target, false)
                } else if let Some((done, result)) = &flight.completed
                    && *done >= target
                {
                    return outcome_for_joiner(result);
                } else {
                    return ReloadOutcome::Unavailable;
                }
            } else {
                let Some(sequence) = flight.sequence.checked_add(1) else {
                    return ReloadOutcome::Unavailable;
                };
                flight.pending = false;
                flight.sequence = sequence;
                flight.active = true;
                (sequence, true)
            }
        };

        if !owner {
            let mut flight = self
                .reload
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while flight.active && flight.sequence == sequence {
                flight = self
                    .reload_changed
                    .wait(flight)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            return flight
                .completed
                .as_ref()
                .filter(|(done, _)| *done >= sequence)
                .map_or(ReloadOutcome::Unavailable, |(_, result)| {
                    outcome_for_joiner(result)
                });
        }

        let guard = ReloadFlightGuard {
            process: self,
            sequence,
            completed: false,
        };
        let outcome = self.reload_capture(admit);
        let result = match &outcome {
            ReloadOutcome::Published(published) => FlightResult::Published(Arc::clone(published)),
            ReloadOutcome::Superseded => FlightResult::Superseded,
            ReloadOutcome::Unavailable => FlightResult::Unavailable,
            _ => FlightResult::Failed,
        };
        guard.complete(result);
        outcome
    }

    fn reload_capture(&self, admit: &Admit<'_>) -> ReloadOutcome {
        // The CAS base is the generation current when capture BEGINS, so a
        // slower concurrent reload can never overwrite a newer publication.
        let observed = self
            .store
            .display()
            .map_or(0, |current| current.revision().generation);
        let result = {
            let seed = self
                .seed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Never re-install the migration policy on reload: it is
            // process-lifetime, and re-canonicalizing a pinned executable
            // mid-rebuild would refuse every later launch.
            admit(&seed, self.actor, false)
        };
        match result {
            Ok(captured) => {
                let (admitted, hosts_unavailable) = captured.into_parts();
                let database_changed = admitted.config().database != self.startup_database;
                match self.store.publish(admitted, observed) {
                    Ok(published) => {
                        let mut notes = self.notes();
                        notes.reload_failure = None;
                        notes.hosts_recovery =
                            hosts_unavailable.as_ref().and_then(host_store_recovery);
                        notes.hosts_unavailable = hosts_unavailable.map(|r| r.to_string());
                        if database_changed && !notes.database_restart {
                            notes.database_restart = true;
                            thegn_core::config::config_warn(
                                "[database] changed: the migration policy takes effect after a restart",
                            );
                        }
                        ReloadOutcome::Published(published)
                    }
                    Err(_) => ReloadOutcome::Superseded,
                }
            }
            Err(failure) => {
                let text = failure.to_string();
                let report = self
                    .store
                    .record_failure(failure_category(&failure), fingerprint(&text));
                self.notes().reload_failure = Some(text);
                match report {
                    FailureReport::First => ReloadOutcome::Failed(failure),
                    FailureReport::Coalesced => ReloadOutcome::FailedCoalesced,
                }
            }
        }
    }

    #[cfg(test)]
    fn reload_waiters(&self) -> usize {
        self.reload
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .waiters
    }

    pub(crate) fn store(&self) -> &AdmissionStore {
        &self.store
    }

    /// The persistent statusbar banner, or `None` when everything is healthy.
    fn banner(&self) -> Option<String> {
        let notes = self.notes();
        match self.store.health() {
            StoreHealth::Degraded { generation, .. } => Some(format!(
                "CONFIG RELOAD FAILED (showing gen {generation}, launches refused): {}",
                notes
                    .reload_failure
                    .as_deref()
                    .unwrap_or("see `thegn config validate`")
            )),
            // Scope claim: only the daemon's per-launch refresh consults
            // `require_launchable` today, so say exactly what degrades.
            StoreHealth::Current { .. } => notes.hosts_unavailable.as_ref().map(|reason| {
                format!(
                    "CONFIG: stored hosts are missing; agent and tool launches are refused and env selections that relied on them will degrade: {reason}"
                )
            }),
            StoreHealth::Empty => None,
        }
    }
}

struct ReloadFlightGuard<'a> {
    process: &'a ProcessAdmission,
    sequence: u64,
    completed: bool,
}

impl ReloadFlightGuard<'_> {
    fn complete(mut self, result: FlightResult) {
        self.finish(result);
        self.completed = true;
    }

    fn finish(&self, result: FlightResult) {
        let mut flight = self
            .process
            .reload
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        flight.completed = Some((self.sequence, result));
        flight.active = false;
        self.process.reload_changed.notify_all();
    }
}

impl Drop for ReloadFlightGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.finish(FlightResult::Failed);
        }
    }
}

fn outcome_for_joiner(result: &FlightResult) -> ReloadOutcome {
    match result {
        FlightResult::Published(published) => ReloadOutcome::Published(Arc::clone(published)),
        FlightResult::Superseded => ReloadOutcome::Superseded,
        FlightResult::Unavailable => ReloadOutcome::Unavailable,
        FlightResult::Failed => ReloadOutcome::FailedCoalesced,
    }
}

static PROCESS: OnceLock<ProcessAdmission> = OnceLock::new();

/// Borrowed CLI inputs for [`admit_process`].
pub(crate) struct ProcessInputs<'a> {
    pub(crate) config: Option<&'a std::path::Path>,
    pub(crate) profile: Option<&'a str>,
    pub(crate) overrides: &'a [String],
    pub(crate) actor: thegn_core::db::MigrationActor,
    pub(crate) read_only_state: bool,
}

/// Capture the host-definition layer after every non-DB layer was admitted.
/// Mutating startup installs the admitted `[database]` policy before opening
/// the store; an explicitly read-only command uses the existing schema view.
///
/// No failure here is a refusal: a policy that cannot be installed, a
/// refused migration, a newer schema, an unopenable store or an invalid
/// stored row all make the host layer *unavailable*. The generation is then
/// published host-less and non-authoritative, which keeps doctor, logs,
/// notify hooks, stdio bridges and `thegn host rm` (the recovery for a bad
/// row) working while new launches are refused and the reason is shown.
fn capture_hosts_from_store(
    cfg: &thegn_core::config::Config,
    actor: thegn_core::db::MigrationActor,
    install_policy: bool,
    read_only_state: bool,
) -> HostLayer {
    use thegn_core::store::HostStore;
    if crate::remote_mode::active() {
        // A remote client launches nothing here, so this machine's stored
        // hosts are irrelevant; reading them would open the state database.
        return HostLayer::Admitted(
            thegn_core::host_definition_snapshot::HostDefinitionsSnapshot::empty(
                thegn_core::db::SCHEMA_VERSION,
            ),
        );
    }
    let db_admission_t0 = std::time::Instant::now();
    if install_policy
        && let Err(error) = thegn_core::db::install_migration_policy(&cfg.database, actor)
    {
        crate::perf_timing::early_startup_phase(
            "db_migration_schema_admission",
            db_admission_t0.elapsed(),
        );
        return HostLayer::Unavailable(HostStoreFailure::MigrationPolicy(bounded_detail(
            &error.to_string(),
        )));
    }
    let open = if read_only_state {
        match thegn_core::db::Db::open_read_only_current() {
            Ok(Some(db)) => Ok(db),
            Ok(None) => thegn_core::db::Db::open_memory(),
            Err(error) => Err(error),
        }
    } else {
        thegn_core::db::Db::open()
    };
    let db = match open {
        Ok(db) => db,
        Err(error) => {
            crate::perf_timing::early_startup_phase(
                "db_migration_schema_admission",
                db_admission_t0.elapsed(),
            );
            return HostLayer::Unavailable(
                match error.downcast_ref::<thegn_core::db::MigrationAccessError>() {
                    Some(thegn_core::db::MigrationAccessError::NewerSchema {
                        observed,
                        supported,
                    }) => HostStoreFailure::NewerSchema {
                        observed: *observed,
                        supported: *supported,
                    },
                    _ if read_only_state
                        && error.chain().any(|cause| {
                            matches!(
                                cause.downcast_ref::<thegn_core::db::ReadOnlyOpenError>(),
                                Some(thegn_core::db::ReadOnlyOpenError::WalWithoutIndex { .. })
                            )
                        }) =>
                    {
                        HostStoreFailure::ReadOnlyWalWithoutIndex
                    }
                    _ if read_only_state
                        && error.chain().any(|cause| {
                            cause
                                .downcast_ref::<rusqlite::Error>()
                                .is_some_and(|error| {
                                    matches!(error, rusqlite::Error::SqliteFailure(code, _)
                                    if code.code == rusqlite::ErrorCode::ReadOnly)
                                })
                        }) =>
                    {
                        HostStoreFailure::ReadOnlyStateUnavailable
                    }
                    _ => HostStoreFailure::Open(bounded_detail(&format!("{error:#}"))),
                },
            );
        }
    };
    crate::perf_timing::early_startup_phase(
        "db_migration_schema_admission",
        db_admission_t0.elapsed(),
    );
    let host_schema_t0 = std::time::Instant::now();
    let hosts = db.host_defs_checked();
    crate::perf_timing::early_startup_phase("db_host_schema_check", host_schema_t0.elapsed());
    match hosts {
        Ok(hosts) => HostLayer::Admitted(hosts),
        Err(error) => HostLayer::Unavailable(HostStoreFailure::Definitions(error)),
    }
}

fn production_admit(
    seed: &ConfigCaptureSeed,
    actor: thegn_core::db::MigrationActor,
    install_policy: bool,
) -> Result<CapturedConfig, CaptureFailure> {
    production_admit_with_state(seed, actor, install_policy, false)
}

fn production_admit_with_state(
    seed: &ConfigCaptureSeed,
    actor: thegn_core::db::MigrationActor,
    install_policy: bool,
    read_only_state: bool,
) -> Result<CapturedConfig, CaptureFailure> {
    seed.admit_staged(
        &crate::platform::config_file_capture::startup_reader(),
        |cfg| {
            Ok(capture_hosts_from_store(
                cfg,
                actor,
                install_policy,
                read_only_state,
            ))
        },
    )
}

/// Admit this process's configuration once and publish generation 1.
///
/// Must run after `profile::reroot` (the capture binds the rerooted profile
/// roots) and before any DB consumer, provider, agent or sandbox launch. A
/// second call (e.g. `open` falling through to the interactive launch)
/// returns the already-published generation.
pub(crate) fn admit_process(
    inputs: ProcessInputs<'_>,
) -> Result<Arc<AdmittedConfig>, CaptureFailure> {
    if let Some(process) = PROCESS.get() {
        return process.store.display().ok_or(CaptureFailure::Admission(
            thegn_core::config_admission::ConfigAdmissionError::TransientIo,
            None,
        ));
    }
    let seed = ConfigCaptureSeed::capture_process(CapturedCliInputs {
        config: inputs.config,
        profile: inputs.profile,
        profile_paths: None,
        overrides: inputs.overrides,
    })?;
    let read_only_state = inputs.read_only_state;
    let admit =
        |seed: &ConfigCaptureSeed, actor: thegn_core::db::MigrationActor, install_policy: bool| {
            production_admit_with_state(
                seed,
                actor,
                install_policy && !read_only_state,
                read_only_state,
            )
        };
    let (process, published) = ProcessAdmission::admit_initial(seed, inputs.actor, &admit)?;
    let (hosts_note, hosts_recovery) = {
        let notes = process.notes();
        (notes.hosts_unavailable.clone(), notes.hosts_recovery)
    };
    if PROCESS.set(process).is_err() {
        // Unreachable in practice (startup is single-threaded and the early
        // return above covers a second call); refuse rather than publish a
        // second, divergent process store.
        return Err(CaptureFailure::Admission(
            thegn_core::config_admission::ConfigAdmissionError::TransientIo,
            None,
        ));
    }
    published.config().install_admitted_runtime();
    // Advisory diagnostics (deprecations, clamped values): already bounded
    // and redacted by admission; errors never reach here.
    for diagnostic in published.trace().diagnostics() {
        thegn_core::config::config_warn(&diagnostic.message);
    }
    if hosts_note.is_some() {
        let recovery = hosts_recovery.unwrap_or("");
        thegn_core::config::config_warn(&format!(
            "stored hosts are unavailable; agent and tool launches are refused and env selections that relied on a stored host will degrade; check the host configuration and retry.{recovery}"
        ));
    }
    Ok(published)
}

/// Operator recovery advice for the host-store failures that have one.
fn host_store_recovery(failure: &HostStoreFailure) -> Option<&'static str> {
    match failure {
        HostStoreFailure::ReadOnlyWalWithoutIndex
            if std::env::var_os("THEGN_SANDBOX").is_some() =>
        {
            Some(
                " The sandbox cannot recover the uncheckpointed WAL; retry through the allowed host or daemon path.",
            )
        }
        HostStoreFailure::ReadOnlyWalWithoutIndex => Some(
            " The read-only state database cannot recover its uncheckpointed WAL; check host state access or retry through the configured host or daemon path.",
        ),
        HostStoreFailure::ReadOnlyStateUnavailable => Some(
            " Read-only state access failed; check host state access or retry through the configured host or daemon path.",
        ),
        _ => None,
    }
}

/// The process store, once startup admission has published.
pub(crate) fn store() -> Option<&'static AdmissionStore> {
    PROCESS.get().map(ProcessAdmission::store)
}

/// The latest admitted snapshot for display/projection consumers (hydration,
/// status). A degraded or host-less generation is included on purpose; new
/// authority must go through [`AdmissionStore::authorize`] / `current`.
pub(crate) fn display() -> Option<Arc<AdmittedConfig>> {
    store().and_then(AdmissionStore::display)
}

/// The persistent statusbar banner for a degraded configuration, if any.
pub(crate) fn banner() -> Option<String> {
    PROCESS.get().and_then(ProcessAdmission::banner)
}

/// Whether `admitted` may authorize a new launch: it must be the store's
/// current, healthy generation with its host layer.
pub(crate) fn require_launchable(admitted: &AdmittedConfig) -> Result<(), String> {
    if admitted.health() == AdmissionHealth::HostsUnavailable {
        return Err(banner().unwrap_or_else(|| {
            "configuration has no admitted host definitions; launches are refused".into()
        }));
    }
    match store() {
        Some(store) => store
            .authorize(&admitted.revision())
            .map(|_| ())
            .map_err(|error| error.to_string()),
        None => Ok(()),
    }
}

/// The configuration for cleanup/teardown that an earlier admitted
/// generation already authorized (VPN deregistration, provider sync-back,
/// close checkpoints, landed-worktree removal). It is the last admitted
/// generation even when a later reload failed — cleanup must stay possible
/// while new authority is refused — and never a default. Only a process
/// without startup admission (unit tests) uses the legacy layered load.
pub(crate) fn cleanup_config() -> thegn_core::config::Config {
    match display() {
        Some(admitted) => admitted.config().clone(),
        None => {
            thegn_core::config::Config::load_layered(&thegn_core::config::ProcessEnv, &[], None)
        }
    }
}

/// Re-admit from the frozen process capture and publish by CAS. Installs the
/// admitted runtime effects only for a published generation.
pub(crate) fn reload() -> ReloadOutcome {
    let Some(process) = PROCESS.get() else {
        return ReloadOutcome::Unavailable;
    };
    let outcome = process.reload_with(&production_admit);
    if let ReloadOutcome::Published(published) = &outcome {
        published.config().install_admitted_runtime();
    }
    outcome
}

/// What a reload outcome delivers to the interactive loop. A `Superseded`
/// reload still delivers — the generation that won the CAS (a wizard host
/// add, a daemon launch) — so the loop's keymap/theme/sidebar never stay on
/// a stale generation. A coalesced failure delivers nothing (the persistent
/// banner already shows it).
pub(crate) fn loop_update(
    outcome: ReloadOutcome,
    current: impl FnOnce() -> Option<Arc<AdmittedConfig>>,
) -> Option<Result<Arc<AdmittedConfig>, String>> {
    match outcome {
        ReloadOutcome::Published(admitted) => Some(Ok(admitted)),
        ReloadOutcome::Failed(error) => Some(Err(error.to_string())),
        ReloadOutcome::Superseded => current().map(Ok),
        ReloadOutcome::FailedCoalesced | ReloadOutcome::Unavailable => None,
    }
}

/// Run the same capture and non-DB admission a configured verb runs, without
/// touching the state DB, and name what it refuses (source + key path). Used
/// by `config validate` and `doctor` so they report exactly what startup
/// would refuse. On success, returns the admission-only warnings (values the
/// runtime clamps) that the file validators do not report. Must run after
/// `profile::reroot`.
pub(crate) fn check_sources(
    config: Option<&std::path::Path>,
    overrides: &[String],
) -> Result<(Vec<String>, thegn_core::config::Config), String> {
    let seed = ConfigCaptureSeed::capture_process(CapturedCliInputs {
        config,
        profile: None,
        profile_paths: None,
        overrides,
    })
    .map_err(|error| error.to_string())?;
    let captured = seed
        .admit_staged(
            &crate::platform::config_file_capture::startup_reader(),
            |_| {
                Ok(HostLayer::Admitted(
                    thegn_core::host_definition_snapshot::HostDefinitionsSnapshot::empty(
                        thegn_core::db::SCHEMA_VERSION,
                    ),
                ))
            },
        )
        .map_err(|error| error.to_string())?;
    let effective_config = captured.config().clone();
    let (admitted, _) = captured.into_parts();
    let warnings = admitted
        .trace()
        .diagnostics()
        .iter()
        .filter(|diagnostic| {
            matches!(
                diagnostic.kind,
                thegn_core::config_admission::DiagnosticKind::Clamped
                    | thegn_core::config_admission::DiagnosticKind::UnknownKey
            )
        })
        .map(|diagnostic| diagnostic.message.clone())
        .collect();
    Ok((warnings, effective_config))
}

/// The typed admission category a capture failure is recorded under.
fn failure_category(
    failure: &CaptureFailure,
) -> thegn_core::config_admission::ConfigAdmissionError {
    use crate::config_capture::ConfigFileReadError as Read;
    use thegn_core::config_admission::ConfigAdmissionError as E;
    match failure {
        CaptureFailure::Admission(error, _) => error.clone(),
        CaptureFailure::SourceAt(Read::TooLarge, _) => E::Oversized,
        CaptureFailure::SourceAt(Read::Changed, _) => E::TransientIo,
        CaptureFailure::SourceAt(_, _) => E::Unreadable,
        CaptureFailure::Input(_) => E::EnvironmentInvalid,
        CaptureFailure::State(_) => E::HostInvalid,
        CaptureFailure::WorktreeStore(_) => E::SemanticInvalid,
    }
}

#[cfg(test)]
#[path = "config_startup_tests.rs"]
mod tests;
