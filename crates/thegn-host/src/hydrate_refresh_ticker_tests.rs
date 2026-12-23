//! Real production-thread regression with a finite, owned clock. No fixture
//! starts a sampler, opens a database, resolves credentials, or runs a provider.
use super::*;
use crate::hydrate_schedule::{generation_is_current, scheduled_delivery};
use std::sync::{Mutex, mpsc};
use thegn_core::config::{CalendarAccount, CalendarProviderKind, Config};

const LIMIT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Observations {
    priming: Vec<&'static str>,
    qos_thread: Option<String>,
    daemon: Vec<u64>,
    containers: Vec<u64>,
    container_wakes: Vec<bool>,
    stats: Vec<u64>,
    stats_wakes: usize,
    slow_refreshes: Vec<u64>,
}

struct FixtureIo {
    permits: mpsc::Receiver<()>,
    ack: mpsc::SyncSender<u64>,
    finished: mpsc::SyncSender<()>,
    observed: Arc<Mutex<Observations>>,
    demand: Arc<std::sync::atomic::AtomicU8>,
    stats_demand: Arc<std::sync::atomic::AtomicBool>,
    base_stats_demand: Arc<std::sync::atomic::AtomicBool>,
    sampler_started: bool,
    slow_enabled: bool,
    force_slow: bool,
    container_changed: Arc<std::sync::atomic::AtomicBool>,
    tick: u64,
}
impl Drop for FixtureIo {
    fn drop(&mut self) {
        // Nonblocking terminal receipt, including a worker panic before priming.
        self.finished.try_send(()).unwrap_or(());
    }
}
impl TickerIo for FixtureIo {
    fn background_qos(&mut self) {
        let mut observed = self.observed.lock().unwrap();
        observed.priming.push("qos");
        observed.qos_thread = std::thread::current().name().map(str::to_owned);
    }
    fn model_refresh_interval(&self) -> Duration {
        Duration::from_secs(1)
    }
    fn prime_stats(&mut self) {
        self.observed.lock().unwrap().priming.push("stats");
    }
    fn prime_daemon(&mut self) {
        self.observed.lock().unwrap().priming.push("daemon");
    }
    fn now_secs(&self) -> i64 {
        if self.tick == 0 {
            self.observed.lock().unwrap().priming.push("clock");
        }
        1_800_000_000 + i64::try_from(self.tick / 2).unwrap()
    }
    fn wait_tick(&mut self, tick: Duration) -> bool {
        assert_eq!(tick, Duration::from_millis(500));
        match self.permits.recv_timeout(LIMIT) {
            Ok(()) => {
                self.tick += 1;
                true
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => false,
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("fixture clock was not released"),
        }
    }
    fn send_daemon(&mut self) -> Result<bool, ()> {
        self.observed.lock().unwrap().daemon.push(self.tick);
        Ok(true)
    }
    fn connection_recovery_due(&self) -> bool {
        false
    }
    fn stats_demand(&self) -> bool {
        self.stats_demand.load(Ordering::Relaxed)
    }
    fn sync_slow_metrics_demand(&mut self) {
        let enabled = self.base_stats_demand.load(Ordering::Relaxed);
        if self.sampler_started && enabled && !self.slow_enabled {
            self.force_slow = true;
        }
        if self.sampler_started {
            self.slow_enabled = enabled;
        }
    }
    fn send_stats_if_due(&mut self) -> Result<bool, ()> {
        if !self.sampler_started {
            self.sampler_started = true;
            self.slow_enabled = self.base_stats_demand.load(Ordering::Relaxed);
        }
        let mut observed = self.observed.lock().unwrap();
        observed.stats.push(self.tick);
        observed.stats_wakes = observed.stats_wakes.saturating_add(1);
        if self.force_slow {
            observed.slow_refreshes.push(self.tick);
            self.force_slow = false;
        }
        Ok(true)
    }
    fn container_demand(&self) -> ContainerDemand {
        ContainerDemand::from_signal(self.demand.load(Ordering::Relaxed))
    }
    fn send_containers(&mut self, ticks: u64, demand_rise: bool) -> Result<bool, ()> {
        // Evaluate the swap first: a demand rise consumes the pending change.
        let pending = self.container_changed.swap(false, Ordering::Relaxed);
        let changed = demand_rise || pending;
        let mut observed = self.observed.lock().unwrap();
        observed.containers.push(ticks);
        observed.container_wakes.push(changed);
        Ok(changed)
    }
    fn tick_complete(&mut self, tick: u64) {
        assert_eq!(tick, self.tick);
        self.ack
            .try_send(tick)
            .expect("one outstanding fixture slot");
    }
}

struct Fixture {
    permits: Option<mpsc::SyncSender<()>>,
    ack: mpsc::Receiver<u64>,
    finished: mpsc::Receiver<()>,
    worker: Option<std::thread::JoinHandle<()>>,
    refresh: tokio_mpsc::UnboundedReceiver<RefreshKind>,
    observed: Arc<Mutex<Observations>>,
    wakes: Arc<std::sync::atomic::AtomicUsize>,
    demand: Arc<std::sync::atomic::AtomicU8>,
    stats_demand: Arc<std::sync::atomic::AtomicBool>,
    base_stats_demand: Arc<std::sync::atomic::AtomicBool>,
    container_changed: Arc<std::sync::atomic::AtomicBool>,
    events: Vec<(u64, &'static str)>,
    tick: u64,
}
impl Fixture {
    fn start(cfg: &Config) -> Self {
        let (permits, clock) = mpsc::sync_channel(1);
        let (ack, receipts) = mpsc::sync_channel(1);
        let (finished, completion) = mpsc::sync_channel(1);
        let (tx, refresh) = tokio_mpsc::unbounded_channel();
        let observed = Arc::new(Mutex::new(Observations::default()));
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let demand = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let stats_demand = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let base_stats_demand = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let container_changed = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let notify = wakes.clone();
        // Exactly the config-to-effective-cadence projection used by the live
        // ScheduleOwner. The worker consumes slots, not raw TTLs.
        let cadences = Cadences::from_schedule(&ScheduleConfig::from_config(cfg));
        let worker = spawn_worker(
            cadences,
            tx,
            FixtureIo {
                permits: clock,
                ack,
                finished,
                observed: observed.clone(),
                demand: demand.clone(),
                stats_demand: stats_demand.clone(),
                base_stats_demand: base_stats_demand.clone(),
                sampler_started: false,
                slow_enabled: true,
                force_slow: false,
                container_changed: container_changed.clone(),
                tick: 0,
            },
            move || {
                notify.fetch_add(1, Ordering::Relaxed);
            },
        );
        Self {
            permits: Some(permits),
            ack: receipts,
            finished: completion,
            worker: Some(worker),
            refresh,
            observed,
            wakes,
            demand,
            stats_demand,
            base_stats_demand,
            container_changed,
            events: Vec::new(),
            tick: 0,
        }
    }

    fn advance_to(&mut self, end: u64) {
        let deadline = Instant::now() + LIMIT;
        while self.tick < end {
            self.permits
                .as_ref()
                .unwrap()
                .try_send(())
                .expect("ticker accepts one slot");
            self.tick += 1;
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert_eq!(
                self.ack
                    .recv_timeout(remaining)
                    .expect("production ticker stopped before slot completed"),
                self.tick
            );
            while let Ok(event) = self.refresh.try_recv() {
                let name = match event {
                    RefreshKind::Model => "model",
                    RefreshKind::Pr => "pr",
                    RefreshKind::MainRefMoved => "main-ref",
                    RefreshKind::HostHeal => "heal",
                    RefreshKind::Ci { force: false } => "ci",
                    RefreshKind::PrQueue => "prq",
                    RefreshKind::Issues => "issues",
                    RefreshKind::Calendar => "calendar",
                    RefreshKind::CalendarReminders => "reminder",
                    RefreshKind::CalendarReminderResult { .. } => "reminder-result",
                    RefreshKind::FleetPoll => "fleet",
                    RefreshKind::AutoFetch { sweep: false } => "fetch-startup",
                    RefreshKind::AutoFetch { sweep: true } => "fetch",
                    RefreshKind::Disk => "disk",
                    RefreshKind::Loc { watch: false } => "loc",
                    RefreshKind::ClockTick => "clock",
                    other => panic!("unexpected production tick event: {other:?}"),
                };
                self.events.push((self.tick, name));
            }
        }
    }

    fn ticks(&self, name: &str) -> Vec<u64> {
        self.events
            .iter()
            .filter_map(|(tick, found)| (*found == name).then_some(*tick))
            .collect()
    }

    fn set_demand(&self, demand: ContainerDemand) {
        self.demand.store(demand.signal(), Ordering::Relaxed);
    }

    fn finish(&mut self) {
        // Disconnecting the fixture clock releases a parked worker, including
        // on assertion unwinding. No producer can leave another slot pending.
        drop(self.permits.take());
        if let Some(worker) = self.worker.take() {
            self.finished
                .recv_timeout(LIMIT)
                .expect("ticker retained after clock shutdown");
            worker.join().expect("production ticker panicked");
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        // Always close/join, but avoid a second panic during assertion unwinding.
        if std::thread::panicking() {
            drop(self.permits.take());
            if let Some(worker) = self.worker.take()
                && self.finished.recv_timeout(LIMIT).is_ok()
            {
                drop(worker.join());
            }
        } else {
            self.finish();
        }
    }
}

fn configured() -> Config {
    let mut cfg = Config::default();
    cfg.ci.poll_interval_secs = 5;
    cfg.pr_queue.enabled = true;
    cfg.pr_queue.poll_interval_secs = 15;
    cfg.calendar.enabled = true;
    cfg.calendar.refresh_interval_secs = 60;
    cfg.calendar.reminders_enabled = true;
    cfg.calendar.accounts = vec![CalendarAccount {
        name: "fixture".into(),
        provider: CalendarProviderKind::Ics,
        path: "unused-fixture.ics".into(),
        ..Default::default()
    }];
    cfg.weather.enabled = true;
    cfg.weather.refresh_interval_secs = 600;
    cfg.git.auto_fetch = false;
    cfg.loc.enabled = false;
    cfg
}

#[test]
fn summary_container_equality_ignores_metrics_but_detail_equality_includes_them() {
    let row = thegn_core::sandbox::ContainerInfo {
        name: "thegn-wt".into(),
        image: "image:v1".into(),
        status: "Up 5 seconds (healthy)".into(),
        ours: true,
        backend: "docker".into(),
        cpu: "1%".into(),
        mem: "2MiB".into(),
        net: "3KB".into(),
        containment: "worktree+caches".into(),
        mounts: String::new(),
    };
    let mut metrics_changed = row.clone();
    metrics_changed.cpu = "8%".into();
    assert!(container_snapshot_equal(
        std::slice::from_ref(&row),
        std::slice::from_ref(&metrics_changed),
        false
    ));
    assert!(!container_snapshot_equal(
        std::slice::from_ref(&row),
        &[metrics_changed],
        true
    ));
    let mut image_changed = row.clone();
    image_changed.image = "image:v2".into();
    assert!(!container_snapshot_equal(&[row], &[image_changed], false));
}

fn sample_container(name: &str) -> thegn_core::sandbox::ContainerInfo {
    thegn_core::sandbox::ContainerInfo {
        name: name.into(),
        image: "image:v1".into(),
        status: "Up 5 seconds".into(),
        ours: true,
        backend: "docker".into(),
        cpu: "1%".into(),
        mem: "2MiB".into(),
        net: "3KB".into(),
        containment: "worktree+caches".into(),
        mounts: String::new(),
    }
}

#[test]
fn container_delivery_gates_on_set_and_footprint_change() {
    let mut delivery = ContainerDelivery::default();
    let refresh = |rows: Vec<_>| ContainerRefresh {
        containers: rows,
        footprint: None,
    };
    // Initial snapshot is always delivered (even if empty).
    assert!(delivery.filter(refresh(vec![]), false, true).is_some());
    // Identical set without a demand rise: dropped (no send, no wake).
    assert!(delivery.filter(refresh(vec![]), false, false).is_none());
    // Demand rise re-delivers an identical set.
    assert!(delivery.filter(refresh(vec![]), false, true).is_some());
    // A changed set is delivered; repeating it is not.
    let one = vec![sample_container("a")];
    assert!(
        delivery
            .filter(refresh(one.clone()), false, false)
            .is_some()
    );
    assert!(
        delivery
            .filter(refresh(one.clone()), false, false)
            .is_none()
    );
    // Metrics only matter while detailed.
    let mut hot = one.clone();
    hot[0].cpu = "90%".into();
    assert!(
        delivery
            .filter(refresh(hot.clone()), false, false)
            .is_none()
    );
    // (the snapshot is remembered even when dropped, so change it again)
    let mut hotter = hot;
    hotter[0].cpu = "95%".into();
    assert!(delivery.filter(refresh(hotter), true, false).is_some());
    // A footprint-only change is delivered; an identical one is stripped/dropped.
    let fp = thegn_core::sandbox_manage::ContainerFootprint::default();
    let with_fp = |fp: &thegn_core::sandbox_manage::ContainerFootprint| ContainerRefresh {
        containers: vec![sample_container("a")],
        footprint: Some(*fp),
    };
    let sent = delivery.filter(with_fp(&fp), true, false);
    assert!(sent.is_some_and(|r| r.footprint.is_some()));
    assert!(delivery.filter(with_fp(&fp), true, false).is_none());
}

#[test]
fn container_demand_resolves_from_visible_surfaces() {
    use ContainerDemand::{Detail, None as Nothing, Summary};
    // (panel, monitor, monitor Containers tab, sandbox section, active OCI) -> demand
    assert_eq!(
        ContainerDemand::resolve(false, false, false, false, true),
        Nothing
    );
    assert_eq!(
        ContainerDemand::resolve(true, false, false, false, true),
        Summary
    );
    // Panel open but the active worktree is not container-backed: no listing.
    assert_eq!(
        ContainerDemand::resolve(true, false, false, false, false),
        Nothing
    );
    assert_eq!(
        ContainerDemand::resolve(true, true, true, false, false),
        Detail
    );
    assert_eq!(
        ContainerDemand::resolve(false, true, true, false, false),
        Detail
    );
    // Another monitor tab keeps Containers present at Summary cadence.
    assert_eq!(
        ContainerDemand::resolve(false, true, false, false, false),
        Summary
    );
    assert_eq!(
        ContainerDemand::resolve(true, true, false, false, false),
        Summary
    );
    assert_eq!(
        ContainerDemand::resolve(true, true, false, false, true),
        Summary
    );
    // The Sandbox section body (machine-global rows) needs 5 s, any backend.
    assert_eq!(
        ContainerDemand::resolve(true, false, false, true, false),
        Detail
    );
    assert_eq!(
        ContainerDemand::resolve(true, false, false, true, true),
        Detail
    );
}

#[test]
fn switching_to_an_oci_worktree_with_the_panel_open_lists_promptly() {
    let mut fixture = Fixture::start(&configured());
    // Non-OCI active worktree, panel open: nothing listed.
    fixture.set_demand(ContainerDemand::resolve(true, false, false, false, false));
    fixture.advance_to(35);
    assert!(fixture.observed.lock().unwrap().containers.is_empty());
    // Switch to an OCI-backed worktree: prompt listing on the next slot.
    fixture.set_demand(ContainerDemand::resolve(true, false, false, false, true));
    fixture.advance_to(36);
    assert_eq!(fixture.observed.lock().unwrap().containers, vec![36]);
}

#[test]
fn sandbox_section_demand_lists_at_the_detail_cadence() {
    let mut fixture = Fixture::start(&configured());
    fixture.set_demand(ContainerDemand::resolve(true, false, false, true, false));
    fixture.advance_to(11);
    assert_eq!(fixture.observed.lock().unwrap().containers, vec![1, 11]);
}

#[test]
fn no_container_demand_never_lists_or_wakes_for_container_slots() {
    let mut fixture = Fixture::start(&configured());
    fixture.advance_to(40);
    let observed = fixture.observed.lock().unwrap();
    assert!(
        observed.containers.is_empty(),
        "unexpected listings: {:?}",
        observed.containers
    );
    assert!(observed.container_wakes.is_empty());
    // Every wake must be attributable to some other slot (a scheduled refresh
    // event or the daemon send); none is left over for the container slot.
    let mut other: std::collections::BTreeSet<u64> =
        fixture.events.iter().map(|(tick, _)| *tick).collect();
    other.extend(observed.daemon.iter().copied());
    assert_eq!(
        fixture.wakes.load(Ordering::Relaxed),
        other.len(),
        "a wake with no non-container cause means the container slot woke the loop"
    );
}

#[test]
fn summary_demand_uses_sixty_second_cadence() {
    let mut fixture = Fixture::start(&configured());
    fixture.set_demand(ContainerDemand::Summary);
    fixture.advance_to(120);
    assert_eq!(fixture.observed.lock().unwrap().containers, vec![1]);
    fixture.advance_to(121);
    assert_eq!(fixture.observed.lock().unwrap().containers, vec![1, 121]);
}

#[test]
fn detail_demand_uses_five_second_cadence() {
    let mut fixture = Fixture::start(&configured());
    fixture.set_demand(ContainerDemand::Detail);
    fixture.advance_to(11);
    assert_eq!(fixture.observed.lock().unwrap().containers, vec![1, 11]);
}

#[test]
fn rising_container_demand_lists_immediately() {
    let mut fixture = Fixture::start(&configured());
    fixture.set_demand(ContainerDemand::Summary);
    fixture.advance_to(1);
    fixture.advance_to(35);
    fixture.set_demand(ContainerDemand::Detail);
    fixture.advance_to(36);
    assert_eq!(fixture.observed.lock().unwrap().containers, vec![1, 36]);
}

#[test]
fn identical_container_snapshot_does_not_wake_but_a_change_does() {
    let mut fixture = Fixture::start(&configured());
    fixture.set_demand(ContainerDemand::Detail);
    fixture.advance_to(1);
    fixture.advance_to(11);
    fixture.container_changed.store(true, Ordering::Relaxed);
    fixture.advance_to(21);
    let observed = fixture.observed.lock().unwrap();
    assert_eq!(observed.container_wakes, vec![true, false, true]);
}

#[test]
fn idle_tick_schedules_no_new_wake() {
    let mut fixture = Fixture::start(&configured());
    fixture.advance_to(1);

    assert!(
        fixture.events.is_empty(),
        "an idle slot schedules no refresh"
    );
    assert_eq!(
        fixture.wakes.load(Ordering::Relaxed),
        0,
        "an idle slot does not pulse the event-loop waker"
    );
}

#[test]
fn adversarial_cadences_keep_the_running_shared_ticker_delivering_unrelated_work() {
    for value in [1u64 << 61, u64::MAX] {
        for family in ["ci", "prq", "calendar-global", "calendar-account", "all"] {
            let mut cfg = configured();
            if matches!(family, "ci" | "all") {
                cfg.ci.poll_interval_secs = value;
            }
            if matches!(family, "prq" | "all") {
                cfg.pr_queue.poll_interval_secs = value;
            }
            if matches!(family, "calendar-global" | "all") {
                cfg.calendar.refresh_interval_secs = value;
            }
            if family == "calendar-account" {
                cfg.calendar.accounts[0].refresh_interval_secs = value;
            }
            let mut ticker = Fixture::start(&cfg);
            ticker.advance_to(80);
            assert_eq!(ticker.ticks("pr"), [40, 80], "{family} {value}");
            assert_eq!(ticker.ticks("main-ref"), [40, 80], "{family} {value}");
            assert_eq!(ticker.ticks("heal"), [30, 60], "{family} {value}");
            assert!(
                ticker.ticks("model").contains(&78),
                "{family} {value}: later model work missing"
            );
            if !matches!(family, "ci" | "all") {
                assert_eq!(ticker.ticks("ci"), [10, 20, 30, 40, 50, 60, 70, 80]);
            }
            assert_eq!(
                ticker.observed.lock().unwrap().priming,
                ["qos", "stats", "clock", "daemon"]
            );
            assert_eq!(ticker.observed.lock().unwrap().daemon, [20, 40, 60, 80]);
            assert_eq!(ticker.wakes.load(Ordering::Relaxed), 40);
            ticker.finish();
        }
    }
}

#[test]
fn disabled_optional_cadences_remain_silent_in_the_running_shared_ticker() {
    let mut cfg = configured();
    cfg.pr_queue.enabled = false;
    cfg.calendar.enabled = false;
    cfg.weather.enabled = false;
    let mut ticker = Fixture::start(&cfg);
    ticker.advance_to(120);
    for name in [
        "prq",
        "calendar",
        "reminder",
        "fleet",
        "fetch",
        "fetch-startup",
        "loc",
    ] {
        assert!(
            ticker.ticks(name).is_empty(),
            "disabled {name} emitted work"
        );
    }
    assert_eq!(ticker.ticks("pr"), [40, 80, 120]);
    assert_eq!(ticker.ticks("clock"), [120]);
    assert!(ticker.ticks("issues").is_empty());
    ticker.finish();
}

#[test]
fn startup_and_periodic_requests_coalesce_in_the_running_shared_ticker() {
    let mut cfg = configured();
    cfg.git.auto_fetch = true;
    cfg.git.auto_fetch_interval_secs = 3;
    let mut ticker = Fixture::start(&cfg);
    ticker.advance_to(120);
    assert_eq!(ticker.ticks("fetch-startup"), [STARTUP_FETCH_SLOT]);
    assert!(!ticker.ticks("fetch").contains(&STARTUP_FETCH_SLOT));
    assert_eq!(ticker.ticks("prq"), [30, 60, 90, 120]);
    assert_eq!(ticker.ticks("calendar"), [120]);
    assert!(ticker.ticks("issues").is_empty());
    assert!(!ticker.ticks("model").contains(&120));
    assert_eq!(ticker.ticks("pr"), [40, 80, 120]);
    ticker.finish();
}

fn scheduled_name(kind: &RefreshKind) -> Option<&'static str> {
    match kind {
        RefreshKind::ClockTick => Some("clock"),
        RefreshKind::Ci { force: false } => Some("ci"),
        RefreshKind::PrQueue => Some("pr_queue"),
        RefreshKind::AutoFetch { .. } => Some("auto_fetch"),
        RefreshKind::Calendar => Some("calendar"),
        RefreshKind::CalendarReminders => Some("calendar_reminders"),
        RefreshKind::Disk => Some("disk"),
        RefreshKind::Loc { .. } => Some("loc"),
        RefreshKind::FleetPoll => Some("fleet"),
        _ => None,
    }
}

#[test]
fn live_owner_reloads_every_ticker_class_through_the_event_envelope() {
    let old = ScheduleConfig {
        clock_period_secs: 1,
        ci_every_slots: 2,
        prq_every_slots: Some(3),
        auto_fetch_every_slots: Some(4),
        calendar_every_slots: Some(5),
        calendar_reminders: false,
        disk_every_slots: 6,
        loc_every_slots: Some(7),
        fleet_every_slots: Some(10),
        pr_every_slots: 40,
    };
    let new = ScheduleConfig {
        clock_period_secs: 2,
        ci_every_slots: 4,
        prq_every_slots: Some(5),
        auto_fetch_every_slots: Some(6),
        calendar_every_slots: Some(7),
        calendar_reminders: true,
        disk_every_slots: 8,
        loc_every_slots: Some(9),
        fleet_every_slots: Some(12),
        pr_every_slots: 20,
    };

    let (permits, clock) = mpsc::sync_channel(1);
    let (ack, receipts) = mpsc::sync_channel(1);
    let (finished, completion) = mpsc::sync_channel(1);
    let (tx, mut refresh) = tokio_mpsc::unbounded_channel();
    let envelope_tx = tx.clone();
    let observed = Arc::new(Mutex::new(Observations::default()));
    let commands = Arc::new(Mutex::new(None));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker = spawn_worker_with_commands(
        Cadences::from_schedule(&old),
        Arc::new(AtomicU64::new(1)),
        commands.clone(),
        stop.clone(),
        tx,
        FixtureIo {
            permits: clock,
            ack,
            finished,
            observed,
            demand: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            stats_demand: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            base_stats_demand: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            sampler_started: false,
            slow_enabled: true,
            force_slow: false,
            container_changed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            tick: 0,
        },
        || {},
    )
    .expect("test ticker spawned");
    let ticker = RefreshTicker {
        command: commands,
        stop,
        worker: Some(worker),
    };
    let mut owner = crate::hydrate_schedule::ScheduleOwner::from_test(
        ticker,
        old.clone(),
        Arc::new(AtomicU64::new(1)),
    );
    // Exercise the same admission helper used after a successful host reload:
    // a same-cadence Usage scope change still replaces the ticker generation,
    // a cadence change advances it once, and an unchanged reload is a no-op.
    let old_config = thegn_core::config::Config::default();
    let mut usage_scope_configs = Vec::new();
    let mut usage_scope_config = old_config.clone();
    usage_scope_config.usage.allow_network = true;
    usage_scope_configs.push(("network permission", usage_scope_config.clone()));
    usage_scope_config
        .usage
        .profile_roots
        .push("/synthetic/usage-root".into());
    usage_scope_configs.push(("profile root", usage_scope_config.clone()));
    usage_scope_config
        .usage
        .codex_homes
        .push("/synthetic/codex-home".into());
    usage_scope_configs.push(("codex home", usage_scope_config.clone()));
    usage_scope_config
        .usage
        .accounts
        .push(thegn_core::usage::UsageAccount {
            name: "synthetic".into(),
            provider: "codex".into(),
            dir: "/synthetic/account".into(),
            ..Default::default()
        });
    usage_scope_configs.push(("account", usage_scope_config.clone()));
    usage_scope_config
        .usage
        .providers
        .push("synthetic-provider".into());
    usage_scope_configs.push(("provider", usage_scope_config));

    let mut cadence_config = usage_scope_configs.last().unwrap().1.clone();
    cadence_config.ci.poll_interval_secs += 30;
    let mut previous_usage = old_config.usage.clone();
    for (label, scope_config) in &usage_scope_configs {
        assert_eq!(
            ScheduleConfig::from_config(&old_config),
            ScheduleConfig::from_config(scope_config),
            "{label} edit changed the effective ticker cadence"
        );
        owner.reconfigure_after_config_reload(
            old.clone(),
            &previous_usage,
            &scope_config.usage,
            false,
        );
        previous_usage.clone_from(&scope_config.usage);
    }
    assert_ne!(
        ScheduleConfig::from_config(&usage_scope_configs.last().unwrap().1),
        ScheduleConfig::from_config(&cadence_config),
        "CI cadence edit did not change the effective ticker cadence"
    );
    owner.reconfigure_after_config_reload(
        new.clone(),
        &cadence_config.usage,
        &cadence_config.usage,
        true,
    );
    owner.reconfigure_after_config_reload(new, &cadence_config.usage, &cadence_config.usage, false);
    let stale = RefreshKind::Scheduled {
        generation: 1,
        kind: Box::new(RefreshKind::Ci { force: false }),
    };
    envelope_tx.send(stale).unwrap();

    let mut admitted = std::collections::BTreeSet::new();
    let mut stale_dropped = 0;
    for tick in 1..=100 {
        permits.send(()).unwrap();
        assert_eq!(receipts.recv_timeout(LIMIT).unwrap(), tick);
        while let Ok(event) = refresh.try_recv() {
            let RefreshKind::Scheduled { generation, kind } = event else {
                continue;
            };
            if !owner.is_current(generation) {
                stale_dropped += 1;
                continue;
            }
            if let Some(name) = scheduled_name(&kind) {
                admitted.insert(name);
            }
        }
    }

    // The event-loop admission rule is the same one used by run.rs: stale
    // scheduled envelopes are discarded, while current-generation envelopes
    // reach each of the seven named ticker consumers.
    assert_eq!(stale_dropped, 1, "stale envelope was admitted after reload");
    assert_eq!(
        admitted,
        [
            "auto_fetch",
            "calendar",
            "calendar_reminders",
            "ci",
            "clock",
            "disk",
            "loc",
            "pr_queue",
            "fleet",
        ]
        .into_iter()
        .collect()
    );
    assert!(
        owner.is_current(1 + usage_scope_configs.len() as u64 + 1),
        "scope changes and cadence replacement must each advance exactly once"
    );

    // Disable all optional ticker classes while the same production worker is
    // alive. The next command boundary must silence the old schedule without
    // creating replacement wakeups.
    owner.reconfigure_effective(ScheduleConfig {
        clock_period_secs: 60,
        ci_every_slots: 4,
        prq_every_slots: None,
        auto_fetch_every_slots: None,
        calendar_every_slots: None,
        calendar_reminders: false,
        disk_every_slots: 8,
        loc_every_slots: None,
        fleet_every_slots: None,
        pr_every_slots: 40,
    });
    let mut disabled = std::collections::BTreeSet::new();
    for tick in 101..=140 {
        permits.send(()).unwrap();
        assert_eq!(receipts.recv_timeout(LIMIT).unwrap(), tick);
        while let Ok(event) = refresh.try_recv() {
            if let RefreshKind::Scheduled { generation, kind } = event
                && owner.is_current(generation)
                && let Some(name) = scheduled_name(&kind)
            {
                disabled.insert(name);
            }
        }
    }
    for name in [
        "pr_queue",
        "auto_fetch",
        "calendar",
        "calendar_reminders",
        "loc",
        "fleet",
    ] {
        assert!(!disabled.contains(name), "disabled {name} still emitted");
    }
    drop(permits);
    owner.shutdown();
    completion.recv_timeout(LIMIT).unwrap();
}

#[test]
fn refresh_ticker_runs_on_its_named_thread() {
    let mut fixture = Fixture::start(&configured());
    fixture.advance_to(1);
    assert_eq!(
        fixture.observed.lock().unwrap().qos_thread.as_deref(),
        Some(TICKER_THREAD_NAME)
    );
    fixture.finish();
}

#[test]
fn monitor_on_another_tab_lists_at_summary_cadence_until_containers_is_shown() {
    let mut fixture = Fixture::start(&configured());
    fixture.set_demand(ContainerDemand::resolve(false, true, false, false, false));
    fixture.advance_to(11);
    assert_eq!(fixture.observed.lock().unwrap().containers, vec![1]);

    fixture.set_demand(ContainerDemand::resolve(false, true, true, false, false));
    fixture.advance_to(12);
    assert_eq!(fixture.observed.lock().unwrap().containers, vec![1, 12]);
}

#[test]
fn owner_shutdown_supersedes_every_scheduled_fence() {
    let ticker = RefreshTicker {
        command: Arc::new(Mutex::new(None)),
        stop: Arc::new(AtomicBool::new(false)),
        worker: None,
    };
    let mut owner = crate::hydrate_schedule::ScheduleOwner::from_test(
        ticker,
        ScheduleConfig::from_config(&Config::default()),
        Arc::new(AtomicU64::new(1)),
    );
    let fence = (owner.fence(), 1_u64);

    assert!(generation_is_current(Some(&fence)));
    owner.shutdown();

    assert!(!generation_is_current(Some(&fence)));
    assert!(!owner.is_current(1));
    assert!(scheduled_delivery(Some(&fence), RefreshKind::Ci { force: false }).is_none());
    assert!(generation_is_current(None));
}

#[test]
fn owner_drop_supersedes_its_fence() {
    let ticker = RefreshTicker {
        command: Arc::new(Mutex::new(None)),
        stop: Arc::new(AtomicBool::new(false)),
        worker: None,
    };
    let owner = crate::hydrate_schedule::ScheduleOwner::from_test(
        ticker,
        ScheduleConfig::from_config(&Config::default()),
        Arc::new(AtomicU64::new(1)),
    );
    let fence = (owner.fence(), 1_u64);

    assert!(generation_is_current(Some(&fence)));
    drop(owner);

    assert!(!generation_is_current(Some(&fence)));
}

fn footprint(containers: u64) -> thegn_core::sandbox_manage::ContainerFootprint {
    thegn_core::sandbox_manage::ContainerFootprint {
        containers,
        ..Default::default()
    }
}

fn container_refresh(
    names: &[&str],
    footprint: Option<thegn_core::sandbox_manage::ContainerFootprint>,
) -> ContainerRefresh {
    ContainerRefresh {
        containers: names.iter().map(|name| sample_container(name)).collect(),
        footprint,
    }
}

fn container_names(refresh: &ContainerRefresh) -> Vec<String> {
    refresh.containers.iter().map(|c| c.name.clone()).collect()
}

#[test]
fn merge_container_refresh_carries_footprint_forward() {
    // (carried footprint, next footprint, expected merged footprint)
    let cases = [
        // Next has no update: the carried footprint is kept.
        (Some(footprint(1)), None, Some(footprint(1))),
        // Next carries its own footprint: it wins.
        (Some(footprint(1)), Some(footprint(2)), Some(footprint(2))),
        // Nothing carried: still none, or next's own.
        (None, None, None),
        (None, Some(footprint(3)), Some(footprint(3))),
    ];
    for (carried, next, expected) in cases {
        let merged = merge_container_refresh(carried, container_refresh(&["new"], next));
        assert_eq!(merged.footprint, expected);
        // The listing itself is always the newest one.
        assert_eq!(container_names(&merged), vec!["new".to_owned()]);
    }
}

#[test]
fn container_slot_two_publishes_without_take_keep_one_value_and_one_wake() {
    let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&wakes);
    let slot =
        crate::snapshot_slot::SnapshotSlot::with_waker(CONTAINER_SLOT_MAX_BYTES, move || {
            counted.fetch_add(1, Ordering::Relaxed);
        });
    // The producer's shape: run the delivery gate, carry its last footprint
    // into a footprint-less tick, then publish (never take).
    let mut delivery = ContainerDelivery::default();
    let mut publish = |generation: u64, refresh: ContainerRefresh| {
        let refresh = delivery
            .filter(refresh, false, false)
            .expect("changed set is delivered");
        let merged = merge_container_refresh(delivery.last_footprint, refresh);
        let bytes = container_refresh_bytes(&merged);
        slot.publish(generation, merged, bytes)
    };
    assert_eq!(
        publish(1, container_refresh(&["a"], Some(footprint(7)))),
        crate::snapshot_slot::PublishOutcome::Stored
    );
    // The consumer never took the first snapshot: the second replaces it,
    // keeping its footprint, and does not pulse again.
    assert_eq!(
        publish(2, container_refresh(&["b"], None)),
        crate::snapshot_slot::PublishOutcome::Replaced
    );
    assert_eq!(wakes.load(Ordering::Relaxed), 1);
    let (generation, refresh) = slot.take().expect("latest container snapshot");
    assert_eq!(generation, 2);
    assert_eq!(container_names(&refresh), vec!["b".to_owned()]);
    assert_eq!(refresh.footprint, Some(footprint(7)));
    assert!(slot.take().is_none());
}

#[test]
fn oversized_refresh_does_not_replace_the_carried_footprint() {
    let slot = crate::snapshot_slot::SnapshotSlot::with_waker(CONTAINER_SLOT_MAX_BYTES, || {});
    let mut delivery = ContainerDelivery::default();
    let first = prepare_container_refresh(
        &mut delivery,
        container_refresh(&["a"], Some(footprint(1))),
        false,
        true,
    )
    .expect("small initial refresh fits the slot")
    .expect("initial listing is delivered");
    let first_bytes = container_refresh_bytes(&first);
    assert_eq!(
        slot.publish(1, first, first_bytes),
        crate::snapshot_slot::PublishOutcome::Stored
    );

    let oversized_rows = vec![sample_container("oversized"); 8192];
    let oversized = ContainerRefresh {
        containers: oversized_rows,
        footprint: Some(footprint(2)),
    };
    assert!(container_refresh_bytes(&oversized) > CONTAINER_SLOT_MAX_BYTES);
    assert!(prepare_container_refresh(&mut delivery, oversized, false, false).is_err());

    let final_refresh =
        prepare_container_refresh(&mut delivery, container_refresh(&["c"], None), false, false)
            .expect("small final refresh fits the slot")
            .expect("changed listing is delivered");
    let final_bytes = container_refresh_bytes(&final_refresh);
    assert_eq!(
        slot.publish(2, final_refresh, final_bytes),
        crate::snapshot_slot::PublishOutcome::Replaced
    );

    let (generation, published) = slot.take().expect("final container refresh");
    assert_eq!(generation, 2);
    assert_eq!(container_names(&published), vec!["c".to_owned()]);
    assert_eq!(published.footprint, Some(footprint(1)));
}

#[test]
fn container_refresh_bytes_scales_with_listing() {
    let small = container_refresh(&["a"], None);
    let large = container_refresh(&["a", "b", "c"], None);
    assert!(container_refresh_bytes(&large) > container_refresh_bytes(&small));
    assert!(container_refresh_bytes(&large) < CONTAINER_SLOT_MAX_BYTES);
}

fn fly_env() -> thegn_core::config::EnvConfig {
    thegn_core::config::EnvConfig {
        provider: thegn_core::config::EnvProviderConfig {
            api_version: None,
            provider: "fly".into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn fleet_poll_fires_at_its_first_slot_then_on_cadence_only_when_armed() {
    // Default bars place `fleet`, but with no provider env there is no slot.
    let mut ticker = Fixture::start(&configured());
    ticker.advance_to(80);
    assert!(ticker.ticks("fleet").is_empty());
    ticker.finish();

    let mut cfg = configured();
    cfg.env.insert("fly-dev".into(), fly_env());
    let mut ticker = Fixture::start(&cfg);
    ticker.advance_to(600);
    // 15 s first slot, then the five-minute (600-slot) cadence.
    assert_eq!(ticker.ticks("fleet"), [FLEET_FIRST_SLOT, 600]);
    ticker.finish();
}

#[test]
fn pr_cadence_follows_the_watch_interval() {
    let mut cfg = configured();
    cfg.watch.pr_interval_secs = 10;
    let mut ticker = Fixture::start(&cfg);
    ticker.advance_to(80);
    assert_eq!(ticker.ticks("pr"), [20, 40, 60, 80]);
    assert_eq!(ticker.ticks("main-ref"), [20, 40, 60, 80]);
    ticker.finish();
}

#[test]
fn stats_worker_stays_idle_without_consumers_and_resumes_on_demand() {
    let cfg = configured();
    let mut ticker = Fixture::start(&cfg);
    ticker.advance_to(4);
    {
        let observed = ticker.observed.lock().unwrap();
        assert!(observed.stats.is_empty());
        assert_eq!(observed.stats_wakes, 0);
    }

    ticker.stats_demand.store(true, Ordering::Relaxed);
    ticker.advance_to(6);
    {
        let observed = ticker.observed.lock().unwrap();
        assert_eq!(observed.stats, [5, 6]);
        assert_eq!(observed.stats_wakes, 2);
    }
    ticker.finish();
}

#[test]
fn slow_metrics_refresh_on_first_sample_after_base_demand_returns_from_idle() {
    let cfg = configured();
    let mut ticker = Fixture::start(&cfg);
    ticker.base_stats_demand.store(true, Ordering::Relaxed);
    ticker.stats_demand.store(true, Ordering::Relaxed);
    ticker.advance_to(3);

    ticker.base_stats_demand.store(false, Ordering::Relaxed);
    ticker.advance_to(4);
    ticker.stats_demand.store(false, Ordering::Relaxed);
    ticker.advance_to(10);

    ticker.base_stats_demand.store(true, Ordering::Relaxed);
    ticker.stats_demand.store(true, Ordering::Relaxed);
    ticker.advance_to(11);

    let observed = ticker.observed.lock().unwrap();
    assert_eq!(observed.stats.last(), Some(&11));
    assert_eq!(
        observed.slow_refreshes,
        [11],
        "the first published sample after idle must refresh the slow tier"
    );
    drop(observed);
    ticker.finish();
}

#[test]
fn idle_issue_refresh_cadence_is_bounded_to_twelve_passes_per_hour() {
    let mut ticker = Fixture::start(&configured());
    ticker.advance_to(7_200);
    assert_eq!(
        ticker.ticks("issues"),
        (1..=12).map(|pass| pass * 600).collect::<Vec<_>>()
    );
    ticker.finish();
}

#[test]
fn fleet_and_pr_slots_follow_a_live_reconfigure() {
    let base = ScheduleConfig::from_config(&configured());
    let armed = ScheduleConfig {
        fleet_every_slots: Some(4),
        pr_every_slots: 40,
        ..base.clone()
    };
    let (permits, clock) = mpsc::sync_channel(1);
    let (ack, receipts) = mpsc::sync_channel(1);
    let (finished, completion) = mpsc::sync_channel(1);
    let (tx, mut refresh) = tokio_mpsc::unbounded_channel();
    let commands = Arc::new(Mutex::new(None));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker = spawn_worker_with_commands(
        Cadences::from_schedule(&armed),
        Arc::new(AtomicU64::new(1)),
        commands.clone(),
        stop.clone(),
        tx,
        FixtureIo {
            permits: clock,
            ack,
            finished,
            observed: Arc::new(Mutex::new(Observations::default())),
            demand: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            stats_demand: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            base_stats_demand: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            sampler_started: false,
            slow_enabled: true,
            force_slow: false,
            container_changed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            tick: 0,
        },
        || {},
    )
    .expect("test ticker spawned");
    let mut ticker = RefreshTicker {
        command: commands,
        stop,
        worker: Some(worker),
    };
    let mut drive = |range: std::ops::RangeInclusive<u64>| {
        let mut seen: Vec<(u64, &'static str)> = Vec::new();
        for tick in range {
            permits.send(()).unwrap();
            assert_eq!(receipts.recv_timeout(LIMIT).unwrap(), tick);
            while let Ok(event) = refresh.try_recv() {
                let kind = match event {
                    RefreshKind::Scheduled { kind, .. } => *kind,
                    other => other,
                };
                match kind {
                    RefreshKind::FleetPoll => seen.push((tick, "fleet")),
                    RefreshKind::Pr => seen.push((tick, "pr")),
                    _ => {}
                }
            }
        }
        seen
    };
    let ticks = |seen: &[(u64, &'static str)], name: &str| -> Vec<u64> {
        seen.iter()
            .filter_map(|(tick, found)| (*found == name).then_some(*tick))
            .collect()
    };
    let first = drive(1..=40);
    assert_eq!(
        ticks(&first, "fleet"),
        [4, 8, 12, 16, 20, 24, 28, 30, 32, 36, 40]
    );
    assert_eq!(ticks(&first, "pr"), [40]);

    // Disarm fleet and halve the PR cadence on the running worker.
    ticker.reconfigure(
        ScheduleConfig {
            fleet_every_slots: None,
            pr_every_slots: 20,
            ..base
        },
        2,
    );
    let second = drive(41..=120);
    assert!(ticks(&second, "fleet").is_empty(), "{second:?}");
    assert_eq!(ticks(&second, "pr"), [60, 80, 100, 120]);
    drop(permits);
    ticker.shutdown();
    completion.recv_timeout(LIMIT).unwrap();
}

#[test]
fn a_same_period_reload_does_not_swallow_a_crossed_clock_boundary() {
    // The fixture clock advances one second every two slots, so with a
    // one-second period the display boundary falls on every even slot.
    let schedule = ScheduleConfig {
        clock_period_secs: 1,
        ..ScheduleConfig::from_config(&configured())
    };
    let (permits, clock) = mpsc::sync_channel(1);
    let (ack, receipts) = mpsc::sync_channel(1);
    let (finished, completion) = mpsc::sync_channel(1);
    let (tx, mut refresh) = tokio_mpsc::unbounded_channel();
    let commands = Arc::new(Mutex::new(None));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker = spawn_worker_with_commands(
        Cadences::from_schedule(&schedule),
        Arc::new(AtomicU64::new(1)),
        commands.clone(),
        stop.clone(),
        tx,
        FixtureIo {
            permits: clock,
            ack,
            finished,
            observed: Arc::new(Mutex::new(Observations::default())),
            demand: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            stats_demand: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            base_stats_demand: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            sampler_started: false,
            slow_enabled: true,
            force_slow: false,
            container_changed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            tick: 0,
        },
        || {},
    )
    .expect("test ticker spawned");
    let mut ticker = RefreshTicker {
        command: commands,
        stop,
        worker: Some(worker),
    };
    let mut clock_ticks = Vec::new();
    for tick in 1..=4 {
        if tick == 2 {
            // A reload that leaves the clock period alone (for example a
            // Usage scope change) lands just as the second rolls over.
            ticker.reconfigure(schedule.clone(), 2);
        }
        permits.send(()).unwrap();
        assert_eq!(receipts.recv_timeout(LIMIT).unwrap(), tick);
        while let Ok(event) = refresh.try_recv() {
            let kind = match event {
                RefreshKind::Scheduled { kind, .. } => *kind,
                other => other,
            };
            if matches!(kind, RefreshKind::ClockTick) {
                clock_ticks.push(tick);
            }
        }
    }
    assert_eq!(clock_ticks, [2, 4], "the reload swallowed a clock boundary");
    drop(permits);
    ticker.shutdown();
    completion.recv_timeout(LIMIT).unwrap();
}
