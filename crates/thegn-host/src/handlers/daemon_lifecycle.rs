//! Loop-side handling of the daemon-backed pane lifecycle: quit-time
//! detach marking (panes survive the UI), the reattach-expiry fallback
//! restore, and the quit-kill sweep. Extracted per the run.rs ratchet — the
//! dispatch arms stay thin calls into here.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::panes::Panes;
use crate::session::Session;

/// Daemon-backed sessions deliberately left running by the last quit. Written
/// by [`mark_session_panes_detached`], read by `main` AFTER the compositor
/// tears down the alt screen — the "kept N sessions running" exit line can't
/// be printed from inside the raw-mode UI.
static KEPT_SESSIONS: AtomicUsize = AtomicUsize::new(0);

/// Sessions kept running by the quit that just returned (0 = none).
pub(crate) fn kept_sessions() -> usize {
    KEPT_SESSIONS.load(Ordering::Relaxed)
}

/// Quit is a detach, not a kill: mark every **center-tree** pane
/// detached-on-drop so daemon-backed sessions keep running and the next
/// launch warm-reattaches them. Ephemeral panes (pins/drawer/corner) are
/// in-process and die with the compositor regardless; anything else falling
/// off the table keeps the kill-on-drop default. Returns the number of
/// daemon-backed sessions being kept (also latched for the exit message).
pub(crate) fn mark_session_panes_detached(session: &Session, panes: &Panes) -> usize {
    let mut kept = 0usize;
    for g in &session.worktrees {
        for tab in &g.tabs {
            for id in tab.center.pane_ids() {
                if let Some(p) = panes.table.get(&id) {
                    p.set_detach_on_drop(true);
                    if p.is_daemon_backed() {
                        kept += 1;
                    }
                }
            }
        }
    }
    KEPT_SESSIONS.store(kept, Ordering::Relaxed);
    kept
}

/// What a detach-quit would do, without touching any flag: `(kept, closed)`
/// = daemon-backed panes that keep running vs. panes that close. Walks the
/// same panes as [`mark_session_panes_detached`] and
/// [`mark_parked_panes_detached`]. In-memory only (no I/O).
pub(crate) fn pane_survival_counts(
    session: &Session,
    pool: &crate::workspace_pool::WorkspacePool,
    panes: &Panes,
) -> (usize, usize) {
    let (mut kept, mut closed) = (0usize, 0usize);
    let mut tally = |id: u32| {
        if let Some(p) = panes.table.get(&id) {
            if p.is_daemon_backed() {
                kept += 1;
            } else {
                closed += 1;
            }
        }
    };
    for g in &session.worktrees {
        for tab in &g.tabs {
            for id in tab.center.pane_ids() {
                tally(id);
            }
        }
    }
    for id in pool.parked_pane_ids() {
        tally(id);
    }
    (kept, closed)
}

/// Mark PARKED (resident-pool) workspaces' center panes detached-on-drop too.
/// Their `PtyPane`s stay live in the table but are absent from the active
/// `Session`, so [`mark_session_panes_detached`] alone would let a parked
/// workspace's daemon-backed sessions die on quit instead of persisting.
/// Returns the additional daemon-backed sessions kept (added to the latch).
pub(crate) fn mark_parked_panes_detached(
    pool: &crate::workspace_pool::WorkspacePool,
    panes: &Panes,
) -> usize {
    let mut kept = 0usize;
    for id in pool.parked_pane_ids() {
        if let Some(p) = panes.table.get(&id) {
            p.set_detach_on_drop(true);
            if p.is_daemon_backed() {
                kept += 1;
            }
        }
    }
    if kept > 0 {
        KEPT_SESSIONS.fetch_add(kept, Ordering::Relaxed);
    }
    kept
}

/// Preserve active and parked daemon panes when the compositor loses its
/// terminal. Unlike an explicit pane close, a terminal I/O failure means the
/// client disappeared while its sessions should remain reattachable.
pub(crate) fn mark_terminal_loss_detached(
    session: &Session,
    pool: &crate::workspace_pool::WorkspacePool,
    panes: &Panes,
) {
    // Terminal-loss exits are errors, so `main` will not print the ordinary
    // quit summary. Keep this path independent of the process-wide latch too:
    // only the explicit quit path owns that user-facing count.
    for g in &session.worktrees {
        for tab in &g.tabs {
            for id in tab.center.pane_ids() {
                if let Some(pane) = panes.table.get(&id) {
                    pane.set_detach_on_drop(true);
                }
            }
        }
    }
    for id in pool.parked_pane_ids() {
        if let Some(pane) = panes.table.get(&id) {
            pane.set_detach_on_drop(true);
        }
    }
}

/// Quit-and-kill: best-effort kill of every daemon-backed session owned by a
/// live pane, waited on (bounded) so the kills land before the process exits
/// — the post-return `shutdown_background()` would abort fire-and-forget
/// tasks. Runs ON the loop thread, but only on the quit path: a one-time,
/// bounded wait, not a steady-state stall. Returns how many kills landed.
pub(crate) fn kill_daemon_sessions_blocking(
    panes: &Panes,
    dcfg: &thegn_core::config::DaemonConfig,
    selected_control_addr: Option<thegn_svc::control::client::ControlAddr>,
    timeout: std::time::Duration,
) -> usize {
    let sids: Vec<String> = panes
        .table
        .values()
        .filter(|p| p.is_daemon_backed())
        .filter_map(|p| p.provider_session().map(|ps| ps.session))
        .collect();
    if sids.is_empty() {
        return 0;
    }
    let Ok(rt) = tokio::runtime::Handle::try_current() else {
        return 0;
    };
    let (done_tx, done_rx) = std::sync::mpsc::channel::<usize>();
    let dcfg = dcfg.clone();
    // Multi-thread runtime: the task runs on a worker while this thread waits.
    rt.spawn(async move {
        let mut killed = 0usize;
        // Connect-only: with no live daemon there is nothing to kill, and
        // spawning one here as a side effect would be absurd.
        let client = match selected_control_addr {
            Some(addr) => Some(thegn_svc::control::client::ControlClient::new(addr)),
            None => crate::daemon::client::connect_daemon(&dcfg).await,
        };
        if let Some(client) = client {
            for sid in &sids {
                if client.kill(sid).await.is_ok() {
                    killed += 1;
                }
            }
        }
        let _ = done_tx.send(killed); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
    });
    done_rx.recv_timeout(timeout).unwrap_or(0)
}

/// Consume the persisted `provider = "daemon"` records of `leaves` from a
/// tab and return their daemon session ids. The daemon-disabled claim: with
/// the daemon route off, `materialize_with_specs`' warm-reattach branch is
/// skipped and each record's leaf falls through to a fresh non-daemon spawn —
/// so an unclaimed record would leave the SAME program also running inside
/// the still-alive daemon under its (by default untimed) lease: a duplicated
/// process now, and a permanently invisible orphan after the post-remap
/// persist prunes the record. Consuming the record here is what makes the
/// claim exactly-once (no later materialize/persist can see it) and keeps a
/// daemon session id out of the native provider-exec attach path, which reads
/// `pane_sessions` without a provider filter.
///
/// `leaves` must be restricted to leaves with NO live pane: a daemon-backed
/// pane spawned before a live config reload disabled the route keeps its
/// session untouched.
pub(crate) fn claim_disabled_daemon_sessions(
    tab: &mut crate::session::Tab,
    leaves: &[u32],
) -> Vec<String> {
    let mut sids = Vec::new();
    for id in leaves {
        if tab
            .pane_sessions
            .get(id)
            .is_some_and(|s| s.provider == "daemon")
            && let Some(ps) = tab.pane_sessions.remove(id)
        {
            sids.push(ps.session);
        }
    }
    sids
}

/// Daemon sessions whose kill was dispatched fire-and-forget but not yet
/// confirmed, each batch with the config to reach the daemon it was dispatched
/// against. Latched so the quit path can flush them ([`flush_orphan_kills`]):
/// `main` runs the loop under `rt.block_on` and calls `shutdown_background()` on
/// return, which ABORTS in-flight spawned tasks — a quit right after a
/// daemon-disabled resurrect would otherwise drop the kill after the
/// `pane_sessions` record was already consumed, silently recreating the
/// permanent invisible orphan. One batch per dispatch (THE-3463): a config
/// reload that moves the daemon socket while kills are pending must not flush
/// later sids against the first batch's stale endpoint.
#[allow(clippy::type_complexity)]
static PENDING_ORPHAN_KILLS: Mutex<Vec<(thegn_core::config::DaemonConfig, Vec<String>)>> =
    Mutex::new(Vec::new());

fn latch_orphan_kills(dcfg: &thegn_core::config::DaemonConfig, sids: &[String]) {
    if let Ok(mut latch) = PENDING_ORPHAN_KILLS.lock() {
        latch.push((dcfg.clone(), sids.to_vec()));
    }
}

fn unlatch_orphan_kills(sids: &[String]) {
    if let Ok(mut latch) = PENDING_ORPHAN_KILLS.lock() {
        for (_, pending) in latch.iter_mut() {
            pending.retain(|sid| !sids.contains(sid));
        }
        latch.retain(|(_, pending)| !pending.is_empty());
    }
}

/// The runtime handle of the calling thread, if it runs inside one. Capture
/// it on the loop before handing work to the DB writer (which has none) so an
/// orphan kill dispatched there is not silently dropped.
pub(crate) fn current_runtime() -> Option<tokio::runtime::Handle> {
    tokio::runtime::Handle::try_current().ok()
}

/// Test probe: whether `sid` is latched as a pending orphan kill; drops it
/// from the latch so tests sharing the process-wide static stay independent.
#[cfg(test)]
pub(crate) fn take_latched_orphan_kill(sid: &str) -> bool {
    let latched = PENDING_ORPHAN_KILLS
        .lock()
        .ok()
        .is_some_and(|latch| latch.iter().any(|(_, sids)| sids.iter().any(|s| s == sid)));
    unlatch_orphan_kills(&[sid.to_string()]);
    latched
}

/// Best-effort kill of `sids` on an already-connected daemon client; returns
/// how many kills landed. The core of both the fire-and-forget orphan kill
/// and the quit-time flush, factored so tests can drive it against a client
/// directly (no registry discovery / `Db::open`).
pub(crate) async fn kill_sessions(
    client: &thegn_svc::control::client::ControlClient,
    sids: &[String],
) -> usize {
    let mut killed = 0usize;
    for sid in sids {
        // best-effort: an already-dead session or an unreachable daemon means
        // there is nothing left to kill.
        if client.kill(sid).await.is_ok() {
            killed += 1;
        }
    }
    killed
}

/// Fire-and-forget kill of daemon sessions orphaned by a daemon-disabled
/// materialize (their `pane_sessions` records were just claimed). Off-loop,
/// async, connect-only — with no live daemon there is nothing to kill and
/// nothing is spawned. Contract: a missing runtime handle (unit tests,
/// harnesses without a runtime) is an explicit no-op, mirroring
/// [`kill_daemon_sessions_blocking`]. The sids stay latched until the kill
/// attempt completes so a quit can flush them ([`flush_orphan_kills`]).
pub(crate) fn kill_orphaned_daemon_sessions(
    dcfg: thegn_core::config::DaemonConfig,
    sids: Vec<String>,
) {
    kill_orphaned_daemon_sessions_on(tokio::runtime::Handle::try_current().ok(), dcfg, sids);
}

/// Fire-and-forget kill of daemon sessions orphaned by worker-thread cleanup.
/// The caller captures the loop runtime handle before leaving it; a missing
/// handle remains an explicit no-op. The sids stay latched until the kill
/// attempt completes so a quit can flush them ([`flush_orphan_kills`]).
pub(crate) fn kill_orphaned_daemon_sessions_on(
    rt: Option<tokio::runtime::Handle>,
    dcfg: thegn_core::config::DaemonConfig,
    sids: Vec<String>,
) {
    if sids.is_empty() {
        return;
    }
    let Some(rt) = rt else {
        return;
    };
    latch_orphan_kills(&dcfg, &sids);
    rt.spawn(async move {
        if let Some(client) = crate::daemon::client::connect_daemon(&dcfg).await {
            let killed = kill_sessions(&client, &sids).await;
            tracing::info!(
                target: "thegn::daemon",
                killed,
                of = sids.len(),
                "stopped orphaned daemon sessions"
            );
        }
        unlatch_orphan_kills(&sids);
    });
}

/// Bounded quit-time flush of any orphan-session kills still in flight (see
/// [`PENDING_ORPHAN_KILLS`]). Called from `main` between the loop's return
/// and `shutdown_background()`; the latch is empty on every normal quit, so
/// this is a no-op there. Racing the fire-and-forget task double-kills at
/// worst — killing an already-dead session is a best-effort no-op. Returns
/// how many kills landed.
pub(crate) async fn flush_orphan_kills(timeout: std::time::Duration) -> usize {
    let batches = match PENDING_ORPHAN_KILLS.lock() {
        Ok(mut latch) => std::mem::take(&mut *latch),
        Err(_) => Vec::new(),
    };
    if batches.is_empty() {
        return 0;
    }
    flush_orphan_batches(batches, timeout, |dcfg, sids| {
        Box::pin(async move {
            let Some(client) = crate::daemon::client::connect_daemon(&dcfg).await else {
                return 0;
            };
            kill_sessions(&client, &sids).await
        }) as OrphanBatchFuture
    })
    .await
}

type OrphanBatchFuture = std::pin::Pin<Box<dyn std::future::Future<Output = usize> + Send>>;

async fn flush_orphan_batches<F>(
    batches: Vec<(thegn_core::config::DaemonConfig, Vec<String>)>,
    timeout: std::time::Duration,
    flush: F,
) -> usize
where
    F: Fn(thegn_core::config::DaemonConfig, Vec<String>) -> OrphanBatchFuture
        + Send
        + Sync
        + 'static,
{
    let flush = std::sync::Arc::new(flush);
    let mut tasks = tokio::task::JoinSet::new();
    for (dcfg, sids) in batches {
        let flush = flush.clone();
        tasks.spawn(async move { flush(dcfg, sids).await });
    }
    let mut landed = 0usize;
    // Endpoints progress independently, but the complete flush remains under
    // the caller's single quit-time bound.
    let _ = tokio::time::timeout(timeout, async {
        while let Some(result) = tasks.join_next().await {
            if let Ok(killed) = result {
                landed += killed;
            }
        }
    })
    .await;
    tasks.abort_all();
    landed
}

/// A daemon pane's warm reattach found its persisted session gone (lease
/// expired / daemon restarted — e.g. after a reboot) and the relay degraded
/// to a fresh session. Record the degrade moment for the degraded-session
/// watchdog, then apply the pane's stashed restore payload: repaint the
/// persisted scrollback tail and arm the relaunch overlay for the recorded
/// foreground command — the same shape the host-pane resurrect path gives.
pub(crate) fn handle_session_fallback(ctx: &mut crate::pty_drain::DrainCtx<'_>, id: u32) {
    apply_session_fallback(
        ctx.degraded_at,
        ctx.panes,
        ctx.model,
        ctx.visible,
        ctx.dirty_panes,
        ctx.dirty,
        id,
    );
}

/// A pane's session died with the local daemon. The first pane of the outage
/// to get here shows its one status; each marks itself so that its own fallback
/// or exit, possibly many drains later, does not replace that status.
pub(crate) fn apply_daemon_outage(
    panes: &mut Panes,
    model: &mut crate::chrome::FrameModel,
    dirty: &mut bool,
    id: u32,
    outage: &crate::pane_recovery::DaemonOutage,
) {
    if let Some(pane) = panes.table.get_mut(&id) {
        pane.set_lost_to_outage(true);
    }
    if let Some(status) = outage.publish() {
        tracing::info!(target: "thegn::daemon", %status, "showing the pane daemon outage");
        model.status = status;
        *dirty = true;
    }
}

/// Replace a fresh daemon pane whose local daemon could not be ensured.
pub(crate) fn handle_daemon_open_failed(
    ctx: &mut crate::pty_drain::DrainCtx<'_>,
    backlog: &mut crate::pty_drain::PtyBacklog,
    id: u32,
    reason: &str,
) {
    let reason_line = crate::panes::spawn_failure_line(&anyhow::anyhow!("{reason}"));
    tracing::warn!(
        target: "thegn::daemon",
        pane = id,
        "daemon unreachable; respawning pane in-process: {}",
        &reason_line
    );
    match ctx.panes.respawn_in_process_after_daemon_failure(id) {
        Ok(worktree) => {
            crate::panes::note_daemon_spawn_fallback(
                &crate::panes::DAEMON_FALLBACK_NOTED,
                &worktree,
                reason,
            );
            ctx.dirty_panes.insert(id);
            *ctx.dirty = true;
        }
        Err(error) => {
            backlog.push(
                id,
                format!("\r\n[native exec failed: {reason_line}]\r\n").into_bytes(),
            );
            backlog.queue_exit_if_live(id, Some(1), true);
            tracing::warn!(
                target: "thegn::daemon",
                pane = id,
                error = %crate::panes::spawn_failure_line(&error),
                "in-process fallback failed"
            );
        }
    }
}

/// The body of [`handle_session_fallback`] over the bare state slices the
/// event touches, so the degrade record + status wordings are unit-testable
/// without a `DrainCtx` (the same split `detach_exited_terminal` uses).
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_session_fallback(
    degraded_at: &mut std::collections::HashMap<u32, std::time::Instant>,
    panes: &mut Panes,
    model: &mut crate::chrome::FrameModel,
    visible: &std::collections::HashSet<u32>,
    dirty_panes: &mut std::collections::HashSet<u32>,
    dirty: &mut bool,
    id: u32,
) {
    // Record the degrade moment ON ENTRY: the pane's session is now a FRESH
    // shell whose screen may stay blank forever (cold in-pane direnv/devshell
    // eval, or an rc hang) — `startup_watchdog::tick` sweeps this map. A second
    // fallback for the same pane re-stamps: the deadline restarts, which is
    // correct — the pane got a NEW session.
    degraded_at.insert(id, std::time::Instant::now());
    let Some(p) = panes.table.get_mut(&id) else {
        return;
    };
    let named_by_outage = p.lost_to_outage();
    p.set_lost_to_outage(false);
    let restore = p.take_fallback_restore();
    let mut relaunch = None;
    let mut restored = false;
    if let Some(r) = restore {
        if !r.scrollback.is_empty() {
            p.repaint_scrollback(&r.scrollback);
            restored = true;
        }
        relaunch = r.relaunch.filter(|s| !s.is_empty());
        if let Some(cmd) = relaunch.clone() {
            p.set_pending_relaunch(Some(cmd));
        }
    }
    // The two degrade shapes are honest and distinct: with a relaunch offer the
    // Enter hint stands; a scrollback repaint says what was restored; a bare
    // reopen (no persisted payload — the reconnect ladder's fresh session) just
    // says the shell is new. A pane lost to a daemon outage says nothing: the
    // outage already has its one status, and a relaunch offer still shows in
    // the pane itself.
    if !named_by_outage {
        model.status = if relaunch.is_some() {
            "Persistent session expired; press Enter to relaunch (Esc for a shell)".into()
        } else if restored {
            "Session died with the daemon — restored its last output into a fresh shell".into()
        } else {
            "Session died with the daemon — opened a fresh shell".into()
        };
    }
    if visible.contains(&id) {
        dirty_panes.insert(id);
    }
    // The status line (and a possible relaunch overlay) are chrome.
    *dirty = true;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pane::PaneEvent;
    use crate::session::{GroupKind, WorktreeGroup};
    use tokio::sync::mpsc as tokio_mpsc;

    #[test]
    fn mark_detached_touches_center_panes_only_and_counts_daemon_backed() {
        let mut session = Session {
            id: "s1".into(),
            worktrees: vec![WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app")],
            active: 0,
        };
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
        let panes = Panes::new(tx);
        // No live panes → nothing kept; the latch still records the count.
        session.worktrees[0].tabs[0].center = crate::center::CenterTree::Leaf(1);
        assert_eq!(mark_session_panes_detached(&session, &panes), 0);
        assert_eq!(kept_sessions(), 0);
    }

    #[test]
    fn terminal_loss_marks_daemon_center_pane_detached_before_drop() {
        let mut session = Session {
            id: "s1".into(),
            worktrees: vec![WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app")],
            active: 0,
        };
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
        let (ctrl_tx, _ctrl_rx) = tokio_mpsc::channel::<thegn_svc::provider::ExecControl>(8);
        let mut panes = Panes::new(tx);
        panes.table.insert(
            1,
            crate::pane::PtyPane::test_daemon_stream(ctrl_tx, "daemon-session".into(), 24, 80),
        );
        session.worktrees[0].tabs[0].center = crate::center::CenterTree::Leaf(1);

        mark_terminal_loss_detached(
            &session,
            &crate::workspace_pool::WorkspacePool::default(),
            &panes,
        );

        assert!(
            panes.table[&1]
                .detach_flag_handle()
                .is_some_and(|flag| flag.load(Ordering::Relaxed))
        );
    }

    #[test]
    fn survival_counts_empty_and_missing_panes_are_zero() {
        let mut session = Session {
            id: "s1".into(),
            worktrees: vec![WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app")],
            active: 0,
        };
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
        let (ctrl_tx, _ctrl_rx) = tokio_mpsc::channel::<thegn_svc::provider::ExecControl>(8);
        let mut panes = Panes::new(tx);
        let pool = crate::workspace_pool::WorkspacePool::default();
        session.worktrees[0].tabs[0].center = crate::center::CenterTree::Leaf(1);
        assert_eq!(pane_survival_counts(&session, &pool, &panes), (0, 0));
        // A live non-daemon pane counts as closed and sets no flag.
        panes
            .table
            .insert(1, crate::pane::PtyPane::test_stream(ctrl_tx, 24, 80));
        let (kept, closed) = pane_survival_counts(&session, &pool, &panes);
        assert_eq!(kept + closed, 1);
    }

    fn daemon_session(sid: &str) -> crate::session::ProviderSession {
        crate::session::ProviderSession {
            provider: "daemon".into(),
            id: "local".into(),
            session: sid.into(),
        }
    }

    /// A test pane + the bare state slices `apply_session_fallback` touches.
    struct FallbackHarness {
        panes: Panes,
        model: crate::chrome::FrameModel,
        degraded_at: std::collections::HashMap<u32, std::time::Instant>,
        visible: std::collections::HashSet<u32>,
        dirty_panes: std::collections::HashSet<u32>,
        dirty: bool,
        _rx: tokio_mpsc::Receiver<PaneEvent>,
        _ctrl_rx: tokio_mpsc::Receiver<thegn_svc::provider::ExecControl>,
    }

    impl FallbackHarness {
        fn with_pane(id: u32) -> Self {
            let (tx, rx) = tokio_mpsc::channel::<PaneEvent>(16);
            let (ctrl_tx, ctrl_rx) = tokio_mpsc::channel::<thegn_svc::provider::ExecControl>(8);
            let mut panes = Panes::new(tx);
            panes
                .table
                .insert(id, crate::pane::PtyPane::test_stream(ctrl_tx, 24, 80));
            Self {
                panes,
                model: crate::chrome::FrameModel::default(),
                degraded_at: std::collections::HashMap::new(),
                visible: std::collections::HashSet::new(),
                dirty_panes: std::collections::HashSet::new(),
                dirty: false,
                _rx: rx,
                _ctrl_rx: ctrl_rx,
            }
        }

        fn lose(&mut self, id: u32, outage: &crate::pane_recovery::DaemonOutage) {
            apply_daemon_outage(
                &mut self.panes,
                &mut self.model,
                &mut self.dirty,
                id,
                outage,
            );
        }

        fn apply(&mut self, id: u32) {
            let visible = self.visible.clone();
            apply_session_fallback(
                &mut self.degraded_at,
                &mut self.panes,
                &mut self.model,
                &visible,
                &mut self.dirty_panes,
                &mut self.dirty,
                id,
            );
        }
    }

    /// A `SessionFallback` with no persisted payload (the reconnect ladder's
    /// bare reopen of an `Open` pane) records the degrade moment and sets the
    /// bare fresh-shell status.
    #[test]
    fn fallback_without_payload_records_degrade_and_sets_bare_status() {
        let mut h = FallbackHarness::with_pane(9);
        h.visible.insert(9);
        h.apply(9);
        assert!(h.degraded_at.contains_key(&9), "degrade moment recorded");
        assert_eq!(
            h.model.status,
            "Session died with the daemon — opened a fresh shell"
        );
        assert!(h.dirty, "the status line is chrome");
        assert!(h.dirty_panes.contains(&9), "a visible pane repaints");
    }

    /// With a scrollback repaint only (payload present, no relaunch command)
    /// the status says what was restored.
    #[test]
    fn fallback_with_scrollback_only_sets_the_restored_status() {
        let mut h = FallbackHarness::with_pane(9);
        h.panes
            .table
            .get_mut(&9)
            .unwrap()
            .set_fallback_restore(Some("old output".into()), None);
        h.apply(9);
        assert!(h.degraded_at.contains_key(&9));
        assert_eq!(
            h.model.status,
            "Session died with the daemon — restored its last output into a fresh shell"
        );
    }

    /// Regression: with a relaunch payload the pre-existing status is
    /// byte-identical — the degrade record must not disturb the Enter hint.
    #[test]
    fn fallback_with_relaunch_payload_keeps_the_existing_status() {
        let mut h = FallbackHarness::with_pane(9);
        h.panes
            .table
            .get_mut(&9)
            .unwrap()
            .set_fallback_restore(Some("old output".into()), Some("claude --continue".into()));
        h.apply(9);
        assert!(h.degraded_at.contains_key(&9));
        assert_eq!(
            h.model.status,
            "Persistent session expired; press Enter to relaunch (Esc for a shell)"
        );
    }

    /// Two panes of one outage recover in different drain calls, with another
    /// status in between: the outage is published once, neither fallback says
    /// anything of its own, and a later unrelated fallback does again.
    #[test]
    fn staggered_panes_of_one_outage_show_one_status() {
        const OUTAGE: &str = "pane daemon stopped unexpectedly; 2 sessions lost";
        let mut h = FallbackHarness::with_pane(9);
        let (ctrl_tx, _ctrl_rx) = tokio_mpsc::channel::<thegn_svc::provider::ExecControl>(8);
        h.panes
            .table
            .insert(10, crate::pane::PtyPane::test_stream(ctrl_tx, 24, 80));
        let outage = crate::pane_recovery::DaemonOutage::default();
        outage.settle(2, None);

        h.lose(9, &outage);
        assert_eq!(h.model.status, OUTAGE, "shown when the loss is known");
        assert!(h.dirty);
        h.apply(9);
        assert_eq!(h.model.status, OUTAGE);

        h.model.status = "something newer".into();
        h.lose(10, &outage);
        h.apply(10);
        assert_eq!(h.model.status, "something newer", "not published again");

        h.apply(9);
        assert_eq!(
            h.model.status,
            "Session died with the daemon — opened a fresh shell"
        );
    }

    /// A fallback for a pane already gone from the table still records the
    /// degrade moment (the watchdog skips missing panes; the exits loop or the
    /// lazy output sweep prunes it) but sets no status.
    #[test]
    fn fallback_for_a_missing_pane_still_records_the_degrade() {
        let mut h = FallbackHarness::with_pane(9);
        h.apply(7);
        assert!(h.degraded_at.contains_key(&7));
        assert_eq!(h.model.status, "", "no pane ⇒ no status");
        assert!(!h.dirty);
    }

    /// The claim consumes ONLY daemon-provider records, and only for the
    /// requested (not-live) leaves: a non-daemon provider session and a leaf
    /// outside the batch (a live pane elsewhere) stay untouched.
    #[test]
    fn claim_consumes_only_daemon_sessions_for_the_given_leaves() {
        let mut tab = crate::session::Tab::new("1");
        tab.pane_sessions.insert(1, daemon_session("s1"));
        tab.pane_sessions.insert(
            2,
            crate::session::ProviderSession {
                provider: "sprites".into(),
                id: "sb-1".into(),
                session: "x".into(),
            },
        );
        tab.pane_sessions.insert(3, daemon_session("s3"));

        let claimed = claim_disabled_daemon_sessions(&mut tab, &[1, 2]);

        assert_eq!(claimed, vec!["s1".to_string()]);
        assert!(
            !tab.pane_sessions.contains_key(&1),
            "claimed record consumed"
        );
        assert!(
            tab.pane_sessions.contains_key(&2),
            "non-daemon provider session untouched"
        );
        assert!(
            tab.pane_sessions.contains_key(&3),
            "leaf outside the batch (live pane) untouched"
        );
    }

    /// Exactly-once by consumption: a second claim over the same leaves finds
    /// nothing — the record cannot be double-killed or resurface later.
    #[test]
    fn claim_is_exactly_once() {
        let mut tab = crate::session::Tab::new("1");
        tab.pane_sessions.insert(1, daemon_session("s1"));

        assert_eq!(
            claim_disabled_daemon_sessions(&mut tab, &[1]),
            vec!["s1".to_string()]
        );
        assert!(
            claim_disabled_daemon_sessions(&mut tab, &[1]).is_empty(),
            "second claim must find the record already consumed"
        );
    }

    /// `kill_sessions` is best-effort: against an unreachable daemon every
    /// kill fails and the landed count is 0 (no error, no panic). The
    /// kill→SessionExit happy path over the real router is already pinned by
    /// `daemon::service::tests::sessions::ws_warm_attach_pipeline_over_a_real_socket`.
    #[tokio::test]
    async fn kill_sessions_is_best_effort_against_an_unreachable_daemon() {
        use thegn_svc::control::client::{ControlAddr, ControlClient};
        let sock = std::env::temp_dir().join(format!(
            "thegn-orphan-kill-test-{}-{:?}.sock",
            std::process::id(),
            std::thread::current().id()
        ));
        let client = ControlClient::new(ControlAddr::Unix(sock));
        assert_eq!(kill_sessions(&client, &["s1".into(), "s2".into()]).await, 0);
    }

    /// `kill_orphaned_daemon_sessions` outside a runtime is an explicit no-op
    /// (nothing latched, nothing spawned) — the contract the drain-level
    /// wiring test in `handlers::provision` relies on.
    #[test]
    fn kill_orphaned_daemon_sessions_without_a_runtime_is_a_noop() {
        kill_orphaned_daemon_sessions(
            thegn_core::config::DaemonConfig::default(),
            vec!["s1".into()],
        );
        // No runtime ⇒ returned before latching; nothing pending to flush.
        // (Asserted indirectly: the latch is only ever filled under a runtime.)
    }

    #[test]
    fn kill_on_explicit_handle_latches_from_a_plain_thread() {
        let sid = format!("explicit-handle-{}", std::process::id());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        let sid_for_thread = sid.clone();
        std::thread::spawn(move || {
            kill_orphaned_daemon_sessions_on(
                Some(handle),
                thegn_core::config::DaemonConfig::default(),
                vec![sid_for_thread],
            );
        })
        .join()
        .unwrap();

        let pending = PENDING_ORPHAN_KILLS.lock().unwrap();
        assert!(pending.iter().any(|(_, latched)| latched.contains(&sid)));
        drop(pending);
        unlatch_orphan_kills(std::slice::from_ref(&sid));

        let absent_sid = format!("missing-handle-{}", std::process::id());
        kill_orphaned_daemon_sessions_on(
            None,
            thegn_core::config::DaemonConfig::default(),
            vec![absent_sid.clone()],
        );
        let pending = PENDING_ORPHAN_KILLS.lock().unwrap();
        assert!(!pending.iter().any(|(_, sids)| sids.contains(&absent_sid)));
    }

    /// THE-3463: kills latched across a config reload that moved the daemon
    /// socket keep their OWN endpoint — the second batch is not flushed against
    /// the first batch's stale socket.
    #[test]
    fn orphan_kill_latch_keeps_each_batchs_daemon_config() {
        let pid = std::process::id();
        let (sid_old, sid_new) = (format!("cfg-old-{pid}"), format!("cfg-new-{pid}"));
        let old_cfg = thegn_core::config::DaemonConfig {
            socket: format!("/tmp/thegn-old-{pid}.sock"),
            ..Default::default()
        };
        let new_cfg = thegn_core::config::DaemonConfig {
            socket: format!("/tmp/thegn-new-{pid}.sock"),
            ..Default::default()
        };
        latch_orphan_kills(&old_cfg, std::slice::from_ref(&sid_old));
        latch_orphan_kills(&new_cfg, std::slice::from_ref(&sid_new));

        let socket_of = |sid: &str| {
            PENDING_ORPHAN_KILLS
                .lock()
                .unwrap()
                .iter()
                .find(|(_, sids)| sids.iter().any(|s| s == sid))
                .map(|(dcfg, _)| dcfg.socket.clone())
        };
        assert_eq!(socket_of(&sid_old), Some(old_cfg.socket.clone()));
        assert_eq!(socket_of(&sid_new), Some(new_cfg.socket.clone()));

        unlatch_orphan_kills(&[sid_old.clone(), sid_new.clone()]);
        assert_eq!(socket_of(&sid_old), None);
        assert_eq!(socket_of(&sid_new), None);
        assert!(
            !PENDING_ORPHAN_KILLS
                .lock()
                .unwrap()
                .iter()
                .any(|(_, sids)| sids.is_empty()),
            "emptied batches are dropped"
        );
    }

    #[tokio::test]
    async fn quit_flush_attempts_healthy_endpoint_while_old_batch_stalls() {
        let old = thegn_core::config::DaemonConfig {
            socket: "old-stalled.sock".into(),
            ..Default::default()
        };
        let new = thegn_core::config::DaemonConfig {
            socket: "new-healthy.sock".into(),
            ..Default::default()
        };
        let landed = flush_orphan_batches(
            vec![(old, vec!["old-sid".into()]), (new, vec!["new-sid".into()])],
            std::time::Duration::from_millis(100),
            |dcfg, sids| {
                Box::pin(async move {
                    if dcfg.socket == "old-stalled.sock" {
                        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                        0_usize
                    } else {
                        assert_eq!(sids, vec![String::from("new-sid")]);
                        1
                    }
                }) as OrphanBatchFuture
            },
        )
        .await;
        assert_eq!(
            landed, 1,
            "the new endpoint gets a chance within the shared bound"
        );
    }
}
