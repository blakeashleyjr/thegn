//! The commits section: the structured commit list at every width (the Full
//! git frame renders the graph beside it). Rows carry the lazygit marks —
//! copied (cherry-pick clipboard), rebase base, diff mark — and the focused
//! filter line when `/` is live.

use thegn_core::pipeline_report::display_cell;
use thegn_core::theme::Hue;
use thegn_core::util::age;

use crate::panel::gitui::{GitFlow, GitView};
use crate::seg::{Line, Seg, seg, sp};

use super::{PanelHit, PanelRow, Section, SectionCtx, ac, d, filter_row, g, g2, hue, t};

/// Stable per-author hue (fnv1a over the name, mod the ramp).
pub fn author_hue(name: &str) -> Hue {
    const RAMP: [Hue; 8] = [
        Hue::Blue,
        Hue::Green,
        Hue::Amber,
        Hue::Purple,
        Hue::Orange,
        Hue::Red,
        Hue::Magenta,
        Hue::Teal,
    ];
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in name.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    RAMP[(h % RAMP.len() as u64) as usize]
}

/// Initials for the author column ("Blake Ashley" → "BA").
fn initials(name: &str) -> String {
    name.split_whitespace()
        .filter_map(|w| w.chars().next())
        .take(2)
        .collect::<String>()
        .to_uppercase()
}

pub(super) fn content(ctx: &SectionCtx) -> Vec<PanelRow> {
    let (data, ui) = (&ctx.model.panel, ctx.ui);
    let mut rows: Vec<PanelRow> = Vec::new();
    if let Some(fr) = filter_row(ui, GitView::Commits, data.commits.len()) {
        rows.push(fr);
    }
    if data.commits.is_empty() {
        let msg = if data.commits_loading {
            "loading commits…"
        } else {
            "no commits"
        };
        rows.push(PanelRow::plain(Line::segs(vec![seg(g(), msg)])));
        return rows;
    }
    let indices = super::filtered_indices(ui, GitView::Commits, data.commits.len(), |i| {
        format!("{} {}", data.commits[i].short, data.commits[i].subject)
    });
    let sel = (ui.git.focus == GitView::Commits).then(|| ui.git.selection());
    for (display, &i) in indices.iter().enumerate() {
        let c = &data.commits[i];
        let mut l: Vec<Seg> = Vec::new();
        // Mark gutter: copied ❐ · base ▶ · diff-mark ◈ (one cell).
        let mark = if ui.git.clipboard.iter().any(|s| s == &c.sha) {
            seg(hue(Hue::Teal), "❐")
        } else if ui.git.mark_base.as_deref() == Some(c.sha.as_str()) {
            seg(hue(Hue::Magenta), "▶")
        } else if matches!(&ui.git.flow, GitFlow::Diffing(m) if m == &c.sha) {
            seg(hue(Hue::Blue), "◈")
        } else {
            sp(1)
        };
        l.push(mark);
        l.push(seg(ac(), display_cell(&c.short)));
        l.push(sp(1));
        // Range-selection tint rides the subject (the cursor row itself is
        // tinted by the frame).
        let in_range = sel
            .as_ref()
            .is_some_and(|r| r.contains(&display) && ui.git.sel_anchor.is_some());
        let subject = if in_range {
            seg(t(), display_cell(&c.subject)).bold()
        } else {
            seg(d(), display_cell(&c.subject))
        };
        l.push(subject);
        if !c.refs.is_empty() && ctx.deep() {
            l.push(sp(1));
            l.push(seg(hue(Hue::Amber), format!("({})", c.refs)));
        }
        let r = vec![
            seg(hue(author_hue(&c.author)), initials(&c.author)),
            sp(1),
            seg(g2(), age(c.date)),
        ];
        rows.push(
            PanelRow::plain(Line::split(l, r)).with_hit(PanelHit::Row(Section::Commits, display)),
        );
    }
    if let Some(status) = page_status(ui, data) {
        rows.push(status);
    }
    if ctx.full() {
        rows.push(super::rule());
        rows.push(super::context_hint_row(GitView::Commits));
    }
    rows
}

pub(crate) fn page_status(
    ui: &crate::panel::PanelUi,
    data: &crate::panel::PanelData,
) -> Option<PanelRow> {
    let text = if ui.git.commit_page_loading {
        Some("loading older commits…")
    } else if ui.git.commit_pages_exhausted
        && ui.git.commit_page_tip.as_deref()
            == data.commits.first().map(|commit| commit.sha.as_str())
        && ui.git.commit_page_selection.as_deref() == Some(data.branch.as_str())
    {
        Some("end of history")
    } else {
        None
    }?;
    Some(PanelRow::plain(Line::segs(vec![seg(g(), text)])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn author_hue_is_stable_and_initials_trim() {
        assert_eq!(author_hue("Blake"), author_hue("Blake"));
        assert_eq!(initials("Blake Ashley"), "BA");
        assert_eq!(initials("solo"), "S");
        assert_eq!(initials("a b c"), "AB");
        assert_eq!(initials(""), "");
    }
}
