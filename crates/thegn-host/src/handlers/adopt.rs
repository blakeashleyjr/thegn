//! The `adopt_session` intent drain — grafting a daemon session nobody is
//! showing into a real pane.
//!
//! # Why this exists
//!
//! `sessions.open --adopt` has written `adopt_session` mailbox rows since the
//! roster change landed, and **nothing consumed them**: the only occurrences in
//! the tree were the producer (`daemon/service.rs`), the payload type and the
//! docs. The intent was inert, so a stage agent launched from outside the UI
//! stayed headless forever and the rows accumulated in the `intents` table with
//! no reader. This module is the missing consumer — it is what makes the
//! pipeline's "each stage agent appears as a live pane" true.
//!
//! # The door it reuses
//!
//! There is exactly ONE way a daemon-owned session becomes a pane in this
//! codebase: `crate::panes::Panes::spawn_daemon_backed` with `attach =
//! Some(session)` — the warm-reattach branch `materialize_with_specs` takes for
//! a persisted `provider = "daemon"` leaf. Adoption goes through that same call,
//! so an adopted pane is byte-for-byte an ordinary daemon pane: same relay, same
//! reconnect ladder, same `pane_sessions` capture at persist (so it warm-
//! reattaches after a restart like any other), same detach-on-drop semantics. No
//! second attachment path was invented.
//!
//! # Staleness
//!
//! `IntentStore::take_intents` is claim-and-delete over the
//! whole kind, so the drain is **drain-all**: nothing is left behind to
//! accumulate, which is the leak this fixes. Drain-all alone is not enough
//! though — rows written while no compositor was running would all be applied at
//! once on the next launch, spraying panes for sessions that died hours ago (the
//! reattach's fresh-session fallback would even give them a live shell). So a
//! row older than [`MAX_ADOPT_AGE_SECS`] is **dropped, not applied**: claimed,
//! logged, and forgotten.

use crate::chrome::FrameModel;
use crate::compositor::Rect;
use crate::panes::Panes;
use crate::session::Session;
use thegn_core::models::AdoptIntent;
use thegn_core::store::IntentRow;

/// How stale an `adopt_session` row may be and still be honoured (seconds).
///
/// Five minutes: long enough to cover a session opened while the compositor was
/// mid-launch or mid-switch, short enough that a mailbox filled overnight with
/// no UI running does not erupt into panes at the next start.
pub(crate) const MAX_ADOPT_AGE_SECS: i64 = 300;

/// What one intent row resolved to. Split out from the side-effecting drain so
/// the policy — staleness, deduplication, which group — is unit-testable
/// without a session, a daemon or a PTY.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AdoptPlan {
    /// Graft `session` into `group`'s active tab; `focus` switches to it.
    Graft {
        session: String,
        group: usize,
        focus: bool,
        tab: bool,
    },
    /// Claimed and dropped, with the reason for the log/status line.
    Drop(DropReason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DropReason {
    /// The payload did not parse as an [`AdoptIntent`].
    Malformed,
    /// Older than [`MAX_ADOPT_AGE_SECS`].
    Stale,
    /// A pane in this session is already showing that daemon session.
    AlreadyShown,
    /// The named worktree is not a resident group — the user is in another
    /// workspace, and grafting across one would need a cold resurrect.
    NoGroup(String),
    /// The named worktree is in the optimistic-delete window.
    PendingDelete(String),
}

/// Decide what to do with one claimed row. Pure.
///
/// `live_sessions` is every daemon session id a pane is currently showing;
/// `groups` the resident worktree group paths in session order; `active` the
/// active group index (where a worktree-less intent lands).
pub(crate) fn plan(
    row: &IntentRow,
    now_secs: i64,
    live_sessions: &[String],
    groups: &[String],
    active: usize,
) -> AdoptPlan {
    let Ok(intent) = serde_json::from_str::<AdoptIntent>(&row.payload) else {
        return AdoptPlan::Drop(DropReason::Malformed);
    };
    if intent.session.trim().is_empty() {
        return AdoptPlan::Drop(DropReason::Malformed);
    }
    // `created_at` is unix seconds (`util::now`). A row from the future (clock
    // skew) is treated as fresh, never as infinitely stale.
    if now_secs.saturating_sub(row.created_at) > MAX_ADOPT_AGE_SECS {
        return AdoptPlan::Drop(DropReason::Stale);
    }
    if live_sessions.contains(&intent.session) {
        return AdoptPlan::Drop(DropReason::AlreadyShown);
    }
    let group = match intent
        .worktree
        .as_deref()
        .map(str::trim)
        .filter(|w| !w.is_empty())
    {
        Some(wt) => match groups.iter().position(|g| g == wt) {
            Some(gi) => gi,
            None => return AdoptPlan::Drop(DropReason::NoGroup(wt.to_string())),
        },
        // No worktree recorded: the session belongs wherever the user is. The
        // active group is the only honest answer the compositor has — it cannot
        // see the daemon session's own cwd from here.
        None => active,
    };
    if group >= groups.len() {
        return AdoptPlan::Drop(DropReason::Malformed);
    }
    AdoptPlan::Graft {
        session: intent.session,
        group,
        focus: intent.focus,
        tab: intent.tab,
    }
}

/// Drop grafts targeting paths whose destroy worker is still running.
pub(crate) fn refuse_pending_grafts(
    plan: AdoptPlan,
    groups: &[String],
    deleting: &std::collections::HashSet<String>,
) -> AdoptPlan {
    let AdoptPlan::Graft { group, .. } = &plan else {
        return plan;
    };
    groups
        .get(*group)
        .filter(|path| deleting.contains(*path))
        .map_or(plan.clone(), |path| {
            AdoptPlan::Drop(DropReason::PendingDelete(path.clone()))
        })
}

/// Apply every claimed `adopt_session` row. Returns `true` when the frame
/// changed.
///
/// Runs on the loop, but does no I/O of its own: `spawn_daemon_backed` builds a
/// `Stream` pane whose relay task connects to the daemon **inside the task**, so
/// the attach never blocks a frame.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply(
    rows: Vec<IntentRow>,
    now_secs: i64,
    session: &mut Session,
    panes: &mut Panes,
    model: &mut FrameModel,
    sb: &mut crate::run::SidebarState,
    cfg: &thegn_core::config::Config,
    center: Rect,
    need_relayout: &mut bool,
) -> bool {
    if rows.is_empty() {
        return false;
    }
    // A daemon route that isn't installed can't adopt anything: say so once
    // rather than dropping every row silently. The sessions stay alive and
    // headless, which is the documented no-compositor outcome anyway.
    if !panes.daemon_route_enabled() {
        tracing::warn!(
            target: "thegn::daemon",
            claimed = rows.len(),
            "adopt_session intents claimed but [daemon] is disabled; sessions stay headless"
        );
        model.status = "adopt: [daemon] is disabled — session left headless".into();
        return true;
    }
    let live_sessions: Vec<String> = panes
        .table
        .values()
        .filter_map(|p| p.provider_session())
        .filter(|ps| ps.provider == "daemon")
        .map(|ps| ps.session)
        .collect();
    let groups: Vec<String> = session.worktrees.iter().map(|g| g.path.clone()).collect();

    let mut changed = false;
    let mut adopted = 0usize;
    let mut focus_to: Option<usize> = None;
    let mut shown = live_sessions;
    for row in &rows {
        let plan = refuse_pending_grafts(
            plan(row, now_secs, &shown, &groups, session.active),
            &groups,
            &sb.deleting,
        );
        match plan {
            AdoptPlan::Drop(reason) => {
                tracing::debug!(
                    target: "thegn::daemon",
                    intent = row.id, ?reason,
                    "adopt_session intent dropped"
                );
                match reason {
                    DropReason::NoGroup(wt) => {
                        model.status =
                            format!("adopt: {wt} is not open here — session left headless");
                        changed = true;
                    }
                    DropReason::PendingDelete(path) => {
                        model.status =
                            format!("adopt: {path} is being deleted — session left headless");
                        changed = true;
                    }
                    _ => {}
                }
            }
            AdoptPlan::Graft {
                session: sid,
                group,
                focus,
                tab,
            } => {
                // The intent has no tab index: it either requests a fresh tab
                // or lands in the group's active tab. `graft` takes `(gi, ti)`
                // so the attach-on-open drain can target any tab.
                let previous_tab = session.worktrees[group]
                    .active_tab
                    .min(session.worktrees[group].tabs.len().saturating_sub(1));
                let tab_index = if tab {
                    let added = session.worktrees[group].add_tab();
                    // `add_tab` activates the new tab; without `focus` the
                    // user's view must not move.
                    if !focus {
                        session.worktrees[group].active_tab = previous_tab;
                    }
                    added
                } else {
                    previous_tab
                };
                // A new tab must focus its only useful leaf even when the
                // intent does not select that tab. In the active tab, only an
                // explicit focus request may take the keyboard (THE-3462).
                let grafted = graft(
                    &sid,
                    group,
                    tab_index,
                    session,
                    panes,
                    cfg,
                    center,
                    None,
                    focus || tab,
                );
                if !grafted && tab {
                    // Never leave an empty placeholder tab behind for a
                    // session that could not be attached.
                    discard_added_tab(&mut session.worktrees[group], tab_index, previous_tab);
                }
                if grafted {
                    // A later row attached a session an earlier row could
                    // not: its failure status is no longer true.
                    if model.status == format!("adopt: could not attach session {sid}") {
                        model.status.clear();
                    }
                    shown.push(sid.clone());
                    adopted += 1;
                    changed = true;
                    *need_relayout = true;
                    if focus {
                        focus_to = Some(group);
                    }
                } else {
                    model.status = format!("adopt: could not attach session {sid}");
                    changed = true;
                }
                if tab && !focus {
                    session.worktrees[group].active_tab = previous_tab;
                }
            }
        }
    }
    // `focus: false` (the default) must never yank the user out of what they
    // are doing — a fan-out of eight stage agents moves nothing.
    if let Some(gi) = focus_to
        && gi < session.worktrees.len()
    {
        session.switch_to(gi);
    }
    if adopted > 0 {
        crate::run::refresh_tab_model(model, session, sb);
        if model.status.is_empty() {
            model.status = format!(
                "adopted {adopted} agent session{}",
                if adopted == 1 { "" } else { "s" }
            );
        }
    }
    changed
}

/// Attach one session as a fresh leaf in tab `(gi, ti)` of group `gi`.
/// `true` on success. Shared by the `--adopt` drain and the attach-on-open
/// surplus path (`handlers::worktree_attach`) — the one split-a-session-in
/// primitive. `label` overrides the fallback argv's program name for the pane
/// label (the surplus path passes the daemon-recorded agent program; the
/// adopt drain has none and keeps the argv-derived label). `focus` moves the
/// tab's focused pane to the new leaf; when `false` the tab keeps its
/// `focused_pane`, so grafting into the tab the user is typing in never steals
/// their keystrokes.
#[allow(clippy::too_many_arguments)] // the split primitive's full context; grouped structs would obscure it
pub(crate) fn graft(
    sid: &str,
    gi: usize,
    ti: usize,
    session: &mut Session,
    panes: &mut Panes,
    cfg: &thegn_core::config::Config,
    center: Rect,
    label: Option<&str>,
    focus: bool,
) -> bool {
    let Some(g) = session.worktrees.get_mut(gi) else {
        return false;
    };
    let ti = ti.min(g.tabs.len().saturating_sub(1));
    let Some(tab) = g.tabs.get(ti) else {
        return false;
    };
    if !can_place_leaf(tab) {
        return false;
    }
    let cwd = (!g.path.is_empty() && std::path::Path::new(&g.path).is_dir())
        .then(|| std::path::PathBuf::from(&g.path));
    // The fallback spec the relay's reconnect ladder uses if this session turns
    // out to be dead — the same "degrade to a fresh daemon shell" contract the
    // warm-reattach branch of `materialize_with_specs` relies on.
    let (cmd, args) = crate::panes::cached_pane_shell_argv_or_default(cfg);
    let mut argv = vec![cmd];
    argv.extend(args);
    let id = match panes.spawn_daemon_backed(
        &argv,
        cwd.as_deref(),
        (!g.path.is_empty()).then(|| std::path::Path::new(&g.path)),
        &[],
        center,
        Some(sid.to_string()),
        label,
    ) {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!(target: "thegn::daemon", "adopt of session {sid} failed: {e}");
            return false;
        }
    };
    let Some(tab) = g.tabs.get_mut(ti) else {
        panes.table.remove(&id);
        return false;
    };
    if !place_leaf(tab, id, focus) {
        // Nothing to split against (an empty tree). Drop the pane rather than
        // leaving it orphaned outside the tab it was meant to join.
        panes.table.remove(&id);
        return false;
    }
    true
}

/// Check placement on a copy before creating an attach relay. A failed split
/// must not drop a provisional pane that owns a daemon session.
fn can_place_leaf(tab: &crate::session::Tab) -> bool {
    if tab.center == crate::center::CenterTree::Leaf(0) {
        return true;
    }
    let mut center = tab.center.clone();
    center.split(tab.focused_pane, crate::center::Dir::Row, u32::MAX)
}

/// Put pane `id` into `tab`, focusing it when `focus` is set. A tab still holding `Tab::new`'s
/// `Leaf(0)` placeholder (a fresh `--tab` adoption) has no pane to split:
/// pane id 0 is never allocated, so splitting would leave a missing leaf the
/// materializer fills with an extra shell beside the adopted session. The
/// placeholder is replaced instead, as `Action::NewTab` does. Pure.
pub(crate) fn place_leaf(tab: &mut crate::session::Tab, id: u32, focus: bool) -> bool {
    if tab.center == crate::center::CenterTree::Leaf(0) {
        tab.center = crate::center::CenterTree::Leaf(id);
    } else if !tab
        .center
        .split(tab.focused_pane, crate::center::Dir::Row, id)
    {
        return false;
    }
    if focus {
        tab.focus_pane(id);
    }
    true
}

/// Remove the tab `apply` added for a `--tab` adoption whose attach failed,
/// restoring the active tab it had before. Pure.
fn discard_added_tab(group: &mut crate::session::WorktreeGroup, added: usize, previous: usize) {
    if group.tabs.len() > 1 && added < group.tabs.len() {
        group.tabs.remove(added);
    }
    group.active_tab = previous.min(group.tabs.len().saturating_sub(1));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(payload: &str, created_at: i64) -> IntentRow {
        IntentRow {
            id: 1,
            kind: "adopt_session".into(),
            payload: payload.into(),
            created_at,
        }
    }

    const GROUPS: [&str; 2] = ["/wt/a", "/wt/b"];

    fn groups() -> Vec<String> {
        GROUPS.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn a_worktree_intent_lands_in_that_group() {
        let r = row(r#"{"session":"s1","worktree":"/wt/b","focus":true}"#, 100);
        assert_eq!(
            plan(&r, 100, &[], &groups(), 0),
            AdoptPlan::Graft {
                session: "s1".into(),
                group: 1,
                focus: true,
                tab: false
            }
        );
    }

    #[test]
    fn graft_into_a_pending_worktree_is_dropped() {
        let pending_path = "/wt/b".to_string();
        let pending = std::collections::HashSet::from([pending_path.clone()]);
        let graft = plan(
            &row(r#"{"session":"s1","worktree":"/wt/b","focus":true}"#, 100),
            100,
            &[],
            &groups(),
            0,
        );
        assert_eq!(
            refuse_pending_grafts(graft, &groups(), &pending),
            AdoptPlan::Drop(DropReason::PendingDelete(pending_path))
        );

        let other = plan(
            &row(r#"{"session":"s2","worktree":"/wt/a"}"#, 100),
            100,
            &[],
            &groups(),
            0,
        );
        assert_eq!(
            refuse_pending_grafts(other.clone(), &groups(), &pending),
            other
        );
    }

    #[test]
    fn a_worktreeless_intent_lands_in_the_active_group_and_defaults_to_no_focus() {
        let r = row(r#"{"session":"s1"}"#, 100);
        assert_eq!(
            plan(&r, 100, &[], &groups(), 1),
            AdoptPlan::Graft {
                session: "s1".into(),
                group: 1,
                focus: false,
                tab: false
            },
            "focus defaults false so a fan-out never yanks the user away"
        );
    }

    #[test]
    fn a_stale_row_is_claimed_and_dropped() {
        let r = row(r#"{"session":"s1"}"#, 0);
        assert_eq!(
            plan(&r, MAX_ADOPT_AGE_SECS + 1, &[], &groups(), 0),
            AdoptPlan::Drop(DropReason::Stale)
        );
        // Exactly at the cutoff is still fresh.
        assert!(matches!(
            plan(&r, MAX_ADOPT_AGE_SECS, &[], &groups(), 0),
            AdoptPlan::Graft { .. }
        ));
        // A row stamped in the future (clock skew) is fresh, never stale.
        assert!(matches!(
            plan(&row(r#"{"session":"s1"}"#, 10_000), 0, &[], &groups(), 0),
            AdoptPlan::Graft { .. }
        ));
    }

    #[test]
    fn a_session_already_on_screen_is_not_adopted_twice() {
        let r = row(r#"{"session":"s1"}"#, 100);
        assert_eq!(
            plan(&r, 100, &["s1".to_string()], &groups(), 0),
            AdoptPlan::Drop(DropReason::AlreadyShown)
        );
    }

    #[test]
    fn an_unknown_worktree_is_dropped_with_its_path() {
        let r = row(r#"{"session":"s1","worktree":"/wt/zz"}"#, 100);
        assert_eq!(
            plan(&r, 100, &[], &groups(), 0),
            AdoptPlan::Drop(DropReason::NoGroup("/wt/zz".into()))
        );
    }

    #[test]
    fn malformed_and_empty_payloads_are_dropped_not_applied() {
        for bad in [
            "not json",
            "{}",
            r#"{"session":""}"#,
            r#"{"session":"   "}"#,
        ] {
            assert_eq!(
                plan(&row(bad, 100), 100, &[], &groups(), 0),
                AdoptPlan::Drop(DropReason::Malformed),
                "payload {bad:?}"
            );
        }
    }

    /// A session with one group whose active tab is a single focused leaf,
    /// and a daemon-enabled `Panes` whose attach is a test double.
    fn adopt_fixture() -> (Session, Panes, u32) {
        use crate::session::{GroupKind, WorktreeGroup};
        let mut session = Session {
            id: "s1".into(),
            worktrees: vec![WorktreeGroup::new("app/home", GroupKind::Home, "")],
            active: 0,
        };
        let (pane_tx, _pane_rx) = tokio::sync::mpsc::channel::<crate::pane::PaneEvent>(16);
        let mut panes = Panes::new(pane_tx);
        let mut daemon_cfg = thegn_core::config::Config::default().daemon;
        daemon_cfg.enabled = true;
        panes.set_daemon_config(daemon_cfg);
        panes.set_test_daemon_spawn(|panes, sid| {
            let sid = sid.ok_or_else(|| anyhow::anyhow!("attach target missing"))?;
            Ok(panes.insert_test_daemon_pane(sid.to_string()))
        });
        // The user's own pane, which holds the keyboard.
        let typing = panes.insert_test_daemon_pane("user-shell".into());
        let tab = &mut session.worktrees[0].tabs[0];
        tab.center = crate::center::CenterTree::Leaf(typing);
        tab.focused_pane = typing;
        (session, panes, typing)
    }

    fn apply_one(payload: &str, session: &mut Session, panes: &mut Panes) -> bool {
        let mut model = FrameModel::default();
        let mut sb = crate::run::SidebarState::default();
        let mut need_relayout = false;
        let changed = apply(
            vec![row(payload, 100)],
            100,
            session,
            panes,
            &mut model,
            &mut sb,
            &thegn_core::config::Config::default(),
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 24,
            },
            &mut need_relayout,
        );
        assert!(need_relayout, "a landed graft relayouts");
        changed
    }

    /// THE-3462: a `focus:false` intent for the group the user is in split the
    /// active tab and then called `focus_pane` on the new leaf, so the user's
    /// typing moved to the agent pane mid-keystroke. The split must land and
    /// the user's pane must keep focus; reverting `graft`'s focus gate fails
    /// the focus assertion.
    #[test]
    fn a_no_focus_adopt_into_the_active_tab_keeps_the_users_focus() {
        let (mut session, mut panes, typing) = adopt_fixture();
        assert!(apply_one(
            r#"{"session":"agent-1"}"#,
            &mut session,
            &mut panes
        ));
        let tab = &session.worktrees[0].tabs[0];
        assert_eq!(tab.center.pane_ids().len(), 2, "the agent pane split in");
        assert_eq!(
            tab.focused_pane, typing,
            "focus:false must not move the keyboard to the adopted pane"
        );
    }

    /// The other side of the gate: an intent that asks for focus still gets it.
    #[test]
    fn a_focus_adopt_moves_focus_to_the_adopted_pane() {
        let (mut session, mut panes, typing) = adopt_fixture();
        assert!(apply_one(
            r#"{"session":"agent-1","focus":true}"#,
            &mut session,
            &mut panes
        ));
        let tab = &session.worktrees[0].tabs[0];
        assert_ne!(tab.focused_pane, typing);
        assert_eq!(
            panes.table[&tab.focused_pane]
                .provider_session()
                .expect("daemon pane")
                .session,
            "agent-1"
        );
    }

    #[test]
    fn a_no_focus_tab_adopt_preserves_the_active_tab_and_focuses_its_new_leaf() {
        let (mut session, mut panes, typing) = adopt_fixture();
        assert!(apply_one(
            r#"{"session":"agent-tab","tab":true,"focus":false}"#,
            &mut session,
            &mut panes
        ));

        let group = &session.worktrees[0];
        assert_eq!(
            group.active_tab, 0,
            "tab:true with focus:false preserves the selected tab"
        );
        assert_eq!(
            group.tabs[0].focused_pane, typing,
            "the original pane keeps focus"
        );
        let adopted_tab = &group.tabs[1];
        // fint-4's place_leaf fills the new tab's placeholder instead of
        // splitting beside it, so the tab holds only the adopted pane.
        assert_eq!(
            adopted_tab.center.pane_ids().len(),
            1,
            "the agent pane replaces the new tab's placeholder"
        );
        assert_eq!(
            panes.table[&adopted_tab.focused_pane]
                .provider_session()
                .expect("daemon pane")
                .session,
            "agent-tab",
            "the new tab starts focused on the adopted session"
        );
    }

    #[test]
    fn place_leaf_replaces_the_new_tab_placeholder_instead_of_splitting_it() {
        let mut fresh = crate::session::Tab::new("2");
        assert!(place_leaf(&mut fresh, 9, true));
        assert_eq!(fresh.center, crate::center::CenterTree::Leaf(9));
        assert_eq!(fresh.focused_pane, 9);

        let mut live = crate::session::Tab::new("1");
        live.center = crate::center::CenterTree::Leaf(4);
        live.focus_pane(4);
        assert!(place_leaf(&mut live, 9, true));
        assert_eq!(live.center.pane_ids(), vec![4, 9]);
    }

    /// A session whose only group is `/wt/a`, showing real pane 4, with a
    /// daemon route whose attach either succeeds (inserting a test pane) or
    /// fails.
    fn apply_fixture(attach_ok: bool) -> (Session, Panes) {
        let mut session = Session {
            id: "s".into(),
            worktrees: vec![crate::session::WorktreeGroup::new(
                "a",
                crate::session::GroupKind::Home,
                "/wt/a",
            )],
            active: 0,
        };
        let tab = &mut session.worktrees[0].tabs[0];
        tab.center = crate::center::CenterTree::Leaf(4);
        tab.focus_pane(4);
        let (pane_tx, _pane_rx) = tokio::sync::mpsc::channel(16);
        let mut panes = Panes::new(pane_tx);
        let mut daemon_cfg = thegn_core::config::Config::default().daemon;
        daemon_cfg.enabled = true;
        panes.set_daemon_config(daemon_cfg);
        panes.set_test_daemon_spawn(move |panes, session| {
            anyhow::ensure!(attach_ok, "daemon unreachable");
            Ok(panes.insert_test_daemon_pane(session.unwrap_or_default().to_string()))
        });
        (session, panes)
    }

    fn run_apply(rows: Vec<IntentRow>, session: &mut Session, panes: &mut Panes) -> FrameModel {
        let mut model = FrameModel::default();
        let mut sb = crate::run::SidebarState::default();
        let mut relayout = false;
        apply(
            rows,
            100,
            session,
            panes,
            &mut model,
            &mut sb,
            &thegn_core::config::Config::default(),
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 24,
            },
            &mut relayout,
        );
        model
    }

    #[test]
    fn a_tab_adoption_without_focus_gets_a_tab_of_its_own_and_keeps_the_view() {
        let _state = crate::testenv::IsolatedState::new();
        let (mut session, mut panes) = apply_fixture(true);
        // A stale stored index resolves to the last existing tab. Appending a
        // new tab must preserve that effective view when focus is false.
        session.worktrees[0].active_tab = 1;
        run_apply(
            vec![
                row(r#"{"session":"s1","tab":true}"#, 100),
                row(r#"{"session":"s1","tab":true}"#, 100),
            ],
            &mut session,
            &mut panes,
        );
        let group = &session.worktrees[0];
        assert_eq!(group.tabs.len(), 2, "one tab for the duplicated intent");
        assert_eq!(group.active_tab, 0, "focus:false must not switch tabs");
        let adopted = group.tabs[1].center.pane_ids();
        assert_eq!(adopted.len(), 1, "no phantom placeholder leaf: {adopted:?}");
        assert_ne!(adopted[0], 0);
        assert_eq!(panes.table.len(), 1, "the session is attached once");
        assert_eq!(group.tabs[0].center, crate::center::CenterTree::Leaf(4));
    }

    #[test]
    fn failed_placement_does_not_mark_session_shown_before_a_later_tab_adoption() {
        let _state = crate::testenv::IsolatedState::new();
        let (mut session, mut panes) = apply_fixture(true);
        session.worktrees[0].tabs[0].center = crate::center::CenterTree::Stack {
            panes: vec![4],
            active: 0,
        };
        let model = run_apply(
            vec![
                row(r#"{"session":"s1"}"#, 100),
                row(r#"{"session":"s1","tab":true,"focus":true}"#, 100),
            ],
            &mut session,
            &mut panes,
        );
        let group = &session.worktrees[0];
        assert_eq!(group.tabs.len(), 2);
        assert_eq!(group.tabs[1].center.pane_ids().len(), 1);
        assert_eq!(
            panes.table.len(),
            1,
            "only the successful attach is spawned"
        );
        assert!(model.status.contains("adopted 1 agent session"));
    }

    #[test]
    fn a_failed_tab_adoption_leaves_no_empty_tab_behind() {
        let _state = crate::testenv::IsolatedState::new();
        let (mut session, mut panes) = apply_fixture(false);
        let model = run_apply(
            vec![row(r#"{"session":"s1","tab":true,"focus":true}"#, 100)],
            &mut session,
            &mut panes,
        );
        let group = &session.worktrees[0];
        assert_eq!(group.tabs.len(), 1, "the placeholder tab is removed");
        assert_eq!(group.active_tab, 0);
        assert!(
            model.status.contains("could not attach session s1"),
            "{}",
            model.status
        );
    }

    #[test]
    fn an_out_of_range_active_index_drops_rather_than_panicking() {
        let r = row(r#"{"session":"s1"}"#, 100);
        assert_eq!(
            plan(&r, 100, &[], &groups(), 9),
            AdoptPlan::Drop(DropReason::Malformed)
        );
        // …and with no groups at all there is nowhere to land.
        assert_eq!(
            plan(&r, 100, &[], &[], 0),
            AdoptPlan::Drop(DropReason::Malformed)
        );
    }
}
