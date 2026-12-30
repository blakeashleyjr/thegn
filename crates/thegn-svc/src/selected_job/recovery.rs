//! What the selected-job executors share around the ledger: the async form of
//! its operations, the owner's heartbeat, the staleness rule, the choice of the
//! rows a recovery pass settles, and the cost estimate.
//!
//! How a chosen row is settled (what is killed and deleted, and how that is
//! confirmed) stays with each executor (`crate::sprites::job`,
//! `crate::vercel::job`).

use std::time::Duration;

use anyhow::{Result, anyhow};

use super::attempt::{Cleanup, millis_i64};
use super::ledger::{AttemptStore, LedgerRecord};

/// Time a recovery pass leaves a non-terminal row alone beyond the owner's own
/// transfer and cleanup budgets, which may still be running in a live owner.
pub(crate) const RECONCILE_SLACK: Duration = Duration::from_secs(60);

/// Extra margin on the staleness test. The ledger deadline is wall-clock but a
/// live owner times its stream on the monotonic clock, which stops while the
/// host is suspended; the margin only absorbs small skew. A suspend longer than
/// it can still make a live row look stale unless the owner lease in the row
/// (live heartbeat or live owner process) vouches for it.
pub(crate) const RECONCILE_CLOCK_MARGIN: Duration = Duration::from_secs(120);

/// False for a row whose owner lease is live, whatever its age; otherwise the
/// age-only rule (rows without a lease keep it).
pub(crate) fn recovery_is_stale<R: LedgerRecord>(record: &R, now_ms: i64) -> bool {
    if record.lease().is_some_and(|lease| lease.is_live(now_ms)) {
        return false;
    }
    let allowance = Duration::from_secs(record.transfer_budget_secs())
        + R::CLEANUP_BUDGET
        + RECONCILE_SLACK
        + RECONCILE_CLOCK_MARGIN;
    now_ms >= record.deadline_ms().saturating_add(millis_i64(allowance))
}

/// The rows of `records` a recovery pass at `now_ms` has to settle, in order:
/// of those `owned` accepts (the pass's own binding), the terminal ones whose
/// cleanup is still pending, and the non-terminal ones that may have reached the
/// provider and are stale.
pub(crate) fn outstanding<R: LedgerRecord>(
    records: Vec<R>,
    now_ms: i64,
    owned: impl Fn(&R) -> bool,
) -> Vec<R> {
    records
        .into_iter()
        .filter(|record| {
            owned(record)
                && if record.is_terminal() {
                    record.cleanup() == Cleanup::Pending
                } else {
                    record.may_have_reached_provider() && recovery_is_stale(record, now_ms)
                }
        })
        .collect()
}

/// The per-attempt estimate: elapsed time (transfer included) at the configured
/// rate, or an explicitly unlabeled (`None`) cost when no rate is configured.
pub(crate) fn cost(elapsed: Duration, micros_per_second: u64) -> (Option<u64>, String) {
    let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
    if micros_per_second == 0 {
        return (None, format!("elapsed {elapsed_ms}ms (no configured rate)"));
    }
    (
        Some(elapsed_ms.saturating_mul(micros_per_second) / 1000),
        format!("elapsed {elapsed_ms}ms x {micros_per_second} micros/s (configured estimate)"),
    )
}

/// Run one ledger operation on a blocking thread (the ledger does synchronous
/// file I/O with fsync and rename, and waits for its lock).
async fn blocking<T: Send + 'static>(
    op: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(op)
        .await
        .map_err(|error| anyhow!("ledger task failed: {error}"))?
}

impl<R: LedgerRecord> AttemptStore<R> {
    /// [`mark`](Self::mark) from async code. It takes the ledger lock, so the
    /// owner's writes serialize with a recovery's compare-and-swap.
    pub(crate) async fn persist(&self, record: &R) -> Result<()> {
        let store = self.clone();
        let record = record.clone();
        blocking(move || store.mark(&record)).await
    }

    /// [`mark_if_unchanged`](Self::mark_if_unchanged) from async code.
    pub(crate) async fn persist_if_unchanged(&self, expected: &R, record: &R) -> Result<bool> {
        let store = self.clone();
        let expected = expected.clone();
        let record = record.clone();
        blocking(move || store.mark_if_unchanged(&expected, &record)).await
    }

    /// [`read`](Self::read) from async code.
    pub(crate) async fn load(&self, attempt: u64) -> Result<Option<R>> {
        let store = self.clone();
        blocking(move || store.read(attempt)).await
    }

    /// [`records`](Self::records) from async code.
    pub(crate) async fn load_all(&self) -> Result<Vec<R>> {
        let store = self.clone();
        blocking(move || store.records()).await
    }

    /// Refresh the owner's heartbeat by compare-and-swap against the row this
    /// run last wrote ([`refresh_lease`](Self::refresh_lease)). False means the
    /// stored row is no longer ours (a recovery settled it): the owner must stop
    /// trusting its own state. A failed write is not a loss; the next tick
    /// retries.
    pub(crate) async fn heartbeat(&self, record: &mut R) -> bool {
        let store = self.clone();
        let mut held = record.clone();
        let now_ms = thegn_core::util::now_ms();
        let result = blocking(move || {
            let ours = store.refresh_lease(&mut held, now_ms)?;
            Ok((ours, held))
        })
        .await;
        match result {
            Ok((true, held)) => {
                *record = held;
                true
            }
            Ok((false, _)) => false,
            Err(error) => {
                tracing::warn!(
                    target: "thegn::selected_job",
                    provider = R::PROVIDER,
                    %error,
                    attempt = record.attempt(),
                    "cannot refresh the owner lease heartbeat"
                );
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::attempt::OwnerLease;
    use super::super::ledger::tests::{TestRow, row, store};
    use super::*;

    /// The first instant a lease-less `row` (deadline 0) is stale.
    fn stale_at() -> i64 {
        millis_i64(
            Duration::from_secs(row(1).transfer_budget_secs())
                + TestRow::CLEANUP_BUDGET
                + RECONCILE_SLACK
                + RECONCILE_CLOCK_MARGIN,
        )
    }

    #[test]
    fn a_row_is_stale_at_its_allowance_unless_its_lease_is_live() {
        let now = stale_at();
        assert!(!recovery_is_stale(&row(1), now - 1));
        assert!(recovery_is_stale(&row(1), now));
        let leased = |heartbeat_ms| TestRow {
            lease: Some(OwnerLease {
                // No boot id: only the heartbeat can vouch for the owner.
                boot_id: None,
                ..OwnerLease::current(heartbeat_ms)
            }),
            ..row(1)
        };
        assert!(!recovery_is_stale(&leased(now), now));
        assert!(recovery_is_stale(&leased(0), now));
    }

    #[test]
    fn a_pass_settles_pending_cleanups_and_stale_rows_that_reached_the_provider() {
        let terminal = |attempt, cleanup| TestRow {
            terminal: true,
            cleanup,
            ..row(attempt)
        };
        let rows = || {
            vec![
                terminal(1, Cleanup::Pending),
                terminal(2, Cleanup::Done),
                row(3),
                TestRow {
                    reached_provider: false,
                    ..row(4)
                },
                row(5),
            ]
        };
        let due = |now_ms| -> Vec<u64> {
            outstanding(rows(), now_ms, |row| row.attempt != 5)
                .iter()
                .map(|row| row.attempt)
                .collect()
        };
        assert_eq!(due(stale_at() - 1), [1], "a young row is left to its owner");
        assert_eq!(due(stale_at()), [1, 3]);
    }

    #[test]
    fn cost_is_unlabeled_without_a_rate_and_saturates_with_one() {
        let elapsed = Duration::from_millis(2_500);
        assert_eq!(
            cost(elapsed, 0),
            (None, "elapsed 2500ms (no configured rate)".to_owned())
        );
        assert_eq!(
            cost(elapsed, 10),
            (
                Some(25),
                "elapsed 2500ms x 10 micros/s (configured estimate)".to_owned()
            )
        );
        assert_eq!(cost(Duration::MAX, 2).0, Some(u64::MAX / 1000));
    }

    #[tokio::test]
    async fn a_heartbeat_is_lost_to_a_recovery_but_survives_a_failed_write() {
        let (dir, store) = store();
        let mut owned = TestRow {
            lease: Some(OwnerLease::current(1_000)),
            ..row(1)
        };
        store.persist(&owned).await.unwrap();
        assert!(store.heartbeat(&mut owned).await);
        assert!(owned.lease.as_ref().unwrap().heartbeat_ms > 1_000);
        assert_eq!(store.load(1).await.unwrap().as_ref(), Some(&owned));

        // A recovery settles the row: the owner must fence.
        let settled = TestRow {
            terminal: true,
            lease: None,
            ..owned.clone()
        };
        assert!(store.persist_if_unchanged(&owned, &settled).await.unwrap());
        let before = owned.clone();
        assert!(!store.heartbeat(&mut owned).await);
        assert_eq!(owned, before);
        assert_eq!(store.load_all().await.unwrap(), [settled]);

        // An unreadable row proves nothing about ownership: keep running.
        let file = dir
            .path()
            .join("ledger")
            .join(super::super::attempt::attempt_file(1));
        std::fs::write(file, b"{").unwrap();
        assert!(store.heartbeat(&mut owned).await);
        assert_eq!(owned, before);
    }
}
