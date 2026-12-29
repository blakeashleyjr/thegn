//! Per-worktree attention scoring on the hydration thread.
//!
//! Joins the signal sources the app already maintains — the activity FSM
//! snapshot, unread notifications, the PR / CI caches, and the merge queue —
//! into one [`thegn_core::attention::AttentionScore`] per worktree path,
//! plus a **hysteresis-stable** display order for the sidebar's Attention sort
//! (see [`thegn_core::attention::stable_order`]: only a tier or membership
//! change reorders; timestamp/cache churn never does). Runs at the end of
//! `collect_sidebar_status`, so it is off-loop and repaint-gated by the
//! status diff like every other sidebar signal.
//!
//! Staleness caveats, accepted for v1: the PR/CI caches are refreshed for the
//! *active* worktree only, so PR-derived tiers for background worktrees are
//! last-known-good; and the mid-creation `Loading` overlay is loop-side state
//! the hydration thread can't see (those rows briefly score as idle).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, OnceLock};

use thegn_core::attention::{
    self, ActivityKind, AttentionInputs, AttentionScore, AttentionTier, MqFacts, MqStatus, PrFacts,
    UnreadNote,
};
use thegn_core::notification::NotificationKind;
use thegn_core::store::{CacheStore, NotificationStore, WorkspaceStore, WorktreeAuxStore};

/// The previous hysteresis-stable order `(path, tier)` — the `glyph_cache()`
/// pattern: process-global so it survives across hydration passes.
fn order_memo() -> &'static Mutex<Vec<(String, AttentionTier)>> {
    static MEMO: OnceLock<Mutex<Vec<(String, AttentionTier)>>> = OnceLock::new();
    MEMO.get_or_init(|| Mutex::new(Vec::new()))
}

fn mq_facts(row: &thegn_core::db::MergeQueueRow) -> MqFacts {
    let status = MqStatus::parse(&row.status).unwrap_or_else(|| {
        tracing::debug!(
            target: "thegn::attention",
            worktree = %row.worktree,
            status = %row.status,
            "unknown merge-queue status scored as needs-human"
        );
        MqStatus::NeedsHuman
    });
    MqFacts {
        status,
        updated_at: row.updated_at,
    }
}

#[derive(Default)]
struct AttentionEdgeState {
    seeded: bool,
    since_by_session: HashMap<String, i64>,
}

fn attention_edge_memo() -> &'static Mutex<AttentionEdgeState> {
    static MEMO: OnceLock<Mutex<AttentionEdgeState>> = OnceLock::new();
    MEMO.get_or_init(|| Mutex::new(AttentionEdgeState::default()))
}

/// Return only live attention rows that represent a newly raised or changed
/// hand. The first snapshot establishes a baseline, and vanished sessions are
/// removed so a later re-raise is an edge again.
///
/// `None` is a failed read: it says nothing about which hands are up, so it
/// neither seeds nor clears the baseline (treating it as "no hands" would
/// re-announce every live hand on the next successful read).
fn attention_edges(
    state: &mut AttentionEdgeState,
    rows: Option<&[thegn_core::osc_attention::SessionAttention]>,
) -> Vec<thegn_core::osc_attention::SessionAttention> {
    let Some(rows) = rows else {
        return Vec::new();
    };
    let current: HashMap<String, i64> = rows
        .iter()
        .map(|row| (row.session.clone(), row.since))
        .collect();
    if !state.seeded {
        state.seeded = true;
        state.since_by_session = current;
        return Vec::new();
    }
    let edges = rows
        .iter()
        .filter(|row| state.since_by_session.get(&row.session) != Some(&row.since))
        .cloned()
        .collect();
    state.since_by_session = current;
    edges
}

fn read_attention_snapshot(
    db: &thegn_core::db::Db,
    state: &mut AttentionEdgeState,
) -> (
    Vec<thegn_core::osc_attention::SessionAttention>,
    Vec<thegn_core::osc_attention::SessionAttention>,
) {
    match db.list_session_attention() {
        Ok(rows) => {
            let edges = attention_edges(state, Some(&rows));
            (rows, edges)
        }
        Err(error) => {
            tracing::debug!(
                target: "thegn::attention",
                %error,
                "raised-hand lookup failed; edge baseline kept"
            );
            (Vec::new(), attention_edges(state, None))
        }
    }
}

fn route_attention_edges(edges: Vec<thegn_core::osc_attention::SessionAttention>) {
    let Some(notify) = crate::notify::global() else {
        return;
    };
    for row in edges {
        let message = if row.title.trim().is_empty() {
            row.body
        } else {
            format!("{}: {}", row.title.trim(), row.body)
        };
        // This is live state, not an inbox event: route transient channels only
        // and never insert a duplicate notification row.
        let kind = if is_turn_end_message(&message) {
            NotificationKind::AgentDone
        } else {
            NotificationKind::AgentAttention
        };
        crate::notify::route(
            &notify,
            kind.as_str(),
            &row.session,
            &message,
            &row.worktree_path,
        );
    }
}

/// The agent's ordinary turn-end notification is phrased like a request, but
/// it means the agent is idle and ready for another prompt. Explicit permission
/// and question wording remains a live input request.
fn is_turn_end_message(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("claude is waiting for your input")
        && !message.contains("permission")
        && !message.contains("approve")
        && !message.contains("question")
}

/// CI config + worktree locations the scorer needs to check a cached run's provider context.
pub(crate) struct CiReader<'a> {
    pub cfg: &'a thegn_core::config::CiConfig,
    pub locations: &'a thegn_core::remote::WorktreeLocations,
    /// Spawn-free current-branch observations, keyed by worktree path.
    pub branches:
        &'a std::collections::HashMap<String, crate::worktree_snapshot::BranchObservation>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct CachedCiSignals {
    failing: bool,
    running: bool,
    episode: attention::Episode,
    since: Option<i64>,
}

/// The repo root for a row's repo/branch CI key, without re-deriving it per
/// row: a local checkout (it has a `.git` entry) of registry repo `repo`
/// shares that repo's main worktree, resolved once per repo through `roots`.
/// Rows with no local checkout (remote, missing) or no registry repo resolve
/// individually, exactly as `ci_repo_root` does.
fn ci_key_repo_root(
    path: &str,
    repo: &str,
    roots: &mut HashMap<String, Option<std::path::PathBuf>>,
) -> std::path::PathBuf {
    let host_path = std::path::Path::new(path);
    let has_git = std::fs::symlink_metadata(host_path.join(".git")).is_ok();
    if !repo.is_empty() && !has_git && host_path.is_dir() {
        // A dormant checkout can be partially removed while its registry
        // branch and CI cache remain useful. Use the registered repo key
        // without rediscovering a main worktree from a `.git`-less path.
        return std::path::PathBuf::from(repo);
    }
    // A missing row path (remote or deleted checkout) keys itself.
    if !repo.is_empty() && has_git {
        let root = roots
            .entry(repo.to_string())
            .or_insert_with(|| thegn_core::repo::main_worktree(std::path::Path::new(repo)));
        if let Some(root) = root {
            return root.clone();
        }
    }
    crate::ci_refresh::ci_repo_root(host_path)
}

/// The newest run with a valid id decides. A cached failure counts as the
/// last-known-good signal; cached Running/Pending counts only while the
/// worktree's CI refresh is healthy, because a failing refresh has no live
/// result backing it.
fn cached_ci_signals(
    cache: Option<&thegn_core::ci::CiRunCache>,
    refresh_failing: bool,
) -> CachedCiSignals {
    let Some(latest) = newest_valid_ci_run(cache) else {
        return CachedCiSignals::default();
    };

    // Identity + honest start time for the run, so an acknowledgement is
    // released by the *next* run rather than by cache churn or a restart.
    // Prefer the provider's run id; fall back to the commit sha.
    let key = if latest.id.is_empty() {
        &latest.sha
    } else {
        &latest.id
    };
    CachedCiSignals {
        failing: latest.state.is_failure(),
        running: !refresh_failing
            && matches!(
                latest.state,
                thegn_core::ci::CiState::Running | thegn_core::ci::CiState::Pending
            ),
        episode: attention::episode_of(key),
        since: latest
            .started_at
            .as_deref()
            .and_then(thegn_core::ci::epoch_secs),
    }
}

/// The newest cached run (the cache is newest first) whose id passes
/// `validate_ci_id`. The attention signal and the sidebar CI badge both read
/// this one run, so they can never disagree.
fn newest_valid_ci_run(
    cache: Option<&thegn_core::ci::CiRunCache>,
) -> Option<&thegn_core::ci::CiRun> {
    cache.and_then(|cache| {
        cache
            .runs
            .iter()
            .find(|run| thegn_svc::ci::validate_ci_id(&run.id).is_ok())
    })
}

/// The sidebar `ci` detail badge for one worktree's cached CI runs. `Pass` and
/// `Fail` are last-known results and survive a failing refresh; `Running` and
/// `Pending` show only while the refresh is healthy, because a failing refresh
/// has no live result behind them. No cache, no valid run, or a cancelled or
/// skipped newest run is `None` (unknown, never a pass).
fn ci_badge(
    cache: Option<&thegn_core::ci::CiRunCache>,
    refresh_failing: bool,
) -> Option<crate::sidebar::CiBadge> {
    use crate::sidebar::CiBadge;
    use thegn_core::ci::CiState;
    match newest_valid_ci_run(cache)?.state {
        CiState::Pass => Some(CiBadge::Pass),
        CiState::Fail => Some(CiBadge::Fail),
        CiState::Running if !refresh_failing => Some(CiBadge::Running),
        CiState::Pending if !refresh_failing => Some(CiBadge::Pending),
        _ => None,
    }
}

/// Fold the issue-link rows (newest first, as `issue_link_worktrees` returns
/// them) into `path -> (newest id, total linked count)`, keeping only the
/// paths `keep` accepts. The first row seen for a path is its newest link.
fn linked_issues_by_path(
    links: Vec<(String, String)>,
    keep: impl Fn(&str) -> bool,
) -> BTreeMap<String, (String, usize)> {
    let mut out: BTreeMap<String, (String, usize)> = BTreeMap::new();
    for (issue_id, path) in links {
        if !keep(&path) {
            continue;
        }
        out.entry(path)
            .and_modify(|(_, count): &mut (String, usize)| *count = count.saturating_add(1))
            .or_insert((issue_id, 1_usize));
    }
    out
}

/// Compute `status.attention` / `attention_ranks` / `workspace_attention` for
/// every registered + live worktree. All inputs are cheap DB/snapshot reads;
/// the branching lives in `thegn_core::attention::score`.
pub(crate) fn collect_attention_with_ci(
    session: &crate::session::Session,
    db: &thegn_core::db::Db,
    status: &mut crate::sidebar::SidebarStatus,
    activity: &BTreeMap<String, thegn_core::activity::ActivityEntry>,
    ci: &CiReader<'_>,
) {
    collect_attention_inner(
        session,
        db,
        status,
        activity,
        Some(ci),
        thegn_core::util::now(),
    );
}

#[cfg(test)]
pub(crate) fn collect_attention(
    session: &crate::session::Session,
    db: &thegn_core::db::Db,
    status: &mut crate::sidebar::SidebarStatus,
) {
    let activity = thegn_core::activity::read_entries();
    collect_attention_inner(
        session,
        db,
        status,
        &activity,
        None,
        thegn_core::util::now(),
    );
}

fn collect_attention_inner(
    session: &crate::session::Session,
    db: &thegn_core::db::Db,
    status: &mut crate::sidebar::SidebarStatus,
    activity: &BTreeMap<String, thegn_core::activity::ActivityEntry>,
    ci: Option<&CiReader<'_>>,
    now: i64,
) {
    // Worktree universe: registered rows, overlaid with live session groups
    // (which may be unpersisted). `(is_home, position)` is the fresh-sort
    // tie-break inside a tier.
    struct Meta {
        slug: String,
        is_home: bool,
        position: i64,
        /// Owning repo root — the key the nag surfaces scope by. Empty when
        /// unresolvable.
        repo: String,
    }
    let mut meta: BTreeMap<String, Meta> = BTreeMap::new();
    for wt in db.worktrees().unwrap_or_default() {
        if wt.worktree.is_empty() {
            continue;
        }
        let slug = wt
            .tab_name
            .split_once('/')
            .map(|(s, _)| s.to_string())
            .unwrap_or_default();
        let is_home = crate::sidebar::is_home_tab(&slug, &wt.tab_name);
        meta.insert(
            wt.worktree.clone(),
            Meta {
                slug,
                is_home,
                position: wt.position,
                repo: wt.repo_root.clone(),
            },
        );
    }
    for (gi, g) in session.worktrees.iter().enumerate() {
        if g.path.is_empty() {
            continue;
        }
        let (slug, _) = crate::sidebar::split_tab(&g.name).unwrap_or_default();
        meta.entry(g.path.clone()).or_insert_with(|| Meta {
            slug,
            is_home: g.kind == crate::session::GroupKind::Home,
            position: gi as i64,
            // Session-only groups (freshly created, not yet persisted) aren't in
            // the registry, so resolve their repo the same way the registry rows
            // carry it. One lookup per unpersisted group — usually zero.
            repo: db.repo_root_for(&g.path).ok().flatten().unwrap_or_default(),
        });
    }
    // Per-worktree CI badge for the sidebar `ci` detail field, rebuilt every
    // scan from the same cached run the scorer reads below.
    status.ci_states.clear();
    // Per-worktree newest linked issue for the sidebar `issue` detail field,
    // rebuilt every scan from the local link table (no fetch).
    status.linked_issues.clear();
    if meta.is_empty() {
        return;
    }

    // Nag scope: the worktrees of the *active* worktree's repo. The nag surfaces
    // (`✋` badge, "Needs you" popup, `Alt a` ring) default to this so a sibling
    // repo's failing CI can't nag you in the repo you're working in — matching
    // what the notification inbox already does (`hydrate_feed::populate_notifications`).
    //
    // `None` means "scope nothing", from either the "show everything" toggle or
    // an unresolvable active repo — the latter **fails open** deliberately, so a
    // scoping bug can never *hide* a signal that needs the user. Resolving the
    // toggle here, at the one place the scope is computed, keeps the render-time
    // predicate (`handlers::attention::in_scope`) pure over the model; `g`
    // rehydrates, so the flip still takes effect immediately.
    //
    // Note `status.attention` / `workspace_attention` stay GLOBAL below: the
    // sidebar renders every workspace's rows with their own tier glyph, and the
    // rollup needs every worktree. Scoping is a property of the nag, not of the
    // score.
    //
    // A terminal tab has no path, so it cannot name a repo: scope to the
    // session's (= workspace's) first worktree instead of failing open — a
    // terminal click used to flip the ✋ chip from `2 +3` to `5` and back.
    status.repo_scope = if crate::panel::scope::system_all() {
        None
    } else {
        session
            .active_group()
            .filter(|g| !g.path.is_empty())
            .or_else(|| session.worktrees.iter().find(|g| !g.path.is_empty()))
            .and_then(|g| meta.get(&g.path))
            .map(|m| m.repo.clone())
            .filter(|r| !r.is_empty())
            .map(|active_repo| {
                meta.iter()
                    .filter(|(_, m)| m.repo == active_repo)
                    .map(|(p, _)| p.clone())
                    .collect()
            })
    };

    // Activity FSM snapshot, path-keyed with real state timestamps, supplied by
    // the caller so one hydration reads `activity.json` once.
    // Recency for the sidebar's `Live` sort: the last time each worktree was
    // busy (CPU or fresh output). Bucketed to 2s so sub-second poll jitter
    // between two co-active worktrees doesn't reorder them every hydration —
    // equal buckets fall through to the stable session-slot tie-break. Built
    // from the snapshot already in hand; no extra I/O, off the loop thread.
    status.activity_recency = activity
        .iter()
        .filter_map(|(path, e)| {
            e.last_active_at
                .map(|t| (path.clone(), (t / 2.0).floor() * 2.0))
        })
        .collect();

    // Unread notifications grouped by worktree (host-global rows have an empty
    // path and never mark a worktree).
    let mut unread: BTreeMap<String, Vec<UnreadNote>> = BTreeMap::new();
    for n in db.get_unread_notifications().unwrap_or_default() {
        if n.worktree_path.is_empty()
            || thegn_core::attention::note_is_stale(
                n.kind.as_str(),
                n.created_at_ms,
                now,
                thegn_core::attention::FAILURE_ATTENTION_TTL_SECS,
            )
        {
            continue;
        }
        let kind = if n.kind == NotificationKind::AgentAttention && is_turn_end_message(&n.message)
        {
            NotificationKind::AgentDone
        } else {
            n.kind
        };
        unread.entry(n.worktree_path).or_default().push(UnreadNote {
            kind,
            at: n.created_at_ms, // unix seconds despite the legacy name
        });
    }

    // Last-known-good PR facts per worktree, one table read.
    let mut pr: BTreeMap<String, PrFacts> = BTreeMap::new();
    for (worktree, json, _fetched_at) in db.list_pr_cache().unwrap_or_default() {
        if let Ok(mut st) = serde_json::from_str::<thegn_core::forge::model::PrStatus>(&json) {
            st.recompute_checks(); // `checks` is skip_deserializing
            if let Some(facts) = PrFacts::from_status(&st) {
                pr.insert(worktree, facts);
            }
        }
    }

    // Merge-queue entries (one row per worktree; `landed` scores as no signal).
    let mut mq: BTreeMap<String, MqFacts> = BTreeMap::new();
    for row in db.list_merge_queue().unwrap_or_default() {
        mq.insert(row.worktree.clone(), mq_facts(&row));
    }
    // Re-expose the raw statuses for the sidebar's per-worktree MQ chip (the
    // scorer folds them into tiers; the chip wants the status itself).
    status.mq = mq.iter().map(|(p, f)| (p.clone(), f.status)).collect();

    // Pipeline roster, one table read on this (off-loop) thread — the same
    // shape as the merge-queue read above. Two derivations, both pure:
    // the sidebar's stage tag, and the `waiting_human` rows that feed the
    // EXISTING blocked evidence (no new tier, no new notification kind).
    //
    // Deliberately NOT the board's feed: the board samples only while its tab
    // is live, and the sidebar tag must stay honest with the tab closed.
    let roster_read = db.list_dispatch_roster_window(
        thegn_core::db::Db::ROSTER_ACTIVE_LIMIT,
        thegn_core::db::Db::ROSTER_HISTORY_LIMIT,
    );
    let roster_read_succeeded = roster_read.is_ok();
    let (roster, truncated) = roster_read.unwrap_or_default();
    // Sidebar ownership cannot come from the bounded display roster: a live
    // pipeline worktree may have old/finished stage rows beyond its window.
    // This distinct DB read is unbounded and only returns durable pipeline
    // worktree paths; lane names still come from the roster when available.
    // Closed worktrees (directory gone) leave Pipelines; roster history stays in
    // the DB and is simply not shown (THE-2713).
    let pipeline_worktree_paths: Vec<String> = db
        .pipeline_worktree_paths()
        .unwrap_or_default()
        .into_iter()
        .filter(|path| std::path::Path::new(path).exists())
        .collect();
    static TRUNCATION_WARNED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    if truncated && !TRUNCATION_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        tracing::warn!(
            target: "thegn::pipeline",
            active_limit = thegn_core::db::Db::ROSTER_ACTIVE_LIMIT,
            history_limit = thegn_core::db::Db::ROSTER_HISTORY_LIMIT,
            "pipeline roster truncated; older finished lanes are hidden from the sidebar"
        );
    } else if roster_read_succeeded && !truncated {
        TRUNCATION_WARNED.store(false, std::sync::atomic::Ordering::Relaxed);
    }
    // Tell a shut board its roster moved — the only way a dispatch written by
    // another process reaches a tab that is hidden until a row exists. One hash
    // over rows already in memory; no extra I/O, no wake source.
    crate::monitor_pipeline::note_roster(&roster);
    status.pipeline_stages = crate::monitor_pipeline::stage_badges(&roster);
    // Third derivation on this hydration thread: roster rows provide lane
    // labels and the unbounded path read above keeps durable owners visible.
    // No extra DB open, spawned work, or wake source is introduced.
    status.pipeline_worktree_paths = pipeline_worktree_paths
        .iter()
        .map(|path| crate::sidebar_pipeline::path_identity(path))
        .collect();
    status.pipeline_lanes = crate::sidebar_pipeline::prune_missing_lanes(
        crate::sidebar_pipeline::lanes_with_persisted_paths(&roster, &pipeline_worktree_paths),
        |path| std::path::Path::new(path).exists(),
    );
    let stage_blocked = crate::monitor_pipeline::stage_blocked(&roster);

    // Live raised hands (OSC 9 / OSC 777), one small table read like the two
    // above. These used to arrive as unread `agent_attention` notification rows;
    // they are state now, so they clear when the user answers (THE-68).
    //
    // Folded with "keep the smaller `since`" rather than by relying on the
    // query's order: two sessions raising a hand in ONE worktree must report the
    // longest wait, which is what the tier's longest-waiting-first tie-break
    // then sorts on.
    let (attention_rows, attention_edges) = read_attention_snapshot(
        db,
        &mut attention_edge_memo()
            .lock()
            .unwrap_or_else(|error| error.into_inner()),
    );
    route_attention_edges(attention_edges);
    let mut raised: BTreeMap<String, i64> = BTreeMap::new();
    for a in attention_rows {
        if is_turn_end_message(&format!("{} {}", a.title, a.body)) {
            unread.entry(a.worktree_path).or_default().push(UnreadNote {
                kind: NotificationKind::AgentDone,
                at: a.since,
            });
        } else {
            raised
                .entry(a.worktree_path)
                .and_modify(|since| *since = (*since).min(a.since))
                .or_insert(a.since);
        }
    }

    // Score every worktree.
    let mut scores: BTreeMap<String, AttentionScore> = BTreeMap::new();
    let mut ci_states: BTreeMap<String, crate::sidebar::CiBadge> = BTreeMap::new();
    // Repo roots for the repo/branch CI key, resolved once per registry repo
    // rather than once (twice) per row.
    let mut repo_roots: HashMap<String, Option<std::path::PathBuf>> = HashMap::new();
    for (path, row) in &meta {
        let act = activity.get(path);
        let (activity_kind, activity_since) = match act.map(|e| e.state.as_str()) {
            Some("active") => (
                ActivityKind::Active,
                act.and_then(|e| e.busy_since).map(|s| s as i64),
            ),
            Some("waiting") => (
                ActivityKind::Waiting,
                act.and_then(|e| e.quiet_since).map(|s| s as i64),
            ),
            Some("read") => (
                ActivityKind::Read,
                act.and_then(|e| e.quiet_since).map(|s| s as i64),
            ),
            _ => (ActivityKind::None, None),
        };
        let branch = ci
            .and_then(|ci| ci.branches.get(path))
            .and_then(|branch| branch.branch());
        let ci_root = branch.map(|_| ci_key_repo_root(path, &row.repo, &mut repo_roots));
        // Latest cached CI run (newest first in the cache), last-known-good.
        let cache = match ci {
            Some(ci) => branch
                .and_then(|branch| {
                    crate::ci_refresh::get_ci_cache_entry_for_branch_in(
                        db,
                        std::path::Path::new(path),
                        ci_root.as_deref(),
                        branch,
                    )
                })
                .or_else(|| db.get_ci_cache_entry(path).ok().flatten())
                .and_then(|(json, cached_branch, _)| {
                    if ci
                        .branches
                        .get(path)
                        .and_then(|branch| branch.branch())
                        .is_some_and(|current| {
                            thegn_core::ci::foreign_cache_note(&cached_branch, current).is_some()
                        })
                    {
                        return None;
                    }
                    let loc = ci.locations.loc(std::path::Path::new(path));
                    let current = crate::ci_refresh::reader_cache_context(&loc, ci.cfg);
                    crate::ci_refresh::cached_runs_for_reader(&json, current.as_deref())
                        .ok()
                        .flatten()
                }),
            None => db
                .get_ci_cache(path)
                .ok()
                .flatten()
                .and_then(|(json, _)| thegn_core::ci::decode_run_cache(&json)),
        };
        let refresh_key = branch
            .zip(ci_root.as_deref())
            .map(|(branch, repo_root)| {
                crate::ci_refresh::repo_branch_ci_cache_key(repo_root, branch)
            })
            .unwrap_or_else(|| path.clone());
        let refresh_failing = crate::ci_refresh::note_for(&refresh_key).is_some();
        let ci_signals = cached_ci_signals(cache.as_ref(), refresh_failing);
        if let Some(badge) = ci_badge(cache.as_ref(), refresh_failing) {
            ci_states.insert(path.clone(), badge);
        }
        let ci_failing = ci_signals.failing;
        let ci_running = ci_signals.running;
        let ci_episode = ci_signals.episode;
        let ci_since = ci_signals.since;
        // A real agent is bound iff `status.agent` has a non-shell entry: the
        // map is already tool-filtered in `hydrate` (yazi/lazygit/… skipped via
        // `tool_command`), so only the `"shell"`/`"local"` default sentinels
        // remain to exclude here — via the shared predicate, since this list was
        // copy-pasted in three places and drifted between them.
        let has_agent = status
            .agent
            .get(path)
            .is_some_and(|a| thegn_core::activity::is_real_agent(a));
        // THE-89: the daemon-classified error state for this worktree, if
        // any of its sessions has emitted a harness failure banner that
        // has not been cleared. The cache is process-global: the in-process
        // actor writes directly, and a subscription bridge from the
        // compositor to the daemon's `events` feed populates the same map
        // for the cross-process case. An empty cache (the pre-THE-89
        // behaviour, or a process without a wired bridge) reports `false`
        // — exactly the old code's score.
        let agent_error_active = crate::daemon::agent_error_cache::worktree_has_error(path);
        let inputs = AttentionInputs {
            activity: activity_kind,
            activity_since,
            unread: unread.remove(path).unwrap_or_default(),
            pr: pr.get(path).copied(),
            ci_failing,
            ci_running,
            ci_episode,
            ci_since,
            merge_queue: mq.get(path).copied(),
            dirty: status.git.get(path).is_some_and(|g| g.dirty),
            has_agent,
            stage_blocked_since: stage_blocked.get(path).copied(),
            attention_signal_since: raised.get(path).copied(),
            agent_error_active,
        };
        scores.insert(path.clone(), attention::score(&inputs));
    }
    status.ci_states = ci_states;
    match db.issue_link_worktrees() {
        Ok(links) => {
            status.linked_issues = linked_issues_by_path(links, |path| meta.contains_key(path));
        }
        Err(error) => {
            tracing::debug!(
                target: "thegn::attention",
                %error,
                "issue link lookup failed; sidebar issue field left empty"
            );
        }
    }

    // Acknowledgements: an acked worktree is suppressed from the nag surfaces
    // (badge + "Needs you" popup) while its current score still matches the
    // acked `(reason, since, episode)`.
    //
    // This pass is READ-ONLY apart from unparseable rows. A non-match means only
    // "that signal isn't the winner *right now*" — not that the ack is stale —
    // and it happens routinely for two benign reasons:
    //
    //   * a transient cache dip. `ci_refresh` writes the CI cache on any `Ok`,
    //     including an empty run list, which blanks `ci_failing` for a pass.
    //   * being outranked. `score` reports only the most urgent signal, so an
    //     arriving `agent_attention` hides an acked CI failure until it's read.
    //
    // The old code deleted on any mismatch, and this runs on *every* hydration
    // pass (every refresh tick) — so one such pass destroyed the ack forever and
    // the signal re-nagged as soon as it resurfaced, most visibly across a
    // restart. Staleness is instead handled where it is actually knowable: the
    // UPSERT when the user acks a new episode, the `del_worktree` cascade,
    // `ack_expired` for identity-less acks, and the age sweep in `Db::open`.
    status.acked.clear();
    for row in db.list_attention_acks().unwrap_or_default() {
        let Ok(reason) =
            serde_json::from_str::<thegn_core::attention::AttentionReason>(&row.reason)
        else {
            // best-effort: an unparseable reason can never match, so prune it.
            let _ = db.delete_attention_ack(&row.worktree_path, Some(&row.reason));
            continue;
        };
        let ack = thegn_core::attention::AttentionAck {
            reason,
            since: row.since,
            episode: row.episode,
        };
        if attention::ack_expired(&ack, row.acked_at, now) {
            continue;
        }
        if scores
            .get(&row.worktree_path)
            .is_some_and(|s| s.is_acked_by(&ack))
        {
            status.acked.insert(row.worktree_path);
        }
    }

    // Fresh order: urgency, then home-first / persisted position / path within
    // equal urgency — then hysteresis against the previous order.
    let mut fresh: Vec<(String, AttentionScore)> =
        scores.iter().map(|(p, s)| (p.clone(), *s)).collect();
    fresh.sort_by(|(pa, sa), (pb, sb)| {
        let ma = &meta[pa];
        let mb = &meta[pb];
        (sa.sort_key(), !ma.is_home, ma.position, pa).cmp(&(
            sb.sort_key(),
            !mb.is_home,
            mb.position,
            pb,
        ))
    });
    let order = {
        let mut memo = order_memo().lock().unwrap();
        let order = attention::stable_order(&memo, &fresh);
        *memo = order.iter().map(|p| (p.clone(), scores[p].tier)).collect();
        order
    };
    status.attention_ranks = order
        .iter()
        .enumerate()
        .map(|(i, p)| (p.clone(), i as u32))
        .collect();

    // Workspace rollups: each slug's most urgent worktree.
    let mut by_slug: BTreeMap<String, Vec<AttentionScore>> = BTreeMap::new();
    for (path, score) in &scores {
        let slug = &meta[path].slug;
        if !slug.is_empty() {
            by_slug.entry(slug.clone()).or_default().push(*score);
        }
    }
    status.workspace_attention = by_slug
        .into_iter()
        .filter_map(|(slug, ss)| attention::rollup(ss.iter()).map(|r| (slug, r)))
        .collect();
    status.attention = scores;
}

/// The attention-relevant notification kinds — documents the mapping the core
/// scorer applies (everything else is ambient and never raises a tier).
#[allow(dead_code)]
pub(crate) const SCORED_KINDS: [NotificationKind; 6] = [
    NotificationKind::AgentAttention,
    NotificationKind::AgentFailed,
    NotificationKind::TestFailed,
    NotificationKind::ProcessFailed,
    NotificationKind::LogError,
    NotificationKind::AgentDone,
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{GroupKind, Session, WorktreeGroup};
    use thegn_core::store::{NotificationStore, WorkspaceStore};

    fn hand(session: &str, since: i64) -> thegn_core::osc_attention::SessionAttention {
        thegn_core::osc_attention::SessionAttention {
            session: session.into(),
            worktree_path: "/wt/hand".into(),
            title: "Need input".into(),
            body: "pick a branch".into(),
            since,
        }
    }

    fn failing_cache(context: &str) -> String {
        serde_json::to_string(&thegn_core::ci::CiRunCache {
            runs: vec![thegn_core::ci::CiRun {
                id: "101".into(),
                state: thegn_core::ci::CiState::Fail,
                started_at: Some("2026-06-25T10:00:00Z".into()),
                ..Default::default()
            }],
            context: context.into(),
            ..Default::default()
        })
        .unwrap()
    }

    #[test]
    fn stale_process_failed_does_not_need_you() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_worktree("app/fail", "/repo", "/wt/fail", "topic", None, None)
            .unwrap();
        db.put_notification("process_failed", "make", "failed", "/wt/fail")
            .unwrap();
        let session = session_with(&[("app/fail", "/wt/fail")]);
        let mut status = crate::sidebar::SidebarStatus::default();
        let now = thegn_core::util::now() + 8 * 24 * 3600;

        collect_attention_inner(
            &session,
            &db,
            &mut status,
            &thegn_core::activity::read_entries(),
            None,
            now,
        );

        assert_ne!(
            status.attention["/wt/fail"].tier,
            thegn_core::attention::AttentionTier::Failure,
            "an unread process failure older than seven days must not keep Needs-you active"
        );
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture: initialize an isolated Git repository"
    )]
    fn add_github_origin(repo: &std::path::Path) {
        let init = thegn_core::util::git_cmd(repo)
            .args(["init", "-q", "-b", "topic"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap();
        assert!(init.success());
        let remote = thegn_core::util::git_cmd(repo)
            .args(["remote", "add", "origin", "https://github.com/o/b.git"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap();
        assert!(remote.success());
    }

    #[test]
    fn foreign_context_ci_failure_raises_no_attention() {
        order_memo().lock().unwrap().clear();
        let repo = tempfile::tempdir().unwrap();
        add_github_origin(repo.path());
        let path = repo.path().to_str().unwrap();
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_worktree("app/c", "/repo", path, "topic", None, None)
            .unwrap();
        db.put_ci_cache(path, "topic", &failing_cache("github:github.com/o/a"))
            .unwrap();
        let locations = thegn_core::remote::WorktreeLocations::from_rows(&db.worktrees().unwrap());
        let cfg = thegn_core::config::CiConfig::default();
        let ci = CiReader {
            cfg: &cfg,
            locations: &locations,
            branches: &std::collections::HashMap::new(),
        };
        let session = session_with(&[("app/c", path)]);
        let mut status = crate::sidebar::SidebarStatus::default();

        collect_attention_with_ci(
            &session,
            &db,
            &mut status,
            &thegn_core::activity::read_entries(),
            &ci,
        );

        assert_ne!(
            status.attention[path].reason,
            thegn_core::attention::AttentionReason::CiFailed
        );
    }

    #[test]
    fn matching_context_ci_failure_still_raises_attention() {
        order_memo().lock().unwrap().clear();
        let repo = tempfile::tempdir().unwrap();
        add_github_origin(repo.path());
        let gh_bin = tempfile::tempdir().unwrap();
        let _gh = thegn_core::testenv::EnvGuard::fake_gh_account(gh_bin.path(), "41");
        let path = repo.path().to_str().unwrap();
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_worktree("app/c", "/repo", path, "topic", None, None)
            .unwrap();
        db.put_ci_cache(
            path,
            "topic",
            &failing_cache("github:github.com/o/b#account:41"),
        )
        .unwrap();
        let locations = thegn_core::remote::WorktreeLocations::from_rows(&db.worktrees().unwrap());
        let cfg = thegn_core::config::CiConfig::default();
        let ci = CiReader {
            cfg: &cfg,
            locations: &locations,
            branches: &std::collections::HashMap::new(),
        };
        let session = session_with(&[("app/c", path)]);
        let mut status = crate::sidebar::SidebarStatus::default();

        collect_attention_with_ci(
            &session,
            &db,
            &mut status,
            &thegn_core::activity::read_entries(),
            &ci,
        );

        assert_eq!(
            status.attention[path].reason,
            thegn_core::attention::AttentionReason::CiFailed
        );
    }

    #[test]
    fn unknown_context_withholds_cached_ci_attention() {
        order_memo().lock().unwrap().clear();
        let path = "/wt/none";
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_worktree("app/c", "/repo", path, "topic", None, None)
            .unwrap();
        db.put_ci_cache(path, "topic", &failing_cache("github:github.com/o/a"))
            .unwrap();
        let locations = thegn_core::remote::WorktreeLocations::from_rows(&db.worktrees().unwrap());
        let cfg = thegn_core::config::CiConfig::default();
        let ci = CiReader {
            cfg: &cfg,
            locations: &locations,
            branches: &std::collections::HashMap::new(),
        };
        let session = session_with(&[("app/c", path)]);
        let mut status = crate::sidebar::SidebarStatus::default();

        collect_attention_with_ci(
            &session,
            &db,
            &mut status,
            &thegn_core::activity::read_entries(),
            &ci,
        );

        // An unknown current provider context cannot vouch for cached rows.
        assert_ne!(
            status.attention[path].reason,
            thegn_core::attention::AttentionReason::CiFailed
        );
    }

    #[test]
    fn unknown_current_branch_keeps_cached_ci_attention() {
        order_memo().lock().unwrap().clear();
        let repo = tempfile::tempdir().unwrap();
        add_github_origin(repo.path());
        let gh_bin = tempfile::tempdir().unwrap();
        let _gh = thegn_core::testenv::EnvGuard::fake_gh_account(gh_bin.path(), "41");
        let path = repo.path().to_str().unwrap();
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_worktree("app/c", "/repo", path, "topic", None, None)
            .unwrap();
        db.put_ci_cache(
            path,
            "old-topic",
            &failing_cache("github:github.com/o/b#account:41"),
        )
        .unwrap();
        let locations = thegn_core::remote::WorktreeLocations::from_rows(&db.worktrees().unwrap());
        let cfg = thegn_core::config::CiConfig::default();
        let branches = std::collections::HashMap::from([(
            path.to_string(),
            crate::worktree_snapshot::BranchObservation::Detached,
        )]);
        let ci = CiReader {
            cfg: &cfg,
            locations: &locations,
            branches: &branches,
        };
        let session = session_with(&[("app/c", path)]);
        let mut status = crate::sidebar::SidebarStatus::default();

        collect_attention_with_ci(
            &session,
            &db,
            &mut status,
            &thegn_core::activity::read_entries(),
            &ci,
        );

        assert_eq!(
            status.attention[path].reason,
            thegn_core::attention::AttentionReason::CiFailed
        );
    }

    #[test]
    fn foreign_branch_ci_failure_raises_no_attention() {
        order_memo().lock().unwrap().clear();
        let path = "/wt/none";
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_worktree("app/c", "/repo", path, "topic", None, None)
            .unwrap();
        db.put_ci_cache(path, "old-topic", &failing_cache(""))
            .unwrap();
        let locations = thegn_core::remote::WorktreeLocations::from_rows(&db.worktrees().unwrap());
        let cfg = thegn_core::config::CiConfig::default();
        let branches = std::collections::HashMap::from([(
            path.to_string(),
            crate::worktree_snapshot::BranchObservation::Branch("topic".into()),
        )]);
        let ci = CiReader {
            cfg: &cfg,
            locations: &locations,
            branches: &branches,
        };
        let session = session_with(&[("app/c", path)]);
        let mut status = crate::sidebar::SidebarStatus::default();

        collect_attention_with_ci(
            &session,
            &db,
            &mut status,
            &thegn_core::activity::read_entries(),
            &ci,
        );

        assert_ne!(
            status.attention[path].reason,
            thegn_core::attention::AttentionReason::CiFailed
        );
    }

    #[test]
    fn empty_cached_branch_ci_failure_raises_no_attention() {
        order_memo().lock().unwrap().clear();
        let path = "/wt/none";
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_worktree("app/c", "/repo", path, "topic", None, None)
            .unwrap();
        db.put_ci_cache(path, "", &failing_cache("")).unwrap();
        let locations = thegn_core::remote::WorktreeLocations::from_rows(&db.worktrees().unwrap());
        let cfg = thegn_core::config::CiConfig::default();
        let branches = std::collections::HashMap::from([(
            path.to_string(),
            crate::worktree_snapshot::BranchObservation::Branch("topic".into()),
        )]);
        let ci = CiReader {
            cfg: &cfg,
            locations: &locations,
            branches: &branches,
        };
        let session = session_with(&[("app/c", path)]);
        let mut status = crate::sidebar::SidebarStatus::default();

        collect_attention_with_ci(
            &session,
            &db,
            &mut status,
            &thegn_core::activity::read_entries(),
            &ci,
        );

        assert_ne!(
            status.attention[path].reason,
            thegn_core::attention::AttentionReason::CiFailed
        );
    }

    #[test]
    fn matching_branch_ci_failure_still_raises_attention() {
        order_memo().lock().unwrap().clear();
        let repo = tempfile::tempdir().unwrap();
        add_github_origin(repo.path());
        let gh_bin = tempfile::tempdir().unwrap();
        let _gh = thegn_core::testenv::EnvGuard::fake_gh_account(gh_bin.path(), "41");
        let path = repo.path().to_str().unwrap();
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_worktree("app/c", "/repo", path, "topic", None, None)
            .unwrap();
        db.put_ci_cache(
            path,
            "topic",
            &failing_cache("github:github.com/o/b#account:41"),
        )
        .unwrap();
        let locations = thegn_core::remote::WorktreeLocations::from_rows(&db.worktrees().unwrap());
        let cfg = thegn_core::config::CiConfig::default();
        let branches = std::collections::HashMap::from([(
            path.to_string(),
            crate::worktree_snapshot::BranchObservation::Branch("topic".into()),
        )]);
        let ci = CiReader {
            cfg: &cfg,
            locations: &locations,
            branches: &branches,
        };
        let session = session_with(&[("app/c", path)]);
        let mut status = crate::sidebar::SidebarStatus::default();

        collect_attention_with_ci(
            &session,
            &db,
            &mut status,
            &thegn_core::activity::read_entries(),
            &ci,
        );

        assert_eq!(
            status.attention[path].reason,
            thegn_core::attention::AttentionReason::CiFailed
        );
    }

    #[test]
    fn attention_edges_seed_change_and_forget_sessions() {
        let mut state = AttentionEdgeState::default();
        assert!(attention_edges(&mut state, Some(&[hand("s1", 10)])).is_empty());
        assert!(attention_edges(&mut state, Some(&[hand("s1", 10)])).is_empty());
        assert_eq!(
            attention_edges(&mut state, Some(&[hand("s1", 11)])).len(),
            1
        );
        assert!(attention_edges(&mut state, Some(&[])).is_empty());
        assert_eq!(
            attention_edges(&mut state, Some(&[hand("s1", 12)])).len(),
            1
        );
    }

    /// A failed `list_session_attention` read used to be folded to "no hands"
    /// (`unwrap_or_default`), which forgot every live session — so the next
    /// successful read re-announced each one — and, before the first good
    /// read, seeded an empty baseline that announced every hand already up at
    /// startup.
    #[test]
    fn attention_edges_failed_read_keeps_the_baseline() {
        fn break_read(path: &std::path::Path) {
            rusqlite::Connection::open(path)
                .unwrap()
                .execute_batch("DROP TABLE session_attention")
                .unwrap();
        }

        fn restore_read(path: &std::path::Path) {
            rusqlite::Connection::open(path)
                .unwrap()
                .execute_batch(
                    "CREATE TABLE session_attention (
                        session TEXT PRIMARY KEY,
                        worktree_path TEXT NOT NULL,
                        title TEXT NOT NULL,
                        body TEXT NOT NULL,
                        since INTEGER NOT NULL
                    )",
                )
                .unwrap();
        }

        // A failed first read leaves the memo unseeded; the first real
        // snapshot establishes a quiet baseline.
        let cold_dir = tempfile::tempdir().unwrap();
        let cold_path = cold_dir.path().join("attention.sqlite");
        let cold_db = thegn_core::db::Db::open_at(&cold_path).unwrap();
        break_read(&cold_path);
        let mut cold = AttentionEdgeState::default();
        let (rows, edges) = read_attention_snapshot(&cold_db, &mut cold);
        assert!(rows.is_empty());
        assert!(edges.is_empty());
        restore_read(&cold_path);
        cold_db.put_session_attention(&hand("s1", 10)).unwrap();
        let (rows, edges) = read_attention_snapshot(&cold_db, &mut cold);
        assert_eq!(rows.len(), 1);
        assert!(
            edges.is_empty(),
            "the first successful snapshot is a baseline"
        );

        // A failed read between identical snapshots must preserve the memo
        // and avoid routing a duplicate edge after recovery.
        let warm_dir = tempfile::tempdir().unwrap();
        let warm_path = warm_dir.path().join("attention.sqlite");
        let warm_db = thegn_core::db::Db::open_at(&warm_path).unwrap();
        warm_db.put_session_attention(&hand("s1", 10)).unwrap();
        let mut warm = AttentionEdgeState::default();
        let (rows, edges) = read_attention_snapshot(&warm_db, &mut warm);
        assert_eq!(rows.len(), 1);
        assert!(edges.is_empty());
        break_read(&warm_path);
        let (rows, edges) = read_attention_snapshot(&warm_db, &mut warm);
        assert!(rows.is_empty());
        assert!(edges.is_empty());
        restore_read(&warm_path);
        warm_db.put_session_attention(&hand("s1", 10)).unwrap();
        let (rows, edges) = read_attention_snapshot(&warm_db, &mut warm);
        assert_eq!(rows.len(), 1);
        assert!(edges.is_empty(), "an unchanged hand must not re-notify");
    }

    fn session_with(paths: &[(&str, &str)]) -> Session {
        Session {
            id: "s".into(),
            worktrees: paths
                .iter()
                .map(|(name, path)| WorktreeGroup::new(*name, GroupKind::Home, *path))
                .collect(),
            active: 0,
        }
    }

    /// End-to-end over an in-memory DB: notifications / merge queue / PR cache
    /// raise the right tiers, ranks order by urgency, and rollups aggregate.
    #[test]
    fn scores_ranks_and_rollups_from_db_signals() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        // Three registered worktrees in one workspace, one in another.
        for (path, tab) in [
            ("/wt/idle", "app/idle"),
            ("/wt/blocked", "app/blocked"),
            ("/wt/failed", "app/failed"),
            ("/wt/other", "other/feat"),
        ] {
            let branch = tab.split('/').nth(1).unwrap();
            db.put_worktree(tab, "/repo", path, branch, None, None)
                .unwrap();
        }
        db.put_notification("agent_attention", "x", "needs you", "/wt/blocked")
            .unwrap();
        db.put_notification("test_failed", "y", "3 failed", "/wt/failed")
            .unwrap();
        // Host-global notifications never mark a worktree.
        db.put_notification("log_error", "log:thegn", "boom", "")
            .unwrap();

        let session = session_with(&[("app/idle", "/wt/idle")]);
        let mut status = crate::sidebar::SidebarStatus::default();
        // Reset the process-global memo so parallel tests can't leak an order in.
        order_memo().lock().unwrap().clear();
        collect_attention(&session, &db, &mut status);

        use thegn_core::attention::AttentionTier as T;
        assert_eq!(status.attention["/wt/blocked"].tier, T::Blocked);
        assert_eq!(status.attention["/wt/failed"].tier, T::Failure);
        assert_eq!(status.attention["/wt/idle"].tier, T::Idle);

        // Ranks: blocked < failed < idle.
        let r = &status.attention_ranks;
        assert!(r["/wt/blocked"] < r["/wt/failed"]);
        assert!(r["/wt/failed"] < r["/wt/idle"]);

        // Workspace rollup takes the most urgent child.
        assert_eq!(status.workspace_attention["app"].tier, T::Blocked);

        // Hysteresis: a second pass with unchanged tiers keeps the order.
        let ranks_before = status.attention_ranks.clone();
        let mut status2 = crate::sidebar::SidebarStatus::default();
        collect_attention(&session, &db, &mut status2);
        assert_eq!(status2.attention_ranks, ranks_before);
    }

    #[test]
    fn turn_end_notifications_score_as_finished_and_live_hands_are_classified() {
        use thegn_core::attention::{AttentionReason as R, AttentionTier as T};
        use thegn_core::osc_attention::SessionAttention;

        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_worktree("app/end", "/repo", "/wt/end", "end", None, None)
            .unwrap();
        db.put_worktree("app/osc", "/repo", "/wt/osc", "osc", None, None)
            .unwrap();
        db.put_worktree("app/ask", "/repo", "/wt/ask", "ask", None, None)
            .unwrap();
        db.put_worktree("app/exit", "/repo", "/wt/exit", "exit", None, None)
            .unwrap();
        db.put_notification(
            "agent_attention",
            "inbox",
            "Claude is waiting for your input",
            "/wt/end",
        )
        .unwrap();
        db.put_notification(
            "process_exited",
            "pty-drain",
            "agent process exited",
            "/wt/exit",
        )
        .unwrap();
        db.put_notification(
            "agent_attention",
            "permission",
            "Claude is waiting for your input to approve this permission request",
            "/wt/ask",
        )
        .unwrap();
        db.put_session_attention(&SessionAttention {
            session: "session-osc".into(),
            worktree_path: "/wt/osc".into(),
            title: "Claude is waiting for your input".into(),
            body: "Claude is waiting for your input".into(),
            since: 1_800_000_000,
        })
        .unwrap();

        let session = session_with(&[
            ("app/end", "/wt/end"),
            ("app/osc", "/wt/osc"),
            ("app/ask", "/wt/ask"),
            ("app/exit", "/wt/exit"),
        ]);
        let mut status = crate::sidebar::SidebarStatus::default();
        order_memo().lock().unwrap().clear();
        collect_attention(&session, &db, &mut status);

        for path in ["/wt/end", "/wt/osc"] {
            assert_eq!(
                (status.attention[path].tier, status.attention[path].reason),
                (T::Waiting, R::AgentDone),
                "turn-end traffic on {path} is finished work, not a request"
            );
        }
        assert_eq!(
            (
                status.attention["/wt/ask"].tier,
                status.attention["/wt/ask"].reason
            ),
            (T::Blocked, R::AgentNeedsInput),
            "a permission request remains an input signal"
        );
        assert_ne!(
            status.attention["/wt/exit"].reason,
            R::AgentDone,
            "a process exit is not an agent turn-end prompt"
        );
        assert!(is_turn_end_message("Claude is waiting for your input"));
        assert!(!is_turn_end_message("Claude needs permission to run this"));
        assert!(!is_turn_end_message(
            "Claude has a question about the change"
        ));
    }

    /// THE-68 wiring: a `session_attention` row — with NO notification row
    /// anywhere — is what raises the worktree now, and two hands in one
    /// worktree report the LONGEST wait (the fold keeps the smaller `since`).
    #[test]
    fn a_raised_hand_row_blocks_the_worktree_and_folds_to_the_oldest() {
        use thegn_core::osc_attention::SessionAttention;
        use thegn_core::store::NotificationStore as _;

        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_worktree("app/hand", "/repo", "/wt/hand", "hand", None, None)
            .unwrap();
        let hand = |session: &str, since: i64| SessionAttention {
            session: session.into(),
            worktree_path: "/wt/hand".into(),
            title: String::new(),
            body: "pick a branch".into(),
            since,
        };
        // Newest inserted first, so passing this cannot depend on row order.
        db.put_session_attention(&hand("s2", 900)).unwrap();
        db.put_session_attention(&hand("s1", 100)).unwrap();

        let session = session_with(&[("app/hand", "/wt/hand")]);
        let mut status = crate::sidebar::SidebarStatus::default();
        order_memo().lock().unwrap().clear();
        collect_attention(&session, &db, &mut status);

        use thegn_core::attention::{AttentionReason as R, AttentionTier as T};
        let sc = status.attention["/wt/hand"];
        assert_eq!((sc.tier, sc.reason), (T::Blocked, R::AgentNeedsInput));
        assert_eq!(sc.since, Some(100), "the longest-waiting hand wins");
        assert!(sc.needs_user());

        // Lowering both hands is the whole clear: no inbox row survives to
        // keep the worktree blocked, which is the bug THE-68 reported.
        db.clear_session_attention_for_worktree("/wt/hand").unwrap();
        let mut cleared = crate::sidebar::SidebarStatus::default();
        collect_attention(&session, &db, &mut cleared);
        assert!(!status_needs_user(&cleared, "/wt/hand"));
    }

    /// A daemon error state is projected into the worktree's Failure score.
    #[test]
    fn agent_error_active() {
        crate::daemon::agent_error_cache::clear_all();
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_worktree("app/error", "/repo", "/wt/error", "error", None, None)
            .unwrap();
        crate::daemon::agent_error_cache::set("session-error", Some("/wt/error".into()), true);

        let session = session_with(&[("app/error", "/wt/error")]);
        let mut status = crate::sidebar::SidebarStatus::default();
        order_memo().lock().unwrap().clear();
        collect_attention(&session, &db, &mut status);

        let score = status.attention.get("/wt/error").expect("score exists");
        assert_eq!(score.tier, thegn_core::attention::AttentionTier::Failure);
        assert_eq!(
            score.reason,
            thegn_core::attention::AttentionReason::AgentFailed
        );
        crate::daemon::agent_error_cache::clear_all();
    }

    fn status_needs_user(status: &crate::sidebar::SidebarStatus, path: &str) -> bool {
        status.attention.get(path).is_some_and(|s| s.needs_user())
    }

    #[test]
    fn ack_suppresses_matching_score_and_a_new_episode_refires() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_worktree("app/f", "/repo", "/wt/f", "f", None, None)
            .unwrap();
        db.put_notification("test_failed", "y", "3 failed", "/wt/f")
            .unwrap();
        let session = session_with(&[("app/f", "/wt/f")]);
        let mut status = crate::sidebar::SidebarStatus::default();
        order_memo().lock().unwrap().clear();
        collect_attention(&session, &db, &mut status);
        let sc = status.attention["/wt/f"];
        assert!(sc.needs_user());
        assert!(status.acked.is_empty(), "no acks yet");

        // Ack the exact showing (reason, since, episode) → suppressed next pass.
        let reason = serde_json::to_string(&sc.reason).unwrap();
        db.put_attention_ack("/wt/f", &reason, sc.since, sc.episode)
            .unwrap();
        let mut status2 = crate::sidebar::SidebarStatus::default();
        collect_attention(&session, &db, &mut status2);
        assert!(status2.acked.contains("/wt/f"), "matching ack suppresses");

        // A new episode (advanced `since`) no longer matches, so the signal
        // re-fires. The row itself SURVIVES: this pass is read-only, because a
        // non-match can also just mean "not the winner right now" and deleting on
        // it destroyed acks that were still good.
        db.put_attention_ack("/wt/f", &reason, Some(sc.since.unwrap_or(0) + 1), 0)
            .unwrap();
        let mut status3 = crate::sidebar::SidebarStatus::default();
        collect_attention(&session, &db, &mut status3);
        assert!(
            !status3.acked.contains("/wt/f"),
            "a new episode does not suppress"
        );
        assert_eq!(
            db.list_attention_acks().unwrap().len(),
            1,
            "the ack row is not garbage-collected by a read pass"
        );
    }

    /// The direct repro of "it came back after I cleared it": a CI failure is
    /// derived from the run cache, and `ci_refresh` writes that cache on any
    /// `Ok` — *including an empty run list*. That blanks the signal for a pass.
    /// The old code deleted the ack on any non-match, so one such pass destroyed
    /// it and the failure re-nagged the moment it reappeared.
    #[test]
    fn ack_survives_a_transient_score_dip() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_worktree("app/c", "/repo", "/wt/c", "c", None, None)
            .unwrap();
        let failing = serde_json::to_string(&vec![thegn_core::ci::CiRun {
            id: "101".into(),
            state: thegn_core::ci::CiState::Fail,
            started_at: Some("2026-06-25T10:00:00Z".into()),
            ..Default::default()
        }])
        .unwrap();
        db.put_ci_cache("/wt/c", "c", &failing).unwrap();

        let session = session_with(&[("app/c", "/wt/c")]);
        let mut status = crate::sidebar::SidebarStatus::default();
        order_memo().lock().unwrap().clear();
        collect_attention(&session, &db, &mut status);
        let sc = status.attention["/wt/c"];
        assert_eq!(sc.reason, thegn_core::attention::AttentionReason::CiFailed);
        assert_ne!(sc.episode, 0, "the run id gives the failure an identity");

        // The user quiets it.
        let reason = serde_json::to_string(&sc.reason).unwrap();
        db.put_attention_ack("/wt/c", &reason, sc.since, sc.episode)
            .unwrap();
        let mut acked = crate::sidebar::SidebarStatus::default();
        collect_attention(&session, &db, &mut acked);
        assert!(acked.acked.contains("/wt/c"));

        // A refresh returns an empty run list: the signal vanishes for a pass.
        db.put_ci_cache("/wt/c", "c", "[]").unwrap();
        let mut dipped = crate::sidebar::SidebarStatus::default();
        collect_attention(&session, &db, &mut dipped);
        assert_eq!(
            db.list_attention_acks().unwrap().len(),
            1,
            "a transient dip must not destroy the ack"
        );
        assert!(!dipped.acked.contains("/wt/c"), "nothing to suppress");

        // The same failing run comes back → still quiet.
        db.put_ci_cache("/wt/c", "c", &failing).unwrap();
        let mut back = crate::sidebar::SidebarStatus::default();
        collect_attention(&session, &db, &mut back);
        assert!(
            back.acked.contains("/wt/c"),
            "the same run must stay acknowledged across the dip"
        );

        // A genuinely NEW run is a new episode and does re-nag.
        let next_run = serde_json::to_string(&vec![thegn_core::ci::CiRun {
            id: "102".into(),
            state: thegn_core::ci::CiState::Fail,
            started_at: Some("2026-06-25T11:00:00Z".into()),
            ..Default::default()
        }])
        .unwrap();
        db.put_ci_cache("/wt/c", "c", &next_run).unwrap();
        let mut fresh = crate::sidebar::SidebarStatus::default();
        collect_attention(&session, &db, &mut fresh);
        assert!(!fresh.acked.contains("/wt/c"), "a new run re-nags");
    }

    /// `score` reports only the most urgent signal, so an arriving
    /// `agent_attention` hides an acked CI failure until it is read. That is not
    /// staleness — and with the composite `(worktree, reason)` key the two acks
    /// coexist instead of overwriting each other.
    #[test]
    fn ack_survives_being_outranked_by_a_higher_tier_signal() {
        use thegn_core::attention::AttentionReason as R;
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_worktree("app/o", "/repo", "/wt/o", "o", None, None)
            .unwrap();
        let failing = serde_json::to_string(&vec![thegn_core::ci::CiRun {
            id: "101".into(),
            state: thegn_core::ci::CiState::Fail,
            ..Default::default()
        }])
        .unwrap();
        db.put_ci_cache("/wt/o", "o", &failing).unwrap();
        let session = session_with(&[("app/o", "/wt/o")]);
        let mut status = crate::sidebar::SidebarStatus::default();
        order_memo().lock().unwrap().clear();
        collect_attention(&session, &db, &mut status);
        let ci = status.attention["/wt/o"];
        assert_eq!(ci.reason, R::CiFailed);
        db.put_attention_ack(
            "/wt/o",
            &serde_json::to_string(&ci.reason).unwrap(),
            ci.since,
            ci.episode,
        )
        .unwrap();

        // A Blocked-tier notification arrives and outranks the failure.
        let nid = db
            .put_notification("agent_attention", "x", "needs you", "/wt/o")
            .unwrap();
        let mut outranked = crate::sidebar::SidebarStatus::default();
        collect_attention(&session, &db, &mut outranked);
        assert_eq!(outranked.attention["/wt/o"].reason, R::AgentNeedsInput);
        assert!(!outranked.acked.contains("/wt/o"), "the new signal nags");
        assert_eq!(
            db.list_attention_acks().unwrap().len(),
            1,
            "the CI ack must survive being outranked"
        );

        // Ack that one too — both coexist under the composite key.
        let blocked = outranked.attention["/wt/o"];
        db.put_attention_ack(
            "/wt/o",
            &serde_json::to_string(&blocked.reason).unwrap(),
            blocked.since,
            blocked.episode,
        )
        .unwrap();
        assert_eq!(db.list_attention_acks().unwrap().len(), 2);

        // Reading the notification uncovers the CI failure again — still quiet.
        db.mark_notification_read(nid).unwrap();
        let mut uncovered = crate::sidebar::SidebarStatus::default();
        collect_attention(&session, &db, &mut uncovered);
        assert_eq!(uncovered.attention["/wt/o"].reason, R::CiFailed);
        assert!(
            uncovered.acked.contains("/wt/o"),
            "the CI ack still applies once the blocker clears"
        );
    }

    #[test]
    fn repo_scope_is_the_active_worktrees_repo_and_none_when_unresolved() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        for (tab, repo, path) in [
            ("app/a", "/repo/app", "/wt/a"),
            ("app/b", "/repo/app", "/wt/b"),
            ("other/c", "/repo/other", "/wt/c"),
        ] {
            let branch = tab.split('/').nth(1).unwrap();
            db.put_worktree(tab, repo, path, branch, None, None)
                .unwrap();
        }
        let session = session_with(&[("app/a", "/wt/a")]);
        let mut status = crate::sidebar::SidebarStatus::default();
        order_memo().lock().unwrap().clear();
        collect_attention(&session, &db, &mut status);
        let scope = status.repo_scope.expect("active repo resolves");
        assert!(scope.contains("/wt/a") && scope.contains("/wt/b"));
        assert!(!scope.contains("/wt/c"), "a sibling repo is out of scope");

        // Every worktree is still SCORED — scoping is a property of the nag, not
        // of the score, so the sidebar keeps rendering other repos' rows.
        assert!(status.attention.contains_key("/wt/c"));

        // Unresolvable active repo → fail open (scope nothing) rather than risk
        // hiding a signal that needs the user.
        let orphan = session_with(&[("ghost/z", "/wt/ghost")]);
        let mut s2 = crate::sidebar::SidebarStatus::default();
        collect_attention(&orphan, &db, &mut s2);
        assert!(s2.repo_scope.is_none());

        // A terminal tab (path-less group) must NOT fail open: it scopes to the
        // session's repo, so clicking a terminal doesn't flip the ✋ chip from
        // `2 +3` to `5` and back.
        let mut with_term = session_with(&[("app/a", "/wt/a")]);
        with_term.worktrees.push(WorktreeGroup::terminal("prod"));
        with_term.active = 1;
        let mut s3 = crate::sidebar::SidebarStatus::default();
        collect_attention(&with_term, &db, &mut s3);
        let scope = s3
            .repo_scope
            .expect("terminal scopes to the session's repo");
        assert!(scope.contains("/wt/a") && !scope.contains("/wt/c"));
    }

    #[test]
    fn merge_queue_row_scores_when_parseable() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_worktree("app/q", "/repo", "/wt/q", "q", None, None)
            .unwrap();
        // Insert a queue row via the aux store.
        db.enqueue_merge("/wt/q", "q", "main").unwrap();
        db.update_merge_status("/wt/q", "needs_human", None, None, Some("conflict"))
            .unwrap();
        let session = session_with(&[("app/q", "/wt/q")]);
        let mut status = crate::sidebar::SidebarStatus::default();
        order_memo().lock().unwrap().clear();
        collect_attention(&session, &db, &mut status);
        assert_eq!(
            status.attention["/wt/q"].tier,
            thegn_core::attention::AttentionTier::Blocked
        );
        assert!(status.attention["/wt/q"].needs_user());
    }

    #[test]
    fn mq_unknown_status_row_is_flagged_not_dropped() {
        let row = thegn_core::db::MergeQueueRow {
            worktree: "/wt/future".into(),
            branch: "feat".into(),
            target_branch: "main".into(),
            status: "future_status".into(),
            queued_at: 1,
            updated_at: 2,
            result_oid: None,
            conflict_paths: None,
            error_detail: None,
            location: String::new(),
            agent_attempts: 0,
            isolated: false,
        };
        let facts = mq_facts(&row);
        assert_eq!(facts.status, MqStatus::NeedsHuman);
        assert_eq!(facts.updated_at, 2);
    }

    #[test]
    fn attention_home_tiebreak_uses_tab_identity_and_session_kind() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        // The ordinary worktree is on a branch literally named `home`; its
        // escaped tab is not the workspace's home identity. The actual home
        // checkout is on main, but keeps the canonical home tab.
        db.put_worktree("app/home~", "/repo", "/wt/branch-home", "home", None, None)
            .unwrap();
        db.put_worktree("app/home", "/repo", "/wt/home", "main", None, None)
            .unwrap();
        let mut status = crate::sidebar::SidebarStatus::default();
        order_memo().lock().unwrap().clear();
        collect_attention(&session_with(&[]), &db, &mut status);
        assert!(status.attention_ranks["/wt/home"] < status.attention_ranks["/wt/branch-home"]);

        // A session-only Home group has authoritative kind even when the
        // branch-shaped part of its name is not `home`.
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_worktree(
            "app/ordinary",
            "/repo",
            "/wt/a-ordinary",
            "ordinary",
            None,
            None,
        )
        .unwrap();
        let session = Session {
            id: "s".into(),
            worktrees: vec![WorktreeGroup::new(
                "app/session-branch-name",
                GroupKind::Home,
                "/wt/z-session-home",
            )],
            active: 0,
        };
        let mut status = crate::sidebar::SidebarStatus::default();
        order_memo().lock().unwrap().clear();
        collect_attention(&session, &db, &mut status);
        assert!(
            status.attention_ranks["/wt/z-session-home"] < status.attention_ranks["/wt/a-ordinary"]
        );
    }

    #[test]
    fn capped_history_keeps_an_old_waiting_human_stage_visible() {
        use thegn_core::issue::{AgentDispatchStatus as S, NewDispatch};

        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_worktree("app/blocked", "/repo", "/wt/blocked", "blocked", None, None)
            .unwrap();
        let waiting = db
            .put_agent_dispatch(NewDispatch {
                issue_id: "THE-259",
                worktree_path: "/wt/blocked",
                agent_name: "codex",
                stage: Some("review"),
                parent_id: None,
                session_id: None,
                artifact_path: None,
                chunk_path: None,
            })
            .unwrap();
        db.update_dispatch_status(waiting, S::WaitingHuman).unwrap();
        for _ in 0..thegn_core::db::Db::ROSTER_HISTORY_LIMIT + 5 {
            let id = db
                .put_agent_dispatch(NewDispatch {
                    issue_id: "THE-259",
                    worktree_path: "/wt/finished",
                    agent_name: "codex",
                    stage: Some("code"),
                    parent_id: None,
                    session_id: None,
                    artifact_path: None,
                    chunk_path: None,
                })
                .unwrap();
            db.update_dispatch_status(id, S::Done).unwrap();
        }
        let (window, truncated) = db
            .list_dispatch_roster_window(
                thegn_core::db::Db::ROSTER_ACTIVE_LIMIT,
                thegn_core::db::Db::ROSTER_HISTORY_LIMIT,
            )
            .unwrap();
        assert!(truncated);
        assert_eq!(window.len(), thegn_core::db::Db::ROSTER_HISTORY_LIMIT + 1);
        assert!(window.iter().any(|row| row.id == waiting));

        let session = session_with(&[("app/blocked", "/wt/blocked")]);
        let mut status = crate::sidebar::SidebarStatus::default();
        order_memo().lock().unwrap().clear();
        collect_attention(&session, &db, &mut status);

        assert_eq!(
            status
                .pipeline_stages
                .get("/wt/blocked")
                .map(String::as_str),
            Some("review")
        );
        assert_eq!(
            status.attention["/wt/blocked"].reason,
            thegn_core::attention::AttentionReason::AgentNeedsInput
        );
    }

    fn cached_ci_run(state: thegn_core::ci::CiState) -> thegn_core::ci::CiRunCache {
        thegn_core::ci::CiRunCache {
            runs: vec![thegn_core::ci::CiRun {
                id: "101".into(),
                state,
                started_at: Some("2026-06-25T10:00:00Z".into()),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn cached_ci_running_is_live_while_refresh_is_healthy() {
        let signals = cached_ci_signals(
            Some(&cached_ci_run(thegn_core::ci::CiState::Running)),
            false,
        );

        assert!(signals.running);
    }

    #[test]
    fn cached_ci_running_is_not_live_when_refresh_is_failing() {
        for state in [
            thegn_core::ci::CiState::Running,
            thegn_core::ci::CiState::Pending,
        ] {
            let signals = cached_ci_signals(Some(&cached_ci_run(state)), true);

            assert!(!signals.running);
            assert!(!signals.failing);
            assert_eq!(signals.episode, thegn_core::attention::episode_of("101"));
        }
    }

    #[test]
    fn cached_ci_failure_still_scores_when_refresh_is_failing() {
        let signals = cached_ci_signals(Some(&cached_ci_run(thegn_core::ci::CiState::Fail)), true);

        assert!(signals.failing);
        assert_eq!(
            signals.since,
            thegn_core::ci::epoch_secs("2026-06-25T10:00:00Z")
        );
    }

    #[test]
    fn cached_ci_signals_skip_invalid_ids_and_empty_cache() {
        assert_eq!(cached_ci_signals(None, false), CachedCiSignals::default());

        let cache = thegn_core::ci::CiRunCache {
            runs: vec![
                thegn_core::ci::CiRun {
                    id: "1 ".into(),
                    state: thegn_core::ci::CiState::Fail,
                    ..Default::default()
                },
                thegn_core::ci::CiRun {
                    id: "102".into(),
                    state: thegn_core::ci::CiState::Running,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let signals = cached_ci_signals(Some(&cache), false);

        assert!(signals.running);
        assert!(!signals.failing);
        assert_eq!(signals.episode, thegn_core::attention::episode_of("102"));
    }

    #[test]
    fn ci_badge_table_tracks_the_newest_valid_run() {
        use crate::sidebar::CiBadge;
        use thegn_core::ci::CiState;
        assert_eq!(ci_badge(None, false), None);
        assert_eq!(
            ci_badge(Some(&thegn_core::ci::CiRunCache::default()), false),
            None
        );

        let cases = [
            (CiState::Pass, false, Some(CiBadge::Pass)),
            (CiState::Fail, false, Some(CiBadge::Fail)),
            (CiState::Running, false, Some(CiBadge::Running)),
            (CiState::Pending, false, Some(CiBadge::Pending)),
            (CiState::Cancelled, false, None),
            (CiState::Skipped, false, None),
            // A failing refresh has no live result: in-flight states hide,
            // last-known results stay.
            (CiState::Pass, true, Some(CiBadge::Pass)),
            (CiState::Fail, true, Some(CiBadge::Fail)),
            (CiState::Running, true, None),
            (CiState::Pending, true, None),
        ];
        for (state, refresh_failing, expected) in cases {
            assert_eq!(
                ci_badge(Some(&cached_ci_run(state)), refresh_failing),
                expected,
                "{state:?} refresh_failing={refresh_failing}"
            );
        }
    }

    #[test]
    fn ci_badge_skips_an_invalid_id_newest_run_like_the_signal() {
        use crate::sidebar::CiBadge;
        let cache = thegn_core::ci::CiRunCache {
            runs: vec![
                thegn_core::ci::CiRun {
                    id: "1 ".into(),
                    state: thegn_core::ci::CiState::Pass,
                    ..Default::default()
                },
                thegn_core::ci::CiRun {
                    id: "102".into(),
                    state: thegn_core::ci::CiState::Fail,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert_eq!(ci_badge(Some(&cache), false), Some(CiBadge::Fail));
        assert!(cached_ci_signals(Some(&cache), false).failing);

        let only_invalid = thegn_core::ci::CiRunCache {
            runs: vec![thegn_core::ci::CiRun {
                id: "1 ".into(),
                state: thegn_core::ci::CiState::Fail,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(ci_badge(Some(&only_invalid), false), None);
    }

    #[test]
    fn attention_scan_records_ci_state_only_for_cached_worktrees() {
        order_memo().lock().unwrap().clear();
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_worktree(
            "app/ci-red",
            "/repo",
            "/wt/ci-badge-red",
            "topic",
            None,
            None,
        )
        .unwrap();
        db.put_worktree(
            "app/ci-none",
            "/repo",
            "/wt/ci-badge-none",
            "topic",
            None,
            None,
        )
        .unwrap();
        db.put_ci_cache("/wt/ci-badge-red", "topic", &failing_cache(""))
            .unwrap();
        let session = session_with(&[
            ("app/ci-red", "/wt/ci-badge-red"),
            ("app/ci-none", "/wt/ci-badge-none"),
        ]);
        let mut status = crate::sidebar::SidebarStatus::default();
        status
            .ci_states
            .insert("/wt/stale".into(), crate::sidebar::CiBadge::Pass);

        collect_attention_inner(
            &session,
            &db,
            &mut status,
            &thegn_core::activity::read_entries(),
            None,
            thegn_core::util::now(),
        );

        assert_eq!(
            status.ci_states.get("/wt/ci-badge-red"),
            Some(&crate::sidebar::CiBadge::Fail)
        );
        assert!(!status.ci_states.contains_key("/wt/ci-badge-none"));
        assert!(!status.ci_states.contains_key("/wt/stale"));
    }

    #[test]
    fn linked_issues_by_path_keeps_newest_id_and_counts() {
        let links = vec![
            ("ABC-9".to_string(), "/wt/a".to_string()),
            ("123".to_string(), "/wt/b".to_string()),
            ("ABC-7".to_string(), "/wt/a".to_string()),
            ("ABC-1".to_string(), "/wt/a".to_string()),
            ("999".to_string(), "/wt/gone".to_string()),
        ];
        let got = linked_issues_by_path(links, |path| path != "/wt/gone");
        assert_eq!(got.get("/wt/a"), Some(&("ABC-9".to_string(), 3_usize)));
        assert_eq!(got.get("/wt/b"), Some(&("123".to_string(), 1_usize)));
        assert!(!got.contains_key("/wt/gone"));
        assert!(linked_issues_by_path(Vec::new(), |_| true).is_empty());
    }

    #[test]
    fn attention_scan_records_newest_linked_issue_and_count() {
        order_memo().lock().unwrap().clear();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("issue-links.db");
        let db = thegn_core::db::Db::open_at(&file).unwrap();
        db.put_worktree("app/two", "/repo", "/wt/issue-two", "topic", None, None)
            .unwrap();
        db.put_worktree("app/one", "/repo", "/wt/issue-one", "topic", None, None)
            .unwrap();
        db.link_issue("/wt/issue-two", "ABC-1").unwrap();
        db.link_issue("/wt/issue-two", "ABC-9").unwrap();
        db.link_issue("/wt/issue-one", "123").unwrap();
        // `link_issue` stamps whole seconds; pin distinct times so "newest"
        // is deterministic.
        let writer = rusqlite::Connection::open(&file).unwrap();
        for (issue, at) in [("ABC-1", 100_i64), ("ABC-9", 200), ("123", 150)] {
            writer
                .execute(
                    "UPDATE issue_links SET linked_at=?1 WHERE issue_id=?2",
                    rusqlite::params![at, issue],
                )
                .unwrap();
        }
        let session = session_with(&[("app/two", "/wt/issue-two"), ("app/one", "/wt/issue-one")]);
        let mut status = crate::sidebar::SidebarStatus::default();
        status
            .linked_issues
            .insert("/wt/stale".into(), ("OLD-1".into(), 1));

        collect_attention_inner(
            &session,
            &db,
            &mut status,
            &thegn_core::activity::read_entries(),
            None,
            thegn_core::util::now(),
        );

        assert_eq!(
            status.linked_issues.get("/wt/issue-two"),
            Some(&("ABC-9".to_string(), 2_usize))
        );
        assert_eq!(
            status.linked_issues.get("/wt/issue-one"),
            Some(&("123".to_string(), 1_usize))
        );
        assert!(!status.linked_issues.contains_key("/wt/stale"));
    }

    #[test]
    fn attention_scan_with_no_issue_links_leaves_the_map_empty() {
        order_memo().lock().unwrap().clear();
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_worktree("app/bare", "/repo", "/wt/issue-bare", "topic", None, None)
            .unwrap();
        let session = session_with(&[("app/bare", "/wt/issue-bare")]);
        let mut status = crate::sidebar::SidebarStatus::default();
        status
            .linked_issues
            .insert("/wt/stale".into(), ("OLD-1".into(), 1));

        collect_attention_inner(
            &session,
            &db,
            &mut status,
            &thegn_core::activity::read_entries(),
            None,
            thegn_core::util::now(),
        );

        assert!(status.linked_issues.is_empty());
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture: create an isolated repository and linked worktree"
    )]
    fn ci_key_repo_root_shares_the_registry_repo_and_matches_per_row_resolution() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        add_github_origin(&repo);
        let commit = thegn_core::util::git_cmd(&repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
            .args(["commit", "-q", "--allow-empty", "-m", "init"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap();
        assert!(commit.success());
        let linked = temp.path().join("linked");
        let add = thegn_core::util::git_cmd(&repo)
            .args(["worktree", "add", "-q", "-b", "feat"])
            .arg(&linked)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap();
        assert!(add.success());
        let repo_s = repo.to_string_lossy().into_owned();
        let linked_s = linked.to_string_lossy().into_owned();

        let mut roots = HashMap::new();
        let shared = ci_key_repo_root(&linked_s, &repo_s, &mut roots);
        assert_eq!(shared, crate::ci_refresh::ci_repo_root(&linked));
        assert_eq!(roots.len(), 1, "resolved once for the registry repo");
        assert_eq!(ci_key_repo_root(&repo_s, &repo_s, &mut roots), shared);
        assert_eq!(roots.len(), 1);

        // No local checkout (a remote or deleted row): the row path keys itself.
        let missing = temp.path().join("gone");
        let missing_s = missing.to_string_lossy().into_owned();
        assert_eq!(ci_key_repo_root(&missing_s, &repo_s, &mut roots), missing);
        assert_eq!(ci_key_repo_root(&linked_s, "", &mut roots), shared);

        // A partially removed dormant checkout still has useful registry CI
        // context. Its existing directory has no `.git`, so do not rediscover
        // the repo by spawning Git from that remnant.
        let remnant = temp.path().join("remnant");
        std::fs::create_dir(&remnant).unwrap();
        let remnant_s = remnant.to_string_lossy().into_owned();
        let before = thegn_core::util::core_git_spawn_count();
        assert_eq!(
            ci_key_repo_root(&remnant_s, &repo_s, &mut roots),
            repo,
            "dormant partial-removal rows retain the registered CI repo key"
        );
        assert_eq!(thegn_core::util::core_git_spawn_count() - before, 0);
    }
}
