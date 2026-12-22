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

pub(super) fn budgeted_status<'repo>(
    repo: &'repo gix::Repository,
) -> anyhow::Result<gix::status::Platform<'repo, gix::progress::Discard>> {
    let available = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1);
    let status = repo
        .status(gix::progress::Discard)?
        .index_worktree_options_mut(|options| {
            options.thread_limit = status_thread_limit(current_read_priority(), available);
        });
    Ok(status)
}

struct Watchdog {
    registrations: Mutex<BTreeMap<(Instant, u64), Arc<AtomicBool>>>,
    changed: Condvar,
    next_id: AtomicU64,
}

impl Watchdog {
    fn new() -> Self {
        Self {
            registrations: Mutex::new(BTreeMap::new()),
            changed: Condvar::new(),
            next_id: AtomicU64::new(0),
        }
    }

    fn register(self: &Arc<Self>, deadline: Instant, flag: Arc<AtomicBool>) -> Registration {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let key = (deadline, id);
        let notify = {
            let mut registrations = self
                .registrations
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let was_earliest = registrations
                .first_key_value()
                .is_none_or(|(earliest, _)| key < *earliest);
            if registrations.insert(key, flag).is_some() {
                unreachable!("deadline registration ids must be unique");
            }
            was_earliest
        };
        if notify {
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
        let removed_earliest = {
            let mut registrations = self
                .watchdog
                .registrations
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let was_earliest = registrations
                .first_key_value()
                .is_some_and(|(key, _)| *key == self.key);
            let removed = registrations.remove(&self.key).is_some();
            was_earliest && removed
        };
        if removed_earliest {
            self.watchdog.changed.notify_one();
        }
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
    let mut registrations = watchdog
        .registrations
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    loop {
        let Some((&(deadline, _), _)) = registrations.first_key_value() else {
            registrations = watchdog
                .changed
                .wait(registrations)
                .unwrap_or_else(|error| error.into_inner());
            continue;
        };
        let now = Instant::now();
        if deadline <= now {
            let expired: Vec<_> = registrations
                .range(..=(now, u64::MAX))
                .map(|(key, _)| *key)
                .collect();
            for key in expired {
                if let Some(flag) = registrations.remove(&key) {
                    flag.store(true, Ordering::SeqCst);
                }
            }
            continue;
        }
        let wait = deadline.saturating_duration_since(now);
        let (next, _) = watchdog
            .changed
            .wait_timeout(registrations, wait)
            .unwrap_or_else(|error| error.into_inner());
        registrations = next;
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
                .registrations
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .len()
        })
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::{
        ReadPriority, WATCHDOG_SPAWN_COUNT, WATCHDOG_SPAWN_FAILURES, current_read_priority,
        registration_count, reset_watchdog, status_thread_limit, with_read_deadline,
        with_read_priority,
    };
    use std::sync::atomic::Ordering;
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
