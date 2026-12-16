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
//! [`fit`] is the single pass every consumer runs (painter, hit-test, ←/→
//! navigation, Enter): it first clips the free-text `status` widget to a
//! budget, then sheds whole items lowest-priority-first until the cluster fits,
//! never touching the items marked `KEEP` except when the mandatory chips
//! cannot fit the physical bar width.

use crate::chrome::{BarBadge, BarItemId};
use crate::seg::{Seg, seg_width};

/// Cells the `status` widget may keep when the cluster overflows (it is the
/// one free-text item; everything else is a fixed-width chip).
const STATUS_MIN_COLS: usize = 16;

/// Shed order — lower sheds first. Badges the user can least afford to miss
/// are last; `KEEP` items only shed if the physical bar cannot fit them.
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

/// Fit `items` into `avail` cells. Returns the surviving items in their
/// original order — the list the painter, the hit-tester and the keyboard
/// cursor all share.
pub fn fit(mut items: Vec<(BarItemId, Vec<Seg>)>, avail: usize) -> Vec<(BarItemId, Vec<Seg>)> {
    if cluster_width(&items) <= avail {
        return items;
    }
    // 1. Clip the free-text status widget.
    let excess = cluster_width(&items).saturating_sub(avail);
    if excess > 0
        && let Some(pos) = items
            .iter()
            .position(|(id, _)| matches!(id, BarItemId::Widget(w) if w == "status"))
    {
        let cur = seg_width(&items[pos].1);
        let target = cur.saturating_sub(excess).max(STATUS_MIN_COLS.min(cur));
        if target < cur {
            let mut clipped = crate::seg::cut(&items[pos].1, target);
            // Status messages often end in several pad cells. The ellipsis
            // marks the cut, so remove the whole retained run before it.
            if clipped.len() > 1 {
                let keep = clipped.len() - 1;
                for seg in clipped[..keep].iter_mut().rev() {
                    while seg.text.ends_with(' ') {
                        seg.text.pop();
                    }
                    if !seg.text.is_empty() {
                        break;
                    }
                }
            }
            items[pos].1 = clipped;
        }
    }
    // 2. Shed whole items, lowest priority first, until the cluster fits.
    while cluster_width(&items) > avail {
        let Some((pos, _)) = items
            .iter()
            .enumerate()
            .filter(|(_, (id, _))| priority(id) != KEEP)
            .min_by_key(|(_, (id, _))| priority(id))
        else {
            break;
        };
        items.remove(pos);
    }
    // The daemon indicator remains visible on the narrowest bar. Its chip is
    // padded text, so reclaim the right pad when it is the only way to fit it.
    if let Some(pos) = items
        .iter()
        .position(|(id, _)| *id == BarItemId::Badge(BarBadge::Persist))
    {
        while cluster_width(&items) > avail {
            let Some(last) = items[pos].1.last_mut() else {
                break;
            };
            if !last.text.ends_with(' ') {
                break;
            }
            last.text.pop();
        }
    }
    // Lock is mandatory at usable widths. At widths where both the lock label
    // and the daemon affordance cannot fit, keep the daemon chip inside the
    // row; the key remains available through its normal input handling.
    while cluster_width(&items) > avail {
        let Some(pos) = items
            .iter()
            .position(|(id, _)| *id == BarItemId::Badge(BarBadge::Lock))
        else {
            break;
        };
        items.remove(pos);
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
        let widgets = vec![widget("loc", "LLLL"), widget("tests", "TTTT")];
        assert_eq!(
            ids(&fit(widgets, 11)),
            vec![BarItemId::Widget("tests".into())],
            "at this threshold exactly LOC yields"
        );

        let badges = vec![
            badge(BarBadge::Media, " m "),
            badge(BarBadge::Notifications, " n "),
            badge(BarBadge::Attention, " ! "),
            badge(BarBadge::Lock, " L "),
            badge(BarBadge::Persist, " ◆ "),
        ];
        assert_eq!(
            ids(&fit(badges, 20)),
            vec![
                BarItemId::Badge(BarBadge::Notifications),
                BarItemId::Badge(BarBadge::Attention),
                BarItemId::Badge(BarBadge::Lock),
                BarItemId::Badge(BarBadge::Persist),
            ],
            "Media yields at this threshold while the mandatory badges survive"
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

    #[test]
    fn clipped_status_drops_padding_before_the_ellipsis() {
        crate::caps::test_override::with_unicode(thegn_core::termcaps::UnicodeLevel::Full, || {
            let text = "12345678901234567界  你好后续文本";
            let fitted = fit(vec![widget("status", text)], 23);
            let status = fitted
                .iter()
                .find(|(id, _)| *id == BarItemId::Widget("status".into()))
                .expect("status survives fitting");
            let clipped = status
                .1
                .iter()
                .map(|seg| seg.text.as_str())
                .collect::<String>();
            assert_eq!(clipped, "12345678901234567界…");
            assert!(seg_width(&status.1) <= 23);
        });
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
}
