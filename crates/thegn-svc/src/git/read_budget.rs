//! Scheduling and deadline budgets shared by local git reads.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadPriority {
    Foreground,
    Background,
}

thread_local! {
    static CURRENT_PRIORITY: Cell<ReadPriority> = const { Cell::new(ReadPriority::Foreground) };
}

struct PriorityRestore(ReadPriority);

impl Drop for PriorityRestore {
    fn drop(&mut self) {
        CURRENT_PRIORITY.with(|priority| priority.set(self.0));
    }
}

pub fn with_read_priority<T>(priority: ReadPriority, f: impl FnOnce() -> T) -> T {
    let previous = CURRENT_PRIORITY.with(|current| current.replace(priority));
    let _restore = PriorityRestore(previous);
    f()
}

pub fn current_read_priority() -> ReadPriority {
    CURRENT_PRIORITY.with(Cell::get)
}

fn status_thread_limit(priority: ReadPriority, available: usize) -> Option<usize> {
    Some(match priority {
        ReadPriority::Foreground => available.clamp(1, 4),
        ReadPriority::Background => 1,
    })
}

/// Cores a foreground status walk may spread over, probed for every walk.
///
/// `available_parallelism` is not cached by std: on Linux every call re-reads
/// the affinity mask and the cgroup CPU quota files. Foreground walks must
/// follow a changed quota or affinity, so they probe each time. Background
/// walks never probe because they are single-threaded regardless.
fn foreground_parallelism() -> usize {
    #[cfg(test)]
    PARALLELISM_PROBE_COUNT.fetch_add(1, Ordering::SeqCst);
    std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
}

fn status_parallelism(priority: ReadPriority, probe: impl FnOnce() -> usize) -> usize {
    match priority {
        ReadPriority::Foreground => probe(),
        ReadPriority::Background => 1,
    }
}

pub(super) fn budgeted_status<'repo>(
    repo: &'repo gix::Repository,
) -> anyhow::Result<gix::status::Platform<'repo, gix::progress::Discard>> {
    let priority = current_read_priority();
    let available = status_parallelism(priority, foreground_parallelism);
    let status = repo
        .status(gix::progress::Discard)?
        .index_worktree_options_mut(|options| {
            options.thread_limit = status_thread_limit(priority, available);
        });
    Ok(status)
}

struct WatchdogState {
    registrations: BTreeMap<(Instant, u64), Arc<AtomicBool>>,
    /// When the worker next looks at the registrations without being told to.
    /// `None` while it waits with no timeout (or has not started yet).
    wake_at: Option<Instant>,
    /// Set only by the worker immediately before it enters a timed wait, so
    /// tests can tell an armed worker from a recorded registration deadline.
    #[cfg(test)]
    waiting_until: Option<Instant>,
}

struct Watchdog {
    state: Mutex<WatchdogState>,
    changed: Condvar,
    next_id: AtomicU64,
    /// Counts notification decisions in `register`, so tests can prove fast
    /// reads never ask the worker to wake.
    #[cfg(test)]
    notifications: AtomicU64,
}

impl Watchdog {
    fn new() -> Self {
        Self {
            state: Mutex::new(WatchdogState {
                registrations: BTreeMap::new(),
                wake_at: None,
                #[cfg(test)]
                waiting_until: None,
            }),
            changed: Condvar::new(),
            next_id: AtomicU64::new(0),
            #[cfg(test)]
            notifications: AtomicU64::new(0),
        }
    }

    fn register(self: &Arc<Self>, deadline: Instant, flag: Arc<AtomicBool>) -> Registration {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let key = (deadline, id);
        let notify = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if state.registrations.insert(key, flag).is_some() {
                unreachable!("deadline registration ids must be unique");
            }
            // Wake the worker only for a deadline it would otherwise sleep
            // past. Almost every read finishes long before its deadline, and
            // the next read's deadline is later than the one the worker is
            // already timed for, so the common case costs no wakeup at all.
            let sleeps_past = state.wake_at.is_none_or(|wake_at| deadline < wake_at);
            if sleeps_past {
                // The worker recomputes this when it runs; recording it now
                // keeps a burst of registrations down to one notification.
                state.wake_at = Some(deadline);
            }
            sleeps_past
        };
        if notify {
            #[cfg(test)]
            self.notifications.fetch_add(1, Ordering::SeqCst);
            self.changed.notify_one();
        }
        Registration {
            watchdog: Arc::clone(self),
            key,
        }
    }
}

struct Registration {
    watchdog: Arc<Watchdog>,
    key: (Instant, u64),
}

impl Drop for Registration {
    fn drop(&mut self) {
        // No notification: a finished read needs nothing from the worker. It
        // wakes at the deadline it was already timed for, finds this entry
        // gone and re-arms for whatever is earliest then.
        self.watchdog
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .registrations
            .remove(&self.key);
    }
}

static WATCHDOG: OnceLock<Mutex<Option<Arc<Watchdog>>>> = OnceLock::new();

fn watchdog_slot() -> &'static Mutex<Option<Arc<Watchdog>>> {
    WATCHDOG.get_or_init(|| Mutex::new(None))
}

fn spawn_watchdog(watchdog: Arc<Watchdog>) -> std::io::Result<std::thread::JoinHandle<()>> {
    #[cfg(test)]
    {
        if WATCHDOG_SPAWN_FAILURES
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                remaining.checked_sub(1)
            })
            .is_ok()
        {
            return Err(std::io::Error::other("injected watchdog spawn failure"));
        }
    }
    thegn_core::thread_name::try_spawn_named("thegn-git-dl", move || {
        run_watchdog(watchdog)
    })
}

fn watchdog() -> Option<Arc<Watchdog>> {
    let mut guard = watchdog_slot()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(watchdog) = guard.as_ref() {
        return Some(Arc::clone(watchdog));
    }
    let watchdog = Arc::new(Watchdog::new());
    match spawn_watchdog(Arc::clone(&watchdog)) {
        Ok(thread) => {
            #[cfg(test)]
            WATCHDOG_SPAWN_COUNT.fetch_add(1, Ordering::SeqCst);
            drop(thread);
            *guard = Some(Arc::clone(&watchdog));
            Some(watchdog)
        }
        Err(error) => {
            tracing::warn!(target: "thegn::git", %error, "could not start git read deadline watchdog");
            None
        }
    }
}

fn run_watchdog(watchdog: Arc<Watchdog>) {
    let mut state = watchdog
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    loop {
        #[cfg(test)]
        {
            state.waiting_until = None;
        }
        let Some((&(deadline, _), _)) = state.registrations.first_key_value() else {
            state.wake_at = None;
            state = watchdog
                .changed
                .wait(state)
                .unwrap_or_else(|error| error.into_inner());
            continue;
        };
        let now = Instant::now();
        if deadline <= now {
            let expired: Vec<_> = state
                .registrations
                .range(..=(now, u64::MAX))
                .map(|(key, _)| *key)
                .collect();
            for key in expired {
                if let Some(flag) = state.registrations.remove(&key) {
                    flag.store(true, Ordering::SeqCst);
                }
            }
            continue;
        }
        state.wake_at = Some(deadline);
        #[cfg(test)]
        {
            state.waiting_until = Some(deadline);
        }
        let wait = deadline.saturating_duration_since(now);
        let (next, _) = watchdog
            .changed
            .wait_timeout(state, wait)
            .unwrap_or_else(|error| error.into_inner());
        state = next;
    }
}

pub(super) fn with_read_deadline<T>(
    timeout: Option<Duration>,
    f: impl FnOnce(&Arc<AtomicBool>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let flag = Arc::new(AtomicBool::new(false));
    let Some(timeout) = timeout else {
        return f(&flag);
    };
    let deadline = Instant::now().checked_add(timeout).ok_or_else(|| {
        anyhow::anyhow!("git read deadline exceeds the supported instant range")
    })?;
    let watchdog = watchdog().ok_or_else(|| {
        anyhow::anyhow!("git read deadline watchdog is unavailable; refusing an unbounded read")
    })?;
    let registration = watchdog.register(deadline, Arc::clone(&flag));
    let out = f(&flag);
    drop(registration);
    out
}

#[cfg(test)]
static WATCHDOG_SPAWN_COUNT: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
static PARALLELISM_PROBE_COUNT: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
static WATCHDOG_SPAWN_FAILURES: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
fn reset_watchdog() {
    let mut guard = watchdog_slot()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    drop(guard.take());
}

#[cfg(test)]
fn registration_count() -> usize {
    watchdog()
        .map(|watchdog| {
            watchdog
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .registrations
                .len()
        })
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::{
        PARALLELISM_PROBE_COUNT, ReadPriority, WATCHDOG_SPAWN_COUNT, WATCHDOG_SPAWN_FAILURES,
        Watchdog, current_read_priority, foreground_parallelism, registration_count,
        reset_watchdog, run_watchdog, status_parallelism, status_thread_limit,
        with_read_deadline, with_read_priority,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Barrier, Mutex};
    use std::time::{Duration, Instant};

    static DEADLINE_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn background_status_is_single_threaded_foreground_is_capped() {
        for available in [1, 2, 8, 64] {
            assert_eq!(
                status_thread_limit(ReadPriority::Background, available),
                Some(1)
            );
            let foreground = status_thread_limit(ReadPriority::Foreground, available);
            assert!(foreground.is_some_and(|limit| (1..=4).contains(&limit)));
        }
    }

    #[test]
    fn foreground_reads_use_current_capacity_and_background_skips_probe() {
        let background = status_parallelism(ReadPriority::Background, || {
            panic!("background status walks must not probe available parallelism")
        });
        assert_eq!(background, 1);
        assert_eq!(
            status_thread_limit(
                ReadPriority::Foreground,
                status_parallelism(ReadPriority::Foreground, || 8)
            ),
            Some(4)
        );
        assert_eq!(
            status_thread_limit(
                ReadPriority::Foreground,
                status_parallelism(ReadPriority::Foreground, || 1)
            ),
            Some(1)
        );
        let before = PARALLELISM_PROBE_COUNT.load(Ordering::SeqCst);
        let first = foreground_parallelism();
        let second = foreground_parallelism();
        assert!(first >= 1 && second >= 1);
        assert_eq!(PARALLELISM_PROBE_COUNT.load(Ordering::SeqCst) - before, 2);
    }

    /// A watchdog of the test's own, so wake counts are not disturbed by other
    /// tests sharing the process-wide one. Its worker never exits and is left
    /// parked when the test ends.
    fn private_watchdog() -> Arc<Watchdog> {
        let watchdog = Arc::new(Watchdog::new());
        let worker = Arc::clone(&watchdog);
        std::thread::spawn(move || run_watchdog(worker));
        watchdog
    }

    /// Wait until the worker is asleep on a timed wait.
    fn wait_until_armed(watchdog: &Watchdog) {
        let start = Instant::now();
        loop {
            // `try_lock` fails while the worker is running; `waiting_until`
            // is set only by the worker immediately before the timed wait.
            let armed = watchdog.state.try_lock().is_ok_and(|state| {
                state.waiting_until.is_some()
                    && state.wake_at == state.waiting_until
                    && !state.registrations.is_empty()
            });
            if armed {
                return;
            }
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "watchdog worker never armed a deadline"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn fast_reads_do_not_notify_the_watchdog() {
        let watchdog = private_watchdog();
        let budget = Duration::from_secs(30);
        // The first read arms the worker; then it finishes so the next reads
        // arrive with no registrations while the worker is still timed for
        // that first deadline.
        let first = watchdog.register(Instant::now() + budget, Arc::new(AtomicBool::new(false)));
        wait_until_armed(&watchdog);
        drop(first);
        let before = watchdog.notifications.load(Ordering::SeqCst);
        for _ in 0..200 {
            let flag = Arc::new(AtomicBool::new(false));
            let registration = watchdog.register(Instant::now() + budget, Arc::clone(&flag));
            drop(registration);
            assert!(!flag.load(Ordering::SeqCst));
        }
        let notified = watchdog.notifications.load(Ordering::SeqCst) - before;
        // Each read used to notify once on registration and again on drop.
        // Two spare notifications tolerate a spurious worker wake clearing
        // `wake_at`, without hiding the old per-read churn.
        assert!(
            notified <= 2,
            "200 fast reads asked the watchdog to wake {notified} times"
        );
    }

    #[test]
    fn deadline_behind_a_finished_earlier_read_still_fires() {
        let watchdog = private_watchdog();
        let early = watchdog.register(
            Instant::now() + Duration::from_millis(40),
            Arc::new(AtomicBool::new(false)),
        );
        wait_until_armed(&watchdog);
        // Registered behind the armed deadline, so the worker is not woken...
        let flag = Arc::new(AtomicBool::new(false));
        let late = watchdog.register(
            Instant::now() + Duration::from_millis(120),
            Arc::clone(&flag),
        );
        // ...and the read it was armed for finishes without waking it either.
        drop(early);
        let start = Instant::now();
        while !flag.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            flag.load(Ordering::SeqCst),
            "the later deadline must still interrupt its read"
        );
        drop(late);
    }

    #[test]
    fn earlier_deadline_preempts_an_armed_later_one() {
        let watchdog = private_watchdog();
        let long = watchdog.register(
            Instant::now() + Duration::from_secs(30),
            Arc::new(AtomicBool::new(false)),
        );
        wait_until_armed(&watchdog);
        let flag = Arc::new(AtomicBool::new(false));
        let short = watchdog.register(
            Instant::now() + Duration::from_millis(30),
            Arc::clone(&flag),
        );
        let start = Instant::now();
        while !flag.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            flag.load(Ordering::SeqCst),
            "a deadline earlier than the armed one must wake the worker"
        );
        drop((short, long));
    }

    #[test]
    fn priority_scope_nests_and_restores_after_panic() {
        assert_eq!(current_read_priority(), ReadPriority::Foreground);
        let result = std::panic::catch_unwind(|| {
            with_read_priority(ReadPriority::Background, || {
                assert_eq!(current_read_priority(), ReadPriority::Background);
                with_read_priority(ReadPriority::Foreground, || {
                    assert_eq!(current_read_priority(), ReadPriority::Foreground);
                });
                assert_eq!(current_read_priority(), ReadPriority::Background);
                panic!("exercise priority restoration");
            });
        });
        assert!(result.is_err());
        assert_eq!(current_read_priority(), ReadPriority::Foreground);
    }

    #[test]
    fn many_deadline_reads_share_one_watchdog_thread() {
        let _lock = DEADLINE_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let initial = WATCHDOG_SPAWN_COUNT.load(Ordering::SeqCst);
        for _ in 0..50 {
            with_read_deadline(Some(Duration::from_secs(30)), |flag| {
                assert!(!flag.load(Ordering::SeqCst));
                Ok(())
            })
            .unwrap();
        }
        let barrier = Arc::new(Barrier::new(9));
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    with_read_deadline(Some(Duration::from_secs(30)), |flag| {
                        assert!(!flag.load(Ordering::SeqCst));
                        Ok(())
                    })
                    .unwrap();
                })
            })
            .collect();
        barrier.wait();
        for worker in workers {
            worker.join().unwrap();
        }
        assert!(WATCHDOG_SPAWN_COUNT.load(Ordering::SeqCst) - initial <= 1);
        // This process-wide registry is also used by GixGit tests in mod.rs;
        // the zero-count assertion relies on nextest's one-process-per-test isolation.
        assert_eq!(registration_count(), 0);
    }

    #[test]
    fn overlapping_deadlines_raise_only_the_expired_one() {
        let _lock = DEADLINE_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (long_ready_tx, long_ready_rx) = std::sync::mpsc::channel();
        let (short_expired_tx, short_expired_rx) = std::sync::mpsc::channel();
        let long = std::thread::spawn(move || {
            with_read_deadline(Some(Duration::from_secs(30)), |flag| {
                long_ready_tx.send(()).unwrap();
                let short_expired = short_expired_rx
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
                Ok((short_expired, !flag.load(Ordering::SeqCst)))
            })
            .unwrap()
        });
        long_ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let short = std::thread::spawn(move || {
            let raised = with_read_deadline(Some(Duration::from_millis(30)), |flag| {
                let start = std::time::Instant::now();
                while !flag.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(5) {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Ok(flag.load(Ordering::SeqCst))
            })
            .unwrap();
            short_expired_tx.send(raised).unwrap();
            raised
        });
        assert!(short.join().unwrap());
        assert_eq!(long.join().unwrap(), (true, true));
        // This process-wide registry is also used by GixGit tests in mod.rs;
        // the zero-count assertion relies on nextest's one-process-per-test isolation.
        assert_eq!(registration_count(), 0);
    }

    #[test]
    fn read_deadline_raises_flag_for_a_blocked_read() {
        let _lock = DEADLINE_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let raised = with_read_deadline(Some(Duration::from_millis(30)), |flag| {
            let start = Instant::now();
            while !flag.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(flag.load(Ordering::SeqCst))
        })
        .unwrap();
        assert!(raised, "deadline must interrupt a read that never finishes");
        // This process-wide registry is also used by GixGit tests in mod.rs;
        // the zero-count assertion relies on nextest's one-process-per-test isolation.
        assert_eq!(registration_count(), 0);
    }

    #[test]
    fn read_deadline_stays_down_for_a_fast_read_or_no_budget() {
        let _lock = DEADLINE_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let fast = with_read_deadline(Some(Duration::from_secs(30)), |flag| {
            Ok(flag.load(Ordering::SeqCst))
        })
        .unwrap();
        assert!(!fast);
        let off = with_read_deadline(None, |flag| Ok(flag.load(Ordering::SeqCst))).unwrap();
        assert!(!off);
        // This process-wide registry is also used by GixGit tests in mod.rs;
        // the zero-count assertion relies on nextest's one-process-per-test isolation.
        assert_eq!(registration_count(), 0);
    }

    #[test]
    fn watchdog_spawn_failure_is_retryable() {
        let _lock = DEADLINE_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        reset_watchdog();
        WATCHDOG_SPAWN_FAILURES.store(1, Ordering::SeqCst);
        let initial = WATCHDOG_SPAWN_COUNT.load(Ordering::SeqCst);

        let unavailable = with_read_deadline(Some(Duration::from_secs(30)), |flag| {
            Ok(flag.load(Ordering::SeqCst))
        });
        assert!(
            unavailable.is_err(),
            "an unavailable watchdog must fail the read instead of running unbounded"
        );

        let recovered = with_read_deadline(Some(Duration::from_secs(30)), |flag| {
            Ok(flag.load(Ordering::SeqCst))
        })
        .unwrap();
        assert!(!recovered);
        assert_eq!(WATCHDOG_SPAWN_COUNT.load(Ordering::SeqCst) - initial, 1);
        assert_eq!(registration_count(), 0);
    }

    #[test]
    fn every_status_walk_goes_through_the_budget() {
        fn production_slice(source: &str) -> &str {
            let marker = "#[cfg(test)]\nmod tests";
            let test_start = source.find(marker);
            assert!(test_start.is_some(), "test module marker must be present");
            let test_start = test_start.unwrap_or(source.len());
            &source[..test_start]
        }

        let mod_source = include_str!("mod.rs");
        let native_source = include_str!("native_diff.rs");
        let budget_source = include_str!("read_budget.rs");

        let mod_production = production_slice(mod_source);
        let native_production = production_slice(native_source);
        let budget_production = production_slice(budget_source);

        assert!(mod_production.contains("budgeted_status("));
        assert!(native_production.contains("budgeted_status("));
        assert_eq!(
            mod_production
                .matches(".status(gix::progress::Discard)")
                .count(),
            0
        );
        assert_eq!(
            native_production
                .matches(".status(gix::progress::Discard)")
                .count(),
            0
        );
        assert_eq!(
            budget_production
                .matches(".status(gix::progress::Discard)")
                .count(),
            1
        );
    }
}
