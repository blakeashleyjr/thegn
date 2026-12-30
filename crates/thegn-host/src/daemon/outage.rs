//! What happens to a local daemon's panes when that daemon dies under them.
//!
//! One `Supervisor` per process decides which local daemon is in use. Every
//! `ensure_daemon` caller (the panes, the control handle) joins the decision in
//! progress, so there is at most one launch at a time whatever socket path the
//! caller starts from, and a launch that fails to replace a dead daemon is not
//! repeated until some daemon has been verified again.
//!
//! An outage is declared only on proof: the endpoint of a daemon this process
//! used has no listener. A lookup that timed out or was incomplete proves
//! nothing. All panes of one outage share one `DaemonOutage`, which the event
//! loop turns into the single status line.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use anyhow::{Result, anyhow, bail};
use futures::future::BoxFuture;
use thegn_core::config::DaemonConfig;
use thegn_svc::control::SessionInfo;
use thegn_svc::control::client::{ControlAddr, ControlClient};
use tokio::sync::watch;

use super::client::{StopProbe, addr_key, probe_stop_target, proves_no_listener};
use super::lifecycle_record::{Event, Reason, Record};
use crate::pane_recovery::DaemonOutage;

/// What a completed search for a daemon of this state directory found. A search
/// that could not settle the question is an error instead.
pub(crate) enum Lookup {
    Live(ControlClient),
    /// No candidate holds a daemon, so one may be started.
    Absent,
}

/// One daemon process, as its registry row names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Identity {
    pub daemon_id: String,
    pub pid: i64,
    pub started_at_ms: i64,
}

type Hook<I, O> = Box<dyn Fn(I) -> BoxFuture<'static, O> + Send + Sync>;

/// How the supervisor reaches the outside world; tests script it.
pub(crate) struct Hooks {
    /// Look for a live daemon. Never starts one.
    pub lookup: Hook<DaemonConfig, Result<Lookup>>,
    /// Start a daemon and wait until it answers.
    pub launch: Hook<DaemonConfig, Result<ControlClient>>,
    /// Which process answers at a verified endpoint.
    pub identify: Hook<ControlClient, Option<Identity>>,
}

/// The daemon a pane is pinned to, and what the pane knows about losing it.
pub(crate) struct PinnedDaemon {
    pub client: Option<ControlClient>,
    /// Outages already declared when `client` was pinned. A later one on the
    /// same endpoint means this pane's daemon has died since.
    pub generation: u64,
    /// The outage that took this pane's session, until the relay reports it.
    pub outage: Option<Arc<DaemonOutage>>,
    /// Why the replacement daemon could not be started. The pane's reopen
    /// reports this instead of asking again.
    pub restart_failure: Option<String>,
    /// The relay's cached session pid, withdrawn as soon as the daemon is gone.
    pub pid_cell: Option<Arc<AtomicU32>>,
    pub supervisor: Arc<Supervisor>,
}

impl Default for PinnedDaemon {
    fn default() -> Self {
        Self {
            client: None,
            generation: 0,
            outage: None,
            restart_failure: None,
            pid_cell: None,
            supervisor: shared(),
        }
    }
}

/// The supervisor of this process's own local daemon.
pub(super) fn shared() -> Arc<Supervisor> {
    static SHARED: LazyLock<Arc<Supervisor>> =
        LazyLock::new(|| Supervisor::new(super::client::daemon_hooks()));
    Arc::clone(&SHARED)
}

/// One proven death of a daemon this process used.
#[derive(Clone)]
pub(crate) struct Outage {
    pub generation: u64,
    pub notice: Arc<DaemonOutage>,
    /// The process that died, when it was known.
    identity: Option<Identity>,
}

/// A session some pane currently shows.
pub(crate) struct HeldSession {
    pub endpoint: String,
    pub generation: u64,
    pub session: String,
    pub pid_cell: Option<Arc<AtomicU32>>,
}

#[derive(Clone)]
struct Verified {
    client: ControlClient,
    identity: Option<Identity>,
}

type Decision = std::result::Result<ControlClient, String>;

#[derive(Default)]
struct State {
    /// The daemon in use. `None` before the first one and while the last one is
    /// dead and not replaced.
    up: Option<Verified>,
    /// Outages declared so far, over all endpoints.
    generation: u64,
    /// Latest outage per endpoint: one small entry per socket seen dying.
    outages: BTreeMap<String, Outage>,
    /// The failed launch of a replacement, kept until a daemon is verified.
    launch_failure: Option<String>,
    /// The decision in progress, or the last finished one.
    decision: Option<watch::Receiver<Option<Decision>>>,
    /// By pane client id.
    sessions: BTreeMap<String, HeldSession>,
}

pub(crate) struct Supervisor {
    hooks: Hooks,
    state: Mutex<State>,
}

/// What the previously used endpoint says about itself.
enum Prior {
    Gone,
    Answers,
    Unclear,
}

async fn probe_prior(client: &ControlClient) -> Prior {
    if let Err(error) = client.health().await {
        return if proves_no_listener(&error) {
            Prior::Gone
        } else {
            Prior::Unclear
        };
    }
    match probe_stop_target(client, &super::scope_aliases()).await {
        StopProbe::Ours => Prior::Answers,
        _ => Prior::Unclear,
    }
}

impl Supervisor {
    pub(crate) fn new(hooks: Hooks) -> Arc<Self> {
        Arc::new(Self {
            hooks,
            state: Mutex::default(),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Return the daemon in use, starting one if there is none.
    pub(crate) async fn ensure(self: &Arc<Self>, cfg: &DaemonConfig) -> Result<ControlClient> {
        let mut decision = self.join_decision(cfg);
        let decided = match decision.wait_for(|decided| decided.is_some()).await {
            Ok(decided) => decided.clone(),
            // The runtime that was deciding is gone.
            Err(_) => None,
        };
        match decided {
            Some(Ok(client)) => Ok(client),
            Some(Err(reason)) => Err(anyhow!(reason)),
            None => Err(anyhow!("the pane daemon lookup was interrupted")),
        }
    }

    /// The decision in progress, or a new one. It runs on its own task: closing
    /// the pane that asked first must not cancel the start others wait for.
    fn join_decision(self: &Arc<Self>, cfg: &DaemonConfig) -> watch::Receiver<Option<Decision>> {
        let mut state = self.state();
        if let Some(running) = &state.decision
            && running.has_changed().is_ok()
            && running.borrow().is_none()
        {
            return running.clone();
        }
        let (decided, decision) = watch::channel(None);
        state.decision = Some(decision.clone());
        drop(state);
        let (supervisor, cfg) = (Arc::clone(self), cfg.clone());
        tokio::spawn(async move {
            let outcome = supervisor
                .find_or_launch(&cfg)
                .await
                .map_err(|error| format!("{error:#}"));
            decided.send_replace(Some(outcome));
        });
        decision
    }

    async fn find_or_launch(&self, cfg: &DaemonConfig) -> Result<ControlClient> {
        loop {
            let seen = self.generation();
            let found = (self.hooks.lookup)(cfg.clone()).await;
            let prior = self.state().up.clone();
            if let Some(prior) = prior {
                let endpoint = addr_key(prior.client.addr());
                let still_there = matches!(
                    &found,
                    Ok(Lookup::Live(client)) if addr_key(client.addr()) == endpoint
                );
                if !still_there {
                    match (probe_prior(&prior.client).await, &found) {
                        (Prior::Gone, _) => {
                            self.declare(&endpoint, seen);
                        }
                        (Prior::Answers, Ok(Lookup::Absent)) => return Ok(prior.client),
                        (Prior::Unclear, Ok(Lookup::Absent)) => bail!(
                            "the pane daemon at {endpoint} is present but did not answer its health check; not starting another daemon"
                        ),
                        _ => {}
                    }
                }
            }
            let client = match found? {
                Lookup::Live(client) => {
                    if self.verified(&client, seen).await {
                        return Ok(client);
                    }
                    // It died after it answered: look again.
                    continue;
                }
                Lookup::Absent => {
                    let failure = self.state().launch_failure.clone();
                    if let Some(reason) = failure {
                        bail!(reason);
                    }
                    (self.hooks.launch)(cfg.clone()).await
                }
            };
            match client {
                Ok(client) => {
                    let launched = self.generation();
                    if self.verified(&client, launched).await {
                        return Ok(client);
                    }
                }
                Err(error) => {
                    let mut state = self.state();
                    // A failed first start is an ordinary error, open to a
                    // later try. A failed replacement settles its outage.
                    if state.up.is_none() && state.generation > 0 {
                        state.launch_failure = Some(format!("{error:#}"));
                    }
                    return Err(error);
                }
            }
        }
    }

    /// Record `client` as the daemon in use, unless its endpoint was declared
    /// dead after generation `seen`.
    async fn verified(&self, client: &ControlClient, seen: u64) -> bool {
        let identity = (self.hooks.identify)(client.clone()).await;
        let mut state = self.state();
        let endpoint = addr_key(client.addr());
        if state
            .outages
            .get(&endpoint)
            .is_some_and(|outage| outage.generation > seen)
        {
            return false;
        }
        state.up = Some(Verified {
            client: client.clone(),
            identity,
        });
        state.launch_failure = None;
        true
    }

    /// How many outages have been declared so far.
    pub(crate) fn generation(&self) -> u64 {
        self.state().generation
    }

    /// The outage declared on `endpoint` after a pane pinned at `seen`, if any.
    pub(crate) fn since(&self, endpoint: &str, seen: u64) -> Option<Outage> {
        self.state()
            .outages
            .get(endpoint)
            .filter(|outage| outage.generation > seen)
            .cloned()
    }

    /// Join the outage of `endpoint`, declaring it when the caller, who last
    /// knew generation `seen`, is the first to prove that nothing listens there
    /// any more.
    pub(crate) fn declare(&self, endpoint: &str, seen: u64) -> Outage {
        let mut state = self.state();
        if let Some(outage) = state
            .outages
            .get(endpoint)
            .filter(|outage| outage.generation > seen)
        {
            return outage.clone();
        }
        let was_in_use = state
            .up
            .as_ref()
            .is_some_and(|up| addr_key(up.client.addr()) == endpoint);
        let identity = if was_in_use {
            state.up.take().and_then(|up| up.identity)
        } else {
            None
        };
        state.generation += 1;
        let outage = Outage {
            generation: state.generation,
            notice: Arc::default(),
            identity,
        };
        state.outages.insert(endpoint.to_owned(), outage.clone());
        // The session children died with the daemon and their pids can be
        // reused, so nothing may signal them while the replacement starts.
        for held in state.sessions.values() {
            if held.endpoint == endpoint
                && let Some(cell) = &held.pid_cell
            {
                cell.store(0, Ordering::Relaxed);
            }
        }
        tracing::warn!(
            target: "thegn::daemon",
            endpoint,
            daemon = outage.identity.as_ref().map_or("unknown", |id| id.daemon_id.as_str()),
            "pane daemon is gone"
        );
        outage
    }

    /// Note which session a pane shows, so that the first pane to confirm an
    /// outage can count the losses of all of them.
    pub(crate) fn hold(&self, pane: &str, held: HeldSession) {
        self.state().sessions.insert(pane.to_owned(), held);
    }

    pub(crate) fn release(&self, pane: &str) {
        self.state().sessions.remove(pane);
    }

    /// Fix what `outage` of `endpoint` cost, once: every session a pane held
    /// there that is not in `roster`, the replacement daemon's session list.
    /// `session` is the caller's own loss.
    pub(crate) async fn settle(
        &self,
        outage: &Outage,
        endpoint: &str,
        session: &str,
        roster: &[SessionInfo],
    ) {
        if outage.notice.is_settled() {
            return;
        }
        let reason = match outage.identity.clone() {
            Some(identity) => tokio::task::spawn_blocking(move || {
                exit_reason(&super::lifecycle_record::read(), &identity)
            })
            .await
            .ok()
            .flatten(),
            None => None,
        };
        let mut lost = BTreeSet::from([session.to_owned()]);
        for held in self.state().sessions.values() {
            if held.endpoint == endpoint
                && held.generation < outage.generation
                && !roster.iter().any(|live| live.id == held.session)
            {
                lost.insert(held.session.clone());
            }
        }
        outage.notice.settle(lost.len(), reason);
    }
}

/// Why the daemon `died` ended, from the lifecycle records: the wait status its
/// parent saw, else the cause it recorded itself. Both are matched to that one
/// process, whoever started it and however late the record was written.
fn exit_reason(records: &[Record], died: &Identity) -> Option<String> {
    let status = records
        .iter()
        // The first status after the start: a later one is a reused pid.
        .find(|record| {
            record.event == Event::Status
                && record.pid == died.pid
                && record.at_ms >= died.started_at_ms
        })
        .and_then(|record| record.status.clone());
    status.or_else(|| {
        records
            .iter()
            .find(|record| {
                record.event == Event::Exit
                    && record.daemon_id.as_deref() == Some(died.daemon_id.as_str())
            })
            .and_then(|record| record.reason)
            .map(|reason| {
                match reason {
                    Reason::Rpc => "stopped on request",
                    Reason::Idle => "idle exit",
                    Reason::Sigterm => "SIGTERM",
                    Reason::Sigint => "SIGINT",
                    Reason::Error => "internal error",
                }
                .to_owned()
            })
    })
}

/// Name the process behind a verified local endpoint from the daemon registry.
pub(super) async fn registered_identity(client: ControlClient) -> Option<Identity> {
    let ControlAddr::Unix(path) = client.addr() else {
        return None;
    };
    let endpoint = path.display().to_string();
    tokio::task::spawn_blocking(move || {
        use thegn_core::store::ControlStore as _;
        let rows = thegn_core::db::Db::open().ok()?.daemons().ok()?;
        rows.into_iter()
            .filter(|row| row.endpoint == endpoint)
            .max_by_key(|row| row.started_at)
            .map(|row| Identity {
                daemon_id: row.daemon_id,
                pid: row.pid,
                started_at_ms: row.started_at,
            })
    })
    .await
    .ok()
    .flatten()
}

#[cfg(test)]
#[path = "outage_tests.rs"]
mod tests;
