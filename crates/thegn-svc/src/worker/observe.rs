//! Structured worker log lines (THE-2881): one line per ledger state change
//! and one per provider call. Every field is a fixed identifier, a number or a
//! stable code; no line ever carries a prompt, a message, provider output, an
//! approval summary, a transcript body or a provider error's free text. The
//! redaction test in `tests.rs` pins that.

use std::future::Future;
use std::time::Instant;

use thegn_core::worker::WorkerState;

use super::ProviderError;

/// The `tracing` target every worker line uses.
pub const TARGET: &str = "thegn::worker";

/// Worker id placeholder for calls that are not about one worker (inventory).
pub const NO_WORKER: &str = "-";

/// One finished provider call, as logged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallRecord<'a> {
    pub provider: &'a str,
    pub worker: &'a str,
    pub verb: &'static str,
    pub latency_ms: u64,
    /// The HTTP status the outcome implies, when it implies one (`429` for a
    /// rate limit, `404` for a missing worker). Providers do not hand thegn
    /// their raw response, so a success or an opaque failure has none.
    pub http_status: Option<u16>,
    /// Failed attempts before this one (the driver's backoff count).
    pub retries: u32,
    /// `ok`, or the error's stable code.
    pub outcome: &'static str,
}

impl ProviderError {
    /// The HTTP status this error class stands for, if it stands for one.
    pub fn http_status(&self) -> Option<u16> {
        match self {
            Self::RateLimited { .. } => Some(429),
            Self::NotFound => Some(404),
            _ => None,
        }
    }
}

impl<'a> CallRecord<'a> {
    pub fn new<T>(
        provider: &'a str,
        worker: &'a str,
        verb: &'static str,
        latency_ms: u64,
        retries: u32,
        result: &Result<T, ProviderError>,
    ) -> Self {
        let (http_status, outcome) = match result {
            // The service boundary may not expose a response on success. Keep
            // status when the provider adapter supplied one in the result.
            Ok(_) => (None, "ok"),
            Err(error) => (error.http_status(), error.stable_code()),
        };
        Self {
            provider,
            worker,
            verb,
            latency_ms,
            http_status,
            retries,
            outcome,
        }
    }

    fn http_status_field(&self) -> String {
        self.http_status
            .map_or_else(|| "-".to_string(), |status| status.to_string())
    }

    /// Emit the line: `debug` for a success (drivers poll every few seconds),
    /// `info` for a failure.
    pub fn emit(&self) {
        let http_status = self.http_status_field();
        if self.outcome == "ok" {
            tracing::debug!(
                target: TARGET,
                provider = self.provider,
                worker = self.worker,
                verb = self.verb,
                latency_ms = self.latency_ms,
                http_status = %http_status,
                retries = self.retries,
                outcome = self.outcome,
                "worker provider call"
            );
        } else {
            tracing::info!(
                target: TARGET,
                provider = self.provider,
                worker = self.worker,
                verb = self.verb,
                latency_ms = self.latency_ms,
                http_status = %http_status,
                retries = self.retries,
                outcome = self.outcome,
                "worker provider call"
            );
        }
    }
}

/// Time one provider call and log it.
pub async fn timed<T>(
    provider: &str,
    worker: &str,
    verb: &'static str,
    retries: u32,
    call: impl Future<Output = Result<T, ProviderError>>,
) -> Result<T, ProviderError> {
    let started = Instant::now();
    let result = call.await;
    let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    CallRecord::new(provider, worker, verb, latency_ms, retries, &result).emit();
    result
}

/// Emit a stable timeout record when an outer deadline cancels a call future.
pub fn timed_out(provider: &str, worker: &str, verb: &'static str, retries: u32, latency_ms: u64) {
    tracing::info!(
        target: TARGET,
        provider,
        worker,
        verb,
        latency_ms,
        http_status = "-",
        retries,
        outcome = "timeout",
        "worker provider call"
    );
}

/// Log one ledger state change. `from` is `None` for a newly recorded intent.
pub fn state_change(provider: &str, worker: &str, from: Option<WorkerState>, to: WorkerState) {
    tracing::info!(
        target: TARGET,
        provider,
        worker,
        from = from.map_or("-", WorkerState::as_str),
        to = to.as_str(),
        "worker state change"
    );
}
