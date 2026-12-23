//! Statusbar badge chips (the always-on right-cluster indicators), extracted
//! from `chrome::statusbar_items` (chrome.rs is pinned by the file-size
//! ratchet). Each `push_*` appends its chip(s) to the ordered item list; all
//! stay silent when clean (the "clean is quiet" posture).

use crate::chrome::{BarBadge, BarItemId, FrameModel};
use crate::seg::{Seg, Tok};
use thegn_core::theme::Hue;

/// **The** attention chip — the one statusbar signal that something needs the
/// user. Counts the live (under a day old) needs-you and alert items the
/// unified popup shows (attention tiers T0–T2 for this repo's worktrees, plus
/// unread alert-priority inbox rows not already covered by one of those worktrees):
/// red while anything is blocked/failing, amber when only finished work waits.
/// When nothing needs the user but notice-priority unread rows exist, a quiet
/// blue `✉ N` inbox count takes its place; info-priority rows never show.
/// Activating it opens the unified surface; `Alt a` jumps to the next item.
///
/// Appends a dim ` +N ` when other repos have needs-you worktrees too, so
/// scoping is visible rather than silent. `g` in the System tab widens both.
///
/// Everything comes from `crate::handlers::attention::rollup`, deliberately
/// not a filter of its own: there used to be two chips (this `✋` and a `⚑`
/// inbox flag) fed by two predicates, and one failed pane lit both.
pub(crate) fn push_attention_badge(model: &FrameModel, items: &mut Vec<(BarItemId, Vec<Seg>)>) {
    use crate::chrome::S;
    let r = crate::handlers::attention::rollup(model);
    let count = r.count();
    let g = crate::caps::active_glyphs();
    let hand = g.attention;
    let mut segs = Vec::new();
    if count > 0 {
        let hue = if r.urgent() { Hue::Red } else { Hue::Amber };
        segs.push(Seg::chip(Tok::Hue(hue), format!(" {hand} {count} ")));
    } else if r.elsewhere == 0 && r.notices > 0 {
        // Nothing urgent anywhere: the neutral inbox count, blue and quiet.
        segs.push(Seg::chip(
            Tok::Hue(Hue::Blue),
            format!(" {} {} ", g.mail, r.notices),
        ));
    }
    if r.elsewhere > 0 {
        // Dim, and outside the hued chip: another repo needing you is context,
        // never this repo's alarm.
        segs.push(Seg::chip(
            Tok::Slot(S::Dim),
            if count == 0 {
                format!(" {hand} +{} ", r.elsewhere)
            } else {
                format!("+{} ", r.elsewhere)
            },
        ));
    }
    if segs.is_empty() {
        return;
    }
    items.push((BarItemId::Badge(BarBadge::Attention), segs));
}

/// The always-on daemon/status chip — one glyph, no word, pinned to the far
/// right of the statusbar (pushed last by `statusbar_items`). Unlike the other
/// badges it is *never* silent: it is a persistent affordance whose glyph
/// reports the program's daemon relationship, and activating it opens the
/// expanded status modal (`detail.rs`). States (ASCII fallbacks in parens):
///
/// - **NonPersist** — dim `○` (`o`): the focused pane runs inline; quit ends it.
/// - **Persist** — teal `◆` (`*`): the focused pane is daemon-backed (quit
///   detaches, relaunch reattaches).
/// - **Server** — blue `▲` (`^`): this instance's daemon serves remote clients.
/// - **Client** — purple `▽` (`v`): attached to a remote pane daemon.
pub(crate) fn push_daemon_chip(model: &FrameModel, items: &mut Vec<(BarItemId, Vec<Seg>)>) {
    use crate::chrome::{DaemonChipState, S};
    let g = crate::caps::active_glyphs();
    let (glyph, tone) = match model.daemon_state {
        DaemonChipState::NonPersist => (g.dot_hollow, Tok::Slot(S::Dim)),
        DaemonChipState::Persist => (g.diamond_filled, Tok::Hue(Hue::Teal)),
        DaemonChipState::Server => (g.role_server, Tok::Hue(Hue::Blue)),
        DaemonChipState::Client => (g.role_client, Tok::Hue(Hue::Purple)),
        // A crashed/wedged daemon: a red warning glyph, so degradation is
        // visible without `THEGN_LOG`. Activating the chip runs the probe.
        DaemonChipState::Error => (g.warn, Tok::Hue(Hue::Red)),
    };
    items.push((
        BarItemId::Badge(BarBadge::Persist),
        vec![Seg::chip(tone, format!(" {glyph} "))],
    ));
}

/// Offline chip: an amber `⚑ offline` while the app-wide connectivity holder
/// reports offline (auto-detected or `[network] mode = offline`). Silent when
/// online/unknown (clean is quiet). Signals that remote refreshes (PR/CI/issues)
/// and network MCPs are paused; local git/DB caches are served stale.
pub(crate) fn push_network_chip(model: &FrameModel, items: &mut Vec<(BarItemId, Vec<Seg>)>) {
    use thegn_core::connectivity::Connectivity;
    if model.connectivity != Connectivity::Offline {
        return;
    }
    let flag = crate::caps::active_glyphs().warn;
    items.push((
        BarItemId::Badge(BarBadge::Network),
        vec![Seg::chip(
            Tok::Hue(Hue::Amber),
            format!(
                " {flag} {} ",
                crate::i18n_surface::status(crate::i18n_surface::StatusText::Offline)
            ),
        )],
    ));
}

/// CI rollup badge (AV group, item 158): a red ✗ chip when workflows are
/// *currently* failing, an amber ● chip while runs are in flight; silent when
/// all green (mirrors the "clean is quiet" notification posture). Only when CI
/// is configured and the cache is warm (`ci_runs` non-empty). Counts come from
/// `current_summary` — each workflow judged by its most recent run — so
/// historical failures don't pin the badge red.
pub(crate) fn push_ci_badge(model: &FrameModel, items: &mut Vec<(BarItemId, Vec<Seg>)>) {
    if model.panel.ci_runs.is_empty() {
        return;
    }
    let cur = thegn_core::ci::current_summary(&model.panel.ci_runs);
    let fail = cur.failed;
    let running = cur.running;
    if fail > 0 {
        items.push((
            BarItemId::Badge(BarBadge::Ci),
            vec![Seg::chip(
                Tok::Hue(Hue::Red),
                format!(" {} {fail} CI ", crate::caps::active_glyphs().cross),
            )],
        ));
    } else if running > 0 {
        items.push((
            BarItemId::Badge(BarBadge::Ci),
            vec![Seg::chip(
                Tok::Hue(Hue::Amber),
                format!(" {} {running} CI ", crate::caps::active_glyphs().dot_filled),
            )],
        ));
    }
}

/// Return the active workspace's merge-queue rollup. Queue rows are global in
/// the cache, so retain the existing repo scope before applying core policy.
fn mq_rollup(model: &FrameModel) -> Option<thegn_core::merge_queue_view::MqRollup> {
    let scope = model.sidebar_status.repo_scope.as_ref();
    thegn_core::merge_queue_view::rollup(model.panel.merge_queue.iter().filter_map(|r| {
        if scope.is_none_or(|s| s.contains(&r.worktree)) {
            thegn_core::attention::MqStatus::parse(&r.status)
        } else {
            None
        }
    }))
}

/// Render the compact queue indicator used by the ordinary `mq` widget.
/// Counts precede the tier marker, and marker glyphs use the existing queue
/// status/capability vocabulary.
pub(crate) fn push_mq_widget(model: &FrameModel, items: &mut Vec<(BarItemId, Vec<Seg>)>) {
    let Some(rollup) = mq_rollup(model) else {
        return;
    };
    let glyphs = crate::caps::active_glyphs();
    let (marker, tone) = match rollup.tier {
        thegn_core::merge_queue_view::MqTier::Blocked => (
            thegn_core::attention::MqStatus::Deferred.glyph(glyphs).0,
            Tok::Hue(Hue::Red),
        ),
        thegn_core::merge_queue_view::MqTier::Working => (
            thegn_core::attention::MqStatus::Folding.glyph(glyphs).0,
            Tok::Hue(Hue::Amber),
        ),
        thegn_core::merge_queue_view::MqTier::Populated => (
            thegn_core::attention::MqStatus::Queued.glyph(glyphs).0,
            Tok::Slot(crate::chrome::S::Dim),
        ),
    };
    items.push((
        BarItemId::Widget("mq".into()),
        vec![Seg::chip(tone, format!(" {} {marker} MQ ", rollup.count))],
    ));
}

/// Compatibility helper for the old unit-test call site. The default bar
/// never emits the legacy badge; configured `mq` uses `push_mq_widget`.
#[cfg(test)]
fn push_mq_badge(model: &FrameModel, items: &mut Vec<(BarItemId, Vec<Seg>)>) {
    push_mq_widget(model, items);
}

/// PR-queue badge, with the same grammar as the merge queue's so the two read
/// alike: red when a pull request needs you, amber while thegn is working on
/// one, dim when the queue is merely populated, silent when empty.
///
/// `blocked_review` is deliberately NOT red — awaiting a colleague's review is
/// the normal resting state of a healthy pull request, and a permanently red
/// statusbar teaches people to ignore it.
pub(crate) fn push_prq_badge(model: &FrameModel, items: &mut Vec<(BarItemId, Vec<Seg>)>) {
    let glyphs = crate::caps::active_glyphs();
    let q = &model.panel.pr_queue;
    let blocked = q
        .iter()
        .filter(|r| {
            matches!(
                r.status.as_str(),
                "needs_human" | "blocked_ci" | "blocked_conflict"
            )
        })
        .count();
    let working = q
        .iter()
        .filter(|r| matches!(r.status.as_str(), "agent_running" | "merging"))
        .count();
    let idle = q
        .iter()
        .filter(|r| matches!(r.status.as_str(), "watching" | "blocked_review" | "ready"))
        .count();
    if blocked > 0 {
        items.push((
            BarItemId::Badge(BarBadge::PrQueue),
            vec![Seg::chip(
                Tok::Hue(Hue::Red),
                format!(" {} {blocked} PR ", glyphs.flag),
            )],
        ));
    } else if working > 0 {
        items.push((
            BarItemId::Badge(BarBadge::PrQueue),
            vec![Seg::chip(
                Tok::Hue(Hue::Amber),
                format!(" {} {working} PR ", glyphs.pr_queue),
            )],
        ));
    } else if idle > 0 {
        items.push((
            BarItemId::Badge(BarBadge::PrQueue),
            vec![Seg::chip(
                Tok::Slot(crate::chrome::S::Dim),
                format!(" {} {idle} PR ", glyphs.pr_queue),
            )],
        ));
    }
}

/// AI-account usage chip (`[usage]`): the configured rate-limit window, toned
/// by severity at the configured thresholds. Activating it opens the full
/// per-account overlay.
///
/// Unlike the other badges this one is **not** silent when healthy. The rest of
/// the cluster follows "clean is quiet" because they report exceptions — a
/// failing queue, a full disk. This one is a live gauge: its whole job is to
/// answer "how much have I got left" at a glance, and a gauge that only appears
/// once you are nearly out has already stopped being useful. `[usage] statusbar
/// = false` turns it off.
///
/// Still silent when there is nothing to report: before the first poll lands, or
/// when every account is unreadable — a chip reading `0%` would be a lie about
/// an account we simply cannot see.
pub(crate) fn push_usage_badge(model: &FrameModel, items: &mut Vec<(BarItemId, Vec<Seg>)>) {
    let cfg = &model.usage_cfg;
    if !cfg.enabled || !cfg.statusbar {
        return;
    }
    let visible: Vec<_> = model
        .usage
        .iter()
        .filter(|account| !thegn_core::usage::account_hidden(&cfg.hidden, account))
        .collect();
    let account_for_home = |name: &str| {
        cfg.accounts
            .iter()
            .find(|configured| configured.provider == "claude" && configured.name == name)
            .and_then(|configured| {
                let configured_home = thegn_core::util::expand_tilde(&configured.dir);
                visible.iter().copied().find(|account| {
                    account.provider == "claude"
                        && account.home.as_deref().is_some_and(|home| {
                            lexical_usage_home(home)
                                == lexical_usage_home(std::path::Path::new(&configured_home))
                        })
                })
            })
    };
    let profile = thegn_core::profile::name();
    let account = if !cfg.statusbar_account.is_empty() {
        let requested = cfg.statusbar_account.as_str();
        account_for_home(requested).or_else(|| stable_alias_match(&visible, requested, None))
    } else if cfg.statusbar_window == "worst" {
        None
    } else {
        account_for_home(&profile).or_else(|| {
            stable_alias_match(&visible, &profile, Some("claude"))
        })
    };
    let accounts: Vec<_> = if cfg.statusbar_account.is_empty()
        && cfg.statusbar_window == "worst"
    {
        visible.clone()
    } else if let Some(account) = account {
        vec![account]
    } else if cfg.statusbar_account.is_empty() {
        let claude: Vec<_> = visible
            .iter()
            .copied()
            .filter(|account| account.provider == "claude")
            .collect();
        claude.first().copied().into_iter().collect()
    } else {
        Vec::new()
    };
    let Some((account, w)) = accounts
        .iter()
        .flat_map(|account| {
            account.windows.iter().filter_map(move |window| {
                let selected = match cfg.statusbar_window.as_str() {
                    "general" => window.scope() == thegn_core::usage::UsageWindowScope::General,
                    "worst" => true,
                    label => window.label == label,
                };
                selected.then_some((*account, window))
            })
        })
        .fold(
            None,
            |best: Option<(&thegn_core::usage::AccountUsage, &thegn_core::usage::UsageWindow)>,
             candidate| match best {
                Some((_, current)) if current.used_percent >= candidate.1.used_percent => best,
                _ => Some(candidate),
            },
        )
    else {
        return;
    };
    let stale = account.stale;
    let tone = if stale {
        Tok::Slot(crate::chrome::S::Dim)
    } else {
        Tok::Hue(
            match thegn_core::usage::tone_at(w.used_percent, cfg.warn_percent, cfg.crit_percent) {
                thegn_core::usage::UsageTone::Ok => Hue::Green,
                thegn_core::usage::UsageTone::Warn => Hue::Amber,
                thegn_core::usage::UsageTone::Crit => Hue::Red,
            },
        )
    };
    let now = thegn_core::util::now();
    let age = if stale {
        account
            .fetched_at
            .map(|at| format!(" as of {} ago", thegn_core::usage::fmt_age_ago(at, now)))
            .unwrap_or_default()
    } else {
        String::new()
    };
    let provider_label = account.provider.as_str();
    let segs = vec![Seg::chip(
        tone,
        format!(
            " {provider_label} {:.0}% {} {}{age} ",
            w.used_percent,
            crate::caps::active_glyphs().middot,
            w.label
        ),
    )];
    items.push((BarItemId::Badge(BarBadge::Usage), segs));
}

fn lexical_usage_home(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut normalized = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn stable_alias_match<'a>(
    visible: &[&'a thegn_core::usage::AccountUsage],
    requested: &str,
    provider: Option<&str>,
) -> Option<&'a thegn_core::usage::AccountUsage> {
    visible
        .iter()
        .copied()
        .filter(|account| {
            provider.is_none_or(|provider| account.provider == provider)
                && (account.account_label == requested || account.key == requested)
        })
        .min_by(|left, right| {
            left.key
                .cmp(&right.key)
                .then_with(|| left.home.cmp(&right.home))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::attention::{AttentionReason, AttentionScore, AttentionTier};

    fn score(tier: AttentionTier) -> AttentionScore {
        AttentionScore {
            tier,
            sub: 0,
            reason: AttentionReason::AgentWaiting,
            since: None,
            episode: 0,
        }
    }

    fn chip_text(items: &[(BarItemId, Vec<Seg>)]) -> String {
        items
            .iter()
            .flat_map(|(_, segs)| segs.iter().map(|s| s.text.clone()))
            .collect()
    }

    /// The badge used to carry its own copy of the needs-you predicate, which
    /// could drift from the popup's. Lock them together.
    #[test]
    fn attention_badge_count_equals_needs_user_ordered() {
        let mut model = FrameModel::default();
        let st = &mut model.sidebar_status;
        for (p, tier) in [
            ("/wt/a", AttentionTier::Blocked),
            ("/wt/b", AttentionTier::Waiting),
            ("/wt/c", AttentionTier::Working), // not needs_user
            ("/wt/d", AttentionTier::Failure), // acked
        ] {
            st.attention.insert(p.into(), score(tier));
        }
        st.acked.insert("/wt/d".into());

        let mut items = Vec::new();
        push_attention_badge(&model, &mut items);
        let n = crate::handlers::attention::needs_user_ordered(&model).len();
        assert_eq!(n, 2, "blocked + waiting; working and acked drop out");
        assert!(chip_text(&items).contains(&format!(" {n} ")));
        // Blocked ⇒ urgent ⇒ red. `Seg::chip` paints the hue as the background.
        assert!(
            items
                .iter()
                .any(|(_, segs)| segs.iter().any(|s| s.bg == Some(Tok::Hue(Hue::Red)))),
            "a blocked worktree must make the chip red"
        );

        // Nothing needing the user ⇒ silent (the "clean is quiet" posture).
        model.sidebar_status.attention.clear();
        let mut items = Vec::new();
        push_attention_badge(&model, &mut items);
        assert!(items.is_empty());
    }

    #[test]
    fn attention_badge_shows_out_of_scope_rollup() {
        let mut model = FrameModel::default();
        let st = &mut model.sidebar_status;
        st.attention
            .insert("/wt/mine".into(), score(AttentionTier::Waiting));
        st.attention
            .insert("/wt/theirs".into(), score(AttentionTier::Blocked));
        st.repo_scope = Some(["/wt/mine".to_string()].into_iter().collect());

        let mut items = Vec::new();
        push_attention_badge(&model, &mut items);
        let text = chip_text(&items);
        assert!(text.contains(" 1 "), "this repo's count: {text:?}");
        assert!(text.contains("+1"), "the other repo is rolled up: {text:?}");

        // With nothing local, the rollup alone still surfaces — scoping must not
        // make another repo's blocked worktree disappear entirely.
        model.sidebar_status.attention.remove("/wt/mine");
        let mut items = Vec::new();
        push_attention_badge(&model, &mut items);
        assert!(chip_text(&items).contains("+1"));

        // Widening (`repo_scope: None`, what the `g` toggle hydrates) folds the
        // rollup back into the real count.
        model.sidebar_status.repo_scope = None;
        let mut items = Vec::new();
        push_attention_badge(&model, &mut items);
        let text = chip_text(&items);
        assert!(text.contains(" 1 ") && !text.contains('+'), "{text:?}");
    }

    fn notif(
        id: i64,
        kind: thegn_core::notification::NotificationKind,
        path: &str,
        read: bool,
    ) -> thegn_core::notification::Notification {
        thegn_core::notification::Notification {
            id,
            kind,
            source_ref: "src".into(),
            message: "msg".into(),
            created_at_ms: thegn_core::util::now(),
            read,
            worktree_path: path.into(),
        }
    }

    /// The chip and the popup share one rollup: an unread alert row counts
    /// once even when its worktree already needs you; notice rows show only
    /// as the quiet inbox count; info and read rows never show.
    #[test]
    fn attention_badge_folds_inbox_alerts_into_one_chip() {
        use thegn_core::notification::NotificationKind as K;
        let mut model = FrameModel::default();
        model
            .sidebar_status
            .attention
            .insert("/wt/a".into(), score(AttentionTier::Waiting));
        model.panel.notifications = vec![
            notif(1, K::AgentFailed, "/wt/a", false), // covered by /wt/a ⇒ not double-counted
            notif(2, K::ProcessFailed, "", false),    // host-global alert ⇒ counts
            notif(3, K::TestFailed, "/wt/z", true),   // read ⇒ ignored
            notif(4, K::Mentioned, "", false),        // notice ⇒ not in the count
            notif(5, K::WorktreeCreated, "", false),  // info ⇒ never
        ];
        let mut items = Vec::new();
        push_attention_badge(&model, &mut items);
        let text = chip_text(&items);
        assert!(
            text.contains(" 2 "),
            "waiting worktree + host alert: {text:?}"
        );
        assert!(
            items[0].1[0].bg == Some(Tok::Hue(Hue::Red)),
            "an unread alert row makes the chip red"
        );

        // Only notices left ⇒ the quiet blue inbox count, not the hand.
        model.sidebar_status.attention.clear();
        model.panel.notifications = vec![notif(4, K::Mentioned, "", false)];
        let mut items = Vec::new();
        push_attention_badge(&model, &mut items);
        assert!(matches!(items[0].0, BarItemId::Badge(BarBadge::Attention)));
        assert_eq!(items[0].1[0].bg, Some(Tok::Hue(Hue::Blue)));
        assert!(chip_text(&items).contains(" 1 "));

        // Info-only ⇒ silent.
        model.panel.notifications = vec![notif(5, K::WorktreeCreated, "", false)];
        let mut items = Vec::new();
        push_attention_badge(&model, &mut items);
        assert!(items.is_empty());
    }

    /// A config override promoting a kind to `alert` must reach the chip the
    /// same way it reaches the counts (it used to be default-priority only).
    #[test]
    fn attention_badge_honours_effective_priority_override() {
        use thegn_core::notification::{NotificationKind as K, Priority};
        let mut model = FrameModel::default();
        model.panel.notifications = vec![notif(1, K::AgentDone, "", false)];
        model
            .panel
            .notification_priority
            .insert(K::AgentDone.as_str(), Priority::Alert);
        let mut items = Vec::new();
        push_attention_badge(&model, &mut items);
        assert_eq!(items[0].1[0].bg, Some(Tok::Hue(Hue::Red)));
    }

    /// The optimistic clear: marking rows read in the model drops the chip on
    /// the next frame (the rehydrate later lands on the same state).
    #[test]
    fn attention_badge_drops_on_optimistic_mark_read() {
        use thegn_core::notification::NotificationKind as K;
        let mut model = FrameModel::default();
        model.panel.notifications = vec![
            notif(1, K::AgentFailed, "", false),
            notif(2, K::Mentioned, "", false),
        ];
        let mut items = Vec::new();
        push_attention_badge(&model, &mut items);
        assert_eq!(items[0].1[0].bg, Some(Tok::Hue(Hue::Red)));
        model.panel.mark_read_where(|n| n.id == 1);
        let mut items = Vec::new();
        push_attention_badge(&model, &mut items);
        assert_eq!(
            items[0].1[0].bg,
            Some(Tok::Hue(Hue::Blue)),
            "only the notice left"
        );
        assert_eq!(model.panel.alert_notifications, 0);
        assert_eq!(model.panel.unread_notifications, 1);
        model.panel.mark_read_where(|_| true);
        let mut items = Vec::new();
        push_attention_badge(&model, &mut items);
        assert!(items.is_empty());
    }

    #[test]
    fn ci_badge_reflects_current_state_not_history() {
        use thegn_core::ci::{CiRun, CiState};
        let run = |id: &str, name: &str, state| CiRun {
            id: id.into(),
            name: name.into(),
            state,
            ..Default::default()
        };
        let mut model = FrameModel::default();
        // Newest-first: the "ci" workflow passes now but failed twice before —
        // the badge must stay quiet (the old all-runs count showed "✗ 2 CI").
        model.panel.ci_runs = vec![
            run("4", "ci", CiState::Pass),
            run("3", "ci", CiState::Fail),
            run("2", "ci", CiState::Fail),
        ];
        let mut items = Vec::new();
        push_ci_badge(&model, &mut items);
        assert!(items.is_empty(), "green-now pipeline must be quiet");
        // A currently-failing workflow counts exactly once.
        model
            .panel
            .ci_runs
            .insert(0, run("9", "lint", CiState::Fail));
        push_ci_badge(&model, &mut items);
        assert!(chip_text(&items).contains(" 1 CI"));
    }

    #[test]
    fn daemon_chip_is_always_shown_and_hues_by_state() {
        use crate::chrome::{DaemonChipState, S};
        let tone_for = |state: DaemonChipState| {
            let model = FrameModel {
                daemon_state: state,
                ..Default::default()
            };
            let mut items = Vec::new();
            push_daemon_chip(&model, &mut items);
            // Never silent — the daemon chip is a persistent affordance.
            assert_eq!(items.len(), 1, "{state:?} must always emit a chip");
            assert!(matches!(items[0].0, BarItemId::Badge(BarBadge::Persist)));
            // A glyph-only chip: exactly one seg, no label word (just ` X `).
            let text = chip_text(&items);
            assert_eq!(
                text.chars().filter(|c| !c.is_whitespace()).count(),
                1,
                "{text:?}"
            );
            items[0].1[0].bg.unwrap()
        };
        // The default (inline pane, no daemon) is a quiet dim chip.
        assert_eq!(tone_for(DaemonChipState::NonPersist), Tok::Slot(S::Dim));
        assert_eq!(tone_for(DaemonChipState::Persist), Tok::Hue(Hue::Teal));
        assert_eq!(tone_for(DaemonChipState::Server), Tok::Hue(Hue::Blue));
        assert_eq!(tone_for(DaemonChipState::Client), Tok::Hue(Hue::Purple));
        // A crashed/wedged daemon renders red — visible without THEGN_LOG.
        assert_eq!(tone_for(DaemonChipState::Error), Tok::Hue(Hue::Red));
    }

    #[test]
    fn statusbar_badge_golden_set() {
        use crate::chrome::DaemonChipState;
        crate::caps::test_override::with_unicode(
            thegn_core::termcaps::UnicodeLevel::Full,
            || {
                let golden = [
                    (DaemonChipState::NonPersist, " ○ "),
                    (DaemonChipState::Persist, " ◆ "),
                    (DaemonChipState::Server, " ▲ "),
                    (DaemonChipState::Client, " ▽ "),
                    (DaemonChipState::Error, " ⚠ "),
                ];
                for (state, expected) in golden {
                    let model = FrameModel {
                        daemon_state: state,
                        ..Default::default()
                    };
                    let mut items = Vec::new();
                    push_daemon_chip(&model, &mut items);
                    assert_eq!(items.len(), 1, "{state:?} emits one badge");
                    assert_eq!(items[0].0, BarItemId::Badge(BarBadge::Persist));
                    assert_eq!(chip_text(&items), expected, "{state:?}");
                }
            },
        );
    }

    #[test]
    fn daemon_chip_renders_far_right() {
        // Force another right-cluster badge (Sync) so we can prove the daemon
        // chip sorts AFTER the rest of the cluster, at the far right.
        let model = FrameModel {
            sync_panes: true,
            ..Default::default()
        };
        let items = crate::chrome::statusbar_items(&model);
        let last = items.last().expect("at least the daemon chip");
        assert!(
            matches!(last.0, BarItemId::Badge(BarBadge::Persist)),
            "daemon chip must be the last (far-right) item"
        );
        assert!(
            matches!(items[items.len() - 2].0, BarItemId::Badge(BarBadge::Sync)),
            "the daemon chip follows the rest of the cluster"
        );
    }

    #[test]
    fn attention_badge_counts_needs_user_and_hues_by_urgency() {
        let mut model = FrameModel::default();
        let mut items = Vec::new();
        // Nothing needing the user: silent.
        push_attention_badge(&model, &mut items);
        assert!(items.is_empty());

        // Two waiting + one working (not counted): amber chip " _ 2 ".
        let st = &mut model.sidebar_status;
        st.attention
            .insert("/a".into(), score(AttentionTier::Waiting));
        st.attention
            .insert("/b".into(), score(AttentionTier::Waiting));
        st.attention
            .insert("/c".into(), score(AttentionTier::Working));
        push_attention_badge(&model, &mut items);
        assert_eq!(items.len(), 1);
        assert!(chip_text(&items).contains(" 2 "));
        assert!(matches!(items[0].0, BarItemId::Badge(BarBadge::Attention)));

        // A blocked worktree makes it urgent (red) and counts too.
        model
            .sidebar_status
            .attention
            .insert("/d".into(), score(AttentionTier::Blocked));
        let mut items = Vec::new();
        push_attention_badge(&model, &mut items);
        assert!(chip_text(&items).contains(" 3 "));
    }

    fn mq_row(status: &str) -> thegn_core::db::MergeQueueRow {
        thegn_core::db::MergeQueueRow {
            worktree: format!("/wt/{status}"),
            branch: format!("b-{status}"),
            target_branch: "main".into(),
            status: status.into(),
            queued_at: 1,
            updated_at: 1,
            result_oid: None,
            conflict_paths: None,
            error_detail: None,
            location: String::new(),
            agent_attempts: 0,
            isolated: false,
        }
    }

    fn mq_chip_for(statuses: &[&str]) -> Option<(String, Seg)> {
        let mut model = FrameModel::default();
        model.panel.merge_queue = statuses.iter().map(|s| mq_row(s)).collect();
        let mut items = Vec::new();
        push_mq_badge(&model, &mut items);
        items
            .pop()
            .map(|(_, mut segs)| (segs[0].text.clone(), segs.remove(0)))
    }

    fn usage_model(pcts: &[(&str, f32)]) -> FrameModel {
        use thegn_core::usage::{AccountUsage, UsageWindow};
        FrameModel {
            usage_cfg: thegn_core::config::UsageConfig {
                enabled: true,
                ..Default::default()
            },
            usage: pcts
                .iter()
                .map(|(label, pct)| {
                    AccountUsage::ok(
                        "claude",
                        label,
                        None,
                        vec![UsageWindow::new("5h", *pct, None)],
                    )
                })
                .collect(),
            ..Default::default()
        }
    }

    fn usage_chip(model: &FrameModel) -> Option<(String, Seg)> {
        let mut items = Vec::new();
        push_usage_badge(model, &mut items);
        items.pop().map(|(_, segs)| {
            (
                segs.iter().map(|s| s.text.clone()).collect(),
                segs[0].clone(),
            )
        })
    }

    #[test]
    fn usage_badge_is_a_gauge_not_an_alarm() {
        // Unlike every other badge this one shows at healthy levels too — its
        // job is to answer "how much have I got left", and a gauge that only
        // appears once you are nearly out has stopped being one.
        let (text, seg) = usage_chip(&usage_model(&[("work", 12.0)])).expect("a chip");
        assert!(text.contains("12%"), "{text}");
        assert_eq!(seg.bg, Some(Tok::Hue(Hue::Green))); // chips carry the tone as bg
        // Tone follows the configured thresholds.
        let (_, seg) = usage_chip(&usage_model(&[("work", 80.0)])).unwrap();
        assert_eq!(seg.bg, Some(Tok::Hue(Hue::Amber)));
        let (_, seg) = usage_chip(&usage_model(&[("work", 95.0)])).unwrap();
        assert_eq!(seg.bg, Some(Tok::Hue(Hue::Red)));
    }

    #[test]
    fn usage_badge_names_the_selected_provider_and_ignores_hidden_accounts() {
        let (text, _) = usage_chip(&usage_model(&[("work", 13.0)])).expect("a chip");
        assert_eq!(text.trim(), "claude 13% · 5h");

        let mut model = usage_model(&[("work", 13.0), ("test", 99.0)]);
        model.usage[1].account_label = "Work".into();
        model.usage_cfg.hidden = vec!["Work ".into()];
        model.usage_cfg.statusbar_window = "worst".into();
        let (text, _) = usage_chip(&model).expect("visible account remains");
        assert!(text.contains("13%"), "{text}");
        assert!(!text.contains("99%"), "{text}");

        // A credential-home entry hides the account despite a trailing slash.
        let mut model = usage_model(&[("work", 13.0), ("test", 99.0)]);
        model.usage[1] = model.usage[1].clone().with_home("/accounts/test/.claude");
        model.usage_cfg.hidden = vec!["/accounts/test/.claude/".into()];
        model.usage_cfg.statusbar_window = "worst".into();
        let (text, _) = usage_chip(&model).expect("visible account remains");
        assert!(text.contains("13%"), "{text}");
        assert!(!text.contains("99%"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn usage_badge_hides_home_through_symlinked_parent() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("accounts");
        std::fs::create_dir(&target).unwrap();
        let linked = root.path().join("linked");
        symlink(&target, &linked).unwrap();
        let home = linked.join("work/.claude");
        std::fs::create_dir_all(&home).unwrap();
        let mut model = usage_model(&[("visible", 13.0), ("hidden", 99.0)]);
        model.usage[1] = model.usage[1].clone().with_home(home);
        model.usage_cfg.hidden = vec![target.join("work/.claude").to_string_lossy().into_owned()];
        model.usage_cfg.statusbar_window = "worst".into();
        let (text, _) = usage_chip(&model).expect("visible account remains");
        assert!(text.contains("13%"), "{text}");
        assert!(!text.contains("99%"), "{text}");
    }

    #[test]
    fn usage_badge_worst_mode_selects_the_tightest_window_across_accounts() {
        use thegn_core::usage::{AccountUsage, UsageWindow};
        let mut model = usage_model(&[("calm", 10.0), ("hot", 91.0)]);
        model.usage_cfg.statusbar_window = "worst".into();
        model.usage[0].provider = "claude".into();
        model.usage[0].windows = vec![UsageWindow::new("5h", 10.0, None)];
        model.usage[1].provider = "codex".into();
        model.usage[1].windows = vec![
            UsageWindow::new("5h", 40.0, None),
            UsageWindow::new("7d", 91.0, None),
        ];
        let (text, _) = usage_chip(&model).unwrap();
        assert_eq!(text.trim(), "codex 91% · 7d");

        model.usage[1] = AccountUsage::ok(
            "codex",
            "hot",
            None,
            vec![UsageWindow::new("5h", 91.0, None)],
        );
        let (text, _) = usage_chip(&model).unwrap();
        assert_eq!(text.trim(), "codex 91% · 5h");
    }

    #[test]
    fn usage_badge_defaults_to_general_window_and_running_profile_account() {
        use thegn_core::usage::{AccountUsage, UsageWindow};
        let mut model = usage_model(&[("other", 22.0), ("main", 40.0)]);
        let parsed = thegn_core::usage::parse_claude_usage(
            br#"{"limits":[
              {"kind":"weekly_all","group":"weekly","percent":40,"scope":null},
              {"kind":"weekly_scoped","group":"weekly","percent":100,"scope":{"model":{"id":"model-id"}}}
            ]}"#,
            None,
        )
        .expect("provider limits parsed");
        assert_eq!(parsed.windows[0].scope(), thegn_core::usage::UsageWindowScope::General);
        assert_eq!(parsed.windows[1].scope(), thegn_core::usage::UsageWindowScope::ModelScoped);
        model.usage[1] = AccountUsage {
            account_label: thegn_core::profile::name(),
            ..parsed
        };
        model.usage[0].windows = vec![UsageWindow::new("weekly", 22.0, None)];
        let view = thegn_core::usage_wire::to_view(&thegn_core::usage_wire::UsageSnapshot {
            accounts: model.usage.clone(),
            ..Default::default()
        });
        model.usage = thegn_core::usage_wire::from_view(&view).accounts;
        assert_eq!(model.usage[1].windows.len(), 2); // overlay retains both provider windows
        let (text, _) = usage_chip(&model).expect("general Claude usage is available");
        assert_eq!(text.trim(), "claude 40% · weekly");

        model.usage_cfg.statusbar_window = "worst".into();
        let (text, _) = usage_chip(&model).expect("worst mode selects scoped usage");
        assert_eq!(text.trim(), "claude 100% · weekly");
        model.usage_cfg.statusbar_window = "general".into();
        model.usage_cfg.statusbar_account = "other".into();
        let (text, _) = usage_chip(&model).expect("pinned Claude usage is available");
        assert_eq!(text.trim(), "claude 22% · weekly");
    }

    #[test]
    fn usage_badge_resolves_profile_and_configured_name_by_home_after_identity_labels() {
        use thegn_core::usage::{AccountUsage, ClaudeIdentity, UsageWindow};
        let profile = thegn_core::profile::name();
        let mut model = usage_model(&[("other", 90.0), ("active", 40.0)]);
        model.usage[0] = AccountUsage::ok(
            "claude",
            "other",
            None,
            vec![UsageWindow::new("weekly", 90.0, None)],
        )
        .with_home("/accounts/other/.claude")
        .with_identity(&ClaudeIdentity {
            account_uuid: Some("other-id".into()),
            email: Some("other@example.test".into()),
            ..Default::default()
        });
        model.usage[1] = AccountUsage::ok(
            "claude",
            "active",
            None,
            vec![UsageWindow::new("weekly", 40.0, None)],
        )
        .with_home("/accounts/work/.claude")
        .with_identity(&ClaudeIdentity {
            account_uuid: Some("work-id".into()),
            email: Some("work@example.test".into()),
            ..Default::default()
        });
        model.usage_cfg.accounts = vec![thegn_core::usage::UsageAccount {
            name: profile,
            provider: "claude".into(),
            dir: "/accounts/work/.claude".into(),
            ..Default::default()
        }];
        let (text, _) = usage_chip(&model).expect("profile home has a usage window");
        assert_eq!(text.trim(), "claude 40% · weekly");

        model.usage_cfg.statusbar_account = "work".into();
        model.usage_cfg.accounts[0].name = "work".into();
        model.usage_cfg.accounts[0].label = "Work (Acme)".into();
        let (text, _) = usage_chip(&model).expect("configured account name resolves by home");
        assert_eq!(text.trim(), "claude 40% · weekly");

        model.usage_cfg.accounts.clear();
        model.usage_cfg.statusbar_account = "duplicate".into();
        model.usage[0].account_label = "duplicate".into();
        model.usage[0].key = "claude:z".into();
        model.usage[1].account_label = "duplicate".into();
        model.usage[1].key = "claude:a".into();
        let (text, _) = usage_chip(&model).expect("duplicate label resolves deterministically");
        assert_eq!(text.trim(), "claude 40% · weekly");
    }

    #[test]
    fn usage_badge_label_mode_selects_exact_window_label() {
        use thegn_core::usage::UsageWindow;
        let mut model = usage_model(&[("main", 40.0)]);
        model.usage_cfg.statusbar_window = "weekly Fable".into();
        model.usage[0].windows = vec![
            UsageWindow::new("weekly", 40.0, None),
            UsageWindow::new("weekly Fable", 100.0, None),
        ];
        let (text, _) = usage_chip(&model).expect("the requested window is available");
        assert_eq!(text.trim(), "claude 100% · weekly Fable");
    }

    #[test]
    fn stale_usage_badge_is_dim_and_reports_snapshot_age() {
        let now = thegn_core::util::now();
        let mut model = usage_model(&[("work", 95.0)]);
        model.usage[0].stale = true;
        model.usage[0].fetched_at = Some(now - 7_200);
        let (text, seg) = usage_chip(&model).expect("a stale snapshot still has a gauge");
        assert!(text.contains("as of 2h ago"), "{text}");
        assert_eq!(seg.bg, Some(Tok::Slot(crate::chrome::S::Dim)));
    }

    #[test]
    fn usage_badge_is_silent_when_it_has_nothing_honest_to_say() {
        // Before the first poll: no chip. A `0%` here would be a claim about
        // accounts we have not read yet.
        assert!(usage_chip(&usage_model(&[])).is_none());
        // Every account unreadable — same reasoning.
        let model = FrameModel {
            usage_cfg: thegn_core::config::UsageConfig::default(),
            usage: vec![thegn_core::usage::AccountUsage::unavailable(
                "claude",
                "x",
                "network off",
            )],
            ..Default::default()
        };
        assert!(usage_chip(&model).is_none());
        // Turned off two different ways.
        let mut off = usage_model(&[("work", 50.0)]);
        off.usage_cfg.statusbar = false;
        assert!(usage_chip(&off).is_none());
        let mut disabled = usage_model(&[("work", 50.0)]);
        disabled.usage_cfg.enabled = false;
        assert!(usage_chip(&disabled).is_none());
    }

    fn prq_row(status: &str) -> thegn_core::db::PrQueueRow {
        thegn_core::db::PrQueueRow {
            key: format!("/repo#{status}"),
            repo_root: "/repo".into(),
            number: 1,
            worktree: Some("/w".into()),
            branch: "feat".into(),
            base_branch: "main".into(),
            forge: "github".into(),
            pr_url: None,
            forge_host: None,
            project: None,
            checkout_gen: 0,
            status: status.into(),
            blocker: None,
            detail: None,
            agent_attempts: 0,
            ci_rerun_head: None,
            last_head_oid: None,
            admission_refusal: None,
            admission_refusal_head: None,
            queued_at: 0,
            updated_at: 0,
        }
    }

    /// `[theme] glyphs = "ascii"` promises 7-bit chrome. The PR-queue chip
    /// hard-coded `⧉` and the usage gauge a literal `·`, so both painted
    /// non-ASCII cells (tofu on the terminals the setting exists for).
    #[test]
    fn prq_and_usage_badges_are_ascii_under_the_ascii_glyph_set() {
        use thegn_core::termcaps::UnicodeLevel;
        crate::caps::test_override::with_unicode(UnicodeLevel::Ascii, || {
            for status in ["agent_running", "watching", "needs_human"] {
                let mut model = FrameModel::default();
                model.panel.pr_queue = vec![prq_row(status)];
                let mut items = Vec::new();
                push_prq_badge(&model, &mut items);
                let text = chip_text(&items);
                assert!(text.contains("1 PR"), "{status}: {text:?}");
                assert!(text.is_ascii(), "{status}: {text:?}");
            }
            assert_eq!(crate::caps::active_glyphs().pr_queue, "#");
            let (text, _) = usage_chip(&usage_model(&[("work", 13.0)])).expect("a chip");
            assert!(text.is_ascii(), "{text:?}");
            assert!(text.contains("13%") && text.contains("5h"), "{text:?}");
        });
        // The unicode look is unchanged.
        crate::caps::test_override::with_unicode(UnicodeLevel::Full, || {
            let mut model = FrameModel::default();
            model.panel.pr_queue = vec![prq_row("watching")];
            let mut items = Vec::new();
            push_prq_badge(&model, &mut items);
            assert_eq!(chip_text(&items), " \u{29c9} 1 PR ");
            assert_eq!(crate::caps::active_glyphs().pr_queue, "\u{29c9}");
        });
    }

    #[test]
    fn mq_badge_hues_by_severity_and_shows_idle_queues() {
        // Empty queue: silent (clean is quiet).
        assert!(mq_chip_for(&[]).is_none());
        // Merely queued / held at ready: a quiet dim chip — the queue must be
        // discoverable even when nothing is running or failing.
        let (text, seg) = mq_chip_for(&["queued", "ready"]).unwrap();
        assert!(text.contains("2 ") && text.contains("MQ"), "{text}");
        assert_eq!(seg.bg, Some(Tok::Slot(crate::chrome::S::Dim))); // chips carry the tone as bg
        // Working (agent included) wins over idle: amber.
        let (text, seg) = mq_chip_for(&["queued", "agent_running"]).unwrap();
        assert!(text.contains("1 ") && text.contains("MQ"), "{text}");
        assert_eq!(seg.bg, Some(Tok::Hue(Hue::Amber))); // chips carry the tone as bg
        // Anything blocked (needs_human included) wins over all: red marker.
        let (text, seg) = mq_chip_for(&["queued", "folding", "needs_human"]).unwrap();
        assert!(text.contains("1 ") && text.contains("MQ"), "{text}");
        assert_eq!(seg.bg, Some(Tok::Hue(Hue::Red))); // chips carry the tone as bg
        // A gate that could not run is blocked too (the section shows it in
        // amber as "gate could not run"); the chip used to go silent on it.
        let (text, seg) = mq_chip_for(&["gate_error"]).unwrap();
        assert!(text.contains("1 ") && text.contains("MQ"), "{text}");
        assert_eq!(seg.bg, Some(Tok::Hue(Hue::Red)));
        // Only landed rows: nothing left to signal.
        assert!(mq_chip_for(&["landed"]).is_none());
    }

    #[test]
    fn merge_queue_is_only_emitted_when_configured_as_a_widget() {
        let mut model = FrameModel::default();
        model.panel.merge_queue = vec![mq_row("ready")];

        let default_ids: Vec<_> = crate::chrome::statusbar_items(&model)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert!(!default_ids.contains(&BarItemId::Badge(BarBadge::MergeQueue)));
        assert!(!default_ids.contains(&BarItemId::Widget("mq".into())));

        model.bars.bottom_right = vec!["mq".into()];
        let configured = crate::chrome::statusbar_items(&model);
        let item = configured
            .iter()
            .find(|(id, _)| *id == BarItemId::Widget("mq".into()))
            .expect("configured mq widget");
        assert!(item.1[0].text.contains("1"));
        assert_eq!(item.1[0].bg, Some(Tok::Slot(crate::chrome::S::Dim)));
        assert!(
            !configured
                .iter()
                .any(|(id, _)| *id == BarItemId::Badge(BarBadge::MergeQueue))
        );
    }
}
