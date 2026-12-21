//! Priority shedding for the statusbar's right cluster.
//!
//! The masthead has `fit_stats_cluster`; the statusbar had nothing, so when the
//! right cluster overflowed the bar `seg::cut` kept the *head* of the run and
//! dropped the tail — which, given the push order (config widgets first,
//! daemon chip last), meant a long transient status message or a narrow
//! terminal silently removed the daemon chip, `LOCKED`, the CI failure, the
//! MQ flag and the `✋`/`⚑` alarms while `12.3k LOC` kept its cells. The hit
//! table was also built from the unfitted list, so clicks landed on the wrong
//! item.
//!
//! `fit` is the single pass every consumer runs (painter, hit-test, ←/→
//! navigation, Enter): it first clips the free-text `status` widget to a
//! budget, then sheds whole items lowest-priority-first until the cluster fits,
//! never dropping the items marked `KEEP`.

use crate::chrome::{BarBadge, BarItemId};
use crate::seg::{Seg, seg_width};
use thegn_ui_core::statusbar_fit::{Item, ItemKind, TextMeasure};

/// Cells the `status` widget may keep when the cluster overflows (it is the
/// one free-text item; everything else is a fixed-width chip).
const STATUS_MIN_COLS: usize = 16;

/// Shed order — lower sheds first. Badges the user can least afford to miss
/// are last; `KEEP` never sheds.
const KEEP: u8 = u8::MAX;

fn priority(id: &BarItemId) -> u8 {
    match id {
        BarItemId::Widget(w) => match w.as_str() {
            "loc" => 0,
            "tests" => 1,
            "pr" => 2,
            "disk" => 3,
            "status" => 4,
            // The queue summary is useful when explicitly enabled, but it is
            // still an ordinary optional widget and yields to fixed alarms.
            "mq" => 5,
            _ => 5,
        },
        BarItemId::Badge(b) => match b {
            BarBadge::Media => 10,
            BarBadge::Ingress => 11,
            BarBadge::DiskWarn => 12,
            BarBadge::Network => 13,
            // Above the ambient cluster, below anything that reports a problem.
            // It first shipped shedding before every other badge, which is the
            // wrong default for a gauge the user asked to be always-on: the
            // keyhint strip is greedy, so the first thing dropped is dropped
            // often. It still yields to the inbox/queue/CI badges — a gauge
            // losing to "CI failed" under real width pressure is the right
            // trade.
            BarBadge::Usage => 14,
            BarBadge::Notifications => 20,
            BarBadge::PrQueue => 21,
            BarBadge::MergeQueue => 22,
            BarBadge::Ci => 23,
            BarBadge::Zoom => 30,
            BarBadge::Maximized => 31,
            BarBadge::Sync => 32,
            BarBadge::Attention => 40,
            // Key-lock: while it is on every chord goes to the pane, and this
            // badge is the only thing that says so.
            BarBadge::Lock => KEEP,
            // The daemon chip's contract is "never silent" (statusbar_badges).
            BarBadge::Persist => KEEP,
        },
        BarItemId::Help => KEEP,
    }
}

/// Width of the cluster exactly as `chrome::statusbar_right_layout` lays it
/// out: ` │ ` between two adjacent widgets, one space before each badge and
/// before a widget that follows a badge, one trailing space.
fn cluster_width(items: &[(BarItemId, Vec<Seg>)]) -> usize {
    let mut w = 1; // trailing space
    let mut prev_widget = false;
    for (idx, (id, segs)) in items.iter().enumerate() {
        let is_widget = matches!(id, BarItemId::Widget(_));
        w += match (is_widget, prev_widget) {
            (true, true) => 3,
            // A widget after a badge gets the badges' one-space gap.
            (true, false) => usize::from(idx > 0),
            (false, _) => 1,
        };
        w += seg_width(segs);
        prev_widget = is_widget;
    }
    w
}

/// Terminal cell measurement and clipping stay at the renderer boundary.
struct TerminalTextMeasure;

impl TextMeasure<Vec<Seg>> for TerminalTextMeasure {
    fn measure(&self, content: &Vec<Seg>) -> usize {
        seg_width(content)
    }

    fn truncate(&self, content: &Vec<Seg>, max: usize) -> Vec<Seg> {
        let mut clipped = crate::seg::cut(content, max);
        // A space at the cutoff belongs to the discarded continuation,
        // not to the ellipsis that replaces it.
        let ellipsis = crate::caps::active_glyphs().ellipsis;
        if let Some(ellipsis_idx) = clipped.len().checked_sub(1)
            && clipped[ellipsis_idx].text == ellipsis
            && ellipsis_idx > 0
        {
            let body = &mut clipped[ellipsis_idx - 1].text;
            body.truncate(body.trim_end_matches(' ').len());
        }
        clipped
    }
}

/// Fit `items` into `avail` cells. Returns the surviving items in their
/// original order — the list the painter, the hit-tester and the keyboard
/// cursor all share.
pub fn fit(items: Vec<(BarItemId, Vec<Seg>)>, avail: usize) -> Vec<(BarItemId, Vec<Seg>)> {
    let semantic = items
        .into_iter()
        .map(|(id, content)| {
            let is_widget = matches!(&id, BarItemId::Widget(_));
            let clip_to_fit = matches!(&id, BarItemId::Widget(widget) if widget == "status");
            let rank = priority(&id);
            Item {
                id,
                content,
                kind: if is_widget {
                    ItemKind::Widget
                } else {
                    ItemKind::Badge
                },
                shed_priority: (rank != KEEP).then_some(rank),
                clip_to_fit,
            }
        })
        .collect();
    let mut items: Vec<(BarItemId, Vec<Seg>)> =
        thegn_ui_core::statusbar_fit::fit(semantic, avail, STATUS_MIN_COLS, &TerminalTextMeasure)
            .into_iter()
            .map(|item| (item.id, item.content))
            .collect();
    // At the smallest useful widths keep both persistent affordances visible:
    // shorten LOCKED to its lock glyph while retaining its padded chip.
    if cluster_width(&items) > avail
        && items
            .iter()
            .any(|(id, _)| *id == BarItemId::Badge(BarBadge::Persist))
        && let Some((_, segs)) = items
            .iter_mut()
            .find(|(id, _)| *id == BarItemId::Badge(BarBadge::Lock))
        && let Some(lock) = segs.first_mut()
        && let Some(glyph) = lock.text.trim().chars().next()
    {
        lock.text = format!(" {glyph} ");
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seg::{Tok, seg};

    fn widget(id: &str, text: &str) -> (BarItemId, Vec<Seg>) {
        (
            BarItemId::Widget(id.into()),
            vec![seg(Tok::Slot(crate::chrome::S::Dim), text)],
        )
    }
    fn badge(b: BarBadge, text: &str) -> (BarItemId, Vec<Seg>) {
        (
            BarItemId::Badge(b),
            vec![Seg::chip(Tok::Slot(crate::chrome::S::Dim), text)],
        )
    }
    fn ids(v: &[(BarItemId, Vec<Seg>)]) -> Vec<BarItemId> {
        v.iter().map(|(id, _)| id.clone()).collect()
    }

    /// Regression: a widget pushed after a badge (the `update` chip) was laid
    /// out flush against it; the fitter must count the gap the painter adds.
    #[test]
    fn cluster_width_matches_the_painted_layout_for_a_widget_after_a_badge() {
        let items = vec![badge(BarBadge::Attention, " a "), widget("update", " u ")];
        let (segs, _) = crate::chrome::statusbar_right_layout(&items, None);
        assert_eq!(cluster_width(&items), seg_width(&segs));
        // " " + " a " + " " + " u " + trailing " "
        assert_eq!(cluster_width(&items), 9);
    }

    #[test]
    fn nothing_changes_when_it_fits() {
        let items = vec![widget("loc", "12.3k LOC"), badge(BarBadge::Persist, " ◆ ")];
        assert_eq!(ids(&fit(items.clone(), 200)), ids(&items));
    }

    /// The alarms survive; the LOC count and the long status go first.
    #[test]
    fn sheds_widgets_before_badges_and_never_the_keepers() {
        let items = vec![
            widget("loc", "12.3k LOC"),
            widget("disk", "1.2 GB"),
            widget(
                "status",
                "Persistent session expired; press Enter to relaunch (Esc for a shell)",
            ),
            badge(BarBadge::Attention, " ✋ 2 "),
            badge(BarBadge::Ci, " ✗ CI "),
            badge(BarBadge::MergeQueue, " ⚑ 1 MQ "),
            badge(BarBadge::Lock, " ⌁ LOCKED "),
            badge(BarBadge::Persist, " ◆ "),
        ];
        let out = ids(&fit(items, 40));
        assert!(
            out.contains(&BarItemId::Badge(BarBadge::Persist)),
            "{out:?}"
        );
        assert!(out.contains(&BarItemId::Badge(BarBadge::Lock)), "{out:?}");
        assert!(
            out.contains(&BarItemId::Badge(BarBadge::Attention)),
            "{out:?}"
        );
        assert!(!out.contains(&BarItemId::Widget("loc".into())), "{out:?}");
        // Order is preserved for what survives.
        let pos = |b| out.iter().position(|i| *i == BarItemId::Badge(b)).unwrap();
        assert!(pos(BarBadge::Attention) < pos(BarBadge::Lock));
        assert!(pos(BarBadge::Lock) < pos(BarBadge::Persist));
    }

    #[test]
    fn statusbar_drops_lowest_priority_first() {
        let items = vec![
            badge(BarBadge::Attention, "A"),
            widget("tests", "T"),
            badge(BarBadge::Ci, "C"),
            widget("loc", "L"),
            badge(BarBadge::Persist, "D"),
            badge(BarBadge::Lock, "K"),
        ];
        let one_less_budget = cluster_width(&items) - 1;
        let fitted = fit(items, one_less_budget);
        assert!(cluster_width(&fitted) <= one_less_budget);
        let out = ids(&fitted);
        assert_eq!(
            out,
            [
                BarItemId::Badge(BarBadge::Attention),
                BarItemId::Widget("tests".into()),
                BarItemId::Badge(BarBadge::Ci),
                BarItemId::Badge(BarBadge::Persist),
                BarItemId::Badge(BarBadge::Lock),
            ]
        );

        let reversed = vec![
            badge(BarBadge::Persist, "D"),
            badge(BarBadge::Lock, "K"),
            widget("loc", "L"),
            badge(BarBadge::Attention, "A"),
            badge(BarBadge::Ci, "C"),
            widget("tests", "T"),
        ];
        let at_ten = ids(&fit(reversed.clone(), 10));
        assert_eq!(
            at_ten,
            [
                BarItemId::Badge(BarBadge::Persist),
                BarItemId::Badge(BarBadge::Lock),
                BarItemId::Badge(BarBadge::Attention),
                BarItemId::Badge(BarBadge::Ci),
            ]
        );
        let at_eight = ids(&fit(reversed, 8));
        assert_eq!(
            at_eight,
            [
                BarItemId::Badge(BarBadge::Persist),
                BarItemId::Badge(BarBadge::Lock),
                BarItemId::Badge(BarBadge::Attention),
            ]
        );
    }

    #[test]
    fn merge_queue_widget_has_an_explicit_optional_widget_priority() {
        let items = vec![
            widget("loc", "12.3k LOC"),
            widget("mq", " 1 MQ "),
            badge(BarBadge::Persist, " ◆ "),
        ];
        let out = fit(items, 15);
        assert!(
            out.iter()
                .any(|(id, _)| *id == BarItemId::Widget("mq".into())),
            "the opt-in queue widget should outlive lower-priority LOC: {out:?}"
        );
        assert!(
            !out.iter()
                .any(|(id, _)| *id == BarItemId::Widget("loc".into()))
        );
    }

    /// A long status message is clipped (with the ellipsis) before anything
    /// else is shed, and survives alongside the badges when that is enough.
    #[test]
    fn long_status_is_clipped_first() {
        let items = vec![
            widget(
                "status",
                "workspace create failed: some very long explanation of what went wrong",
            ),
            badge(BarBadge::Ci, " ✗ CI "),
            badge(BarBadge::Persist, " ◆ "),
        ];
        let out = fit(items, 40);
        let status = out
            .iter()
            .find(|(id, _)| *id == BarItemId::Widget("status".into()))
            .expect("status survives as a clipped item");
        assert!(seg_width(&status.1) < 40);
        assert!(
            status.1.last().unwrap().text.ends_with('…') || seg_width(&status.1) >= STATUS_MIN_COLS
        );
        assert!(
            out.iter()
                .any(|(id, _)| *id == BarItemId::Badge(BarBadge::Ci))
        );
        assert!(cluster_width(&out) <= 40);
    }

    #[test]
    fn fitted_status_uses_the_shared_terminal_cell_measure() {
        let text = "status: 你好 with extra";
        let item = widget("status", text);
        assert_eq!(
            seg_width(&item.1),
            thegn_core::ui_text::text_cells(text),
            "statusbar fitting must share the UI-core cell contract"
        );
        let fitted = fit(vec![item], 17);
        assert_eq!(cluster_width(&fitted), 17);
        let rendered_text = fitted[0]
            .1
            .iter()
            .map(|seg| seg.text.as_str())
            .collect::<String>();
        assert!(
            rendered_text.contains("你好"),
            "wide text survives: {rendered_text:?}"
        );
        assert_ne!(rendered_text, text, "status is clipped to fit");
        assert_eq!(thegn_core::ui_text::text_cells(&rendered_text), 16);
    }

    /// The documented shed order (docs/help/bars.md): widgets first, quiet
    /// badges next, alarms last, keepers never.
    #[test]
    fn shed_order_matches_the_documented_ladder() {
        let order = vec![
            widget("loc", "L"),
            widget("tests", "T"),
            widget("pr", "P"),
            widget("disk", "D"),
            badge(BarBadge::Media, " m "),
            badge(BarBadge::Network, " n "),
            badge(BarBadge::Usage, " u "),
            badge(BarBadge::Notifications, " 1 "),
            badge(BarBadge::Ci, " ci "),
            badge(BarBadge::Attention, " ! "),
            badge(BarBadge::Lock, " L "),
        ];
        let mut prev_len = usize::MAX;
        for avail in (1..=cluster_width(&order)).rev().step_by(2) {
            let out = fit(order.clone(), avail);
            assert!(out.len() <= prev_len);
            prev_len = out.len();
            // Whatever survives is a priority-suffix of the ladder: nothing
            // survives while something of lower priority was kept out.
            let kept: Vec<u8> = out.iter().map(|(id, _)| priority(id)).collect();
            let min_kept = kept.iter().copied().filter(|&p| p != KEEP).min();
            if let Some(m) = min_kept {
                for (id, _) in &order {
                    if priority(id) > m {
                        assert!(out.iter().any(|(o, _)| o == id), "{id:?} shed before {m}");
                    }
                }
            }
            assert!(
                out.iter()
                    .any(|(id, _)| *id == BarItemId::Badge(BarBadge::Lock)),
                "lock must survive at {avail}"
            );
        }
    }

    /// THE-3477: bars help once listed the attention `✋` chip among the
    /// chips that are "never the ones to go", while its priority sheds it
    /// (last). Every chip that sentence names must really be a keeper.
    #[test]
    fn help_never_shed_sentence_names_only_keepers() {
        let doc = include_str!("../../../docs/help/bars.md").replace('\n', " ");
        let end = doc
            .find("are never the ones to go")
            .expect("bars help documents the never-shed chips");
        let sentence = doc[..end].rsplit(['.', '—', ';']).next().unwrap_or("");
        for (mention, id) in [
            ("✋", BarItemId::Badge(BarBadge::Attention)),
            ("LOCKED", BarItemId::Badge(BarBadge::Lock)),
            ("help", BarItemId::Help),
            ("daemon", BarItemId::Badge(BarBadge::Persist)),
        ] {
            if sentence.contains(mention) {
                assert_eq!(priority(&id), KEEP, "{mention} in {sentence:?}");
            }
        }
        assert!(sentence.contains("LOCKED"), "{sentence:?}");
        assert_ne!(priority(&BarItemId::Badge(BarBadge::Attention)), KEEP);
    }

    #[test]
    fn keepers_alone_may_still_overflow_but_are_never_dropped() {
        let items = vec![
            badge(BarBadge::Lock, " ⌁ LOCKED "),
            badge(BarBadge::Persist, " ◆ "),
        ];
        let out = fit(items.clone(), 3);
        assert_eq!(ids(&out), ids(&items));
    }

    #[test]
    fn status_ellipsis_drops_padding_and_never_splits_a_wide_glyph() {
        crate::caps::test_override::with_unicode(
            thegn_core::termcaps::UnicodeLevel::Full,
            || {
                let text = "123456789012345678界 你好后续文本";
                let status_at_23 = fit(vec![widget("status", text)], 23);
                let rendered: String = status_at_23[0]
                    .1
                    .iter()
                    .map(|seg| seg.text.as_str())
                    .collect();
                assert_eq!(rendered, "123456789012345678界…");

                let status_at_21 = fit(vec![widget("status", text)], 21);
                let rendered: String = status_at_21[0]
                    .1
                    .iter()
                    .map(|seg| seg.text.as_str())
                    .collect();
                assert_eq!(rendered, "123456789012345678…");
            },
        );
    }

    #[test]
    fn narrow_fit_keeps_compact_lock_and_daemon_badges() {
        let items = vec![
            widget("loc", "12.3k LOC"),
            badge(BarBadge::Lock, " ⌁ LOCKED "),
            badge(BarBadge::Persist, " ◆ "),
        ];
        let fitted = fit(items, 9);
        assert_eq!(
            ids(&fitted),
            [BarItemId::Badge(BarBadge::Lock), BarItemId::Badge(BarBadge::Persist)]
        );
        assert_eq!(fitted[0].1[0].text, " ⌁ ");
        assert_eq!(cluster_width(&fitted), 9);
    }
}
