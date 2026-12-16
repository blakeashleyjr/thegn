//! The push-to-phone publisher workers (host process).
//!
//! [`crate::notify::NotifyState::emit_push`] hands a [`PushJob`] to a
//! [`PushRouter`], which owns one bounded channel per configured sink. Each
//! sink with a provider gets its own dedicated OS thread owning a
//! current-thread tokio runtime that drives the async `PushProvider` seam
//! (`thegn_svc::push`), so a slow or rate-limited sink never stalls another.
//! Best-effort by contract: a bounded queue per sink (drop-on-overflow with a
//! counter on the sender side), the provider's own ≤2-retry, and never a block
//! on the event loop.
//!
//! It is wired at startup (`run.rs`) **only when `[notifications.push]` is
//! configured**; otherwise no router exists and `emit_push` is a silent no-op.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::time::{Duration, Instant};

use thegn_core::config::{PushConfig, PushKind};
use thegn_core::notification::Priority;
use thegn_core::notification_render::RenderedNotification;
use thegn_core::seam::{ErrorClass, SeamError};
use thegn_svc::push::rate_limit::{Decision, TokenBucket};
use thegn_svc::push::{PushMessage, PushProvider};

use crate::notification_delivery::{DeliveryEvent, DeliverySnapshot};

/// A queued push, built at the emit site ([`crate::notify::NotifyState::emit_push`]).
pub struct PushJob {
    /// The configured sink name, never an endpoint.
    pub sink: String,
    pub title: String,
    pub body: String,
    pub priority: Priority,
    pub kind: String,
    pub worktree: String,
    /// Provider-neutral rendering for webhook sinks. `None` is retained only
    /// for old unit-test/ntfy construction; routed jobs always carry it.
    pub rendered: Option<RenderedNotification>,
}

/// The bounded queue depth of each sink. Small on purpose: push is best-effort
/// and a phone needs no backlog; overflow drops (counted) rather than growing
/// memory behind a stalled server.
pub const QUEUE_DEPTH: usize = 64;

/// A deferred job gets only this much time to acquire its provider token.  A
/// bounded window keeps a saturated sink from turning the worker into an
/// unbounded backlog while allowing the normal one-request/second providers
/// to make progress off the event loop.
const RATE_LIMIT_RETRY_BUDGET: Duration = Duration::from_secs(2);

type Providers = BTreeMap<String, Box<dyn PushProvider>>;
type DeliveryRows = Vec<(String, String)>;

/// What happened to one job handed to [`PushRouter::try_send`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteOutcome {
    /// Accepted into the sink's own bounded queue.
    Queued,
    /// The sink's queue is full; the job was dropped.
    Full,
    /// The sink is configured but has no deliverable worker (its provider
    /// failed to build, or its worker thread is gone); the job is dead.
    DeadLetter,
    /// The sink is not configured at all (stale route); the job is ignored.
    Unknown,
}

/// One bounded sender per configured sink.
#[derive(Default)]
pub struct PushRouter {
    senders: BTreeMap<String, SyncSender<PushJob>>,
    /// Configured sinks (they have delivery rows) without a provider.
    unavailable: BTreeSet<String>,
}

impl PushRouter {
    /// Route a job to its sink's own queue without blocking.
    pub fn try_send(&self, job: PushJob) -> RouteOutcome {
        if let Some(tx) = self.senders.get(&job.sink) {
            return match tx.try_send(job) {
                Ok(()) => RouteOutcome::Queued,
                Err(TrySendError::Full(_)) => RouteOutcome::Full,
                Err(TrySendError::Disconnected(_)) => RouteOutcome::DeadLetter,
            };
        }
        if self.unavailable.contains(&job.sink) {
            RouteOutcome::DeadLetter
        } else {
            RouteOutcome::Unknown
        }
    }
}

/// Spawn one worker per provider and return the router that feeds them, or
/// `None` when no sink is configured (push is then a silent no-op). A sink with
/// a delivery row but no provider still gets a route so its jobs are counted
/// as dead letters instead of vanishing.
pub(crate) fn spawn_workers(
    providers: Providers,
    rows: &DeliveryRows,
    snapshot: &DeliverySnapshot,
) -> Option<PushRouter> {
    if rows.is_empty() && providers.is_empty() {
        return None;
    }
    let mut router = PushRouter::default();
    for (name, _) in rows {
        if !providers.contains_key(name) {
            router.unavailable.insert(name.clone());
        }
    }
    for (name, provider) in providers {
        let (tx, rx) = std::sync::mpsc::sync_channel(QUEUE_DEPTH);
        router.senders.insert(name.clone(), tx);
        spawn_sink(name, rx, provider, snapshot.clone());
    }
    Some(router)
}

/// Spawn one sink's publisher worker on a dedicated `Background`-QoS thread.
/// Consumes `rx` until the sender is dropped.
fn spawn_sink(
    sink: String,
    rx: Receiver<PushJob>,
    provider: Box<dyn PushProvider>,
    snapshot: DeliverySnapshot,
) {
    thegn_core::thread_name::try_spawn_named("thegn-push", move || {
        // Housekeeping, not interactive: keep it off the perf cores (no-op
        // off Apple silicon).
        crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
        run_sink_worker(&sink, &rx, provider.as_ref(), &snapshot, || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
        });
        // best-effort: push worker: a failed spawn drops the receiver, so the router counts this sink's jobs as dead letters
    })
    .ok();
}

/// The body of one sink worker. `build_runtime` is injected so the
/// runtime-failure path is testable.
fn run_sink_worker(
    sink: &str,
    rx: &Receiver<PushJob>,
    provider: &dyn PushProvider,
    snapshot: &DeliverySnapshot,
    build_runtime: impl FnOnce() -> std::io::Result<tokio::runtime::Runtime>,
) {
    let rt = match build_runtime() {
        Ok(rt) => rt,
        Err(error) => {
            tracing::warn!(target: "thegn::push", sink = %sink, error = %error, "push worker runtime failed to start; dead-lettering this sink's notifications");
            // Drain so the bounded sender never wedges the emit site, and
            // settle every job the emit site already counted as queued.
            while let Ok(job) = rx.recv() {
                snapshot.event(&job.sink, DeliveryEvent::DeadLetter);
            }
            return;
        }
    };
    let mut limiter = TokenBucket::for_kind(provider.kind());
    while let Ok(job) = rx.recv() {
        let rendered = job.rendered.clone();
        let msg = to_message(job);
        if !acquire_rate_limit(&mut limiter, &rt, snapshot, sink) {
            continue;
        }
        // The provider owns its bounded retry; block this worker thread
        // (never the event loop) on the result, then count the re-attempts
        // it actually made.
        let retries_before = provider.retries_made();
        let result = if provider.kind() == PushKind::Ntfy {
            rt.block_on(provider.publish(&msg))
        } else if let Some(notification) = rendered.as_ref() {
            rt.block_on(provider.publish_rendered(notification))
        } else {
            Err(thegn_svc::push::PushError::Other(
                "rendered notification missing".into(),
            ))
        };
        let retries = provider.retries_made().saturating_sub(retries_before);
        for _ in 0..retries {
            snapshot.event(sink, DeliveryEvent::Retry);
        }
        if let Err(e) = result {
            if e.class() == ErrorClass::RateLimited {
                snapshot.event(sink, DeliveryEvent::RateLimitDrop);
            }
            snapshot.event(sink, DeliveryEvent::DeadLetter);
            tracing::debug!(target: "thegn::push", error = %e, "push delivery failed");
        } else {
            snapshot.event(sink, DeliveryEvent::Sent);
        }
    }
}

/// Consume one token for a queued sink job, waiting only on the worker's
/// current-thread runtime.  The same job is considered until the fixed retry
/// window expires; no deferred queue is created. A local wait is pacing, not a
/// failed delivery, so it is not counted as a retry.
fn acquire_rate_limit(
    limiter: &mut TokenBucket,
    rt: &tokio::runtime::Runtime,
    snapshot: &DeliverySnapshot,
    sink: &str,
) -> bool {
    let started = Instant::now();
    loop {
        let remaining = RATE_LIMIT_RETRY_BUDGET.saturating_sub(started.elapsed());
        match rate_limit_decision(limiter, remaining) {
            Decision::Send => return true,
            Decision::Defer(delay) => {
                // Build the timer inside the runtime: `tokio::time::sleep`
                // panics when constructed outside a runtime context.
                rt.block_on(async { tokio::time::sleep(delay).await });
            }
            Decision::Drop => {
                snapshot.event(sink, DeliveryEvent::RateLimitDrop);
                return false;
            }
        }
    }
}

/// Keep the production worker's policy decision in a small, directly tested
/// seam.  This is intentionally a thin wrapper around the service limiter so
/// the worker cannot accidentally bypass the configured sink policy again.
fn rate_limit_decision(limiter: &mut TokenBucket, retry_budget: Duration) -> Decision {
    limiter.decide(retry_budget)
}

/// Build one provider per effective sink.  Keeping the scalar factory call
/// here preserves the existing ntfy/inbox service API while allowing the
/// service seam to grow named providers independently. A configured sink whose
/// provider cannot be built (e.g. an unresolved `env:`/`file:` secret) keeps
/// its delivery row and is logged by name, never by endpoint.
pub(crate) fn providers_for(cfg: &PushConfig) -> (Providers, DeliveryRows) {
    let sinks = cfg.effective_sinks();
    let mut providers = BTreeMap::new();
    let mut rows = Vec::new();
    for sink in sinks {
        if !sink.is_configured() {
            continue;
        }
        rows.push((sink.name.clone(), sink.kind.as_str().to_string()));
        if let Some(provider) = thegn_svc::push::provider_for_sink(&sink) {
            providers.insert(sink.name, provider);
        } else {
            tracing::warn!(target: "thegn::push", sink = %sink.name, kind = sink.kind.as_str(), "push sink is configured but its provider could not be built (unresolved secret?); its notifications will be dead-lettered");
        }
    }
    (providers, rows)
}

/// Shape a job into a provider message: the notification text is the title, the
/// worktree basename rides the body as context, the kind becomes a tag.
fn to_message(job: PushJob) -> PushMessage {
    let mut body = job.body;
    if !job.worktree.is_empty() {
        let base = std::path::Path::new(&job.worktree)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| job.worktree.clone());
        body = if body.is_empty() {
            base
        } else {
            format!("{body}\n{base}")
        };
    }
    PushMessage {
        title: job.title,
        body,
        priority: job.priority,
        tags: vec![job.kind],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_carries_worktree_basename_and_kind_tag() {
        let m = to_message(PushJob {
            sink: "phone".into(),
            title: "tests failed".into(),
            body: String::new(),
            priority: Priority::Alert,
            kind: "test_failed".into(),
            worktree: "/home/u/code/app".into(),
            rendered: None,
        });
        assert_eq!(m.title, "tests failed");
        assert_eq!(m.body, "app", "worktree basename as context");
        assert_eq!(m.tags, vec!["test_failed".to_string()]);
        assert_eq!(m.priority, Priority::Alert);
    }

    #[test]
    fn message_without_worktree_has_empty_body() {
        let m = to_message(PushJob {
            sink: "phone".into(),
            title: "hi".into(),
            body: String::new(),
            priority: Priority::Notice,
            kind: "info".into(),
            worktree: String::new(),
            rendered: None,
        });
        assert!(m.body.is_empty());
    }

    #[test]
    fn worker_policy_consumes_defers_and_drops_tokens() {
        let mut limiter = TokenBucket::for_kind(PushKind::Slack);
        assert_eq!(
            rate_limit_decision(&mut limiter, Duration::ZERO),
            Decision::Send
        );
        assert!(matches!(
            rate_limit_decision(&mut limiter, Duration::from_secs(1)),
            Decision::Defer(wait) if wait > Duration::ZERO && wait <= Duration::from_secs(1)
        ));
        assert_eq!(
            rate_limit_decision(&mut limiter, Duration::ZERO),
            Decision::Drop
        );
    }

    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    use thegn_core::config_push::PushSinkConfig;
    use thegn_core::notification::NotificationKind;
    use thegn_core::notification_render::MarkdownFlavor;
    use thegn_core::seam::{Availability, BoxFuture, ProbeReport};
    use thegn_svc::push::PushError;

    /// A scripted provider: optionally blocks each publish on a gate, reports
    /// `retries_per_publish` re-attempts, and fails transiently on demand.
    struct FakeProvider {
        kind: PushKind,
        gate: Option<Mutex<Receiver<()>>>,
        retries_per_publish: u64,
        fail: bool,
        retries: AtomicU64,
    }

    impl FakeProvider {
        fn new(kind: PushKind) -> Self {
            Self {
                kind,
                gate: None,
                retries_per_publish: 0,
                fail: false,
                retries: AtomicU64::new(0),
            }
        }

        fn deliver(&self) -> Result<(), PushError> {
            if let Some(gate) = &self.gate {
                // Simulate a slow/rate-limited server: hold this worker.
                let _ = gate.lock().unwrap().recv();
            }
            self.retries
                .fetch_add(self.retries_per_publish, Ordering::Relaxed);
            if self.fail {
                Err(PushError::Transient("scripted".into()))
            } else {
                Ok(())
            }
        }
    }

    impl PushProvider for FakeProvider {
        fn kind(&self) -> PushKind {
            self.kind
        }
        fn publish<'a>(&'a self, _msg: &'a PushMessage) -> BoxFuture<'a, Result<(), PushError>> {
            Box::pin(async move { self.deliver() })
        }
        fn publish_rendered<'a>(
            &'a self,
            _notification: &'a RenderedNotification,
        ) -> BoxFuture<'a, Result<(), PushError>> {
            Box::pin(async move { self.deliver() })
        }
        fn retries_made(&self) -> u64 {
            self.retries.load(Ordering::Relaxed)
        }
        fn probe(&self) -> ProbeReport {
            ProbeReport::new("push", "fake", Availability::Ready)
        }
    }

    fn job(sink: &str) -> PushJob {
        PushJob {
            sink: sink.into(),
            title: "tests failed".into(),
            body: String::new(),
            priority: Priority::Alert,
            kind: "test_failed".into(),
            worktree: String::new(),
            rendered: Some(RenderedNotification::new(
                NotificationKind::TestFailed,
                Priority::Alert,
                "tests failed",
                "ci:run",
                "/repo",
                42,
                MarkdownFlavor::Slack,
            )),
        }
    }

    fn row(snapshot: &DeliverySnapshot, name: &str) -> crate::notification_delivery::SinkDelivery {
        snapshot
            .rows()
            .into_iter()
            .find(|row| row.name == name)
            .expect("configured sink row")
    }

    fn wait_for(mut done: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if done() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        done()
    }

    #[test]
    fn slow_sink_does_not_stall_or_starve_other_sinks() {
        let (release, gate) = std::sync::mpsc::channel();
        let mut slow = FakeProvider::new(PushKind::Ntfy);
        slow.gate = Some(Mutex::new(gate));
        let mut providers: Providers = BTreeMap::new();
        providers.insert("slow".into(), Box::new(slow));
        providers.insert("fast".into(), Box::new(FakeProvider::new(PushKind::Ntfy)));
        let rows: DeliveryRows = vec![
            ("fast".into(), "ntfy".into()),
            ("slow".into(), "ntfy".into()),
        ];
        let snapshot = DeliverySnapshot::default();
        snapshot.configure(rows.clone());
        let router = spawn_workers(providers, &rows, &snapshot).expect("router");

        // The slow sink's worker is now held by its first job; fill its own
        // queue past capacity.
        assert_eq!(router.try_send(job("slow")), RouteOutcome::Queued);
        let mut slow_full = false;
        for _ in 0..(QUEUE_DEPTH * 2) {
            if router.try_send(job("slow")) == RouteOutcome::Full {
                slow_full = true;
                break;
            }
        }
        assert!(slow_full, "the slow sink's own bounded queue overflows");

        // The other sink still has queue room and its own worker delivers.
        assert_eq!(router.try_send(job("fast")), RouteOutcome::Queued);
        assert!(
            wait_for(|| row(&snapshot, "fast").sent == 1),
            "fast sink delivered while the slow sink is stalled"
        );
        assert_eq!(row(&snapshot, "slow").sent, 0);
        drop(release);
    }

    #[test]
    fn unbuildable_sink_emits_one_dead_letter_through_install_and_notify_path() {
        use std::io::Write;
        use std::sync::{Arc, Mutex};
        use thegn_core::config::NotificationsConfig;
        use thegn_core::notification::Priority;
        use thegn_core::notification_route::{RouteDecision, SoundEmit};

        #[derive(Clone, Default)]
        struct LogCapture(Arc<Mutex<Vec<u8>>>);

        impl Write for LogCapture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let cfg = PushConfig {
            sinks: vec![PushSinkConfig {
                name: "oncall".into(),
                kind: PushKind::Slack,
                url: "env:THEGN_TEST_THE3516_UNSET_PUSH_URL".into(),
                ..PushSinkConfig::default()
            }],
            ..PushConfig::default()
        };
        let notifications = NotificationsConfig {
            push: cfg,
            ..NotificationsConfig::default()
        };
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let state = crate::notify::NotifyState::new(notifications.clone(), String::new(), waker);

        let capture = LogCapture::default();
        let writer = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            crate::run::install_push_workers(&state, notifications);
        });
        state.emit_push(
            &RouteDecision {
                record: true,
                effective_priority: Priority::Alert,
                desktop: false,
                toast: false,
                push_sinks: vec!["oncall".into()],
                sound: Some(SoundEmit::Bell),
            },
            "test_failed",
            "source",
            "title",
            "body",
            "",
        );

        let sink = row(&state.delivery_snapshot(), "oncall");
        assert_eq!(sink.dead_letters, 1);
        assert_eq!(sink.queued, 0);
        assert_eq!(sink.name, "oncall");
        let output = String::from_utf8(capture.0.lock().unwrap().clone()).expect("log output");
        assert!(output.contains("sink=oncall"), "{output}");
        assert!(
            !output.contains("THEGN_TEST_THE3516_UNSET_PUSH_URL"),
            "{output}"
        );
    }

    #[test]
    fn runtime_build_failure_dead_letters_every_drained_job() {
        let snapshot = DeliverySnapshot::default();
        snapshot.configure([("phone".to_string(), "ntfy".to_string())]);
        let (tx, rx) = std::sync::mpsc::sync_channel(QUEUE_DEPTH);
        tx.send(job("phone")).unwrap();
        tx.send(job("phone")).unwrap();
        drop(tx);
        let provider = FakeProvider::new(PushKind::Ntfy);
        run_sink_worker("phone", &rx, &provider, &snapshot, || {
            Err(std::io::Error::other("no runtime"))
        });
        let phone = row(&snapshot, "phone");
        assert_eq!(phone.dead_letters, 2);
        assert_eq!(phone.sent, 0);
    }

    #[test]
    fn retries_count_provider_reattempts_not_local_rate_limit_waits() {
        let snapshot = DeliverySnapshot::default();
        snapshot.configure([
            ("oncall".to_string(), "slack".to_string()),
            ("flaky".to_string(), "slack".to_string()),
        ]);
        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
        };

        // Three quick Slack jobs: the 1/s token bucket defers two of them,
        // but nothing failed, so no retries are recorded.
        let (tx, rx) = std::sync::mpsc::sync_channel(QUEUE_DEPTH);
        for _ in 0..3 {
            tx.send(job("oncall")).unwrap();
        }
        drop(tx);
        let provider = FakeProvider::new(PushKind::Slack);
        run_sink_worker("oncall", &rx, &provider, &snapshot, runtime);
        let oncall = row(&snapshot, "oncall");
        assert_eq!(oncall.sent, 3);
        assert_eq!(oncall.retries, 0, "token-bucket waits are not retries");

        // A provider that re-attempted twice and then failed transiently is
        // counted as exactly two retries and one dead letter.
        let (tx, rx) = std::sync::mpsc::sync_channel(QUEUE_DEPTH);
        tx.send(job("flaky")).unwrap();
        drop(tx);
        let mut provider = FakeProvider::new(PushKind::Slack);
        provider.retries_per_publish = 2;
        provider.fail = true;
        run_sink_worker("flaky", &rx, &provider, &snapshot, runtime);
        let flaky = row(&snapshot, "flaky");
        assert_eq!(flaky.retries, 2);
        assert_eq!(flaky.dead_letters, 1);
        assert_eq!(flaky.sent, 0);
    }

    #[test]
    fn deferred_rate_limit_wait_runs_on_a_plain_worker_thread() {
        let snapshot = DeliverySnapshot::default();
        snapshot.configure([(String::from("slack"), String::from("slack"))]);
        let worker = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let mut limiter = TokenBucket::for_kind(PushKind::Slack);
            assert!(acquire_rate_limit(&mut limiter, &rt, &snapshot, "slack"));
            assert!(acquire_rate_limit(&mut limiter, &rt, &snapshot, "slack"));
        });

        assert!(worker.join().is_ok(), "deferred wait must not panic");
    }
}
