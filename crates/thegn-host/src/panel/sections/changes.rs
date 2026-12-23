//! The changes section: porcelain status rows with inline hunk previews.
//! At Full width the git-family frame (`gitfull`) renders instead — the old
//! in-section side-by-side diff was unreachable there and has been removed.

use thegn_core::pipeline_report::display_cell;
use thegn_core::theme::Hue;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::seg::{Line, Seg, seg, sp};

use crate::seg::seg_width;

use crate::panel::gitui::GitView;

use super::{
    ChangeRow, PanelHit, PanelRow, PanelUi, Section, SectionCtx, Stage, d, diff_count_label,
    diffstat, f, g, g2, hint_row, hue, split_bar, t,
};

pub(super) fn content(ctx: &SectionCtx) -> Vec<PanelRow> {
    list(ctx)
}

/// Normal/Half: the change-row list. Half widens the split bar and deepens
/// the inline hunk preview.
fn list(ctx: &SectionCtx) -> Vec<PanelRow> {
    let (data, ui, deep) = (&ctx.model.panel, ctx.ui, ctx.deep());
    let mut rows: Vec<PanelRow> = Vec::new();
    if let Some(snapshot) = &data.review_snapshot {
        let unresolved = snapshot
            .conversation
            .threads
            .iter()
            .filter(|thread| !thread.resolved)
            .count();
        rows.push(PanelRow::plain(Line::segs(vec![
            seg(g2(), "PR review"),
            seg(
                g(),
                format!(
                    " {} {unresolved} unresolved {} open Diff and press Tab",
                    crate::caps::active_glyphs().middot,
                    crate::caps::active_glyphs().middot
                ),
            ),
        ])));
    } else if let Some(status) = &data.review_snapshot_status {
        rows.push(PanelRow::plain(Line::segs(vec![
            seg(g2(), "PR review"),
            seg(
                hue(Hue::Amber),
                format!(" {} {status}", crate::caps::active_glyphs().middot),
            ),
        ])));
    }
    if data.status_unavailable {
        let message = if data.changes.is_empty() {
            "status unavailable"
        } else {
            "status unavailable, showing last known"
        };
        rows.push(PanelRow::plain(Line::segs(vec![seg(
            hue(Hue::Amber),
            message,
        )])));
    }
    if data.incoming_unavailable && data.merge.is_some() {
        rows.push(PanelRow::plain(Line::segs(vec![seg(
            hue(Hue::Amber),
            "incoming files unavailable",
        )])));
    }
    if data.diff_unavailable {
        rows.push(PanelRow::plain(Line::segs(vec![seg(
            hue(Hue::Amber),
            "changes unavailable",
        )])));
    } else if data.changes.is_empty() {
        if !data.status_unavailable {
            rows.push(PanelRow::plain(Line::segs(vec![seg(
                g(),
                "working tree clean",
            )])));
        }
        return rows;
    }
    // Rows are sorted local-first, then the merge's incoming files. When a merge
    // is live we split the two with a labeled `◇ N incoming from <onto>` divider,
    // and collapse the (often huge) incoming block until the section is expanded
    // (`e`) — so the user's own edits aren't buried under the merge dump.
    if let Some(fr) = super::filter_row(ui, GitView::Files, data.changes.len()) {
        rows.push(fr);
    }
    // A live non-empty filter renders flat in `display_map` order (no incoming
    // collapse) so display and dispatch agree; rows keep their SOURCE index.
    let filtering = ui
        .git
        .filter
        .as_ref()
        .is_some_and(|f| f.view == GitView::Files && !f.query.is_empty());
    let order = super::filtered_indices(ui, GitView::Files, data.changes.len(), |i| {
        data.changes[i].path.clone()
    });
    let mut incoming_header_done = false;
    for i in order {
        let c = &data.changes[i];
        if !filtering {
            if c.incoming && !incoming_header_done {
                rows.push(incoming_divider(data, deep, ctx.cols));
                incoming_header_done = true;
            }
            // Collapsed: the divider already summarizes the incoming files.
            if c.incoming && !deep {
                continue;
            }
        }
        let on = ui.chg_sel == Some(i);
        rows.push(change_row(c, i, on, deep, ctx.cols));
        if on {
            // Entities this file touches (item 311), above its hunk preview.
            if let Some((_, changes)) = data
                .entities
                .as_ref()
                .and_then(|e| e.per_file.iter().find(|(p, _)| *p == c.path))
            {
                let mut segs = vec![seg(hue(Hue::Purple), "  ▸ ")];
                for (n, ch) in changes.iter().take(6).enumerate() {
                    if n > 0 {
                        segs.push(seg(g2(), ", "));
                    }
                    segs.push(seg(
                        g(),
                        format!("{} {}", ch.kind.label(), display_cell(&ch.name)),
                    ));
                }
                rows.push(PanelRow::plain(Line::segs(segs)));
            }
            rows.extend(hunk_preview(c, ui, deep, ctx.cols));
            rows.push(PanelRow::blank());
        }
    }
    // Semantic-impact footer (item 313): a labeled, selectable one-line entity
    // summary at the *bottom* of the file list (the last actionable row, hit
    // index `changes.len()`), expanding inline into a per-file / per-entity
    // breakdown when `impact_open`.
    if data
        .entities
        .as_ref()
        .and_then(|e| e.impact.as_ref())
        .is_some()
    {
        rows.push(PanelRow::blank());
        let footer_files = semantic_footer_file_count(data, deep, filtering);
        rows.extend(impact_footer(data, ui, ctx.cols, footer_files));
    }
    rows.push(PanelRow::blank());
    if super::super::staging::active_worktree_jj(ctx.model) {
        rows.push(PanelRow::plain(Line::segs(vec![seg(
            hue(Hue::Amber),
            "jj colocated: staging here does not change jj's working copy",
        )])));
    }
    rows.push(if ui.impact_open {
        // On the footer row Enter collapses; on an entity row it opens the def.
        hint_row(&[("↵", "open/close"), ("j/k", "entity")])
    } else {
        hint_row(&[("↵", "stage lines"), ("space", "stage")])
    });
    rows
}

fn semantic_footer_file_count(
    data: &crate::panel::PanelData,
    deep: bool,
    filtering: bool,
) -> usize {
    if filtering {
        data.changes.len()
    } else {
        crate::panel::visible_change_files(data, deep)
    }
}

/// The one-line semantic-impact summary: the `◈ semantic` label, the intra-diff
/// entity churn counts, and — when the persisted graph knows callers and the line
/// is wide enough — the blast-radius tail (fan-out + untested surface + risk band).
/// Shared by the accordion footer (Normal/Half) and the full-screen git frame so
/// both render an identical summary from the same structured data.
pub(crate) fn impact_summary_segs(
    entities: &thegn_core::semantic::EntitySummary,
    cols: usize,
) -> Vec<Seg> {
    let mut line = vec![seg(hue(Hue::Purple), "◈ "), seg(f(), "semantic")];
    line.extend(impact_counts_segs(&entities.per_file, cols));
    // Blast-radius tail (items 313/316): the inter-entity fan-out + untested
    // surface + risk band, from the persisted graph. Only when present (LSP on
    // and the graph knows callers) and the panel is wide enough to keep the
    // intra-diff counts legible too.
    if let Some(br) = entities.blast.as_ref()
        && cols >= 48
    {
        use thegn_core::semantic_graph::Risk;
        let risk_tok = match br.risk {
            Risk::High => hue(Hue::Red),
            Risk::Medium => hue(Hue::Amber),
            Risk::Low => hue(Hue::Green),
        };
        line.push(seg(f(), "  · "));
        line.push(seg(
            t(),
            format!("{} callers/{} files", br.callers, br.files),
        ));
        if br.untested > 0 {
            line.push(seg(hue(Hue::Amber), format!(" · {} untested", br.untested)));
        }
        line.push(seg(f(), " · risk:"));
        line.push(seg(risk_tok, br.risk.as_str()));
    }
    line
}

/// The semantic-impact footer row plus, when expanded, its per-file / per-entity
/// breakdown. The collapsed line is rebuilt from the structured per-file entity
/// data (rather than the pre-baked `impact.summary` string) so it carries a clear
/// `semantic` label and clips cleanly to the panel width instead of mid-word.
fn impact_footer(
    data: &crate::panel::PanelData,
    ui: &PanelUi,
    cols: usize,
    visible_files: usize,
) -> Vec<PanelRow> {
    let Some(entities) = data.entities.as_ref() else {
        return Vec::new();
    };
    let mut rows: Vec<PanelRow> = Vec::new();
    let line = impact_summary_segs(entities, cols);
    // Hit index = one past the VISIBLE file rows (see `visible_change_files`),
    // keeping the hit space contiguous while a merge's incoming block is
    // collapsed.
    let mut footer =
        PanelRow::plain(Line::segs(line)).with_hit(PanelHit::Row(Section::Changes, visible_files));
    if ui.impact_open {
        footer = footer.with_bg(crate::seg::Tok::SelAccent);
    }
    rows.push(footer);
    if !ui.impact_open {
        return rows;
    }
    // Expanded: a one-line legend, then each file with its touched entities.
    rows.push(PanelRow::plain(Line::segs(vec![
        sp(2),
        seg(f(), "entity-level changes touched by this diff"),
    ])));
    // Each rendered entity row is actionable: its hit index runs sequentially
    // past the footer (`visible_files`), matching `EntitySummary::entity_targets`
    // one-for-one so the drill-in can map a cursor row back to its (file, line).
    let base = visible_files + 1;
    let mut ordinal = 0usize;
    for (path, changes) in &entities.per_file {
        if changes.is_empty() {
            continue;
        }
        rows.push(PanelRow::plain(Line::segs(vec![
            sp(1),
            seg(f(), display_cell(path)),
        ])));
        for c in changes.iter().take(thegn_core::semantic::ENTITY_ROW_CAP) {
            let (glyph, tok) = match c.touch {
                thegn_core::semantic::Touch::Added => ("+", hue(Hue::Green)),
                thegn_core::semantic::Touch::Modified => ("~", hue(Hue::Amber)),
                thegn_core::semantic::Touch::Removed => ("−", hue(Hue::Red)),
            };
            let mut segs = vec![
                sp(2),
                seg(tok, format!("{glyph} ")),
                seg(f(), format!("{} ", c.kind.label())),
                seg(t(), display_cell(&c.name)),
                sp(1),
            ];
            segs.extend(diffstat(c.added, c.deleted));
            // The row-mode cursor highlight is applied by the frame builder
            // (`cursor_tint`) for any row carrying `Row(open, cursor)` — just
            // give the row its hit so the cursor can land on and activate it.
            rows.push(
                PanelRow::plain(Line::segs(segs))
                    .with_hit(PanelHit::Row(Section::Changes, base + ordinal)),
            );
            ordinal += 1;
        }
        if changes.len() > thegn_core::semantic::ENTITY_ROW_CAP {
            rows.push(PanelRow::plain(Line::segs(vec![
                sp(2),
                seg(
                    f(),
                    format!(
                        "… +{} more",
                        changes.len() - thegn_core::semantic::ENTITY_ROW_CAP
                    ),
                ),
            ])));
        }
    }
    rows
}

/// The `· <kind counts> · N files` tail of the collapsed impact line, built from
/// the per-file entity churn. Kinds are ordered most-frequent first and dropped
/// (with a trailing "…") once they'd overflow `cols`, so the line never clips a
/// word mid-glyph.
fn impact_counts_segs(
    per_file: &[(String, Vec<thegn_core::semantic::EntityChange>)],
    cols: usize,
) -> Vec<Seg> {
    // Count entities by kind label, preserving churn order; then rank by count.
    let mut by_kind: Vec<(&'static str, usize)> = Vec::new();
    let mut files = 0usize;
    for (_, changes) in per_file {
        if changes.is_empty() {
            continue;
        }
        files += 1;
        for c in changes {
            let label = c.kind.label();
            match by_kind.iter_mut().find(|(k, _)| *k == label) {
                Some((_, n)) => *n += 1,
                None => by_kind.push((label, 1)),
            }
        }
    }
    by_kind.sort_by_key(|(_, n)| std::cmp::Reverse(*n));

    let files_tail = format!("{files} file{}", if files == 1 { "" } else { "s" });
    // Budget: total cols minus the "◈ semantic" prefix (width 10), the two " · "
    // separators (6), and the files tail — leaving room for the kind list.
    let budget = cols.saturating_sub(16 + files_tail.chars().count()).max(4);
    let mut kinds = String::new();
    let mut dropped = false;
    for (i, (label, n)) in by_kind.iter().enumerate() {
        let part = format!(
            "{}{n} {label}{}",
            if i > 0 { ", " } else { "" },
            if *n == 1 { "" } else { "s" }
        );
        if kinds.chars().count() + part.chars().count() <= budget {
            kinds.push_str(&part);
        } else {
            dropped = true;
            break;
        }
    }
    if dropped && kinds.chars().count() < budget {
        kinds.push('…');
    }

    let mut segs = Vec::new();
    if !kinds.is_empty() {
        segs.push(seg(g2(), " · "));
        segs.push(seg(f(), kinds));
    }
    segs.push(seg(g2(), " · "));
    segs.push(seg(f(), files_tail));
    segs
}

fn change_row(c: &ChangeRow, i: usize, on: bool, deep: bool, cols: usize) -> PanelRow {
    if let Some(submodule) = &c.submodule {
        return submodule_change_row(c, submodule, i, on, cols);
    }
    let (glyph, glyph_tok) = match c.stage {
        Stage::Staged => ("●", hue(Hue::Green)),
        Stage::Conflict => ("!", hue(Hue::Red)),
        _ => ("○", g2()),
    };
    let status_tok = match c.stage {
        Stage::Staged => hue(Hue::Green),
        Stage::Conflict => hue(Hue::Red),
        Stage::Untracked => g(),
        Stage::Unstaged => hue(Hue::Amber),
    };
    let name = match (on, c.stage) {
        (true, _) => seg(t(), display_cell(&c.name)).bold(),
        (false, Stage::Conflict) => {
            seg(hue(Hue::Red), display_cell(&c.name)).under(crate::seg::Under::CurlyHue(Hue::Red))
        }
        _ => seg(d(), display_cell(&c.name)),
    };
    // Build right side first so its width is known before computing the path budget.
    let r: Vec<Seg> = match c.stage {
        Stage::Conflict if !on => vec![seg(hue(Hue::Red), "resolve ").bold(), seg(g2(), "↵")],
        Stage::Untracked => vec![seg(g2(), "new")],
        _ => match diff_count_label(c.count) {
            Some(label) => vec![seg(hue(Hue::Amber), label)],
            None => {
                let mut v = diffstat(c.added, c.deleted);
                v.push(sp(1));
                v.extend(split_bar(c.added, c.deleted, if deep { 8 } else { 5 }));
                v
            }
        },
    };
    // Prefix width: glyph(1) + sp(1) + status(2) = 4.
    // indent() adds sp(2) to l and sp(1) to r; draw_line adds 1-cell gap between l and r.
    // Net path budget = cols - 4(prefix) - r_w - 5(indent+gap overhead).
    let path_budget = cols.saturating_sub(4 + seg_width(&r) + 5);
    let dir_display = clip_dir_left(&c.dir, UnicodeWidthStr::width(c.name.as_str()), path_budget);
    let l = vec![
        seg(glyph_tok, glyph),
        sp(1),
        seg(status_tok, format!("{:<2}", c.status)).bold(),
        // The path prefix is a label, not scaffolding: `faint` clears a
        // readable contrast on the panel surface where `ghost2` (the structural
        // floor) read as grey-on-grey next to the brighter file name.
        seg(f(), dir_display),
        name,
    ];
    let mut row = PanelRow::plain(Line::split(l, r)).with_hit(PanelHit::Row(Section::Changes, i));
    if on {
        row = row.with_bg(crate::seg::Tok::SelAccent);
    }
    row
}

/// An atomic gitlink row: pointer IDs and relationship replace text diffstat.
/// Every glyph comes from the active capability set, including the ASCII
/// fallback, and the core row policy owns abbreviation/state wording.
fn submodule_change_row(
    c: &ChangeRow,
    submodule: &crate::panel::SubmoduleChange,
    i: usize,
    on: bool,
    cols: usize,
) -> PanelRow {
    let gl = crate::caps::active_glyphs();
    let policy = thegn_core::submodule::SubmoduleRowPolicy::pointer(
        &submodule.diff,
        submodule.state.as_ref(),
        submodule.summary.as_ref(),
    );
    let label = if let Some(summary) = submodule.summary.as_ref()
        && !summary.unavailable
        && !summary.commits.is_empty()
    {
        format!(
            "{} · {} commit{}{}",
            policy.label,
            summary.commits.len(),
            if summary.commits.len() == 1 { "" } else { "s" },
            if summary.truncated { "+" } else { "" }
        )
    } else {
        policy.label
    };
    let right = vec![
        seg(g2(), policy.old_sha),
        sp(1),
        seg(g2(), gl.arrow_right),
        sp(1),
        seg(g(), policy.new_sha),
        sp(1),
        seg(state_tok(c, submodule), format!("({label})")),
    ];
    let prefix_w = 4 + seg_width(&right) + 5;
    let path_budget = cols.saturating_sub(prefix_w);
    let dir_display = clip_dir_left(&c.dir, UnicodeWidthStr::width(c.name.as_str()), path_budget);
    let name = if on {
        seg(t(), display_cell(&c.name)).bold()
    } else {
        seg(d(), display_cell(&c.name))
    };
    let left = vec![
        seg(hue(Hue::Purple), gl.submodule),
        sp(1),
        seg(state_tok(c, submodule), format!("{:<2}", c.status)).bold(),
        seg(f(), dir_display),
        name,
    ];
    let mut row =
        PanelRow::plain(Line::split(left, right)).with_hit(PanelHit::Row(Section::Changes, i));
    if on {
        row = row.with_bg(crate::seg::Tok::SelAccent);
    }
    row
}

fn state_tok(c: &ChangeRow, submodule: &crate::panel::SubmoduleChange) -> crate::seg::Tok {
    if c.stage == Stage::Conflict
        || submodule.state.as_ref().is_some_and(|state| {
            matches!(
                state.pointer,
                thegn_core::submodule::SubmodulePointer::Conflict
                    | thegn_core::submodule::SubmodulePointer::Diverged
            )
        })
    {
        hue(Hue::Red)
    } else if submodule
        .state
        .as_ref()
        .is_some_and(|state| state.dirty || state.untracked || !state.initialized)
    {
        hue(Hue::Amber)
    } else {
        g()
    }
}

/// The `◇ N incoming from <onto>` divider between the user's local edits and the
/// files a live merge/rebase brings in. Carries the incoming diffstat total, and
/// (while collapsed) an `e expand` affordance — expanding the section reveals the
/// individual incoming rows beneath it.
fn incoming_divider(data: &crate::panel::PanelData, deep: bool, _cols: usize) -> PanelRow {
    let (n, added, deleted, saw_text, saw_binary) =
        data.changes.iter().filter(|c| c.incoming).fold(
            (
                0usize,
                thegn_svc::git::DiffCount::Exact(0),
                thegn_svc::git::DiffCount::Exact(0),
                false,
                false,
            ),
            |(n, added, deleted, saw_text, saw_binary), c| {
                let add = |total, amount| match total {
                    thegn_svc::git::DiffCount::Exact(value) => value
                        .checked_add(amount)
                        .map(thegn_svc::git::DiffCount::Exact)
                        .unwrap_or(thegn_svc::git::DiffCount::Capped),
                    state => state,
                };
                let (added, deleted, saw_text, saw_binary) =
                    if c.count == thegn_svc::git::DiffCount::Binary {
                        (added, deleted, saw_text, true)
                    } else if c.count == thegn_svc::git::DiffCount::Unavailable {
                        let unavailable = |total| match total {
                            thegn_svc::git::DiffCount::Capped => total,
                            _ => thegn_svc::git::DiffCount::Unavailable,
                        };
                        (unavailable(added), unavailable(deleted), true, saw_binary)
                    } else {
                        (
                            add(added, c.added),
                            add(deleted, c.deleted),
                            true,
                            saw_binary,
                        )
                    };
                (n + 1, added, deleted, saw_text, saw_binary)
            },
        );
    let onto = data
        .merge
        .as_ref()
        .map(|m| m.onto.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "the merge".into());
    let l = vec![
        seg(hue(Hue::Amber), "◇ "),
        seg(f(), format!("{n} incoming from {onto}")),
    ];
    let mut r = match (added, deleted) {
        (thegn_svc::git::DiffCount::Capped, _) | (_, thegn_svc::git::DiffCount::Capped) => {
            vec![seg(hue(Hue::Amber), "capped")]
        }
        (thegn_svc::git::DiffCount::Unavailable, _)
        | (_, thegn_svc::git::DiffCount::Unavailable) => {
            vec![seg(hue(Hue::Amber), "unavailable")]
        }
        (thegn_svc::git::DiffCount::Exact(added), thegn_svc::git::DiffCount::Exact(deleted)) => {
            diffstat(added, deleted)
        }
        _ => vec![seg(hue(Hue::Amber), "bin")],
    };
    if !saw_text && saw_binary {
        r = vec![seg(hue(Hue::Amber), "bin")];
    }
    if !deep {
        r.push(sp(1));
        r.push(seg(g(), "e expand"));
    }
    PanelRow::plain(Line::split(l, r))
}

/// Left-clip `dir` so that `name_w` chars are guaranteed to fit within `budget`.
///
/// Returns the portion of `dir` to display. Clips from the left (preserving the
/// tail of the path nearest the filename), snapping to a `/` boundary so it
/// reads as `…parent/` rather than `…arent/`. When the budget is too tight to
/// show any directory context, returns a bare `…/` marker (never an empty
/// string) so a *nested* file can never masquerade as a repo-root file — the
/// caller passes `""` for genuine root files, which short-circuits below.
fn clip_dir_left(dir: &str, name_w: usize, budget: usize) -> String {
    if dir.is_empty() {
        return String::new();
    }
    let dir_chars: Vec<char> = dir.chars().collect();
    // Budget in display cells, not char count (unicode-width layout invariant):
    // a CJK/emoji dir component occupies 2 cells per glyph.
    let dir_w = UnicodeWidthStr::width(dir);
    if dir_w + name_w <= budget {
        return dir.to_string();
    }
    let dir_budget = budget.saturating_sub(name_w);
    if dir_budget <= 1 {
        return "…/".to_string();
    }
    // Reserve 1 cell for the leading "…", the rest is the dir-suffix width budget.
    // Walk from the tail accumulating display width until the next glyph would
    // overflow, so we keep the widest right-anchored suffix that fits.
    let take_w = dir_budget.saturating_sub(1);
    let mut used = 0usize;
    let mut from = dir_chars.len();
    while from > 0 {
        let w = UnicodeWidthChar::width(dir_chars[from - 1]).unwrap_or(0);
        if used + w > take_w {
            break;
        }
        used += w;
        from -= 1;
    }
    // Advance to the next '/' so we start cleanly on a component boundary —
    // unless the kept suffix already starts on one (the glyph before it is a
    // '/'), where advancing would drop a whole component that fits.
    let snap = if from > 0 && dir_chars[from - 1] == '/' {
        from
    } else {
        dir_chars[from..]
            .iter()
            .position(|&c| c == '/')
            .map(|p| from + p + 1)
            .unwrap_or(from)
    };
    if snap >= dir_chars.len() {
        return "…/".to_string();
    }
    format!("…{}", dir_chars[snap..].iter().collect::<String>())
}

/// The inline hunk preview under a highlighted change row. The Half view
/// shows more hunks and more lines per hunk.
fn hunk_preview(c: &ChangeRow, ui: &PanelUi, deep: bool, cols: usize) -> Vec<PanelRow> {
    if let Some(submodule) = &c.submodule {
        let gl = crate::caps::active_glyphs();
        let preview = thegn_core::submodule::SubmoduleRowPolicy::format_preview(
            gl.submodule,
            gl.arrow_right,
            &submodule.diff,
            submodule.state.as_ref(),
            submodule.summary.as_ref(),
        );
        return vec![PanelRow::plain(Line::segs(vec![sp(1), seg(g(), preview)]))];
    }
    let (hunk_cap, line_cap) = if deep { (3, 12) } else { (2, 6) };
    let mut rows = Vec::new();
    if c.stage == Stage::Untracked {
        rows.push(PanelRow::plain(Line::segs(vec![
            sp(1),
            seg(g2(), "▾ "),
            seg(f(), "untracked"),
            seg(g(), " · not in index"),
        ])));
        return rows;
    }
    if ui.hunks_unavailable.contains(&c.path) {
        rows.push(PanelRow::plain(Line::segs(vec![
            sp(1),
            seg(g2(), "▾ diff unavailable (git failed)"),
        ])));
        return rows;
    }
    match ui.hunks.get(&c.path) {
        Some(hunks) if !hunks.is_empty() => {
            for h in hunks.iter().take(hunk_cap) {
                let header_tok = if c.stage == Stage::Conflict {
                    hue(Hue::Red)
                } else {
                    hue(Hue::Purple)
                };
                rows.push(PanelRow::plain(Line::split(
                    vec![
                        sp(1),
                        seg(g2(), "▾ "),
                        seg(header_tok, display_cell(&h.header)),
                        seg(g(), format!(" {}", display_cell(&h.func))),
                    ],
                    if c.stage == Stage::Staged {
                        vec![seg(hue(Hue::Green), "● staged")]
                    } else {
                        vec![seg(g2(), "○")]
                    },
                )));
                for (origin, text) in h.lines.iter().take(line_cap) {
                    let tok = match origin {
                        '+' => hue(Hue::Green),
                        '-' => hue(Hue::Red),
                        _ => d(),
                    };
                    let mark = match origin {
                        '+' => "+ ",
                        '-' => "− ",
                        _ => "  ",
                    };
                    rows.extend(wrap_preview(tok, mark, text, cols));
                }
                if h.truncated || h.lines.len() > line_cap {
                    rows.push(PanelRow::plain(Line::segs(vec![sp(2), seg(g2(), "…")])));
                }
            }
        }
        // A FETCHED-but-empty entry is a real answer, not a pending one: a
        // binary file or a mode-only change (`chmod +x`) yields zero textual
        // hunks. Diff failures are rendered as unavailable in the row above.
        Some(_) => rows.push(PanelRow::plain(Line::segs(vec![
            sp(1),
            seg(g2(), "▾ no textual diff (binary or mode-only change)"),
        ]))),
        None => rows.push(PanelRow::plain(Line::segs(vec![
            sp(1),
            seg(g2(), "▾ loading hunks…"),
        ]))),
    }
    rows
}

/// Wrap one inline-preview line onto continuation rows instead of letting the
/// renderer clip it. The first row carries the `+ `/`− ` mark at the 2-cell
/// indent; continuations align under the text at a 4-cell indent.
fn wrap_preview(tok: crate::seg::Tok, mark: &str, text: &str, cols: usize) -> Vec<PanelRow> {
    let text_w = cols.saturating_sub(4).max(1);
    // Diff text keeps its tabs; the segment sanitizer would paint each one as
    // U+FFFD (and the width walk would count it as zero cells). Expand them to
    // spaces first so tab-indented sources preview as indentation.
    let expanded = expand_tabs(text);
    let text = expanded.as_str();
    if text.is_empty() {
        return vec![PanelRow::plain(Line::segs(vec![
            sp(2),
            seg(tok, mark.to_string()),
        ]))];
    }
    // Chunk by *display* width, never splitting a wide glyph (unicode-width
    // layout invariant): `take_cols` returns the widest prefix that fits.
    let mut rows = Vec::new();
    let mut rest = text;
    let mut first = true;
    while !rest.is_empty() {
        let chunk = crate::seg::take_cols(rest, text_w);
        // A single glyph wider than the whole band can't fit; take it anyway to
        // guarantee forward progress rather than loop forever.
        let chunk = if chunk.is_empty() {
            let mut it = rest.char_indices();
            it.next();
            &rest[..it.next().map(|(i, _)| i).unwrap_or(rest.len())]
        } else {
            chunk
        };
        let segs = if first {
            vec![sp(2), seg(tok, format!("{mark}{}", display_cell(chunk)))]
        } else {
            vec![sp(4), seg(tok, display_cell(chunk))]
        };
        rows.push(PanelRow::plain(Line::segs(segs)));
        rest = &rest[chunk.len()..];
        first = false;
    }
    rows
}

/// Tab stop width for inline diff previews.
const PREVIEW_TAB_WIDTH: usize = 4;

/// Replace each tab with spaces up to the next `PREVIEW_TAB_WIDTH` stop,
/// measured in display cells from the start of the line.
fn expand_tabs(text: &str) -> String {
    if !text.contains('\t') {
        return text.to_string();
    }
    // Sanitize each tab-free span first and measure the text that will
    // actually render (joined graphemes, control replacement glyphs).
    let mut out = String::with_capacity(text.len() + PREVIEW_TAB_WIDTH);
    let mut col = 0usize;
    for (i, span) in text.split('\t').enumerate() {
        if i > 0 {
            let pad = PREVIEW_TAB_WIDTH - col % PREVIEW_TAB_WIDTH;
            out.extend(std::iter::repeat_n(' ', pad));
            col += pad;
        }
        let shown = display_cell(span);
        col += UnicodeWidthStr::width(shown.as_str());
        out.push_str(&shown);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seg::Tok;

    /// Concatenated text of a built seg run, for asserting on rendered content.
    fn segs_text(segs: &[Seg]) -> String {
        segs.iter().map(|s| s.text.as_str()).collect()
    }

    #[test]
    fn wrap_preview_tab_stops_use_rendered_width() {
        let text_of = |rows: &[PanelRow]| match &rows[0].line {
            Line::Segs(segs) => segs_text(segs),
            _ => panic!("expected Segs"),
        };
        // Joined emoji is 2 cells: tab pads to column 4 with two spaces.
        let rows = wrap_preview(t(), "+ ", "👩\u{200d}💻\tx", 40);
        assert_eq!(text_of(&rows), "  + 👩\u{200d}💻  x");
        // A control renders as a one-cell glyph: three spaces follow it.
        let rows = wrap_preview(t(), "+ ", "\u{1b}\tx", 40);
        let got = text_of(&rows);
        assert!(got.ends_with("   x") && !got.ends_with("    x"), "{got:?}");
    }

    #[test]
    fn wrap_preview_wraps_wide_glyphs_by_display_width() {
        // cols = 14 → text_w = 10 cells. Seven "你" (2 cells each) = 14 cells →
        // 5 per row → 2 rows. The char-count bug would put all 7 on one row
        // (14 cells) and silently clip; here the wrap respects display width.
        let rows = wrap_preview(t(), "+ ", "你你你你你你你", 14);
        assert_eq!(rows.len(), 2);
        if let Line::Segs(segs) = &rows[0].line {
            // sp(2) + "+ " + 5 wide glyphs (10 cells) = 14 cells of content.
            assert_eq!(segs_text(segs), "  + 你你你你你");
        } else {
            panic!("expected Segs");
        }
        if let Line::Segs(segs) = &rows[1].line {
            assert_eq!(segs_text(segs), "    你你");
        } else {
            panic!("expected Segs");
        }
    }

    #[test]
    fn filtered_merge_footer_and_entities_follow_all_change_rows() {
        use thegn_core::semantic::{EntityChange, EntityKind, EntitySummary, Touch};

        let data = crate::panel::PanelData {
            changes: vec![
                ChangeRow {
                    path: "local.rs".into(),
                    ..Default::default()
                },
                ChangeRow {
                    path: "incoming.rs".into(),
                    incoming: true,
                    ..Default::default()
                },
            ],
            entities: Some(EntitySummary::new(vec![(
                "local.rs".into(),
                vec![EntityChange {
                    kind: EntityKind::Function,
                    name: "run".into(),
                    added: 1,
                    deleted: 0,
                    touch: Touch::Added,
                    start_line: 1,
                }],
            )])),
            ..Default::default()
        };
        let mut ui = PanelUi {
            impact_open: true,
            ..Default::default()
        };
        let footer_files = semantic_footer_file_count(&data, false, true);
        let rows = impact_footer(&data, &ui, 44, footer_files);
        assert_eq!(rows[0].hit, Some(PanelHit::Row(Section::Changes, 2)));
        assert!(
            rows.iter()
                .any(|row| { row.hit == Some(PanelHit::Row(Section::Changes, 3)) })
        );

        ui.impact_open = false;
        assert_eq!(semantic_footer_file_count(&data, false, false), 1);
    }

    #[test]
    fn clip_dir_left_budgets_by_display_width() {
        use unicode_width::UnicodeWidthStr;
        // A wide dir: "世界/" is 5 display cells (2 glyphs × 2 + "/"). With a
        // name of width 4 and budget 8, dir_w(5) + name(4) = 9 > 8, so it must
        // clip — and the returned prefix's display width must fit the budget,
        // never over-counting glyphs as 1 cell each (the char-count bug thought
        // "世界/" was 3 wide and passed it through unclipped).
        let out = clip_dir_left("aaa/世界/", 4, 8);
        // dir display width budget = 8 - 4 = 4; suffix width must be ≤ 4.
        assert!(out.starts_with('…'), "clipped: {out:?}");
        assert!(
            UnicodeWidthStr::width(out.as_str()) <= 4 + 1, // + the '…'
            "clipped dir fits the display-width budget: {out:?} (w={})",
            UnicodeWidthStr::width(out.as_str())
        );
        // A wide dir that *does* fit by display width passes through unchanged.
        assert_eq!(clip_dir_left("世/", 4, 10), "世/");
    }

    #[test]
    fn clip_dir_left_keeps_a_parent_that_fits_exactly() {
        // dir budget = 6 - 1 = 5 cells: "…" + "bbb/" fits exactly. The suffix
        // already starts on a component boundary, so snapping forward to the
        // next '/' used to drop "bbb/" and show a bare "…/".
        assert_eq!(clip_dir_left("aaa/bbb/", 1, 6), "…bbb/");
        // Mid-component cuts still snap to the next boundary.
        assert_eq!(clip_dir_left("aaa/bbbb/cc/", 1, 6), "…cc/");
    }

    #[test]
    fn wrap_preview_expands_tabs_instead_of_painting_replacement_glyphs() {
        let rows = wrap_preview(t(), "+ ", "\tif x {", 40);
        assert_eq!(rows.len(), 1);
        let Line::Segs(segs) = &rows[0].line else {
            panic!("expected Segs");
        };
        assert_eq!(segs_text(segs), "  +     if x {");
        assert_eq!(expand_tabs("ab\tc"), "ab  c");
        assert_eq!(expand_tabs("你\tx"), "你  x");
    }

    #[test]
    fn wrap_preview_continues_long_lines_under_the_text() {
        // cols = 14 → text_w = 10.
        let rows = wrap_preview(t(), "+ ", "0123456789abcde", 14);
        assert_eq!(rows.len(), 2);
        if let Line::Segs(segs) = &rows[0].line {
            // sp(2) + "+ " + first 10 chars.
            assert_eq!(segs_text(segs), "  + 0123456789");
        } else {
            panic!("expected Segs");
        }
        if let Line::Segs(segs) = &rows[1].line {
            // continuation aligns under the text at the 4-cell indent.
            assert_eq!(segs_text(segs), "    abcde");
        } else {
            panic!("expected Segs");
        }
    }

    #[test]
    fn wrap_preview_empty_text_keeps_the_mark() {
        let rows = wrap_preview(t(), "  ", "", 40);
        assert_eq!(rows.len(), 1);
        if let Line::Segs(segs) = &rows[0].line {
            assert_eq!(segs_text(segs), "    ");
        } else {
            panic!("expected Segs");
        }
    }

    /// A change row renders the directory prefix and the file name legibly on
    /// the panel surface it is painted on (see `chrome::draw_panel`). Guards the
    /// regression where the dir prefix used `ghost2` (the structural floor,
    /// ~2.1:1 on the panel) and read as grey-on-grey beside the file name.
    #[test]
    fn change_row_path_is_legible_on_the_panel() {
        use termwiz::surface::Surface;
        let c = ChangeRow {
            status: "M".into(),
            stage: Stage::Unstaged,
            added_in_index: false,
            dir: "crates/thegn-host/src/".into(),
            name: "changes.rs".into(),
            path: "crates/thegn-host/src/changes.rs".into(),
            added: 3,
            deleted: 1,
            count: thegn_svc::git::DiffCount::Exact(4),
            submodule: None,
            incoming: false,
        };
        for on in [false, true] {
            let row = change_row(&c, 0, on, false, 70);
            let mut s = Surface::new(70, 1);
            crate::seg::draw_line(
                &mut s,
                0,
                0,
                70,
                &row.line,
                // The panel pad background `draw_panel` paints rows on.
                row.bg.unwrap_or(Tok::Slot(crate::chrome::S::Panel)),
            );
            let v = crate::seg::text_contrast_violations(&mut s, 3.0);
            assert!(
                v.is_empty(),
                "low-contrast text in change row (on={on}): {v:?}"
            );
        }
    }

    /// The expanded semantic-impact breakdown paints its colored touch glyphs,
    /// kind labels and entity names legibly on the panel surface, and renders all
    /// three touch verbs (+/~/−).
    #[test]
    fn impact_breakdown_rows_are_legible_on_the_panel() {
        use termwiz::surface::Surface;
        use thegn_core::semantic::{EntityChange, EntityKind, EntitySummary, Touch};
        let data = crate::panel::PanelData {
            changes: vec![ChangeRow {
                status: "M".into(),
                stage: Stage::Unstaged,
                added_in_index: false,
                dir: "src/".into(),
                name: "a.rs".into(),
                path: "src/a.rs".into(),
                added: 30,
                deleted: 10,
                count: thegn_svc::git::DiffCount::Exact(40),
                submodule: None,
                incoming: false,
            }],
            entities: Some(EntitySummary::new(vec![(
                "src/a.rs".into(),
                vec![
                    EntityChange {
                        kind: EntityKind::Function,
                        name: "handle".into(),
                        added: 12,
                        deleted: 2,
                        touch: Touch::Modified,
                        start_line: 1,
                    },
                    EntityChange {
                        kind: EntityKind::Enum,
                        name: "Verdict".into(),
                        added: 18,
                        deleted: 0,
                        touch: Touch::Added,
                        start_line: 1,
                    },
                    EntityChange {
                        kind: EntityKind::Function,
                        name: "old".into(),
                        added: 0,
                        deleted: 8,
                        touch: Touch::Removed,
                        start_line: 1,
                    },
                ],
            )])),
            ..Default::default()
        };
        let ui = PanelUi {
            impact_open: true,
            ..Default::default()
        };
        let rows = impact_footer(&data, &ui, 44, data.changes.len());
        for row in &rows {
            let mut s = Surface::new(44, 1);
            crate::seg::draw_line(
                &mut s,
                0,
                0,
                44,
                &row.line,
                row.bg.unwrap_or(Tok::Slot(crate::chrome::S::Panel)),
            );
            let v = crate::seg::text_contrast_violations(&mut s, 3.0);
            assert!(v.is_empty(), "low-contrast breakdown row: {v:?}");
        }
        let all = segs_text(
            &rows
                .iter()
                .flat_map(|r| match &r.line {
                    Line::Segs(v) => v.clone(),
                    _ => Vec::new(),
                })
                .collect::<Vec<_>>(),
        );
        assert!(all.contains("+ "), "added glyph: {all}");
        assert!(all.contains("~ "), "modified glyph: {all}");
        assert!(all.contains("− "), "removed glyph: {all}");
        assert!(
            all.contains("Verdict") && all.contains("handle"),
            "names: {all}"
        );
    }

    fn chg(path: &str, incoming: bool, added: u32) -> ChangeRow {
        let (dir, name) = match path.rsplit_once('/') {
            Some((d, n)) => (format!("{d}/"), n.to_string()),
            None => (String::new(), path.to_string()),
        };
        ChangeRow {
            status: "M".into(),
            stage: Stage::Staged,
            added_in_index: false,
            dir,
            name,
            path: path.into(),
            added,
            deleted: 0,
            count: thegn_svc::git::DiffCount::Exact(added),
            submodule: None,
            incoming,
        }
    }

    fn flat(rows: &[PanelRow]) -> String {
        rows.iter()
            .map(|r| match &r.line {
                Line::Blank => String::new(),
                Line::Fill { ch, .. } => ch.to_string(),
                Line::Segs(v) => segs_text(v),
                Line::Split { l, r } | Line::SplitMinLeft { l, r, .. } => {
                    format!("{} {}", segs_text(l), segs_text(r))
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn merge_incoming_files_collapse_under_a_divider_until_expanded() {
        let data = crate::panel::PanelData {
            changes: vec![
                chg("host/src/my_edit.rs", false, 5),
                chg("core/src/from_main_a.rs", true, 40),
                chg("core/src/from_main_b.rs", true, 60),
            ],
            merge: Some(crate::panel::MergeBanner {
                label: "MERGING".into(),
                onto: "main".into(),
                unresolved: 0,
                total: None,
            }),
            ..Default::default()
        };
        let model = crate::chrome::FrameModel {
            panel: data,
            ..Default::default()
        };

        // Collapsed (Normal width): the local edit shows; the two incoming files
        // are folded into a labeled divider carrying the count + `e expand`.
        let ui = PanelUi {
            open: Section::Changes,
            width: crate::layout::PanelWidth::Normal,
            ..Default::default()
        };
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 44,
            rows: 28,
        };
        let out = flat(&content(&ctx));
        assert!(out.contains("my_edit.rs"), "local edit shown: {out}");
        assert!(
            out.contains("2 incoming from main"),
            "incoming divider: {out}"
        );
        assert!(out.contains("e expand"), "collapse affordance: {out}");
        assert!(
            !out.contains("from_main_a.rs") && !out.contains("from_main_b.rs"),
            "incoming files hidden while collapsed: {out}"
        );

        // Expanded (Half width): the incoming files are revealed; no `e expand`.
        let ui = PanelUi {
            open: Section::Changes,
            width: crate::layout::PanelWidth::Half,
            ..Default::default()
        };
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 80,
            rows: 32,
        };
        let out = flat(&content(&ctx));
        assert!(out.contains("2 incoming from main"), "divider still: {out}");
        assert!(out.contains("from_main_a.rs"), "incoming revealed: {out}");
        assert!(out.contains("from_main_b.rs"), "incoming revealed: {out}");
        assert!(
            !out.contains("e expand"),
            "no collapse hint when open: {out}"
        );
    }

    #[test]
    fn incoming_total_overflow_renders_capped_without_panicking() {
        let model = crate::chrome::FrameModel {
            panel: crate::panel::PanelData {
                changes: vec![
                    chg("core/src/huge.rs", true, u32::MAX),
                    chg("core/src/extra.rs", true, 1),
                ],
                merge: Some(crate::panel::MergeBanner {
                    label: "MERGING".into(),
                    onto: "main".into(),
                    unresolved: 0,
                    total: None,
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let ui = PanelUi {
            open: Section::Changes,
            width: crate::layout::PanelWidth::Normal,
            ..Default::default()
        };
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 44,
            rows: 28,
        };

        assert!(flat(&content(&ctx)).contains("capped"));
    }

    #[test]
    fn incoming_total_propagates_unavailable_file_counts() {
        let mut unavailable = chg("core/src/unavailable.rs", true, 0);
        unavailable.count = thegn_svc::git::DiffCount::Unavailable;
        let model = crate::chrome::FrameModel {
            panel: crate::panel::PanelData {
                changes: vec![unavailable],
                ..Default::default()
            },
            ..Default::default()
        };
        let ui = PanelUi {
            open: Section::Changes,
            width: crate::layout::PanelWidth::Normal,
            ..Default::default()
        };
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 44,
            rows: 28,
        };

        assert!(flat(&content(&ctx)).contains("unavailable"));
    }

    fn render_changes(data: crate::panel::PanelData) -> String {
        let model = crate::chrome::FrameModel {
            panel: data,
            ..Default::default()
        };
        let ui = PanelUi {
            open: Section::Changes,
            width: crate::layout::PanelWidth::Normal,
            ..Default::default()
        };
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 44,
            rows: 28,
        };
        flat(&content(&ctx))
    }

    #[test]
    fn status_unavailable_never_says_working_tree_clean() {
        let rendered = render_changes(crate::panel::PanelData {
            status_unavailable: true,
            ..Default::default()
        });
        assert!(
            rendered.contains("status unavailable"),
            "rendered: {rendered}"
        );
        assert!(
            !rendered.contains("working tree clean"),
            "rendered: {rendered}"
        );
    }

    #[test]
    fn status_unavailable_keeps_last_known_rows_visible() {
        let rendered = render_changes(crate::panel::PanelData {
            changes: vec![chg("src/last-known.rs", false, 3)],
            status_unavailable: true,
            ..Default::default()
        });
        assert!(
            rendered.contains("status unavailable"),
            "rendered: {rendered}"
        );
        assert!(
            rendered.contains("src/last-known.rs"),
            "rendered: {rendered}"
        );
    }

    #[test]
    fn status_unavailable_merge_shows_incoming_read_failure() {
        let rendered = render_changes(crate::panel::PanelData {
            merge: Some(crate::panel::MergeBanner {
                label: "MERGING".into(),
                onto: "main".into(),
                unresolved: 0,
                total: None,
            }),
            status_unavailable: true,
            incoming_unavailable: true,
            ..Default::default()
        });
        assert!(
            rendered.contains("incoming files unavailable"),
            "rendered: {rendered}"
        );
    }

    #[test]
    fn status_unavailable_clean_tree_still_says_clean() {
        let rendered = render_changes(crate::panel::PanelData::default());
        assert!(
            rendered.contains("working tree clean"),
            "rendered: {rendered}"
        );
    }

    #[test]
    fn diff_unavailable_does_not_claim_a_clean_tree() {
        let rendered = render_changes(crate::panel::PanelData {
            diff_unavailable: true,
            ..Default::default()
        });
        assert!(
            rendered.contains("changes unavailable"),
            "rendered: {rendered}"
        );
        assert!(
            !rendered.contains("working tree clean"),
            "rendered: {rendered}"
        );
    }

    #[test]
    fn non_exact_change_counts_render_typed_labels() {
        let mut binary = chg("assets/logo.png", false, 0);
        binary.count = thegn_svc::git::DiffCount::Binary;
        let mut capped = chg("src/large.rs", false, u32::MAX);
        capped.count = thegn_svc::git::DiffCount::Capped;
        let model = crate::chrome::FrameModel {
            panel: crate::panel::PanelData {
                changes: vec![binary, capped],
                ..Default::default()
            },
            ..Default::default()
        };
        let ui = PanelUi {
            open: Section::Changes,
            width: crate::layout::PanelWidth::Half,
            ..Default::default()
        };
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 70,
            rows: 28,
        };

        let rendered = flat(&content(&ctx));
        assert!(rendered.contains("bin"), "binary marker: {rendered}");
        assert!(rendered.contains("capped"), "capped marker: {rendered}");
        assert!(
            rendered.contains("logo.png"),
            "filename retained: {rendered}"
        );
        assert!(!rendered.contains("[binary]"), "no name suffix: {rendered}");
    }

    #[test]
    fn submodule_row_and_preview_replace_zero_diffstat_with_pointer_summary() {
        use thegn_core::submodule::{
            SubmoduleDiff, SubmoduleDiffKind, SubmoduleDirection, SubmodulePointer, SubmoduleState,
            SubmoduleSummary,
        };
        let mut row = chg("vendor/lib", false, 0);
        row.submodule = Some(crate::panel::SubmoduleChange {
            diff: SubmoduleDiff {
                path: row.path.clone(),
                old_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                new_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
                kind: SubmoduleDiffKind::Changed,
            },
            state: Some(SubmoduleState {
                path: row.path.clone(),
                recorded_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                checked_out_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
                initialized: true,
                dirty: false,
                untracked: false,
                pointer: SubmodulePointer::Moved,
            }),
            summary: Some(SubmoduleSummary::bounded(
                SubmoduleDirection::Forward,
                vec!["one".into(), "two".into(), "three".into()],
                8,
                false,
            )),
        });
        let data = crate::panel::PanelData {
            changes: vec![row.clone()],
            ..Default::default()
        };
        let model = crate::chrome::FrameModel {
            panel: data,
            ..Default::default()
        };
        let ui = PanelUi {
            open: Section::Changes,
            chg_sel: Some(0),
            ..Default::default()
        };
        let out = flat(&content(&SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 100,
            rows: 30,
        }));
        assert!(out.contains("vendor/lib"), "{out}");
        assert!(out.contains("aaaaaaa") && out.contains("bbbbbbb"), "{out}");
        assert!(
            out.contains("forward") && out.contains("3 commits"),
            "{out}"
        );
        assert!(!out.contains("+0") && !out.contains("-0"), "{out}");

        let submodule = row.submodule.as_mut().unwrap();
        submodule.state.as_mut().unwrap().dirty = true;
        submodule.summary = Some(SubmoduleSummary::bounded(
            SubmoduleDirection::Unknown,
            Vec::new(),
            8,
            true,
        ));
        let degraded = crate::chrome::FrameModel {
            panel: crate::panel::PanelData {
                changes: vec![row],
                ..Default::default()
            },
            ..Default::default()
        };
        let out = flat(&content(&SectionCtx {
            pipeline_lane: None,
            model: &degraded,
            ui: &ui,
            cols: 100,
            rows: 30,
        }));
        assert!(out.contains("dirty"), "{out}");
        assert!(out.contains("commit range unavailable locally"), "{out}");
    }

    #[test]
    fn clip_dir_left_passes_through_short_paths() {
        assert_eq!(clip_dir_left("src/", 6, 20), "src/");
        assert_eq!(clip_dir_left("", 6, 20), "");
    }

    #[test]
    fn clip_dir_left_snaps_to_slash_boundary() {
        // "crates/thegn-host/src/" (25 chars) + "chrome.rs" (9) = 34
        // budget = 20 → dir_budget = 11, take = 10, from = 15 → snap after "host/"
        let d = clip_dir_left("crates/thegn-host/src/", 9, 20);
        assert!(d.starts_with('…'), "got: {d}");
        assert!(d.ends_with('/'), "should end with /: {d}");
        assert!(!d.contains("crates"), "leading dir should be clipped: {d}");
    }

    #[test]
    fn clip_dir_left_marks_elision_when_budget_too_tight() {
        // A *nested* file must never render as a bare basename (which would read
        // as a repo-root file). When there's no room for any dir context, we
        // still emit a bare "…/" marker rather than an empty string.
        assert_eq!(clip_dir_left("src/long/path/", 10, 10), "…/");
        assert_eq!(clip_dir_left("src/", 3, 1), "…/");
        assert_eq!(clip_dir_left("src/", 3, 0), "…/");
        // A genuine repo-root file (empty dir) still shows no prefix.
        assert_eq!(clip_dir_left("", 3, 0), "");
    }

    #[test]
    fn clip_dir_left_shows_name_only_when_no_slash_in_range() {
        // dir = "longname/" (9 chars), name = 5, budget = 8 → dir_budget = 3, take = 2
        // chars["longname/"][from=7..] = "e/" — no previous slash to snap to
        let d = clip_dir_left("longname/", 5, 8);
        // Shows "…e/" or the bare "…/" marker — never empty for a nested dir.
        assert!(d.starts_with('…'), "got: {d}");
    }

    #[test]
    fn jj_notice_appears_only_for_colocated_dirty_changes() {
        let colocated_model = |dirty: bool| {
            let mut model = crate::chrome::FrameModel {
                panel: crate::panel::PanelData {
                    changes: if dirty {
                        vec![chg("src/a.rs", false, 1)]
                    } else {
                        Vec::new()
                    },
                    ..Default::default()
                },
                ..Default::default()
            };
            model.sidebar_rows = vec![crate::sidebar::SidebarRow {
                folder_gone: false,
                active: true,
                worktree_path: Some("/repo/wt".into()),
                ..crate::sidebar::SidebarRow::base(
                    crate::sidebar::RowKind::Worktree,
                    1,
                    "wt",
                    "repo",
                )
            }];
            model.sidebar_status.git.insert(
                "/repo/wt".into(),
                crate::sidebar::GitGlyphs {
                    jj: true,
                    ..Default::default()
                },
            );
            model
        };
        let ui = PanelUi {
            open: Section::Changes,
            width: crate::layout::PanelWidth::Normal,
            ..Default::default()
        };
        fn context<'a>(model: &'a crate::chrome::FrameModel, ui: &'a PanelUi) -> SectionCtx<'a> {
            SectionCtx {
                pipeline_lane: None,
                model,
                ui,
                cols: 44,
                rows: 28,
            }
        }

        let dirty_model = colocated_model(true);
        let dirty = flat(&content(&context(&dirty_model, &ui)));
        assert!(dirty.contains("jj colocated: staging here does not change jj's working copy"));
        let clean_model = colocated_model(false);
        let clean = flat(&content(&context(&clean_model, &ui)));
        assert!(!clean.contains("jj colocated:"));

        let plain = crate::chrome::FrameModel {
            panel: crate::panel::PanelData {
                changes: vec![chg("src/a.rs", false, 1)],
                ..Default::default()
            },
            ..Default::default()
        };
        let plain = flat(&content(&context(&plain, &ui)));
        assert!(!plain.contains("jj colocated:"));
    }

    #[test]
    fn hunk_preview_failed_fetch_says_unavailable_not_binary() {
        let mut ui = PanelUi::default();
        ui.bank_hunks("src/a.rs".into(), Err(()));

        let rendered = flat(&hunk_preview(&chg("src/a.rs", false, 1), &ui, false, 44));
        assert!(
            rendered.contains("diff unavailable"),
            "rendered: {rendered}"
        );
        assert!(
            !rendered.contains("binary or mode-only"),
            "rendered: {rendered}"
        );
    }

    #[test]
    fn hunk_preview_banked_failure_counts_as_banked_until_cleared() {
        let mut ui = PanelUi::default();
        ui.bank_hunks("src/a.rs".into(), Err(()));
        assert!(ui.hunks_banked("src/a.rs"));

        ui.bank_hunks("src/a.rs".into(), Ok(Vec::new()));
        assert!(ui.hunks_banked("src/a.rs"));
        let rendered = flat(&hunk_preview(&chg("src/a.rs", false, 1), &ui, false, 44));
        assert!(rendered.contains("no textual diff"), "rendered: {rendered}");

        ui.clear_hunks();
        assert!(!ui.hunks_banked("src/a.rs"));
        let rendered = flat(&hunk_preview(&chg("src/a.rs", false, 1), &ui, false, 44));
        assert!(rendered.contains("loading hunks"), "rendered: {rendered}");
    }

    #[test]
    fn hunk_preview_success_after_failure_replaces_the_unavailable_mark() {
        let mut ui = PanelUi::default();
        ui.bank_hunks("src/a.rs".into(), Err(()));
        ui.bank_hunks(
            "src/a.rs".into(),
            Ok(vec![thegn_svc::git::Hunk {
                header: "@@ -1 +1 @@".into(),
                func: "fn example".into(),
                lines: vec![('+', "new".into())],
                truncated: false,
            }]),
        );

        let rendered = flat(&hunk_preview(&chg("src/a.rs", false, 1), &ui, false, 44));
        assert!(rendered.contains("@@ -1 +1 @@"), "rendered: {rendered}");
        assert!(!rendered.contains("unavailable"), "rendered: {rendered}");
    }

    fn filter_chg(path: &str, incoming: bool) -> ChangeRow {
        let name = path.rsplit('/').next().unwrap_or(path).to_string();
        ChangeRow {
            status: "M".into(),
            stage: Stage::Unstaged,
            added_in_index: false,
            dir: path[..path.len() - name.len()].into(),
            name,
            path: path.into(),
            added: 1,
            deleted: 0,
            count: thegn_svc::git::DiffCount::Exact(1),
            submodule: None,
            incoming,
        }
    }

    fn filter_render(
        changes: Vec<ChangeRow>,
        query: Option<&str>,
    ) -> (Vec<PanelRow>, PanelUi, crate::panel::PanelData) {
        let data = crate::panel::PanelData {
            changes,
            ..Default::default()
        };
        let mut ui = PanelUi {
            open: Section::Changes,
            width: crate::layout::PanelWidth::Normal,
            ..Default::default()
        };
        if let Some(q) = query {
            ui.git.filter = Some(crate::panel::gitui::ListFilter {
                view: GitView::Files,
                query: q.into(),
                editing: false,
                map: crate::panel::gitui::fuzzy_filter(
                    &data
                        .changes
                        .iter()
                        .map(|c| c.path.clone())
                        .collect::<Vec<String>>(),
                    q,
                ),
            });
        }
        let model = crate::chrome::FrameModel {
            panel: data.clone(),
            ..Default::default()
        };
        let rows = content(&SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 60,
            rows: 30,
        });
        (rows, ui, data)
    }

    fn three() -> Vec<ChangeRow> {
        vec![
            filter_chg("src/main.rs", false),
            filter_chg("src/lib.rs", false),
            filter_chg("docs/main.md", false),
        ]
    }

    #[test]
    fn files_filter_renders_only_matches_in_display_map_order() {
        let (rows, ui, data) = filter_render(three(), Some("main"));
        let map = crate::panel::gitui::display_map(&ui.git, GitView::Files, &data);
        assert_eq!(map.len(), 2);
        let hits: Vec<usize> = rows
            .iter()
            .filter_map(|r| match r.hit {
                Some(PanelHit::Row(Section::Changes, i)) => Some(i),
                _ => None,
            })
            .collect();
        assert_eq!(
            hits, map,
            "row hits are the source indices in display order"
        );
        let out = flat(&rows);
        assert!(!out.contains("lib.rs"), "{out}");
        assert!(out.contains("2/3"), "filter row drawn: {out}");
    }

    #[test]
    fn files_without_filter_keeps_every_row_and_no_filter_row() {
        let (rows, _, _) = filter_render(three(), None);
        let hits: Vec<usize> = rows
            .iter()
            .filter_map(|r| match r.hit {
                Some(PanelHit::Row(Section::Changes, i)) => Some(i),
                _ => None,
            })
            .collect();
        assert_eq!(hits, vec![0, 1, 2]);
        assert!(!flat(&rows).contains('\u{276f}'));
    }

    #[test]
    fn files_incoming_collapse_applies_without_filter_only() {
        let changes = vec![
            filter_chg("my_edit.rs", false),
            filter_chg("from_main_a.rs", true),
        ];
        let (rows, _, _) = filter_render(changes.clone(), None);
        assert!(!flat(&rows).contains("from_main_a.rs"));
        let (rows, _, _) = filter_render(changes, Some("from_main"));
        assert!(flat(&rows).contains("from_main_a.rs"));
    }
}
