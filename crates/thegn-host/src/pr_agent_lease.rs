use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use thegn_core::db::Db;
use thegn_core::git_run::{GitOutcome, GitTextError};
use thegn_core::pr_queue::{
    AgentHeadOutcome, PR_AGENT_MAX_LEASE_MS, PrAgentAdmit, PrAgentLease, PrAgentLeaseView,
    PrAgentRefusal, PrqStatus, expired_pr_agent_detail, pr_agent_lease_live,
};
use thegn_core::store::WorktreeAuxStore;

const LEASE_MS: i64 = PR_AGENT_MAX_LEASE_MS - 10_000;
const RENEW_EVERY: Duration = Duration::from_secs(60);

/// What a not-started PR agent's release did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NotStartedRelease {
    Refunded,
    RefundFailed(String),
    LeaseLost,
}

/// The row detail for an agent that never started (same wording as the merge queue).
pub(crate) fn not_started_detail(reason: &str, refund_failed: bool) -> String {
    if refund_failed {
        format!("agent did not start: {reason}; held (attempt refund failed)")
    } else {
        format!("agent did not start: {reason}; held, no attempt spent")
    }
}

fn heartbeat_failure_is_terminal(error: &anyhow::Error, lease_until_ms: i64, now_ms: i64) -> bool {
    error
        .to_string()
        .contains(thegn_core::pr_queue::PR_AGENT_LEASE_LOST)
        || now_ms >= lease_until_ms
}

/// One heartbeat renewal. The lease mutex is held only to snapshot and to store
/// the renewed lease, never across the database open and write, so the agent
/// thread's fenced writes do not queue behind a busy SQLite renewal. Returns
/// false once the lease is confirmed lost or has expired.
fn heartbeat_tick(
    lease: &Mutex<PrAgentLease>,
    renew: impl FnOnce(&PrAgentLease) -> anyhow::Result<PrAgentLease>,
) -> bool {
    let snapshot = lease
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    match renew(&snapshot) {
        Ok(renewed) => {
            let mut current = lease
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if current.key == renewed.key && current.generation == renewed.generation {
                *current = renewed;
            }
            true
        }
        Err(error) => {
            if heartbeat_failure_is_terminal(
                &error,
                snapshot.lease_until_ms,
                thegn_core::util::now_ms(),
            ) {
                tracing::debug!(target: "thegn::prq", %error, "PR-agent lease heartbeat confirmed lease loss or reached its expiry");
                return false;
            }
            tracing::debug!(target: "thegn::prq", %error, lease_until_ms = snapshot.lease_until_ms, "PR-agent lease heartbeat could not confirm ownership; retrying before lease expiry");
            true
        }
    }
}

/// Wake no later than the lease expiry, so a run of transient renew failures is
/// noticed as lease loss when the lease lapses, not up to one interval later.
fn heartbeat_wait(renew_every: Duration, lease_until_ms: i64, now_ms: i64) -> Duration {
    let left = u64::try_from(lease_until_ms.saturating_sub(now_ms)).unwrap_or(0);
    renew_every.min(Duration::from_millis(left))
}

pub(crate) fn lease_until_ms() -> i64 {
    thegn_core::util::now_ms() + LEASE_MS
}

pub(crate) fn owner_hint() -> String {
    format!("thegn pid {}", std::process::id())
}

pub(crate) struct PrAgentGuard {
    lease: Arc<Mutex<PrAgentLease>>,
    heartbeat: Option<(JoinHandle<()>, mpsc::Sender<()>)>,
    lost: Arc<AtomicBool>,
}

impl PrAgentGuard {
    pub(crate) fn admit(
        db: &Db,
        request: &PrAgentAdmit<'_>,
    ) -> anyhow::Result<Result<Self, PrAgentRefusal>> {
        Self::admit_with_renew_every(db, request, RENEW_EVERY)
    }

    fn admit_with_renew_every(
        db: &Db,
        request: &PrAgentAdmit<'_>,
        renew_every: Duration,
    ) -> anyhow::Result<Result<Self, PrAgentRefusal>> {
        let lease = match db.admit_pr_agent(request)? {
            thegn_core::pr_queue::PrAgentAdmission::Admitted(lease) => lease,
            thegn_core::pr_queue::PrAgentAdmission::Refused(refusal) => return Ok(Err(refusal)),
        };
        let lease = Arc::new(Mutex::new(lease));
        let lost = Arc::new(AtomicBool::new(false));
        let heartbeat = db.file_path().map(|path| {
            let (stop_tx, stop_rx) = mpsc::channel();
            let thread_lease = Arc::clone(&lease);
            let thread_lost = Arc::clone(&lost);
            let handle = thegn_core::thread_name::spawn_named("thegn-prlease", move || {
                crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
                loop {
                    let lease_until = thread_lease
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .lease_until_ms;
                    let wait = heartbeat_wait(renew_every, lease_until, thegn_core::util::now_ms());
                    match stop_rx.recv_timeout(wait) {
                        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            let renewed = heartbeat_tick(&thread_lease, |lease| {
                                // Bound every SQLite wait by the lease's own
                                // remaining life: a renewal that contends
                                // past expiry is lease loss, not a retry.
                                let remaining = |now_ms: i64| {
                                    Duration::from_millis(
                                        u64::try_from(lease.lease_until_ms.saturating_sub(now_ms))
                                            .unwrap_or(0),
                                    )
                                };
                                let now_ms = thegn_core::util::now_ms();
                                if now_ms >= lease.lease_until_ms {
                                    anyhow::bail!(thegn_core::pr_queue::PR_AGENT_LEASE_LOST);
                                }
                                Db::open_at_with_busy_timeout(&path, remaining(now_ms)).and_then(
                                    |db| {
                                        let now_ms = thegn_core::util::now_ms();
                                        if now_ms >= lease.lease_until_ms {
                                            anyhow::bail!(
                                                thegn_core::pr_queue::PR_AGENT_LEASE_LOST
                                            );
                                        }
                                        db.renew_pr_agent_with_timeout(
                                            lease,
                                            lease_until_ms(),
                                            remaining(now_ms),
                                        )
                                    },
                                )
                            });
                            if !renewed {
                                thread_lost.store(true, Ordering::Release);
                                break;
                            }
                        }
                    }
                }
            });
            (handle, stop_tx)
        });
        Ok(Ok(Self {
            lease,
            heartbeat,
            lost,
        }))
    }

    pub(crate) fn cancel_flag(&self) -> &AtomicBool {
        &self.lost
    }

    pub(crate) fn lease_lost(&self) -> bool {
        self.lost.load(Ordering::Acquire)
    }

    pub(crate) fn record_own_head(
        &self,
        db: &Db,
        admitted: &str,
        own: &str,
    ) -> anyhow::Result<bool> {
        if self.lost.load(Ordering::Acquire) {
            return Ok(false);
        }
        let lease = self
            .lease
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        db.record_pr_agent_head(&lease, admitted, own)
    }

    pub(crate) fn record_outcome(
        &self,
        db: &Db,
        outcome: AgentHeadOutcome,
    ) -> anyhow::Result<bool> {
        if self.lost.load(Ordering::Acquire) {
            return Ok(false);
        }
        let lease = self
            .lease
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        db.record_pr_agent_outcome(&lease, outcome)
    }

    pub(crate) fn attempt(&self) -> u32 {
        self.lease
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .attempt
    }

    pub(crate) fn finish(
        mut self,
        db: &Db,
        finished: Option<(&str, &str)>,
    ) -> anyhow::Result<bool> {
        self.stop_heartbeat();
        if self.lost.load(Ordering::Acquire) {
            return Ok(false);
        }
        let lease = self
            .lease
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        db.release_pr_agent(&lease, finished)
    }

    pub(crate) fn finish_not_started(mut self, db: &Db, reason: &str) -> NotStartedRelease {
        self.stop_heartbeat();
        if self.lost.load(Ordering::Acquire) {
            return NotStartedRelease::LeaseLost;
        }
        let lease = self
            .lease
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let status = PrqStatus::NeedsHuman.as_str();
        let detail = not_started_detail(reason, false);
        let refund_error = match db.refund_pr_agent_attempt(&lease, status, &detail) {
            Ok(true) => return NotStartedRelease::Refunded,
            Ok(false) => "the lease no longer matched".to_string(),
            Err(error) => error.to_string(),
        };
        let failed_detail = not_started_detail(reason, true);
        match db.release_pr_agent(&lease, Some((status, &failed_detail))) {
            Ok(true) => NotStartedRelease::RefundFailed(refund_error),
            Ok(false) => NotStartedRelease::LeaseLost,
            Err(error) => NotStartedRelease::RefundFailed(format!(
                "{refund_error}; release also failed: {error}"
            )),
        }
    }

    fn stop_heartbeat(&mut self) {
        if let Some((handle, stop_tx)) = self.heartbeat.take() {
            if let Err(error) = stop_tx.send(()) {
                tracing::debug!(target: "thegn::prq", %error, "PR-agent lease heartbeat stop signal was unavailable");
            }
            if handle.join().is_err() {
                tracing::debug!(target: "thegn::prq", "PR-agent lease heartbeat thread panicked");
            }
        }
    }
}

impl Drop for PrAgentGuard {
    fn drop(&mut self) {
        self.stop_heartbeat();
    }
}

pub(crate) fn observe_own_head(
    loc: &thegn_core::remote::GitLoc,
    admitted: &str,
    remote_head: impl FnOnce() -> Option<String>,
) -> Option<String> {
    match observe_own_head_with_reason(loc, admitted, remote_head) {
        Ok(own) => own,
        Err(error) => {
            tracing::warn!(target: "thegn::prq", %error, "could not read local PR-agent HEAD; not attributing a push");
            None
        }
    }
}

fn observe_own_head_with_reason(
    loc: &thegn_core::remote::GitLoc,
    admitted: &str,
    remote_head: impl FnOnce() -> Option<String>,
) -> Result<Option<String>, String> {
    let thegn_core::remote::GitLoc::Local(path) = loc else {
        return Ok(None);
    };
    // `admitted` is the forge's head for the PR. Only a full object id may reach
    // `git merge-base`: a revision expression such as `HEAD` would make any local
    // head "descend" from itself, and a leading `-` would be parsed as an option.
    if !is_full_oid(admitted) {
        return Ok(None);
    }
    let Some(local) = read_head(loc)? else {
        return Ok(None);
    };
    if local == admitted {
        return Ok(None);
    }
    let descends = thegn_core::util::git_is_ancestor(path, admitted, &local);
    if descends != Some(true) {
        return Ok(None);
    }
    Ok(thegn_core::pr_queue::own_agent_head(
        admitted,
        Some(&local),
        remote_head().as_deref(),
        descends,
    ))
}

fn is_full_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn read_head(loc: &thegn_core::remote::GitLoc) -> Result<Option<String>, String> {
    match loc.git_text(&["rev-parse", "--verify", "--quiet", "HEAD"]) {
        Ok(head) if head.is_empty() => Ok(None),
        Ok(head) => Ok(Some(head)),
        Err(error) if is_unborn_head(&error) => Ok(None),
        Err(error) => Err(format!("git HEAD read failed: {error}")),
    }
}

fn is_unborn_head(error: &GitTextError) -> bool {
    matches!(
        error,
        GitTextError::Failed(GitOutcome::Exit {
            code: Some(1),
            stderr_tail,
        }) if stderr_tail.is_empty()
    )
}

pub(crate) fn own_head_record_warning(number: u64, result: anyhow::Result<bool>) -> Option<String> {
    match result {
        Ok(true) => None,
        Ok(false) => Some(format!(
            "PR #{number}: the agent's push could not be recorded under its lease; the next refresh treats it as a foreign push"
        )),
        Err(error) => Some(format!(
            "PR #{number}: the agent's push could not be recorded under its lease; the next refresh treats it as a foreign push ({error})"
        )),
    }
}

pub(crate) fn outcome_record_warning(number: u64, result: anyhow::Result<bool>) -> Option<String> {
    match result {
        Ok(true) => None,
        Ok(false) => Some(format!(
            "PR #{number}: the agent run's outcome could not be recorded under its lease; `thegn pr queue list` will not show it"
        )),
        Err(error) => Some(format!(
            "PR #{number}: the agent run's outcome could not be recorded under its lease; `thegn pr queue list` will not show it ({error})"
        )),
    }
}

pub(crate) fn reconcile_expired(
    db: &Db,
    key: &str,
    number: u64,
    view: &PrAgentLeaseView,
) -> anyhow::Result<Option<String>> {
    if pr_agent_lease_live(Some(view), thegn_core::util::now_ms()) {
        return Ok(None);
    }
    let detail = expired_pr_agent_detail(view);
    if db.reap_expired_pr_agent(key, view.generation, &detail)? {
        Ok(Some(format!("PR #{number}: {detail}")))
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::pr_queue::PrAgentAdmission;

    #[test]
    fn finish_releases_and_a_lost_lease_reports_false() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pr-agent.db");
        let db = Db::open_at(&path).unwrap();
        db.enqueue_bound_pr(
            "/repo",
            1,
            Some("/repo/wt"),
            "feature",
            "main",
            "github",
            "https://github.com/me/repo/pull/1",
        )
        .unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        db.enqueue_bound_pr(
            "/repo",
            2,
            Some("/repo/wt"),
            "feature-2",
            "main",
            "github",
            "https://github.com/me/repo/pull/2",
        )
        .unwrap();
        let successful_row = db
            .list_pr_queue()
            .unwrap()
            .into_iter()
            .find(|queued| queued.number == 2)
            .unwrap();
        let successful_request = PrAgentAdmit {
            key: &successful_row.key,
            expected_attempts: 0,
            expected_checkout_gen: successful_row.checkout_gen,
            max_attempts: 3,
            head: "head-success",
            blocker: "ci",
            detail: "dispatch",
            lease_until_ms: lease_until_ms(),
            owner_hint: Some("test"),
            ci_candidate: None,
        };
        let successful_guard = PrAgentGuard::admit(&db, &successful_request)
            .unwrap()
            .unwrap();
        assert!(successful_guard.finish(&db, None).unwrap());
        let request = PrAgentAdmit {
            key: &row.key,
            expected_attempts: 0,
            expected_checkout_gen: row.checkout_gen,
            max_attempts: 3,
            head: "head-a",
            blocker: "ci",
            detail: "dispatch",
            lease_until_ms: thegn_core::util::now_ms() + 250,
            owner_hint: Some("test"),
            ci_candidate: None,
        };
        let old = match PrAgentGuard::admit(&db, &request).unwrap() {
            Ok(guard) => guard,
            Err(refusal) => panic!("unexpected refusal: {refusal}"),
        };
        std::thread::sleep(Duration::from_millis(300));
        let other = Db::open_at(&path).unwrap();
        let request = PrAgentAdmit {
            key: &row.key,
            expected_attempts: 1,
            expected_checkout_gen: row.checkout_gen,
            max_attempts: 3,
            head: "head-b",
            blocker: "ci",
            detail: "takeover",
            lease_until_ms: lease_until_ms(),
            owner_hint: Some("second"),
            ci_candidate: None,
        };
        let new = match other.admit_pr_agent(&request).unwrap() {
            PrAgentAdmission::Admitted(lease) => lease,
            result => panic!("expected takeover, got {result:?}"),
        };
        assert!(!old.finish(&db, None).unwrap());
        assert!(other.release_pr_agent(&new, None).unwrap());
    }

    #[test]
    fn lost_lease_raises_the_guard_cancel_flag() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pr-agent.db");
        let db = Db::open_at(&path).unwrap();
        db.enqueue_bound_pr(
            "/repo",
            1,
            Some("/repo/wt"),
            "feature",
            "main",
            "github",
            "https://github.com/me/repo/pull/1",
        )
        .unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        let request = PrAgentAdmit {
            key: &row.key,
            expected_attempts: 0,
            expected_checkout_gen: row.checkout_gen,
            max_attempts: 3,
            head: "head-a",
            blocker: "ci",
            detail: "dispatch",
            lease_until_ms: lease_until_ms(),
            owner_hint: Some("test"),
            ci_candidate: None,
        };
        let guard = PrAgentGuard::admit_with_renew_every(&db, &request, Duration::from_millis(20))
            .unwrap()
            .unwrap();
        assert!(!guard.lease_lost());
        let copy = guard.lease.lock().unwrap().clone();
        assert!(
            Db::open_at(&path)
                .unwrap()
                .release_pr_agent(&copy, None)
                .unwrap()
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !guard.cancel_flag().load(Ordering::Acquire) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(guard.cancel_flag().load(Ordering::Acquire));
        assert!(!guard.finish(&db, None).unwrap());
    }

    #[test]
    fn live_lease_keeps_the_guard_cancel_flag_clear() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pr-agent.db");
        let db = Db::open_at(&path).unwrap();
        db.enqueue_bound_pr(
            "/repo",
            1,
            Some("/repo/wt"),
            "feature",
            "main",
            "github",
            "https://github.com/me/repo/pull/1",
        )
        .unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        let request = PrAgentAdmit {
            key: &row.key,
            expected_attempts: 0,
            expected_checkout_gen: row.checkout_gen,
            max_attempts: 3,
            head: "head-a",
            blocker: "ci",
            detail: "dispatch",
            lease_until_ms: lease_until_ms(),
            owner_hint: Some("test"),
            ci_candidate: None,
        };
        let guard = PrAgentGuard::admit_with_renew_every(&db, &request, Duration::from_millis(20))
            .unwrap()
            .unwrap();
        std::thread::sleep(Duration::from_millis(150));
        assert!(!guard.cancel_flag().load(Ordering::Acquire));
        assert!(guard.finish(&db, None).unwrap());
    }

    fn admitted_lease(db: &Db) -> PrAgentLease {
        db.enqueue_bound_pr(
            "/repo",
            1,
            Some("/repo/wt"),
            "feature",
            "main",
            "github",
            "https://github.com/me/repo/pull/1",
        )
        .unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        let request = PrAgentAdmit {
            key: &row.key,
            expected_attempts: 0,
            expected_checkout_gen: row.checkout_gen,
            max_attempts: 3,
            head: "head-a",
            blocker: "ci",
            detail: "dispatch",
            lease_until_ms: lease_until_ms(),
            owner_hint: Some("test"),
            ci_candidate: None,
        };
        match db.admit_pr_agent(&request).unwrap() {
            PrAgentAdmission::Admitted(lease) => lease,
            result => panic!("expected admission, got {result:?}"),
        }
    }

    #[test]
    fn heartbeat_renewal_does_not_hold_the_lease_mutex() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("pr-agent.db")).unwrap();
        let admitted = admitted_lease(&db);
        let lease = Arc::new(Mutex::new(admitted.clone()));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let thread_lease = Arc::clone(&lease);
        let renewed_until = admitted.lease_until_ms + 1_000;
        let heartbeat = std::thread::spawn(move || {
            heartbeat_tick(&thread_lease, |snapshot| {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                let mut renewed = snapshot.clone();
                renewed.lease_until_ms = renewed_until;
                Ok(renewed)
            })
        });
        entered_rx.recv().unwrap();
        // The agent thread's fenced writes and `attempt()` lock the lease; a slow
        // (SQLite-busy) renewal must not block them.
        assert!(
            lease.try_lock().is_ok(),
            "renewal must not hold the lease mutex"
        );
        release_tx.send(()).unwrap();
        assert!(heartbeat.join().unwrap());
        assert_eq!(lease.lock().unwrap().lease_until_ms, renewed_until);
    }

    #[test]
    fn heartbeat_renewal_is_not_stored_over_a_newer_generation() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("pr-agent.db")).unwrap();
        let admitted = admitted_lease(&db);
        let lease = Mutex::new(admitted.clone());
        let mut newer = admitted.clone();
        newer.generation += 1;
        assert!(heartbeat_tick(&lease, |snapshot| {
            *lease.try_lock().expect("lease is free during renewal") = newer.clone();
            let mut renewed = snapshot.clone();
            renewed.lease_until_ms += 1_000;
            Ok(renewed)
        }));
        let current = lease.lock().unwrap();
        assert_eq!(current.generation, newer.generation);
        assert_eq!(current.lease_until_ms, admitted.lease_until_ms);
    }

    #[test]
    fn heartbeat_tick_reports_a_lost_lease() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("pr-agent.db")).unwrap();
        let lease = Mutex::new(admitted_lease(&db));
        assert!(!heartbeat_tick(&lease, |_| Err(anyhow::anyhow!(
            "{}",
            thegn_core::pr_queue::PR_AGENT_LEASE_LOST
        ))));
        assert!(heartbeat_tick(&lease, |_| Err(anyhow::anyhow!(
            "database is busy"
        ))));
    }

    #[test]
    fn heartbeat_wait_never_sleeps_past_the_lease_expiry() {
        let every = Duration::from_secs(60);
        assert_eq!(heartbeat_wait(every, 1_000_000, 0), every);
        assert_eq!(
            heartbeat_wait(every, 1_250, 1_000),
            Duration::from_millis(250)
        );
        assert_eq!(heartbeat_wait(every, 1_000, 2_000), Duration::ZERO);
    }

    #[test]
    fn transient_renew_failures_retry_while_the_lease_is_live() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pr-agent.db");
        let db = Db::open_at(&path).unwrap();
        db.enqueue_bound_pr(
            "/repo",
            1,
            Some("/repo/wt"),
            "feature",
            "main",
            "github",
            "https://github.com/me/repo/pull/1",
        )
        .unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        let request = PrAgentAdmit {
            key: &row.key,
            expected_attempts: 0,
            expected_checkout_gen: row.checkout_gen,
            max_attempts: 3,
            head: "head-a",
            blocker: "ci",
            detail: "dispatch",
            lease_until_ms: thegn_core::util::now_ms() + 2_000,
            owner_hint: Some("test"),
            ci_candidate: None,
        };
        let original_deadline = request.lease_until_ms;
        let guard = PrAgentGuard::admit_with_renew_every(&db, &request, Duration::from_millis(20))
            .unwrap()
            .unwrap();
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER deny_renew BEFORE UPDATE OF agent_claim_lease_until_ms ON pr_queue
                 BEGIN SELECT RAISE(ABORT, 'database is busy'); END;",
            )
            .unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !guard.lease_lost(),
            "a transient renewal error does not cancel a still-live lease"
        );
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute("DROP TRIGGER deny_renew", [])
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while guard.lease.lock().unwrap().lease_until_ms <= original_deadline
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(guard.lease.lock().unwrap().lease_until_ms > original_deadline);
        assert!(!guard.lease_lost());
        assert!(guard.finish(&db, None).unwrap());
    }

    #[test]
    fn database_contention_across_expiry_cancels_without_reviving_the_lease() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pr-agent.db");
        let db = Db::open_at(&path).unwrap();
        db.enqueue_bound_pr(
            "/repo",
            1,
            Some("/repo/wt"),
            "feature",
            "main",
            "github",
            "https://github.com/me/repo/pull/1",
        )
        .unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        let request = PrAgentAdmit {
            key: &row.key,
            expected_attempts: 0,
            expected_checkout_gen: row.checkout_gen,
            max_attempts: 3,
            head: "head-a",
            blocker: "ci",
            detail: "dispatch",
            lease_until_ms: thegn_core::util::now_ms() + 300,
            owner_hint: Some("test"),
            ci_candidate: None,
        };
        let guard = PrAgentGuard::admit_with_renew_every(&db, &request, Duration::from_millis(20))
            .unwrap()
            .unwrap();
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let lease = guard.lease.lock().unwrap().clone();
        let renewal_path = path.clone();
        let renewal_barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let renewal_barrier_thread = std::sync::Arc::clone(&renewal_barrier);
        let delayed_renewal = std::thread::spawn(move || {
            renewal_barrier_thread.wait();
            let db = Db::open_at_with_busy_timeout(&renewal_path, Duration::from_secs(2)).unwrap();
            db.renew_pr_agent_with_timeout(
                &lease,
                thegn_core::util::now_ms() + 60_000,
                Duration::from_secs(2),
            )
        });
        renewal_barrier.wait();
        // Let a renewal reach SQLite and block behind the held write lock.
        std::thread::sleep(Duration::from_millis(80));
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !guard.lease_lost() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            guard.lease_lost(),
            "expiry cancels while the writer still holds its lock"
        );
        let held_deadline: i64 = writer
            .query_row(
                "SELECT agent_claim_lease_until_ms FROM pr_queue WHERE key=?1",
                [&row.key],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(held_deadline, request.lease_until_ms);
        writer.execute_batch("ROLLBACK").unwrap();
        assert!(delayed_renewal.join().unwrap().is_err());
        let stored_deadline: i64 = rusqlite::Connection::open(&path)
            .unwrap()
            .query_row(
                "SELECT agent_claim_lease_until_ms FROM pr_queue WHERE key=?1",
                [&row.key],
                |row| row.get(0),
            )
            .unwrap();
        assert!(stored_deadline <= thegn_core::util::now_ms());
        assert!(!guard.finish(&db, None).unwrap());
    }

    #[test]
    fn heartbeat_retries_transient_errors_until_the_lease_expires() {
        let transient = anyhow::anyhow!("database is busy");
        assert!(!heartbeat_failure_is_terminal(&transient, 200, 199));
        assert!(heartbeat_failure_is_terminal(&transient, 200, 200));

        let lost = anyhow::anyhow!("{}", thegn_core::pr_queue::PR_AGENT_LEASE_LOST);
        assert!(heartbeat_failure_is_terminal(&lost, 500, 100));
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "the fixture runs isolated local git commands"
    )]
    #[test]
    fn observe_own_head_attributes_only_a_pushed_descendant() {
        use std::cell::Cell;
        let dir = tempfile::tempdir().unwrap();
        git_fixture_repo(dir.path());
        let run = |args: &[&str]| {
            let status = thegn_core::util::git_cmd(dir.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(args)
                .status()
                .unwrap();
            assert!(
                status.success(),
                "git {args:?} failed in {}",
                dir.path().display()
            );
        };
        let head = || {
            thegn_core::util::git_cmd(dir.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout
        };
        let admitted = String::from_utf8(head()).unwrap().trim().to_owned();
        std::fs::write(dir.path().join("tracked"), "agent change\n").unwrap();
        run(&["add", "tracked"]);
        run(&["-c", "commit.gpgsign=false", "commit", "-m", "agent"]);
        let pushed = String::from_utf8(head()).unwrap().trim().to_owned();
        let loc = thegn_core::remote::GitLoc::Local(dir.path().to_path_buf());
        assert_eq!(
            observe_own_head(&loc, &admitted, || Some(pushed.clone())),
            Some(pushed.clone())
        );
        // A forge head that is not a full object id never reaches git: `HEAD`
        // and `HEAD~1` would make a foreign push look like the agent's own, and
        // a dash-prefixed value would be parsed as a `merge-base` option.
        for forged in ["HEAD", "HEAD~1", "--all", &admitted[..12]] {
            assert_eq!(
                observe_own_head(&loc, forged, || Some(pushed.clone())),
                None,
                "forged admitted head {forged:?}"
            );
        }
        assert_eq!(
            observe_own_head(&loc, &admitted, || Some(admitted.clone())),
            None
        );
        assert_eq!(observe_own_head(&loc, &admitted, || None), None);
        assert_eq!(
            observe_own_head(&loc, &admitted, || Some("f".repeat(40))),
            None
        );
        let remote = thegn_core::remote::GitLoc::from_db(
            dir.path().to_str().unwrap(),
            Some(r#"{"host":"example.invalid","port":22,"path":"/repo"}"#),
        );
        assert!(matches!(&remote, thegn_core::remote::GitLoc::Remote { .. }));
        let called = Cell::new(false);
        assert_eq!(
            observe_own_head(&remote, &admitted, || {
                called.set(true);
                None
            }),
            None
        );
        assert!(!called.get());

        run(&["reset", "--hard", &admitted]);
        let called = Cell::new(false);
        assert_eq!(
            observe_own_head(&loc, &admitted, || {
                called.set(true);
                Some(pushed)
            }),
            None
        );
        assert!(!called.get());

        let unborn = tempfile::tempdir().unwrap();
        let unborn_loc = thegn_core::remote::GitLoc::Local(unborn.path().to_path_buf());
        let status = thegn_core::util::git_cmd(unborn.path())
            .args(["init", "--quiet"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(
            observe_own_head(&unborn_loc, &admitted, || unreachable!()),
            None
        );

        let broken = tempfile::tempdir().unwrap();
        std::fs::write(broken.path().join(".git"), "gitdir: missing\n").unwrap();
        let broken_loc = thegn_core::remote::GitLoc::Local(broken.path().to_path_buf());
        let error = observe_own_head_with_reason(&broken_loc, &admitted, || None).unwrap_err();
        assert!(error.contains("git"), "{error}");
        assert_eq!(
            observe_own_head(&broken_loc, &admitted, || unreachable!()),
            None
        );
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "the fixture runs isolated local git commands"
    )]
    fn git_fixture_repo(dir: &std::path::Path) {
        thegn_core::fsperm::restrict_dir_to_owner(dir).unwrap();
        let run = |args: &[&str]| {
            let status = thegn_core::util::git_cmd(dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed in {}", dir.display());
        };
        run(&["-c", "commit.gpgsign=false", "init"]);
        run(&["config", "user.email", "test@example.invalid"]);
        run(&["config", "user.name", "Test"]);
        std::fs::write(dir.join("tracked"), "base\n").unwrap();
        run(&["add", "tracked"]);
        run(&["-c", "commit.gpgsign=false", "commit", "-m", "base"]);
    }

    #[test]
    fn record_own_head_is_fenced_to_the_live_generation() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("lease.db")).unwrap();
        db.enqueue_bound_pr(
            "/repo",
            1,
            Some("/repo/wt"),
            "feature",
            "main",
            "github",
            "https://github.com/me/repo/pull/1",
        )
        .unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        let request = PrAgentAdmit {
            key: &row.key,
            expected_attempts: 0,
            expected_checkout_gen: row.checkout_gen,
            max_attempts: 3,
            head: "head-a",
            blocker: "ci",
            detail: "dispatch",
            lease_until_ms: lease_until_ms(),
            owner_hint: Some("test"),
            ci_candidate: None,
        };
        let guard = PrAgentGuard::admit(&db, &request).unwrap().unwrap();
        assert!(guard.record_own_head(&db, "head-a", "head-b").unwrap());
        let lease = guard
            .lease
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert!(guard.finish(&db, None).unwrap());
        assert!(!db.record_pr_agent_head(&lease, "head-b", "head-c").unwrap());
    }

    #[test]
    fn own_head_database_error_becomes_a_driver_warning() {
        let warning =
            own_head_record_warning(7, Err(anyhow::anyhow!("injected database failure"))).unwrap();
        assert!(warning.contains("could not be recorded under its lease"));
        assert!(warning.contains("injected database failure"));
    }

    #[test]
    fn record_outcome_is_fenced_to_the_live_generation() {
        use thegn_core::pr_queue::AgentHeadOutcome;

        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("lease.db")).unwrap();
        db.enqueue_bound_pr(
            "/repo",
            1,
            Some("/repo/wt"),
            "feature",
            "main",
            "github",
            "https://github.com/me/repo/pull/1",
        )
        .unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        let request = PrAgentAdmit {
            key: &row.key,
            expected_attempts: 0,
            expected_checkout_gen: row.checkout_gen,
            max_attempts: 3,
            head: "head-a",
            blocker: "ci",
            detail: "dispatch",
            lease_until_ms: lease_until_ms(),
            owner_hint: Some("test"),
            ci_candidate: None,
        };
        let guard = PrAgentGuard::admit(&db, &request).unwrap().unwrap();
        assert!(
            guard
                .record_outcome(&db, AgentHeadOutcome::Unchanged)
                .unwrap()
        );
        assert_eq!(
            db.pr_agent_outcome(&row.key).unwrap().unwrap().outcome,
            "unchanged"
        );
        let lease = guard
            .lease
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert!(guard.finish(&db, None).unwrap());
        assert!(
            !db.record_pr_agent_outcome(&lease, AgentHeadOutcome::TeammatePush)
                .unwrap()
        );
        assert_eq!(
            db.pr_agent_outcome(&row.key).unwrap().unwrap().outcome,
            "unchanged"
        );
    }

    #[test]
    fn record_outcome_after_lease_loss_writes_nothing() {
        use thegn_core::pr_queue::AgentHeadOutcome;

        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("lease.db")).unwrap();
        db.enqueue_bound_pr(
            "/repo",
            1,
            Some("/repo/wt"),
            "feature",
            "main",
            "github",
            "https://github.com/me/repo/pull/1",
        )
        .unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        let request = PrAgentAdmit {
            key: &row.key,
            expected_attempts: 0,
            expected_checkout_gen: row.checkout_gen,
            max_attempts: 3,
            head: "head-a",
            blocker: "ci",
            detail: "dispatch",
            lease_until_ms: lease_until_ms(),
            owner_hint: Some("test"),
            ci_candidate: None,
        };
        let guard = PrAgentGuard::admit(&db, &request).unwrap().unwrap();
        guard.lost.store(true, Ordering::Release);
        assert!(
            !guard
                .record_outcome(&db, AgentHeadOutcome::AgentProgress)
                .unwrap()
        );
        assert!(db.pr_agent_outcome(&row.key).unwrap().is_none());
    }

    #[test]
    fn outcome_record_warning_texts() {
        assert!(outcome_record_warning(7, Ok(true)).is_none());
        let warning = "PR #7: the agent run's outcome could not be recorded under its lease; `thegn pr queue list` will not show it";
        assert_eq!(
            outcome_record_warning(7, Ok(false)).as_deref(),
            Some(warning)
        );
        assert_eq!(
            outcome_record_warning(7, Err(anyhow::anyhow!("injected database failure"))).as_deref(),
            Some(
                "PR #7: the agent run's outcome could not be recorded under its lease; `thegn pr queue list` will not show it (injected database failure)"
            ),
        );
    }

    #[test]
    fn not_started_detail_matches_the_merge_queue_wording() {
        assert_eq!(
            not_started_detail("sandbox entry refused", false),
            "agent did not start: sandbox entry refused; held, no attempt spent"
        );
        assert_eq!(
            not_started_detail("sandbox entry refused", true),
            "agent did not start: sandbox entry refused; held (attempt refund failed)"
        );
    }

    #[test]
    fn finish_not_started_refunds_under_a_live_lease() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("pr-agent.db")).unwrap();
        db.enqueue_bound_pr(
            "/repo",
            1,
            Some("/repo/wt"),
            "feature",
            "main",
            "github",
            "https://github.com/me/repo/pull/1",
        )
        .unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        let request = PrAgentAdmit {
            key: &row.key,
            expected_attempts: 0,
            expected_checkout_gen: row.checkout_gen,
            max_attempts: 3,
            head: "head-a",
            blocker: "ci",
            detail: "dispatch",
            lease_until_ms: lease_until_ms(),
            owner_hint: Some("test"),
            ci_candidate: None,
        };
        let guard = PrAgentGuard::admit(&db, &request).unwrap().unwrap();

        assert_eq!(
            guard.finish_not_started(&db, "sandbox entry refused"),
            NotStartedRelease::Refunded
        );
        let held = db.list_pr_queue().unwrap().remove(0);
        assert_eq!(held.agent_attempts, 0);
        assert_eq!(held.status, PrqStatus::NeedsHuman.as_str());
    }

    #[test]
    fn finish_not_started_holds_the_row_when_refund_write_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pr-agent.db");
        let db = Db::open_at(&path).unwrap();
        db.enqueue_bound_pr(
            "/repo",
            1,
            Some("/repo/wt"),
            "feature",
            "main",
            "github",
            "https://github.com/me/repo/pull/1",
        )
        .unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        let request = PrAgentAdmit {
            key: &row.key,
            expected_attempts: 0,
            expected_checkout_gen: row.checkout_gen,
            max_attempts: 3,
            head: "head-a",
            blocker: "ci",
            detail: "dispatch",
            lease_until_ms: lease_until_ms(),
            owner_hint: Some("test"),
            ci_candidate: None,
        };
        let guard = PrAgentGuard::admit(&db, &request).unwrap().unwrap();
        rusqlite::Connection::open(path)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER deny_attempt_refund BEFORE UPDATE OF agent_attempts ON pr_queue
                 BEGIN SELECT RAISE(ABORT, 'refund denied'); END;",
            )
            .unwrap();

        assert!(matches!(
            guard.finish_not_started(&db, "sandbox entry refused"),
            NotStartedRelease::RefundFailed(error) if error.contains("refund denied")
        ));
        let held = db.list_pr_queue().unwrap().remove(0);
        assert_eq!(held.agent_attempts, 1);
        assert_eq!(held.status, PrqStatus::NeedsHuman.as_str());
        assert!(
            held.detail
                .as_deref()
                .is_some_and(|detail| detail.contains("attempt refund failed"))
        );
    }
}
