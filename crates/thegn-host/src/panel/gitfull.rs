//! The lazygit-grade Full-width git frame: when the panel is at
//! [`PanelWidth::Full`](crate::layout::PanelWidth) and the open section is
//! git-family, the whole body becomes a multi-region layout — the existing
//! frame header, a STATUS strip (branch, divergence, flow chips, the pending
//! spinner), a side column of the four git lists (FILES · BRANCHES · COMMITS
//! · STASH, the focused one getting the lion's share of rows), a
//! focus-dependent main region across a vertical `│` seam, and a context help
//! bar fed by the same `gitui::context_keys` tables that drive dispatch.
//!
//! Pure view-model: fixed `PanelData` + `GitUi` in, `PanelFrame` out. Side
//! list rows carry [`PanelHit::Row`] with their home [`Section`] so the
//! existing mouse/cursor machinery works unchanged; list headers carry
//! [`PanelHit::OpenSection`].

use thegn_core::rebase_todo::TodoAction;
use thegn_core::theme::Hue;
use thegn_core::util::age;
use thegn_core::viz;

use crate::chrome::{FrameModel, S};
use crate::seg::{self, Line, Seg, Tok, seg, sp};

use super::frame::PanelFrame;
use super::gitui::{GitFlow, GitView, RebaseUi, context_keys};
use super::sections::{PanelRow, diff_count_label, filter_row, filtered_indices};
use super::{PanelData, PanelHit, PanelUi, Section, Stage, graph, staging};

/// Side column width including the vertical divider cell.
const SIDE_W: usize = 34;

// Token shorthands (local copies — the sections ones are private).
fn t() -> Tok {
    Tok::Slot(S::Text)
}
fn d() -> Tok {
    Tok::Slot(S::Dim)
}
fn f() -> Tok {
    Tok::Slot(S::Faint)
}
fn g() -> Tok {
    Tok::Slot(S::Ghost)
}
fn g2() -> Tok {
    Tok::Slot(S::Ghost2)
}
fn g3() -> Tok {
    Tok::Slot(S::Ghost3)
}
fn ac() -> Tok {
    Tok::Slot(S::Accent)
}
fn hue(h: Hue) -> Tok {
    Tok::Hue(h)
}

/// The non-cursor selection tint (same as the staging renderer's).
fn range_tint() -> Tok {
    Tok::Sel(Hue::Blue, 10)
}

/// The loading line for a region whose document fetch is still out (the
/// sections spinner pattern, copied locally).
fn spinner(tick: u64, what: &str) -> PanelRow {
    PanelRow::plain(Line::segs(vec![
        seg(ac(), viz::spin(tick).to_string()),
        seg(d(), format!(" loading {what}…")),
    ]))
}

/// The staging-document seam: the loop's generation-tagged fetches store
/// the live doc on `GitUi` (`stage_doc` for the working-tree diff,
/// `patch_doc` for a drilled commit's file); regions read whichever the
/// focus calls for and show a spinner while the fetch is out.
fn stage_doc(ui: &PanelUi) -> Option<&crate::panel::gitui::StageDocState> {
    match ui.git.focus {
        GitView::PatchBuilding => ui.git.patch_doc.as_ref(),
        _ => ui.git.stage_doc.as_ref(),
    }
}

/// Map a (possibly drilled) focus to the side list that anchors it.
fn home_list(focus: GitView) -> GitView {
    match focus {
        GitView::Files | GitView::Staging => GitView::Files,
        GitView::Branches => GitView::Branches,
        GitView::Stash => GitView::Stash,
        _ => GitView::Commits,
    }
}

/// Display-ordered source indices of a side list under its live filter.
fn list_indices(ui: &PanelUi, data: &PanelData, view: GitView) -> Vec<usize> {
    match view {
        GitView::Files => filtered_indices(ui, view, data.changes.len(), |i| {
            data.changes[i].path.clone()
        }),
        GitView::Branches => filtered_indices(ui, view, data.branches.len(), |i| {
            format!(
                "{} {}",
                data.branches[i].kind.label(),
                data.branches[i].name
            )
        }),
        GitView::Commits => filtered_indices(ui, view, data.commits.len(), |i| {
            format!("{} {}", data.commits[i].short, data.commits[i].subject)
        }),
        GitView::Stash => filtered_indices(ui, view, data.stashes.len(), |i| {
            data.stashes[i].message.clone()
        }),
        _ => Vec::new(),
    }
}

/// A scroll window keeping `cursor` visible within `avail` rows.
fn window(len: usize, avail: usize, cursor: usize) -> std::ops::Range<usize> {
    if avail == 0 || len == 0 {
        return 0..0;
    }
    if len <= avail {
        return 0..len;
    }
    let cursor = cursor.min(len - 1);
    let skip = (cursor + 1).saturating_sub(avail).min(len - avail);
    skip..skip + avail
}

/// A variable-height scroll window: items have per-item physical heights via
/// `height(i)`; return the contiguous range of items to render within a
/// `budget` of physical lines, keeping the `cursor` item visible. Whole items
/// only — when the cursor item alone is taller than the budget, its range is
/// returned and the caller clips it to `budget`.
fn vwindow(
    len: usize,
    budget: usize,
    cursor: usize,
    height: impl Fn(usize) -> usize,
) -> std::ops::Range<usize> {
    if budget == 0 || len == 0 {
        return 0..0;
    }
    let cursor = cursor.min(len - 1);
    // Cursor item alone overflows: show just it (clipped by the caller).
    if height(cursor) >= budget {
        return cursor..cursor + 1;
    }
    let mut lo = cursor;
    let mut hi = cursor; // inclusive
    let mut used = height(cursor);
    // Grow below first (keep following items visible), then above, alternating
    // until neither side fits.
    loop {
        let mut grew = false;
        if hi + 1 < len && used + height(hi + 1) <= budget {
            hi += 1;
            used += height(hi);
            grew = true;
        }
        if lo > 0 && used + height(lo - 1) <= budget {
            lo -= 1;
            used += height(lo);
            grew = true;
        }
        if !grew {
            break;
        }
    }
    lo..hi + 1
}

fn short7(sha: &str) -> String {
    sha.chars().take(7).collect()
}

// ---- status region ----------------------------------------------------------

/// Flow chips for the status row: `REBASING`, `MERGING`, `CHERRY-PICK`,
/// `REVERTING`, `BISECT g/c`, `DIFF vs x`, `PATCH n lines`.
fn flow_chips(flow: &GitFlow, merge_banner: bool) -> Vec<Seg> {
    match flow {
        GitFlow::None => Vec::new(),
        GitFlow::Rebase(_) => vec![sp(1), Seg::chip(hue(Hue::Amber), " REBASING ")],
        // The frame header already carries the richer MERGING banner (from the
        // hydrated MERGE_HEAD state); repeating it in the STATUS strip painted a
        // second amber MERGING box. Suppress the strip chip when the banner shows.
        GitFlow::Merge(_) if merge_banner => Vec::new(),
        GitFlow::Merge(s) => {
            let label = if s.conflict {
                " MERGING ⚑ "
            } else {
                " MERGING "
            };
            vec![sp(1), Seg::chip(hue(Hue::Amber), label)]
        }
        GitFlow::CherryPick(s) => {
            let label = if s.conflict {
                " CHERRY-PICK ⚑ "
            } else {
                " CHERRY-PICK "
            };
            vec![sp(1), Seg::chip(hue(Hue::Purple), label)]
        }
        GitFlow::Revert(s) => {
            let label = if s.conflict {
                " REVERTING ⚑ "
            } else {
                " REVERTING "
            };
            vec![sp(1), Seg::chip(hue(Hue::Purple), label)]
        }
        GitFlow::Bisect(b) => vec![
            sp(1),
            Seg::chip(
                hue(Hue::Amber),
                format!(
                    " BISECT {}/{} ",
                    b.good,
                    b.culprit
                        .as_deref()
                        .map(short7)
                        .unwrap_or_else(|| "?".into())
                ),
            ),
        ],
        GitFlow::Patch(p) => vec![
            sp(1),
            Seg::chip(hue(Hue::Purple), format!(" PATCH {} lines ", p.marked())),
        ],
        GitFlow::Diffing(r) => vec![sp(1), Seg::chip(hue(Hue::Blue), format!(" DIFF vs {r} "))],
    }
}

/// The `1 STATUS` strip — ONE row (the frame header above already carries
/// the branch + divergence; repeating them was dead weight): the numbered
/// label, the live flow chips, and the pending spinner on the right.
fn status_rows(model: &FrameModel, ui: &PanelUi, _focused: bool) -> Vec<PanelRow> {
    let data = &model.panel;
    let mut right: Vec<Seg> = Vec::new();
    if let Some(p) = &ui.git.pending {
        right.push(seg(ac(), viz::spin(ui.docs.tick).to_string()));
        right.push(seg(d(), format!(" {}…", p.label)));
        right.push(sp(1));
    } else {
        let stash_count = if data.stash_unknown {
            "unavailable".to_string()
        } else {
            data.stash_count.to_string()
        };
        right.push(seg(g2(), format!("{stash_count} stashed · ")));
        right.push(seg(g2(), format!("{} changed", data.changes.len())));
        right.push(sp(1));
    }
    let mut l = vec![sp(3), seg(d(), "STATUS")];
    l.extend(flow_chips(&ui.git.flow, data.merge.is_some()));
    if super::staging::active_worktree_jj(model) {
        l.push(Seg::chip(hue(Hue::Amber), " jj: git index ignored "));
    }
    if let Some(snapshot) = &data.review_snapshot {
        let unresolved = snapshot
            .conversation
            .threads
            .iter()
            .filter(|thread| !thread.resolved)
            .count();
        l.push(seg(
            g2(),
            format!(" {} ", crate::caps::active_glyphs().middot),
        ));
        l.push(seg(
            ac(),
            format!(
                "PR review: {unresolved} unresolved {} Tab in Diff",
                crate::caps::active_glyphs().middot
            ),
        ));
    } else if let Some(status) = &data.review_snapshot_status {
        l.push(seg(
            g2(),
            format!(" {} ", crate::caps::active_glyphs().middot),
        ));
        l.push(seg(hue(Hue::Amber), format!("PR review: {status}")));
    }
    vec![PanelRow::plain(Line::split(l, right))]
}

// ---- side column ------------------------------------------------------------

/// One side-list item's seg run plus the hanging-indent width for its wrapped
/// continuation lines — the display width of the fixed prefix (gutter, status
/// glyph / head marker / stash index) before the primary text, so wrapped text
/// aligns under the name rather than the gutter. No tint/hit — the caller
/// attaches those and wraps via `item_block`.
fn item_segs(data: &PanelData, view: GitView, src: usize) -> (Vec<Seg>, usize) {
    match view {
        GitView::Files => {
            let c = &data.changes[src];
            let tok = match c.stage {
                Stage::Staged => hue(Hue::Green),
                Stage::Conflict => hue(Hue::Red),
                Stage::Untracked => g(),
                Stage::Unstaged => hue(Hue::Amber),
            };
            let prefix = vec![sp(1), seg(tok, format!("{:>2}", c.status)), sp(1)];
            let indent = seg::seg_width(&prefix);
            let mut segs = prefix;
            // Path prefix is a label, not scaffolding — `faint`, not the
            // `ghost2` floor (see the changes section).
            segs.push(seg(f(), c.dir.clone()));
            segs.push(seg(d(), c.name.clone()));
            (segs, indent)
        }
        GitView::Branches => {
            let b = &data.branches[src];
            let prefix = vec![sp(1), if b.is_head { seg(ac(), "*") } else { sp(1) }, sp(1)];
            let indent = seg::seg_width(&prefix);
            let mut v = prefix;
            v.push(seg(hue(Hue::Teal), b.kind.label()));
            v.push(sp(1));
            v.push(seg(if b.is_head { t() } else { d() }, b.name.clone()));
            if b.ahead > 0 {
                v.push(seg(hue(Hue::Green), format!(" ⇡{}", b.ahead)));
            }
            if b.behind > 0 {
                v.push(seg(hue(Hue::Red), format!(" ⇣{}", b.behind)));
            }
            if b.pr.is_some() {
                v.push(seg(
                    hue(Hue::Green),
                    format!(" {}", crate::caps::active_glyphs().dot_filled),
                ));
            }
            (v, indent)
        }
        GitView::Stash => {
            let s = &data.stashes[src];
            let prefix = vec![sp(1), seg(ac(), format!("{}", s.index)), sp(1)];
            let indent = seg::seg_width(&prefix);
            let mut segs = prefix;
            segs.push(seg(d(), s.message.clone()));
            (segs, indent)
        }
        _ => (Vec::new(), 0),
    }
}

/// Pre-render the commits list with its lane graph and marks.
fn commit_graph_items(data: &PanelData, ui: &PanelUi, side_w: usize) -> Vec<(Vec<Seg>, usize)> {
    let layout = graph::layout(&data.commits);
    let marks = graph::GraphMarks {
        copied: &ui.git.clipboard,
        base: ui.git.mark_base.as_deref(),
        diff_mark: ui.git.diff_mark.as_deref(),
    };
    let selected = list_indices(ui, data, GitView::Commits)
        .get(ui.git.cur.commits)
        .copied();
    let gutter = layout
        .iter()
        .map(|row| row.cells.len().min(graph::MAX_LANES))
        .max()
        .unwrap_or(1)
        .max(1);
    let indent = (1 + 1 + gutter + 1 + 7 + 1).min(side_w);
    // `graph::rows` normally cuts its left column to the terminal width. The
    // side list wraps items itself, so retain the full subject here and let
    // `item_block` apply the actual side-column width.
    graph::rows(&data.commits, &layout, &marks, selected, usize::MAX)
        .into_iter()
        .map(|line| {
            let segs = match line {
                Line::Split { l, .. } | Line::SplitMinLeft { l, .. } | Line::Segs(l) => l,
                Line::Blank | Line::Fill { .. } => Vec::new(),
            };
            (segs, indent)
        })
        .collect()
}

/// Wrap one item's seg run into a block of `PanelRow`s, every row carrying the
/// item's `hit` and (when `bg` is set) its selection tint — so the highlight
/// and the click target span all wrapped continuation lines.
fn item_block(
    segs: &[Seg],
    cont_indent: usize,
    side_w: usize,
    hit: PanelHit,
    bg: Option<Tok>,
) -> Vec<PanelRow> {
    seg::wrap(segs, side_w, cont_indent)
        .into_iter()
        .map(|line| {
            let mut r = PanelRow::plain(Line::Segs(line)).with_hit(hit);
            if let Some(b) = bg {
                r = r.with_bg(b);
            }
            r
        })
        .collect()
}

/// Split `body` rows across the four lists. Every list needs its header;
/// beyond that the focused list is satisfied first, then the others in
/// usefulness order (commits, branches, files, stash) — so a short focused
/// list (a clean tree, an empty stash) hands its slack to the commit log
/// instead of leaving the column blank.
fn allocate_side(needs: &[usize; 4], focus: usize, body: usize) -> [usize; 4] {
    // Floor: header + up to 2 items each.
    let mut alloc = [0usize; 4];
    for i in 0..4 {
        alloc[i] = needs[i].min(3);
    }
    let mut used: usize = alloc.iter().sum();
    if used > body {
        // Tight: shed from the bottom of the stack (stash first), down to
        // bare headers, then drop headers entirely.
        for floor in [1usize, 0] {
            for i in (0..4).rev() {
                while alloc[i] > floor && used > body {
                    alloc[i] -= 1;
                    used -= 1;
                }
            }
        }
        return alloc;
    }
    // Grow toward each list's full need: focused first, then by usefulness.
    let order = [focus, 2, 1, 0, 3];
    let mut seen = [false; 4];
    for i in order {
        if seen[i] {
            continue;
        }
        seen[i] = true;
        let grow = (needs[i].saturating_sub(alloc[i])).min(body - used);
        alloc[i] += grow;
        used += grow;
        if used == body {
            break;
        }
    }
    alloc
}

/// The four stacked side lists: `[n] NAME` headers (accent when focused),
/// items with `PanelHit::Row(section, display_idx)`, cursor/range tints on
/// the focused list, and `allocate_side` spreading the column's full
/// height across them.
fn side_rows(
    model: &FrameModel,
    ui: &PanelUi,
    focused: bool,
    body: usize,
    side_w: usize,
) -> Vec<PanelRow> {
    let data = &model.panel;
    let lists: [(GitView, Section, &str); 4] = [
        (GitView::Files, Section::Changes, "FILES"),
        (GitView::Branches, Section::Branches, "BRANCHES"),
        (GitView::Commits, Section::Commits, "COMMITS"),
        (GitView::Stash, Section::Stash, "STASH"),
    ];
    let focus_list = home_list(ui.git.focus);
    let focus_pos = lists
        .iter()
        .position(|(v, _, _)| *v == focus_list)
        .unwrap_or(2);
    let indices: Vec<Vec<usize>> = lists
        .iter()
        .map(|(v, _, _)| list_indices(ui, data, *v))
        .collect();
    let commit_items = commit_graph_items(data, ui, side_w);
    // Breathing room between lists when the column is tall enough.
    let gaps = if body >= 20 { 3 } else { 0 };
    let avail = body.saturating_sub(gaps);
    // Needs are PHYSICAL rows: a header plus each item's wrapped height, so a
    // list holding wrapping items asks for (and is granted) the rows it needs
    // rather than one-per-item. Capped at the column height — no list needs
    // more — which also bounds the wrap cost to ~`avail` items per list.
    let needs: [usize; 4] = std::array::from_fn(|i| {
        let (view, _, _) = lists[i];
        let mut n = 1usize; // header
        for &src in &indices[i] {
            let (segs, indent) = if view == GitView::Commits {
                commit_items.get(src).cloned().unwrap_or_default()
            } else {
                item_segs(data, view, src)
            };
            n += seg::wrap(&segs, side_w, indent).len();
            if n >= avail {
                break;
            }
        }
        if view == focus_list && ui.git.filter.as_ref().is_some_and(|f| f.view == focus_list) {
            n += 1;
        }
        n.min(avail.max(1))
    });
    let allocs = allocate_side(&needs, focus_pos, avail);

    let mut out: Vec<PanelRow> = Vec::new();
    for (li, (view, section, name)) in lists.iter().enumerate() {
        let ix = &indices[li];
        let is_focus = *view == focus_list;
        let alloc = allocs[li];
        if alloc == 0 {
            continue;
        }
        if gaps > 0 && li > 0 {
            out.push(PanelRow::blank());
        }
        // Physical-line budget for this list's items: its allocation, less the
        // header row and (on the focused list) the filter row.
        let filter = if is_focus {
            filter_row(ui, *view, ix.len())
        } else {
            None
        };
        let shown = alloc
            .saturating_sub(1)
            .saturating_sub(usize::from(filter.is_some()));

        let cursor = ui.git.cur.get(*view).min(ix.len().saturating_sub(1));
        let on_view = ui.git.focus == *view;

        // A list item's seg run + hanging indent, and its wrapped physical
        // height. Items wrap (rather than truncate) to fit `side_w`.
        let item = |di: usize| -> (Vec<Seg>, usize) {
            if *view == GitView::Commits {
                commit_items.get(ix[di]).cloned().unwrap_or_default()
            } else {
                item_segs(data, *view, ix[di])
            }
        };
        let height = |di: usize| -> usize {
            let (segs, ind) = item(di);
            seg::wrap(&segs, side_w, ind).len()
        };
        let range = vwindow(ix.len(), shown, if is_focus { cursor } else { 0 }, height);
        let shown_items = range.len();

        // Header — the count badge reflects items actually shown. The digit is
        // the section's REAL jump key (its 1-based position in the tab's
        // order), not lazygit's fixed numbering — the old `li + 2` labels
        // invited pressing `4` next to COMMITS, which opened STASH.
        let digit = ui
            .tab_sections()
            .iter()
            .position(|s| s == section)
            .map(|p| {
                if p == 9 {
                    "0".to_string()
                } else {
                    (p + 1).to_string()
                }
            })
            .unwrap_or_default();
        let mut label = seg(if is_focus { ac() } else { d() }, *name);
        if is_focus {
            label = label.bold();
        }
        let mut header = vec![
            sp(1),
            seg(if is_focus { ac() } else { g2() }, digit).bold(),
            sp(1),
            label,
        ];
        if !ix.is_empty() {
            header.push(seg(
                g3(),
                if ix.len() > shown_items {
                    format!(" {}/{}", shown_items, ix.len())
                } else {
                    format!(" {}", ix.len())
                },
            ));
        }
        out.push(PanelRow::plain(Line::segs(header)).with_hit(PanelHit::OpenSection(*section)));
        if let Some(fr) = filter {
            out.push(fr);
        }

        // Emit each item as a block of wrapped rows, hard-capping the total at
        // `shown` physical lines so a tall list never steals another's rows.
        let mut emitted = 0usize;
        for di in range {
            if emitted >= shown {
                break;
            }
            let bg = if is_focus && di == cursor {
                Some(if focused && on_view {
                    Tok::SelAccent
                } else {
                    range_tint()
                })
            } else if is_focus
                && on_view
                && ui.git.sel_anchor.is_some()
                && ui.git.selection().contains(&di)
            {
                Some(range_tint())
            } else {
                None
            };
            let (segs, ind) = item(di);
            for row in item_block(&segs, ind, side_w, PanelHit::Row(*section, di), bg) {
                if emitted >= shown {
                    break;
                }
                out.push(row);
                emitted += 1;
            }
        }
    }
    out
}

// ---- main region ------------------------------------------------------------

/// The staging main region: the live diff doc (cursor-windowed), a loading
/// spinner while the fetch is out, or — outside the drill — the selected
/// file's summary plus the "enter to stage lines" hint.
fn staging_region(
    data: &PanelData,
    ui: &PanelUi,
    focused: bool,
    w: usize,
    avail: usize,
) -> Vec<PanelRow> {
    match (&ui.git.staging, stage_doc(ui)) {
        (Some(st), Some(state)) if state.path == st.path && state.pane == st.pane => {
            let search_hits = st
                .search
                .as_ref()
                .filter(|search| !search.query.is_empty())
                .map(|search| super::gitui::stage_search_matches(&state.doc, &search.query))
                .unwrap_or_default();
            let pane = match st.pane {
                crate::panel::gitui::StagePane::Unstaged => "UNSTAGED",
                crate::panel::gitui::StagePane::Staged => "STAGED",
            };
            let search_status = st.search.as_ref().map(|search| {
                let suffix = if search.editing {
                    "_".to_string()
                } else if search_hits.is_empty() {
                    " no match".to_string()
                } else {
                    let pos = search_hits
                        .iter()
                        .position(|&i| i >= st.cursor)
                        .unwrap_or(0);
                    format!(" {}/{}", pos + 1, search_hits.len())
                };
                let query_width = w.saturating_sub(suffix.chars().count() + 2);
                let query: String = search.query.chars().take(query_width).collect();
                let ellipsis = if search.query.chars().count() > query_width {
                    "…"
                } else {
                    ""
                };
                format!("/{query}{ellipsis}{suffix}")
            });
            let mut header = Vec::new();
            if let Some(status) = search_status {
                header.push(seg(ac(), status).bold());
                header.push(seg(g2(), " · "));
            }
            header.extend([
                seg(ac(), st.path.clone()).bold(),
                seg(g2(), format!(" — {pane}")),
                seg(g3(), " · tab to switch pane"),
            ]);
            let mut out = vec![PanelRow::plain(Line::segs(header))];
            let hit_marks: std::collections::BTreeSet<usize> =
                search_hits.iter().copied().collect();
            let opts = staging::RenderOpts {
                cursor: st.cursor,
                sel: st.anchor.map(|_| st.selection()),
                marks: None,
                search_hits: (!search_hits.is_empty()).then_some(&hit_marks),
                focused,
                cols: w,
            };
            let (mut rows, cur) = staging::rows(&state.doc, &opts);
            if let Some(search) = st.search.as_ref().filter(|search| !search.query.is_empty()) {
                let win = window(rows.len(), avail.saturating_sub(out.len()), cur);
                for (offset, row) in rows[win.clone()].iter_mut().enumerate() {
                    if hit_marks.contains(&(win.start + offset)) {
                        row.line =
                            crate::diff_view::emphasise_line(row.line.clone(), &search.query);
                    }
                }
            }
            let win = window(rows.len(), avail.saturating_sub(out.len()), cur);
            out.extend(
                rows[win.clone()]
                    .iter()
                    .cloned()
                    .enumerate()
                    .map(|(i, row)| row.with_hit(PanelHit::GitDrill(win.start + i))),
            );
            out
        }
        (Some(st), _) => vec![
            PanelRow::plain(Line::segs(vec![seg(ac(), st.path.clone()).bold()])),
            spinner(ui.docs.tick, "diff"),
        ],
        (None, _) => {
            let ix = list_indices(ui, data, GitView::Files);
            let cur = ui
                .git
                .cur
                .get(GitView::Files)
                .min(ix.len().saturating_sub(1));
            match ix.get(cur).map(|&s| &data.changes[s]) {
                Some(c) => {
                    let mut file_line = vec![
                        seg(d(), c.status.clone()),
                        sp(1),
                        seg(t(), c.path.clone()).bold(),
                        sp(2),
                    ];
                    if let Some(label) = diff_count_label(c.count) {
                        file_line.push(seg(hue(Hue::Amber), label));
                    } else {
                        file_line.push(seg(hue(Hue::Green), format!("+{}", c.added)));
                        file_line.push(sp(1));
                        file_line.push(seg(hue(Hue::Red), format!("−{}", c.deleted)));
                    }
                    let mut rows = vec![
                        PanelRow::plain(Line::segs(file_line)),
                        PanelRow::blank(),
                        PanelRow::plain(Line::segs(vec![seg(g2(), "selected file diff")])),
                    ];
                    if ui.hunks_unavailable.contains(&c.path) {
                        rows.push(PanelRow::plain(Line::segs(vec![seg(
                            g2(),
                            "diff unavailable (git failed)",
                        )])));
                    } else if let Some(hunks) = ui.hunks.get(&c.path) {
                        for hunk in hunks {
                            rows.push(PanelRow::plain(Line::segs(vec![seg(
                                hue(Hue::Blue),
                                hunk.header.clone(),
                            )])));
                            for (origin, text) in &hunk.lines {
                                let token = match origin {
                                    '+' => hue(Hue::Green),
                                    '-' => hue(Hue::Red),
                                    _ => f(),
                                };
                                rows.push(PanelRow::plain(Line::segs(vec![seg(
                                    token,
                                    format!("{origin}{text}"),
                                )])));
                            }
                        }
                    } else {
                        rows.push(spinner(ui.docs.tick, "file diff"));
                    }
                    let hint = PanelRow::plain(Line::segs(vec![seg(
                        g2(),
                        "enter to stage lines",
                    )]));
                    // The Files summary is a region in both the fused Full
                    // frame and the stacked Half frame. Reserve its final
                    // row for the staging hint so a tall diff cannot push it
                    // beyond the region's allocation.
                    if avail == 0 {
                        return Vec::new();
                    }
                    rows.truncate(avail.saturating_sub(1));
                    rows.push(hint);
                    rows
                }
                // A clean tree has no Files detail; the commit selection stays
                // available in the side list.
                None => {
                    vec![
                        PanelRow::plain(Line::segs(vec![seg(
                            g2(),
                            "working tree clean · select a commit for its diff",
                        )])),
                        PanelRow::blank(),
                    ]
                }
            }
        }
    }
}

/// The selected commit's read-only metadata and patch; the graph lives in the side list.
fn commits_region(data: &PanelData, ui: &PanelUi, _w: usize, avail: usize) -> Vec<PanelRow> {
    let mut out: Vec<PanelRow> = Vec::new();
    let base = match &ui.git.flow {
        GitFlow::Diffing(r) => Some(r.as_str()),
        _ => None,
    };
    if let Some(r) = base {
        out.push(PanelRow::plain(Line::segs(vec![Seg::chip(
            hue(Hue::Blue),
            format!(" DIFF vs {r} "),
        )])));
    }
    let selected = list_indices(ui, data, GitView::Commits)
        .get(ui.git.cur.commits)
        .and_then(|&index| data.commits.get(index));
    if let Some(commit) = selected {
        let key = ui.git.selected_commit_detail_key(&commit.sha);
        match ui.git.commit_show.as_ref().filter(|entry| entry.0.eq(&key)) {
            Some((_, Ok(text))) => out.extend(diff_text_rows(
                text,
                ui.scroll,
                avail.saturating_sub(out.len()),
            )),
            Some((_, Err(error))) => out.push(PanelRow::plain(Line::segs(vec![seg(
                hue(Hue::Red),
                format!("commit detail unavailable: {error}"),
            )]))),
            None => out.push(spinner(ui.docs.tick, "commit detail")),
        }
    } else {
        out.push(PanelRow::plain(Line::segs(vec![seg(g2(), "no commits")])));
    }
    if let Some(status) = crate::panel::sections::commits::page_status(ui, data) {
        out.push(status);
    }
    out
}

/// Tracks whether a patch line sits inside a hunk body. `---`/`+++` are file
/// headers only between a `diff ` line and the first `@@`; inside a hunk a
/// deleted `-- comment` or added `++x` line starts with the same three bytes
/// and is content.
#[derive(Default)]
struct HunkState {
    in_hunk: bool,
}

impl HunkState {
    /// Feed one line; true when it is a `---`/`+++` file header.
    fn is_file_header(&mut self, line: &str) -> bool {
        if line.starts_with("diff ") {
            self.in_hunk = false;
        } else if line.starts_with("@@") {
            self.in_hunk = true;
        }
        !self.in_hunk && (line.starts_with("+++") || line.starts_with("---"))
    }
}

fn diff_text_rows(text: &str, scroll: usize, body: usize) -> Vec<PanelRow> {
    let lines: Vec<&str> = text.lines().collect();
    let start = scroll.min(lines.len().saturating_sub(1));
    if body == 0 {
        return Vec::new();
    }
    // A scrolled window needs the hunk state of preceding lines, but only
    // lines in the visible window need classification and rendering.
    let mut state = HunkState::default();
    for line in lines.iter().take(start) {
        state.is_file_header(line);
    }
    lines
        .iter()
        .skip(start)
        .take(body)
        .map(|line| {
            let header = state.is_file_header(line);
            let tok = if header {
                d()
            } else if line.starts_with('+') {
                hue(Hue::Green)
            } else if line.starts_with('-') {
                hue(Hue::Red)
            } else if line.starts_with("@@") {
                hue(Hue::Blue)
            } else if line.starts_with("diff ") || line.starts_with("index ") {
                g2()
            } else {
                f()
            };
            PanelRow::plain(Line::segs(vec![seg(tok, line.to_string())]))
        })
        .collect()
}

/// Decode the bytes inside a Git C-quoted path. Git uses octal escapes for
/// bytes outside its printable path range when `core.quotePath` is enabled.
fn unquote_git_path(path: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(path.len());
    let mut chars = path.bytes();
    while let Some(byte) = chars.next() {
        if byte != b'\\' {
            bytes.push(byte);
            continue;
        }
        let escaped = chars.next()?;
        match escaped {
            b'a' => bytes.push(0x07),
            b'b' => bytes.push(0x08),
            b't' => bytes.push(b'\t'),
            b'n' => bytes.push(b'\n'),
            b'v' => bytes.push(0x0b),
            b'f' => bytes.push(0x0c),
            b'r' => bytes.push(b'\r'),
            b'\\' => bytes.push(b'\\'),
            b'"' => bytes.push(b'"'),
            b'0'..=b'7' => {
                let mut value = u32::from(escaped - b'0');
                for _ in 0..2 {
                    match chars.clone().next() {
                        Some(next @ b'0'..=b'7') => {
                            chars.next();
                            value = value * 8 + u32::from(next - b'0');
                        }
                        _ => break,
                    }
                }
                bytes.push(u8::try_from(value).ok()?);
            }
            _ => return None,
        }
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Parse one path field from a `---`/`+++` patch header.
fn git_path_field(path: &str) -> Option<String> {
    let path = if path.starts_with('"') {
        unquote_git_path(path.strip_prefix('"')?.strip_suffix('"')?)?
    } else {
        path.to_string()
    };
    Some(path)
}

fn patch_path(path: &str, prefix: &str) -> Option<String> {
    git_path_field(path)?
        .strip_prefix(prefix)
        .map(|path| path.to_string())
}

/// The `diff --git` header is a fallback for binary and header-only patches.
/// Prefer a boundary that yields the same old and new path, which handles
/// unquoted spaces without splitting inside either path.
fn diff_header_path(rest: &str) -> String {
    if let Some((_, path)) = rest.rsplit_once(" \"b/")
        && let Some(path) = path.strip_suffix('"')
        && let Some(path) = unquote_git_path(path)
    {
        return path;
    }

    let mut candidates = rest.match_indices(" b/").filter_map(|(index, _)| {
        let (source, destination) = rest.split_at(index);
        let source = source.strip_prefix("a/")?;
        let destination = destination.strip_prefix(" b/")?;
        (source == destination).then(|| destination.to_string())
    });
    candidates.next().unwrap_or_else(|| rest.to_string())
}

/// Compact the selected commit's patch into one file/stat row per changed path.
fn commit_stat_rows(text: &str, avail: usize) -> Vec<PanelRow> {
    let mut files: Vec<(String, u32, u32)> = Vec::new();
    let mut current: Option<(String, u32, u32)> = None;
    let mut state = HunkState::default();
    for line in text.lines() {
        let header = state.is_file_header(line);
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some(file) = current.take() {
                files.push(file);
            }
            let path = diff_header_path(rest);
            current = Some((path, 0, 0));
        } else if let Some(destination) = line.strip_prefix("rename to ") {
            if let Some(destination) = git_path_field(destination)
                && let Some((path, _, _)) = current.as_mut()
            {
                *path = destination;
            }
        } else if header {
            if let Some((path, _, _)) = current.as_mut() {
                if let Some(destination) = line.strip_prefix("+++ ") {
                    if destination != "/dev/null"
                        && let Some(destination) = patch_path(destination, "b/")
                    {
                        *path = destination;
                    }
                } else if let Some(source) = line.strip_prefix("--- ")
                    && source != "/dev/null"
                    && let Some(source) = patch_path(source, "a/")
                {
                    *path = source;
                }
            }
        } else if let Some((_, added, deleted)) = current.as_mut() {
            if line.starts_with('+') {
                *added = added.saturating_add(1);
            } else if line.starts_with('-') {
                *deleted = deleted.saturating_add(1);
            }
        }
    }
    if let Some(file) = current {
        files.push(file);
    }
    let mut rows = vec![PanelRow::plain(Line::segs(vec![seg(
        g2(),
        format!("FILES · {}", files.len()),
    )]))];
    for (path, added, deleted) in files.into_iter().take(avail.saturating_sub(1)) {
        rows.push(PanelRow::plain(Line::split(
            vec![seg(d(), path)],
            vec![
                seg(hue(Hue::Green), format!("+{added}")),
                sp(1),
                seg(hue(Hue::Red), format!("−{deleted}")),
            ],
        )));
    }
    rows.truncate(avail);
    rows
}

/// Half-width commit view: full-width single-line history followed by the
/// selected commit's compact file statistics. Each row is `hash subject
/// (refs)` on the left and `author age` on the right; draw-time `Line::Split`
/// fitting trims the subject with an ellipsis instead of wrapping it.
fn half_commits_rows(data: &PanelData, ui: &PanelUi, focused: bool, body: usize) -> Vec<PanelRow> {
    let indices = list_indices(ui, data, GitView::Commits);
    let selected_display = ui.git.cur.commits.min(indices.len().saturating_sub(1));
    let selected = indices
        .get(selected_display)
        .and_then(|&i| data.commits.get(i));
    let mut rows = Vec::with_capacity(body);
    if let Some(fr) = filter_row(ui, GitView::Commits, indices.len()) {
        rows.push(fr);
    }
    let body_left = body.saturating_sub(rows.len());
    if indices.is_empty() {
        rows.push(PanelRow::plain(Line::segs(vec![seg(g2(), "no commits")])));
        rows.truncate(body);
        return rows;
    }
    // The detail block takes at most a third of the body (and never more than
    // a header plus seven files), so the history stays the primary content.
    let detail_cap = (body_left / 3).clamp(2, 8);
    let mut detail = Vec::new();
    if let Some(commit) = selected {
        let key = ui.git.selected_commit_detail_key(&commit.sha);
        match ui.git.commit_show.as_ref().filter(|entry| entry.0 == key) {
            Some((_, Ok(text))) => detail = commit_stat_rows(text, detail_cap),
            Some((_, Err(error))) => detail.push(PanelRow::plain(Line::segs(vec![seg(
                hue(Hue::Red),
                format!("commit detail unavailable: {error}"),
            )]))),
            None => detail.push(spinner(ui.docs.tick, "commit detail")),
        }
    }
    let detail_rows = detail.len().min(body_left.saturating_sub(2));
    let separator = usize::from(detail_rows > 0);
    let list_budget = body_left.saturating_sub(detail_rows + separator);
    let selection = ui.git.selection();
    for display in window(indices.len(), list_budget, selected_display) {
        let Some(commit) = indices.get(display).and_then(|&i| data.commits.get(i)) else {
            continue;
        };
        let mut left = vec![
            seg(ac(), commit.short.clone()),
            sp(1),
            seg(d(), commit.subject.clone()),
        ];
        if !commit.refs.is_empty() {
            left.push(sp(1));
            left.push(seg(
                hue(Hue::Amber),
                format!("({})", graph::compact_refs(&commit.refs)),
            ));
        }
        let right = vec![
            seg(
                hue(crate::panel::sections::commits::author_hue(&commit.author)),
                seg::clip_end(&commit.author, 14),
            ),
            sp(1),
            seg(g2(), age(commit.date)),
        ];
        let mut row = PanelRow::plain(Line::split(left, right))
            .with_hit(PanelHit::Row(Section::Commits, display));
        if display == selected_display {
            row = row.with_bg(if focused {
                Tok::SelAccent
            } else {
                range_tint()
            });
        } else if ui.git.sel_anchor.is_some() && selection.contains(&display) {
            row = row.with_bg(range_tint());
        }
        rows.push(row);
    }
    if let Some(status) = crate::panel::sections::commits::page_status(ui, data)
        && rows.len() < body
    {
        rows.push(status);
    }
    if detail_rows > 0 {
        rows.push(PanelRow::blank());
        rows.extend(detail.into_iter().take(detail_rows));
    }
    rows.truncate(body);
    rows
}

/// The selected stash's display index and stable SHA (filter-aware) — this
/// MUST mirror `stash_region`'s selection exactly.
pub(crate) fn selected_stash(ui: &PanelUi, data: &PanelData) -> Option<(usize, String)> {
    let ix = list_indices(ui, data, GitView::Stash);
    let cur = ui
        .git
        .cur
        .get(GitView::Stash)
        .min(ix.len().saturating_sub(1));
    ix.get(cur)
        .map(|&s| (data.stashes[s].index, data.stashes[s].sha.clone()))
}

/// The selected stash SHA when its patch is absent or belongs to another row.
pub(crate) fn stash_diff_wanted(ui: &PanelUi, data: &PanelData) -> Option<String> {
    let (_, sha) = selected_stash(ui, data)?;
    ui.git
        .stash_diff
        .as_ref()
        .is_none_or(|(key, _)| key != &sha)
        .then_some(sha)
}

/// The selected branch's full refname and observed tip (filter-aware); the
/// loop's demand-driven branch-log fetch keys on both.
pub(crate) fn selected_branch(ui: &PanelUi, data: &PanelData) -> Option<(String, String)> {
    let ix = list_indices(ui, data, GitView::Branches);
    let cur = ui
        .git
        .cur
        .get(GitView::Branches)
        .min(ix.len().saturating_sub(1));
    ix.get(cur).map(|&s| {
        (
            data.branches[s].full_ref.clone(),
            data.branches[s].sha.clone(),
        )
    })
}

/// The branches main region: a cheap linear commit list titled with the
/// selected branch.
fn branches_region(data: &PanelData, ui: &PanelUi, avail: usize) -> Vec<PanelRow> {
    let ix = list_indices(ui, data, GitView::Branches);
    let cur = ui
        .git
        .cur
        .get(GitView::Branches)
        .min(ix.len().saturating_sub(1));
    let selected = ix.get(cur).map(|&s| {
        (
            data.branches[s].full_ref.clone(),
            data.branches[s].name.clone(),
            data.branches[s].sha.clone(),
        )
    });
    let head = data.branch.clone();
    let (refname, name, tip) =
        selected.unwrap_or_else(|| (head.clone(), head.clone(), String::new()));
    // The selected branch's own log when the demand-driven fetch has landed;
    // HEAD's list (titled honestly) while it's still out or absent —
    // captioning main's commits as "feature-x — recent commits" was a lie.
    let fetched = ui
        .git
        .branch_log
        .as_ref()
        .filter(|(n, t, _)| *n == refname && *t == tip);
    let mut title_segs = vec![seg(ac(), name.clone()).bold()];
    match fetched.map(|(_, _, result)| result) {
        Some(Ok(_)) => title_segs.push(seg(g2(), " — recent commits".to_string())),
        Some(Err(_)) => title_segs.push(seg(g2(), " — log unavailable".to_string())),
        None => title_segs.push(seg(g2(), format!(" — recent commits on {head} (HEAD)…"))),
    }
    let mut out = vec![PanelRow::plain(Line::segs(title_segs))];
    if let Some((_, _, Err(error))) = fetched {
        let error =
            thegn_core::pipeline_report::display_cell(error.lines().next().unwrap_or(error));
        out.push(PanelRow::plain(Line::segs(vec![seg(g2(), error)])));
        return out;
    }
    let list = fetched
        .and_then(|(_, _, result)| result.as_ref().ok())
        .unwrap_or(&data.commits);
    for c in list.iter().take(avail.saturating_sub(1)) {
        out.push(PanelRow::plain(Line::split(
            vec![
                seg(ac(), c.short.clone()),
                sp(1),
                seg(d(), c.subject.clone()),
            ],
            vec![seg(g2(), age(c.date))],
        )));
    }
    out
}

/// The stash main region: the selected stash's header + its real patch
/// (`stash show -p -u`, fetched off-loop by the demand check; a spinner
/// while the read is out).
fn stash_region(data: &PanelData, ui: &PanelUi, avail: usize) -> Vec<PanelRow> {
    let ix = list_indices(ui, data, GitView::Stash);
    let cur = ui
        .git
        .cur
        .get(GitView::Stash)
        .min(ix.len().saturating_sub(1));
    let Some(s) = ix.get(cur).map(|&s| &data.stashes[s]) else {
        if data.stash_count == 0 && !data.stash_unknown {
            return vec![PanelRow::plain(Line::segs(vec![seg(g2(), "no stashes")]))];
        }
        let message = match &data.stashes_load {
            crate::panel::gitui::DocLoad::Pending => "loading stashes…".to_string(),
            crate::panel::gitui::DocLoad::Ready => "no stashes".to_string(),
            crate::panel::gitui::DocLoad::Failed(error) => {
                format!("stashes unavailable: {error}")
            }
        };
        return vec![PanelRow::plain(Line::segs(vec![seg(g2(), message)]))];
    };
    let mut out = vec![
        PanelRow::plain(Line::segs(vec![
            seg(ac(), format!("stash@{{{}}}", s.index)).bold(),
            sp(2),
            seg(g2(), age(s.date)),
            sp(2),
            seg(g2(), "space apply · p pop · d drop"),
        ])),
        PanelRow::plain(Line::segs(vec![seg(d(), s.message.clone())])),
        PanelRow::blank(),
    ];
    out.truncate(avail);
    if out.len() < avail {
        match ui.git.stash_diff.as_ref().filter(|(sha, _)| *sha == s.sha) {
            Some((_, text)) => {
                let body = avail.saturating_sub(out.len());
                out.extend(diff_text_rows(text, ui.scroll, body));
            }
            None => out.push(spinner(ui.docs.tick, "stash diff")),
        }
    }
    out
}

/// The drilled commit's FILE LIST (`enter` on a commit): one row per changed
/// path with its diffstat, the cursor row tinted.
fn commit_files_region(ui: &PanelUi, focused: bool, avail: usize) -> Vec<PanelRow> {
    let mut out: Vec<PanelRow> = Vec::new();
    if let Some(sha) = &ui.git.drilled_commit {
        out.push(PanelRow::plain(Line::segs(vec![
            seg(ac(), short7(sha)).bold(),
            seg(g2(), format!(" — {} file(s)", ui.git.commit_files.len())),
            seg(g3(), " · enter view diff"),
        ])));
    }
    if ui.git.commit_files.is_empty() {
        match &ui.git.commit_files_load {
            crate::panel::gitui::DocLoad::Pending => {
                out.push(spinner(ui.docs.tick, "commit files"))
            }
            crate::panel::gitui::DocLoad::Ready => {
                out.push(PanelRow::plain(Line::segs(vec![seg(
                    g2(),
                    "no files changed",
                )])))
            }
            crate::panel::gitui::DocLoad::Failed(error) => {
                out.push(PanelRow::plain(Line::segs(vec![seg(
                    hue(Hue::Red),
                    format!("commit files unavailable: {error}"),
                )])))
            }
        }
        return out;
    }
    let cursor = ui
        .git
        .cur
        .get(GitView::CommitFiles)
        .min(ui.git.commit_files.len().saturating_sub(1));
    let list_rows = (avail / 3).max(3).min(avail.saturating_sub(out.len()));
    let win = window(ui.git.commit_files.len(), list_rows, cursor);
    for i in win {
        let (path, added, deleted) = &ui.git.commit_files[i];
        let mut row = PanelRow::plain(Line::split(
            vec![sp(1), seg(d(), path.clone())],
            vec![
                seg(hue(Hue::Green), format!("+{added}")),
                sp(1),
                seg(hue(Hue::Red), format!("−{deleted}")),
                sp(1),
            ],
        ));
        if i == cursor {
            row = row.with_bg(if focused {
                Tok::SelAccent
            } else {
                range_tint()
            });
        }
        row = row.with_hit(PanelHit::GitDrill(i));
        out.push(row);
    }
    if let Some((path, _, _)) = ui.git.commit_files.get(cursor) {
        match ui.git.patch_docs.get(path) {
            Some(state) => out.extend(diff_text_rows(
                &state.diff,
                ui.scroll,
                avail.saturating_sub(out.len()),
            )),
            None => match ui
                .git
                .drilled_commit
                .as_ref()
                .and_then(|sha| ui.git.patch_failed.get(&(sha.clone(), path.clone())))
            {
                Some(error) => out.push(PanelRow::plain(Line::segs(vec![seg(
                    hue(Hue::Red),
                    format!("commit diff unavailable: {error}"),
                )]))),
                None => out.push(spinner(ui.docs.tick, "commit diff")),
            },
        }
    }
    out
}

/// The patch-building region: one file of the drilled commit's diff with the
/// custom-patch marks (`◆`) and the line cursor.
fn patch_region(ui: &PanelUi, focused: bool, w: usize, avail: usize) -> Vec<PanelRow> {
    let mut out: Vec<PanelRow> = Vec::new();
    if let Some(sha) = &ui.git.drilled_commit {
        let marked = match &ui.git.flow {
            GitFlow::Patch(p) => p.marked(),
            _ => 0,
        };
        out.push(PanelRow::plain(Line::segs(vec![
            seg(ac(), short7(sha)).bold(),
            seg(
                g2(),
                if matches!(&ui.git.flow, GitFlow::Patch(_)) {
                    " — mark lines for the patch"
                } else {
                    " — read-only diff"
                },
            ),
            if matches!(&ui.git.flow, GitFlow::Patch(_)) {
                seg(hue(Hue::Purple), format!(" ◆{marked}"))
            } else {
                seg(g3(), " · space add to patch")
            },
            if matches!(&ui.git.flow, GitFlow::Patch(_)) {
                seg(g3(), " · C-p patch menu")
            } else {
                seg(g3(), "")
            },
        ])));
    }
    match stage_doc(ui) {
        Some(state) => {
            let st = ui.git.staging.as_ref();
            let marks = match &ui.git.flow {
                GitFlow::Patch(p) => p.marks.get(&p.path),
                _ => None,
            };
            let opts = staging::RenderOpts {
                cursor: st.map(|s| s.cursor).unwrap_or(0),
                sel: st.and_then(|s| s.anchor.map(|_| s.selection())),
                marks,
                search_hits: None,
                focused,
                cols: w,
            };
            let (rows, cur) = staging::rows(&state.doc, &opts);
            let win = window(rows.len(), avail.saturating_sub(out.len()), cur);
            out.extend(
                rows[win.clone()]
                    .iter()
                    .cloned()
                    .enumerate()
                    .map(|(i, row)| row.with_hit(PanelHit::GitDrill(win.start + i))),
            );
        }
        None => match ui
            .git
            .drilled_commit
            .as_ref()
            .zip(ui.git.staging.as_ref().map(|st| &st.path))
            .and_then(|(sha, path)| ui.git.patch_failed.get(&(sha.clone(), path.clone())))
        {
            Some(error) => out.push(PanelRow::plain(Line::segs(vec![seg(
                hue(Hue::Red),
                format!("commit diff unavailable: {error}"),
            )]))),
            None => out.push(spinner(ui.docs.tick, "patch")),
        },
    }
    out
}

/// The action chip of a rebase-todo entry: text + color.
fn todo_chip(a: &TodoAction) -> (&'static str, Tok) {
    match a {
        TodoAction::Pick => ("pick", g()),
        TodoAction::Squash => ("squash", hue(Hue::Amber)),
        TodoAction::Fixup | TodoAction::FixupC => ("fixup", hue(Hue::Amber)),
        TodoAction::Drop => ("drop", hue(Hue::Red)),
        TodoAction::Edit => ("edit", hue(Hue::Blue)),
        TodoAction::Reword => ("reword", hue(Hue::Blue)),
        TodoAction::Break => ("break", g2()),
        TodoAction::Exec(_) => ("exec", g2()),
        TodoAction::Label(_) => ("label", g2()),
        TodoAction::Reset(_) => ("reset", g2()),
        TodoAction::Merge(_) => ("merge", g2()),
        TodoAction::UpdateRef(_) => ("update-ref", g2()),
        TodoAction::Noop => ("noop", g2()),
        TodoAction::Unknown(_) => ("?", g2()),
    }
}

/// The interactive-rebase TODO editor rows: action chip + short sha +
/// subject (struck for drops), the cursor row tinted, and an amber conflict
/// banner while the running rebase is stopped.
fn rebase_rows(r: &RebaseUi, focused: bool, avail: usize) -> Vec<PanelRow> {
    let mut out: Vec<PanelRow> = Vec::new();
    if r.conflict {
        out.push(PanelRow::plain(Line::segs(vec![
            seg(hue(Hue::Amber), "resolve conflicts, then m → continue").bold(),
        ])));
    }
    if r.running {
        // The live-progress line: what already ran, where git stopped, and
        // whether the editor below reflects the on-disk todo yet (edits are
        // locked until the live read lands).
        let mut segs = vec![seg(
            g2(),
            format!("{} done · {} pending", r.done, r.todos.len()),
        )];
        if let Some(sha) = &r.stopped_sha {
            segs.push(seg(g2(), " · stopped at "));
            segs.push(seg(ac(), short7(sha)));
        }
        if !r.todos_synced {
            segs.push(seg(hue(Hue::Amber), " · syncing live todo…"));
        }
        out.push(PanelRow::plain(Line::segs(segs)));
    }
    let win = window(r.todos.len(), avail.saturating_sub(out.len()), r.cursor);
    for i in win {
        let e = &r.todos[i];
        let (name, tok) = todo_chip(&e.action);
        let dropped = matches!(e.action, TodoAction::Drop);
        let mut subject = seg(d(), e.subject.clone());
        if dropped {
            subject = subject.strike();
        }
        let mut row = PanelRow::plain(Line::segs(vec![
            seg(tok, format!("{name:<7}")).bold(),
            seg(ac(), short7(&e.sha)),
            sp(1),
            subject,
        ]));
        if i == r.cursor {
            row = row.with_bg(if focused {
                Tok::SelAccent
            } else {
                range_tint()
            });
        }
        out.push(row);
    }
    out
}

/// Dispatch the main region off the git focus (a running rebase, or the TODO
/// editor itself, owns it regardless of which list anchors the focus).
fn main_rows(
    model: &FrameModel,
    ui: &PanelUi,
    focused: bool,
    w: usize,
    avail: usize,
) -> Vec<PanelRow> {
    let data = &model.panel;
    if let GitFlow::Rebase(r) = &ui.git.flow
        && (ui.git.focus == GitView::RebaseTodo || r.running)
    {
        return rebase_rows(r, focused, avail);
    }
    match ui.git.focus {
        GitView::Files | GitView::Staging => staging_region(data, ui, focused, w, avail),
        GitView::Commits => commits_region(data, ui, w, avail),
        GitView::CommitFiles => commit_files_region(ui, focused, avail),
        GitView::PatchBuilding => patch_region(ui, focused, w, avail),
        GitView::Branches => branches_region(data, ui, avail),
        GitView::Stash => stash_region(data, ui, avail),
        GitView::RebaseTodo => vec![PanelRow::plain(Line::segs(vec![seg(
            g2(),
            "no rebase in progress",
        )]))],
        GitView::Blame => blame_region(ui, focused, avail),
    }
}

/// Annotated blame: one row per source line, coloured by author, with age and
/// SHA prefix on the left. The cursor row gets the accent tint.
fn blame_region(ui: &PanelUi, focused: bool, avail: usize) -> Vec<PanelRow> {
    if ui.git.blame_rows.is_empty() {
        return match &ui.git.blame_load {
            crate::panel::gitui::DocLoad::Failed(error) => {
                vec![PanelRow::plain(Line::segs(vec![seg(
                    hue(Hue::Red),
                    format!("blame unavailable: {error}"),
                )]))]
            }
            crate::panel::gitui::DocLoad::Pending if ui.git.blame_path.is_some() => {
                vec![spinner(ui.docs.tick, "blame")]
            }
            _ => vec![PanelRow::plain(Line::segs(vec![seg(
                g2(),
                "no file selected",
            )]))],
        };
    }
    let rows = &ui.git.blame_rows;
    let cur = ui.git.blame_cursor.min(rows.len().saturating_sub(1));
    let win = window(rows.len(), avail, cur);
    let win_start = win.start;
    rows[win.clone()]
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let src_i = win_start + i;
            let is_cur = src_i == cur;
            // FNV1a hash of the author name → deterministic colour per author.
            let author_hue = {
                let mut h: u32 = 0x811c9dc5;
                for b in r.author.bytes() {
                    h ^= u32::from(b);
                    h = h.wrapping_mul(0x01000193);
                }
                BLAME_HUES[(h as usize) % BLAME_HUES.len()]
            };
            let short_sha = if r.sha.len() >= 7 {
                &r.sha[..7]
            } else {
                &r.sha
            };
            let lineno_s = format!("{:>5}", r.lineno);
            let age_s = age(r.date);
            let segs = vec![
                seg(
                    if is_cur { ac() } else { hue(author_hue) },
                    short_sha.to_string(),
                ),
                sp(1),
                seg(g2(), age_s),
                sp(1),
                seg(d(), lineno_s),
                sp(1),
                seg(if is_cur { t() } else { d() }, r.content.clone()),
            ];
            let mut row = PanelRow::plain(Line::segs(segs));
            if is_cur {
                row = row.with_bg(if focused {
                    Tok::SelAccent
                } else {
                    range_tint()
                });
            }
            row.with_hit(PanelHit::GitDrill(src_i))
        })
        .collect()
}

/// Hue palette for blame author colouring. Cycles across authors by name hash.
const BLAME_HUES: [Hue; 8] = Hue::ALL;

// ---- composition ------------------------------------------------------------

/// Flatten a line spec into segs fitted (cut, not padded) to `w` cells.
fn flatten(line: &Line, w: usize) -> Vec<Seg> {
    match line {
        Line::Blank => Vec::new(),
        Line::Fill { ch, fg } => vec![seg(*fg, ch.to_string().repeat(w))],
        Line::Segs(v) => seg::cut(v, w),
        Line::Split { l, r } => {
            let r2 = seg::cut(r, w);
            let rw = seg::seg_width(&r2);
            let avail = w.saturating_sub(rw + usize::from(rw > 0));
            let mut out = seg::cut(l, avail);
            let lw = seg::seg_width(&out);
            out.push(sp(w.saturating_sub(lw + rw)));
            out.extend(r2);
            out
        }
        // Sidebar-only variant; treat like `Split` if it ever shows here.
        Line::SplitMinLeft { l, r, .. } => {
            let r2 = seg::cut(r, w);
            let rw = seg::seg_width(&r2);
            let avail = w.saturating_sub(rw + usize::from(rw > 0));
            let mut out = seg::cut(l, avail);
            let lw = seg::seg_width(&out);
            out.push(sp(w.saturating_sub(lw + rw)));
            out.extend(r2);
            out
        }
    }
}

/// Apply a row background per-seg (padding to `w` first) so a side tint never
/// bleeds across the divider into the main region (and vice versa).
fn tint_segs(mut segs: Vec<Seg>, w: usize, bg: Option<Tok>) -> Vec<Seg> {
    if let Some(b) = bg {
        let used = seg::seg_width(&segs);
        if w > used {
            segs.push(sp(w - used));
        }
        for s in &mut segs {
            if s.bg.is_none() {
                s.bg = Some(b);
            }
        }
    }
    segs
}

/// Zip the side and main columns into single rows across a `│` seam. The
/// fused row keeps the side hit for row-based consumers and returns x spans
/// for click resolution in either column.
fn fuse(
    side: &[PanelRow],
    main: &[PanelRow],
    body: usize,
    side_w: usize,
    main_w: usize,
    base: usize,
) -> (Vec<PanelRow>, Vec<super::frame::ColHit>) {
    let blank = PanelRow::blank();
    let mut col_hits = Vec::new();
    let rows = (0..body)
        .map(|i| {
            let s = side.get(i).unwrap_or(&blank);
            let m = main.get(i).unwrap_or(&blank);
            let mut segs = tint_segs(flatten(&s.line, side_w), side_w, s.bg);
            let used = seg::seg_width(&segs);
            segs.push(sp(side_w.saturating_sub(used)));
            segs.push(seg(g3(), "│"));
            segs.extend(tint_segs(flatten(&m.line, main_w), main_w, m.bg));
            let mut row = PanelRow::plain(Line::Segs(segs));
            if let Some(hit) = s.hit {
                row = row.with_hit(hit);
                col_hits.push(super::frame::ColHit {
                    row: base + i,
                    cols: 0..side_w,
                    hit,
                });
            }
            if let Some(hit) = m.hit {
                col_hits.push(super::frame::ColHit {
                    row: base + i,
                    cols: side_w + 1..side_w + 1 + main_w,
                    hit,
                });
            }
            row
        })
        .collect();
    (rows, col_hits)
}

/// One dim help row from the focused context's key table (the same data that
/// drives dispatch): `chord label · chord label …`.
fn help_row(view: GitView) -> PanelRow {
    let mut segs: Vec<Seg> = vec![sp(1)];
    for (i, ck) in context_keys(view).iter().take(8).enumerate() {
        if i > 0 {
            segs.push(seg(g3(), " · "));
        }
        segs.push(seg(d(), ck.chord));
        segs.push(seg(g2(), format!(" {}", ck.label)));
    }
    PanelRow::plain(Line::Segs(segs))
}

/// `help_row` with the panel-width word right-aligned when it fits (these
/// frames have no tab bar). The returned `ColHit` sits on `row` and resolves
/// to `Expand`, the same as the tab-row chip.
fn help_row_with_chip(
    ui: &PanelUi,
    cols: usize,
    row: usize,
) -> (PanelRow, Option<super::frame::ColHit>) {
    let base = help_row(ui.git.focus);
    let Line::Segs(mut segs) = base.line else {
        return (base, None);
    };
    let used = seg::seg_width(&segs);
    let Some((chip, w)) = super::frame::width_chip(ui, cols.saturating_sub(used)) else {
        return (PanelRow::plain(Line::Segs(segs)), None);
    };
    let x = cols.saturating_sub(1 + w);
    segs.push(sp(x.saturating_sub(used)));
    segs.extend(chip);
    segs.push(sp(1));
    let hit = super::frame::ColHit {
        row,
        cols: x..x + w,
        hit: PanelHit::Expand,
    };
    (PanelRow::plain(Line::Segs(segs)), Some(hit))
}

/// Assemble the Full git frame for a `cols` × `rows` rect: frame header,
/// STATUS strip, the side│main column zone, and the context help bar.
pub(super) fn build_git_full(
    model: &FrameModel,
    ui: &PanelUi,
    cols: usize,
    rows: usize,
    focused: bool,
) -> PanelFrame {
    let header = super::frame::header_rows(model, focused, cols);
    let mut out: Vec<PanelRow> = Vec::new();
    let keep = if rows >= 16 {
        header.len()
    } else {
        header.len().min(1)
    };
    out.extend(header.into_iter().take(keep));
    // At Half width this frame renders a DRILL detail view into the panel
    // band (the accordion is gone but the center pane is still visible) —
    // say where the user is and how to get back, or the view reads as a trap.
    if ui.width == crate::layout::PanelWidth::Half {
        let view = match ui.git.focus {
            GitView::Staging => "staging",
            GitView::CommitFiles => "commit files",
            GitView::PatchBuilding => {
                if matches!(&ui.git.flow, GitFlow::Patch(_)) {
                    "patch building"
                } else {
                    "diff"
                }
            }
            GitView::Blame => "blame",
            GitView::RebaseTodo => "rebase todo",
            _ => "",
        };
        if !view.is_empty() {
            out.push(PanelRow::plain(Line::segs(vec![
                seg(g2(), format!("{} › ", ui.open.label().to_lowercase())),
                seg(d(), view.to_string()).bold(),
                seg(g2(), " · esc back".to_string()),
            ])));
        }
    }
    out.extend(status_rows(model, ui, focused));
    // The semantic-impact summary — normally the Changes accordion footer, which
    // the full-screen frame doesn't render — surfaced as a one-line strip under
    // STATUS so it stays visible whichever side-list is focused.
    if let Some(entities) = model.panel.entities.as_ref()
        && entities.impact.is_some()
    {
        let segs = super::sections::changes::impact_summary_segs(entities, cols.saturating_sub(2));
        out.push(PanelRow::plain(Line::segs(segs)));
    }
    let body = rows.saturating_sub(out.len() + 1);
    if body > 0 {
        if ui.width == crate::layout::PanelWidth::Half && ui.git.focus == GitView::Commits {
            out.extend(half_commits_rows(&model.panel, ui, focused, body));
            let (help, chip) = help_row_with_chip(ui, cols, out.len());
            out.push(help);
            out.truncate(rows);
            return PanelFrame {
                rows: out,
                rail: Vec::new(),
                col_hits: chip.into_iter().collect(),
                col_zone: None,
                tab_spans: Vec::new(),
            };
        }
        if ui.width == crate::layout::PanelWidth::Half && cols < SIDE_W + 40 {
            let side_rows_count = (body / 3).max(4).min(body.saturating_sub(1));
            let main_avail = body.saturating_sub(side_rows_count);
            // Clamp each stack to its share so an overflowing region cannot
            // push the help bar past the final `truncate`.
            let mut side = side_rows(model, ui, focused, side_rows_count, cols);
            side.truncate(side_rows_count);
            out.extend(side);
            let mut main = main_rows(model, ui, focused, cols, main_avail);
            main.truncate(main_avail);
            out.extend(main);
            let (help, chip) = help_row_with_chip(ui, cols, out.len());
            out.push(help);
            out.truncate(rows);
            return PanelFrame {
                rows: out,
                rail: Vec::new(),
                col_hits: chip.into_iter().collect(),
                col_zone: None,
                tab_spans: Vec::new(),
            };
        }
        let side_w = SIDE_W.saturating_sub(1).min(cols.saturating_sub(2));
        let main_w = cols.saturating_sub(side_w + 1);
        let side = side_rows(model, ui, focused, body, side_w);
        let main = main_rows(model, ui, focused, main_w, body);
        let base = out.len();
        let (fused, mut col_hits) = fuse(&side, &main, body, side_w, main_w, base);
        out.extend(fused);
        let (help, chip) = help_row_with_chip(ui, cols, out.len());
        out.push(help);
        col_hits.extend(chip);
        out.truncate(rows);
        let zone_rows = base..(base + body).min(out.len());
        return PanelFrame {
            rows: out,
            rail: Vec::new(),
            col_hits,
            col_zone: Some(crate::panel::frame::ColZone {
                rows: zone_rows,
                side: 0..side_w,
                main: side_w + 1..side_w + 1 + main_w,
            }),
            tab_spans: Vec::new(),
        };
    }
    out.truncate(rows);
    PanelFrame {
        rows: out,
        rail: Vec::new(),
        col_hits: Vec::new(),
        col_zone: None,
        tab_spans: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::PanelWidth;
    use crate::panel::gitui::{PendingOp, StagingUi};
    use crate::panel::{BranchRow, ChangeRow, CommitRow, StashRow};
    use thegn_core::rebase_todo::TodoEntry;

    fn change(path: &str) -> ChangeRow {
        let (dir, name) = match path.rsplit_once('/') {
            Some((d, n)) => (format!("{d}/"), n.to_string()),
            None => (String::new(), path.to_string()),
        };
        ChangeRow {
            status: "M".into(),
            stage: Stage::Unstaged,
            dir,
            name,
            path: path.into(),
            added: 5,
            deleted: 1,
            count: thegn_svc::git::DiffCount::Exact(6),
            submodule: None,
            added_in_index: false,
            incoming: false,
        }
    }

    fn commit(i: usize) -> CommitRow {
        CommitRow {
            sha: format!("sha{i:02}aaaaaaaaaa"),
            short: format!("sha{i:02}aa"),
            subject: format!("feat: change {i}"),
            author: "Blake Ashley".into(),
            date: 1_700_000_000,
            refs: String::new(),
            parents: vec![format!("sha{:02}aaaaaaaaaa", i + 1)],
        }
    }

    fn model() -> FrameModel {
        let mut m = FrameModel::default();
        m.panel.branch = "feat/full".into();
        m.panel.ahead_behind = Some((2, 1));
        m.panel.changes = vec![change("src/a.rs"), change("src/b.rs")];
        m.panel.branches = vec![
            BranchRow {
                kind: thegn_svc::git::BranchRefKind::Local,
                full_ref: "refs/heads/feat/full".into(),
                name: "feat/full".into(),
                is_head: true,
                held_by: vec![],
                upstream: Some("origin/feat/full".into()),
                ahead: 2,
                behind: 1,
                upstream_gone: false,
                sha: "sha00aaaaaaaaaa".into(),
                date: 1_700_000_000,
                subject: "feat: change 0".into(),
                pr: Some(crate::panel::PrBadge {
                    number: 7,
                    state: "OPEN".into(),
                    is_draft: false,
                    url: "https://github.com/o/r/pull/7".into(),
                }),
            },
            BranchRow {
                kind: thegn_svc::git::BranchRefKind::Local,
                full_ref: "refs/heads/main".into(),
                name: "main".into(),
                is_head: false,
                held_by: vec![],
                upstream: Some("origin/main".into()),
                ahead: 0,
                behind: 0,
                upstream_gone: false,
                sha: "sha07aaaaaaaaaa".into(),
                date: 1_700_000_000,
                subject: "feat: change 7".into(),
                pr: None,
            },
        ];
        m.panel.commits = (0..8).map(commit).collect();
        m.panel.stashes = vec![StashRow {
            index: 0,
            sha: "sha09aaaaaaaaaa".into(),
            date: 1_700_000_000,
            message: "WIP on main: tinkering".into(),
        }];
        m
    }

    fn ui(focus: GitView) -> PanelUi {
        let mut u = PanelUi {
            open: Section::Commits,
            width: PanelWidth::Full,
            row_mode: true,
            ..Default::default()
        };
        u.git.focus = focus;
        u
    }

    #[test]
    fn side_allocation_fills_the_column_and_slack_flows_to_commits() {
        // needs: files 3, branches 3, commits 9, stash 2 (header + items).
        let needs = [3usize, 3, 9, 2];
        // Focused FILES is short: its full need is honored and the slack
        // beyond every list's need would remain; commits absorbs the rest.
        let alloc = allocate_side(&needs, 0, 17);
        assert_eq!(alloc, [3, 3, 9, 2], "all needs fit exactly");
        // Tighter: floor everyone, satisfy focus (files), grow commits with
        // what remains.
        let alloc = allocate_side(&needs, 0, 12);
        assert_eq!(alloc[0], 3, "focused need met");
        assert_eq!(alloc[3], 2, "stash kept its floor");
        assert!(alloc[2] > 3, "commits absorbed the slack: {alloc:?}");
        assert_eq!(alloc.iter().sum::<usize>(), 12, "column filled");
        // Very tight: shed from the bottom of the stack toward bare headers.
        let alloc = allocate_side(&needs, 0, 6);
        assert_eq!(alloc.iter().sum::<usize>(), 6);
        assert!(alloc.iter().all(|&a| a >= 1), "headers survive: {alloc:?}");
        // A huge focused commits list eats everything beyond the floors.
        let alloc = allocate_side(&[3, 3, 60, 2], 2, 30);
        assert_eq!(alloc[2], 30 - 3 - 3 - 2, "{alloc:?}");
    }

    #[test]
    fn clean_tree_files_focus_shows_a_resolved_clean_state() {
        let mut m = model();
        m.panel.changes.clear();
        let u = ui(GitView::Files);
        let frame = build_git_full(&m, &u, 120, 40, true);
        let all = all_text(&frame);
        assert!(all.contains("working tree clean"), "{all}");
        assert!(all.contains("select a commit for its diff"), "{all}");
        assert!(!all.contains("loading commit detail"), "{all}");
        // The side column still shows every list with its count badge.
        assert!(all.contains("COMMITS 8"), "{all}");
        assert!(all.contains("BRANCHES 2"), "{all}");
        assert!(all.contains('●'), "commit lane graph missing: {all}");
    }

    #[test]
    fn commits_region_shows_the_selected_commit_detail_not_the_graph() {
        let m = model();
        let mut u = ui(GitView::Commits);
        let key = u.git.selected_commit_detail_key(&m.panel.commits[0].sha);
        u.git.commit_show_key = Some(key.clone());
        u.git.commit_show = Some((
            key,
            Ok("commit detail header\nAuthor: Blake\n+change".into()),
        ));
        let main = commits_region(&m.panel, &u, 120, 30);
        let main_text = main
            .iter()
            .filter_map(|row| match &row.line {
                Line::Segs(segments) => Some(
                    segments
                        .iter()
                        .map(|segment| segment.text.as_str())
                        .collect::<String>(),
                ),
                _ => None,
            })
            .collect::<String>();
        assert!(main_text.contains("commit detail header"), "{main_text}");
        assert!(
            !main_text.contains("feat: change 7"),
            "graph duplicated in main region: {main_text}"
        );
    }

    #[test]
    fn commit_detail_for_another_sha_renders_a_spinner() {
        let m = model();
        let mut u = ui(GitView::Commits);
        u.git.commit_show = Some((
            crate::panel::gitui::CommitDetailKey {
                base: None,
                sha: "another".into(),
            },
            Ok("wrong commit detail".into()),
        ));
        let all = all_text(&build_git_full(&m, &u, 120, 40, true));
        assert!(all.contains("loading commit detail"), "{all}");
        assert!(!all.contains("wrong commit detail"), "{all}");
    }

    #[test]
    fn empty_commit_renders_no_files_changed() {
        let m = model();
        let mut u = ui(GitView::CommitFiles);
        u.git.drilled_commit = Some(m.panel.commits[0].sha.clone());
        u.git.commit_files_load = crate::panel::gitui::DocLoad::Ready;
        let all = all_text(&build_git_full(&m, &u, 120, 40, true));
        assert!(all.contains("no files changed"), "{all}");
        assert!(!all.contains("loading commit files"), "{all}");
    }

    #[test]
    fn failed_commit_files_renders_the_error() {
        let m = model();
        let mut u = ui(GitView::CommitFiles);
        u.git.drilled_commit = Some(m.panel.commits[0].sha.clone());
        u.git.commit_files_load = crate::panel::gitui::DocLoad::Failed("git show failed".into());
        let all = all_text(&build_git_full(&m, &u, 120, 40, true));
        assert!(
            all.contains("commit files unavailable: git show failed"),
            "{all}"
        );
    }

    #[test]
    fn failed_commit_file_diff_renders_for_the_selected_path() {
        let m = model();
        let sha = m.panel.commits[0].sha.clone();
        let mut u = ui(GitView::CommitFiles);
        u.git.drilled_commit = Some(sha.clone());
        u.git.commit_files_load = crate::panel::gitui::DocLoad::Ready;
        u.git.commit_files = vec![("src/a.rs".into(), 2, 1)];
        u.git
            .patch_failed
            .insert((sha, "src/a.rs".into()), "git show failed".into());
        let all = all_text(&build_git_full(&m, &u, 120, 40, true));
        assert!(
            all.contains("commit diff unavailable: git show failed"),
            "{all}"
        );
        assert!(!all.contains("loading commit diff"), "{all}");
    }

    #[test]
    fn failed_blame_renders_unavailable() {
        let m = model();
        let mut u = ui(GitView::Blame);
        u.git.blame_path = Some("new.rs".into());
        u.git.blame_load = crate::panel::gitui::DocLoad::Failed("not tracked".into());
        let all = all_text(&build_git_full(&m, &u, 120, 40, true));
        assert!(all.contains("blame unavailable: not tracked"), "{all}");
        assert!(!all.contains("loading blame"), "{all}");
    }

    #[test]
    fn read_only_diff_has_no_patch_chip() {
        let m = model();
        let mut u = ui(GitView::PatchBuilding);
        u.git.drilled_commit = Some(m.panel.commits[0].sha.clone());
        let all = all_text(&build_git_full(&m, &u, 120, 40, true));
        assert!(!all.contains("PATCH"), "unexpected patch chip: {all}");
        assert!(
            !all.contains('◆'),
            "read-only diff showed patch marks: {all}"
        );
    }

    #[test]
    fn drill_rows_carry_gitdrill_hits() {
        let m = model();
        let mut u = ui(GitView::CommitFiles);
        u.width = PanelWidth::Half;
        u.git.drilled_commit = Some(m.panel.commits[0].sha.clone());
        u.git.commit_files_load = crate::panel::gitui::DocLoad::Ready;
        u.git.commit_files = vec![("src/a.rs".into(), 2, 1)];
        let frame = build_git_full(&m, &u, 60, 40, true);
        assert!(
            frame
                .rows
                .iter()
                .any(|row| row.hit == Some(PanelHit::GitDrill(0)))
        );
    }

    #[test]
    fn half_commits_routes_to_the_git_frame() {
        let mut m = model();
        let mut u = ui(GitView::Commits);
        u.width = PanelWidth::Half;
        u.git.focus = GitView::Commits;
        m.panel.commits[0].refs = "HEAD -> main, origin/main, tag: v1.0".into();
        let key = u.git.selected_commit_detail_key(&m.panel.commits[0].sha);
        u.git.commit_show_key = Some(key.clone());
        u.git.commit_show = Some((
            key,
            Ok(concat!(
                "commit detail header\n",
                "diff --git a/src/a.rs b/src/a.rs\n",
                "--- a/src/a.rs\n",
                "+++ b/src/a.rs\n",
                "@@ -1 +1 @@\n",
                "-old\n",
                "+new\n",
            )
            .into()),
        ));
        let frame = crate::panel::frame::build_panel(&m, &u, 60, 30, true);
        let all = all_text(&frame);
        assert!(all.contains("feat: change 0"), "{all}");
        assert!(all.contains("Blake Ashley"), "{all}");
        assert!(all.contains("src/a.rs"), "{all}");
        assert!(all.contains("+1"), "{all}");
        assert!(all.contains("−1"), "{all}");
        assert!(!all.contains("loading stashes"), "{all}");
        assert!(all.contains("(HEAD -> main +2)"), "{all}");
        assert!(!all.contains("tag: v1.0"), "{all}");
        assert!(
            frame
                .rows
                .iter()
                .filter(|row| matches!(&row.hit, Some(PanelHit::Row(Section::Commits, _))))
                .all(|row| matches!(&row.line, Line::Split { .. })),
            "commit rows should be one physical line each"
        );
    }

    #[test]
    fn full_width_commits_keep_the_split_list_and_compact_refs() {
        let mut m = model();
        m.panel.commits[0].refs = "HEAD -> main, origin/main, tag: v1.0".into();
        let mut u = ui(GitView::Commits);
        let key = u.git.selected_commit_detail_key(&m.panel.commits[0].sha);
        u.git.commit_show_key = Some(key.clone());
        u.git.commit_show = Some((key, Ok("commit detail header\n+change".into())));
        let frame = build_git_full(&m, &u, 120, 40, true);
        let all = all_text(&frame);
        // The side column wraps long items, so pin the collapsed tail and the
        // absence of the hidden refs rather than one contiguous string.
        assert!(all.contains("+2)"), "{all}");
        assert!(!all.contains("tag: v1.0"), "{all}");
        assert!(all.contains("commit detail header"), "{all}");
        assert!(frame.col_zone.is_some(), "full width retains split columns");
    }

    #[test]
    fn empty_stash_count_does_not_render_a_loading_placeholder() {
        let mut m = model();
        m.panel.stashes.clear();
        m.panel.stash_count = 0;
        m.panel.stash_unknown = false;
        m.panel.stashes_load = crate::panel::gitui::DocLoad::Pending;
        let mut u = ui(GitView::Stash);
        u.width = PanelWidth::Half;
        let all = all_text(&build_git_full(&m, &u, 60, 30, true));
        assert!(all.contains("no stashes"), "{all}");
        assert!(!all.contains("loading stashes"), "{all}");
    }

    #[test]
    fn unknown_stash_count_renders_unavailable_instead_of_zero() {
        let mut m = model();
        m.panel.stashes.clear();
        m.panel.stash_count = 0;
        m.panel.stash_unknown = true;
        m.panel.stashes_load = crate::panel::gitui::DocLoad::Failed("git failed".into());
        let mut u = ui(GitView::Stash);
        u.width = PanelWidth::Half;
        let all = all_text(&build_git_full(&m, &u, 60, 30, true));
        assert!(all.contains("unavailable stashed"), "{all}");
        assert!(all.contains("stashes unavailable"), "{all}");
        assert!(!all.contains("0 stashed"), "{all}");
    }

    // Regression: with both the hydrated header banner and the UI merge flow
    // active, the Full frame must show exactly one amber MERGING chip — the
    // header banner — not also repeat it in the STATUS strip ("merging twice").
    #[test]
    fn full_frame_shows_one_merging_chip_when_banner_and_flow_active() {
        use crate::panel::MergeBanner;
        use crate::panel::gitui::SequencerUi;
        let mut m = model();
        m.panel.merge = Some(MergeBanner {
            label: "MERGING".into(),
            onto: "main".into(),
            unresolved: 1,
            total: Some(2),
        });
        let mut u = ui(GitView::Files);
        u.git.flow = GitFlow::Merge(SequencerUi {
            onto: "main".into(),
            conflict: true,
        });
        let frame = build_git_full(&m, &u, 120, 40, true);
        let all = all_text(&frame);
        assert_eq!(
            all.matches("MERGING").count(),
            1,
            "exactly one MERGING chip expected, got:\n{all}"
        );
    }

    #[test]
    fn status_strip_is_one_row_and_does_not_repeat_the_branch() {
        let m = model();
        let u = ui(GitView::Files);
        let frame = build_git_full(&m, &u, 120, 40, true);
        // The branch shows in the frame header and the BRANCHES list row —
        // and nowhere else (the old STATUS strip repeated it on a third row).
        let branch_rows = frame
            .rows
            .iter()
            .filter(|r| match &r.line {
                Line::Segs(v) | Line::Split { l: v, .. } => v.iter().any(|s| s.text == "feat/full"),
                _ => false,
            })
            .count();
        assert_eq!(branch_rows, 2, "header + branches list only");
        // The STATUS row itself carries chips/summary, not the branch.
        let status_row = frame
            .rows
            .iter()
            .find_map(|r| match &r.line {
                Line::Segs(v) | Line::Split { l: v, .. }
                    if v.iter().any(|s| s.text == "STATUS") =>
                {
                    Some(v.iter().map(|s| s.text.clone()).collect::<String>())
                }
                _ => None,
            })
            .expect("status row rendered");
        assert!(!status_row.contains("feat/full"), "{status_row}");
    }

    fn segs_text(v: &[Seg]) -> String {
        v.iter().map(|s| s.text.clone()).collect()
    }

    fn text_of(line: &Line) -> String {
        match line {
            Line::Blank => String::new(),
            Line::Fill { ch, .. } => ch.to_string(),
            Line::Segs(v) => segs_text(v),
            Line::Split { l, r } | Line::SplitMinLeft { l, r, .. } => {
                format!("{}|{}", segs_text(l), segs_text(r))
            }
        }
    }

    fn all_text(frame: &PanelFrame) -> String {
        frame
            .rows
            .iter()
            .map(|r| text_of(&r.line))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn all_five_region_headers_render_and_fit() {
        let m = model();
        let frame = build_git_full(&m, &ui(GitView::Commits), 120, 40, true);
        let all = all_text(&frame);
        for name in ["STATUS", "FILES", "BRANCHES", "COMMITS", "STASH"] {
            assert!(all.contains(name), "{name} missing:\n{all}");
        }
        assert!(frame.rows.len() <= 40);
        // Branch + divergence ride the status strip.
        assert!(all.contains("feat/full"), "{all}");
        assert!(all.contains("⇡2"), "{all}");
        assert!(all.contains("⇣1"), "{all}");
        // List headers carry section hits for the mouse machinery.
        for s in [
            Section::Changes,
            Section::Branches,
            Section::Commits,
            Section::Stash,
        ] {
            assert!(
                frame
                    .rows
                    .iter()
                    .any(|r| r.hit == Some(PanelHit::OpenSection(s))),
                "{s:?} header hit missing"
            );
        }
    }

    #[test]
    fn files_main_region_renders_typed_diff_count() {
        let mut m = model();
        m.panel.changes[0].count = thegn_svc::git::DiffCount::Binary;
        let ui = ui(GitView::Files);
        let main_rows = staging_region(&m.panel, &ui, true, 120, 40);
        let main_file_row = main_rows
            .iter()
            .map(|row| text_of(&row.line))
            .find(|text| text.contains("src/a.rs"))
            .expect("selected file summary row rendered in the main region");
        assert!(
            main_file_row.contains("bin"),
            "typed binary label: {main_file_row}"
        );
        assert!(
            !main_file_row.contains("+5") && !main_file_row.contains("−1"),
            "binary row has no numeric count: {main_file_row}"
        );
    }

    #[test]
    fn files_main_region_renders_unavailable_diff_without_spinner() {
        let m = model();
        let mut ui = ui(GitView::Files);
        ui.hunks_unavailable.insert("src/a.rs".into());

        let rows = staging_region(&m.panel, &ui, true, 120, 40);
        let rendered = rows
            .iter()
            .map(|row| text_of(&row.line))
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            rendered.contains("diff unavailable (git failed)"),
            "{rendered}"
        );
        // Only the "selected file diff" heading: no "file diff" loading spinner.
        assert_eq!(rendered.matches("file diff").count(), 1, "{rendered}");
    }

    #[test]
    fn files_summary_respects_region_budget_and_keeps_stage_hint() {
        let m = model();
        let mut u = ui(GitView::Files);
        u.hunks.insert(
            "src/a.rs".into(),
            vec![thegn_svc::git::Hunk {
                header: "@@ -1 +1 @@".into(),
                func: String::new(),
                lines: (0..10)
                    .map(|i| ('+', format!("line {i}")))
                    .collect(),
                truncated: false,
            }],
        );

        let rows = staging_region(&m.panel, &u, true, 120, 5);
        let rendered = rows.iter().map(|row| text_of(&row.line)).collect::<Vec<_>>();

        assert_eq!(rows.len(), 5, "summary fits its region: {rendered:?}");
        assert!(
            rendered.iter().any(|row| row == "+line 0"),
            "summary includes a real diff row: {rendered:?}"
        );
        assert_eq!(rendered.last().map(String::as_str), Some("enter to stage lines"));
    }

    #[test]
    fn semantic_impact_summary_rides_the_full_frame() {
        use thegn_core::semantic::{EntityChange, EntityKind, EntitySummary, Touch};
        let mut m = model();
        // The accordion Changes footer isn't rendered in the full frame; its
        // one-line semantic summary is surfaced under STATUS instead.
        m.panel.entities = Some(EntitySummary::new(vec![(
            "src/a.rs".into(),
            vec![EntityChange {
                kind: EntityKind::Function,
                name: "handle".into(),
                added: 12,
                deleted: 2,
                touch: Touch::Modified,
                start_line: 1,
            }],
        )]));
        let frame = build_git_full(&m, &ui(GitView::Files), 120, 40, true);
        let all = all_text(&frame);
        assert!(all.contains("semantic"), "semantic summary missing:\n{all}");
        // Absent when there's no impact data — no stray empty strip.
        let mut clean = model();
        clean.panel.entities = None;
        let bare = all_text(&build_git_full(&clean, &ui(GitView::Files), 120, 40, true));
        assert!(!bare.contains("semantic"), "unexpected summary:\n{bare}");
    }

    #[test]
    fn focused_list_gets_accent_header_and_biggest_allocation() {
        let m = model();
        let frame = build_git_full(&m, &ui(GitView::Commits), 120, 40, true);
        // The COMMITS header label is accented; a dim list's isn't.
        let find_label = |name: &str| {
            frame
                .rows
                .iter()
                .find_map(|r| match &r.line {
                    Line::Segs(v) => v.iter().find(|s| s.text == name).cloned(),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{name} header not found"))
        };
        assert_eq!(find_label("COMMITS").fg, Tok::Slot(S::Accent));
        assert!(find_label("COMMITS").bold);
        assert_eq!(find_label("FILES").fg, Tok::Slot(S::Dim));
        // The focused list shows more rows than any dim one.
        let count = |s: Section| {
            frame
                .rows
                .iter()
                .filter(|r| matches!(r.hit, Some(PanelHit::Row(sec, _)) if sec == s))
                .count()
        };
        let commits = count(Section::Commits);
        assert!(commits > count(Section::Changes), "{commits}");
        assert!(commits > count(Section::Branches), "{commits}");
        assert!(commits > count(Section::Stash), "{commits}");
        assert_eq!(commits, m.panel.commits.len()); // all 8 fit when focused
    }

    #[test]
    fn commits_cursor_row_carries_hit_and_accent_tint() {
        let m = model();
        let mut u = ui(GitView::Commits);
        u.git.cur.set(GitView::Commits, 2);
        let frame = build_git_full(&m, &u, 120, 40, true);
        let row = frame
            .rows
            .iter()
            .find(|r| r.hit == Some(PanelHit::Row(Section::Commits, 2)))
            .expect("cursor row hit missing");
        // The tint is per-seg (so it never bleeds across the divider).
        let Line::Segs(v) = &row.line else {
            panic!("fused rows are segs")
        };
        assert!(
            v.iter().any(|s| s.bg == Some(Tok::SelAccent)),
            "no SelAccent seg on the cursor row"
        );
        // The divider seam renders between the columns.
        assert!(v.iter().any(|s| s.text == "│"));
    }

    #[test]
    fn rebase_flow_renders_todo_chips_and_conflict_banner() {
        use thegn_core::rebase_todo::TodoAction;
        let m = model();
        let mut u = ui(GitView::RebaseTodo);
        u.git.flow = GitFlow::Rebase(RebaseUi {
            base: "main".into(),
            todos: vec![
                TodoEntry {
                    action: TodoAction::Pick,
                    sha: "sha00aaaaaaaaaa".into(),
                    subject: "feat: change 0".into(),
                },
                TodoEntry {
                    action: TodoAction::Squash,
                    sha: "sha01aaaaaaaaaa".into(),
                    subject: "feat: change 1".into(),
                },
                TodoEntry {
                    action: TodoAction::Drop,
                    sha: "sha02aaaaaaaaaa".into(),
                    subject: "feat: change 2".into(),
                },
            ],
            cursor: 1,
            running: true,
            conflict: true,
            todos_synced: true,
            done: 2,
            stopped_sha: Some("sha01aaaaaaaaaa".into()),
            ..Default::default()
        });
        let frame = build_git_full(&m, &u, 120, 40, true);
        let all = all_text(&frame);
        assert!(all.contains("pick"), "{all}");
        assert!(all.contains("squash"), "{all}");
        assert!(all.contains("drop"), "{all}");
        assert!(
            all.contains("resolve conflicts, then m → continue"),
            "{all}"
        );
        assert!(all.contains("REBASING"), "{all}");
        // The live-progress line: done/pending counts + stop point; no
        // "syncing" notice once the live read landed.
        assert!(all.contains("2 done · 3 pending"), "{all}");
        assert!(all.contains("stopped at sha01aa"), "{all}");
        assert!(!all.contains("syncing live todo"), "{all}");
        // An unsynced editor surfaces the lock.
        if let GitFlow::Rebase(r) = &mut u.git.flow {
            r.todos_synced = false;
        }
        let unsynced = all_text(&build_git_full(&m, &u, 120, 40, true));
        assert!(unsynced.contains("syncing live todo"), "{unsynced}");
        // The dropped subject is struck; the cursor todo is tinted.
        let seg_named = |name: &str| {
            frame
                .rows
                .iter()
                .find_map(|r| match &r.line {
                    Line::Segs(v) => v.iter().find(|s| s.text == name).cloned(),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{name} not rendered"))
        };
        assert!(seg_named("feat: change 2").strike);
        assert_eq!(seg_named("feat: change 1").bg, Some(Tok::SelAccent));
    }

    #[test]
    fn pending_op_renders_its_label_and_flow_chips_show() {
        let m = model();
        let mut u = ui(GitView::Commits);
        u.git.pending = Some(PendingOp {
            label: "rebasing".into(),
        });
        u.git.flow = GitFlow::Diffing("main".into());
        let frame = build_git_full(&m, &u, 120, 40, true);
        let all = all_text(&frame);
        assert!(all.contains("rebasing…"), "{all}");
        // The Diffing flow shows both the status chip and the main banner.
        assert!(all.contains("DIFF vs main"), "{all}");
    }

    #[test]
    fn help_row_shows_the_focused_contexts_first_chords() {
        let m = model();
        let frame = build_git_full(&m, &ui(GitView::Files), 120, 40, true);
        let all = all_text(&frame);
        // Files context: space stage · enter stage lines · … (Enter's label
        // names its drill destination, the staging view).
        assert!(all.contains("space stage"), "{all}");
        assert!(all.contains("enter stage lines"), "{all}");
        // The Files focus main region shows the selected file's summary.
        assert!(all.contains("enter to stage lines"), "{all}");
        assert!(all.contains("src/a.rs"), "{all}");
        // A staging drill without a doc yet shows the loading spinner.
        let mut u = ui(GitView::Staging);
        u.git.staging = Some(StagingUi::new("src/a.rs"));
        let all = all_text(&build_git_full(&m, &u, 120, 40, true));
        assert!(all.contains("loading diff…"), "{all}");
    }

    #[test]
    fn small_geometries_never_panic_or_overflow() {
        let m = model();
        for focus in [
            GitView::Files,
            GitView::Branches,
            GitView::Commits,
            GitView::Stash,
            GitView::Staging,
            GitView::CommitFiles,
            GitView::PatchBuilding,
            GitView::RebaseTodo,
        ] {
            for (cols, rows) in [(40, 8), (0, 0), (10, 3), (34, 5), (80, 20)] {
                let frame = build_git_full(&m, &ui(focus), cols, rows, true);
                assert!(frame.rows.len() <= rows, "{focus:?} {cols}x{rows}");
            }
        }
        // An empty data model is fine too.
        let empty = FrameModel::default();
        let frame = build_git_full(&empty, &ui(GitView::Commits), 120, 40, false);
        assert!(frame.rows.len() <= 40);
    }

    #[test]
    fn build_panel_dispatches_git_family_full_into_this_layout() {
        let m = model();
        let u = ui(GitView::Commits); // open = Commits, width = Full
        let frame = super::super::frame::build_panel(&m, &u, 120, 40, true);
        let all = all_text(&frame);
        assert!(all.contains("STATUS"), "{all}");
        assert!(all.contains("STASH"), "{all}");
        // A non-git section at Full keeps the rail layout (no STATUS strip).
        let mut keys = ui(GitView::Commits);
        keys.open = Section::Keys;
        let frame = super::super::frame::build_panel(&m, &keys, 120, 40, true);
        assert!(!all_text(&frame).contains("STATUS"));
    }

    // The side portion of a fused row is the text left of the `│` divider.
    fn side_text_for_hit(frame: &PanelFrame, hit: PanelHit) -> Vec<String> {
        frame
            .rows
            .iter()
            .filter(|r| r.hit == Some(hit))
            .map(|r| text_of(&r.line).split('│').next().unwrap_or("").to_string())
            .collect()
    }

    #[test]
    fn long_path_wraps_and_all_lines_carry_the_hit() {
        let mut m = model();
        let path = "crates/thegn-host/src/panel/some/deeply/nested/module.rs";
        m.panel.changes = vec![change(path)];
        let frame = build_git_full(&m, &ui(GitView::Files), 120, 40, true);
        // side_w is 33 here, so a 59-col path must wrap onto >= 2 rows, each
        // carrying the item's Row hit (so a click on any line selects it).
        let parts = side_text_for_hit(&frame, PanelHit::Row(Section::Changes, 0));
        assert!(parts.len() >= 2, "path should wrap: {parts:?}");
        // Reassembling (spaces are only the gutter/indent/pad) recovers the path.
        let joined: String = parts.join("").replace(' ', "");
        assert!(
            joined.contains(path),
            "wrapped text lost the path: {joined}"
        );
    }

    #[test]
    fn wrapped_continuation_has_hanging_indent() {
        let mut m = model();
        m.panel.changes = vec![change(
            "crates/thegn-host/src/panel/some/deeply/nested/module.rs",
        )];
        let frame = build_git_full(&m, &ui(GitView::Files), 120, 40, true);
        let parts = side_text_for_hit(&frame, PanelHit::Row(Section::Changes, 0));
        assert!(parts.len() >= 2);
        // Files gutter = ` MM ` = 4 cells; continuations hang-indent under the
        // path (4 leading spaces), while line 0 carries the `  M ` gutter+status.
        assert!(
            parts[1].starts_with("    "),
            "continuation should hang-indent 4 cols: {:?}",
            parts[1]
        );
        assert!(
            !parts[0].starts_with("    "),
            "first line is gutter+status, not a 4-space indent: {:?}",
            parts[0]
        );
        assert!(
            parts[0].contains('M'),
            "line 0 shows the status: {:?}",
            parts[0]
        );
    }

    #[test]
    fn cursor_tint_spans_all_wrapped_lines() {
        let mut m = model();
        m.panel.commits[0].subject =
            "a very long commit subject that will certainly wrap across multiple side lines".into();
        let mut u = ui(GitView::Commits);
        u.git.cur.set(GitView::Commits, 0);
        let frame = build_git_full(&m, &u, 120, 40, true);
        let rows: Vec<_> = frame
            .rows
            .iter()
            .filter(|r| r.hit == Some(PanelHit::Row(Section::Commits, 0)))
            .collect();
        assert!(rows.len() >= 2, "long subject should wrap: {}", rows.len());
        for r in &rows {
            let Line::Segs(v) = &r.line else {
                panic!("fused rows are segs")
            };
            assert!(
                v.iter().any(|s| s.bg == Some(Tok::SelAccent)),
                "every wrapped cursor line must carry the tint"
            );
        }
    }

    #[test]
    fn count_badge_reflects_items_actually_shown() {
        let mut m = model();
        // Ten long-path files; a short body can't show all of them once wrapped.
        m.panel.changes = (0..10)
            .map(|i| {
                change(&format!(
                    "crates/thegn-host/src/panel/deeply/nested/mod_{i}.rs"
                ))
            })
            .collect();
        let frame = build_git_full(&m, &ui(GitView::Files), 120, 24, true);
        // The FILES badge is "shown/total"; shown must match the distinct item
        // indices actually rendered, and be < total (wrapping ate the budget).
        let shown: std::collections::BTreeSet<usize> = frame
            .rows
            .iter()
            .filter_map(|r| match r.hit {
                Some(PanelHit::Row(Section::Changes, di)) => Some(di),
                _ => None,
            })
            .collect();
        let all = all_text(&frame);
        assert!(
            all.contains(&format!("FILES {}/10", shown.len())),
            "badge should read FILES {}/10:\n{all}",
            shown.len()
        );
        assert!(shown.len() < 10, "not all should fit: {}", shown.len());
    }

    #[test]
    fn wrapping_never_overflows_tiny_side() {
        let mut m = model();
        m.panel.changes = vec![change(
            "an/extremely/long/unbroken/path/with/no/spaces/that/must/hard/split/many/times.rs",
        )];
        m.panel.commits[0].subject =
            "a long wrapping subject with several words that exceed the column".into();
        for focus in [GitView::Files, GitView::Commits] {
            for (cols, rows) in [(10, 3), (34, 5), (40, 8), (80, 20)] {
                let frame = build_git_full(&m, &ui(focus), cols, rows, true);
                assert!(
                    frame.rows.len() <= rows,
                    "{focus:?} {cols}x{rows} overflowed: {}",
                    frame.rows.len()
                );
            }
        }
    }

    #[test]
    fn external_stash_push_invalidates_cached_diff() {
        let mut model = model();
        model.panel.stashes[0].sha = "new".into();
        let mut ui = ui(GitView::Stash);
        ui.git.stash_diff = Some(("old".into(), "OLD PATCH".into()));

        let stale = all_text(&build_git_full(&model, &ui, 120, 40, true));
        assert!(!stale.contains("OLD PATCH"), "{stale}");
        assert!(stale.contains("stash diff"), "{stale}");
        assert_eq!(stash_diff_wanted(&ui, &model.panel).as_deref(), Some("new"));

        ui.git.stash_diff = Some(("new".into(), "CURRENT PATCH".into()));
        let current = all_text(&build_git_full(&model, &ui, 120, 40, true));
        assert!(current.contains("CURRENT PATCH"), "{current}");
        assert_eq!(stash_diff_wanted(&ui, &model.panel), None);
    }

    #[test]
    fn status_strip_has_no_digit() {
        let rendered = all_text(&build_git_full(
            &model(),
            &ui(GitView::Files),
            120,
            40,
            true,
        ));
        assert!(!rendered.contains("1 STATUS"), "{rendered}");
        assert!(rendered.contains("1 FILES"), "{rendered}");
    }

    #[test]
    fn status_strip_shows_jj_notice_only_for_active_colocated_worktree() {
        let row = crate::sidebar::SidebarRow {
            folder_gone: false,
            active: true,
            worktree_path: Some("/repo/wt".into()),
            ..crate::sidebar::SidebarRow::base(crate::sidebar::RowKind::Worktree, 1, "wt", "repo")
        };
        let mut colocated = model();
        colocated.sidebar_rows = vec![row];
        colocated.sidebar_status.git.insert(
            "/repo/wt".into(),
            crate::sidebar::GitGlyphs {
                jj: true,
                ..Default::default()
            },
        );
        let rendered = text_of(&status_rows(&colocated, &ui(GitView::Files), true)[0].line);
        assert!(rendered.contains("jj: git index ignored"), "{rendered}");

        let mut plain = model();
        plain.sidebar_rows = colocated.sidebar_rows;
        let rendered = text_of(&status_rows(&plain, &ui(GitView::Files), true)[0].line);
        assert!(!rendered.contains("jj: git index ignored"), "{rendered}");
    }

    #[test]
    fn wide_half_drill_rows_get_column_hits() {
        let m = model();
        let mut u = ui(GitView::CommitFiles);
        u.width = PanelWidth::Half;
        u.git.drilled_commit = Some(m.panel.commits[0].sha.clone());
        u.git.commit_files_load = crate::panel::gitui::DocLoad::Ready;
        u.git.commit_files = vec![("src/a.rs".into(), 2, 1)];
        let frame = build_git_full(&m, &u, 100, 40, true);
        let drill = frame
            .col_hits
            .iter()
            .find(|span| span.hit == PanelHit::GitDrill(0))
            .expect("wide Half main column retains the drill hit");
        assert_eq!(drill.cols.start, SIDE_W);
        assert!(
            !frame.col_hits.iter().any(|span| {
                span.row == drill.row
                    && span.hit != PanelHit::GitDrill(0)
                    && span.cols.contains(&drill.cols.start)
            }),
            "main-column hit must not overlap the side span"
        );
    }

    #[test]
    fn full_blame_and_staging_rows_get_column_hits() {
        let m = model();
        let mut blame = ui(GitView::Blame);
        blame.git.blame_rows = (1..=3)
            .map(|lineno| crate::panel::BlameRow {
                sha: "abcdef0".into(),
                author: "Author".into(),
                date: 1_700_000_000,
                lineno,
                content: format!("line {lineno}"),
            })
            .collect();
        let blame_frame = build_git_full(&m, &blame, 120, 40, true);
        for index in 0..3 {
            assert!(blame_frame.col_hits.iter().any(|span| {
                span.hit == PanelHit::GitDrill(index)
                    && span.cols.start == SIDE_W
                    && span.cols.end == 120
            }));
        }

        let mut staging = ui(GitView::Staging);
        let stage = StagingUi::new("src/a.rs");
        staging.git.staging = Some(stage.clone());
        staging.git.stage_doc = Some(crate::panel::gitui::StageDocState {
            path: "src/a.rs".into(),
            pane: stage.pane,
            doc: crate::panel::staging::StageDoc {
                path: "src/a.rs".into(),
                lines: vec![crate::panel::staging::StageLine {
                    kind: thegn_core::patch::LineKind::Add,
                    hunk: 0,
                    line: 0,
                    old_no: None,
                    new_no: Some(1),
                    text: "added".into(),
                    is_header: false,
                }],
                binary: false,
            },
            diff: String::new(),
        });
        let staging_frame = build_git_full(&m, &staging, 120, 40, true);
        assert!(staging_frame.col_hits.iter().any(|span| {
            matches!(span.hit, PanelHit::GitDrill(_)) && span.cols.start == SIDE_W
        }));
    }

    #[test]
    fn staging_search_marks_clipped_hits_and_emphasises_unicode_hits() {
        let m = model();
        let clipped_doc = staging::build(
            "src/a.rs",
            "diff --git a/src/a.rs b/src/a.rs\nindex 1111111..2222222 100644\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -0,0 +1,1 @@\n+prefix needle\n",
        );
        let clipped_hit = super::super::gitui::stage_search_matches(&clipped_doc, "needle")[0];
        let mut clipped = ui(GitView::Staging);
        let mut clipped_staging = StagingUi::new("src/a.rs");
        clipped_staging.cursor = clipped_hit;
        clipped_staging.search = Some(super::super::gitui::StageSearch {
            query: "needle".into(),
            editing: false,
        });
        clipped.git.staging = Some(clipped_staging);
        clipped.git.stage_doc = Some(crate::panel::gitui::StageDocState {
            path: "src/a.rs".into(),
            pane: crate::panel::gitui::StagePane::Unstaged,
            doc: clipped_doc,
            diff: String::new(),
        });
        let clipped_rows = staging_region(&m.panel, &clipped, true, 20, 20);
        assert!(
            text_of(&clipped_rows[clipped_hit + 1].line).contains("●"),
            "row-level marker remains visible when the text match is clipped"
        );

        let unicode_doc = staging::build(
            "src/a.rs",
            "diff --git a/src/a.rs b/src/a.rs\nindex 1111111..2222222 100644\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -0,0 +1,1 @@\n+K needle\n",
        );
        let unicode_hit = super::super::gitui::stage_search_matches(&unicode_doc, "needle")[0];
        let mut unicode = ui(GitView::Staging);
        let mut unicode_staging = StagingUi::new("src/a.rs");
        unicode_staging.cursor = unicode_hit;
        unicode_staging.search = Some(super::super::gitui::StageSearch {
            query: "needle".into(),
            editing: false,
        });
        unicode.git.staging = Some(unicode_staging);
        unicode.git.stage_doc = Some(crate::panel::gitui::StageDocState {
            path: "src/a.rs".into(),
            pane: crate::panel::gitui::StagePane::Unstaged,
            doc: unicode_doc,
            diff: String::new(),
        });
        let unicode_rows = staging_region(&m.panel, &unicode, true, 80, 20);
        let Line::Segs(segs) = &unicode_rows[unicode_hit + 1].line else {
            panic!("stage row is a segmented line");
        };
        assert!(
            segs.iter()
                .any(|segment| segment.text == "needle" && segment.bold)
        );
    }

    #[test]
    fn staging_search_status_precedes_a_long_path_at_half_width() {
        let m = model();
        let path = "src/deeply/nested/module/with/a/long/path/file.rs";
        let doc = staging::build(
            path,
            &format!(
                "diff --git a/{path} b/{path}\nindex 1111111..2222222 100644\n--- a/{path}\n+++ b/{path}\n@@ -0,0 +1,1 @@\n+needle\n"
            ),
        );
        let hit = super::super::gitui::stage_search_matches(&doc, "needle")[0];
        let mut u = ui(GitView::Staging);
        let mut search = StagingUi::new(path);
        search.cursor = hit;
        search.search = Some(super::super::gitui::StageSearch {
            query: "needle".into(),
            editing: false,
        });
        u.git.staging = Some(search);
        u.git.stage_doc = Some(crate::panel::gitui::StageDocState {
            path: path.into(),
            pane: crate::panel::gitui::StagePane::Unstaged,
            doc,
            diff: String::new(),
        });
        let rows = staging_region(&m.panel, &u, true, 30, 30);
        let header = text_of(&rows[0].line);
        assert!(header.starts_with("/needle 1/1"), "{header}");
    }

    #[test]
    fn fused_frame_reports_column_zone() {
        let m = model();
        let mut files = ui(GitView::CommitFiles);
        files.git.drilled_commit = Some(m.panel.commits[0].sha.clone());
        files.git.commit_files_load = crate::panel::gitui::DocLoad::Ready;
        files.git.commit_files = vec![("src/a.rs".into(), 2, 1)];
        let full = build_git_full(&m, &files, 120, 40, true);
        let zone = full
            .col_zone
            .as_ref()
            .expect("Full git frame has a fused zone");
        assert_eq!(zone.side, 0..SIDE_W - 1);
        assert_eq!(zone.main.start, SIDE_W);
        assert!(
            full.col_hits
                .iter()
                .any(|span| span.hit == PanelHit::GitDrill(0))
        );
        assert!(
            full.col_hits
                .iter()
                .filter(|span| matches!(span.hit, PanelHit::GitDrill(_)))
                .all(|span| zone.rows.contains(&span.row))
        );

        files.width = PanelWidth::Half;
        assert!(build_git_full(&m, &files, 60, 40, true).col_zone.is_none());
    }

    #[test]
    fn selected_branch_returns_full_ref_and_tip() {
        let m = model();
        let selected = selected_branch(&ui(GitView::Branches), &m.panel);
        assert_eq!(
            selected,
            Some(("refs/heads/feat/full".into(), "sha00aaaaaaaaaa".into()))
        );
    }

    #[test]
    fn branches_region_ignores_a_log_for_an_old_tip() {
        let m = model();
        let mut u = ui(GitView::Branches);
        u.git.branch_log = Some((
            "refs/heads/feat/full".into(),
            "sha-old".into(),
            Ok(vec![CommitRow {
                subject: "stale log row".into(),
                ..commit(77)
            }]),
        ));

        let rendered = all_text(&PanelFrame {
            rows: branches_region(&m.panel, &u, 10),
            rail: Vec::new(),
            tab_spans: Vec::new(),
            col_hits: Vec::new(),
            col_zone: None,
        });

        assert!(
            rendered.contains("recent commits on feat/full (HEAD)…"),
            "{rendered}"
        );
        assert!(!rendered.contains("stale log row"), "{rendered}");
    }

    #[test]
    fn branches_region_reports_an_unavailable_log() {
        let m = model();
        let mut u = ui(GitView::Branches);
        u.git.branch_log = Some((
            "refs/heads/feat/full".into(),
            "sha00aaaaaaaaaa".into(),
            Err("git log failed\nUse '--' to separate paths\u{202e}[31m".into()),
        ));

        let rendered = all_text(&PanelFrame {
            rows: branches_region(&m.panel, &u, 10),
            rail: Vec::new(),
            tab_spans: Vec::new(),
            col_hits: Vec::new(),
            col_zone: None,
        });

        assert!(
            rendered.contains("feat/full — log unavailable"),
            "{rendered}"
        );
        assert!(rendered.contains("git log failed"), "{rendered}");
        assert!(
            !rendered.contains('\u{1b}'),
            "error text must be sanitized: {rendered:?}"
        );
        assert!(
            !rendered.contains('\u{202e}'),
            "error text must not contain format controls: {rendered:?}"
        );
        assert_eq!(
            rendered.lines().count(),
            2,
            "one title and one error row: {rendered}"
        );
        assert!(
            !rendered.contains("feat: change"),
            "failed log has no commits: {rendered}"
        );
    }

    #[test]
    fn narrow_half_stash_patch_keeps_the_help_bar_visible() {
        // The Half-width Files view uses the accordion, but Stash reaches the
        // stacked git frame and can overflow its main share with a long patch.
        let m = model();
        let mut u = ui(GitView::Stash);
        u.open = Section::Stash;
        u.width = PanelWidth::Half;
        u.git.stash_diff = Some((
            m.panel.stashes[0].sha.clone(),
            (0..20)
                .map(|i| format!("+patch line {i}"))
                .collect::<Vec<_>>()
                .join("\n"),
        ));

        let frame = super::super::frame::build_panel(&m, &u, 60, 10, true);
        let last = text_of(&frame.rows.last().expect("rows").line);
        assert!(
            last.contains("enter diff"),
            "help bar must be the last row, got {last:?}\n{}",
            all_text(&frame)
        );
    }

    #[test]
    fn stash_patch_does_not_exceed_three_row_region() {
        let m = model();
        let mut u = ui(GitView::Stash);
        for avail in 1..=3 {
            u.git.stash_diff = Some((m.panel.stashes[0].sha.clone(), "+patch line".into()));
            let loaded = stash_region(&m.panel, &u, avail);
            assert_eq!(loaded.len(), avail, "loaded stash at budget {avail}");

            u.git.stash_diff = None;
            let pending = stash_region(&m.panel, &u, avail);
            assert_eq!(pending.len(), avail, "pending stash at budget {avail}");
            assert!(
                pending
                    .iter()
                    .all(|row| !text_of(&row.line).contains("stash diff")),
                "no spinner can exceed the three-row header budget: {pending:?}"
            );
        }
    }

    #[test]
    fn commit_stat_counts_content_lines_that_look_like_file_headers() {
        // Deleting `-- sql comment` renders as `--- sql comment`; adding
        // `++counter` renders as `+++counter`. Inside a hunk those are content
        // lines and must be counted, not mistaken for `---`/`+++` headers.
        let text = concat!(
            "commit abc\n",
            "diff --git a/q.sql b/q.sql\n",
            "--- a/q.sql\n",
            "+++ b/q.sql\n",
            "@@ -1,2 +1,2 @@\n",
            "--- sql comment\n",
            "+++counter\n",
            " keep\n",
            "diff --git a/next.rs b/next.rs\n",
            "index 1234567..89abcde 100644\n",
            "--- a/next.rs\n",
            "+++ b/next.rs\n",
            "@@ -1 +1 @@\n",
            "-before\n",
            "+after\n",
        );
        let rows = commit_stat_rows(text, 8);
        let rendered: Vec<String> = rows.iter().map(|r| text_of(&r.line)).collect();
        assert_eq!(rendered[0], "FILES · 2", "{rendered:?}");
        assert_eq!(rendered[1], "q.sql|+1 −1", "{rendered:?}");
        assert_eq!(rendered[2], "next.rs|+1 −1", "{rendered:?}");
    }

    #[test]
    fn commit_stat_decodes_git_quoted_paths() {
        let text = concat!(
            "commit abc\n",
            "diff --git \"a/space name.rs\" \"b/space name.rs\"\n",
            "@@ -0,0 +1 @@\n",
            "+added\n",
            "diff --git \"a/tab\\tname.rs\" \"b/tab\\tname.rs\"\n",
            "@@ -0,0 +1 @@\n",
            "+added\n",
            "diff --git \"a/caf\\303\\251.rs\" \"b/caf\\303\\251.rs\"\n",
            "@@ -0,0 +1 @@\n",
            "+added\n",
        );

        let rows = commit_stat_rows(text, 8);
        let rendered: Vec<String> = rows.iter().map(|row| text_of(&row.line)).collect();

        assert_eq!(rendered[0], "FILES · 3", "{rendered:?}");
        assert_eq!(rendered[1], "space name.rs|+1 −0", "{rendered:?}");
        assert_eq!(rendered[2], "tab�name.rs|+1 −0", "{rendered:?}");
        assert_eq!(rendered[3], "café.rs|+1 −0", "{rendered:?}");
        assert_eq!(
            unquote_git_path(r"tab\tname.rs").as_deref(),
            Some("tab\tname.rs"),
            "decoder retains the tab before terminal-boundary sanitizing"
        );
    }

    #[test]
    fn commit_stat_uses_patch_destination_for_unquoted_space_path() {
        let text = concat!(
            "commit abc\n",
            "diff --git a/dir b/file.rs b/dir b/file.rs\n",
            "--- a/dir b/file.rs\n",
            "+++ b/dir b/file.rs\n",
            "@@ -0,0 +1 @@\n",
            "+added\n",
        );

        let rows = commit_stat_rows(text, 8);
        let rendered: Vec<String> = rows.iter().map(|row| text_of(&row.line)).collect();

        assert_eq!(rendered[1], "dir b/file.rs|+1 −0", "{rendered:?}");
    }

    #[test]
    fn commit_stat_falls_back_to_unquoted_space_path_in_header_only_patch() {
        let text = concat!(
            "diff --git a/dir b/file.rs b/dir b/file.rs\n",
            "diff --git a/deleted dir.rs b/deleted dir.rs\n",
            "--- a/deleted dir.rs\n",
            "+++ /dev/null\n",
            "@@ -1 +0,0 @@\n",
            "-removed\n",
            "diff --git a/old name.rs b/new name.rs\n",
            "similarity index 100%\n",
            "rename from old name.rs\n",
            "rename to new name.rs\n",
        );

        let rows = commit_stat_rows(text, 8);
        let rendered: Vec<String> = rows.iter().map(|row| text_of(&row.line)).collect();

        assert_eq!(rendered[1], "dir b/file.rs|+0 −0", "{rendered:?}");
        assert_eq!(rendered[2], "deleted dir.rs|+0 −1", "{rendered:?}");
        assert_eq!(rendered[3], "new name.rs|+0 −0", "{rendered:?}");
    }

    #[test]
    fn commit_stat_preserves_invalid_utf8_destination_as_safe_display() {
        let text = concat!(
            "commit abc\n",
            "diff --git \"a/bad\\377.rs\" \"b/bad\\377.rs\"\n",
            "--- \"a/bad\\377.rs\"\n",
            "+++ \"b/bad\\377.rs\"\n",
            "@@ -0,0 +1 @@\n",
            "+added\n",
        );

        let rows = commit_stat_rows(text, 8);
        let rendered: Vec<String> = rows.iter().map(|row| text_of(&row.line)).collect();

        assert_eq!(rendered[1], "bad�.rs|+1 −0", "{rendered:?}");
    }

    #[test]
    fn diff_text_colours_header_lookalike_content_lines_by_origin() {
        let text = concat!(
            "diff --git a/q.sql b/q.sql\n",
            "--- a/q.sql\n",
            "+++ b/q.sql\n",
            "@@ -1 +1 @@\n",
            "--- sql comment\n",
            "+++counter\n",
            "diff --git a/next.rs b/next.rs\n",
            "index 1234567..89abcde 100644\n",
            "--- a/next.rs\n",
            "+++ b/next.rs\n",
            "@@ -1 +1 @@\n",
            "-before\n",
            "+after\n",
        );
        // A body tall enough for every line the assertions index.
        let rows = diff_text_rows(text, 0, 20);
        let tok = |i: usize| match &rows[i].line {
            Line::Segs(v) => v[0].fg,
            other => panic!("unexpected line {other:?}"),
        };
        assert_eq!(tok(1), d(), "real file header stays dim");
        assert_eq!(tok(2), d(), "real file header stays dim");
        assert_eq!(tok(4), hue(Hue::Red), "deleted content line");
        assert_eq!(tok(5), hue(Hue::Green), "added content line");
        assert_eq!(tok(8), d(), "next file's old header stays dim");
        assert_eq!(tok(9), d(), "next file's new header stays dim");
        assert_eq!(tok(10), hue(Hue::Blue), "next file's hunk header");
        assert_eq!(tok(11), hue(Hue::Red), "next file deletion is red");
        assert_eq!(tok(12), hue(Hue::Green), "next file addition is green");
        // Scrolled past the hunk header, state still holds.
        let rows = diff_text_rows(text, 4, 10);
        match &rows[0].line {
            Line::Segs(v) => assert_eq!(v[0].fg, hue(Hue::Red)),
            other => panic!("unexpected line {other:?}"),
        }
    }

    #[test]
    fn blame_cursor_stays_tinted_when_the_panel_is_unfocused() {
        let mut u = ui(GitView::Blame);
        u.git.blame_rows = (1..=3)
            .map(|lineno| crate::panel::BlameRow {
                sha: "abcdef0".into(),
                author: "Author".into(),
                date: 1_700_000_000,
                lineno,
                content: format!("line {lineno}"),
            })
            .collect();
        u.git.blame_cursor = 1;
        let unfocused = blame_region(&u, false, 10);
        assert_eq!(unfocused[1].bg, Some(range_tint()), "unfocused cursor row");
        assert_eq!(unfocused[0].bg, None);
        let focused = blame_region(&u, true, 10);
        assert_eq!(focused[1].bg, Some(Tok::SelAccent), "focused cursor row");
    }
}
