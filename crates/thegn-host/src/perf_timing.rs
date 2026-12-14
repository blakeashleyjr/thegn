//! Measurement boundaries shared by the loop and terminal writer. These clocks
//! are passed explicitly so queueing, failure and early-continue behavior can be
//! verified without touching a terminal or sleeping.

use crate::perf::Histo;
use std::time::{Duration, Instant};

/// Opaque correlation token for one pane-opening gesture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct PaneRequestId(u64);

static NEXT_PANE_REQUEST_ID: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);
static PANE_REQUEST_NONCE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();

fn pane_request_nonce() -> u64 {
    *PANE_REQUEST_NONCE.get_or_init(|| {
        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0);
        time ^ (u64::from(std::process::id()) << 32)
    })
}

impl PaneRequestId {
    /// Allocate an opaque ID with a per-process nonce and sequence number.
    pub(crate) fn next() -> Self {
        let sequence = NEXT_PANE_REQUEST_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self(pane_request_nonce().wrapping_add(sequence))
    }

    pub(crate) const fn value(self) -> u64 {
        self.0
    }

    pub(crate) const fn from_value(value: u64) -> Self {
        Self(value)
    }
}

/// Emit a redacted pane-request event. Its schema intentionally contains only
/// the opaque ID, phase, and elapsed time.
pub(crate) fn pane_request_phase(
    request_id: PaneRequestId,
    phase: &'static str,
    elapsed_us: Option<u64>,
) {
    if !crate::perf::enabled() {
        return;
    }
    if let Some(elapsed_us) = elapsed_us {
        tracing::info!(
            target: "thegn::perf",
            request_id = request_id.value(),
            phase,
            elapsed_us,
            "pane request phase"
        );
    } else {
        tracing::info!(
            target: "thegn::perf",
            request_id = request_id.value(),
            phase,
            "pane request phase"
        );
    }
}

static EARLY_STARTUP_PHASES: std::sync::OnceLock<std::sync::Mutex<Vec<(&'static str, u64)>>> =
    std::sync::OnceLock::new();

/// Record a launch phase when performance accounting is enabled.
///
/// Startup timings are emitted independently of the loop's periodic rollup so
/// a cold-launch trace can identify which phase delayed the first frame.
pub(crate) fn startup_phase(name: &'static str, started: Instant) {
    if crate::perf::enabled() {
        tracing::info!(
            target: "thegn::perf::startup",
            phase = name,
            elapsed_us = started.elapsed().as_micros() as u64,
            "startup phase"
        );
    }
}

/// Record an elapsed startup phase whose completion instant is captured by a
/// different worker (for example, the terminal writer thread).
pub(crate) fn startup_phase_at(name: &'static str, started: Instant, ended: Instant) {
    if crate::perf::enabled() {
        tracing::info!(
            target: "thegn::perf::startup",
            phase = name,
            elapsed_us = ended.saturating_duration_since(started).as_micros() as u64,
            "startup phase"
        );
    }
}

/// Record a phase that ran before the tracing subscriber and perf switch were
/// installed. The captured elapsed time is emitted once startup enables perf.
pub(crate) fn early_startup_phase(name: &'static str, elapsed: Duration) {
    let elapsed_us = elapsed.as_micros() as u64;
    if crate::perf::enabled() {
        tracing::info!(
            target: "thegn::perf::startup",
            phase = name,
            elapsed_us,
            "startup phase"
        );
        return;
    }
    let perf_requested = std::env::var("THEGN_PERF")
        .ok()
        .is_some_and(|value| value.trim() == "1" || value.trim().eq_ignore_ascii_case("true"))
        || std::env::var("THEGN_LOG")
            .ok()
            .is_some_and(|value| value.contains("thegn::perf"));
    if !perf_requested {
        return;
    }
    let phases = EARLY_STARTUP_PHASES.get_or_init(|| std::sync::Mutex::new(Vec::new()));
    phases
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((name, elapsed_us));
}

/// Publish pre-subscriber startup phase measurements after perf initialization.
pub(crate) fn flush_early_startup_phases() {
    if !crate::perf::enabled() {
        return;
    }
    let Some(phases) = EARLY_STARTUP_PHASES.get() else {
        return;
    };
    let phases = std::mem::take(
        &mut *phases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    for (phase, elapsed_us) in phases {
        tracing::info!(
            target: "thegn::perf::startup",
            phase,
            elapsed_us,
            "startup phase"
        );
    }
}

/// One pane-launch phase, emitted to the perf log only while profiling is on.
pub(crate) struct LaunchPhase {
    name: &'static str,
    started: Option<Instant>,
    request_id: Option<PaneRequestId>,
}

impl LaunchPhase {
    pub(crate) fn start(name: &'static str) -> Self {
        Self {
            name,
            started: crate::perf::enabled().then(Instant::now),
            request_id: None,
        }
    }

    pub(crate) fn start_for(request_id: PaneRequestId, name: &'static str) -> Self {
        Self {
            name,
            started: crate::perf::enabled().then(Instant::now),
            request_id: Some(request_id),
        }
    }

    pub(crate) fn finish(mut self) {
        self.record();
    }

    fn record(&mut self) {
        if let Some(started) = self.started.take() {
            let duration_us = started.elapsed().as_micros() as u64;
            if let Some(request_id) = self.request_id {
                tracing::info!(
                    target: "thegn::perf",
                    request_id = request_id.value(),
                    phase = self.name,
                    duration_us,
                    "pane launch phase"
                );
            } else {
                tracing::info!(
                    target: "thegn::perf",
                    phase = self.name,
                    duration_us,
                    "pane launch phase"
                );
            }
        }
    }
}

impl Drop for LaunchPhase {
    fn drop(&mut self) {
        self.record();
    }
}

#[derive(Default)]
pub(crate) struct ActiveClock(Option<Instant>);

impl ActiveClock {
    /// Charge active work since the previous boundary, including dispatch at
    /// the end of a previous loop iteration. Calling twice cannot double count.
    pub(crate) fn checkpoint(&mut self, now: Instant) -> Duration {
        self.0
            .replace(now)
            .map_or(Duration::ZERO, |then| now.saturating_duration_since(then))
    }

    /// Restart after the *blocking* poll, excluding only that wait.
    pub(crate) fn resume(&mut self, now: Instant) {
        self.0 = Some(now);
    }

    pub(crate) fn pause(&mut self) {
        self.0 = None;
    }
}

/// Retain the earliest host observation in a coalesced input cohort. This is
/// not a hardware timestamp or a promise that the next frame shows its effect.
pub(crate) fn observe_input(pending: &mut Option<Instant>, now: Instant) {
    pending.get_or_insert(now);
}

pub(crate) const NO_EFFECT_AFTER: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum InputClose {
    None,
    Latency(Instant),
    NoEffect,
}

/// Decide how a pending input cohort contributes when the next frame closes it.
/// An idle wait plus a sufficiently old stamp indicates that nothing visibly
/// changed; busy loops and quick responses remain latency samples.
pub(crate) fn classify_input(
    stamp: Option<Instant>,
    went_idle: bool,
    closed_at: Instant,
) -> InputClose {
    match stamp {
        None => InputClose::None,
        Some(stamp)
            if went_idle && closed_at.saturating_duration_since(stamp) >= NO_EFFECT_AFTER =>
        {
            InputClose::NoEffect
        }
        Some(stamp) => InputClose::Latency(stamp),
    }
}

#[derive(Clone, Copy)]
pub(crate) struct FrameStamp {
    pub queued_at: Instant,
    pub input_at: Option<Instant>,
}

impl FrameStamp {
    pub(crate) fn capture(input_at: Option<Instant>) -> Option<Self> {
        crate::perf::enabled().then(|| Self {
            queued_at: Instant::now(),
            input_at,
        })
    }
}

/// Fixed-size aggregates, recorded only after a frame's sink write returns.
/// OOB output does not enter this ledger. No completion queue or timer is used.
#[derive(Clone, Debug, Default)]
pub(crate) struct WriterMetrics {
    pub queue_us: Histo,
    pub write_us: Histo,
    pub completion_us: Histo,
    pub input_completion_us: Histo,
    pub failed_frames: u64,
    /// Successful collection includes samples retained across this many missed rollups.
    pub deferred_rollups: u64,
}

impl WriterMetrics {
    pub(crate) fn record(
        &mut self,
        stamp: FrameStamp,
        started: Instant,
        finished: Instant,
        success: bool,
    ) {
        if !success {
            self.failed_frames += 1;
            return;
        }
        self.queue_us.record_us(
            started
                .saturating_duration_since(stamp.queued_at)
                .as_micros() as u64,
        );
        self.write_us
            .record_us(finished.saturating_duration_since(started).as_micros() as u64);
        self.completion_us.record_us(
            finished
                .saturating_duration_since(stamp.queued_at)
                .as_micros() as u64,
        );
        if let Some(input) = stamp.input_at {
            self.input_completion_us
                .record_us(finished.saturating_duration_since(input).as_micros() as u64);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pane_request_trace_captures_interleaved_phases_and_redacts_launch_data() {
        use std::io::{self, Write};
        use std::sync::{Arc, Mutex};

        #[derive(Clone)]
        struct Capture(Arc<Mutex<Vec<u8>>>);

        impl Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
            type Writer = Self;

            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let previous_enabled = crate::perf::enabled();
        crate::perf::set_enabled(true);
        let capture = Capture(Arc::new(Mutex::new(Vec::new())));
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .without_time()
            .with_ansi(false)
            .with_writer(capture.clone())
            .finish();
        let first = PaneRequestId::next();
        let second = PaneRequestId::next();
        tracing::subscriber::with_default(subscriber, || {
            pane_request_phase(first, "spec_worker_complete", Some(17));
            LaunchPhase::start_for(second, "pane.host_spawn_and_session_schedule").finish();
            pane_request_phase(second, "bridge_open_start", None);
        });
        crate::perf::set_enabled(previous_enabled);

        let log = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert_ne!(first, second);
        assert!(log.contains(&format!("request_id={}", first.value())), "{log}");
        assert!(log.contains(&format!("request_id={}", second.value())), "{log}");
        assert!(log.contains("spec_worker_complete"), "{log}");
        assert!(log.contains("pane.host_spawn_and_session_schedule"), "{log}");
        assert!(log.contains("bridge_open_start"), "{log}");
        assert!(log.contains("elapsed_us=17"), "{log}");
        assert!(log.contains("duration_us="), "{log}");
        assert!(log.contains("pane request phase"), "{log}");
        assert!(log.contains("pane launch phase"), "{log}");
        for forbidden in [
            "argv=",
            "env=",
            "credential_id=",
            "--request-secret-argv",
            "SECRET_ENV_VALUE",
            "credential-sentinel",
        ] {
            assert!(!log.contains(forbidden), "trace leaked {forbidden}: {log}");
        }
    }

    #[test]
    fn dispatch_and_early_continue_are_active_but_poll_wait_is_not() {
        let t = Instant::now();
        let mut clock = ActiveClock::default();
        assert_eq!(clock.checkpoint(t), Duration::ZERO);
        assert_eq!(
            clock.checkpoint(t + Duration::from_millis(3)),
            Duration::from_millis(3)
        );
        clock.resume(t + Duration::from_millis(100)); // blocked 97ms
        assert_eq!(
            clock.checkpoint(t + Duration::from_millis(125)),
            Duration::from_millis(25)
        );
        // An early continue/queued event resets nothing: its work survives.
        assert_eq!(
            clock.checkpoint(t + Duration::from_millis(140)),
            Duration::from_millis(15)
        );
        assert_eq!(
            clock.checkpoint(t + Duration::from_millis(140)),
            Duration::ZERO
        );
        clock.pause();
        assert_eq!(clock.checkpoint(t + Duration::from_secs(2)), Duration::ZERO);
    }

    #[test]
    fn preemption_and_later_dispatch_preserve_the_earliest_stamp() {
        let t = Instant::now();
        let mut pending = None;
        observe_input(&mut pending, t);
        observe_input(&mut pending, t + Duration::from_millis(200));
        assert_eq!(pending.take(), Some(t));
        observe_input(&mut pending, t + Duration::from_secs(1));
        assert_eq!(pending, Some(t + Duration::from_secs(1)));
    }

    #[test]
    fn rollup_boundary_charges_publication_and_queued_dispatch_to_next_interval() {
        let t = Instant::now();
        let mut clock = ActiveClock::default();
        clock.resume(t);
        // Both the rollup interval and active accounting reset at this instant.
        assert_eq!(
            clock.checkpoint(t + Duration::from_millis(10)),
            Duration::from_millis(10)
        );
        // Publishing the snapshot takes 4ms, then a queued event takes 8ms.
        // Neither operation performs a blocking poll, so no resume is allowed.
        assert_eq!(
            clock.checkpoint(t + Duration::from_millis(22)),
            Duration::from_millis(12)
        );
        // Timeout selection and queue inspection add 2ms before the real poll.
        assert_eq!(
            clock.checkpoint(t + Duration::from_millis(24)),
            Duration::from_millis(2)
        );
        clock.resume(t + Duration::from_millis(100));
        assert_eq!(
            clock.checkpoint(t + Duration::from_millis(105)),
            Duration::from_millis(5)
        );
    }

    #[test]
    fn writer_separates_queue_write_and_input_completion_and_excludes_failure() {
        let t = Instant::now();
        let stamp = FrameStamp {
            queued_at: t + Duration::from_millis(10),
            input_at: Some(t),
        };
        let mut metrics = WriterMetrics::default();
        metrics.record(
            stamp,
            t + Duration::from_millis(30),
            t + Duration::from_millis(70),
            true,
        );
        assert_eq!(metrics.queue_us.percentile_us(0.99), 16_384);
        assert_eq!(metrics.write_us.percentile_us(0.99), 32_768);
        assert_eq!(metrics.completion_us.percentile_us(0.99), 32_768);
        assert_eq!(metrics.input_completion_us.percentile_us(0.99), 65_536);
        metrics.record(stamp, t, t + Duration::from_secs(9), false);
        assert_eq!(metrics.failed_frames, 1);
        assert_eq!(metrics.completion_us.count(), 1);
        assert_eq!(metrics.input_completion_us.count(), 1);
        let drained = std::mem::take(&mut metrics);
        assert_eq!(drained.completion_us.count(), 1);
        assert_eq!(metrics.completion_us.count(), 0);
    }

    #[test]
    fn synchronous_frame_has_zero_queue_time_and_no_fabricated_input() {
        let t = Instant::now();
        let mut metrics = WriterMetrics::default();
        metrics.record(
            FrameStamp {
                queued_at: t,
                input_at: None,
            },
            t,
            t + Duration::from_millis(2),
            true,
        );
        assert_eq!(metrics.queue_us.count(), 1);
        assert_eq!(metrics.queue_us.percentile_us(0.99), 0);
        assert_eq!(metrics.input_completion_us.count(), 0);
    }

    #[test]
    fn input_close_classification_uses_idle_state_and_elapsed_boundary() {
        let t = Instant::now();
        assert_eq!(classify_input(None, true, t), InputClose::None);
        assert_eq!(
            classify_input(Some(t), false, t + Duration::from_secs(1)),
            InputClose::Latency(t)
        );
        assert_eq!(
            classify_input(Some(t), true, t + Duration::from_secs(1)),
            InputClose::NoEffect
        );
        assert_eq!(
            classify_input(Some(t), true, t + Duration::from_millis(5)),
            InputClose::Latency(t)
        );
        assert_eq!(
            classify_input(Some(t), true, t + NO_EFFECT_AFTER - Duration::from_nanos(1)),
            InputClose::Latency(t)
        );
        assert_eq!(
            classify_input(Some(t), true, t + NO_EFFECT_AFTER),
            InputClose::NoEffect
        );
    }
}
