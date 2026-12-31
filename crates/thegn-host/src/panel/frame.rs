//! The accordion frame: assemble the header zone and the numbered section
//! rows (the config-resolved order) with the open section's content into a
//! row list with per-row backgrounds and hit targets — the single source of
//! truth for both painting and mouse hit-testing.

use thegn_core::theme::Hue;
use thegn_core::viz;

use crate::chrome::{FrameModel, S};
use crate::seg::{Line, Seg, Tok, clip_end, seg, sp};

use super::sections::{self, PanelRow, SectionCtx};
use super::{PanelHit, PanelTab, PanelUi, budget};

/// A tab-label compaction level: the separator and the label for each tab.
type TabLevel = (&'static str, fn(PanelTab) -> &'static str);

/// The fully-assembled panel: one entry per visible row, plus the full
/// view's rail hit spans (empty in Normal/Half).
#[derive(Debug, Clone, Default)]
pub struct PanelFrame {
    pub rows: Vec<PanelRow>,
    pub rail: Vec<RailSpan>,
    /// X-spans (panel-relative) for rows that pack two hit targets side by
    /// side, as in the git two-column zone. A listed row resolves by x only.
    pub col_hits: Vec<ColHit>,
    /// The frame rows and x spans occupied by a side-by-side content zone.
    /// `None` when the frame has no side-by-side zone.
    pub col_zone: Option<ColZone>,
    /// X-spans for the tab bar (always row 0): `(col_range, tab)`.
    /// Used by `chrome::panel_tab_hit` for x-based click resolution.
    /// Empty for the git-family full view which omits the tab bar.
    pub tab_spans: Vec<(std::ops::Range<usize>, PanelTab)>,
}

/// One section's clickable span in the full view's horizontal rail:
/// frame-row index + the x range (panel-relative) its `N label` occupies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RailSpan {
    pub row: usize,
    pub cols: std::ops::Range<usize>,
    pub section: crate::panel::Section,
}

/// One clickable x-span within a packed panel row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColHit {
    pub row: usize,
    pub cols: std::ops::Range<usize>,
    pub hit: crate::panel::PanelHit,
}

/// The two panel columns available within a side-by-side content zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelColumn {
    Side,
    Main,
}

/// Panel-relative rows and x spans for a two-column content zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColZone {
    pub rows: std::ops::Range<usize>,
    pub side: std::ops::Range<usize>,
    pub main: std::ops::Range<usize>,
}

fn hue(h: Hue) -> Tok {
    Tok::Hue(h)
}

/// The header zone: branch + divergence, the merge banner when one is in
/// progress (chip, conflicts, resolved bar), a dirty summary otherwise,
/// then the rule. Row count varies (2..=5); the budget gets the real number.
pub(super) fn header_rows(model: &FrameModel, focused: bool, cols: usize) -> Vec<PanelRow> {
    header_rows_reserving(model, focused, cols, 0)
}

/// [`header_rows`] with `reserved` cells of the branch row already promised
/// to segments the caller prepends to its right side (the flow chips), so
/// the zone chip is dropped before those push the branch name off the row.
fn header_rows_reserving(
    model: &FrameModel,
    focused: bool,
    cols: usize,
    reserved: usize,
) -> Vec<PanelRow> {
    let data = &model.panel;
    let mut rows: Vec<PanelRow> = Vec::new();

    let mut branch_l = vec![
        sp(1),
        seg(
            Tok::Slot(if focused { S::Accent } else { S::Text }),
            if data.branch == "HEAD" && super::staging::active_worktree_jj(model) {
                "HEAD (jj working copy)".to_string()
            } else {
                data.branch.clone()
            },
        )
        .bold(),
    ];
    let stale = data.upstream_read == super::UpstreamRead::Stale;
    if data.upstream_read == super::UpstreamRead::Unavailable {
        branch_l.push(seg(Tok::Slot(S::Faint), " upstream unavailable"));
    } else if let Some((ahead, behind)) = data.ahead_behind {
        let tok = |h: Hue| if stale { Tok::Slot(S::Faint) } else { hue(h) };
        if ahead > 0 {
            branch_l.push(seg(tok(Hue::Green), format!(" ⇡{ahead}")));
        }
        if behind > 0 {
            // `⇡N⇣M` reads as one chip; a lone `⇣M` still needs the gap the
            // `⇡` segment would have carried, or it glues onto the branch.
            let gap = if ahead > 0 { "" } else { " " };
            branch_l.push(seg(tok(Hue::Red), format!("{gap}⇣{behind}")));
        }
    }
    if stale {
        branch_l.push(seg(Tok::Slot(S::Faint), " stale"));
    }
    let mut branch_r: Vec<Seg> = match &data.merge {
        Some(m) => {
            let mut chips = vec![Seg::chip(hue(Hue::Amber), format!(" {} ", m.label))];
            if data.merge_unknown {
                chips.push(seg(Tok::Slot(S::Faint), " stale"));
            }
            chips.push(sp(1));
            chips
        }
        None => match &data.pr {
            Some(pr) => vec![seg(Tok::Slot(S::Ghost), format!("#{} ", pr.number)), sp(1)],
            None => Vec::new(),
        },
    };
    if data.merge_unknown && data.merge.is_none() {
        branch_r.push(seg(Tok::Slot(S::Faint), " merge unavailable"));
        branch_r.push(sp(1));
    }
    // Zone chip goes ahead of the PR/merge chip and is the first thing dropped
    // when the row is too narrow for branch + chips.
    let zone_text = match &data.zone {
        super::ZoneChip::Unzoned => None,
        super::ZoneChip::Named(n) => {
            let safe = thegn_core::msg::terminal_safe(n);
            Some(format!("zone {} ", clip_end(&safe, 16)))
        }
        super::ZoneChip::Unknown => Some("zone ? ".to_string()),
    };
    if let Some(zt) = zone_text {
        // Display cells, not chars: a CJK branch name takes two cells a glyph.
        let used = crate::seg::seg_width(&branch_l) + crate::seg::seg_width(&branch_r) + reserved;
        if used + crate::seg::cells(&zt) < cols {
            branch_r.insert(0, seg(Tok::Slot(S::Ghost), zt));
        }
    }
    rows.push(PanelRow::plain(Line::split(branch_l, branch_r)));

    match &data.merge {
        Some(m) => {
            // Zero unresolved is a *good* state (the merge is ready to commit),
            // so it reads green, not the alarming red used while conflicts remain.
            let (conf_text, conf_tok) = if m.unresolved == 0 {
                ("no conflicts".to_string(), hue(Hue::Green))
            } else {
                (
                    format!(
                        "{} conflict{}",
                        m.unresolved,
                        if m.unresolved == 1 { "" } else { "s" }
                    ),
                    hue(Hue::Red),
                )
            };
            let mut l = vec![sp(1), seg(Tok::Slot(S::Ghost), "merging ")];
            if !m.onto.is_empty() {
                // Clip the branch name, never the conflict count: the count is
                // the actionable bit, the onto ref is context. Budget = cols −
                // pad(1) − "merging "(8) − " · "(3) − suffix − trailing(1).
                let budget = cols.saturating_sub(13 + conf_text.chars().count());
                let onto = clip_end(&m.onto, budget);
                if !onto.is_empty() {
                    l.push(seg(Tok::Slot(S::Faint), onto));
                    l.push(seg(Tok::Slot(S::Ghost), " · "));
                }
            }
            l.push(seg(conf_tok, conf_text));
            rows.push(PanelRow::plain(Line::segs(l)));
            if let Some(total) = m.total
                && total > 0
            {
                let resolved = total.saturating_sub(m.unresolved);
                let (bar, track) = viz::bar_track(resolved as f32 / total as f32, 16);
                rows.push(PanelRow::plain(Line::split(
                    vec![
                        sp(1),
                        seg(Tok::Slot(S::Ghost), "resolved "),
                        seg(hue(Hue::Green), bar),
                        seg(Tok::Slot(S::Ghost3), track),
                    ],
                    vec![
                        seg(Tok::Slot(S::Faint), resolved.to_string()),
                        seg(Tok::Slot(S::Ghost), format!("/{total}")),
                        sp(1),
                    ],
                )));
            }
        }
        None if !data.changes.is_empty() => {
            let add = |total, amount| match total {
                thegn_svc::git::DiffCount::Exact(value) => value
                    .checked_add(amount)
                    .map(thegn_svc::git::DiffCount::Exact)
                    .unwrap_or(thegn_svc::git::DiffCount::Capped),
                state => state,
            };
            let (added, deleted) = data.changes.iter().fold(
                (
                    thegn_svc::git::DiffCount::Exact(0),
                    thegn_svc::git::DiffCount::Exact(0),
                ),
                |(added, deleted), c| {
                    if c.count == thegn_svc::git::DiffCount::Binary {
                        (added, deleted)
                    } else if c.count == thegn_svc::git::DiffCount::Unavailable {
                        let unavailable = |total| match total {
                            thegn_svc::git::DiffCount::Capped => total,
                            _ => thegn_svc::git::DiffCount::Unavailable,
                        };
                        (unavailable(added), unavailable(deleted))
                    } else {
                        (add(added, c.added), add(deleted, c.deleted))
                    }
                },
            );
            // Binary rows add no lines, so a binary-only change set would
            // otherwise sum to a misleading "+0 −0".
            let binary_only = data
                .changes
                .iter()
                .all(|c| c.count == thegn_svc::git::DiffCount::Binary);
            let right = match (added, deleted) {
                _ if binary_only => vec![seg(hue(Hue::Amber), "bin")],
                (thegn_svc::git::DiffCount::Capped, _) | (_, thegn_svc::git::DiffCount::Capped) => {
                    vec![seg(hue(Hue::Amber), "capped")]
                }
                (thegn_svc::git::DiffCount::Unavailable, _)
                | (_, thegn_svc::git::DiffCount::Unavailable) => {
                    vec![seg(hue(Hue::Amber), "unavailable")]
                }
                (
                    thegn_svc::git::DiffCount::Exact(added),
                    thegn_svc::git::DiffCount::Exact(deleted),
                ) => vec![
                    seg(hue(Hue::Green), format!("+{added}")),
                    seg(Tok::Slot(S::Ghost), " "),
                    seg(hue(Hue::Red), format!("−{deleted}")),
                ],
                // Totals start Exact and only become Capped/Unavailable.
                _ => vec![seg(hue(Hue::Amber), "bin")],
            };
            let mut line = vec![sp(1)];
            line.extend(right);
            line.push(seg(
                Tok::Slot(S::Ghost),
                format!(
                    " · {} file{}",
                    data.changes.len(),
                    if data.changes.len() == 1 { "" } else { "s" }
                ),
            ));
            rows.push(PanelRow::plain(Line::segs(line)));
        }
        None => {}
    }

    rows.push(PanelRow::plain(Line::Fill {
        ch: '─',
        fg: Tok::Slot(S::Ghost3),
    }));
    rows
}

/// Compact header chips for the active git flows (bisect / diff-mode /
/// patch) and the in-flight mutation spinner, so a modal flow stays visible
/// at Normal/Half width too (the Full git frame renders its own richer
/// status). No timers: the spinner advances on the docs tick the stats
/// sampler already drives.
fn flow_chips(ui: &PanelUi, merge_banner: bool) -> Vec<Seg> {
    use crate::panel::gitui::GitFlow;
    let short = |s: &str| s.chars().take(7).collect::<String>();
    let mut chips: Vec<Seg> = Vec::new();
    if let Some(p) = &ui.git.pending {
        chips.push(seg(
            Tok::Slot(S::Accent),
            format!("{} {} ", viz::spin(ui.docs.tick), p.label),
        ));
    }
    match &ui.git.flow {
        GitFlow::Bisect(b) => {
            let label = match &b.culprit {
                Some(c) => format!(" BISECT {} ", short(c)),
                None => " BISECT ".to_string(),
            };
            chips.push(Seg::chip(hue(Hue::Purple), label));
            chips.push(sp(1));
        }
        GitFlow::Diffing(m) => {
            chips.push(Seg::chip(hue(Hue::Blue), format!(" DIFF vs {} ", short(m))));
            chips.push(sp(1));
        }
        GitFlow::Patch(p) => {
            chips.push(Seg::chip(hue(Hue::Teal), format!(" PATCH {} ", p.marked())));
            chips.push(sp(1));
        }
        GitFlow::Rebase(_) | GitFlow::None => {}
        // The header already renders a richer MERGING banner (chip + conflicts +
        // resolved bar) from the hydrated MERGE_HEAD state; emitting the flow chip
        // too painted a second amber MERGING box on the same row. Only show the
        // compact chip as a fallback when that banner isn't present.
        GitFlow::Merge(_) if merge_banner => {}
        GitFlow::Merge(s) => {
            let label = if s.conflict {
                " MERGING ⚑ "
            } else {
                " MERGING "
            };
            chips.push(Seg::chip(hue(Hue::Amber), label));
            chips.push(sp(1));
        }
        GitFlow::CherryPick(s) => {
            let label = if s.conflict {
                " CHERRY-PICK ⚑ "
            } else {
                " CHERRY-PICK "
            };
            chips.push(Seg::chip(hue(Hue::Purple), label));
            chips.push(sp(1));
        }
        GitFlow::Revert(s) => {
            let label = if s.conflict {
                " REVERTING ⚑ "
            } else {
                " REVERTING "
            };
            chips.push(Seg::chip(hue(Hue::Purple), label));
            chips.push(sp(1));
        }
    }
    chips
}

/// The header zone with the flow chips prepended to its branch row (its
/// right side). The chips' width is reserved before the zone chip is placed.
fn header_with_flow_chips(
    model: &FrameModel,
    ui: &PanelUi,
    focused: bool,
    cols: usize,
) -> Vec<PanelRow> {
    let chips = flow_chips(ui, model.panel.merge.is_some());
    let mut header = header_rows_reserving(model, focused, cols, crate::seg::seg_width(&chips));
    if chips.is_empty() {
        return header;
    }
    if let Some(first) = header.first_mut()
        && let Line::Split { r, .. } = &mut first.line
    {
        let mut new_r = chips;
        new_r.append(r);
        *r = new_r;
    }
    header
}

/// Clip `s` to at most `max` display cells keeping its TAIL behind a leading
/// `…` (the mirror of `clip_end`), for input fields whose newest text is at
/// the end. Empty when `max` cannot fit the ellipsis plus a glyph.
fn clip_start(s: &str, max: usize) -> String {
    // Measure what `seg()` will paint: sanitizing can widen zero-width text.
    let s = crate::chrome_text::chrome_safe_text(s);
    if crate::seg::cells(&s) <= max {
        return s.into_owned();
    }
    if max < 2 {
        return String::new();
    }
    // One linear walk from the end over whole grapheme clusters, so a
    // discarded glyph never leaves its combining marks on the ellipsis.
    let clusters: Vec<&str> = finl_unicode::grapheme_clusters::Graphemes::new(&s).collect();
    let mut used = 0usize;
    let mut start = clusters.len();
    while start > 0 {
        let w = crate::seg::cells(clusters[start - 1]);
        if used + w > max - 1 {
            break;
        }
        used += w;
        start -= 1;
    }
    format!("…{}", clusters[start..].concat())
}

/// Indent a content line by 2 cells (tight section-content inset).
fn indent(line: Line) -> Line {
    const PAD: usize = 2;
    match line {
        Line::Blank => Line::Blank,
        Line::Fill { ch, fg } => Line::Fill { ch, fg },
        Line::Segs(mut v) => {
            v.insert(0, sp(PAD));
            Line::Segs(v)
        }
        Line::Split { mut l, mut r } => {
            l.insert(0, sp(PAD));
            if !r.is_empty() {
                r.push(sp(1));
            }
            Line::Split { l, r }
        }
        // Sidebar-only variant; pass through unchanged if it ever shows here.
        Line::SplitMinLeft { mut l, r, min_l } => {
            l.insert(0, sp(PAD));
            Line::SplitMinLeft { l, r, min_l }
        }
    }
}

/// The width-chip text candidates for the panel's current width, widest
/// first: `(word, hint)` where `hint` appends the `e more` affordance.
fn chip_candidates(ui: &PanelUi) -> Vec<(&'static str, bool)> {
    use crate::layout::PanelWidth;
    match ui.width {
        PanelWidth::Normal if sections::has_deep_view(ui.open) => vec![
            ("normal", true),
            ("norm", true),
            ("normal", false),
            ("norm", false),
        ],
        PanelWidth::Normal => vec![("normal", false), ("norm", false)],
        PanelWidth::Half => vec![("half", false)],
        PanelWidth::Full => vec![("full", false)],
    }
}

/// The right-aligned panel-width chip: the current width word (with an
/// `e more` hint at Normal when the open section has a richer view). Returns
/// the segments and their display width for the widest candidate that fits
/// `free_cols` with a 2-cell gap and a 1-cell right pad, else `None`. Pure.
pub(super) fn width_chip(ui: &PanelUi, free_cols: usize) -> Option<(Vec<Seg>, usize)> {
    use crate::layout::PanelWidth;
    let dot = crate::caps::active_glyphs().middot;
    for (word, hint) in chip_candidates(ui) {
        let word_tok = if ui.width == PanelWidth::Normal {
            Tok::Slot(S::Ghost2)
        } else {
            Tok::Slot(S::Accent)
        };
        let mut segs = vec![seg(word_tok, word)];
        if hint {
            segs.push(seg(Tok::Slot(S::Ghost3), format!(" {dot} ")));
            segs.push(seg(Tok::Slot(S::Dim), "e"));
            segs.push(seg(Tok::Slot(S::Ghost2), " more"));
        }
        let w = crate::seg::seg_width(&segs);
        if w + 3 <= free_cols {
            return Some((segs, w));
        }
    }
    None
}

/// The tabs one tab-bar row shows at a given width.
struct TabPlan {
    tabs: Vec<(PanelTab, &'static str)>,
    sep: &'static str,
    /// Some tabs are hidden: a trailing `+` marks the overflow.
    overflow: bool,
}

/// Panel tabs in display order.
const TAB_ORDER: [PanelTab; 4] = [
    PanelTab::Git,
    PanelTab::Work,
    PanelTab::System,
    PanelTab::Help,
];

fn short_tab_label(tab: PanelTab, one: bool) -> &'static str {
    match (tab, one) {
        (PanelTab::Git, false) => "gt",
        (PanelTab::Work, false) => "wk",
        (PanelTab::System, false) => "sy",
        (PanelTab::Help, false) => "hp",
        (PanelTab::Git, true) => "g",
        (PanelTab::Work, true) => "w",
        (PanelTab::System, true) => "s",
        (PanelTab::Help, true) => "h",
    }
}

/// Choose how the tab strip fits `cols`: full labels, then 2-letter, then
/// 1-letter labels, and only then hide tabs — never the active tab or the
/// primary (`work`) tab, with a `+` overflow marker for what is hidden.
fn tab_plan(active: PanelTab, cols: usize, git_available: bool) -> TabPlan {
    let tabs: Vec<PanelTab> = TAB_ORDER
        .iter()
        .copied()
        .filter(|tab| git_available || *tab != PanelTab::Git)
        .collect();
    // Cells for a run: lead pad + labels + separators + the overflow marker.
    let width = |labels: &[&str], sep: usize, overflow: bool| {
        1 + labels.iter().map(|l| l.len()).sum::<usize>()
            + sep * labels.len().saturating_sub(1)
            + if overflow { 2 } else { 0 }
    };
    // Leave room for the width chip's smallest form only when it is free;
    // the tabs themselves must fit the whole row.
    let levels: [TabLevel; 3] = [
        ("  ", |t| t.label()),
        (" ", |t| short_tab_label(t, false)),
        (" ", |t| short_tab_label(t, true)),
    ];
    for (sep, lab) in levels {
        let labels: Vec<&str> = tabs.iter().map(|&t| lab(t)).collect();
        if width(&labels, sep.len(), false) <= cols {
            return TabPlan {
                tabs: tabs.iter().map(|&t| (t, lab(t))).collect(),
                sep,
                overflow: false,
            };
        }
    }
    // Still too wide: keep the active and primary tabs, then fill by order.
    let (sep, lab) = levels[2];
    let mut keep: Vec<PanelTab> = vec![active];
    if tabs.contains(&PanelTab::Work) && active != PanelTab::Work {
        keep.push(PanelTab::Work);
    }
    for &t in &tabs {
        if keep.contains(&t) {
            continue;
        }
        let mut trial = keep.clone();
        trial.push(t);
        let labels: Vec<&str> = trial.iter().map(|&x| lab(x)).collect();
        if width(&labels, sep.len(), true) <= cols {
            keep = trial;
        }
    }
    let overflow = keep.len() < tabs.len();
    TabPlan {
        tabs: tabs
            .iter()
            .filter(|t| keep.contains(t))
            .map(|&t| (t, lab(t)))
            .collect(),
        sep,
        overflow,
    }
}

/// The tab row, its tab spans, and the optional width-chip click target.
type TabBar = (
    PanelRow,
    Vec<(std::ops::Range<usize>, PanelTab)>,
    Option<ColHit>,
);

/// One-row tab bar: `git  work  system  help` with the active tab accented,
/// and the width chip right-aligned when it fits (its `ColHit` on row 0
/// resolves to `Expand`). Every tab `Tab`/`Shift-Tab` can cycle onto is
/// rendered — an invisible tab made the 4th press look like a dead keystroke.
fn tab_bar_row(model: &FrameModel, ui: &PanelUi, focused: bool, cols: usize) -> TabBar {
    use crate::seg::{seg, sp};
    let git_available = model.panel.repo_presence != super::RepoPresence::NotARepo;
    let active = if !git_available && ui.tab == PanelTab::Git {
        PanelTab::Work
    } else {
        ui.tab
    };
    let plan = tab_plan(active, cols, git_available);
    let mut segs = vec![sp(1)];
    let mut spans: Vec<(std::ops::Range<usize>, PanelTab)> = Vec::new();
    let mut col = 1usize; // column after the leading sp(1)
    for (i, (tab, label)) in plan.tabs.iter().enumerate() {
        if i > 0 {
            segs.push(seg(Tok::Slot(S::Ghost3), plan.sep));
            col += plan.sep.len();
        }
        let on = *tab == active;
        let tok = if on && focused {
            Tok::Slot(S::Accent)
        } else if on {
            Tok::Slot(S::Text)
        } else {
            Tok::Slot(S::Ghost2)
        };
        let mut s = seg(tok, *label);
        if on {
            s = s.bold();
        }
        segs.push(s);
        spans.push((col..col + label.len(), *tab));
        col += label.len();
    }
    if plan.overflow {
        segs.push(seg(Tok::Slot(S::Ghost3), " +"));
        col += 2;
    }
    let mut chip_hit = None;
    if let Some((chip, w)) = width_chip(ui, cols.saturating_sub(col)) {
        let x = cols.saturating_sub(1 + w);
        segs.push(sp(x.saturating_sub(col)));
        segs.extend(chip);
        segs.push(sp(1));
        chip_hit = Some(ColHit {
            row: 0,
            cols: x..x + w,
            hit: PanelHit::Expand,
        });
    }
    (
        PanelRow::plain(crate::seg::Line::Segs(segs)),
        spans,
        chip_hit,
    )
}

/// The content geometry handed to section builders: the panel width minus
/// the 2-cell indent + 1-cell right pad, and a post-skeleton row estimate.
fn section_ctx<'a>(
    model: &'a FrameModel,
    ui: &'a PanelUi,
    cols: usize,
    rows: usize,
    header_len: usize,
) -> SectionCtx<'a> {
    SectionCtx {
        pipeline_lane: crate::panel::scope::pipeline_lane(),
        model,
        ui,
        cols: cols.saturating_sub(3),
        rows: rows.saturating_sub(header_len + ui.visible_section_count() + 2),
    }
}

/// Avoid constructing an open section body when the panel's skeleton leaves it
/// no rows to display. The empty-body plan is sufficient to decide this: body
/// content can only reduce the available rows, never create them.
fn content_with_budget(
    rows: usize,
    header_rows: usize,
    sections: usize,
    build: impl FnOnce() -> Vec<PanelRow>,
) -> (Vec<PanelRow>, budget::Plan) {
    // One row is enough to ask whether the skeleton leaves any body space.
    // `allocate` caps its result at `content_len`, so an empty probe always
    // reports zero even when the panel has room for content.
    let probe_plan = budget::allocate(rows, header_rows, 1, sections);
    if probe_plan.content_rows == 0 {
        return (Vec::new(), probe_plan);
    }

    let content = build();
    let plan = budget::allocate(rows, header_rows, content.len(), sections);
    (content, plan)
}

fn content_with_body_rows(
    body_rows: usize,
    build: impl FnOnce() -> Vec<PanelRow>,
) -> Vec<PanelRow> {
    if body_rows == 0 { Vec::new() } else { build() }
}

/// Assemble the whole panel for a `cols` × `rows` rect. `focused` colors the
/// header branch row with the accent. The Full width renders the slim-rail
/// layout; Normal/Half keep the vertical accordion skeleton.
pub fn build_panel(
    model: &FrameModel,
    ui: &PanelUi,
    cols: usize,
    rows: usize,
    focused: bool,
) -> PanelFrame {
    // The loop applies the Git → Work fallback to its live `PanelUi` when a
    // hydrated context changes. Keep rendering and hit targets derived from
    // that same state; `PanelUi` is loop-owned and cannot be cloned here.
    if ui.width == crate::layout::PanelWidth::Full {
        if ui.open.is_git_family() {
            return super::gitfull::build_git_full(model, ui, cols, rows, focused);
        }
        return build_full(model, ui, cols, rows, focused);
    }

    // A git detail or cursor-follow home region is rendered by the git frame
    // inside the half-width panel —
    // the center pane stays visible — instead of forcing the screen-filling
    // Full layout (which hides all chrome and feels like a trap). The accordion
    // list views keep the vertical skeleton below.
    if uses_git_full(ui) && ui.width == crate::layout::PanelWidth::Half {
        return super::gitfull::build_git_full(model, ui, cols, rows, focused);
    }

    // Reserve 1 row for the tab bar at the top; account for it in the budget.
    let (tab_row, tab_spans, chip_hit) = tab_bar_row(model, ui, focused, cols);
    let rows_for_body = rows.saturating_sub(1);

    let header = header_with_flow_chips(model, ui, focused, cols);
    let ctx = section_ctx(model, ui, cols, rows_for_body, header.len());
    let visible_secs: Vec<_> = ui
        .order
        .iter()
        .copied()
        .filter(|s| s.tab() == ui.tab)
        .collect();
    let (content_raw, plan) =
        content_with_budget(rows_for_body, header.len(), visible_secs.len(), || {
            sections::content(ui.open, &ctx)
        });

    let mut out: Vec<PanelRow> = Vec::new();
    out.push(tab_row);
    out.extend(header.into_iter().take(plan.header_rows));

    for (i, section) in visible_secs.iter().copied().enumerate() {
        let on = section == ui.open;
        let label_tok = if on {
            Tok::Slot(S::Accent)
        } else {
            Tok::Slot(S::Dim)
        };
        let mut label = seg(label_tok, section.label());
        if on {
            label = label.bold();
        }
        // Numbered accordions reserve a digit and separator. Sections past
        // the tenth keep the label column compact and have no jump shortcut.
        let digit = crate::panel::section_digit(i);
        let mut left = vec![sp(1)];
        if let Some(digit) = digit {
            left.push(
                seg(
                    Tok::Slot(if on { S::Accent } else { S::Ghost2 }),
                    digit.to_string(),
                )
                .bold(),
            );
            left.push(sp(1));
        } else {
            left.push(sp(1));
        }
        left.push(label);
        // A remote TUI marks the System sections that still show this
        // machine's data rather than the service host's.
        if section.seat_labelled(model.view_remote) {
            left.push(sp(1));
            left.push(seg(Tok::Slot(S::Ghost), "seat"));
        }
        let right = if section == crate::panel::Section::Help {
            // A Split row lets its right side win, so an unbounded query
            // pushed the section label off the row and `cut` dropped the
            // typed tail and the `_` cursor. Fit the field beside the label
            // (one gap + the trailing pad) and keep the query's tail.
            let field = cols.saturating_sub(crate::seg::seg_width(&left) + 2);
            let (text, tok) = if ui.help.searching {
                let text = if field >= 3 {
                    format!("/ {}_", clip_start(&ui.help.query, field - 3))
                } else if field >= 1 {
                    "_".to_string()
                } else {
                    String::new()
                };
                (text, Tok::Slot(S::Accent))
            } else if ui.help.query.is_empty() {
                (clip_end("/ Search help", field), Tok::Slot(S::Ghost))
            } else {
                let text = if field >= 2 {
                    format!("/ {}", clip_start(&ui.help.query, field - 2))
                } else {
                    String::new()
                };
                (text, Tok::Slot(S::Text))
            };
            if text.is_empty() {
                Vec::new()
            } else {
                vec![seg(tok, text), sp(1)]
            }
        } else if out.len() < rows {
            let mut r = sections::summary(section, model);
            r.push(sp(1));
            r
        } else {
            Vec::new()
        };
        let mut srow =
            PanelRow::plain(Line::split(left, right)).with_hit(PanelHit::OpenSection(section));
        if on {
            srow = srow.with_bg(Tok::Slot(S::Bg1));
        }
        out.push(srow);

        if on && (plan.content_rows > 0 || plan.overflow.is_some()) {
            out.push(PanelRow::blank());
            let granted = plan.content_rows;
            let (shown, more) = match plan.overflow {
                // A one-row body must remain useful: keep the selected item
                // visible instead of spending its only row on an overflow note.
                Some(hidden) if granted > 1 => (granted - 1, Some(hidden)),
                Some(_) => (granted, None),
                None => (granted, None),
            };
            // Cursor-following window: when the section overflows the budget,
            // shift the visible slice so the cursor's row stays on screen —
            // without this the highlight walked past the fold and Enter acted
            // on rows the user couldn't see. A scrolled window gives one of
            // its granted rows to the "↑N above" indicator so the section
            // never exceeds its budget.
            let changes_filter =
                ui.open == crate::panel::Section::Changes
                    && ui.git.filter.as_ref().is_some_and(|f| {
                        f.view == super::gitui::GitView::Files && !f.query.is_empty()
                    });
            let cursor_source = if changes_filter {
                super::gitui::display_map(&ui.git, super::gitui::GitView::Files, &model.panel)
                    .get(ui.cursor)
                    .copied()
            } else {
                Some(ui.cursor)
            };
            let cursor_pos = content_raw.iter().position(|r| {
                cursor_source.is_some_and(|cursor| r.hit == Some(PanelHit::Row(ui.open, cursor)))
            });
            let (start, shown, window_above) = cursor_window(cursor_pos, shown);
            let below = content_raw.len().saturating_sub(start + shown);
            // A one-row window scrolled past the head has no row of its own
            // for the indicator; it may only take the slot reserved for
            // "+N more" when nothing is hidden below. Otherwise the body
            // outgrew its grant and pushed the sections beneath off the panel.
            let above = window_above || (start > 0 && more.is_some() && below == 0);
            if above {
                let indicator = PanelRow::plain(Line::segs(vec![
                    sp(4),
                    seg(
                        Tok::Slot(S::Ghost2),
                        if more.is_some() && below == 0 {
                            format!("… ↑{start} above · e expand")
                        } else {
                            format!("… ↑{start} above")
                        },
                    ),
                ]));
                out.push(if more.is_some() && below == 0 {
                    indicator.with_hit(PanelHit::Expand)
                } else {
                    indicator
                });
            }
            for row in content_raw.iter().skip(start).take(shown) {
                let mut r = row.clone();
                r.line = indent(r.line);
                // The row-mode cursor: highlight the actionable row the panel
                // is parked on so Down/Up visibly walk the section's items.
                // A row that already carries a background (the expanded change
                // preview) keeps its stronger accent.
                if focused
                    && r.bg.is_none()
                    && cursor_source
                        .is_some_and(|cursor| r.hit == Some(PanelHit::Row(ui.open, cursor)))
                {
                    r = r.with_bg(Tok::SelAccent);
                }
                out.push(r);
            }
            if more.is_some() && below > 0 {
                out.push(
                    PanelRow::plain(Line::segs(vec![
                        sp(4),
                        seg(Tok::Slot(S::Ghost2), format!("… +{below} more · e expand")),
                    ]))
                    .with_hit(PanelHit::Expand),
                );
            }
            out.push(PanelRow::blank());
        } else if plan.airy {
            out.push(PanelRow::blank());
        }
    }

    out.truncate(rows);
    PanelFrame {
        rows: out,
        rail: Vec::new(),
        col_hits: chip_hit.into_iter().collect(),
        col_zone: None,
        tab_spans,
    }
}

/// Whether the active panel layout delegates rows to the Git frame, whose
/// Changes hits use filtered display indices instead of source indices.
pub(crate) fn uses_git_full(ui: &PanelUi) -> bool {
    ui.open.is_git_family()
        && (ui.width == crate::layout::PanelWidth::Full
            || (ui.width == crate::layout::PanelWidth::Half
                && (matches!(
                    ui.git.focus,
                    super::gitui::GitView::Staging
                        | super::gitui::GitView::CommitFiles
                        | super::gitui::GitView::PatchBuilding
                        | super::gitui::GitView::Blame
                        | super::gitui::GitView::RebaseTodo
                ) || (ui.open.home_view() == Some(ui.git.focus)
                    && matches!(
                        ui.git.focus,
                        super::gitui::GitView::Commits
                            | super::gitui::GitView::Branches
                            | super::gitui::GitView::Stash
                    )))))
}

/// The full view's horizontal rail: `1 changes · 2 git · …` wrapped to
/// `cols`, the open section accented. Returns the rows plus the rail-relative
/// hit spans (`build_full` absolutizes the row indices).
/// Only sections belonging to the active tab are shown.
fn rail_rows_and_spans(
    view_remote: bool,
    ui: &PanelUi,
    cols: usize,
) -> (Vec<PanelRow>, Vec<RailSpan>) {
    let mut rows: Vec<PanelRow> = Vec::new();
    let mut spans: Vec<RailSpan> = Vec::new();
    let mut cur: Vec<Seg> = vec![sp(1)];
    let mut x = 1usize;
    let visible: Vec<_> = ui
        .order
        .iter()
        .copied()
        .filter(|s| s.tab() == ui.tab)
        .collect();
    for (i, section) in visible.iter().copied().enumerate() {
        let on = section == ui.open;
        let num = crate::panel::section_digit(i).map(|digit| digit.to_string());
        let label = if section.seat_labelled(view_remote) {
            format!("{} seat", section.label())
        } else {
            section.label().to_owned()
        };
        let entry_w =
            num.as_ref().map_or(0, |number| number.chars().count() + 1) + label.chars().count();
        let sep_w = if x > 1 { 3 } else { 0 };
        if x + sep_w + entry_w > cols.saturating_sub(1) && x > 1 {
            rows.push(PanelRow::plain(Line::Segs(std::mem::take(&mut cur))));
            cur.push(sp(1));
            x = 1;
        } else if sep_w > 0 {
            cur.push(seg(Tok::Slot(S::Ghost3), " · "));
            x += 3;
        }
        spans.push(RailSpan {
            row: rows.len(),
            cols: x..x + entry_w,
            section,
        });
        if let Some(number) = num {
            cur.push(seg(Tok::Slot(if on { S::Accent } else { S::Ghost2 }), number).bold());
            cur.push(sp(1));
        }
        let mut label_seg = seg(Tok::Slot(if on { S::Accent } else { S::Dim }), label);
        if on {
            label_seg = label_seg.bold();
        }
        cur.push(label_seg);
        x += entry_w;
    }
    if cur.len() > 1 {
        rows.push(PanelRow::plain(Line::Segs(cur)));
    }
    (rows, spans)
}

/// The cursor-following window over an overflowing body that may show
/// `shown` rows: `(first row, rows shown, whether an "↑N above" indicator
/// takes one of the `shown` rows)`. Shared by both frame layouts.
fn cursor_window(cursor_pos: Option<usize>, shown: usize) -> (usize, usize, bool) {
    match cursor_pos {
        Some(pos) if shown > 1 && pos >= shown => {
            let win = shown - 1; // one row goes to the indicator
            (pos + 1 - win, win, true)
        }
        // A one-row window has no room for the indicator: show the cursor
        // row alone rather than a row the cursor is not on.
        Some(pos) if shown == 1 && pos >= shown => (pos, 1, false),
        _ => (0, shown, false),
    }
}

/// Apply the row-mode cursor highlight (shared by both frame layouts).
fn cursor_tint(mut row: PanelRow, focused: bool, ui: &PanelUi) -> PanelRow {
    if focused && row.bg.is_none() && row.hit == Some(PanelHit::Row(ui.open, ui.cursor)) {
        row = row.with_bg(Tok::SelAccent);
    }
    row
}

/// The full-width layout: tab bar, header, the horizontal rail, a rule seam,
/// then the open section's body filling every remaining row (bodies that
/// scroll read `ui.scroll` themselves; overflowing list bodies truncate to a
/// "+N more").
fn build_full(
    model: &FrameModel,
    ui: &PanelUi,
    cols: usize,
    rows: usize,
    focused: bool,
) -> PanelFrame {
    // Reserve 1 row for the tab bar.
    let (tab_row, tab_spans, chip_hit) = tab_bar_row(model, ui, focused, cols);
    let rows_for_body = rows.saturating_sub(1);

    let header = header_with_flow_chips(model, ui, focused, cols);
    let (rail, mut spans) = rail_rows_and_spans(model.view_remote, ui, cols);
    let plan = budget::allocate_full(rows_for_body, header.len(), rail.len());

    let mut out: Vec<PanelRow> = Vec::new();
    out.push(tab_row);
    out.extend(header.into_iter().take(plan.header_rows));
    let rail_y0 = out.len();
    let kept = plan.rail_rows.min(rail.len());
    out.extend(rail.into_iter().take(kept));
    spans.retain(|s| s.row < kept);
    for s in &mut spans {
        s.row += rail_y0;
    }
    if plan.seam {
        out.push(PanelRow::plain(Line::Fill {
            ch: '─',
            fg: Tok::Slot(S::Ghost3),
        }));
        out.push(PanelRow::blank());
    }

    let ctx = SectionCtx {
        pipeline_lane: crate::panel::scope::pipeline_lane(),
        model,
        ui,
        cols: cols.saturating_sub(2),
        rows: plan.body_rows,
    };
    let content = content_with_body_rows(plan.body_rows, || sections::content(ui.open, &ctx));
    let pad_one = |line: Line| match line {
        Line::Segs(mut v) => {
            v.insert(0, sp(1));
            Line::Segs(v)
        }
        Line::Split { mut l, mut r } => {
            l.insert(0, sp(1));
            if !r.is_empty() {
                r.push(sp(1));
            }
            Line::Split { l, r }
        }
        other => other,
    };
    let push_row = |out: &mut Vec<PanelRow>, row: PanelRow| {
        let mut r = cursor_tint(row, focused, ui);
        r.line = pad_one(r.line);
        out.push(r);
    };
    if content.len() > plan.body_rows {
        // Same cursor-following window as the accordion layout: keep the
        // highlighted row on screen instead of always rendering the head.
        let cursor_pos = content
            .iter()
            .position(|r| r.hit == Some(PanelHit::Row(ui.open, ui.cursor)));
        let window_rows = if plan.body_rows == 1 {
            1
        } else {
            plan.body_rows.saturating_sub(1)
        };
        let (start, shown, above) = cursor_window(cursor_pos, window_rows);
        if above {
            out.push(PanelRow::plain(Line::segs(vec![
                sp(1),
                seg(Tok::Slot(S::Ghost2), format!("… ↑{start} above")),
            ])));
        }
        let below = content.len().saturating_sub(start + shown);
        for row in content.into_iter().skip(start).take(shown) {
            push_row(&mut out, row);
        }
        if plan.body_rows > 0 && below > 0 {
            out.push(PanelRow::plain(Line::segs(vec![
                sp(1),
                seg(Tok::Slot(S::Ghost2), format!("… +{below} more")),
            ])));
        }
    } else {
        for row in content.into_iter() {
            push_row(&mut out, row);
        }
    }
    out.truncate(rows);
    PanelFrame {
        rows: out,
        rail: spans,
        col_hits: chip_hit.into_iter().collect(),
        col_zone: None,
        tab_spans,
    }
}

/// The actionable (cursor-targetable) row count for an arbitrary section —
/// `Row(section, i)` hits in display order. Used to flow the cursor across
/// section boundaries and to skip empty accordions.
pub fn section_rows(
    section: crate::panel::Section,
    model: &FrameModel,
    ui: &PanelUi,
    cols: usize,
    rows: usize,
) -> usize {
    let header_len = header_rows(model, false, cols).len();
    // At Full width, and at Half for the commit/branch/stash homes, git-family
    // sections are rendered by the lazygit frame
    // (`gitfull::build_git_full`, see `build_panel`), NOT by
    // `sections::content` — counting the accordion renderer's hits here
    // reported 0 for Changes (whose accordion Full body has no hit rows), so
    // `j`/`k` left the section and every action targeted row 0. Count the same
    // display space the git frame renders and `gitui::source_at` consumes.
    if (ui.width == crate::layout::PanelWidth::Full
        || (ui.width == crate::layout::PanelWidth::Half
            && matches!(
                section,
                crate::panel::Section::Commits
                    | crate::panel::Section::Branches
                    | crate::panel::Section::Stash
            )
            && ui.open.home_view() == section.home_view()
            && Some(ui.git.focus) == section.home_view()))
        && section.is_git_family()
        && let Some(view) = section.home_view()
    {
        return super::gitui::display_map(&ui.git, view, &model.panel).len();
    }
    if (ui.width == crate::layout::PanelWidth::Full || section == crate::panel::Section::Files)
        && let Some(count) = sections::list_len(
            section,
            &section_ctx(model, ui, cols, rows.saturating_sub(1), header_len),
        )
    {
        return count;
    }
    // Subtract 1 for the tab bar row in the row estimate.
    let ctx = section_ctx(model, ui, cols, rows.saturating_sub(1), header_len);
    sections::content(section, &ctx)
        .iter()
        .filter(|r| matches!(r.hit, Some(PanelHit::Row(_, _))))
        .count()
}

/// The actionable row count for the open section (row-mode cursor targets).
pub fn actionable_rows(model: &FrameModel, ui: &PanelUi, cols: usize, rows: usize) -> usize {
    section_rows(ui.open, model, ui, cols, rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::panel::{ChangeRow, MergeBanner, PanelData, Section, Stage};

    fn model_with(panel: PanelData) -> FrameModel {
        FrameModel {
            panel,
            ..Default::default()
        }
    }

    fn change(path: &str, stage: Stage) -> ChangeRow {
        let (dir, name) = match path.rsplit_once('/') {
            Some((d, n)) => (format!("{d}/"), n.to_string()),
            None => (String::new(), path.to_string()),
        };
        ChangeRow {
            status: "M".into(),
            stage,
            added_in_index: false,
            dir,
            name,
            path: path.into(),
            added: 10,
            deleted: 2,
            count: thegn_svc::git::DiffCount::Exact(12),
            submodule: None,
            incoming: false,
        }
    }

    fn text_of(line: &Line) -> String {
        let segs = |v: &[Seg]| v.iter().map(|s| s.text.clone()).collect::<String>();
        match line {
            Line::Blank => String::new(),
            Line::Fill { ch, .. } => ch.to_string(),
            Line::Segs(v) => segs(v),
            Line::Split { l, r } | Line::SplitMinLeft { l, r, .. } => {
                format!("{}|{}", segs(l), segs(r))
            }
        }
    }

    #[test]
    fn panel_skips_open_section_work_when_the_body_has_no_rows() {
        let mut built = false;
        let (content, plan) = content_with_budget(7, 3, 5, || {
            built = true;
            vec![PanelRow::blank()]
        });

        assert!(
            !built,
            "a body hidden by the panel height must not be built"
        );
        assert!(content.is_empty());
        assert_eq!(plan.content_rows, 0);
    }

    #[test]
    fn panel_builds_open_section_when_one_body_row_fits() {
        let mut built = false;
        let (content, plan) = content_with_budget(12, 3, 5, || {
            built = true;
            vec![PanelRow::blank()]
        });

        assert!(built, "a body builder runs as soon as one body row fits");
        assert_eq!(content.len(), 1);
        assert_eq!(plan.content_rows, 1);
    }

    #[test]
    fn filtered_accordion_paints_cursor_in_display_space() {
        let model = model_with(PanelData {
            changes: vec![
                change("src/lib.rs", Stage::Unstaged),
                change("src/main.rs", Stage::Unstaged),
                change("docs/main.md", Stage::Unstaged),
            ],
            ..Default::default()
        });
        let mut ui = PanelUi {
            open: Section::Changes,
            row_mode: true,
            cursor: 1,
            ..Default::default()
        };
        ui.git.filter = Some(super::super::gitui::ListFilter {
            view: super::super::gitui::GitView::Files,
            query: "main".into(),
            editing: false,
            map: Vec::new(),
        });

        let frame = build_panel(&model, &ui, 80, 24, true);
        let clicked = frame
            .rows
            .iter()
            .find(|row| row.hit == Some(PanelHit::Row(Section::Changes, 2)))
            .expect("second filtered source row is painted");
        assert_eq!(clicked.bg, Some(Tok::SelAccent));
        assert!(frame.rows.iter().all(|row| {
            row.hit != Some(PanelHit::Row(Section::Changes, 1)) || row.bg != Some(Tok::SelAccent)
        }));

        ui.width = crate::layout::PanelWidth::Full;
        ui.git.focus = super::super::gitui::GitView::Files;
        let git_frame = crate::panel::gitfull::build_git_full(&model, &ui, 120, 40, true);
        let git_hits: Vec<_> = git_frame
            .rows
            .iter()
            .filter_map(|row| match row.hit {
                Some(PanelHit::Row(Section::Changes, index)) => Some(index),
                _ => None,
            })
            .collect();
        assert!(git_hits.contains(&1));
        assert!(!git_hits.contains(&2));
        assert_eq!(
            crate::handlers::panel_changes::resolve_change_hit(&ui, &model, 1, true),
            Some((2, 1))
        );
    }

    #[test]
    fn full_layout_skips_hidden_body_builder() {
        let mut built = false;
        let rows = content_with_body_rows(0, || {
            built = true;
            vec![PanelRow::blank()]
        });

        assert!(
            !built,
            "a Full layout with no body rows must do no body work"
        );
        assert!(rows.is_empty());
    }

    #[test]
    fn frame_lists_all_sections_with_open_content() {
        let model = model_with(PanelData {
            branch: "main".into(),
            changes: vec![change("src/a.rs", Stage::Staged)],
            ..Default::default()
        });
        let ui = PanelUi::default(); // open = Changes, tab = Git
        let frame = build_panel(&model, &ui, 44, 50, true);
        let texts: Vec<String> = frame.rows.iter().map(|r| text_of(&r.line)).collect();
        let all = texts.join("\n");
        // Only Git-tab sections appear (Changes, Commits, Branches, Stash, Files).
        let git_secs = ui.tab_sections();
        for s in &git_secs {
            assert!(all.contains(s.label()), "{} missing:\n{all}", s.label());
        }
        // Work/System sections are not in the Git tab accordion.
        assert!(!all.contains("notifications"), "{all}");
        assert!(!all.contains("logs"), "{all}");
        // The open section's content (the change row) renders indented.
        assert!(all.contains("a.rs"), "{all}");
        // The footer is gone — no "more, one keystroke away" strip.
        assert!(!all.contains("MORE, ONE KEYSTROKE AWAY"), "{all}");
        // Tab bar row is present.
        assert!(all.contains("git"), "{all}");
        assert!(all.contains("work"), "{all}");
        assert!(all.contains("system"), "{all}");
        // Every accordion within the tab is numbered (the number is its jump shortcut).
        for n in 1..=git_secs.len() {
            assert!(
                all.contains(&format!("{n}")),
                "missing accordion number {n}: {all}"
            );
        }
        // Section rows carry their hits (one per tab-visible section).
        let hits: Vec<&PanelHit> = frame.rows.iter().filter_map(|r| r.hit.as_ref()).collect();
        assert_eq!(
            hits.iter()
                .filter(|h| matches!(h, PanelHit::OpenSection(_)))
                .count(),
            git_secs.len()
        );
        assert!(frame.rows.len() <= 50);
    }

    #[test]
    fn help_section_header_shows_right_aligned_search_field() {
        let model = FrameModel::default();
        let ui = PanelUi {
            open: crate::panel::Section::Help,
            tab: PanelTab::Help,
            ..Default::default()
        };
        let frame = build_panel(&model, &ui, 80, 24, true);
        let row = frame
            .rows
            .iter()
            .find(|row| row.hit == Some(PanelHit::OpenSection(crate::panel::Section::Help)))
            .expect("Help section header");
        let (Line::Split { r, .. } | Line::SplitMinLeft { r, .. }) = &row.line else {
            panic!("Help header should reserve the right side for search");
        };
        let right = r.iter().map(|seg| seg.text.as_str()).collect::<String>();
        assert!(right.contains("/ Search help"), "{right}");

        let ui = PanelUi {
            help: crate::panel::HelpPanelState {
                query: "keyboard".into(),
                searching: true,
                ..Default::default()
            },
            ..ui
        };
        let frame = build_panel(&model, &ui, 80, 24, true);
        let row = frame
            .rows
            .iter()
            .find(|row| row.hit == Some(PanelHit::OpenSection(crate::panel::Section::Help)))
            .expect("Help section header");
        let (Line::Split { r, .. } | Line::SplitMinLeft { r, .. }) = &row.line else {
            panic!("Help header should reserve the right side for search");
        };
        let right = r.iter().map(|seg| seg.text.as_str()).collect::<String>();
        assert!(right.contains("/ keyboard_"), "{right}");
    }

    #[test]
    fn pr_full_uses_the_section_page_and_keeps_the_tabs() {
        let model = model_with(PanelData {
            branch: "topic".into(),
            pr: Some(crate::panel::PrSummary {
                number: 7,
                title: "review me".into(),
                state: "OPEN".into(),
                url: "https://github.com/acme/repo/pull/7".into(),
                is_draft: false,
                review_decision: None,
            }),
            checks: vec![crate::panel::CheckLine {
                name: "build".into(),
                state: crate::panel::CheckState::Pass,
                duration_secs: None,
                details_url: None,
            }],
            ..Default::default()
        });
        let ui = PanelUi {
            open: Section::Pr,
            tab: PanelTab::Work,
            width: crate::layout::PanelWidth::Full,
            ..Default::default()
        };
        let frame = build_panel(&model, &ui, 160, 40, true);
        let all = frame
            .rows
            .iter()
            .map(|row| text_of(&row.line))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all.contains("work"), "tab bar missing: {all}");
        assert!(all.contains("CHECKS"), "PR checks missing: {all}");
        assert!(
            !all.contains("STATUS") && !all.contains("FILES"),
            "git frame leaked: {all}"
        );
    }

    #[test]
    fn git_key_does_not_claim_pr_for_either_previous_focus() {
        use termwiz::input::{KeyCode, Modifiers};
        for focus in [
            super::super::gitui::GitView::Files,
            super::super::gitui::GitView::Commits,
        ] {
            let ui = PanelUi {
                open: Section::Pr,
                row_mode: true,
                git: super::super::gitui::GitUi {
                    focus,
                    ..Default::default()
                },
                ..Default::default()
            };
            for key in [
                KeyCode::Enter,
                KeyCode::Char('c'),
                KeyCode::Char(' '),
                KeyCode::Char('s'),
                KeyCode::Char('d'),
            ] {
                assert_eq!(
                    super::super::gitui::git_key(&key, Modifiers::NONE, &ui),
                    None,
                    "{focus:?} {key:?}"
                );
            }
        }
    }

    #[test]
    fn frame_header_caps_overflowing_change_totals_without_panicking() {
        let first = ChangeRow {
            added: u32::MAX,
            count: thegn_svc::git::DiffCount::Exact(u32::MAX),
            added_in_index: false,
            incoming: true,
            ..change("src/large.rs", Stage::Unstaged)
        };
        let second = ChangeRow {
            added: 1,
            count: thegn_svc::git::DiffCount::Exact(1),
            added_in_index: false,
            incoming: true,
            ..change("src/extra.rs", Stage::Unstaged)
        };
        let model = model_with(PanelData {
            changes: vec![first, second],
            ..Default::default()
        });

        let frame = build_panel(&model, &PanelUi::default(), 44, 50, true);
        let all = frame
            .rows
            .iter()
            .map(|row| text_of(&row.line))
            .collect::<Vec<_>>()
            .join("\n");

        assert!(all.contains("capped"), "overflow label in frame: {all}");
    }

    #[test]
    fn frame_renders_only_the_configured_order() {
        let model = model_with(PanelData {
            branch: "main".into(),
            changes: vec![change("src/a.rs", Stage::Staged)],
            ..Default::default()
        });
        // Git tab with only Changes visible; Pr is Work tab so it's invisible
        // in the Git accordion even if it's in order.
        let ui = PanelUi {
            order: vec![Section::Pr, Section::Changes],
            ..Default::default() // tab = Git
        };
        let frame = build_panel(&model, &ui, 44, 40, false);
        let sections: Vec<Section> = frame
            .rows
            .iter()
            .filter_map(|r| match r.hit {
                Some(PanelHit::OpenSection(s)) => Some(s),
                _ => None,
            })
            .collect();
        // Only Changes appears in the Git tab (Pr is Work tab).
        assert_eq!(sections, vec![Section::Changes]);
        let all: String = frame
            .rows
            .iter()
            .map(|r| text_of(&r.line))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!all.contains("telemetry"), "{all}");
        assert!(!all.contains("tests"), "{all}");
    }

    #[test]
    fn merge_banner_renders_chip_conflicts_and_bar() {
        let model = model_with(PanelData {
            branch: "main".into(),
            ahead_behind: Some((3, 1)),
            merge: Some(MergeBanner {
                label: "MERGING".into(),
                onto: "origin/main".into(),
                unresolved: 2,
                total: Some(6),
            }),
            changes: vec![change("web/wp-config.php", Stage::Conflict)],
            ..Default::default()
        });
        let frame = build_panel(&model, &PanelUi::default(), 44, 50, false);
        let all: String = frame
            .rows
            .iter()
            .map(|r| text_of(&r.line))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all.contains(" MERGING "), "{all}");
        assert!(all.contains("⇡3"), "{all}");
        assert!(all.contains("⇣1"), "{all}");
        assert!(all.contains("2 conflicts"), "{all}");
        assert!(all.contains("4"), "resolved 4/6: {all}");
        assert!(all.contains("/6"), "{all}");
    }

    // Regression: a merge in progress populates BOTH the hydrated header banner
    // (model.panel.merge) and the UI flow (ui.git.flow == Merge). Both used to
    // paint an amber MERGING chip on the same header row ("merging twice"). The
    // richer banner wins; the redundant flow chip is suppressed.
    #[test]
    fn merge_banner_and_flow_show_only_one_merging_chip() {
        use crate::panel::gitui::{GitFlow, SequencerUi};
        let model = model_with(PanelData {
            branch: "main".into(),
            merge: Some(MergeBanner {
                label: "MERGING".into(),
                onto: "feature".into(),
                unresolved: 1,
                total: Some(3),
            }),
            ..Default::default()
        });
        let mut ui = PanelUi::default();
        ui.git.flow = GitFlow::Merge(SequencerUi {
            onto: "feature".into(),
            conflict: true,
        });
        let frame = build_panel(&model, &ui, 44, 50, false);
        let all: String = frame
            .rows
            .iter()
            .map(|r| text_of(&r.line))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            all.matches("MERGING").count(),
            1,
            "exactly one MERGING chip expected, got:\n{all}"
        );
    }

    // Zero unresolved conflicts means the merge is ready to commit — a good
    // state — so the count reads green, not the alarming red used mid-conflict.
    #[test]
    fn merge_zero_conflicts_reads_green_not_red() {
        let model = model_with(PanelData {
            branch: "main".into(),
            merge: Some(MergeBanner {
                label: "MERGING".into(),
                onto: "feature".into(),
                unresolved: 0,
                total: Some(2),
            }),
            ..Default::default()
        });
        let frame = build_panel(&model, &PanelUi::default(), 44, 50, false);
        let conf = frame
            .rows
            .iter()
            .find_map(|r| match &r.line {
                Line::Segs(v) => v.iter().find(|s| s.text == "no conflicts"),
                _ => None,
            })
            .expect("expected a 'no conflicts' segment");
        assert_eq!(
            conf.fg,
            Tok::Hue(Hue::Green),
            "zero conflicts must be green"
        );
    }

    // The conflict count is the actionable bit; a long onto branch name must
    // never push it off the row. The branch name clips with an ellipsis instead.
    #[test]
    fn merge_line_clips_branch_not_conflict_count() {
        let model = model_with(PanelData {
            branch: "main".into(),
            merge: Some(MergeBanner {
                label: "MERGING".into(),
                onto: "fix/worktree-pane-mirror".into(),
                unresolved: 2,
                total: Some(6),
            }),
            ..Default::default()
        });
        let frame = build_panel(&model, &PanelUi::default(), 44, 50, false);
        let all: String = frame
            .rows
            .iter()
            .map(|r| text_of(&r.line))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all.contains("2 conflicts"), "count must survive: {all}");
        assert!(all.contains('…'), "branch name should clip: {all}");
        assert!(
            !all.contains("fix/worktree-pane-mirror"),
            "full branch must be clipped: {all}"
        );
    }

    #[test]
    fn overflow_adds_the_expand_row() {
        let many: Vec<ChangeRow> = (0..40)
            .map(|i| change(&format!("src/f{i:02}.rs"), Stage::Unstaged))
            .collect();
        let model = model_with(PanelData {
            branch: "main".into(),
            changes: many,
            ..Default::default()
        });
        let frame = build_panel(&model, &PanelUi::default(), 44, 30, false);
        let all: String = frame
            .rows
            .iter()
            .map(|r| text_of(&r.line))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all.contains("more · e expand"), "{all}");
        assert!(
            frame.rows.iter().any(|r| r.hit == Some(PanelHit::Expand)),
            "{all}"
        );
        assert!(frame.rows.len() <= 30);
    }

    #[test]
    fn tiny_panel_never_overflows_height() {
        let model = model_with(PanelData {
            branch: "main".into(),
            changes: vec![change("a.rs", Stage::Staged)],
            ..Default::default()
        });
        for rows in [0usize, 3, 7, 10, 14, 19, 24] {
            let frame = build_panel(&model, &PanelUi::default(), 44, rows, false);
            assert!(frame.rows.len() <= rows, "rows={rows}");
        }
    }

    #[test]
    fn open_section_row_is_tinted_and_selected_change_inlines_preview() {
        let model = model_with(PanelData {
            branch: "main".into(),
            changes: vec![change("src/a.rs", Stage::Unstaged)],
            ..Default::default()
        });
        let ui = PanelUi {
            chg_sel: Some(0),
            row_mode: true,
            ..Default::default() // tab = Git, open = Changes
        };
        let frame = build_panel(&model, &ui, 44, 50, true);
        // The open section row carries the tint bg.
        let open_row = frame
            .rows
            .iter()
            .find(|r| r.hit == Some(PanelHit::OpenSection(Section::Changes)))
            .unwrap();
        assert_eq!(open_row.bg, Some(Tok::Slot(S::Bg1)));
        // The selected change row is tinted and the preview placeholder shows
        // (no hunks fetched in this test).
        let all: String = frame
            .rows
            .iter()
            .map(|r| text_of(&r.line))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all.contains("loading hunks"), "{all}");
        let sel = frame
            .rows
            .iter()
            .find(|r| r.hit == Some(PanelHit::Row(Section::Changes, 0)))
            .unwrap();
        assert_eq!(sel.bg, Some(Tok::SelAccent));
    }

    #[test]
    fn cursor_on_impact_footer_tints_the_row() {
        use thegn_core::semantic::{EntityChange, EntityKind, EntitySummary, Touch};
        let mut model = model_with(PanelData {
            branch: "main".into(),
            changes: vec![change("src/a.rs", Stage::Unstaged)],
            ..Default::default()
        });
        model.panel.entities = Some(EntitySummary::new(vec![(
            "src/a.rs".into(),
            vec![EntityChange {
                kind: EntityKind::Function,
                name: "f".into(),
                added: 1,
                deleted: 0,
                touch: Touch::Added,
                start_line: 1,
            }],
        )]));
        // Cursor one past the single change row lands on the impact footer.
        let ui = PanelUi {
            row_mode: true,
            cursor: model.panel.changes.len(),
            ..Default::default()
        };
        let frame = build_panel(&model, &ui, 44, 50, true);
        let footer = frame
            .rows
            .iter()
            .find(|r| r.hit == Some(PanelHit::Row(Section::Changes, model.panel.changes.len())))
            .expect("impact footer row present");
        assert_eq!(footer.bg, Some(Tok::SelAccent));
    }

    #[test]
    fn full_self_windowed_problem_count_uses_the_complete_list() {
        let model = model_with(PanelData {
            diagnostics: (0..2)
                .map(|i| crate::panel::DiagnosticItem {
                    file: format!("src/{i}.rs"),
                    line: i,
                    col: None,
                    severity: crate::panel::Severity::Error,
                    message: format!("{}-{i}", "long-detail".repeat(30)),
                    source: "test".into(),
                    code: None,
                })
                .collect(),
            ..Default::default()
        });
        let ui = PanelUi {
            width: crate::layout::PanelWidth::Full,
            open: crate::panel::Section::Problems,
            ..Default::default()
        };
        assert_eq!(
            section_rows(crate::panel::Section::Problems, &model, &ui, 150, 30),
            2
        );
    }

    #[test]
    fn normal_long_list_is_reachable_and_windowed() {
        let model = model_with(PanelData {
            diagnostics: (0..40)
                .map(|i| crate::panel::DiagnosticItem {
                    file: format!("src/{i}.rs"),
                    line: i,
                    col: None,
                    severity: crate::panel::Severity::Error,
                    message: format!("diagnostic-{i}"),
                    source: "test".into(),
                    code: None,
                })
                .collect(),
            ..Default::default()
        });
        let ui = PanelUi {
            width: crate::layout::PanelWidth::Normal,
            tab: crate::panel::PanelTab::Work,
            open: crate::panel::Section::Problems,
            problems_cursor: 35,
            cursor: 35,
            row_mode: true,
            order: vec![crate::panel::Section::Problems],
            ..Default::default()
        };
        assert_eq!(
            section_rows(crate::panel::Section::Problems, &model, &ui, 44, 15),
            40
        );
        let frame = build_panel(&model, &ui, 44, 15, true);
        let rendered = frame
            .rows
            .iter()
            .map(|row| text_of(&row.line))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("diagnostic-35"), "{rendered}");
        assert!(rendered.contains("↑"), "{rendered}");
        assert!(rendered.contains("+"), "{rendered}");
        assert!(rendered.contains("more"), "{rendered}");
        assert!(frame.rows.len() <= 15);
    }

    #[test]
    fn full_environment_cursor_can_advance_beyond_the_rendered_window() {
        let model = model_with(PanelData {
            environments: (0..12)
                .map(|i| crate::env_ui::EnvSnapshot {
                    name: format!("environment-{i}"),
                    kind: "ssh".into(),
                    placement: "ssh".into(),
                    region: String::new(),
                    size: String::new(),
                    bound: false,
                    token: None,
                    unpulled: false,
                    uncopied: false,
                    detail: Vec::new(),
                })
                .collect(),
            ..Default::default()
        });
        let ui = PanelUi {
            width: crate::layout::PanelWidth::Full,
            tab: crate::panel::PanelTab::System,
            open: Section::Environments,
            cursor: 2,
            row_mode: true,
            order: vec![Section::Environments, Section::Hosts],
            ..Default::default()
        };
        assert_eq!(header_rows(&model, false, 150).len(), 2);
        let navigation_rows = section_rows(Section::Environments, &model, &ui, 150, 15);
        assert_eq!(
            navigation_rows,
            model.panel.environments.len(),
            "navigation count must allow advancing to environment rows below the viewport"
        );
        let next_cursor = ui.cursor + 1;
        assert!(
            next_cursor < navigation_rows,
            "j can advance to the next environment"
        );
        let selected_ui = PanelUi {
            cursor: next_cursor,
            ..ui
        };

        let frame = build_panel(&model, &selected_ui, 150, 15, true);
        let selected = frame
            .rows
            .iter()
            .find(|row| row.hit == Some(PanelHit::Row(Section::Environments, 3)))
            .expect("the newly selected environment row is rendered");
        assert_eq!(selected.bg, Some(Tok::SelAccent));
    }

    #[test]
    fn unnumbered_accordion_headers_keep_the_label_column_aligned() {
        let model = model_with(PanelData::default());
        let ui = PanelUi {
            tab: crate::panel::PanelTab::Work,
            open: Section::Symbols,
            ..Default::default()
        };
        let frame = build_panel(&model, &ui, 44, 50, true);
        let symbols = frame
            .rows
            .iter()
            .find(|row| row.hit == Some(PanelHit::OpenSection(Section::Symbols)))
            .expect("Symbols accordion header is rendered");
        assert!(text_of(&symbols.line).starts_with("  symbols"));
    }

    #[test]
    fn files_row_count_matches_render_without_rendering() {
        let paths = vec![
            "src/match.rs".to_string(),
            "src/other.rs".to_string(),
            "docs/readme.md".to_string(),
        ];
        let tree = crate::panel::build_file_tree(&paths);
        let collapsed = std::collections::HashSet::from(["docs".to_string()]);
        let expected = crate::panel::file_tree_visible_filtered(&tree, &collapsed, "match").len();
        let model = model_with(PanelData {
            file_tree: tree.clone(),
            ..Default::default()
        });
        for width in [
            crate::layout::PanelWidth::Normal,
            crate::layout::PanelWidth::Half,
            crate::layout::PanelWidth::Full,
        ] {
            let ui = PanelUi {
                open: Section::Files,
                width,
                files_collapsed: collapsed.clone(),
                files_filter: "match".into(),
                ..Default::default()
            };
            let ctx = section_ctx(&model, &ui, 100, 30, 4);
            assert_eq!(sections::list_len(Section::Files, &ctx), Some(expected));
            let rendered_hits = sections::content(Section::Files, &ctx)
                .iter()
                .filter(|row| matches!(row.hit, Some(PanelHit::Row(Section::Files, _))))
                .count();
            assert_eq!(section_rows(Section::Files, &model, &ui, 100, 30), expected);
            assert_eq!(rendered_hits, expected);
        }
        let preview_ui = PanelUi {
            open: Section::Files,
            file_preview: Some(crate::panel::FilePreview::loading("src/match.rs")),
            ..Default::default()
        };
        assert_eq!(
            section_rows(Section::Files, &model, &preview_ui, 100, 30),
            0
        );
    }

    #[test]
    fn full_environments_cursor_count_includes_rows_beyond_the_window() {
        let environments = (0..10)
            .map(|i| crate::env_ui::EnvSnapshot {
                name: format!("env-{i}"),
                kind: "local".into(),
                placement: "local".into(),
                region: String::new(),
                size: String::new(),
                bound: false,
                token: None,
                unpulled: false,
                uncopied: false,
                detail: Vec::new(),
            })
            .collect();
        let model = model_with(PanelData {
            environments,
            ..Default::default()
        });
        let ui = PanelUi {
            width: crate::layout::PanelWidth::Full,
            tab: crate::panel::PanelTab::System,
            open: Section::Environments,
            order: vec![Section::Environments],
            ..Default::default()
        };
        assert_eq!(
            section_rows(Section::Environments, &model, &ui, 100, 16),
            10
        );
    }

    #[test]
    fn files_empty_body_distinguishes_pending_from_empty() {
        let body = |load| {
            let model = model_with(PanelData {
                files_load: load,
                ..Default::default()
            });
            let ui = PanelUi {
                open: Section::Files,
                ..Default::default()
            };
            let ctx = section_ctx(&model, &ui, 100, 30, 4);
            sections::content(Section::Files, &ctx)
                .iter()
                .map(|row| text_of(&row.line))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let pending = body(crate::panel::gitui::DocLoad::Pending);
        assert!(pending.contains("loading files"), "{pending}");
        let ready = body(crate::panel::gitui::DocLoad::Ready);
        assert!(ready.contains("no tracked files"), "{ready}");
    }

    #[test]
    fn detached_head_in_colocated_repo_reads_as_working_copy() {
        let mut model = FrameModel {
            panel: crate::panel::PanelData {
                branch: "HEAD".into(),
                ..Default::default()
            },
            sidebar_rows: vec![crate::sidebar::SidebarRow {
                folder_gone: false,
                active: true,
                worktree_path: Some("/repo/wt".into()),
                ..crate::sidebar::SidebarRow::base(
                    crate::sidebar::RowKind::Worktree,
                    1,
                    "wt",
                    "repo",
                )
            }],
            ..Default::default()
        };
        model.sidebar_status.git.insert(
            "/repo/wt".into(),
            crate::sidebar::GitGlyphs {
                jj: true,
                ..Default::default()
            },
        );
        let rows = header_rows(&model, true, 80);
        assert!(text_of(&rows[0].line).contains("HEAD (jj working copy)"));
    }

    fn branch_row(panel: crate::panel::PanelData, cols: usize) -> (String, Vec<Seg>) {
        let model = FrameModel {
            panel,
            ..Default::default()
        };
        let rows = header_rows(&model, true, cols);
        let (Line::Split { l, .. } | Line::SplitMinLeft { l, .. }) = &rows[0].line else {
            panic!("expected split branch row");
        };
        (text_of(&rows[0].line), l.clone())
    }

    /// Every segment of the branch row, left and right halves.
    fn branch_row_all_segments(panel: crate::panel::PanelData, cols: usize) -> Vec<Seg> {
        let model = FrameModel {
            panel,
            ..Default::default()
        };
        let rows = header_rows(&model, true, cols);
        let (Line::Split { l, r, .. } | Line::SplitMinLeft { l, r, .. }) = &rows[0].line else {
            panic!("expected split branch row");
        };
        l.iter().chain(r.iter()).cloned().collect()
    }

    fn ab_panel(read: crate::panel::UpstreamRead) -> crate::panel::PanelData {
        crate::panel::PanelData {
            branch: "main".into(),
            ahead_behind: Some((2, 1)),
            upstream_read: read,
            ..Default::default()
        }
    }

    #[test]
    fn upstream_fresh_renders_hue_arrows() {
        let (t, l) = branch_row(ab_panel(crate::panel::UpstreamRead::Fresh), 80);
        assert!(t.contains("⇡2") && t.contains("⇣1"), "{t}");
        assert!(
            l.iter()
                .any(|s| s.text == " ⇡2" && s.fg == Tok::Hue(Hue::Green))
        );
        assert!(
            l.iter()
                .any(|s| s.text == "⇣1" && s.fg == Tok::Hue(Hue::Red))
        );
    }

    #[test]
    fn upstream_stale_renders_faint_arrows() {
        let (t, l) = branch_row(ab_panel(crate::panel::UpstreamRead::Stale), 80);
        assert!(t.contains("⇡2") && t.contains("⇣1"), "{t}");
        for s in l
            .iter()
            .filter(|s| s.text.contains('⇡') || s.text.contains('⇣'))
        {
            assert_eq!(s.fg, Tok::Slot(S::Faint));
        }
    }

    #[test]
    fn upstream_unavailable_renders_dim_marker() {
        let mut p = ab_panel(crate::panel::UpstreamRead::Unavailable);
        p.ahead_behind = None;
        let (t, l) = branch_row(p, 80);
        assert!(t.contains("main upstream unavailable"), "{t}");
        assert!(
            l.iter()
                .any(|s| s.text == " upstream unavailable" && s.fg == Tok::Slot(S::Faint))
        );
    }

    #[test]
    fn stale_upstream_keeps_counts_and_names_the_staleness() {
        let (text, segments) = branch_row(ab_panel(crate::panel::UpstreamRead::Stale), 80);
        assert!(text.contains("⇡2") && text.contains("⇣1") && text.contains("stale"));
        assert!(
            segments
                .iter()
                .any(|s| { s.text == " stale" && s.fg == Tok::Slot(S::Faint) })
        );
    }

    #[test]
    fn unknown_merge_header_marks_cached_state_stale_or_unavailable() {
        let mut panel = crate::panel::PanelData {
            merge_unknown: true,
            ..Default::default()
        };
        let (text, _) = branch_row(panel.clone(), 80);
        let segments = branch_row_all_segments(panel.clone(), 80);
        assert!(text.contains("merge unavailable"), "{text}");
        assert!(
            segments
                .iter()
                .any(|s| { s.text == " merge unavailable" && s.fg == Tok::Slot(S::Faint) })
        );

        panel.merge = Some(crate::panel::MergeBanner {
            label: "MERGING".into(),
            onto: "main".into(),
            unresolved: 0,
            total: None,
        });
        let (text, _) = branch_row(panel.clone(), 80);
        let segments = branch_row_all_segments(panel, 80);
        assert!(text.contains("MERGING") && text.contains("stale"), "{text}");
        assert!(
            segments
                .iter()
                .any(|s| { s.text == " stale" && s.fg == Tok::Slot(S::Faint) })
        );
    }

    #[test]
    fn zone_chip_named_unknown_unzoned() {
        let mut p = ab_panel(crate::panel::UpstreamRead::Fresh);
        p.zone = crate::panel::ZoneChip::Named("z1".into());
        assert!(branch_row(p.clone(), 80).0.contains("zone z1"));
        p.zone = crate::panel::ZoneChip::Unknown;
        assert!(branch_row(p.clone(), 80).0.contains("zone ?"));
        p.zone = crate::panel::ZoneChip::Unzoned;
        assert!(!branch_row(p, 80).0.contains("zone"));
    }

    #[test]
    fn zone_chip_is_clipped_and_sanitised() {
        let mut p = ab_panel(crate::panel::UpstreamRead::Fresh);
        p.zone = crate::panel::ZoneChip::Named("a\u{1b}[31mbcdefghijklmnopqrstuvwxyz".into());
        let t = branch_row(p, 80).0;
        assert!(!t.contains('\u{1b}'), "{t:?}");
        assert!(!t.contains("xyz"), "{t:?}");
    }

    #[test]
    fn zone_chip_dropped_before_branch_clipped() {
        let mut p = ab_panel(crate::panel::UpstreamRead::Fresh);
        p.zone = crate::panel::ZoneChip::Named("z1".into());
        let (t, _) = branch_row(p, 14);
        assert!(!t.contains("zone"), "{t}");
        assert!(t.contains("main"), "{t}");
    }

    #[test]
    fn plain_repo_detached_head_stays_neutral() {
        let model = FrameModel {
            panel: crate::panel::PanelData {
                branch: "HEAD".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let rows = header_rows(&model, true, 80);
        assert!(text_of(&rows[0].line).contains("HEAD"));
        let (Line::Split { l, .. } | Line::SplitMinLeft { l, .. }) = &rows[0].line else {
            panic!("expected split branch row");
        };
        assert!(
            !l.iter()
                .any(|item| matches!(item.fg, Tok::Hue(Hue::Red | Hue::Amber)))
        );
    }

    fn chip_ui(width: crate::layout::PanelWidth, open: Section) -> PanelUi {
        PanelUi {
            width,
            open,
            ..Default::default()
        }
    }

    fn chip_text(ui: &PanelUi, free: usize) -> Option<String> {
        width_chip(ui, free).map(|(segs, w)| {
            let t: String = segs.iter().map(|s| s.text.clone()).collect();
            assert_eq!(w, crate::seg::seg_width(&segs));
            t
        })
    }

    #[test]
    fn width_chip_picks_the_widest_fitting_candidate() {
        use crate::layout::PanelWidth::{Full, Half, Normal};
        let dot = crate::caps::active_glyphs().middot;
        let deep = chip_ui(Normal, Section::Changes);
        let want = |s: &str| Some(s.replace('·', dot));
        // "normal · e more" is 15 wide; +3 for gap and pad.
        assert_eq!(chip_text(&deep, 18), want("normal · e more"));
        assert_eq!(chip_text(&deep, 17), want("norm · e more"));
        assert_eq!(chip_text(&deep, 12), want("normal"));
        assert_eq!(chip_text(&deep, 8), want("norm"));
        assert_eq!(chip_text(&deep, 6), None);
        assert_eq!(chip_text(&deep, 0), None);
        let flat = chip_ui(Normal, Section::Help);
        assert_eq!(chip_text(&flat, 100), want("normal"));
        assert_eq!(chip_text(&flat, 8), want("norm"));
        assert_eq!(chip_text(&flat, 6), None);
        assert_eq!(
            chip_text(&chip_ui(Half, Section::Changes), 100),
            want("half")
        );
        assert_eq!(chip_text(&chip_ui(Full, Section::Help), 100), want("full"));
        assert_eq!(chip_text(&chip_ui(Half, Section::Changes), 6), None);
    }

    #[test]
    fn narrow_tab_bar_compacts_and_never_drops_active_or_work() {
        use crate::layout::PanelWidth::Normal;
        let model = model_with(PanelData::default());
        for active in [
            PanelTab::Git,
            PanelTab::Work,
            PanelTab::System,
            PanelTab::Help,
        ] {
            for cols in [40usize, 24, 16, 12, 9, 7, 5] {
                let mut ui = chip_ui(Normal, Section::Changes);
                ui.tab = active;
                let frame = build_panel(&model, &ui, cols, 30, true);
                let tabs: Vec<PanelTab> = frame.tab_spans.iter().map(|(_, t)| *t).collect();
                assert!(tabs.contains(&active), "{active:?} at {cols}: {tabs:?}");
                if cols >= 7 {
                    assert!(
                        tabs.contains(&PanelTab::Work),
                        "work dropped at {cols}: {tabs:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn plain_terminal_hides_git_tab_and_falls_back_from_git_to_work() {
        let model = model_with(PanelData {
            repo_presence: super::super::RepoPresence::NotARepo,
            ..Default::default()
        });
        let mut ui = PanelUi {
            tab: PanelTab::Git,
            ..Default::default()
        };
        ui.fallback_from_git(false);
        assert_eq!(ui.tab, PanelTab::Work);
        let frame = build_panel(&model, &ui, 44, 30, true);
        let tabs: Vec<PanelTab> = frame.tab_spans.iter().map(|(_, tab)| *tab).collect();
        assert!(!tabs.contains(&PanelTab::Git));
        assert!(tabs.contains(&PanelTab::Work));
        assert!(tabs.contains(&PanelTab::System));
        assert!(tabs.contains(&PanelTab::Help));
        assert!(frame.rows.iter().any(|row| {
            matches!(row.hit, Some(super::super::PanelHit::OpenSection(section)) if section.tab() == PanelTab::Work)
        }));
    }

    #[test]
    fn a_remote_tui_labels_seat_sections_in_the_system_accordion() {
        let header = |model: &FrameModel, width, open, section: Section| {
            let mut ui = chip_ui(width, open);
            ui.tab = PanelTab::System;
            build_panel(model, &ui, 60, 60, true)
                .rows
                .iter()
                .find(|row| {
                    matches!(row.hit, Some(super::super::PanelHit::OpenSection(s)) if s == section)
                })
                .map(|row| text_of(&row.line))
                .unwrap_or_else(|| panic!("{section:?} row is drawn"))
        };
        let mut model = model_with(PanelData::default());
        assert!(
            !header(
                &model,
                crate::layout::PanelWidth::Normal,
                Section::Share,
                Section::Share
            )
            .contains("seat")
        );
        model.view_remote = true;
        for width in [
            crate::layout::PanelWidth::Normal,
            crate::layout::PanelWidth::Half,
        ] {
            assert!(header(&model, width, Section::Share, Section::Share).contains("share seat"));
            assert!(
                header(&model, width, Section::Forward, Section::Forward).contains("forward seat")
            );
        }
        // The Sandbox section draws the service host's containers topic.
        assert!(
            !header(
                &model,
                crate::layout::PanelWidth::Normal,
                Section::Sandbox,
                Section::Sandbox
            )
            .contains("seat")
        );

        let mut full = chip_ui(crate::layout::PanelWidth::Full, Section::Share);
        full.tab = PanelTab::System;
        let frame = build_panel(&model, &full, 100, 50, true);
        assert!(
            frame
                .rows
                .iter()
                .any(|row| text_of(&row.line).contains("share seat"))
        );
        let span = frame
            .rail
            .iter()
            .find(|span| span.section == Section::Share)
            .unwrap();
        assert!(span.row < frame.rows.len());
        assert!(span.cols.start < span.cols.end);
    }

    #[test]
    fn tab_bar_labels_compact_before_tabs_disappear() {
        use crate::layout::PanelWidth::Normal;
        let model = model_with(PanelData::default());
        let mut ui = chip_ui(Normal, Section::Changes);
        ui.tab = PanelTab::System;
        let row = |cols| {
            text_of(&build_panel(&model, &ui, cols, 30, true).rows[0].line)
                .trim()
                .to_string()
        };
        assert!(
            row(30).starts_with("git  work  system  help"),
            "{:?}",
            row(30)
        );
        assert!(row(14).starts_with("gt wk sy hp"), "{:?}", row(14));
        assert!(row(8).starts_with("g w s h"), "{:?}", row(8));
        let tight = row(5);
        assert!(
            tight.contains('w') && tight.contains('s') && tight.contains('+'),
            "{tight:?}"
        );
    }

    #[test]
    fn width_chip_uses_the_ascii_middot() {
        use crate::caps::test_override;
        use thegn_core::termcaps::UnicodeLevel;
        test_override::with_unicode(UnicodeLevel::Ascii, || {
            let ui = chip_ui(crate::layout::PanelWidth::Normal, Section::Changes);
            let text = chip_text(&ui, 40).expect("fits");
            assert!(text.contains(crate::caps::active_glyphs().middot), "{text}");
            assert!(text.is_ascii(), "{text}");
        });
    }

    #[test]
    fn build_panel_tab_row_carries_the_chip_and_its_hit() {
        use crate::layout::PanelWidth::{Half, Normal};
        let model = model_with(PanelData::default());
        let dot = crate::caps::active_glyphs().middot;
        let ui = chip_ui(Normal, Section::Changes);
        let frame = build_panel(&model, &ui, 44, 50, true);
        let row0 = text_of(&frame.rows[0].line);
        assert!(
            row0.trim_end().ends_with(&format!("normal {dot} e more")),
            "{row0:?}"
        );
        let hits: Vec<_> = frame.col_hits.iter().filter(|c| c.row == 0).collect();
        assert_eq!(hits.len(), 1, "{:?}", frame.col_hits);
        assert_eq!(hits[0].hit, PanelHit::Expand);
        assert_eq!(hits[0].cols.end, 43);
        assert_eq!(hits[0].cols.len(), "normal e more".len() + 2);
        assert!(frame.rows[0].hit.is_none());

        let half = build_panel(&model, &chip_ui(Half, Section::Changes), 44, 50, true);
        assert!(text_of(&half.rows[0].line).trim_end().ends_with("half"));

        let flat = build_panel(&model, &chip_ui(Normal, Section::Help), 44, 50, true);
        let t = text_of(&flat.rows[0].line);
        assert!(t.trim_end().ends_with("normal"), "{t:?}");
        assert!(!t.contains("more"), "{t:?}");
    }

    #[test]
    fn zone_chip_yields_to_flow_chips_before_the_branch_clips() {
        let model = model_with(PanelData {
            branch: "main".into(),
            zone: crate::panel::ZoneChip::Named("z1".into()),
            ..Default::default()
        });
        let mut ui = PanelUi::default();
        ui.git.flow = crate::panel::gitui::GitFlow::Diffing("abcdef1234".into());
        // " main" (5) + " DIFF vs abcdef1 " + pad (18) fills most of 24 cells:
        // there is no room left for "zone z1 " (8) without clipping the branch.
        let rows = header_with_flow_chips(&model, &ui, true, 24);
        let t = text_of(&rows[0].line);
        assert!(t.contains("DIFF vs abcdef1"), "{t}");
        assert!(!t.contains("zone"), "{t}");
        // With room for all three the zone chip stays.
        let rows = header_with_flow_chips(&model, &ui, true, 40);
        assert!(text_of(&rows[0].line).contains("zone z1"));
    }

    #[test]
    fn zone_chip_fit_counts_wide_branch_glyphs_in_cells() {
        let mut p = ab_panel(crate::panel::UpstreamRead::Fresh);
        p.ahead_behind = None;
        // 6 chars but 12 cells: " " + branch = 13 cells, + "zone z1 " = 21.
        p.branch = "功能功能功能".into();
        p.zone = crate::panel::ZoneChip::Named("z1".into());
        let (t, _) = branch_row(p, 18);
        assert!(!t.contains("zone"), "{t}");
    }

    #[test]
    fn binary_only_changes_header_reads_bin_not_zero_counts() {
        let mut bin = change("assets/logo.png", Stage::Unstaged);
        bin.added = 0;
        bin.deleted = 0;
        bin.count = thegn_svc::git::DiffCount::Binary;
        let model = model_with(PanelData {
            branch: "main".into(),
            changes: vec![bin.clone()],
            ..Default::default()
        });
        let rows = header_rows(&model, true, 44);
        let t = text_of(&rows[1].line);
        assert!(t.contains("bin"), "{t}");
        assert!(!t.contains("+0"), "{t}");
        // A text change alongside keeps the exact line counts.
        let model = model_with(PanelData {
            branch: "main".into(),
            changes: vec![bin, change("src/a.rs", Stage::Unstaged)],
            ..Default::default()
        });
        let t = text_of(&header_rows(&model, true, 44)[1].line);
        assert!(t.contains("+10") && t.contains("−2"), "{t}");
    }

    #[test]
    fn cursor_window_keeps_the_cursor_inside_every_window_size() {
        for shown in 0..6usize {
            for pos in 0..20usize {
                let (start, rows, above) = cursor_window(Some(pos), shown);
                assert!(
                    rows + usize::from(above) <= shown,
                    "shown={shown} pos={pos}"
                );
                if shown > 0 {
                    assert!(
                        (start..start + rows).contains(&pos),
                        "shown={shown} pos={pos} -> {start}+{rows}"
                    );
                }
            }
        }
        assert_eq!(cursor_window(None, 4), (0, 4, false));
        assert_eq!(cursor_window(Some(9), 4), (7, 3, true));
    }

    #[test]
    fn one_row_accordion_window_still_shows_the_cursor_row() {
        let model = model_with(PanelData {
            diagnostics: (0..40)
                .map(|i| crate::panel::DiagnosticItem {
                    file: format!("src/{i}.rs"),
                    line: i,
                    col: None,
                    severity: crate::panel::Severity::Error,
                    message: format!("diagnostic-{i}"),
                    source: "test".into(),
                    code: None,
                })
                .collect(),
            ..Default::default()
        });
        let ui = PanelUi {
            width: crate::layout::PanelWidth::Normal,
            tab: crate::panel::PanelTab::Work,
            open: crate::panel::Section::Problems,
            problems_cursor: 35,
            cursor: 35,
            row_mode: true,
            order: vec![crate::panel::Section::Problems],
            ..Default::default()
        };
        // Seven frame rows leave a one-row grant after the tab, header,
        // section, and padding, so the selected item must use that row.
        let frame = build_panel(&model, &ui, 44, 7, true);
        let rendered = frame
            .rows
            .iter()
            .map(|row| text_of(&row.line))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            frame
                .rows
                .iter()
                .any(|r| r.hit == Some(PanelHit::Row(Section::Problems, 35))),
            "{rendered}"
        );
        assert!(frame.rows.len() <= 7, "{rendered}");
    }

    #[test]
    fn one_row_accordion_overflow_keeps_selected_file_and_expand_hit() {
        let paths = vec!["a.rs".to_string(), "b.rs".to_string(), "c.rs".to_string()];
        let model = model_with(PanelData {
            file_tree: crate::panel::build_file_tree(&paths),
            ..Default::default()
        });
        let ui = PanelUi {
            width: crate::layout::PanelWidth::Normal,
            tab: crate::panel::PanelTab::Git,
            open: Section::Files,
            cursor: 2,
            row_mode: true,
            order: vec![Section::Files],
            ..Default::default()
        };
        let frame = build_panel(&model, &ui, 44, 8, true);
        let rendered = frame
            .rows
            .iter()
            .map(|row| text_of(&row.line))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            frame
                .rows
                .iter()
                .any(|r| r.hit == Some(PanelHit::Row(Section::Files, 2))),
            "{rendered}"
        );
        assert!(
            frame.rows.iter().any(|r| r.hit == Some(PanelHit::Expand)),
            "{rendered}"
        );
        assert!(rendered.contains("↑2 above"), "{rendered}");
        assert!(frame.rows.len() <= 8, "{rendered}");
    }

    #[test]
    fn one_row_accordion_window_keeps_selected_file_visible() {
        let paths = vec!["a.rs".to_string(), "b.rs".to_string(), "c.rs".to_string()];
        let model = model_with(PanelData {
            file_tree: crate::panel::build_file_tree(&paths),
            ..Default::default()
        });
        let ui = PanelUi {
            width: crate::layout::PanelWidth::Normal,
            tab: crate::panel::PanelTab::Git,
            open: Section::Files,
            cursor: 2,
            row_mode: true,
            order: vec![Section::Files],
            ..Default::default()
        };
        let frame = build_panel(&model, &ui, 44, 7, true);
        let rendered = frame
            .rows
            .iter()
            .map(|row| text_of(&row.line))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            frame
                .rows
                .iter()
                .any(|r| r.hit == Some(PanelHit::Row(Section::Files, 2))),
            "{rendered}"
        );
        assert!(frame.rows.len() <= 7, "{rendered}");
    }

    #[test]
    fn one_row_full_window_keeps_selected_file_visible() {
        let paths = vec!["a.rs".to_string(), "b.rs".to_string(), "c.rs".to_string()];
        let model = model_with(PanelData {
            file_tree: crate::panel::build_file_tree(&paths),
            ..Default::default()
        });
        let ui = PanelUi {
            width: crate::layout::PanelWidth::Full,
            tab: crate::panel::PanelTab::Git,
            open: Section::Files,
            cursor: 2,
            row_mode: true,
            order: vec![Section::Files],
            ..Default::default()
        };
        let frame = build_panel(&model, &ui, 44, 7, true);
        let rendered = frame
            .rows
            .iter()
            .map(|row| text_of(&row.line))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            frame
                .rows
                .iter()
                .any(|r| r.hit == Some(PanelHit::Row(Section::Files, 2))),
            "{rendered}"
        );
        assert!(frame.rows.len() <= 7, "{rendered}");
    }

    #[test]
    fn scrolled_narrow_accordion_window_keeps_the_sections_below() {
        let paths: Vec<String> = ["a.rs", "b.rs", "c.rs", "d.rs"]
            .iter()
            .map(|p| p.to_string())
            .collect();
        let model = model_with(PanelData {
            file_tree: crate::panel::build_file_tree(&paths),
            ..Default::default()
        });
        // 8 rows grant the open body one row, 9 rows grant two (one of which
        // is reserved for "+N more"); a cursor below the head scrolls both.
        for (rows, cursor) in [(8, 2), (8, 3), (9, 1), (9, 2)] {
            let ui = PanelUi {
                width: crate::layout::PanelWidth::Normal,
                tab: crate::panel::PanelTab::Git,
                open: Section::Files,
                cursor,
                row_mode: true,
                order: vec![Section::Files, Section::Changes],
                ..Default::default()
            };
            let frame = build_panel(&model, &ui, 44, rows, true);
            let rendered = frame
                .rows
                .iter()
                .map(|row| text_of(&row.line))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                frame
                    .rows
                    .iter()
                    .any(|r| r.hit == Some(PanelHit::Row(Section::Files, cursor))),
                "rows={rows} cursor={cursor}:\n{rendered}"
            );
            assert!(
                frame
                    .rows
                    .iter()
                    .any(|r| r.hit == Some(PanelHit::OpenSection(Section::Changes))),
                "the section below the open body was pushed off the panel \
                 (rows={rows} cursor={cursor}):\n{rendered}"
            );
        }
    }

    #[test]
    fn behind_only_divergence_is_separated_from_the_branch_name() {
        let panel = crate::panel::PanelData {
            branch: "main".into(),
            ahead_behind: Some((0, 3)),
            ..Default::default()
        };
        let (t, _) = branch_row(panel, 80);
        assert!(t.contains("main ⇣3"), "{t}");
        assert!(!t.contains("main⇣3"), "{t}");
    }

    #[test]
    fn long_help_query_keeps_its_typed_tail_and_the_section_label() {
        let model = FrameModel::default();
        let query = format!("{}tail", "x".repeat(80));
        for searching in [true, false] {
            let ui = PanelUi {
                open: crate::panel::Section::Help,
                tab: PanelTab::Help,
                help: crate::panel::HelpPanelState {
                    query: query.clone(),
                    searching,
                    ..Default::default()
                },
                ..Default::default()
            };
            let cols = 44;
            let frame = build_panel(&model, &ui, cols, 24, true);
            let row = frame
                .rows
                .iter()
                .find(|row| row.hit == Some(PanelHit::OpenSection(crate::panel::Section::Help)))
                .expect("Help section header");
            let (Line::Split { l, r } | Line::SplitMinLeft { l, r, .. }) = &row.line else {
                panic!("Help header should be a split row");
            };
            let right = r.iter().map(|seg| seg.text.as_str()).collect::<String>();
            let expected_tail = if searching { "tail_" } else { "tail" };
            assert!(right.trim_end().ends_with(expected_tail), "{right}");
            // Right wins a Split row: it must leave the label and a gap.
            assert!(
                crate::seg::seg_width(l) + 1 + crate::seg::seg_width(r) <= cols,
                "searching={searching}: {right}"
            );
        }
    }

    #[test]
    fn clip_start_measures_sanitized_text_and_keeps_grapheme_boundaries() {
        let q = format!("{}tail", "\u{200B}".repeat(40));
        let clipped = clip_start(&q, 10);
        let painted = seg(Tok::Slot(S::Text), clipped.clone());
        assert!(crate::seg::seg_width(&[painted]) <= 10, "{clipped}");
        assert!(clipped.ends_with("tail"), "{clipped}");
        assert_eq!(clip_start("xxx界\u{301}a", 3), "…a");
    }

    #[test]
    fn help_header_fits_small_widths_and_empty_queries() {
        for (cols, searching) in [(10usize, true), (10, false), (18, false), (18, true)] {
            let model = model_with(PanelData::default());
            let ui = PanelUi {
                open: crate::panel::Section::Help,
                tab: PanelTab::Help,
                help: crate::panel::HelpPanelState {
                    searching,
                    ..Default::default()
                },
                ..Default::default()
            };
            let frame = build_panel(&model, &ui, cols, 24, true);
            let row = frame
                .rows
                .iter()
                .find(|row| row.hit == Some(PanelHit::OpenSection(crate::panel::Section::Help)))
                .expect("Help section header");
            let (Line::Split { l, r } | Line::SplitMinLeft { l, r, .. }) = &row.line else {
                panic!("Help header should be a split row");
            };
            let label = l.iter().map(|seg| seg.text.as_str()).collect::<String>();
            assert!(
                label.to_lowercase().contains("help"),
                "cols={cols}: {label:?}"
            );
            let right = r.iter().map(|seg| seg.text.as_str()).collect::<String>();
            if !r.is_empty() {
                assert!(
                    crate::seg::seg_width(l) + 1 + crate::seg::seg_width(r) <= cols,
                    "cols={cols} searching={searching}: {label:?} {right:?}"
                );
            }
        }
    }
}
