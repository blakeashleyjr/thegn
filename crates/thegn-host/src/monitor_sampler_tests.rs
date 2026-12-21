use super::{
    Clock, Demand, Factory, MonitorSampler, Phase, Shared, SpawnInputs, base_ms_for, mode_for,
};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
use thegn_core::{
    client_scope::HostRelation,
    config::{Config, Scope},
};
use thegn_metrics::collect::{
    self, Collector, CollectorId, CollectorSet, TickCtx,
    env::Env,
    frame::MonitorFrame,
    health::{Absent, Health},
    schedule::{Cadence, Mode},
};

#[test]
fn all_demand_excludes_visible_only_gpu_clients() {
    assert!(
        !Demand::all(500)
            .collectors
            .contains(CollectorId::GpuClients)
    );
}

struct FakeClock {
    now: Mutex<Instant>,
    timed: AtomicUsize,
    untimed: AtomicUsize,
}

impl FakeClock {
    fn new() -> Self {
        Self {
            now: Mutex::new(Instant::now()),
            timed: AtomicUsize::new(0),
            untimed: AtomicUsize::new(0),
        }
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Instant {
        *self
            .now
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn wait<'a>(
        &self,
        shared: &Shared,
        state: std::sync::MutexGuard<'a, super::State>,
        deadline: Option<Instant>,
    ) -> std::sync::MutexGuard<'a, super::State> {
        match deadline {
            Some(deadline) => {
                self.timed.fetch_add(1, Ordering::SeqCst);
                *self
                    .now
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    deadline + std::time::Duration::from_millis(1);
                state
            }
            None => {
                self.untimed.fetch_add(1, Ordering::SeqCst);
                shared
                    .changed
                    .wait(state)
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            }
        }
    }
}

struct FakeCollector {
    id: CollectorId,
    absent: bool,
    samples: Arc<AtomicUsize>,
    sample_ticks: Arc<Mutex<Vec<u64>>>,
    drain_gate: Option<Arc<AtomicUsize>>,
    closes: Arc<AtomicUsize>,
    errors: bool,
    parse_failure: bool,
}

impl Collector for FakeCollector {
    fn id(&self) -> CollectorId {
        self.id
    }
    fn cadence(&self) -> Cadence {
        Cadence::Every(1)
    }
    fn discover(&mut self, _env: &Env) -> Health {
        if self.absent {
            Health::Absent(Absent::NotImplemented)
        } else {
            Health::Warming
        }
    }
    fn sample(
        &mut self,
        ctx: &TickCtx,
        frame: &mut MonitorFrame,
    ) -> Result<(), collect::CollectError> {
        self.sample_ticks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(ctx.tick);
        self.samples.fetch_add(1, Ordering::SeqCst);
        if let Some(drain_gate) = &self.drain_gate {
            let started = Instant::now();
            while drain_gate.load(Ordering::SeqCst) as u64 <= ctx.tick
                && started.elapsed() < WAIT_DEADLINE
            {
                std::thread::yield_now();
            }
        }
        if self.parse_failure {
            frame.parts.loadavg.value = Some(collect::parse::loadavg::Loadavg {
                load1: if ctx.tick == 0 { 100 } else { 900 },
                ..Default::default()
            });
        }
        if self.parse_failure && ctx.tick > 0 {
            Err(collect::CollectError::Parse("injected parse failure"))
        } else if self.parse_failure {
            Ok(())
        } else if self.errors {
            Err(collect::CollectError::Gone)
        } else {
            Ok(())
        }
    }
    fn close(&mut self) {
        self.closes.fetch_add(1, Ordering::SeqCst);
    }
}

struct Harness {
    sampler: MonitorSampler,
    clock: Arc<FakeClock>,
    samples: Arc<AtomicUsize>,
    sample_ticks: Arc<Mutex<Vec<u64>>>,
    closes: Arc<AtomicUsize>,
    spawns: Arc<AtomicUsize>,
    name: Arc<Mutex<Option<String>>>,
    wakes: Arc<AtomicUsize>,
}

fn harness(absent: bool, errors: bool) -> Harness {
    harness_with_gate(absent, errors, None, false, false)
}

fn harness_with_gate(
    absent: bool,
    errors: bool,
    drain_gate: Option<Arc<AtomicUsize>>,
    wake_error: bool,
    spawn_error: bool,
) -> Harness {
    harness_with_options(absent, errors, drain_gate, wake_error, spawn_error, false)
}

fn harness_with_options(
    absent: bool,
    errors: bool,
    drain_gate: Option<Arc<AtomicUsize>>,
    wake_error: bool,
    spawn_error: bool,
    parse_failure: bool,
) -> Harness {
    let clock = Arc::new(FakeClock::new());
    let samples = Arc::new(AtomicUsize::new(0));
    let sample_ticks = Arc::new(Mutex::new(Vec::new()));
    let closes = Arc::new(AtomicUsize::new(0));
    let spawns = Arc::new(AtomicUsize::new(0));
    let name = Arc::new(Mutex::new(None));
    let wakes = Arc::new(AtomicUsize::new(0));
    let factory: Factory = {
        let samples = Arc::clone(&samples);
        let sample_ticks = Arc::clone(&sample_ticks);
        let drain_gate = drain_gate.clone();
        let closes = Arc::clone(&closes);
        Arc::new(move || {
            let ids = if absent {
                CollectorId::ALL.to_vec()
            } else {
                vec![CollectorId::Loadavg]
            };
            ids.into_iter()
                .map(|id| {
                    Box::new(FakeCollector {
                        id,
                        absent,
                        samples: Arc::clone(&samples),
                        sample_ticks: Arc::clone(&sample_ticks),
                        drain_gate: drain_gate.clone(),
                        closes: Arc::clone(&closes),
                        errors,
                        parse_failure,
                    }) as Box<dyn Collector>
                })
                .collect()
        })
    };
    let spawn = {
        let spawns = Arc::clone(&spawns);
        let name = Arc::clone(&name);
        Arc::new(
            move |thread_name: &str,
                  task: Box<dyn FnOnce() + Send>|
                  -> std::io::Result<JoinHandle<()>> {
                spawns.fetch_add(1, Ordering::SeqCst);
                *name
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(thread_name.to_owned());
                if spawn_error {
                    Err(std::io::Error::other("injected spawn failure"))
                } else {
                    Ok(std::thread::spawn(task))
                }
            },
        )
    };
    let wake: super::Wake = {
        let wakes = Arc::clone(&wakes);
        Arc::new(move || {
            wakes.fetch_add(1, Ordering::SeqCst);
            if wake_error { Err(()) } else { Ok(()) }
        })
    };
    let worker_clock: Arc<dyn Clock> = clock.clone();
    let sampler = MonitorSampler::with_inputs(SpawnInputs {
        factory,
        clock: worker_clock,
        wake,
        spawn,
    });
    Harness {
        sampler,
        clock,
        samples,
        sample_ticks,
        closes,
        spawns,
        name,
        wakes,
    }
}

fn demand() -> Demand {
    let mut collectors = CollectorSet::empty();
    collectors.insert(CollectorId::Loadavg);
    Demand {
        collectors,
        base_ms: 500,
    }
}

/// Wall-clock bound for every wait in this file: a fixed iteration count is
/// not a time bound and starves the worker thread under load.
const WAIT_DEADLINE: Duration = Duration::from_secs(10);

/// Poll `step` until it returns `Some`, or panic naming `what` after
/// `WAIT_DEADLINE`. Test-only, so the 0%-idle rule does not apply.
fn poll_for<T>(what: &str, mut step: impl FnMut() -> Option<T>) -> T {
    let started = Instant::now();
    loop {
        if let Some(value) = step() {
            return value;
        }
        assert!(
            started.elapsed() < WAIT_DEADLINE,
            "timed out after {WAIT_DEADLINE:?} waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn wait_phase(harness: &Harness, expected: Phase) {
    let started = Instant::now();
    loop {
        let last = harness.sampler.shared.lock().phase;
        if last == expected {
            return;
        }
        assert!(
            started.elapsed() < WAIT_DEADLINE,
            "timed out after {WAIT_DEADLINE:?} waiting for phase {expected:?}; last observed {last:?}"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn wait_until(mut condition: impl FnMut() -> bool) {
    poll_for("condition to become true within the 10 s deadline", || {
        condition().then_some(())
    });
}

#[test]
fn closed_does_not_spawn_and_open_reuses_one_named_worker() {
    let mut h = harness(false, false);
    h.sampler.sync(Mode::Closed, demand());
    assert_eq!(h.spawns.load(Ordering::SeqCst), 0);
    assert_eq!(h.sampler.shared.lock().phase, Phase::Stopped);
    assert_eq!(h.sampler.shared.lock().generation, 0);
    assert!(h.sampler.poster().is_none());
    for _ in 0..3 {
        h.sampler.sync(Mode::Open, demand());
    }
    wait_phase(&h, Phase::Waiting);
    assert_eq!(h.spawns.load(Ordering::SeqCst), 1);
    assert_eq!(
        h.name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_deref(),
        Some("thegn-monitor")
    );
}

#[test]
fn absent_collector_publishes_discovery_then_parks_without_sampling() {
    let mut h = harness(true, false);
    h.sampler.sync(Mode::Open, demand());
    wait_phase(&h, Phase::Parked);
    let frame = h.sampler.take_latest().unwrap();
    assert!(frame.sampled.is_empty());
    for id in CollectorId::ALL {
        assert_eq!(
            frame.health[id.index()],
            Health::Absent(Absent::NotImplemented)
        );
    }
    assert_eq!(h.samples.load(Ordering::SeqCst), 0);
    assert_eq!(h.clock.timed.load(Ordering::SeqCst), 0);
    assert!(h.clock.untimed.load(Ordering::SeqCst) > 0);
    h.sampler.recycle(frame);
}

#[test]
fn hidden_and_paused_use_untimed_parks_then_open_samples() {
    let mut h = harness(false, false);
    h.sampler.sync(Mode::Hidden, demand());
    wait_phase(&h, Phase::Parked);
    assert_eq!(h.clock.timed.load(Ordering::SeqCst), 0);
    assert!(h.clock.untimed.load(Ordering::SeqCst) > 0);
    assert_eq!(h.samples.load(Ordering::SeqCst), 0);
    h.sampler.sync(Mode::Paused, demand());
    wait_phase(&h, Phase::Parked);
    assert_eq!(h.clock.timed.load(Ordering::SeqCst), 0);
    h.sampler.sync(Mode::Open, demand());
    wait_phase(&h, Phase::Waiting);
    wait_until(|| h.samples.load(Ordering::SeqCst) > 0);
    assert!(h.clock.timed.load(Ordering::SeqCst) > 0);
}

#[test]
fn hide_and_reopen_parks_and_reuses_the_visible_worker() {
    let mut h = harness(false, false);
    h.sampler.sync(Mode::Closed, demand());
    assert_eq!(h.spawns.load(Ordering::SeqCst), 0);

    h.sampler.sync(Mode::Open, demand());
    wait_phase(&h, Phase::Waiting);
    wait_until(|| h.samples.load(Ordering::SeqCst) > 0);

    h.sampler.sync(Mode::Hidden, demand());
    wait_phase(&h, Phase::Parked);
    assert_eq!(h.closes.load(Ordering::SeqCst), 0);
    let samples_while_hidden = h.samples.load(Ordering::SeqCst);
    h.sampler.sync(Mode::Open, demand());
    wait_phase(&h, Phase::Waiting);
    wait_until(|| h.samples.load(Ordering::SeqCst) > samples_while_hidden);
    assert_eq!(h.spawns.load(Ordering::SeqCst), 1);
    assert_eq!(h.closes.load(Ordering::SeqCst), 0);

    h.sampler.sync(Mode::Closed, demand());
    wait_phase(&h, Phase::Stopped);
}

#[test]
fn close_closes_once_and_wakes_for_loop_owned_reap() {
    let mut h = harness(false, false);
    h.sampler.sync(Mode::Open, demand());
    wait_phase(&h, Phase::Waiting);
    wait_until(|| h.samples.load(Ordering::SeqCst) > 0);
    h.sampler.sync(Mode::Closed, demand());
    wait_phase(&h, Phase::Stopped);
    assert_eq!(h.closes.load(Ordering::SeqCst), 1);
    wait_until(|| h.wakes.load(Ordering::SeqCst) >= 2);
    h.sampler.sync(Mode::Closed, demand());
    assert!(h.sampler.handle.is_none());
}

#[test]
fn sample_errors_set_failing_health_and_mode_helpers_are_pure() {
    let mut h = harness(false, true);
    h.sampler.sync(Mode::Open, demand());
    wait_until(|| h.samples.load(Ordering::SeqCst) > 0);
    let frame = poll_for("a sampled Loadavg frame", || {
        let frame = h.sampler.take_latest()?;
        if frame.sampled.contains(CollectorId::Loadavg) {
            Some(frame)
        } else {
            h.sampler.recycle(frame);
            None
        }
    });
    assert!(matches!(
        frame.health[CollectorId::Loadavg.index()],
        Health::Failing { .. }
    ));
    h.sampler.recycle(frame);
    assert_eq!(base_ms_for(Some(59)), 500);
    assert_eq!(base_ms_for(Some(60)), 500);
    assert_eq!(base_ms_for(Some(61)), 1000);
    assert_eq!(base_ms_for(Some(1799)), 1000);
    assert_eq!(base_ms_for(Some(1800)), 5000);
    assert_eq!(base_ms_for(Some(21599)), 5000);
    assert_eq!(base_ms_for(Some(21600)), 15000);
    assert_eq!(base_ms_for(None), 15000);
    assert_eq!(mode_for(false, false, false), Mode::Closed);
    assert_eq!(mode_for(true, true, false), Mode::Paused);
    assert_eq!(mode_for(true, false, true), Mode::Hidden);
    assert_eq!(mode_for(true, false, false), Mode::Open);
}

#[test]
fn frame_publication_is_latest_wins_and_wakes_only_on_empty_to_full() {
    let mut h = harness(false, false);
    h.sampler.sync(Mode::Open, demand());
    wait_phase(&h, Phase::Waiting);
    let held = h.sampler.take_latest().unwrap();
    let mut addresses = std::collections::HashSet::new();
    addresses.insert((&*held as *const MonitorFrame) as usize);
    let mut last_seq = held.seq;
    wait_until(|| {
        h.wakes.load(Ordering::SeqCst) >= 2
            && h.sampler
                .shared
                .lock()
                .latest
                .as_ref()
                .is_some_and(|frame| frame.seq > last_seq)
    });
    assert_eq!(h.wakes.load(Ordering::SeqCst), 2);
    for _ in 0..20 {
        let frame = poll_for("another published frame", || {
            let frame = h.sampler.take_latest()?;
            if frame.seq > last_seq {
                Some(frame)
            } else {
                h.sampler.recycle(frame);
                None
            }
        });
        last_seq = frame.seq;
        addresses.insert((&*frame as *const MonitorFrame) as usize);
        h.sampler.recycle(frame);
    }
    assert!(addresses.len() <= 3);
    h.sampler.recycle(held);
}

#[test]
fn timed_wait_overshoot_still_collects() {
    let mut h = harness(false, false);
    h.sampler.sync(Mode::Open, demand());
    wait_until(|| h.samples.load(Ordering::SeqCst) > 0);
    assert!(h.clock.timed.load(Ordering::SeqCst) > 0);
}

#[test]
fn failed_collector_is_not_retried_before_retry_tick() {
    let mut h = harness(false, true);
    h.sampler.sync(Mode::Open, demand());
    wait_until(|| h.samples.load(Ordering::SeqCst) >= 2);
    let ticks = h
        .sample_ticks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(&ticks[..2], &[0, 2]);
}

#[test]
fn reopen_before_exit_wake_waits_for_reap_then_restarts() {
    let drain_gate = Arc::new(AtomicUsize::new(0));
    let mut h = harness_with_gate(false, false, Some(Arc::clone(&drain_gate)), false, false);
    h.sampler.sync(Mode::Open, demand());
    wait_until(|| h.samples.load(Ordering::SeqCst) > 0);
    let prior_samples = h.samples.load(Ordering::SeqCst);
    h.sampler.sync(Mode::Closed, demand());
    h.sampler.sync(Mode::Open, demand());
    assert_eq!(h.spawns.load(Ordering::SeqCst), 1);
    drain_gate.store(1, Ordering::SeqCst);
    wait_until(|| h.wakes.load(Ordering::SeqCst) >= 2);
    h.sampler.sync(Mode::Open, demand());
    assert_eq!(h.spawns.load(Ordering::SeqCst), 2);
    wait_until(|| h.samples.load(Ordering::SeqCst) > prior_samples);
}

#[test]
fn slow_consumer_coalesces_publication_wakes() {
    let mut h = harness(false, false);
    h.sampler.sync(Mode::Open, demand());
    wait_until(|| {
        h.sampler
            .shared
            .lock()
            .latest
            .as_ref()
            .is_some_and(|frame| frame.seq >= 5)
    });
    let wakes_before = h.wakes.load(Ordering::SeqCst);
    let frame = h.sampler.take_latest().unwrap();
    assert!(frame.seq >= 5);
    assert_eq!(wakes_before, 1);
    assert!(wakes_before < frame.seq as usize + 1);
    h.sampler.recycle(frame);
}

#[test]
fn draining_consumer_gets_one_wake_per_publication() {
    let drain_gate = Arc::new(AtomicUsize::new(0));
    let mut h = harness_with_gate(false, false, Some(Arc::clone(&drain_gate)), false, false);
    h.sampler.sync(Mode::Open, demand());
    for expected_seq in 0..=10 {
        let frame = poll_for(
            "a published frame after the prior frame was drained",
            || h.sampler.take_latest(),
        );
        assert_eq!(frame.seq, expected_seq);
        h.sampler.recycle(frame);
        wait_until(|| h.wakes.load(Ordering::SeqCst) == expected_seq as usize + 1);
        if expected_seq < 10 {
            drain_gate.store(expected_seq as usize + 1, Ordering::SeqCst);
        }
    }
    assert_eq!(h.wakes.load(Ordering::SeqCst), 11);
    drain_gate.store(11, Ordering::SeqCst);
    h.sampler.sync(Mode::Closed, demand());
    wait_phase(&h, Phase::Stopped);
}

#[test]
fn wake_failure_is_terminal_for_the_sampler() {
    let mut h = harness_with_gate(false, false, None, true, false);
    h.sampler.sync(Mode::Open, demand());
    wait_phase(&h, Phase::Failed);
    h.sampler.sync(Mode::Open, demand());
    h.sampler.sync(Mode::Open, demand());
    assert_eq!(h.spawns.load(Ordering::SeqCst), 1);
}

#[test]
fn spawn_failure_is_logged_once_and_not_retried() {
    let mut h = harness_with_gate(false, false, None, false, true);
    h.sampler.sync(Mode::Open, demand());
    assert_eq!(h.sampler.shared.lock().phase, Phase::Failed);
    h.sampler.sync(Mode::Open, demand());
    h.sampler.sync(Mode::Open, demand());
    assert_eq!(h.spawns.load(Ordering::SeqCst), 1);
}

#[test]
fn stale_generation_frames_are_discarded_after_demand_changes() {
    let mut h = harness(false, false);
    h.sampler.sync(Mode::Open, demand());
    wait_phase(&h, Phase::Waiting);
    h.sampler.sync(Mode::Paused, demand());
    wait_phase(&h, Phase::Parked);
    assert!(h.sampler.take_latest().is_none());
}

#[test]
fn external_writes_are_latest_wins_while_parked() {
    let mut h = harness(false, false);
    h.sampler.sync(Mode::Paused, demand());
    wait_phase(&h, Phase::Parked);
    let poster = h.sampler.poster().unwrap();
    poster.post_external(CollectorId::Loadavg, Health::Warming, |_parts| {});
    poster.post_external(CollectorId::Loadavg, Health::Ok, |_parts| {});
    h.sampler.sync(Mode::Open, demand());
    poll_for("the external Loadavg write to be applied", || {
        let frame = h.sampler.take_latest()?;
        let applied = frame.sampled.contains(CollectorId::Loadavg)
            && frame.health[CollectorId::Loadavg.index()] == Health::Ok;
        h.sampler.recycle(frame);
        applied.then_some(())
    });
}

#[test]
fn pending_external_write_is_dropped_when_sampler_closes() {
    let mut h = harness(false, false);
    h.sampler.sync(Mode::Paused, demand());
    wait_phase(&h, Phase::Parked);
    let poster = h.sampler.poster().unwrap();
    poster.post_external(CollectorId::Loadavg, Health::Ok, |_parts| {});
    h.sampler.sync(Mode::Closed, demand());
    wait_phase(&h, Phase::Stopped);
    assert!(h.sampler.shared.lock().external.iter().all(Option::is_none));
}

#[test]
fn external_health_overlay_survives_registry_health_refresh() {
    let mut h = harness(false, false);
    h.sampler.sync(Mode::Paused, demand());
    wait_phase(&h, Phase::Parked);
    let poster = h.sampler.poster().unwrap();
    poster.post_external(CollectorId::Uptime, Health::Ok, |_parts| {});
    h.sampler.sync(Mode::Open, demand());
    let frame = poll_for("a registry-sampled Loadavg frame", || {
        let frame = h.sampler.take_latest()?;
        if frame.sampled.contains(CollectorId::Loadavg)
            && !frame.sampled.contains(CollectorId::Uptime)
        {
            Some(frame)
        } else {
            h.sampler.recycle(frame);
            None
        }
    });
    assert_eq!(frame.health[CollectorId::Uptime.index()], Health::Ok);
    h.sampler.recycle(frame);
}

#[test]
fn failed_sampler_tick_preserves_the_last_published_part_value() {
    let mut h = harness_with_options(false, true, None, false, false, true);
    h.sampler.sync(Mode::Open, demand());
    let frame = poll_for("a failed Loadavg tick to be published", || {
        let frame = h.sampler.take_latest()?;
        if frame.sampled.contains(CollectorId::Loadavg)
            && matches!(
                frame.health[CollectorId::Loadavg.index()],
                Health::Failing { .. }
            )
        {
            Some(frame)
        } else {
            h.sampler.recycle(frame);
            None
        }
    });
    assert_eq!(frame.parts.loadavg.value.as_ref().unwrap().load1, 100);
    assert!(matches!(
        frame.health[CollectorId::Loadavg.index()],
        Health::Failing { .. }
    ));
    h.sampler.recycle(frame);
}

#[test]
fn production_factory_discovers_real_linux_loadavg_collector() {
    let mut registry =
        thegn_metrics::collect::registry::Registry::new(super::production_factory()());
    registry.discover(&Env::default());
    if cfg!(target_os = "linux") {
        assert_ne!(
            registry.health(CollectorId::Loadavg),
            Health::Absent(Absent::NotImplemented)
        );
    }
    registry.close_all();
}

#[test]
fn external_write_waits_while_paused_and_is_applied_after_resume() {
    let mut h = harness(false, false);
    h.sampler.sync(Mode::Paused, demand());
    wait_phase(&h, Phase::Parked);
    let poster = h.sampler.poster().unwrap();
    poster.post_external(CollectorId::Loadavg, Health::Ok, |_parts| {});
    h.sampler.sync(Mode::Open, demand());
    poll_for("the external Loadavg write to be applied", || {
        let frame = h.sampler.take_latest()?;
        let applied = frame.sampled.contains(CollectorId::Loadavg)
            && frame.health[CollectorId::Loadavg.index()] == Health::Ok;
        h.sampler.recycle(frame);
        applied.then_some(())
    });
}

#[test]
fn client_caps_owns_lazy_demand_parking_scope_retirement_and_reopen() {
    let h = harness(false, false);
    let spawns = Arc::clone(&h.spawns);
    let samples = Arc::clone(&h.samples);
    let wakes = Arc::clone(&h.wakes);
    let clock = Arc::clone(&h.clock);
    let mut caps = crate::client_caps::ClientCaps::with_test_sampler(h.sampler);
    let mut config = Config::default();
    let demand = demand();

    caps.sync_perf(&config, HostRelation::Same, Mode::Hidden, demand);
    assert_eq!(spawns.load(Ordering::SeqCst), 0);
    assert_eq!(wakes.load(Ordering::SeqCst), 0);

    caps.sync_perf(&config, HostRelation::Same, Mode::Open, demand);
    wait_until(|| samples.load(Ordering::SeqCst) > 0);
    assert_eq!(spawns.load(Ordering::SeqCst), 1);

    caps.sync_perf(&config, HostRelation::Same, Mode::Closed, demand);
    wait_until(|| clock.untimed.load(Ordering::SeqCst) > 0);
    let wakes_while_parked = wakes.load(Ordering::SeqCst);
    let samples_while_parked = samples.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(wakes.load(Ordering::SeqCst), wakes_while_parked);
    assert_eq!(samples.load(Ordering::SeqCst), samples_while_parked);

    caps.sync_perf(&config, HostRelation::Same, Mode::Open, demand);
    wait_until(|| samples.load(Ordering::SeqCst) > samples_while_parked);
    assert_eq!(spawns.load(Ordering::SeqCst), 1);

    config.client.scope.perf_monitor = Scope::Server;
    let wakes_before_retirement = wakes.load(Ordering::SeqCst);
    caps.sync_perf(&config, HostRelation::Different, Mode::Open, demand);
    wait_until(|| wakes.load(Ordering::SeqCst) > wakes_before_retirement);
    caps.sync_perf(&config, HostRelation::Different, Mode::Open, demand);
    assert_eq!(spawns.load(Ordering::SeqCst), 1);
    assert!(caps.perf().is_none());
}

#[test]
fn client_caps_defers_replacement_until_retiring_worker_exits() {
    let drain_gate = Arc::new(AtomicUsize::new(0));
    let h = harness_with_gate(false, false, Some(Arc::clone(&drain_gate)), false, false);
    let spawns = Arc::clone(&h.spawns);
    let closes = Arc::clone(&h.closes);
    let samples = Arc::clone(&h.samples);
    let wakes = Arc::clone(&h.wakes);
    let mut caps = crate::client_caps::ClientCaps::with_test_sampler(h.sampler);
    let mut config = Config::default();
    let demand = demand();

    caps.sync_perf(&config, HostRelation::Same, Mode::Open, demand);
    wait_until(|| samples.load(Ordering::SeqCst) > 0);
    config.client.scope.perf_monitor = Scope::Server;
    caps.sync_perf(&config, HostRelation::Different, Mode::Open, demand);
    config.client.scope.perf_monitor = Scope::Client;
    caps.sync_perf(&config, HostRelation::Same, Mode::Open, demand);
    assert_eq!(
        spawns.load(Ordering::SeqCst),
        1,
        "replacement waits for old worker"
    );

    drain_gate.store(1, Ordering::SeqCst);
    wait_until(|| wakes.load(Ordering::SeqCst) > 0);
    wait_until(|| {
        caps.sync_perf(&config, HostRelation::Same, Mode::Open, demand);
        spawns.load(Ordering::SeqCst) == 2
    });
    let samples_before_restart = samples.load(Ordering::SeqCst);
    wait_until(|| samples.load(Ordering::SeqCst) > samples_before_restart);
    let wakes_before_close = wakes.load(Ordering::SeqCst);
    config.client.scope.perf_monitor = Scope::Server;
    caps.sync_perf(&config, HostRelation::Different, Mode::Open, demand);
    wait_until(|| closes.load(Ordering::SeqCst) >= 2);
    wait_until(|| wakes.load(Ordering::SeqCst) > wakes_before_close);
    caps.sync_perf(&config, HostRelation::Different, Mode::Open, demand);
    assert!(caps.perf().is_none());
}

#[test]
fn client_caps_local_worker_selection_matches_relation_and_scope() {
    for (scope, relation, expected_spawns) in [
        (Scope::Both, HostRelation::Same, 1),
        (Scope::Both, HostRelation::Unknown, 1),
        (Scope::Both, HostRelation::Different, 1),
        (Scope::Server, HostRelation::Same, 1),
        (Scope::Server, HostRelation::Different, 0),
        (Scope::Server, HostRelation::Unknown, 0),
    ] {
        let h = harness(false, false);
        let spawns = Arc::clone(&h.spawns);
        let samples = Arc::clone(&h.samples);
        let closes = Arc::clone(&h.closes);
        let wakes = Arc::clone(&h.wakes);
        let mut caps = crate::client_caps::ClientCaps::with_test_sampler(h.sampler);
        let mut config = Config::default();
        config.client.scope.perf_monitor = scope;
        caps.sync_perf(&config, relation, Mode::Open, demand());
        if expected_spawns == 1 {
            wait_until(|| samples.load(Ordering::SeqCst) > 0);
        }
        assert_eq!(spawns.load(Ordering::SeqCst), expected_spawns);
        if expected_spawns == 1 {
            let wakes_before_close = wakes.load(Ordering::SeqCst);
            config.client.scope.perf_monitor = Scope::Server;
            caps.sync_perf(&config, HostRelation::Different, Mode::Open, demand());
            wait_until(|| closes.load(Ordering::SeqCst) > 0);
            wait_until(|| wakes.load(Ordering::SeqCst) > wakes_before_close);
            caps.sync_perf(&config, HostRelation::Different, Mode::Open, demand());
            assert!(caps.perf().is_none());
        }
    }
}

#[test]
fn client_caps_actual_same_host_default_uses_one_worker() {
    let h = harness(false, false);
    let spawns = Arc::clone(&h.spawns);
    let samples = Arc::clone(&h.samples);
    let closes = Arc::clone(&h.closes);
    let wakes = Arc::clone(&h.wakes);
    let mut caps = crate::client_caps::ClientCaps::with_test_sampler(h.sampler);
    caps.sync_perf(&Config::default(), HostRelation::Same, Mode::Open, demand());
    wait_until(|| samples.load(Ordering::SeqCst) > 0);
    assert_eq!(spawns.load(Ordering::SeqCst), 1);
    let mut config = Config::default();
    config.client.scope.perf_monitor = Scope::Server;
    let wakes_before_close = wakes.load(Ordering::SeqCst);
    caps.sync_perf(&config, HostRelation::Different, Mode::Open, demand());
    wait_until(|| closes.load(Ordering::SeqCst) > 0);
    wait_until(|| wakes.load(Ordering::SeqCst) > wakes_before_close);
    caps.sync_perf(&config, HostRelation::Different, Mode::Open, demand());
    assert!(caps.perf().is_none());
}
