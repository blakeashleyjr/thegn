//! Startup-time DB touch-ups extracted from `run.rs` (pinned by the file-size
//! ratchet): the default-terminal reseed and the newer-schema-DB status note.
//! Both are best-effort and log rather than swallow, so a failing read is
//! diagnosable instead of looking like "no data".

use thegn_core::db::Db;
use thegn_core::store::WorkspaceStore;

/// Whether center-tab panes route through the pane daemon (surviving UI detach)
/// for this process. The single source of truth for that decision, shared by
/// `install_pane_services` (which transport the registry uses) and the
/// launch-spec builders (which drop the bwrap `--die-with-parent` guard on
/// daemon-persistent panes) so the two can't drift.
///
/// Harness kill-switch: the first-frame benchmark and the e2e snapshot suite
/// kill the compositor without a quit path — their panes would detach into
/// never-reaped daemon sessions (one leaked daemon + shell per iteration/case),
/// and the racy "persist" chip would flake the snapshots. Those harnesses opt
/// out via env, forcing plain in-process panes.
///
/// Also off when the control-socket path cannot fit `sun_path` — see
/// `socket_path_fits`, which explains why that degrades instead of failing.
///
/// DESTRUCTIVE toward persisted daemon sessions: ANY launch with the route
/// disabled — `[daemon] enabled = false`, `THEGN_NO_DAEMON=1`, or
/// `THEGN_BENCH_FIRST_FRAME_EXIT` — claims each persisted daemon-backed pane
/// record at materialize and best-effort KILLS its daemon session (see
/// `handlers::provision::drain_specs`). The alternative was worse: the pane
/// respawned in-process while the daemon copy kept running forever under the
/// untimed default lease, invisible after the next persist pruned the record.
/// But it means a one-off `THEGN_NO_DAEMON=1` debugging run against a real
/// state dir stops the user's persisted daemon sessions — the harnesses only
/// stay side-effect-free because they isolate `XDG_STATE_HOME` (no daemon,
/// nothing persisted, so the connect-only kill is a no-op).
///
/// The over-long-socket case is side-effect-free for the same reason: a path
/// that can never be bound can never have carried a live daemon, so there is no
/// session for the drain to connect to and kill.
pub(crate) fn daemon_active(cfg: &thegn_core::config::Config) -> bool {
    // An explicit scoped peer replaces local discovery/startup. Requests fail
    // through that peer and never fall back to the local admin daemon. It is
    // checked first: `--connect` is a request for this invocation, so panes
    // follow it to the same peer as the view stream whatever the local
    // `[daemon]` default says.
    if crate::cmd::session::selected_control_addr().is_some() {
        return true;
    }
    if !cfg.daemon.enabled
        || std::env::var_os("THEGN_BENCH_FIRST_FRAME_EXIT").is_some()
        || std::env::var_os("THEGN_NO_DAEMON").is_some()
    {
        return false;
    }
    socket_path_fits(cfg) && daemon_socket_usable(cfg)
}

pub(crate) fn daemon_socket_usable(cfg: &thegn_core::config::Config) -> bool {
    if crate::daemon::daemon_socket_usable(&cfg.daemon) {
        return true;
    }
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| {
        let legacy = crate::daemon::legacy_socket_state() == crate::daemon::LegacySocketState::Live;
        if legacy {
            thegn_core::msg::warn(
                "pane daemon disabled: an old daemon is still using the legacy socket; detach its panes, run `thegn daemon stop`, then restart thegn. Panes will run in-process until restart.",
            );
        } else {
            thegn_core::msg::warn(
                "pane daemon disabled: no secure private control socket location is available. Panes will run in-process; set XDG_RUNTIME_DIR to an owner-only directory.",
            );
        }
    });
    false
}

/// Whether the resolved control socket fits the platform's `sun_path` bound.
///
/// A path over the limit can never be bound, and the failure is otherwise
/// invisible AND misleading: the daemon is spawned through `util::detached`
/// (all three stdio streams nulled), so its `bind` error goes to `/dev/null`,
/// and `ensure_daemon` reports the 3s health-poll timeout instead — which reads
/// like a slow machine. Every pane would then become an error husk, one 3s
/// stall at a time. Degrading to in-process panes keeps thegn fully usable and
/// costs only detach/reattach persistence, so decide it here, once, alongside
/// the other opt-outs.
///
/// Cheap enough for the per-pane callers: one env read, path joins and (for the
/// private-tmp fallback) small locator and metadata reads. Deliberately NOT
/// cached, so a live `[daemon] socket` edit is re-evaluated on reload.
fn socket_path_fits(cfg: &thegn_core::config::Config) -> bool {
    use thegn_core::config_daemon::{check_socket_path_len, max_socket_path_len};

    let sock = crate::daemon::socket_path(&cfg.daemon);
    let max = max_socket_path_len(cfg!(target_os = "linux"));
    let Err(too_long) = check_socket_path_len(&sock, max, cfg!(windows)) else {
        return true;
    };
    // Once per process: `install_pane_services` re-runs on every live config
    // reload, and the per-pane callers hit this on each spawn.
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| {
        thegn_core::msg::warn(&format!(
            "pane daemon disabled — control socket path is {} bytes, over this \
             platform's {}-byte limit:\n  {}\nPanes will run in-process (no \
             detach/reattach).\nFix: set [daemon] socket to a shorter path.",
            too_long.len,
            too_long.max,
            sock.display()
        ));
    });
    false
}

/// Install the per-pane service configs on the registry — `[replay]`
/// recording and the `[daemon]` control-plane route — in one call so the
/// startup and live-config-reload paths in `run.rs` can't drift apart.
pub(crate) fn install_pane_services(
    panes: &mut crate::panes::Panes,
    cfg: &thegn_core::config::Config,
) {
    // Provider factories are intentionally EnvProviderConfig-shaped. Republish
    // the top-level custody policy here as well as at initial CLI startup so a
    // live config reload cannot keep using the previous key scope.
    crate::provider_factory::install_managed_key_scope(cfg.credentials.ssh.managed_key_scope);
    panes.set_replay_config(cfg.replay.clone());
    let mut daemon = cfg.daemon.clone();
    daemon.enabled = daemon_active(cfg);
    panes.set_control_addr(crate::cmd::session::selected_control_addr());
    let route_off = !daemon.enabled;
    panes.set_daemon_config(daemon);
    set_aggregate_caps(cfg);
    reap_legacy_projection_mounts();
    if route_off {
        clear_stale_raised_hands();
    }
}

/// Reap pre-digest SSHFS projections once per process. Inspect candidate names
/// here, but leave all filesystem metadata checks to the housekeeping thread.
fn reap_legacy_projection_mounts() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let mounts_dir = thegn_core::util::thegn_dir().join("mounts");
        let entries = match std::fs::read_dir(&mounts_dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                tracing::debug!(%error, path = %mounts_dir.display(), "could not inspect projection mounts at startup");
                return;
            }
        };
        let mut has_legacy_name = false;
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    tracing::debug!(%error, path = %mounts_dir.display(), "could not inspect projection mount entry at startup");
                    continue;
                }
            };
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !thegn_core::projection::is_legacy_mount_component(&name) {
                continue;
            }
            has_legacy_name = true;
            break;
        }
        if !has_legacy_name {
            return;
        }

        let spawn = thegn_core::thread_name::try_spawn_named("thegn-proj-reap", move || {
                crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
                thegn_svc::projection::reap_legacy_mounts(&mounts_dir);
            });
        if let Err(error) = spawn {
            tracing::debug!(%error, "could not start legacy projection mount reaper");
        }
    });
}

/// With the daemon route off, panes run in-process and this process owns an
/// empty session registry — so no `session_attention` row can belong to a live
/// session, and any that survives (a daemon that was killed, or a previous run
/// before the route was disabled) would nag forever with nothing left to answer
/// it (THE-68). The daemon's own boot does the same clear for the route-on case.
///
/// Once per process (`install_pane_services` re-runs on every live config
/// reload) and off-thread, because nothing may open SQLite on the event loop.
fn clear_stale_raised_hands() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        thegn_core::thread_name::try_spawn_named("thegn-attn-boot", || {
            crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
            if let Ok(db) = thegn_core::db::Db::open() {
                // best-effort: the table is disposable derived state; a
                // failed clear costs one stale hand until the next boot.
                let _ = thegn_core::store::NotificationStore::clear_all_session_attention(&db);
                // Same empty registry: retire the inbox rows dead sessions or
                // removed worktrees left behind (THE-2732).
                if let Err(error) = db.resolve_orphan_attention(|_| false) {
                    tracing::debug!(%error, "attention backlog sweep failed");
                }
            }
            // best-effort: spawn: a failed spawn costs one stale hand until the next boot (cost described above)
        })
        .ok();
    });
}

/// Scheduler + IO weight for the shared slice, relative to the default 100 that
/// every other user unit carries. Half-weight: when the machine is contended,
/// the desktop (browser, compositor, terminals) wins and thegn's builds yield —
/// but when nothing else wants the CPU, builds still get the whole quota. This
/// is the cheap half of "stop the box grinding to a halt": a quota bounds the
/// *ceiling*, a weight decides who loses when everyone wants it at once.
const SLICE_WEIGHT: u32 = 50;

#[derive(Clone, Copy)]
struct AggregateCapProbes {
    hard_cap_available: bool,
    inside_thegn_slice: bool,
    physical_ncpu: usize,
}

fn read_aggregate_cap_probes() -> AggregateCapProbes {
    use thegn_core::sandbox_cpucap as sandbox;
    let hard_cap_available = sandbox::detect_cpu_cap() == sandbox::CpuCap::ScopeHard;
    let inside_thegn_slice = hard_cap_available && sandbox::inside_thegn_slice();
    AggregateCapProbes {
        hard_cap_available,
        inside_thegn_slice,
        physical_ncpu: if hard_cap_available && !inside_thegn_slice {
            sandbox::physical_ncpu()
        } else {
            0
        },
    }
}

/// Establish the aggregate ceilings for all worktree panes: set the shared
/// [`thegn_core::sandbox_cpucap::CPU_SLICE`] properties once, with the systemd
/// write off-loop. Panes join the slice in `sandbox::enter_argv` and background
/// jobs (the merge gate, agent handoffs) via `wrap_background_argv`; this sets
/// their common bound.
/// Best-effort and idempotent — host probes are cached even when nesting or the
/// current config skips publication, and a published latch exits before those
/// reads on later config reloads.
/// An older/missing systemd or no cgroup `cpu` delegation just means the caps
/// silently don't bite (surfaced by `thegn doctor`).
///
/// **Two guards keep this idempotent ACROSS processes, which is the part that
/// bit.** `thegn.slice` is one user-level unit and `systemctl set-property` is
/// last-writer-wins, so every thegn on the login session writes the same object
/// — and `XDG_STATE_HOME` isolation isolates state, not systemd, so a `just
/// start` dev instance, `test/smoke.sh` or an e2e run rewrote the live session's
/// ceiling. Combined with a core count that shrank inside each nested scope,
/// the ceiling ratcheted down a step per nested launch until the user had to
/// raise it by hand with `systemctl`. So:
///
/// 1. a nested instance (`inside_thegn_slice`)
///    never publishes — it is already inside the ceiling it would be rewriting;
/// 2. the count comes from the hardware
///    (`physical_ncpu`), not from
///    `available_parallelism`, which reports the *current cgroup's* quota.
fn aggregate_slice_properties(
    quota: Option<&str>,
    mem_high: Option<&str>,
    swap_max: Option<&str>,
    mem_high_cleared: bool,
    swap_cleared: bool,
) -> Option<Vec<String>> {
    if quota.is_none()
        && mem_high.is_none()
        && swap_max.is_none()
        && !mem_high_cleared
        && !swap_cleared
    {
        return None;
    }
    let mut props = Vec::new();
    if let Some(q) = quota {
        props.push(format!("CPUQuota={q}"));
    }
    match (mem_high, mem_high_cleared) {
        (Some(m), _) => props.push(format!("MemoryHigh={m}")),
        (None, true) => props.push("MemoryHigh=infinity".to_string()),
        (None, false) => {}
    }
    match swap_max {
        Some(m) => props.push(format!("MemorySwapMax={m}")),
        None => props.push("MemorySwapMax=infinity".to_string()),
    }
    props.push(format!("CPUWeight={SLICE_WEIGHT}"));
    props.push(format!("IOWeight={SLICE_WEIGHT}"));
    Some(props)
}

fn set_aggregate_caps(cfg: &thegn_core::config::Config) {
    use thegn_core::sandbox_cpucap as sandbox;
    static PUBLISHED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    static PROBES: std::sync::OnceLock<AggregateCapProbes> = std::sync::OnceLock::new();
    set_aggregate_caps_with(
        cfg,
        &PUBLISHED,
        &PROBES,
        read_aggregate_cap_probes,
        |props, summary| {
            tokio::task::spawn_blocking(move || {
                // off-loop: blocking child wait runs on the spawn_blocking pool.
                #[expect(clippy::disallowed_methods)]
                // `output`, not `status`: systemd says exactly which property it
                // rejected, and set-property applies all properties as one transaction.
                let status = std::process::Command::new("systemctl")
                    .args(["--user", "set-property", "--runtime", sandbox::CPU_SLICE])
                    .args(&props)
                    .output();
                match status {
                    Ok(o) if o.status.success() => tracing::info!(
                        target: "thegn::startup", slice = sandbox::CPU_SLICE, props = %summary,
                        "aggregate resource caps set"
                    ),
                    Ok(o) => tracing::warn!(
                        target: "thegn::startup", code = ?o.status.code(), props = %summary,
                        reason = %String::from_utf8_lossy(&o.stderr).trim(),
                        "systemctl set-property for aggregate resource caps failed \
                         — NO cap is in effect (set-property is all-or-nothing)"
                    ),
                    Err(e) => tracing::warn!(
                        target: "thegn::startup", error = %e,
                        "systemctl set-property for aggregate resource caps failed"
                    ),
                }
            });
        },
    );
}

fn set_aggregate_caps_with(
    cfg: &thegn_core::config::Config,
    published: &std::sync::OnceLock<()>,
    probes: &std::sync::OnceLock<AggregateCapProbes>,
    read_probes: impl FnOnce() -> AggregateCapProbes,
    publish: impl FnOnce(Vec<String>, String),
) {
    use thegn_core::sandbox_cpucap as sandbox;
    if published.get().is_some() {
        return;
    }
    // Cache host facts even when publication is skipped. A later config reload
    // can enable limits without rereading procfs/sysfs on the event loop.
    let host = *probes.get_or_init(read_probes);
    if !host.hard_cap_available {
        return;
    }
    // A thegn launched from inside a thegn pane (or any thegn.slice scope)
    // inherits the ceiling. Republishing from there is the ratchet.
    if host.inside_thegn_slice {
        tracing::info!(
            target: "thegn::startup", slice = sandbox::CPU_SLICE,
            "nested instance — inheriting the aggregate ceiling, not republishing it"
        );
        return;
    }
    let limits = &cfg.sandbox.limits;
    let quota = sandbox::resolve_cpu_total(
        limits.cpu_total.as_deref().unwrap_or("auto"),
        host.physical_ncpu,
    );
    let mem_high = limits
        .memory_total
        .as_deref()
        .and_then(sandbox::resolve_memory_total);
    let swap_max = limits
        .memory_swap_total
        .as_deref()
        .and_then(sandbox::resolve_memory_swap_total);
    // Runtime properties are sticky until reboot; explicit disable must clear
    // a prior aggregate high-water mark even when no other cap is enabled.
    let mem_high_cleared = limits.memory_total.is_some() && mem_high.is_none();
    // An explicit "off" still has to run once so a previously-set runtime
    // `MemorySwapMax` is cleared (set-property --runtime is sticky until reboot).
    let swap_cleared = limits.memory_swap_total.is_some() && swap_max.is_none();
    let Some(props) = aggregate_slice_properties(
        quota.as_deref(),
        mem_high.as_deref(),
        swap_max.as_deref(),
        mem_high_cleared,
        swap_cleared,
    ) else {
        return;
    };
    let summary = props.join(" ");
    if published.set(()).is_err() {
        return;
    }
    publish(props, summary);
}

/// Ensure a default `local` terminal exists so the sidebar's TERMINALS section
/// always has a live entry. Seeding only on an empty table keeps it a one-time
/// default the user can rename or delete; a deliberately-emptied list is
/// reseeded on the next launch ("there is always a local terminal"). On a read
/// error we log and still attempt the reseed rather than silently skipping it —
/// a swallowed error is exactly how the section stayed blank.
pub(crate) fn reseed_default_terminal(db: Option<&Db>) {
    let Some(db) = db else { return };
    let empty = match db.terminals() {
        Ok(t) => t.is_empty(),
        Err(e) => {
            tracing::warn!(target: "thegn::db", error = %e, "reseed: terminals() read failed; attempting seed anyway");
            true
        }
    };
    if empty {
        // best-effort: the DB is a cache; a failed seed just means the sidebar
        // shows its empty-state hint until the next successful launch.
        if let Err(e) = db.put_terminal("local", "local", "", None) {
            warn_terminal_seed_error(e);
        }
    }
}

fn warn_terminal_seed_error(error: impl std::fmt::Display) {
    tracing::warn!(target: "thegn::db", error = %error, "reseed: put_terminal failed");
}

/// A one-line status note when registry rows are quarantined because several
/// worktrees claim one legacy tab name (THE-516). Those worktrees are left on
/// disk and untouched, but they are not routed by that tab, so the user is
/// told rather than left to notice a missing sidebar row. `None` when the
/// registry is clean or unreadable.
pub(crate) fn quarantined_worktree_status(db: Option<&Db>) -> Option<String> {
    let rows = db?.quarantined_worktree_rows().ok()?;
    let first = rows.first()?;
    let more = rows.len().saturating_sub(1);
    Some(format!(
        "⚠ {} worktree(s) quarantined (ambiguous legacy tab), e.g. {}{}; run `thegn doctor` — rename a branch or remove one checkout to clear it",
        rows.len(),
        first.0,
        if more > 0 {
            format!(" (+{more} more)")
        } else {
            String::new()
        }
    ))
}

/// A one-line status note when the on-disk DB was written by a newer-schema
/// build (a different branch sharing this file). `None` when schemas match.
pub(crate) fn schema_mismatch_status(db: Option<&Db>) -> Option<String> {
    let newer = db?.schema_mismatch()?;
    Some(format!(
        "⚠ database schema v{newer} is newer than this build (v{}); some data may be hidden",
        thegn_core::db::SCHEMA_VERSION
    ))
}

#[cfg(test)]
mod scoped_control_origin_tests {
    use super::{aggregate_slice_properties, daemon_active};

    #[test]
    fn explicit_memory_total_disable_resets_sticky_memory_high_alone() {
        assert_eq!(
            aggregate_slice_properties(None, None, None, true, false),
            Some(vec![
                "MemoryHigh=infinity".to_string(),
                "MemorySwapMax=infinity".to_string(),
                format!("CPUWeight={}", super::SLICE_WEIGHT),
                format!("IOWeight={}", super::SLICE_WEIGHT),
            ])
        );
    }

    #[cfg(unix)]
    #[test]
    fn no_scoped_origin_keeps_the_configured_local_daemon_route() {
        let _state = crate::testenv::IsolatedState::with_env_unset(
            &[],
            &[
                "THEGN_CONTROL_ADDR",
                "THEGN_CONTROL_TOKEN",
                "THEGN_NO_DAEMON",
                "THEGN_BENCH_FIRST_FRAME_EXIT",
            ],
        );
        let mut cfg = thegn_core::config::Config::default();
        cfg.daemon.socket = _state
            .root()
            .join("local-daemon.sock")
            .to_string_lossy()
            .into_owned();

        assert!(daemon_active(&cfg));
        assert!(crate::cmd::session::selected_control_addr().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn selected_scoped_origin_bypasses_local_daemon_discovery() {
        let _state = crate::testenv::IsolatedState::with_env_unset(
            &[
                ("THEGN_CONTROL_ADDR", "127.0.0.1:4242"),
                ("THEGN_CONTROL_TOKEN", "fixture-scoped-token"),
            ],
            &["THEGN_NO_DAEMON", "THEGN_BENCH_FIRST_FRAME_EXIT"],
        );
        let mut cfg = thegn_core::config::Config::default();
        cfg.daemon.socket = _state
            .root()
            .join("local-daemon.sock")
            .to_string_lossy()
            .into_owned();

        assert!(daemon_active(&cfg));
        assert!(matches!(
            crate::cmd::session::selected_control_addr(),
            Some(thegn_svc::control::client::ControlAddr::Tcp { addr, token })
                if addr == "127.0.0.1:4242" && token == "fixture-scoped-token"
        ));
        assert!(!_state.root().join("local-daemon.sock").exists());
    }

    /// `--connect` (here via its `THEGN_CONTROL_ADDR` alias) is a request for
    /// this invocation: panes follow the selected peer even when the local
    /// `[daemon]` default is off, so they share it with the view stream rather
    /// than running in-process beside a remote sidebar.
    #[cfg(unix)]
    #[test]
    fn a_selected_peer_routes_panes_even_with_the_local_daemon_disabled() {
        let _state = crate::testenv::IsolatedState::with_env_unset(
            &[
                ("THEGN_CONTROL_ADDR", "127.0.0.1:4242"),
                ("THEGN_CONTROL_TOKEN", "fixture-scoped-token"),
            ],
            &["THEGN_NO_DAEMON", "THEGN_BENCH_FIRST_FRAME_EXIT"],
        );
        let mut cfg = thegn_core::config::Config::default();
        cfg.daemon.enabled = false;
        assert!(daemon_active(&cfg));
    }
}

#[cfg(test)]
mod terminal_seed_log_tests {
    use super::reseed_default_terminal;
    use std::sync::{Arc, Mutex};
    use thegn_core::db::Db;

    #[derive(Clone)]
    struct CapturedEvents(Arc<Mutex<Vec<String>>>);

    impl tracing::Subscriber for CapturedEvents {
        fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _attrs: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            let mut fields = String::new();
            event.record(&mut DisplayFields(&mut fields));
            self.0.lock().unwrap().push(format!(
                "{} {} {fields}",
                event.metadata().target(),
                event.metadata().level()
            ));
        }

        fn enter(&self, _span: &tracing::span::Id) {}

        fn exit(&self, _span: &tracing::span::Id) {}
    }

    struct DisplayFields<'a>(&'a mut String);

    impl tracing::field::Visit for DisplayFields<'_> {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            use std::fmt::Write;
            write!(self.0, " {}={value:?}", field.name()).expect("String writes cannot fail");
        }
    }

    #[test]
    fn production_seed_handler_logs_a_rejected_terminal_insert() {
        let db = Db::open_memory().expect("owned in-memory test database");
        db.conn_for_test()
            .execute_batch(
                "CREATE TRIGGER reject_terminal_seed BEFORE INSERT ON terminals
                 BEGIN SELECT RAISE(ABORT, 'fixture write failure'); END;",
            )
            .expect("install terminal insert rejection");
        let events = Arc::new(Mutex::new(Vec::new()));
        tracing::subscriber::with_default(CapturedEvents(events.clone()), || {
            reseed_default_terminal(Some(&db));
        });

        let events = events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert!(events[0].contains("thegn::db WARN"));
        assert!(events[0].contains("reseed: put_terminal failed"));
        assert!(events[0].contains("fixture write failure"));
    }
}

#[cfg(test)]
mod aggregate_caps_tests {
    use super::{AggregateCapProbes, set_aggregate_caps_with};
    use std::sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn aggregate_caps_reload_after_publication_skips_probes_and_publish() {
        let published = OnceLock::new();
        let probes = OnceLock::new();
        let probe_count = Arc::new(AtomicUsize::new(0));
        let publish_count = Arc::new(AtomicUsize::new(0));
        let mut cfg = thegn_core::config::Config::default();
        cfg.sandbox.limits.cpu_total = Some("2".into());

        for _ in 0..2 {
            let probe_count = probe_count.clone();
            let publish_count = publish_count.clone();
            set_aggregate_caps_with(
                &cfg,
                &published,
                &probes,
                || {
                    probe_count.fetch_add(1, Ordering::SeqCst);
                    AggregateCapProbes {
                        hard_cap_available: true,
                        inside_thegn_slice: false,
                        physical_ncpu: 8,
                    }
                },
                move |_, _| {
                    publish_count.fetch_add(1, Ordering::SeqCst);
                },
            );
        }

        // A fresh probe cache makes the guard ordering observable: a reload
        // that checks publication after probing would invoke this closure.
        let reload_probes = OnceLock::new();
        let reload_probe_count = Arc::new(AtomicUsize::new(0));
        let reload_publish_count = Arc::new(AtomicUsize::new(0));
        let read_count = reload_probe_count.clone();
        let reload_publish = reload_publish_count.clone();
        set_aggregate_caps_with(
            &cfg,
            &published,
            &reload_probes,
            move || {
                read_count.fetch_add(1, Ordering::SeqCst);
                AggregateCapProbes {
                    hard_cap_available: true,
                    inside_thegn_slice: false,
                    physical_ncpu: 8,
                }
            },
            move |_, _| {
                reload_publish.fetch_add(1, Ordering::SeqCst);
            },
        );

        assert_eq!(probe_count.load(Ordering::SeqCst), 1);
        assert_eq!(publish_count.load(Ordering::SeqCst), 1);
        assert_eq!(reload_probe_count.load(Ordering::SeqCst), 0);
        assert_eq!(reload_publish_count.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn skipped_aggregate_publication_caches_probes_and_later_config_can_enable_caps() {
        let published = OnceLock::new();
        let probes = OnceLock::new();
        let probe_count = Arc::new(AtomicUsize::new(0));
        let publish_count = Arc::new(AtomicUsize::new(0));
        let mut cfg = thegn_core::config::Config::default();

        for cpu_total in ["off", "2"] {
            cfg.sandbox.limits.cpu_total = Some(cpu_total.into());
            let probe_count = probe_count.clone();
            let publish_count = publish_count.clone();
            set_aggregate_caps_with(
                &cfg,
                &published,
                &probes,
                || {
                    probe_count.fetch_add(1, Ordering::SeqCst);
                    AggregateCapProbes {
                        hard_cap_available: true,
                        inside_thegn_slice: false,
                        physical_ncpu: 8,
                    }
                },
                move |_, _| {
                    publish_count.fetch_add(1, Ordering::SeqCst);
                },
            );
        }

        assert_eq!(probe_count.load(Ordering::SeqCst), 1);
        assert_eq!(publish_count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn nested_aggregate_cap_skip_caches_host_probe_results() {
        let published = OnceLock::new();
        let probes = OnceLock::new();
        let probe_count = Arc::new(AtomicUsize::new(0));
        let publish_count = Arc::new(AtomicUsize::new(0));
        let cfg = thegn_core::config::Config::default();

        for _ in 0..2 {
            let probe_count = probe_count.clone();
            let publish_count = publish_count.clone();
            set_aggregate_caps_with(
                &cfg,
                &published,
                &probes,
                || {
                    probe_count.fetch_add(1, Ordering::SeqCst);
                    AggregateCapProbes {
                        hard_cap_available: true,
                        inside_thegn_slice: true,
                        physical_ncpu: 8,
                    }
                },
                move |_, _| {
                    publish_count.fetch_add(1, Ordering::SeqCst);
                },
            );
        }

        assert_eq!(probe_count.load(Ordering::SeqCst), 1);
        assert_eq!(publish_count.load(Ordering::SeqCst), 0);
    }
}
