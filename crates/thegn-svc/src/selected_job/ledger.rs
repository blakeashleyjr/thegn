//! The durable attempt ledger shared by the selected-job executors.
//!
//! One private directory per project holds one JSON record per attempt. This
//! module owns everything about that store that does not depend on the
//! provider: opening the directory, reading and publishing the attempt records
//! and the binding, and the one lock that serializes a reservation, an owner's
//! writes and a recovery's compare-and-swap. What a record or a binding
//! contains, what a changed binding means (a refusal, or a new epoch) and how
//! an attempt is reserved stay with each executor (`crate::sprites::job`,
//! `crate::vercel::job`), as inherent methods on its own [`AttemptStore`]
//! instantiation.
//!
//! Locking rule: the lock conflicts between two descriptors of one process too,
//! so code that already holds it publishes with `write_record`, never with
//! [`AttemptStore::mark`], which would wait for itself.

use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use serde::de::DeserializeOwned;
use thegn_cas::Digest;
use thegn_core::fsperm::{PrivateDir, ensure_private_dir, open_private_dir, owned_by_current_user};
use thegn_job_spec::Recipe;

use super::attempt::{
    AttemptState, Cleanup, OwnerLease, attempt_file, attempt_from_file, state_name,
};

/// Largest ledger record read back (a record is under a kilobyte).
pub(crate) const RECORD_LIMIT: u64 = 256 * 1024;

/// The record naming what a ledger directory is pinned to.
const BINDING_FILE: &str = "binding.json";

const RESERVE_LOCK: &str = ".reserve.lock";

/// How long a ledger operation waits for the ledger lock before refusing. Every
/// holder does a few small reads and one atomic write, so 5 s covers honest
/// contention while staying well under the 15 s lease heartbeat; a holder that
/// never lets go is still a bounded, retryable error. Callers run on blocking
/// threads.
const LEDGER_LOCK_WAIT: Duration = Duration::from_secs(5);

/// The per-provider record an [`AttemptStore`] holds.
pub trait LedgerRecord:
    Serialize + DeserializeOwned + Clone + PartialEq + Send + Sync + 'static
{
    /// The provider name, which prefixes every ledger error
    /// (`<provider> job ledger: ...`).
    const PROVIDER: &'static str;
    /// The directory under `<state home>/thegn/` holding this provider's
    /// per-project ledgers.
    const LEDGER_DIR: &'static str;
    /// How long this provider's cleanup calls may take in a live owner. Part of
    /// the staleness rule, so it differs with what each cleanup does.
    const CLEANUP_BUDGET: Duration;
    /// What a ledger directory is pinned to.
    type Binding: Serialize + DeserializeOwned;

    fn attempt(&self) -> u64;
    /// The running owner's lease, when a run holds one.
    fn lease(&self) -> Option<&OwnerLease>;
    fn set_lease(&mut self, lease: OwnerLease);
    /// True when no further provider call can change the verdict.
    fn is_terminal(&self) -> bool;
    /// False only for a non-terminal row that proves no command or sandbox was
    /// left at the provider, so a recovery pass has nothing to settle.
    fn may_have_reached_provider(&self) -> bool;
    fn deadline_ms(&self) -> i64;
    /// The transfer budget the reserving runner pinned in the row.
    fn transfer_budget_secs(&self) -> u64;
    /// What this attempt counts against the project's spend envelope.
    fn committed_micros(&self) -> u64;
    fn cleanup(&self) -> Cleanup;
    /// Record a confirmed cleanup: [`Cleanup::Done`], plus whatever else the
    /// provider's record says about it.
    fn mark_cleaned_in_place(&mut self);
}

/// Why a reservation was refused. Nothing was sent to the provider in any case.
#[derive(Debug)]
pub enum ReserveRefusal {
    /// The attempt number is already recorded.
    Duplicate(AttemptState),
    /// The project's spend envelope cannot cover one more attempt.
    EnvelopeExhausted {
        committed: u64,
        cap: u64,
        envelope: u64,
    },
    /// The ledger is pinned to another Vercel team or project.
    IdentityMismatch { pinned: String, requested: String },
    /// The sprite is already bound to another project.
    SpriteBound { sprite: String, project: String },
    /// The ledger could not be read or written.
    Store(anyhow::Error),
}

impl std::fmt::Display for ReserveRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Duplicate(state) => {
                write!(f, "attempt is already recorded as {}", state_name(*state))
            }
            Self::EnvelopeExhausted {
                committed,
                cap,
                envelope,
            } => write!(
                f,
                "spend envelope exhausted ({committed} committed + {cap} cap > {envelope} micros)"
            ),
            Self::IdentityMismatch { pinned, requested } => write!(
                f,
                "this ledger is pinned to Vercel {pinned}, not {requested}; refusing to claim"
            ),
            Self::SpriteBound { sprite, project } => write!(
                f,
                "sprite {sprite:?} is already bound to project {project:?}; one project per sprite"
            ),
            Self::Store(error) => write!(f, "attempt ledger: {error:#}"),
        }
    }
}

/// The requested reservation of one attempt.
pub struct ReserveRequest<'a> {
    /// An explicit attempt number, or `None` to allocate the next free one
    /// under the ledger lock (two concurrent submits never pick the same).
    pub attempt: Option<u64>,
    pub recipe: Recipe,
    pub source: &'a Digest,
    /// Where per-attempt directories live on the remote machine.
    pub checkout_root: &'a str,
    pub deadline_ms: i64,
    pub transfer_budget_secs: u64,
    pub spend_cap_micros: u64,
    pub spend_envelope_micros: u64,
}

pub(crate) fn store_error<T>(result: Result<T>) -> Result<T, ReserveRefusal> {
    result.map_err(ReserveRefusal::Store)
}

/// The durable attempt ledger for one project, as a private file store.
pub struct AttemptStore<R> {
    dir: PathBuf,
    record: PhantomData<fn() -> R>,
}

// By hand: a derive would demand the same traits of `R`, which is only a tag.
impl<R> std::fmt::Debug for AttemptStore<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AttemptStore")
            .field("dir", &self.dir)
            .finish()
    }
}

impl<R> Clone for AttemptStore<R> {
    fn clone(&self) -> Self {
        Self::at(self.dir.clone())
    }
}

impl<R> PartialEq for AttemptStore<R> {
    fn eq(&self, other: &Self) -> bool {
        self.dir == other.dir
    }
}

impl<R> Eq for AttemptStore<R> {}

impl<R> AttemptStore<R> {
    /// A ledger at an explicit directory (tests, or an operator-chosen root).
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            record: PhantomData,
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

impl<R: LedgerRecord> AttemptStore<R> {
    /// `<state home>/thegn/<provider ledger directory>/<project>`.
    pub fn for_project(project: &str) -> Self {
        Self::at(
            thegn_core::util::xdg_state_home()
                .join("thegn")
                .join(R::LEDGER_DIR)
                .join(project),
        )
    }

    /// Open the ledger root, optionally creating it. Absent is `None`; anything
    /// that is not an owned real directory is an error.
    pub(crate) fn open(&self, create: bool) -> Result<Option<PrivateDir>> {
        let not_private = || format!("{} job ledger: not an owned private directory", R::PROVIDER);
        if create {
            ensure_private_dir(&self.dir).with_context(not_private)?;
            return open_private_dir(&self.dir)
                .map(Some)
                .with_context(not_private);
        }
        let metadata = match std::fs::symlink_metadata(&self.dir) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("{} job ledger: cannot stat the ledger", R::PROVIDER)
                });
            }
        };
        ensure!(
            !metadata.file_type().is_symlink()
                && metadata.is_dir()
                && owned_by_current_user(&metadata),
            "{} job ledger: {} is not an owned real directory",
            R::PROVIDER,
            self.dir.display()
        );
        open_private_dir(&self.dir)
            .map(Some)
            .with_context(not_private)
    }

    pub(crate) fn read_record<T: DeserializeOwned>(
        &self,
        root: &PrivateDir,
        name: &str,
    ) -> Result<Option<T>> {
        let Some(bytes) = root
            .read_regular(name, RECORD_LIMIT)
            .with_context(|| format!("{} job ledger: cannot read {name}", R::PROVIDER))?
        else {
            return Ok(None);
        };
        let record = serde_json::from_slice(&bytes)
            .with_context(|| format!("{} job ledger: {name} is not a valid record", R::PROVIDER))?;
        Ok(Some(record))
    }

    /// The binding this ledger directory is pinned to.
    pub fn binding(&self) -> Result<Option<R::Binding>> {
        let Some(root) = self.open(false)? else {
            return Ok(None);
        };
        self.read_binding(&root)
    }

    pub(crate) fn read_binding(&self, root: &PrivateDir) -> Result<Option<R::Binding>> {
        self.read_record(root, BINDING_FILE)
    }

    /// Pin the ledger to `binding`, atomically. The caller holds the ledger lock.
    pub(crate) fn write_binding(&self, root: &PrivateDir, binding: &R::Binding) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(binding)
            .with_context(|| format!("{} job ledger: encode", R::PROVIDER))?;
        root.write_owner_only_atomic(BINDING_FILE, &bytes)
            .with_context(|| format!("{} job ledger: cannot publish the binding", R::PROVIDER))?;
        Ok(())
    }

    /// Visit every attempt record in `root`, in directory order, one at a time:
    /// the history is unbounded, so a scan must not hold all of it.
    fn for_each_record(&self, root: &PrivateDir, mut visit: impl FnMut(R)) -> Result<()> {
        for name in root
            .file_names()
            .with_context(|| format!("{} job ledger: cannot list", R::PROVIDER))?
        {
            let Some(name) = name.to_str() else {
                continue;
            };
            if attempt_from_file(name).is_none() {
                continue;
            }
            if let Some(record) = self.read_record(root, name)? {
                visit(record);
            }
        }
        Ok(())
    }

    /// Every attempt record, oldest first. A record that cannot be read is an
    /// error, not a skip: an unreadable ledger must be repaired, never ignored.
    pub fn records(&self) -> Result<Vec<R>> {
        let Some(root) = self.open(false)? else {
            return Ok(Vec::new());
        };
        let mut records = Vec::new();
        self.for_each_record(&root, |record| records.push(record))?;
        records.sort_by_key(R::attempt);
        Ok(records)
    }

    pub fn read(&self, attempt: u64) -> Result<Option<R>> {
        let Some(root) = self.open(false)? else {
            return Ok(None);
        };
        self.read_record(&root, &attempt_file(attempt))
    }

    /// Publish a record atomically (tmp + fsync + rename), under the ledger
    /// lock. The lock is waited for, briefly and boundedly
    /// (`LEDGER_LOCK_WAIT`), rather than tried once: the owning run's writes
    /// must serialize with a recovery's compare-and-swap
    /// ([`mark_if_unchanged`](Self::mark_if_unchanged)), and a moment of
    /// contention must not turn into a lost write.
    pub fn mark(&self, record: &R) -> Result<()> {
        let root = self
            .open(true)?
            .with_context(|| format!("{} job ledger: the ledger root vanished", R::PROVIDER))?;
        let _lock = lock_ledger(&root, R::PROVIDER)?;
        self.write_record(&root, record)
    }

    /// The atomic publish itself. The caller holds the ledger lock.
    pub(crate) fn write_record(&self, root: &PrivateDir, record: &R) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(record)
            .with_context(|| format!("{} job ledger: encode", R::PROVIDER))?;
        root.write_owner_only_atomic(&attempt_file(record.attempt()), &bytes)
            .with_context(|| {
                format!(
                    "{} job ledger: cannot publish attempt {}",
                    R::PROVIDER,
                    record.attempt()
                )
            })?;
        Ok(())
    }

    /// Move the owner's heartbeat to `now_ms` by compare-and-swap against
    /// `record`, under the ledger lock: the stored row must be non-terminal and
    /// carry this run's lease; only the lease is rewritten. False means a
    /// recovery took the row and nothing was written: the owner must stop
    /// trusting its own state. The lease in `record` is updated only on success.
    pub fn refresh_lease(&self, record: &mut R, now_ms: i64) -> Result<bool> {
        let Some(lease) = record.lease().cloned() else {
            return Ok(true);
        };
        let Some(root) = self.open(false)? else {
            return Ok(false);
        };
        let _lock = lock_ledger(&root, R::PROVIDER)?;
        let Some(mut current) = self.read_record::<R>(&root, &attempt_file(record.attempt()))?
        else {
            return Ok(false);
        };
        // Ownership, not equality: the run changes other fields locally between
        // persists. Recovery always clears or replaces the lease when it settles
        // a row, so a changed lease or a terminal row means the run lost it.
        if current.is_terminal() || current.lease() != Some(&lease) {
            return Ok(false);
        }
        let refreshed = lease.refreshed(now_ms);
        current.set_lease(refreshed.clone());
        self.write_record(&root, &current)?;
        record.set_lease(refreshed);
        Ok(true)
    }

    /// Publish `record` only when the stored row still equals `expected` (the
    /// row as a recovery pass read it). The check and the write happen under the
    /// ledger lock, so a recovery never overwrites what the owning run wrote in
    /// between. False when the row changed or vanished; nothing is written.
    pub fn mark_if_unchanged(&self, expected: &R, record: &R) -> Result<bool> {
        let Some(root) = self.open(false)? else {
            return Ok(false);
        };
        let _lock = lock_ledger(&root, R::PROVIDER)?;
        let current = self.read_record::<R>(&root, &attempt_file(expected.attempt()))?;
        if current.as_ref() != Some(expected) {
            return Ok(false);
        }
        self.write_record(&root, record)?;
        Ok(true)
    }

    /// Confirm that what a cancelled or indeterminate attempt left on the
    /// provider is gone. Idempotent; a record that is not pending is left alone.
    /// The read and the write happen under the ledger lock, so a concurrent
    /// writer's fields are never overwritten with a stale copy.
    pub fn mark_cleaned(&self, attempt: u64) -> Result<bool> {
        let Some(root) = self.open(false)? else {
            return Ok(false);
        };
        let _lock = lock_ledger(&root, R::PROVIDER)?;
        let Some(mut record) = self.read_record::<R>(&root, &attempt_file(attempt))? else {
            return Ok(false);
        };
        if record.cleanup() != Cleanup::Pending {
            return Ok(false);
        }
        record.mark_cleaned_in_place();
        self.write_record(&root, &record)?;
        Ok(true)
    }

    /// The highest attempt number recorded in `root`, or 0.
    pub(crate) fn max_attempt(&self, root: &PrivateDir) -> Result<u64> {
        Ok(root
            .file_names()
            .with_context(|| format!("{} job ledger: cannot list", R::PROVIDER))?
            .iter()
            .filter_map(|name| name.to_str().and_then(attempt_from_file))
            .max()
            .unwrap_or(0))
    }

    /// Spend already committed by this project's attempts.
    pub(crate) fn committed_micros(&self, root: &PrivateDir) -> Result<u64> {
        let mut committed = 0u64;
        self.for_each_record(root, |record| {
            committed = committed.saturating_add(record.committed_micros());
        })?;
        Ok(committed)
    }
}

/// Take the ledger lock, retrying a held one with a short backoff for at most
/// `LEDGER_LOCK_WAIT`. Past that bound the lock is refused even if its holder
/// has just let go, so an operation that waited too long never writes late.
pub(crate) fn lock_ledger(root: &PrivateDir, provider: &str) -> Result<std::fs::File> {
    lock_ledger_with_wait(root, provider, LEDGER_LOCK_WAIT, |duration| {
        #[cfg(test)]
        contention::report();
        std::thread::sleep(duration);
    })
}

fn lock_ledger_with_wait(
    root: &PrivateDir,
    provider: &str,
    max_wait: Duration,
    mut wait: impl FnMut(Duration),
) -> Result<std::fs::File> {
    let file = root
        .open_or_create_regular_nofollow(RESERVE_LOCK)
        .with_context(|| format!("{provider} job ledger: cannot open the ledger lock"))?;
    let started = std::time::Instant::now();
    let mut backoff = Duration::from_millis(5);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                wait(backoff.min(max_wait.saturating_sub(started.elapsed())));
                // Checked after the wait, so a sleep that overran the budget
                // never leads to another attempt.
                if started.elapsed() >= max_wait {
                    bail!(
                        "{provider} job ledger: the ledger lock stayed busy for {}ms; \
                         another attempt is reserving; retry",
                        max_wait.as_millis()
                    );
                }
                backoff = (backoff * 2).min(Duration::from_millis(100));
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(error).with_context(|| {
                    format!("{provider} job ledger: cannot take the ledger lock")
                });
            }
        }
    }
}

/// Lets a test act once an operation is really waiting for the ledger lock,
/// instead of guessing from elapsed time.
#[cfg(test)]
pub(crate) mod contention {
    use std::cell::RefCell;
    use std::sync::mpsc::{Sender, channel};
    use std::thread::JoinHandle;

    thread_local! {
        static OBSERVER: RefCell<Option<Sender<()>>> = const { RefCell::new(None) };
    }

    /// Called by `lock_ledger` each time it finds the lock held.
    pub(super) fn report() {
        if let Some(observer) = OBSERVER.take() {
            observer.send(()).expect("the test awaits the contention");
        }
    }

    /// Run `op` on its own thread and return once it has found the ledger lock,
    /// which the caller holds, busy. Panics when `op` ends without waiting for
    /// the lock: its unused sender is dropped, which ends the `recv`.
    pub(crate) fn spawn_contending<T: Send + 'static>(
        op: impl FnOnce() -> T + Send + 'static,
    ) -> JoinHandle<T> {
        let (observer, contended) = channel();
        let worker = std::thread::spawn(move || {
            OBSERVER.set(Some(observer));
            let result = op();
            OBSERVER.set(None);
            result
        });
        contended
            .recv()
            .expect("the operation must wait for the held ledger lock");
        worker
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use serde::Deserialize;

    use super::contention::spawn_contending;
    use super::*;

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub(crate) struct TestRow {
        pub(crate) attempt: u64,
        pub(crate) lease: Option<OwnerLease>,
        pub(crate) terminal: bool,
        pub(crate) reached_provider: bool,
        pub(crate) cleanup: Cleanup,
        pub(crate) spent: u64,
    }

    impl LedgerRecord for TestRow {
        const PROVIDER: &'static str = "test";
        const LEDGER_DIR: &'static str = "test-jobs";
        const CLEANUP_BUDGET: Duration = Duration::from_secs(7);
        type Binding = String;

        fn attempt(&self) -> u64 {
            self.attempt
        }
        fn lease(&self) -> Option<&OwnerLease> {
            self.lease.as_ref()
        }
        fn set_lease(&mut self, lease: OwnerLease) {
            self.lease = Some(lease);
        }
        fn is_terminal(&self) -> bool {
            self.terminal
        }
        fn may_have_reached_provider(&self) -> bool {
            self.reached_provider
        }
        fn deadline_ms(&self) -> i64 {
            0
        }
        fn transfer_budget_secs(&self) -> u64 {
            30
        }
        fn committed_micros(&self) -> u64 {
            self.spent
        }
        fn cleanup(&self) -> Cleanup {
            self.cleanup
        }
        fn mark_cleaned_in_place(&mut self) {
            self.cleanup = Cleanup::Done;
        }
    }

    pub(crate) fn row(attempt: u64) -> TestRow {
        TestRow {
            attempt,
            lease: None,
            terminal: false,
            reached_provider: true,
            cleanup: Cleanup::NotNeeded,
            spent: 0,
        }
    }

    pub(crate) fn store() -> (tempfile::TempDir, AttemptStore<TestRow>) {
        let dir = tempfile::tempdir().unwrap();
        let store = AttemptStore::at(dir.path().join("ledger"));
        (dir, store)
    }

    #[test]
    fn the_ledger_lock_waits_out_a_brief_holder_but_not_a_stuck_one() {
        let (_dir, store) = store();
        let root = store.open(true).unwrap().unwrap();
        // A heartbeat-length hold is waited out, not refused.
        let held = lock_ledger(&root, "test").unwrap();
        let (retrying, observed_retry) = std::sync::mpsc::channel();
        let waiter_store = store.clone();
        let waiter = std::thread::spawn(move || {
            let waiter_root = waiter_store.open(true).unwrap().unwrap();
            lock_ledger_with_wait(&waiter_root, "test", LEDGER_LOCK_WAIT, |duration| {
                retrying.send(()).unwrap();
                std::thread::sleep(duration);
            })
        });
        observed_retry
            .recv_timeout(Duration::from_secs(1))
            .expect("the waiter observes the held lock before release");
        drop(held);
        let second = waiter
            .join()
            .unwrap()
            .expect("the brief holder is waited out");
        // A holder that never lets go is still a bounded, retryable refusal.
        let max_wait = Duration::from_millis(200);
        let started = std::time::Instant::now();
        let error = lock_ledger_with_wait(&root, "test", max_wait, std::thread::sleep)
            .expect_err("a stuck holder is refused");
        assert!(started.elapsed() >= max_wait);
        assert!(started.elapsed() <= max_wait + Duration::from_secs(2));
        assert_eq!(
            format!("{error:#}"),
            "test job ledger: the ledger lock stayed busy for 200ms; \
             another attempt is reserving; retry"
        );
        drop(second);
    }

    #[test]
    fn a_lock_released_after_the_budget_is_still_refused() {
        let (_dir, store) = store();
        let root = store.open(true).unwrap().unwrap();
        let mut held = Some(lock_ledger(&root, "test").unwrap());
        let max_wait = Duration::from_millis(20);
        // The one sleep overruns the budget, and the holder lets go during it.
        let error = lock_ledger_with_wait(&root, "test", max_wait, |_| {
            std::thread::sleep(max_wait);
            drop(held.take());
        })
        .expect_err("the budget is spent, so the free lock is not taken");
        assert!(
            format!("{error:#}").contains("stayed busy for 20ms"),
            "{error:#}"
        );
        assert!(held.is_none(), "the holder had let go");
        lock_ledger(&root, "test").expect("a retry succeeds");
    }

    #[test]
    fn the_binding_round_trips_and_is_replaced() {
        let (_dir, store) = store();
        assert_eq!(store.binding().unwrap(), None);
        let root = store.open(true).unwrap().unwrap();
        assert_eq!(store.read_binding(&root).unwrap(), None);
        for pin in ["one", "two"] {
            store.write_binding(&root, &pin.to_owned()).unwrap();
            assert_eq!(store.binding().unwrap().as_deref(), Some(pin));
        }
    }

    #[test]
    fn mark_waits_for_a_held_lock_then_lands() {
        let (_dir, store) = store();
        let root = store.open(true).unwrap().unwrap();
        let lock = lock_ledger(&root, "test").unwrap();
        let writer = {
            let store = store.clone();
            spawn_contending(move || store.mark(&row(1)))
        };
        assert_eq!(store.read(1).unwrap(), None);
        drop(lock);
        writer.join().unwrap().unwrap();
        assert_eq!(store.read(1).unwrap(), Some(row(1)));
    }

    #[test]
    fn mark_cleaned_is_idempotent_and_only_touches_pending_rows() {
        let (_dir, store) = store();
        let pending = TestRow {
            cleanup: Cleanup::Pending,
            ..row(1)
        };
        store.mark(&pending).unwrap();
        store.mark(&row(2)).unwrap();
        assert!(store.mark_cleaned(1).unwrap());
        assert_eq!(store.read(1).unwrap().unwrap().cleanup, Cleanup::Done);
        assert!(!store.mark_cleaned(1).unwrap());
        assert!(!store.mark_cleaned(2).unwrap());
        assert_eq!(store.read(2).unwrap(), Some(row(2)));
        assert!(!store.mark_cleaned(3).unwrap(), "no such attempt");
    }

    #[test]
    fn refresh_lease_refuses_a_terminal_or_re_leased_row() {
        let (_dir, store) = store();
        let mut owned = TestRow {
            lease: Some(OwnerLease::current(1_000)),
            ..row(1)
        };
        store.mark(&owned).unwrap();
        assert!(store.refresh_lease(&mut owned, 2_000).unwrap());
        assert_eq!(owned.lease.as_ref().unwrap().heartbeat_ms, 2_000);
        assert_eq!(store.read(1).unwrap().as_ref(), Some(&owned));

        for lost in [
            TestRow {
                terminal: true,
                ..owned.clone()
            },
            TestRow {
                lease: Some(OwnerLease::current(1_500)),
                ..owned.clone()
            },
        ] {
            store.mark(&lost).unwrap();
            let mut ours = owned.clone();
            assert!(!store.refresh_lease(&mut ours, 3_000).unwrap());
            assert_eq!(ours, owned, "a lost lease is not refreshed locally");
            assert_eq!(store.read(1).unwrap(), Some(lost), "nothing is written");
        }
    }

    #[test]
    fn a_ledger_scan_orders_numerically_and_ignores_other_files() {
        let (dir, store) = store();
        assert!(store.records().unwrap().is_empty());
        for (attempt, spent) in [(12, 5), (3, u64::MAX)] {
            store
                .mark(&TestRow {
                    spent,
                    ..row(attempt)
                })
                .unwrap();
        }
        let root = store.open(true).unwrap().unwrap();
        store.write_binding(&root, &"pin".to_owned()).unwrap();
        let attempts: Vec<u64> = store.records().unwrap().iter().map(|r| r.attempt).collect();
        assert_eq!(attempts, [3, 12]);
        assert_eq!(store.max_attempt(&root).unwrap(), 12);
        assert_eq!(store.committed_micros(&root).unwrap(), u64::MAX);
        // An unreadable row is an error, never a skip.
        std::fs::write(dir.path().join("ledger").join(attempt_file(4)), b"{").unwrap();
        let error = store.records().unwrap_err();
        assert!(
            format!("{error:#}").starts_with("test job ledger: attempt-0000000004.json"),
            "{error:#}"
        );
    }
}
