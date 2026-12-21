//! The `metrics` view topic's producer: one scrape pass of the service's
//! `[metrics]` targets per build.
//!
//! This is the service half of what used to be the UI process's metrics
//! supervisor thread (`metrics.rs`). The scrape logic is unchanged; what moved is
//! who owns the clock and where the result goes:
//!
//! - **The timer** is the topic's [`next_refresh`] — one armed sleep per build,
//!   only while the topic has a subscriber ([`super::views::TopicBuilder`]). No
//!   thread sleeps between scrapes any more, and with no subscriber nothing runs.
//! - **Stale detection** needs memory across passes (a target that failed after
//!   having succeeded keeps its last good samples and reads `Stale`; one that
//!   never succeeded reads `Error` with no samples). That memory lives in
//!   [`MEMORY`], keyed by target name and display string, and is dropped with
//!   the process; [`fold`] is the pure transition.
//! - **Where it runs**: on the service host, because the scraped endpoints and
//!   command collectors are workspace services, reachable from there. With a
//!   daemon that is the daemon; with `[daemon] enabled = false` it is the UI
//!   process's own in-process service — never both, because the UI no longer
//!   starts a scraper.
//!
//! Command collectors are code-execution doors, global config only (see
//! `MetricsTarget::command`); the service reads the *service's* config, so a
//! repo overlay still cannot add one.

use std::collections::HashMap;
use std::io::Read;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use thegn_core::config::{MetricsConfig, MetricsTarget};
use thegn_core::metrics::{filter_samples, parse_metrics};
use thegn_core::view::{MetricHealthView, MetricSampleView, MetricTargetView, MetricsView};

use super::service::DaemonService;
use super::views::Built;

/// What a target looked like after its last successful scrape.
#[derive(Debug, Default, Clone)]
pub(crate) struct TargetMemory {
    samples: Vec<MetricSampleView>,
    ever_ok: bool,
}

/// Per-target memory across passes. Process-wide: a service restart is a
/// process restart, and two services in one process (tests) scrape disjoint
/// target names.
static MEMORY: LazyLock<Mutex<HashMap<String, TargetMemory>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// How long until the topic rebuilds on its own: the scrape interval (floored
/// at one second), or `None` when no target is configured (no timer at all).
pub(crate) fn next_refresh(cfg: &MetricsConfig) -> Option<Duration> {
    (!cfg.targets.is_empty()).then(|| Duration::from_secs_f64(cfg.interval_secs.max(1.0)))
}

/// Fold one scrape result into a target's memory and its view. Pure.
///
/// `Ok` replaces the samples and reads `Up`. `Err` after an earlier success
/// keeps the last samples and reads `Stale`; `Err` with no success so far clears
/// them and reads `Error`.
pub(crate) fn fold(
    memory: &mut TargetMemory,
    result: Result<Vec<MetricSampleView>, String>,
    name: &str,
    url: &str,
) -> MetricTargetView {
    let (health, error) = match result {
        Ok(samples) => {
            memory.samples = samples;
            memory.ever_ok = true;
            (MetricHealthView::Up, None)
        }
        Err(error) if memory.ever_ok => (MetricHealthView::Stale, Some(error)),
        Err(error) => {
            memory.samples.clear();
            (MetricHealthView::Error, Some(error))
        }
    };
    MetricTargetView {
        name: name.to_owned(),
        url: url.to_owned(),
        samples: memory.samples.clone(),
        health,
        error,
    }
}

/// One scrape of `target`: the collector's Prometheus text, parsed and filtered
/// to the target's allowlist.
fn scrape_one(
    client: &Result<reqwest::blocking::Client, reqwest::Error>,
    target: &MetricsTarget,
    timeout: Duration,
    max_bytes: usize,
) -> Result<Vec<MetricSampleView>, String> {
    let body = match target.command_argv() {
        // A command collector: run the argv (no shell) with the same timeout and
        // body cap as a scrape.
        Some(argv) => collect_command(argv, timeout, max_bytes),
        None => match client {
            Ok(client) => scrape_target(client, &target.url, max_bytes),
            Err(error) => Err(format!("http client: {error}")),
        },
    }?;
    let samples = parse_metrics(&body);
    Ok(filter_samples(&samples, &target.metrics, &target.labels)
        .into_iter()
        .map(|sample| MetricSampleView {
            name: sample.name,
            value: sample.value,
            labels: sample.labels,
        })
        .collect())
}

/// One blocking pass over every target. Runs on the blocking pool.
fn pass(cfg: &MetricsConfig) -> MetricsView {
    let _timing = crate::perf::measure(crate::perf::Subsys::Metrics);
    let timeout = Duration::from_millis(cfg.timeout_ms.clamp(100, 30_000));
    let max_bytes = cfg.max_body_bytes.max(1);
    let client = thegn_svc::blocking_reqwest_client_builder()
        .timeout(timeout)
        .build();
    let targets = cfg
        .targets
        .iter()
        .map(|target| {
            let url = target_display(target);
            let result = scrape_one(&client, target, timeout, max_bytes);
            let key = format!("{}\0{url}", target.name);
            let mut memory = MEMORY.lock().unwrap_or_else(|p| p.into_inner());
            fold(memory.entry(key).or_default(), result, &target.name, &url)
        })
        .collect();
    MetricsView {
        targets,
        truncated: false,
    }
}

/// Build the `metrics` topic: one pass over the service's configured targets.
pub(crate) async fn build(svc: &Arc<DaemonService>) -> Built {
    let cfg = super::view_config::current(svc).metrics.clone();
    if cfg.targets.is_empty() {
        return super::views::fitted(MetricsView::default());
    }
    match tokio::task::spawn_blocking(move || pass(&cfg)).await {
        Ok(view) => super::views::fitted(view),
        Err(error) => {
            tracing::warn!(target: "thegn::metrics", %error, "metrics pass failed");
            Built::Failed
        }
    }
}

/// Scrape a single target, enforcing the max response size while reading.
fn scrape_target(
    client: &reqwest::blocking::Client,
    url: &str,
    max_bytes: usize,
) -> Result<String, String> {
    let response = client
        .get(url)
        .header("Accept", "text/plain; version=0.0.4")
        .send()
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?;

    read_limited_body(response, max_bytes)
}

/// Read a successful response body while enforcing its configured byte cap.
fn read_limited_body(reader: impl Read, max_bytes: usize) -> Result<String, String> {
    let mut limited = reader.take((max_bytes as u64).saturating_add(1));
    let mut bytes = Vec::new();
    limited.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    if bytes.len() > max_bytes {
        return Err(format!(
            "response too large: {} > {}",
            bytes.len(),
            max_bytes
        ));
    }
    String::from_utf8(bytes).map_err(|e| e.to_string())
}

/// The sidebar/JSON display string for a target: its URL for a scrape, the
/// argv for a command collector, so a `kind = "command"` row reads honestly.
fn target_display(t: &thegn_core::config::MetricsTarget) -> String {
    match t.command_argv() {
        Some(argv) => format!("$ {}", argv.join(" ")),
        None => t.url.clone(),
    }
}

/// Run a command collector: spawn `argv` (never a shell) through the shared
/// bounded runner (`thegn_metrics::run_command_bounded`): one total deadline
/// across spawn, read, exit and reap, a stdout cap, its own process group
/// SIGKILLed as a unit on any non-clean exit, and no reader thread. EOF on
/// stdout is not treated as exit: success needs a zero exit inside the same
/// deadline, so a collector that closes stdout and sleeps times out instead of
/// wedging the supervisor.
fn collect_command(argv: &[String], timeout: Duration, max_bytes: usize) -> Result<String, String> {
    use std::ffi::OsStr;
    let (prog, args) = argv.split_first().ok_or_else(|| "empty argv".to_string())?;
    let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    let buf = thegn_metrics::run_command_bounded(OsStr::new(prog), &args, timeout, max_bytes)
        .map_err(|e| format!("{prog}: {e}"))?;
    String::from_utf8(buf).map_err(|e| e.to_string())
}

#[cfg(test)]
#[path = "view_metrics_tests.rs"]
mod tests;
