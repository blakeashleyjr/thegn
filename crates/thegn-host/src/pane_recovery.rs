//! Retry only attachment of an existing session. Fresh opens have side effects
//! and an ambiguous failed/cancelled open must never be automatically repeated.

use crate::pane_source::ExecSource;
use anyhow::anyhow;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};
use thegn_svc::provider::{ExecControl, ExecSession};
use tokio::sync::mpsc;

pub(crate) enum Recovery {
    Attached(ExecSession),
    Absent,
    Cancelled,
    Exhausted(anyhow::Error),
}

/// One unexpected stop of the local pane daemon, shared by every pane whose
/// session died with it so the loop shows exactly one status for it.
#[derive(Debug, Default)]
pub struct DaemonOutage {
    /// Sessions lost and the daemon's exit reason, fixed when the first pane
    /// confirms its loss.
    settled: std::sync::OnceLock<(usize, Option<String>)>,
    published: std::sync::atomic::AtomicBool,
}

impl DaemonOutage {
    pub(crate) fn is_settled(&self) -> bool {
        self.settled.get().is_some()
    }

    /// Fix the cost of the outage. The first call wins.
    pub(crate) fn settle(&self, lost: usize, reason: Option<String>) {
        self.settled.get_or_init(|| (lost, reason));
    }

    pub(crate) fn message(&self) -> String {
        let (lost, reason) = self.settled.get().cloned().unwrap_or_default();
        let sessions = if lost == 1 { "session" } else { "sessions" };
        let reason = reason
            .map(|reason| format!(" ({reason})"))
            .unwrap_or_default();
        format!("pane daemon stopped unexpectedly; {lost} {sessions} lost{reason}")
    }

    /// The status line, for the first caller only: every pane of the outage
    /// reports it, in whichever drain its relay gets there.
    pub(crate) fn publish(&self) -> Option<String> {
        let first = !self
            .published
            .swap(true, std::sync::atomic::Ordering::Relaxed);
        first.then(|| self.message())
    }
}

/// What the relay knows about the session behind a pane. An exit code alone
/// cannot say whether a session that stopped answering is still alive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionReach {
    /// The first attach to a saved session has not settled yet.
    Attaching,
    /// The pane has a session (or is not relay-backed at all).
    Live,
    /// The first attach ran out of retries; the session may be alive.
    Unreached,
    /// A session that had been live stopped answering; it may be alive.
    Lost,
    /// The host proved the session absent and no replacement took its place.
    Gone,
}

/// The relay's `SessionReach`, shared with its pane. The instant is when the
/// session last became `Live` after a wait; `None` if the pane never waited.
pub(crate) struct ReachCell(Mutex<(SessionReach, Option<Instant>)>);

impl ReachCell {
    pub(crate) fn new(reach: SessionReach) -> Self {
        Self(Mutex::new((reach, None)))
    }

    pub(crate) fn get(&self) -> SessionReach {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).0
    }

    pub(crate) fn set(&self, reach: SessionReach) {
        let mut cell = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if reach == SessionReach::Live && cell.0 != SessionReach::Live {
            cell.1 = Some(Instant::now());
        }
        cell.0 = reach;
    }

    /// A fresh session replaced the old one. There is no saved session to wait
    /// for, so a blank pane gets no grace.
    pub(crate) fn replaced(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = (SessionReach::Live, None);
    }

    /// The reconnect ladder gave up. Proven absence outranks a later failure
    /// to reach the host.
    pub(crate) fn lose(&self) {
        if self.get() != SessionReach::Gone {
            self.set(SessionReach::Lost);
        }
    }

    /// Whether a blank pane is explained by its saved session: the session is
    /// not reached, or it was reached less than `grace` ago.
    pub(crate) fn awaiting_session(&self, grace: Duration) -> bool {
        let cell = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        match cell.0 {
            SessionReach::Attaching | SessionReach::Unreached | SessionReach::Lost => true,
            SessionReach::Live => cell.1.is_some_and(|since| since.elapsed() <= grace),
            SessionReach::Gone => false,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Policy {
    pub attempts: u32,
    pub attempt_timeout: Duration,
    pub budget: Duration,
    pub backoff: Duration,
    /// Ignore `attempts` and `budget`: retry until the session attaches, is
    /// proven absent, fails permanently, or the pane is closed.
    pub persistent: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            attempts: 6,
            attempt_timeout: Duration::from_secs(8),
            budget: Duration::from_secs(30),
            backoff: Duration::from_millis(250),
            persistent: false,
        }
    }
}

impl Policy {
    /// The policy for a dropped session of a source that does, or does not,
    /// outlive an outage (see `ExecSource::outlives_outage`).
    pub(crate) fn for_outage(persistent: bool) -> Self {
        Self {
            persistent,
            ..Self::default()
        }
    }

    /// A short bounded try before a pane's first attach reports an outage.
    pub(crate) fn probe() -> Self {
        Self {
            budget: Duration::from_secs(4),
            ..Self::default()
        }
    }

    /// Wait before retry number `retry` (1-based). An outage is retried for as
    /// long as it lasts, so its wait is capped, and jittered so that the panes
    /// of one peer do not all dial it at the same moment.
    fn delay(&self, retry: u32, jitter: u32) -> Duration {
        let doublings = retry.saturating_sub(1);
        if self.persistent {
            let delay = self.backoff.saturating_mul(1 << doublings.min(16));
            crate::media_watch::jittered(delay.min(Duration::from_secs(10)), jitter)
        } else {
            self.backoff.saturating_mul(1 << doublings.min(4))
        }
    }

    /// How often a wait checks whether the pane was closed. A long outage must
    /// not keep waking the host at the short bounded-recovery rate.
    fn cancel_poll(&self) -> Duration {
        Duration::from_millis(if self.persistent { 250 } else { 25 })
    }
}

/// An attach error that no retry can repair (a protocol mismatch).
pub(crate) fn is_permanent(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<thegn_svc::control::client::BootstrapError>()
        .is_some()
}

/// Controls remain in the existing bounded receiver, including resize ordering.
/// Nothing is consumed/replayed during recovery and producers retain the same
/// Full/backpressure behavior. Receiver::is_closed sees owner drop even when the
/// input queue is full; the short timer exists only while recovery is in flight.
pub(crate) async fn cancellable<T>(
    future: impl std::future::Future<Output = T>,
    controls: &mpsc::Receiver<ExecControl>,
) -> Option<T> {
    cancellable_every(future, controls, Policy::default().cancel_poll()).await
}

async fn cancellable_every<T>(
    future: impl std::future::Future<Output = T>,
    controls: &mpsc::Receiver<ExecControl>,
    poll: Duration,
) -> Option<T> {
    tokio::pin!(future);
    loop {
        if controls.is_closed() {
            return None;
        }
        tokio::select! {
            result = &mut future => {
                // The owner may close while the ready future is being polled.
                // Cancellation wins before callers can start a replacement.
                return if controls.is_closed() { None } else { Some(result) };
            },
            _ = tokio::time::sleep(poll) => {}
        }
    }
}

pub(crate) async fn backoff(delay: Duration, controls: &mpsc::Receiver<ExecControl>) -> bool {
    cancellable(tokio::time::sleep(delay), controls)
        .await
        .is_some()
}

pub(crate) async fn recover(
    source: &dyn ExecSource,
    id: &str,
    cols: u16,
    rows: u16,
    controls: &mpsc::Receiver<ExecControl>,
    policy: Policy,
) -> Recovery {
    let deadline = tokio::time::Instant::now() + policy.budget;
    let mut last_error = anyhow!("session recovery budget exhausted");
    let time_left = || {
        if policy.persistent {
            Duration::MAX
        } else {
            deadline.saturating_duration_since(tokio::time::Instant::now())
        }
    };
    let mut attempt = 0u32;
    while policy.persistent || attempt < policy.attempts {
        if attempt > 0 {
            let delay = policy
                .delay(attempt, crate::media_watch::jitter_sample())
                .min(time_left());
            let wait = tokio::time::sleep(delay);
            if cancellable_every(wait, controls, policy.cancel_poll())
                .await
                .is_none()
            {
                return Recovery::Cancelled;
            }
        }
        attempt = attempt.saturating_add(1);
        let remaining = time_left();
        if remaining.is_zero() {
            break;
        }
        let operation = async {
            match source.attach(id, cols, rows).await {
                Ok(session) => Ok(Recovery::Attached(session)),
                Err(attach_error) if is_permanent(&attach_error) => {
                    Ok(Recovery::Exhausted(attach_error))
                }
                Err(attach_error) => match source.session_absent(id).await {
                    Ok(true) => Ok(Recovery::Absent),
                    Ok(false) => Err(attach_error),
                    Err(query_error) => Err(attach_error.context(format!(
                        "session absence could not be established: {query_error}"
                    ))),
                },
            }
        };
        let timed = tokio::time::timeout(policy.attempt_timeout.min(remaining), operation);
        match cancellable_every(timed, controls, policy.cancel_poll()).await {
            None => return Recovery::Cancelled,
            Some(Ok(Ok(recovered))) => return recovered,
            Some(Ok(Err(error))) => last_error = error,
            Some(Err(_)) => last_error = anyhow!("session attach/roster attempt timed out"),
        }
    }
    Recovery::Exhausted(last_error)
}

pub(crate) async fn close_owned(source: &dyn ExecSource, id: Option<String>, detached: bool) {
    if !detached && let Some(id) = id {
        match tokio::time::timeout(Duration::from_secs(3), source.kill_session(&id)).await {
            Ok(Ok(())) => {}
            result => tracing::debug!(target: "thegn::daemon", session = %id, ?result,
                "close-time session kill did not complete"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::future::BoxFuture;
    use std::sync::{
        Mutex,
        atomic::{AtomicU32, Ordering},
    };
    use thegn_svc::provider::{ExecFrame, ExecSpec};

    struct Source {
        failures: u32,
        calls: AtomicU32,
        session: Mutex<Option<ExecSession>>,
        absent: bool,
        query_error: bool,
        bootstrap_error: bool,
        absence_calls: AtomicU32,
        hung: bool,
        kills: Mutex<Vec<String>>,
    }

    fn source(failures: u32) -> Source {
        let (_frames, frames) = mpsc::channel::<ExecFrame>(1);
        let (control, _commands) = mpsc::channel(1);
        let (_id, session_id) = tokio::sync::watch::channel(Some("same-id".into()));
        Source {
            failures,
            calls: AtomicU32::new(0),
            session: Mutex::new(Some(ExecSession {
                frames,
                control,
                session_id,
            })),
            absent: false,
            query_error: false,
            bootstrap_error: false,
            absence_calls: AtomicU32::new(0),
            hung: false,
            kills: Mutex::new(Vec::new()),
        }
    }

    impl ExecSource for Source {
        fn open<'a>(&'a self, _: &'a ExecSpec) -> BoxFuture<'a, anyhow::Result<ExecSession>> {
            Box::pin(async { panic!("recovery must never perform an unproven fresh open") })
        }
        fn attach<'a>(
            &'a self,
            id: &'a str,
            _: u16,
            _: u16,
        ) -> BoxFuture<'a, anyhow::Result<ExecSession>> {
            Box::pin(async move {
                assert_eq!(id, "same-id");
                let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
                if self.hung {
                    std::future::pending::<()>().await;
                }
                if self.bootstrap_error {
                    return Err(anyhow::Error::new(
                        thegn_svc::control::client::BootstrapError::VersionSkew {
                            server: "test daemon".into(),
                            daemon_proto: 2,
                            client_proto: 1,
                        },
                    ));
                }
                if attempt < self.failures {
                    return Err(anyhow!("temporary transport failure"));
                }
                self.session
                    .lock()
                    .unwrap()
                    .take()
                    .ok_or_else(|| anyhow!("no session"))
            })
        }
        fn session_absent<'a>(&'a self, _: &'a str) -> BoxFuture<'a, anyhow::Result<bool>> {
            Box::pin(async move {
                self.absence_calls.fetch_add(1, Ordering::SeqCst);
                if self.query_error {
                    Err(anyhow!("roster unavailable"))
                } else {
                    Ok(self.absent)
                }
            })
        }
        fn kill_session<'a>(&'a self, id: &'a str) -> BoxFuture<'a, anyhow::Result<()>> {
            Box::pin(async move {
                self.kills.lock().unwrap().push(id.into());
                Ok(())
            })
        }
    }

    fn policy() -> Policy {
        Policy {
            attempts: 4,
            attempt_timeout: Duration::from_millis(25),
            budget: Duration::from_millis(150),
            backoff: Duration::from_millis(1),
            persistent: false,
        }
    }

    fn persistent_policy() -> Policy {
        Policy {
            persistent: true,
            ..policy()
        }
    }

    #[test]
    fn outage_backoff_is_jittered_and_capped() {
        let policy = Policy::for_outage(true);
        assert_eq!(policy.delay(1, u32::MAX), Duration::from_millis(250));
        assert_eq!(policy.delay(1, 0), Duration::from_millis(125));
        for retry in [7, 40, u32::MAX] {
            assert_eq!(policy.delay(retry, u32::MAX), Duration::from_secs(10));
            assert_eq!(policy.delay(retry, 0), Duration::from_secs(5));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn persistent_recovery_outlasts_attempts_and_budget() {
        let (_tx, rx) = mpsc::channel(1);
        let mut source = source(100);
        // An unreachable roster is not proof that the session is gone.
        source.query_error = true;
        let start = tokio::time::Instant::now();
        assert!(matches!(
            recover(&source, "same-id", 80, 24, &rx, persistent_policy()).await,
            Recovery::Attached(_)
        ));
        assert_eq!(source.calls.load(Ordering::SeqCst), 101);
        assert!(start.elapsed() > policy().budget);
    }

    #[tokio::test(start_paused = true)]
    async fn persistent_recovery_still_stops_on_absence_mismatch_and_close() {
        let (tx, rx) = mpsc::channel(1);
        let mut absent = source(100);
        absent.absent = true;
        assert!(matches!(
            recover(&absent, "same-id", 80, 24, &rx, persistent_policy()).await,
            Recovery::Absent
        ));
        let mut mismatch = source(0);
        mismatch.bootstrap_error = true;
        assert!(matches!(
            recover(&mismatch, "same-id", 80, 24, &rx, persistent_policy()).await,
            Recovery::Exhausted(_)
        ));
        let unreachable = source(u32::MAX);
        let (recovery, ()) = tokio::join!(
            recover(&unreachable, "same-id", 80, 24, &rx, persistent_policy()),
            async {
                tokio::time::sleep(Duration::from_secs(600)).await;
                drop(tx);
            },
        );
        assert!(matches!(recovery, Recovery::Cancelled));
    }

    #[tokio::test]
    async fn transient_recovery_keeps_exact_id_and_existing_control_backpressure() {
        let source = source(2);
        let (tx, mut rx) = mpsc::channel(2);
        let input = ExecControl::Stdin(b"pending".to_vec());
        let resize = ExecControl::Resize {
            cols: 120,
            rows: 40,
        };
        tx.try_send(input.clone()).unwrap();
        tx.try_send(resize.clone()).unwrap();
        let result = recover(&source, "same-id", 80, 24, &rx, policy()).await;
        let Recovery::Attached(session) = result else {
            panic!("did not recover")
        };
        assert_eq!(session.session_id.borrow().as_deref(), Some("same-id"));
        assert_eq!(source.calls.load(Ordering::SeqCst), 3);
        assert!(matches!(
            tx.try_send(input.clone()),
            Err(mpsc::error::TrySendError::Full(_))
        ));
        assert_eq!(rx.try_recv().unwrap(), input);
        assert_eq!(rx.try_recv().unwrap(), resize);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn unknown_absence_retries_to_budget_but_proven_absence_stops() {
        let (tx, rx) = mpsc::channel(1);
        let mut unknown = source(100);
        unknown.query_error = true;
        assert!(matches!(
            recover(&unknown, "same-id", 80, 24, &rx, policy()).await,
            Recovery::Exhausted(_)
        ));
        assert_eq!(unknown.calls.load(Ordering::SeqCst), policy().attempts);
        let mut absent = source(100);
        absent.absent = true;
        assert!(matches!(
            recover(&absent, "same-id", 80, 24, &rx, policy()).await,
            Recovery::Absent
        ));
        assert_eq!(absent.calls.load(Ordering::SeqCst), 1);
        drop(tx);
    }

    #[tokio::test]
    async fn bootstrap_error_stops_recovery_before_absence_query() {
        let (_tx, rx) = mpsc::channel(1);
        let mut source = source(0);
        source.bootstrap_error = true;
        let result = recover(&source, "same-id", 80, 24, &rx, policy()).await;
        let Recovery::Exhausted(error) = result else {
            panic!("bootstrap error must exhaust recovery immediately")
        };
        assert!(
            error
                .downcast_ref::<thegn_svc::control::client::BootstrapError>()
                .is_some()
        );
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);
        assert_eq!(source.absence_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn hung_attach_is_time_bounded() {
        let (_tx, rx) = mpsc::channel(1);
        let mut hung = source(0);
        hung.hung = true;
        let start = tokio::time::Instant::now();
        assert!(matches!(
            recover(&hung, "same-id", 80, 24, &rx, policy()).await,
            Recovery::Exhausted(_)
        ));
        assert!(start.elapsed() < Duration::from_millis(500));
        assert!(hung.calls.load(Ordering::SeqCst) > 1);
    }

    #[tokio::test]
    async fn dropping_owner_cancels_hung_attach_even_with_buffered_input() {
        let (tx, rx) = mpsc::channel(1);
        tx.try_send(ExecControl::Stdin(b"queued".to_vec())).unwrap();
        let mut hung = source(0);
        hung.hung = true;
        let long = Policy {
            attempt_timeout: Duration::from_secs(20),
            budget: Duration::from_secs(30),
            ..policy()
        };
        let (recovery, ()) = tokio::join!(recover(&hung, "same-id", 80, 24, &rx, long), async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            drop(tx);
        },);
        assert!(matches!(recovery, Recovery::Cancelled));
        assert_eq!(hung.calls.load(Ordering::SeqCst), 1);
        close_owned(&hung, Some("same-id".into()), true).await;
        assert!(
            hung.kills.lock().unwrap().is_empty(),
            "detach must preserve the shell"
        );
        close_owned(&hung, Some("same-id".into()), false).await;
        assert_eq!(*hung.kills.lock().unwrap(), vec!["same-id"]);
    }

    #[tokio::test]
    async fn dropping_owner_interrupts_long_backoff() {
        let (tx, rx) = mpsc::channel(1);
        let start = tokio::time::Instant::now();
        let (completed, ()) = tokio::join!(backoff(Duration::from_secs(30), &rx), async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            drop(tx);
        },);
        assert!(!completed);
        assert!(start.elapsed() < Duration::from_millis(500));
    }
}
