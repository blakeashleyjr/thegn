//! Jump-to-next-attention (`Alt a` / `attention-next`): focus the most urgent
//! worktree that needs the user, wrapping through the needs-you set on repeat.
//! Works in any sidebar sort mode — the set and order come from the hydrated
//! attention scores, not the display tree. Extracted from `run.rs` (pinned by
//! the keep-god-files-flat guidance).

use termwiz::terminal::TerminalWaker;
use thegn_core::attention::{self, AttentionScore};
use thegn_core::store::{NotificationStore, WorkspaceStore};
use tokio::sync::mpsc::UnboundedSender;

use crate::chrome::FrameModel;
use crate::hydrate::RefreshKind;

/// The focused worktree's path, if any — the sidebar row currently marked
/// active. The needs-you set excludes it: you can't need to *go attend to* the
/// worktree you are already in (and Enter="focus" on it would be a no-op).
pub(crate) fn active_worktree_path(model: &FrameModel) -> Option<&str> {
    model
        .sidebar_rows
        .iter()
        .find(|r| r.active && r.kind.is_worktree())
        .and_then(|r| r.worktree_path.as_deref())
}

/// Is `path` inside the current nag scope — the active worktree's repo?
///
/// Scoping the nag — but not the per-row sidebar glyphs — is what keeps a
/// sibling repo's failing CI from raising the `✋` badge in the repo you're
/// actually working in.
///
/// Pure over the model: `repo_scope` is resolved once on the hydration thread
/// (`attention_status::collect_attention`), where the "show everything" toggle
/// is folded in, so `None` already means "scope nothing".
fn in_scope(status: &crate::sidebar::SidebarStatus, path: &str) -> bool {
    status.repo_scope.as_ref().is_none_or(|s| s.contains(path))
}

/// **The** needs-you predicate. Every nag surface — the `✋` badge, the "Needs
/// you" popup, the `Alt a` ring — goes through this; there is deliberately no
/// second copy (the statusbar badge used to carry its own and could drift).
///
/// Acknowledged (quieted) worktrees drop out, as does the focused worktree
/// itself: the tab you're already on never self-nags.
fn is_nagging(
    status: &crate::sidebar::SidebarStatus,
    active: Option<&str>,
    path: &str,
    score: &AttentionScore,
) -> bool {
    score.needs_user()
        && !status.acked.contains(path)
        && Some(path) != active
        && in_scope(status, path)
}

/// Order a needs-you set by the hysteresis-stable hydration rank, so every
/// surface agrees with what the Attention sort displays.
fn ordered_by_rank(
    status: &crate::sidebar::SidebarStatus,
    mut v: Vec<(String, AttentionScore)>,
) -> Vec<(String, AttentionScore)> {
    v.sort_by_key(|(p, s)| {
        (
            status.attention_ranks.get(p).copied().unwrap_or(u32::MAX),
            s.sort_key(),
        )
    });
    v
}

/// The worktrees currently needing the user (tiers T0–T2) **in the active
/// repo**, most urgent first. Out-of-scope worktrees are surfaced separately by
/// [`needs_user_out_of_scope`] rather than silently dropped.
pub(crate) fn needs_user_ordered(model: &FrameModel) -> Vec<(String, AttentionScore)> {
    let status = &model.sidebar_status;
    let active = active_worktree_path(model);
    ordered_by_rank(
        status,
        status
            .attention
            .iter()
            .filter(|(p, s)| is_nagging(status, active, p.as_str(), s))
            .map(|(p, s)| (p.clone(), *s))
            .collect(),
    )
}

/// The needs-you worktrees that fall *outside* the active repo — everything
/// [`needs_user_ordered`] scoped away. Drives the `+N` rollup on the `✋` badge
/// and the "Other repos" group in the popup, so scoping stays visible instead of
/// silently swallowing another repo's failure. Always empty when the "all"
/// toggle is on (then everything is in scope).
pub(crate) fn needs_user_out_of_scope(model: &FrameModel) -> Vec<(String, AttentionScore)> {
    let status = &model.sidebar_status;
    let active = active_worktree_path(model);
    ordered_by_rank(
        status,
        status
            .attention
            .iter()
            .filter(|(p, s)| {
                s.needs_user()
                    && !status.acked.contains(p.as_str())
                    && Some(p.as_str()) != active
                    && !in_scope(status, p.as_str())
            })
            .map(|(p, s)| (p.clone(), *s))
            .collect(),
    )
}

/// Everything the single `✋` statusbar chip and the unified popup's live groups
/// are built from — **one** rollup so the chip's count is exactly the number of
/// live needs-you + alert items the popup shows (anything older than a day
/// folds into its "Older" group and is not counted), and the two can't
/// drift (they used to be two badges fed by two predicates: a failed pane lit
/// both a `⚑` inbox flag and the `✋` hand for the same event).
#[derive(Debug, Default)]
pub(crate) struct AttentionRollup<'a> {
    /// In-scope needs-you worktrees, most urgent first.
    pub needs: Vec<(String, AttentionScore)>,
    /// Needs-you worktrees the repo scope held back (the dim `+N` suffix).
    pub elsewhere: usize,
    /// Unread inbox rows at *effective* Alert priority that are not already
    /// represented by a needs-you worktree (same dedup the popup applies).
    pub alerts: Vec<&'a thegn_core::notification::Notification>,
    /// Unread inbox rows at effective Notice priority — the quiet `✉` count
    /// shown only when nothing needs the user.
    pub notices: usize,
}

impl AttentionRollup<'_> {
    /// Rows the chip counts: needs-you worktrees plus uncovered alerts.
    pub fn count(&self) -> usize {
        self.needs.len() + self.alerts.len()
    }
    /// Red when anything is blocked / failing (or any alert row is unread);
    /// amber when only finished work waits.
    pub fn urgent(&self) -> bool {
        use thegn_core::attention::AttentionTier;
        !self.alerts.is_empty()
            || self
                .needs
                .iter()
                .any(|(_, s)| s.tier <= AttentionTier::Failure)
    }
}

/// Build the [`AttentionRollup`] over the hydrated model. Pure.
pub(crate) fn rollup(model: &FrameModel) -> AttentionRollup<'_> {
    use crate::detail::notif_tree::is_stale;
    use thegn_core::notification::Priority;
    let now = thegn_core::util::now();
    let mut needs = needs_user_ordered(model);
    let mut out_of_scope = needs_user_out_of_scope(model);
    // Stale items still cover their worktree (so a raw alert is not
    // double-listed) but never count: the chip is for what needs you *now*,
    // and the overlay folds anything older than a day into "Older".
    let covered: std::collections::HashSet<String> = needs
        .iter()
        .chain(out_of_scope.iter())
        .map(|(p, _)| p.clone())
        .collect();
    needs.retain(|(_, s)| !is_stale(s.since, now));
    out_of_scope.retain(|(_, s)| !is_stale(s.since, now));
    let mut alerts = Vec::new();
    let mut notices = 0;
    for n in model.panel.notifications.iter().filter(|n| !n.read) {
        if n.source_ref == "log:thegn" {
            continue; // self-diagnostics: the Logs group, never the chip
        }
        let priority = model.panel.priority_of(n.kind);
        if n.is_stale(now, priority) {
            continue;
        }
        match priority {
            Priority::Alert => {
                if n.worktree_path.is_empty() || !covered.contains(n.worktree_path.as_str()) {
                    alerts.push(n);
                }
            }
            Priority::Notice => notices += 1,
            Priority::Info => {}
        }
    }
    AttentionRollup {
        needs,
        elsewhere: out_of_scope.len(),
        alerts,
        notices,
    }
}

/// The set to **acknowledge** on a clear-all: every un-acked needs-you
/// worktree — the *active* one and the out-of-scope ("Other repos") ones
/// included.
///
/// The active worktree is hidden from the nag list because you are already
/// there — but leaving it un-acked meant its signal re-nagged the moment focus
/// moved, and most visibly after a restart landed you somewhere else. The
/// other-repo rows are painted in the same popup that binds `a`, so a clear-all
/// that skipped them reported success and left them on screen. Exclusion is a
/// property of the display, not of the ack, and these are separate functions so
/// the two can't be confused again. (`Alt a` cycles over the in-scope part of
/// this set.)
pub(crate) fn needs_user_for_ack(model: &FrameModel) -> Vec<(String, AttentionScore)> {
    let status = &model.sidebar_status;
    ordered_by_rank(
        status,
        status
            .attention
            .iter()
            .filter(|(p, s)| s.needs_user() && !status.acked.contains(p.as_str()))
            .map(|(p, s)| (p.clone(), *s))
            .collect(),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum NotificationClearScope {
    All,
    Repo(std::path::PathBuf),
    VisibleRows,
}

/// Resolve the notification rows `mark_all_read` may clear. A terminal tab
/// has no active worktree sidebar row, but hydration has already resolved the
/// current repo into `repo_scope`; if that also failed, clear only the rows
/// actually shown instead of widening to every repo in the database.
fn notification_clear_scope(
    session: &crate::session::Session,
    scope_all: bool,
) -> NotificationClearScope {
    if scope_all {
        return NotificationClearScope::All;
    }
    // Hydration uses this same active path before resolving its repo root.
    // For a pathless terminal this is the process cwd, not the sidebar's first
    // session worktree.
    NotificationClearScope::Repo(crate::hydrate::active_tab_path(session))
}

fn clear_notifications(
    db: &thegn_core::db::Db,
    scope: &NotificationClearScope,
    visible_ids: &[i64],
) {
    match scope {
        NotificationClearScope::Repo(wt) => {
            let repo_root = thegn_core::repo::main_worktree(wt).unwrap_or_else(|| wt.clone());
            let paths: Vec<String> = crate::hydrate::repo_worktree_paths(db, &repo_root)
                .into_iter()
                .collect();
            let all_known: Vec<String> = db
                .worktrees()
                .map(|wts| {
                    thegn_core::notification_scope::registry_known_paths(
                        wts.iter().map(|w| (w.worktree.as_str(), w.repo_root.as_str())),
                    )
                    .into_iter()
                    .collect()
                })
                .unwrap_or_default();
            let _ = db.mark_notifications_read_scoped(&paths, &all_known);
            for p in &paths {
                let _ = db.clear_session_attention_for_worktree(p);
            }
        }
        NotificationClearScope::All => {
            let _ = db.mark_all_notifications_read();
            let _ = db.clear_all_session_attention();
        }
        NotificationClearScope::VisibleRows => {
            for id in visible_ids {
                let _ = db.mark_notification_read(*id);
            }
        }
    }
}

/// Resolve the jump: the next needs-you worktree after the active one, as the
/// sidebar row target that focuses it (a live tab, or a workspace switch for a
/// dormant workspace's worktree) plus a status line. `None` when nothing needs
/// the user or no row resolves the path.
///
/// Scoped to the active repo like every other nag surface (it reads
/// [`needs_user_ordered`]) — the dormant-workspace switch still applies within
/// that repo, and `g` in the System tab widens the ring to every worktree.
pub(crate) fn next_target(
    model: &FrameModel,
    session: &crate::session::Session,
) -> Option<(crate::sidebar::RowTarget, String)> {
    // The ring must *include* the active worktree (when it needs you) so the
    // cursor has a position to advance from — `needs_user_ordered` hides the
    // active tab for display, and cycling over that list always restarted at
    // its head (two worktrees ping-ponged; a third was unreachable). The ack
    // set is unscoped (clear-all covers "Other repos" too), so narrow it back
    // to the repo scope here: `Alt a` must not hop into a sibling repo.
    let status = &model.sidebar_status;
    let ring: Vec<_> = needs_user_for_ack(model)
        .into_iter()
        .filter(|(p, _)| in_scope(status, p))
        .collect();
    let active_path = session.active_group().map(|g| g.path.clone());
    let start = attention::next_attention(&ring, active_path.as_deref())?.to_string();
    let start_ix = ring.iter().position(|(p, _)| p == &start)?;
    // Walk from there, skipping the active tab itself and any candidate with
    // no sidebar row to land on, so one unreachable entry never dead-ends the
    // whole ring.
    (0..ring.len())
        .map(|k| &ring[(start_ix + k) % ring.len()])
        .filter(|(p, _)| Some(p.as_str()) != active_path.as_deref())
        .find_map(|(next, score)| {
            let row = model.sidebar_rows.iter().find(|r| {
                r.kind.is_worktree()
                    && r.worktree_path.as_deref() == Some(next.as_str())
                    && r.tab_target.is_some()
            })?;
            let target = row.tab_target.clone()?;
            Some((target, format!("{} — {}", row.label, score.reason.label())))
        })
}

/// Mark everything read: every stored notification read **and** every live
/// needs-you signal acknowledged (quieted). The full "clear the nag" gesture —
/// behind `Alt Shift R`, the inbox's `a`, and the unified overlay's `a`/`R`,
/// which all route here so "clear all" means the same thing everywhere.
///
/// Acking the *live* signals is the load-bearing half: a CI failure is derived
/// from the PR/CI cache, not from a notification row, so marking notifications
/// read alone leaves it to reappear on the very next hydration pass.
///
/// Snapshots the ack set on the caller's thread (cheap) and writes off the loop,
/// then pulses a model refresh.
pub(crate) fn mark_all_read(
    model: &mut FrameModel,
    session: &crate::session::Session,
    tx: &UnboundedSender<RefreshKind>,
    waker: &TerminalWaker,
) {
    let acks: Vec<(String, String, Option<i64>, thegn_core::attention::Episode)> =
        needs_user_for_ack(model)
            .into_iter()
            .filter_map(|(p, s)| {
                serde_json::to_string(&s.reason)
                    .ok()
                    .map(|r| (p, r, s.since, s.episode))
            })
            .collect();
    // Clear WHAT THE INBOX SHOWS: repo-scoped by default (this repo's rows +
    // untagged host-global ones), everything only under the `g` all-worktrees
    // view. The unscoped clear silently marked other repos' never-seen
    // notifications read. The active repo root is resolved off-loop.
    let scope_all = crate::panel::scope::system_all();
    let clear_scope = notification_clear_scope(session, scope_all);
    let read_ids: Vec<i64> = model.panel.notifications.iter().map(|row| row.id).collect();
    let optimistic_read_ids = read_ids.clone();
    let epoch = crate::hydrate_feed::issue_notification_write();
    let tx = tx.clone();
    let waker = waker.clone();
    tokio::task::spawn_blocking(move || {
        if let Ok(db) = thegn_core::db::Db::open() {
            // best-effort: DB is a cache
            clear_notifications(&db, &clear_scope, &read_ids);
            for (p, r, since, episode) in acks {
                let _ = db.put_attention_ack(&p, &r, since, episode); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
                // The acked set is what the user just quieted; a hand raised in
                // a worktree the registry doesn't know (the repo's own main
                // checkout) is outside `paths` above and would otherwise come
                // straight back on the next hydration.
                let _ = db.clear_session_attention_for_worktree(&p); // best-effort: cache write: the ack state drives the next hydration only
            }
        }
        crate::hydrate_feed::commit_notification_write(epoch);
        if tx.send(RefreshKind::Model).is_ok() {
            let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    });
    // Optimistic: the list in hand IS the scoped set the clear covers (it was
    // hydrated under the same scope), so mark it read and ack the needs-you
    // set in the model now — the chip and the popup must drop on the next
    // frame, not seconds later when the rehydrate lands (that lag is what
    // made `a` read as a no-op).
    model.panel.mark_read_ids_at(epoch, optimistic_read_ids);
    for (p, _) in needs_user_for_ack(model) {
        model.sidebar_status.acked.insert(p);
    }
    model.status = if scope_all {
        "Marked all as read (all worktrees)".into()
    } else {
        "Marked all as read (this repo — g widens)".into()
    };
}

/// Build the panel inbox's explicit clear-all confirmation. The counts come
/// from the hydrated inbox and needs-you projection, so the loop does no I/O.
pub(crate) fn clear_all_confirm(
    model: &FrameModel,
    scope_all: bool,
    filtered: &[i64],
) -> Option<crate::menu::MenuOverlay> {
    let unread = model
        .panel
        .notifications
        .iter()
        .filter(|row| !row.read)
        .count();
    let needs_you = needs_user_for_ack(model).len();
    if unread == 0 && needs_you == 0 {
        return None;
    }
    let scope = if scope_all {
        "all worktrees"
    } else {
        "this repo"
    };
    if filtered.is_empty() {
        return Some(crate::menu::confirm_menu(
            "clear all notifications?",
            format!(
                "marks {unread} unread read and acks {needs_you} needs-you signal(s) · scope: {scope}"
            ),
            "notifications-clear-all",
            String::new(),
            true,
        ));
    }
    let ids = filtered
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    Some(crate::menu::MenuOverlay::new_with_default(
        crate::menu::MenuKindTag::Confirm,
        format!("clear notifications? · {unread} unread · scope: {scope}"),
        vec![
            crate::menu::MenuItem {
                key: Some('f'),
                label: format!("only the {} filtered", filtered.len()),
                note: Some("leaves needs-you signals alone".into()),
                choice: crate::menu::MenuChoice::Confirm {
                    tag: "notifications-clear-filtered",
                    arg: ids,
                },
                danger: false,
            },
            crate::menu::MenuItem {
                key: Some('y'),
                label: "all in scope".into(),
                note: Some(format!(
                    "marks {unread} unread read and acks {needs_you} needs-you"
                )),
                choice: crate::menu::MenuChoice::Confirm {
                    tag: "notifications-clear-all",
                    arg: String::new(),
                },
                danger: true,
            },
            crate::menu::MenuItem {
                key: Some('n'),
                label: "cancel".into(),
                note: None,
                choice: crate::menu::MenuChoice::Dismiss,
                danger: false,
            },
        ],
        0,
    ))
}

/// Visible unread inbox ids, preserving display order. `None` means no filter
/// is active; `Some(Vec::new())` means the active filter has no unread matches.
pub(crate) fn filtered_unread_ids(
    panel: &crate::panel::PanelData,
    ui: &crate::panel::PanelUi,
) -> Option<Vec<i64>> {
    if ui.notifications_filter.is_empty() {
        return None;
    }
    Some(
        crate::panel::sections::notifications::visible_indices(panel, ui)
            .into_iter()
            .filter_map(|index| panel.notifications.get(index))
            .filter(|notification| !notification.read)
            .map(|notification| notification.id)
            .collect(),
    )
}

/// Mark only the confirmed filtered rows read. Live needs-you signals are
/// deliberately untouched by this subset operation.
pub(crate) fn mark_read_ids(
    model: &mut FrameModel,
    ids: &[i64],
    tx: &UnboundedSender<RefreshKind>,
    waker: &TerminalWaker,
) {
    let ids = ids.to_vec();
    let epoch = crate::hydrate_feed::issue_notification_write();
    model.panel.mark_read_ids_at(epoch, ids.iter().copied());
    let worker_ids = ids.clone();
    let tx = tx.clone();
    let waker = waker.clone();
    tokio::task::spawn_blocking(move || {
        match thegn_core::db::Db::open() {
            Ok(db) => {
                for id in worker_ids {
                    if let Err(error) = db.mark_notification_read(id) {
                        tracing::debug!(target: "thegn::attention", %error, id, "could not mark filtered notification read");
                    }
                }
            }
            Err(error) => {
                tracing::debug!(target: "thegn::attention", %error, "could not open database for filtered notification clear");
            }
        }
        crate::hydrate_feed::commit_notification_write(epoch);
        if tx.send(RefreshKind::Model).is_ok()
            && let Err(error) = waker.wake()
        {
            tracing::debug!(target: "thegn::attention", %error, "could not wake loop after filtered notification clear");
        }
    });
    model.status = format!("Marked {} filtered as read", ids.len());
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::attention::{AttentionReason, AttentionTier};

    #[test]
    fn clear_all_confirm_is_absent_for_empty_inbox() {
        assert!(clear_all_confirm(&FrameModel::default(), false, &[]).is_none());
    }

    #[test]
    fn clear_all_confirm_picks_tagged_confirmation() {
        let mut model = FrameModel::default();
        model
            .panel
            .notifications
            .push(thegn_core::notification::Notification {
                id: 1,
                kind: thegn_core::notification::NotificationKind::Assigned,
                source_ref: "THE-1".into(),
                message: "assigned".into(),
                created_at_ms: thegn_core::util::now(),
                read: false,
                worktree_path: String::new(),
            });
        let mut menu = clear_all_confirm(&model, false, &[]).expect("confirm menu");
        assert_eq!(
            menu.handle_key(
                &termwiz::input::KeyCode::Char('y'),
                termwiz::input::Modifiers::NONE,
            ),
            crate::menu::MenuOutcome::Pick(crate::menu::MenuChoice::Confirm {
                tag: "notifications-clear-all",
                arg: String::new(),
            })
        );
    }

    fn notification(id: i64, message: &str, read: bool) -> thegn_core::notification::Notification {
        thegn_core::notification::Notification {
            id,
            kind: thegn_core::notification::NotificationKind::Assigned,
            source_ref: String::new(),
            message: message.into(),
            created_at_ms: id,
            read,
            worktree_path: String::new(),
        }
    }

    #[test]
    fn filtered_unread_ids_matches_visible_unread_rows() {
        let mut model = FrameModel::default();
        model.panel.notifications = vec![
            notification(1, "needle first", false),
            notification(2, "needle read", true),
            notification(3, "unrelated", false),
            notification(4, "needle last", false),
        ];
        let ui = crate::panel::PanelUi {
            notifications_filter: "needle".into(),
            ..Default::default()
        };
        assert_eq!(filtered_unread_ids(&model.panel, &ui), Some(vec![1, 4]));
    }

    #[test]
    fn filtered_unread_ids_preserves_active_filter_with_no_unread_matches() {
        let mut model = FrameModel::default();
        model.panel.notifications = vec![
            notification(1, "needle read", true),
            notification(2, "unrelated unread", false),
        ];
        let ui = crate::panel::PanelUi {
            notifications_filter: "needle".into(),
            ..Default::default()
        };
        assert_eq!(filtered_unread_ids(&model.panel, &ui), Some(Vec::new()));

        let unfiltered_ui = crate::panel::PanelUi::default();
        assert_eq!(filtered_unread_ids(&model.panel, &unfiltered_ui), None);
    }

    #[test]
    fn stale_notification_hydration_keeps_optimistic_read_until_epoch_commits() {
        let failure_notification = |id, message, read| {
            let mut row = notification(id, message, read);
            row.kind = thegn_core::notification::NotificationKind::ProcessFailed;
            row
        };
        let mut loop_panel = crate::panel::PanelData {
            notifications: vec![failure_notification(1, "cleared", false)],
            ..Default::default()
        };
        loop_panel.mark_read_ids_at(7, [1]);
        assert_eq!(loop_panel.unread_notifications, 0);

        let mut stale_hydration = crate::panel::PanelData {
            notifications: vec![
                failure_notification(1, "cleared", false),
                failure_notification(2, "new unread", false),
            ],
            notifications_epoch: 6,
            ..Default::default()
        };
        assert!(stale_hydration.reconcile_pending_reads(&loop_panel));
        assert!(stale_hydration.notifications[0].read);
        assert!(!stale_hydration.notifications[1].read);
        assert_eq!(stale_hydration.unread_notifications, 1);

        let mut committed_hydration = crate::panel::PanelData {
            notifications: vec![
                failure_notification(1, "cleared", true),
                failure_notification(3, "genuinely new", false),
            ],
            notifications_epoch: 7,
            // What hydration computed for this snapshot; a committed epoch is taken as-is.
            unread_notifications: 1,
            ..Default::default()
        };
        assert!(!committed_hydration.reconcile_pending_reads(&stale_hydration));
        assert!(committed_hydration.notifications[0].read);
        assert!(!committed_hydration.notifications[1].read);
        assert_eq!(committed_hydration.unread_notifications, 1);
    }

    #[test]
    fn clear_all_confirm_offers_filtered_subset_first() {
        let mut model = FrameModel::default();
        model.panel.notifications = vec![
            notification(11, "one", false),
            notification(12, "two", false),
        ];
        let mut menu = clear_all_confirm(&model, false, &[11, 12]).expect("confirm menu");
        assert_eq!(menu.selected(), 0);
        assert_eq!(
            menu.handle_key(
                &termwiz::input::KeyCode::Enter,
                termwiz::input::Modifiers::NONE,
            ),
            crate::menu::MenuOutcome::Pick(crate::menu::MenuChoice::Confirm {
                tag: "notifications-clear-filtered",
                arg: "11,12".into(),
            })
        );
        assert_eq!(
            menu.handle_key(
                &termwiz::input::KeyCode::Char('y'),
                termwiz::input::Modifiers::NONE,
            ),
            crate::menu::MenuOutcome::Pick(crate::menu::MenuChoice::Confirm {
                tag: "notifications-clear-all",
                arg: String::new(),
            })
        );
    }

    fn score(tier: AttentionTier) -> AttentionScore {
        AttentionScore {
            tier,
            sub: 0,
            reason: AttentionReason::AgentNeedsInput,
            since: None,
            episode: 0,
        }
    }

    /// Regression: `Alt a` must walk the *whole* needs-you ring. It used to
    /// cycle over the display list (which hides the active tab), so the cursor
    /// never had a position to advance from and every jump landed on the head:
    /// two worktrees ping-ponged and a third was unreachable.
    #[test]
    fn next_target_cycles_through_every_needs_you_worktree() {
        use crate::session::{GroupKind, Session, WorktreeGroup};
        use crate::sidebar::{RowKind, RowTarget, SidebarRow};

        let mut model = FrameModel::default();
        let st = &mut model.sidebar_status;
        for (i, p) in ["/wt/b", "/wt/c", "/wt/d"].iter().enumerate() {
            st.attention
                .insert((*p).into(), score(AttentionTier::Blocked));
            st.attention_ranks.insert((*p).into(), i as u32);
        }
        for (i, p) in ["/wt/b", "/wt/c", "/wt/d"].iter().enumerate() {
            model.sidebar_rows.push(SidebarRow {
                folder_gone: false,
                worktree_path: Some((*p).into()),
                tab_target: Some(RowTarget::Tab(i, 0)),
                ..SidebarRow::base(RowKind::Worktree, 1, &p[4..], "app")
            });
        }
        let mut session = Session::default();
        for p in ["/wt/b", "/wt/c", "/wt/d"] {
            session
                .worktrees
                .push(WorktreeGroup::new(&p[4..], GroupKind::Branch, p));
        }

        let mut visited = Vec::new();
        for _ in 0..3 {
            let (target, _) = next_target(&model, &session).expect("a target");
            let RowTarget::Tab(g, _) = target else {
                panic!("tab target")
            };
            session.active = g;
            visited.push(session.worktrees[g].path.clone());
        }
        assert_eq!(
            visited,
            vec!["/wt/c", "/wt/d", "/wt/b"],
            "three jumps from b must visit c, d, then wrap to b"
        );
    }

    /// Regression: `Alt a` is scoped to the active repo (docs/help/bars.md
    /// "Scope: this repo by default"). It used to cycle over the unscoped ack
    /// set and jump straight into a sibling repo's worktree.
    #[test]
    fn next_target_stays_in_the_active_repo() {
        use crate::session::{GroupKind, Session, WorktreeGroup};
        use crate::sidebar::{RowKind, RowTarget, SidebarRow};

        let mut model = two_repo_model();
        // `/wt/mine2` is in scope and needs you; `/wt/theirs` (rank 1) is not.
        model
            .sidebar_status
            .attention
            .insert("/wt/mine2".into(), score(AttentionTier::Waiting));
        model
            .sidebar_status
            .attention_ranks
            .insert("/wt/mine2".into(), 2);
        model
            .sidebar_status
            .repo_scope
            .as_mut()
            .unwrap()
            .insert("/wt/mine2".into());
        let mut session = Session::default();
        for (i, p) in ["/wt/mine", "/wt/theirs", "/wt/mine2"].iter().enumerate() {
            model.sidebar_rows.push(SidebarRow {
                folder_gone: false,
                worktree_path: Some((*p).into()),
                tab_target: Some(RowTarget::Tab(i, 0)),
                ..SidebarRow::base(RowKind::Worktree, 1, &p[4..], "app")
            });
            session
                .worktrees
                .push(WorktreeGroup::new(&p[4..], GroupKind::Branch, *p));
        }
        session.active = 0;
        let (target, _) = next_target(&model, &session).expect("an in-scope target");
        assert_eq!(target, RowTarget::Tab(2, 0), "skips the sibling repo");

        // Nothing in scope but the active worktree: no jump (the caller then
        // reports the "elsewhere" count instead).
        model.sidebar_status.attention.remove("/wt/mine2");
        assert!(next_target(&model, &session).is_none());

        // Widened (`repo_scope: None`): the sibling repo is reachable again.
        model.sidebar_status.repo_scope = None;
        let (target, _) = next_target(&model, &session).expect("widened target");
        assert_eq!(target, RowTarget::Tab(1, 0));
    }

    #[test]
    fn terminal_clear_matches_hydration_and_preserves_sibling_unread() {
        use thegn_core::store::{NotificationStore, WorkspaceStore};

        let previous_all = crate::panel::scope::system_all();
        crate::panel::scope::set_system_all(false);
        let db = thegn_core::db::Db::open_memory().unwrap();
        let cwd = std::env::current_dir().unwrap();
        let repo_root = thegn_core::repo::main_worktree(&cwd).unwrap_or(cwd);
        let repo = repo_root.to_string_lossy().into_owned();
        db.put_worktree("app/a", &repo, "/wt/a", "a", None, None)
            .unwrap();
        db.put_worktree("sibling/b", "/sibling/repo", "/wt/sibling", "b", None, None)
            .unwrap();
        db.put_notification("assigned", "repo-row", "repo row", "/wt/a")
            .unwrap();
        db.put_notification(
            "assigned",
            "sibling-row",
            "sibling row",
            "/wt/sibling",
        )
        .unwrap();

        let mut session = crate::session::Session::default();
        session.worktrees.push(crate::session::WorktreeGroup::terminal("prod"));
        let mut model = FrameModel::default();
        let clear_scope = notification_clear_scope(&session, false);
        assert_eq!(clear_scope, NotificationClearScope::Repo(cwd));

        let mut hydrated = crate::panel::PanelData::default();
        crate::hydrate_feed::populate_notifications(
            &db,
            &repo_root,
            &thegn_core::config::Config::default(),
            &mut hydrated,
        );
        assert_eq!(hydrated.notifications.len(), 1);
        let visible_ids: Vec<i64> = hydrated.notifications.iter().map(|row| row.id).collect();
        clear_notifications(&db, &clear_scope, &visible_ids);

        let mut rehydrated = crate::panel::PanelData::default();
        crate::hydrate_feed::populate_notifications(
            &db,
            &repo_root,
            &thegn_core::config::Config::default(),
            &mut rehydrated,
        );
        assert!(rehydrated.notifications[0].read, "repo row stays read after hydration");
        assert_eq!(
            db.get_unread_notifications()
                .unwrap()
                .iter()
                .map(|row| row.worktree_path.as_str())
                .collect::<Vec<_>>(),
            vec!["/wt/sibling"],
            "registered sibling repo row stays unread"
        );
        crate::panel::scope::set_system_all(previous_all);
    }

    #[test]
    fn unresolved_and_widened_clear_scopes_persist_at_the_db_boundary() {
        use thegn_core::store::NotificationStore;

        let db = thegn_core::db::Db::open_memory().unwrap();
        let visible = db
            .put_notification("assigned", "visible", "visible", "/wt/a")
            .unwrap();
        db.put_notification("assigned", "other", "other", "/wt/b")
            .unwrap();
        clear_notifications(&db, &NotificationClearScope::VisibleRows, &[visible]);
        assert_eq!(
            db.get_unread_notifications()
                .unwrap()
                .iter()
                .map(|row| row.worktree_path.as_str())
                .collect::<Vec<_>>(),
            vec!["/wt/b"]
        );

        clear_notifications(&db, &NotificationClearScope::All, &[]);
        assert!(db.get_unread_notifications().unwrap().is_empty());
    }

    #[test]
    fn needs_user_filters_and_orders_by_rank() {
        let mut model = FrameModel::default();
        let st = &mut model.sidebar_status;
        st.attention
            .insert("/wt/a".into(), score(AttentionTier::Waiting));
        st.attention
            .insert("/wt/b".into(), score(AttentionTier::Blocked));
        st.attention
            .insert("/wt/c".into(), score(AttentionTier::Working)); // not needs_user
        st.attention_ranks.insert("/wt/b".into(), 0);
        st.attention_ranks.insert("/wt/a".into(), 1);
        st.attention_ranks.insert("/wt/c".into(), 2);
        let v = needs_user_ordered(&model);
        let paths: Vec<&str> = v.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(paths, vec!["/wt/b", "/wt/a"]);
    }

    /// Build a model with two repos' worktrees needing the user, scoped to the
    /// first. `/wt/mine` is in scope, `/wt/theirs` is not.
    fn two_repo_model() -> FrameModel {
        let mut model = FrameModel::default();
        let st = &mut model.sidebar_status;
        st.attention
            .insert("/wt/mine".into(), score(AttentionTier::Blocked));
        st.attention
            .insert("/wt/theirs".into(), score(AttentionTier::Failure));
        st.attention_ranks.insert("/wt/mine".into(), 0);
        st.attention_ranks.insert("/wt/theirs".into(), 1);
        st.repo_scope = Some(["/wt/mine".to_string()].into_iter().collect());
        model
    }

    #[test]
    fn needs_user_excludes_other_repos_unless_widened() {
        let model = two_repo_model();

        let scoped: Vec<String> = needs_user_ordered(&model)
            .into_iter()
            .map(|(p, _)| p)
            .collect();
        assert_eq!(scoped, vec!["/wt/mine"], "a sibling repo must not nag here");
        let out: Vec<String> = needs_user_out_of_scope(&model)
            .into_iter()
            .map(|(p, _)| p)
            .collect();
        assert_eq!(out, vec!["/wt/theirs"], "but it stays visible as a rollup");

        // `repo_scope: None` is what both the "show everything" toggle and an
        // unresolvable active repo produce: scope nothing, and then there is no
        // "out of scope" left over. Fail-open is the point — a scoping bug must
        // never hide a signal that needs the user.
        let mut open = two_repo_model();
        open.sidebar_status.repo_scope = None;
        assert_eq!(needs_user_ordered(&open).len(), 2);
        assert!(needs_user_out_of_scope(&open).is_empty());
    }

    #[test]
    fn ack_set_includes_the_active_worktree_display_set_does_not() {
        let mut model = two_repo_model();
        // Mark `/wt/mine` as the focused row.
        model.sidebar_rows.push(crate::sidebar::SidebarRow {
            folder_gone: false,
            active: true,
            worktree_path: Some("/wt/mine".into()),
            ..crate::sidebar::SidebarRow::base(crate::sidebar::RowKind::Worktree, 1, "mine", "app")
        });

        // Display: the tab you're on never self-nags.
        assert!(
            needs_user_ordered(&model).is_empty(),
            "the active worktree is hidden from the nag list"
        );
        // Ack: it must still be acknowledged, or its signal re-nags the moment
        // focus moves — which is what made it reappear after a restart.
        let acked: Vec<String> = needs_user_for_ack(&model)
            .into_iter()
            .map(|(p, _)| p)
            .collect();
        // The out-of-scope worktree is acked too: the popup shows it under
        // "Other repos" and binds `a` on that row, so clear-all must cover it.
        assert_eq!(acked, vec!["/wt/mine", "/wt/theirs"]);

        // Already-acked worktrees drop out of the ack set (no pointless rewrite).
        model.sidebar_status.acked.insert("/wt/mine".into());
        model.sidebar_status.acked.insert("/wt/theirs".into());
        assert!(needs_user_for_ack(&model).is_empty());
    }
}
