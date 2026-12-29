//! What happens to a local daemon's panes when that daemon dies under them.
//!
//! Every open pane notices the loss on its own relay task, so the restart has
//! to be shared: whoever first proves that nothing listens on the socket any
//! more declares the outage and starts one replacement, and every pane of that
//! daemon, like every other `ensure_daemon` caller, joins it. The panes also
//! share one [`DaemonOutage`], which is what the event loop turns into the
//! single status line.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Result;
use futures::FutureExt as _;
use futures::future::{BoxFuture, Shared};
use thegn_core::config::DaemonConfig;
use thegn_svc::control::client::ControlClient;

use crate::pane_recovery::DaemonOutage;

/// How a replacement daemon is found or started.
pub(crate) type EnsureFn =
    Arc<dyn Fn(DaemonConfig) -> BoxFuture<'static, Result<ControlClient>> + Send + Sync>;

/// The one restart of an outage. It fails with rendered text because every
/// waiting pane gets a copy.
type Restart = Shared<BoxFuture<'static, std::result::Result<ControlClient, String>>>;

/// The daemon a pane is pinned to, and what the pane knows about losing it.
pub(crate) struct PinnedDaemon {
    pub client: Option<ControlClient>,
    /// Outages already declared on the endpoint when `client` was pinned. A
    /// higher count now means this pane's daemon has died since.
    pub generation: u64,
    /// The outage that took this pane's session, until the relay reports it.
    pub outage: Option<Arc<DaemonOutage>>,
    /// Why the replacement daemon could not be started. The pane's reopen
    /// reports this instead of making its own attempt.
    pub restart_failure: Option<String>,
    pub ensure: EnsureFn,
}

impl Default for PinnedDaemon {
    fn default() -> Self {
        Self {
            client: None,
            generation: 0,
            outage: None,
            restart_failure: None,
            ensure: start_daemon_fn(),
        }
    }
}

/// The production [`EnsureFn`]. Not `ensure_daemon`, which would wait for the
/// very restart that is calling it.
pub(super) fn start_daemon_fn() -> EnsureFn {
    Arc::new(|cfg| Box::pin(async move { super::client::find_or_start_daemon(&cfg).await }))
}

/// Endpoints this process has had a working daemon on. Losing one of these is
/// an outage; an endpoint that was never up is an ordinary first start.
static KNOWN_UP: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

fn known_up() -> MutexGuard<'static, BTreeSet<String>> {
    KNOWN_UP.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Return the daemon for `endpoint`, joining the restart in progress or, when a
/// daemon that was up is gone, declaring its outage. `find` only looks for a
/// live daemon; `start` starts one too.
pub(super) async fn ensure_shared<'a>(
    endpoint: &str,
    cfg: &DaemonConfig,
    start: &EnsureFn,
    find: impl FnOnce() -> BoxFuture<'a, Option<ControlClient>>,
) -> Result<ControlClient> {
    let seen = generation(endpoint);
    if let Some(outage) = latest(endpoint).filter(|outage| outage.restart.peek().is_none()) {
        return outage.restart.await.map_err(anyhow::Error::msg);
    }
    let was_up = known_up().contains(endpoint);
    if was_up && find().await.is_none() {
        let outage = declare(endpoint, seen, cfg, start);
        return outage.restart.await.map_err(anyhow::Error::msg);
    }
    let client = start(cfg.clone()).await?;
    known_up().insert(super::client::addr_key(client.addr()));
    Ok(client)
}

/// The latest outage declared on one endpoint.
#[derive(Clone)]
pub(crate) struct Outage {
    pub generation: u64,
    pub notice: Arc<DaemonOutage>,
    pub restart: Restart,
}

/// Latest outage per local endpoint. One small entry per daemon socket this
/// process has seen die.
static OUTAGES: Mutex<BTreeMap<String, Outage>> = Mutex::new(BTreeMap::new());

fn latest(endpoint: &str) -> Option<Outage> {
    OUTAGES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(endpoint)
        .cloned()
}

/// How many outages have been declared on `endpoint` so far.
pub(crate) fn generation(endpoint: &str) -> u64 {
    latest(endpoint).map_or(0, |outage| outage.generation)
}

/// The outage declared on `endpoint` after a pane pinned at `seen`, if any.
pub(crate) fn since(endpoint: &str, seen: u64) -> Option<Outage> {
    latest(endpoint).filter(|outage| outage.generation > seen)
}

/// Join the outage a pane pinned at `seen` is in, declaring it (and starting
/// the one replacement daemon) when this pane is the first to notice.
///
/// The restart runs on its own task: closing the pane that declared the outage
/// must not cancel the daemon start the other panes are waiting for.
pub(crate) fn declare(endpoint: &str, seen: u64, cfg: &DaemonConfig, ensure: &EnsureFn) -> Outage {
    let mut outages = OUTAGES.lock().unwrap_or_else(PoisonError::into_inner);
    let latest = outages.get(endpoint);
    if let Some(outage) = latest
        && (outage.generation > seen || outage.restart.peek().is_none())
    {
        return outage.clone();
    }
    let generation = latest.map_or(0, |outage| outage.generation) + 1;
    let reason = take_recent_exit();
    tracing::warn!(
        target: "thegn::daemon",
        endpoint,
        reason = reason.as_deref().unwrap_or("unknown"),
        "pane daemon is gone; starting a replacement"
    );
    let start = ensure(cfg.clone());
    let restart = async move { start.await.map_err(|error| format!("{error:#}")) }
        .boxed()
        .shared();
    tokio::spawn(restart.clone());
    let outage = Outage {
        generation,
        notice: Arc::new(DaemonOutage::new(reason)),
        restart,
    };
    outages.insert(endpoint.to_owned(), outage.clone());
    outage
}

/// How long a recorded exit still explains an outage. Panes notice a dead
/// daemon within a few seconds, so an older failure (such as a daemon that
/// lost a start race) belongs to something else.
// mechanism: pairs a child's exit with the pane relays noticing it.
const EXIT_REASON_FRESH: Duration = Duration::from_secs(30);

/// The last failed exit of a daemon this process started.
static LAST_EXIT: Mutex<Option<(Instant, String)>> = Mutex::new(None);

/// Record how a daemon child of this process ended. A clean exit is not
/// recorded: it explains nothing, and the loser of a start race exits 0.
pub(super) fn note_exit(status: std::process::ExitStatus) {
    if !status.success() {
        *LAST_EXIT.lock().unwrap_or_else(PoisonError::into_inner) =
            Some((Instant::now(), status.to_string()));
    }
}

fn take_recent_exit() -> Option<String> {
    LAST_EXIT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
        .filter(|(at, _)| at.elapsed() < EXIT_REASON_FRESH)
        .map(|(_, reason)| reason)
}

#[cfg(test)]
#[path = "outage_tests.rs"]
mod tests;
