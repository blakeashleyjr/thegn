//! Shared refresh worker and its owned I/O boundary. Scheduling is identical
//! for the live host and the channel-clock integration fixture.
use super::{
    CONTAINER_DF_EVERY_TICKS, CONTAINER_SLOT_MAX_BYTES, ContainerDemand, ContainerRefresh,
    DAEMON_REFRESH_INTERVAL, FLEET_FIRST_SLOT, ISSUE_REFRESH_INTERVAL, RefreshKind,
    STARTUP_FETCH_SLOT, STARTUP_MEASURE_SLOT, StatsTick, USAGE_FIRST_SLOT, WEATHER_FIRST_SLOT,
};
use crate::hydrate_schedule::ScheduleConfig;
use std::num::NonZeroU64;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};
use termwiz::terminal::TerminalWaker;
use tokio::sync::mpsc as tokio_mpsc;

/// Runs on a dedicated OS thread (not `tokio::spawn`) so it can never be starved
/// by the main loop blocking a runtime worker in `poll_input(None)` — true even
/// on a single-core runtime. The thread sleeps in 500ms half-ticks: fine enough
/// for the Telemetry section's live graphs (`stats_live` set while it's open)
/// while the model/PR cadences (default 5s/20s, model tunable via
/// `THEGN_MODEL_REFRESH_MS`, PR via `[watch] pr_interval_secs`) stay whole
/// multiples of the half-tick.
pub(crate) struct RefreshTicker {
    command: CommandSlot,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

enum TickerCommand {
    Replace {
        schedule: ScheduleConfig,
        generation: u64,
    },
}

type CommandSlot = Arc<std::sync::Mutex<Option<TickerCommand>>>;

impl RefreshTicker {
    pub(crate) fn reconfigure(&self, schedule: ScheduleConfig, generation: u64) {
        let mut command = self
            .command
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Reconfiguration intentionally does not wake the worker: it observes
        // the newest projection at its next existing 500ms boundary. In-flight
        // provider calls are allowed to finish and are discarded at their
        // generation fence rather than being hard-cancelled here.
        command.replace(TickerCommand::Replace {
            schedule,
            generation,
        });
    }

    pub(crate) fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for RefreshTicker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[allow(clippy::too_many_arguments)] // one-call-site startup wiring, not an API
pub(crate) fn spawn_refresh_ticker(
    schedule: ScheduleConfig,
    generation: Arc<AtomicU64>,
    tx: tokio_mpsc::UnboundedSender<RefreshKind>,
    stats_tx: tokio_mpsc::UnboundedSender<StatsTick>,
    container_slot: crate::snapshot_slot::SnapshotSlot<ContainerRefresh>,
    daemon_slot: crate::snapshot_slot::SnapshotSlot<crate::chrome::DaemonStatus>,
    stats_interval_ms: std::sync::Arc<std::sync::atomic::AtomicU64>,
    stats_live: std::sync::Arc<std::sync::atomic::AtomicBool>,
    stats_demand: std::sync::Arc<std::sync::atomic::AtomicBool>,
    base_stats_demand: std::sync::Arc<std::sync::atomic::AtomicBool>,
    process_stats_live: std::sync::Arc<std::sync::atomic::AtomicBool>,
    // Set while a per-container-stats surface is visible; gates the expensive
    // `stats --no-stream` + `system df` container enrichment.
    containers_live: std::sync::Arc<std::sync::atomic::AtomicBool>,
    container_demand: std::sync::Arc<std::sync::atomic::AtomicU8>,
    disk_path: std::path::PathBuf,
    waker: TerminalWaker,
) -> RefreshTicker {
    let command = Arc::new(std::sync::Mutex::new(None));
    let stop = Arc::new(AtomicBool::new(false));
    let worker = spawn_worker_with_commands(
        Cadences::from_schedule(&schedule),
        generation,
        command.clone(),
        stop.clone(),
        tx,
        LiveIo {
            stats_tx,
            container_slot,
            container_generation: 0,
            daemon_slot,
            stats_interval_ms,
            stats_live,
            stats_demand,
            base_stats_demand,
            process_stats_live,
            containers_live,
            container_demand,
            disk_path: Some(disk_path),
            sampler: None,
            daemon_pid: None,
            last_stats: None,
            delivery: ContainerDelivery::default(),
            last_footprint_tick: None,
        },
        move || {
            drop(waker.wake());
        },
    );
    RefreshTicker {
        command,
        stop,
        worker,
    }
}

/// Owned ambient boundaries only. All cadence conversion and event scheduling
/// stays in `spawn_worker`; tests replace I/O without replacing that loop.
trait TickerIo: Send + 'static {
    fn background_qos(&mut self);
    fn model_refresh_interval(&self) -> Duration;
    fn prime_stats(&mut self);
    fn prime_daemon(&mut self);
    fn now_secs(&self) -> i64;
    fn wait_tick(&mut self, tick: Duration) -> bool;
    fn send_daemon(&mut self) -> Result<bool, ()>;
    fn connection_recovery_due(&self) -> bool;
    fn stats_demand(&self) -> bool;
    /// Observe base slow-tier demand every ticker slot, including slots where
    /// stats sampling is gated off, so a later demand rise can force refresh.
    fn sync_slow_metrics_demand(&mut self) {}
    fn send_stats_if_due(&mut self) -> Result<bool, ()>;
    fn container_demand(&self) -> ContainerDemand;
    fn send_containers(&mut self, ticks: u64, demand_rise: bool) -> Result<bool, ()>;
    fn tick_complete(&mut self, _tick: u64) {}
}

struct Cadences {
    ci_every_slots: u64,
    prq_every_slots: Option<u64>,
    auto_fetch_every_slots: Option<u64>,
    clock_period_secs: Arc<AtomicU64>,
    calendar_every_slots: Option<u64>,
    calendar_reminders: bool,
    disk_every_slots: u64,
    loc_every_slots: Option<u64>,
    usage_every_slots: Option<u64>,
    weather_every_slots: Option<u64>,
    fleet_every_slots: Option<u64>,
    pr_every_slots: u64,
}

impl Cadences {
    fn from_schedule(schedule: &ScheduleConfig) -> Self {
        Self {
            ci_every_slots: schedule.ci_every_slots,
            prq_every_slots: schedule.prq_every_slots,
            auto_fetch_every_slots: schedule.auto_fetch_every_slots,
            clock_period_secs: Arc::new(AtomicU64::new(schedule.clock_period_secs)),
            calendar_every_slots: schedule.calendar_every_slots,
            calendar_reminders: schedule.calendar_reminders,
            disk_every_slots: schedule.disk_every_slots,
            loc_every_slots: schedule.loc_every_slots,
            usage_every_slots: schedule.usage_every_slots,
            weather_every_slots: schedule.weather_every_slots,
            fleet_every_slots: schedule.fleet_every_slots,
            pr_every_slots: schedule.pr_every_slots,
        }
    }
}

fn clock_unit(period: &AtomicU64, now: i64) -> i64 {
    let period = thegn_core::time_policy::saturating_i64(u128::from(
        period
            .load(Ordering::Relaxed)
            .clamp(1, thegn_core::time_policy::MAX_CADENCE_SECS),
    ));
    now.div_euclid(period)
}

fn send_tick(
    tx: &tokio_mpsc::UnboundedSender<RefreshKind>,
    generation: u64,
    kind: RefreshKind,
) -> Result<(), ()> {
    let kind = if generation == 0 {
        kind
    } else {
        RefreshKind::Scheduled {
            generation,
            kind: Box::new(kind),
        }
    };
    tx.send(kind).map_err(|_| ())
}

fn due(tick: u64, every: u64, after: u64) -> bool {
    tick >= after && tick.is_multiple_of(every)
}

/// This is the shared production spawner, also used by the hermetic fixture.
/// Retaining its handle lets tests close their clock and join the actual worker.
// Test-only since the scheduler refactor: production now calls the
// generation-aware form directly, and this wrapper keeps the existing
// unfenced regressions meaningful.
#[cfg(test)]
fn spawn_worker(
    cadences: Cadences,
    tx: tokio_mpsc::UnboundedSender<RefreshKind>,
    io: impl TickerIo,
    notify: impl Fn() + Send + 'static,
) -> std::thread::JoinHandle<()> {
    spawn_worker_inner(cadences, 0, None, None, tx, io, notify).expect("test ticker spawned")
}

fn spawn_worker_with_commands(
    cadences: Cadences,
    _generation: Arc<AtomicU64>,
    commands: CommandSlot,
    stop: Arc<AtomicBool>,
    tx: tokio_mpsc::UnboundedSender<RefreshKind>,
    io: impl TickerIo,
    notify: impl Fn() + Send + 'static,
) -> Option<std::thread::JoinHandle<()>> {
    spawn_worker_inner(cadences, 1, Some(commands), Some(stop), tx, io, notify)
}

pub(super) const TICKER_THREAD_NAME: &str = "thegn-ticker";

fn spawn_worker_inner(
    cadences: Cadences,
    generation: u64,
    commands: Option<CommandSlot>,
    stop: Option<Arc<AtomicBool>>,
    tx: tokio_mpsc::UnboundedSender<RefreshKind>,
    mut io: impl TickerIo,
    notify: impl Fn() + Send + 'static,
) -> Option<std::thread::JoinHandle<()>> {
    match thegn_core::thread_name::try_spawn_named(TICKER_THREAD_NAME, move || {
        let _failure = crate::worker_failure::PanicNotify::new(|| {
            tracing::error!(target: "thegn::hydrate", "shared refresh ticker terminated by panic; periodic refresh is unavailable");
            notify();
        });
        let Cadences {
            ci_every_slots,
            prq_every_slots,
            auto_fetch_every_slots,
            clock_period_secs,
            calendar_every_slots,
            calendar_reminders,
            disk_every_slots,
            loc_every_slots,
            usage_every_slots,
            weather_every_slots,
            fleet_every_slots,
            pr_every_slots,
        } = cadences;
        let mut ci_every_slots = ci_every_slots;
        let mut prq_every_slots = prq_every_slots;
        let mut auto_fetch_every_slots = auto_fetch_every_slots;
        let mut clock_period_secs = clock_period_secs;
        let mut calendar_every_slots = calendar_every_slots;
        let mut calendar_reminders = calendar_reminders;
        let mut disk_every_slots = disk_every_slots;
        let mut loc_every_slots = loc_every_slots;
        let mut usage_every_slots = usage_every_slots;
        let mut weather_every_slots = weather_every_slots;
        let mut fleet_every_slots = fleet_every_slots;
        // The 500ms refresh ticker: it only decides when to *ask* for work, and
        // every consumer is off the render path.
        io.background_qos();
        let tick = Duration::from_millis(500);
        let model_every = thegn_core::time_policy::cadence_millis_slots(
            io.model_refresh_interval().as_millis(),
            500,
        );
        // `[watch] pr_interval_secs`, already floored by the projection; the
        // `NonZeroU64` keeps a hand-built schedule from dividing by zero.
        let pr_slots = |slots: u64| NonZeroU64::new(slots).unwrap_or(NonZeroU64::MIN);
        let mut pr_every = pr_slots(pr_every_slots);
        let mut ci_every = ci_every_slots;
        let mut fetch_every = auto_fetch_every_slots;
        let issue_every =
            thegn_core::time_policy::cadence_millis_slots(ISSUE_REFRESH_INTERVAL.as_millis(), 500)
                .get();
        // Floored the same way `[pr_queue] poll_secs` is, so a misconfigured 0
        // can't spin the ticker against the forge's rate limit.
        let mut prq_every = prq_every_slots;
        // Floored the same way, so a misconfigured 0 can't spin against a
        // provider's rate limit. (`CalendarAccount::refresh_secs` already
        // clamps; this is belt-and-braces at the one place that loops.)
        let mut calendar_every = calendar_every_slots;
        // Reminders are checked on a coarse fixed cadence: worst-case 30s
        // lateness is irrelevant for a "10 minutes before" alert, and the check
        // is pure, so this is far cheaper than a per-reminder timer.
        let reminder_every = 60u64;
        // `UsageConfig::effective_poll_secs` already floors this at 60; the
        // `.max(60)` here is the same belt-and-braces as the calendar slot, so
        // the one place that loops can't be made to spin from config.
        let mut usage_every = usage_every_slots;
        let mut weather_every = weather_every_slots;
        let mut fleet_every = fleet_every_slots;
        let container_every = |demand: ContainerDemand| {
            thegn_core::time_policy::cadence_millis_slots(demand.interval().as_millis(), 500).get()
        };
        let mut disk_every = disk_every_slots;
        let mut loc_every = loc_every_slots;
        let daemon_every =
            thegn_core::time_policy::cadence_millis_slots(DAEMON_REFRESH_INTERVAL.as_millis(), 500)
                .get();
        let heal_every = 30; // 15s host-heal consideration (backoff: core::heal)
        let mut ticks: u64 = 0;
        let mut ci_after = 0;
        let mut prq_after = 0;
        let mut fetch_after = 0;
        let mut calendar_after = 0;
        let mut reminder_after = 0;
        let mut disk_after = 0;
        let mut loc_after = 0;
        let mut usage_after = 0;
        let mut weather_after = 0;
        let mut fleet_after = 0;
        let mut active_generation = generation;
        let mut last_container_demand = ContainerDemand::None;
        let mut container_last_sent = None;
        io.prime_stats();
        // Keep the initial clock observation between stats and daemon priming.
        let mut last_clock_unit = clock_unit(&clock_period_secs, io.now_secs());
        io.prime_daemon();
        loop {
            if !io.wait_tick(tick) {
                break;
            }
            if stop
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Acquire))
            {
                break;
            }
            if let Some(commands) = &commands {
                let replacement = commands
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take();
                if let Some(TickerCommand::Replace {
                    schedule,
                    generation,
                }) = replacement
                {
                    let next = Cadences::from_schedule(&schedule);
                    let ci_changed = ci_every_slots != next.ci_every_slots;
                    let prq_changed = prq_every_slots != next.prq_every_slots;
                    let fetch_changed = auto_fetch_every_slots != next.auto_fetch_every_slots;
                    let calendar_changed = calendar_every_slots != next.calendar_every_slots;
                    let disk_changed = disk_every_slots != next.disk_every_slots;
                    let loc_changed = loc_every_slots != next.loc_every_slots;
                    let usage_changed = usage_every_slots != next.usage_every_slots;
                    let weather_changed = weather_every_slots != next.weather_every_slots;
                    let fleet_changed = fleet_every_slots != next.fleet_every_slots;
                    let rearm = |old: u64, new: u64, tick: u64| {
                        (old != new).then_some(tick.saturating_add(new))
                    };
                    let rearm_opt = |old: Option<u64>, new: Option<u64>, tick: u64| {
                        (old != new)
                            .then_some(new.map(|n| tick.saturating_add(n)))
                            .flatten()
                    };
                    ci_after =
                        rearm(ci_every_slots, next.ci_every_slots, ticks).unwrap_or(ci_after);
                    prq_after = rearm_opt(prq_every_slots, next.prq_every_slots, ticks)
                        .unwrap_or(prq_after);
                    fetch_after =
                        rearm_opt(auto_fetch_every_slots, next.auto_fetch_every_slots, ticks)
                            .unwrap_or(fetch_after);
                    calendar_after =
                        rearm_opt(calendar_every_slots, next.calendar_every_slots, ticks)
                            .unwrap_or(calendar_after);
                    if calendar_every_slots != next.calendar_every_slots
                        || calendar_reminders != next.calendar_reminders
                    {
                        reminder_after = next
                            .calendar_every_slots
                            .map(|_| ticks.saturating_add(60))
                            .unwrap_or(0);
                    }
                    disk_after =
                        rearm(disk_every_slots, next.disk_every_slots, ticks).unwrap_or(disk_after);
                    loc_after = rearm_opt(loc_every_slots, next.loc_every_slots, ticks)
                        .unwrap_or(loc_after);
                    usage_after = rearm_opt(usage_every_slots, next.usage_every_slots, ticks)
                        .unwrap_or(usage_after);
                    weather_after = rearm_opt(weather_every_slots, next.weather_every_slots, ticks)
                        .unwrap_or(weather_after);
                    fleet_after = rearm_opt(fleet_every_slots, next.fleet_every_slots, ticks)
                        .unwrap_or(fleet_after);
                    ci_every_slots = next.ci_every_slots;
                    prq_every_slots = next.prq_every_slots;
                    auto_fetch_every_slots = next.auto_fetch_every_slots;
                    clock_period_secs = Arc::new(AtomicU64::new(
                        next.clock_period_secs.load(Ordering::Relaxed),
                    ));
                    calendar_every_slots = next.calendar_every_slots;
                    calendar_reminders = next.calendar_reminders;
                    disk_every_slots = next.disk_every_slots;
                    loc_every_slots = next.loc_every_slots;
                    usage_every_slots = next.usage_every_slots;
                    weather_every_slots = next.weather_every_slots;
                    fleet_every_slots = next.fleet_every_slots;
                    ci_every = ci_every_slots;
                    fetch_every = auto_fetch_every_slots;
                    prq_every = prq_every_slots;
                    calendar_every = calendar_every_slots;
                    disk_every = disk_every_slots;
                    loc_every = loc_every_slots;
                    usage_every = usage_every_slots;
                    weather_every = weather_every_slots;
                    fleet_every = fleet_every_slots;
                    // PR is phase-free (`tick % pr_every`), so a new cadence
                    // simply takes over at its next multiple.
                    pr_every = pr_slots(next.pr_every_slots);
                    if ci_changed {
                        ci_after = ticks.saturating_add(ci_every);
                    }
                    if prq_changed {
                        prq_after = prq_every.map(|n| ticks.saturating_add(n)).unwrap_or(0);
                    }
                    if fetch_changed {
                        fetch_after = fetch_every.map(|n| ticks.saturating_add(n)).unwrap_or(0);
                    }
                    if calendar_changed {
                        calendar_after =
                            calendar_every.map(|n| ticks.saturating_add(n)).unwrap_or(0);
                    }
                    if disk_changed {
                        disk_after = ticks.saturating_add(disk_every);
                    }
                    if loc_changed {
                        loc_after = loc_every.map(|n| ticks.saturating_add(n)).unwrap_or(0);
                    }
                    if usage_changed {
                        usage_after = usage_every.map(|n| ticks.saturating_add(n)).unwrap_or(0);
                    }
                    if weather_changed {
                        weather_after = weather_every.map(|n| ticks.saturating_add(n)).unwrap_or(0);
                    }
                    if fleet_changed {
                        fleet_after = fleet_every.map(|n| ticks.saturating_add(n)).unwrap_or(0);
                    }
                    last_clock_unit = clock_unit(&clock_period_secs, io.now_secs());
                    active_generation = generation;
                }
            }
            ticks = ticks.wrapping_add(1);
            let mut wake = false;
            io.sync_slow_metrics_demand();
            if let Some(work) = crate::refresh_schedule::model_or_pr(ticks, model_every, pr_every) {
                let kind = match work {
                    crate::refresh_schedule::ModelRefresh::Pr => RefreshKind::Pr,
                    crate::refresh_schedule::ModelRefresh::Model => RefreshKind::Model,
                };
                if send_tick(&tx, active_generation, kind).is_err() {
                    break; // loop gone
                }
                wake = true;
            }
            // CI run-history on its own `[ci] poll_interval_secs` cadence (AV
            // group); the refresh itself further coalesces via `[ci] ttl_secs`.
            if due(ticks, ci_every, ci_after) {
                if send_tick(&tx, active_generation, RefreshKind::Ci { force: false }).is_err() {
                    break;
                }
                wake = true;
            }
            if ticks.is_multiple_of(issue_every) {
                if send_tick(&tx, active_generation, RefreshKind::Issues).is_err() {
                    break;
                }
                wake = true;
            }
            if let Some(n) = prq_every
                && due(ticks, n, prq_after)
            {
                if send_tick(&tx, active_generation, RefreshKind::PrQueue).is_err() {
                    break;
                }
                wake = true;
            }
            // Remote poll (`[git] auto_fetch`). The one-shot STARTUP_FETCH_SLOT
            // kick is what makes a freshly-opened session show the night's
            // commits; it deliberately trails the first frame by a few seconds so
            // a network round trip can never sit on the launch path. After that
            // the configured cadence takes over (and sweeps the background
            // worktrees). Both are coalesced per-repo by `remote_poll`.
            if auto_fetch_every_slots.is_some()
                && ((fetch_after == 0 && ticks == STARTUP_FETCH_SLOT)
                    || fetch_every.is_some_and(|n| due(ticks, n, fetch_after)))
            {
                let sweep = ticks != STARTUP_FETCH_SLOT;
                if send_tick(&tx, active_generation, RefreshKind::AutoFetch { sweep }).is_err() {
                    break;
                }
                wake = true;
            }
            // Disk has a ten-minute quiet backoff plus a one-shot startup kick.
            // LOC is event-driven after its one-shot startup kick.
            if (disk_after == 0 && ticks == STARTUP_MEASURE_SLOT)
                || due(ticks, disk_every, disk_after)
            {
                if send_tick(&tx, active_generation, RefreshKind::Disk).is_err() {
                    break;
                }
                wake = true;
            }
            if loc_every.is_some()
                && ((loc_after == 0 && ticks == STARTUP_MEASURE_SLOT)
                    || loc_every.is_some_and(|n| due(ticks, n, loc_after)))
            {
                if send_tick(&tx, active_generation, RefreshKind::Loc { watch: false }).is_err() {
                    break;
                }
                wake = true;
            }
            // AI-account usage. The first poll rides `USAGE_FIRST_SLOT` rather
            // than the cadence so the badge fills within seconds of launch
            // instead of after the first full interval — but deliberately not
            // at tick 0, so a network round trip is never on the launch path.
            if usage_every.is_some_and(|n| {
                (usage_after == 0 && ticks == USAGE_FIRST_SLOT) || due(ticks, n, usage_after)
            }) {
                if send_tick(&tx, active_generation, RefreshKind::UsagePoll).is_err() {
                    break;
                }
                wake = true;
            }
            // Weather, on the same shape: a one-shot startup slot so the widget
            // fills within seconds of launch (from the cache, usually with no
            // request at all), then the floored cadence. `weather_every` is
            // `None` while `[weather]` is off, so a disabled feature emits no
            // slot and costs no idle wake.
            if weather_every.is_some_and(|n| {
                (weather_after == 0 && ticks == WEATHER_FIRST_SLOT) || due(ticks, n, weather_after)
            }) {
                if send_tick(&tx, active_generation, RefreshKind::WeatherPoll).is_err() {
                    break;
                }
                wake = true;
            }
            // Fleet burn badge, same shape: a one-shot startup slot, then the
            // five-minute cadence. `fleet_every` is `None` unless `fleet` is
            // placed in a bar and a provider env exists, so the common machine
            // emits no slot and costs no idle wake.
            if fleet_every.is_some_and(|n| {
                (fleet_after == 0 && ticks == FLEET_FIRST_SLOT) || due(ticks, n, fleet_after)
            }) {
                if send_tick(&tx, active_generation, RefreshKind::FleetPoll).is_err() {
                    break;
                }
                wake = true;
            }
            // Daemon/status refresh: re-resolves the daemon PID for the
            // per-process sampler and updates the chip + modal. A cheap
            // registry read, so it runs every 10 s — with the 30 s disk slot
            // a dead daemon read "healthy" for up to 90 s.
            if ticks.is_multiple_of(daemon_every) {
                match io.send_daemon() {
                    Ok(sent) => wake |= sent,
                    Err(()) => break,
                }
            }
            // Host-heal consideration: O(1) send; the handler no-ops unless a
            // Failed(retryable) host exists (0%-idle invariant preserved).
            if ticks.is_multiple_of(heal_every) {
                if send_tick(&tx, active_generation, RefreshKind::HostHeal).is_err() {
                    break;
                }
                wake = true;
            }
            // Offline recovery: only while offline, throttled. `is_offline()` is
            // a lock-free atomic — an online machine never sends.
            if io.connection_recovery_due() {
                if send_tick(&tx, active_generation, RefreshKind::ConnRecover).is_err() {
                    break;
                }
                wake = true;
            }
            // Coarse backstop for the main-checkout self-heal: the diff watcher
            // catches a `refs/heads/*` move sub-second, but a missed event (a
            // `packed-refs` rewrite, the watcher-retarget window, a network mount)
            // is caught here within the PR cadence. The heal itself is a cheap
            // guarded no-op when the checkout is already coherent (the common case).
            if due(ticks, pr_every.get(), 0)
                && send_tick(&tx, active_generation, RefreshKind::MainRefMoved).is_err()
            {
                break;
            }
            if let Some(n) = calendar_every
                && due(ticks, n, calendar_after)
            {
                if send_tick(&tx, active_generation, RefreshKind::Calendar).is_err() {
                    break;
                }
                wake = true;
            }
            if calendar_every.is_some()
                && calendar_reminders
                && due(ticks, reminder_every, reminder_after)
            {
                if send_tick(&tx, active_generation, RefreshKind::CalendarReminders).is_err() {
                    break;
                }
                wake = true;
            }
            // Clock: fire only when the rendered text would actually change,
            // i.e. when the current wall time crosses a display boundary. Cheap
            // (one `now()` per half-tick, no allocation) and self-correcting
            // across suspend/resume or a wall-clock jump, because it compares
            // absolute units rather than counting elapsed ticks.
            {
                let unit = clock_unit(&clock_period_secs, io.now_secs());
                if unit != last_clock_unit {
                    last_clock_unit = unit;
                    if send_tick(&tx, active_generation, RefreshKind::ClockTick).is_err() {
                        break;
                    }
                    wake = true;
                }
            }
            if io.stats_demand() {
                match io.send_stats_if_due() {
                    Ok(sent) => wake |= sent,
                    Err(()) => break,
                }
            }
            // No consumer means no listing, backend discovery, or wake. Demand
            // rises are served immediately; otherwise each visible tier keeps
            // its own cadence.
            let demand = io.container_demand();
            if demand == ContainerDemand::None {
                last_container_demand = ContainerDemand::None;
                container_last_sent = None;
            } else {
                let demand_rise = demand > last_container_demand;
                let every = container_every(demand);
                if demand_rise
                    || container_last_sent.is_none_or(|last| ticks.saturating_sub(last) >= every)
                {
                    match io.send_containers(ticks, demand_rise) {
                        Ok(changed) => {
                            wake |= changed;
                            container_last_sent = Some(ticks);
                        }
                        Err(()) => break,
                    }
                }
                last_container_demand = demand;
            }
            if wake {
                notify();
            }
            io.tick_complete(ticks);
        }
    }) {
        Ok(worker) => Some(worker),
        Err(error) => {
            tracing::error!(
                target: "thegn::hydrate",
                %error,
                "could not start the refresh ticker; periodic refresh is off"
            );
            None
        }
    }
}

/// The live adapter owns exactly the sampler/channels formerly local to the
/// worker closure. Constructing it performs no I/O; priming stays on the worker.
struct LiveIo {
    stats_tx: tokio_mpsc::UnboundedSender<StatsTick>,
    container_slot: crate::snapshot_slot::SnapshotSlot<ContainerRefresh>,
    /// Monotonic publish generation for `container_slot`.
    container_generation: u64,
    daemon_slot: crate::snapshot_slot::SnapshotSlot<crate::chrome::DaemonStatus>,
    stats_interval_ms: Arc<AtomicU64>,
    stats_live: Arc<AtomicBool>,
    stats_demand: Arc<AtomicBool>,
    base_stats_demand: Arc<AtomicBool>,
    process_stats_live: Arc<AtomicBool>,
    containers_live: Arc<AtomicBool>,
    container_demand: Arc<std::sync::atomic::AtomicU8>,
    disk_path: Option<std::path::PathBuf>,
    sampler: Option<thegn_metrics::StatsSampler>,
    daemon_pid: Option<u32>,
    last_stats: Option<Instant>,
    delivery: ContainerDelivery,
    last_footprint_tick: Option<u64>,
}

/// Change gate for container deliveries: remembers the last snapshot and
/// footprint so an identical refresh is dropped (no send, no loop wake).
#[derive(Default)]
struct ContainerDelivery {
    last_containers: Option<Vec<thegn_core::sandbox::ContainerInfo>>,
    last_footprint: Option<thegn_core::sandbox_manage::ContainerFootprint>,
}

impl ContainerDelivery {
    /// `Some(refresh)` when it must be sent (initial/demand-rise, changed set,
    /// or changed footprint); `None` when nothing the views show changed.
    fn filter(
        &mut self,
        mut refresh: ContainerRefresh,
        detailed: bool,
        demand_rise: bool,
    ) -> Option<ContainerRefresh> {
        let set_changed = demand_rise
            || !self
                .last_containers
                .as_ref()
                .is_some_and(|last| container_snapshot_equal(last, &refresh.containers, detailed));
        self.last_containers = Some(refresh.containers.clone());
        let footprint_changed = refresh
            .footprint
            .as_ref()
            .is_some_and(|footprint| self.last_footprint.as_ref() != Some(footprint));
        if footprint_changed {
            self.last_footprint = refresh.footprint;
        } else {
            refresh.footprint = None;
        }
        (set_changed || footprint_changed).then_some(refresh)
    }
}

/// Check the slot cap before the delivery gate records the listing or
/// footprint. An oversized refresh must not become the value carried by a
/// later accepted tick.
fn prepare_container_refresh(
    delivery: &mut ContainerDelivery,
    refresh: ContainerRefresh,
    detailed: bool,
    demand_rise: bool,
) -> Result<Option<ContainerRefresh>, usize> {
    let bytes = container_refresh_bytes(&refresh);
    if bytes > CONTAINER_SLOT_MAX_BYTES {
        return Err(bytes);
    }
    let Some(refresh) = delivery.filter(refresh, detailed, demand_rise) else {
        return Ok(None);
    };
    Ok(Some(merge_container_refresh(
        delivery.last_footprint,
        refresh,
    )))
}

fn container_snapshot_equal(
    left: &[thegn_core::sandbox::ContainerInfo],
    right: &[thegn_core::sandbox::ContainerInfo],
    detailed: bool,
) -> bool {
    left.len() == right.len()
        && left.iter().zip(right).all(|(a, b)| {
            a.name == b.name
                && a.backend == b.backend
                && a.image == b.image
                && a.status == b.status
                && a.ours == b.ours
                && a.mounts == b.mounts
                && (!detailed || (a.cpu == b.cpu && a.mem == b.mem && a.net == b.net))
        })
}

impl LiveIo {
    fn read_daemon(&mut self) -> Option<crate::chrome::DaemonStatus> {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| thegn_core::time_policy::saturating_i64(d.as_millis()))
            .unwrap_or(0);
        let scopes = crate::daemon::scope_aliases();
        let status = thegn_core::db::Db::open().and_then(|db| {
            let statuses = scopes
                .iter()
                .map(|scope| crate::handlers::status::snapshot(&db, scope, now_ms))
                .collect::<anyhow::Result<Vec<_>>>()?;
            Ok(statuses
                .into_iter()
                .find(|status| status.present || status.stale)
                .unwrap_or_default())
        });
        match status {
            Ok(status) => {
                self.daemon_pid = status.pid;
                if let Some(sampler) = self.sampler.as_mut() {
                    sampler.set_daemon_pid(status.pid);
                }
                Some(status)
            }
            Err(error) => {
                tracing::warn!(target: "thegn::hydrate", %error, "daemon registry read failed; keeping last status");
                None
            }
        }
    }
}

impl TickerIo for LiveIo {
    fn background_qos(&mut self) {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
    }

    fn model_refresh_interval(&self) -> Duration {
        super::model_refresh_interval()
    }

    fn prime_stats(&mut self) {
        self.last_stats = Some(Instant::now());
    }

    fn prime_daemon(&mut self) {
        if let Some(status) = self.read_daemon() {
            let bytes = daemon_status_bytes(&status);
            self.daemon_slot.publish(0, status, bytes);
        }
    }

    fn now_secs(&self) -> i64 {
        chrono::Local::now().timestamp()
    }

    fn wait_tick(&mut self, tick: Duration) -> bool {
        std::thread::sleep(tick);
        true
    }

    fn send_daemon(&mut self) -> Result<bool, ()> {
        if let Some(status) = self.read_daemon() {
            let bytes = daemon_status_bytes(&status);
            self.daemon_slot.publish(0, status, bytes);
            // SnapshotSlot owns the empty-to-full wake; do not pulse again
            // through the ticker's aggregate notification path.
            Ok(false)
        } else {
            Ok(false)
        }
    }

    fn connection_recovery_due(&self) -> bool {
        thegn_core::connectivity::is_offline() && thegn_core::connectivity::should_probe()
    }

    fn stats_demand(&self) -> bool {
        self.stats_demand.load(Ordering::Relaxed)
    }

    fn sync_slow_metrics_demand(&mut self) {
        if let Some(sampler) = self.sampler.as_mut() {
            sampler.set_slow_metrics_enabled(self.base_stats_demand.load(Ordering::Relaxed));
        }
    }

    fn send_stats_if_due(&mut self) -> Result<bool, ()> {
        if !self.stats_demand.load(Ordering::Relaxed) {
            return Ok(false);
        }
        let interval =
            Duration::from_millis(self.stats_interval_ms.load(Ordering::Relaxed).max(500));
        let live = self.stats_live.load(Ordering::Relaxed);
        if !live
            && self
                .last_stats
                .is_some_and(|last| last.elapsed() < interval)
        {
            return Ok(false);
        }
        self.last_stats = Some(Instant::now());
        if self.sampler.is_none() {
            let mut sampler = thegn_metrics::StatsSampler::new(
                self.disk_path.take().expect("stats demand owns disk path"),
            );
            sampler.set_daemon_pid(self.daemon_pid);
            self.sampler = Some(sampler);
        }
        let sampler = self.sampler.as_mut().expect("sampler initialized");
        sampler.set_slow_metrics_enabled(self.base_stats_demand.load(Ordering::Relaxed));
        let process_live = self.process_stats_live.load(Ordering::Relaxed);
        sampler.set_process_metrics_enabled(process_live);
        if process_live {
            sampler.set_tracked(
                thegn_core::proc_registry::tracked()
                    .into_iter()
                    .map(|tracked| thegn_metrics::TrackedSpec {
                        pid: tracked.pid,
                        group: tracked.group.to_string(),
                    })
                    .collect(),
            );
        }
        let snap = {
            let _guard = crate::perf::measure(crate::perf::Subsys::Stats);
            sampler.sample()
        };
        let tick = StatsTick::now(snap);
        crate::apps::feed_observe_sample(
            tick.at_ms,
            &tick.snap,
            if live { 0.5 } else { interval.as_secs_f64() },
        );
        self.stats_tx.send(tick).map_err(|_| ())?;
        Ok(true)
    }

    fn container_demand(&self) -> ContainerDemand {
        ContainerDemand::from_signal(self.container_demand.load(Ordering::Relaxed))
    }

    fn send_containers(&mut self, ticks: u64, demand_rise: bool) -> Result<bool, ()> {
        let live = self.containers_live.load(Ordering::Relaxed);
        let df_every = thegn_core::time_policy::cadence_millis_slots(
            super::CONTAINER_DETAIL_REFRESH_INTERVAL.as_millis(),
            500,
        )
        .get()
            * CONTAINER_DF_EVERY_TICKS;
        let footprint_due = live
            && self
                .last_footprint_tick
                .is_none_or(|last| ticks.saturating_sub(last) >= df_every);
        if footprint_due {
            self.last_footprint_tick = Some(ticks);
        }
        let refresh = {
            let _guard = crate::perf::measure(crate::perf::Subsys::Container);
            let containers = if live {
                thegn_core::sandbox::running_containers_with_stats()
            } else {
                thegn_core::sandbox::running_containers()
            };
            let footprint = footprint_due.then(thegn_core::sandbox::container_footprint);
            ContainerRefresh {
                containers,
                footprint,
            }
        };
        // Validate before the gate mutates its remembered listing/footprint.
        let refresh =
            match prepare_container_refresh(&mut self.delivery, refresh, live, demand_rise) {
                Ok(Some(refresh)) => refresh,
                Ok(None) => return Ok(false),
                Err(bytes) => {
                    tracing::debug!(
                        target: "thegn::hydrate",
                        bytes,
                        "container snapshot over the slot cap; keeping the last value"
                    );
                    return Ok(false);
                }
            };
        // Latest-wins: an unconsumed snapshot is replaced outright, so the
        // preparation step carries a footprint-less tick forward. The
        // producer never `take()`s, so it cannot race the consumer or reset
        // the slot's pending wake (one wake per empty-to-full change).
        let bytes = container_refresh_bytes(&refresh);
        self.container_generation = self.container_generation.saturating_add(1);
        // Size was checked above and the generation only rises, so this
        // stores or replaces.
        self.container_slot
            .publish(self.container_generation, refresh, bytes);
        // SnapshotSlot owns the empty-to-full wake; do not pulse again
        // through the ticker's aggregate notification path.
        Ok(false)
    }
}

/// Carry the last delivered footprint into a footprint-less snapshot. The
/// listing is replaced wholesale, but `footprint: None` means "no update this
/// tick", so a latest-wins replacement must not drop a footprint the loop may
/// not have taken yet. Re-delivering an unchanged footprint is a no-op for the
/// consumer (it only applies a footprint that differs from the model's).
fn merge_container_refresh(
    carried: Option<thegn_core::sandbox_manage::ContainerFootprint>,
    mut next: ContainerRefresh,
) -> ContainerRefresh {
    if next.footprint.is_none() {
        next.footprint = carried;
    }
    next
}

/// Approximate retained size of a container snapshot for the slot's byte cap.
fn container_refresh_bytes(refresh: &ContainerRefresh) -> usize {
    std::mem::size_of_val(refresh)
        + refresh.containers.len().saturating_mul(512)
        + std::mem::size_of::<thegn_core::sandbox_manage::ContainerFootprint>()
}

fn daemon_status_bytes(status: &crate::chrome::DaemonStatus) -> usize {
    std::mem::size_of_val(status)
        + status.version.len()
        + status.hostname.len()
        + status.endpoint.len()
        + status.tcp_addr.len()
        + status.control_origin.len()
        + status.daemon_id.len()
        + status.scope.len()
}

#[cfg(test)]
#[path = "hydrate_refresh_ticker_tests.rs"]
mod tests;
