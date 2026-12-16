//! The resident-workspace pool: parked workspaces whose panes stay live.
//!
//! thegn is its own multiplexer, so switching workspaces **parks** the outgoing
//! one — its center pane trees are stashed here and its `PtyPane`s stay live in
//! the global `Panes` table, so switching back reattaches
//! the still-running processes instantly (no DB resurrect, no respawn).
//!
//! Left unbounded that is a slow resource leak: every workspace ever visited
//! keeps one PTY master fd + reader thread + child per pane, forever. Over a
//! long session across many workspaces and terminals the process approaches its
//! open-fd limit, at which point every git read fails at once and the panel
//! header collapses to "—". So the pool is **bounded** by
//! `[session].resident_pool_limit`, evicting the least-recently-used parked
//! workspace once the cap is exceeded — the same bounded-pool shape as
//! `crate::drawer_state::DrawerPool`.
//!
//! Eviction (and the `limit = 0` reap-on-switch) drops each evicted pane
//! through `Panes::detach_pane`, **not** a
//! bare `table.remove`: a daemon-backed pane is marked detach-on-drop so its
//! server-side session keeps running in the pane daemon (the next visit
//! warm-reattaches it) rather than being killed — only in-process PTY panes
//! actually die on eviction. An evicted workspace re-resurrects on the next
//! visit, reattaching live daemon sessions and respawning any in-process panes.

use std::collections::VecDeque;

use crate::panes::Panes;

/// A workspace parked in the `WorkspacePool`: just the center pane trees and
/// the active group index. Its `PtyPane`s stay live in `Panes` (we never reap on
/// a switch), so restoring it reattaches the still-running processes by id. The
/// drawer rides the shared (dir-keyed) `DrawerPool`, so it isn't parked here.
pub(crate) struct ResidentWorkspace {
    pub(crate) worktrees: Vec<crate::session::WorktreeGroup>,
    pub(crate) active: usize,
}

/// Bookkeeping produced when a dead pane belonged to a parked terminal.
pub(crate) struct ParkedTerminalExit {
    pub(crate) name: String,
    pub(crate) tab_index: usize,
    pub(crate) tab_closed: bool,
    pub(crate) group_closed: bool,
    pub(crate) snapshot: crate::session::Session,
}

impl ResidentWorkspace {
    /// The group index this workspace should resume on: `active` when it is a
    /// worktree, else the first worktree (the home group), else `active`
    /// unchanged — a workspace whose only group is a terminal has nothing better
    /// to offer, and clamping it to 0 would be the same index anyway.
    ///
    /// See `WorkspacePool::stash` for why a terminal is never a valid landing.
    fn landing_index(&self) -> usize {
        let is_worktree =
            |g: &crate::session::WorktreeGroup| g.kind != crate::session::GroupKind::Terminal;
        match self.worktrees.get(self.active) {
            Some(g) if is_worktree(g) => self.active,
            _ => self
                .worktrees
                .iter()
                .position(is_worktree)
                .unwrap_or(self.active),
        }
    }

    /// Every live pane id this workspace owns, across all its groups' tabs — the
    /// panes to detach from the global table when this workspace is evicted.
    fn pane_ids(&self) -> Vec<u32> {
        self.worktrees
            .iter()
            .flat_map(|g| g.tabs.iter())
            .flat_map(|t| t.center.pane_ids())
            .collect()
    }
}

impl WorkspacePool {
    /// Every live pane id across ALL parked workspaces. Their panes stay live in
    /// the global table but are absent from the active `Session`, so the quit
    /// detach/kill sweep must include them or a parked workspace's daemon-backed
    /// sessions are silently killed instead of persisted (or leaked instead of
    /// killed) on quit.
    pub(crate) fn parked_pane_ids(&self) -> Vec<u32> {
        self.parked
            .iter()
            .flat_map(|(_, rw)| rw.pane_ids())
            .collect()
    }
}

/// Keeps recently-visited workspaces' panes alive in memory, keyed by
/// `repo_path` (`Session::id`). Switching parks the outgoing workspace and
/// restores the target's live panes instead of killing and respawning them.
///
/// Bounded by `[session].resident_pool_limit`: entries are held in
/// recency order (front = least-recently parked, next to evict) and the oldest
/// is reaped once the limit is exceeded, so resident panes cannot accumulate
/// without limit. A limit of `0` disables pooling (a switch reaps immediately).
#[derive(Default)]
pub(crate) struct WorkspacePool {
    /// `(repo-key, parked workspace)` in recency order; front is the oldest.
    parked: VecDeque<(String, ResidentWorkspace)>,
    /// Cap on parked entries. `None` (the `Default`) = unbounded — the safe
    /// pre-feature behavior, so an unconfigured pool never reaps unexpectedly;
    /// the loop calls `set_limit` from config at startup and
    /// on live reload.
    limit: Option<usize>,
}

pub(crate) fn identity_capture_matches(
    current: &crate::session::WorktreeGroup,
    captured: &crate::session::WorktreeGroup,
) -> bool {
    captured.epoch == current.epoch
        && captured.name == current.name
        && captured.path == current.path
}

impl WorkspacePool {
    /// Set the cap on parked (resident) workspaces from `[session]
    /// resident_pool_limit`. Applied on the next `stash`; lowering it doesn't
    /// retroactively reap (the next park trims down to the new cap).
    pub(crate) fn set_limit(&mut self, limit: usize) {
        self.limit = Some(limit);
    }

    pub(crate) fn contains(&self, repo: &str) -> bool {
        self.parked.iter().any(|(k, _)| k == repo)
    }

    /// Every parked workspace's worktree groups. Their `PtyPane`s stay live in
    /// the global `Panes` table, so the sidebar's dynamic-title collector reads
    /// their OSC window titles the same way it reads the active session's —
    /// keeping a parked (unfocused) workspace's dynamic names fresh, not just
    /// last-known.
    pub(crate) fn resident_groups(&self) -> impl Iterator<Item = &crate::session::WorktreeGroup> {
        self.parked.iter().flat_map(|(_, rw)| rw.worktrees.iter())
    }

    pub(crate) fn apply_group_identities(
        &mut self,
        captures: &[crate::session::WorktreeGroup],
    ) {
        for group in self
            .parked
            .iter_mut()
            .flat_map(|(_, rw)| rw.worktrees.iter_mut())
        {
            if let Some(captured) = captures
                .iter()
                .find(|captured| identity_capture_matches(group, captured))
            {
                group.git_identity.clone_from(&captured.git_identity);
            }
        }
    }

    /// Like `resident_groups` but keeps the repo key
    /// each group is parked under, for the CPU/memory attribution index.
    pub(crate) fn parked_groups(
        &self,
    ) -> impl Iterator<Item = (&str, &crate::session::WorktreeGroup)> {
        self.parked
            .iter()
            .flat_map(|(repo, rw)| rw.worktrees.iter().map(move |g| (repo.as_str(), g)))
    }

    /// Drop persisted worktree groups for a removed workspace from every
    /// parked session so a later warm switch cannot save them again.
    ///
    /// The pruned groups' live panes are dropped from the global table too
    /// (the active session does the same in `remove_workspace_in_memory`):
    /// once their group is gone they are absent from `parked_pane_ids`, so an
    /// in-process PTY left behind would keep its fd, reader thread and child
    /// alive until quit. Daemon sessions are dropped with kill-on-drop, and
    /// cached or current daemon session ids are returned for relay cleanup.
    pub(crate) fn retain_groups_for_removed_workspace(
        &mut self,
        slug: &str,
        panes: &mut Panes,
    ) -> Vec<String> {
        self.prune_groups(slug, None, panes)
    }

    /// Prune only successfully removed worktrees from parked workspaces.
    /// Destructive workspace deletion is asynchronous, so failed or pending
    /// paths must retain their live panes and group snapshots.
    pub(crate) fn retain_removed_workspace_paths(
        &mut self,
        slug: &str,
        paths: &[String],
        panes: &mut Panes,
    ) -> Vec<String> {
        self.prune_groups(slug, Some(paths), panes)
    }

    fn prune_groups(
        &mut self,
        slug: &str,
        paths: Option<&[String]>,
        panes: &mut Panes,
    ) -> Vec<String> {
        let prefix = format!("{slug}/");
        let mut orphaned_sids = Vec::new();
        let mut orphaned_panes = Vec::new();
        for (_, rw) in &mut self.parked {
            let active_name = rw.worktrees.get(rw.active).map(|group| group.name.clone());
            rw.worktrees.retain(|group| {
                let keep = group.kind == crate::session::GroupKind::Terminal
                    || !group.name.starts_with(&prefix)
                    || paths.is_some_and(|paths| !paths.iter().any(|path| path == &group.path));
                if !keep {
                    let cached_ids = group.tabs.iter().flat_map(|tab| {
                        tab.pane_sessions
                            .values()
                            .filter(|provider| provider.provider == "daemon")
                            .map(|provider| provider.session.clone())
                    });
                    orphaned_sids.extend(cached_ids);
                    orphaned_panes.extend(group.tabs.iter().flat_map(|tab| tab.center.pane_ids()));
                }
                keep
            });
            rw.active = active_name
                .and_then(|name| rw.worktrees.iter().position(|group| group.name == name))
                .unwrap_or_else(|| rw.active.min(rw.worktrees.len().saturating_sub(1)));
            // The fallback index can land on a terminal; a parked workspace
            // must resume on one of its worktrees (see `stash`).
            rw.active = rw.landing_index();
        }
        for id in orphaned_panes {
            if let Some(pane) = panes.table.remove(&id)
                && let Some(session) = pane.provider_session()
                && session.provider == "daemon"
            {
                orphaned_sids.push(session.session);
            }
            panes.forget_pane_metadata(id);
        }
        self.parked.retain(|(_, rw)| !rw.worktrees.is_empty());
        orphaned_sids.sort_unstable();
        orphaned_sids.dedup();
        orphaned_sids
    }

    /// Names owned by live terminal groups in parked workspaces. Creation must
    /// include these in its uniqueness set even when the registry write that
    /// normally advertises the terminal failed.
    pub(crate) fn resident_terminal_names(&self) -> impl Iterator<Item = String> + '_ {
        self.resident_groups()
            .filter(|g| g.kind == crate::session::GroupKind::Terminal)
            .map(|g| g.name.clone())
    }

    /// Restore a parked workspace, removing it from the pool (it becomes the
    /// active workspace, which is never held here).
    pub(crate) fn take(&mut self, repo: &str) -> Option<ResidentWorkspace> {
        let idx = self.parked.iter().position(|(k, _)| k == repo)?;
        self.parked.remove(idx).map(|(_, rw)| rw)
    }

    /// Remove and return the parked **terminal** group named `name`, with the
    /// key of the workspace that was holding it.
    ///
    /// A terminal's identity is global — the `terminals` table is not scoped to
    /// a repo, so its sidebar row renders in every workspace — but until now its
    /// *residency* was per-workspace: the group lived in whichever session
    /// created it and parked with that session on a switch. Activating the row
    /// from another workspace therefore missed
    /// (`sidebar::build_rows`' `position(|w| w.name == t.name)` only sees the
    /// ACTIVE session) and forked a second group with an empty `pane_sessions`,
    /// which materialized as a brand-new shell while the original stayed alive
    /// and unreachable in the parked trees. Migrating the group instead keeps
    /// one terminal = one shell: its `PtyPane`s are already live in the global
    /// table under these same ids, so the move alone restores it — no
    /// materialize, no respawn, scrollback intact.
    ///
    /// Worktree groups are never migrated: they belong to their repo, and the
    /// `Workspace` row target switches to that workspace instead.
    pub(crate) fn take_terminal_group(
        &mut self,
        name: &str,
    ) -> Option<(String, crate::session::WorktreeGroup)> {
        let (pi, gi) = self.parked.iter().enumerate().find_map(|(pi, (_, rw))| {
            rw.worktrees
                .iter()
                .position(|g| g.name == name && g.kind == crate::session::GroupKind::Terminal)
                .map(|gi| (pi, gi))
        })?;
        let (key, rw) = self.parked.get_mut(pi)?;
        let key = key.clone();
        let group = rw.worktrees.remove(gi);
        // `active` is an INDEX into the vec we just shortened: a group removed
        // at or before it shifts every later group down one, so replaying the
        // old index would land the user on their neighbour on the next visit.
        if gi < rw.active {
            rw.active -= 1;
        }
        rw.active = rw.active.min(rw.worktrees.len().saturating_sub(1));
        // A workspace whose only group was this terminal has nothing left to
        // park; leaving the empty shell behind would make `contains` claim it is
        // resident and a warm switch restore a session with no groups.
        if rw.worktrees.is_empty() {
            self.parked.remove(pi);
        }
        Some((key, group))
    }

    /// Remove a dead pane from the parked terminal group that owns it. Active
    /// session lookup cannot see these groups, but their PTYs remain in the
    /// global pane table and may exit while their workspace is parked.
    pub(crate) fn detach_exited_terminal_pane(
        &mut self,
        pane_id: u32,
        named_tab_state: &mut crate::handlers::tab_keys::NamedTabScopedState<'_>,
    ) -> Option<ParkedTerminalExit> {
        let (pi, gi, ti) = self.parked.iter().enumerate().find_map(|(pi, (_, rw))| {
            rw.worktrees.iter().enumerate().find_map(|(gi, group)| {
                (group.kind == crate::session::GroupKind::Terminal).then_some(())?;
                group.tabs.iter().enumerate().find_map(|(ti, tab)| {
                    tab.center
                        .pane_ids()
                        .contains(&pane_id)
                        .then_some((pi, gi, ti))
                })
            })
        })?;
        let (donor, rw) = self.parked.get_mut(pi)?;
        let donor = donor.clone();
        let name = rw.worktrees[gi].name.clone();
        let sole_pane = rw.worktrees[gi].tabs[ti].center.pane_ids().len() == 1;
        let tab_closed = sole_pane;
        let group_closed = sole_pane && rw.worktrees[gi].tabs.len() == 1;
        if group_closed {
            rw.worktrees.remove(gi);
            named_tab_state.on_group_closed(&name);
            if gi < rw.active {
                rw.active -= 1;
            }
            rw.active = rw.active.min(rw.worktrees.len().saturating_sub(1));
        } else if tab_closed {
            let group = &mut rw.worktrees[gi];
            group.tabs.remove(ti);
            // Keep focus on the same tab: a removal before it shifts it left.
            if ti < group.active_tab {
                group.active_tab -= 1;
            }
            named_tab_state.on_tab_closed(&name, ti);
            group.active_tab = group.active_tab.min(group.tabs.len().saturating_sub(1));
            group.renumber();
        } else {
            let tab = &mut rw.worktrees[gi].tabs[ti];
            tab.center.remove(pane_id);
            tab.after_pane_closed(pane_id);
        }
        let snapshot = crate::session::Session {
            id: donor.clone(),
            worktrees: rw.worktrees.clone(),
            active: rw.active,
        };
        if rw.worktrees.is_empty() {
            self.parked.remove(pi);
        }
        Some(ParkedTerminalExit {
            name,
            tab_index: ti,
            tab_closed,
            group_closed,
            snapshot,
        })
    }

    /// Park `rw` under `repo`, enforcing the configured limit. A limit of 0
    /// detaches the workspace's panes immediately (no pooling); an unset limit
    /// (`None`) keeps every entry (unbounded); otherwise the least-recently
    /// parked entries beyond the limit are evicted and their panes dropped from
    /// the table via `Panes::detach_pane` (daemon sessions survive; in-process
    /// PTYs die). Re-parking an already-present key replaces it in place (its
    /// live panes are the same ids, so they are not dropped).
    pub(crate) fn stash(&mut self, repo: String, mut rw: ResidentWorkspace, panes: &mut Panes) {
        // A workspace's remembered focus must be one of its WORKTREES. Terminals
        // share `session.worktrees` but are a global region of their own — the
        // registry isn't scoped to a repo and the group migrates between sessions
        // (`take_terminal_group`) — so a workspace parked while the user stood in
        // a terminal would replay that terminal on the way back in, which reads
        // as the switch "jumping to the terminals" instead of returning to the
        // project. Callers that know which worktree the user left step back onto
        // it first; this is the floor for the ones that don't.
        rw.active = rw.landing_index();
        // An emptied session after removing its active workspace has nothing
        // to park. Keeping it under "" would consume a pool slot and could
        // evict a real parked workspace.
        if repo.is_empty() && rw.worktrees.is_empty() {
            return;
        }
        if self.limit == Some(0) {
            for id in rw.pane_ids() {
                panes.detach_pane(id);
            }
            // A live reload can lower the cap to 0 while entries are parked:
            // "the next park trims down to the new cap" applies here too, or
            // those workspaces' panes would stay resident forever.
            while let Some((_, evicted)) = self.parked.pop_front() {
                for id in evicted.pane_ids() {
                    panes.detach_pane(id);
                }
            }
            return;
        }
        // Drop any stale entry for this key without reaping — the new snapshot
        // supersedes it and owns the same live panes.
        if let Some(idx) = self.parked.iter().position(|(k, _)| k == &repo) {
            self.parked.remove(idx);
        }
        self.parked.push_back((repo, rw));
        if let Some(limit) = self.limit {
            while self.parked.len() > limit {
                if let Some((_, evicted)) = self.parked.pop_front() {
                    for id in evicted.pane_ids() {
                        panes.detach_pane(id);
                    }
                }
            }
        }
    }
}

/// Move a freshly cold-resurrected workspace's pane ids onto a disjoint range
/// reserved past every live pane, so its persisted tree can't alias a live pane
/// of another resident workspace (the bleed the old reap-on-switch prevented).
/// `materialize_with_specs` then spawns real panes over these placeholders.
pub(crate) fn remap_cold_workspace_ids(session: &mut crate::session::Session, panes: &mut Panes) {
    for g in &mut session.worktrees {
        remap_group_ids(g, panes);
    }
}

/// Move ONE group's persisted pane ids onto a fresh disjoint range (the
/// per-group body of `remap_cold_workspace_ids`, shared with the cold
/// terminal restore in `handlers::sidebar_activate`).
///
/// All four id-keyed side maps travel with the tree. That is the whole point:
/// `pane_sessions` is what `materialize_with_specs` reads to warm-reattach a
/// live daemon session instead of forking a fresh shell, and `pane_scrollback`
/// is what repaints the tail when the reattach can't be had — leaving either
/// under the OLD key silently downgrades a restore into a blank new terminal.
pub(crate) fn remap_group_ids(g: &mut crate::session::WorktreeGroup, panes: &mut Panes) {
    for tab in &mut g.tabs {
        let mut uniq = tab.center.pane_ids();
        uniq.sort_unstable();
        uniq.dedup();
        if uniq.is_empty() {
            continue;
        }
        let base = panes.reserve_ids(uniq.len() as u32);
        let map: std::collections::HashMap<u32, u32> = uniq
            .iter()
            .enumerate()
            .map(|(i, &old)| (old, base + i as u32))
            .collect();

        tab.center
            .remap(&mut |id| map.get(&id).copied().unwrap_or(id));
        tab.focused_pane = map
            .get(&tab.focused_pane)
            .copied()
            .unwrap_or(tab.focused_pane);
        tab.remap_focus_history(&mut |id| map.get(&id).copied());
        tab.pane_cwds = std::mem::take(&mut tab.pane_cwds)
            .into_iter()
            .map(|(id, cwd)| (map.get(&id).copied().unwrap_or(id), cwd))
            .collect();
        tab.pane_cmds = std::mem::take(&mut tab.pane_cmds)
            .into_iter()
            .map(|(id, cmd)| (map.get(&id).copied().unwrap_or(id), cmd))
            .collect();
        tab.pane_sessions = std::mem::take(&mut tab.pane_sessions)
            .into_iter()
            .map(|(id, s)| (map.get(&id).copied().unwrap_or(id), s))
            .collect();
        // Scrollback is keyed by pane id too; without this remap the
        // persisted scrollback stays under the OLD id and is lost when the
        // resurrected pane reads it under its new id (data loss on the
        // cold-workspace id-collision-avoidance path).
        tab.pane_scrollback = std::mem::take(&mut tab.pane_scrollback)
            .into_iter()
            .map(|(id, s)| (map.get(&id).copied().unwrap_or(id), s))
            .collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct LoopNamedState {
        loading_state: crate::loading::track::LoadingTracker,
        loading_remote: std::collections::HashMap<(String, usize), bool>,
        loading_retired: std::collections::HashSet<(String, usize)>,
        materialize_inflight: std::collections::HashSet<(String, usize)>,
        materialize_failed: std::collections::HashSet<(String, usize)>,
        prewarm_inflight: std::collections::HashSet<(String, usize)>,
        prewarm_failed: std::collections::HashSet<(String, usize)>,
        halt_dismissed: std::collections::HashSet<(String, usize)>,
        creating_tabs: std::collections::HashSet<(String, usize)>,
    }

    impl LoopNamedState {
        fn scoped(&mut self) -> crate::handlers::tab_keys::NamedTabScopedState<'_> {
            crate::handlers::tab_keys::NamedTabScopedState {
                loading_state: &mut self.loading_state,
                loading_remote: &mut self.loading_remote,
                loading_retired: &mut self.loading_retired,
                materialize_inflight: &mut self.materialize_inflight,
                materialize_failed: &mut self.materialize_failed,
                prewarm_inflight: &mut self.prewarm_inflight,
                prewarm_failed: &mut self.prewarm_failed,
                halt_dismissed: &mut self.halt_dismissed,
                creating_tabs: &mut self.creating_tabs,
            }
        }
    }
    use crate::center::CenterTree;
    use crate::session::{GroupKind, WorktreeGroup};

    fn panes() -> Panes {
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        Panes::new(tx)
    }

    fn group(name: &str, kind: GroupKind, id: u32) -> WorktreeGroup {
        let mut group = WorktreeGroup::new(name, kind, "/repo");
        group.tabs[0].center = CenterTree::Leaf(id);
        group.tabs[0].focused_pane = id;
        group
    }

    #[test]
    fn identity_capture_is_rejected_after_a_same_epoch_rename() {
        let captured = group("app/old", GroupKind::Branch, 1);
        let mut renamed = captured.clone();
        renamed.name = "app/new".into();
        renamed.path = "/repo/new".into();
        assert_eq!(renamed.epoch, captured.epoch);
        assert!(!identity_capture_matches(&renamed, &captured));
        assert!(identity_capture_matches(&captured, &captured));
    }

    #[test]
    fn parked_terminal_names_include_registry_write_failures() {
        let mut pool = WorkspacePool::default();
        let mut p = panes();
        pool.stash(
            "repo".into(),
            ResidentWorkspace {
                worktrees: vec![group("prod", GroupKind::Terminal, 41)],
                active: 0,
            },
            &mut p,
        );
        assert_eq!(pool.resident_terminal_names().collect::<Vec<_>>(), ["prod"]);
    }

    #[test]
    fn removed_workspace_groups_are_pruned_from_parked_sessions() {
        let mut pool = WorkspacePool::default();
        let mut p = panes();
        pool.stash(
            "repo".into(),
            ResidentWorkspace {
                worktrees: vec![
                    group("lib/home", GroupKind::Home, 40),
                    group("app/home", GroupKind::Home, 41),
                    group("terminals/ops", GroupKind::Terminal, 42),
                ],
                active: 1,
            },
            &mut p,
        );

        let orphaned_sids = pool.retain_groups_for_removed_workspace("lib", &mut p);

        let names: Vec<_> = pool
            .resident_groups()
            .map(|group| group.name.as_str())
            .collect();
        assert_eq!(names, ["app/home", "terminals/ops"]);
        assert!(orphaned_sids.is_empty());
    }

    #[test]
    fn removed_workspace_groups_drop_their_parked_panes() {
        let mut pool = WorkspacePool::default();
        let mut p = panes();
        p.insert_test_pane(40);
        p.insert_test_pane(41);
        pool.stash(
            "repo".into(),
            ResidentWorkspace {
                worktrees: vec![
                    group("lib/home", GroupKind::Home, 40),
                    group("app/home", GroupKind::Home, 41),
                ],
                active: 0,
            },
            &mut p,
        );

        pool.retain_groups_for_removed_workspace("lib", &mut p);

        assert!(
            !p.table.contains_key(&40),
            "a pruned group's pane must not stay live and unreachable"
        );
        assert!(p.table.contains_key(&41));
        assert_eq!(pool.parked_pane_ids(), [41]);
    }

    #[test]
    fn removed_workspace_kills_live_daemon_pane_without_cached_session_id() {
        let mut pool = WorkspacePool::default();
        let mut p = panes();
        let live_id = p.insert_test_daemon_pane("announced-session".into());
        p.spawn_times.insert(live_id, std::time::Instant::now());
        let mut removed = group("lib/home", GroupKind::Home, live_id);
        removed.path = "/repo/lib".into();
        let mut cached = group("lib/other", GroupKind::Branch, 99);
        cached.path = "/repo/lib".into();
        cached.tabs[0].pane_sessions.insert(
            99,
            crate::session::ProviderSession {
                provider: "daemon".into(),
                id: "build-host-1".into(),
                session: "cached-only-session".into(),
            },
        );
        pool.stash(
            "repo".into(),
            ResidentWorkspace {
                worktrees: vec![removed, cached],
                active: 0,
            },
            &mut p,
        );

        let orphaned_sids = pool.retain_groups_for_removed_workspace("lib", &mut p);

        assert_eq!(orphaned_sids, ["announced-session", "cached-only-session"]);
        assert!(!p.table.contains_key(&live_id));
        assert!(!p.spawn_times.contains_key(&live_id));
    }

    #[test]
    fn successful_paths_prune_without_dropping_failed_workspace_groups() {
        let mut pool = WorkspacePool::default();
        let mut p = panes();
        p.insert_test_pane(40);
        p.insert_test_pane(41);
        let mut removed = group("lib/removed", GroupKind::Home, 40);
        removed.path = "/repo/removed".into();
        let mut refused = group("lib/refused", GroupKind::Branch, 41);
        refused.path = "/repo/refused".into();
        pool.stash(
            "repo".into(),
            ResidentWorkspace {
                worktrees: vec![removed, refused],
                active: 0,
            },
            &mut p,
        );

        pool.retain_removed_workspace_paths("lib", &["/repo/removed".into()], &mut p);

        let groups: Vec<_> = pool
            .resident_groups()
            .map(|group| group.name.as_str())
            .collect();
        assert_eq!(groups, ["lib/refused"]);
        assert!(!p.table.contains_key(&40));
        assert!(p.table.contains_key(&41));
    }

    #[test]
    fn removed_active_workspace_group_never_lands_on_a_terminal() {
        let mut pool = WorkspacePool::default();
        let mut p = panes();
        pool.stash(
            "repo".into(),
            ResidentWorkspace {
                worktrees: vec![
                    group("app/home", GroupKind::Home, 40),
                    group("lib/home", GroupKind::Home, 41),
                    group("ops", GroupKind::Terminal, 42),
                ],
                active: 1,
            },
            &mut p,
        );

        pool.retain_groups_for_removed_workspace("lib", &mut p);

        let rw = pool.take("repo").expect("still parked");
        assert_eq!(rw.worktrees[rw.active].name, "app/home");
    }

    #[test]
    fn exited_parked_terminal_tab_before_the_active_tab_keeps_focus() {
        let mut pool = WorkspacePool::default();
        let mut p = panes();
        let mut term = group("prod", GroupKind::Terminal, 41);
        for id in [42, 43, 44] {
            let mut tab = term.tabs[0].clone();
            tab.center = CenterTree::Leaf(id);
            tab.focused_pane = id;
            term.tabs.push(tab);
        }
        term.active_tab = 2;
        pool.stash(
            "repo".into(),
            ResidentWorkspace {
                worktrees: vec![group("home", GroupKind::Home, 40), term],
                active: 0,
            },
            &mut p,
        );

        let exit = pool
            .detach_exited_terminal_pane(41, &mut LoopNamedState::default().scoped())
            .expect("parked owner");
        assert!(exit.tab_closed && !exit.group_closed);

        let rw = pool.take("repo").expect("still parked");
        let term = &rw.worktrees[1];
        assert_eq!(
            term.tabs[term.active_tab].center.pane_ids(),
            [43],
            "focus must stay on the tab the user left, not its neighbour"
        );
    }

    #[test]
    fn lowering_the_limit_to_zero_reaps_already_parked_workspaces() {
        let mut pool = WorkspacePool::default();
        let mut p = panes();
        p.insert_test_pane(40);
        p.insert_test_pane(41);
        pool.set_limit(3);
        pool.stash(
            "a".into(),
            ResidentWorkspace {
                worktrees: vec![group("a/home", GroupKind::Home, 40)],
                active: 0,
            },
            &mut p,
        );
        pool.set_limit(0);
        pool.stash(
            "b".into(),
            ResidentWorkspace {
                worktrees: vec![group("b/home", GroupKind::Home, 41)],
                active: 0,
            },
            &mut p,
        );

        assert!(!pool.contains("a"), "the next park trims to the new cap");
        assert!(!p.table.contains_key(&40));
        assert!(!p.table.contains_key(&41));
    }

    #[test]
    fn exited_parked_terminal_is_removed_from_its_owner() {
        let mut pool = WorkspacePool::default();
        let mut p = panes();
        pool.stash(
            "repo".into(),
            ResidentWorkspace {
                worktrees: vec![
                    group("home", GroupKind::Home, 40),
                    group("prod", GroupKind::Terminal, 41),
                ],
                active: 0,
            },
            &mut p,
        );
        let mut state = LoopNamedState::default();
        let exit = pool
            .detach_exited_terminal_pane(41, &mut state.scoped())
            .expect("parked owner");
        assert_eq!(exit.name, "prod");
        assert!(exit.group_closed);
        assert_eq!(exit.snapshot.id, "repo");
        assert_eq!(exit.snapshot.worktrees.len(), 1);
        assert_eq!(exit.snapshot.worktrees[0].name, "home");
        assert!(pool.resident_terminal_names().next().is_none());
    }

    #[test]
    fn exited_parked_terminal_tab_keeps_focus_on_the_active_tab() {
        // Tabs [main, 2, 3] with "2" active; "main"'s shell exits while parked.
        let mut terminal = group("prod", GroupKind::Terminal, 41);
        terminal.tabs[0].title = "main".into();
        for (title, id) in [("2", 42), ("3", 43)] {
            let mut tab = crate::session::Tab::new(title);
            tab.center = CenterTree::Leaf(id);
            tab.focused_pane = id;
            terminal.tabs.push(tab);
        }
        terminal.active_tab = 1;
        let mut pool = WorkspacePool::default();
        let mut p = panes();
        pool.stash(
            "repo".into(),
            ResidentWorkspace {
                worktrees: vec![terminal],
                active: 0,
            },
            &mut p,
        );

        let exit = pool
            .detach_exited_terminal_pane(41, &mut LoopNamedState::default().scoped())
            .expect("parked owner");

        assert!(exit.tab_closed && !exit.group_closed);
        assert_eq!(exit.tab_index, 0);
        let prod = &exit.snapshot.worktrees[0];
        assert_eq!(
            prod.active_tab().map(|tab| tab.focused_pane),
            Some(42),
            "the previously active tab stays active"
        );
        let titles: Vec<_> = prod.tabs.iter().map(|tab| tab.title.as_str()).collect();
        assert_eq!(titles, ["1", "2"], "ordinal titles are renumbered");
    }

    #[test]
    fn exited_middle_tab_in_parked_terminal_renumbers_ordinal_titles() {
        let mut pool = WorkspacePool::default();
        let mut p = panes();
        let mut terminal = group("prod", GroupKind::Terminal, 41);
        for id in [42, 43] {
            let tab = terminal.add_tab();
            terminal.tabs[tab].center = CenterTree::Leaf(id);
            terminal.tabs[tab].focused_pane = id;
        }
        pool.stash(
            "repo".into(),
            ResidentWorkspace {
                worktrees: vec![group("home", GroupKind::Home, 40), terminal],
                active: 0,
            },
            &mut p,
        );

        let exit = pool
            .detach_exited_terminal_pane(42, &mut LoopNamedState::default().scoped())
            .expect("parked owner");

        let terminal = exit
            .snapshot
            .worktrees
            .iter()
            .find(|group| group.name == "prod")
            .expect("terminal remains parked");
        assert_eq!(
            terminal
                .tabs
                .iter()
                .map(|tab| tab.title.as_str())
                .collect::<Vec<_>>(),
            ["1", "2"]
        );
    }

    #[test]
    fn parked_terminal_exit_rekeys_closed_and_surviving_tab_marks() {
        let mut pool = WorkspacePool::default();
        let mut p = panes();
        let mut terminal = group("prod", GroupKind::Terminal, 41);
        terminal.add_tab();
        terminal.tabs[1].center = CenterTree::Leaf(42);
        terminal.tabs[1].focused_pane = 42;
        terminal.add_tab();
        terminal.tabs[2].center = CenterTree::Leaf(43);
        terminal.tabs[2].focused_pane = 43;
        pool.stash(
            "repo".into(),
            ResidentWorkspace {
                worktrees: vec![group("home", GroupKind::Home, 40), terminal],
                active: 0,
            },
            &mut p,
        );
        let mut state = LoopNamedState::default();
        state
            .materialize_inflight
            .extend([("prod".into(), 0), ("prod".into(), 2)]);
        state
            .prewarm_inflight
            .extend([("prod".into(), 0), ("prod".into(), 2)]);
        state.loading_state.set(
            ("prod".into(), 0),
            vec![crate::chrome::LoadStep::active("closed")],
        );
        state.loading_state.set(
            ("prod".into(), 2),
            vec![crate::chrome::LoadStep::active("survivor")],
        );

        let exit = pool
            .detach_exited_terminal_pane(41, &mut state.scoped())
            .expect("parked terminal owns pane");

        assert!(exit.tab_closed);
        assert!(!exit.group_closed);
        assert!(state.materialize_inflight.contains(&("prod".into(), 1)));
        assert!(!state.materialize_inflight.contains(&("prod".into(), 0)));
        assert!(state.prewarm_inflight.contains(&("prod".into(), 1)));
        assert!(!state.prewarm_inflight.contains(&("prod".into(), 0)));
        assert!(state.loading_state.get(&("prod".into(), 0)).is_none());
        assert_eq!(
            state
                .loading_state
                .get(&("prod".into(), 1))
                .map(|steps| steps[0].label.as_str()),
            Some("survivor")
        );
    }

    #[test]
    fn parked_worktree_pane_is_not_claimed_as_a_terminal() {
        let mut pool = WorkspacePool::default();
        let mut p = panes();
        pool.stash(
            "repo".into(),
            ResidentWorkspace {
                worktrees: vec![group("home", GroupKind::Home, 40)],
                active: 0,
            },
            &mut p,
        );
        let mut state = LoopNamedState::default();
        assert!(
            pool.detach_exited_terminal_pane(40, &mut state.scoped())
                .is_none()
        );
    }

    #[test]
    fn stash_never_parks_an_empty_unnamed_session() {
        let mut pool = WorkspacePool::default();
        let mut p = panes();

        pool.stash(
            String::new(),
            ResidentWorkspace {
                worktrees: Vec::new(),
                active: 0,
            },
            &mut p,
        );

        assert!(!pool.contains(""));
    }

    #[test]
    fn stash_of_an_empty_unnamed_session_never_evicts_a_parked_workspace() {
        let mut pool = WorkspacePool::default();
        pool.set_limit(1);
        let mut p = panes();

        pool.stash(
            "repo".into(),
            ResidentWorkspace {
                worktrees: vec![group("home", GroupKind::Home, 40)],
                active: 0,
            },
            &mut p,
        );
        pool.stash(
            String::new(),
            ResidentWorkspace {
                worktrees: Vec::new(),
                active: 0,
            },
            &mut p,
        );

        assert!(pool.contains("repo"));
    }
}
