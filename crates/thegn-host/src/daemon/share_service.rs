//! Service-owned ingress shares and port forwards (`shares.start`,
//! `shares.stop`, `forwards.add`, `forwards.remove`).
//!
//! A share or forward started here belongs to the service, not to the client
//! that asked for it: closing every client leaves it running. A daemon holds
//! it until it is stopped or the daemon itself stops; a service hosted inside
//! a terminal UI (`[daemon] enabled = false`) lives exactly as long as that
//! process, as every other part of a hosted service does.
//!
//! The supervisors are the ones the terminal UI drives
//! (`crate::share::ShareSupervisor`, `crate::forward::ForwardSupervisor`). The
//! differences are who owns them and who is woken: each share's supervisor
//! thread reports on a channel, and one runtime task applies those reports,
//! writes the generation-fenced row and pokes the `shares` topic. The task is
//! started by the first `shares.start`, so a service that never shares has no
//! task, and it blocks on the channel, so it costs nothing while quiet.
//!
//! A share row the service brings up is stamped with this process as its
//! owner. A terminal UI's startup restore already leaves a live foreign
//! owner's rows alone, so a client never starts a second tunnel for a port
//! the service holds. `shares.start` in turn refuses a port that already has
//! a record from another owner.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use thegn_core::models::ShareOwner;
use thegn_core::store::WorktreeAuxStore;
use thegn_core::view::TopicId;
use thegn_svc::control::{
    ControlError, ControlResult, ForwardAddReply, ForwardAddReq, ForwardRemoveReply,
    ForwardRemoveReq, ShareStartReply, ShareStartReq, ShareStopReply, ShareStopReq,
};
use tokio::sync::mpsc;

use super::native_rows::require_absolute;
use super::service::{DaemonService, SharedDb};
use super::views::ViewHub;
use crate::forward::{ForwardSupervisor, ForwardView};
use crate::share::{ShareEvent, SharePersist, ShareSupervisor, ShareView};

/// The service's share and forward supervisors. Cheap to construct: nothing
/// runs until the first `shares.start` or `forwards.add`.
#[derive(Default)]
pub(crate) struct ShareService {
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    shares: Mutex<Shares>,
    forwards: Mutex<ForwardSupervisor>,
}

#[derive(Default)]
struct Shares {
    supervisor: ShareSupervisor,
    /// The event channel, once the drain task exists.
    events: Option<mpsc::UnboundedSender<ShareEvent>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// This process as a share row's owner, when its start identity is readable.
fn service_owner() -> Option<ShareOwner> {
    let pid = std::process::id();
    crate::platform::process_start_ticks(pid).map(|start_ticks| ShareOwner { pid, start_ticks })
}

impl ShareService {
    /// Whether the service supervises anything. A daemon that does is not
    /// idle: exiting would take a published URL down with it.
    pub(crate) fn holds_daemon(&self) -> bool {
        !lock(&self.shared.shares).supervisor.is_empty() || !lock(&self.shared.forwards).is_empty()
    }

    /// Every share the service supervises, in any state.
    pub(crate) fn share_views(&self) -> Vec<ShareView> {
        lock(&self.shared.shares).supervisor.all_views()
    }

    /// Every forward the service supervises.
    pub(crate) fn forward_views(&self) -> Vec<ForwardView> {
        lock(&self.shared.forwards).all_views()
    }

    /// The event sender, starting the drain task on first use. Must be called
    /// on the runtime.
    fn events(
        &self,
        shares: &mut Shares,
        db: &SharedDb,
        views: &ViewHub,
    ) -> mpsc::UnboundedSender<ShareEvent> {
        if let Some(events) = &shares.events {
            return events.clone();
        }
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(drain(
            Arc::downgrade(&self.shared),
            rx,
            db.clone(),
            views.clone(),
        ));
        shares.events = Some(tx.clone());
        tx
    }

    /// Stop everything on service shutdown. Share rows that were `up` stay
    /// recorded, exactly as when a terminal UI quits, so the next owner's
    /// restore brings them back; forwards are gone with their proxies, so their
    /// rows go too.
    pub(crate) async fn shutdown(&self, db: &SharedDb) {
        let ops = lock(&self.shared.shares).supervisor.shutdown_all();
        let forwards: Vec<ForwardView> = {
            let mut supervisor = lock(&self.shared.forwards);
            let views = supervisor.all_views();
            supervisor.shutdown_all();
            views
        };
        if ops.is_empty() && forwards.is_empty() {
            return;
        }
        let db = db.clone();
        let joined = tokio::task::spawn_blocking(move || {
            let db = lock(&db);
            for op in ops {
                crate::share::apply_share_persist(&db, op);
            }
            for forward in forwards {
                if let Err(error) = db.delete_forward(&forward.worktree, forward.container_port) {
                    tracing::warn!(target: "thegn::forward", %error, "service forward record could not be removed at shutdown");
                }
            }
        })
        .await;
        if let Err(error) = joined {
            tracing::warn!(target: "thegn::share", %error, "share shutdown persistence did not finish");
        }
    }
}

/// Apply supervisor-thread reports: update the supervisor, write the fenced
/// row, stamp the service as owner of a share that came up, and poke the
/// topic. Ends when the service is dropped or every sender is gone.
async fn drain(
    shared: Weak<Shared>,
    mut events: mpsc::UnboundedReceiver<ShareEvent>,
    db: SharedDb,
    views: ViewHub,
) {
    while let Some(event) = events.recv().await {
        let Some(shared) = shared.upgrade() else {
            return;
        };
        let persist = accept(&mut lock(&shared.shares).supervisor, &event);
        drop(shared);
        let Some(persist) = persist else {
            continue;
        };
        let came_up = match &event {
            ShareEvent::Up {
                worktree,
                port,
                generation,
                ..
            } => Some((worktree.clone(), *port, *generation)),
            ShareEvent::Down { .. } | ShareEvent::Failed { .. } => None,
        };
        let db = db.clone();
        let joined = tokio::task::spawn_blocking(move || {
            let db = lock(&db);
            if let Some(op) = persist {
                crate::share::apply_share_persist(&db, op);
            }
            if let Some((worktree, port, generation)) = came_up
                && let Some(owner) = service_owner()
                && let Err(error) = db.set_share_owner(&worktree, port, generation, owner)
            {
                tracing::warn!(target: "thegn::share", %error, "service share owner could not be recorded");
            }
        })
        .await;
        if let Err(error) = joined {
            tracing::warn!(target: "thegn::share", %error, "share event persistence did not finish");
        }
        views.poke(&TopicId::Shares);
    }
}

/// Apply one event to the supervisor. `None` when it was stale and changed
/// nothing; otherwise the durable operation it calls for, if any.
fn accept(supervisor: &mut ShareSupervisor, event: &ShareEvent) -> Option<Option<SharePersist>> {
    if !supervisor.on_event(event.clone()) {
        return None;
    }
    let other_generation_live = match event {
        ShareEvent::Down {
            worktree,
            port,
            generation,
        }
        | ShareEvent::Failed {
            worktree,
            port,
            generation,
            ..
        } => supervisor.has_other_generation(worktree, *port, *generation),
        ShareEvent::Up { .. } => false,
    };
    Some(crate::share::accepted_share_persist(
        event,
        other_generation_live,
    ))
}

fn port_arg(port: u16, verb: &str) -> ControlResult<u16> {
    if port == 0 {
        return Err(ControlError::InvalidArgument(format!(
            "{verb}: port must be between 1 and 65535"
        )));
    }
    Ok(port)
}

impl DaemonService {
    /// `shares.start`: start a share on the service's supervisor. Answers once
    /// the tunnel client is launching; its URL arrives on the `shares` topic.
    pub(crate) async fn native_shares_start(
        &self,
        req: ShareStartReq,
    ) -> ControlResult<ShareStartReply> {
        require_absolute(&req.worktree, "shares.start")?;
        let port = port_arg(req.port, "shares.start")?;
        self.confine_worktree(&req.worktree).await?;
        let worktree = self.canonical_worktree(&req.worktree).await?;
        let reach = req
            .reach
            .as_deref()
            .map(thegn_core::config::ShareReach::from_str_validated)
            .transpose()
            .map_err(|error| ControlError::InvalidArgument(format!("shares.start: {error}")))?;
        // A record this service does not supervise belongs to another owner
        // (a terminal UI, `thegn share start`) or is a leftover: starting over
        // it would run a second tunnel that no row describes.
        let worktree_key = worktree.clone();
        let recorded = self
            .with_db(move |db| {
                Ok(db
                    .list_shares()?
                    .into_iter()
                    .find(|row| row.worktree == worktree_key && row.local_port == port))
            })
            .await?;
        let started = {
            let mut shares = lock(&self.shares.shared.shares);
            let supervised = shares
                .supervisor
                .views(&worktree)
                .iter()
                .any(|view| view.port == port);
            if let Some(row) = &recorded
                && !supervised
            {
                return Err(ControlError::Conflict(format!(
                    "port {port} already has a share record ({}) the service does not own; stop it with `thegn share stop {port}` (add --forget for a stale record)",
                    row.state
                )));
            }
            let events = self.shares.events(&mut shares, &self.db, &self.views);
            shares
                .supervisor
                .start_headless(&self.config.share, &worktree, port, reach, &events)
                .map(|()| {
                    shares
                        .supervisor
                        .views(&worktree)
                        .into_iter()
                        .find(|view| view.port == port && !view.stopping)
                })
        };
        let view = started
            .map_err(|error| ControlError::FailedPrecondition(format!("shares.start: {error}")))?;
        self.views.poke(&TopicId::Shares);
        let (provider, public) = view.map_or(("", false), |view| (view.provider, view.public));
        Ok(ShareStartReply {
            worktree,
            port,
            provider: provider.to_owned(),
            public,
        })
    }

    /// `shares.stop`: stop the service's shares on a worktree. A share a client
    /// process owns is not the service's to stop and is left alone.
    pub(crate) async fn native_shares_stop(
        &self,
        req: ShareStopReq,
    ) -> ControlResult<ShareStopReply> {
        require_absolute(&req.worktree, "shares.stop")?;
        if let Some(port) = req.port {
            port_arg(port, "shares.stop")?;
        }
        self.confine_worktree(&req.worktree).await?;
        let worktree = self.canonical_worktree(&req.worktree).await?;
        let stopped = lock(&self.shares.shared.shares)
            .supervisor
            .stop(&worktree, req.port);
        let message = crate::share::stop_status(&stopped, req.port);
        let reply = ShareStopReply {
            stopped: stopped.removed.iter().map(|(port, _)| *port).collect(),
            stopping: stopped.pending.iter().map(|(port, _)| *port).collect(),
            failed: stopped.failed.iter().map(|failure| failure.port).collect(),
            message,
        };
        if !stopped.removed.is_empty() || !stopped.failed.is_empty() {
            let worktree = worktree.clone();
            self.with_db(move |db| {
                for (port, generation) in stopped.removed {
                    if let Err(error) = db.delete_share_generation(&worktree, port, generation) {
                        tracing::warn!(target: "thegn::share", %error, port, "stopped service share record could not be removed");
                    }
                }
                for failure in &stopped.failed {
                    crate::share::apply_share_persist(
                        db,
                        crate::share::stop_failure_persist(&worktree, failure),
                    );
                }
                Ok(())
            })
            .await?;
        }
        self.views.poke(&TopicId::Shares);
        Ok(reply)
    }

    /// `forwards.add`: bridge one sandbox port to a host port from the service.
    /// The sandbox's runtime is probed off the runtime threads.
    pub(crate) async fn native_forwards_add(
        &self,
        req: ForwardAddReq,
    ) -> ControlResult<ForwardAddReply> {
        require_absolute(&req.worktree, "forwards.add")?;
        let container_port = port_arg(req.container_port, "forwards.add")?;
        self.confine_worktree(&req.worktree).await?;
        let worktree = self.canonical_worktree(&req.worktree).await?;
        if lock(&self.shares.shared.forwards).has(&worktree, container_port) {
            return Err(ControlError::Conflict(format!(
                "already forwarding port {container_port}"
            )));
        }
        let container = thegn_core::sandbox::container_name_with_profile(
            &worktree,
            Some(&thegn_core::profile::name()),
        );
        let runtime = tokio::task::spawn_blocking(move || {
            thegn_svc::forward::resolve_container_runtime(&container)
        })
        .await
        .map_err(|e| ControlError::Internal(anyhow::anyhow!("forwards.add: task join: {e}")))?
        .map(|(runtime, _ports)| runtime)
        .map_err(|error| {
            ControlError::FailedPrecondition(format!(
                "forwards.add: no reachable sandbox for this worktree: {error}"
            ))
        })?;
        let started = lock(&self.shares.shared.forwards)
            .start(
                &self.config.forward,
                &worktree,
                container_port,
                &runtime,
            )
            .map_err(|error| ControlError::FailedPrecondition(format!("forwards.add: {error}")))?;
        let (worktree_key, url, host_port) =
            (worktree.clone(), started.url.clone(), started.host_port);
        let recorded = self
            .with_db(move |db| db.upsert_forward(&worktree_key, container_port, host_port, &url))
            .await;
        if let Err(error) = recorded {
            // No record means no client could see or remove it: do not leave
            // an unlisted listener behind.
            lock(&self.shares.shared.forwards).stop(&worktree, container_port);
            return Err(error);
        }
        self.views.poke(&TopicId::Shares);
        Ok(ForwardAddReply {
            worktree,
            container_port,
            host_port: started.host_port,
            url: started.url,
            remapped: started.remapped,
        })
    }

    /// `forwards.remove`: remove one of the service's forwards.
    pub(crate) async fn native_forwards_remove(
        &self,
        req: ForwardRemoveReq,
    ) -> ControlResult<ForwardRemoveReply> {
        require_absolute(&req.worktree, "forwards.remove")?;
        let container_port = port_arg(req.container_port, "forwards.remove")?;
        self.confine_worktree(&req.worktree).await?;
        let worktree = self.canonical_worktree(&req.worktree).await?;
        let removed = lock(&self.shares.shared.forwards).stop(&worktree, container_port);
        if removed {
            let worktree = worktree.clone();
            self.with_db(move |db| db.delete_forward(&worktree, container_port))
                .await?;
            self.views.poke(&TopicId::Shares);
        }
        Ok(ForwardRemoveReply { removed })
    }
}

/// The `(worktree, port)` pairs the service supervises, for the topic's
/// `service_owned` flag.
pub(crate) fn owned_ports(views: &[ShareView]) -> BTreeSet<(String, u16)> {
    views
        .iter()
        .map(|view| (view.worktree.clone(), view.port))
        .collect()
}

#[cfg(test)]
#[path = "share_service_tests.rs"]
mod tests;
